// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Scope tree for name resolution.

use std::collections::HashMap;
use crate::symbol::SymbolId;
use crate::error::ResolveError;
use rask_ast::Span;

/// Unique identifier for a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScopeId(pub u32);

/// The kind of scope.
#[derive(Debug, Clone)]
pub enum ScopeKind {
    /// Global scope: builtins, the stdlib and the root package.
    Global,
    /// A dependency package's own top-level names. Its parent is the global
    /// scope, so the package still sees builtins and the stdlib.
    Package,
    /// Function scope.
    Function(SymbolId),
    /// Block scope (within a function).
    Block,
    /// Loop scope (for break/continue validation).
    Loop { label: Option<String> },
    /// A `comptime for` body: a loop for `break` and `continue`, which
    /// carry no value out of it (ctrl.comptime/CT70).
    ComptimeLoop,
    /// Closure scope.
    Closure,
}

/// A scope in the scope tree.
#[derive(Debug)]
pub struct Scope {
    pub id: ScopeId,
    pub parent: Option<ScopeId>,
    pub kind: ScopeKind,
    pub bindings: HashMap<String, SymbolId>,
}

/// Tree of scopes for name lookup.
#[derive(Debug)]
pub struct ScopeTree {
    scopes: Vec<Scope>,
    current: ScopeId,
    /// Top-level names that answer differently while the stdlib's bodies
    /// resolve: those the program redeclared over a stdlib or builtin one.
    stdlib_view: HashMap<String, SymbolId>,
    /// Top-level names the code resolving now can't see: the root package's
    /// own, while a dependency's declarations resolve.
    hidden: std::collections::HashSet<String>,
    /// Top-level symbols the code resolving now can't see: the stdlib's
    /// private declarations, while program code resolves. By symbol, not
    /// name, so a program's own `hex_digit` still answers.
    hidden_symbols: std::collections::HashSet<SymbolId>,
}

impl ScopeTree {
    /// Create a new scope tree with a global scope.
    pub fn new() -> Self {
        let global = Scope {
            id: ScopeId(0),
            parent: None,
            kind: ScopeKind::Global,
            bindings: HashMap::new(),
        };
        Self {
            scopes: vec![global],
            current: ScopeId(0),
            stdlib_view: HashMap::new(),
            hidden: std::collections::HashSet::new(),
            hidden_symbols: std::collections::HashSet::new(),
        }
    }

    /// Push a new scope.
    pub fn push(&mut self, kind: ScopeKind) -> ScopeId {
        let id = ScopeId(self.scopes.len() as u32);
        let scope = Scope {
            id,
            parent: Some(self.current),
            kind,
            bindings: HashMap::new(),
        };
        self.scopes.push(scope);
        self.current = id;
        id
    }

    /// A new top-level scope for a package, below the global one. Doesn't
    /// enter it.
    pub fn package_scope(&mut self) -> ScopeId {
        let id = ScopeId(self.scopes.len() as u32);
        self.scopes.push(Scope { id, parent: Some(ScopeId(0)), kind: ScopeKind::Package, bindings: HashMap::new() });
        id
    }

    /// Make `id` the current scope. For moving between top-level scopes, not
    /// for nesting: `push` and `pop` do that.
    pub fn enter(&mut self, id: ScopeId) {
        self.current = id;
    }

    /// Pop the current scope and return to parent.
    pub fn pop(&mut self) {
        if let Some(scope) = self.scopes.get(self.current.0 as usize) {
            if let Some(parent) = scope.parent {
                self.current = parent;
            }
        }
    }

    /// Get the current scope ID.
    pub fn current(&self) -> ScopeId {
        self.current
    }

    /// Get a scope by ID.
    #[allow(dead_code)]
    pub fn get(&self, id: ScopeId) -> Option<&Scope> {
        self.scopes.get(id.0 as usize)
    }

    /// Look up a name in the current scope chain.
    pub fn lookup(&self, name: &str) -> Option<SymbolId> {
        let mut scope_id = Some(self.current);
        while let Some(id) = scope_id {
            if let Some(scope) = self.scopes.get(id.0 as usize) {
                if scope.parent.is_none() {
                    if let Some(&symbol) = self.stdlib_view.get(name) {
                        return Some(symbol);
                    }
                }
                if let Some(&symbol) = scope.bindings.get(name) {
                    if scope.parent.is_none()
                        && (self.hidden.contains(name) || self.hidden_symbols.contains(&symbol))
                    {
                        return None;
                    }
                    return Some(symbol);
                }
                scope_id = scope.parent;
            } else {
                break;
            }
        }
        None
    }

    /// The top-level bindings as they stand now.
    pub fn globals(&self) -> HashMap<String, SymbolId> {
        self.scopes[0].bindings.clone()
    }

    /// Resolve as the stdlib sees the top level: each name in `before` that
    /// has since been rebound answers with its old symbol. The stdlib can't
    /// know the program, so a program's own `skip` mustn't capture the
    /// stdlib's call to the builtin. Names the program added stay visible:
    /// a stdlib template's copy names the program's types. `None` ends it.
    pub fn set_stdlib_view(&mut self, before: Option<&HashMap<String, SymbolId>>) {
        self.stdlib_view = match before {
            Some(before) => before
                .iter()
                .filter(|(name, sym)| self.scopes[0].bindings.get(*name) != Some(*sym))
                .map(|(name, sym)| (name.clone(), *sym))
                .collect(),
            None => HashMap::new(),
        };
    }

    /// Hide these top-level names until the next call; an empty set shows
    /// them all again.
    pub fn set_hidden(&mut self, names: std::collections::HashSet<String>) -> std::collections::HashSet<String> {
        std::mem::replace(&mut self.hidden, names)
    }

    /// Hide these top-level symbols until the next call.
    pub fn set_hidden_symbols(
        &mut self,
        symbols: std::collections::HashSet<SymbolId>,
    ) -> std::collections::HashSet<SymbolId> {
        std::mem::replace(&mut self.hidden_symbols, symbols)
    }

    /// Every name visible from the current scope, innermost first.
    pub fn visible_names(&self) -> impl Iterator<Item = &str> {
        let mut scope_id = Some(self.current);
        std::iter::from_fn(move || {
            let scope = self.scopes.get(scope_id?.0 as usize)?;
            let global = scope.parent.is_none();
            scope_id = scope.parent;
            Some(
                scope
                    .bindings
                    .iter()
                    .filter(move |(n, sym)| {
                        !(global && (self.hidden.contains(*n) || self.hidden_symbols.contains(*sym)))
                    })
                    .map(|(n, _)| n.as_str()),
            )
        })
        .flatten()
    }

    /// Define a name in the current scope.
    /// Shadowing is allowed - a new binding replaces the previous one.
    pub fn define(&mut self, name: String, symbol: SymbolId, _span: Span) -> Result<(), ResolveError> {
        let scope = &mut self.scopes[self.current.0 as usize];
        // Shadowing is allowed in Rask - just replace the existing binding
        scope.bindings.insert(name, symbol);
        Ok(())
    }

    /// Whether the loop an unlabelled `break` here leaves is a `comptime for`.
    pub fn innermost_loop_is_comptime(&self) -> bool {
        self.find_loop_scope(None)
            .and_then(|id| self.scopes.get(id.0 as usize))
            .is_some_and(|s| matches!(s.kind, ScopeKind::ComptimeLoop))
    }

    /// Check if we're currently inside a loop.
    pub fn in_loop(&self) -> bool {
        self.find_loop_scope(None).is_some()
    }

    /// Check if a labeled loop exists in the scope chain.
    pub fn label_in_scope(&self, label: &str) -> bool {
        self.find_loop_scope(Some(label)).is_some()
    }

    /// Every loop label `break`/`continue` here could name, innermost first.
    /// Stops at the enclosing function, same as label lookup.
    pub fn labels_in_scope(&self) -> Vec<String> {
        let mut labels = Vec::new();
        let mut scope_id = Some(self.current);
        while let Some(id) = scope_id {
            let Some(scope) = self.scopes.get(id.0 as usize) else { break };
            if let ScopeKind::Loop { label: Some(l) } = &scope.kind {
                labels.push(l.clone());
            }
            if matches!(scope.kind, ScopeKind::Function(_) | ScopeKind::Closure) {
                break;
            }
            scope_id = scope.parent;
        }
        labels
    }

    /// Find a loop scope in the chain, optionally matching a label.
    fn find_loop_scope(&self, label: Option<&str>) -> Option<ScopeId> {
        let mut scope_id = Some(self.current);
        while let Some(id) = scope_id {
            if let Some(scope) = self.scopes.get(id.0 as usize) {
                match (&scope.kind, label) {
                    (ScopeKind::Loop { .. } | ScopeKind::ComptimeLoop, None) => return Some(id), // Any loop matches
                    (ScopeKind::Loop { label: Some(ll) }, Some(l)) if l == ll => return Some(id),
                    _ => {}
                }
                // Stop at function boundaries for break/continue. A closure is
                // one: its body runs when it's called, maybe after the loop
                // around it has finished, so it can't leave that loop.
                if matches!(scope.kind, ScopeKind::Function(_) | ScopeKind::Closure) {
                    return None;
                }
                scope_id = scope.parent;
            } else {
                break;
            }
        }
        None
    }

    /// Check if we're inside a function.
    pub fn in_function(&self) -> bool {
        let mut scope_id = Some(self.current);
        while let Some(id) = scope_id {
            if let Some(scope) = self.scopes.get(id.0 as usize) {
                if matches!(scope.kind, ScopeKind::Function(_)) {
                    return true;
                }
                scope_id = scope.parent;
            } else {
                break;
            }
        }
        false
    }
}

impl Default for ScopeTree {
    fn default() -> Self {
        Self::new()
    }
}
