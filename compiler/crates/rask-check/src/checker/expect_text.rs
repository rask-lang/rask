// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Where `expect_text` may be called (std.testing/T25): in a runtime test
//! block's own body, so a call runs at most once per run. In a loop, a closure,
//! a spawned task, a comptime block or outside a test, one call site would
//! stand for several texts, and `rask test --update` has one place to write.

use std::collections::HashSet;

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{visit_body, visit_decl, Visit};
use rask_ast::NodeId;

use super::errors::{ExpectTextMisuse, TypeError};
use super::TypeChecker;

impl TypeChecker {
    /// Whether `func` names the builtin `expect_text`: a program's own
    /// function of that name shadows it.
    fn names_expect_text(&self, func: &Expr) -> bool {
        let ExprKind::Ident(name) = &func.kind else { return false };
        if name != "expect_text" {
            return false;
        }
        match self.resolved.resolutions.get(&func.id) {
            None => true,
            Some(sym) => matches!(
                self.resolved.symbols.get(*sym).map(|s| &s.kind),
                Some(rask_resolve::SymbolKind::BuiltinFunction {
                    builtin: rask_resolve::BuiltinFunctionKind::ExpectText,
                    ..
                })
            ),
        }
    }

    pub(super) fn check_expect_text_placement(&mut self, decls: &[Decl]) {
        // Calls in a runtime test's own body, outside loops and closures.
        let mut allowed: HashSet<NodeId> = HashSet::new();
        for decl in decls {
            if let DeclKind::Test(t) = &decl.kind {
                if !t.is_comptime {
                    let mut v = Allowed { checker: self, found: &mut allowed };
                    visit_body(&t.body, &mut v);
                }
            }
        }

        let mut found: Vec<TypeError> = Vec::new();
        for decl in decls {
            let mut v = Misplaced {
                checker: self,
                allowed: &allowed,
                depth: Vec::new(),
                callees: HashSet::new(),
                found: &mut found,
            };
            visit_decl(decl, &mut v);
        }
        found.sort_by_key(|e| match e {
            TypeError::ExpectTextMisuse { span, .. } => (span.file_id, span.start),
            _ => (0, 0),
        });
        self.errors.extend(found);
    }
}

/// Whether a statement or expression starts a body that may run more than
/// once, or not as part of the test: where a call stops being allowed.
fn boundary_stmt(stmt: &Stmt) -> Option<ExpectTextMisuse> {
    match &stmt.kind {
        StmtKind::While { .. }
        | StmtKind::WhileLet { .. }
        | StmtKind::Loop { .. }
        | StmtKind::For { .. }
        | StmtKind::ComptimeFor { .. } => Some(ExpectTextMisuse::InLoop),
        StmtKind::Comptime(_) => Some(ExpectTextMisuse::OutsideTest),
        _ => None,
    }
}

fn boundary_expr(expr: &Expr) -> Option<ExpectTextMisuse> {
    match &expr.kind {
        ExprKind::Loop { .. } => Some(ExpectTextMisuse::InLoop),
        ExprKind::Closure { .. } | ExprKind::Spawn { .. } => Some(ExpectTextMisuse::InClosure),
        ExprKind::Comptime { .. } => Some(ExpectTextMisuse::OutsideTest),
        _ => None,
    }
}

struct Allowed<'c, 'f> {
    checker: &'c TypeChecker,
    found: &'f mut HashSet<NodeId>,
}

impl<'a> Visit<'a> for Allowed<'_, '_> {
    fn expr(&mut self, expr: &'a Expr) -> bool {
        if boundary_expr(expr).is_some() {
            return false;
        }
        if let ExprKind::Call { func, .. } = &expr.kind {
            if self.checker.names_expect_text(func) {
                self.found.insert(expr.id);
            }
        }
        true
    }
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        boundary_stmt(stmt).is_none()
    }
}

struct Misplaced<'c, 'f> {
    checker: &'c TypeChecker,
    allowed: &'f HashSet<NodeId>,
    /// Innermost boundary entered, as a stack of (node, why). The walk has
    /// no exit hook, so a boundary is popped by span containment.
    depth: Vec<(rask_ast::Span, ExpectTextMisuse)>,
    /// Ident nodes that are a call's callee, so not a use as a value.
    callees: HashSet<NodeId>,
    found: &'f mut Vec<TypeError>,
}

impl Misplaced<'_, '_> {
    fn enter(&mut self, span: rask_ast::Span, why: Option<ExpectTextMisuse>) {
        while let Some((outer, _)) = self.depth.last() {
            if outer.start <= span.start && span.end <= outer.end {
                break;
            }
            self.depth.pop();
        }
        if let Some(why) = why {
            self.depth.push((span, why));
        }
    }

    fn context(&self) -> ExpectTextMisuse {
        // The outermost boundary decides: a closure inside a loop is a loop.
        match self.depth.first() {
            Some((_, why)) => *why,
            None => ExpectTextMisuse::OutsideTest,
        }
    }
}

impl<'a> Visit<'a> for Misplaced<'_, '_> {
    fn expr(&mut self, expr: &'a Expr) -> bool {
        self.enter(expr.span, boundary_expr(expr));
        match &expr.kind {
            ExprKind::Call { func, .. } if self.checker.names_expect_text(func) => {
                self.callees.insert(func.id);
                if !self.allowed.contains(&expr.id) {
                    let why = self.context();
                    self.found.push(TypeError::ExpectTextMisuse { why, span: expr.span });
                }
            }
            ExprKind::Ident(_)
                if !self.callees.contains(&expr.id) && self.checker.names_expect_text(expr) =>
            {
                self.found.push(TypeError::ExpectTextMisuse {
                    why: ExpectTextMisuse::AsValue,
                    span: expr.span,
                });
            }
            _ => {}
        }
        true
    }
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        self.enter(stmt.span, boundary_stmt(stmt));
        true
    }
}
