use jsntrs::Value;

/// Compare data returned by the evaluator or decoded from JSON.
///
/// JSONata equality ignores object order and considers NaN and undefined
/// unequal to themselves. These comparisons preserve insertion order
/// recursively (INV-KEY-ORDER) and compare non-finite results by kind.
#[expect(clippy::float_cmp, reason = "Compare numbers exactly")]
pub fn same_data(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => a == b || (a.is_nan() && b.is_nan()),
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same_data(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|((key_a, a), (key_b, b))| key_a == key_b && same_data(a, b))
        }
        _ => false,
    }
}
