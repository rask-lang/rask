// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! A `comptime if` whose condition reads only module consts, decided before
//! the bodies are checked (ctrl.comptime/CT59).
//!
//! `const DEBUG = false` then `comptime if DEBUG { ... }`: the branch the
//! program drops is syntax-checked only, like a `comptime if cfg.os == ...`
//! for another target. The build configuration is folded in before names
//! resolve (`rask_compiler::apply_cfg`); a const can't be, because only
//! resolution says whether `DEBUG` is the module's const or a local that
//! shadows it. So this runs on the resolved program, at the start of the
//! check, and puts the taken branch where the `comptime if` was.
//!
//! The taken branch stays a block: resolution gave it its own scope, and a
//! `let` inside it isn't visible after it. A condition this can't decide —
//! one that calls a `comptime func`, reads a generic's `comptime N` — is left
//! as it was, for the instance or the interpreter to settle.

use std::collections::{HashMap, HashSet};

use rask_ast::comptime_if::{self, Fact};
use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::{NodeId, Span};
use rask_resolve::{ResolvedProgram, SymbolKind};

/// Replace each decided `comptime if` in `decls` by the branch it takes.
/// Returns the ids of the blocks put in their place: that a taken branch
/// leaves the function doesn't make the code after it dead, since the source
/// holds the other branch too.
pub(crate) fn decide(decls: &mut [Decl], resolved: &ResolvedProgram) -> HashSet<NodeId> {
    // Each const by its declaration's id, so a const named like another
    // package's, or like a local, is still the one resolution found.
    let keys: HashMap<NodeId, String> = decls
        .iter()
        .filter(|d| matches!(d.kind, DeclKind::Const(_)))
        .map(|d| (d.id, d.id.0.to_string()))
        .collect();
    let const_of = |node: NodeId| -> Option<NodeId> {
        let sym = resolved.symbols.get(*resolved.resolutions.get(&node)?)?;
        match sym.kind {
            SymbolKind::Constant { decl } => decl,
            _ => None,
        }
    };
    let key_at = |node: NodeId| const_of(node).and_then(|d| keys.get(&d)).map(String::as_str);
    // Each enum's payload-less variants, under its declaration's span (what
    // resolution gives the enum's symbol) and keyed by its declaration id,
    // so two packages' `Mode` stay apart.
    let enums: Vec<(Span, String, HashSet<String>)> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Enum(e) => Some((
                d.span,
                d.id.0.to_string(),
                e.variants.iter().filter(|v| v.fields.is_empty()).map(|v| v.name.clone()).collect(),
            )),
            _ => None,
        })
        .collect();
    // `Mode.Fast`, `libpkg.Mode.Fast`: the path's head resolves to the enum.
    let variant = |e: &Expr| -> Option<Fact> {
        let ExprKind::Field { object, field, .. } = &e.kind else { return None };
        let sym = resolved.symbols.get(*resolved.resolutions.get(&object.id)?)?;
        if !matches!(sym.kind, SymbolKind::Enum { .. }) {
            return None;
        }
        let (_, ty, plain) = enums.iter().find(|(span, ..)| *span == sym.span)?;
        plain.contains(field).then(|| Fact::Variant { ty: ty.clone(), variant: field.clone() })
    };
    let facts = comptime_if::const_facts_keyed(
        decls.iter().filter_map(|d| match &d.kind {
            DeclKind::Const(c) => Some((
                keys[&d.id].as_str(),
                &c.init,
                c.ty.as_ref().and_then(|t| t.bare_name()),
            )),
            _ => None,
        }),
        &key_at,
        &variant,
    );
    if facts.is_empty() {
        return HashSet::new();
    }
    let mut fold = Fold {
        fact: &mut |e: &Expr| match &e.kind {
            ExprKind::Ident(_) => facts.get(key_at(e.id)?).cloned(),
            _ => variant(e),
        },
        decided: HashSet::new(),
    };
    rask_ast::rewrite::rewrite_decls(decls, &mut fold);
    fold.decided
}

struct Fold<'f> {
    fact: &'f mut dyn FnMut(&Expr) -> Option<Fact>,
    decided: HashSet<NodeId>,
}

impl Fold<'_> {
    /// The statements of the branch a decided `comptime if` takes.
    fn taken(&mut self, if_expr: &Expr) -> Option<Vec<Stmt>> {
        let ExprKind::If { cond, then_branch, else_branch, .. } = &if_expr.kind else { return None };
        let mut fact = |e: &Expr| (self.fact)(e);
        Some(comptime_if::choose(cond, then_branch, else_branch.as_deref(), &mut fact)?.to_vec())
    }
}

impl rask_ast::rewrite::Rewrite for Fold<'_> {
    fn body(&mut self, stmts: &mut Vec<Stmt>) {
        for stmt in stmts {
            if let StmtKind::ComptimeIf(if_expr) = &stmt.kind {
                if let Some(taken) = self.taken(if_expr) {
                    let (id, span) = (if_expr.id, if_expr.span);
                    self.decided.insert(id);
                    stmt.kind = StmtKind::Expr(Expr { id, kind: ExprKind::Block(taken), span });
                }
            }
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        // `let s = comptime if DEBUG { a } else { b }`.
        if let ExprKind::Comptime { body } = &expr.kind {
            if let [Stmt { kind: StmtKind::ComptimeIf(if_expr), .. }] = body.as_slice() {
                if let Some(taken) = self.taken(if_expr) {
                    self.decided.insert(expr.id);
                    expr.kind = ExprKind::Block(taken);
                }
            }
        }
    }
}
