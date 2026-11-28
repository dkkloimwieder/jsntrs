//! Group-by evaluation: `{key: value}` over sequences and tuple streams.
//!
//! Split from `evaluator/mod.rs`; port of Go `internal/evaluator` group-by,
//! including the tuple-group buckets and key/value strategy analysis.

use std::rc::Rc;
use std::sync::Arc;

use compact_str::CompactString;
use foldhash::fast::RandomState;
use indexmap::{IndexMap, map::Entry};

use crate::error::{JsonataError, JsonataResult};
use crate::parser::ast::static_flags;
use crate::parser::{AstArena, Expr, NodeId};
use crate::value::{ObjectMap, Value};

use super::binary::{apply_keep_array, eval_binary};
use super::environment::Environment;
use super::path::{eval_path, node_has_parent_ref, subtree_any};
use super::{
    JOIN_FLAG, PARENT_BINDING, PARENT_SHADOW, eval_function, eval_name, eval_no_stack_check,
    eval_unary, eval_variable,
};

type Groups<Member> = IndexMap<CompactString, Group<Member>, RandomState>;

struct Group<Member> {
    pair_index: usize,
    first_index: usize,
    members: Vec<Member>,
}

fn group_key(value: Value) -> JsonataResult<Option<CompactString>> {
    match value {
        Value::Undefined => Ok(None),
        Value::String(key) => Ok(Some(key)),
        _ => Err(JsonataError::new(
            "T1003",
            format!("key expression must evaluate to a string, got {value:?}"),
        )),
    }
}

fn add_group_member<Member>(
    groups: &mut Groups<Member>,
    key: CompactString,
    pair_index: usize,
    item_index: usize,
    member: Member,
) -> JsonataResult<()> {
    match groups.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(Group {
                pair_index,
                first_index: item_index,
                members: vec![member],
            });
        }
        Entry::Occupied(mut entry) if entry.get().pair_index == pair_index => {
            entry.get_mut().members.push(member);
        }
        Entry::Occupied(entry) => {
            return Err(JsonataError::new(
                "D1009",
                format!("duplicate key: \"{}\"", entry.key()),
            ));
        }
    }
    Ok(())
}

/// Does any key or value expression of `group` mention `%`?
///
/// Answered from the precomputed static-flag table, so this is O(pairs).
fn group_refs_parent(arena: &AstArena, group: &crate::parser::GroupExpr) -> bool {
    group
        .pairs
        .iter()
        .any(|pair| pair.iter().any(|&n| node_has_parent_ref(arena, n)))
}

/// Environment for evaluating one group-by key/value pair.
///
/// jsonata-js builds the pair expressions without resolving their ancestor
/// slots (`processAST` case `'{'` is the one construct that never calls
/// `pushAncestry`), so a `%` at the head of a pair is permanently unbound and
/// evaluates to undefined — `lib.books.review{%.genre: stars}` is `{}`, not an
/// error. jsntrs resolves `%` through the `%%` environment chain instead, so
/// the equivalent is a frame that shadows `%%` with undefined and marks itself
/// with [`PARENT_SHADOW`]. A `%` reached through a step *inside* the pair
/// (`review.%.genre`) still resolves, because that step rebinds `%%` nearer.
/// Verified against jsonata-js 2.x (jsntrs-p0v.9).
///
/// Returns `None` — meaning "evaluate the pair in `env` itself" — for the
/// overwhelmingly common group whose pairs never mention `%`, so groups that
/// do not need the shadow allocate nothing.
fn shadow_parent_env(needed: bool, env: &Rc<Environment>) -> Option<Rc<Environment>> {
    needed.then(|| {
        let shadow = env.subscope();
        shadow.bind(PARENT_BINDING, Value::Undefined);
        shadow.bind(PARENT_SHADOW, Value::Bool(true));
        Rc::new(shadow)
    })
}

/// Apply a group-by expression to tuple contexts, using per-element environments.
///
/// JSONata group-by semantics: records are grouped by key, then the value
/// expression is evaluated once per group with the context set to the array
/// of all group members (or a single value when the group has one member).
/// This allows aggregate functions like $join or $sum to operate on the
/// full group rather than individual records.
pub(super) fn eval_tuple_group(
    arena: &Arc<AstArena>,
    group: &crate::parser::GroupExpr,
    ctxs: &[(Value, Rc<Environment>)],
) -> JsonataResult {
    let shadow = group_refs_parent(arena, group);
    let mut groups = Groups::default();
    for (item_index, member) in ctxs.iter().enumerate() {
        let (item, item_env) = member;
        for (pair_index, &[key_node, _]) in group.pairs.iter().enumerate() {
            let key_shadow = shadow_parent_env(shadow, item_env);
            let key_env = key_shadow.as_ref().unwrap_or(item_env);
            let key = eval_no_stack_check(arena, key_node, item, key_env)?;
            if let Some(key) = group_key(key)? {
                add_group_member(&mut groups, key, pair_index, item_index, member)?;
            }
        }
    }

    let mut result_map = ObjectMap::default();
    for (key, bucket) in groups {
        let val_node = group.pairs[bucket.pair_index][1];
        let (group_ctx, group_env) = if let [member] = bucket.members.as_slice() {
            (member.0.clone(), Rc::clone(&member.1))
        } else {
            let (values, envs): (Vec<_>, Vec<_>) = bucket.members.into_iter().cloned().unzip();
            (
                Value::Array(Rc::from(values)),
                Rc::new(merge_group_envs(&envs)),
            )
        };
        let mut val = if val_node.is_empty() {
            group_ctx
        } else {
            let val_shadow = shadow_parent_env(shadow, &group_env);
            let val_env = val_shadow.as_ref().unwrap_or(&group_env);
            eval_no_stack_check(arena, val_node, &group_ctx, val_env)?
        };
        super::collapse_sequence_in_place(&mut val);
        if !val.is_undefined() {
            result_map.insert(key, val);
        }
    }

    // An empty tuple stream has no bindings to evaluate the pairs against.
    // It still reduces to an empty object, as in JSONata 2.3.
    Ok(Value::Object(Rc::new(result_map)))
}

/// Merge environments from a group of records.
/// Variables that differ across records are collected into arrays.
fn merge_group_envs(envs: &[Rc<Environment>]) -> Environment {
    if envs.is_empty() {
        return Environment::new();
    }
    if envs.len() == 1 {
        return envs[0].shallow_clone();
    }

    let merged = envs[0]
        .parent()
        .unwrap_or_else(|| Rc::clone(&envs[0]))
        .subscope();

    // Collect variable names from tuple-specific envs (those with %%).
    let mut var_names: Vec<compact_str::CompactString> = Vec::new();
    let mut seen: std::collections::HashSet<
        compact_str::CompactString,
        foldhash::fast::RandomState,
    > = std::collections::HashSet::default();
    for env in envs {
        let mut current = Some(Rc::clone(env));
        while let Some(e) = current {
            if e.lookup_direct(PARENT_BINDING).is_none() {
                break;
            }
            e.for_each_direct(|name, _| {
                let cs = compact_str::CompactString::from(name);
                if seen.insert(cs.clone()) {
                    var_names.push(cs);
                }
            });
            current = e.parent();
        }
    }

    // For each variable, collect values from each env via full lookup.
    for name in &var_names {
        if name == PARENT_BINDING || name == JOIN_FLAG {
            if let Some(v) = envs[0].lookup_binding(name) {
                merged.bind(name.clone(), v);
            }
            continue;
        }
        let mut vals: Vec<Value> = Vec::new();
        for env in envs {
            if let Some(v) = env.lookup_binding(name) {
                vals.push(v);
            }
        }
        if vals.len() == 1 {
            merged.bind(
                name.clone(),
                vals.into_iter().next().unwrap_or(Value::Undefined),
            );
        } else if !vals.is_empty() {
            // Check if all values are identical.
            let all_same = vals.windows(2).all(|w| w[0] == w[1]);
            if all_same {
                merged.bind(
                    name.clone(),
                    vals.into_iter().next().unwrap_or(Value::Undefined),
                );
            } else {
                merged.bind(name.clone(), Value::Array(Rc::from(vals)));
            }
        }
    }

    merged
}

// ── Group-by expression ({key:val}) ─────────────────────────────────

/// Check whether an AST subtree references `$index` or `$key` variables.
/// When it doesn't, we can skip `Environment::new_child` for group-by pairs.
/// Over-detection merely creates an unneeded child env; missing a use would
/// evaluate the pair without its bindings.
pub(super) fn uses_group_bindings(arena: &AstArena, node: NodeId) -> bool {
    if !node.is_empty()
        && let Some(f) = arena.node_static_flags(node)
    {
        return f & static_flags::GROUP_BINDINGS != 0;
    }
    subtree_any(
        arena,
        node,
        |e| matches!(e, Expr::Variable { name, .. } if name == "index" || name == "key"),
    )
}

/// Fast-path key evaluation strategy, determined once per group pair.
enum KeyStrategy {
    /// key_node is a simple Name — use direct field lookup, no dispatch.
    FieldAccess(String),
    /// key_node requires full evaluation.
    FullEval(NodeId),
}

/// Fast-path value evaluation strategy, determined once per group pair.
enum ValStrategy {
    /// val_node is empty — return group input as-is.
    Identity,
    /// val_node is a simple Name — use direct field lookup.
    FieldAccess(String),
    /// val_node requires full evaluation, but doesn't use $index/$key.
    FullEvalNoBindings(NodeId),
    /// val_node requires full evaluation AND uses $index/$key.
    FullEvalWithBindings(NodeId),
}

struct GroupPair {
    key: KeyStrategy,
    value: ValStrategy,
    keep_array: bool,
}

// Large dispatch function for group-by evaluation.
pub(super) fn eval_group_by(
    arena: &Arc<AstArena>,
    node: NodeId,
    input: &Value,
    env: &Rc<Environment>,
) -> JsonataResult {
    // Extract group pairs from the node.
    let group = match arena.get(node) {
        Expr::Name { group: Some(g), .. } => g.clone(),
        Expr::Path { group: Some(g), .. } => g.clone(),
        Expr::Variable { group: Some(g), .. } => g.clone(),
        Expr::Function { group: Some(g), .. } => g.clone(),
        Expr::Binary { group: Some(g), .. } => g.clone(),
        Expr::Unary { group: Some(g), .. } => g.clone(),
        Expr::Grouped { group, .. } => group.clone(),
        _ => return eval_no_stack_check(arena, node, input, env),
    };

    // Evaluate the base expression without the group-by reduction.
    // We dispatch based on node type to avoid recursion back into eval_group_by.
    let base = match arena.get(node) {
        Expr::Name { value, .. } => eval_name(value, input),
        Expr::Path { .. } => eval_path(arena, node, input, env)?,
        Expr::Variable { name, .. } => eval_variable(name, input, env),
        Expr::Function { .. } => eval_function(arena, node, input, env)?,
        Expr::Binary { .. } => eval_binary(arena, node, input, env)?,
        Expr::Unary { .. } => eval_unary(arena, node, input, env)?,
        Expr::Grouped { expr, .. } => eval_no_stack_check(arena, *expr, input, env)?,
        _ => eval_no_stack_check(arena, node, input, env)?,
    };
    // Normalize the base to the item list the pairs are grouped over.
    //
    // An undefined or empty base stands in for ONE undefined item rather
    // than for no items at all — `evaluateGroupExpression` does exactly this
    // (`createSequence(input)` on a non-array, then `input.push(undefined)`
    // when the sequence came out empty), and it is what lets a group with
    // literal pairs still produce an object: `Missing{'k': 'v'}` is
    // `{"k": "v"}`, `Missing{'k': $}` is `{}` (the key is defined, the value
    // is not, so only the pair drops). Returning undefined here instead
    // swallowed the object, which is how `items.($string(x){'k': $})` lost
    // the trailing `{}` for an item with no `x` (jsntrs-6wr.9). Note this
    // departs from the Go reference, which propagated the nil base; see
    // docs/spec.md §4.12.1.
    let items: Vec<Value> = match base {
        Value::Undefined => vec![Value::Undefined],
        Value::Array(a) if a.is_empty() => vec![Value::Undefined],
        Value::Array(a) => a.to_vec(),
        Value::Sequence(seq) => match seq.into_value() {
            Value::Undefined => vec![Value::Undefined],
            Value::Array(a) if a.is_empty() => vec![Value::Undefined],
            Value::Array(a) => a.to_vec(),
            other => vec![other],
        },
        other => vec![other],
    };

    // A `%` in a pair expression sees no parent frame (see `shadow_parent_env`).
    let pairs_shadow = shadow_parent_env(group_refs_parent(arena, &group), env);
    let pairs_env = pairs_shadow.as_ref().unwrap_or(env);

    let pairs: Vec<_> = group
        .pairs
        .iter()
        .map(|&[key_node, val_node]| analyze_group_pair(arena, key_node, val_node))
        .collect();
    let groups = collect_group_items(arena, &items, &pairs, pairs_env)?;
    let mut out_obj = ObjectMap::default();

    for (key, bucket) in groups {
        let pair = &pairs[bucket.pair_index];
        let group_input = if let [item] = bucket.members.as_slice() {
            (*item).clone()
        } else {
            Value::Array(bucket.members.into_iter().cloned().collect())
        };
        let mut value = eval_group_value(
            arena,
            &pair.value,
            group_input,
            &key,
            bucket.first_index,
            pairs_env,
        )?;
        if pair.keep_array {
            value = apply_keep_array(value);
        }
        // The value enters a user-visible object here. Collapse sequences
        // to apply keep-singleton and drop empty groups (jsntrs-geb).
        super::collapse_sequence_in_place(&mut value);
        if !value.is_undefined() {
            out_obj.insert(key, value);
        }
    }

    Ok(Value::Object(Rc::new(out_obj)))
}

/// Analyze a group-by pair once: pick the key/value evaluation strategies and
/// the value's keep-array flag.
fn analyze_group_pair(arena: &AstArena, key_node: NodeId, val_node: NodeId) -> GroupPair {
    // Simple Name key → direct field lookup.
    let key_strategy = match arena.get(key_node) {
        Expr::Name {
            value,
            group: None,
            focus: None,
            index: None,
            ..
        } => KeyStrategy::FieldAccess(value.clone()),
        _ => KeyStrategy::FullEval(key_node),
    };

    // Value expression: determine if we need env bindings.
    let val_strategy = if val_node.is_empty() {
        ValStrategy::Identity
    } else {
        match arena.get(val_node) {
            Expr::Name {
                value,
                group: None,
                focus: None,
                index: None,
                ..
            } if !uses_group_bindings(arena, val_node) => ValStrategy::FieldAccess(value.clone()),
            _ if uses_group_bindings(arena, val_node) => {
                ValStrategy::FullEvalWithBindings(val_node)
            }
            _ => ValStrategy::FullEvalNoBindings(val_node),
        }
    };

    let val_keep_array = match arena.get(val_node) {
        Expr::Name { keep_array, .. }
        | Expr::Binary { keep_array, .. }
        | Expr::Variable { keep_array, .. }
        | Expr::Function { keep_array, .. }
        | Expr::Sort { keep_array, .. }
        | Expr::Unary { keep_array, .. } => *keep_array,
        Expr::Path {
            keep_singleton_array,
            ..
        } => *keep_singleton_array,
        _ => false,
    };

    GroupPair {
        key: key_strategy,
        value: val_strategy,
        keep_array: val_keep_array,
    }
}

/// Evaluate every key for each input item before moving to the next item.
/// Group values are evaluated after key collection (JSONata Grouping guide).
fn collect_group_items<'a>(
    arena: &Arc<AstArena>,
    items: &'a [Value],
    pairs: &[GroupPair],
    env: &Rc<Environment>,
) -> JsonataResult<Groups<&'a Value>> {
    let mut groups = Groups::default();
    for (item_index, item) in items.iter().enumerate() {
        for (pair_index, pair) in pairs.iter().enumerate() {
            let key = match &pair.key {
                KeyStrategy::FieldAccess(field) => match item {
                    Value::Object(obj) => {
                        obj.get(field.as_str()).cloned().unwrap_or(Value::Undefined)
                    }
                    _ => Value::Undefined,
                },
                KeyStrategy::FullEval(node) => eval_no_stack_check(arena, *node, item, env)?,
            };
            if let Some(key) = group_key(key)? {
                add_group_member(&mut groups, key, pair_index, item_index, item)?;
            }
        }
    }
    Ok(groups)
}

/// Evaluate one group's value using the pre-analyzed strategy.
fn eval_group_value(
    arena: &Arc<AstArena>,
    val_strategy: &ValStrategy,
    group_input: Value,
    key: &compact_str::CompactString,
    first_idx: usize,
    env: &Rc<Environment>,
) -> JsonataResult {
    match val_strategy {
        ValStrategy::Identity => Ok(group_input),
        ValStrategy::FieldAccess(field) => Ok(eval_name(field, &group_input)),
        ValStrategy::FullEvalNoBindings(vn) => {
            // No $index/$key used — skip Environment::new_child.
            eval_no_stack_check(arena, *vn, &group_input, env)
        }
        ValStrategy::FullEvalWithBindings(vn) => {
            let child_env = env.subscope();
            child_env.bind("index", Value::Number(first_idx as f64));
            child_env.bind("key", Value::String(key.clone()));
            let child_env = Rc::new(child_env);
            eval_no_stack_check(arena, *vn, &group_input, &child_env)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Expression, Value};

    fn eval_value(expr: &str, data: &str) -> Value {
        Expression::compile(expr)
            .unwrap_or_else(|e| panic!("compile {expr}: {e}"))
            .evaluate(data)
            .unwrap_or_else(|e| panic!("evaluate {expr}: {e}"))
    }

    #[test]
    fn multi_pair_groups_preserve_first_seen_keys_across_records() {
        let data = r#"{"items": [
            {"kind": "a", "id": "x", "amount": 1},
            {"kind": "b", "id": "y", "amount": 2},
            {"kind": "a", "id": "z", "amount": 3}
        ]}"#;
        for expr in [
            "items{kind: amount, id: amount}",
            "items@$row{$row.kind: $row.amount, $row.id: $row.amount}",
        ] {
            assert_eq!(
                eval_value(expr, data).to_json_string(),
                r#"{"a":[1,3],"x":1,"b":2,"y":2,"z":3}"#,
                "{expr}"
            );
        }
    }

    #[test]
    fn cross_pair_duplicate_is_reported_before_group_values_run() {
        let data = r#"{"items": [{"kind": "a", "id": "x"}, {"kind": "x", "id": "y"}]}"#;
        for expr in [
            r#"items{kind: $error("value ran before grouping finished"), id: 1}"#,
            r#"items@$row{$row.kind: $error("value ran before grouping finished"), $row.id: 1}"#,
        ] {
            let error = Expression::compile(expr)
                .unwrap()
                .evaluate(data)
                .unwrap_err();
            assert_eq!(error.code, "D1009", "{expr}");
        }
    }

    /// A `[]`-decorated *path* pair value reaches the group insert as a
    /// keep-singleton `Sequence` (jsntrs-p0v.19); the insert boundary must
    /// collapse it into a real array — `to_json` output cannot tell the two
    /// apart, so these assert on the `Value` variant itself (jsntrs-geb).
    #[test]
    fn group_pair_values_collapse_before_insert() {
        let cases = [
            // (expr, data) — every `k` must come out as a real Array.
            ("a{'k': b[]}", r#"{"a": [{"b": 1}]}"#),
            ("a{'k': b[]}", r#"{"a": [{"b": 1}, {"b": 2}]}"#),
            ("a{'k': b[]}", r#"{"a": {"b": 1}}"#),
            // The tuple-stream group takes the other insert site.
            ("a@$e{'k': $e.b[]}", r#"{"a": [{"b": 1}]}"#),
            ("a@$e{'k': $e.b[]}", r#"{"a": [{"b": 1}, {"b": 2}]}"#),
            ("a@$e{'k': $e.b[]}", r#"{"a": {"b": 1}}"#),
        ];
        for (expr, data) in cases {
            let result = eval_value(expr, data);
            let Value::Object(map) = &result else {
                panic!("{expr} on {data}: expected an object, got {result:?}");
            };
            let field = map
                .get("k")
                .unwrap_or_else(|| panic!("{expr} on {data}: pair was dropped, expected an array"));
            assert!(
                matches!(field, Value::Array(_)),
                "{expr} on {data}: pair value must be a real Array, got {field:?}"
            );
        }
    }

    /// An empty pair value drops the pair — the collapse at the insert
    /// boundary is what turns an empty sequence into the Undefined the drop
    /// check looks for (jsonata-js-verified). Only the tuple form is pinned
    /// here: the standard group path substitutes `[]` for an undefined
    /// keep-array value (`a{'k': c[]}` → `{"k": []}` where the reference
    /// drops the pair), a pre-existing divergence tracked separately.
    #[test]
    fn group_pair_value_that_comes_up_empty_drops_the_pair() {
        let result = eval_value("a@$e{'k': $e.c[]}", r#"{"a": [{"b": 1}]}"#);
        let Value::Object(map) = &result else {
            panic!("expected an object, got {result:?}");
        };
        assert!(map.is_empty(), "expected the pair dropped, got {result:?}");
    }
}
