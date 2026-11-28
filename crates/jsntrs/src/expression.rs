//! Compiled JSONata expression with fast-path optimization.
//!
//! The `Expression` struct wraps a parsed + processed AST with optional
//! fast-path metadata for common expression patterns. This is the
//! recommended public API for evaluating JSONata expressions.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::error::JsonataResult;
use crate::evaluator::closure_scopes;
use crate::evaluator::{Environment, FunctionValue};
use crate::fast_path::{self, FastPath};
use crate::parser::{AstArena, NodeId, Parser, process_ast};
use crate::value::Value;

/// A user-defined function that extends the standard JSONata library.
///
/// Receives evaluated arguments and the current context value (focus).
/// The callback must be `Send + Sync`. Each evaluation supplies its own values.
///
/// Function names are registered without the leading `$` — users call them as
/// `$functionName()` in expressions.
pub type CustomFunc = Arc<dyn Fn(&[Value], &Value) -> JsonataResult + Send + Sync>;

/// Create a root environment with all standard library functions plus custom functions.
///
/// The returned environment can be reused across multiple evaluations via
/// [`Expression::evaluate_with_env`]. Reusing the environment avoids re-registering
/// stdlib on every call.
pub fn new_custom_env(custom_funcs: &[(String, CustomFunc)]) -> Rc<Environment> {
    let mut env = Environment::new();
    crate::stdlib::register_all(&mut env);
    bind_custom_functions(&env, custom_funcs);
    Rc::new(env)
}

pub(crate) fn bind_custom_functions(env: &Environment, custom_funcs: &[(String, CustomFunc)]) {
    for (name, func) in custom_funcs {
        let arc_fn = Arc::clone(func);
        let builtin: Rc<crate::evaluator::BuiltinFn> = Rc::new(move |args, focus| {
            let args: Vec<_> = args.iter().cloned().map(closure_scopes::root).collect();
            let focus = closure_scopes::root(focus.clone());
            arc_fn(&args, &focus).map(|value| closure_scopes::unroot(&value).unwrap_or(value))
        });
        env.bind(
            name.clone(),
            Value::Function(Box::new(FunctionValue::Builtin(builtin))),
        );
    }
}

/// A compiled JSONata expression, ready for evaluation.
///
/// Use [`Expression::compile`] to parse and optimize, then [`Expression::evaluate`]
/// to run against input data. The compiled form can be reused across multiple inputs.
///
/// `Expression` is `Send + Sync`: the AST is wrapped in `Arc` so the same
/// compiled expression can be shared across threads. Per-evaluation state
/// and returned values stay on the calling thread.
///
/// Cloning is cheap: the AST is shared via `Arc`, so a clone copies only the
/// fast-path metadata and the source string, never the parsed tree.
#[derive(Clone)]
pub struct Expression {
    arena: Arc<AstArena>,
    root: NodeId,
    fast_path: FastPath,
    source: String,
}

// Compile-time assertion: Expression must be Send + Sync.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Expression>();
};

impl Expression {
    /// Compile a JSONata expression string.
    ///
    /// Parses, post-processes the AST, and analyzes for fast-path optimization.
    ///
    /// # Errors
    /// Returns parse or AST processing errors.
    pub fn compile(expr: &str) -> JsonataResult<Self> {
        let (mut arena, root) = Parser::parse(expr)?;
        let root = process_ast(&mut arena, root)?;
        let fast_path = fast_path::analyze(&arena, root);

        Ok(Self {
            arena: Arc::new(arena),
            root,
            fast_path,
            source: expr.to_string(),
        })
    }

    /// Evaluate this expression against a JSON string.
    ///
    /// Simple field paths and scalar comparisons can read the JSON tape directly. Otherwise,
    /// this method parses a [`Value`] and calls [`Self::evaluate_value`].
    /// An empty string or the exact text `null` represents absent input.
    /// Pass [`Value::Null`] to [`Self::evaluate_value`] to evaluate a JSON null.
    ///
    /// This is the primary API. Use [`Self::evaluate_value`] if you already have a
    /// parsed `Value` (e.g., shared across multiple expression evaluations).
    ///
    /// # Errors
    /// Returns JSON parse errors or JSONata evaluation errors.
    pub fn evaluate(&self, json: &str) -> JsonataResult {
        if Self::input_is_absent(json.as_bytes()) {
            return self.evaluate_value(&Value::Undefined);
        }

        if let Some(result) = fast_path::eval_tape_path(&self.fast_path, json.as_bytes()) {
            return Ok(result);
        }

        // Parse to Value, then evaluate.
        let input = Self::parse_input(json)?;
        self.evaluate_value(&input)
    }

    /// Evaluate this expression against a pre-parsed Value.
    ///
    /// Use this when you already have a `Value` — e.g., when evaluating
    /// multiple expressions against the same input (parse once, eval many).
    ///
    /// # Errors
    /// Returns JSONata evaluation errors.
    pub fn evaluate_value(&self, input: &Value) -> JsonataResult {
        self.evaluate_in_environment(input, None)
            .map(|(value, _)| value)
    }

    /// Evaluate against raw bytes. Equivalent to [`Self::evaluate`] but takes `&[u8]`.
    ///
    /// # Errors
    /// Returns JSON parse errors or JSONata evaluation errors.
    pub fn evaluate_bytes(&self, json_bytes: &[u8]) -> JsonataResult {
        if Self::input_is_absent(json_bytes) {
            return self.evaluate_value(&Value::Undefined);
        }

        if let Some(result) = fast_path::eval_tape_path(&self.fast_path, json_bytes) {
            return Ok(result);
        }

        let input = Self::parse_input_bytes(json_bytes)?;
        self.evaluate_value(&input)
    }

    /// Evaluate with user-defined custom functions.
    ///
    /// Binds the custom functions into a per-evaluation scope over the
    /// thread-cached stdlib environment. For repeated evaluations with the
    /// same custom functions, prefer [`new_custom_env`] +
    /// [`Expression::evaluate_with_env`] to avoid re-wrapping the functions
    /// on every call.
    ///
    /// A custom function may shadow a builtin: expressions whose fast path
    /// resolves a `$name` take the general path here so the override wins.
    ///
    /// # Errors
    /// Returns JSONata evaluation errors.
    pub fn evaluate_with_custom_funcs(
        &self,
        json: &str,
        custom_funcs: &[(String, CustomFunc)],
    ) -> JsonataResult {
        let input = Self::parse_input(json)?;
        if let Some(result) = fast_path::eval_fast_with_bindings(&self.fast_path, &input) {
            return Ok(result);
        }
        let env = Rc::new(Environment::new_eval_child(
            &crate::stdlib::cached_root_env(),
        ));
        bind_custom_functions(&env, custom_funcs);
        if !input.is_undefined() {
            env.bind("$", input.clone());
        }
        self.eval_in_scope(&input, &env)
    }

    /// Evaluate with extra variable bindings.
    ///
    /// Variables are bound in the environment alongside `$` (the input).
    /// Reference them as `$varName` in expressions. Names should not include
    /// the leading `$`.
    ///
    /// A variable may shadow a builtin (`$sum`, …), so expressions whose
    /// fast path resolves a `$name` take the general path here.
    ///
    /// # Errors
    /// Returns JSONata evaluation errors.
    pub fn evaluate_with_vars(&self, json: &str, vars: &[(String, Value)]) -> JsonataResult {
        let input = Self::parse_input(json)?;
        if let Some(result) = fast_path::eval_fast_with_bindings(&self.fast_path, &input) {
            return Ok(result);
        }
        let env = Rc::new(Environment::new_eval_child(
            &crate::stdlib::cached_root_env(),
        ));
        if !input.is_undefined() {
            env.bind("$", input.clone());
        }
        for (name, value) in vars {
            env.bind(name.clone(), value.clone());
        }
        self.eval_in_scope(&input, &env)
    }

    /// Evaluate with a cancellation token.
    ///
    /// Setting the `AtomicBool` to `true` from another thread will cause the
    /// evaluator to return error code `D3001` at the next function call
    /// boundary or hot-loop poll (function-free HOF/auto-map/predicate loops
    /// check every 1024 items). Expressions served entirely by the compiled
    /// fast path complete without checking cancellation.
    ///
    /// # Errors
    /// Returns `D3001` if cancelled, or other JSONata evaluation errors.
    pub fn evaluate_with_cancel(&self, json: &str, cancel: Arc<AtomicBool>) -> JsonataResult {
        let input = Self::parse_input(json)?;
        // A cancel token is not a binding: every name still resolves to the
        // stdlib, so the full fast path stays available here.
        if let Some(result) = fast_path::eval_fast(&self.fast_path, &input) {
            return Ok(result);
        }
        let mut env = Environment::new_eval_child(&crate::stdlib::cached_root_env());
        env.set_cancel(cancel);
        if !input.is_undefined() {
            env.bind("$", input.clone());
        }
        let env = Rc::new(env);
        self.eval_in_scope(&input, &env)
    }

    /// Evaluate with a pre-configured environment.
    ///
    /// The input is bound as `$` in a per-evaluation child scope, so `$$`
    /// resolves to the current input and the shared `env` is never mutated.
    ///
    /// The environment may bind anything over a builtin name, so expressions
    /// whose fast path resolves a `$name` take the general path here.
    ///
    /// # Errors
    /// Returns JSONata evaluation errors.
    pub fn evaluate_with_env(&self, input: &Value, env: &Rc<Environment>) -> JsonataResult {
        self.evaluate_in_environment(input, Some(env))
            .map(|(value, _)| value)
    }

    /// The flag tells the stream metrics hook whether the top-level fast path returned the value.
    pub(crate) fn evaluate_in_environment(
        &self,
        input: &Value,
        parent: Option<&Environment>,
    ) -> JsonataResult<(Value, bool)> {
        let fast = match parent {
            Some(_) => fast_path::eval_fast_with_bindings(&self.fast_path, input),
            None => fast_path::eval_fast(&self.fast_path, input),
        };
        if let Some(value) = fast {
            return Ok((value, true));
        }
        let eval_env = Rc::new(parent.map_or_else(
            || Environment::new_eval_child(&crate::stdlib::cached_root_env()),
            Environment::new_eval_child,
        ));
        if !input.is_undefined() {
            eval_env.bind("$", input.clone());
        }
        self.eval_in_scope(input, &eval_env)
            .map(|value| (value, false))
    }

    fn eval_in_scope(&self, input: &Value, env: &Rc<Environment>) -> JsonataResult {
        crate::evaluator::eval(&self.arena, self.root, input, env)
    }

    /// Empty input and the literal `null` document mean *no input*:
    /// evaluation runs against Undefined, not Null (`$exists($)` is false).
    pub(crate) fn input_is_absent(json_bytes: &[u8]) -> bool {
        json_bytes.is_empty() || json_bytes == b"null"
    }

    /// Parse JSON string to Value, treating empty/null as Undefined.
    fn parse_input(json: &str) -> JsonataResult<Value> {
        if Self::input_is_absent(json.as_bytes()) {
            return Ok(Value::Undefined);
        }
        Value::from_json_str(json)
    }

    pub(crate) fn parse_input_bytes(bytes: &[u8]) -> JsonataResult<Value> {
        let json = std::str::from_utf8(bytes)
            .map_err(|e| crate::error::JsonataError::new("D0000", format!("invalid UTF-8: {e}")))?;
        Self::parse_input(json)
    }

    /// Returns the fast-path classification for this expression.
    pub fn fast_path_info(&self) -> &FastPath {
        &self.fast_path
    }

    /// Returns true if compilation found a fast path. Evaluation can still fall back.
    pub fn is_fast_path(&self) -> bool {
        !matches!(self.fast_path, FastPath::None)
    }

    /// Returns the original source expression.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Access the underlying AST arena.
    ///
    /// Not part of the supported public API: the AST types are internal and
    /// carry no stability guarantees.
    #[doc(hidden)]
    pub fn arena(&self) -> &AstArena {
        &self.arena
    }

    /// Access the root AST node.
    ///
    /// Not part of the supported public API: the AST types are internal and
    /// carry no stability guarantees.
    #[doc(hidden)]
    pub fn root(&self) -> NodeId {
        self.root
    }
}

impl std::fmt::Debug for Expression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Expression")
            .field("source", &self.source)
            .field("fast_path", &self.fast_path)
            .field("root", &self.root)
            .field("arena_size", &self.arena.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn time_is_shared_with_eval_and_restored_after_a_host_callback() {
        let millis = Expression::compile("$millis()").unwrap();
        let later: CustomFunc = Arc::new(move |_, _| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            millis.evaluate("{}")
        });
        let expr = Expression::compile(
            "($start := $millis(); $inner := $later(); \
             [$start = $toMillis($now()), $start = $eval('$millis()'), $start != $inner])",
        )
        .unwrap();
        let env = new_custom_env(&[("later".into(), later)]);
        let result = expr.evaluate_with_env(&Value::Undefined, &env).unwrap();
        assert_eq!(result.to_json(), serde_json::json!([true, true, true]));
    }

    /// Top-level bindings and root input belong to the current evaluation.
    #[test]
    fn cached_root_is_isolated_across_evaluations() {
        let bind = Expression::compile("$x := 42").unwrap();
        assert_eq!(
            bind.evaluate("{}").unwrap().as_f64(),
            Some(42.0),
            "bare top-level bind evaluates to its value"
        );
        let read = Expression::compile("$x").unwrap();
        assert!(
            read.evaluate("{}").unwrap().is_undefined(),
            "$x must not leak into the next evaluation via the cached root"
        );

        let lambda = Expression::compile("($f := function($n) { $n + 1 }; $f(41))").unwrap();
        assert_eq!(lambda.evaluate("{}").unwrap().as_f64(), Some(42.0));
        assert_eq!(
            lambda.evaluate("{}").unwrap().as_f64(),
            Some(42.0),
            "lambda evaluation works across repeated calls"
        );
        let stdlib = Expression::compile("$sum([40, 2])").unwrap();
        assert_eq!(
            stdlib.evaluate("{}").unwrap().as_f64(),
            Some(42.0),
            "stdlib remains available after a recursive binding"
        );

        let root = Expression::compile("$$.x").unwrap();
        assert_eq!(
            root.evaluate(r#"{"x": 7}"#).unwrap().as_f64(),
            Some(7.0),
            "$$ binds in the per-eval child"
        );
    }

    /// A cancelled evaluation and a depth-exhausted evaluation leave no
    /// state behind for the next one: the cancel token and CallCounter are
    /// per-eval, never the cached root's.
    #[test]
    fn cancel_and_depth_state_do_not_stick_to_the_cached_root() {
        let expr = Expression::compile("($f := function($n) { $f($n + 1) }; $f(0))").unwrap();
        let err = expr.evaluate("{}").unwrap_err();
        assert_eq!(err.code, "U1001");
        let ok = Expression::compile("1 + 1").unwrap();
        assert_eq!(
            ok.evaluate("{}").unwrap().as_f64(),
            Some(2.0),
            "depth exhaustion must not poison later evaluations"
        );

        let cancelled = Arc::new(AtomicBool::new(true));
        let loops = Expression::compile("$sum([1..100000].($ + 1))").unwrap();
        let err = loops
            .evaluate_with_cancel("{}", Arc::clone(&cancelled))
            .unwrap_err();
        assert_eq!(err.code, "D3001");
        assert_eq!(
            loops.evaluate("{}").unwrap().as_f64(),
            Some(5_000_150_000.0),
            "the cancel token must not stick to the shared root"
        );
    }

    #[test]
    fn clone_shares_ast_and_outlives_original() -> JsonataResult<()> {
        let expr = Expression::compile("a.b + 1")?;
        let cloned = expr.clone();
        assert!(Arc::ptr_eq(&expr.arena, &cloned.arena));
        drop(expr);
        let result = cloned.evaluate(r#"{"a": {"b": 41}}"#)?;
        assert_eq!(result.as_f64(), Some(42.0));
        Ok(())
    }

    #[test]
    fn evaluate_with_env_binds_root_input_per_evaluation() {
        let env = new_custom_env(&[]);
        let expr = Expression::compile("$$.x").unwrap();
        let a = Value::from_json_str(r#"{"x": 1}"#).unwrap();
        let b = Value::from_json_str(r#"{"x": 2}"#).unwrap();
        assert_eq!(
            expr.evaluate_with_env(&a, &env).unwrap().as_f64(),
            Some(1.0)
        );
        // A second evaluation must see ITS input in $$, not the first one.
        assert_eq!(
            expr.evaluate_with_env(&b, &env).unwrap().as_f64(),
            Some(2.0)
        );
        // The shared env is never mutated: $$ stays unbound for absent input.
        let bare = Expression::compile("$$").unwrap();
        assert!(
            bare.evaluate_with_env(&Value::Undefined, &env)
                .unwrap()
                .is_undefined()
        );
    }

    #[test]
    fn evaluate_bytes_normalizes_absent_input_like_evaluate() {
        for expr_src in ["$exists($)", "$type($)", "\"ok\""] {
            let expr = Expression::compile(expr_src).unwrap();
            for input in ["", "null"] {
                let via_str = expr.evaluate(input).unwrap();
                let via_bytes = expr.evaluate_bytes(input.as_bytes()).unwrap();
                assert!(
                    crate::deep_equal(&via_str, &via_bytes)
                        || (via_str.is_undefined() && via_bytes.is_undefined()),
                    "{expr_src} on {input:?}: evaluate={via_str:?} evaluate_bytes={via_bytes:?}"
                );
            }
        }
        // The literal null document means no input, not Null.
        let exists = Expression::compile("$exists($)").unwrap();
        assert_eq!(exists.evaluate_bytes(b"null").unwrap(), Value::Bool(false));
    }

    /// jsntrs-ztg: both text entry points take the number literals
    /// `JSON.parse` accepts. The pure-path lane carries the interesting half
    /// — it parses the bytes itself on simd-json's tape, so a document the
    /// tape cannot tokenize has to be handed back to the Value route rather
    /// than failing the evaluation.
    #[test]
    fn oversized_number_literals_evaluate_like_json_parse() {
        let big_doc = r#"{"a":123456789012345678901}"#;
        let inf_doc = r#"{"a":1e400}"#;

        // Pure path → tape lift.
        let path = Expression::compile("a").unwrap();
        assert_eq!(
            path.evaluate(big_doc).unwrap().as_f64(),
            Some(1.234_567_890_123_456_8e20)
        );
        assert_eq!(
            path.evaluate_bytes(big_doc.as_bytes()).unwrap().as_f64(),
            Some(1.234_567_890_123_456_8e20)
        );
        assert_eq!(
            path.evaluate(inf_doc).unwrap().as_f64(),
            Some(f64::INFINITY)
        );
        assert_eq!(
            path.evaluate_bytes(inf_doc.as_bytes()).unwrap().as_f64(),
            Some(f64::INFINITY)
        );

        // General route: Infinity compares like JavaScript's, NaN would not.
        let cmp = Expression::compile("a > 1e308").unwrap();
        assert_eq!(cmp.evaluate(inf_doc).unwrap(), Value::Bool(true));

        // Handing the tape's failures on must not swallow real syntax errors.
        assert_eq!(path.evaluate("{nope").unwrap_err().code, "D0000");
        assert_eq!(path.evaluate_bytes(b"{nope").unwrap_err().code, "D0000");
    }

    #[test]
    fn custom_func_basic() {
        let double: CustomFunc = Arc::new(|args: &[Value], _focus: &Value| {
            let n = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(n * 2.0))
        });
        let expr = Expression::compile("$double(21)").unwrap();
        let result = expr
            .evaluate_with_custom_funcs("", &[("double".into(), double)])
            .unwrap();
        assert_eq!(result.as_f64(), Some(42.0));
    }

    #[test]
    fn custom_func_with_focus() {
        let get_type: CustomFunc = Arc::new(|_args: &[Value], focus: &Value| {
            let t = if focus.is_object() { "object" } else { "other" };
            Ok(Value::String(t.into()))
        });
        let expr = Expression::compile("$getType()").unwrap();
        let result = expr
            .evaluate_with_custom_funcs(r#"{"a":1}"#, &[("getType".into(), get_type)])
            .unwrap();
        assert_eq!(result.as_str(), Some("object"));
    }

    #[test]
    fn custom_func_alongside_stdlib() {
        let greet: CustomFunc = Arc::new(|args: &[Value], _focus: &Value| {
            let name = args.first().and_then(Value::as_str).unwrap_or("world");
            Ok(Value::String(format!("hello {name}").into()))
        });
        let expr = Expression::compile("$uppercase($greet(name))").unwrap();
        let result = expr
            .evaluate_with_custom_funcs(r#"{"name":"alice"}"#, &[("greet".into(), greet)])
            .unwrap();
        assert_eq!(result.as_str(), Some("HELLO ALICE"));
    }

    #[test]
    fn custom_func_error_propagation() {
        let fail: CustomFunc = Arc::new(|_args: &[Value], _focus: &Value| {
            Err(crate::error::JsonataError::new("D3030", "custom error"))
        });
        let expr = Expression::compile("$fail()").unwrap();
        let err = expr
            .evaluate_with_custom_funcs("", &[("fail".into(), fail)])
            .unwrap_err();
        assert_eq!(err.code, "D3030");
    }

    #[test]
    fn new_custom_env_reusable() {
        let add_one: CustomFunc = Arc::new(|args: &[Value], _focus: &Value| {
            let n = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(n + 1.0))
        });
        let env = new_custom_env(&[("addOne".into(), add_one)]);

        let expr1 = Expression::compile("$addOne(10)").unwrap();
        let expr2 = Expression::compile("$addOne(20)").unwrap();

        env.bind("$", Value::Undefined);
        let r1 = expr1.evaluate_with_env(&Value::Undefined, &env).unwrap();
        let r2 = expr2.evaluate_with_env(&Value::Undefined, &env).unwrap();

        assert_eq!(r1.as_f64(), Some(11.0));
        assert_eq!(r2.as_f64(), Some(21.0));
    }

    /// A custom function bound over a prepared-fast-path name ($round)
    /// must win even through lifted mapped-call dispatch — prepared state
    /// is gated on Rc identity with the canonical stdlib registration
    /// (gnata-dx5.13).
    #[test]
    fn custom_override_of_prepared_builtin_wins_on_fast_path() {
        let fake_round: CustomFunc = Arc::new(|args: &[Value], _| {
            let n = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(n + 1000.0))
        });
        let env = new_custom_env(&[("round".into(), fake_round)]);
        let input = Value::from_json_str(r#"{"items": [{"x": 1.4}, {"x": 2.6}]}"#).unwrap();

        // Lifted path-step form and lifted $map form both resolve the
        // callee by name; pre-fix the prepared state ran stdlib $round.
        for src in ["items.$round(x)", "$map(items, function($v){$round($v.x)})"] {
            let expr = Expression::compile(src).unwrap();
            let result = expr.evaluate_with_env(&input, &env).unwrap();
            let expected = Value::from_json_str("[1001.4, 1002.6]").unwrap();
            assert!(
                result.deep_equal(&expected),
                "{src}: override lost to prepared state, got {result:?}"
            );
        }

        // The stdlib $round still takes its fast path in a plain env.
        let expr = Expression::compile("items.$round(x)").unwrap();
        let result = expr
            .evaluate(r#"{"items": [{"x": 1.4}, {"x": 2.6}]}"#)
            .unwrap();
        let expected = Value::from_json_str("[1, 3]").unwrap();
        assert!(result.deep_equal(&expected), "got {result:?}");
    }

    /// A custom function bound over a fast-path builtin name must beat the
    /// *top-level* function fast path too (jsntrs-6wr.4).
    ///
    /// `$sum(items)` classifies as `FastPath::Function`, whose implementation
    /// is picked from the name at compile time, before any environment
    /// exists. Every entry point that lets the caller supply bindings has to
    /// skip that class; pre-fix all three returned the stdlib sum (6).
    #[test]
    fn custom_override_wins_over_top_level_function_fast_path() {
        let fake_sum: CustomFunc = Arc::new(|_args: &[Value], _| Ok(Value::Number(999.0)));
        let json = r#"{"items": [1, 2, 3]}"#;
        let input = Value::from_json_str(json).unwrap();
        let expr = Expression::compile("$sum(items)").unwrap();
        assert!(
            expr.is_fast_path(),
            "$sum(path) must stay a fast path, or this test pins nothing"
        );

        let env = new_custom_env(&[("sum".into(), Arc::clone(&fake_sum))]);
        assert_eq!(
            expr.evaluate_with_env(&input, &env).unwrap().as_f64(),
            Some(999.0),
            "evaluate_with_env ignored the custom $sum"
        );

        assert_eq!(
            expr.evaluate_with_custom_funcs(json, &[("sum".into(), Arc::clone(&fake_sum))])
                .unwrap()
                .as_f64(),
            Some(999.0),
            "evaluate_with_custom_funcs ignored the custom $sum"
        );

        // A variable bound to a function shadows the builtin just as in
        // jsonata-js (`evaluate(data, {sum: () => 999})` → 999).
        let bound = Value::Function(Box::new(FunctionValue::Builtin(Rc::new(
            |_args: &[Value], _: &Value| Ok(Value::Number(999.0)),
        ))));
        assert_eq!(
            expr.evaluate_with_vars(json, &[("sum".into(), bound)])
                .unwrap()
                .as_f64(),
            Some(999.0),
            "evaluate_with_vars ignored the shadowing $sum binding"
        );

        // …and a non-function binding is an invocation error (T1006 in
        // jsonata-js), never a silent fast-path hit.
        let err = expr
            .evaluate_with_vars(json, &[("sum".into(), Value::Number(5.0))])
            .unwrap_err();
        assert_eq!(err.code, "T1006");

        // With no caller bindings the fast path still serves the stdlib $sum.
        assert_eq!(expr.evaluate(json).unwrap().as_f64(), Some(6.0));
        assert_eq!(expr.evaluate_value(&input).unwrap().as_f64(), Some(6.0));
        assert_eq!(
            expr.evaluate_bytes(json.as_bytes()).unwrap().as_f64(),
            Some(6.0)
        );
    }

    /// Pure-path and comparison fast paths read only the input data, so an
    /// env-carrying entry point keeps serving them from the fast path.
    #[test]
    fn binding_free_fast_paths_survive_a_custom_env() {
        let env = new_custom_env(&[]);
        let input = Value::from_json_str(r#"{"a": {"b": 42}, "n": "x"}"#).unwrap();
        for (src, expected) in [
            ("a.b", Value::Number(42.0)),
            ("n = \"x\"", Value::Bool(true)),
        ] {
            let expr = Expression::compile(src).unwrap();
            assert!(expr.is_fast_path(), "{src} should classify as a fast path");
            assert_eq!(expr.evaluate_with_env(&input, &env).unwrap(), expected);
        }
    }

    #[test]
    fn custom_func_multiple() {
        let add: CustomFunc = Arc::new(|args: &[Value], _focus: &Value| {
            let a = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            let b = args.get(1).and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(a + b))
        });
        let mul: CustomFunc = Arc::new(|args: &[Value], _focus: &Value| {
            let a = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            let b = args.get(1).and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(a * b))
        });
        let expr = Expression::compile("$mul($add(2, 3), 4)").unwrap();
        let result = expr
            .evaluate_with_custom_funcs("", &[("add".into(), add), ("mul".into(), mul)])
            .unwrap();
        assert_eq!(result.as_f64(), Some(20.0));
    }

    #[test]
    fn custom_func_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CustomFunc>();
    }

    /// A recursive binding must release its captured input when the
    /// function stops being reachable.
    #[test]
    fn recursive_lambda_does_not_leak_the_input() {
        let expr = Expression::compile("($f := function($n){$n < 2 ? 1 : $n * $f($n - 1)}; $f(5))")
            .unwrap();
        let input = Value::from_json_str(r#"{"a": [1, 2, 3]}"#).unwrap();
        let Value::Object(obj) = &input else {
            panic!("expected object input")
        };
        let base = Rc::strong_count(obj);
        assert_eq!(expr.evaluate_value(&input).unwrap().as_f64(), Some(120.0));
        assert_eq!(
            Rc::strong_count(obj),
            base,
            "evaluation leaked the env chain holding the input"
        );
    }

    #[test]
    fn retained_callables_keep_captures_and_release_them_on_drop() {
        for (source, call, expected) in [
            (
                "($offset := 2; {'fn': [function($n){$offset + $n}]})",
                "$saved.fn[0](40)",
                "42",
            ),
            (
                "($sum_to := function($n,$total){$n = 0 ? $total : $sum_to($n - 1,$total + 1)}; $sum_to)",
                "$saved(2000,0)",
                "2000",
            ),
            (
                "($offset := 2; |$|{'x': x + $offset}|)",
                "$saved({'x':40})",
                r#"{"x":42}"#,
            ),
            (
                "($offset := 2; $apply := function($f,$n){$f($n)}; $apply(function($n){$n + $offset},?))",
                "$saved(40)",
                "42",
            ),
            (
                "($offset := 2; function($n){$n + $offset} ~> function($n){$n * 2})",
                "$saved(19)",
                "42",
            ),
        ] {
            let input = Value::from_json_str(r#"{"kept":true}"#).unwrap();
            let Value::Object(input_rc) = &input else {
                unreachable!()
            };
            let result = Expression::compile(source)
                .unwrap()
                .evaluate_value(&input)
                .unwrap();
            assert!(Rc::strong_count(input_rc) > 1, "{source}");
            let retained = result.clone();
            drop(result);
            assert_eq!(
                Expression::compile(call)
                    .unwrap()
                    .evaluate_with_vars("", &[("saved".into(), retained)])
                    .unwrap()
                    .to_json_string(),
                expected,
                "{source}",
            );
            assert_eq!(Rc::strong_count(input_rc), 1, "{source}");
        }
    }

    #[test]
    fn unreachable_callable_cycles_release_inputs_on_success_and_error() {
        for source in [
            "($f := ($unused := 0; function(){2}); $f())",
            "($f := $eval('function(){2}'); $f())",
            "($t := |$|{'x': 2}|; $t($))",
            "($add := $sum(?); $add([2]))",
            "($f := {'fn': [function(){2}]}; $f.fn[0]())",
            "($f := function($x){$x} ~> $number; $f('2'))",
        ] {
            let input = Value::from_json_str(r#"{"x":1}"#).unwrap();
            let Value::Object(input_rc) = &input else {
                unreachable!()
            };
            for (suffix, success) in [("", true), ("; $error('stop')", false)] {
                let source = format!("({source}{suffix})");
                let result = Expression::compile(&source).unwrap().evaluate_value(&input);
                assert_eq!(result.is_ok(), success, "{source} -> {result:?}");
                drop(result);
                assert_eq!(Rc::strong_count(input_rc), 1, "{source}");
            }
        }
    }

    #[test]
    fn custom_callback_can_retain_a_function_from_an_evaluation_that_errors() {
        use std::cell::RefCell;

        thread_local! {
            static SAVED: RefCell<Option<Value>> = const { RefCell::new(None) };
        }
        let save: CustomFunc = Arc::new(|args, _| {
            SAVED.with_borrow_mut(|saved| *saved = args.first().cloned());
            Ok(Value::Undefined)
        });
        let env = new_custom_env(&[("save".into(), save)]);
        let input = Value::from_json_str(r#"{"x":2}"#).unwrap();
        let Value::Object(input_rc) = &input else {
            unreachable!()
        };
        let error = Expression::compile(
            "($f := function($n){$$.x + $n}; $save({'fn':[$f]}); $error('stop'))",
        )
        .unwrap()
        .evaluate_with_env(&input, &env);
        assert!(error.is_err());
        let saved = SAVED.with_borrow_mut(Option::take).unwrap();
        let result = Expression::compile("$saved.fn[0](40)")
            .unwrap()
            .evaluate_with_vars("", &[("saved".into(), saved)])
            .unwrap();
        assert_eq!(result, Value::Number(42.0));
        assert_eq!(Rc::strong_count(input_rc), 1);
    }

    #[test]
    fn reentrant_evaluation_keeps_cross_run_capture_edges_alive() {
        let reenter: CustomFunc = Arc::new(|args, _| {
            Expression::compile("function($n){$older($n)}")?
                .evaluate_with_vars("", &[("older".into(), args[0].clone())])
        });
        let env = new_custom_env(&[("reenter".into(), reenter)]);
        let input = Value::from_json_str(r#"{"x":2}"#).unwrap();
        let Value::Object(input_rc) = &input else {
            unreachable!()
        };
        let saved = Expression::compile("($f := function($n){$$.x + $n}; $f := $reenter($f); $f)")
            .unwrap()
            .evaluate_with_env(&input, &env)
            .unwrap();
        let result = Expression::compile("$saved(40)")
            .unwrap()
            .evaluate_with_vars("", &[("saved".into(), saved)])
            .unwrap();
        assert_eq!(result, Value::Number(42.0));
        assert_eq!(Rc::strong_count(input_rc), 1);
    }

    #[test]
    fn rebound_functions_use_the_current_evaluations_limits() {
        let mut env = Environment::new();
        crate::stdlib::register_all(&mut env);
        let env = Rc::new(env);
        let define = |name, source| {
            let function = Expression::compile(source)
                .unwrap()
                .evaluate_with_env(&Value::Undefined, &env)
                .unwrap();
            env.bind(name, function);
        };
        define("a", "function($n){$n = 0 ? 0 : 1 + $b($n - 1)}");
        define("b", "function($n){$n = 0 ? 0 : 1 + $a($n - 1)}");
        let expression = Expression::compile("$a($)").unwrap();
        assert_eq!(
            expression
                .evaluate_with_env(&Value::Number(92.0), &env)
                .unwrap(),
            Value::Number(92.0),
        );
        let error = expression
            .evaluate_with_env(&Value::Number(200.0), &env)
            .unwrap_err();
        assert_eq!(error.code, "U1001");
    }

    #[test]
    fn rebound_functions_ignore_cancellation_from_their_defining_evaluation() {
        use std::sync::atomic::Ordering;

        let cancelled = Arc::new(AtomicBool::new(false));
        let function = Expression::compile("function(){ $map([1,2], function($n){$n}) }")
            .unwrap()
            .evaluate_with_cancel("", Arc::clone(&cancelled))
            .unwrap();
        cancelled.store(true, Ordering::Relaxed);
        let result = Expression::compile("$callback()")
            .unwrap()
            .evaluate_with_vars("", &[("callback".into(), function)])
            .unwrap();
        assert_eq!(result.to_json_string(), "[1,2]");
    }

    #[test]
    fn retained_function_in_a_shared_value_graph_preserves_container_aliasing() {
        let mut shared = Expression::compile("($n := 42; function(){$n})")
            .unwrap()
            .evaluate("")
            .unwrap();
        for _ in 0..64 {
            shared = Value::Array(vec![shared.clone(), shared].into());
        }
        let value = Expression::compile("$arg")
            .unwrap()
            .evaluate_with_vars("", &[("arg".into(), shared)])
            .unwrap();
        let mut current = &value;
        for _ in 0..63 {
            let [Value::Array(left), Value::Array(right)] = current.as_array().unwrap() else {
                unreachable!()
            };
            assert!(Rc::ptr_eq(left, right));
            current = &current.as_array().unwrap()[0];
        }
        let function = current.as_array().unwrap()[0].clone();
        drop(value);
        assert_eq!(
            Expression::compile("$callback()")
                .unwrap()
                .evaluate_with_vars("", &[("callback".into(), function)])
                .unwrap(),
            Value::Number(42.0),
        );
    }

    #[test]
    fn cancel_stops_evaluation() {
        use std::sync::atomic::AtomicBool;
        let cancel = Arc::new(AtomicBool::new(true));
        let expr = Expression::compile("$reduce([1,2,3], function($a,$b){$a+$b}, 0)").unwrap();
        let err = expr.evaluate_with_cancel("", cancel).unwrap_err();
        assert_eq!(err.code, "D3001");
    }

    /// Function-free fast loops (lifted $map/$reduce, predicate filters,
    /// auto-map steps) poll the cancellation flag at loop boundaries —
    /// they used to run to completion uncancellable (gnata-dx5.11).
    #[test]
    fn cancel_stops_function_free_loops() {
        use std::sync::atomic::AtomicBool;
        let data = r#"{"items": [{"a": 1}, {"a": 2}, {"a": 3}]}"#;
        for src in [
            "$map(items, function($v){$v.a})",
            "$filter(items, function($v){$v.a > 1})",
            "$reduce(items, function($p,$c){$p + $c.a}, 0)",
            "items[a > 0]",
            "items.(a + 1)",
        ] {
            let cancel = Arc::new(AtomicBool::new(true));
            let expr = Expression::compile(src).unwrap();
            let err = expr
                .evaluate_with_cancel(data, cancel)
                .expect_err(&format!("{src} should observe cancellation"));
            assert_eq!(err.code, "D3001", "for {src}");
        }
    }

    #[test]
    fn cancel_not_set_works_normally() {
        use std::sync::atomic::AtomicBool;
        let cancel = Arc::new(AtomicBool::new(false));
        let expr = Expression::compile("1 + 2").unwrap();
        let result = expr.evaluate_with_cancel("", cancel).unwrap();
        assert_eq!(result.as_f64(), Some(3.0));
    }

    #[test]
    fn eval_with_vars_basic() {
        let expr = Expression::compile("$x + $y").unwrap();
        let result = expr
            .evaluate_with_vars(
                "",
                &[
                    ("x".into(), Value::Number(10.0)),
                    ("y".into(), Value::Number(32.0)),
                ],
            )
            .unwrap();
        assert_eq!(result.as_f64(), Some(42.0));
    }

    #[test]
    fn eval_with_vars_and_input() {
        let expr = Expression::compile("name & ' ' & $suffix").unwrap();
        let result = expr
            .evaluate_with_vars(
                r#"{"name":"Alice"}"#,
                &[("suffix".into(), Value::String("Smith".into()))],
            )
            .unwrap();
        assert_eq!(result.as_str(), Some("Alice Smith"));
    }

    #[test]
    fn eval_with_vars_uses_stdlib() {
        let expr = Expression::compile("$uppercase($greeting)").unwrap();
        let result = expr
            .evaluate_with_vars("", &[("greeting".into(), Value::String("hello".into()))])
            .unwrap();
        assert_eq!(result.as_str(), Some("HELLO"));
    }
}
