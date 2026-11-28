//! Property-based tests using proptest.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use compact_str::CompactString;
use proptest::prelude::*;

use jsntrs::Expression;
use jsntrs::{ObjectMap, Value};

#[path = "support/observed_value.rs"]
mod observed_value;

use observed_value::same_data;

// ── Value strategy ──────────────────────────────────────────────────────────

/// Generate arbitrary JSON-representable Values (no Sequence/Function/TailCall).
fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        // Finite f64 only — NaN/Inf serialize to null, breaking roundtrip.
        //
        // -0.0 is deliberately *included*. It used to be filtered out with
        // no reason recorded, which silently disarmed the checked-in
        // regression seed (`Object({"A": Object({"A": Number(-0.0)})})`) in
        // proptests.proptest-regressions. jsntrs-p0v.5 settled the answer —
        // `to_json` writes -0 as `0`, matching ECMAScript's `String(-0)` and
        // `JSON.stringify(-0)` — so the seed passes now and the filter's
        // only remaining effect was to stop it from ever checking again.
        any::<f64>()
            .prop_filter("must be finite", |n| n.is_finite())
            .prop_map(Value::Number),
        "[a-zA-Z0-9_ ]{0,50}".prop_map(|s| Value::String(CompactString::from(s))),
    ];

    leaf.prop_recursive(
        3,  // max depth
        64, // max nodes
        4,  // items per collection
        |inner| {
            prop_oneof![
                // Arrays
                prop::collection::vec(inner.clone(), 0..5).prop_map(|v| Value::Array(Rc::from(v))),
                // Objects
                prop::collection::vec(("[a-zA-Z_][a-zA-Z0-9_]{0,10}", inner), 0..5,).prop_map(
                    |pairs| {
                        let mut map = ObjectMap::default();
                        for (k, v) in pairs {
                            map.insert(CompactString::from(k), v);
                        }
                        Value::Object(Rc::from(map))
                    }
                ),
            ]
        },
    )
}

// The eight engine invariants in CLAUDE.md, exercised at the public boundary.
proptest! {
    #[test]
    fn template_interpolation_matches_concatenation(input in arb_value()) {
        let expected = Expression::compile("'(' & $ & ')'").unwrap().evaluate_value(&input).unwrap();
        for template in ["«({$})»", "<<({$})>>"] {
            let result = Expression::compile(template).unwrap().evaluate_value(&input).unwrap();
            prop_assert_eq!(&result, &expected);
        }
    }

    #[test]
    fn inv_key_order_follows_first_occurrence(
        rows in prop::collection::vec(prop::option::of(prop::collection::vec("[abcé]{1,3}", 0..8)), 0..24)
    ) {
        let mut input = Vec::new();
        let mut expected = Vec::new();
        for row in rows {
            if let Some(keys) = row {
                let mut object = ObjectMap::default();
                for key in keys {
                    if !expected.contains(&key) {
                        expected.push(key.clone());
                    }
                    object.insert(key.into(), Value::Null);
                }
                input.push(Value::Object(Rc::new(object)));
            } else {
                input.push(Value::Null);
            }
        }

        let expr = Expression::compile("[$keys($)]").unwrap();
        let actual = expr.evaluate_value(&Value::Array(input.into())).unwrap();
        prop_assert_eq!(actual.to_json(), serde_json::json!(expected));
    }

    #[test]
    fn inv_eq_undef(value in arb_value(), has_left in any::<bool>(), has_right in any::<bool>()) {
        let mut fields = ObjectMap::default();
        if has_left {
            fields.insert("left".into(), value.clone());
        }
        if has_right {
            fields.insert("right".into(), value);
        }
        let result = Expression::compile("left = right").unwrap()
            .evaluate_value(&Value::Object(Rc::new(fields))).unwrap();
        prop_assert_eq!(result, Value::Bool(has_left && has_right));
    }

    #[test]
    fn inv_seq_collapse(items in prop::collection::vec(any::<i16>(), 0..8)) {
        let rows: Vec<_> = items.iter().map(|n| serde_json::json!({"n": n})).collect();
        let input = Value::from_json(serde_json::json!({"rows": rows}));
        let result = Expression::compile("rows.n").unwrap().evaluate_value(&input).unwrap();
        match items.as_slice() {
            [] => prop_assert!(result.is_undefined()),
            [n] => prop_assert_eq!(result, Value::Number(f64::from(*n))),
            _ => prop_assert_eq!(result.to_json(), serde_json::json!(items)),
        }
        let kept = Expression::compile("rows.n[]").unwrap().evaluate_value(&input).unwrap();
        if items.is_empty() {
            prop_assert!(kept.is_undefined());
        } else {
            prop_assert_eq!(kept.as_array().map(<[Value]>::len), Some(items.len()));
            prop_assert_eq!(kept.to_json(), serde_json::json!(items));
        }

        let constructed = Expression::compile("[rows.n]").unwrap().evaluate_value(&input).unwrap();
        prop_assert_eq!(constructed.as_array().map(<[Value]>::len), Some(items.len()));
        prop_assert_eq!(constructed.to_json(), serde_json::json!(items));
    }

    #[test]
    fn inv_path_automap(groups in prop::collection::vec(prop::collection::vec(any::<i16>(), 0..8), 0..8)) {
        let rows: Vec<Vec<_>> = groups.iter().map(|group| {
            group.iter().map(|n| serde_json::json!({"n": n})).collect()
        }).collect();
        let result = Expression::compile("[rows.n]").unwrap()
            .evaluate_value(&Value::from_json(serde_json::json!({"rows": rows}))).unwrap();
        let expected: Vec<_> = groups.into_iter().flatten().collect();
        prop_assert_eq!(result.to_json(), serde_json::json!(expected));
    }

    #[test]
    fn inv_num_tostring_round_trips(n in any::<f64>().prop_filter("JSON number", |n| n.is_finite())) {
        let rendered = Value::Number(n).to_json_string();
        let expected = if n == 0.0 { 0.0 } else { n };
        prop_assert_eq!(rendered.parse::<f64>().unwrap().to_bits(), expected.to_bits());
    }

    #[test]
    fn inv_num_round_ties_to_even(n in any::<i16>()) {
        let n = i32::from(n);
        let expected = n + n.rem_euclid(2);
        let input = Value::Number(f64::from(n) + 0.5);
        let result = Expression::compile("$round($)").unwrap().evaluate_value(&input).unwrap();
        prop_assert_eq!(result, Value::Number(f64::from(expected)));
    }

    #[test]
    fn inv_bool_coerce(s in prop_oneof![Just("0".to_owned()), Just("false".to_owned()), ".{0,32}"]) {
        let expected = Value::Bool(!s.is_empty());
        let result = Expression::compile("$boolean($)").unwrap()
            .evaluate_value(&Value::String(s.into())).unwrap();
        prop_assert_eq!(result, expected);
    }

    #[test]
    fn inv_sort_stable(keys in prop::collection::vec(prop::option::of(-2i8..3), 0..32)) {
        let rows: Vec<_> = keys.iter().enumerate().map(|(index, key)| match key {
            Some(key) => serde_json::json!({"k": key, "i": index}),
            None => serde_json::json!({"i": index}),
        }).collect();
        let mut order: Vec<_> = (0..keys.len()).collect();
        order.sort_by_key(|&i| (keys[i].is_none(), keys[i]));
        let result = Expression::compile("[rows^(k).i]").unwrap()
            .evaluate_value(&Value::from_json(serde_json::json!({"rows": rows}))).unwrap();
        prop_assert_eq!(result.to_json(), serde_json::json!(order));
    }

    #[test]
    fn inv_eval_counter(depth in 0u32..10) {
        let expr = Expression::compile(
            "($go := function($k){$k <= 0 ? 1 : $eval('$go($k - 1)')}; $go($))"
        ).unwrap();
        let result = expr.evaluate_value(&Value::Number(f64::from(depth)));
        if depth <= 5 {
            prop_assert_eq!(result.unwrap(), Value::Number(1.0));
        } else {
            let err = result.unwrap_err();
            prop_assert_eq!(err.code, "D3121");
            prop_assert!(err.message.ends_with("$eval: maximum nesting depth exceeded"));
        }
    }
}

#[test]
fn eval_shares_call_depth_with_parent() {
    let expr = Expression::compile(
        "($inner := function($n){$n = 0 ? 0 : 1 + $inner($n - 1)};
          $outer := function($n){$n = 0 ? 1 + $eval('$inner($steps)') : 1 + $outer($n - 1)};
          $steps := inner;
          $outer(outer))",
    )
    .unwrap();

    for input in [r#"{"outer":60,"inner":5}"#, r#"{"outer":5,"inner":60}"#] {
        assert_eq!(expr.evaluate(input).unwrap(), Value::Number(66.0));
    }
    let error = expr.evaluate(r#"{"outer":60,"inner":60}"#).unwrap_err();
    assert_eq!(error.code, "D3121");
    assert!(error.message.contains("evaluation exceeded stack depth"));
    assert_eq!(
        expr.evaluate(r#"{"outer":1,"inner":1}"#).unwrap(),
        Value::Number(3.0)
    );
}

// ── Property: Value JSON roundtrip ──────────────────────────────────────────

proptest! {
    #[test]
    fn value_json_roundtrip(val in arb_value()) {
        let json = val.to_json_string();
        let decoded = Value::from_json(serde_json::from_str(&json).unwrap());
        prop_assert!(same_data(&val, &decoded), "{val:?} encoded as {json} and decoded as {decoded:?}");
    }
}

// ── Property: deep_equal reflexivity ────────────────────────────────────────

proptest! {
    #[test]
    fn deep_equal_reflexive(val in arb_value()) {
        // deep_equal(undefined, undefined) is false by JSONata spec.
        if !val.is_undefined() {
            prop_assert!(val.deep_equal(&val), "deep_equal should be reflexive for {:?}", val);
        }
    }
}

// ── Property: deep_equal symmetry ───────────────────────────────────────────

proptest! {
    #[test]
    fn deep_equal_symmetric(a in arb_value(), b in arb_value()) {
        prop_assert_eq!(
            a.deep_equal(&b),
            b.deep_equal(&a),
            "deep_equal should be symmetric for {:?} and {:?}", a, b,
        );
    }
}

// ── Property: parse_signature never panics ──────────────────────────────────

proptest! {
    #[test]
    fn parse_signature_no_panic(s in "[ -~]{0,30}") {
        // Should return Ok or Err, never panic.
        let _ = jsntrs::parse_signature(&s);
    }
}

// ── Property: Parser::parse never panics ────────────────────────────────────

proptest! {
    #[test]
    fn parser_parse_no_panic(s in "[ -~]{0,50}") {
        let _ = jsntrs::Parser::parse(&s);
    }
}

// ── Property: every finite JSON value can be converted to a boolean ──────────

proptest! {
    #[test]
    fn to_boolean_accepts_finite_data(val in arb_value()) {
        let result = val.to_boolean();
        prop_assert!(result.is_ok(), "failed to coerce finite data {val:?}: {result:?}");
    }
}

// ── Property: to_boolean idempotent via Bool ────────────────────────────────

proptest! {
    #[test]
    fn to_boolean_idempotent(val in arb_value()) {
        // Coercion is fallible (D1001 on an infinity, jsntrs-p0v.25), so the
        // property only claims idempotence for values that do coerce.
        if let Ok(b) = val.to_boolean() {
            prop_assert_eq!(Value::Bool(b).to_boolean().unwrap(), b);
        }
    }
}

// ── Property: every finite JSON value can be converted to a string ───────────

proptest! {
    #[test]
    fn stringify_accepts_finite_data(val in arb_value()) {
        let result = val.stringify(false);
        prop_assert!(result.is_ok(), "failed to stringify finite data {val:?}: {result:?}");
    }
}

// ── Property: coerce_to_array always returns an array ───────────────────────

proptest! {
    #[test]
    fn coerce_to_array_returns_array(val in arb_value()) {
        let arr = val.coerce_to_array();
        // The array branch used to assert nothing at all, and the Undefined
        // branch was unreachable — `arb_value` never produces one.
        if let Some(original) = val.as_array() {
            prop_assert_eq!(arr.len(), original.len());
            prop_assert!(arr.iter().zip(original.iter()).all(|(a, b)| a.deep_equal(b)));
        } else {
            prop_assert_eq!(arr.len(), 1);
            prop_assert!(arr[0].deep_equal(&val));
        }
    }
}

/// The Undefined case `coerce_to_array_returns_array` cannot reach, since
/// `arb_value` only generates JSON-representable values.
///
/// It wraps, like any other non-array — the dead branch's comment claimed
/// "Undefined coerces to empty array", which was never true. Nothing
/// observes the difference: every caller (`$map`, `$filter`, `$reduce`,
/// `$sort`, `$single`) returns undefined for an undefined first argument
/// before it gets here, which is what the documentation asks for —
/// "if `array` is not specified, then the context value is used" and an
/// undefined input yields an undefined result.
#[test]
fn coerce_to_array_of_undefined_wraps_like_any_other_scalar() {
    let arr = Value::Undefined.coerce_to_array();
    assert_eq!(arr.len(), 1);
    assert!(arr[0].is_undefined());
    for expr in [
        "$map(nothing, function($v){$v})",
        "$filter(nothing, function($v){true})",
        "$reduce(nothing, function($a, $b){$a})",
        "$sort(nothing)",
        "$single(nothing)",
    ] {
        let out = Expression::compile(expr)
            .unwrap_or_else(|e| panic!("{expr} does not compile: {e}"))
            .evaluate("{}")
            .unwrap_or_else(|e| panic!("{expr} failed: {e}"));
        assert!(out.is_undefined(), "{expr} answered {out:?}");
    }
}

// ── Property: as_f64 returns Some only for Number and numeric strings ───────

proptest! {
    #[test]
    fn as_f64_for_numbers(n in any::<f64>().prop_filter("finite", |n| n.is_finite())) {
        let val = Value::Number(n);
        prop_assert_eq!(val.as_f64(), Some(n));
    }
}

// ── Property: type predicate exclusivity ────────────────────────────────────

proptest! {
    #[test]
    fn type_predicates_exclusive(val in arb_value()) {
        // Exactly one of the base type predicates should be true.
        let checks = [
            val.is_undefined(),
            val.is_null(),
            val.is_bool(),
            val.is_number(),
            val.is_string(),
            val.is_array(),
            val.is_object(),
        ];
        let true_count = checks.iter().filter(|&&x| x).count();
        prop_assert_eq!(true_count, 1, "Expected exactly 1 type predicate true for {:?}, got {}", val, true_count);
    }
}

// ── Property: Expression::compile + evaluate never panics ───────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]
    #[test]
    fn compile_eval_no_panic(expr in "[ -~]{0,40}") {
        if let Ok(compiled) = Expression::compile(&expr) {
            let _ = compiled.evaluate_value(&Value::Undefined);
            let _ = compiled.evaluate_value(&Value::Null);
            let _ = compiled.evaluate_value(&Value::Number(42.0));
            let _ = compiled.evaluate_value(&Value::String("hello".into()));
        }
    }
}

// ── Property: Expression::compile + evaluate with cancel never panics ───────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn compile_eval_with_cancel_no_panic(expr in "[ -~]{0,30}") {
        if let Ok(compiled) = Expression::compile(&expr) {
            let cancel = Arc::new(AtomicBool::new(false));
            let _ = compiled.evaluate_with_cancel("null", cancel);
        }
    }
}

// ── Property: compare_order is antisymmetric ────────────────────────────────

proptest! {
    #[test]
    fn compare_order_antisymmetric(a in arb_value(), b in arb_value()) {
        if let (Ok(ab), Ok(ba)) = (a.compare_order(&b), b.compare_order(&a)) {
            prop_assert_eq!(ab, -ba, "compare_order should be antisymmetric for {:?} and {:?}", a, b);
        }
    }
}

// ── Property: deep_equal consistent with to_json equality ───────────────────

proptest! {
    #[test]
    fn deep_equal_consistent_with_json(a in arb_value(), b in arb_value()) {
        // If two values produce the same JSON, they should be deep_equal
        // (except Undefined, which maps to null in JSON).
        if !a.is_undefined() && !b.is_undefined() && a.to_json() == b.to_json() {
            prop_assert!(a.deep_equal(&b), "same JSON but not deep_equal: {:?} vs {:?}", a, b);
        }
    }
}

// ── Property: Lexer never panics ────────────────────────────────────────────

proptest! {
    #[test]
    fn lexer_no_panic(s in "[ -~]{0,60}") {
        let mut lexer = jsntrs::Lexer::new(&s);
        let mut infix = false;
        for _ in 0..200 {
            match lexer.next(infix) {
                Ok(tok) => {
                    if tok.typ == jsntrs::TokenType::EOF {
                        break;
                    }
                    // Toggle infix based on token type.
                    infix = matches!(
                        tok.typ,
                        jsntrs::TokenType::Name
                            | jsntrs::TokenType::Number
                            | jsntrs::TokenType::String
                            | jsntrs::TokenType::Value
                            | jsntrs::TokenType::Variable
                            | jsntrs::TokenType::RBracket
                            | jsntrs::TokenType::RBrace
                            | jsntrs::TokenType::RParen
                    );
                }
                Err(_) => break,
            }
        }
    }
}

// ── Property: Number formatting produces parseable output ────────────────────

proptest! {
    #[test]
    fn number_format_parseable(n in any::<f64>().prop_filter("finite", |n| n.is_finite())) {
        let formatted = jsntrs::format_float(n);
        // format_float (ryu-js) must always produce valid numeric output.
        let parsed: Result<f64, _> = formatted.parse();
        prop_assert!(parsed.is_ok(), "format_float produced unparseable output '{}' for {}", formatted, n);
    }
}
