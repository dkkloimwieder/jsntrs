//! $eval function: dynamically evaluate JSONata expression strings.

use std::rc::Rc;
use std::sync::Arc;

use crate::error::{JsonataError, JsonataResult};
use crate::evaluator::Environment;
use crate::parser::{AstArena, Parser, process_ast};
use crate::value::Value;

/// How deep `$eval` may nest inside `$eval` before **D3121**.
///
/// Separate from the lambda call depth (`DEFAULT_MAX_CALL_DEPTH`, 100) and
/// far smaller, because each level here parses a fresh expression from a
/// string at run time: the guard is against a self-feeding `$eval`, not
/// against ordinary recursion. `Environment::incr_eval_depth` counts on the
/// same shared call-counter struct the parent evaluation uses
/// (INV-EVAL-COUNTER), so the depth is per evaluation, not per `$eval`.
const MAX_EVAL_DEPTH: u32 = 5;

pub fn fn_eval(
    args: &[Value],
    focus: &Value,
    env: &Rc<Environment>,
    _arena: &AstArena,
) -> JsonataResult {
    if args.is_empty() {
        return Err(JsonataError::new(
            "T0410",
            "$eval: requires at least 1 argument",
        ));
    }
    if args[0].is_undefined() {
        return Ok(Value::Undefined);
    }
    let expr: &str = match &args[0] {
        Value::String(s) => s,
        _ => {
            return Err(JsonataError::new(
                "T0410",
                "$eval: argument must be a string",
            ));
        }
    };

    env.incr_eval_depth(MAX_EVAL_DEPTH)?;

    let result = (|| -> JsonataResult {
        let (mut arena, root) = Parser::parse(expr)
            .map_err(|e| JsonataError::new("D3120", format!("$eval: invalid expression: {e}")))?;
        let root = process_ast(&mut arena, root)
            .map_err(|e| JsonataError::new("D3120", format!("$eval: invalid expression: {e}")))?;

        let ctx = if args.len() >= 2 && !args[1].is_undefined() {
            &args[1]
        } else {
            focus
        };

        // Only a child scope — the parent chain already provides the stdlib,
        // and re-registering here would shadow user overrides (Go creates a
        // bare child environment too).
        let child_env = Rc::new(env.subscope());
        crate::evaluator::eval_nested(&Arc::new(arena), root, ctx, &child_env).map_err(|e| {
            JsonataError::new(
                "D3121",
                format!("unable to evaluate expression: {}", e.message),
            )
        })
    })();

    env.decr_eval_depth();
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::expression::{CustomFunc, Expression};
    use crate::value::Value;

    // Go ground truth (2026-08-07): $eval("$string()") on input 5 => "5",
    // identical to top-level $string(). The old stdlib re-registration bound
    // a stricter "x-" signature locally and broke context substitution.
    #[test]
    fn eval_sees_same_stdlib_as_top_level() {
        let top = Expression::compile("$string()").unwrap();
        let nested = Expression::compile(r#"$eval("$string()")"#).unwrap();
        assert_eq!(top.evaluate("5").unwrap(), Value::String("5".into()));
        assert_eq!(nested.evaluate("5").unwrap(), Value::String("5".into()));
    }

    #[test]
    fn eval_sees_user_override_of_stdlib_name() {
        let shout: CustomFunc =
            Arc::new(|_args: &[Value], _focus: &Value| Ok(Value::String("overridden".into())));
        let expr = Expression::compile(r#"$eval("$uppercase('a')")"#).unwrap();
        let result = expr
            .evaluate_with_custom_funcs("{}", &[("uppercase".into(), shout)])
            .unwrap();
        assert_eq!(result, Value::String("overridden".into()));
    }

    #[test]
    fn eval_invokes_outer_lambda_in_its_defining_arena() {
        let expr = Expression::compile(
            "($factor := 2; $double := function($n){$n * $factor}; $eval('$double(21)'))",
        )
        .unwrap();
        assert_eq!(expr.evaluate("{}").unwrap(), Value::Number(42.0));
    }

    #[test]
    fn eval_returns_callable_lambdas() {
        for src in [
            "$eval('($offset := 2; function($n){$n + $offset})')(40)",
            "(function($f){$f(21)})($eval('function($n){$n * 2}'))",
            "$map([21], $eval('function($n){$n * 2}'))",
            r#"$map([{"n": 42}], $eval('function($row){$row.n}'))"#,
            r#"$map([{"n": -42}], $eval('function($row){$abs($row.n)}'))"#,
        ] {
            let expr = Expression::compile(src).unwrap();
            assert_eq!(expr.evaluate("{}").unwrap(), Value::Number(42.0), "{src}");
        }
    }

    #[test]
    fn eval_returns_callable_transforms() {
        let expr = Expression::compile(
            r#"($label := "changed";
                $eval('|item|{"label": $label}|')({"item": {"label": "old"}}))"#,
        )
        .unwrap();
        let expected = Value::from_json_str(r#"{"item":{"label":"changed"}}"#).unwrap();
        assert_eq!(expr.evaluate("{}").unwrap(), expected);
    }
}
