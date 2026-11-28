//! Lexical bindings and the call state of the active evaluation.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use compact_str::CompactString;

use crate::error::JsonataError;
use crate::value::Value;

use super::closure_scopes::{self, Capture, HostScope};

type BindingsMap = HashMap<CompactString, Value, foldhash::fast::RandomState>;

/// Maximum recursive call depth before U1001.
pub const DEFAULT_MAX_CALL_DEPTH: u32 = 100;

#[derive(Debug)]
pub(crate) struct CallCounter {
    pub depth: Cell<u32>,
    pub eval_depth: Cell<u32>,
    pub max: u32,
}

impl Default for CallCounter {
    fn default() -> Self {
        Self {
            depth: Cell::new(0),
            eval_depth: Cell::new(0),
            max: DEFAULT_MAX_CALL_DEPTH,
        }
    }
}

#[derive(Debug)]
pub(super) struct Scope {
    pub(super) parent: Option<Rc<Scope>>,
    bindings: RefCell<BindingsMap>,
    cache: RefCell<Vec<(CompactString, CachedBinding)>>,
    generation: Rc<Cell<u64>>,
    cache_gen: Cell<u64>,
    capture_created: Cell<bool>,
}

#[derive(Debug)]
enum CachedBinding {
    Value(Value),
    Scope(Weak<Scope>),
}

impl CachedBinding {
    fn new(value: &Value, scope: &Rc<Scope>) -> Self {
        match value {
            Value::Array(_) | Value::Object(_) | Value::Sequence(_) | Value::TailCall(_) => {
                Self::Scope(Rc::downgrade(scope))
            }
            Value::Function(function) if function.unrooted().captures_scope() => {
                Self::Scope(Rc::downgrade(scope))
            }
            _ => Self::Value(value.clone()),
        }
    }

    fn value(&self, name: &str) -> Option<Value> {
        match self {
            Self::Value(value) => Some(value.clone()),
            Self::Scope(scope) => scope.upgrade()?.bindings.borrow().get(name).cloned(),
        }
    }
}

impl Scope {
    fn new(parent: Option<Rc<Self>>) -> Rc<Self> {
        let generation = parent.as_ref().map_or_else(
            || Rc::new(Cell::new(0)),
            |scope| Rc::clone(&scope.generation),
        );
        let cache_gen = Cell::new(generation.get());
        Rc::new(Self {
            parent,
            bindings: RefCell::new(BindingsMap::default()),
            cache: RefCell::new(Vec::new()),
            generation,
            cache_gen,
            capture_created: Cell::new(false),
        })
    }

    pub(super) fn for_each_value(&self, mut visit: impl FnMut(&Value)) {
        for value in self.bindings.borrow().values() {
            visit(value);
        }
    }

    pub(super) fn private_lambda_count(&self, capture: &Weak<Capture>) -> Option<usize> {
        let bindings = self.bindings.try_borrow().ok()?;
        Some(
            bindings
                .values()
                .filter(|value| {
                    matches!(value, Value::Function(function) if function.private_lambda_binding(capture))
                })
                .count(),
        )
    }

    pub(super) fn has_only_untracked_values(&self) -> bool {
        self.bindings
            .try_borrow()
            .is_ok_and(|bindings| bindings.values().all(closure_scopes::is_untracked_leaf))
    }
}

/// Evaluation environment with lexical bindings and per-evaluation call state.
#[derive(Debug)]
pub struct Environment {
    lexical: Rc<Scope>,
    // Host-created environments remain roots even when their functions flow
    // through multiple evaluations. Interpreter scopes are traced from
    // the functions that survive an evaluation.
    host_scope: Option<Rc<HostScope>>,
    calls: Rc<CallCounter>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Environment {
    /// Create a root environment with no bindings.
    pub fn new() -> Self {
        let mut env = Self::stdlib_root();
        env.host_scope = Some(HostScope::register(&env.lexical));
        env
    }

    pub(crate) fn stdlib_root() -> Self {
        Self {
            lexical: Scope::new(None),
            host_scope: None,
            calls: Rc::default(),
            cancel: None,
        }
    }

    pub(crate) fn reserve_bindings(&self, additional: usize) {
        self.lexical.bindings.borrow_mut().reserve(additional);
    }

    /// Create the root scope for a public evaluation.
    pub(crate) fn new_eval_child(parent: &Environment) -> Self {
        Self {
            lexical: Scope::new(Some(Rc::clone(&parent.lexical))),
            host_scope: None,
            calls: Rc::default(),
            cancel: parent.cancel.clone(),
        }
    }

    /// Create a child scope inheriting from parent.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Preserve the public ownership-taking signature"
    )]
    pub fn new_child(parent: Rc<Environment>) -> Self {
        let mut child = Self::subscope(&parent);
        child.host_scope = Some(HostScope::register(&child.lexical));
        child
    }

    /// Create a scope for an interpreter block or other internal construct.
    pub(crate) fn subscope(&self) -> Self {
        self.with_scope(Scope::new(Some(Rc::clone(&self.lexical))))
    }

    pub(super) fn capture(&self) -> Rc<Capture> {
        let capture = Capture::register(&self.lexical);
        self.lexical.capture_created.set(true);
        capture
    }

    /// Pair a captured lexical frame with the current invocation's limits.
    pub(super) fn captured_scope(&self, capture: &Capture) -> Option<Rc<Self>> {
        Some(Rc::new(self.with_scope(capture.upgrade()?)))
    }

    pub(super) fn call_scope(&self, capture: &Capture) -> Option<Self> {
        Some(self.with_scope(Scope::new(Some(capture.upgrade()?))))
    }

    fn with_scope(&self, lexical: Rc<Scope>) -> Self {
        Self {
            lexical,
            host_scope: None,
            calls: Rc::clone(&self.calls),
            cancel: self.cancel.clone(),
        }
    }

    /// Set a variable in this environment.
    pub fn bind(&self, name: impl Into<CompactString>, value: Value) {
        // A host-owned Value is a root. The copy stored inside a scope is
        // instead reached through that scope, so cycles have no owner root.
        let (internal, source) = match closure_scopes::unroot(&value) {
            Some(internal) => (internal, Some(value)),
            None => (value, None),
        };
        let previous = self
            .lexical
            .bindings
            .borrow_mut()
            .insert(name.into(), internal);
        self.lexical
            .generation
            .set(self.lexical.generation.get().wrapping_add(1));
        drop(previous);
        drop(source);
        if self.host_scope.is_some() {
            closure_scopes::collect_if_idle();
        }
    }

    /// Look up a variable and return a value that keeps any captures alive.
    pub fn lookup(&self, name: &str) -> Option<Value> {
        self.lookup_binding(name).map(closure_scopes::root)
    }

    pub(crate) fn lookup_binding(&self, name: &str) -> Option<Value> {
        let scope = &self.lexical;
        if let Some(value) = scope.bindings.borrow().get(name) {
            return Some(value.clone());
        }
        let generation = scope.generation.get();
        if scope.cache_gen.get() == generation {
            for (key, value) in &*scope.cache.borrow() {
                if key == name {
                    return value.value(name);
                }
            }
        } else {
            scope.cache.borrow_mut().clear();
            scope.cache_gen.set(generation);
        }
        let mut current = scope.parent.as_ref();
        while let Some(parent) = current {
            if let Some(value) = parent.bindings.borrow().get(name) {
                let result = value.clone();
                scope
                    .cache
                    .borrow_mut()
                    .push((CompactString::from(name), CachedBinding::new(value, parent)));
                return Some(result);
            }
            current = parent.parent.as_ref();
        }
        None
    }

    /// Return the binding and its lexical frame for parent navigation.
    pub(crate) fn lookup_with_env(
        env: &Rc<Environment>,
        name: &str,
    ) -> Option<(Value, Rc<Environment>)> {
        let mut scope = &env.lexical;
        loop {
            if let Some(value) = scope.bindings.borrow().get(name) {
                let frame = if Rc::ptr_eq(scope, &env.lexical) {
                    Rc::clone(env)
                } else {
                    Rc::new(env.with_scope(Rc::clone(scope)))
                };
                return Some((value.clone(), frame));
            }
            scope = scope.parent.as_ref()?;
        }
    }

    pub(crate) fn lookup_direct(&self, name: &str) -> Option<Value> {
        self.lexical.bindings.borrow().get(name).cloned()
    }

    pub(crate) fn parent(&self) -> Option<Rc<Self>> {
        self.lexical
            .parent
            .as_ref()
            .map(|parent| Rc::new(self.with_scope(Rc::clone(parent))))
    }

    pub(crate) fn call_counter(&self) -> &CallCounter {
        &self.calls
    }

    pub(crate) fn incr_eval_depth(&self, max_depth: u32) -> Result<(), JsonataError> {
        let depth = self.calls.eval_depth.get() + 1;
        if depth > max_depth {
            return Err(JsonataError::new(
                "D3121",
                "$eval: maximum nesting depth exceeded",
            ));
        }
        self.calls.eval_depth.set(depth);
        Ok(())
    }

    pub(crate) fn decr_eval_depth(&self) {
        let depth = self.calls.eval_depth.get();
        self.calls.eval_depth.set(depth.saturating_sub(1));
    }

    pub(crate) fn set_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = Some(cancel);
    }

    /// Set the cancellation token for a harness that drives the evaluator directly.
    #[cfg(feature = "internals")]
    #[doc(hidden)]
    pub fn set_cancel_token(&mut self, cancel: Arc<AtomicBool>) {
        self.set_cancel(cancel);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    }

    /// Poll cancellation every 1024 iterations of a function-free loop.
    #[inline]
    pub(crate) fn poll_cancelled(&self, i: usize) -> Result<(), JsonataError> {
        if i.is_multiple_of(1024) && self.is_cancelled() {
            return Err(JsonataError::new("D3001", "evaluation cancelled"));
        }
        Ok(())
    }

    pub(crate) fn for_each_direct<F: FnMut(&str, &Value)>(&self, mut f: F) {
        for (name, value) in self.lexical.bindings.borrow().iter() {
            f(name, value);
        }
    }

    #[must_use]
    pub(crate) fn shallow_clone(&self) -> Self {
        let lexical = Scope::new(self.lexical.parent.clone());
        lexical
            .bindings
            .borrow_mut()
            .clone_from(&self.lexical.bindings.borrow());
        self.with_scope(lexical)
    }
}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // An uncaptured scope never needs the registry. A live descendant or
        // another Environment using these bindings contributes a third owner.
        if self.host_scope.is_none()
            && self.lexical.capture_created.get()
            && Rc::strong_count(&self.lexical) == 2
        {
            closure_scopes::release_private_scope(&self.lexical);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_lookup_missing() {
        let env = Environment::new();
        assert!(env.lookup("x").is_none());
    }

    #[test]
    fn bind_and_lookup() {
        let env = Environment::new();
        env.bind("x", Value::Number(42.0));
        assert_eq!(env.lookup("x"), Some(Value::Number(42.0)));
    }

    /// A rebind anywhere in the chain invalidates descendants' lookup
    /// caches — the second lookup used to serve the stale cached value
    /// (gnata-eci.7).
    #[test]
    fn ancestor_rebind_invalidates_descendant_cache() {
        let root = Rc::new({
            let e = Environment::new();
            e.bind("x", Value::Number(1.0));
            e
        });
        let child = Rc::new(Environment::new_child(Rc::clone(&root)));
        assert_eq!(child.lookup("x"), Some(Value::Number(1.0)));
        root.bind("x", Value::Number(2.0));
        assert_eq!(child.lookup("x"), Some(Value::Number(2.0)));

        // A fresh shadow in an intermediate scope also wins over a
        // grandparent value the grandchild had cached.
        let grandchild = Rc::new(Environment::new_child(Rc::clone(&child)));
        assert_eq!(grandchild.lookup("x"), Some(Value::Number(2.0)));
        child.bind("x", Value::Number(3.0));
        assert_eq!(grandchild.lookup("x"), Some(Value::Number(3.0)));
    }

    #[test]
    fn child_inherits_parent() {
        let root = Environment::new();
        root.bind("x", Value::Number(1.0));
        let parent = Rc::new(root);
        let child = Environment::new_child(Rc::clone(&parent));
        assert_eq!(child.lookup("x"), Some(Value::Number(1.0)));
    }

    #[test]
    fn child_shadows_parent() {
        let root = Environment::new();
        root.bind("x", Value::Number(1.0));
        let parent = Rc::new(root);
        let child = Environment::new_child(Rc::clone(&parent));
        child.bind("x", Value::Number(2.0));
        assert_eq!(child.lookup("x"), Some(Value::Number(2.0)));
    }

    #[test]
    fn shared_call_counter() {
        let root = Environment::new();
        let parent = Rc::new(root);
        let child = Environment::new_child(Rc::clone(&parent));
        parent.calls.depth.set(5);
        assert_eq!(child.calls.depth.get(), 5);
    }

    #[test]
    fn lookup_direct_no_parent() {
        let root = Environment::new();
        root.bind("x", Value::Number(1.0));
        let parent = Rc::new(root);
        let child = Environment::new_child(parent);
        assert!(child.lookup_direct("x").is_none());
    }

    #[test]
    fn cancellation() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut env = Environment::new();
        env.set_cancel(Arc::clone(&cancel));
        assert!(!env.is_cancelled());
        cancel.store(true, Ordering::Relaxed);
        assert!(env.is_cancelled());
    }

    #[test]
    fn bind_through_rc() {
        let env = Rc::new(Environment::new());
        env.bind("x", Value::Number(42.0));
        assert_eq!(env.lookup("x"), Some(Value::Number(42.0)));
    }

    #[test]
    fn lookup_cache_populated_on_parent_hit() {
        let root = Environment::new();
        root.bind("builtin", Value::Number(99.0));
        let e1 = Rc::new(root);
        let e2 = Rc::new(Environment::new_child(Rc::clone(&e1)));
        let child = Environment::new_child(Rc::clone(&e2));

        // First lookup walks the chain (depth 2)
        assert_eq!(child.lookup("builtin"), Some(Value::Number(99.0)));
        // Cache should now have the entry
        assert_eq!(child.lexical.cache.borrow().len(), 1);
        assert_eq!(child.lexical.cache.borrow()[0].0, "builtin");
        // Second lookup hits the cache (no chain walk)
        assert_eq!(child.lookup("builtin"), Some(Value::Number(99.0)));
    }

    #[test]
    fn lookup_cache_not_used_for_local() {
        let root = Environment::new();
        root.bind("x", Value::Number(1.0));
        let env = Rc::new(root);
        let child = Environment::new_child(env);
        child.bind("x", Value::Number(2.0));

        // Local binding should be returned, not cached parent value
        assert_eq!(child.lookup("x"), Some(Value::Number(2.0)));
        // Cache should be empty (local hit doesn't populate cache)
        assert!(child.lexical.cache.borrow().is_empty());
    }

    #[test]
    fn lookup_with_env_iterative() {
        let root = Environment::new();
        root.bind("x", Value::Number(1.0));
        let e1 = Rc::new(root);
        let e2 = Rc::new(Environment::new_child(Rc::clone(&e1)));
        let e3 = Rc::new(Environment::new_child(Rc::clone(&e2)));

        let (val, env) = Environment::lookup_with_env(&e3, "x").unwrap();
        assert_eq!(val, Value::Number(1.0));
        // Should find it in e1 (root)
        assert!(Rc::ptr_eq(&env.lexical, &e1.lexical));
    }

    #[test]
    fn cached_ancestor_binding_does_not_keep_replaced_closure_alive() {
        let root = Rc::new(Environment::new());
        let child = Environment::new_child(Rc::clone(&root));
        let input = Value::from_json_str(r#"{"x":2}"#).unwrap();
        let Value::Object(input_rc) = &input else {
            unreachable!()
        };
        let weak = Rc::downgrade(input_rc);
        let function = crate::Expression::compile("function(){$}")
            .unwrap()
            .evaluate_value(&input)
            .unwrap();
        drop(input);
        root.bind("function", function);
        assert!(child.lookup("function").unwrap().is_function());
        assert!(weak.upgrade().is_some());

        root.bind("function", Value::Undefined);
        assert!(weak.upgrade().is_none());
    }
}
