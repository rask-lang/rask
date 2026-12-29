// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Scope tree for name resolution.

use std::collections::HashMap;
use crate::symbol::SymbolId;
use crate::error::ResolveError;
use rask_ast::Span;

/// Unique identifier for a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScopeId(pub u32);

impl ScopeId {
    /// Builtins and the stdlib.
    pub const GLOBAL: ScopeId = ScopeId(0);
    /// The package being built: its declarations and its imports.
    pub const ROOT: ScopeId = ScopeId(1);
}

/// The kind of scope.
#[derive(Debug, Clone)]
pub enum ScopeKind {
    /// Global scope: builtins and the stdlib.
    Global,
    /// One package's own top-level names and imports, the root's included.
    /// Its parent is the global scope, so every package sees builtins and the
    /// stdlib, and no package sees another's names.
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
    /// A stdlib template's copy resolves as stdlib code, from the global
    /// scope, and also names the program's types it was written out for
    /// (`csv_shape<Row>`). While set, a name the chain doesn't have is looked
    /// up in the root scope last, so the stdlib's own names still win.
    see_root: bool,
    /// Top-level symbols the code resolving now can't see: the stdlib's
    /// private declarations, while program code resolves. By symbol, not
    /// name, so a program's own `hex_digit` still answers.
    hidden_symbols: std::collections::HashSet<SymbolId>,
}

impl ScopeTree {
    /// A global scope and the root package's scope below it.
    pub fn new() -> Self {
        let global = Scope {
            id: ScopeId::GLOBAL,
            parent: None,
            kind: ScopeKind::Global,
            bindings: HashMap::new(),
        };
        let root = Scope {
            id: ScopeId::ROOT,
            parent: Some(ScopeId::GLOBAL),
            kind: ScopeKind::Package,
            bindings: HashMap::new(),
        };
        Self {
            scopes: vec![global, root],
            current: ScopeId::GLOBAL,
            see_root: false,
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

    /// A new top-level scope for a dependency, below the global one. Doesn't
    /// enter it.
    pub fn package_scope(&mut self) -> ScopeId {
        let id = ScopeId(self.scopes.len() as u32);
        self.scopes.push(Scope { id, parent: Some(ScopeId::GLOBAL), kind: ScopeKind::Package, bindings: HashMap::new() });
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

    /// The top-level scope the current one sits in: a package's, or the
    /// global scope for stdlib code.
    pub fn top_level(&self) -> ScopeId {
        let mut id = self.current;
        while let Some(scope) = self.scopes.get(id.0 as usize) {
            match (&scope.kind, scope.parent) {
                (ScopeKind::Package, _) | (_, None) => return id,
                (_, Some(parent)) => id = parent,
            }
        }
        id
    }

    /// Get a scope by ID.
    pub fn get(&self, id: ScopeId) -> Option<&Scope> {
        self.scopes.get(id.0 as usize)
    }

    /// The scopes a lookup from here searches, innermost first.
    fn chain(&self) -> impl Iterator<Item = &Scope> {
        let mut scope_id = Some(self.current);
        let mut root_seen = false;
        std::iter::from_fn(move || {
            let id = match scope_id {
                Some(id) => id,
                None if self.see_root && !root_seen => {
                    root_seen = true;
                    ScopeId::ROOT
                }
                None => return None,
            };
            let scope = self.scopes.get(id.0 as usize)?;
            root_seen |= id == ScopeId::ROOT;
            scope_id = scope.parent;
            Some(scope)
        })
    }

    /// Look up a name in the current scope chain.
    pub fn lookup(&self, name: &str) -> Option<SymbolId> {
        for scope in self.chain() {
            if let Some(&symbol) = scope.bindings.get(name) {
                if scope.parent.is_none() && self.hidden_symbols.contains(&symbol) {
                    return None;
                }
                return Some(symbol);
            }
        }
        None
    }

    /// Resolve the way a stdlib template's copy does: see `see_root`.
    /// Returns the previous setting.
    pub fn set_see_root(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.see_root, on)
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
        self.chain()
            .flat_map(move |scope| {
                let global = scope.parent.is_none();
                scope
                    .bindings
                    .iter()
                    .filter(move |(_, sym)| !(global && self.hidden_symbols.contains(*sym)))
                    .map(|(n, _)| n.as_str())
            })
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
