#![no_main]

//! Differential fuzzing: fast paths vs the general evaluator.
//!
//! Generates arbitrary item data, runs fast-path-recognized expressions
//! with fast paths enabled and disabled (`fast_path::testing`), and
//! asserts both produce the same ordered data or the same error code and token.

use arbitrary::Arbitrary;
use jsntrs::Expression;
use jsntrs::{ObjectMap, Value};
use libfuzzer_sys::fuzz_target;
use std::rc::Rc;

#[path = "../../tests/support/observed_value.rs"]
mod observed_value;

use observed_value::same_data;

#[derive(Arbitrary, Debug)]
enum FieldValue {
    Missing,
    Null,
    Bool(bool),
    Int(i32),
    /// Mapped onto a small set of interesting floats (incl. 0.5 steps).
    Float(i16),
    Str(String),
    Object(String),
}

impl FieldValue {
    fn to_value(&self) -> Option<Value> {
        match self {
            Self::Missing => None,
            Self::Null => Some(Value::Null),
            Self::Bool(b) => Some(Value::Bool(*b)),
            Self::Int(n) => Some(Value::Number(f64::from(*n))),
            Self::Float(n) => Some(Value::Number(f64::from(*n) / 2.0)),
            Self::Str(s) => Some(Value::String(s.as_str().into())),
            Self::Object(s) => {
                let mut map = ObjectMap::default();
                map.insert("z".into(), Value::String(s.as_str().into()));
                map.insert("a".into(), Value::Null);
                Some(Value::Object(Rc::new(map)))
            }
        }
    }
}

#[derive(Arbitrary, Debug)]
struct Item {
    x: FieldValue,
    y: FieldValue,
    name: FieldValue,
}

#[derive(Arbitrary, Debug)]
struct Input {
    expr_idx: u8,
    items: Vec<Item>,
}

/// Expressions recognized by at least one fast path.
const EXPRS: &[&str] = &[
    "$map(items, function($v){$v.x})",
    "$filter(items, function($v){$v.x > 2})",
    "$filter(items, function($v){$v.x != 3})",
    "$filter(items, function($v){$v.x = $v.y})",
    "$filter(items, function($v){$v.x > 1 and $v.y < 5})",
    "$sort(items, function($a, $b){$a.x > $b.x})",
    "$reduce(items, function($acc, $v){$acc + $v.x}, 0)",
    "$reduce(items, function($acc, $v){$acc + ($v.x * $v.y)}, 0)",
    "$map(items, function($v){$v.name & \"-\" & $string($v.x)})",
    "$map(items, function($v){$substring($v.name, 1, 3)})",
    "items.$round(x)",
    "items.$contains(name, \"a\")",
    "items.$formatBase(x, 16)",
    "items^(x)",
    "items.x",
    "$sum(items.x)",
    "$max(items.x)",
    "$count(items.x)",
    "$distinct(items.name)",
];

fuzz_target!(|input: Input| {
    let expr = EXPRS[input.expr_idx as usize % EXPRS.len()];
    let compiled = Expression::compile(expr).expect("fixed exprs always compile");

    let items: Vec<Value> = input
        .items
        .iter()
        .take(64)
        .map(|item| {
            let mut obj = ObjectMap::default();
            if let Some(v) = item.x.to_value() {
                obj.insert("x".into(), v);
            }
            if let Some(v) = item.y.to_value() {
                obj.insert("y".into(), v);
            }
            if let Some(v) = item.name.to_value() {
                obj.insert("name".into(), v);
            }
            Value::Object(Rc::new(obj))
        })
        .collect();
    let mut root = ObjectMap::default();
    root.insert("items".into(), Value::Array(Rc::from(items)));
    let data = Value::Object(Rc::new(root));

    jsntrs::fast_path_testing::set_fast_paths_disabled(false);
    let fast = compiled.evaluate_value(&data);
    jsntrs::fast_path_testing::set_fast_paths_disabled(true);
    let general = compiled.evaluate_value(&data);
    jsntrs::fast_path_testing::set_fast_paths_disabled(false);

    match (&fast, &general) {
        (Ok(a), Ok(b)) => {
            assert!(same_data(a, b), "{expr}: fast {a:?} != general {b:?}");
        }
        (Err(a), Err(b)) => {
            assert_eq!(
                (a.code, &a.token),
                (b.code, &b.token),
                "{expr}: fast {a:?} != general {b:?}"
            );
        }
        _ => panic!("{expr}: fast {fast:?} != general {general:?}"),
    }
});
