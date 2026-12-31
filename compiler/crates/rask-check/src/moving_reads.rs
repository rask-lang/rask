// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Which reads of a name hand its value to a new owner.
//!
//! `let b = a`, `consume(a)` into a `take` parameter, `return a`, `Pair(a, 1)`,
//! `Heap(a)`: the value leaves `a` there, unless its type is Copy. This is a
//! fact about where the read sits and the callee it sits in, so it is read off
//! the checked tree and the modes the checker recorded for each call
//! (`TypedProgram::call_modes`). Whether the program may do it is the
//! ownership check's question, on MIR.
//!
//! Lowering reads these to take a value out of a slot it reaches by address;
//! the interpreter empties the name, so the last owner of a channel end is the
//! one that drops it (#2037). A `match` arm binding the whole scrutinee
//! variable is recorded by its pattern: only that arm takes the value.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl, TypeParam};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::ty::ParamMode;
use rask_ast::visit::{visit_body, Visit};
use rask_ast::NodeId;
use rask_resolve::SymbolId;
use rask_types::{Type, TypeDef};

use crate::{CopyVerdict, TypeTable, TypedProgram};

/// Places given away, by the identifier at their root: the field path under
/// it (empty for the whole binding) and the expression that takes it, the
/// one a backend has finished evaluating when the value is gone. `eat(p.a)`
/// is `p` → `(["a"], eat(p.a))`; `let d = c` is `c` → `([], c)`.
pub type Consumed = HashMap<NodeId, Vec<(Vec<String>, NodeId)>>;

/// Identifiers whose optional or result payload is handed on while the
/// binding stays: `o` in `eat(o!)`, `let b = o ?? fallback`, `eat(p.o!)`.
pub type Payloads = HashSet<NodeId>;

/// What `find` reports.
pub struct Moves {
    /// Reads that hand a binding to a new owner.
    pub reads: HashSet<NodeId>,
    pub consumed: Consumed,
    pub payloads: Payloads,
    /// Each `match` on a variable or field whose type moves, for
    /// `taking_matches` once closures' captures are known too.
    pub matches: Vec<MatchOn>,
}

/// A `match` on a place whose type moves.
pub struct MatchOn {
    pub id: NodeId,
    /// The variable the scrutinee reads: `m` in `match m` and `match m.state`.
    pub root: NodeId,
    /// Each arm's pattern.
    pub arms: Vec<NodeId>,
}

/// The matches an arm of which gives away the scrutinee or part of it: a
/// pattern that names the whole value and hands it on, or a binding whose
/// value (or a field of it) goes to a new owner (type.enums, `[takes]`).
/// `carried` are the variables closures take in. A binding that is itself
/// matched on by a taking match is given away too, so the outer match takes.
pub fn taking_matches(
    typed: &TypedProgram,
    moves: &Moves,
    carried: impl IntoIterator<Item = SymbolId>,
) -> HashSet<NodeId> {
    let mut given: HashSet<u32> =
        moves.consumed.keys().filter_map(|read| typed.resolutions.get(read)).map(|s| s.0).collect();
    given.extend(carried.into_iter().map(|s| s.0));
    let mut taking = HashSet::new();
    loop {
        let before = taking.len();
        for m in &moves.matches {
            if taking.contains(&m.id) {
                continue;
            }
            let takes = m.arms.iter().any(|pat| {
                moves.reads.contains(pat)
                    || typed.pattern_bindings.get(pat).is_some_and(|r| r.clone().any(|s| given.contains(&s)))
            });
            if takes {
                taking.insert(m.id);
                if let Some(s) = typed.resolutions.get(&m.root) {
                    given.insert(s.0);
                }
            }
        }
        if taking.len() == before {
            return taking;
        }
    }
}

/// Every read in `bodies` that hands its value on, every place given away,
/// every payload handed on, and the matches that take their scrutinee. Run
/// on the rewritten declarations: placed arguments are in parameter order
/// there, which is the order `call_modes` lists.
pub fn find(typed: &TypedProgram, bodies: &[&[Decl]]) -> Moves {
    let mut found = Found {
        typed,
        params: Vec::new(),
        copy_params: Vec::new(),
        scrutinees: HashSet::new(),
        out: HashSet::new(),
        consumed: HashMap::new(),
        payloads: HashSet::new(),
        valueless_breaks: HashSet::new(),
        matches: Vec::new(),
    };
    for decls in bodies {
        for decl in decls.iter() {
            match &decl.kind {
                DeclKind::Fn(f) => found.body(f, &[], &[]),
                DeclKind::Struct(s) => s.methods.iter().for_each(|m| found.body(m, &[], &s.type_params)),
                DeclKind::Enum(e) => e.methods.iter().for_each(|m| found.body(m, &[], &e.type_params)),
                DeclKind::Interface(t) => t.methods.iter().for_each(|m| found.body(m, &[], &[])),
                DeclKind::Impl(i) => {
                    let header = crate::header_type_params(i, &typed.types);
                    i.methods.iter().for_each(|m| found.body(m, &header, &i.where_bounds));
                }
                DeclKind::Test(t) => found.list(&t.body),
                DeclKind::Benchmark(b) => found.list(&b.body),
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
    Moves { reads: found.out, consumed: found.consumed, payloads: found.payloads, matches: found.matches }
}

struct Found<'a> {
    typed: &'a TypedProgram,
    /// The type parameters in scope, and which of them are bounded Copy.
    params: Vec<String>,
    copy_params: Vec<String>,
    /// `match (a, b)`: a tuple built only to be matched on. Its parts are
    /// looked at in place, not moved into it.
    scrutinees: HashSet<NodeId>,
    out: HashSet<NodeId>,
    consumed: Consumed,
    payloads: Payloads,
    /// `break v` out of a loop used as a statement: the loop has no value,
    /// so `v` goes nowhere and its variable keeps it (#2416).
    valueless_breaks: HashSet<NodeId>,
    /// Each `match` on a variable or field whose type moves, with its arms'
    /// patterns.
    matches: Vec<MatchOn>,
}

impl Found<'_> {
    fn body(&mut self, f: &FnDecl, header: &[String], owner: &[TypeParam]) {
        self.params = header.to_vec();
        self.params.extend(owner.iter().map(|p| p.name.clone()));
        self.params.extend(rask_ast::type_params::signature_type_param_names(f));
        self.copy_params = owner
            .iter()
            .chain(&f.type_params)
            .filter(|p| p.bounds.iter().any(|b| b.ty.name().is_some_and(|n| crate::bound_implies_copy(&n))))
            .map(|p| p.name.clone())
            .collect();
        self.list(&f.body);
    }

    fn list(&mut self, body: &[Stmt]) {
        visit_body(body, self);
    }

    /// A value going to a new owner in `at`: the place it reads, through the
    /// blocks and branches that yield it.
    fn hand_on(&mut self, e: &Expr, at: NodeId) {
        // A box read as its payload hands on what `*h` would, and `*h`
        // takes nothing from `h`: the box keeps its block and its owner
        // still drops it. The read is recorded on the branch that yields the
        // box, `let y: i64 = if c { h } else { 3 }` on the `if` (mem.heap/HP5).
        if self.typed.heap_payload_reads.contains(&e.id) {
            return;
        }
        match &e.kind {
            ExprKind::Ident(_) => {
                if self.moves(e) {
                    self.out.insert(e.id);
                    self.consumed.entry(e.id).or_default().push((Vec::new(), at));
                }
            }
            ExprKind::Field { .. } => self.give_place(e, at),
            ExprKind::Block(stmts) => {
                if let Some(Stmt { kind: StmtKind::Expr(tail), .. }) = stmts.last() {
                    self.hand_on(tail, at);
                }
            }
            ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => {
                self.hand_on(then_branch, at);
                if let Some(e) = else_branch {
                    self.hand_on(e, at);
                }
            }
            ExprKind::Match { arms, .. } => arms.iter().for_each(|a| self.hand_on(&a.body, at)),
            // `return c as any Closer`: the box is the value handed on, and it
            // owns what it boxes. A numeric cast reads a Copy value, which
            // doesn't move.
            ExprKind::Cast { expr: inner, .. } => self.hand_on(inner, at),
            // `make() catch e => fallback`: the fallback is the value when
            // the call fails.
            ExprKind::Catch { clause, .. } => self.hand_on(&clause.body, at),
            // `eat(o!)`, `eat(o ?? fallback)`: the payload leaves `o`, which
            // stays bound. The fallback isn't recorded: it moves only when
            // `o` is empty.
            ExprKind::Unwrap { expr: inner, .. } | ExprKind::NullCoalesce { value: inner, .. } => {
                if self.moves(e) {
                    self.give_payload(inner);
                }
            }
            _ => {}
        }
    }

    /// `p.a.b` given away in `at`, when it holds something that moves. The
    /// root stays bound; only the field is gone.
    fn give_place(&mut self, place: &Expr, at: NodeId) {
        if !self.moves(place) {
            return;
        }
        let mut path = Vec::new();
        let mut root = place;
        while let ExprKind::Field { object, field, .. } = &root.kind {
            path.push(field.clone());
            root = object;
        }
        match root.kind {
            ExprKind::Ident(_) => {
                path.reverse();
                self.consumed.entry(root.id).or_default().push((path, at));
            }
            // `eat(o!.bag)`, `eat((o ?? x).bag)`: part of `o`'s payload.
            ExprKind::Unwrap { expr: ref inner, .. } | ExprKind::NullCoalesce { value: ref inner, .. } => {
                self.give_payload(inner)
            }
            _ => {}
        }
    }

    /// Part of the payload under `place` handed on while its binding stays:
    /// the identifier at its root, through fields and further unwraps
    /// (`o!!`, `p.o!.bag`, `(o ?? x)!`).
    fn give_payload(&mut self, place: &Expr) {
        let mut root = place;
        loop {
            match &root.kind {
                ExprKind::Field { object, .. } => root = object,
                ExprKind::Unwrap { expr, .. } | ExprKind::NullCoalesce { value: expr, .. } => root = expr,
                ExprKind::Ident(_) => {
                    self.payloads.insert(root.id);
                    return;
                }
                _ => return,
            }
        }
    }

    /// Whether a read of this node's type moves: anything but Copy, a type
    /// parameter without a Copy bound included (type.generics/G1a).
    fn moves(&self, e: &Expr) -> bool {
        // A module `const` has no owner to take it from: each read is a
        // fresh copy of the value.
        let constant = self.typed.resolutions.get(&e.id).and_then(|s| self.typed.symbols.get(*s));
        if constant.is_some_and(|s| matches!(s.kind, rask_resolve::SymbolKind::Constant { .. })) {
            return false;
        }
        let Some(ty) = self.typed.node_types.get(&e.id) else { return false };
        // A box read as its payload (mem.heap/HP5) hands on the payload, not
        // the box: `x = h` on a `Heap<i64>` copies the number and `h` keeps
        // its block.
        let ty = if self.typed.heap_payload_reads.contains(&e.id) { ty.peel_heap() } else { ty };
        let is_param = |n: &str| self.params.iter().any(|p| p == n);
        let copy_param = |n: &str| self.copy_params.iter().any(|p| p == n);
        self.typed.types.copy_verdict_with(ty, &is_param, &copy_param) != CopyVerdict::Copy
    }

    /// An arm pattern that names the whole value: `other`, not `None` or
    /// `_`.
    fn binds_whole(&self, pat: &rask_ast::expr::Pattern) -> bool {
        matches!(pat.kind, rask_ast::expr::PatternKind::Ident(_))
            && !matches!(self.typed.pattern_targets.get(&pat.id), Some(rask_types::PatternTarget::Variant { .. }))
    }

    /// `Shape.Circle(r)`: a variant built from its payload.
    fn names_a_variant(&self, object: &Expr, method: &str) -> bool {
        let Some(name) = object.name() else { return false };
        let Some(id) = self.typed.types.get_type_id(name) else { return false };
        matches!(self.typed.types.get(id), Some(TypeDef::Enum { variants, .. }) if variants.iter().any(|(v, _)| v == method))
    }

    /// `Config(port: 1, ..base)` moves out of `base` the fields it fills,
    /// so `base` goes when one of them isn't Copy.
    fn spread_takes(&self, lit: &Expr, listed: &[String]) -> bool {
        let Some(ty) = self.typed.node_types.get(&lit.id) else { return false };
        let (id, args) = match ty {
            Type::Named(id) => (id, &[][..]),
            Type::Generic { base, args } => (base, &args[..]),
            _ => return false,
        };
        let Some(TypeDef::Struct { fields, type_params, .. }) = self.typed.types.get(*id) else { return false };
        // `Tri<i64>`'s `a: T` is an `i64` here, which copies.
        let subst = TypeTable::generic_field_subst(type_params, args);
        let is_param = |n: &str| self.params.iter().any(|p| p == n);
        let copy_param = |n: &str| self.copy_params.iter().any(|p| p == n);
        fields.iter().filter(|(n, _)| !listed.contains(n)).any(|(_, t)| {
            let t = TypeTable::substitute_generic_field(t, &subst);
            self.typed.types.copy_verdict_with(&t, &is_param, &copy_param) != CopyVerdict::Copy
        })
    }
}

impl<'a> Visit<'a> for Found<'_> {
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        match &stmt.kind {
            StmtKind::Let { init, .. }
            | StmtKind::Mut { init, .. }
            | StmtKind::LetTuple { init, .. }
            | StmtKind::MutTuple { init, .. } => self.hand_on(init, init.id),
            StmtKind::Assign { value, op: None, .. } => self.hand_on(value, value.id),
            StmtKind::Return(Some(value)) => self.hand_on(value, value.id),
            StmtKind::Break { value: Some(value), .. } if !self.valueless_breaks.contains(&stmt.id) => {
                self.hand_on(value, value.id)
            }
            StmtKind::Loop { label, body }
            | StmtKind::While { label, body, .. }
            | StmtKind::WhileLet { label, body, .. }
            | StmtKind::For { label, body, .. } => {
                let mut breaks = Breaks { label: None, out: &mut self.valueless_breaks };
                visit_body(body, &mut breaks);
                if let Some(l) = label {
                    let mut breaks = Breaks { label: Some(l), out: &mut self.valueless_breaks };
                    visit_body(body, &mut breaks);
                }
            }
            _ => {}
        }
        true
    }

    fn expr(&mut self, e: &'a Expr) -> bool {
        match &e.kind {
            ExprKind::Call { args, .. } => {
                if let Some(modes) = self.typed.call_modes.get(&e.id) {
                    for (arg, mode) in args.iter().zip(&modes.params) {
                        if *mode == ParamMode::Take {
                            self.hand_on(&arg.expr, e.id);
                        }
                    }
                }
            }
            ExprKind::MethodCall { object, method, args, .. } => {
                if self.names_a_variant(object, method) {
                    args.iter().for_each(|a| self.hand_on(&a.expr, e.id));
                } else if let Some(modes) = self.typed.call_modes.get(&e.id) {
                    // `b.finish()` with `func finish(take self)`.
                    if modes.takes_self {
                        self.hand_on(object, e.id);
                    }
                    for (arg, mode) in args.iter().zip(&modes.params) {
                        if *mode == ParamMode::Take {
                            self.hand_on(&arg.expr, e.id);
                        }
                    }
                }
            }
            ExprKind::Match { scrutinee: s, .. } | ExprKind::IfLet { expr: s, .. } | ExprKind::IsPattern { expr: s, .. } => {
                if matches!(s.kind, ExprKind::Tuple(_)) {
                    self.scrutinees.insert(s.id);
                }
                // `match s { other => keep.push(other) }`: the arm's binding
                // is the value's new owner. After the match `s` is gone, or
                // maybe gone, so it can only be refilled or dropped.
                // The hand-over is each such arm's pattern: an arm that
                // returns or fails a `try` has already taken the value.
                // A variable handed on this way is taken by the arm, not by
                // the read: `match t { Tok.Num(n) => …, other => … }` keeps
                // `t` when the `Tok.Num` arm runs. The arm's pattern id is
                // the moving read; a guarded arm takes it once the guard
                // has passed.
                if let ExprKind::Match { arms, .. } = &e.kind {
                    if matches!(s.kind, ExprKind::Ident(_) | ExprKind::Field { .. }) && self.moves(s) {
                        let mut root = &**s;
                        while let ExprKind::Field { object, .. } = &root.kind {
                            root = &**object;
                        }
                        self.matches.push(MatchOn { id: e.id, root: root.id, arms: arms.iter().map(|a| a.pattern.id).collect() });
                    }
                    let whole: Vec<_> = arms.iter().filter(|a| self.binds_whole(&a.pattern)).map(|a| a.pattern.id).collect();
                    for at in whole {
                        if matches!(s.kind, ExprKind::Ident(_)) {
                            if self.moves(s) {
                                self.out.insert(at);
                                self.consumed.entry(s.id).or_default().push((Vec::new(), at));
                            }
                        } else {
                            self.hand_on(s, at);
                        }
                    }
                }
            }
            ExprKind::Tuple(_) if self.scrutinees.contains(&e.id) => {}
            ExprKind::Tuple(parts) | ExprKind::Array(parts) => parts.iter().for_each(|p| self.hand_on(p, e.id)),
            ExprKind::StructLit { fields, spread, .. } => {
                fields.iter().for_each(|f| self.hand_on(&f.value, e.id));
                if let Some(base) = spread {
                    let listed: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
                    if self.spread_takes(e, &listed) {
                        self.hand_on(base, e.id);
                    }
                }
            }
            ExprKind::Unary { op: rask_ast::expr::UnaryOp::Heap, operand } => self.hand_on(operand, e.id),
            // `take p.pending`: the payload leaves the place, `none` stays.
            ExprKind::Take { place } => match &place.kind {
                ExprKind::Ident(_) => {
                    if self.moves(place) {
                        self.consumed.entry(place.id).or_default().push((Vec::new(), e.id));
                    }
                }
                _ => self.give_place(place, e.id),
            },
            _ => {}
        }
        true
    }
}

/// The `break v`s that leave one loop: unlabelled ones outside any nested
/// loop (`label: None`), or every `break 'label v` (`label: Some`). A
/// closure's body leaves nothing.
struct Breaks<'o> {
    label: Option<&'o str>,
    out: &'o mut HashSet<NodeId>,
}

impl<'a> Visit<'a> for Breaks<'_> {
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        match &stmt.kind {
            StmtKind::Break { label, value: Some(_) } if label.as_deref() == self.label => {
                self.out.insert(stmt.id);
                true
            }
            StmtKind::Loop { .. } | StmtKind::While { .. } | StmtKind::WhileLet { .. } | StmtKind::For { .. } => {
                self.label.is_some()
            }
            _ => true,
        }
    }

    fn expr(&mut self, e: &'a Expr) -> bool {
        match e.kind {
            ExprKind::Closure { .. } => false,
            ExprKind::Loop { .. } => self.label.is_some(),
            _ => true,
        }
    }
}
