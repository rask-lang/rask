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
//! `let` inside it isn't visible after it.
//!
//! A condition that calls a `comptime func` needs the interpreter, which runs
//! checked code, so the driver settles those first (#2676): it checks the
//! program once with their branches emptied, runs the conditions, and checks
//! again with the answers (`CallConditions`). A condition still undecided —
//! one that reads a generic's `comptime N`, one that failed to run — is left
//! as it was, for the instance or the interpreter to settle.

use std::collections::{HashMap, HashSet};

use rask_ast::comptime_if::{self, Fact};
use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::{NodeId, Span};
use rask_resolve::{ResolvedProgram, SymbolKind};

/// What the driver knows of the `comptime if` statements whose condition
/// calls something (a `comptime func`), which only the interpreter can run.
#[derive(Debug, Default, Clone)]
pub struct CallConditions {
    /// The arm each one keeps, by the `comptime if` statement's id, as the
    /// fold says (`FoldedStmt::Branch`): 0 the first `if`, 1 the first `else
    /// if`, one past the last condition the final `else` or nothing.
    pub settled: HashMap<NodeId, usize>,
    /// Empty both branches of the others, keeping the condition: the check
    /// that runs only so the conditions can be run, with nothing in a branch
    /// to fail it.
    pub blank_rest: bool,
    /// With `blank_rest`: where an earlier first check failed. Each function,
    /// test or benchmark holding one of these is cut down to the
    /// `comptime if`s it holds (`Cut`). `mut v = Vec.new()` whose element
    /// type only the emptied branch's `v.push(1)` gave fails that check, and
    /// so does a mistake anywhere; the conditions read neither
    /// (`settleable`).
    pub failed_at: Vec<Span>,
}

impl CallConditions {
    /// Did the earlier first check fail inside `span`?
    fn failed_in(&self, span: Span) -> bool {
        self.failed_at
            .iter()
            .any(|e| e.file_id == span.file_id && span.start <= e.start && e.end <= span.end)
    }

    /// Does any body hold a `comptime if` this would blank: one const facts
    /// can't decide and whose condition calls something? Only then is a
    /// first check worth its cost.
    pub fn any_to_run(decls: &[Decl], resolved: &ResolvedProgram) -> bool {
        struct Find<'r>(bool, &'r ResolvedProgram);
        impl<'a> rask_ast::visit::Visit<'a> for Find<'_> {
            fn expr(&mut self, _: &'a Expr) -> bool {
                !self.0
            }
            fn stmt(&mut self, s: &'a Stmt) -> bool {
                // Inside a `comptime for`, `f.has<A>()` is settled per
                // unrolled pass, in lowering.
                if matches!(s.kind, StmtKind::ComptimeFor { .. }) {
                    return false;
                }
                if let StmtKind::ComptimeIf(if_expr) = &s.kind {
                    self.0 |= settleable(if_expr, self.1);
                }
                !self.0
            }
        }
        let mut find = Find(false, resolved);
        for d in decls {
            rask_ast::visit::visit_decl(d, &mut find);
        }
        find.0
    }
}

/// Can the driver settle this `comptime if` once for the whole program? A
/// condition of its `else if` chain calls something, and the answer is the
/// same wherever the statement is: no condition names a type
/// (`reflect.is_struct<T>()` differs per instance of a generic, and lowering
/// settles it per instance) or a local or parameter (a `comptime N` differs
/// per call). The fold says which arm of the chain is kept.
fn settleable(if_expr: &Expr, resolved: &ResolvedProgram) -> bool {
    let ExprKind::If { cond, else_branch, .. } = &if_expr.kind else { return false };
    let conds = comptime_if::chain_conditions(cond, else_branch.as_deref());
    struct Fixed<'r>(bool, &'r ResolvedProgram);
    impl<'a> rask_ast::visit::Visit<'a> for Fixed<'_> {
        fn expr(&mut self, e: &'a Expr) -> bool {
            let fixed = match &e.kind {
                ExprKind::MethodCall { type_args, .. } => type_args.as_ref().is_none_or(Vec::is_empty),
                ExprKind::StructLit { type_args, .. } => type_args.is_empty(),
                ExprKind::GenericName { .. } | ExprKind::Field { .. } => e.written_type_args().is_empty(),
                ExprKind::Type(_) | ExprKind::Cast { .. } | ExprKind::Closure { .. } => false,
                // A name that isn't a module-level thing resolution found.
                ExprKind::Ident(_) => self
                    .1
                    .resolutions
                    .get(&e.id)
                    .and_then(|s| self.1.symbols.get(*s))
                    .is_some_and(|sym| !matches!(sym.kind, SymbolKind::Variable { .. } | SymbolKind::Parameter { .. })),
                _ => true,
            };
            self.0 &= fixed;
            self.0
        }
    }
    let mut fixed = Fixed(true, resolved);
    for c in &conds {
        rask_ast::visit::visit_expr(c, &mut fixed);
    }
    fixed.0 && conds.iter().any(|c| calls_something(c))
}

/// Does the condition call anything: `big()`, `limits.max(3)`?
fn calls_something(cond: &Expr) -> bool {
    struct Find(bool);
    impl<'a> rask_ast::visit::Visit<'a> for Find {
        fn expr(&mut self, e: &'a Expr) -> bool {
            self.0 |= matches!(e.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. });
            !self.0
        }
    }
    let mut find = Find(false);
    rask_ast::visit::visit_expr(cond, &mut find);
    find.0
}

/// What `decide` did to the bodies.
#[derive(Default)]
pub(crate) struct Decided {
    /// The blocks put where a decided `comptime if` was. That a taken branch
    /// leaves the function doesn't make the code after it dead, since the
    /// source holds the other branch too.
    pub taken: HashSet<NodeId>,
    /// The `comptime if`s emptied for the first check (`blank_rest`). Either
    /// branch may have returned, so the function isn't missing a return
    /// because of one.
    pub blanked: HashSet<NodeId>,
}

/// Replace each decided `comptime if` in `decls` by the branch it takes.
pub(crate) fn decide(decls: &mut [Decl], resolved: &ResolvedProgram, calls: &CallConditions) -> Decided {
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
    if facts.is_empty() && calls.settled.is_empty() && !calls.blank_rest {
        return Decided::default();
    }
    let mut fold = Fold {
        fact: &mut |e: &Expr| match &e.kind {
            ExprKind::Ident(_) => facts.get(key_at(e.id)?).cloned(),
            _ => variant(e),
        },
        calls,
        resolved,
        decided: Decided::default(),
    };
    rask_ast::rewrite::rewrite_decls(decls, &mut fold);
    let decided = fold.decided;
    if calls.blank_rest {
        let mut cut = Cut { calls, resolved, blanked: &decided.blanked, next_id: TRAP_ID_BASE };
        for d in decls.iter_mut() {
            let span = d.span;
            match &mut d.kind {
                DeclKind::Test(t) => cut.body_of(span, &mut t.body),
                DeclKind::Benchmark(b) => cut.body_of(span, &mut b.body),
                _ => {}
            }
        }
        rask_ast::rewrite::rewrite_decls(decls, &mut cut);
    }
    decided
}

/// Ids for the traps `hollow` adds. Above every range parsing, desugaring
/// and templates hand out, so the first check's copy of the program never
/// holds one twice.
const TRAP_ID_BASE: u32 = 70_000_000;

/// The first check's bodies that can't be trusted to run: one holding an
/// emptied `comptime if` would take neither branch, and one the earlier
/// first check failed in may not mean what it says. Each is cut down by
/// `hollow`, so a condition calling it stays unsettled this round instead
/// of being settled on a wrong answer (`g()` whose emptied
/// `comptime if a() { r = 1 }` leaves `r` at 0). Once that `comptime if`
/// settles, the next round runs the body whole.
struct Cut<'c> {
    calls: &'c CallConditions,
    resolved: &'c ResolvedProgram,
    blanked: &'c HashSet<NodeId>,
    next_id: u32,
}

impl Cut<'_> {
    fn body_of(&mut self, span: Span, body: &mut Vec<Stmt>) {
        if self.calls.failed_in(span) || holds_any(body, self.blanked) {
            hollow(body, span, self.resolved, &mut self.next_id);
        }
    }
}

impl rask_ast::rewrite::Rewrite for Cut<'_> {
    fn func(&mut self, f: &mut FnDecl) {
        let span = f.span;
        self.body_of(span, &mut f.body);
    }
}

/// Does `body` hold, anywhere, a statement whose id is in `ids`?
fn holds_any(body: &[Stmt], ids: &HashSet<NodeId>) -> bool {
    struct Find<'i>(bool, &'i HashSet<NodeId>);
    impl<'a> rask_ast::visit::Visit<'a> for Find<'_> {
        fn expr(&mut self, _: &'a Expr) -> bool {
            !self.0
        }
        fn stmt(&mut self, s: &'a Stmt) -> bool {
            self.0 |= self.1.contains(&s.id);
            !self.0
        }
    }
    let mut find = Find(false, ids);
    rask_ast::visit::visit_body(body, &mut find);
    find.0
}

struct Fold<'f> {
    fact: &'f mut dyn FnMut(&Expr) -> Option<Fact>,
    calls: &'f CallConditions,
    resolved: &'f ResolvedProgram,
    decided: Decided,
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
            let StmtKind::ComptimeIf(if_expr) = &stmt.kind else { continue };
            let call_condition = settleable(if_expr, self.resolved);
            let settled = if call_condition { self.calls.settled.get(&stmt.id).copied() } else { None };
            let taken = match settled {
                Some(index) => comptime_if::parts(stmt)
                    .and_then(|(_, then_branch, else_branch)| comptime_if::arm(then_branch, else_branch, index))
                    .map(<[Stmt]>::to_vec),
                None => self.taken(if_expr),
            };
            let StmtKind::ComptimeIf(if_expr) = &mut stmt.kind else { continue };
            if let Some(taken) = taken {
                let (id, span) = (if_expr.id, if_expr.span);
                self.decided.taken.insert(id);
                stmt.kind = StmtKind::Expr(Expr { id, kind: ExprKind::Block(taken), span });
            } else if self.calls.blank_rest && call_condition {
                clear(if_expr);
                self.decided.blanked.insert(stmt.id);
            }
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        // `let s = comptime if DEBUG { a } else { b }`. One whose condition
        // calls a `comptime func` is a value the fold computes; its branches
        // are checked, as any `comptime` block's code is.
        if let ExprKind::Comptime { body } = &expr.kind {
            if let [Stmt { kind: StmtKind::ComptimeIf(if_expr), .. }] = body.as_slice() {
                if let Some(taken) = self.taken(if_expr) {
                    self.decided.taken.insert(expr.id);
                    expr.kind = ExprKind::Block(taken);
                }
            }
        }
    }
}

/// Cut a body down to the settleable `comptime if`s anywhere in it, nested
/// ones included, side by side and emptied, then `assert false` and
/// `loop {}`. Running it stops at once, and it type-checks as never falling
/// off the end.
fn hollow(body: &mut Vec<Stmt>, span: Span, resolved: &ResolvedProgram, next_id: &mut u32) {
    struct Collect<'r> {
        resolved: &'r ResolvedProgram,
        found: Vec<Stmt>,
    }
    impl<'a> rask_ast::visit::Visit<'a> for Collect<'_> {
        fn expr(&mut self, _: &'a Expr) -> bool {
            true
        }
        fn stmt(&mut self, s: &'a Stmt) -> bool {
            // As in `any_to_run`: lowering settles these per unrolled pass.
            if matches!(s.kind, StmtKind::ComptimeFor { .. }) {
                return false;
            }
            if let StmtKind::ComptimeIf(if_expr) = &s.kind {
                if settleable(if_expr, self.resolved) {
                    let mut kept = s.clone();
                    if let StmtKind::ComptimeIf(e) = &mut kept.kind {
                        clear(e);
                    }
                    self.found.push(kept);
                }
            }
            true
        }
    }
    let mut collect = Collect { resolved, found: Vec::new() };
    rask_ast::visit::visit_body(body, &mut collect);
    let mut kept = collect.found;
    let mut fresh = || {
        *next_id += 1;
        NodeId(*next_id - 1)
    };
    let no = Expr { id: fresh(), kind: ExprKind::Bool(false), span };
    let assert = Expr { id: fresh(), kind: ExprKind::Assert { condition: Box::new(no), message: None }, span };
    kept.push(Stmt { id: fresh(), kind: StmtKind::Expr(assert), span });
    kept.push(Stmt { id: fresh(), kind: StmtKind::Loop { label: None, body: Vec::new() }, span });
    *body = kept;
}

/// Empty a `comptime if`'s branches: what's left can't fail on whatever
/// they held.
fn clear(e: &mut Expr) {
    match &mut e.kind {
        ExprKind::If { then_branch, else_branch, .. } => {
            clear(then_branch);
            if let Some(e) = else_branch.as_deref_mut() {
                clear(e);
            }
        }
        ExprKind::Block(stmts) => stmts.clear(),
        _ => {}
    }
}
