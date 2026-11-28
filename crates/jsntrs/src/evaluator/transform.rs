//! Copy and edit documents selected by the transform operator.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use foldhash::fast::RandomState;

use crate::error::{JsonataError, JsonataResult};
use crate::parser::{AstArena, Expr, NodeId};
use crate::value::{ObjectMap, Value};

use super::{Environment, FunctionValue, collapse_sequence, eval_operand};

// Consistent return type with eval dispatch table.
pub(super) fn eval_transform(
    arena: &Arc<AstArena>,
    node: NodeId,
    _input: &Value,
    env: &Rc<Environment>,
) -> Value {
    // Transform returns a function that, when applied to input, performs the transformation.
    let (pattern, update, delete) = match arena.get(node) {
        Expr::Transform {
            pattern,
            update,
            delete,
            ..
        } => (*pattern, *update, *delete),
        _ => unreachable!("eval_transform is dispatched only for Expr::Transform nodes"),
    };

    FunctionValue::transform(arena, pattern, update, delete, env)
}

/// Type-check a transform's document argument the way its signature does.
///
/// `evaluateTransformExpression` ends with
/// `return defineFunction(transformer, '<(oa):o>')`, so `apply()` validates
/// the document *before* the transformer body runs: an object or an array
/// passes, everything else — a number, a string, a boolean, `null`, a
/// function, or no argument at all — is `T0410` on argument 1. Being a
/// signature check, it also beats the clauses' own errors: `5 ~> |$|5|` is
/// T0410, not the update clause's T2011.
///
/// `undefined` is the one value that passes: the reference's `getSymbol`
/// maps it to the wildcard `'m'`, and the transformer's first line returns
/// undefined for it, which is what `nope ~> |$|{"z": 1}|` answers.
///
/// jsntrs used to hand every value straight to [`apply_transform`], which
/// returned a non-object unchanged, and to substitute the context node when
/// the call supplied no argument at all — a Go-reference habit the JS
/// signature has no room for (jsntrs-2bc).
///
/// A signature is also an *arity*, and the transform's is one:
///
/// > The `~>` operator is the operator for function chaining and passes the
/// > value on the left hand side to the function on the right hand side as
/// > its first argument. … hence the `|...|...|` syntax generates a function
/// > with one argument.
/// > — <https://docs.jsonata.org/other-operators> § `... ~> | ... | ... |`
/// >   (Transform)
///
/// so a second argument is as much a signature failure as a document of the
/// wrong type, and every other one-argument function in the engine already
/// says so (`$uppercase("a","b")`, `function($x)<o:o>{…}` called with two —
/// both `T0410`). jsntrs accepted the extra arguments and transformed
/// anyway (jsntrs-rxo). The type check runs first, so `$t(5, 5)` still
/// reports argument 1 and only a document that passes gets as far as the
/// count — the order jsonata-js's `throwValidationError` produces by
/// re-matching the signature prefix by prefix.
pub(super) fn transform_document(args: &[Value]) -> JsonataResult {
    let Some(arg) = args.first() else {
        return Err(transform_signature_error(1));
    };
    let doc = collapse_sequence(arg.clone());
    match doc {
        Value::Undefined | Value::Object(_) | Value::Array(_) => {}
        _ => return Err(transform_signature_error(1)),
    }
    if args.len() > 1 {
        return Err(transform_signature_error(2));
    }
    Ok(doc)
}

/// The `T0410` a transform raises for an argument its `<(oa):o>` signature
/// rejects: argument 1 for a document that is not an object or an array,
/// argument 2 for the first argument past the only one it declares (the
/// index jsonata-js's `throwValidationError` reports for extraneous
/// arguments, `goodTo + 1`).
fn transform_signature_error(position: usize) -> JsonataError {
    let detail = if position == 1 {
        "the transform operator needs an object or an array"
    } else {
        "too many arguments"
    };
    JsonataError::new(
        "T0410",
        format!("argument {position} does not match function signature: {detail}"),
    )
}

pub(super) fn apply_transform(
    arena: &Arc<AstArena>,
    pattern: NodeId,
    update: NodeId,
    delete: Option<NodeId>,
    input: &Value,
    env: &Rc<Environment>,
) -> JsonataResult {
    if input.is_undefined() {
        return Ok(Value::Undefined);
    }
    let mut members = TransformMembers::default();
    let copy = walk_transform_value(
        input,
        TransformPass::Copy(&mut members),
        env,
        MAX_TRANSFORM_VALUES,
    )?
    .unwrap_or_else(|| input.clone());
    let matched = eval_operand(arena, pattern, &copy, env)?;
    let locations = match &matched {
        Value::Array(items) => &**items,
        other => std::slice::from_ref(other),
    };

    // Validate the whole location before evaluating any update or delete clause.
    for (index, location) in locations.iter().enumerate() {
        env.poll_cancelled(index)?;
        let invalid = match location {
            Value::Function(_) => true,
            Value::Object(object) => !members.contains(&Rc::as_ptr(object)),
            _ => false,
        };
        if invalid {
            return Err(JsonataError::new(
                "D1014",
                "the transform location must select objects within the copied document",
            ));
        }
    }
    drop(members);

    let mut edits = TransformEdits::default();
    for (index, target) in locations.iter().enumerate() {
        env.poll_cancelled(index)?;
        if let Value::Object(object) = target {
            let edit = eval_transform_edit(arena, update, delete, target, env)?;
            // Evaluate repeated matches in order and retain their first edit.
            edits.entry(Rc::as_ptr(object)).or_insert(edit);
        }
    }
    if edits.is_empty() {
        if !matched.is_undefined() {
            // Keep clause validation for defined scalar locations.
            eval_transform_edit(arena, update, delete, &copy, env)?;
        }
        return Ok(copy);
    }

    Ok(walk_transform_value(
        &copy,
        TransformPass::Edit(&edits),
        env,
        MAX_TRANSFORM_VALUES,
    )?
    .unwrap_or(copy))
}

type TransformMembers = HashSet<*const ObjectMap, RandomState>;
type TransformEdits = HashMap<*const ObjectMap, TransformEdit, RandomState>;

struct TransformEdit {
    updates: Option<Rc<ObjectMap>>,
    delete: Value,
}

// Both clauses read the original matched object, before edits are applied.
fn eval_transform_edit(
    arena: &Arc<AstArena>,
    update: NodeId,
    delete: Option<NodeId>,
    target: &Value,
    env: &Rc<Environment>,
) -> Result<TransformEdit, JsonataError> {
    let updates = match eval_operand(arena, update, target, env)? {
        Value::Object(updates) => Some(updates),
        Value::Undefined | Value::Null => None,
        _ => {
            return Err(JsonataError::new(
                "T2011",
                "the insert/update clause of the transform expression must evaluate to an object",
            ));
        }
    };
    let delete = if let Some(node) = delete {
        let value = eval_operand(arena, node, target, env)?;
        if !matches!(value, Value::Undefined | Value::Null) {
            check_delete_clause(&value)?;
        }
        value
    } else {
        Value::Undefined
    };
    Ok(TransformEdit { updates, delete })
}

/// The transform delete clause must be a string or an array of strings, the
/// reference's `isArrayOfStrings` gate. A non-string array element is
/// **T2012**, not a key that is quietly skipped (jsntrs-p0v.4).
fn check_delete_clause(delete_val: &Value) -> Result<(), JsonataError> {
    let ok = match delete_val {
        Value::String(_) => true,
        Value::Array(keys) => keys.iter().all(|k| matches!(k, Value::String(_))),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(JsonataError::new(
            "T2012",
            "the delete clause of the transform expression must evaluate to a string or array of strings",
        ))
    }
}

enum TransformPass<'a> {
    Copy(&'a mut TransformMembers),
    Edit(&'a TransformEdits),
}

struct TransformFrame<'a> {
    source: &'a Value,
    next: usize,
    revised: Option<Value>,
}

impl<'a> TransformFrame<'a> {
    fn new(source: &'a Value) -> Option<(Self, usize)> {
        let len = match source {
            Value::Object(object) => object.len(),
            Value::Array(items) => items.len(),
            Value::Sequence(seq) => seq.values.len(),
            _ => return None,
        };
        Some((
            Self {
                source,
                next: 0,
                revised: None,
            },
            len,
        ))
    }

    fn next_child(&mut self) -> Option<&'a Value> {
        let child = match self.source {
            Value::Object(object) => object.get_index(self.next).map(|(_, value)| value),
            Value::Array(items) => items.get(self.next),
            Value::Sequence(seq) => seq.values.get(self.next),
            _ => unreachable!("transform frames contain only containers"),
        }?;
        self.next += 1;
        Some(child)
    }

    fn revise(&mut self) -> &mut Value {
        self.revised.get_or_insert_with(|| match self.source {
            Value::Object(object) => Value::Object(Rc::new((**object).clone())),
            Value::Array(items) => Value::Array(items.iter().cloned().collect()),
            // Callable values and their captures stay intact in the copied containers.
            other => other.clone(),
        })
    }

    fn replace_child(&mut self, value: Value) {
        let index = self.next - 1;
        match self.revise() {
            Value::Object(object) => {
                if let Some((_, slot)) = Rc::make_mut(object).get_index_mut(index) {
                    *slot = value;
                }
            }
            Value::Array(items) => Rc::make_mut(items)[index] = value,
            Value::Sequence(seq) => seq.values[index] = value,
            _ => unreachable!("transform frames contain only containers"),
        }
    }

    fn finish(mut self, pass: &mut TransformPass<'_>) -> Option<Value> {
        match pass {
            TransformPass::Copy(members) => {
                if let Value::Object(object) = self.revise() {
                    members.insert(Rc::as_ptr(object));
                }
            }
            TransformPass::Edit(edits) => {
                if let Value::Object(object) = self.source
                    && let Some(edit) = edits.get(&Rc::as_ptr(object))
                    && let Value::Object(revised) = self.revise()
                {
                    edit.apply(Rc::make_mut(revised));
                }
            }
        }
        self.revised
    }
}

impl TransformEdit {
    fn apply(&self, object: &mut ObjectMap) {
        if let Some(updates) = &self.updates {
            for (key, value) in updates.iter() {
                object.insert(key.clone(), value.clone());
            }
        }
        match &self.delete {
            Value::String(key) => {
                object.shift_remove(&**key);
            }
            Value::Array(keys) => {
                for key in keys.iter().filter_map(Value::as_str) {
                    object.shift_remove(key);
                }
            }
            _ => {}
        }
    }
}

// A shared input can represent exponentially more JSON than its allocation
// size. As in append and range, bound materialization on every target. Count
// the document itself and each value in an object, array or sequence, even
// when the input shares an allocation. Count nesting in containers from the
// root because their eventual Drop still uses the call stack.
const MAX_TRANSFORM_VALUES: usize = 10_000_000;
const MAX_TRANSFORM_DEPTH: usize = 1_000;

// Build the copy and the result from the leaves up without recursive calls.
// Copy each occurrence independently, even when the source reuses an Rc.
// Editing builds only affected containers and retains child edits when their
// parent keeps those fields. Clause values are their evaluated snapshots.
fn walk_transform_value(
    source: &Value,
    mut pass: TransformPass<'_>,
    env: &Environment,
    max_values: usize,
) -> Result<Option<Value>, JsonataError> {
    let Some((root, len)) = TransformFrame::new(source) else {
        return Ok(None);
    };
    let mut remaining = max_values;
    let mut frames = vec![root];
    let mut iterations = 0;
    reserve_transform_values(&mut remaining, len + 1)?;
    while let Some(frame) = frames.last_mut() {
        env.poll_cancelled(iterations)?;
        iterations += 1;
        if let Some(child) = frame.next_child() {
            if let Some((frame, len)) = TransformFrame::new(child) {
                if frames.len() == MAX_TRANSFORM_DEPTH {
                    return Err(JsonataError::new(
                        "U1001",
                        "transform document exceeds the copy nesting limit",
                    ));
                }
                reserve_transform_values(&mut remaining, len)?;
                frames.push(frame);
            }
        } else if let Some(frame) = frames.pop() {
            let revised = frame.finish(&mut pass);
            if let Some(parent) = frames.last_mut() {
                if let Some(revised) = revised {
                    parent.replace_child(revised);
                }
            } else {
                return Ok(revised);
            }
        }
    }
    Ok(None)
}

fn reserve_transform_values(remaining: &mut usize, count: usize) -> Result<(), JsonataError> {
    *remaining = remaining.checked_sub(count).ok_or_else(|| {
        JsonataError::new("D3001", "transform document exceeds the copy size limit")
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::Expression;

    use super::*;

    #[test]
    fn transform_location_requires_objects_from_the_copy() {
        let input = Value::from_json_str(r#"{"item":{"count":1}}"#).unwrap();
        for source in [
            "$ ~> |$$.item|{}|",
            "($saved := item; $ ~> |$saved|{}|)",
            "$ ~> |{'count':1}|{}|",
            "$ ~> |function($value){$value}|{}|",
            "$ ~> |[item,function($value){$value}]|1|",
        ] {
            let error = Expression::compile(source)
                .unwrap()
                .evaluate_value(&input)
                .unwrap_err();
            assert_eq!(error.code, "D1014", "{source}");
        }
    }

    #[test]
    fn transform_preserves_overlapping_edits_and_object_identity() {
        let input = r#"{"count":1,"item":{"count":1},"other":{"count":1}}"#;
        let actual = Expression::compile("$ ~> |[$, item]|{'count':count + 1}|")
            .unwrap()
            .evaluate(input)
            .unwrap();
        let expected =
            Value::from_json_str(r#"{"count":2,"item":{"count":2},"other":{"count":1}}"#).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn transform_evaluates_clauses_in_location_order() {
        let input =
            Value::from_json_str(r#"{"items":[{"label":"first"},{"label":"last"}]}"#).unwrap();
        let error = Expression::compile("$ ~> |$reverse(items)|$error(label)|")
            .unwrap()
            .evaluate_value(&input)
            .unwrap_err();
        assert_eq!(error.code, "D3137");
        assert_eq!(error.message, "last");
    }

    #[test]
    fn transform_keeps_functions_callable_after_export() {
        let result = Expression::compile(
            "($offset := 40; {'item': {'fn': function($n){$offset + $n}}} ~> |item|{'n':2}|)",
        )
        .unwrap()
        .evaluate("{}")
        .unwrap();
        let answer = Expression::compile("$result.item.fn($result.item.n)")
            .unwrap()
            .evaluate_with_vars("{}", &[("result".into(), result)])
            .unwrap();
        assert_eq!(answer, Value::Number(42.0));
    }

    #[test]
    fn transform_copy_budget_counts_each_occurrence() {
        let item = Value::from_json_str(r#"{"count":1}"#).unwrap();
        let source = Value::Array(Rc::from([item.clone(), item]));
        let env = Environment::new();
        let mut members = TransformMembers::default();
        let error =
            walk_transform_value(&source, TransformPass::Copy(&mut members), &env, 4).unwrap_err();
        assert_eq!(error.code, "D3001");
        assert_eq!(
            error.message,
            "transform document exceeds the copy size limit"
        );

        let mut members = TransformMembers::default();
        let copy = walk_transform_value(&source, TransformPass::Copy(&mut members), &env, 5)
            .unwrap()
            .unwrap();
        assert_eq!(copy, source);
        assert_eq!(members.len(), 2);
    }

    #[test]
    fn transform_walks_nested_documents_without_recursing() {
        let mut source = Value::from_json_str(r#"{"count":1}"#).unwrap();
        for _ in 1..MAX_TRANSFORM_DEPTH {
            source = Value::Array(Rc::from([source]));
        }
        let env = Environment::new();
        let mut members = TransformMembers::default();
        let copy = walk_transform_value(
            &source,
            TransformPass::Copy(&mut members),
            &env,
            MAX_TRANSFORM_VALUES,
        )
        .unwrap()
        .unwrap();
        let mut edits = TransformEdits::default();
        let object = *members.iter().next().unwrap();
        edits.insert(
            object,
            TransformEdit {
                updates: None,
                delete: Value::from("count"),
            },
        );
        assert!(
            walk_transform_value(
                &copy,
                TransformPass::Edit(&edits),
                &env,
                MAX_TRANSFORM_VALUES
            )
            .unwrap()
            .is_some()
        );

        let mut members = TransformMembers::default();
        let too_deep = Value::Array(Rc::from([source]));
        let error = walk_transform_value(
            &too_deep,
            TransformPass::Copy(&mut members),
            &env,
            MAX_TRANSFORM_VALUES,
        )
        .unwrap_err();
        assert_eq!(error.code, "U1001");
    }
}
