//! Streaming evaluator for multiple compiled expressions.
//!
//! Each stream can reuse one evaluator on its own thread.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::error::{JsonataError, JsonataResult};
use crate::expression::{CustomFunc, Expression};
use crate::value::Value;

/// Telemetry hook for [`StreamEvaluator`].
pub trait MetricsHook {
    /// Called for each evaluated slot, including the first error in a batch.
    /// `fast_path` is true when the top-level fast path produced the result.
    /// Removed and out-of-range slots produce no event.
    fn on_eval(
        &self,
        expr_index: usize,
        fast_path: bool,
        duration: Duration,
        err: Option<&JsonataError>,
    );
}

/// Slot counts returned by [`StreamEvaluator::stats`].
///
/// Not cache statistics: the port has no cache to report on. The Go
/// `StreamEvaluator` carried one; this one holds compiled expressions in a
/// slot vector and `expressions` is that vector's length.
#[derive(Debug, Clone, Default)]
pub struct StreamStats {
    /// Number of expression slots (including removed).
    pub expressions: usize,
}

/// Evaluator for multiple compiled expressions against a single JSON stream.
///
/// Designed for single-threaded use: one evaluator per JSON source, pinned to
/// one thread/core. For multiple streams, create separate evaluators.
///
/// Go equivalent: `StreamEvaluator` in `stream.go`.
pub struct StreamEvaluator {
    exprs: Vec<Option<Expression>>,
    metrics: Option<Box<dyn MetricsHook>>,
    custom_funcs: Vec<(String, CustomFunc)>,
}

impl std::fmt::Debug for StreamEvaluator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamEvaluator")
            .field("expressions", &self.exprs.len())
            .field(
                "custom_funcs",
                &self.custom_funcs.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            )
            .field("metrics", &self.metrics.is_some())
            .finish()
    }
}

impl StreamEvaluator {
    /// Create a new evaluator with the given compiled expressions.
    pub fn new(expressions: Vec<Expression>) -> Self {
        let exprs = expressions.into_iter().map(Some).collect();
        Self {
            exprs,
            metrics: None,
            custom_funcs: Vec::new(),
        }
    }

    /// Register user-defined functions that extend the standard JSONata library.
    ///
    /// Functions are stored at construction time. During evaluation, a shared
    /// environment is created once per `eval_many` call (not per expression);
    /// each expression still evaluates in its own child scope, so top-level
    /// variable bindings never leak between batch expressions.
    /// Function names should not include the leading `$`.
    #[must_use]
    pub fn with_custom_functions(mut self, fns: Vec<(String, CustomFunc)>) -> Self {
        self.custom_funcs = fns;
        self
    }

    /// Attach a metrics hook for evaluation telemetry.
    #[must_use]
    pub fn with_metrics(mut self, hook: Box<dyn MetricsHook>) -> Self {
        self.metrics = Some(hook);
        self
    }

    /// Add a compiled expression and return its stable index.
    pub fn add(&mut self, expr: Expression) -> usize {
        let idx = self.exprs.len();
        self.exprs.push(Some(expr));
        idx
    }

    /// Compile a JSONata expression string, add it, and return its stable index.
    ///
    /// # Errors
    /// Returns parse or AST processing errors.
    pub fn compile(&mut self, src: &str) -> Result<usize, JsonataError> {
        let expr = Expression::compile(src)?;
        Ok(self.add(expr))
    }

    /// Replace the expression at the given index.
    ///
    /// # Errors
    /// Returns an error if the index is out of range.
    pub fn replace(&mut self, idx: usize, expr: Expression) -> Result<(), JsonataError> {
        if idx >= self.exprs.len() {
            return Err(JsonataError::new(
                "D0000",
                format!(
                    "expression index {idx} out of range [0, {})",
                    self.exprs.len()
                ),
            ));
        }
        self.exprs[idx] = Some(expr);
        Ok(())
    }

    /// Clear the expression at the given index. Adding a new expression appends a slot.
    /// [`Self::replace`] can restore a cleared slot.
    ///
    /// # Errors
    /// Returns an error if the index is out of range.
    pub fn remove(&mut self, idx: usize) -> Result<(), JsonataError> {
        if idx >= self.exprs.len() {
            return Err(JsonataError::new(
                "D0000",
                format!(
                    "expression index {idx} out of range [0, {})",
                    self.exprs.len()
                ),
            ));
        }
        self.exprs[idx] = None;
        Ok(())
    }

    /// Clear all slots. The next expression gets index zero.
    pub fn reset(&mut self) {
        self.exprs.clear();
    }

    /// Number of expression slots (including removed).
    pub fn len(&self) -> usize {
        self.exprs.len()
    }

    /// Returns true if there are no slots. Removing an expression keeps its slot.
    pub fn is_empty(&self) -> bool {
        self.exprs.is_empty()
    }

    /// Evaluate multiple expressions against one input.
    ///
    /// Returns `results[i]` for each `expr_indices[i]`. Removed or out-of-range
    /// indices produce `None`. Undefined results also produce `None`.
    ///
    /// # Errors
    /// Returns the first evaluation error encountered (short-circuits).
    pub fn eval_many(
        &self,
        input: &Value,
        expr_indices: &[usize],
    ) -> Result<Vec<Option<Value>>, JsonataError> {
        self.eval_many_inner(input, expr_indices, None)
    }

    /// Evaluate the selected expressions on a JSON document supplied as bytes.
    ///
    /// Field paths and scalar comparisons share one JSON tape. A batch that
    /// includes a general expression shares a parsed [`Value`]. Results and
    /// metrics follow [`Self::eval_many`]. Empty input and the exact bytes
    /// `null` denote absent input, as in [`Expression::evaluate_bytes`].
    /// An empty selection returns immediately, without parsing the document.
    ///
    /// # Examples
    ///
    /// ```
    /// use jsntrs::{StreamEvaluator, Value};
    ///
    /// let mut stream = StreamEvaluator::new(Vec::new());
    /// let name = stream.compile("user.name")?;
    /// let adult = stream.compile("user.age = 21")?;
    /// let results = stream.eval_many_bytes(br#"{"user":{"name":"Ada","age":21}}"#, &[name, adult])?;
    /// assert_eq!(results[0].as_ref().and_then(Value::as_str), Some("Ada"));
    /// assert_eq!(results[1], Some(Value::Bool(true)));
    /// # Ok::<(), jsntrs::JsonataError>(())
    /// ```
    ///
    /// # Errors
    /// Invalid input returns `D0000` before any expression runs.
    /// Evaluation stops at the first expression error.
    pub fn eval_many_bytes(
        &self,
        bytes: &[u8],
        expr_indices: &[usize],
    ) -> JsonataResult<Vec<Option<Value>>> {
        if expr_indices.is_empty() {
            return Ok(Vec::new());
        }
        if Expression::input_is_absent(bytes) {
            return self.eval_many(&Value::Undefined, expr_indices);
        }

        let all_tape_paths = expr_indices
            .iter()
            .filter_map(|&idx| self.exprs.get(idx)?.as_ref())
            .all(|expr| expr.fast_path_info().tape_path().is_some());
        if all_tape_paths {
            let mut buf = bytes.to_vec();
            if let Ok(tape) = simd_json::to_tape(&mut buf) {
                let root = tape.as_value();
                let mut input = None;
                return self.eval_slots(expr_indices, |expr| {
                    if let Some(value) = expr
                        .fast_path_info()
                        .tape_path()
                        .and_then(|path| path.eval(root))
                    {
                        return Ok((value, true));
                    }
                    // An array-valued comparison needs ordinary evaluation. These
                    // plans contain no function or variable references.
                    let value = input.get_or_insert_with(|| crate::fast_path::tape_to_value(root));
                    expr.evaluate_in_environment(value, None)
                });
            }
        }

        self.eval_many(&Expression::parse_input_bytes(bytes)?, expr_indices)
    }

    /// Evaluate multiple expressions with a cancellation token.
    ///
    /// # Errors
    /// Returns `D3001` if cancelled, or the first evaluation error.
    pub fn eval_many_with_cancel(
        &self,
        input: &Value,
        expr_indices: &[usize],
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<Option<Value>>, JsonataError> {
        self.eval_many_inner(input, expr_indices, Some(cancel))
    }

    fn eval_many_inner(
        &self,
        input: &Value,
        expr_indices: &[usize],
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Vec<Option<Value>>, JsonataError> {
        if expr_indices.is_empty() {
            return Ok(Vec::new());
        }

        // Build shared env once per call if custom functions or cancel are set.
        let needs_env = !self.custom_funcs.is_empty() || cancel.is_some();
        let custom_env = if needs_env {
            let mut env =
                crate::evaluator::Environment::new_eval_child(&crate::stdlib::cached_root_env());
            if let Some(cancel) = cancel {
                env.set_cancel(cancel);
            }
            crate::expression::bind_custom_functions(&env, &self.custom_funcs);
            Some(std::rc::Rc::new(env))
        } else {
            None
        };

        self.eval_slots(expr_indices, |expr| {
            expr.evaluate_in_environment(input, custom_env.as_deref())
        })
    }

    fn eval_slots(
        &self,
        expr_indices: &[usize],
        mut evaluate: impl FnMut(&Expression) -> JsonataResult<(Value, bool)>,
    ) -> JsonataResult<Vec<Option<Value>>> {
        let mut results = Vec::with_capacity(expr_indices.len());

        for &idx in expr_indices {
            let Some(Some(expr)) = self.exprs.get(idx) else {
                results.push(None);
                continue;
            };

            let start = self.metrics.as_ref().map(|_| Instant::now());
            match evaluate(expr) {
                Ok((val, fast_path)) => {
                    if let (Some(hook), Some(start)) = (&self.metrics, start) {
                        hook.on_eval(idx, fast_path, start.elapsed(), None);
                    }
                    results.push(if val.is_undefined() { None } else { Some(val) });
                }
                Err(e) => {
                    if let (Some(hook), Some(start)) = (&self.metrics, start) {
                        hook.on_eval(idx, false, start.elapsed(), Some(&e));
                    }
                    return Err(e);
                }
            }
        }
        Ok(results)
    }

    /// Evaluate a single expression against input data.
    ///
    /// # Errors
    /// Returns evaluation errors, or `Value::Undefined` for removed/out-of-range indices.
    pub fn eval_one(&self, input: &Value, expr_index: usize) -> JsonataResult {
        let results = self.eval_many(input, &[expr_index])?;
        Ok(results
            .into_iter()
            .next()
            .flatten()
            .unwrap_or(Value::Undefined))
    }

    /// Evaluate a single expression with cancellation support.
    ///
    /// # Errors
    /// Returns `D3001` if cancelled, or other evaluation errors.
    pub fn eval_one_with_cancel(
        &self,
        input: &Value,
        expr_index: usize,
        cancel: Arc<AtomicBool>,
    ) -> JsonataResult {
        let results = self.eval_many_with_cancel(input, &[expr_index], cancel)?;
        Ok(results
            .into_iter()
            .next()
            .flatten()
            .unwrap_or(Value::Undefined))
    }

    /// Returns the expression slot count, including cleared slots.
    pub fn stats(&self) -> StreamStats {
        StreamStats {
            expressions: self.exprs.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_report_the_path_that_produced_each_result() {
        use std::cell::RefCell;
        use std::rc::Rc;

        type Events = Vec<(usize, bool, Option<&'static str>)>;
        struct Recorder(Rc<RefCell<Events>>);
        impl MetricsHook for Recorder {
            fn on_eval(&self, idx: usize, fast: bool, _: Duration, err: Option<&JsonataError>) {
                self.0.borrow_mut().push((idx, fast, err.map(|e| e.code)));
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut stream =
            StreamEvaluator::new(Vec::new()).with_metrics(Box::new(Recorder(Rc::clone(&events))));
        let items = stream.compile("items").unwrap();
        let sum = stream.compile("$sum(items)").unwrap();
        let fail = stream.compile("$error('stop')").unwrap();
        let input = Value::from_json_str(r#"{"items":[1,2]}"#).unwrap();
        assert_eq!(stream.eval_one(&input, sum).unwrap(), Value::Number(3.0));

        let stream = stream.with_custom_functions(vec![(
            "sum".into(),
            Arc::new(|_, _| Ok(Value::Number(42.0))),
        )]);
        assert_eq!(stream.eval_one(&input, sum).unwrap(), Value::Number(42.0));
        let error = stream
            .eval_many(&input, &[usize::MAX, items, fail, sum])
            .unwrap_err();
        assert_eq!(
            *events.borrow(),
            [
                (sum, true, None),
                (sum, false, None),
                (items, true, None),
                (fail, false, Some(error.code)),
            ]
        );
        events.borrow_mut().clear();
        let bytes = br#"{"items":[1,2]}"#;
        let cmp = Expression::compile("items = 1").unwrap();
        let mut stream = stream;
        let cmp = stream.add(cmp);
        stream
            .eval_many_bytes(bytes, &[items, cmp, usize::MAX, items])
            .unwrap();
        assert_eq!(
            *events.borrow(),
            [(items, true, None), (cmp, false, None), (items, true, None)]
        );
        events.borrow_mut().clear();
        stream
            .eval_many_bytes(bytes, &[sum, fail, items])
            .unwrap_err();
        assert_eq!(
            *events.borrow(),
            [(sum, false, None), (fail, false, Some(error.code))]
        );
        events.borrow_mut().clear();
        stream.eval_many_bytes(b"{", &[items]).unwrap_err();
        assert!(events.borrow().is_empty());
    }

    #[test]
    fn bytes_batch_preserves_projection_comparison_and_slot_semantics() {
        let mut stream = StreamEvaluator::new(Vec::new());
        let field = stream.compile("a.b").unwrap();
        let cmp = stream.compile("a.b = 1").unwrap();
        let missing = stream.compile("missing").unwrap();
        let removed = stream.compile("42").unwrap();
        stream.remove(removed).unwrap();
        let slots = [cmp, field, missing, usize::MAX, removed, cmp];
        for doc in [
            r#"{"a":{"b":2,"\u0062":1}}"#,
            r#"{"a":[{"b":[1]}]}"#,
            r#"{"a":{"b":[1]}}"#,
            r#"{"a":{"b":1e400}}"#,
            r#"{"a":{"b":[]}}"#,
            r#"{"a":{"b":null}}"#,
        ] {
            let value = Value::from_json_str(doc).unwrap();
            assert_eq!(
                stream.eval_many_bytes(doc.as_bytes(), &slots).unwrap(),
                stream.eval_many(&value, &slots).unwrap(),
                "{doc}"
            );
        }
        for bytes in [b"{" as &[u8], &[0xff]] {
            let err = stream.eval_many_bytes(bytes, &slots).unwrap_err();
            let single = stream.exprs[field]
                .as_ref()
                .unwrap()
                .evaluate_bytes(bytes)
                .unwrap_err();
            assert_eq!((err.code, err.message), (single.code, single.message));
            assert_eq!(stream.eval_many_bytes(bytes, &[]).unwrap(), Vec::new());
        }
    }

    #[test]
    fn bytes_batch_obeys_absent_input_and_isolates_custom_calls() {
        let mut stream = StreamEvaluator::new(Vec::new()).with_custom_functions(vec![(
            "sum".into(),
            Arc::new(|_, _| Ok(Value::Number(17.0))),
        )]);
        let defined = stream.compile("$exists($)").unwrap();
        for (bytes, expected) in [(b"" as &[u8], false), (b"null", false), (b" null ", true)] {
            assert_eq!(
                stream.eval_many_bytes(bytes, &[defined]).unwrap(),
                [Some(Value::Bool(expected))]
            );
        }
        let path = stream.compile("a").unwrap();
        let sum = stream.compile("$sum(a)").unwrap();
        let assign = stream.compile("($x := 1)").unwrap();
        let read = stream.compile("$x").unwrap();
        let slots = [path, sum, assign, read];
        let input = br#"{"a":3}"#;
        assert_eq!(
            stream.eval_many_bytes(input, &slots).unwrap(),
            [
                Some(Value::Number(3.0)),
                Some(Value::Number(17.0)),
                Some(Value::Number(1.0)),
                None,
            ]
        );
    }

    #[test]
    fn compile_and_eval_one() {
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se.compile("Account.Name").unwrap();
        let input =
            crate::value::Value::from_json_str(r#"{"Account": {"Name": "Firefly"}}"#).unwrap();
        let result = se.eval_one(&input, idx).unwrap();
        assert_eq!(result, Value::String("Firefly".into()));
    }

    #[test]
    fn eval_many_returns_results_per_index() {
        let mut se = StreamEvaluator::new(Vec::new());
        let i0 = se.compile("Account.Name").unwrap();
        let i1 = se.compile("Account.Order[0].OrderID").unwrap();
        let input = crate::value::Value::from_json_str(
            r#"{"Account": {"Name": "Firefly", "Order": [{"OrderID": "order103"}]}}"#,
        )
        .unwrap();
        let results = se.eval_many(&input, &[i0, i1]).unwrap();
        assert_eq!(results[0], Some(Value::String("Firefly".into())));
        assert_eq!(results[1], Some(Value::String("order103".into())));
    }

    /// Top-level `:=` in one batch expression must not be visible to the
    /// next, on both the plain path and the shared custom-env path, and
    /// `$$` must still resolve to the current input (gnata-eci.6).
    #[test]
    fn eval_many_isolates_bindings_between_expressions() {
        let input = crate::value::Value::from_json_str(r#"{"a": 1}"#).unwrap();

        // Plain path: evaluate_value builds a fresh env per expression.
        let mut se = StreamEvaluator::new(Vec::new());
        let i0 = se.compile("$x := 42").unwrap();
        let i1 = se.compile("$x").unwrap();
        let i2 = se.compile("$$.a").unwrap();
        let results = se.eval_many(&input, &[i0, i1, i2]).unwrap();
        assert_eq!(results[0], Some(Value::Number(42.0)));
        assert_eq!(results[1], None, ":= leaked across batch expressions");
        assert_eq!(results[2], Some(Value::Number(1.0)));

        // Custom-func path: expressions share one batch env; each eval
        // must get its own child scope (via evaluate_with_env).
        let double: crate::expression::CustomFunc = Arc::new(|args, _| {
            let n = args
                .first()
                .and_then(Value::as_f64)
                .ok_or_else(|| JsonataError::new("T0410", "number required"))?;
            Ok(Value::Number(n * 2.0))
        });
        let mut se = StreamEvaluator::new(Vec::new())
            .with_custom_functions(vec![("double".to_string(), double)]);
        let i0 = se.compile("$x := $double(21)").unwrap();
        let i1 = se.compile("$x").unwrap();
        let i2 = se.compile("$$.a").unwrap();
        let results = se.eval_many(&input, &[i0, i1, i2]).unwrap();
        assert_eq!(results[0], Some(Value::Number(42.0)));
        assert_eq!(
            results[1], None,
            ":= leaked across batch expressions (custom env)"
        );
        assert_eq!(results[2], Some(Value::Number(1.0)));
    }

    #[test]
    fn debug_summarizes_without_dumping_expressions() {
        let mut se = StreamEvaluator::new(Vec::new());
        se.compile("1+1").unwrap();
        let dbg = format!("{se:?}");
        assert!(dbg.contains("StreamEvaluator"));
        assert!(dbg.contains("expressions: 1"));
    }

    #[test]
    fn remove_produces_none() {
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se.compile("1+1").unwrap();
        se.remove(idx).unwrap();
        let input = Value::Undefined;
        let results = se.eval_many(&input, &[idx]).unwrap();
        assert_eq!(results[0], None);
    }

    #[test]
    fn replace_updates_expression() {
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se.compile("1+1").unwrap();
        let input = Value::Undefined;
        assert_eq!(se.eval_one(&input, idx).unwrap(), Value::Number(2.0));

        let new_expr = Expression::compile("2+2").unwrap();
        se.replace(idx, new_expr).unwrap();
        assert_eq!(se.eval_one(&input, idx).unwrap(), Value::Number(4.0));
    }

    #[test]
    fn reset_clears_all() {
        let mut se = StreamEvaluator::new(Vec::new());
        se.compile("1").unwrap();
        se.compile("2").unwrap();
        assert_eq!(se.len(), 2);
        se.reset();
        assert_eq!(se.len(), 0);
    }

    #[test]
    fn out_of_range_produces_none() {
        let se = StreamEvaluator::new(Vec::new());
        let results = se.eval_many(&Value::Undefined, &[999]).unwrap();
        assert_eq!(results[0], None);
    }

    // ── Ported from Go stream_test.go ────────────────────────────────

    const STREAM_TEST_DATA: &str = r#"{
        "data": {"action": "grant-access", "user_type": 2},
        "metadata": {"is_admin": true}
    }"#;

    fn test_input() -> Value {
        Value::from_json_str(STREAM_TEST_DATA).unwrap()
    }

    #[test]
    fn compile_sequential_indices() {
        let mut se = StreamEvaluator::new(Vec::new());
        let exprs = [
            r#"data.action = "grant-access""#,
            "data.user_type = 2",
            "metadata.is_admin = true",
        ];
        for (i, src) in exprs.iter().enumerate() {
            let idx = se.compile(src).unwrap();
            assert_eq!(idx, i, "expr {i} should get index {i}");
        }
        assert_eq!(se.len(), 3);

        let indices: Vec<usize> = (0..3).collect();
        let results = se.eval_many(&test_input(), &indices).unwrap();
        for (i, r) in results.iter().enumerate() {
            assert_eq!(r, &Some(Value::Bool(true)), "result[{i}]");
        }
    }

    #[test]
    fn add_precompiled_expressions() {
        let cases: &[(&str, Value)] = &[
            (r#"data.action = "grant-access""#, Value::Bool(true)),
            ("data.user_type = 2", Value::Bool(true)),
            ("metadata.is_admin = true", Value::Bool(true)),
            (r#"data.action != "other""#, Value::Bool(true)),
            ("data.user_type != 99", Value::Bool(true)),
            ("data.user_type", Value::Number(2.0)),
            ("data.user_type > 1", Value::Bool(true)),
            (
                "data.user_type = 2 and metadata.is_admin = true",
                Value::Bool(true),
            ),
        ];
        let input = test_input();
        for (expr, want) in cases {
            let compiled = Expression::compile(expr).unwrap();
            let mut se = StreamEvaluator::new(Vec::new());
            let idx = se.add(compiled);
            assert_eq!(idx, 0);
            let got = se.eval_one(&input, idx).unwrap();
            assert_eq!(&got, want, "expr: {expr}");
        }
    }

    #[test]
    fn mixed_fast_path_and_full_eval() {
        let mut se = StreamEvaluator::new(Vec::new());
        let i0 = se.compile("data.user_type = 2").unwrap(); // comparison fast path
        let i1 = se.compile("data.user_type > 1").unwrap(); // full eval
        let i2 = se.compile("data.user_type").unwrap(); // pure-path fast path

        let results = se.eval_many(&test_input(), &[i0, i1, i2]).unwrap();
        assert_eq!(results[0], Some(Value::Bool(true)));
        assert_eq!(results[1], Some(Value::Bool(true)));
        assert_eq!(results[2], Some(Value::Number(2.0)));
    }

    #[test]
    fn index_stability_after_adds() {
        let mut se = StreamEvaluator::new(Vec::new());
        let i0 = se.compile(r#"data.action = "grant-access""#).unwrap();
        let i1 = se.compile("data.user_type = 2").unwrap();

        for i in 0..100 {
            se.compile(&format!("data.user_type = {}", i + 1000))
                .unwrap();
        }
        assert_eq!(se.len(), 102);

        let results = se.eval_many(&test_input(), &[i0, i1]).unwrap();
        assert_eq!(results[0], Some(Value::Bool(true)));
        assert_eq!(results[1], Some(Value::Bool(true)));
    }

    #[test]
    fn replace_swaps_expression() {
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se.compile("data.action").unwrap();
        let input = test_input();

        let got = se.eval_one(&input, idx).unwrap();
        assert_eq!(got, Value::String("grant-access".into()));

        let new_expr = Expression::compile("data.user_type").unwrap();
        se.replace(idx, new_expr).unwrap();

        let got = se.eval_one(&input, idx).unwrap();
        assert_eq!(got, Value::Number(2.0));
    }

    #[test]
    fn remove_returns_none_keeps_others() {
        let mut se = StreamEvaluator::new(Vec::new());
        let i0 = se.compile(r#"data.action = "grant-access""#).unwrap();
        let i1 = se.compile("data.user_type = 2").unwrap();

        se.remove(i0).unwrap();

        let results = se.eval_many(&test_input(), &[i0, i1]).unwrap();
        assert_eq!(results[0], None, "removed expr should be None");
        assert_eq!(results[1], Some(Value::Bool(true)), "kept expr should work");
    }

    #[test]
    fn reset_allows_reuse() {
        let mut se = StreamEvaluator::new(Vec::new());
        se.compile("data.action").unwrap();
        se.compile("data.user_type").unwrap();
        assert_eq!(se.len(), 2);

        se.reset();
        assert_eq!(se.len(), 0);

        let idx = se.compile("metadata.is_admin").unwrap();
        assert_eq!(idx, 0);
    }

    // ── WithCustomFunctions tests ───────────────────────────────────

    #[test]
    fn custom_func_in_stream() {
        let double: CustomFunc = Arc::new(|args: &[Value], _| {
            let n = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(n * 2.0))
        });
        let mut se =
            StreamEvaluator::new(Vec::new()).with_custom_functions(vec![("double".into(), double)]);
        let idx = se.compile("$double(data.user_type)").unwrap();
        let result = se.eval_one(&test_input(), idx).unwrap();
        assert_eq!(result, Value::Number(4.0));
    }

    #[test]
    fn custom_func_with_stdlib_in_stream() {
        let greet: CustomFunc = Arc::new(|args: &[Value], _| {
            let name = args.first().and_then(Value::as_str).unwrap_or("?");
            Ok(Value::String(format!("hi {name}").into()))
        });
        let mut se =
            StreamEvaluator::new(Vec::new()).with_custom_functions(vec![("greet".into(), greet)]);
        let idx = se.compile("$uppercase($greet(data.action))").unwrap();
        let result = se.eval_one(&test_input(), idx).unwrap();
        assert_eq!(result, Value::String("HI GRANT-ACCESS".into()));
    }

    #[test]
    fn multiple_custom_funcs_in_stream() {
        let add: CustomFunc = Arc::new(|args: &[Value], _| {
            let a = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            let b = args.get(1).and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(a + b))
        });
        let mul: CustomFunc = Arc::new(|args: &[Value], _| {
            let a = args.first().and_then(Value::as_f64).unwrap_or(0.0);
            let b = args.get(1).and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Number(a * b))
        });
        let mut se = StreamEvaluator::new(Vec::new())
            .with_custom_functions(vec![("add".into(), add), ("mul".into(), mul)]);
        let i0 = se.compile("$add(data.user_type, 10)").unwrap();
        let i1 = se.compile("$mul(data.user_type, 3)").unwrap();
        let results = se.eval_many(&test_input(), &[i0, i1]).unwrap();
        assert_eq!(results[0], Some(Value::Number(12.0)));
        assert_eq!(results[1], Some(Value::Number(6.0)));
    }

    /// A registered custom function that shadows a builtin must win over the
    /// top-level function fast path, which resolves the name at compile time
    /// (jsntrs-6wr.4). The batch env reaches evaluation through
    /// `Expression::evaluate_with_env`, so the gate lives there.
    #[test]
    fn stream_custom_func_overrides_builtin_fast_path() {
        let fake_sum: CustomFunc = Arc::new(|_args: &[Value], _| Ok(Value::Number(999.0)));
        let input = Value::from_json_str(r#"{"items": [1, 2, 3]}"#).unwrap();

        let mut se =
            StreamEvaluator::new(Vec::new()).with_custom_functions(vec![("sum".into(), fake_sum)]);
        let idx = se.compile("$sum(items)").unwrap();
        assert_eq!(
            se.eval_one(&input, idx).unwrap(),
            Value::Number(999.0),
            "batch env ignored the custom $sum"
        );

        // Without custom functions the stdlib $sum keeps its fast path.
        let mut plain = StreamEvaluator::new(Vec::new());
        let idx = plain.compile("$sum(items)").unwrap();
        assert_eq!(plain.eval_one(&input, idx).unwrap(), Value::Number(6.0));
    }

    #[test]
    fn stream_no_custom_funcs_unchanged() {
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se.compile("data.user_type + 1").unwrap();
        let result = se.eval_one(&test_input(), idx).unwrap();
        assert_eq!(result, Value::Number(3.0));
    }

    // ── Cancellation tests ──────────────────────────────────────────

    #[test]
    fn expression_cancel_returns_d3001() {
        use std::sync::atomic::AtomicBool;
        let cancel = Arc::new(AtomicBool::new(true));
        let expr =
            crate::expression::Expression::compile("$reduce([1,2,3], function($a,$b){$a+$b}, 0)")
                .unwrap();
        let err = expr.evaluate_with_cancel("", cancel).unwrap_err();
        assert_eq!(err.code, "D3001");
    }

    #[test]
    fn stream_cancel_returns_d3001() {
        use std::sync::atomic::AtomicBool;
        let cancel = Arc::new(AtomicBool::new(true));
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se
            .compile("$reduce([1,2,3], function($a,$b){$a+$b}, 0)")
            .unwrap();
        let err = se
            .eval_many_with_cancel(&test_input(), &[idx], cancel)
            .unwrap_err();
        assert_eq!(err.code, "D3001");
    }

    #[test]
    fn stream_cancel_not_set_works_normally() {
        use std::sync::atomic::AtomicBool;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut se = StreamEvaluator::new(Vec::new());
        let idx = se.compile("data.user_type + 1").unwrap();
        let result = se.eval_one_with_cancel(&test_input(), idx, cancel).unwrap();
        assert_eq!(result, Value::Number(3.0));
    }
}
