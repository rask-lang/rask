// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Which `ensure` each consumption cancels (ctrl.ensure/C1, C6).
//!
//! What an ensure's body consumes is what it cleans up: `c` in
//! `ensure c.close()`, `p.a` in `ensure p.a.close()`, `w` in
//! `ensure w.take().close()`. Giving that place away later in the ensure's
//! block, or anything that holds it, means the cleanup has nothing left to
//! run on, so the ensure stands down. Both backends set the ensure's flag
//! where the consuming expression finishes, from this record.
//!
//! Giving away something the body only reads, or a part of what it cleans
//! up, is an error the ownership check reports on MIR; nothing is recorded
//! for it here.

use std::collections::HashMap;

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{visit_body, Visit};
use rask_ast::NodeId;

use crate::moving_reads::Consumed;
use crate::TypedProgram;

#[derive(Default)]
pub struct EnsureFacts {
    /// Consuming expression → the ensures it cancels.
    pub cancels: HashMap<NodeId, Vec<NodeId>>,
    /// Ensure → the binding its cleanup consumes, when it consumes one.
    pub subjects: HashMap<NodeId, String>,
    /// `subjects`, by symbol.
    pub subject_symbols: HashMap<NodeId, rask_resolve::SymbolId>,
    /// Closure (a task's block too) → the ensures whose subject it names. It cancels
    /// them when it takes that capture (`closures::find`'s `moved`).
    pub capture_cancels: HashMap<NodeId, Vec<NodeId>>,
}

/// Every ensure in `bodies`, with what cancels it. `consumed` is what
/// `moving_reads::find` found in the same bodies.
pub fn find(typed: &TypedProgram, consumed: &Consumed, bodies: &[&[Decl]]) -> EnsureFacts {
    let mut pass = Pass { typed, consumed, facts: EnsureFacts::default() };
    for decls in bodies {
        for decl in decls.iter() {
            match &decl.kind {
                DeclKind::Fn(f) => pass.body(&f.body),
                DeclKind::Struct(s) => s.methods.iter().for_each(|m| pass.body(&m.body)),
                DeclKind::Enum(e) => e.methods.iter().for_each(|m| pass.body(&m.body)),
                DeclKind::Interface(t) => t.methods.iter().for_each(|m| pass.body(&m.body)),
                DeclKind::Impl(i) => i.methods.iter().for_each(|m| pass.body(&m.body)),
                DeclKind::Test(t) => pass.body(&t.body),
                DeclKind::Benchmark(b) => pass.body(&b.body),
                DeclKind::Const(_)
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
    pass.facts
}

struct Pass<'a> {
    typed: &'a TypedProgram,
    consumed: &'a Consumed,
    facts: EnsureFacts,
}

impl Pass<'_> {
    fn body(&mut self, body: &[Stmt]) {
        self.list_ensures(body);
        visit_body(body, self);
    }

    fn list_ensures(&mut self, stmts: &[Stmt]) {
        for (i, stmt) in stmts.iter().enumerate() {
            if let StmtKind::Ensure { body, .. } = &stmt.kind {
                self.watch(stmt.id, body, &stmts[i + 1..]);
            }
        }
    }

    fn symbol(&self, e: &Expr) -> Option<rask_resolve::SymbolId> {
        self.typed.resolutions.get(&e.id).copied()
    }

    /// The ensure `ensure` with cleanup `body`, watched over `rest`, the
    /// statements after it in its block.
    fn watch(&mut self, ensure: NodeId, body: &[Stmt], rest: &[Stmt]) {
        // What the body consumes, by binding. Two parts of one binding: the
        // ensure cleans up what holds both. A closure in the body consumes
        // in its own frame: `c` in `ensure pool.consume(|take c| c.close())`
        // is the closure's parameter.
        let mut subject: Option<(rask_resolve::SymbolId, String, Vec<String>)> = None;
        let mut several = false;
        let own = self.typed.body_locals.get(&ensure).cloned().unwrap_or(0..0);
        rask_ast::visit::walk_body_pruned(body, &mut |e| {
            if matches!(e.kind, ExprKind::Closure { .. }) {
                return false;
            }
            // `if o? as h { h.close() }` takes the resource out of `o`, so the
            // body cleans up all of `o` (#2560).
            let unwrapped = match &e.kind {
                ExprKind::IsPresent { expr, binding: Some(_), .. }
                    if self.typed.node_types.get(&expr.id).is_some_and(|t| self.typed.types.is_linear_value(t)) =>
                {
                    Some(&**expr)
                }
                _ => None,
            };
            let whole = [(Vec::new(), e.id)];
            let (name, given, symbol) = match (unwrapped.map(|x| &x.kind), unwrapped) {
                (Some(ExprKind::Ident(name)), Some(x)) => {
                    let Some(symbol) = self.symbol(x) else { return true };
                    (name, &whole[..], symbol)
                }
                (Some(_), _) => return true,
                (None, _) => {
                    let ExprKind::Ident(name) = &e.kind else { return true };
                    let (Some(given), Some(symbol)) = (self.consumed.get(&e.id), self.symbol(e)) else { return true };
                    (name, &given[..], symbol)
                }
            };
            // `x` in `ensure { let x = c; x.close() }` is the body's own; `c`
            // is what it cleans up.
            if own.contains(&symbol.0) {
                return true;
            }
            for (path, _) in given {
                match &mut subject {
                    None => subject = Some((symbol, name.clone(), path.clone())),
                    Some((s, _, p)) if *s == symbol => {
                        let common = p.iter().zip(path).take_while(|(a, b)| a == b).count();
                        p.truncate(common);
                    }
                    Some(_) => several = true,
                }
            }
            true
        });
        // A cleanup of two bindings can't stand down for one of them without
        // skipping the other.
        let Some((symbol, name, path)) = subject.filter(|_| !several) else { return };
        self.facts.subjects.insert(ensure, name);
        self.facts.subject_symbols.insert(ensure, symbol);
        let mut scan = Scan { pass: self, ensure, symbol, path };
        visit_body(rest, &mut scan);
    }
}

impl<'a> Visit<'a> for Pass<'_> {
    fn expr(&mut self, _: &'a Expr) -> bool {
        true
    }

    fn list(&mut self, stmts: &'a [Stmt], _last_is_value: bool) {
        self.list_ensures(stmts);
    }
}

/// The statements after an ensure, looking for what gives its subject away.
struct Scan<'p, 'a> {
    pass: &'p mut Pass<'a>,
    ensure: NodeId,
    symbol: rask_resolve::SymbolId,
    path: Vec<String>,
}

impl Scan<'_, '_> {
    fn names_subject(&self, e: &Expr) -> bool {
        let mut found = false;
        rask_ast::visit::walk_expr(e, &mut |inner| {
            found |= matches!(inner.kind, ExprKind::Ident(_)) && self.pass.symbol(inner) == Some(self.symbol);
        });
        found
    }
}

fn note(map: &mut HashMap<NodeId, Vec<NodeId>>, at: NodeId, ensure: NodeId) {
    let entry = map.entry(at).or_default();
    if !entry.contains(&ensure) {
        entry.push(ensure);
    }
}

impl<'a> Visit<'a> for Scan<'_, '_> {
    /// A later ensure's body runs at the exit, after this one is decided.
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        !matches!(stmt.kind, StmtKind::Ensure { .. })
    }

    fn expr(&mut self, e: &'a Expr) -> bool {
        match &e.kind {
            // A closure's body runs in a frame of its own; what it gives away
            // there is its capture's. Making the closure is where the
            // subject moves, if it takes it. A task's block is a closure too.
            ExprKind::Closure { .. } => {
                if self.names_subject(e) {
                    note(&mut self.pass.facts.capture_cancels, e.id, self.ensure);
                }
                false
            }
            ExprKind::Ident(_) if self.pass.symbol(e) == Some(self.symbol) => {
                for (moved, at) in self.pass.consumed.get(&e.id).into_iter().flatten() {
                    // The cleaned-up place, or something holding it.
                    if self.path.starts_with(moved) {
                        note(&mut self.pass.facts.cancels, *at, self.ensure);
                    }
                }
                true
            }
            _ => true,
        }
    }
}
