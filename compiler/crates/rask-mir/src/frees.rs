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
//! failure, a double free a crash.

use std::collections::{BTreeSet, HashMap, HashSet};

use rask_ast::ty::ParamMode;

use crate::analysis::ownership::{self, Event, Facts, Release};
use crate::analysis::uses;
use crate::{
    BlockId, FuncId, CopyLayouts, FieldAccess, FieldTypes, FunctionRef, LocalId, MirBlock, MirFunction, MirOperand, MirRValue, MirStmt,
    MirStmtKind, MirTerminatorKind, MirType,
};

/// Everything a frame needs to know about the rest of the program.
struct Program<'a> {
    fields: &'a FieldTypes,
    copy: &'a CopyLayouts,
    /// Each function's declared parameter modes, by name.
    modes: HashMap<FuncId, Vec<ParamMode>>,
    vtables: &'a crate::vtable_layout::VtableBodies,
    /// Which bodies a call through a function value may reach.
    targets: crate::closure_targets::ClosureTargets,
    reach: crate::closure_reach::ClosureReach,
    kept: HashMap<FuncId, Vec<bool>>,
    /// The `mutate` parameters each body with code can write through: store
    /// to, or forward to a callee that does. One it only reads or indexes
    /// leaves the caller's copies of the value current.
    writes: HashMap<FuncId, std::collections::HashSet<usize>>,
}

pub fn insert_frees(
    fns: &mut [MirFunction],
    fields: &FieldTypes,
    copy: &CopyLayouts,
    vtables: &crate::vtable_layout::VtableBodies,
) {
    // A `for` body over a sequence takes its item when it keeps it (SEQ47);
    // which ones do is read off the bodies before anything asks.
    crate::callee_keeps::settle_loop_item_modes(fns, vtables);
    // A heap environment owns the closures it points at: the ones it would
    // only borrow are carried in or cloned first, so the plan sees an owned
    // capture rather than one that outlives its frame.
    let mut now_owned = Vec::new();
    for func in fns.iter_mut() {
        now_owned.extend(crate::closures::carry_closures_heap_environments_point_at(func));
    }
    crate::closures::retain_slots_owned_after_lowering(fns, now_owned);
    let modes = fns.iter().map(|f| (f.id, f.param_modes.clone())).collect();
    let targets = crate::closure_targets::ClosureTargets::build(fns);
    let reach = crate::closure_reach::ClosureReach::build(fns, vtables);
    let kept = crate::callee_keeps::params_a_callee_keeps(fns);
    let mut writes = crate::transform::inline::params_written_through(fns);
    for f in fns.iter() {
        if f.blocks.is_empty() {
            writes.remove(&f.id);
        }
    }
    let program = Program { fields, copy, modes, vtables, targets, reach, kept, writes };
    for func in fns.iter_mut() {
        if func.blocks.is_empty() {
            continue;
        }
        insert_for_function(func, &program);
    }
    leave_task_captures_to_the_body(fns);
    // Scope ends have placed their releases; nothing after this reads them.
    for func in fns.iter_mut() {
        for block in &mut func.blocks {
            block.statements.retain(|s| !matches!(s.kind, MirStmtKind::ScopeEnd { .. }));
        }
    }
}

/// A task block owns what it captured (conc.async/S6): the body frees each
/// capture it loads (`LoadCapture` with `Taken` makes it the body's), so the
/// environment's drop glue must not free it again. A capture the body never
/// loads stays the environment's.
fn leave_task_captures_to_the_body(fns: &mut [MirFunction]) {
    let taken: HashMap<FuncId, HashSet<u32>> = fns
        .iter()
        .map(|f| {
            let offsets: HashSet<u32> = f
                .blocks
                .iter()
                .flat_map(|b| b.statements.iter())
                .filter_map(|st| match &st.kind {
                    MirStmtKind::LoadCapture { offset, access: crate::CaptureAccess::Taken, .. } => Some(*offset),
                    _ => None,
                })
                .collect();
            (f.id, offsets)
        })
        .filter(|(_, o)| !o.is_empty())
        .collect();
    if taken.is_empty() {
        return;
    }
    for stmt in fns.iter_mut().flat_map(|f| f.blocks.iter_mut()).flat_map(|b| b.statements.iter_mut()) {
        let MirStmtKind::ClosureCreate { func, captures, .. } = &mut stmt.kind else { continue };
        let Some(offsets) = taken.get(func) else { continue };
        for c in captures.iter_mut().filter(|c| offsets.contains(&c.offset)) {
            c.owns = None;
        }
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
    fn by_address(&self, l: &LocalId) -> bool {
        self.ty_of.get(l).is_some_and(|t| t.passed_by_address())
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
        match fref.func_id().and_then(|id| self.program.modes.get(&id)) {
            Some(modes) if !modes.is_empty() => modes.get(i) == Some(&ParamMode::Take),
            // A body MIR made for itself with no declaration: whatever it
            // does with an argument isn't written anywhere.
            Some(_) => true,
            // The C runtime, called by symbol: it borrows.
            None => false,
        }
    }

    /// Whether a program function's argument `i` is `mutate`.
    /// Whether the call may write a new value into argument `i`'s slot. A
    /// `mutate` parameter the body never writes through leaves every copy
    /// of the caller's value current: `scatter(mutate w)` inlined copies
    /// `w` into the body's own name and hands that to a callee that only
    /// stores into `w.pos[i]`. Read as a rewrite, the copy became the one
    /// name `w` was released under, and it died in the loop body: `w` was
    /// never released.
    fn mutates(&self, fref: &FunctionRef, i: usize) -> bool {
        fref.shape.is_none()
            && fref.func_id().is_some_and(|id| {
                self.program.modes.get(&id).is_some_and(|m| m.get(i) == Some(&ParamMode::Mutate))
                    && self.program.writes.get(&id).is_none_or(|s| s.contains(&i))
            })
    }

    /// Whether a body the closure call can reach takes argument `i` as
    /// `mutate`. Closure bodies list their environment first.
    fn closure_mutates(&self, func: FuncId, closure: LocalId, i: usize, arg_count: usize) -> bool {
        let mutates = |b: FuncId| {
            self.program.modes.get(&b).is_some_and(|m| m.len() == arg_count + 1 && m.get(i + 1) == Some(&ParamMode::Mutate))
        };
        match self.program.targets.known(func, closure) {
            Some(bodies) => bodies.iter().any(|b| mutates(*b)),
            None => self.program.reach.may_hold(func, closure).into_iter().any(mutates),
        }
    }

    /// Whether an interface call's argument `i` (not counting `self`) goes to
    /// the method: when every body the slot can land in takes it.
    fn interface_gives(&self, object: &LocalId, method: &str, i: usize) -> bool {
        let Some(MirType::InterfaceObject { interface_name }) = self.ty_of.get(object) else { return true };
        let Some(bodies) = self.program.vtables.bodies(interface_name, method) else { return true };
        bodies.iter().any(|b| match b.and_then(|b| self.program.modes.get(&b)) {
            Some(modes) if !modes.is_empty() => modes.get(i + 1) == Some(&ParamMode::Take),
            _ => true,
        })
    }
}

/// Carry what each name maps to into every name copied from it (`dst = src`,
/// a phi), until nothing grows.
fn spread_through_copies(func: &MirFunction, map: &mut HashMap<LocalId, Vec<LocalId>>) {
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let (dst, srcs): (LocalId, Vec<LocalId>) = match &stmt.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(src)) } => (*dst, vec![*src]),
                MirStmtKind::Phi { dst, args } => {
                    (*dst, args.iter().filter_map(|(_, op)| uses::operand_local(op)).collect())
                }
                _ => continue,
            };
            let from: Vec<LocalId> = srcs.iter().filter_map(|s| map.get(s)).flatten().copied().collect();
            if from.is_empty() {
                continue;
            }
            let into = map.entry(dst).or_default();
            for v in from {
                if !into.contains(&v) {
                    into.push(v);
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
}

fn retain(local: LocalId, span: crate::Span) -> MirStmt {
    MirStmt::new(MirStmtKind::RcIncContents { local, for_hand_off: false }, span)
}

fn is_address(ty: Option<&MirType>) -> bool {
    matches!(ty, Some(MirType::Ptr | MirType::RawPtr))
}

fn insert_for_function(func: &mut MirFunction, program: &Program) {
    let name = func.id;
    let ty_of: HashMap<LocalId, MirType> =
        func.locals.iter().chain(func.params.iter()).map(|l| (l.id, l.ty.clone())).collect();
    let mut kinds: HashMap<LocalId, Kind> = HashMap::new();
    for (id, ty) in &ty_of {
        if owns(ty, program.fields) {
            kinds.insert(*id, if program.copy.is_copy(ty) { Kind::Counted } else { Kind::Moves });
        }
    }
    // A lent `any I` points at a value the frame holds under another name
    // (or was lent itself): it owns nothing, and a call writing through it
    // writes that name (`ref_of`).
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let MirStmtKind::InterfaceLend { dst, .. } = &stmt.kind {
            kinds.remove(dst);
        }
    }
    if kinds.is_empty() {
        return;
    }
    let frame = Frame { kinds, ty_of, program };
    // Variables a closure reaches by address live in a stack cell
    // (`addr_taken`): the local holds the cell, a load out of it is the value
    // and a store into it a new one. A drop releases what the cell holds.
    let mut cells: HashSet<LocalId> =
        crate::transform::addr_taken::analyze(func).owned.into_iter().filter(|c| frame.named(c)).collect();
    // A body's capture it reaches by address, holding a word-sized value that
    // moves (a closure, a container): the outer variable's cell, which the
    // body holds for the call the way a `mutate` parameter's slot is held.
    // A load out of it is the value, a store into it a new one, and what it
    // holds at a `return` goes back. Left foreign, `let r = g; g = || 4` in a
    // loop body moved the old closure into `r` and nobody released it.
    let held_captures: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match &st.kind {
            MirStmtKind::LoadCapture { dst, access, .. }
                if matches!(access, crate::CaptureAccess::Borrowed | crate::CaptureAccess::Owned)
                    && frame.kind(dst) == Some(Kind::Moves)
                    && !frame.by_address(dst) =>
            {
                Some(*dst)
            }
            _ => None,
        })
        .collect();
    cells.extend(held_captures.iter().copied());
    // The same for a struct or other by-address value: the frame's variable,
    // held for the call and gone back at every `return`. Not a cell, since a
    // store at offset 0 is its first field. Held, a field the body hands on
    // is a part of it and its slot is emptied (`Plan::moved_out`): `let x =
    // h.v; return x` in a `for` body over a sequence returned `h.v` while
    // the frame went on to free it with `h`.
    let held_aggregates: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match &st.kind {
            MirStmtKind::LoadCapture { dst, access, .. }
                if matches!(access, crate::CaptureAccess::Borrowed | crate::CaptureAccess::Owned)
                    && frame.kind(dst) == Some(Kind::Moves)
                    && frame.by_address(dst) =>
            {
                Some(*dst)
            }
            _ => None,
        })
        .collect();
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

    // Field reads that move a value out of a struct or tuple, with where it
    // sat, so a hand-over empties the slot (`Plan::moved_out`).
    let mut parts: HashMap<LocalId, Part> = HashMap::new();
    // An option's payload slot holding a field it was built around
    // (`WrapsPart`): (option, payload offset) → the field read.
    let mut wrapped: HashMap<(LocalId, u32), LocalId> = HashMap::new();
    // The empty side of an `o?.f` or `if c { h.f } else { none }`, and its
    // copies: a `none` that holds nothing.
    let mut empty_side: HashSet<LocalId> = HashSet::new();
    // The filled side of such a join: its payload stays where it sits.
    let mut joins_as_field: HashSet<LocalId> = HashSet::new();
    // A join of options where one path wraps a field and another an option
    // of its own (`if k == 0 { h.tags } else if k == 1 { made() } else {
    // none }`): its payload is the field on some paths only. A name read out
    // of it is still a part of the struct, so handing it on empties the
    // field where it holds it (#2639), but its events stay with the option,
    // which holds a value of its own on the other paths.
    let mut wraps_some: HashSet<LocalId> = HashSet::new();
    // A payload read out of such an option: the field it is on the paths
    // where the option wraps it (`MovedParts::may_hold`).
    let mut field_where_wrapped: HashMap<LocalId, Part> = HashMap::new();
    // The fields the options joined at `dst` wrap, when every option that
    // wraps one at an offset wraps the same one.
    let carry_into_join = |wrapped: &mut HashMap<(LocalId, u32), LocalId>,
                           wraps_some: &mut HashSet<LocalId>,
                           dst: LocalId,
                           args: &[LocalId]| {
        let mut at_offset: HashMap<u32, Option<LocalId>> = HashMap::new();
        for ((w, at), v) in wrapped.iter() {
            if args.contains(w) {
                let e = at_offset.entry(*at).or_insert(Some(*v));
                if *e != Some(*v) {
                    *e = None;
                }
            }
        }
        for (at, v) in at_offset {
            if let Some(v) = v {
                wrapped.insert((dst, at), v);
                wraps_some.insert(dst);
            }
        }
    };
    // Not `o?.f`'s own result, which is filled on its other path.
    let filled_somewhere: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Store { addr, offset, .. } if *offset > 0 => Some(*addr),
            _ => None,
        })
        .collect();
    let temps: HashSet<LocalId> = func.locals.iter().filter(|l| l.name.is_none()).map(|l| l.id).collect();
    // Temporary options that never hold a value of their own: every payload
    // stored into one, and every whole value given it, is a field read where
    // it sits (`o?.tags`; `o?.inner` with `inner: Inner?`). Where one
    // is built empty it holds nothing: made a value of its own there, the
    // join let it take over all of `o`, released through the option, which
    // freed the field `o` still held and leaked the rest of `o`.
    let wrapping: HashSet<LocalId> = {
        let stmts = || func.blocks.iter().flat_map(|b| b.statements.iter());
        let field_reads: HashSet<LocalId> = stmts()
            .filter_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => Some(*dst),
                _ => None,
            })
            .collect();
        let mut built: HashSet<LocalId> = stmts()
            .filter_map(|s| match &s.kind {
                MirStmtKind::ZeroAggregate { local }
                    if temps.contains(local) && matches!(frame.ty_of.get(local), Some(MirType::Option(_))) =>
                {
                    Some(*local)
                }
                _ => None,
            })
            .collect();
        // A `none` that never gets a payload anywhere (`Hop(opt: none)`)
        // wraps nothing: it is an option value like any other. Only one that
        // some path fills with a field read, or that meets one at a join, is
        // the `o?.f` join.
        let mut filled: HashSet<LocalId> = HashSet::new();
        for s in stmts() {
            match &s.kind {
                MirStmtKind::Store { addr, offset, value, .. } if *offset > 0 && built.contains(addr) => {
                    let wraps = matches!(value, MirOperand::Local(v) if field_reads.contains(v))
                        && wrapped_part(&temps, &frame, s, *addr).is_some();
                    if wraps {
                        filled.insert(*addr);
                    } else {
                        built.remove(addr);
                    }
                }
                _ => {
                    // Written any other way (a whole value, a call given its
                    // address), it may hold a value of its own.
                    for t in built.clone() {
                        let addressed = matches!(&s.kind, MirStmtKind::Assign { rvalue: MirRValue::Ref(r), .. } if *r == t)
                            || matches!(&s.kind, MirStmtKind::ArrayStore { base, .. } if *base == t);
                        // `_10 = _12`, the option field itself: still a
                        // field read where it sits (`o?.inner`).
                        let field_copy = matches!(&s.kind, MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } if *dst == t && field_reads.contains(v));
                        if addressed || (uses::stmt_def(s) == Some(t) && !field_copy) {
                            built.remove(&t);
                        } else if field_copy {
                            filled.insert(t);
                        }
                    }
                }
            }
        }
        // The empty side of a join with a field read (`phi(o.inner, none)`
        // once copies are folded, maybe through a copy of the `none`) is the
        // same join.
        let mut links: Vec<Vec<LocalId>> = Vec::new();
        for s in stmts() {
            match &s.kind {
                MirStmtKind::Phi { dst, args } => {
                    let mut g: Vec<LocalId> = args.iter().filter_map(|(_, op)| uses::operand_local(op)).collect();
                    g.push(*dst);
                    links.push(g);
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } => links.push(vec![*dst, *v]),
                _ => {}
            }
        }
        let mut joined: HashSet<LocalId> = field_reads.iter().chain(filled.iter()).copied().collect();
        loop {
            let before = joined.len();
            for g in &links {
                if g.iter().any(|a| joined.contains(a)) {
                    joined.extend(g.iter().copied());
                }
            }
            if joined.len() == before {
                break;
            }
        }
        filled.extend(built.iter().filter(|t| joined.contains(t)).copied());
        built.retain(|t| filled.contains(t));
        built
    };
    // Every by-value field read with its base and offset, payloads of an
    // optional or enum included: a part read out of such a copy sits in the
    // base's slot, and that's where emptying it has to land.
    let mut read_from: HashMap<LocalId, (LocalId, u32)> = HashMap::new();
    // Plain copies of a name, followed after the scan: a part copied before
    // it is handed on (`_21 = _20; return _21`) is the same field.
    let mut copies: Vec<(LocalId, LocalId)> = Vec::new();
    // Addresses taken of a tracked name: a call given one may write a new
    // value into the slot.
    // Built before the scan: blocks aren't in flow order, so an address used
    // in one block may be taken in a later-numbered one. An offset from such
    // an address is into the same slot.
    let mut ref_of: HashMap<LocalId, LocalId> = HashMap::new();
    // Names bound by address (`with c[i] as e`, `for mutate e in c`): their
    // slot is the element's, so `&e` is an address into the array.
    let placed: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::BindPlace { dst, .. } => Some(*dst),
            _ => None,
        })
        .collect();
    loop {
        let before = ref_of.len();
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            // `with v[i] as x` names the element through its address.
            if let MirStmtKind::BindPlace { dst, addr } = &stmt.kind {
                if let Some(r) = ref_of.get(addr).copied() {
                    ref_of.entry(*dst).or_insert(r);
                }
                continue;
            }
            if let MirStmtKind::InterfaceLend { dst, addr: MirOperand::Local(a), .. } = &stmt.kind {
                let root = if frame.named(a) { Some(*a) } else { ref_of.get(a).copied() };
                if let Some(r) = root {
                    ref_of.entry(*dst).or_insert(r);
                }
                continue;
            }
            let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
            let root = match rvalue {
                // `reset(mutate e)` writes into the array the element sits in.
                MirRValue::Ref(src) if placed.contains(src) => match ref_of.get(src) {
                    Some(r) => *r,
                    None => continue,
                },
                MirRValue::Ref(src) if frame.named(src) => *src,
                // `let pb = &bo` binds a copy of the address: writes through
                // `pb` land in `bo`'s slot all the same. Only into an
                // address: an aggregate assigned from an address is a copy
                // of the bytes there (`aggregate_at`).
                MirRValue::Use(MirOperand::Local(a)) if is_address(frame.ty_of.get(dst)) => match ref_of.get(a) {
                    Some(r) => *r,
                    None => continue,
                },
                MirRValue::BinaryOp { op: crate::BinOp::Add, left: MirOperand::Local(base), .. } => {
                    match ref_of.get(base) {
                        Some(r) => *r,
                        None if frame.named(base) && frame.by_address(base) => *base,
                        None => continue,
                    }
                }
                _ => continue,
            };
            ref_of.entry(*dst).or_insert(root);
        }
        if ref_of.len() == before {
            break;
        }
    }

    // `&s` itself, not an address inside it: a call writing through one
    // writes the whole value. `&e` of a name bound by address is inside the
    // array it was bound from: the array holds what the call stores, so
    // counting it `e`'s too released a replaced string element twice.
    let mut whole_ref: HashMap<LocalId, LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(src) } if frame.named(src) && !placed.contains(src) => {
                Some((*dst, *src))
            }
            _ => None,
        })
        .collect();
    // A copy of `&s` is `&s` too.
    loop {
        let before = whole_ref.len();
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(a)) } = &stmt.kind {
                if let Some(r) = whole_ref.get(a).copied().filter(|_| is_address(frame.ty_of.get(dst))) {
                    whole_ref.entry(*dst).or_insert(r);
                }
            }
        }
        if whole_ref.len() == before {
            break;
        }
    }
    // A lent `any I` is the whole value it points at, as `&s` is.
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let MirStmtKind::InterfaceLend { dst, addr: MirOperand::Local(a), .. } = &stmt.kind {
            match whole_ref.get(a).copied() {
                Some(r) => {
                    whole_ref.insert(*dst, r);
                }
                None if frame.named(a) => {
                    whole_ref.insert(*dst, *a);
                }
                None => {}
            }
        }
    }

    // Names the frame keeps, lent to a box made from them (`owns_value` off),
    // through every copy of that box. A box that leaves for a keeper, or
    // whose `take self` method runs, takes the value with it: the keeper's
    // release and the method release it through the box.
    let mut lent: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    // Boxes read out of something else (`v[i]`): the reader shares the block,
    // whose count (`rask_box_retain`) lets it leave as a reference of its own.
    // A borrowed parameter that isn't Copy reaches a taker only through a
    // generic body or a sequence's yield (`to_vec` pushing what `map` lent
    // it): the taker gets a copy with references of its own, and the caller
    // still releases what it lent.
    let mut lent_params: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for (i, p) in func.params.iter().enumerate() {
        if frame.kind(&p.id) == Some(Kind::Moves)
            && foreign.contains(&p.id)
            && crate::callee_keeps::retains_what_it_hands_on(func, i, program.copy)
        {
            lent_params.insert(p.id, vec![p.id]);
        }
    }
    spread_through_copies(func, &mut lent_params);

    let mut shared_box = HashSet::new();
    // Slots a closure captured by address, through every copy of the
    // closure. Using the closure reads whatever the slot holds then, so the
    // slot is read wherever the closure is: a value written into it later is
    // the one the closure sees, and the one before it is done at the write.
    let mut reaches: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    // Captures the body works on through the environment slot's address.
    let addressed: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match &st.kind {
            MirStmtKind::LoadCapture { dst, access, .. } if access.is_addressed() => Some(*dst),
            _ => None,
        })
        .collect();
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        match &stmt.kind {
            MirStmtKind::InterfaceBox { dst, value, owns_value: false, .. } => {
                if let Some(v) = uses::operand_local(value).filter(|v| frame.tracked(v)) {
                    lent.entry(*dst).or_default().push(v);
                }
            }
            MirStmtKind::ClosureCreate { dst, captures, .. } => {
                let slots: Vec<LocalId> =
                    captures.iter().filter(|c| c.by_ref && frame.tracked(&c.local_id)).map(|c| c.local_id).collect();
                if !slots.is_empty() {
                    reaches.insert(*dst, slots);
                }
            }
            MirStmtKind::Call { dst: Some(d), func: fref, .. }
                if fref.returns_a_view()
                    && matches!(frame.ty_of.get(d), Some(MirType::InterfaceObject { .. })) =>
            {
                shared_box.insert(*d);
            }
            _ => {}
        }
    }
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(src)) } = &stmt.kind {
                if shared_box.contains(src) && shared_box.insert(*dst) {
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    spread_through_copies(func, &mut lent);
    spread_through_copies(func, &mut reaches);

    // Rebuild each block with the retains a counted value needs, and the
    // events of each statement alongside.
    //
    // In program order, so a value is seen made before it is read: inlining
    // appends the code after a call as a new last block, and walked by index
    // a read there came before what it reads (an option built around
    // `c.tags` wasn't known yet as `c.tags`, so `r!` emptied the option, not
    // `c`, and `c.tags` was freed twice).
    let mut all_events: Vec<Vec<Vec<Event>>> = vec![Vec::new(); func.blocks.len()];
    let walk: Vec<usize> = {
        let index: HashMap<crate::BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let mut seen = vec![false; func.blocks.len()];
        let mut post: Vec<usize> = Vec::new();
        // Iterative DFS: (block, next successor to visit).
        let mut stack: Vec<(usize, usize)> = Vec::new();
        if let Some(&e) = index.get(&func.entry_block) {
            seen[e] = true;
            stack.push((e, 0));
        }
        while let Some((bi, k)) = stack.pop() {
            let succs = crate::analysis::cfg::successors(&func.blocks[bi].terminator);
            if let Some(next) = succs.get(k).and_then(|b| index.get(b)).copied() {
                stack.push((bi, k + 1));
                if !seen[next] {
                    seen[next] = true;
                    stack.push((next, 0));
                }
            } else if k < succs.len() {
                stack.push((bi, k + 1));
            } else {
                post.push(bi);
            }
        }
        post.reverse();
        post.extend((0..func.blocks.len()).filter(|&i| !seen[i]));
        post
    };
    for &bi in &walk {
        let block = &mut func.blocks[bi];
        let old = std::mem::take(&mut block.statements);
        let mut stmts: Vec<MirStmt> = Vec::with_capacity(old.len());
        let mut events: Vec<Vec<Event>> = Vec::with_capacity(old.len());
        for (si, stmt) in old.iter().enumerate() {
            let span = stmt.span;
            let mut ev: Vec<Event> =
                pointer_escapes(stmt, &ref_of, &frame).into_iter().map(Event::WriteThrough).collect();
            let mut before: Vec<MirStmt> = Vec::new();
            let mut after: Vec<MirStmt> = Vec::new();
            // A value leaves for somewhere that keeps it. A counted one leaves
            // as a fresh reference and the name keeps its own.
            let give = |op: &MirOperand, ev: &mut Vec<Event>, before: &mut Vec<MirStmt>| {
                let Some(id) = uses::operand_local(op) else { return };
                match frame.kind(&id) {
                    Some(Kind::Counted) => before.push(retain(id, span)),
                    Some(Kind::Moves) if shared_box.contains(&id) || lent_params.contains_key(&id) => {
                        before.push(retain(id, span))
                    }
                    Some(Kind::Moves) => ev.push(Event::HandOver(id)),
                    _ => {}
                }
                ev.extend(lent.get(&id).into_iter().flatten().map(|v| Event::HandOver(*v)));
            };
            // A counted name bound to a value someone else holds: it takes a
            // reference of its own, unless lowering already gave it one.
            let lowering_retains = |dst: LocalId| {
                old[si + 1..]
                    .iter()
                    // A later remake of the slot brings its own retain.
                    .take_while(|s| {
                        uses::stmt_def(s) != Some(dst)
                            && !matches!(s.kind, MirStmtKind::ZeroAggregate { local } if local == dst)
                    })
                    .any(|s| matches!(s.kind, MirStmtKind::RcIncContents { local, for_hand_off: false } if local == dst))
            };
            let mut copied = |dst: LocalId, ev: &mut Vec<Event>, after: &mut Vec<MirStmt>| {
                ev.push(Event::Make(dst));
                if !lowering_retains(dst) {
                    after.push(retain(dst, span));
                }
            };
            match &stmt.kind {
                // `o?.inner` joins the field read with an empty option that
                // holds nothing: the join's bytes are the field's, where it
                // sits. Without this, `o?.inner?.tags ?? []` saw nothing read
                // `tags` again (the later `o!.inner!.tags` reads `o`, not the
                // join), took the field out at the join, and leaked `o`.
                MirStmtKind::Phi { dst, args }
                    if args.iter().any(|(_, op)| {
                        uses::operand_local(op).is_some_and(|a| wrapping.contains(&a) || empty_side.contains(&a))
                    }) =>
                {
                    let mut held = args
                        .iter()
                        .filter_map(|(_, op)| uses::operand_local(op))
                        .filter(|a| !wrapping.contains(a) && !empty_side.contains(a));
                    if let (Some(src), None) = (held.next(), held.next()) {
                        if frame.kind(dst) == Some(Kind::Moves) && read_from.contains_key(&src) {
                            read_from.insert(*dst, (src, 0));
                        }
                        // The join wraps the field its filled side wraps:
                        // `x ?? Vec.new()` after `let x = if c { h.tags }
                        // else { none }` reads `h.tags` where it sits.
                        let carried: Vec<(u32, LocalId)> =
                            wrapped.iter().filter(|((w, _), _)| *w == src).map(|((_, at), v)| (*at, *v)).collect();
                        // So does a join of a whole optional field with
                        // `none` (`if c { h.v } else { none }`, `v: T?`).
                        let with_none =
                            args.iter().any(|(_, op)| uses::operand_local(op).is_some_and(|a| empty_side.contains(&a)));
                        if !carried.is_empty() || with_none {
                            joins_as_field.insert(src);
                        }
                        for (at, v) in carried {
                            wrapped.insert((*dst, at), v);
                        }
                        // A filled side that holds a value of its own on
                        // some paths still does once joined: `if c { x }
                        // else { none }` after the three-way `x`. Read as
                        // the field where it sits, `r ?? []` never took the
                        // vector out of `r`, and it was freed with `x` too.
                        if wraps_some.contains(&src) {
                            wraps_some.insert(*dst);
                        }
                    } else if frame.kind(dst) == Some(Kind::Moves) {
                        let srcs: Vec<LocalId> = args.iter().filter_map(|(_, op)| uses::operand_local(op)).collect();
                        carry_into_join(&mut wrapped, &mut wraps_some, *dst, &srcs);
                    }
                }
                MirStmtKind::Phi { dst, args } if frame.kind(dst) == Some(Kind::Moves) => {
                    let srcs: Vec<LocalId> = args.iter().filter_map(|(_, op)| uses::operand_local(op)).collect();
                    carry_into_join(&mut wrapped, &mut wraps_some, *dst, &srcs);
                }
                MirStmtKind::Phi { .. } => {}
                // Lowering copied the value out with references of its own
                // (a copy out of borrowed storage): the copy owns them.
                MirStmtKind::Assign { dst, rvalue }
                    if !matches!(rvalue, MirRValue::Ref(_))
                        && frame.kind(dst) == Some(Kind::Moves)
                        && lowering_retains(*dst) =>
                {
                    ev.push(Event::Make(*dst))
                }
                MirStmtKind::Assign { dst, rvalue } => match rvalue {
                    MirRValue::Use(MirOperand::Local(src)) => match frame.kind(dst) {
                        Some(Kind::Counted) => copied(*dst, &mut ev, &mut after),
                        Some(Kind::Moves) => {
                            if frame.kind(src) == frame.kind(dst) {
                                ev.push(Event::Alias { dst: *dst, src: *src });
                                copies.push((*dst, *src));
                                if empty_side.contains(src) {
                                    empty_side.insert(*dst);
                                }
                                // A field read out of the copy sits in the
                                // source's bytes. Emptied in the copy only,
                                // `let q = try mk(); return q.b` left `b` in
                                // the result `q` came from, and that was
                                // freed with `b` still in it.
                                read_from.insert(*dst, (*src, 0));
                                // `let r = o?.tags; r ?? []`: the copy wraps
                                // the same field the temporary did.
                                let carried: Vec<(u32, LocalId)> =
                                    wrapped.iter().filter(|((w, _), _)| w == src).map(|((_, at), v)| (*at, *v)).collect();
                                for (at, v) in carried {
                                    wrapped.insert((*dst, at), v);
                                }
                                if wraps_some.contains(src) {
                                    wraps_some.insert(*dst);
                                }
                            } else {
                                ev.push(Event::Other(*dst));
                            }
                        }
                        None => {}
                    },
                    MirRValue::Field { base: MirOperand::Local(base), byte_offset, access, .. } => match frame.kind(dst) {
                        Some(Kind::Counted) => copied(*dst, &mut ev, &mut after),
                        // What a box holds is the box's, never one of the
                        // frame's parts (mem.heap/HP3, mem.ownership/O14):
                        // `let c = *hb`, `let v = (*hb).v` read it in place.
                        // As a part, a copy of it put in a slot of its own
                        // (`c` captured by a closure) was released there and
                        // again with the box.
                        Some(Kind::Moves) if frame.tracked(base) && matches!(frame.ty_of.get(base), Some(MirType::Heap(_))) => {
                            ev.push(Event::View { dst: *dst, base: *base });
                        }
                        Some(Kind::Moves) if frame.tracked(base) => {
                            ev.push(Event::Part { dst: *dst, base: *base });
                            if let Some(at) = byte_offset {
                                read_from.insert(*dst, (*base, *at));
                            }
                            // An enum's payload field too: a match arm that
                            // moves `pts` out of `Named(label, pts)` leaves
                            // `label` ours, and a fresh value in another arm
                            // made the join own the whole enum's bytes as one
                            // value, so `label` was never released. So is an
                            // optional's or a result's: `return h.o ?? []`
                            // handed on all of `h` with the payload, and `h`'s
                            // other fields leaked.
                            if let (
                                Some(at),
                                Some(
                                    MirType::Struct(_)
                                    | MirType::Tuple(_)
                                    | MirType::Enum(_)
                                    | MirType::Option(_)
                                    | MirType::Result { .. },
                                ),
                            ) =
                                (byte_offset, frame.ty_of.get(base))
                            {
                                let (size, by_address) = match access {
                                    FieldAccess::Word => (8, false),
                                    FieldAccess::Sized(n) => (*n, *n > 8),
                                    FieldAccess::InPlace(n) => (*n, true),
                                    FieldAccess::InRegister(n) => (*n, false),
                                };
                                // The payload of an option built around a
                                // field (`o?.tags ?? []`) is that field,
                                // where it sits in `o`. Seen as bytes of the
                                // temporary option, nothing read them again,
                                // so the join took the field out of `o` and
                                // `o` was never released (#2578).
                                let wraps = wrapped.get(&(*base, *at)).copied();
                                if let Some(v) = wraps.filter(|_| !wraps_some.contains(base)) {
                                    read_from.insert(*dst, (v, 0));
                                    if let Some(&p) = parts.get(&v) {
                                        parts.insert(*dst, p);
                                    }
                                    // And it is a part of the variable the
                                    // field sits in, not of the option: on
                                    // the option's `none` path the option
                                    // holds nothing of ours, and that made
                                    // `x ?? Vec.new()` after `let x = o?.tags`
                                    // take `o` over as a value of unknown
                                    // owner, which nothing released.
                                    let (owner, _) = slot_of(&read_from, v, 0);
                                    if owner != v && frame.tracked(&owner) {
                                        if let Some(Event::Part { base: b, .. }) = ev.last_mut() {
                                            *b = owner;
                                        }
                                    }
                                } else {
                                    parts.insert(*dst, Part { root: *base, offset: *at, size, by_address });
                                    if let Some(&p) = wraps.and_then(|v| parts.get(&v)) {
                                        field_where_wrapped.insert(*dst, p);
                                    }
                                }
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
                    // A literal is a value of our own: releasing it is a no-op
                    // (static strings carry the sentinel count). Counting it as
                    // made lets a join where one arm writes `""` and the others
                    // write built strings still own, and free, the result.
                    MirRValue::Use(MirOperand::Constant(_)) if frame.kind(dst) == Some(Kind::Counted) => {
                        ev.push(Event::Make(*dst))
                    }
                    // An address into a slot (`ref_of`).
                    MirRValue::Ref(_) => {}
                    MirRValue::BinaryOp { .. } if ref_of.contains_key(dst) => {}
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
                            mutated_through(arg, &ref_of, &frame, &mut ev);
                            // A counted one by `&s`: the callee releases what
                            // the slot held and stores a string with a
                            // reference of its own, which is the frame's now.
                            // `grow(mutate s)` on a `mut s = ""` left `s`
                            // holding the literal's untracked binding, and
                            // the grown string leaked.
                            if let Some(root) = uses::operand_local(arg)
                                .and_then(|a| whole_ref.get(&a).copied())
                                .filter(|r| frame.counted(r) && !foreign.contains(r))
                            {
                                ev.push(Event::WriteThrough(root));
                                ev.push(Event::Make(root));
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
                        if crate::callee_keeps::closure_call_keeps_argument(
                            &program.targets,
                            &program.reach,
                            &program.kept,
                            name,
                            *closure,
                            i,
                            args.len(),
                        ) {
                            give(arg, &mut ev, &mut before);
                        } else if frame.closure_mutates(name, *closure, i, args.len()) {
                            // The body may write a new value through the
                            // argument's address.
                            mutated_through(arg, &ref_of, &frame, &mut ev);
                        }
                    }
                    if let Some(d) = dst.filter(|d| frame.named(d)) {
                        ev.push(Event::Make(d));
                    }
                }
                MirStmtKind::InterfaceCall { dst, interface_object, method_name, args, takes_receiver, .. } => {
                    // A `take self` method released the value; the block is
                    // left, and nothing names it after the call.
                    if *takes_receiver && frame.tracked(interface_object) {
                        // This name's reference is the one the call ends.
                        ev.push(Event::HandOver(*interface_object));
                        ev.extend(lent.get(interface_object).into_iter().flatten().map(|v| Event::HandOver(*v)));
                        after.push(MirStmt::new(
                            MirStmtKind::InterfaceDrop {
                                interface_object: *interface_object,
                                release: crate::BoxRelease::Taken,
                            },
                            span,
                        ));
                    }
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
                        (_, Some(v)) => {
                            ev.push(Event::Alias { dst: cell, src: v });
                            // A copy as `x = y` is: `mut v = mk().items`
                            // then `vv(mutate v)` writes the cell, which
                            // splits the field from the temporary (#2258).
                            copies.push((cell, v));
                        }
                        _ => {
                            give(&value, &mut ev, &mut before);
                            ev.push(Event::Other(cell));
                        }
                    }
                }
                // `let c = o.i` whose variable lives in a slot because a
                // closure points at it: the address-taken rewrite turned the
                // binding into a zeroing of the slot and a store of the whole
                // value. The slot is the variable, so it names the value the
                // way the binding did, and a part stays a view of `o` until it
                // is handed on (mem.ownership/O12). Given to the slot, the
                // part left `o` at once, and `o.i` read empty (#2644).
                MirStmtKind::Store { addr, offset: 0, value: MirOperand::Local(v), .. }
                    if old[..si]
                        .iter()
                        .rev()
                        .find(|s| !matches!(s.kind, MirStmtKind::UnwindArm { .. }))
                        .is_some_and(|s| matches!(s.kind, MirStmtKind::ZeroAggregate { local } if local == *addr))
                        && frame.named(addr)
                        && frame.kind(addr) == Some(Kind::Moves)
                        && frame.kind(v) == Some(Kind::Moves)
                        && frame.ty_of.get(addr) == frame.ty_of.get(v) =>
                {
                    ev.push(Event::Alias { dst: *addr, src: *v });
                    copies.push((*addr, *v));
                }
                // A write into an aggregate's slot changes those bytes only:
                // a copy made by `x = y` is a slot of its own (`lower_assign`),
                // so after `h2 = h; h2.label = …` it is `h2` that holds the
                // value, and `h` the replaced box.
                MirStmtKind::Store { addr: slot, value, .. } | MirStmtKind::ArrayStore { base: slot, value, .. } => {
                    let root = ref_of.get(slot).copied().unwrap_or(*slot);
                    // `let half = p.left` whose variable lives in a slot is a
                    // store and then lowering's retain of the slot: that
                    // retain is the slot's reference, so the stored copy
                    // isn't given a second one. Whatever its width: a
                    // `string?` (24 bytes) written into a captured variable
                    // was given and retained both, and the string leaked.
                    let slot_retained = matches!(
                        old.get(si + 1).map(|s| &s.kind),
                        Some(MirStmtKind::RcIncContents { local, for_hand_off: false }) if *local == root
                    );
                    if func.lent_wraps.contains(&root) {
                        // A wrapper that only lends its payload: the value
                        // stays with its owner (#2147).
                        if let Some(v) = uses::operand_local(value) {
                            ev.push(Event::Lends { dst: root, base: v });
                        }
                    } else if let Some(v) = wrapped_part(&temps, &frame, stmt, root).filter(|v| parts.contains_key(v)) {
                        // `o?.tags`, or `let r: Vec<string>? = c.tags`: an
                        // option built around a field read where it sits is
                        // the field, as `let t = o!.tags` is. Given to the
                        // option, the field left `o` at once, and a later
                        // `o!.tags` read an emptied vector (#2578).
                        ev.push(Event::WrapsPart { dst: root, base: v });
                        copies.push((root, v));
                        if let MirStmtKind::Store { offset, .. } = &stmt.kind {
                            wrapped.insert((root, *offset), v);
                        }
                    } else if !slot_retained {
                        // An element read where it sits, stored into an
                        // option this frame built: the option is a view of
                        // the element, and releasing it freed what the
                        // array frees again.
                        if let Some(v) = uses::operand_local(value).filter(|v| {
                            frame.tracked(&root)
                                && frame.kind(v) == Some(Kind::Moves)
                                && !shared_box.contains(v)
                                && !lent_params.contains_key(v)
                        }) {
                            ev.push(Event::StoredViews { dst: root, base: v });
                        }
                        give(value, &mut ev, &mut before);
                    }
                    if frame.tracked(&root) && frame.by_address(&root) {
                        ev.push(Event::WriteThrough(root));
                    }
                }
                // Lowering releases what a held capture had before a store
                // over it, when the old value wasn't moved out.
                MirStmtKind::ReleaseSlot { addr, offset: 0, .. } if held_captures.contains(addr) => {
                    ev.push(Event::HandOver(*addr))
                }
                MirStmtKind::ReleaseSlot { addr, .. } => {
                    let root = ref_of.get(addr).copied().unwrap_or(*addr);
                    if frame.tracked(&root) {
                        ev.push(Event::Rewrite(root));
                    }
                    if frame.tracked(&root) && frame.by_address(&root) {
                        ev.push(Event::WriteThrough(root));
                    }
                }
                MirStmtKind::InterfaceBox { dst, value, owns_value, .. } => {
                    match uses::operand_local(value).filter(|v| frame.tracked(v)) {
                        Some(v) if !owns_value => {
                            ev.push(Event::Make(*dst));
                            ev.push(Event::ViewAlso { dst: *dst, base: v });
                        }
                        _ => {
                            give(value, &mut ev, &mut before);
                            ev.push(Event::Make(*dst));
                        }
                    }
                }
                // The closure is ours, stack or heap: releasing it releases
                // what it took (`rask_closure_free`). What it reaches by
                // address stays needed while it lives.
                MirStmtKind::ClosureCreate { dst, captures, .. } => {
                    let mut views = Vec::new();
                    for cap in captures {
                        if !frame.tracked(&cap.local_id) {
                            continue;
                        }
                        // The environment releases what `owns` names. A lent
                        // capture it owns is a Copy one (or a string): the
                        // slot holds references of its own, so it's given a
                        // retain and the frame keeps its own.
                        if cap.by_ref {
                            // Read through the slot wherever the closure is
                            // used (`reaches`).
                            continue;
                        }
                        if cap.owns.is_some() && (!cap.lent || frame.counted(&cap.local_id)) {
                            give(&MirOperand::Local(cap.local_id), &mut ev, &mut before);
                        } else {
                            views.push(Event::ViewAlso { dst: *dst, base: cap.local_id });
                        }
                    }
                    ev.push(Event::Make(*dst));
                    ev.extend(views);
                }
                // A hook holds what it reads by reference: the slot stays
                // the frame's, and the hook reads whatever it holds then.
                MirStmtKind::EnsureHookRegister { captures, .. } => {
                    for cap in captures.iter().filter(|c| !c.by_ref) {
                        give(&MirOperand::Local(cap.local_id), &mut ev, &mut before);
                    }
                }
                // A capture read out of the environment is the environment's,
                // kept for the next call: a counted one takes a reference of
                // its own. A task block's runs once, so the block owns it. A
                // borrowed or owned capture names the slot itself, whose
                // value belongs to the frame or the environment: retaining
                // and dropping it there freed what a write through it stored.
                // One the body returns is retained at the return.
                MirStmtKind::LoadCapture { dst, access, .. } if frame.tracked(dst) => match (access, frame.kind(dst)) {
                    (crate::CaptureAccess::Taken, _) => ev.push(Event::Make(*dst)),
                    _ if held_captures.contains(dst) || held_aggregates.contains(dst) => ev.push(Event::Make(*dst)),
                    (a, _) if a.is_addressed() => ev.push(Event::Other(*dst)),
                    (_, Some(Kind::Counted)) => copied(*dst, &mut ev, &mut after),
                    _ => ev.push(Event::Other(*dst)),
                },
                MirStmtKind::ZeroAggregate { local } if frame.tracked(local) => {
                    let payload_stored = wrapping.contains(local)
                        && old[si + 1..].iter().any(|s| {
                            matches!(&s.kind, MirStmtKind::Store { addr, offset, .. } if addr == local && *offset > 0)
                        });
                    if wrapping.contains(local) && !payload_stored {
                        if !filled_somewhere.contains(local) {
                            empty_side.insert(*local);
                        }
                        ev.push(Event::Other(*local))
                    } else {
                        ev.push(Event::Make(*local))
                    }
                }
                // Lowering's retain of a whole move-only slot: the slot was
                // just filled with a copy of something (`a.clone()` on a
                // `[string; 2]` word by word, a Copy struct bound out of a
                // place) and now holds references of its own. The copy
                // wasn't the frame's before this, and it leaked. Not a slot
                // reached through the environment: that retain is the
                // reference the outer variable keeps, and a sequence body
                // that counted it as its own freed what `best = s` stored.
                MirStmtKind::RcIncContents { local, for_hand_off: false }
                    if frame.kind(local) == Some(Kind::Moves) && !addressed.contains(local) =>
                {
                    ev.push(Event::Make(*local))
                }
                // Gone already: a `return` out of a loop body took it, or
                // something lowering emitted released it.
                MirStmtKind::MovedOut { local } | MirStmtKind::Drop { local } if frame.tracked(local) => {
                    ev.push(Event::HandOver(*local))
                }
                MirStmtKind::ScopeEnd { locals } => {
                    ev.extend(locals.iter().filter(|l| frame.kind(l) == Some(Kind::Moves)).map(|l| Event::Leaves(*l)))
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
                // A call that runs a closure reaching a word-sized cell by
                // address lends the cell to it, as a `mutate` argument's slot
                // is lent: the body may move the value out, release it or
                // store another (`held_captures` on its side), and the cell
                // is what holds the value afterwards. Without this, a closure
                // the body moved out was counted still held by the name the
                // variable was first given, and released under it.
                let mut lent_cells: Vec<LocalId> = reaches
                    .iter()
                    .filter(|(c, _)| uses::stmt_reads(stmt, **c))
                    .flat_map(|(_, cs)| cs.iter().copied())
                    .filter(|c| cells.contains(c) && frame.kind(c) == Some(Kind::Moves) && !frame.by_address(c))
                    .collect();
                lent_cells.sort_by_key(|l| l.0);
                lent_cells.dedup();
                ev.extend(lent_cells.into_iter().map(Event::WriteThrough));
                // A closure reaching a name bound by address (`with c[i] as
                // e`) writes into the array it names an element of, as
                // `reset(mutate e)` does. Missed, the array's drop landed on
                // a stale copy and freed the replaced box twice.
                let mut into_arrays: Vec<LocalId> = reaches
                    .iter()
                    .filter(|(c, _)| uses::stmt_reads(stmt, **c))
                    .flat_map(|(_, cs)| cs.iter())
                    .filter(|c| placed.contains(c))
                    .filter_map(|c| ref_of.get(c).copied())
                    .filter(|r| frame.tracked(r))
                    .collect();
                into_arrays.sort_by_key(|l| l.0);
                into_arrays.dedup();
                for root in into_arrays {
                    ev.push(Event::Rewrite(root));
                    if frame.by_address(&root) {
                        ev.push(Event::WriteThrough(root));
                    }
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
        // A slot the body reaches its capture through isn't the body's to
        // hand over, and neither is a borrowed parameter: the caller gets a
        // reference of its own. `clip(s: string) -> string` returning `s`
        // handed back the caller's own reference, and the caller released
        // its string once per call.
        if let MirTerminatorKind::Return { value: Some(MirOperand::Local(id)) }
        | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(id)), .. } = &block.terminator.kind
        {
            if (addressed.contains(id) || foreign.contains(id)) && frame.counted(id) {
                stmts.push(retain(*id, block.terminator.span));
                events.push(Vec::new());
            }
        }
        block.statements = stmts;
        all_events[bi] = events;
    }

    // A copy of a part is that part, and so is a join where one path brings
    // the part and another a value of its own: `if k == 0 { h.label } else
    // { Tag(…) }` holds the field on the paths where it was taken. A name
    // written from two *different* parts is neither: match arms that each
    // move a field out into the same result, `Poly(v) => v` and
    // `Name(_, v) => v`, read different offsets. Taking the last one emptied
    // `Name`'s slot in both arms, so `Poly`'s vector was handed on and also
    // freed with the enum. Such a name is a value of its own, and each arm's
    // own field read says what that arm took.
    //
    // A name is decided once every name it's copied from is. A cycle of
    // copies (a loop-carried variable) never settles that way; what's left
    // is decided from the sources that did.
    let mut sources: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for (dst, src) in &copies {
        sources.entry(*dst).or_default().push(*src);
    }
    // A phi is a join like a name written on several paths. Not a part, a
    // join that holds `h.tags` on one path and a value of its own on another
    // was handed on whole, with all of `h` (#2639).
    let mut phi_dsts: HashSet<LocalId> = HashSet::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let MirStmtKind::Phi { dst, args } = &stmt.kind else { continue };
        if frame.kind(dst) != Some(Kind::Moves) {
            continue;
        }
        phi_dsts.insert(*dst);
        let srcs = sources.entry(*dst).or_default();
        srcs.extend(args.iter().filter_map(|(_, op)| uses::operand_local(op)));
    }
    let mut conflicted: HashSet<LocalId> = HashSet::new();
    let mut plain: HashSet<LocalId> = HashSet::new();
    let mut forced = false;
    loop {
        let mut grew = false;
        for (dst, srcs) in &sources {
            if parts.contains_key(dst) || conflicted.contains(dst) || plain.contains(dst) {
                continue;
            }
            let settled = |s: &LocalId| {
                parts.contains_key(s) || conflicted.contains(s) || plain.contains(s) || !sources.contains_key(s)
            };
            if !forced && !srcs.iter().all(settled) {
                continue;
            }
            let mut found: Option<Part> = None;
            let mut clash = srcs.iter().any(|s| conflicted.contains(s));
            for p in srcs.iter().filter_map(|s| parts.get(s)) {
                match found {
                    Some(q) if !q.same_slot(p) => clash = true,
                    _ => found = Some(*p),
                }
            }
            match found {
                _ if clash => {
                    conflicted.insert(*dst);
                }
                Some(p) => {
                    parts.insert(*dst, p);
                }
                None if forced || srcs.iter().all(settled) => {
                    plain.insert(*dst);
                }
                None => continue,
            }
            grew = true;
        }
        if grew {
            forced = false;
        } else if !forced && sources.keys().any(|d| !parts.contains_key(d) && !conflicted.contains(d) && !plain.contains(d)) {
            forced = true;
        } else {
            break;
        }
    }
    // Every field a name may hold on some path: its own field read, the
    // field an option it was read out of wraps, and what each name copied or
    // joined into it may hold (`x?` bound as `t`, `x ?? []`, `x ?? h.tags`).
    let mut may_hold: HashMap<LocalId, Vec<Part>> = HashMap::new();
    for (n, p) in parts.iter().chain(field_where_wrapped.iter()) {
        let held = may_hold.entry(*n).or_default();
        if !held.iter().any(|q| q.same_slot(p)) {
            held.push(*p);
        }
    }
    loop {
        let mut grew = false;
        for (dst, srcs) in &sources {
            let new: Vec<Part> = srcs.iter().filter_map(|s| may_hold.get(s)).flatten().copied().collect();
            let held = may_hold.entry(*dst).or_default();
            for p in new {
                if !held.iter().any(|q| q.same_slot(&p)) {
                    held.push(p);
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    // Names whose value reaches a join that may hold two different fields
    // (`let y = x ?? g.tags`, `x` wrapping `h.tags`): which one such a join
    // holds on a path no flag says, so a payload headed there can't keep
    // holding its field in place (`ownership`'s `Remake`). A payload's own
    // slot in its option is not a field of a struct.
    let mut into_two_fields: BTreeSet<LocalId> = may_hold
        .iter()
        .filter(|(_, ps)| {
            let fields: BTreeSet<(LocalId, u32)> = ps
                .iter()
                .map(|p| slot_of(&read_from, p.root, p.offset))
                .filter(|(root, _)| !matches!(frame.ty_of.get(root), Some(MirType::Option(_) | MirType::Result { .. })))
                .collect();
            fields.len() > 1
        })
        .map(|(n, _)| *n)
        .collect();
    loop {
        let before = into_two_fields.len();
        for (dst, srcs) in &sources {
            if into_two_fields.contains(dst) {
                into_two_fields.extend(srcs.iter().copied());
            }
        }
        if into_two_fields.len() == before {
            break;
        }
    }
    // A rewrite splits a part from its struct only where the part has bytes
    // of its own: a copy, or a field loaded out. A field read by address is
    // the struct's own bytes, so writing through it writes the struct.
    // A join has bytes of its own, like a copy.
    let copy_dsts: HashSet<LocalId> = copies.iter().map(|(dst, _)| *dst).chain(phi_dsts.iter().copied()).collect();
    for ev in all_events.iter_mut().flatten() {
        ev.retain(|e| match e {
            Event::Rewrite(n) => parts.get(n).is_some_and(|p| copy_dsts.contains(n) || !p.by_address),
            _ => true,
        });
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
        // A held capture is the outer frame's to release on a panic, as a
        // `mutate` parameter's slot is the caller's.
        caller_slots: slots.iter().chain(held_captures.iter()).chain(held_aggregates.iter()).copied().collect(),
        moved_parts: ownership::MovedParts {
            into_two_fields,
            may_hold: may_hold
                .iter()
                .map(|(n, ps)| (*n, ps.iter().map(|p| slot_of(&read_from, p.root, p.offset)).collect()))
                .collect(),
            slots: parts
            .iter()
            .map(|(n, p)| {
                let (root, offset) = slot_of(&read_from, p.root, p.offset);
                (*n, (root, offset, copy_dsts.contains(n) || !p.by_address))
            })
            .collect(),
        },
        by_reference: func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::ClosureCreate { captures, .. } | MirStmtKind::EnsureHookRegister { captures, .. } => Some(captures),
                _ => None,
            })
            .flatten()
            .filter(|c| c.by_ref)
            .map(|c| c.local_id)
            .collect(),
    };
    let mut def_count: HashMap<LocalId, usize> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let Some(d) = uses::stmt_def(stmt) {
            *def_count.entry(d).or_default() += 1;
        }
    }
    let multi_def: HashSet<LocalId> = def_count.into_iter().filter(|(_, n)| *n > 1).map(|(d, _)| d).collect();
    // Slots the caller reads again after this frame returns: a `mutate`
    // parameter's and a held capture's.
    let callers: HashSet<LocalId> =
        slots.iter().chain(held_captures.iter()).chain(held_aggregates.iter()).copied().collect();
    // Values this frame hands on somewhere, with every name copied to or
    // from them and every value joined into them.
    let joins: Vec<(LocalId, LocalId)> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match &st.kind {
            MirStmtKind::Phi { dst, args } => Some((*dst, args)),
            _ => None,
        })
        .flat_map(|(dst, args)| args.iter().filter_map(move |(_, op)| uses::operand_local(op).map(|a| (dst, a))))
        .collect();
    let handed: HashSet<LocalId> = {
        let mut h: HashSet<LocalId> = facts
            .events
            .iter()
            .flatten()
            .flatten()
            .filter_map(|e| match e {
                Event::HandOver(id) => Some(*id),
                _ => None,
            })
            .chain(func.blocks.iter().filter_map(|b| match &b.terminator.kind {
                MirTerminatorKind::Return { value: Some(MirOperand::Local(id)) }
                | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(id)), .. } => Some(*id),
                _ => None,
            }))
            .collect();
        loop {
            let before = h.len();
            for (dst, src) in &copies {
                if h.contains(dst) || h.contains(src) {
                    h.insert(*dst);
                    h.insert(*src);
                }
            }
            for (dst, arg) in &joins {
                if h.contains(dst) {
                    h.insert(*arg);
                }
            }
            if h.len() == before {
                break h;
            }
        }
    };
    // Where what the frame holds for its caller goes back: a `return`, or a
    // cleanup return with nothing left to run. A cleanup return's chain (the
    // `ensure` bodies) runs after it, and may still write a `mutate` slot, so
    // there the slots go back where the last body ends. Handed back at the
    // cleanup return, the slot was ours no more inside the ensure body: the
    // caller's old value leaked and the new one was freed on its way out
    // (#2185). Handed back at the end of each body, a later body didn't
    // release what an earlier one wrote before writing over it.
    let chain_exits = ownership::chain_exits(func);
    let gives_back = |block: &MirBlock| match &block.terminator.kind {
        MirTerminatorKind::Return { .. } => true,
        MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => cleanup_chain.is_empty(),
        MirTerminatorKind::Unreachable => chain_exits.contains(&block.id),
        _ => false,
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
            let mut read: Vec<LocalId> = names.iter().copied().filter(|n| uses::stmt_reads(stmt, *n)).collect();
            for c in reaches.keys().filter(|c| uses::stmt_reads(stmt, **c)) {
                read.extend(reaches[c].iter().filter(|s| !read.contains(s)).copied().collect::<Vec<_>>());
            }
            reads.push(read);
            // Zeroing a slot starts a new value in it, so whatever it held is
            // dead there. Without the kill a slot remade each loop turn read
            // as live around the loop, and each turn's value leaked.
            if let MirStmtKind::ZeroAggregate { local } = &stmt.kind {
                kills.push(Some(*local).filter(|l| names.contains(l)).into_iter().collect());
                continue;
            }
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
            term.extend(lent.get(id).into_iter().flatten().map(|v| Event::HandOver(*v)));
        }
        if gives_back(block) {
            term.extend(
                slots.iter().chain(held_captures.iter()).chain(held_aggregates.iter()).map(|s| Event::HandOver(*s)),
            );
        }
        // A field read out of a struct and joined with other values (`if c {
        // h.label } else { Tag(…) }`, or an inlined `return h.label` beside
        // another `return`) leaves the struct on its way into the join: the
        // field is emptied there and what the join holds is a value of its
        // own on this path too, so the join owns and releases it on every
        // path. Left as a part, the join held something of `h` on one path
        // and a new value on the other, took neither over, and leaked one of
        // them. Only on a plain jump: a branch would move the field out on
        // the path that doesn't reach the join as well.
        if let MirTerminatorKind::Goto { target } = &block.terminator.kind {
            let mut into: Vec<LocalId> = Vec::new();
            if let Some(succ) = func.blocks.iter().find(|b| b.id == *target) {
                for stmt in &succ.statements {
                    let MirStmtKind::Phi { args, .. } = &stmt.kind else { continue };
                    into.extend(
                        args.iter().filter(|(from, _)| *from == block.id).filter_map(|(_, op)| uses::operand_local(op)),
                    );
                }
            }
            // A name written on several paths is a join too. It takes the
            // field when this block's last write to it reads the field.
            let mut last_write: HashSet<LocalId> = HashSet::new();
            for stmt in block.statements.iter().rev() {
                let Some(dst) = uses::stmt_def(stmt).filter(|d| last_write.insert(*d)) else { continue };
                let reads_part = match &stmt.kind {
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(src)), .. } => parts.contains_key(src),
                    MirStmtKind::Assign { rvalue: MirRValue::Field { .. }, .. } => true,
                    _ => false,
                };
                if reads_part && multi_def.contains(&dst) && !into.contains(&dst) {
                    into.push(dst);
                }
            }
            // Only when nothing reads those bytes of the struct afterwards: a
            // later read (`assert a.inner?.v?` twice) means the join only
            // looked at the field, and taking it would leave the next read
            // an empty slot.
            //
            // A slot the caller reads again (a held capture, a `mutate`
            // parameter) is always read afterwards, so its field leaves only
            // when the join is handed on. A `for` body's `let x = if c { h.v }
            // else { [] }` only looked at `h.v`, yet emptied it for the next
            // turn and for the frame.
            // Not the filled side of `if c { h.tags } else { none }`, joined
            // by a phi or by a name written on both paths (an inlined `take
            // self` method's `if self is A(a) { return a } return none`):
            // reads of the join's payload are reads of `h.tags` where it
            // sits, so taking the field into the option here as well moved
            // it twice and freed it twice.
            // A copy of such a join is one too: `let r = if n > 5 { made() }
            // else { x }` copies `x` on its way into the second join, and
            // taking the field into that copy gave all of `h` away on the
            // path where `x` was none, so nothing freed `h`.
            let joined_with_none = |p: &LocalId| {
                let mut seen: HashSet<LocalId> = HashSet::new();
                let mut at = *p;
                while seen.insert(at) {
                    if joins_as_field.contains(&at) {
                        return true;
                    }
                    let mut src = None;
                    for s in func.blocks.iter().flat_map(|b| &b.statements) {
                        match &s.kind {
                            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } if *dst == at => {
                                if empty_side.contains(v) {
                                    return true;
                                }
                                src = Some(*v);
                            }
                            // The join itself.
                            MirStmtKind::Phi { dst, args } if *dst == at => {
                                if args.iter().any(|(_, op)| uses::operand_local(op).is_some_and(|a| empty_side.contains(&a))) {
                                    return true;
                                }
                            }
                            _ => {}
                        }
                    }
                    match src {
                        Some(v) => at = v,
                        None => return false,
                    }
                }
                false
            };
            for p in into.into_iter().filter(|p| parts.contains_key(p) && !joined_with_none(p)) {
                let part = parts[&p];
                let (root, offset) = slot_of(&read_from, part.root, part.offset);
                let read_after = if callers.contains(&root) {
                    !handed.contains(&p)
                } else {
                    bytes_read_after(func, *target, root, offset, part.size, &copies)
                };
                if !read_after {
                    term.push(Event::Remake { dst: p, srcs: vec![p] });
                }
            }
        }
        facts.terminator_events.push(term);
        // A caller's slot and a held capture go back at every `return`, so
        // what they hold is needed until then. Not counted as read there, a
        // `mutate` slot refilled on one path (`if c { t = … }`) met the
        // untouched one at the join as two values nothing needed: each was
        // released on its way in, and the caller got its slot back freed
        // (#2181).
        let returns = gives_back(block);
        facts.terminator_reads.push(
            names
                .iter()
                .copied()
                .filter(|n| uses::terminator_reads(&block.terminator, *n) || (returns && (slots.contains(n) || held_captures.contains(n) || held_aggregates.contains(n))))
                .collect(),
        );
    }

    let plan = ownership::plan(func, &facts);
    // Before the unwind pass shifts statements: positions are in `func` as it is now.
    let taken = takes_from_parts(func, &read_from, &frame.ty_of);
    // A box lent its value frees its block alone; the value is the frame's.
    let drop_of = |local: LocalId| {
        vec![MirStmt::dummy(match lent.contains_key(&local) {
            true => MirStmtKind::InterfaceDrop { interface_object: local, release: crate::BoxRelease::Borrows },
            false => MirStmtKind::Drop { local },
        })]
    };
    let guards = ownership::Guards::new(func, &plan);
    let (shifted, unwind_edges) =
        ownership::place_unwind(func, plan.unwind, &guards, &mut |_: &mut MirFunction, name: LocalId, _| {
            drop_of(name)
        });

    // A field handed on leaves its slot empty, so the struct's drop skips it.
    let mut clears: Vec<(usize, usize, Vec<MirStmt>)> = taken;
    for ownership::MovedOut { block: bi, at: si, name, holders, guard, unless, field } in &plan.moved_out {
        // Emptied where the name holds the field rather than a value of its
        // own (`part_or_own`): the field where it sits in the struct.
        let slot = match field {
            Some(at) => may_hold.get(name).into_iter().flatten().find(|p| slot_of(&read_from, p.root, p.offset) == *at),
            None => parts.get(name),
        };
        let Some(&Part { root, offset, size, by_address }) = slot else { continue };
        let (root, offset) = slot_of(&read_from, root, offset);
        let mut copies: Vec<LocalId> =
            holders.iter().copied().filter(|h| frame.ty_of.get(h) == frame.ty_of.get(&root)).collect();
        if !copies.contains(&root) {
            copies.push(root);
        }
        let empty: Vec<MirStmt> = copies.into_iter().flat_map(|addr| zero_stores(addr, offset, size)).collect();
        // A part read by address is the field's own bytes: the statement
        // that hands it on reads them, so they're emptied after it. At a
        // `return` the value handed back is a copy lowering made already.
        let len = func.blocks[*bi].statements.len();
        // A copy of such a part has bytes of its own, so its slot is emptied
        // ahead of the statement, like any other part's: ahead of the struct's
        // release too, where a scope's end splits the field off.
        let at = if by_address && !copy_dsts.contains(name) && *si < len { si + 1 } else { *si };
        // A name that is itself an option wrapping the field holds it only
        // where it is `some`: on its `none` path no flag is set either, and
        // emptying the field there left it to nobody (`v.push(x)` after `let
        // x = if k == 0 { h.tags } else if k == 1 { made() } else { none }`).
        let empty = match frame.ty_of.get(name) {
            Some(MirType::Option(_)) if field.is_some() && !empty.is_empty() => {
                let next = func.locals.iter().map(|l| l.id.0).max().map_or(0, |m| m + 1);
                let (tag, some) = (LocalId(next), LocalId(next + 1));
                func.locals.push(crate::MirLocal { id: tag, name: None, ty: MirType::U8, is_param: false });
                func.locals.push(crate::MirLocal { id: some, name: None, ty: MirType::Bool, is_param: false });
                vec![
                    MirStmt::dummy(MirStmtKind::Assign {
                        dst: tag,
                        rvalue: MirRValue::EnumTag { value: MirOperand::Local(*name) },
                    }),
                    MirStmt::dummy(MirStmtKind::Assign {
                        dst: some,
                        rvalue: MirRValue::BinaryOp {
                            op: crate::BinOp::Eq,
                            left: MirOperand::Local(tag),
                            right: MirOperand::Constant(crate::MirConst::Int(0)),
                        },
                    }),
                    MirStmt::dummy(MirStmtKind::Guarded { flag: some, body: empty }),
                ]
            }
            _ => empty,
        };
        let empty = guards.wrap_unless(func, unless, empty);
        clears.push((*bi, at, guards.wrap(*guard, empty)));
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

/// A value read out of a field of `root`, `size` bytes at `offset`.
/// `by_address`: the read names the field's own bytes rather than a copy.
#[derive(Clone, Copy)]
struct Part {
    root: LocalId,
    offset: u32,
    size: u32,
    by_address: bool,
}

impl Part {
    fn same_slot(&self, other: &Part) -> bool {
        self.root == other.root && self.offset == other.offset && self.size == other.size
    }
}

/// Where `offset` in `root` really sits. A field of a field reads the outer
/// field into a copy first, so the slot is in the value that copy came from
/// (`_18 = _16.0; _19 = _18.0` puts `_19` in `_16`, offsets added).
fn slot_of(read_from: &HashMap<LocalId, (LocalId, u32)>, mut root: LocalId, mut offset: u32) -> (LocalId, u32) {
    while let Some(&(base, at)) = read_from.get(&root) {
        offset += at;
        root = base;
    }
    (root, offset)
}

/// Whether code reachable from `from` reads `size` bytes at `offset` in
/// `root` or in a copy of it. A field read elsewhere in the struct doesn't
/// count; anything else that reads the whole value does.
fn bytes_read_after(
    func: &MirFunction,
    from: BlockId,
    root: LocalId,
    offset: u32,
    size: u32,
    copies: &[(LocalId, LocalId)],
) -> bool {
    let mut holders: HashSet<LocalId> = HashSet::from([root]);
    loop {
        let before = holders.len();
        for (dst, src) in copies {
            if holders.contains(dst) || holders.contains(src) {
                holders.insert(*dst);
                holders.insert(*src);
            }
        }
        if holders.len() == before {
            break;
        }
    }
    let stmts = || func.blocks.iter().flat_map(|b| b.statements.iter());
    let tokens: HashSet<LocalId> = stmts()
        .filter_map(|st| match &st.kind {
            MirStmtKind::ResourceRegister { dst, slot: Some(slot), .. } if holders.contains(slot) => Some(*dst),
            _ => None,
        })
        .collect();
    let consumed_flag: HashSet<LocalId> = stmts()
        .filter_map(|st| match &st.kind {
            MirStmtKind::Call { dst: Some(dst), func: f, args } if f.is_native(crate::RESOURCE_IS_CONSUMED) => {
                args.first().and_then(uses::operand_local).filter(|t| tokens.contains(t)).map(|_| *dst)
            }
            _ => None,
        })
        .collect();
    let overlaps = |at: u32, n: u32| at < offset + size && offset < at + n;
    // A holder written again holds another value from there on (the next
    // trip round a loop), so the walk carries the holders still current.
    let mut seen: HashSet<(BlockId, Vec<LocalId>)> = HashSet::new();
    let mut start: Vec<LocalId> = holders.into_iter().collect();
    start.sort_by_key(|l| l.0);
    let mut work = vec![(from, start)];
    while let Some((id, mut live)) = work.pop() {
        if live.is_empty() || !seen.insert((id, live.clone())) {
            continue;
        }
        let Some(block) = func.blocks.iter().find(|b| b.id == id) else { continue };
        for stmt in &block.statements {
            let field_read = match &stmt.kind {
                MirStmtKind::Assign {
                    rvalue: MirRValue::Field { base: MirOperand::Local(base), byte_offset: Some(at), access, .. },
                    ..
                } if live.contains(base) => Some(match access {
                    FieldAccess::Word => (*at, 8),
                    FieldAccess::Sized(n) | FieldAccess::InPlace(n) | FieldAccess::InRegister(n) => (*at, *n),
                }),
                _ => None,
            };
            // Building a fresh value in a holder's slot writes it. Popping an
            // `ensure` hook only keeps the value alive for the hook, which
            // asks whether it was consumed before it reads anything.
            let writes = match &stmt.kind {
                MirStmtKind::EnsureHookPop { .. } => true,
                MirStmtKind::ZeroAggregate { local } if live.contains(local) => {
                    live.retain(|h| h != local);
                    continue;
                }
                MirStmtKind::Store { addr, value, .. } => {
                    live.contains(addr) && uses::operand_local(value).is_none_or(|v| !live.contains(&v))
                }
                _ => false,
            };
            match field_read {
                _ if writes => {}
                Some((at, n)) if overlaps(at, n) => return true,
                Some(_) => {}
                None if live.iter().any(|h| uses::stmt_reads(stmt, *h)) => return true,
                None => {}
            }
            if let Some(d) = uses::stmt_def(stmt) {
                live.retain(|h| *h != d);
            }
        }
        if live.iter().any(|h| uses::terminator_reads(&block.terminator, *h)) {
            return true;
        }
        // An `ensure` body starts by asking whether its value was consumed
        // and runs only if not; the checker rejects one that reads a moved
        // value, so the walk takes only the consumed edge.
        if let MirTerminatorKind::Branch { cond: MirOperand::Local(c), then_block, .. } = &block.terminator.kind {
            if consumed_flag.contains(c) {
                work.push((*then_block, live.clone()));
                continue;
            }
        }
        work.extend(crate::analysis::cfg::successors(&block.terminator).into_iter().map(|s| (s, live.clone())));
    }
    false
}

/// `let (n, list) = t` takes `list` out of `t`'s own bytes. When `t` was read
/// out of something else (`if o? as t`, `Pair(t) =>`), `t` is a copy of
/// part of `o`, and `o` still held `list` after the take: `o` freed it at the
/// end of the frame while `list` was in use or already handed on. So the
/// take empties the same bytes in every slot `t` was read from.
fn takes_from_parts(
    func: &MirFunction,
    read_from: &HashMap<LocalId, (LocalId, u32)>,
    ty_of: &HashMap<LocalId, MirType>,
) -> Vec<(usize, usize, Vec<MirStmt>)> {
    let mut addr_of: HashMap<LocalId, (LocalId, u32)> = HashMap::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            if let MirStmtKind::Assign {
                dst,
                rvalue:
                    MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Add,
                        left: MirOperand::Local(base),
                        right: MirOperand::Constant(crate::MirConst::Int(at)),
                    },
            } = &stmt.kind
            {
                addr_of.insert(*dst, (*base, *at as u32));
            }
        }
    }
    let mut out = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (si, stmt) in block.statements.iter().enumerate() {
            let MirStmtKind::Call { func: callee, args, .. } = &stmt.kind else { continue };
            if !callee.is_native(crate::runtime_ops::FIELD_TAKE) {
                continue;
            }
            let addr = args.first().and_then(uses::operand_local);
            let size = match args.get(1) {
                Some(MirOperand::Constant(crate::MirConst::Int(n))) => *n as u32,
                _ => continue,
            };
            let Some(&(mut slot, mut offset)) = addr.and_then(|a| addr_of.get(&a)) else { continue };
            // Every slot on the way to the root, then the ones of the root's
            // type: a whole copy of it (an inlined argument) is released as
            // it, a field copy on the way is not and can't be written.
            let mut chain = Vec::new();
            while let Some(&(base, at)) = read_from.get(&slot) {
                offset += at;
                slot = base;
                chain.push((slot, offset));
            }
            let root_ty = ty_of.get(&slot);
            let empty: Vec<MirStmt> = chain
                .into_iter()
                .filter(|(l, _)| ty_of.get(l) == root_ty)
                .flat_map(|(l, at)| zero_stores(l, at, size))
                .collect();
            if !empty.is_empty() {
                out.push((bi, si + 1, empty));
            }
        }
    }
    out
}

/// The value `stmt` stores as the payload of `root`, a temporary `T?`
/// lowering is building around it.
fn wrapped_part(temps: &HashSet<LocalId>, frame: &Frame, stmt: &MirStmt, root: LocalId) -> Option<LocalId> {
    let MirStmtKind::Store { value: MirOperand::Local(v), offset, .. } = &stmt.kind else { return None };
    let Some(MirType::Option(inner)) = frame.ty_of.get(&root) else { return None };
    (temps.contains(&root) && *offset > 0 && frame.kind(v) == Some(Kind::Moves) && frame.ty_of.get(v) == Some(&**inner)).then_some(*v)
}

/// Stores that zero `size` bytes at `offset` in `addr`, the widest first: an
/// emptied slot holds the value that frees as nothing.
pub(crate) fn zero_stores(addr: LocalId, offset: u32, size: u32) -> Vec<MirStmt> {
    let mut out = Vec::new();
    let mut at = 0;
    for width in [8u32, 4, 2, 1] {
        while size - at >= width {
            out.push(MirStmt::dummy(MirStmtKind::Store {
                addr,
                offset: offset + at,
                value: MirOperand::Constant(crate::MirConst::Int(0)),
                store_size: width,
                field: None,
            }));
            at += width;
        }
    }
    out
}

/// A `mutate` argument: the callee may release what the slot holds and store
/// a new value. Passed as an address into a name (`swap(mutate w.items)`),
/// the write lands in that name's slot, the same as a field store there.
///
/// Only a slot the callee was given the address of can get a new value. A
/// `Vec` or `Map` handed over as the word it is (`w.items.remove_where(f)`
/// into a Rask-bodied `mutate self`) is changed inside its header; every name
/// holding that word still names it, so the call changes nothing here. Read
/// as a rewrite, the field counted as moved out at the call and the struct
/// was left empty; read as a write-through, the word loaded for the call
/// became the vector's only owner, so a closure that loaded it from a
/// capture freed the caller's vector.
fn mutated_through(arg: &MirOperand, ref_of: &HashMap<LocalId, LocalId>, frame: &Frame, ev: &mut Vec<Event>) {
    let Some(a) = uses::operand_local(arg) else { return };
    if frame.tracked(&a) {
        if frame.by_address(&a) {
            ev.push(Event::Rewrite(a));
            ev.push(Event::WriteThrough(a));
        }
    } else if let Some(root) = ref_of.get(&a).copied().filter(|r| frame.tracked(r)) {
        ev.push(Event::Rewrite(root));
        if frame.by_address(&root) {
            ev.push(Event::WriteThrough(root));
        }
    }
}

/// Names whose address this statement puts somewhere the pass can't follow:
/// into a struct field, an optional, a closure's captures, or a cast. Any
/// write through that pointer later (`w.p.replace(v)`, a closure doing it)
/// lands in the name's slot with nothing here to see it, so from now on the
/// slot is where the value is and every copy made before is stale. Left
/// alone, `let w = Wrap(p: &b)` then `w.p.replace(..)` freed the old value
/// twice: once as what `replace` handed back, once through a stale copy of
/// `b` the drop had settled on.
fn pointer_escapes(stmt: &MirStmt, ref_of: &HashMap<LocalId, LocalId>, frame: &Frame) -> Vec<LocalId> {
    let root = |a: &LocalId| ref_of.get(a).copied().filter(|r| is_address(frame.ty_of.get(a)) && frame.tracked(r));
    let of = |op: &MirOperand| uses::operand_local(op).and_then(|a| root(&a));
    match &stmt.kind {
        MirStmtKind::Store { value, .. } | MirStmtKind::ArrayStore { value, .. } => of(value).into_iter().collect(),
        MirStmtKind::ClosureCreate { captures, .. } => captures.iter().filter_map(|c| root(&c.local_id)).collect(),
        MirStmtKind::Assign { dst, rvalue } => match rvalue {
            MirRValue::Use(op) if !is_address(frame.ty_of.get(dst)) => of(op).into_iter().collect(),
            MirRValue::WrapSome(op) | MirRValue::Cast { value: op, .. } | MirRValue::Bitcast { value: op, .. } => {
                of(op).into_iter().collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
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
    // A sync box's payload that lives in its own storage is bound by its
    // address: the name is the box's slot, not a copy of it.
    let in_place = matches!(fref.abi.ret, crate::call_abi::RetAdapt::BoxPayloadPtr) && frame.by_address(&dst);
    match (kind, viewed) {
        (Kind::Counted, Some(_)) if !in_place => copied(dst, ev, after),
        (_, Some(base)) if frame.named(&base) => ev.push(Event::View { dst, base }),
        (_, Some(_)) => ev.push(Event::Other(dst)),
        (_, None) if fref.returns_a_view() => ev.push(Event::Other(dst)),
        _ => {
            ev.push(Event::Make(dst));
            // A value of its own that reads through its arguments (a map's
            // entries): they stay needed while it lives.
            if fref.points_into_args {
                for base in args.iter().filter_map(uses::operand_local).filter(|a| frame.tracked(a)) {
                    ev.push(Event::ViewAlso { dst, base });
                }
            }
        }
    }
}
