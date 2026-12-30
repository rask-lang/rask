// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Borrow checking, scope management, and ESAD (Expression-Scoped Access Discipline).

use std::collections::HashMap;

use rask_ast::expr::{CallArg, Expr, ExprKind};
use rask_ast::stmt::StmtKind;
use rask_ast::Span;
use rask_ast::ty::TypeExpr;

use rask_types::Type;

use super::errors::TypeError;
use rask_types::{TypeDef, SelfParam};
use super::TypeChecker;

// ============================================================================
// Borrow Tracking for Aliasing Detection
// ============================================================================

/// Borrow mode for active borrows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BorrowMode {
    Shared,    // Read-only borrow
    Exclusive, // Mutable borrow
}

/// An active borrow tracked during expression evaluation.
#[derive(Debug, Clone)]
pub(crate) struct ActiveBorrow {
    pub(crate) var_name: String,
    pub(crate) mode: BorrowMode,
    pub(crate) span: Span,
    /// The method call holding the loan, re-judged once types are solved
    /// (`validate_pending_aliasing`).
    pub(crate) call: LendingCall,
}

/// A method call lending its receiver: what's needed to judge the loan
/// once the receiver and the answer have types.
#[derive(Debug, Clone)]
pub(crate) struct LendingCall {
    pub(crate) id: rask_ast::NodeId,
    pub(crate) span: Span,
    pub(crate) receiver_ty: Type,
    pub(crate) method: String,
    /// Each argument that isn't a closure literal: its node and span.
    pub(crate) args: Vec<(rask_ast::NodeId, Span)>,
}

/// What a closure does with a name a call has lent.
#[derive(Debug, Clone)]
pub(crate) enum ClosureAccess {
    Read,
    /// Calls `method` on it, with the receiver's type as the closure saw it.
    Method(Type, String),
}

/// A closure access that collided with a loan while the body was walked,
/// when method results and literals were still open. Judged in
/// `validate_pending_aliasing`.
#[derive(Debug, Clone)]
pub(crate) struct PendingAliasing {
    pub(crate) var: String,
    pub(crate) access: ClosureAccess,
    pub(crate) access_span: Span,
    pub(crate) borrow: ActiveBorrow,
}

impl TypeChecker {
    // ------------------------------------------------------------------------
    // Scope Management
    // ------------------------------------------------------------------------

    pub(super) fn push_scope(&mut self) {
        self.local_types.push(HashMap::new());
        self.comptime_string_names.push(HashMap::new());
    }

    pub(super) fn pop_scope(&mut self) {
        self.local_types.pop();
        // Leave at least the module scope: `pop_scope` is called in a few
        // places that never pushed, and an empty stack has no innermost to
        // record a binding in.
        if self.comptime_string_names.len() > 1 {
            self.comptime_string_names.pop();
        }
    }

    /// Record whether `name` holds a string the compiler will know (CT53).
    pub(super) fn note_comptime_string(&mut self, name: &str, known: bool) {
        if let Some(scope) = self.comptime_string_names.last_mut() {
            scope.insert(name.to_string(), known);
        }
    }

    /// Innermost binding of `name` wins, the way a lookup does.
    pub(super) fn is_comptime_string(&self, name: &str) -> bool {
        self.comptime_string_names
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .copied()
            .unwrap_or(false)
    }

    pub(super) fn define_local(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::Mut));
        }
    }

    /// Define a `with v[a..b] as part` binding (`BindingKind::WithView`).
    pub(super) fn define_with_view(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::WithView));
        }
    }

    /// Define a `mutate` parameter: writable, but see `BindingKind::MutateParam`.
    pub(super) fn define_mutate_param(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::MutateParam));
        }
    }

    /// Define a default (read-only) parameter. Use `define_local` for `mutate`/`take` params.
    pub(super) fn define_local_param(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::Param));
        }
    }

    /// Define a `let` binding. Deep-immutable: rebinding, index/field assign,
    /// and mutating method calls all forbidden.
    pub(super) fn define_local_const(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::Let));
        }
    }

    /// Define a module-level `const`. One instance for the whole program.
    pub(super) fn define_local_module_const(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::ModuleConst));
        }
    }

    /// Define a read-only with-binding (`with expr as v`). Same deep
    /// immutability as `let`, but errors point at `as mut v` instead.
    pub(super) fn define_local_with_read(&mut self, name: String, ty: Type) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::WithRead));
        }
    }

    /// Define a name a test or a pattern introduced — a payload bind or a
    /// read-only `for` element. Read-only like `let`, and the source is kept so
    /// the mutation error can name the remedy that form actually has.
    pub(super) fn define_local_bound(
        &mut self,
        name: String,
        ty: Type,
        from: super::BoundFrom,
    ) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name, (ty, super::BindingKind::Bound(from)));
        }
    }

    pub(super) fn lookup_local(&self, name: &str) -> Option<Type> {
        for scope in self.local_types.iter().rev() {
            if let Some((ty, _)) = scope.get(name) {
                return Some(ty.clone());
            }
        }
        None
    }

    /// Whether the binding `name` has in the checker's scopes is the one the
    /// resolver resolved `node` to. Module consts share one outermost scope,
    /// but a dependency's own function shadows the root's const there, and
    /// only the resolver has package scopes to tell.
    pub(super) fn local_is_meant(&self, node: rask_ast::NodeId, name: &str) -> bool {
        if !matches!(self.lookup_binding_kind(name), Some(super::BindingKind::ModuleConst)) {
            return true;
        }
        match self.resolved.resolutions.get(&node).and_then(|s| self.resolved.symbols.get(*s)) {
            Some(sym) => matches!(sym.kind, rask_resolve::SymbolKind::Constant { .. }),
            None => true,
        }
    }

    /// The module `const` the resolver resolved `node` to. Two packages may
    /// each declare a `LIMIT`; only this says which one the code reads.
    pub(super) fn module_const_decl(&self, node: rask_ast::NodeId) -> Option<rask_ast::NodeId> {
        let sym = self.resolved.resolutions.get(&node).and_then(|s| self.resolved.symbols.get(*s))?;
        match sym.kind {
            rask_resolve::SymbolKind::Constant { decl } => decl,
            _ => None,
        }
    }

    /// The type of the module `const` `name` reads at `node`, by its
    /// declaration: module consts share one scope keyed by name, so its
    /// binding there may be another package's const of that name. `None`
    /// when a local shadows it or the const isn't checked yet.
    pub(super) fn module_const_type(&self, node: rask_ast::NodeId, name: &str) -> Option<Type> {
        if !matches!(self.lookup_binding_kind(name), Some(super::BindingKind::ModuleConst)) {
            return None;
        }
        self.const_types.get(&self.module_const_decl(node)?).cloned()
    }

    /// Does `name` here mean a module const: no local shadows it?
    pub(super) fn names_module_const(&self, name: &str) -> bool {
        match self.local_types.iter().rev().find_map(|scope| scope.get(name)) {
            Some((_, kind)) => matches!(kind, super::BindingKind::ModuleConst),
            None => true,
        }
    }

    /// Depth of the innermost scope defining `name` — 1 is the outermost.
    pub(super) fn local_depth(&self, name: &str) -> Option<usize> {
        self.local_types
            .iter()
            .rposition(|scope| scope.contains_key(name))
            .map(|i| i + 1)
    }

    /// Look up the binding kind for a local.
    /// Refuse a write to the read-only parameter `name`. An open closure
    /// parameter's verdict waits for its slot (see `open_param_writes`).
    /// `declared` is the binding's type as its scope holds it, unsolved.
    pub(super) fn refuse_param_write(&mut self, name: String, span: Span, declared: &Type) {
        let err = TypeError::MutateReadOnlyParam { name, span };
        let open = match declared {
            Type::Var(id) => self.open_closure_params.get(id).copied(),
            _ => None,
        };
        match open {
            Some(param) => self.open_param_writes.push((param, err)),
            None => self.errors.push(err),
        }
    }

    pub(super) fn lookup_binding_kind(&self, name: &str) -> Option<super::BindingKind> {
        for scope in self.local_types.iter().rev() {
            if let Some((_, kind)) = scope.get(name) {
                return Some(*kind);
            }
        }
        None
    }

    /// Extract the root identifier name from an assignment target expression.
    pub(super) fn root_ident_name(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            _ => Self::place_object(expr).and_then(Self::root_ident_name),
        }
    }

    /// What a step of a place is taken of: `x` in `x.f`, `x[i]` and `*x`.
    ///
    /// `*h` is a step like `h.f`: a box's payload belongs to the binding as
    /// its fields do, so `*h = 5` on a `let` or a read-only parameter is
    /// refused where `h.n = 5` already was. Left out, the write went through
    /// unjudged, and `bump(mutate *h)` wrote into a box its caller had only
    /// lent (#2522). A raw pointer stays a pointer: the deferred check lets a
    /// write through one land in what it points at.
    pub(super) fn place_object(expr: &Expr) -> Option<&Expr> {
        match &expr.kind {
            ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => Some(object),
            ExprKind::Unary { op: rask_ast::expr::UnaryOp::Deref, operand } => Some(operand),
            _ => None,
        }
    }

    /// The value each step of `place` is taken of, outermost first.
    pub(super) fn place_steps(place: &Expr) -> Vec<rask_ast::NodeId> {
        let mut steps = Vec::new();
        let mut at = place;
        while let Some(object) = Self::place_object(at) {
            steps.push(object.id);
            at = object;
        }
        steps
    }

    // ------------------------------------------------------------------------
    // Borrow Stack Management (ESAD Phase 1)
    // ------------------------------------------------------------------------

    /// Push a borrow onto the stack.
    pub(super) fn push_borrow(&mut self, var_name: String, mode: BorrowMode, span: Span, call: LendingCall) {
        self.borrow_stack.push(ActiveBorrow { var_name, mode, span, call });
    }

    /// Pop all borrows from the current expression (called at statement end).
    pub(super) fn clear_expression_borrows(&mut self) {
        self.borrow_stack.clear();
    }

    /// Check if accessing a variable would conflict with active borrows.
    /// Returns the conflicting borrow if found.
    /// The loans on `var_name` an access in `access_mode` collides with,
    /// innermost first (AL3-AL5).
    fn conflicting_borrows(&self, var_name: &str, access_mode: BorrowMode) -> Vec<ActiveBorrow> {
        self.borrow_stack
            .iter()
            .rev()
            .filter(|b| b.var_name == var_name)
            .filter(|b| b.mode == BorrowMode::Exclusive || access_mode == BorrowMode::Exclusive)
            .cloned()
            .collect()
    }

    fn note_closure_access(&mut self, var: &str, access: ClosureAccess, mode: BorrowMode, access_span: Span) {
        for borrow in self.conflicting_borrows(var, mode) {
            self.pending_aliasing.push(PendingAliasing {
                var: var.to_string(),
                access: access.clone(),
                access_span,
                borrow,
            });
        }
    }

    /// Judge the closure accesses that collided with a loan, now that
    /// receivers and answers have types. A loan whose modes were guessed
    /// from a method name on an open receiver gets its real modes:
    /// `i + 1` on a literal is `add`, which mutates on `Set` but only
    /// reads an `i64` (#2761).
    ///
    /// The receiver's loan covers the call itself (AL1), and two parts of
    /// the statement run outside it:
    /// - What follows the call, when the call answers a scalar: it holds
    ///   nothing of the receiver once it returns. One answering anything
    ///   else may hand back a view of it (`v.iter()`), so its loan lasts the
    ///   statement.
    /// - An argument answering a scalar: every argument runs before the
    ///   call, so a closure inside one has finished by then.
    ///   `v.push(v.map(|x| v.len()).count())` reads `v` before `push`
    ///   starts (#2746). An argument answering anything else may carry its
    ///   closure into the call (`v.extend(v.map(|x| v[0]))`), so those
    ///   still collide.
    pub(super) fn validate_pending_aliasing(&mut self) {
        let mut reported: Vec<Span> = Vec::new();
        for p in std::mem::take(&mut self.pending_aliasing) {
            if reported.contains(&p.access_span) {
                continue;
            }
            let call = &p.borrow.call;
            let borrow_mode = self.mode_of(&call.receiver_ty, &call.method);
            let access_mode = match &p.access {
                ClosureAccess::Read => BorrowMode::Shared,
                ClosureAccess::Method(ty, method) => self.mode_of(ty, method),
            };
            if borrow_mode == BorrowMode::Shared && access_mode == BorrowMode::Shared {
                continue;
            }
            let inside = |s: Span| s.start <= p.access_span.start && p.access_span.end <= s.end;
            if !inside(call.span) && self.node_types.get(&call.id).is_some_and(|t| self.answers_scalar(t)) {
                continue;
            }
            if call
                .args
                .iter()
                .any(|(id, s)| inside(*s) && self.node_types.get(id).is_some_and(|t| self.answers_scalar(t)))
            {
                continue;
            }
            reported.push(p.access_span);
            self.errors.push(TypeError::AliasingViolation {
                var: p.var,
                borrow_span: p.borrow.span,
                access_span: p.access_span,
                access_changes: access_mode == BorrowMode::Exclusive,
                method: call.method.clone(),
            });
        }
    }

    fn mode_of(&self, ty: &Type, method: &str) -> BorrowMode {
        let exclusive = match self.receiver_self_param(&self.ctx.apply(ty), method) {
            Some(m) => matches!(m, SelfParam::Mutate | SelfParam::Take),
            None => Self::unresolved_receiver_mutates(method),
        };
        if exclusive { BorrowMode::Exclusive } else { BorrowMode::Shared }
    }

    /// A value that can hold neither a closure nor a view of anything.
    fn answers_scalar(&self, ty: &Type) -> bool {
        matches!(
            self.resolve_named(&self.ctx.apply(ty)),
            Type::Bool | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                | Type::F32 | Type::F64 | Type::Char | Type::Unit
        )
    }

    /// Arguments are lent to a call as they're written, a method's receiver
    /// first (mem.aliasing), and the call holds each until it runs. A later
    /// argument that changes one of them, through a `mutate` or `deleting`
    /// argument of its own or a method that changes its receiver, conflicts
    /// with that loan: `pair(x, bump(mutate x))`, `pair(c.n, c.bump())`.
    ///
    /// Reading it is fine, since the reads all happen before the call does:
    /// `v.push(v.len())` lends `v` to `push` and reads it on the way.
    ///
    /// Allowed, the answer depended on the backend, which read the first
    /// argument either before the second ran or at the call (#1534). Checked
    /// as written, before any labels place the arguments.
    pub(super) fn check_argument_lending(&mut self, callee: &str, receiver: Option<&Expr>, args: &[CallArg]) {
        let mut lent: Vec<Vec<String>> = receiver.and_then(Self::access_path).into_iter().collect();
        for arg in args {
            for (path, span) in self.places_changed_inside(&arg.expr) {
                if let Some(held) = lent.iter().find(|held| super::check_expr::paths_overlap(held, &path)) {
                    self.errors.push(TypeError::ArgumentChangedLater {
                        callee: callee.to_string(),
                        place: super::check_expr::path_text(held),
                        span,
                    });
                    return;
                }
            }
            if let Some(path) = Self::access_path(&arg.expr) {
                lent.push(path);
            }
        }
    }

    /// The places a call inside `e` changes. A closure's body runs later, if
    /// at all, so it isn't looked into.
    fn places_changed_inside(&self, e: &Expr) -> Vec<(Vec<String>, Span)> {
        use rask_ast::expr::ArgMode;
        let mut out = Vec::new();
        rask_ast::visit::walk_expr_pruned(e, &mut |inner| {
            match &inner.kind {
                ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                    for a in args {
                        if matches!(a.mode, ArgMode::Mutate | ArgMode::Deleting) {
                            if let Some(path) = Self::access_path(&a.expr) {
                                out.push((path, a.expr.span));
                            }
                        }
                    }
                }
                _ => {}
            }
            // A method that changes its receiver. Only once the receiver's
            // type is known: an open one answers by method name across every
            // type, and `close` would count.
            if let ExprKind::MethodCall { object, method, .. } = &inner.kind {
                if let Some(var) = object.name() {
                    let settled = self
                        .lookup_local(var)
                        .is_some_and(|t| !matches!(self.resolve_named(&self.ctx.apply(&t)), Type::Var(_)));
                    if settled && self.method_mutates_self(var, method) {
                        out.push((vec![var.to_string()], object.span));
                    }
                }
            }
            !matches!(inner.kind, ExprKind::Closure { .. })
        });
        out
    }

    /// Scan a closure body for variable accesses and check for conflicts.
    /// This implements ESAD Phase 2.
    pub(super) fn check_closure_aliasing(&mut self, params: &[rask_ast::expr::ClosureParam], body: &Expr) {
        let param_names: std::collections::HashSet<&str> = params.iter().map(|p| p.name.as_str()).collect();
        self.collect_closure_accesses(body, &param_names);
    }

    /// Recursively collect variable accesses in a closure body.
    /// Skip closure params — they're fresh bindings, not captures.
    pub(super) fn collect_closure_accesses(&mut self, expr: &Expr, skip: &std::collections::HashSet<&str>) {
        match &expr.kind {
            ExprKind::Ident(name) => {
                if skip.contains(name.as_str()) { return; }
                self.note_closure_access(name, ClosureAccess::Read, BorrowMode::Shared, expr.span);
            }
            ExprKind::MethodCall { object, method, args, .. } => {
                if let Some(name) = object.name() {
                    if !skip.contains(name) {
                        // `x + 1` is `x.add(1)`, a read; only a method that
                        // changes or consumes `x` collides with a read loan.
                        let access = self.method_borrow_mode(name, method);
                        let ty = self.lookup_local(name).unwrap_or(Type::Error);
                        let what = ClosureAccess::Method(ty, method.clone());
                        self.note_closure_access(name, what, access, object.span);
                    }
                }
                for arg in args {
                    self.collect_closure_accesses(&arg.expr, skip);
                }
            }
            ExprKind::Call { func, args } => {
                self.collect_closure_accesses(func, skip);
                for arg in args {
                    self.collect_closure_accesses(&arg.expr, skip);
                }
            }
            ExprKind::Block(stmts) => {
                for stmt in stmts {
                    if let StmtKind::Expr(e) = &stmt.kind {
                        self.collect_closure_accesses(e, skip);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn guard_escape_type_name(&self, ty: &Type) -> Option<String> {
        let resolved = self.ctx.apply(ty);
        let type_id = match &resolved {
            Type::Named(id) => Some(*id),
            Type::Generic { base, .. } => Some(*base),
            _ => None,
        }?;
        match self.types.get(type_id) {
            Some(TypeDef::Struct { .. }) | Some(TypeDef::Enum { .. }) | Some(TypeDef::Union { .. }) => {
                Some(self.types.type_name(type_id))
            }
            _ => None,
        }
    }

    /// True if the method mutates its receiver (`mutate self`). `take self`
    /// consumes — not mutates — and is allowed on const bindings.
    /// Falls back to the union of mutating method names across stdlib stubs
    /// when the receiver's type isn't resolved yet (catches
    /// `const v = Vec.new(); v.push(1)` before constraint solving runs).
    pub(super) fn method_mutates_self(&self, var_name: &str, method_name: &str) -> bool {
        let Some(ty) = self.lookup_local(var_name) else { return false };
        self.method_mutates_self_ty(&ty, method_name)
    }

    /// The same question asked of a type rather than a binding, so the deferred
    /// check in `validate_pending_self_mutations` can re-ask it once the
    /// receiver has actually been solved (#928).
    pub(super) fn method_mutates_self_ty(&self, ty: &Type, method_name: &str) -> bool {
        match self.receiver_self_param(ty, method_name) {
            Some(mode) => matches!(mode, SelfParam::Mutate),
            None => Self::unresolved_receiver_mutates(method_name),
        }
    }

    /// Does a call change or consume the receiver? For GC9: a private method
    /// that calls one of these on `self` needs `self` writable.
    pub(super) fn method_writes_self_ty(&self, ty: &Type, method_name: &str) -> bool {
        matches!(self.receiver_self_param(ty, method_name), Some(SelfParam::Mutate | SelfParam::Take))
    }

    /// Does a call consume the receiver? For GC9: a private method that
    /// calls one of these on `self` gives `self` away.
    pub(super) fn method_takes_self_ty(&self, ty: &Type, method_name: &str) -> bool {
        matches!(self.receiver_self_param(ty, method_name), Some(SelfParam::Take))
    }

    /// `method_mutates_self_ty` asked with the type parameter bounds of the
    /// place the call was written, for a check that runs after that
    /// function's bounds went out of scope.
    pub(super) fn method_mutates_self_ty_under(
        &mut self,
        ty: &Type,
        method_name: &str,
        bounds: &HashMap<String, Vec<TypeExpr>>,
    ) -> bool {
        let saved = std::mem::replace(&mut self.current_type_param_bounds, bounds.clone());
        let mutates = self.method_mutates_self_ty(ty, method_name);
        self.current_type_param_bounds = saved;
        mutates
    }

    /// How a method takes its receiver, or `None` while the receiver's type is
    /// still open.
    fn receiver_self_param(&self, ty: &Type, method_name: &str) -> Option<SelfParam> {
        let resolved = self.resolve_named(&self.ctx.apply(ty));

        // A receiver whose type already failed has had its error. Treating it
        // as open asked "is this name `mutate self` anywhere", and `Set.add`
        // is: after a rejected `let n = s.parse<i64>() ?? 0`, `n + 1` (which
        // is `n.add(1)`) reported "cannot mutate `n`" too.
        if matches!(resolved, Type::Error) {
            return Some(SelfParam::Value);
        }

        // A box mutates through its heap slot, not through the binding
        // (`conc.sync/R2`) — `let c = Shared.new(0)`
        // followed by `c.write()` is the point of the type, not a mistake. This
        // has to be said explicitly because `write` *is* `mutate self` on
        // other stdlib types, and an unresolved receiver falls through to the
        // union of every mutating method name.
        if self.is_shared_box(&resolved)
            && matches!(method_name,
                "read" | "write" | "try_read" | "try_write" | "get" | "set" | "replace")
        {
            return Some(SelfParam::Value);
        }

        // `any Interface` values: the interface's own declared self mode is known.
        if let Type::InterfaceObject { interface_name, decl, .. } = &resolved {
            let methods = crate::interfaces::InterfaceChecker::new(&self.types).interface_object_methods(interface_name, *decl);
            return Some(
                methods
                    .iter()
                    .find(|m| m.name == method_name)
                    .map_or(SelfParam::Value, |sig| sig.self_param),
            );
        }

        // A type parameter: its bounds declare the method, with its own self
        // mode. Left open, a `mutate self` interface method called on a
        // borrowed `h: T` went unchecked (#2159).
        if let Type::UnresolvedNamed(param) = &resolved {
            if let Some(bounds) = self.current_type_param_bounds.get(param) {
                let checker = crate::interfaces::InterfaceChecker::new(&self.types);
                return Some(
                    bounds
                        .iter()
                        .find_map(|b| checker.interface_methods_written(b).into_iter().find(|m| m.name == method_name))
                        .map_or(SelfParam::Value, |sig| sig.self_param),
                );
            }
        }

        let stub_mode = |stub: &rask_stdlib::MethodStub| {
            if stub.mutate_self {
                SelfParam::Mutate
            } else if stub.take_self {
                SelfParam::Take
            } else {
                SelfParam::Value
            }
        };

        let type_id = match &resolved {
            Type::Named(id) => Some(*id),
            Type::Generic { base, .. } => Some(*base),
            _ => None,
        };

        if let Some(id) = type_id {
            // User-defined types: check the internal method table.
            // A nominal type's methods are its own, like a struct's. Left to
            // the stdlib lookup below, they all read as borrowing `self`, so a
            // `mutate self` method on `type Stack = Vec<string>` could be
            // called on a `let`.
            let methods = match self.types.get(id) {
                Some(TypeDef::Struct { methods, .. })
                | Some(TypeDef::Enum { methods, .. })
                | Some(TypeDef::NominalAlias { methods, .. }) => Some(methods),
                _ => None,
            };
            if let Some(methods) = methods {
                if let Some(sig) = methods.iter().find(|m| m.name == method_name) {
                    return Some(sig.self_param);
                }
            }

            // Builtin types (Vec, Map, string, ...): check the stdlib stubs.
            let type_name = self.types.type_name(id);
            return Some(
                rask_stdlib::lookup_method(&type_name, method_name).map_or(SelfParam::Value, stub_mode),
            );
        }

        // A fixed array reads like a `Vec` of its element type
        // (`resolve_array_method`), so `Vec`'s declaration answers for it.
        // Left to the union of every stdlib type's mutating names, `Rack.take`
        // made `[1, 2, 3].take(2)` a mutation of a `let`.
        if matches!(resolved, Type::Array { .. }) {
            return Some(
                rask_stdlib::lookup_method("Vec", method_name).map_or(SelfParam::Value, stub_mode),
            );
        }

        // A lane vector's methods are its operators, which give a new vector.
        if matches!(resolved, Type::SimdVector { .. }) {
            return Some(SelfParam::Value);
        }

        // A primitive receiver is `Type::String` / `Type::I64` / … rather than
        // a `Named`, so the stub lookup above never ran for one. `Vec.reverse`
        // is `mutate self`, so `let s = "abc"` then `s.reverse()` — which takes
        // `self` by value and returns a new string — was rejected as mutating
        // a `let` (#839).
        if let Some(name) = super::type_defs::receiver_name(&resolved, &self.types) {
            if let Some(stub) = rask_stdlib::lookup_method(&name, method_name) {
                return Some(stub_mode(stub));
            }
            // A primitive with no such stub has no mutating methods at all.
            if !matches!(resolved, Type::Var(_)) {
                return Some(SelfParam::Value);
            }
        }
        None
    }

    /// Receiver type unresolved: the set of method names that are `mutate
    /// self` across all stdlib stubs. `add`/`mul`/`eq` aren't in the set, so
    /// desugared arithmetic/comparison don't false-positive.
    ///
    /// `read` and `write` are held out. They are the sync box's two verbs
    /// (conc.sync/SH5) and a box mutates through its slot, not its binding —
    /// but `Writer.write` is `mutate self`, so the union claims the name and
    /// `let c = Shared.mutex(0)` then `with c.write() as v` was rejected for
    /// mutating a `let`. Holding them out only affects an *unresolved*
    /// receiver: a real `Writer` answers from its stub, and the one stdlib
    /// `write` that mutates takes an argument, which no box verb does.
    fn unresolved_receiver_mutates(method_name: &str) -> bool {
        !matches!(method_name, "read" | "write") && rask_stdlib::any_builtin_method_mutates(method_name)
    }

    /// Is this the `Shared<T, S>` box?
    pub(super) fn is_shared_box(&self, ty: &Type) -> bool {
        matches!(ty, Type::Named(id) | Type::Generic { base: id, .. } if self.types.is_shared_id(*id))
    }

    /// The borrow a method call holds on its receiver: exclusive when the
    /// method changes or consumes it, shared when it reads it. Asked of the
    /// same signature the const-mutation check reads; guessing from the
    /// method's name made `p > 0` on an `i64` (`p.gt(0)`) an exclusive borrow,
    /// and a closure reading `p` in the `if` body a conflict.
    pub(super) fn method_borrow_mode(&self, var_name: &str, method_name: &str) -> BorrowMode {
        let mode = self
            .lookup_local(var_name)
            .and_then(|ty| self.receiver_self_param(&ty, method_name));
        let exclusive = match mode {
            Some(m) => matches!(m, SelfParam::Mutate | SelfParam::Take),
            None => Self::unresolved_receiver_mutates(method_name),
        };
        if exclusive { BorrowMode::Exclusive } else { BorrowMode::Shared }
    }
}
