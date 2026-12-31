// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Which assignments build their new value out of the old one.
//!
//! Writing over a place releases what it held, except when the new value was
//! made from it:
//!
//! ```text
//! self.list = More(h, Heap(self.list))              // old list is the tail
//! self.bag = Bag(tag: self.bag.tag.clone(), …)   // old bag is garbage
//! ```
//!
//! Releasing the first frees what the new value points at. Lowering asks this
//! set which is which. An assignment is in it when something in its value
//! takes ownership of the place, of part of it, or of something holding it:
//! a `take` argument or receiver, a struct, tuple or array literal's element, a
//! variant's payload, `Heap(x)`, a channel send, or the value itself.
//!
//! The other half is an assignment that refills a place an earlier statement
//! in the same block moved out of — mem.parameters/PM7's consume-and-replace:
//!
//! ```text
//! let old = self.memtable          // the old memtable is `old`'s now
//! self.memtable = Memtable.new()   // nothing left in the slot to release
//! ```
//!
//! Releasing there freed what `old` holds (#1496). `let old = o!` before
//! `o = …` pairs the same way, the payload moving out of `o`. The
//! field read in the `let` is in the set too: lowering reads it as a move, so
//! the frame owns `old` and frees what it holds.
//!
//! It is a fact lowering needs about every body it compiles, the stdlib's
//! included, so it is worked out on its own and reports nothing. Whether a
//! body follows the ownership rules is the checker's question, asked of the
//! program on every compile and of the stdlib by its own test.

use std::collections::HashSet;

use rask_ast::decl::Decl;
use rask_ast::expr::{Expr, ExprKind, UnaryOp};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{self, Visit};
use rask_ast::NodeId;
use rask_ast::ty::ParamMode;
use rask_types::TypeDef;

use crate::CopyVerdict;

use crate::bodies::Body;
use crate::writes::Writes;
use crate::TypedProgram;

/// The assignments in `bodies` whose value takes the place they write. Run
/// on the rewritten declarations, like the other facts lowering reads.
pub fn find(typed: &TypedProgram, bodies: &[&[Decl]]) -> HashSet<NodeId> {
    let writes = Writes::infer(typed, bodies);
    let mut found = HashSet::new();
    for decls in bodies {
        for body in crate::bodies::bodies(decls, typed) {
            let mut finder = Finder { typed, writes: &writes, body: &body, found: &mut found };
            finder.refills_in(body.stmts);
            visit::visit_body(body.stmts, &mut finder);
        }
    }
    found
}

struct Finder<'f, 'd> {
    typed: &'f TypedProgram,
    writes: &'f Writes<'f>,
    body: &'f Body<'d>,
    found: &'f mut HashSet<NodeId>,
}

impl<'e> Visit<'e> for Finder<'_, '_> {
    fn expr(&mut self, _expr: &'e Expr) -> bool {
        true
    }

    /// Every nested statement list pairs its own moves and refills: a block,
    /// a branch, and a loop body, where `let list = item.1; item.1 = …` on a
    /// `for mutate` item once stayed a view of the slot the refill freed
    /// (#2248).
    fn list(&mut self, stmts: &'e [Stmt], _last_is_value: bool) {
        self.refills_in(stmts);
    }

    fn stmt(&mut self, stmt: &'e Stmt) -> bool {
        if let StmtKind::Assign { target, value, .. } = &stmt.kind {
            if let Some(place) = place_path(target) {
                if let Some(parts) = self.field_parts_moved(value, &place) {
                    // Only fields of the old value move, and each is read as a
                    // take (zeroed in the old value). The assignment then
                    // releases the rest of it like any other.
                    self.found.extend(parts);
                } else if self.takes(value, &place) {
                    self.found.insert(stmt.id);
                }
            }
        }
        true
    }
}

impl Finder<'_, '_> {
    /// A read of `e` moves it: anything but Copy, a type parameter without
    /// a Copy bound included.
    fn moves_value(&self, e: &Expr) -> bool {
        let Some(ty) = self.typed.node_types.get(&e.id) else { return true };
        let is_param = |n: &str| self.body.is_param(n);
        let copy_param = |n: &str| self.body.is_copy_param(n);
        self.typed.types.copy_verdict_with(ty, &is_param, &copy_param) != CopyVerdict::Copy
    }

    /// Assignments in one statement list that refill a field an earlier `let`
    /// of the same list moved out of, and the field reads that moved them.
    /// Only the same list: a move inside a branch leaves the slot full on the
    /// other path, and that one still has to be released.
    ///
    /// Only a `let`'s move. A field handed to a `take` parameter is released
    /// at the refill as before; that convention is the callee's, and a
    /// whole-variable `b = …` after `eat(b)` relies on it.
    fn refills_in(&mut self, stmts: &[Stmt]) {
        for (take, refill) in refill_pairs(self, stmts) {
            self.found.insert(take);
            self.found.insert(refill);
        }
    }

    /// The field reads in `value` that move a part of `place`, when every move
    /// of it is such a read: `c = Cursor(label: "new", hist: c.hist)` moves
    /// `hist` and nothing else, so the old `label` is still the old value's
    /// to release. `None` when `place` itself moves (`c = Wrap(inner: c)`),
    /// when the value is itself the field, or when the path goes through an
    /// index, where one element can't be told from another.
    fn field_parts_moved(&self, value: &Expr, place: &[String]) -> Option<Vec<NodeId>> {
        if self.moves(value, place) {
            return None;
        }
        let mut parts: Vec<NodeId> = Vec::new();
        let mut whole = false;
        visit::walk_expr(value, &mut |e| {
            for c in self.owned_children(e) {
                if !self.moves(c, place) {
                    continue;
                }
                let strict_field = matches!(c.kind, ExprKind::Field { .. })
                    && place_path(c).is_some_and(|p| {
                        p.len() > place.len() && p[..place.len()] == *place && !p.iter().any(|s| s == "[]")
                    });
                if strict_field {
                    parts.push(c.id);
                } else {
                    whole = true;
                }
            }
        });
        (!whole && !parts.is_empty() && !place.iter().any(|s| s == "[]")).then_some(parts)
    }

    /// `Shape.Circle(r)`: a variant built from its payload.
    fn names_a_variant(&self, object: &Expr, method: &str) -> bool {
        let Some(name) = object.name() else { return false };
        let Some(id) = self.typed.types.get_type_id(name) else { return false };
        matches!(self.typed.types.get(id), Some(TypeDef::Enum { variants, .. }) if variants.iter().any(|(v, _)| v == method))
    }

    /// Whether `value`, or anything in it, takes ownership of `place`.
    fn takes(&self, value: &Expr, place: &[String]) -> bool {
        if self.moves(value, place) {
            return true;
        }
        let mut hit = false;
        visit::walk_expr(value, &mut |e| {
            if !hit && self.owned_children(e).iter().any(|c| self.moves(c, place)) {
                hit = true;
            }
        });
        hit
    }

    /// `e` names `place` (or a part of it, or something holding it) and
    /// moves it. A Copy part is copied: `Cursor(at: c.at, …)` takes nothing
    /// from `c`, and the old `c` still has everything to release.
    fn moves(&self, e: &Expr, place: &[String]) -> bool {
        overlaps(e, place) && self.moves_value(e)
    }

    /// The direct parts of `e` it takes ownership of: what a call hands to
    /// `take` parameters, by the modes the checker recorded for it.
    fn owned_children<'e>(&self, e: &'e Expr) -> Vec<&'e Expr> {
        let taken = |args: &'e [rask_ast::expr::CallArg], params: &[ParamMode]| {
            args.iter().zip(params).filter(|(_, m)| **m == ParamMode::Take).map(|(a, _)| &a.expr).collect::<Vec<_>>()
        };
        match &e.kind {
            ExprKind::StructLit { fields, spread, .. } => {
                fields.iter().map(|f| &f.value).chain(spread.as_deref()).collect()
            }
            ExprKind::Tuple(elems) | ExprKind::Array(elems) => elems.iter().collect(),
            ExprKind::Unary { op: UnaryOp::Heap, operand } => vec![operand.as_ref()],
            ExprKind::Call { args, .. } => match self.typed.call_modes.get(&e.id) {
                Some(modes) => taken(args, &modes.params),
                None => Vec::new(),
            },
            ExprKind::MethodCall { object, method, args, .. } => {
                if self.names_a_variant(object, method) {
                    return args.iter().map(|a| &a.expr).collect();
                }
                let Some(modes) = self.typed.call_modes.get(&e.id) else { return Vec::new() };
                let mut out = taken(args, &modes.params);
                if modes.takes_self {
                    out.push(object.as_ref());
                }
                out
            }
            _ => Vec::new(),
        }
    }
}

/// The place an expression names, as root and field names: `self.list` is
/// `["self", "list"]`. Every element of a collection is one `[]`, so `v[i]`
/// and `v[j]` count as the same place. `None` for anything else.
fn place_path(expr: &Expr) -> Option<Vec<String>> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(vec![name.clone()]),
        ExprKind::Field { object, field, .. } => {
            let mut p = place_path(object)?;
            p.push(field.clone());
            Some(p)
        }
        ExprKind::Index { object, .. } => {
            let mut p = place_path(object)?;
            p.push("[]".to_string());
            Some(p)
        }
        _ => None,
    }
}

/// The indices a place goes through, outermost last: `v[0].items[i]` is
/// `["0", "i"]`. A literal or a plain name, which is all a refill can be shown
/// to land on the same element; any other index reads `None`, and so does a
/// place with none to compare.
fn index_keys(expr: &Expr) -> Option<Vec<String>> {
    match &expr.kind {
        ExprKind::Ident(_) => Some(Vec::new()),
        ExprKind::Field { object, .. } => index_keys(object),
        ExprKind::Index { object, index } => {
            let mut keys = index_keys(object)?;
            keys.push(match &index.kind {
                ExprKind::Int(n, _) => n.to_string(),
                ExprKind::Ident(name) => name.clone(),
                _ => return None,
            });
            Some(keys)
        }
        _ => None,
    }
}

/// `e` names `place`, something inside it, or something holding it.
fn overlaps(e: &Expr, place: &[String]) -> bool {
    let Some(path) = place_path(e) else { return false };
    let n = path.len().min(place.len());
    path[..n] == place[..n]
}

/// The `let x = p.f` reads in one statement list that a later `p.f = …` in
/// the same list refills, as (the read, the refill), and `let x = o!` reads
/// a later `o = …` refills. Such a read is a move:
/// the slot is empty from the read to the refill, and `x` owns what it held.
///
/// Only when nothing between them, the refill included, can leave the list
/// early: `return`, `break`, `continue` or `try`. On that path the refill never
/// runs, so the read has to stay a view of a slot that's still full, and the
/// checker holds it to that (mem.borrowing/S5). A Copy field is copied, never
/// emptied.
fn refill_pairs(f: &Finder<'_, '_>, stmts: &[Stmt]) -> Vec<(NodeId, NodeId)> {
    let moves = |e: &Expr| f.moves_value(e);
    let mut pairs = Vec::new();
    // Each field a `let` moved out of, with the read that moved it.
    // With the index of every element step it went through: a refill only
    // pairs with a read that went through the same ones.
    let mut emptied: Vec<(Vec<String>, NodeId, Vec<String>)> = Vec::new();
    for stmt in stmts {
        if may_leave_early(stmt) {
            emptied.clear();
            continue;
        }
        // `a = s.f` moves the field out as well as writing `a`. A whole
        // binding needs no pairing: one given away from a slot the frame
        // doesn't own is taken (`TypedProgram::moving_reads`), and the
        // release pass tracks the frame's own.
        // A field the value moves into a literal (`a = Pair(s.f, 0)`) is moved
        // out the same way. One the target overlaps is full again after the
        // write: `s = Wrap(inner: s.inner)`.
        let reads: Vec<&Expr> = match &stmt.kind {
            StmtKind::Assign { target, value, .. } => moved_field_reads(f, value)
                .into_iter()
                .filter(|r| !place_path(target).is_some_and(|t| overlaps(r, &t)))
                .collect(),
            StmtKind::Let { init, .. } | StmtKind::Mut { init, .. } => moved_field_reads(f, init),
            _ => Vec::new(),
        };
        let written = places_written(f.writes, stmt);
        // Does the statement write the place `p`, the value around it, or
        // an index on the way (`v[i].a` with `i` written)?
        let writes = |p: &[String], keys: &[String]| {
            written.iter().any(|w| {
                let n = w.len().min(p.len());
                w[..n] == p[..n]
            }) || written.iter().any(|w| w.len() == 1 && keys.contains(&w[0]))
        };
        match &stmt.kind {
            StmtKind::Assign { target, .. }
                if place_path(target).is_some_and(|p| emptied.iter().any(|(e, _, _)| *e == p)) =>
            {
                let place = place_path(target).unwrap_or_default();
                let keys = index_keys(target);
                if let Some(at) = emptied.iter().position(|(p, _, k)| *p == place && Some(k) == keys.as_ref()) {
                    pairs.push((emptied[at].1, stmt.id));
                    emptied.remove(at);
                } else {
                    // A write to the same place through other indices: which
                    // slot is refilled can't be told, so nothing pairs.
                    emptied.retain(|(p, _, _)| *p != place);
                }
            }
            // `let a = o!` before `o = …`: the payload moves out of the
            // whole optional, which the refill writes (#2566).
            StmtKind::Let { init, .. } | StmtKind::Mut { init, .. }
                if unwrapped(init).is_some() && moves(init) =>
            {
                if let Some((inner, place)) = unwrapped(init) {
                    emptied.retain(|(p, _, _)| *p != place);
                    if let Some(keys) = index_keys(inner) {
                        emptied.push((place, init.id, keys));
                    }
                }
            }
            _ => {
                // A closure called here may read the field while it's empty,
                // and which fields it reads isn't known here.
                if calls_a_closure(f.typed, stmt) {
                    emptied.clear();
                    continue;
                }
                // Anything else that writes the field, or the value around it,
                // breaks the pair: what the refill would put back went first.
                emptied.retain(|(p, _, keys)| !writes(p, keys));
            }
        }
        // A read of a field already emptied reads the empty slot; the latest
        // read is the one the refill pairs with. A field read twice in one
        // statement (`(p.a, p.a)`), or one the statement also writes
        // (`(p.a, { p.a = v; 1 })`, `(v[i].a, bump(mutate i))`), pairs with
        // nothing: which value the refill would release can't be told.
        for (i, read) in reads.iter().enumerate() {
            let place = place_path(read).unwrap_or_default();
            emptied.retain(|(p, _, _)| *p != place);
            let twice = reads.iter().enumerate().any(|(j, r)| j != i && place_path(r).as_ref() == Some(&place));
            match index_keys(read) {
                Some(keys) if !twice && !writes(&place, &keys) && !calls_a_closure(f.typed, stmt) => emptied.push((place, read.id, keys)),
                _ => {}
            }
        }
    }
    pairs
}

/// The field reads that `e` moves out of their place on every path: `e`
/// itself, or a field put into a struct, tuple or array literal, a variant's
/// payload or `Heap(…)`, however deeply nested. `let q = Pool(racks:
/// p.racks, …)` empties `p.racks` as surely as `let r = p.racks` does (#3176).
/// Nothing under a branch or a call: a branch moves on one path only, and a
/// field handed to a `take` parameter is released at the refill.
fn moved_field_reads<'e>(f: &Finder<'_, '_>, e: &'e Expr) -> Vec<&'e Expr> {
    match &e.kind {
        ExprKind::Field { .. } if place_path(e).is_some() && f.moves_value(e) => vec![e],
        ExprKind::StructLit { fields, .. } => fields.iter().flat_map(|x| moved_field_reads(f, &x.value)).collect(),
        ExprKind::Tuple(elems) | ExprKind::Array(elems) => elems.iter().flat_map(|x| moved_field_reads(f, x)).collect(),
        ExprKind::Unary { op: UnaryOp::Heap, operand } => moved_field_reads(f, operand),
        ExprKind::MethodCall { object, method, args, .. } if f.names_a_variant(object, method) => {
            args.iter().flat_map(|a| moved_field_reads(f, &a.expr)).collect()
        }
        _ => Vec::new(),
    }
}

/// The place `o!` unwraps, and its path, when it names one.
fn unwrapped(e: &Expr) -> Option<(&Expr, Vec<String>)> {
    match &e.kind {
        ExprKind::Unwrap { expr: inner, .. } => Some((inner, place_path(inner)?)),
        _ => None,
    }
}

/// Whether `stmt` calls through a local or a parameter, a closure value, or
/// hands one to a call that can.
fn calls_a_closure(typed: &TypedProgram, stmt: &Stmt) -> bool {
    let mut hit = false;
    visit::walk_stmt(stmt, &mut |e| {
        // A closure value handed to a call can be called by it.
        let args = match &e.kind {
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => &args[..],
            _ => &[],
        };
        if args
            .iter()
            .any(|a| matches!(typed.node_types.get(&a.expr.id), Some(rask_types::Type::Fn { .. })))
        {
            hit = true;
        }
        if let ExprKind::Call { func, .. } = &e.kind {
            if let ExprKind::Ident(_) = &func.kind {
                let local = typed
                    .resolutions
                    .get(&func.id)
                    .and_then(|s| typed.symbols.get(*s))
                    .is_some_and(|sym| {
                        matches!(
                            sym.kind,
                            rask_resolve::SymbolKind::Variable { .. }
                                | rask_resolve::SymbolKind::Constant { .. }
                                | rask_resolve::SymbolKind::Parameter { .. }
                        )
                    });
                hit |= local;
            }
        }
    });
    hit
}

/// The places `stmt` may write over: assignment targets anywhere in it, and
/// each path a call in it may replace under a place it writes through
/// (`Writes::call_writes`).
fn places_written(writes: &Writes<'_>, stmt: &Stmt) -> Vec<Vec<String>> {
    struct Written<'c, 't> {
        writes: &'c Writes<'t>,
        out: Vec<Vec<String>>,
    }
    impl<'e> Visit<'e> for Written<'_, '_> {
        fn expr(&mut self, e: &'e Expr) -> bool {
            if let ExprKind::Take { place } = &e.kind {
                self.out.extend(self.written(place, Vec::new()));
            }
            for (place, under) in self.writes.call_writes(e) {
                self.out.extend(self.written(place, under));
            }
            true
        }
        fn stmt(&mut self, s: &'e Stmt) -> bool {
            if let StmtKind::Assign { target, .. } = &s.kind {
                self.out.extend(self.written(target, Vec::new()));
            }
            true
        }
    }
    impl Written<'_, '_> {
        /// As a path `place_path` spells, so it compares with a `let`'s.
        fn written(&self, place: &Expr, under: Vec<String>) -> Option<Vec<String>> {
            let (root, mut p) = self.writes.place_of(place, false)?;
            p.insert(0, root);
            p.extend(under);
            Some(p)
        }
    }
    let mut w = Written { writes, out: Vec::new() };
    visit::visit_stmt(stmt, &mut w);
    w.out
}

/// Whether `stmt` can leave the statement list it's in before finishing: a
/// `return` or `try` anywhere in it outside a closure, or a `break` or
/// `continue` that isn't aimed at a loop inside it. A labeled one inside a
/// loop counts, since it may name a loop further out.
fn may_leave_early(stmt: &Stmt) -> bool {
    struct Exits {
        hit: bool,
        in_loop: bool,
    }
    impl Exits {
        fn body(&mut self, body: &[Stmt]) {
            let mut inner = Exits { hit: false, in_loop: true };
            visit::visit_body(body, &mut inner);
            self.hit |= inner.hit;
        }
    }
    impl<'e> Visit<'e> for Exits {
        fn expr(&mut self, e: &'e Expr) -> bool {
            match &e.kind {
                ExprKind::Closure { .. } => false,
                ExprKind::Try { .. } => {
                    self.hit = true;
                    false
                }
                ExprKind::Loop { body, .. } => {
                    self.body(body);
                    false
                }
                _ => !self.hit,
            }
        }
        fn stmt(&mut self, s: &'e Stmt) -> bool {
            match &s.kind {
                StmtKind::Return(_) => self.hit = true,
                StmtKind::Break { label, .. } | StmtKind::Continue(label)
                    if !self.in_loop || label.is_some() =>
                {
                    self.hit = true
                }
                StmtKind::Break { .. } | StmtKind::Continue(_) => {}
                StmtKind::While { cond, body, .. } => {
                    visit::visit_expr(cond, self);
                    self.body(body);
                    return false;
                }
                StmtKind::WhileLet { expr, body, .. } => {
                    visit::visit_expr(expr, self);
                    self.body(body);
                    return false;
                }
                StmtKind::Loop { body, .. } => {
                    self.body(body);
                    return false;
                }
                StmtKind::For { iter, body, .. } | StmtKind::ComptimeFor { iter, body, .. } => {
                    visit::visit_expr(iter, self);
                    self.body(body);
                    return false;
                }
                _ => {}
            }
            !self.hit
        }
    }
    let mut v = Exits { hit: false, in_loop: false };
    visit::visit_stmt(stmt, &mut v);
    v.hit
}
