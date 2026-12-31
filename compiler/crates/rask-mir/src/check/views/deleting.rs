// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A delete that picks its own victim has to say so (analysis.fourth-option).
//!
//! `delete(take link)` needs no annotation when the link is one the caller
//! watched die: one the body got from `insert`, or one a caller passed by
//! `take`. Anything else — a link out of iteration or an edge, a `clear`,
//! handing the rack to a `deleting` parameter — deletes nodes the caller
//! never named, so the parameter the rack came in through must be declared
//! `deleting`. A rack the body owns outright is exempt, one it made or one
//! a caller gave it by `take`: nobody else holds links into it.
//!
//! ```text
//! func drop_all(mutate g: Graph) {
//!     for n in g.nodes.nodes() { g.nodes.delete(n) }   // E0329: declare `deleting g`
//! }
//! ```

use std::collections::{HashMap, HashSet};

use rask_ast::ty::ParamMode;
use rask_ast::Span;

use super::{Frame, Program};
use crate::analysis::uses;
use crate::check::{keeps_arg, EntryHolder, Finding, Modes, UnnamedDelete};
use crate::{CaptureAccess, ContainerKind, LocalId, MirConst, MirOperand, MirRValue, MirStmtKind, MirType};

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    if program.declared_drops.contains(&func.id) {
        return Vec::new();
    }
    let deleting = program.deleting.get(&func.id);
    // A `mutate` rack parameter is passed by pointer: its type is what the
    // program wrote, not the `Ptr` its local holds.
    let ty = |l: LocalId| {
        func.declared_params.iter().find(|d| d.local == l).and_then(|d| d.pointee.as_ref()).or_else(|| func.local_ty(l))
    };
    // The parameter whose rack `l` is or is part of, when that parameter
    // doesn't say `deleting`. An element pointer (`outer[0]`, `m[1]`)
    // belongs to the container it was taken from: dropping racks through
    // it drops the caller's racks (#2667).
    let undeclared = |l: LocalId| -> Option<String> {
        let root = frame.containers.get(&l).map_or_else(|| frame.place(l).root, |r| r.root);
        let i = func.params.iter().position(|p| p.id == root)?;
        if deleting.is_some_and(|d| d.get(i) == Some(&true)) || func.param_modes.get(i) == Some(&ParamMode::Take) {
            return None;
        }
        func.params[i].name.clone()
    };
    let links = Links::of(frame, modes, &program.edges, &program.capture_writes, &program.rack_flow, &program.fresh_links);
    let identified = |l: LocalId| links.origin(l).is_some();
    let is_rack = |l: LocalId| matches!(ty(l), Some(MirType::Container(ContainerKind::Rack(_))));
    let holds_rack = |l: LocalId| ty(l).is_some_and(|t| program.edges.holds_rack(t));
    // Does a field take hold racks? Its MIR type can't say for a bare `Vec`
    // or `Map`; the checker's type of the field it came out of can.
    let take_holds_rack = |d: LocalId, args: &[MirOperand]| {
        holds_rack(d)
            || !func.local_ty(d).is_some_and(|t| program.edges.rack_free(t))
                && match args {
                    [MirOperand::Local(a), MirOperand::Constant(MirConst::Int(n))] => {
                        let r = super::taken_from(frame, *a, *n);
                        match ty(r.root).and_then(|t| program.edges.holds_rack_at(t, r.off, r.len)) {
                            Some(holds) => holds,
                            None => func.declared_params.iter().any(|p| p.local == r.root && p.holds_rack),
                        }
                    }
                    _ => false,
                }
    };
    // A rack moved out of a parameter's field (`let old = h.r`) is still
    // the caller's rack: the caller's links point into it. Freeing it or
    // sending it away deletes their nodes.
    let taken: HashMap<LocalId, String> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Call { dst: Some(d), func: f, args } if f.is_native(crate::runtime_ops::FIELD_TAKE) && take_holds_rack(*d, args) => {
                Some((*d, undeclared(uses::operand_local(args.first()?)?)?))
            }
            _ => None,
        })
        .collect();
    let taken_from = |l: LocalId| taken.get(&links.root(l)).cloned();
    // May the slot `ty` at `addr` hold a rack? A slot inside a parameter is
    // judged by the checker's type of what it sits in: `b.racks` in a `Bag`
    // holds racks though its MIR type is a bare `Vec`.
    let slot_holds_rack = |addr: LocalId, offset: u32, slot: &MirType| {
        let place = frame.place(addr);
        let len = rask_layout::size_of(slot, frame.target);
        let off = place.off + offset;
        let declared = func.declared_params.iter().find(|d| d.local == place.root);
        match ty(place.root).and_then(|t| program.edges.holds_rack_at(t, off, len)) {
            Some(holds) => holds,
            None => declared.is_some_and(|d| d.holds_rack) || program.edges.holds_rack(slot),
        }
    };
    // A parameter written over whole (`b = Bag(..)` on a `mutate b`): the
    // release pass frees the value it held.
    let whole_holds_rack = |l: LocalId| {
        func.declared_params.iter().any(|d| d.local == l && d.holds_rack)
            && func.params.iter().position(|p| p.id == l).is_some_and(|i| func.param_modes.get(i) == Some(&ParamMode::Mutate))
    };
    // The name a temporary goes by once copied to a variable
    // (`mut old = p.racks` takes into `_3`, then `old = _3`).
    let named_copy = |d: LocalId| {
        func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) } if *u == d => frame.name_of(*dst),
            _ => None,
        })
    };
    let mut found = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let mut report = |param: String, how: UnnamedDelete| {
            let finding = Finding::UndeclaredDelete { param, how, at: stmt.span };
            if !found.contains(&finding) {
                found.push(finding);
            }
        };
        match &stmt.kind {
            // `h.r = Rack.new()` frees the rack it replaces.
            MirStmtKind::ReleaseSlot { addr, offset, ty: slot } => {
                if let Some(param) = undeclared(*addr).filter(|_| slot_holds_rack(*addr, *offset, slot)) {
                    report(param.clone(), UnnamedDelete::Replaced(param));
                }
                continue;
            }
            MirStmtKind::ZeroAggregate { local } if whole_holds_rack(*local) => {
                if let Some(param) = undeclared(*local) {
                    report(param.clone(), UnnamedDelete::Replaced(param));
                }
                continue;
            }
            MirStmtKind::Drop { local } => {
                if let Some(param) = taken_from(*local) {
                    let name = frame.name_of(*local).unwrap_or_else(|| param.clone());
                    report(param, UnnamedDelete::Freed(name));
                }
                continue;
            }
            _ => {}
        }
        let MirStmtKind::Call { dst, func: f, args } = &stmt.kind else { continue };
        let arg = |i: usize| args.get(i).and_then(uses::operand_local);
        // A rack taken out of a parameter (`v[0] = Rack.new()` hands the old
        // one back, `let x = v.pop()`) and left to die in this body.
        if let (true, Some(d), Some(param)) = (f.moves_out(), *dst, arg(0).and_then(undeclared)) {
            // What comes out of a container that holds racks holds them,
            // unless its type rules that out: a bare MIR `Vec` element of
            // a `Vec<Vec<Rack>>` doesn't say.
            let from_racks = || {
                let place = frame.place(arg(0).unwrap_or(d));
                !func.local_ty(d).is_some_and(|t| program.edges.rack_free(t))
                    && match ty(place.root).and_then(|t| program.edges.holds_rack_at(t, place.off, place.len)) {
                        Some(holds) => holds,
                        None => func.declared_params.iter().any(|p| p.local == place.root && p.holds_rack),
                    }
            };
            // A field take nothing puts back dies at the end of the body
            // (#3157). One dropped by hand is reported at the `drop`.
            let field_take = f.is_native(crate::runtime_ops::FIELD_TAKE);
            let dropped_by_hand = || {
                func.blocks.iter().flat_map(|b| &b.statements).any(|s| matches!(s.kind, MirStmtKind::Drop { local } if links.root(local) == links.root(d)))
            };
            let holds = if field_take { taken.contains_key(&d) } else { holds_rack(d) || from_racks() };
            let dies = if field_take { links.dies_here(links.root(d)) } else { links.stays_home(links.root(d)) };
            if holds && dies && !(field_take && dropped_by_hand()) {
                match frame.name_of(d).or_else(|| named_copy(d)) {
                    Some(name) => report(param, UnnamedDelete::LeftToDie(name)),
                    None => report(param.clone(), UnnamedDelete::Replaced(param)),
                }
            }
        }
        let taken_arg = |i: usize| arg(i).and_then(|l| Some((l, taken_from(l)?)));
        let named = |l: LocalId, param: &String| frame.name_of(l).unwrap_or_else(|| param.clone());
        // A rack that leaves for another task was the caller's to give when
        // it came by `take` or the body made it; one taken out of a
        // parameter's field was not.
        if matches!(f.nodes_gone, Some(crate::NodesGone::Left(_))) {
            for (l, param) in (0..args.len()).filter_map(taken_arg) {
                report(param.clone(), UnnamedDelete::Sent(named(l, &param)));
            }
            continue;
        }
        for (i, (l, param)) in (0..args.len()).filter_map(|i| Some((i, taken_arg(i)?))) {
            if f.shape.is_none() && keeps_arg(modes, f, i) && f.func_id().and_then(|id| program.rack_flow.frees(id, i)) == Some(true) {
                report(param.clone(), UnnamedDelete::Freed(named(l, &param)));
            }
        }
        if f.nodes_gone.is_some() || f.effects().empties {
            if let Some(param) = arg(0).filter(|&r| f.nodes_gone.is_some() || is_rack(r)).and_then(undeclared) {
                report(param, UnnamedDelete::Dropped(modes.written(f)));
            }
            continue;
        }
        if let Some(callee) = f.func_id().and_then(|id| program.deleting.get(&id)) {
            for (i, _) in callee.iter().enumerate().filter(|(_, d)| **d) {
                if let Some(param) = arg(i).and_then(undeclared) {
                    let rack = arg(i).and_then(|l| frame.name_of(l)).unwrap_or_else(|| param.clone());
                    report(param, UnnamedDelete::Forwarded(rack));
                }
            }
        }
        // A link given away to a call that also gets a rack can be deleted
        // from that rack; which rack the link came from doesn't matter.
        let derived = (0..args.len()).filter_map(|i| arg(i).map(|l| (i, l))).find(|&(i, l)| {
            ty(l).is_some_and(|t| t.as_link().is_some()) && keeps_arg(modes, f, i) && !identified(l)
        });
        let Some((_, link)) = derived else { continue };
        let how = if f.effects().shrinks {
            UnnamedDelete::Delete
        } else {
            UnnamedDelete::Consumed(frame.name_of(link).unwrap_or_else(|| "the link".to_string()))
        };
        let rack_param = |i: usize| f.func_id().and_then(|id| program.rack_params.get(&id)).is_some_and(|p| p.get(i) == Some(&true));
        for (i, r) in (0..args.len()).filter_map(|i| arg(i).map(|r| (i, r))) {
            if ty(r).is_some_and(|t| program.edges.holds_rack(t)) || rack_param(i) {
                if let Some(param) = undeclared(r) {
                    report(param, how.clone());
                }
            }
        }
    }
    found
}

/// Which links this body can vouch for: each traces back, through copies,
/// to one node it knows by name.
pub(super) struct Links<'f> {
    frame: &'f Frame<'f>,
    modes: &'f Modes,
    edges: &'f super::graph::Edges,
    /// Links from `insert`, by the local the call writes, with the rack
    /// local the call inserted into.
    placed: HashMap<LocalId, Option<LocalId>>,
    /// Links to a node already in a rack (`copy.corresponding(a)`), by the
    /// local the call writes, with the rack local it looked in. Which node
    /// is unknown; which rack is not.
    found: HashMap<LocalId, LocalId>,
    /// Values moved into another value this body owns, by the moved
    /// local's root: `Slot.Full(r)` stores `r` in the enum, `rs.push(r)`
    /// keeps it in the vector. The rack goes when that value goes. A
    /// vector's MIR type doesn't say it holds racks, so this is the only
    /// way to know freeing `rs` frees `r`'s nodes.
    kept_in: HashMap<LocalId, LocalId>,
    /// Where each `kept_in` move happens, `[block][statement]`, with the
    /// moved root and the holder's root.
    kept_at: Vec<((usize, usize), LocalId, LocalId)>,
    /// The by-reference captures each closure body writes a value over,
    /// by environment offset.
    capture_writes: &'f CaptureWrites,
    /// Before each block: the links a call or closure may have written a
    /// value over on some path there (`Rewritten`).
    rewritten_in: Vec<Rewritten>,
    /// Locals holding another's address (`_35 = &a`), by the address: a
    /// call handed it may write a value over that local.
    lent: HashMap<LocalId, LocalId>,
}

/// Links something else may have written a value over: one lent to a call
/// (`retarget(mutate a, b)`), or captured by a closure that assigns it
/// (`|| { a = b }`), from where the closure is made or called. What such a
/// link names is unknown until the body assigns it again; a copy taken
/// before keeps its origin. With where, and whether a closure did it.
pub(super) type Rewritten = HashMap<LocalId, (Span, bool)>;
/// The functions whose every return is a link to a node the body itself
/// inserted (directly or through another such function): each call gives a
/// node no other link names yet.
pub(super) fn fresh_links_of(frames: &[Frame]) -> HashSet<crate::FuncId> {
    let mut fresh = HashSet::new();
    loop {
        let mut grew = false;
        for frame in frames {
            let func = frame.func;
            if fresh.contains(&func.id) || func.ret_ty.as_link().is_none() {
                continue;
            }
            let made: HashSet<LocalId> = func
                .blocks
                .iter()
                .flat_map(|b| &b.statements)
                .filter_map(|s| match &s.kind {
                    MirStmtKind::Call { dst: Some(d), func: f, .. }
                        if f.places_node() || f.func_id().is_some_and(|id| fresh.contains(&id)) =>
                    {
                        Some(*d)
                    }
                    _ => None,
                })
                .collect();
            let is_made = |mut l: LocalId| {
                for _ in 0..16 {
                    if made.contains(&l) {
                        return true;
                    }
                    match frame.copied_from.get(&l) {
                        Some(&from) => l = from,
                        None => return false,
                    }
                }
                false
            };
            let mut returns = func.blocks.iter().filter_map(|b| match &b.terminator.kind {
                crate::MirTerminatorKind::Return { value }
                | crate::MirTerminatorKind::CleanupReturn { value, .. } => Some(value.as_ref()),
                _ => None,
            });
            let mut any = false;
            let all = returns.all(|v| {
                any = true;
                matches!(v, Some(MirOperand::Local(l)) if is_made(*l))
            });
            if any && all {
                fresh.insert(func.id);
                grew = true;
            }
        }
        if !grew {
            return fresh;
        }
    }
}

/// The by-reference captures each closure body writes a value over, by
/// environment offset: `|| { w = Rack.new() }` frees the rack `w` held.
pub type CaptureWrites = HashMap<crate::FuncId, HashSet<u32>>;

/// The by-reference captures `func`, a closure body, stores through, given
/// what the closures it makes store through (`known`).
pub(super) fn capture_writes(func: &crate::MirFunction, known: &CaptureWrites) -> HashSet<u32> {
    let loaded: HashMap<LocalId, u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::LoadCapture { dst, offset, access: CaptureAccess::Borrowed, .. } => {
                Some((*dst, *offset))
            }
            _ => None,
        })
        .collect();
    let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
    // A write lands in the builder's variable either as a store through the
    // loaded address or as a plain assignment to the loaded name, which
    // codegen sends through the slot's pointer. A store through a captured
    // link writes its node, not the variable.
    func.blocks
        .iter()
        .flat_map(|b| &b.statements)
        .flat_map(|s| -> Vec<u32> {
            match &s.kind {
                MirStmtKind::LoadCapture { .. } => Vec::new(),
                MirStmtKind::Store { addr, .. } if is_link(*addr) => Vec::new(),
                MirStmtKind::Store { addr, .. } => loaded.get(addr).copied().into_iter().collect(),
                // A captured link lent to a call as `mutate`.
                MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } if is_link(*l) => loaded.get(l).copied().into_iter().collect(),
                // Captured again by a closure that writes it.
                MirStmtKind::ClosureCreate { func: body, captures, .. } => {
                    let written = known.get(body);
                    captures
                        .iter()
                        .filter(|c| c.by_ref && written.is_some_and(|w| w.contains(&c.offset)))
                        .filter_map(|c| loaded.get(&c.local_id).copied())
                        .collect()
                }
                _ => uses::stmt_def(s).and_then(|d| loaded.get(&d).copied()).into_iter().collect(),
            }
        })
        .collect()
}

impl<'f> Links<'f> {
    pub(super) fn of(
        frame: &'f Frame<'f>,
        modes: &'f Modes,
        edges: &'f super::graph::Edges,
        capture_writes: &'f CaptureWrites,
        flow: &super::rack_flow::RackFlow,
        fresh: &HashSet<crate::FuncId>,
    ) -> Self {
        let placed = frame
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Call { dst: Some(d), func: f, args, .. } if f.places_node() => {
                    Some((*d, args.first().and_then(uses::operand_local)))
                }
                // A helper that returns a node it just inserted gives a
                // new node per call, into a rack this body can't name.
                MirStmtKind::Call { dst: Some(d), func: f, .. }
                    if f.func_id().is_some_and(|id| fresh.contains(&id)) =>
                {
                    Some((*d, None))
                }
                _ => None,
            })
            .collect();
        let lent = frame
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(l) } => Some((*dst, *l)),
                _ => None,
            })
            .collect();
        let found = frame
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Call { dst: Some(d), func: f, args, .. } if f.finds_node() => {
                    Some((*d, args.first().and_then(uses::operand_local)?))
                }
                _ => None,
            })
            .collect();
        let mut links = Links { frame, modes, edges, placed, found, kept_in: HashMap::new(), kept_at: Vec::new(), capture_writes, rewritten_in: Vec::new(), lent };
        links.rewritten_in = links.rewritten_entries();
        let mut kept_at = Vec::new();
        let stmts = frame.func.blocks.iter().enumerate().flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| ((bi, si), s)));
        for (at, stmt) in stmts {
            match &stmt.kind {
                MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } => {
                    kept_at.push((at, links.root(*v), links.root(frame.place(*addr).root)));
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::WrapSome(MirOperand::Local(v)) } => {
                    kept_at.push((at, links.root(*v), links.root(*dst)));
                }
                // A container method that takes an argument keeps it in
                // the container, and so in what holds that: the variable a
                // field is in (`p.racks.push(r)` keeps `r` in `p`), the
                // outer container of one inside an element
                // (`outer[0].push(r)`, #2666).
                MirStmtKind::Call { func: f, args, .. } if f.shape.is_some() && f.borrows_receiver() => {
                    let Some(recv) = args.first().and_then(uses::operand_local) else { continue };
                    let place = frame.place(recv);
                    let is_container = |t: &MirType| matches!(t, MirType::Container(_));
                    let recv = match frame.containers.get(&recv).or_else(|| frame.containers.get(&place.root)) {
                        Some(outer) => outer.root,
                        None => {
                            let ty = frame.func.local_ty(place.root);
                            let field = || !place.dynamic && ty.and_then(|t| edges.fields().type_at(t, place.off)).is_some_and(is_container);
                            if !ty.is_some_and(is_container) && !field() {
                                continue;
                            }
                            place.root
                        }
                    };
                    for (i, a) in args.iter().enumerate().skip(1) {
                        if let (true, Some(v)) = (f.gives(i), uses::operand_local(a)) {
                            kept_at.push((at, links.root(v), links.root(recv)));
                        }
                    }
                }
                // A call that hands back the rack it took
                // (`v2 = passv(v)`) keeps it in what it returns.
                MirStmtKind::Call { dst: Some(d), func: f, args } if f.shape.is_none() => {
                    let Some(id) = f.func_id() else { continue };
                    for (i, a) in args.iter().enumerate() {
                        if let (true, Some(v)) = (flow.returns(id, i), uses::operand_local(a)) {
                            kept_at.push((at, links.root(v), links.root(*d)));
                        }
                    }
                }
                _ => {}
            }
        }
        links.kept_in = kept_at.iter().map(|&(_, v, h)| (v, h)).collect();
        links.kept_at = kept_at;
        links
    }

    /// Where values are moved into the holder `h` (a root), and the root
    /// of what was moved.
    pub(super) fn kept_into(&self, h: LocalId) -> impl Iterator<Item = ((usize, usize), LocalId)> + '_ {
        self.kept_at.iter().filter(move |e| e.2 == h).map(|&(at, v, _)| (at, v))
    }

    /// Where the value rooted at `v` is moved into another, and that one's root.
    pub(super) fn kept_from(&self, v: LocalId) -> impl Iterator<Item = ((usize, usize), LocalId)> + '_ {
        self.kept_at.iter().filter(move |e| e.1 == v).map(|&(at, _, h)| (at, h))
    }

    /// Does the closure value `c` made here, or one it calls, write a value
    /// over the variable `l` it captured by reference?
    pub(super) fn closure_writes(&self, c: LocalId, l: LocalId) -> bool {
        super::tasks::footprint_closures(self.frame, c).into_iter().any(|inner| {
            let Some(&(body, captures)) = self.frame.closure_fn.get(&inner) else { return false };
            let written = self.capture_writes.get(&body);
            captures.iter().any(|x| x.by_ref && self.root(x.local_id) == self.root(l) && written.is_some_and(|w| w.contains(&x.offset)))
        })
    }

    /// Whether `o` is a node this body inserted, not one handed in.
    pub(super) fn is_placed(&self, o: LocalId) -> bool {
        self.placed.contains_key(&o)
    }

    /// Whether `l` is a copy of a parameter, or read out of one: a value
    /// from before the body ran.
    pub(super) fn from_param(&self, mut l: LocalId) -> bool {
        let func = self.frame.func;
        for _ in 0..16 {
            if func.params.iter().any(|p| p.id == l) {
                return true;
            }
            // A `mutate` parameter arrives as a pointer and is read through
            // it; what it holds is from before only if the body never
            // writes through it or hands it on.
            let root = self.frame.place(l).root;
            if root != l && func.params.iter().any(|p| p.id == root) && !self.written_through(root) {
                return true;
            }
            match self.frame.copied_from.get(&l) {
                Some(&from) => l = from,
                None => return false,
            }
        }
        false
    }

    /// Whether the body stores through the pointer `p` or passes it, or an
    /// address into it, to a call.
    fn written_through(&self, p: LocalId) -> bool {
        let at_p = |l: LocalId| l == p || self.frame.place(l).root == p;
        self.frame.func.blocks.iter().flat_map(|b| &b.statements).any(|s| match &s.kind {
            MirStmtKind::Store { addr, .. } => at_p(*addr),
            // An address into it (`rask_link_set(p + 0, l)`), not a value
            // read out of it.
            MirStmtKind::Call { args, .. } => args.iter().filter_map(uses::operand_local).any(|a| {
                at_p(a) && matches!(self.frame.func.local_ty(a), Some(MirType::Ptr))
            }),
            _ => uses::stmt_def(s).is_some_and(|d| d == p),
        })
    }

    /// The `insert` result or `take` link parameter `l` is a copy of. Two
    /// links with different origins name different nodes; a link with none
    /// (out of iteration, out of an edge, `Rewritten`) may name any node.
    /// `rewritten` holds the links rewritten where `l` is read.
    pub(super) fn origin_in(&self, l: LocalId, rewritten: &Rewritten) -> Option<LocalId> {
        if rewritten.contains_key(&l) {
            return None;
        }
        self.origin(l)
    }

    /// `origin_in`, before any rewrite: where `l`'s value was made.
    pub(super) fn origin(&self, mut l: LocalId) -> Option<LocalId> {
        let func = self.frame.func;
        for _ in 0..16 {
            if self.placed.contains_key(&l) {
                return Some(l);
            }
            if let Some(i) = func.params.iter().position(|p| p.id == l) {
                return (func.param_modes.get(i) == Some(&ParamMode::Take)).then_some(l);
            }
            l = *self.frame.copied_from.get(&l)?;
        }
        None
    }

    /// The links a call or closure may have written over, before statement
    /// `si` of block `bi` runs.
    pub(super) fn rewritten_at(&self, (bi, si): (usize, usize)) -> Rewritten {
        let mut set = self.rewritten_in.get(bi).cloned().unwrap_or_default();
        for stmt in &self.frame.func.blocks[bi].statements[..si] {
            self.rewrite_step(stmt, &mut set);
        }
        set
    }

    /// A copy of a rewritten link is one too; any other value given to a
    /// local makes it known again. Then what `stmt` lends or calls writes
    /// over its links.
    fn rewrite_step(&self, stmt: &crate::MirStmt, set: &mut Rewritten) {
        if let Some(d) = uses::stmt_def(stmt) {
            let from = match &stmt.kind {
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(s)), .. } => set.get(s).copied(),
                _ => None,
            };
            match from {
                Some(w) => set.insert(d, w),
                None => set.remove(&d),
            };
        }
        let is_link = |l: LocalId| self.frame.func.local_ty(l).is_some_and(|t| t.as_link().is_some());
        let closure = |c: LocalId, set: &mut Rewritten| {
            for inner in super::tasks::footprint_closures(self.frame, c) {
                let Some(&(body, captures)) = self.frame.closure_fn.get(&inner) else { continue };
                let written = self.capture_writes.get(&body);
                for x in captures.iter().filter(|x| x.by_ref && is_link(x.local_id) && written.is_some_and(|w| w.contains(&x.offset))) {
                    set.insert(x.local_id, (stmt.span, true));
                }
            }
        };
        let args = match &stmt.kind {
            MirStmtKind::Call { args, .. } => args,
            MirStmtKind::ClosureCall { closure: c, args, .. } => {
                closure(*c, set);
                args
            }
            MirStmtKind::ClosureCreate { dst, .. } => {
                closure(*dst, set);
                return;
            }
            _ => return,
        };
        for a in args.iter().filter_map(uses::operand_local) {
            match self.lent.get(&a) {
                Some(&l) if is_link(l) => {
                    set.insert(l, (stmt.span, false));
                }
                _ => closure(a, set),
            }
        }
    }

    fn rewritten_entries(&self) -> Vec<Rewritten> {
        let func = self.frame.func;
        let index: HashMap<crate::BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let mut entry: Vec<Option<Rewritten>> = vec![None; func.blocks.len()];
        let Some(&first) = index.get(&func.entry_block) else { return Vec::new() };
        entry[first] = Some(Rewritten::new());
        let mut work = vec![first];
        while let Some(bi) = work.pop() {
            let mut set = entry[bi].clone().unwrap_or_default();
            for stmt in &func.blocks[bi].statements {
                self.rewrite_step(stmt, &mut set);
            }
            for s in crate::analysis::cfg::successors(&func.blocks[bi].terminator) {
                let Some(&si) = index.get(&s) else { continue };
                let changed = match &mut entry[si] {
                    Some(e) => {
                        let n = e.len();
                        for (l, w) in &set {
                            e.entry(*l).or_insert(*w);
                        }
                        e.len() != n
                    }
                    slot @ None => {
                        *slot = Some(set.clone());
                        true
                    }
                };
                if changed && !work.contains(&si) {
                    work.push(si);
                }
            }
        }
        entry.into_iter().map(Option::unwrap_or_default).collect()
    }

    /// The rack `l` points into, as the local first holding it,
    /// when that local owns the rack: copies of a rack local lead back to
    /// one root. `None` when `l` didn't come from an `insert` or a lookup
    /// like `corresponding` here, or the
    /// rack was reached inside a container or a field, which other racks
    /// can be the same storage as.
    pub(super) fn rack_of(&self, l: LocalId) -> Option<LocalId> {
        let rack = self.inserted_into(l)?;
        (self.home(rack) == rack).then_some(rack)
    }

    /// The local whose value holds the rack `l` was inserted into: the rack
    /// local itself, or the container or struct it was reached inside.
    pub(super) fn rack_home(&self, l: LocalId) -> Option<LocalId> {
        Some(self.home(self.inserted_into(l)?))
    }

    /// Was a value that `may_be_rack` says may hold a rack moved into `l`
    /// (`rs.push(r)`, `Slot.Full(r)`)?
    pub(super) fn holds_moved(&self, l: LocalId, may_be_rack: &dyn Fn(LocalId) -> bool) -> bool {
        self.kept_in.iter().any(|(&v, &h)| h == l && may_be_rack(v))
    }

    /// Was a rack moved into `l`, directly or through holders moved or
    /// copied into it (`v.push(r)` then `b = Bag(racks: v)`)?
    pub(super) fn keeps_rack(&self, l: LocalId, is_rack: &dyn Fn(LocalId) -> bool) -> bool {
        let copies: Vec<(LocalId, LocalId)> = self
            .frame
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) } => Some((self.root(*u), self.root(*dst))),
                _ => None,
            })
            .collect();
        let mut todo = vec![l];
        let mut seen = HashSet::new();
        while let Some(h) = todo.pop() {
            if !seen.insert(h) {
                continue;
            }
            let kept = self.kept_in.iter().map(|(&v, &into)| (v, into));
            for (v, into) in kept.chain(copies.iter().copied()) {
                if into == h && v != h {
                    if is_rack(v) {
                        return true;
                    }
                    todo.push(v);
                }
            }
        }
        false
    }

    /// The rack local `l` points into: the one its node was inserted into,
    /// or the one a lookup like `corresponding` found it in.
    pub(super) fn inserted_into(&self, l: LocalId) -> Option<LocalId> {
        if let Some(o) = self.origin(l) {
            return Some(self.root((*self.placed.get(&o)?)?));
        }
        let mut l = l;
        for _ in 0..16 {
            if let Some(&rack) = self.found.get(&l) {
                return Some(self.root(rack));
            }
            l = *self.frame.copied_from.get(&l)?;
        }
        None
    }

    fn home(&self, rack: LocalId) -> LocalId {
        let frame = self.frame;
        let at = frame.containers.get(&rack).map_or_else(|| frame.place(rack).root, |r| r.root);
        let mut h = self.root(at);
        for _ in 0..16 {
            match self.kept_in.get(&h) {
                Some(&next) if next != h => h = next,
                _ => break,
            }
        }
        h
    }

    /// Does the rack `rack` (a root, as `rack_of` gives) provably stay in
    /// this body? Only when every use of it, or of a copy of it, borrows it
    /// as a method's receiver (`world.insert(..)`, `world.snapshot()`), is
    /// copied to a name `root` follows, or drops it. Any other use may move
    /// it somewhere this body doesn't follow: `w2 = world` on a `mut`, an
    /// `if` or `match` that yields it, a call that returns it. Such a rack
    /// may be the one that left, so its links can't be vouched for.
    pub(super) fn stays_home(&self, rack: LocalId) -> bool {
        self.stays(rack, false)
    }

    /// Like `stays_home`, but moving the whole value on (`w = v`,
    /// `v = grow(v)` with `grow` taking it) counts as staying: nothing
    /// left it piecemeal while it held what it held.
    pub(super) fn stays_whole(&self, rack: LocalId) -> bool {
        self.stays(rack, true)
    }

    /// Like `stays_home`, but moving it into a variable or local value this
    /// body keeps home counts as staying, even one written over later
    /// (`mut old = p.r` then `old = Vec.new()`). Whether it dies in the body, not whether
    /// it is still alive: the write over `old` frees it.
    pub(super) fn dies_here(&self, rack: LocalId) -> bool {
        self.stays_within(rack, false, Some(0))
    }

    fn stays(&self, rack: LocalId, whole: bool) -> bool {
        self.stays_within(rack, whole, None)
    }

    fn stays_within(&self, rack: LocalId, whole: bool, follow: Option<u32>) -> bool {
        let func = self.frame.func;
        // The address a `mutate` argument is passed by (`&world`) counts as
        // the rack: its uses are checked like the rack's own.
        let lent: HashSet<LocalId> = func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(u) } if self.names(*u, rack) => Some(*dst),
                _ => None,
            })
            .collect();
        let ours = |u: LocalId| self.names(u, rack) || lent.contains(&u);
        let stmt_ok = |stmt: &crate::MirStmt| match &stmt.kind {
            MirStmtKind::Drop { .. } | MirStmtKind::ScopeEnd { .. } => true,
            MirStmtKind::ZeroAggregate { .. } => true,
            // Written into: a value stored into a holder stays in it.
            // Stored into a local value (`Holder(v: old)`): `dies_here`
            // follows it there.
            MirStmtKind::Store { addr, value, .. } => {
                ours(*addr) && uses::operand_local(value).is_none_or(|v| !ours(v))
                    || follow.is_some_and(|depth| {
                        let holder = self.frame.place(*addr).root;
                        depth < 4
                            && !ours(holder)
                            && !func.params.iter().any(|p| p.id == holder)
                            && self.stays_within(holder, whole, Some(depth + 1))
                    })
            }
            MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(_) } => lent.contains(dst),
            // Which variant it is (`x?` on a popped `Rack<T>?`) moves nothing.
            MirStmtKind::Assign { rvalue: MirRValue::EnumTag { .. }, .. } => true,
            // Into a parameter it goes back to the caller.
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) } => {
                whole
                    || self.frame.copied_from.get(dst) == Some(u)
                    || follow.is_some_and(|depth| {
                        depth < 4
                            && !ours(*dst)
                            && !func.params.iter().any(|p| p.id == *dst)
                            && self.stays_within(*dst, whole, Some(depth + 1))
                    })
            }
            // A part read out of a value that holds racks (`h.r.len()`)
            // leaves it home when the part does.
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(b), .. } } if ours(*b) => {
                func.local_ty(*dst).is_some_and(|t| t.is_plain_scalar() || t.as_link().is_some())
                    || self.root(*dst) != rack && self.stays_home(self.root(*dst))
            }
            // Captured by reference (`|| w2.len()`): the closure works on
            // the variable in place, like a `mutate` lend. One that writes a
            // value over it (`|| { w2 = Rack.new() }`) frees the rack.
            MirStmtKind::ClosureCreate { dst, captures, .. } => captures.iter().all(|c| {
                if ours(c.local_id) {
                    c.by_ref && !self.closure_writes(*dst, c.local_id)
                } else {
                    func.local_ty(c.local_id).is_some_and(|t| self.edges.rack_free(t))
                }
            }),
            MirStmtKind::Call { dst, func: f, args, .. } => {
                let arg = |i: usize| args.get(i).and_then(uses::operand_local);
                let theirs = |i: usize| arg(i).is_none_or(|u| !ours(u));
                // Taken out of it (`v.remove(0)`): a rack it held may be
                // what comes back, and then lives on under the result. A
                // result nothing reads (what `m.insert(k, r)` displaces) is
                // released where it is made, so nothing leaves.
                let rack_free = |u: LocalId| func.local_ty(u).is_some_and(|t| self.edges.rack_free(t));
                if f.moves_out() && !theirs(0) && !dst.is_none_or(rack_free) && !dst.is_some_and(|d| self.only_released(d)) {
                    return false;
                }
                if f.borrows_receiver() && (1..args.len()).all(theirs) {
                    return true;
                }
                let taken = |i: usize| self.modes.of(f).and_then(|m| m.get(i)) == Some(&ParamMode::Take);
                if whole && f.shape.is_none() && (0..args.len()).all(|i| theirs(i) || taken(i)) {
                    return true;
                }
                // Lent to a function that keeps none of what it is handed
                // (#2391). A read-only lend can't send the rack anywhere. A
                // `mutate` one can swap it with another rack the call can
                // reach, so it stays home only when nothing else handed over,
                // and nothing handed back, can hold one.
                let known = f.shape.is_some() || self.modes.of(f).is_some();
                let plain = |j: usize| arg(j).is_none_or(rack_free);
                let back_plain = dst.is_none_or(rack_free);
                known
                    && (0..args.len()).all(|i| {
                        theirs(i)
                            || !keeps_arg(self.modes, f, i)
                                && (self.modes.of(f).and_then(|m| m.get(i)) == Some(&ParamMode::Borrow)
                                    || back_plain && (0..args.len()).all(|j| j == i || plain(j)))
                    })
            }
            _ => false,
        };
        func.blocks.iter().all(|b| {
            b.statements.iter().all(|s| stmt_ok(s) || !uses::stmt_uses(s).into_iter().any(ours))
                && !uses::terminator_uses(&b.terminator).into_iter().any(ours)
        })
    }

    /// Is `l` never read, only released (`scope_end`, `discard`)?
    pub(super) fn only_released(&self, l: LocalId) -> bool {
        let func = self.frame.func;
        func.blocks.iter().all(|b| {
            b.statements.iter().all(|s| {
                matches!(s.kind, MirStmtKind::Drop { .. } | MirStmtKind::ScopeEnd { .. }) || !uses::stmt_uses(s).contains(&l)
            }) && !uses::terminator_uses(&b.terminator).contains(&l)
        })
    }

    /// The racks written into the value `holder` (a root), when every write
    /// into it is a field store and each rack stored is a local traced to
    /// its root. None when anything else could have put a rack there.
    pub(super) fn filled_with(&self, holder: LocalId) -> Option<Vec<LocalId>> {
        let func = self.frame.func;
        let mut racks = Vec::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if uses::stmt_def(stmt).is_some_and(|d| d == holder) {
                return None;
            }
            let MirStmtKind::Store { addr, value, .. } = &stmt.kind else { continue };
            if self.root(*addr) != holder {
                continue;
            }
            let Some(v) = uses::operand_local(value) else { continue };
            match func.local_ty(v) {
                Some(t) if self.edges.rack_free(t) => {}
                Some(MirType::Container(crate::ContainerKind::Rack(_))) => racks.push(self.root(v)),
                _ => return None,
            }
        }
        for v in self.put_into(holder)? {
            match func.local_ty(v) {
                Some(MirType::Container(crate::ContainerKind::Rack(_))) => racks.push(self.root(v)),
                _ => return None,
            }
        }
        Some(racks)
    }

    /// What calls handed `target` (a root), or its address, other than to
    /// read may have put into it: `put(mutate p, r)` can store `r` in `p`,
    /// `swap(mutate w, r)` can make `w` be `r`. Values that hold no rack
    /// are left out. None when a callee's modes aren't known.
    fn put_into(&self, target: LocalId) -> Option<Vec<LocalId>> {
        let func = self.frame.func;
        let lent: HashSet<LocalId> = func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(u) } if self.root(*u) == target => Some(*dst),
                _ => None,
            })
            .collect();
        let ours = |u: LocalId| self.root(u) == target || lent.contains(&u);
        let mut out = Vec::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { continue };
            let arg = |j: usize| args.get(j).and_then(uses::operand_local);
            let Some(i) = (0..args.len()).find(|&j| arg(j).is_some_and(ours)) else { continue };
            // Whether the call can keep argument `j`, in `target` or elsewhere.
            let keeps = |j: usize| match f.shape {
                // A shaped call fills only its own receiver.
                Some(_) => i == 0 && f.borrows_receiver() && f.gives(j),
                None => self.modes.of(f).and_then(|m| m.get(j)) != Some(&ParamMode::Borrow),
            };
            if f.shape.is_none() && self.modes.of(f).is_none() {
                return None;
            }
            if f.shape.is_none() && !keeps(i) {
                continue;
            }
            for j in (0..args.len()).filter(|&j| j != i) {
                let Some(u) = arg(j) else { continue };
                if !ours(u) && keeps(j) && !func.local_ty(u).is_some_and(|t| self.edges.rack_free(t)) {
                    out.push(u);
                }
            }
        }
        Some(out)
    }

    /// The racks whose nodes the rack `rack` (a root) can hold, when each
    /// was made in this body from calls that handed over no rack this body
    /// had before (`build(2)`, `world.snapshot()`), or only such racks
    /// (`w = pass(Rack.new())`). Then the only links into it are those
    /// inserted into or read out of one of these. None when a rack from
    /// elsewhere may have gone in. A call that returns a rack inside
    /// something else (`(Rack<T>, Link<T>)`) may hand back links into it
    /// beside it, so only a bare rack result counts.
    pub(super) fn sources(&self, rack: LocalId) -> Option<Vec<LocalId>> {
        let func = self.frame.func;
        let stmts = || func.blocks.iter().flat_map(|b| &b.statements);
        let is_rack = |u: LocalId| matches!(func.local_ty(u), Some(MirType::Container(crate::ContainerKind::Rack(_))));
        let mut out = Vec::new();
        let mut todo = vec![rack];
        while let Some(r) = todo.pop() {
            if out.contains(&r) {
                continue;
            }
            out.push(r);
            if func.params.iter().any(|p| p.id == r) {
                return None;
            }
            // What a value handed to the call that makes `r` adds to it.
            let mut handed = |u: LocalId| -> Option<()> {
                if is_rack(u) {
                    todo.push(self.root(u));
                } else if func.local_ty(u).is_some_and(|t| self.edges.holds_rack(t)) {
                    let root = self.root(u);
                    todo.push(root);
                    todo.extend(self.filled_with(root)?);
                } else {
                    return None;
                }
                Some(())
            };
            let mut made = false;
            for s in stmts() {
                match &s.kind {
                    MirStmtKind::Call { dst: Some(d), func: f, args, .. } if *d == r => {
                        made = true;
                        for (i, a) in args.iter().enumerate() {
                            let Some(u) = uses::operand_local(a) else { continue };
                            if func.local_ty(u).is_some_and(|t| self.edges.rack_free(t)) {
                                continue;
                            }
                            // A borrowed receiver hands nothing over unless
                            // the call takes an element out of it (`v.remove(0)`).
                            let borrowed = match f.shape {
                                Some(_) => i == 0 && f.borrows_receiver() && !f.moves_out() && !f.returns_a_view(),
                                None => self.modes.of(f).and_then(|m| m.get(i)) == Some(&ParamMode::Borrow),
                            };
                            if !borrowed {
                                handed(u)?;
                            }
                        }
                    }
                    _ if uses::stmt_def(s) == Some(r) => return None,
                    MirStmtKind::Store { addr, value, .. } if self.root(self.frame.place(*addr).root) == r => {
                        handed(uses::operand_local(value)?)?;
                    }
                    _ => {}
                }
            }
            if !made {
                return None;
            }
            for u in self.put_into(r)? {
                handed(u)?;
            }
        }
        Some(out)
    }

    /// The locals whose value may come out of the rack `rack` (a root):
    /// anything computed from it, and what such a value was stored into or
    /// written through.
    pub(super) fn read_out_of(&self, rack: LocalId) -> HashSet<LocalId> {
        let func = self.frame.func;
        let refs: HashMap<LocalId, LocalId> = func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(u) } => Some((*dst, self.root(*u))),
                _ => None,
            })
            .collect();
        let mut out: HashSet<LocalId> = HashSet::from([rack]);
        loop {
            let before = out.len();
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                let used = uses::stmt_uses(stmt);
                if !used.iter().any(|u| out.contains(u) || out.contains(&self.root(*u))) {
                    continue;
                }
                if let Some(d) = uses::stmt_def(stmt) {
                    out.insert(d);
                }
                if let MirStmtKind::Store { addr, .. } = &stmt.kind {
                    out.insert(self.root(self.frame.place(*addr).root));
                }
                // Written through a `mutate` argument.
                for u in used {
                    if let Some(&r) = refs.get(&u) {
                        out.insert(r);
                    }
                }
            }
            if out.len() == before {
                return out;
            }
        }
    }

    /// Does the rack link `l` points into provably stay where it is for the
    /// whole body? A traced rack local does when it stays home. A rack read
    /// out of a parameter the caller keeps (`mutate world: Rack<T>`, read as
    /// `_3 = world.0`) does when the body never writes that slot and every
    /// copy read out of it stays home: then it can't be a rack this body
    /// frees or gives away.
    pub(super) fn stays_put(&self, l: LocalId) -> bool {
        if let Some(r) = self.rack_of(l) {
            return self.stays_home(r);
        }
        let Some(slot) = self.rack_home(l) else { return false };
        let func = self.frame.func;
        let Some(i) = func.params.iter().position(|p| p.id == slot) else { return false };
        match func.param_modes.get(i) {
            Some(ParamMode::Borrow) => return true,
            Some(ParamMode::Mutate) => {}
            _ => return false,
        }
        let read_out = |stmt: &crate::MirStmt| match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(b), .. } } if *b == slot => {
                Some(*dst)
            }
            _ => None,
        };
        func.blocks.iter().all(|b| {
            b.statements.iter().all(|s| {
                !uses::stmt_uses(s).contains(&slot) || read_out(s).is_some_and(|d| self.stays_home(self.root(d)))
            }) && !uses::terminator_uses(&b.terminator).contains(&slot)
        })
    }

    /// Was the rack `rack` (a root) made here from nothing (`Rack.new()`),
    /// with nothing moved into it, and does it stay here? Then its storage
    /// is reached through it alone and holds only nodes inserted into it
    /// here: freeing it frees no node of another rack (#2388).
    pub(super) fn fresh(&self, rack: LocalId) -> bool {
        let frame = self.frame;
        let stmts = || frame.func.blocks.iter().flat_map(|b| &b.statements);
        let new_call = |s: &crate::MirStmt| matches!(&s.kind, MirStmtKind::Call { args, .. } if args.is_empty());
        // Written only by a call taking nothing, or a copy of such a value.
        let made = |v: LocalId| {
            let v = self.root(v);
            let mut defs = stmts().filter(|s| uses::stmt_def(s) == Some(v)).peekable();
            defs.peek().is_some() && defs.all(new_call)
        };
        let into_rack = |s: &crate::MirStmt| match &s.kind {
            MirStmtKind::Store { addr, value, .. } if self.root(frame.place(*addr).root) == rack => {
                Some(uses::operand_local(value))
            }
            _ => None,
        };
        let mut written = false;
        let writes_ok = stmts().all(|s| match into_rack(s) {
            Some(value) => {
                written = true;
                value.is_some_and(made)
            }
            None if uses::stmt_def(s) == Some(rack) => {
                written = true;
                new_call(s)
            }
            None => true,
        });
        written
            && writes_ok
            && !self.kept_in.values().any(|&h| h == rack)
            && self.stays_home(rack)
    }

    /// The local `l` is a copy of through once-assigned copies only, not
    /// through a variable given several values: whether that variable's
    /// value stays this body's is judged at the variable (#2948).
    pub(super) fn own_root(&self, mut l: LocalId) -> LocalId {
        for _ in 0..16 {
            match self.frame.copied_from.get(&l) {
                Some(&from) => l = from,
                None => break,
            }
        }
        l
    }

    /// Does `u` go by `rack`'s value: followed back to it, or a copy of it
    /// through once-assigned copies? After `mut w = v`, `let t = w`,
    /// `w = Vec.new()`, `t` goes back to `v`, and is `w`'s copy too: a move
    /// of `t` moves what `w` held (#2948).
    fn names(&self, u: LocalId, rack: LocalId) -> bool {
        self.root(u) == rack || self.own_root(u) == rack
    }

    /// The local `l` is a copy of, followed back as far as it goes.
    pub(super) fn root(&self, mut l: LocalId) -> LocalId {
        for _ in 0..16 {
            match self.frame.copied_through.get(&l).or_else(|| self.frame.copied_from.get(&l)) {
                Some(&from) => l = from,
                None => break,
            }
        }
        l
    }

    /// May `a` and `b` name the same node?
    fn may_alias(&self, a: LocalId, b: LocalId) -> bool {
        match (self.origin(a), self.origin(b)) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
    }
}

/// A delete that can free the node a `with` block or `for mutate` loop
/// holds a place inside (mem.racks/RK1): `with a.items[0] as first {
/// r.delete(a) }` leaves `first` pointing into freed memory. Deleting a node
/// known to be another one is fine: nodes never move.
pub(super) fn held_nodes(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let links = Links::of(frame, modes, &program.edges, &program.capture_writes, &program.rack_flow, &program.fresh_links);
    let index: HashMap<crate::BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
    let mut found = Vec::new();
    // A plain `for` copies each item out; only `with` and `for mutate` keep
    // a place inside the node.
    for hold in func.holds.iter().filter(|h| h.form != crate::HoldForm::For) {
        // The held element can be an entry a delete removes wherever its
        // container lives, a node's field included: "nodes never move" keeps
        // the node in place, not the entries of a vector inside it.
        if let Some(f) = held_entry_removed(frame, program, hold, &index) {
            found.push(f);
            continue;
        }
        let node = frame.place(hold.source).root;
        if !is_link(node) {
            continue;
        }
        for &(b, i) in &hold.body {
            let Some(stmt) = index.get(&b).and_then(|&bi| func.blocks[bi].statements.get(i)) else { continue };
            let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { continue };
            let arg = |i: usize| args.get(i).and_then(uses::operand_local);
            let clears = f.nodes_gone.is_some()
                || f.effects().empties
                    && arg(0).is_some_and(|r| matches!(func.local_ty(r), Some(MirType::Container(ContainerKind::Rack(_)))));
            let deletes = f.effects().shrinks
                && (0..args.len()).any(|i| arg(i).is_some_and(|l| is_link(l) && keeps_arg(modes, f, i) && links.may_alias(l, node)));
            let forwards = f
                .func_id()
                .and_then(|id| program.deleting.get(&id))
                .is_some_and(|d| d.iter().enumerate().any(|(i, &del)| del && arg(i).is_some()));
            if clears || deletes || forwards {
                found.push(Finding::HeldNodeDeleted {
                    collection: hold.collection.clone(),
                    link: frame.name_of(node).unwrap_or_else(|| "the link".to_string()),
                    holder_span: hold.at,
                    in_loop: hold.form == crate::HoldForm::ForMutate,
                    at: stmt.span,
                });
                break;
            }
        }
    }
    found
}

/// A delete inside a `with` or `for mutate` that can remove the entry the block
/// holds. An entry that is a link, or holds a plain `Link<T>`, has no `none` to
/// take, so the delete removes it (mem.racks/RK15) and the entries after it
/// shift under the binding. Any delete into a rack of those nodes can be it:
/// which entries name the node isn't known here.
fn held_entry_removed(
    frame: &Frame,
    program: &Program,
    hold: &crate::Hold,
    index: &HashMap<crate::BlockId, usize>,
) -> Option<Finding> {
    // Each name a tuple pattern binds is a part of the entry, and any of
    // them can make the entry one a delete removes.
    hold.bindings.iter().find_map(|(binding, name)| binding_removed(frame, program, hold, index, *binding, name))
}

fn binding_removed(
    frame: &Frame,
    program: &Program,
    hold: &crate::Hold,
    index: &HashMap<crate::BlockId, usize>,
    binding: LocalId,
    name: &str,
) -> Option<Finding> {
    let func = frame.func;
    let binding = &binding;
    let ty = func.local_ty(*binding)?;
    let mut nodes = program.edges.required_links(ty);
    if let Some(n) = ty.as_link() {
        nodes.push(n);
    }
    if nodes.is_empty() {
        return None;
    }
    let of_nodes = |l: LocalId| func.local_ty(l).and_then(|t| t.as_link()).is_some_and(|n| nodes.contains(&n));
    let rack_of_nodes = |l: LocalId| match func.local_ty(l) {
        Some(MirType::Container(ContainerKind::Rack(n))) => n.is_none_or(|n| nodes.contains(&n)),
        _ => false,
    };
    for &(b, i) in &hold.body {
        let Some(stmt) = index.get(&b).and_then(|&bi| func.blocks[bi].statements.get(i)) else { continue };
        let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { continue };
        let arg = |i: usize| args.get(i).and_then(uses::operand_local);
        let clears = f.nodes_gone.is_some() || f.effects().empties && arg(0).is_some_and(rack_of_nodes);
        let deletes = f.effects().shrinks && (0..args.len()).any(|i| arg(i).is_some_and(of_nodes));
        let forwards = f
            .func_id()
            .and_then(|id| program.deleting.get(&id))
            .is_some_and(|d| d.iter().enumerate().any(|(i, &del)| del && arg(i).is_some()));
        if clears || deletes || forwards {
            return Some(Finding::HeldEntryRemoved {
                collection: hold.collection.clone(),
                binding: Some(name.to_string()),
                holder_span: hold.at,
                holder: if hold.form == crate::HoldForm::ForMutate { EntryHolder::ForMutate } else { EntryHolder::With },
                at: stmt.span,
            });
        }
    }
    None
}

/// A call given a container entry as `mutate v[i]` and, beside it, a rack
/// it may delete from, or a link it deletes. The delete can remove that very
/// entry (mem.racks/RK15) while the call writes to it, so the call is
/// refused where it is made (mem.racks/RK5). Routes this can't see (a
/// closure, a rack behind a `Shared`) still meet the runtime's borrow guard.
pub(super) fn lent_entries_removed(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    if func.lent_entries.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { continue };
            let arg = |i: usize| args.get(i).and_then(uses::operand_local);
            for lent in &func.lent_entries {
                let Some(i) = (0..args.len()).find(|&i| arg(i) == Some(lent.arg)) else { continue };
                let mut nodes = program.edges.required_links(&lent.entry);
                if let Some(n) = lent.entry.as_link() {
                    nodes.push(n);
                }
                if nodes.is_empty() {
                    continue;
                }
                let racks_of_nodes = |l: LocalId| {
                    let root = frame.place(l).root;
                    func.local_ty(root).is_some_and(|t| {
                        program.edges.rack_nodes(t).iter().any(|n| n.is_none_or(|n| nodes.contains(&n)))
                    })
                };
                let of_nodes = |l: LocalId| func.local_ty(l).and_then(|t| t.as_link()).is_some_and(|n| nodes.contains(&n));
                let others = (0..args.len()).filter(|&j| j != i);
                let removes = match f.shape {
                    Some(shape) => {
                        f.nodes_gone.is_some()
                            || shape.effects().empties && arg(0).is_some_and(racks_of_nodes)
                            || shape.effects().shrinks && others.clone().any(|j| arg(j).is_some_and(of_nodes))
                    }
                    None => {
                        let writes = |j: usize| {
                            modes.of(f).and_then(|m| m.get(j)).is_some_and(|m| *m != ParamMode::Borrow)
                        };
                        let deleting = |j: usize| f.func_id().and_then(|id| program.deleting.get(&id)).is_some_and(|d| d.get(j) == Some(&true));
                        others.clone().any(|j| {
                            arg(j).is_some_and(|l| writes(j) && racks_of_nodes(l) || deleting(j) && of_nodes(l))
                        })
                    }
                };
                if removes {
                    found.push(Finding::HeldEntryRemoved {
                        collection: lent.collection.clone(),
                        binding: None,
                        holder_span: lent.at,
                        holder: EntryHolder::Call,
                        at: stmt.span,
                    });
                    break;
                }
            }
        }
    }
    found
}
