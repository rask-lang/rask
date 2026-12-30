// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Tasks that borrow their frame (conc.async/S5): which ones they are.
//!
//! A closure that stays in its frame points at what it names, and one that
//! leaves carries it (mem.closures/CM1). A task block is held to the same
//! rule: one whose handle is joined in the block that spawned it, before
//! anything else touches the handle, can't outlive the frame, so it points at
//! what it names instead of taking copies. What runs beside it is the code
//! between the spawn and the join, and that pair is checked the way two
//! blocks that may run at once are.
//!
//! The shape is read off the statement list: `let h = <spawn>` and, later in
//! the same list, `h.join()` as the handle's only use, apart from an
//! `h.cancel()` on a path that then returns. Anything else (the handle
//! stored, passed, joined in a closure, used twice on one path) leaves the
//! task carrying, as before.

use crate::expr::{Expr, ExprKind};
use crate::stmt::{Stmt, StmtKind};
use crate::visit;

/// One borrowing task and the code that runs beside it.
pub struct Window<'s> {
    /// The `Spawn` expression.
    pub spawn: &'s Expr,
    /// Its body, the closure the parser builds around the block.
    pub body: &'s Expr,
    /// The statements between the spawn and the statement that joins it.
    pub between: &'s [Stmt],
    /// The statement holding the join. It runs beside the task up to the
    /// join; all of it is counted, which only ever adds a conflict.
    pub join: &'s Stmt,
    /// The `h.join()` call itself.
    pub join_call: &'s Expr,
    /// The `h.cancel()` calls before the join, each on a path that returns
    /// right after it. Each ends the task as the join does.
    pub cancels: Vec<&'s Expr>,
}

/// The borrowing tasks spawned directly in this statement list.
pub fn windows(stmts: &[Stmt]) -> Vec<Window<'_>> {
    let mut out = Vec::new();
    for (i, stmt) in stmts.iter().enumerate() {
        let (StmtKind::Let { name, init, .. } | StmtKind::Mut { name, init, .. }) = &stmt.kind else {
            continue;
        };
        let ExprKind::Spawn { body, .. } = &init.kind else { continue };
        if let Some((j, cancels)) = joined_at(name, &stmts[i + 1..]) {
            let j = i + 1 + j;
            let Some(join_call) = on_every_path(&stmts[j], name, "join") else { continue };
            out.push(Window { spawn: init, body, between: &stmts[i + 1..j], join: &stmts[j], join_call, cancels });
        }
    }
    out
}

/// Where `handle` is joined, when that is its one use outside any closure
/// apart from exit cancels before it: the index into `rest`, and the cancels.
fn joined_at<'s>(handle: &str, rest: &'s [Stmt]) -> Option<(usize, Vec<&'s Expr>)> {
    let mut found: Option<usize> = None;
    let mut cancels = Vec::new();
    for (k, stmt) in rest.iter().enumerate() {
        // A new binding of the name ends the old one's uses.
        if let StmtKind::Let { name, .. } | StmtKind::Mut { name, .. } = &stmt.kind {
            if name == handle && found.is_none() {
                return None;
            }
        }
        let uses = count_uses(stmt, handle);
        if uses.total == 0 {
            continue;
        }
        if found.is_some() || uses.in_closure != 0 {
            return None;
        }
        if uses.total == 1 && uses.joins == 1 {
            found = Some(k);
            continue;
        }
        cancels.extend(exit_cancels(stmt, handle, uses.total)?);
    }
    Some((found?, cancels))
}

/// The `handle.cancel()` calls in `stmt`, when they are all of its `total`
/// uses and each is followed, in its own statement list, by nothing that
/// names the handle and then a `return`. Leaving the function is the only
/// exit taken: a `break` or `continue` may land before the join, which would
/// then end the task a second time. An `ensure` body runs after the join, so
/// a cancel there doesn't count.
fn exit_cancels<'s>(stmt: &'s Stmt, handle: &str, total: usize) -> Option<Vec<&'s Expr>> {
    struct Lists<'s>(Vec<&'s [Stmt]>);
    impl<'s> visit::Visit<'s> for Lists<'s> {
        fn expr(&mut self, e: &'s Expr) -> bool {
            !matches!(e.kind, ExprKind::Closure { .. } | ExprKind::Spawn { .. })
        }
        fn stmt(&mut self, s: &'s Stmt) -> bool {
            !matches!(s.kind, StmtKind::Ensure { .. })
        }
        fn list(&mut self, stmts: &'s [Stmt], _: bool) {
            self.0.push(stmts);
        }
    }
    let mut lists = Lists(Vec::new());
    visit::visit_stmt(stmt, &mut lists);
    let mut out = Vec::new();
    for list in lists.0 {
        for (k, s) in list.iter().enumerate() {
            if count_uses(s, handle).total != 1 {
                continue;
            }
            let Some(cancel) = on_every_path(s, handle, "cancel") else { continue };
            let after = &list[k + 1..];
            let returns = matches!(list.last().map(|l| &l.kind), Some(StmtKind::Return(_)));
            if returns && after.iter().all(|a| count_uses(a, handle).total == 0) {
                out.push(cancel);
            }
        }
    }
    (out.len() == total).then_some(out)
}

/// The `handle.<method>()` in this statement, when every run of the statement
/// reaches it: the statement is a binding, an assignment, an expression or a
/// `return`, and the path down to the join goes only through parts that are
/// always evaluated. A join after `&&` or `??`, in a branch, in a loop or in a
/// closure may not run, and a frame that returns without it would leave the
/// task pointing into it.
fn on_every_path<'s>(stmt: &'s Stmt, handle: &str, method: &str) -> Option<&'s Expr> {
    let root = match &stmt.kind {
        StmtKind::Let { init, .. } | StmtKind::Mut { init, .. } => init,
        StmtKind::Assign { value, .. } => value,
        StmtKind::Expr(e) | StmtKind::Return(Some(e)) => e,
        _ => return None,
    };
    always_reaches(root, handle, method)
}

fn always_reaches<'s>(e: &'s Expr, handle: &str, wanted: &str) -> Option<&'s Expr> {
    use crate::expr::BinOp;
    if let ExprKind::MethodCall { object, method, args, .. } = &e.kind {
        if method == wanted && args.is_empty() && matches!(&object.kind, ExprKind::Ident(n) if n == handle) {
            return Some(e);
        }
    }
    let always_reaches = |e: &'s Expr, handle: &str| always_reaches(e, handle, wanted);
    let first = |kids: &[&'s Expr]| kids.iter().find_map(|k| always_reaches(k, handle));
    match &e.kind {
        ExprKind::Unwrap { expr, .. }
        | ExprKind::Try { expr }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Convert { expr, .. } => always_reaches(expr, handle),
        ExprKind::Catch { value, .. } => always_reaches(value, handle),
        ExprKind::Assert { condition, .. } | ExprKind::Check { condition, .. } => always_reaches(condition, handle),
        ExprKind::NullCoalesce { value, .. } => always_reaches(value, handle),
        // What a branch decides on runs whichever way it goes.
        ExprKind::Match { scrutinee, .. } => always_reaches(scrutinee, handle),
        ExprKind::If { cond, .. } => always_reaches(cond, handle),
        ExprKind::IfLet { expr, .. } => always_reaches(expr, handle),
        ExprKind::Unary { operand, .. } => always_reaches(operand, handle),
        ExprKind::Binary { op, left, right } if !matches!(op, BinOp::And | BinOp::Or) => first(&[left, right]),
        ExprKind::Binary { left, .. } => always_reaches(left, handle),
        ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => always_reaches(object, handle),
        ExprKind::Index { object, index } => first(&[object, index]),
        ExprKind::MethodCall { object, args, .. } => {
            let mut kids: Vec<&Expr> = vec![object];
            kids.extend(args.iter().map(|a| &a.expr));
            first(&kids)
        }
        ExprKind::Call { func, args } => {
            let mut kids: Vec<&Expr> = vec![func];
            kids.extend(args.iter().map(|a| &a.expr));
            first(&kids)
        }
        ExprKind::Tuple(elems) | ExprKind::Array(elems) => elems.iter().find_map(|k| always_reaches(k, handle)),
        ExprKind::StructLit { fields, .. } => fields.iter().find_map(|f| always_reaches(&f.value, handle)),
        _ => None,
    }
}

#[derive(Default)]
struct Uses {
    total: usize,
    /// As the receiver of a `.join()` with no arguments.
    joins: usize,
    /// Inside a closure or task body, which may run anywhere and later.
    in_closure: usize,
}

fn count_uses(stmt: &Stmt, handle: &str) -> Uses {
    let mut uses = Uses::default();
    visit::walk_stmt(stmt, &mut |e| match &e.kind {
        ExprKind::Ident(n) if n == handle => uses.total += 1,
        ExprKind::MethodCall { object, method, args, .. }
            if method == "join" && args.is_empty() && matches!(&object.kind, ExprKind::Ident(n) if n == handle) =>
        {
            uses.joins += 1
        }
        ExprKind::Closure { body, .. } | ExprKind::Spawn { body, .. } => {
            visit::walk_expr(body, &mut |x| {
                if matches!(&x.kind, ExprKind::Ident(n) if n == handle) {
                    uses.in_closure += 1;
                }
            });
        }
        _ => {}
    });
    uses
}

/// Every borrowing task anywhere in these statements, nested blocks and
/// closure bodies included.
pub fn all_windows(stmts: &[Stmt]) -> Vec<Window<'_>> {
    let mut out = Vec::new();
    collect(stmts, &mut out);
    let mut seen = std::collections::HashSet::new();
    out.retain(|w| seen.insert(w.spawn.id));
    out
}

fn collect<'s>(stmts: &'s [Stmt], out: &mut Vec<Window<'s>>) {
    out.extend(windows(stmts));
    for st in stmts {
        match &st.kind {
            StmtKind::While { body, .. }
            | StmtKind::WhileLet { body, .. }
            | StmtKind::Loop { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::ComptimeFor { body, .. }
            | StmtKind::Comptime(body) => collect(body, out),
            StmtKind::Ensure { body, catch_handler } => {
                collect(body, out);
                if let Some((_, handler)) = catch_handler {
                    collect(handler, out);
                }
            }
            _ => {}
        }
        visit::walk_stmt(st, &mut |e| match &e.kind {
            ExprKind::Block(body)
            | ExprKind::Loop { body, .. }
            | ExprKind::UsingBlock { body, .. }
            | ExprKind::WithAs { body, .. }
            | ExprKind::Unsafe { body }
            | ExprKind::Comptime { body } => collect(body, out),
            _ => {}
        });
    }
}
