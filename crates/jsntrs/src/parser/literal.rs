//! Scalar constants shared by expression optimizations.

use std::collections::HashSet;

use foldhash::fast::RandomState;

use super::{AstArena, Expr, NodeId, UnaryOp};
use crate::value::Value;

/// A JSON scalar that a compiled expression can share across threads.
#[derive(Debug, Clone)]
pub enum Literal {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
}

/// Extract a JSON scalar literal from an AST node.
pub(crate) fn extract_literal(arena: &AstArena, node: NodeId) -> Option<Literal> {
    match arena.try_get(node)? {
        Expr::StringLit { value, .. } => Some(Literal::String(value.clone())),
        Expr::NumberLit { value, .. } => Some(Literal::Number(*value)),
        Expr::ValueLit { value, .. } => match value.as_str() {
            "true" => Some(Literal::Bool(true)),
            "false" => Some(Literal::Bool(false)),
            "null" => Some(Literal::Null),
            _ => None,
        },
        _ => None,
    }
}

/// A parsed [`Literal`] as the `Value` it denotes.
pub(crate) fn literal_to_value(lit: &Literal) -> Value {
    match lit {
        Literal::Null => Value::Null,
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Number(n) => Value::Number(*n),
        Literal::String(s) => Value::String(s.as_str().into()),
    }
}

/// A literal right-hand side of `in`. Separate keys by JSON type so strings
/// can be looked up by reference without constructing an owned key.
#[derive(Debug, Default)]
pub(crate) struct LiteralSet {
    strings: HashSet<String, RandomState>,
    numbers: HashSet<u64, RandomState>,
    booleans: [bool; 2],
    null: bool,
}

impl LiteralSet {
    pub(super) fn from_array(arena: &AstArena, rhs: NodeId) -> Option<Self> {
        let Expr::Unary {
            op: UnaryOp::ArrayCons,
            expressions,
            group: None,
            keep_array: false,
            ..
        } = arena.try_get(rhs)?
        else {
            return None;
        };
        let mut set = Self::default();
        for &node in expressions {
            match extract_literal(arena, node)? {
                Literal::Null => set.null = true,
                Literal::Bool(b) => set.booleans[usize::from(b)] = true,
                Literal::Number(n) => {
                    set.numbers.insert(number_key(n));
                }
                Literal::String(s) => {
                    set.strings.insert(s);
                }
            }
        }
        Some(set)
    }

    pub(crate) fn contains(&self, value: &Value) -> bool {
        match value {
            Value::Null => self.null,
            Value::Bool(b) => self.booleans[usize::from(*b)],
            Value::Number(n) => !n.is_nan() && self.numbers.contains(&number_key(*n)),
            Value::String(s) => self.strings.contains(s.as_str()),
            _ => false,
        }
    }
}

// Both signed zeros compare equal under Value::deep_equal.
fn number_key(n: f64) -> u64 {
    if n == 0.0 { 0 } else { n.to_bits() }
}
