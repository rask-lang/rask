// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `for` loops over links whose body can't delete anything (mem.racks/RK15,
//! RK16).
//!
//! A loop over a list of links registers the list with its rack, so a delete
//! while it runs can take the entry out of the list. If nothing in the body
//! can delete, the loop is "quiet", and lowering walks the list without
//! registering it or keeping a cursor.
//!
//! A body can't delete when it writes nothing that holds a rack, calls no
//! function value it can't see into, and calls no closure literal that does
//! either. A named function can only reach a rack through what it's handed,
//! and handing it a rack to write is a write here.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{ArgMode, Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{self, visit_body, Visit};
use rask_ast::NodeId;
use rask_resolve::SymbolId;
use rask_types::{SelfParam, Type, TypeDef, TypeId};

use crate::TypedProgram;

/// How deep a closure literal called from a closure literal is followed.
const MAX_DEPTH: u32 = 8;

/// The source expression of every quiet `for` over links, or over a rack,
/// in `bodies`.
pub fn find(typed: &TypedProgram, bodies: &[&[Decl]]) -> HashSet<NodeId> {
    let mut pass = Pass::new(typed);
    for decls in bodies {
        for decl in decls.iter() {
            match &decl.kind {
                DeclKind::Fn(f) => pass.func(f, Vec::new()),
                DeclKind::Struct(s) => {
                    let owner: Vec<String> = s.type_params.iter().map(|p| p.name.clone()).collect();
                    s.methods.iter().for_each(|m| pass.func(m, owner.clone()));
                }
                DeclKind::Enum(e) => {
                    let owner: Vec<String> = e.type_params.iter().map(|p| p.name.clone()).collect();
                    e.methods.iter().for_each(|m| pass.func(m, owner.clone()));
                }
                DeclKind::Impl(i) => {
                    let mut owner = crate::header_type_params(i, &typed.types);
                    owner.extend(i.where_bounds.iter().map(|p| p.name.clone()));
                    i.methods.iter().for_each(|m| pass.func(m, owner.clone()));
                }
                DeclKind::Test(t) => pass.body(&t.body, Vec::new()),
                DeclKind::Benchmark(b) => pass.body(&b.body, Vec::new()),
                DeclKind::Interface(_)
                | DeclKind::Const(_)
                | DeclKind::Import(_)
                | DeclKind::Export(_)
                | DeclKind::CImport(_)
                | DeclKind::TypeAlias(_)
                | DeclKind::Union(_)
                | DeclKind::Extern(_)
                | DeclKind::Annotation(_) => {}
            }
        }
    }
    pass.out
}

struct Pass<'a> {
    typed: &'a TypedProgram,
    out: HashSet<NodeId>,
    type_params: Vec<String>,
    /// Variables bound to a closure literal, as of the statement being
    /// visited. By symbol: an inner `let f` doesn't stand for the outer one.
    closure_literals: HashMap<SymbolId, &'a Expr>,
    /// Variables bound to a declared function.
    named_fn_values: HashSet<SymbolId>,
}

impl<'a> Pass<'a> {
    fn new(typed: &'a TypedProgram) -> Self {
        Pass {
            typed,
            out: HashSet::new(),
            type_params: Vec::new(),
            closure_literals: HashMap::new(),
            named_fn_values: HashSet::new(),
        }
    }

    fn func(&mut self, f: &'a FnDecl, mut owner: Vec<String>) {
        owner.extend(rask_ast::type_params::signature_type_param_names(f));
        self.body(&f.body, owner);
    }

    fn body(&mut self, body: &'a [Stmt], type_params: Vec<String>) {
        self.type_params = type_params;
        self.closure_literals.clear();
        self.named_fn_values.clear();
        visit_body(body, self);
    }

    /// `symbol` now holds `value`.
    fn bind(&mut self, symbol: Option<SymbolId>, value: &'a Expr) {
        let Some(symbol) = symbol else { return };
        if matches!(value.kind, ExprKind::Closure { .. }) {
            self.closure_literals.insert(symbol, value);
        } else {
            self.closure_literals.remove(&symbol);
        }
        if self.declared_fn(value) {
            self.named_fn_values.insert(symbol);
        } else {
            self.named_fn_values.remove(&symbol);
        }
    }

    fn symbol(&self, e: &Expr) -> Option<SymbolId> {
        self.typed.resolutions.get(&e.id).copied()
    }

    fn ty(&self, e: &Expr) -> Option<&'a Type> {
        self.typed.node_types.get(&e.id)
    }

    fn mentions_type_param(&self, ty: &Type) -> bool {
        ty.mentions_type_param(&|n| self.type_params.iter().any(|p| p == n))
    }

    fn holds_link(&self, ty: &Type) -> bool {
        self.typed.types.holds_registered_link(ty) || self.mentions_type_param(ty)
    }

    fn holds_rack(&self, ty: &Type) -> bool {
        self.typed.types.holds_rack(ty) || self.mentions_type_param(ty)
    }

    /// The callee names a declared function. A local or a parameter of the
    /// same name is a closure, not that function.
    fn declared_fn(&self, e: &Expr) -> bool {
        if !matches!(e.kind, ExprKind::Ident(_)) {
            return false;
        }
        self.typed
            .resolutions
            .get(&e.id)
            .and_then(|s| self.typed.symbols.get(*s))
            .is_some_and(|s| matches!(s.kind, rask_resolve::SymbolKind::Function { .. }))
    }

    fn quiet(&self, body: &[Stmt], depth: u32) -> bool {
        if self.written_places(body).iter().any(|p| self.root_holds_rack(p)) {
            return false;
        }
        let mut quiet = true;
        for stmt in body {
            visit::walk_stmt(stmt, &mut |e| {
                if !quiet {
                    return;
                }
                // A function value handed to a call may be called by it.
                let handed: Vec<&Expr> = match &e.kind {
                    ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                        args.iter().map(|a| &a.expr).collect()
                    }
                    _ => Vec::new(),
                };
                for a in handed {
                    if matches!(self.ty(a), Some(Type::Fn { .. })) && !self.sees_into(a, depth) {
                        quiet = false;
                    }
                }
                let ExprKind::Call { func, .. } = &e.kind else { return };
                if self.declared_fn(func) || !matches!(self.ty(func), Some(Type::Fn { .. })) {
                    return;
                }
                if !self.sees_into(func, depth) {
                    quiet = false;
                }
            });
        }
        quiet
    }

    /// A function value whose calls can't delete: a closure literal written
    /// in place (its body is part of the loop's), a declared function, or a
    /// name bound to one of those, a closure's body being quiet too.
    fn sees_into(&self, f: &Expr, depth: u32) -> bool {
        match &f.kind {
            ExprKind::Closure { .. } => true,
            _ if self.declared_fn(f) => true,
            ExprKind::Ident(_) if self.symbol(f).is_some_and(|s| self.named_fn_values.contains(&s)) => true,
            ExprKind::Ident(_) if depth < MAX_DEPTH => {
                let Some(ExprKind::Closure { body: inner, .. }) =
                    self.symbol(f).and_then(|s| self.closure_literals.get(&s)).map(|l| &l.kind)
                else {
                    return false;
                };
                let as_stmt = Stmt { id: inner.id, kind: StmtKind::Expr((**inner).clone()), span: inner.span };
                self.quiet(std::slice::from_ref(&as_stmt), depth + 1)
            }
            _ => false,
        }
    }

    /// The places these statements write: assignment targets, `for mutate`
    /// sources, `mutate self` and `take self` receivers, `mutate` and
    /// `deleting` arguments, and a `with` source whose binding is written.
    fn written_places<'b>(&self, body: &'b [Stmt]) -> Vec<&'b Expr> {
        let mut out: Vec<&'b Expr> = Vec::new();
        for st in all_stmts(body) {
            match &st.kind {
                StmtKind::Assign { target, .. } => out.push(target),
                StmtKind::For { mutate: true, iter, .. } => out.push(iter),
                _ => {}
            }
        }
        for stmt in body {
            visit::walk_stmt(stmt, &mut |e| match &e.kind {
                ExprKind::MethodCall { object, method, args, .. } => {
                    if matches!(self.self_param_of(object, method), Some(SelfParam::Mutate | SelfParam::Take)) {
                        out.push(object);
                    }
                    out.extend(args.iter().filter(|a| writes(a.mode)).map(|a| &a.expr));
                }
                ExprKind::Call { args, .. } => out.extend(args.iter().filter(|a| writes(a.mode)).map(|a| &a.expr)),
                ExprKind::WithAs { bindings, body } => {
                    out.extend(bindings.iter().filter(|b| self.writes_name(body, &b.name)).map(|b| &b.source));
                }
                _ => {}
            });
        }
        out
    }

    /// Whether these statements write `name` or something under it: assign
    /// to it, call a `mutate self` or `take self` method on it, or hand it to
    /// a `mutate` parameter.
    fn writes_name(&self, body: &[Stmt], name: &str) -> bool {
        let rooted = |e: &Expr| matches!(&place_root(e).kind, ExprKind::Ident(n) if n == name);
        let stmt_writes = |st: &Stmt| match &st.kind {
            StmtKind::Assign { target, .. } => rooted(target),
            StmtKind::For { mutate: true, iter, .. } => rooted(iter),
            _ => false,
        };
        if all_stmts(body).iter().any(|st| stmt_writes(st)) {
            return true;
        }
        let mut found = false;
        for stmt in body {
            visit::walk_stmt(stmt, &mut |e| match &e.kind {
                ExprKind::MethodCall { object, method, args, .. } => {
                    if rooted(object)
                        && matches!(self.self_param_of(object, method), Some(SelfParam::Mutate | SelfParam::Take))
                    {
                        found = true;
                    }
                    if args.iter().any(|a| writes(a.mode) && rooted(&a.expr)) {
                        found = true;
                    }
                }
                ExprKind::Call { args, .. } if args.iter().any(|a| writes(a.mode) && rooted(&a.expr)) => found = true,
                _ => {}
            });
        }
        found
    }

    /// The place's root or any step to it holds a rack: `n.hp = 1` through a
    /// link writes the node, and the place's own type is the field's.
    fn root_holds_rack(&self, place: &Expr) -> bool {
        let mut step = place;
        loop {
            if self.ty(step).is_some_and(|t| self.holds_rack(t)) {
                return true;
            }
            step = match &step.kind {
                ExprKind::Field { object, .. }
                | ExprKind::OptionalField { object, .. }
                | ExprKind::Index { object, .. } => object,
                _ => return false,
            };
        }
    }

    /// How a method takes its receiver, from the receiver's type.
    fn self_param_of(&self, object: &Expr, method: &str) -> Option<SelfParam> {
        let ty = self.ty(object)?;
        // Through `any Interface` the interface says.
        if let Type::InterfaceObject { decl: Some(id), .. } = ty {
            return self.interface_self_param(*id, method, &mut Vec::new());
        }
        // By id: a stdlib type can arrive as its own name (#859).
        let id = match ty {
            Type::Named(id) => Some(*id),
            Type::UnresolvedNamed(name) => self.typed.types.get_type_id(name.trim()),
            Type::Generic { base, .. } => Some(*base),
            _ => None,
        };
        if let Some(def) = id.and_then(|id| self.typed.types.get(id)) {
            let methods = match def {
                TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } => methods,
                _ => return None,
            };
            if let Some(m) = methods.iter().find(|m| m.name == method) {
                return Some(m.self_param);
            }
        }
        // A compiler-provided generic (`Shared`, `Vec`, `Heap`) keeps its
        // methods in the stdlib declarations, not the type table.
        let base = match ty {
            Type::Generic { base, .. } => Some(self.typed.types.type_name(*base)),
            Type::UnresolvedGeneric { name, .. } => Some(name.clone()),
            _ => None,
        };
        base.and_then(|b| rask_stdlib::mir_metadata::lookup(&format!("{}_{}", b, method)))
            .is_some_and(|m| m.takes_self && m.take_self)
            .then_some(SelfParam::Take)
    }

    /// How interface `id` (or one it extends) declares `method`'s receiver.
    fn interface_self_param(&self, id: TypeId, method: &str, seen: &mut Vec<TypeId>) -> Option<SelfParam> {
        if seen.contains(&id) {
            return None;
        }
        seen.push(id);
        let Some(TypeDef::Interface { methods, super_interfaces, .. }) = self.typed.types.get(id) else {
            return None;
        };
        if let Some(m) = methods.iter().find(|m| m.name == method) {
            return Some(m.self_param);
        }
        super_interfaces.iter().find_map(|parent| {
            let pid = self.typed.types.parent_interface(id, parent)?;
            self.interface_self_param(pid, method, seen)
        })
    }
}

impl<'a> Visit<'a> for Pass<'a> {
    fn expr(&mut self, _: &'a Expr) -> bool {
        true
    }

    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        match &stmt.kind {
            StmtKind::Let { init, .. } | StmtKind::Mut { init, .. } => {
                self.bind(self.typed.statement_symbols.get(&stmt.id).copied(), init)
            }
            StmtKind::Assign { target, value, .. } => {
                if let ExprKind::Ident(_) = &target.kind {
                    self.bind(self.symbol(target), value);
                }
            }
            StmtKind::For { iter, body, .. } => {
                // `for n in rack` walks the rack's links too. Left out, every
                // read-only rack loop registered its snapshot with the rack:
                // a write, so two tasks reading one rack corrupted it, and a
                // loop cost seven times as much (#2871).
                let walks_links = |t: &Type| self.holds_link(t) || self.typed.types.is_rack(t);
                if self.ty(iter).is_some_and(walks_links) && self.quiet(body, 0) {
                    self.out.insert(iter.id);
                }
            }
            _ => {}
        }
        true
    }
}

fn writes(mode: ArgMode) -> bool {
    matches!(mode, ArgMode::Mutate | ArgMode::Deleting)
}

/// The expression at the root of a place: `p` for `p.a[i].b`.
fn place_root(e: &Expr) -> &Expr {
    match &e.kind {
        ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } | ExprKind::Index { object, .. } => {
            place_root(object)
        }
        _ => e,
    }
}

/// Every statement in `body`, nested ones included: loop and `ensure`
/// bodies, and the statement lists of blocks the expressions hold.
fn all_stmts(body: &[Stmt]) -> Vec<&Stmt> {
    let mut out = Vec::new();
    flatten(body, &mut out);
    let mut nested = Vec::new();
    for stmt in body {
        visit::walk_stmt(stmt, &mut |e| match &e.kind {
            ExprKind::Block(b)
            | ExprKind::Loop { body: b, .. }
            | ExprKind::UsingBlock { body: b, .. }
            | ExprKind::WithAs { body: b, .. }
            | ExprKind::Unsafe { body: b }
            | ExprKind::Comptime { body: b } => flatten(b, &mut nested),
            _ => {}
        });
    }
    out.extend(nested);
    out
}

fn flatten<'s>(body: &'s [Stmt], out: &mut Vec<&'s Stmt>) {
    for stmt in body {
        out.push(stmt);
        match &stmt.kind {
            StmtKind::While { body, .. }
            | StmtKind::WhileLet { body, .. }
            | StmtKind::Loop { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::ComptimeFor { body, .. }
            | StmtKind::Comptime(body) => flatten(body, out),
            StmtKind::Ensure { body, catch_handler } => {
                flatten(body, out);
                if let Some((_, handler)) = catch_handler {
                    flatten(handler, out);
                }
            }
            _ => {}
        }
    }
}
