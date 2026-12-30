// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Where raw pointers point (mem.unsafe/PT1–PT4).
//!
//! `unsafe` gives up one guarantee: that a dereference lands on live memory
//! of the right type. It doesn't give up knowing where a pointer came from.
//! A call that answers a pointer answers one into the arguments it borrows:
//! `xs.as_ptr()` points into `xs`. A function with a body here says which of
//! its parameters what it returns points into, read off that body (`fresh`
//! below borrows `v` and returns memory from `malloc`, so its pointer points
//! into nothing). A C function's pointer points into nothing here.
//!
//! So each local holding a pointer carries the variables whose storage it
//! points into, and from that:
//! - PT2: a pointer leaving for somewhere that outlives what it points into
//!   (a return, a caller's place, a task that may outlive the call);
//! - PT3: a pointer used after what it points into changed size, moved, was
//!   replaced or went out of scope. A pointer made by `&x` points at `x`'s
//!   slot instead ([`Pointee::At`]), which survives replacement and growth
//!   and dies only when `x` moves or its block ends;
//! - PT4: a write through a pointer into a place a `with` block or a
//!   `for mutate` loop holds;
//! - PT8: `init` of a value that owns something through a pointer made by
//!   `&x`, whose target always holds a live value.

use crate::FuncId;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rask_ast::ty::ParamMode;
use rask_ast::Span;

use super::{Frame, Replaces};
use crate::check::{keeps_arg, Finding, Modes, PointerLoss, PointerSink};
use crate::analysis::{cfg, uses};
use crate::{BlockId, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminatorKind, MirType};

/// For each function with a body, the parameters (by position, the
/// receiver first) that what it returns can point into, and how.
pub type PointerReturns = HashMap<FuncId, BTreeSet<(usize, Via)>>;

/// How a returned pointer relates to the argument it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Via {
    /// Into the argument's own storage or wherever it points: `xs.as_ptr()`.
    Storage,
    /// Only wherever the argument's pointers point: `ident(p)` handing `p`
    /// back points where `p` does, not into `p`.
    Passed,
}

/// For each function with a body, the parameters whose raw pointer it
/// stores a new one over (`self.base = realloc(…)`).
pub type PointerStores = HashMap<FuncId, BTreeSet<usize>>;

/// For each function with a body, `(into, from, via)`: the pointers that
/// parameter `from` reaches (as [`Via`] says) may end up in the caller's
/// memory that parameter `into` reaches, as `put(mutate out, p)` pushing
/// `p` into `out` does.
pub type PointerKeeps = HashMap<FuncId, BTreeSet<(usize, usize, Via)>>;

/// What the pointer check knows of the functions a body calls.
#[derive(Clone, Copy)]
pub(super) struct Known<'a> {
    pub replaces: &'a Replaces,
    pub stores: &'a PointerStores,
    pub bodies: &'a HashSet<FuncId>,
    pub returns: &'a PointerReturns,
    pub keeps: &'a PointerKeeps,
    pub modes: &'a Modes,
    pub fields: &'a crate::FieldTypes,
}

/// Can a value of this type hold a raw pointer, or a handle a pointer can
/// reach through, somewhere inside it. Aggregates hold one when a part
/// does: a `@copies` struct of two `i64`s or a payload-free enum is plain
/// bytes.
fn may_hold(ty: Option<&MirType>, fields: &crate::FieldTypes) -> bool {
    ty.is_none_or(|ty| holds(ty, fields, &mut BTreeSet::new()))
}

fn holds(ty: &MirType, fields: &crate::FieldTypes, seen: &mut BTreeSet<(bool, u32)>) -> bool {
    match ty {
        _ if ty.is_int_like() || ty.is_float() => false,
        MirType::Void | MirType::Bool | MirType::Char | MirType::Ptr | MirType::Buffer | MirType::SimdVector { .. } => false,
        MirType::Struct(id) => match fields.structs.get(id.id as usize) {
            Some(parts) => seen.insert((false, id.id)) && parts.iter().any(|t| holds(t, fields, seen)),
            None => true,
        },
        MirType::Enum(id) => match fields.variants.get(id.id as usize) {
            Some(variants) => seen.insert((true, id.id)) && variants.iter().flatten().any(|t| holds(t, fields, seen)),
            None => true,
        },
        MirType::Option(t) | MirType::Array { elem: t, .. } => holds(t, fields, seen),
        MirType::Result { ok, err } => holds(ok, fields, seen) || holds(err, fields, seen),
        MirType::Tuple(ts) | MirType::Union(ts) => ts.iter().any(|t| holds(t, fields, seen)),
        _ => true,
    }
}

/// Can a value of this type be the address `&x` made. Lowering's own
/// addresses (`Ptr`) can; a number read through one can't, so `*q` with
/// `q = &n` is just an `i64`.
fn may_be_slot(ty: Option<&MirType>) -> bool {
    ty.is_none_or(|ty| matches!(ty, MirType::Ptr))
}

/// Has a value of this type storage of its own a pointer can point into.
fn has_storage(ty: Option<&MirType>) -> bool {
    ty.is_none_or(|ty| {
        !(ty.is_int_like()
            || ty.is_float()
            || matches!(ty, MirType::Void | MirType::Bool | MirType::Char | MirType::RawPtr | MirType::FuncPtr(_)))
    })
}

/// A statement lowering made up, with no source to point a message at.
fn is_dummy(s: Span) -> bool {
    s.start == 0 && s.end == 0
}

/// What a pointer reaches in a variable `x`, which decides what loses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Pointee {
    /// Storage `x` owns or is: lost when `x` changes size, is replaced,
    /// moves or ends.
    Into(LocalId),
    /// `x`'s own slot, by `&x` or `&x.field`: it stays put through `x = v`
    /// and growth, so only a move or the end of `x`'s block loses it
    /// (mem.unsafe/PT1). The slot always holds a value, unlike a vector's
    /// spare capacity.
    At(LocalId),
    /// An element of collection `x`, by `&e` with `e` a loop item or a
    /// `with` binding: lost as storage `x` owns is, though it is an address
    /// like a slot.
    Elem(LocalId),
    /// `x`'s value read through its slot (`*p` with `p = &x`): the same
    /// handle `x` holds, so growing it grows `x`, and replacing or moving
    /// `x` leaves it stale.
    Is(LocalId),
    /// Wherever parameter `x`'s pointers point on entry: the caller's
    /// memory, which nothing here loses. It only tells the caller that what
    /// the function returns points where the argument did.
    Arg(LocalId),
}

impl Pointee {
    fn var(self) -> LocalId {
        match self {
            Pointee::Into(x) | Pointee::At(x) | Pointee::Elem(x) | Pointee::Is(x) | Pointee::Arg(x) => x,
        }
    }

    fn lost_by(self, x: LocalId, loss: &PointerLoss) -> bool {
        let slot = matches!(loss, PointerLoss::Moved | PointerLoss::OutOfScope);
        match self {
            Pointee::Into(y) | Pointee::Elem(y) => y == x,
            Pointee::At(y) => y == x && slot,
            Pointee::Is(y) => y == x && !matches!(loss, PointerLoss::Resized { .. }),
            Pointee::Arg(_) => false,
        }
    }
}

type Pointees = BTreeSet<Pointee>;

/// The variables of this frame a set of pointees reaches, whatever the
/// kind. A parameter's own pointees are the caller's memory.
fn vars(s: &Pointees) -> impl Iterator<Item = LocalId> + '_ {
    s.iter().filter(|p| !matches!(p, Pointee::Arg(_))).map(|p| p.var())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
    /// What each local's pointers point at.
    into: BTreeMap<LocalId, Pointees>,
    /// The locals whose pointers point at something that has gone.
    dead: BTreeMap<LocalId, (LocalId, PointerLoss, Span)>,
}

impl State {
    fn join(&mut self, other: &State) -> bool {
        let size = |s: &State| (s.into.values().map(BTreeSet::len).sum::<usize>(), s.dead.len());
        let before = size(self);
        for (k, v) in &other.into {
            self.into.entry(*k).or_default().extend(v.iter().copied());
        }
        for (k, v) in &other.dead {
            self.dead.entry(*k).or_insert_with(|| v.clone());
        }
        before != size(self)
    }
}

/// One mistake the walk over a body found.
enum Event {
    Used { ptr: LocalId, at: Span },
    Write { into: Pointees, at: (BlockId, usize), span: Span },
    InitOverLive { pointee: LocalId, at: Span },
    Stored { param: LocalId, to: Pointees, at: Span },
    Returned { to: Pointees, at: Span },
}

struct Walk<'f, 'a> {
    frame: &'f Frame<'a>,
    known: &'f Known<'f>,
    /// A loop item or a `with` binding, and the collection it was lent from:
    /// a pointer into it points into the collection.
    lenders: HashMap<LocalId, LocalId>,
    /// Where each scope ends, and the variables that end with it.
    scope_ends: HashMap<(BlockId, usize), Vec<LocalId>>,
    /// Which statements hand a variable on, as the move check sees them.
    moves: crate::check::Frame<'f>,
}

impl<'f, 'a> Walk<'f, 'a> {
    fn new(frame: &'f Frame<'a>, known: &'f Known<'f>) -> Self {
        let func = frame.func;
        let mut lenders = HashMap::new();
        let bindings = func.holds.iter().flat_map(|h| h.bindings.iter().map(|(l, _)| (*l, h.source)));
        let items = func.loop_items.iter().map(|i| (i.local, i.source));
        for (l, source) in bindings.chain(items) {
            let source = frame.place(source).root;
            if l != source {
                lenders.insert(l, source);
            }
        }
        let within = |mut s: u32, outer: u32| loop {
            if s == outer {
                return true;
            }
            match func.scopes.get(s as usize) {
                Some(sc) if sc.parent != s => s = sc.parent,
                _ => return false,
            }
        };
        let mut scope_ends: HashMap<(BlockId, usize), Vec<LocalId>> = HashMap::new();
        for (id, scope) in func.scopes.iter().enumerate() {
            let Some(end) = scope.end else { continue };
            let ending: Vec<LocalId> = func
                .local_scopes
                .iter()
                .filter(|(l, s)| within(**s, id as u32) && !lenders.contains_key(l))
                .map(|(l, _)| *l)
                .collect();
            if !ending.is_empty() {
                scope_ends.entry(end).or_default().extend(ending);
            }
        }
        Walk { frame, known, lenders, scope_ends, moves: crate::check::move_frame(func, known.modes) }
    }

    fn ty(&self, l: LocalId) -> Option<&MirType> {
        self.frame.ty_of(l)
    }

    fn named(&self, l: LocalId) -> bool {
        let f = self.frame.func;
        f.locals.iter().chain(&f.params).any(|x| x.id == l && x.name.is_some())
    }

    /// The variable whose storage `l` is: itself, the variable it is a part
    /// of or points at, or the collection it was lent from.
    fn root(&self, l: LocalId) -> Option<LocalId> {
        let r = self.frame.region(l).map(|r| r.root).unwrap_or_else(|| self.frame.place(l).root);
        let r = self.lenders.get(&r).copied().unwrap_or(r);
        self.named(r).then_some(r)
    }

    /// What `&x` points at: `x`'s slot, or, when `x` is an element (a loop
    /// item, a `with` binding), the collection's storage it sits in, which
    /// moves when the collection grows.
    fn addr_of(&self, x: LocalId) -> Option<Pointee> {
        let r = self.frame.region(x).map(|r| r.root).unwrap_or_else(|| self.frame.place(x).root);
        let lent = self.lenders.contains_key(&x) || self.lenders.contains_key(&r) || self.frame.containers.contains_key(&x);
        self.root(x).map(|r| if lent { Pointee::Elem(r) } else { Pointee::At(r) })
    }

    /// The parameters whose caller's memory `l`'s pointers reach.
    fn callers(&self, state: &State, l: LocalId) -> Vec<LocalId> {
        self.of(state, l)
            .into_iter()
            .filter_map(|p| match p {
                Pointee::Arg(q) => Some(q),
                _ => None,
            })
            .collect()
    }

    /// A pointer stored through `p` (`*pp = &y`, `pp.replace(&y)`): each
    /// variable whose slot `p` points at now points where `from` does, and
    /// a caller's memory reached through a parameter keeps it.
    fn store_through(&self, state: &mut State, p: LocalId, from: &Pointees, at: Span, report: &mut impl FnMut(Event)) {
        let slots = self.slots(state, p);
        for q in self.callers(state, p) {
            report(Event::Stored { param: q, to: from.clone(), at });
        }
        let one = slots.len() == 1;
        for x in slots {
            if !may_hold(self.ty(x), self.known.fields) {
                continue;
            }
            if one {
                state.dead.remove(&x);
                state.into.remove(&x);
            }
            if !from.is_empty() {
                state.into.entry(x).or_default().extend(from.iter().copied());
            }
        }
    }

    /// What `l`'s pointers point at, including those of the variable it
    /// was read out of. A type that can't hold a raw pointer keeps only a
    /// slot `&x` made: lowering's own addresses (`Ptr`) point into nothing
    /// the program can lose.
    fn of(&self, state: &State, l: LocalId) -> Pointees {
        let mut s = state.into.get(&l).cloned().unwrap_or_default();
        if !may_hold(self.ty(l), self.known.fields) {
            let slot = may_be_slot(self.ty(l));
            s.retain(|p| slot && matches!(p, Pointee::At(_) | Pointee::Elem(_)));
            return s;
        }
        if let Some(r) = self.root(l).filter(|r| *r != l) {
            s.extend(state.into.get(&r).into_iter().flatten().copied());
            // A resource owns what its raw pointer points at (mem.unsafe/UT4),
            // so a pointer read out of one points into it.
            if matches!(self.ty(l), Some(MirType::RawPtr)) && self.owns_pointee(r) {
                s.insert(Pointee::Into(r));
            }
        }
        s
    }

    /// The variables whose raw pointer this statement writes a new one over,
    /// and the function that does it when it isn't this statement.
    fn stores_pointer(&self, stmt: &MirStmt) -> Vec<(LocalId, Option<String>)> {
        match &stmt.kind {
            MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } if matches!(self.ty(*v), Some(MirType::RawPtr)) => {
                vec![(self.frame.place(*addr).root, None)]
            }
            MirStmtKind::Call { func: callee, args, .. } => {
                let Some(params) = callee.func_id().and_then(|id| self.known.stores.get(&id)) else { return Vec::new() };
                params
                    .iter()
                    .filter_map(|i| uses::operand_local(args.get(*i)?))
                    .map(|a| (self.frame.place(a).root, Some(self.known.modes.written(callee))))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Is `l` a `mutate` parameter lowering passes as a pointer to the
    /// caller's variable (a scalar or a handle).
    fn mutate_slot(&self, l: LocalId) -> bool {
        let f = self.frame.func;
        matches!(self.ty(l), Some(MirType::Ptr))
            && f.params.iter().position(|q| q.id == l).and_then(|i| f.param_modes.get(i)) == Some(&ParamMode::Mutate)
    }

    fn owns_pointee(&self, l: LocalId) -> bool {
        let f = self.frame.func;
        f.linear_locals.contains_key(&l) || f.declared_params.iter().any(|p| p.local == l && p.linear)
    }

    fn op_of(&self, state: &State, op: &MirOperand) -> Pointees {
        uses::operand_local(op).map(|l| self.of(state, l)).unwrap_or_default()
    }

    /// What a pointer made from argument `a` can point into: the pointers
    /// it holds, and its own storage. A pointer made from `x`'s value read
    /// through `&x` (`(*p).as_ptr()`) points into `x`.
    fn through_arg(&self, state: &State, a: LocalId) -> Pointees {
        let mut s: Pointees = self
            .of(state, a)
            .into_iter()
            .map(|p| match p {
                Pointee::Is(x) => Pointee::Into(x),
                p => p,
            })
            .collect();
        if has_storage(self.ty(a)) {
            s.extend(self.root(a).map(Pointee::Into));
        }
        s
    }

    /// What a pointer handed back from argument `a` points into: only the
    /// pointers `a` holds.
    fn passed_arg(&self, state: &State, a: LocalId) -> Pointees {
        self.of(state, a)
            .into_iter()
            .map(|p| match p {
                Pointee::Is(x) => Pointee::Into(x),
                p => p,
            })
            .collect()
    }

    /// The variables whose value `l` is, read through their slot.
    fn read_through(&self, state: &State, l: LocalId) -> Vec<LocalId> {
        self.of(state, l)
            .into_iter()
            .filter_map(|p| match p {
                Pointee::Is(x) => Some(x),
                _ => None,
            })
            .collect()
    }

    /// The variables whose slot `l` points at.
    fn slots(&self, state: &State, l: LocalId) -> Vec<LocalId> {
        self.of(state, l)
            .into_iter()
            .filter_map(|p| match p {
                Pointee::At(x) => Some(x),
                _ => None,
            })
            .collect()
    }

    /// What the pointer a call answers can point into.
    fn answered(&self, state: &State, callee: &crate::FunctionRef, args: &[MirOperand]) -> Pointees {
        let locals = args.iter().enumerate().filter_map(|(j, a)| Some((j, uses::operand_local(a)?)));
        if callee.func_id().is_some_and(|id| self.known.bodies.contains(&id)) {
            let Some(from) = callee.func_id().and_then(|id| self.known.returns.get(&id)) else { return Pointees::new() };
            let mut s = Pointees::new();
            for (j, a) in locals {
                if from.contains(&(j, Via::Storage)) {
                    s.extend(self.through_arg(state, a));
                } else if from.contains(&(j, Via::Passed)) {
                    s.extend(self.passed_arg(state, a));
                }
            }
            return s;
        }
        if callee.is_extern() || !callee.points_into_args {
            return Pointees::new();
        }
        locals
            .filter(|(j, _)| !keeps_arg(self.known.modes, callee, *j))
            .flat_map(|(_, a)| self.through_arg(state, a))
            .collect()
    }

    fn kill(&self, state: &mut State, pointee: LocalId, loss: PointerLoss, at: Span) {
        let victims: Vec<LocalId> = state
            .into
            .iter()
            .filter(|(_, s)| s.iter().any(|p| p.lost_by(pointee, &loss)))
            .map(|(l, _)| *l)
            .collect();
        for l in victims {
            state.dead.insert(l, (pointee, loss.clone(), at));
        }
    }

    /// A write through `p` replaces the value of each variable whose slot
    /// it points at: what pointed into the old value is gone.
    fn replace_through(&self, state: &mut State, p: LocalId, at: Span) {
        for x in self.slots(state, p) {
            self.kill(state, x, PointerLoss::Replaced, at);
        }
    }

    /// What dies just before statement `i` of `block`: the variables of a
    /// scope that ends there.
    fn scope_end(&self, state: &mut State, block: BlockId, i: usize) {
        let Some(ending) = self.scope_ends.get(&(block, i)) else { return };
        let stmts = &self.frame.func.blocks[block.0 as usize].statements;
        let at = stmts[..i].iter().rev().map(|s| s.span).find(|s| !is_dummy(*s)).unwrap_or(Span::new(0, 0));
        for l in ending {
            self.kill(state, *l, PointerLoss::OutOfScope, at);
        }
    }

    fn step(&self, state: &mut State, stmt: &MirStmt, pos: (BlockId, usize), report: &mut impl FnMut(Event)) {
        let frame = self.frame;
        let func = frame.func;
        // A use of a pointer whose target is gone. Copying a part that
        // can't hold one out of it (`h.n` beside a dead `h.p`) isn't one.
        let reads_part = match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(b), .. } }
                if !may_hold(self.ty(*dst), self.known.fields) =>
            {
                Some(*b)
            }
            _ => None,
        };
        let probe = matches!(&stmt.kind, MirStmtKind::Call { func, .. } if func.probes());
        if !probe && !is_dummy(stmt.span) {
            for u in uses::stmt_uses(stmt) {
                if Some(u) != reads_part && state.dead.contains_key(&u) {
                    report(Event::Used { ptr: u, at: stmt.span });
                }
            }
        }

        // What changes or ends a variable a pointer points into. Growing
        // `x`'s value read through `&x` grows `x`.
        for (r, word, via) in frame.resizes(stmt, self.known.replaces) {
            let via = via.map(|v| v.name(self.known.modes));
            let through = self.read_through(state, r.root);
            if !through.is_empty() {
                report(Event::Write { into: through.iter().map(|x| Pointee::Is(*x)).collect(), at: pos, span: stmt.span });
            }
            for x in std::iter::once(r.root).chain(through) {
                self.kill(state, x, PointerLoss::Resized { operation: word, via: via.clone() }, stmt.span);
            }
        }
        // A resource handed a new block (`a.grow()` reallocating `a.base`)
        // freed or moved the old one.
        for (r, via) in self.stores_pointer(stmt) {
            if self.owns_pointee(r) {
                self.kill(state, r, PointerLoss::Resized { operation: "reallocate", via }, stmt.span);
            }
        }
        for v in self.moves.moves(&stmt.kind) {
            if has_storage(self.ty(v)) && self.named(v) {
                self.kill(state, v, PointerLoss::Moved, stmt.span);
            }
        }
        match &stmt.kind {
            MirStmtKind::Call { func: callee, args, .. } => {
                if let (Some(MirOperand::Local(recv)), true) = (args.first(), callee.effects().empties) {
                    if let Some(r) = self.root(*recv) {
                        self.kill(state, r, PointerLoss::Resized { operation: "empty", via: None }, stmt.span);
                    }
                }
            }
            MirStmtKind::Assign { dst, .. } => {
                if self.named(*dst) && has_storage(self.ty(*dst)) {
                    self.kill(state, *dst, PointerLoss::Replaced, stmt.span);
                }
            }
            // `b.items = v` frees the old `items`: what pointed into it is
            // gone. A pointer at `b`'s slot (`&b.items`) still holds.
            MirStmtKind::Store { addr, value: MirOperand::Local(v), .. }
                if !matches!(self.ty(frame.place(*addr).root), Some(MirType::RawPtr))
                    && self.ty(*v).is_some_and(|t| crate::frees::owns(t, self.known.fields)) =>
            {
                if let Some(r) = self.root(*addr) {
                    self.kill(state, r, PointerLoss::Replaced, stmt.span);
                }
            }
            // `*hb = v` replaces the payload a box owns: what was read out
            // of it through a pointer to `hb` (`(*(*p)).v`) was freed, as
            // `hb = v` frees what was read out of a plain struct.
            MirStmtKind::Store { addr, field: None, .. }
                if self.named(*addr) && matches!(self.ty(*addr), Some(MirType::Heap(_))) =>
            {
                self.kill(state, *addr, PointerLoss::Replaced, stmt.span);
            }
            _ => {}
        }

        // Where the statement's result points.
        let set = |state: &mut State, dst: LocalId, mut from: Pointees| {
            state.dead.remove(&dst);
            if !may_hold(self.ty(dst), self.known.fields) {
                let slot = may_be_slot(self.ty(dst));
                from.retain(|p| slot && matches!(p, Pointee::At(_) | Pointee::Elem(_)));
            }
            if from.is_empty() {
                state.into.remove(&dst);
            } else {
                state.into.insert(dst, from);
            }
        };
        match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue } => {
                let from = match rvalue {
                    MirRValue::Ref(x) => self.addr_of(*x).into_iter().collect(),
                    // `&n` on a `mutate` parameter passed by address is
                    // the parameter's pointer: it points at the caller's slot.
                    MirRValue::Use(MirOperand::Local(p)) if self.mutate_slot(*p) => [Pointee::At(*p)].into(),
                    MirRValue::Use(op) => self.op_of(state, op),
                    MirRValue::Field { base, .. } => self.op_of(state, base),
                    // What's read through `&x` is `x`'s value, holding what
                    // `x` holds.
                    MirRValue::Deref(op) => uses::operand_local(op)
                        .map(|p| {
                            let mut s = self.of(state, p);
                            for x in self.slots(state, p) {
                                s.insert(Pointee::Is(x));
                                s.extend(state.into.get(&x).into_iter().flatten().copied());
                            }
                            s
                        })
                        .unwrap_or_default(),
                    // `&o.field` lowers to the address `o` holds plus the
                    // field's offset: it points at `o`'s slot.
                    MirRValue::BinaryOp {
                        op: crate::BinOp::Add,
                        left: MirOperand::Local(base),
                        right: MirOperand::Constant(_),
                    } if matches!(self.ty(*base), Some(MirType::Struct(_) | MirType::Tuple(_))) => {
                        self.addr_of(*base).into_iter().collect()
                    }
                    // A pointer plus an offset (`&p.field`, `&v[i]`) points
                    // where the pointer does, a slot included.
                    MirRValue::BinaryOp { op: crate::BinOp::Add | crate::BinOp::Sub, left, right } => {
                        let mut s = self.op_of(state, left);
                        s.extend(self.op_of(state, right));
                        s
                    }
                    _ => Pointees::new(),
                };
                set(state, *dst, from);
            }
            MirStmtKind::BindPlace { dst, addr } => {
                let from = self.of(state, *addr);
                set(state, *dst, from);
            }
            MirStmtKind::Store { addr, value, .. } => {
                let root = frame.place(*addr).root;
                if matches!(self.ty(root), Some(MirType::RawPtr)) {
                    report(Event::Write { into: self.of(state, root), at: pos, span: stmt.span });
                    self.replace_through(state, root, stmt.span);
                    let from = self.op_of(state, value);
                    self.store_through(state, root, &from, stmt.span, report);
                } else {
                    let from = self.op_of(state, value);
                    if func.params.iter().any(|p| p.id == root) {
                        report(Event::Stored { param: root, to: from.clone(), at: stmt.span });
                    }
                    if !from.is_empty() {
                        state.into.entry(root).or_default().extend(from);
                    }
                }
            }
            MirStmtKind::ClosureCreate { dst, captures, .. } => {
                let from = captures.iter().flat_map(|c| self.of(state, c.local_id)).collect();
                set(state, *dst, from);
            }
            MirStmtKind::Call { dst, func: callee, args } => {
                if callee.writes_pointee() {
                    if let Some(p) = args.first().and_then(uses::operand_local) {
                        report(Event::Write { into: self.of(state, p), at: pos, span: stmt.span });
                        if callee.fills_pointee() {
                            // A variable that owns nothing (a byte buffer cast
                            // to `*string`) has nothing to leak.
                            let owning = |x: &LocalId| self.ty(*x).is_none_or(|t| crate::frees::owns(t, self.known.fields));
                            if let Some(x) = self.slots(state, p).into_iter().find(owning) {
                                report(Event::InitOverLive { pointee: x, at: stmt.span });
                            }
                        }
                        self.replace_through(state, p, stmt.span);
                        let from = args.get(1).map(|v| self.op_of(state, v)).unwrap_or_default();
                        self.store_through(state, p, &from, stmt.span, report);
                    }
                }
                if let Some(d) = dst {
                    let from = if callee.copies_receiver() {
                        args.first().map(|a| self.op_of(state, a)).unwrap_or_default()
                    } else {
                        self.answered(state, callee, args)
                    };
                    set(state, *d, from);
                }
                // `ptrs.push(p)`: the receiver keeps what it was handed.
                let kept: Pointees = args
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j > 0 && keeps_arg(self.known.modes, callee, *j))
                    .flat_map(|(_, a)| self.op_of(state, a))
                    .collect();
                if let (Some(MirOperand::Local(recv)), false) = (args.first(), kept.is_empty()) {
                    if !keeps_arg(self.known.modes, callee, 0) {
                        let to = self.root(*recv).unwrap_or(*recv);
                        // `out.push(&y)` on a `mutate` parameter hands the
                        // caller the pointer.
                        if func.params.iter().any(|p| p.id == to) {
                            report(Event::Stored { param: to, to: kept.clone(), at: stmt.span });
                        }
                        state.into.entry(to).or_default().extend(kept);
                    }
                }
                // `put(mutate out, &y)` with `put` pushing its pointer into
                // `out`: the caller's `out` keeps `&y`, as for `out.push(&y)`.
                let flows = callee.func_id().and_then(|id| self.known.keeps.get(&id));
                for &(d, s, via) in flows.into_iter().flatten() {
                    let (Some(MirOperand::Local(into)), Some(MirOperand::Local(from))) = (args.get(d), args.get(s)) else { continue };
                    let kept = match via {
                        Via::Storage => self.through_arg(state, *from),
                        Via::Passed => self.passed_arg(state, *from),
                    };
                    if kept.is_empty() {
                        continue;
                    }
                    let to = self.root(*into).unwrap_or(*into);
                    if func.params.iter().any(|p| p.id == to) {
                        report(Event::Stored { param: to, to: kept.clone(), at: stmt.span });
                    }
                    state.into.entry(to).or_default().extend(kept);
                }
            }
            _ => {}
        }
    }

    /// Run the body to a fixed point, then once more reporting what it finds.
    /// Each parameter that can hold a pointer points where the caller's
    /// argument does.
    fn on_entry(&self) -> State {
        let into = self
            .frame
            .func
            .params
            .iter()
            .filter(|p| may_hold(Some(&p.ty), self.known.fields))
            .map(|p| (p.id, Pointees::from([Pointee::Arg(p.id)])))
            .collect();
        State { into, ..State::default() }
    }

    fn run(&self, report: &mut impl FnMut(Event)) {
        let func = self.frame.func;
        let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
        entry[index[&func.entry_block]] = Some(self.on_entry());
        let mut work = vec![func.entry_block];
        let through = |bi: usize, state: &mut State, report: &mut dyn FnMut(Event)| {
            let block = &func.blocks[bi];
            let mut report = |e| report(e);
            for (i, stmt) in block.statements.iter().enumerate() {
                self.scope_end(state, block.id, i);
                self.step(state, stmt, (block.id, i), &mut report);
            }
            self.scope_end(state, block.id, block.statements.len());
        };
        while let Some(b) = work.pop() {
            let bi = index[&b];
            let mut state = entry[bi].clone().unwrap_or_default();
            through(bi, &mut state, &mut |_| {});
            for s in cfg::successors(&func.blocks[bi].terminator) {
                let Some(&si) = index.get(&s) else { continue };
                let changed = match &mut entry[si] {
                    Some(e) => e.join(&state),
                    slot @ None => {
                        *slot = Some(state.clone());
                        true
                    }
                };
                if changed && !work.contains(&s) {
                    work.push(s);
                }
            }
        }
        for (bi, block) in func.blocks.iter().enumerate() {
            let Some(mut state) = entry[bi].clone() else { continue };
            through(bi, &mut state, report);
            if let MirTerminatorKind::Return { value: Some(op) } = &block.terminator.kind {
                report(Event::Returned { to: self.op_of(&state, op), at: block.terminator.span });
            }
        }
    }
}

/// Which parameters' raw pointers each function stores a new one over,
/// followed through the calls it makes.
pub(super) fn stores_of(frames: &[Frame], known: &Known) -> PointerStores {
    let mut stores = PointerStores::new();
    loop {
        let mut changed = false;
        for frame in frames {
            let known = Known { stores: &stores, ..*known };
            let walk = Walk::new(frame, &known);
            let params: BTreeSet<usize> = frame
                .func
                .blocks
                .iter()
                .flat_map(|b| &b.statements)
                .flat_map(|s| walk.stores_pointer(s))
                .filter_map(|(r, _)| frame.func.params.iter().position(|p| p.id == r))
                .collect();
            if !params.is_empty() && stores.get(&frame.func.id) != Some(&params) {
                stores.insert(frame.func.id, params);
                changed = true;
            }
        }
        if !changed {
            return stores;
        }
    }
}

/// Which parameters each function's returned pointers can point into, and
/// which parameters' pointers it stores into a caller's memory reached
/// through another parameter, worked out over the calls between bodies
/// from "none", so recursion settles on what some path actually does.
pub(super) fn flows_of(frames: &[Frame], known: &Known) -> (PointerReturns, PointerKeeps) {
    let mut returns = PointerReturns::new();
    let mut keeps = PointerKeeps::new();
    let frames: Vec<&Frame> = frames
        .iter()
        .filter(|f| may_hold(Some(&f.func.ret_ty), known.fields) || f.func.params.len() >= 2)
        .collect();
    loop {
        let mut changed = false;
        for frame in &frames {
            let known = Known { returns: &returns, keeps: &keeps, ..*known };
            let walk = Walk::new(frame, &known);
            let params = &frame.func.params;
            let index = |l: LocalId| params.iter().position(|p| p.id == l);
            let mut from = Pointees::new();
            let mut kept: BTreeSet<(usize, usize, Via)> = BTreeSet::new();
            walk.run(&mut |e| match e {
                Event::Returned { to, .. } => from.extend(to),
                Event::Stored { param, to, .. } => {
                    let Some(d) = index(param) else { return };
                    for p in to {
                        let (q, via) = match p {
                            Pointee::Arg(q) => (q, Via::Passed),
                            p => (p.var(), Via::Storage),
                        };
                        if let Some(s) = index(q).filter(|s| *s != d) {
                            kept.insert((d, s, via));
                        }
                    }
                }
                _ => {}
            });
            let answered: BTreeSet<(usize, Via)> = params
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    let storage = from.iter().any(|q| !matches!(q, Pointee::Arg(_)) && q.var() == p.id);
                    let passed = from.contains(&Pointee::Arg(p.id));
                    match (storage, passed) {
                        (true, _) => Some((i, Via::Storage)),
                        (false, true) => Some((i, Via::Passed)),
                        _ => None,
                    }
                })
                .collect();
            if !answered.is_empty() && returns.get(&frame.func.id) != Some(&answered) {
                returns.insert(frame.func.id, answered);
                changed = true;
            }
            if !kept.is_empty() && keeps.get(&frame.func.id) != Some(&kept) {
                keeps.insert(frame.func.id, kept);
                changed = true;
            }
        }
        if !changed {
            return (returns, keeps);
        }
    }
}

pub(super) fn check(frame: &Frame, known: &Known, capture_uses: &HashMap<FuncId, HashMap<u32, Span>>) -> Vec<Finding> {
    let func = frame.func;
    let walk = Walk::new(frame, known);
    let captured: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::LoadCapture { dst, .. } => Some(*dst),
            _ => None,
        })
        .collect();
    // Freed when this frame returns: its own variables and its `take`
    // parameters. A lent parameter is the caller's, a capture the
    // enclosing frame's.
    let dies = |l: LocalId| {
        if captured.contains(&l) {
            return false;
        }
        match func.params.iter().position(|p| p.id == l) {
            Some(i) => func.param_modes.get(i) == Some(&ParamMode::Take),
            None => walk.named(l),
        }
    };
    // A parameter's own slot is this frame's unless it's `mutate`, whose slot
    // is the caller's: a borrowed one may be a copy, and which it is is the
    // ABI's business, not the program's (PT2).
    let lost = |p: &Pointee| match *p {
        Pointee::At(l) => match func.params.iter().position(|q| q.id == l) {
            Some(i) => !captured.contains(&l) && func.param_modes.get(i) != Some(&ParamMode::Mutate),
            None => dies(l),
        },
        Pointee::Into(l) | Pointee::Elem(l) | Pointee::Is(l) => dies(l),
        Pointee::Arg(_) => false,
    };
    let name = |l: LocalId| frame.name_of(l).unwrap_or_else(|| "a value".to_string());
    // The binding a temporary was read out of names it in a message.
    let shown = |l: LocalId| frame.name_of(l).or_else(|| walk.root(l).and_then(|r| frame.name_of(r)));
    let held: Vec<(&crate::Hold, LocalId, HashSet<(BlockId, usize)>)> = func
        .holds
        .iter()
        .filter(|h| !h.bindings.is_empty())
        .map(|h| (h, frame.place(h.source).root, h.body.iter().copied().collect()))
        .collect();

    let mut found = Vec::new();
    let mut seen: HashSet<(Option<String>, LocalId)> = HashSet::new();
    let mut states: HashMap<LocalId, (LocalId, PointerLoss, Span)> = HashMap::new();
    // The deaths are read from the state at the use; collect them in the
    // reporting pass.
    let mut dead_at_use = Vec::new();
    walk.run(&mut |e| match e {
        Event::Used { ptr, at } => dead_at_use.push((ptr, at)),
        Event::Write { into, at, span } => {
            for (hold, root, body) in &held {
                if vars(&into).any(|x| x == *root) && body.contains(&at) {
                    found.push(Finding::PointerWriteUnderView {
                        pointee: hold.collection.clone(),
                        holder_span: hold.at,
                        in_loop: !matches!(hold.form, crate::HoldForm::With),
                        at: span,
                    });
                    break;
                }
            }
        }
        Event::InitOverLive { pointee, at } => found.push(Finding::InitOverLive { pointee: name(pointee), at }),
        Event::Stored { param, to, at } => {
            let i = func.params.iter().position(|p| p.id == param);
            let taken = i.is_some_and(|i| func.param_modes.get(i) == Some(&ParamMode::Take));
            if let (false, Some(p)) = (taken, to.iter().find(|p| lost(p))) {
                found.push(Finding::PointerEscapes { pointee: name(p.var()), into: PointerSink::Place(name(param)), at });
            }
        }
        Event::Returned { to, at } => {
            if let Some(p) = to.iter().find(|p| lost(p)) {
                found.push(Finding::PointerEscapes { pointee: name(p.var()), into: PointerSink::Return, at });
            }
        }
    });
    let _ = &mut states;
    // A use reports the death the reporting pass saw; run it again keeping
    // the state, since the event carries only the local.
    if !dead_at_use.is_empty() {
        let mut deaths: HashMap<(LocalId, Span), (LocalId, PointerLoss, Span)> = HashMap::new();
        let mut record = |state: &State, stmt: &MirStmt| {
            for u in uses::stmt_uses(stmt) {
                if let Some(d) = state.dead.get(&u) {
                    deaths.entry((u, stmt.span)).or_insert_with(|| d.clone());
                }
            }
        };
        walk.with_states(&mut record);
        for (ptr, at) in dead_at_use {
            let Some((pointee, loss, lost_at)) = deaths.get(&(ptr, at)).cloned() else { continue };
            let shown = shown(ptr);
            // A pointer with no name into a collection a `for mutate` or
            // `with` holds is the one lowering made to reach the element.
            // Changing the collection under the hold is E0814's to report;
            // this would add a second error about a pointer the program
            // never wrote, with an `unsafe` fix (#2275).
            if shown.is_none() && func.holds.iter().any(|h| frame.place(h.source).root == pointee) {
                continue;
            }
            if !seen.insert((shown.clone(), pointee)) {
                continue;
            }
            found.push(Finding::PointerDangles {
                name: shown.unwrap_or_else(|| "the pointer".to_string()),
                pointee: name(pointee),
                loss,
                lost_at,
                at,
            });
        }
    }

    // A task that may outlive the call can't carry a pointer into anything
    // here, a lent parameter's included.
    for task in &func.carrying_tasks {
        let Some((body, captures, state)) = walk.closure_at(task.closure) else { continue };
        for c in captures {
            let Some(p) = vars(&walk.of(&state, c.local_id)).next() else { continue };
            let at = capture_uses.get(&body).and_then(|u| u.get(&c.offset)).copied().unwrap_or(task.at);
            found.push(Finding::PointerEscapes {
                pointee: name(p),
                into: PointerSink::Task(shown(c.local_id).unwrap_or_else(|| "a capture".to_string())),
                at,
            });
            break;
        }
    }
    found
}

impl<'f, 'a> Walk<'f, 'a> {
    /// Calls `f` with the state before each statement, at the fixed point.
    fn with_states(&self, f: &mut impl FnMut(&State, &MirStmt)) {
        let func = self.frame.func;
        let states = self.entry_states();
        for (bi, block) in func.blocks.iter().enumerate() {
            let Some(mut state) = states[bi].clone() else { continue };
            for (i, stmt) in block.statements.iter().enumerate() {
                self.scope_end(&mut state, block.id, i);
                f(&state, stmt);
                self.step(&mut state, stmt, (block.id, i), &mut |_| {});
            }
        }
    }

    /// The closure created into `closure`: its body's name, its captures and
    /// the state where it was made.
    fn closure_at(&self, closure: LocalId) -> Option<(FuncId, Vec<crate::ClosureCapture>, State)> {
        let mut out = None;
        self.with_states(&mut |state, stmt| {
            if let MirStmtKind::ClosureCreate { dst, func, captures, .. } = &stmt.kind {
                if *dst == closure && out.is_none() {
                    out = Some((*func, captures.clone(), state.clone()));
                }
            }
        });
        out
    }

    fn entry_states(&self) -> Vec<Option<State>> {
        let func = self.frame.func;
        let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
        entry[index[&func.entry_block]] = Some(self.on_entry());
        let mut work = vec![func.entry_block];
        while let Some(b) = work.pop() {
            let bi = index[&b];
            let mut state = entry[bi].clone().unwrap_or_default();
            let block = &func.blocks[bi];
            for (i, stmt) in block.statements.iter().enumerate() {
                self.scope_end(&mut state, block.id, i);
                self.step(&mut state, stmt, (block.id, i), &mut |_| {});
            }
            self.scope_end(&mut state, block.id, block.statements.len());
            for s in cfg::successors(&block.terminator) {
                let Some(&si) = index.get(&s) else { continue };
                let changed = match &mut entry[si] {
                    Some(e) => e.join(&state),
                    slot @ None => {
                        *slot = Some(state.clone());
                        true
                    }
                };
                if changed && !work.contains(&s) {
                    work.push(s);
                }
            }
        }
        entry
    }
}
