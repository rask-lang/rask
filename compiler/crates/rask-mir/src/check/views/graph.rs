// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A borrowing task and the code beside it may share a rack for reading
//! (mem.racks/RK16). Following a link and reading a node write nothing, so
//! both sides may do that at once. Two things write the rack's shared state,
//! and neither side may do them while the other names the rack: a write
//! through a link or into the rack (a node field, an insert, a delete), and
//! storing a link, since every stored link is recorded with its rack so a
//! delete can find it (RK15).
//!
//! `n1` and `n2` may name the same node, so `{ n1.hp = 5 }` in a task beside
//! `println("{n2.hp}")` races even though no variable is shared.

use crate::FuncId;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::tasks::{beside, footprint_closures};
use super::{Frame, Modes, Program};
use crate::analysis::uses;
use crate::check::Finding;
use rask_ast::Span;

use crate::{link_slots, rack_holding_structs, ContainerKind, FieldTypes, LocalId, MirRValue, MirStmt, MirStmtKind, MirType};

fn fn_in(ty: &MirType, structs: &HashSet<u32>, enums: &HashSet<u32>) -> bool {
    match ty {
        MirType::FuncPtr(_) => true,
        MirType::Struct(id) => structs.contains(&id.id),
        MirType::Enum(id) => enums.contains(&id.id),
        MirType::Tuple(parts) | MirType::Union(parts) => parts.iter().any(|p| fn_in(p, structs, enums)),
        MirType::Array { elem, .. } | MirType::Option(elem) | MirType::Heap(elem) => fn_in(elem, structs, enums),
        MirType::Result { ok, err } => fn_in(ok, structs, enums) || fn_in(err, structs, enums),
        _ => false,
    }
}

fn fn_holding_layouts(fields: &FieldTypes) -> (HashSet<u32>, HashSet<u32>) {
    let (mut structs, mut enums) = (HashSet::new(), HashSet::new());
    loop {
        let before = structs.len() + enums.len();
        for (id, tys) in fields.structs.iter().enumerate() {
            if tys.iter().any(|t| fn_in(t, &structs, &enums)) {
                structs.insert(id as u32);
            }
        }
        for (id, variants) in fields.variants.iter().enumerate() {
            if variants.iter().flatten().any(|t| fn_in(t, &structs, &enums)) {
                enums.insert(id as u32);
            }
        }
        if structs.len() + enums.len() == before {
            return (structs, enums);
        }
    }
}

/// What tells a value that reaches a rack from one that doesn't.
pub struct Edges {
    fields: FieldTypes,
    rack_holders: HashSet<u32>,
    /// Struct and enum layouts holding a function value by value.
    fn_structs: HashSet<u32>,
    fn_enums: HashSet<u32>,
}

impl Edges {
    pub fn new(fields: FieldTypes) -> Self {
        let (fn_structs, fn_enums) = fn_holding_layouts(&fields);
        Edges { rack_holders: rack_holding_structs(&fields), fn_structs, fn_enums, fields }
    }

    pub fn fields(&self) -> &FieldTypes {
        &self.fields
    }

    /// Whether a value of this type can hold a closure inline: bare, or in a
    /// field, variant, tuple, array, optional or result. A collection's
    /// elements don't show in its type, so a `Vec` answers no.
    pub(super) fn holds_fn(&self, ty: &MirType) -> bool {
        fn_in(ty, &self.fn_structs, &self.fn_enums)
    }

    /// A link, or a value holding one where a store would record it.
    fn holds_link(&self, ty: &MirType) -> bool {
        ty.as_link().is_some() || !link_slots(ty, &self.fields).is_empty()
    }

    pub(super) fn holds_rack(&self, ty: &MirType) -> bool {
        crate::holds_rack(ty, &self.rack_holders)
    }

    /// Do the bytes `[off, off + len)` of a value of type `ty` hold a rack?
    /// A struct says where by its checker-typed fields, so a
    /// `Vec<Rack<T>>` field counts and a `Vec<i64>` one doesn't. `None`
    /// when the type doesn't say (a bare `Vec`).
    pub(super) fn holds_rack_at(&self, ty: &MirType, off: u32, len: u32) -> Option<bool> {
        match ty {
            MirType::Struct(id) => {
                Some(self.fields.struct_racks(id.id).iter().any(|&(o, l)| o < off.saturating_add(len) && off < o.saturating_add(l)))
            }
            t if self.holds_rack(t) => Some(true),
            t if self.rack_free(t) => Some(false),
            _ => None,
        }
    }

    /// Can a value of this type be shown to hold no rack? A `Vec` or `Map`
    /// can't: its MIR type doesn't say what it holds. Nor can a pointer.
    pub(super) fn rack_free(&self, ty: &MirType) -> bool {
        fn free(fields: &FieldTypes, ty: &MirType, seen: &mut HashSet<u32>) -> bool {
            match ty {
                t if t.is_plain_scalar() || t.as_link().is_some() => true,
                MirType::Buffer => true,
                MirType::Struct(id) => {
                    !seen.insert(id.id)
                        || fields.structs.get(id.id as usize).is_some_and(|tys| tys.iter().all(|t| free(fields, t, seen)))
                }
                MirType::Tuple(parts) => parts.iter().all(|p| free(fields, p, seen)),
                MirType::Array { elem, .. } | MirType::Option(elem) => free(fields, elem, seen),
                MirType::Result { ok, err } => free(fields, ok, seen) && free(fields, err, seen),
                _ => false,
            }
        }
        free(&self.fields, ty, &mut HashSet::new())
    }

    /// The node layouts of the racks a value of this type holds, `None`
    /// for a rack whose node layout isn't known here. Empty when it holds
    /// none: handing such a value away frees no rack's nodes.
    pub(super) fn rack_nodes(&self, ty: &MirType) -> Vec<Option<crate::StructLayoutId>> {
        fn walk(fields: &FieldTypes, ty: &MirType, seen: &mut HashSet<u32>, out: &mut Vec<Option<crate::StructLayoutId>>) {
            match ty {
                MirType::Container(ContainerKind::Rack(node)) => {
                    if !out.contains(node) {
                        out.push(*node);
                    }
                }
                MirType::Struct(id) => {
                    if seen.insert(id.id) {
                        for t in fields.structs.get(id.id as usize).into_iter().flatten() {
                            walk(fields, t, seen, out);
                        }
                    }
                }
                MirType::Tuple(parts) => parts.iter().for_each(|p| walk(fields, p, seen, out)),
                MirType::Array { elem, .. } | MirType::Option(elem) => walk(fields, elem, seen, out),
                MirType::Result { ok, err } => {
                    walk(fields, ok, seen, out);
                    walk(fields, err, seen, out);
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        if self.holds_rack(ty) || matches!(ty, MirType::Tuple(_) | MirType::Array { .. } | MirType::Result { .. }) {
            walk(&self.fields, ty, &mut HashSet::new(), &mut out);
        }
        out
    }

    /// The node layouts of the required links (`Link<T>`, no `?`) a value of
    /// this type holds as its own: a tuple or array element, a generic
    /// struct's field, or what a `Heap` holds. A delete has no `none` to set those to, so they are
    /// local links the checker guards (mem.racks/RK5). Empty for a bare
    /// link, and for a `Link<T>?`, which the rack nulls.
    pub(super) fn required_links(&self, ty: &MirType) -> Vec<crate::StructLayoutId> {
        crate::required_links(ty, &self.fields)
    }

    /// Does a value of this type reach a rack's nodes?
    pub(super) fn reaches(&self, ty: &MirType) -> bool {
        self.holds_link(ty) || self.holds_rack(ty)
    }
}

/// Per function, the first way its body writes a rack's shared state,
/// followed through the calls it makes, and through the function values it
/// is handed: `run(stash, a)` stores a link when `run` calls `stash`.
#[derive(Default)]
pub struct GraphWrites {
    /// What the write is, and the statement in that body that makes it.
    by_fn: HashMap<FuncId, (&'static str, Span)>,
    /// The function parameters each function may call: itself, or by
    /// handing one on to a function that does.
    calls: HashMap<FuncId, BTreeSet<usize>>,
}

impl GraphWrites {
    pub(super) fn get(&self, body: &FuncId) -> Option<&'static str> {
        self.by_fn.get(body).map(|w| w.0)
    }
}

pub(super) fn graph_writes_of(frames: &[Frame], edges: &Edges) -> GraphWrites {
    let mut out = GraphWrites { by_fn: HashMap::new(), calls: param_calls(frames) };
    loop {
        let mut changed = false;
        for frame in frames {
            if out.by_fn.contains_key(&frame.func.id) {
                continue;
            }
            let hit = frame.func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| writes(frame, s, edges, &out).map(|w| (w, s.span)));
            if let Some(what) = hit {
                out.by_fn.insert(frame.func.id, what);
                changed = true;
            }
        }
        if !changed {
            return out;
        }
    }
}

/// The function parameter `l` is, or a once-assigned copy of.
fn fn_param(frame: &Frame, mut l: LocalId) -> Option<usize> {
    for _ in 0..8 {
        if let Some(i) = frame.func.params.iter().position(|p| p.id == l) {
            return matches!(frame.func.params[i].ty, MirType::FuncPtr(_)).then_some(i);
        }
        l = *frame.copied_from.get(&l)?;
    }
    None
}

fn param_calls(frames: &[Frame]) -> HashMap<FuncId, BTreeSet<usize>> {
    let mut out: HashMap<FuncId, BTreeSet<usize>> = HashMap::new();
    loop {
        let mut changed = false;
        for frame in frames {
            let mut mine = BTreeSet::new();
            for stmt in frame.func.blocks.iter().flat_map(|b| &b.statements) {
                match &stmt.kind {
                    MirStmtKind::ClosureCall { closure, .. } => mine.extend(fn_param(frame, *closure)),
                    MirStmtKind::Call { func, args, .. } => {
                        for &k in func.func_id().and_then(|id| out.get(&id)).into_iter().flatten() {
                            mine.extend(args.get(k).and_then(uses::operand_local).and_then(|a| fn_param(frame, a)));
                        }
                    }
                    _ => {}
                }
            }
            if !mine.is_empty() && out.get(&frame.func.id) != Some(&mine) {
                out.insert(frame.func.id, mine);
                changed = true;
            }
        }
        if !changed {
            return out;
        }
    }
}

/// How one statement writes a rack's shared state, if it does.
fn writes(frame: &Frame, stmt: &MirStmt, edges: &Edges, summary: &GraphWrites) -> Option<&'static str> {
    let ty = |l: LocalId| frame.func.local_ty(l);
    let is_link = |l: LocalId| ty(l).is_some_and(|t| t.as_link().is_some());
    match &stmt.kind {
        MirStmtKind::Store { addr, .. } if is_link(*addr) || is_link(frame.place(*addr).root) => {
            Some("this writes through a link")
        }
        MirStmtKind::Call { func, args, .. } => {
            let local = |k: usize| args.get(k).and_then(uses::operand_local);
            if let Some(shape) = func.shape {
                if shape.stores_link() {
                    return Some("this stores a link");
                }
                let into_rack = local(0).and_then(ty).is_some_and(|t| edges.holds_rack(t));
                if into_rack && (shape.effects().resizes().is_some() || shape.effects().takes_elements()) {
                    return Some("this changes the rack");
                }
                // A link pushed into a vector or a map is recorded with its
                // rack, as a field store is.
                let into_container =
                    local(0).and_then(ty).is_some_and(|t| matches!(t, MirType::Container(ContainerKind::Vec | ContainerKind::Map)));
                let gives_link =
                    (1..args.len()).any(|k| shape.gives(k) && local(k).and_then(ty).is_some_and(|t| edges.holds_link(t)));
                if into_container && gives_link {
                    return Some("this stores a link");
                }
            }
            // A function value handed to a callee that calls it runs there.
            let handed = func.func_id().and_then(|id| summary.calls.get(&id)).into_iter().flatten().find_map(|&k| {
                let a = local(k)?;
                footprint_closures(frame, a).into_iter().find_map(|c| summary.get(&frame.closure_fn[&c].0))
            });
            func.func_id().and_then(|id| summary.get(&id)).or(handed)
        }
        MirStmtKind::ClosureCall { closure, .. } => {
            footprint_closures(frame, *closure).into_iter().find_map(|c| summary.get(&frame.closure_fn[&c].0))
        }
        _ => None,
    }
}

/// A rack's life ending at `stmt` in this frame: freed, given away, or
/// replaced. Every node a link on the other side reads goes with it. Any
/// rack counts, as for an insert: a node can link into a rack of another
/// node type, so the type alone doesn't clear one. Only
/// the frame's own statements: a callee freeing a rack it made frees no
/// rack the task can see.
fn ends_rack(frame: &Frame, stmt: &MirStmt, program: &Program, modes: &Modes) -> Option<&'static str> {
    let edges = &program.edges;
    let func = frame.func;
    let holds = |l: LocalId| func.rack_locals.contains(&l) || func.local_ty(l).is_some_and(|t| edges.holds_rack(t));
    // A variable's rack: `let t = Rack.new()` hands a fresh one to `t`.
    if frame.gives_whole(stmt, modes).into_iter().any(|l| func.moving_locals.contains_key(&l) && holds(l)) {
        return Some(match stmt.kind {
            MirStmtKind::Drop { .. } => "this frees the rack",
            _ => "this gives the rack away",
        });
    }
    match &stmt.kind {
        // `r = Rack.new()` frees the rack `r` held. A variable assigned
        // once is being made, not replaced.
        MirStmtKind::Assign { dst, .. } if holds(*dst) && func.moving_locals.contains_key(dst) => {
            let assigned = func
                .blocks
                .iter()
                .flat_map(|b| &b.statements)
                .filter(|s| matches!(&s.kind, MirStmtKind::Assign { dst: d, .. } if d == dst))
                .count();
            (assigned > 1).then_some("this replaces the rack and frees the old one")
        }
        // `h.r = Rack.new()` releases the rack the field held first.
        // A `Vec<Rack<T>>` field's slot type is a bare `vec`, so the struct's
        // checked field types say whether it holds racks.
        MirStmtKind::ReleaseSlot { addr, offset, ty } if edges.holds_rack(ty) || slot_holds_rack(frame, edges, *addr, *offset) => {
            Some("this replaces the rack and frees the old one")
        }
        // `racks.clear()`, `racks[0] = Rack.new()`, `racks.pop()`: a call
        // that changes a collection of racks can free one or hand it out.
        // Only adding one (`push`, `insert`) keeps every rack it held (#3009).
        MirStmtKind::Call { func: f, args, .. } => {
            if args
                .iter()
                .enumerate()
                .any(|(k, a)| uses::operand_local(a).is_some_and(|l| holds_racks(frame, l) && may_drop_racks(frame, program, f, k, l)))
            {
                return Some("this can free a rack the collection holds");
            }
            // A closure handed to a callee that calls it runs there.
            let calls = f.func_id().and_then(|id| program.graph_writes.calls.get(&id));
            calls
                .into_iter()
                .flatten()
                .filter_map(|&k| args.get(k).and_then(uses::operand_local))
                .any(|c| closure_frees_rack(frame, program, c))
                .then_some("this runs a closure that can free a rack")
        }
        MirStmtKind::ClosureCall { closure, .. } => {
            closure_frees_rack(frame, program, *closure).then_some("this runs a closure that can free a rack")
        }
        _ => None,
    }
}

/// Does running the closure value `c` free a rack it captured, or delete
/// from one: write over it (`r = Rack.new()`), empty it, or delete a node
/// (#3031)? What the body deletes comes from `dead_links::closure_kills`.
fn closure_frees_rack(frame: &Frame, program: &Program, c: LocalId) -> bool {
    let func = frame.func;
    let holds = |l: LocalId| func.rack_locals.contains(&l) || func.local_ty(l).is_some_and(|t| program.edges.holds_rack(t));
    footprint_closures(frame, c).into_iter().any(|inner| {
        let (body, captures) = frame.closure_fn[&inner];
        let written = program.capture_writes.get(&body);
        captures.iter().any(|x| x.by_ref && holds(x.local_id) && written.is_some_and(|w| w.contains(&x.offset)))
            || program.link_kills.contains_key(&body)
    })
}

/// Does `l`, or the variable it points into (`helper(mutate rs)` passes
/// `&rs`), hold racks its MIR type doesn't show?
fn holds_racks(frame: &Frame, l: LocalId) -> bool {
    let p = frame.place(l);
    frame.func.rack_locals.contains(&l) || (!p.loaded && frame.func.rack_locals.contains(&p.root))
}

/// Can a call free or take out what argument `k`, `l`, holds?
/// A stdlib method can when its declaration says it removes, drops or hands
/// out elements (`clear`, `pop`, `remove`, `replace`, `Map.insert` over a
/// key); adding (`push`) or reordering (`swap`) can't. Emptying a rack whose
/// nodes hold no rack frees nodes, never a rack: the rack itself lives on
/// (#3050). A function of the program can only when it takes the collection
/// `deleting`: freeing a caller's racks through a plain `mutate` is refused
/// in its body (E0329).
fn may_drop_racks(frame: &Frame, program: &Program, f: &crate::FunctionRef, k: usize, l: LocalId) -> bool {
    if f.returns_a_view() && f.viewed_argument() == Some(k) {
        return false;
    }
    let e = f.effects();
    if k == 0 && (e.shrinks || e.drops_elements || e.moves_out) {
        return !nodes_hold_no_rack(frame, &program.edges, l);
    }
    f.func_id().and_then(|id| program.deleting.get(&id)).and_then(|d| d.get(k)).copied().unwrap_or(false)
}

/// Is `l`, or the variable slot it points at (`rs.clear()` passes `&rs`), a
/// rack whose nodes hold no rack, by its checked type?
fn nodes_hold_no_rack(frame: &Frame, edges: &Edges, l: LocalId) -> bool {
    let p = frame.place(l);
    let ty = if p.loaded {
        frame.func.local_ty(l)
    } else {
        frame.func.local_ty(p.root).and_then(|t| edges.fields().type_at(t, p.off))
    };
    match ty {
        Some(MirType::Container(ContainerKind::Rack(node))) => {
            node.is_none_or(|n| !edges.holds_rack(&MirType::Struct(n)))
        }
        _ => false,
    }
}

/// Does the field slot at `offset` past `addr` hold a rack, by the checked
/// types of the struct it sits in?
fn slot_holds_rack(frame: &Frame, edges: &Edges, addr: LocalId, offset: u32) -> bool {
    let p = frame.place(addr);
    !p.loaded && frame.func.local_ty(p.root).and_then(|t| edges.holds_rack_at(t, p.off + offset, 1)) == Some(true)
}

/// A closure as one side: does it reach a rack, and how does it write one,
/// at which statement of its block when one says? Every closure that may
/// run inside it counts.
pub(super) fn closure_side(frame: &Frame, program: &Program, closure: LocalId) -> (bool, Option<(&'static str, Option<Span>)>) {
    let edges = &program.edges;
    let reaches = |l: &LocalId| frame.func.graph_locals.contains(l) || frame.func.local_ty(*l).is_some_and(|t| edges.reaches(t));
    let closures = footprint_closures(frame, closure);
    let touches = closures.iter().any(|c| frame.closure_fn[c].1.iter().any(|cap| reaches(&cap.local_id)));
    let hands_back = program.bodies_ret.get(&frame.closure_fn[&closure].0).is_some_and(|t| edges.holds_link(t));
    let what = closures
        .iter()
        .find_map(|c| program.graph_writes.by_fn.get(&frame.closure_fn[c].0).map(|&(w, at)| (w, Some(at))))
        .or(hands_back.then_some(("this block hands back a link", None)));
    (touches, what)
}

/// A closure a call keeps to run when its receiver applies
/// (`ops.relink(key, n, to, f)`) may not capture a link or a `Local` box:
/// other deletes run first, and only `n` and `to` are checked alive then
/// (mem.racks/RK20). Lowering marks a closure that captured one.
pub(super) fn deferred_holds_link(frame: &Frame) -> Vec<Finding> {
    let func = frame.func;
    let task_bound = |mut l: LocalId| {
        for _ in 0..8 {
            let made = func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
                MirStmtKind::ClosureCreate { dst, task_bound, .. } if *dst == l => Some(*task_bound),
                _ => None,
            });
            if let Some(t) = made {
                return t;
            }
            match frame.copied_from.get(&l) {
                Some(s) => l = *s,
                None => return false,
            }
        }
        false
    };
    func.blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Call { func: f, args, .. } if f.effects().deferred_callback => {
                args.iter().filter_map(uses::operand_local).any(task_bound).then_some(Finding::StagedFnHoldsLink { at: s.span })
            }
            _ => None,
        })
        .collect()
}

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let edges = &program.edges;
    let reaches = |l: &LocalId| func.graph_locals.contains(l) || func.rack_locals.contains(l) || func.local_ty(*l).is_some_and(|t| edges.reaches(t));
    let task_side = |closure: LocalId| closure_side(frame, program, closure);
    let mut found = Vec::new();
    for task in &func.borrowing_tasks {
        if !frame.closure_fn.contains_key(&task.closure) {
            continue;
        }
        let (task_touches, task_writes) = task_side(task.closure);
        if !task_touches {
            continue;
        }
        let mut other_touches = false;
        let mut other_writes = None;
        for stmt in beside(frame, task.handle) {
            other_touches |= uses::stmt_uses(stmt).iter().any(reaches);
            // A closure this side runs or hands on touches what it captured
            // (`w()` with `w = || { a.health = 5 }`).
            let releases = matches!(
                stmt.kind,
                MirStmtKind::Assign { rvalue: MirRValue::Use(_), .. }
                    | MirStmtKind::ClosureCreate { .. }
                    | MirStmtKind::ClosureDrop { .. }
                    | MirStmtKind::Drop { .. }
                    | MirStmtKind::RcInc { .. }
                    | MirStmtKind::RcDec { .. }
            );
            if !releases {
                other_touches |= uses::stmt_uses(stmt)
                    .into_iter()
                    .flat_map(|l| footprint_closures(frame, l))
                    .any(|c| frame.closure_fn[&c].1.iter().any(|cap| reaches(&cap.local_id)));
            }
            if let MirStmtKind::Call { dst: Some(d), .. } = &stmt.kind {
                if let Some(t) = func.borrowing_tasks.iter().find(|t| t.handle == *d) {
                    let (touches, what) = task_side(t.closure);
                    other_touches |= touches;
                    if other_writes.is_none() {
                        other_writes = what.map(|(w, at)| (w, at.unwrap_or(t.at), false));
                    }
                    continue;
                }
            }
            if other_writes.is_none() {
                other_writes = ends_rack(frame, stmt, program, modes)
                    .map(|w| (w, stmt.span, true))
                    .or_else(|| writes(frame, stmt, edges, &program.graph_writes).map(|w| (w, stmt.span, false)));
            }
        }
        if !other_touches {
            continue;
        }
        if let Some((what, at)) = task_writes {
            found.push(Finding::SharedGraphWrite { what: what.to_string(), freed: false, at: at.unwrap_or(task.at) });
        } else if let Some((what, at, freed)) = other_writes {
            found.push(Finding::SharedGraphWrite { what: what.to_string(), freed, at });
        }
    }
    found
}
