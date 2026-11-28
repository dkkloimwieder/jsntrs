//! Lifetime of scopes referenced by interpreted functions.
//!
//! Scopes own their bindings and lexical parents. Functions stored in scopes
//! refer back to captured scopes through `Capture`, which holds a weak
//! reference. The registry keeps captured scopes alive during evaluation.
//! At an evaluation boundary, only scopes reachable from public environments
//! and exported function values stay registered. Dropping an exported value
//! also releases scopes that have become unreachable. A scope that owns every
//! reference to its own capture can be released when the interpreter leaves it.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

use crate::value::{ObjectMap, Sequence, Value};

use super::environment::Scope;
use super::functions::FunctionValue;

type IdentitySet = HashSet<*const (), foldhash::fast::RandomState>;
type IdentityMap<T> = HashMap<*const (), T, foldhash::fast::RandomState>;

#[derive(Default)]
struct Registry {
    scopes: IdentityMap<(Rc<Scope>, Weak<Capture>)>,
    functions: IdentityMap<Weak<RetainedFunction>>,
    environments: IdentityMap<Weak<HostScope>>,
    active: usize,
    #[cfg(test)]
    sweeps: usize,
}

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::default();
}

fn identity<T: ?Sized>(value: &Rc<T>) -> *const () {
    Rc::as_ptr(value).cast()
}

#[derive(Debug)]
pub(super) struct Capture {
    scope: Weak<Scope>,
}

impl Capture {
    pub(super) fn register(scope: &Rc<Scope>) -> Rc<Self> {
        REGISTRY.with_borrow_mut(|registry| {
            let key = identity(scope);
            if let Some(capture) = registry.scopes.get(&key).and_then(|(_, w)| w.upgrade()) {
                return capture;
            }
            let capture = Rc::new(Self {
                scope: Rc::downgrade(scope),
            });
            registry
                .scopes
                .insert(key, (Rc::clone(scope), Rc::downgrade(&capture)));
            capture
        })
    }

    pub(super) fn upgrade(&self) -> Option<Rc<Scope>> {
        self.scope.upgrade()
    }

    pub(super) fn orphaned_scope(&self) -> Option<Weak<Scope>> {
        (self.scope.strong_count() == 1).then(|| self.scope.clone())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // A frame whose captures have all been dropped needs no tracing.
        let removed = REGISTRY.try_with(|registry| {
            registry
                .borrow_mut()
                .scopes
                .remove(&self.scope.as_ptr().cast())
        });
        drop(removed);
    }
}

/// The caller owns the only lexical reference aside from the registry.
/// Account for the capture token and the lambda separately. An escaped
/// function aliases the lambda's existing capture token.
pub(super) fn release_private_scope(scope: &Rc<Scope>) {
    release_scope_if_private(identity(scope), 2);
}

pub(super) fn release_tail_scope(scope: &Weak<Scope>) {
    release_scope_if_private(scope.as_ptr().cast(), 1);
}

fn release_scope_if_private(key: *const (), lexical_owners: usize) {
    let removed = REGISTRY.try_with(|registry| {
        let mut registry = registry.try_borrow_mut().ok()?;
        let (scope, capture) = registry.scopes.get(&key)?;
        let references = capture.strong_count();
        if Rc::strong_count(scope) != lexical_owners
            || references == 0
            || scope.private_lambda_count(capture)? != references
        {
            return None;
        }
        registry.scopes.remove(&key)
    });
    drop(removed);
}

#[derive(Debug)]
pub(super) struct HostScope {
    scope: Weak<Scope>,
}

impl HostScope {
    pub(super) fn register(scope: &Rc<Scope>) -> Rc<Self> {
        let root = Rc::new(Self {
            scope: Rc::downgrade(scope),
        });
        REGISTRY.with_borrow_mut(|registry| {
            registry
                .environments
                .insert(identity(&root), Rc::downgrade(&root));
        });
        root
    }
}

impl Drop for HostScope {
    fn drop(&mut self) {
        let _ = REGISTRY.try_with(|registry| {
            registry
                .borrow_mut()
                .environments
                .remove(&std::ptr::from_ref(self).cast());
        });
        collect_if_idle();
    }
}

/// A function that keeps its captured lexical scopes alive outside evaluation.
#[derive(Debug)]
pub struct RetainedFunction {
    key: *const (),
    pub(super) function: FunctionValue,
}

impl RetainedFunction {
    fn register(key: *const (), function: &FunctionValue) -> Rc<Self> {
        REGISTRY.with_borrow_mut(|registry| {
            if let Some(root) = registry.functions.get(&key).and_then(Weak::upgrade) {
                return root;
            }
            let root = Rc::new(Self {
                key,
                function: function.clone(),
            });
            registry.functions.insert(key, Rc::downgrade(&root));
            root
        })
    }
}

impl Drop for RetainedFunction {
    fn drop(&mut self) {
        let removed = REGISTRY
            .try_with(|registry| {
                let mut registry = registry.borrow_mut();
                registry.functions.remove(&self.key);
                registry.retire_independent_scope(&self.function)
            })
            .ok()
            .flatten();
        if removed.is_none() {
            collect_if_idle();
        }
        drop(removed);
    }
}

impl Registry {
    /// Drop one independent exported scope without scanning the remaining
    /// roots. Check for other lexical owners and edges to other captured scopes.
    fn retire_independent_scope(
        &mut self,
        function: &FunctionValue,
    ) -> Option<(Rc<Scope>, Weak<Capture>)> {
        let capture = function.independent_capture()?;
        if capture.scope.strong_count() != 1 {
            return None;
        }
        let key = capture.scope.as_ptr().cast();
        let (scope, _) = self.scopes.get(&key)?;
        if !scope.has_only_untracked_values() {
            return None;
        }
        let mut parent = scope.parent.as_ref();
        while let Some(scope) = parent {
            if self.scopes.contains_key(&identity(scope)) || !scope.has_only_untracked_values() {
                return None;
            }
            parent = scope.parent.as_ref();
        }
        self.scopes.remove(&key)
    }
}

pub(super) fn is_untracked_leaf(value: &Value) -> bool {
    match value {
        Value::Function(function) => !function.unrooted().captures_scope(),
        Value::Array(_) | Value::Object(_) | Value::Sequence(_) | Value::TailCall(_) => false,
        _ => true,
    }
}

/// Defer collection until the outermost evaluator call has completed.
/// A custom Rust callback can start another evaluation on the same thread.
pub(super) struct EvaluationGuard;

impl EvaluationGuard {
    pub(super) fn enter() -> Self {
        REGISTRY.with_borrow_mut(|registry| registry.active += 1);
        Self
    }
}

impl Drop for EvaluationGuard {
    fn drop(&mut self) {
        let _ = REGISTRY.try_with(|registry| registry.borrow_mut().active -= 1);
        collect_if_idle();
    }
}

pub(super) fn collect_if_idle() {
    let unreachable = REGISTRY.try_with(|registry| {
        let mut registry = registry.borrow_mut();
        if registry.active != 0 || registry.scopes.is_empty() {
            return Vec::new();
        }
        #[cfg(test)]
        {
            registry.sweeps += 1;
        }
        let mut trace = Trace::default();
        for root in registry.functions.values().filter_map(Weak::upgrade) {
            root.function.trace(&mut trace);
        }
        for root in registry.environments.values().filter_map(Weak::upgrade) {
            if let Some(scope) = root.scope.upgrade() {
                trace.scope(scope);
            }
        }
        let reachable = trace.reachable_scopes();
        registry
            .scopes
            .extract_if(|scope, _| !reachable.contains(scope))
            .collect()
    });
    // Dropping an unreachable frame can drop its Capture and unregister a
    // frame. Release those references after the registry borrow has ended.
    drop(unreachable);
}

/// Traverse a mixed graph of lexical scopes, callable payloads, and shared
/// value containers. Iterate through scopes to handle recursive environments.
#[derive(Default)]
pub(super) struct Trace {
    scopes: Vec<Rc<Scope>>,
    seen_scopes: IdentitySet,
    seen_values: IdentitySet,
    values: Vec<Value>,
    functions: Vec<FunctionValue>,
}

impl Trace {
    fn scope(&mut self, scope: Rc<Scope>) {
        if self.seen_scopes.insert(identity(&scope)) {
            self.scopes.push(scope);
        }
    }

    pub(super) fn capture(&mut self, capture: &Capture) {
        if let Some(scope) = capture.upgrade() {
            self.scope(scope);
        }
    }

    pub(super) fn visit_once<T: ?Sized>(&mut self, value: &Rc<T>) -> bool {
        self.seen_values.insert(identity(value))
    }

    pub(super) fn value(&mut self, value: &Value) {
        if may_contain_function(value) {
            self.values.push(value.clone());
        }
    }

    pub(super) fn function(&mut self, function: &FunctionValue) {
        self.functions.push(function.clone());
    }

    fn visit_value(&mut self, value: Value) {
        match value {
            Value::Array(items) if self.visit_once(&items) => {
                for value in items.iter() {
                    self.value(value);
                }
            }
            Value::Object(object) if self.visit_once(&object) => {
                for value in object.values() {
                    self.value(value);
                }
            }
            Value::Sequence(sequence) => {
                for value in &sequence.values {
                    self.value(value);
                }
            }
            Value::Function(function) => function.trace(self),
            Value::TailCall(call) => {
                self.function(&call.func);
                for value in &call.args {
                    self.value(value);
                }
            }
            _ => {}
        }
    }

    fn reachable_scopes(mut self) -> IdentitySet {
        loop {
            if let Some(scope) = self.scopes.pop() {
                if let Some(parent) = &scope.parent {
                    self.scope(Rc::clone(parent));
                }
                scope.for_each_value(|value| self.value(value));
            } else if let Some(function) = self.functions.pop() {
                function.trace(&mut self);
            } else if let Some(value) = self.values.pop() {
                self.visit_value(value);
            } else {
                return self.seen_scopes;
            }
        }
    }
}

fn may_contain_function(value: &Value) -> bool {
    match value {
        Value::Function(function) => function.unrooted().captures_scope(),
        Value::Array(_) | Value::Object(_) | Value::Sequence(_) | Value::TailCall(_) => true,
        _ => false,
    }
}

pub(crate) fn root(value: Value) -> Value {
    if !may_contain_function(&value) || REGISTRY.with_borrow(|registry| registry.scopes.is_empty())
    {
        return value;
    }
    rewrite_functions(&value, |function| {
        function
            .capture_key()
            .map(|key| FunctionValue::Retained(RetainedFunction::register(key, function)))
    })
    .unwrap_or(value)
}

pub(crate) fn unroot(value: &Value) -> Option<Value> {
    if !may_contain_function(value)
        || REGISTRY.with_borrow(|registry| registry.functions.is_empty())
    {
        return None;
    }
    rewrite_functions(value, |function| match function {
        FunctionValue::Retained(root) => Some(root.function.clone()),
        _ => None,
    })
}

// Rebuild only the containers that actually change. Remember shared Rc
// allocations so projecting a native Value does not break aliasing.
#[derive(Clone, Copy)]
enum Container<'a> {
    Array(&'a Rc<[Value]>),
    Object(&'a Rc<ObjectMap>),
    Sequence(&'a Sequence),
}

impl Container<'_> {
    fn key(&self) -> Option<*const ()> {
        match self {
            Self::Array(items) => Some(identity(items)),
            Self::Object(object) => Some(identity(object)),
            Self::Sequence(_) => None,
        }
    }

    fn apply(self, changes: impl Iterator<Item = (usize, Value)>) -> Value {
        match self {
            Self::Array(items) => {
                let mut items = items.to_vec();
                for (index, value) in changes {
                    items[index] = value;
                }
                Value::Array(items.into())
            }
            Self::Object(object) => {
                let mut object = object.as_ref().clone();
                for (index, value) in changes {
                    if let Some((_, slot)) = object.get_index_mut(index) {
                        *slot = value;
                    }
                }
                Value::Object(Rc::new(object))
            }
            Self::Sequence(sequence) => {
                let mut sequence = sequence.clone();
                for (index, value) in changes {
                    sequence.values[index] = value;
                }
                Value::Sequence(Box::new(sequence))
            }
        }
    }
}

enum Rewrite<'a> {
    Visit(usize, &'a Value),
    Finish {
        index: usize,
        container: Container<'a>,
        first_change: usize,
    },
}

fn rewrite_functions(
    value: &Value,
    map: impl Fn(&FunctionValue) -> Option<FunctionValue>,
) -> Option<Value> {
    let mut work = vec![Rewrite::Visit(0, value)];
    let mut changes: Vec<(usize, Value)> = Vec::new();
    let mut rewritten: IdentityMap<Option<Value>> = IdentityMap::default();
    while let Some(step) = work.pop() {
        let (index, container) = match step {
            Rewrite::Visit(index, value) => match value {
                Value::Function(function) => {
                    if let Some(function) = map(function) {
                        changes.push((index, Value::Function(Box::new(function))));
                    }
                    continue;
                }
                Value::Array(items) => (index, Container::Array(items)),
                Value::Object(object) => (index, Container::Object(object)),
                Value::Sequence(sequence) => (index, Container::Sequence(sequence)),
                _ => continue,
            },
            Rewrite::Finish {
                index,
                container,
                first_change,
            } => {
                let key = container.key();
                let updated = (first_change < changes.len())
                    .then(|| container.apply(changes.drain(first_change..)));
                if let Some(key) = key {
                    rewritten.insert(key, updated.clone());
                }
                if let Some(value) = updated {
                    changes.push((index, value));
                }
                continue;
            }
        };

        if let Some(previous) = container.key().and_then(|key| rewritten.get(&key)) {
            if let Some(value) = previous {
                changes.push((index, value.clone()));
            }
            continue;
        }
        work.push(Rewrite::Finish {
            index,
            container,
            first_change: changes.len(),
        });
        match container {
            Container::Array(items) => push_children(&mut work, items.iter()),
            Container::Object(object) => push_children(&mut work, object.values()),
            Container::Sequence(sequence) => push_children(&mut work, sequence.values.iter()),
        }
    }
    changes.pop().map(|(_, value)| value)
}

fn push_children<'a>(
    work: &mut Vec<Rewrite<'a>>,
    children: impl DoubleEndedIterator<Item = &'a Value> + ExactSizeIterator,
) {
    for (index, item) in children.enumerate().rev() {
        if may_contain_function(item) {
            work.push(Rewrite::Visit(index, item));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{CustomFunc, Expression};

    use super::*;

    fn live_scopes() -> usize {
        REGISTRY.with_borrow(|registry| registry.scopes.len())
    }

    fn count_scopes() -> CustomFunc {
        Arc::new(|_, _| Ok(Value::Number(live_scopes() as f64)))
    }

    #[test]
    fn temporary_lambdas_release_scopes_during_evaluation() {
        let expression = Expression::compile(
            "$max($map([1..1000], function($n){($sum($map([$n], function($v){$v}));$countScopes())}))",
        ).unwrap();
        assert_eq!(
            expression
                .evaluate_with_custom_funcs("", &[("countScopes".into(), count_scopes())])
                .unwrap(),
            Value::Number(1.0),
        );
        assert_eq!(live_scopes(), 0);
    }

    #[test]
    fn self_bound_recursive_lambdas_release_scopes_per_item() {
        let sources = [
            (
                "$max($map([1..2048], function($n){($f := function($i){$i = 0 ? $n : $f($i - 1)}; $f(4) = $n ? $countScopes() : $error('bad recursion'))}))",
                "",
                2.0,
            ),
            (
                "$max($map([1..2048], function($n){($f := function(){$countScopes()}; $f())}))",
                "",
                2.0,
            ),
            (
                "$max(items.($f := function(){$.x}; $f(); $countScopes()))",
                &format!(r#"{{"items":[{}]}}"#, vec![r#"{"x":1}"#; 2048].join(",")),
                1.0,
            ),
        ];
        for (source, input, expected_peak) in sources {
            let expression = Expression::compile(source).unwrap();
            let peak = expression
                .evaluate_with_custom_funcs(input, &[("countScopes".into(), count_scopes())])
                .unwrap();
            assert_eq!(peak, Value::Number(expected_peak), "{source}");
            assert_eq!(live_scopes(), 0);
        }
    }

    #[test]
    fn self_bound_scopes_release_when_an_iteration_errors() {
        let peak = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&peak);
        let count: CustomFunc = Arc::new(move |_, _| {
            observed.fetch_max(live_scopes(), Ordering::Relaxed);
            Ok(Value::Undefined)
        });
        let expression = Expression::compile(
            "$map([1..2048], function($n){($f := function(){$n}; $countScopes(); $n = 1024 ? $error('stop') : $f())})",
        )
        .unwrap();
        assert!(
            expression
                .evaluate_with_custom_funcs("", &[("countScopes".into(), count)])
                .is_err()
        );
        assert_eq!(peak.load(Ordering::Relaxed), 2);
        assert_eq!(live_scopes(), 0);
    }

    #[test]
    fn aliases_can_outlive_their_binding_scope() {
        for source in [
            "($f := function(){42}; $f)",
            "($f := function(){42}; ($n := 0; function(){$f()}))",
            "($f := function(){42}; {'saved': $f}.(function(){$.saved()}))",
        ] {
            let value = Expression::compile(source).unwrap().evaluate("").unwrap();
            assert_eq!(
                Expression::compile("$saved()")
                    .unwrap()
                    .evaluate_with_vars("", &[("saved".into(), value)])
                    .unwrap(),
                Value::Number(42.0),
                "{source}",
            );
            assert_eq!(live_scopes(), 0);
        }

        thread_local! {
            static STASHED: RefCell<Option<Value>> = const { RefCell::new(None) };
        }
        let stash: CustomFunc = Arc::new(|args, _| {
            STASHED.with_borrow_mut(|saved| *saved = args.first().cloned());
            Ok(Value::Undefined)
        });
        let expression = Expression::compile("($f := function(){42}; $stash($f); 0)").unwrap();
        expression
            .evaluate_with_custom_funcs("", &[("stash".into(), stash)])
            .unwrap();
        let saved = STASHED.with_borrow_mut(Option::take).unwrap();
        assert_eq!(
            Expression::compile("$saved()")
                .unwrap()
                .evaluate_with_vars("", &[("saved".into(), saved)])
                .unwrap(),
            Value::Number(42.0),
        );
        assert_eq!(live_scopes(), 0);
    }

    #[test]
    fn dropping_independent_exported_lambdas_does_not_trace_other_roots() {
        let expression =
            Expression::compile("$map([1..1024], function($n){function(){$n}})").unwrap();
        let functions = expression.evaluate("").unwrap();
        assert_eq!(functions.as_array().unwrap().len(), 1024);
        assert_eq!(live_scopes(), 1024);
        let sweeps = REGISTRY.with_borrow(|registry| registry.sweeps);
        drop(functions);
        assert_eq!(live_scopes(), 0);
        assert_eq!(REGISTRY.with_borrow(|registry| registry.sweeps), sweeps);
    }
}
