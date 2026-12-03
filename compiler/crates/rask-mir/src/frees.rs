// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The one pass that places every free.
//!
//! An owned value is dropped where its scope ends unless it moved, with a drop
//! flag where it moved on some paths only. What counts as a move is read off
//! the declarations, never guessed from a body: a call's `shape` for the
//! stdlib, the callee's `param_modes` for the program's own functions, a
//! closure call's `modes`. What dropping a value does is its layout's
//! business: every release here is one `Drop`, and codegen walks the type.
//!
//! Two kinds of owning value:
//!
//! - **Move-only** (a `Vec`, a struct over 16 bytes, anything holding a
//!   container or a block). `dst = src` is the same value under a second
//!   name; giving it to a `take` parameter, storing it, returning it hands it
//!   over.
//! - **Copy and refcounted** (a `string`, a small struct of strings). Every
//!   name holds a reference of its own: a copy is retained where it is made,
//!   and a hand-over gives the callee a fresh reference, so the name is still
//!   the frame's to drop. Pairs that cancel are for an elision pass to find.
//!
//! Where a fact is missing, the value is handed over: a leak is a counted
//! failure, a double free a crash. Still missing in this slice: closures and
//! `any` boxes themselves (they leak), and `mutate` parameters, which stay the
//! caller's.
//!
//! Runs only with `RASK_OLD_FREES=off`, until the per-kind passes are gone.

use std::collections::{BTreeSet, HashMap, HashSet};

use rask_ast::ty::ParamMode;

use crate::analysis::ownership::{self, Event, Facts, Placement, Release};
use crate::analysis::uses;
use crate::{
    BlockId, CopyLayouts, FieldTypes, FunctionRef, LocalId, MirFunction, MirOperand, MirRValue, MirStmt,
    MirStmtKind, MirTerminatorKind, MirType,
};

/// Everything a frame needs to know about the rest of the program.
struct Program<'a> {
    fields: &'a FieldTypes,
    copy: &'a CopyLayouts,
    /// Each function's declared parameter modes, by name.
    modes: HashMap<String, Vec<ParamMode>>,
    vtables: &'a crate::vtable_layout::VtableBodies,
    /// Which bodies a call through a function value may reach.
    targets: crate::closure_targets::ClosureTargets,
    reach: crate::closure_reach::ClosureReach,
    kept: HashMap<String, Vec<bool>>,
}

pub fn insert_frees(
    fns: &mut [MirFunction],
    fields: &FieldTypes,
    copy: &CopyLayouts,
    vtables: &crate::vtable_layout::VtableBodies,
) {
    // A `for` body over a sequence takes its item when it keeps it (SEQ47);
    // which ones do is read off the bodies before anything asks.
    crate::container_drop::settle_loop_item_modes(fns);
    let modes = fns.iter().map(|f| (f.name.clone(), f.param_modes.clone())).collect();
    let targets = crate::closure_targets::ClosureTargets::build(fns);
    let reach = crate::closure_reach::ClosureReach::build(fns);
    let kept = crate::container_drop::params_a_callee_keeps(fns);
    let program = Program { fields, copy, modes, vtables, targets, reach, kept };
    for func in fns.iter_mut() {
        if func.blocks.is_empty() {
            continue;
        }
        insert_for_function(func, &program);
    }
}

/// Does a value of this type own anything a drop would release?
pub fn owns(ty: &MirType, fields: &FieldTypes) -> bool {
    owns_at(ty, fields, 0)
}

fn owns_at(ty: &MirType, fields: &FieldTypes, depth: u32) -> bool {
    // Deeper than any real nesting; a recursive type goes through a `Heap`.
    if depth > 32 {
        return false;
    }
    match ty {
        MirType::Buffer
        | MirType::Container(_)
        | MirType::Heap(_)
        | MirType::InterfaceObject { .. }
        | MirType::FuncPtr(_) => true,
        MirType::Option(inner) => owns_at(inner, fields, depth + 1),
        MirType::Result { ok, err } => owns_at(ok, fields, depth + 1) || owns_at(err, fields, depth + 1),
        MirType::Union(parts) | MirType::Tuple(parts) => parts.iter().any(|p| owns_at(p, fields, depth + 1)),
        MirType::Array { elem, .. } => owns_at(elem, fields, depth + 1),
        MirType::Struct(id) => fields.struct_fields(id.id).iter().any(|f| owns_at(f, fields, depth + 1)),
        MirType::Enum(id) => fields
            .variants
            .get(id.id as usize)
            .is_some_and(|vs| vs.iter().flatten().any(|f| owns_at(f, fields, depth + 1))),
        _ => false,
    }
}

/// How the frame holds a name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// One owner; copies name the same value.
    Moves,
    /// Each name holds references of its own.
    Counted,
    /// A closure or a box: not released yet, but what it reaches into stays
    /// needed while it is.
    Holder,
}

struct Frame<'a> {
    kinds: HashMap<LocalId, Kind>,
    ty_of: HashMap<LocalId, MirType>,
    program: &'a Program<'a>,
}

impl Frame<'_> {
    fn kind(&self, l: &LocalId) -> Option<Kind> {
        self.kinds.get(l).copied()
    }
    fn tracked(&self, l: &LocalId) -> bool {
        matches!(self.kind(l), Some(Kind::Moves | Kind::Counted))
    }
    fn counted(&self, l: &LocalId) -> bool {
        self.kind(l) == Some(Kind::Counted)
    }
    fn named(&self, l: &LocalId) -> bool {
        self.kinds.contains_key(l)
    }

    /// The modes of a call's arguments, receiver first, where the
    /// declaration says them.
    fn gives(&self, fref: &FunctionRef, i: usize) -> bool {
        if fref.shape.is_some() {
            if i == 0 && fref.consumes_receiver() {
                return true;
            }
            if i == 0 && fref.borrows_receiver() {
                return false;
            }
            return fref.gives(i);
        }
        match self.program.modes.get(&fref.name) {
            Some(modes) if !modes.is_empty() => modes.get(i) == Some(&ParamMode::Take),
            // A body MIR made for itself with no declaration: whatever it
            // does with an argument isn't written anywhere.
            Some(_) => true,
            // The C runtime, called by symbol: it borrows.
            None => false,
        }
    }

    /// Whether a program function's argument `i` is `mutate`.
    fn mutates(&self, fref: &FunctionRef, i: usize) -> bool {
        fref.shape.is_none()
            && self.program.modes.get(&fref.name).is_some_and(|m| m.get(i) == Some(&ParamMode::Mutate))
    }

    /// Whether an interface call's argument `i` (not counting `self`) goes to
    /// the method: when every body the slot can land in takes it.
    fn interface_gives(&self, object: &LocalId, method: &str, i: usize) -> bool {
        let Some(MirType::InterfaceObject { interface_name }) = self.ty_of.get(object) else { return true };
        let Some(bodies) = self.program.vtables.bodies(interface_name, method) else { return true };
        bodies.iter().any(|b| match self.program.modes.get(b) {
            Some(modes) if !modes.is_empty() => modes.get(i + 1) == Some(&ParamMode::Take),
            _ => true,
        })
    }
}

fn retain(local: LocalId, span: crate::Span) -> MirStmt {
    MirStmt::new(MirStmtKind::RcIncContents { local, for_hand_off: false }, span)
}

fn insert_for_function(func: &mut MirFunction, program: &Program) {
    let name = func.name.clone();
    let ty_of: HashMap<LocalId, MirType> =
        func.locals.iter().chain(func.params.iter()).map(|l| (l.id, l.ty.clone())).collect();
    let mut kinds: HashMap<LocalId, Kind> = HashMap::new();
    for (id, ty) in &ty_of {
        if matches!(ty, MirType::FuncPtr(_) | MirType::InterfaceObject { .. }) {
            kinds.insert(*id, Kind::Holder);
        } else if owns(ty, program.fields) {
            kinds.insert(*id, if program.copy.is_copy(ty) { Kind::Counted } else { Kind::Moves });
        }
    }
    if !kinds.values().any(|k| *k != Kind::Holder) {
        return;
    }
    let frame = Frame { kinds, ty_of, program };
    // Variables a closure reaches by address live in a stack cell
    // (`addr_taken`): the local holds the cell, a load out of it is the value
    // and a store into it a new one. A drop releases what the cell holds.
    let cells: HashSet<LocalId> =
        crate::transform::addr_taken::analyze(func).owned.into_iter().filter(|c| frame.named(c)).collect();
    let cell_store = |stmt: &MirStmt| match &stmt.kind {
        MirStmtKind::Store { addr, offset: 0, value, .. } if cells.contains(addr) => Some((*addr, value.clone())),
        _ => None,
    };

    // Parameters: a `take` one is the frame's; a plain one the caller's. A
    // move-only `mutate` one is the caller's slot, held by the frame for the
    // call: it may move the value out and put another in (`b = eat(b)`), and
    // whatever is there at a `return` goes back to the caller.
    let mut owned_params = Vec::new();
    let mut foreign = Vec::new();
    let mut slots = Vec::new();
    for (i, p) in func.params.iter().enumerate() {
        if !frame.tracked(&p.id) {
            continue;
        }
        match func.param_modes.get(i) {
            Some(ParamMode::Take) if !func.is_extern_c => owned_params.push(p.id),
            Some(ParamMode::Mutate) if frame.kind(&p.id) == Some(Kind::Moves) => {
                owned_params.push(p.id);
                slots.push(p.id);
            }
            _ => foreign.push(p.id),
        }
    }

    // Field reads that move a container or a block out of a struct, with
    // where it sat, so a hand-over empties the slot (`Plan::moved_out`).
    let mut parts: HashMap<LocalId, (LocalId, u32)> = HashMap::new();
    // Addresses taken of a tracked name: a call given one may write a new
    // value into the slot.
    let mut ref_of: HashMap<LocalId, LocalId> = HashMap::new();

    // Rebuild each block with the retains a counted value needs, and the
    // events of each statement alongside.
    let mut all_events: Vec<Vec<Vec<Event>>> = Vec::new();
    for block in func.blocks.iter_mut() {
        let old = std::mem::take(&mut block.statements);
        let mut stmts: Vec<MirStmt> = Vec::with_capacity(old.len());
        let mut events: Vec<Vec<Event>> = Vec::with_capacity(old.len());
        for (si, stmt) in old.iter().enumerate() {
            let span = stmt.span;
            let mut ev: Vec<Event> = Vec::new();
            let mut before: Vec<MirStmt> = Vec::new();
            let mut after: Vec<MirStmt> = Vec::new();
            // A value leaves for somewhere that keeps it. A counted one leaves
            // as a fresh reference and the name keeps its own.
            let give = |op: &MirOperand, ev: &mut Vec<Event>, before: &mut Vec<MirStmt>| {
                let Some(id) = uses::operand_local(op) else { return };
                match frame.kind(&id) {
                    Some(Kind::Counted) => before.push(retain(id, span)),
                    Some(Kind::Moves) => ev.push(Event::HandOver(id)),
                    _ => {}
                }
            };
            // A counted name bound to a value someone else holds: it takes a
            // reference of its own, unless lowering already gave it one.
            let lowering_retains = |dst: LocalId| {
                old[si + 1..]
                    .iter()
                    .take_while(|s| uses::stmt_def(s) != Some(dst))
                    .any(|s| matches!(s.kind, MirStmtKind::RcIncContents { local, for_hand_off: false } if local == dst))
            };
            let mut copied = |dst: LocalId, ev: &mut Vec<Event>, after: &mut Vec<MirStmt>| {
                ev.push(Event::Make(dst));
                if !lowering_retains(dst) {
                    after.push(retain(dst, span));
                }
            };
            match &stmt.kind {
                MirStmtKind::Phi { .. } => {}
                MirStmtKind::Assign { dst, rvalue } => match rvalue {
                    MirRValue::Use(MirOperand::Local(src)) => match frame.kind(dst) {
                        Some(Kind::Counted) => copied(*dst, &mut ev, &mut after),
                        Some(Kind::Moves) | Some(Kind::Holder) => {
                            if frame.kind(src) == frame.kind(dst) {
                                ev.push(Event::Alias { dst: *dst, src: *src });
                            } else {
                                ev.push(Event::Other(*dst));
                            }
                        }
                        None => {}
                    },
                    MirRValue::Field { base: MirOperand::Local(base), byte_offset, .. } => match frame.kind(dst) {
                        Some(Kind::Counted) => copied(*dst, &mut ev, &mut after),
                        Some(Kind::Moves) if frame.tracked(base) => {
                            ev.push(Event::Part { dst: *dst, base: *base });
                            let word = matches!(
                                frame.ty_of.get(dst),
                                Some(MirType::Container(_) | MirType::Heap(_))
                            );
                            if let (true, Some(at), Some(MirType::Struct(_))) =
                                (word, byte_offset, frame.ty_of.get(base))
                            {
                                parts.insert(*dst, (*base, *at));
                            }
                        }
                        Some(_) => ev.push(Event::Other(*dst)),
                        None => {}
                    },
                    MirRValue::Deref(MirOperand::Local(cell)) if cells.contains(cell) => match frame.kind(dst) {
                        Some(Kind::Counted) => copied(*dst, &mut ev, &mut after),
                        Some(k) if Some(k) == frame.kind(cell) => {
                            ev.push(Event::Alias { dst: *dst, src: *cell })
                        }
                        Some(_) => ev.push(Event::Other(*dst)),
                        None => {}
                    },
                    MirRValue::Deref(_) | MirRValue::ArrayIndex { .. } | MirRValue::Field { .. } => {
                        match frame.kind(dst) {
                            Some(Kind::Counted) => copied(*dst, &mut ev, &mut after),
                            Some(_) => ev.push(Event::Other(*dst)),
                            None => {}
                        }
                    }
                    MirRValue::Ref(src) => {
                        if frame.named(src) {
                            ref_of.insert(*dst, *src);
                        }
                    }
                    // An address into a slot: `base + offset` on a value held
                    // by address is where one of its fields sits.
                    MirRValue::BinaryOp { op: crate::BinOp::Add, left: MirOperand::Local(base), .. }
                        if frame.named(base)
                            && frame.ty_of.get(base).is_some_and(|t| t.passed_by_address()) =>
                    {
                        ref_of.insert(*dst, *base);
                    }
                    _ => {
                        if frame.named(dst) {
                            ev.push(Event::Other(*dst));
                        }
                    }
                },
                MirStmtKind::Call { dst, func: fref, args } => {
                    for (i, arg) in args.iter().enumerate() {
                        if frame.gives(fref, i) {
                            give(arg, &mut ev, &mut before);
                        } else if frame.mutates(fref, i) {
                            // An aggregate is passed by its address: the
                            // callee may move out of the slot and refill it.
                            if let Some(id) = uses::operand_local(arg).filter(|a| frame.tracked(a)) {
                                ev.push(Event::WriteThrough(id));
                            }
                        }
                    }
                    if let Some(d) = dst {
                        call_result(&frame, *d, fref, args, &mut ev, &mut copied, &mut after);
                    }
                }
                MirStmtKind::ClosureCall { dst, closure, args, .. } => {
                    for (i, arg) in args.iter().enumerate() {
                        // The bodies' modes, not the value's type: a `for`
                        // body is called through a lending `func(T) -> bool`
                        // and still takes an item the chain owns (SEQ47).
                        if crate::container_drop::closure_call_keeps_argument(
                            &program.targets,
                            &program.reach,
                            &program.kept,
                            &name,
                            *closure,
                            i,
                            args.len(),
                        ) {
                            give(arg, &mut ev, &mut before);
                        }
                    }
                    if let Some(d) = dst.filter(|d| frame.named(d)) {
                        ev.push(Event::Make(d));
                    }
                }
                MirStmtKind::InterfaceCall { dst, interface_object, method_name, args, .. } => {
                    for (i, arg) in args.iter().enumerate() {
                        if frame.interface_gives(interface_object, method_name, i) {
                            give(arg, &mut ev, &mut before);
                        }
                    }
                    if let Some(d) = dst.filter(|d| frame.named(d)) {
                        ev.push(Event::Make(d));
                    }
                }
                _ if cell_store(stmt).is_some() => {
                    let (cell, value) = cell_store(stmt).unwrap();
                    let src = uses::operand_local(&value).filter(|v| frame.kind(v) == frame.kind(&cell));
                    match (frame.kind(&cell), src) {
                        (Some(Kind::Counted), _) => {
                            give(&value, &mut ev, &mut before);
                            ev.push(Event::Make(cell));
                        }
                        (_, Some(v)) => ev.push(Event::Alias { dst: cell, src: v }),
                        _ => {
                            give(&value, &mut ev, &mut before);
                            ev.push(Event::Other(cell));
                        }
                    }
                }
                MirStmtKind::Store { value, .. } | MirStmtKind::ArrayStore { value, .. } => {
                    give(value, &mut ev, &mut before);
                }
                MirStmtKind::InterfaceBox { dst, value, owns_value, .. } => {
                    match uses::operand_local(value).filter(|v| frame.tracked(v)) {
                        Some(v) if !owns_value => ev.push(Event::View { dst: *dst, base: v }),
                        _ => {
                            give(value, &mut ev, &mut before);
                            ev.push(Event::Other(*dst));
                        }
                    }
                }
                MirStmtKind::ClosureCreate { dst, captures, .. } => {
                    let mut viewed = false;
                    for cap in captures {
                        if !frame.tracked(&cap.local_id) {
                            continue;
                        }
                        if cap.owns.is_some() && !cap.lent && !cap.by_ref {
                            give(&MirOperand::Local(cap.local_id), &mut ev, &mut before);
                        } else {
                            ev.push(Event::View { dst: *dst, base: cap.local_id });
                            viewed = true;
                        }
                    }
                    if !viewed {
                        ev.push(Event::Other(*dst));
                    }
                }
                MirStmtKind::EnsureHookRegister { captures, .. } => {
                    for cap in captures {
                        give(&MirOperand::Local(cap.local_id), &mut ev, &mut before);
                    }
                }
                MirStmtKind::ZeroAggregate { local } if frame.tracked(local) => ev.push(Event::Make(*local)),
                // Gone already: a `return` out of a loop body took it, or
                // something lowering emitted released it.
                MirStmtKind::MovedOut { local } | MirStmtKind::Drop { local } if frame.tracked(local) => {
                    ev.push(Event::HandOver(*local))
                }
                _ => {
                    if let Some(d) = uses::stmt_def(stmt).filter(|d| frame.named(d)) {
                        ev.push(Event::Other(d));
                    }
                }
            }
            // A call given the address of a tracked name may write a new
            // value there: the slot is the value from here on.
            if matches!(
                stmt.kind,
                MirStmtKind::Call { .. } | MirStmtKind::ClosureCall { .. } | MirStmtKind::InterfaceCall { .. }
            ) {
                let mut written: Vec<LocalId> =
                    ref_of.iter().filter(|(r, _)| uses::stmt_reads(stmt, **r)).map(|(_, s)| *s).collect();
                written.sort_by_key(|l| l.0);
                written.dedup();
                for slot in written.into_iter().filter(|s| frame.tracked(s)) {
                    ev.push(Event::WriteThrough(slot));
                }
            }
            for s in before {
                stmts.push(s);
                events.push(Vec::new());
            }
            stmts.push(stmt.clone());
            events.push(ev);
            for s in after {
                stmts.push(s);
                events.push(Vec::new());
            }
        }
        block.statements = stmts;
        all_events.push(events);
    }

    let mut names: BTreeSet<LocalId> = frame.kinds.keys().copied().collect();
    names.extend(ref_of.values().copied());
    let mut facts = Facts {
        names: names.clone(),
        events: all_events,
        terminator_events: Vec::new(),
        reads: Vec::new(),
        kills: Vec::new(),
        terminator_reads: Vec::new(),
        foreign,
        owned: owned_params,
        caller_slots: slots.clone(),
        moved_parts: parts.keys().copied().collect(),
    };
    for block in &func.blocks {
        let mut reads = Vec::with_capacity(block.statements.len());
        let mut kills = Vec::with_capacity(block.statements.len());
        for stmt in &block.statements {
            if matches!(stmt.kind, MirStmtKind::Phi { .. }) {
                reads.push(Vec::new());
                kills.push(Vec::new());
                continue;
            }
            if let Some((cell, value)) = cell_store(stmt) {
                // A whole write of the cell: what it held is dead before it.
                reads.push(uses::operand_local(&value).filter(|v| names.contains(v)).into_iter().collect());
                kills.push(vec![cell]);
                continue;
            }
            reads.push(names.iter().copied().filter(|n| uses::stmt_reads(stmt, *n)).collect());
            kills.push(uses::stmt_def(stmt).filter(|d| names.contains(d)).into_iter().collect());
        }
        facts.reads.push(reads);
        facts.kills.push(kills);
        let mut term = Vec::new();
        if let MirTerminatorKind::Return { value: Some(MirOperand::Local(id)) }
        | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(id)), .. } = &block.terminator.kind
        {
            if frame.tracked(id) {
                term.push(Event::HandOver(*id));
            }
        }
        if matches!(
            block.terminator.kind,
            MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. }
        ) {
            term.extend(slots.iter().map(|s| Event::HandOver(*s)));
        }
        facts.terminator_events.push(term);
        facts
            .terminator_reads
            .push(names.iter().copied().filter(|n| uses::terminator_reads(&block.terminator, *n)).collect());
    }

    let plan = ownership::plan(func, &facts, Placement::ScopeEnd);
    let drop_of = |local: LocalId| vec![MirStmt::dummy(MirStmtKind::Drop { local })];
    let guards = ownership::Guards::new(func, &plan);
    let (shifted, unwind_edges) =
        ownership::place_unwind(func, plan.unwind, &guards, &mut |_: &mut MirFunction, name: LocalId, _| {
            drop_of(name)
        });

    // A field handed on leaves its slot empty, so the struct's drop skips it.
    let mut clears: Vec<(usize, usize, Vec<MirStmt>)> = Vec::new();
    for (bi, si, name, holders, guard) in &plan.moved_out {
        let Some(&(root, offset)) = parts.get(name) else { continue };
        let mut copies: Vec<LocalId> =
            holders.iter().copied().filter(|h| frame.ty_of.get(h) == frame.ty_of.get(&root)).collect();
        if !copies.contains(&root) {
            copies.push(root);
        }
        let empty: Vec<MirStmt> = copies
            .into_iter()
            .map(|addr| {
                MirStmt::dummy(MirStmtKind::Store {
                    addr,
                    offset,
                    value: MirOperand::Constant(crate::MirConst::Int(0)),
                    store_size: 8,
                    field: None,
                })
            })
            .collect();
        clears.push((*bi, *si, guards.wrap(*guard, empty)));
    }

    let mut in_block: Vec<(usize, usize, LocalId, Option<usize>)> = Vec::new();
    let mut on_edges: Vec<(BlockId, BlockId, Vec<MirStmt>)> = Vec::new();
    for r in plan.releases {
        match r {
            Release::At { block, at, name, guard, .. } => in_block.push((block, at, name, guard)),
            Release::OnEdge { from, to, name, guard, .. } => on_edges.push((from, to, guards.wrap(guard, drop_of(name)))),
        }
    }
    in_block.sort_by_key(|(b, at, l, _)| (*b, *at, l.0));
    // Clears go ahead of a release at the same spot.
    let mut placed: Vec<(usize, usize, Vec<MirStmt>)> = clears;
    placed.extend(in_block.into_iter().map(|(block, at, name, guard)| (block, at, guards.wrap(guard, drop_of(name)))));
    shifted.insert_releases(func, placed);
    let flag_edges = guards.edges(func);
    ownership::insert_on_edges(
        func,
        ownership::merge_edges(ownership::merge_edges(unwind_edges, on_edges), flag_edges),
    );
    guards.finish(func);
}

/// What a call's result is to the frame: a value of its own, or a view into
/// the argument it points into.
fn call_result(
    frame: &Frame,
    dst: LocalId,
    fref: &FunctionRef,
    args: &[MirOperand],
    ev: &mut Vec<Event>,
    copied: &mut impl FnMut(LocalId, &mut Vec<Event>, &mut Vec<MirStmt>),
    after: &mut Vec<MirStmt>,
) {
    let Some(kind) = frame.kind(&dst) else { return };
    let viewed = fref
        .returns_a_view()
        .then(|| fref.viewed_argument().and_then(|i| args.get(i)).and_then(uses::operand_local))
        .flatten();
    match (kind, viewed) {
        (Kind::Counted, Some(_)) => copied(dst, ev, after),
        (_, Some(base)) if frame.named(&base) => ev.push(Event::View { dst, base }),
        (_, Some(_)) => ev.push(Event::Other(dst)),
        (_, None) if fref.returns_a_view() => ev.push(Event::Other(dst)),
        _ => ev.push(Event::Make(dst)),
    }
}
