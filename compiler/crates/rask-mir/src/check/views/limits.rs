// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Values limited to a variable's life (mem.closures/SL4, SL5; mem.racks).
//!
//! A closure that points at what it captured, a sequence over a borrowed
//! source and a link into a rack each stay valid only while some variable
//! lives. The limit rides the value through calls, aggregates, field reads
//! and copies; a `return` that carries it past a variable this frame frees
//! dangles.
//!
//! Where a limit comes from:
//! - a closure kept on the stack points at each variable it captured;
//! - a call that answers a closure, a sequence or a link is limited to each
//!   variable it borrowed, and to whatever limits its arguments had;
//! - a value handed to a receiver that keeps it (`v.push(n)`) limits the
//!   receiver.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rask_ast::ty::ParamMode;

use super::Frame;
use crate::check::error::{ClosureEscape, Limiter};
use crate::check::{keeps_arg, Finding, Modes};
use crate::{LocalId, MirOperand, MirRValue, MirStmtKind, MirTerminatorKind, MirType};

/// A variable a value may not outlive, whether the value is a link, the
/// first named variable that held it, and the bytes of the variable it
/// reads. `return if b { a } else { c }` carries `r`'s limit twice, once
/// through `a` and once through `c`; `xs.filter(|x| x > w.n)` reads only
/// `w.n`, so a write to `w.tag` changes nothing it sees.
type Limit = (LocalId, bool, Option<LocalId>, Bytes);
/// `(offset, length)` in the variable; a length of `u32::MAX` runs to its end.
type Bytes = (u32, u32);
const WHOLE: Bytes = (0, u32::MAX);
/// Limited to the variable without reading any of it: a clone of a lent
/// closure has an environment of its own, but it may point wherever the
/// parameter's does, so it can't outlive the call. Changing the parameter
/// changes nothing it sees.
const NONE_READ: Bytes = (0, 0);
type Limits = BTreeMap<LocalId, BTreeSet<Limit>>;
/// The racks moved into each value, on every path: a struct returned with
/// its rack inside takes the rack along, so its links into that rack don't
/// outlive it.
type Carries = BTreeMap<LocalId, BTreeSet<LocalId>>;

#[derive(Clone, Default)]
struct State {
    limits: Limits,
    carries: Carries,
}

impl State {
    /// Join `other` in: limits on any path, carried racks on every path.
    /// Whether anything changed.
    fn join(&mut self, other: &State) -> bool {
        let mut changed = false;
        for (k, v) in &other.limits {
            let into = self.limits.entry(*k).or_default();
            let before = into.len();
            into.extend(v.iter().copied());
            changed |= into.len() != before;
        }
        self.carries.retain(|k, v| {
            let Some(o) = other.carries.get(k) else {
                changed = true;
                return false;
            };
            let before = v.len();
            v.retain(|r| o.contains(r));
            changed |= v.len() != before;
            !v.is_empty()
        });
        changed
    }
}

/// Can a value of this type point into a frame: a closure, a sequence (a
/// closure too) or a link, bare or inside a tuple, optional or result.
pub(super) fn can_hold(ty: &MirType) -> Option<bool> {
    match ty {
        MirType::FuncPtr(_) => Some(false),
        MirType::Link(_) => Some(true),
        MirType::Option(t) | MirType::Heap(t) => can_hold(t),
        MirType::Array { elem, .. } => can_hold(elem),
        MirType::Result { ok, err } => can_hold(ok).or_else(|| can_hold(err)),
        MirType::Tuple(ts) | MirType::Union(ts) => ts.iter().find_map(can_hold),
        _ => None,
    }
}

/// Can a value of this type hold one that points into a frame, somewhere
/// inside it. A number or a string never does.
fn may_hold(ty: Option<&MirType>) -> bool {
    ty.is_none_or(|ty| {
        can_hold(ty).is_some()
            || matches!(
                ty,
                MirType::Struct(_)
                    | MirType::Enum(_)
                    | MirType::Container(_)
                    | MirType::Ptr
                    | MirType::InterfaceObject { .. }
                    | MirType::Tuple(_)
                    | MirType::Option(_)
                    | MirType::Result { .. }
                    | MirType::Array { .. }
                    | MirType::Union(_)
                    | MirType::Heap(_)
            )
    })
}

fn set(limits: &mut Limits, to: LocalId, from: BTreeSet<Limit>) {
    if from.is_empty() {
        limits.remove(&to);
    } else {
        limits.insert(to, from);
    }
}

pub(super) fn check(frame: &Frame, program: &super::Program, replaces: &super::Replaces, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    // A closure's footprint: what it writes, then what it reads.
    type Footprint = (Vec<super::Region>, Vec<super::Region>);
    let footprints: std::cell::RefCell<std::collections::HashMap<LocalId, Footprint>> = Default::default();
    let footprint = |h: LocalId| -> Footprint {
        footprints.borrow_mut().entry(h).or_insert_with(|| super::tasks::footprint(frame, program, h)).clone()
    };
    // The bytes of `var` the closure `c` uses, or all of it when its
    // footprint doesn't say.
    let used_of = |c: LocalId, var: LocalId| -> Vec<Bytes> {
        let (w, r) = footprint(c);
        let mine: Vec<Bytes> = w.iter().chain(&r).filter(|x| x.root == var).map(|x| match x.block.first() {
            // Bytes in a box's block are reached through its pointer.
            Some(slot) => (slot, 1),
            None => (x.off, x.len),
        }).collect();
        if mine.is_empty() { vec![WHOLE] } else { mine }
    };
    let reaches = |&(var, _, _, (off, len)): &Limit, part: super::Region| super::Region::new(var, off, len).overlaps(part);
    // A closure that writes `part` itself shares the variable with the one
    // being called (`let g = f.clone()`); it is another writer, not a reader.
    let writes = |h: LocalId, part: super::Region| {
        frame.closure_fn.contains_key(&h) && footprint(h).0.iter().any(|x| x.root == part.root && x.overlaps(part))
    };
    let ty_of = |l: LocalId| func.local(l).map(|x| &x.ty);
    // A closure, or a struct, enum, tuple or optional with one inside.
    let holds_fn = |l: LocalId| ty_of(l).is_some_and(|t| program.edges.holds_fn(t));
    // A parameter whose declared type can hold one, which its MIR type may
    // not say: `fs: Vec<func() -> i64>` is a `Vec` like any other (#3071).
    let declared_fn = |l: LocalId| func.declared_params.iter().any(|d| d.local == l && d.holds_closure);
    let named = |l: LocalId| func.local(l).is_some_and(|x| x.name.is_some());
    // The variable a local reads or points into, when it has a name.
    let root = |l: LocalId| {
        let r = frame.region(l).map(|r| r.root).unwrap_or_else(|| frame.place(l).root);
        named(r).then_some(r)
    };
    let captured: BTreeSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::LoadCapture { dst, .. } => Some(*dst),
            _ => None,
        })
        .collect();
    // Freed when this frame returns: its own variables and its `take`
    // parameters. A lent parameter is the caller's, and a capture the
    // enclosing frame's.
    let dies = |l: LocalId| {
        if captured.contains(&l) {
            return false;
        }
        match func.params.iter().position(|p| p.id == l) {
            Some(i) => func.param_modes.get(i) == Some(&ParamMode::Take),
            None => named(l),
        }
    };

    // Variables captured as Copy values. A closure on the stack points at
    // one, but a closure that leaves the frame (returned, or stored in a
    // `mutate` parameter) captures by value instead (`closures_handed_on`),
    // so it carries its own copy and outlives the variable.
    let copied: BTreeSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::ClosureCreate { captures, .. } => Some(captures),
            _ => None,
        })
        .flatten()
        .filter(|c| c.copy)
        .filter_map(|c| if named(c.local_id) { Some(c.local_id) } else { root(c.local_id) })
        .collect();
    // Where a call may store what it keeps: the receiver of a stdlib method
    // that doesn't take it (`v.push(g)`), or any argument a declared function
    // takes `mutate` (`put(take g, mutate out)`).
    let stores_into = |callee: &crate::FunctionRef, j: usize| {
        if callee.shape.is_some() {
            j == 0 && !keeps_arg(modes, callee, 0)
        } else {
            modes.of(callee).is_some_and(|m| m.get(j) == Some(&ParamMode::Mutate)) && modes.holds_frame_pointer(callee, j)
        }
    };
    // `(container, value)` for each kept argument a call may store in each
    // container it was lent.
    // (variable stored into, the place named at the call, value kept)
    let call_stores = |callee: &crate::FunctionRef, args: &[MirOperand]| -> Vec<(LocalId, LocalId, LocalId)> {
        let local = |a: &MirOperand| match a {
            MirOperand::Local(a) => Some(*a),
            _ => None,
        };
        args.iter()
            .enumerate()
            .filter(|(t, _)| stores_into(callee, *t))
            .filter_map(|(t, a)| local(a).map(|a| (t, a)))
            .flat_map(|(t, recv)| {
                let to = root(recv).unwrap_or(recv);
                args.iter()
                    .enumerate()
                    .filter(move |(j, _)| *j != t && keeps_arg(modes, callee, *j))
                    .filter_map(move |(_, a)| local(a).map(|a| (to, recv, a)))
            })
            .collect()
    };

    // A capture of the enclosing function's lent parameter is that
    // parameter: the caller's, here as much as there (#3057).
    let captured_param = |l: LocalId| func.borrowed_captures.iter().find(|c| c.local == l).and_then(|c| c.param.as_ref());
    let lent_param = |l: LocalId| {
        if captured.contains(&l) {
            return captured_param(l).is_some();
        }
        func.params.iter().position(|p| p.id == l).is_some_and(|i| func.param_modes.get(i) != Some(&ParamMode::Take))
    };
    let lent_capture = |l: LocalId| func.borrowed_captures.iter().any(|c| c.local == l && !c.carried);
    let limiter = |l: LocalId| match () {
        _ if !lent_param(l) => Limiter::Own,
        _ if holds_fn(l) || declared_fn(l) => Limiter::LentClosure,
        _ => Limiter::Lent,
    };
    // A sequence loop body's capture of the enclosing frame's `mutate`
    // parameter is listed with its lender instead.
    let lent_out = |l: LocalId| {
        if captured.contains(&l) {
            return func.borrowed_captures.iter().any(|c| c.local == l && c.callers)
                || func.seq_body.as_ref().is_some_and(|s| {
                    s.lenders.iter().any(|(c, lent)| *c == l && matches!(lent, crate::check::Lender::Param { is_mutate: true, .. }))
                });
        }
        func.params.iter().position(|p| p.id == l).is_some_and(|i| func.param_modes.get(i) == Some(&ParamMode::Mutate))
    };

    let of = |limits: &Limits, l: LocalId| -> BTreeSet<Limit> {
        if !may_hold(ty_of(l)) {
            return BTreeSet::new();
        }
        let held = |at: LocalId| {
            let by = named(at).then_some(at);
            limits.get(&at).into_iter().flatten().map(move |&(lim, link, via, bytes)| (lim, link, via.or(by), bytes))
        };
        let mut s: BTreeSet<Limit> = held(l).collect();
        if let Some(r) = root(l).filter(|r| *r != l) {
            s.extend(held(r));
        }
        // A closure read from a lent parameter may point into the caller's
        // frame, and a clone of it points there too (mem.closures/CV2), so
        // it is limited to the parameter: the call. The same for a struct
        // holding one: its clone holds a clone of the closure.
        // Inside a closure body, one read from what the enclosing frame
        // lends it points wherever that frame's does, which the body can't
        // see; it is limited to the capture, which lives as long as that
        // frame does (#3057). One carried in is the body's own.
        // The parameter itself counts when its declared type can hold one.
        let declared = |r: LocalId| declared_fn(r) && ty_of(l) == ty_of(r);
        if let Some(r) = root(l).filter(|r| (holds_fn(l) || declared(*r)) && (lent_param(*r) || lent_capture(*r))) {
            s.insert((r, false, None, NONE_READ));
        }
        s
    };
    let op_of = |limits: &Limits, op: &MirOperand| match op {
        MirOperand::Local(l) => of(limits, *l),
        _ => BTreeSet::new(),
    };
    let is_rack = |l: LocalId| matches!(ty_of(frame.place(l).root), Some(MirType::Container(crate::ContainerKind::Rack(_))));
    // The racks a value holds once it's moved somewhere: the ones moved into
    // it, and itself when it is a rack.
    let carried = |carries: &Carries, l: LocalId| -> BTreeSet<LocalId> {
        let mut s = carries.get(&l).cloned().unwrap_or_default();
        if matches!(ty_of(l), Some(MirType::Container(crate::ContainerKind::Rack(_)))) {
            s.insert(l);
        }
        s
    };
    let carry = |state: &mut State, kind: &MirStmtKind| match kind {
        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } => {
            let c = carried(&state.carries, *v);
            if c.is_empty() { state.carries.remove(dst) } else { state.carries.insert(*dst, c) };
        }
        MirStmtKind::Assign { dst, .. } | MirStmtKind::BindPlace { dst, .. } | MirStmtKind::ClosureCreate { dst, .. } => {
            state.carries.remove(dst);
        }
        MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } => {
            let c = carried(&state.carries, *v);
            if !c.is_empty() {
                state.carries.entry(frame.place(*addr).root).or_default().extend(c);
            }
        }
        // `Org.from(people, tops)`: a value built from what the call kept
        // holds the racks among it.
        MirStmtKind::Call { dst: Some(d), func: callee, args } => {
            let c: BTreeSet<_> = args
                .iter()
                .enumerate()
                .filter(|(j, _)| keeps_arg(modes, callee, *j))
                .filter_map(|(_, a)| match a {
                    MirOperand::Local(a) => Some(carried(&state.carries, *a)),
                    _ => None,
                })
                .flatten()
                .collect();
            if c.is_empty() { state.carries.remove(d) } else { state.carries.insert(*d, c) };
        }
        _ => {}
    };
    // One statement's effect. A local given a whole new value loses what it
    // pointed at before; a part written or a value handed to a receiver adds.
    let step = |limits: &mut Limits, kind: &MirStmtKind| {
        match kind {
            MirStmtKind::Assign { dst, rvalue } => {
                let from = match rvalue {
                    _ if !may_hold(ty_of(*dst)) => BTreeSet::new(),
                    MirRValue::Use(op) => op_of(limits, op),
                    MirRValue::Ref(s) => of(limits, *s),
                    // A part that can't hold a closure carries nothing.
                    MirRValue::Field { base, .. } if ty_of(*dst).and_then(can_hold).is_some() => op_of(limits, base),
                    _ => BTreeSet::new(),
                };
                set(limits, *dst, from);
            }
            MirStmtKind::BindPlace { dst, addr } => {
                let from = of(limits, *addr);
                set(limits, *dst, from);
            }
            // A closure may hand back, or store in any variable it writes, a
            // clone of any closure it captured: `mk()` with `mk = || f.clone()`,
            // `set()` with `set = || { g = f.clone() }`. What it answers and
            // what it writes point wherever those closures do (#3057). Only a
            // closure-holding type is judged: MIR's `Vec<func>` looks like a
            // `Vec<i64>`, and a `Vec<i64>` the closure pushes to points at
            // nothing.
            MirStmtKind::ClosureCall { dst, closure, .. } if frame.closure_fn.contains_key(closure) => {
                let (_, captures) = frame.closure_fn[closure];
                let from: BTreeSet<Limit> =
                    captures.iter().filter(|c| holds_fn(c.local_id)).flat_map(|c| of(limits, c.local_id)).collect();
                for to in footprint(*closure).0.iter().map(|r| r.root).filter(|to| holds_fn(*to)) {
                    let kept = from.iter().filter(|l| l.0 != to).copied();
                    limits.entry(to).or_default().extend(kept);
                }
                if let Some(d) = dst.filter(|d| holds_fn(*d)) {
                    set(limits, d, from);
                }
            }
            MirStmtKind::Store { addr, value, .. } => {
                let from = op_of(limits, value);
                let to = frame.place(*addr).root;
                limits.entry(to).or_default().extend(from);
            }
            MirStmtKind::ClosureCreate { dst, captures, heap, .. } => {
                let mut from = BTreeSet::new();
                let dst = *dst;
                for c in captures {
                    from.extend(of(limits, c.local_id));
                    // A closure on the stack points at what it captured; one
                    // on the heap carries it, except a lent parameter, which
                    // it points at. A Copy value is the frame's own copy even
                    // when lent, so a heap closure carries that too
                    // (mem.parameters/PM6c). It points at the variable it
                    // names, whatever that variable was read from.
                    if !*heap || (c.lent && !c.copy) {
                        let at = if named(c.local_id) { Some(c.local_id) } else { root(c.local_id) };
                        if let Some(r) = at {
                            from.extend(used_of(dst, r).into_iter().map(|bytes| (r, false, None, bytes)));
                        }
                    }
                }
                set(limits, dst, from);
            }
            // `f.clone()` points wherever `f` did, and not at `f`, nor at
            // the variable `f` was read from: `v[0].clone()` has an
            // environment of its own, pointing where `v[0]`'s does. A lent
            // parameter stays a limit, since what it points at is the
            // caller's and isn't tracked here.
            MirStmtKind::Call { dst: Some(d), func: callee, args } if callee.copies_receiver() => {
                let from = match args.first() {
                    Some(MirOperand::Local(a)) => {
                        let holder = root(*a).filter(|r| r != a);
                        of(limits, *a).into_iter().filter(|&(l, _, _, bytes)| Some(l) != holder || bytes == NONE_READ).collect()
                    }
                    _ => BTreeSet::new(),
                };
                set(limits, *d, from);
            }
            // A part moved out (`let (f, _) = p`) points wherever it did
            // inside its holder; it doesn't borrow the holder.
            MirStmtKind::Call { dst: Some(d), func: callee, args } if callee.is_native(crate::runtime_ops::FIELD_TAKE) => {
                let from = args.first().map(|a| op_of(limits, a)).unwrap_or_default();
                set(limits, *d, from);
            }
            MirStmtKind::Call { dst, func: callee, args } => {
                let link = dst.and_then(ty_of).and_then(can_hold);
                let mut from = BTreeSet::new();
                for (j, a) in args.iter().enumerate() {
                    let MirOperand::Local(a) = a else { continue };
                    from.extend(of(limits, *a));
                    // A closure is limited to what it borrowed; a link only
                    // to the rack it points into.
                    if let (Some(link), false) = (link, keeps_arg(modes, callee, j)) {
                        if link && !is_rack(*a) {
                            continue;
                        }
                        // A Copy argument hands the callee a copy of its own,
                        // which nothing the call answers can point back at:
                        // `make(k)` with `k: i64` is limited to nothing. A
                        // `mutate` argument hands it the variable itself,
                        // whatever its type: `counter(mutate v)` answers a
                        // closure pointing at `v` (#2343).
                        let lent_itself = callee.shape.is_none()
                            && modes.of(callee).is_some_and(|m| m.get(j) == Some(&ParamMode::Mutate));
                        if let Some(r) = root(*a).filter(|r| link || lent_itself || func.moving_locals.contains_key(r)) {
                            // `w.items.filter(…)` borrows only `w.items`.
                            let bytes = match frame.region(*a) {
                                Some(g) if !link && g.root == r => (g.off, g.len),
                                _ => WHOLE,
                            };
                            from.insert((r, link, None, bytes));
                        }
                    }
                }
                match (dst, link) {
                    (Some(d), Some(_)) => set(limits, *d, from),
                    // A struct holding a closure, answered by a call that
                    // was lent one (`h.clone()`, `wrap(f)`), holds a clone of
                    // it: limited like a closure answered.
                    // So does a result whose declared type can hold one
                    // (`fs.clone()` with `fs: Vec<func>`), which MIR's
                    // `Vec` can't tell from a `Vec<i64>` (#3071).
                    (Some(d), None) if holds_fn(*d) || modes.returns_frame_pointer(callee) => set(limits, *d, from),
                    // `Vec.from([n])`: a value built from what the call kept
                    // holds it.
                    (Some(d), None) => {
                        let kept: BTreeSet<_> = if may_hold(ty_of(*d)) {
                            args.iter()
                                .enumerate()
                                .filter(|(j, _)| keeps_arg(modes, callee, *j))
                                .flat_map(|(_, a)| op_of(limits, a))
                                .collect()
                        } else {
                            BTreeSet::new()
                        };
                        set(limits, *d, kept);
                    }
                    _ => {}
                }
                // `v.clear()` lets go of everything `v` held.
                // `remove_where` keeps some, so it changes nothing here.
                if let (Some(MirOperand::Local(recv)), true) =
                    (args.first(), callee.effects().empties)
                {
                    limits.remove(&root(*recv).unwrap_or(*recv));
                }
                // `v.push(n)`: the receiver keeps what it was handed, also
                // when the call answers a closure too (`m.insert(k, g)`
                // hands back the one it displaced).
                for (to, _, a) in call_stores(callee, args) {
                    let kept = of(limits, a);
                    if !kept.is_empty() {
                        limits.entry(to).or_default().extend(kept);
                    }
                }
            }
            _ => {}
        }
    };

    // What each block starts with, joined over its predecessors.
    let index: BTreeMap<crate::BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(State::default());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        for stmt in &func.blocks[bi].statements {
            step(&mut state.limits, &stmt.kind);
            carry(&mut state, &stmt.kind);
        }
        for s in crate::analysis::cfg::successors(&func.blocks[bi].terminator) {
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

    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    // `g = || k` with `k` declared in a block `g` outlives: `g` would go on
    // pointing at `k` after the block ends. A variable the enclosing frame
    // lent this body (a sequence loop's body runs as its own function)
    // outlives everything declared here.
    let scope_of = |l: LocalId| func.local_scopes.get(&l).copied().unwrap_or(0);
    let inside = |inner: u32, outer: u32| {
        let mut s = inner;
        while s != outer {
            match func.scopes.get(s as usize) {
                Some(sc) if sc.parent != s => s = sc.parent,
                _ => return false,
            }
        }
        inner != outer
    };
    // What reaches a sync box's payload: the payload address a box call
    // hands back, a `with` binding over that, and what's read or reached
    // through those. A value loaded out (`get`) is the frame's own. Every copy of the handle reaches what's
    // stored there, past this frame however the handle came in.
    let handle = |l: LocalId| matches!(ty_of(l), Some(MirType::Container(crate::ContainerKind::Handle(_))));
    let boxed: BTreeSet<LocalId> = {
        let mut set = BTreeSet::new();
        loop {
            let before = set.len();
            for s in func.blocks.iter().flat_map(|b| &b.statements) {
                let into = match &s.kind {
                    MirStmtKind::Call { dst: Some(d), func: f, .. } if f.payload => Some(*d),
                    MirStmtKind::BindPlace { dst, addr } if set.contains(addr) => Some(*dst),
                    MirStmtKind::Assign {
                        dst,
                        rvalue:
                            MirRValue::Use(MirOperand::Local(b))
                            | MirRValue::Deref(MirOperand::Local(b))
                            | MirRValue::Ref(b)
                            | MirRValue::Field { base: MirOperand::Local(b), .. },
                    } if set.contains(b) => Some(*dst),
                    _ => None,
                };
                set.extend(into);
            }
            if set.len() == before {
                break set;
            }
        }
    };
    let carrying: BTreeSet<LocalId> = func.carrying_tasks.iter().map(|t| t.closure).collect();
    // What each task names; a lent one of these is E0982's to report.
    let named_by_task: BTreeSet<LocalId> = func.carrying_tasks.iter().flat_map(|t| t.sources.iter().map(|&(_, s)| s)).collect();
    let live_after = live_after_each(func);
    let mut given_seen = BTreeSet::new();
    let mut changed_seen = BTreeSet::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        let Some(mut state) = entry[bi].clone() else { continue };
        for (si, stmt) in b.statements.iter().enumerate() {
            // `eat(v)` while `f = || v.len()` is still called later: `f`
            // reads `v` where it lives, and the new owner may free it.
            for given in frame.gives_whole(stmt, modes) {
                if copied.contains(&given) || !given_seen.insert((stmt.span.start, given)) {
                    continue;
                }
                // `apply(f, v)` reads `f` inside the call that takes `v`.
                let live = &live_after[&b.id][si];
                let here = crate::analysis::uses::stmt_uses(stmt);
                let holders = state.limits.iter().filter(|(h, lims)| {
                    **h != given
                        && (live.contains(h) || here.contains(h))
                        && lims.iter().any(|&(l, link, _, bytes)| l == given && !link && bytes != NONE_READ)
                });
                let mut holder = None;
                let mut any = false;
                for (h, lims) in holders {
                    any = true;
                    let via = lims.iter().find(|&&(l, ..)| l == given).and_then(|&(_, _, via, _)| via);
                    if let Some(n) = frame.name_of(*h).or_else(|| via.and_then(|v| frame.name_of(v))) {
                        holder = Some(n);
                        break;
                    }
                }
                if any {
                    found.push(Finding::PointedAtGiven {
                        given: frame.name_of(given).unwrap_or_default(),
                        freed: matches!(stmt.kind, MirStmtKind::Drop { .. }),
                        holder,
                        at: stmt.span,
                    });
                }
            }
            // `v.clear()` while `s`, a sequence over `v`, is still walked
            // later: `s` reads `v` where it lives, so it would see the
            // change. A read capture borrows, and a borrowed variable
            // doesn't change while the borrow lasts.
            // A closure call changes what the closure, or one it's handed
            // (a `for` body run by a sequence), writes. Those closures and
            // whatever carries them are writers of those parts, not readers
            // of them; of any other part the call changes they are still
            // readers (`run(f, mutate v)` with `f` reading `v`).
            let mut writers: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
            let called_closure = matches!(stmt.kind, MirStmtKind::ClosureCall { .. });
            let parts = match &stmt.kind {
                MirStmtKind::ClosureCall { closure, args, .. } => {
                    let mut parts = Vec::new();
                    let called = std::iter::once(*closure).chain(args.iter().filter_map(crate::analysis::uses::operand_local));
                    for c in called.filter(|c| frame.closure_fn.contains_key(c)) {
                        let wrote = footprint(c).0;
                        if !wrote.is_empty() {
                            for h in super::exclusive::holders_of(frame, program, modes, c) {
                                writers.entry(h).or_default().push(c);
                            }
                            parts.extend(wrote.into_iter().map(|r| (r, (c != *closure).then_some(*closure))));
                        }
                    }
                    parts
                }
                // A closure handed to a function may run there
                // (`run(|| s.a = …)`): it writes, it doesn't read.
                MirStmtKind::Call { args, .. } | MirStmtKind::InterfaceCall { args, .. } => {
                    for c in args.iter().filter_map(crate::analysis::uses::operand_local).filter(|c| frame.closure_fn.contains_key(c)) {
                        if !footprint(c).0.is_empty() {
                            for h in super::exclusive::holders_of(frame, program, modes, c) {
                                writers.entry(h).or_default().push(c);
                            }
                        }
                    }
                    frame.changes(stmt, replaces, modes).into_iter().map(|r| (r, None)).collect()
                }
                _ => frame.changes(stmt, replaces, modes).into_iter().map(|r| (r, None)).collect(),
            };
            // `seq`: the change is in a closure handed to the call, a `for`
            // body the called sequence runs.
            for (part, seq) in parts {
                let changed = part.root;
                let live = &live_after[&b.id][si];
                let here = crate::analysis::uses::stmt_uses(stmt);
                let mut holders: Vec<_> = state.limits.iter().filter(|(h, lims)| {
                    **h != changed
                        && !writers.get(h).is_some_and(|cs| cs.iter().any(|c| writes(*c, part)))
                        && !(called_closure && writes(**h, part))
                        && (live.contains(h) || here.contains(h))
                        && lims.iter().any(|lim| lim.0 == changed && !lim.1 && reaches(lim, part))
                }).collect();
                if holders.is_empty() {
                    continue;
                }
                // The loop wording fits only when the reader is the sequence
                // being walked; any other reader gets the plain message.
                let walked = seq.map(|s| super::exclusive::holders_of(frame, program, modes, s)).unwrap_or_default();
                let in_body = holders.iter().any(|(h, _)| walked.contains(h));
                if in_body {
                    holders.sort_by_key(|(h, _)| !walked.contains(h));
                }
                let name = |&(h, lims): &(&LocalId, &BTreeSet<Limit>)| {
                    let via = lims.iter().find(|&&(l, ..)| l == changed).and_then(|&(_, _, via, _)| via);
                    frame.name_of(*h).or_else(|| via.and_then(|v| frame.name_of(v)))
                };
                let holder = holders.iter().find_map(name);
                // Once per variable and holder: every later change is the
                // same mistake.
                if !changed_seen.insert((changed, holder.clone())) {
                    continue;
                }
                found.push(Finding::PointedAtChanged { changed: frame.name_of(changed).unwrap_or_default(), holder, in_body, at: stmt.span });
            }
            // (variable stored into, the place named, value)
            let stored: Vec<(LocalId, LocalId, LocalId)> = match &stmt.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } => vec![(*dst, *dst, *v)],
                MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } => vec![(frame.place(*addr).root, *addr, *v)],
                // `v.push(g)` stores `g` in `v` as much as `v[0] = g` does.
                MirStmtKind::Call { func: callee, args, .. } => {
                    call_stores(callee, args)
                }
                _ => Vec::new(),
            };
            for (target, through, value) in stored {
                let outer = captured.contains(&target);
                let lent = lent_out(target);
                // The target is the variable the place roots in, so a box
                // reached through a field (`app.s.set(..)`, or a `with` over
                // it) shows only in the place named at the store.
                let in_box = boxed.contains(&target) || boxed.contains(&through) || handle(target) || handle(through);
                if named(target) || outer || in_box {
                    for (limit, link, via, _) in of(&state.limits, value) {
                        // A `mutate` parameter is the caller's variable, and a
                        // box's payload is every handle's: a closure stored in
                        // either outlives everything this frame can name but
                        // the target itself.
                        let ends_first = if (lent || in_box) && !link {
                            limit != target && !copied.contains(&limit)
                        } else if outer {
                            dies(limit)
                        } else {
                            inside(scope_of(limit), scope_of(target))
                        };
                        let named_as = via.filter(|_| link).or_else(|| root(value)).filter(|r| *r != limit);
                        if !ends_first || !seen.insert((stmt.span.start, limit, named_as.filter(|_| link))) {
                            continue;
                        }
                        found.push(Finding::OutlivesLimit {
                            value: named_as.and_then(|r| frame.name_of(r)),
                            limit: frame.name_of(limit).unwrap_or_default(),
                            limiter: limiter(limit),
                            into: frame.name_of(target),
                            caller: lent && !link,
                            away: (in_box && !lent && !link).then_some(ClosureEscape::Boxed),
                            link,
                            carried: link && ty_of(value).and_then(can_hold) != Some(true),
                            at: stmt.span,
                        });
                    }
                }
            }
            // A closure that goes to another task, carried by a task that
            // leaves its block or sent on a channel, may run after anything
            // this frame or its caller holds is gone, so it can't point at
            // any of it (mem.closures/CV3, conc.async/S5). `g` moved in
            // carries what it captured; `g.clone()` points where `g` does.
            // A declared function that takes an argument may do the same with
            // it, whatever else it does with it: store it in a `mutate`
            // argument or hand it back as well. Only the signature speaks for
            // the callee, so a pointing value can't be taken at all. A taken
            // `Sequence` is the chain the callee drives, limited to what it
            // walks (type.sequence/SEQ12). Runs after the store check, whose
            // wording names where the value went.
            let crossing: Vec<(LocalId, ClosureEscape)> = match &stmt.kind {
                MirStmtKind::ClosureCreate { dst, captures, .. } if carrying.contains(dst) => {
                    captures.iter().map(|c| (c.local_id, ClosureEscape::Task)).collect()
                }
                MirStmtKind::Call { func: callee, args, .. } if callee.effects().crosses_task => args
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| keeps_arg(modes, callee, *j))
                    .filter_map(|(_, a)| crate::analysis::uses::operand_local(a))
                    .map(|a| (a, ClosureEscape::Task))
                    .collect(),
                MirStmtKind::Call { func: callee, args, .. } if callee.shape.is_none() => args
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| modes.of(callee).is_some_and(|m| m.get(*j) == Some(&ParamMode::Take)))
                    .filter(|(j, _)| !modes.sequence(callee, *j))
                    .filter_map(|(_, a)| crate::analysis::uses::operand_local(a))
                    .map(|a| (a, ClosureEscape::Taken))
                    .collect(),
                _ => Vec::new(),
            };
            for (value, away) in crossing {
                let named_as = root(value);
                for (limit, link, _, _) in of(&state.limits, value) {
                    // A lent value the task names is E0982's; a Copy value
                    // captured is the closure's own copy.
                    if link || named_as == Some(limit) || named_by_task.contains(&limit) || copied.contains(&limit) || !seen.insert((stmt.span.start, limit, None)) {
                        continue;
                    }
                    found.push(Finding::OutlivesLimit {
                        value: named_as.and_then(|r| frame.name_of(r)),
                        limit: frame.name_of(limit).unwrap_or_default(),
                        limiter: limiter(limit),
                        into: None,
                        caller: false,
                        away: Some(away),
                        link: false,
                        carried: false,
                        at: stmt.span,
                    });
                }
            }
            step(&mut state.limits, &stmt.kind);
            carry(&mut state, &stmt.kind);
        }
        // A function with an `ensure` returns through its cleanup chain.
        let (MirTerminatorKind::Return { value: Some(MirOperand::Local(v)) }
        | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(v)), .. }) = &b.terminator.kind
        else {
            continue;
        };
        let leaves_with = carried(&state.carries, *v);
        for (limit, link, via, _) in of(&state.limits, *v) {
            let value = via.filter(|_| link).or_else(|| root(*v)).filter(|r| *r != limit);
            if !dies(limit) || copied.contains(&limit) || leaves_with.contains(&limit) || !seen.insert((b.terminator.span.start, limit, value.filter(|_| link))) {
                continue;
            }
            found.push(Finding::OutlivesLimit {
                value: value.and_then(|r| frame.name_of(r)),
                limit: frame.name_of(limit).unwrap_or_default(),
                limiter: limiter(limit),
                into: None,
                caller: false,
                away: None,
                link,
                carried: link && ty_of(*v).and_then(can_hold) != Some(true),
                at: b.terminator.span,
            });
        }
    }
    found
}

/// What is live after each statement of each block. Releasing a value is
/// not a use of it: a closure whose only use left is its scope-end drop
/// reads nothing. Zeroing a struct, tuple or array to build it starts a new
/// value: one holding a closure, rebuilt each loop turn, would otherwise
/// seem to live from one turn's use back across the previous turn.
fn live_after_each(func: &crate::MirFunction) -> BTreeMap<crate::BlockId, Vec<BTreeSet<LocalId>>> {
    use crate::analysis::{cfg, uses};
    let used = |stmt: &crate::MirStmt| -> Vec<LocalId> {
        match &stmt.kind {
            MirStmtKind::Drop { .. } | MirStmtKind::ClosureDrop { .. } | MirStmtKind::InterfaceDrop { .. } => Vec::new(),
            _ => uses::stmt_uses(stmt),
        }
    };
    let defined = |stmt: &crate::MirStmt| -> Option<LocalId> {
        match &stmt.kind {
            MirStmtKind::ZeroAggregate { local } => Some(*local),
            _ => uses::stmt_def(stmt),
        }
    };
    // Cleanup blocks end in `unreachable`; the order they run in, last
    // `ensure` first, lives only in each `cleanup_return`'s chain.
    let mut then: BTreeMap<crate::BlockId, BTreeSet<crate::BlockId>> = BTreeMap::new();
    for b in &func.blocks {
        if let MirTerminatorKind::CleanupReturn { cleanup_chain, .. } = &b.terminator.kind {
            for w in cleanup_chain.windows(2) {
                then.entry(w[0]).or_default().insert(w[1]);
            }
        }
    }
    let mut live_in: BTreeMap<crate::BlockId, BTreeSet<LocalId>> = BTreeMap::new();
    let mut after: BTreeMap<crate::BlockId, Vec<BTreeSet<LocalId>>> = BTreeMap::new();
    loop {
        let mut changed = false;
        for block in func.blocks.iter().rev() {
            let mut live: BTreeSet<LocalId> = cfg::successors(&block.terminator)
                .into_iter()
                .chain(then.get(&block.id).into_iter().flatten().copied())
                .flat_map(|s| live_in.get(&s).into_iter().flatten().copied().collect::<Vec<_>>())
                .collect();
            live.extend(uses::terminator_uses(&block.terminator));
            let mut each = vec![BTreeSet::new(); block.statements.len()];
            for (i, stmt) in block.statements.iter().enumerate().rev() {
                each[i] = live.clone();
                if let Some(d) = defined(stmt) {
                    live.remove(&d);
                }
                live.extend(used(stmt));
            }
            if live_in.get(&block.id) != Some(&live) {
                live_in.insert(block.id, live);
                changed = true;
            }
            after.insert(block.id, each);
        }
        if !changed {
            return after;
        }
    }
}
