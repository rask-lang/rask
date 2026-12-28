// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A node written through a link nobody granted a write (E0378,
//! mem.racks/RK8).
//!
//! Writing `n.value` changes a node, not the link, so the question is
//! whether this body may write that node. A `mutate` or `deleting` link
//! parameter says it may, and so does every link reached from one along
//! edges. Otherwise the rack the node lives in decides: a rack this body
//! holds in a `mut` variable or through a `mutate` parameter is writable,
//! a borrowed or `let` one isn't. A link that arrived alone, with no
//! writable rack parameter beside it, is a view.
//!
//! ```text
//! func f(world: Rack<Entity>) {
//!     for e in world.nodes() { e.health = 0 }   // E0378: `world` is only readable
//! }
//! ```

use crate::FuncId;
use std::collections::HashMap;

use rask_ast::ty::ParamMode;

use super::{Frame, Program};
use crate::check::{Finding, Modes};
use crate::{LocalId, MirFunction, MirOperand, MirRValue, MirStmtKind, MirType};

/// Where a link's node was reached from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Param(usize),
    Local(LocalId),
    Unknown,
}

/// A link nobody lent for writing: the parameter it came in as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub param: String,
    /// The parameter is a closure's, written between the pipes.
    pub of_closure: bool,
}

/// Each closure body's captures that hold a view, by offset in the
/// environment. A closure made inside another closure can capture the outer
/// one's link parameter, so this settles from the outside in.
pub type ViewCaptures = HashMap<FuncId, HashMap<u32, View>>;

pub(super) fn view_captures_of(fns: &[MirFunction]) -> ViewCaptures {
    let mut caps = ViewCaptures::new();
    for _ in 0..8 {
        let mut grew = false;
        for f in fns.iter().filter(|f| !f.blocks.is_empty()) {
            let views = views_of(f, &caps);
            if views.is_empty() {
                continue;
            }
            for stmt in f.blocks.iter().flat_map(|b| &b.statements) {
                let MirStmtKind::ClosureCreate { func, captures, .. } = &stmt.kind else { continue };
                for c in captures {
                    if let Some(v) = views.get(&c.local_id) {
                        let slot = caps.entry(*func).or_default();
                        if !slot.contains_key(&c.offset) {
                            slot.insert(c.offset, v.clone());
                            grew = true;
                        }
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }
    caps
}

/// The locals holding a view (mem.parameters/PM10): a link parameter
/// declared without `mutate` or `deleting`, a closure's included, whatever
/// else is in scope, and every copy of one or link reached from one. Asked
/// of the variable, not the point in the body: `p = o` anywhere makes every
/// write through `p` a write through the view, since a loop can run the
/// writes above it after it.
fn views_of(func: &MirFunction, caps: &ViewCaptures) -> HashMap<LocalId, View> {
    let mut views: HashMap<LocalId, View> = HashMap::new();
    for (i, p) in func.params.iter().enumerate() {
        // A sequence loop's item is lent by the loop, not by a caller.
        let Some(d) = func.declared_params.iter().find(|d| d.local == p.id && d.lent_by.is_none()) else { continue };
        let writable = func.param_modes.get(i) == Some(&ParamMode::Mutate) || d.deleting;
        if writable || p.ty.as_link().is_none() {
            continue;
        }
        let Some(name) = p.name.clone() else { continue };
        views.insert(p.id, View { param: name, of_closure: d.of_closure });
    }
    let held = caps.get(&func.id);
    let mut flows: Vec<(LocalId, LocalId)> = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        match &stmt.kind {
            MirStmtKind::LoadCapture { dst, offset, .. } => {
                if let Some(v) = held.and_then(|h| h.get(offset)) {
                    views.insert(*dst, v.clone());
                }
            }
            MirStmtKind::Assign { dst, rvalue } => {
                if let Some(from) = followed(rvalue) {
                    flows.push((from, *dst));
                }
            }
            MirStmtKind::Call { dst: Some(dst), args, .. } if func.local_ty(*dst).is_some_and(|t| t.as_link().is_some()) => {
                if let Some(MirOperand::Local(from)) = args.first() {
                    flows.push((*from, *dst));
                }
            }
            _ => {}
        }
    }
    if views.is_empty() {
        return views;
    }
    loop {
        let mut grew = false;
        for (from, to) in &flows {
            if !views.contains_key(to) {
                if let Some(v) = views.get(from).cloned() {
                    views.insert(*to, v);
                    grew = true;
                }
            }
        }
        if !grew {
            return views;
        }
    }
}

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
    if !func.locals.iter().chain(&func.params).any(|l| l.ty.as_link().is_some()) {
        return Vec::new();
    }
    // A `mutate` parameter is passed by pointer: what the program wrote is
    // the pointee.
    let declared = |i: usize| func.declared_params.iter().find(|d| d.local == func.params[i].id && !d.of_closure);
    let param_ty = |i: usize| -> Option<&MirType> {
        declared(i).and_then(|d| d.pointee.as_ref()).or(Some(&func.params[i].ty))
    };
    let writable = |i: usize| {
        func.param_modes.get(i) == Some(&ParamMode::Mutate) || declared(i).is_some_and(|d| d.deleting)
    };
    let holds_rack = |t: &MirType| program.edges.holds_rack(t);
    let views = views_of(func, &program.view_captures);

    let mut defs: HashMap<LocalId, Vec<Option<LocalId>>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let (dst, from) = match &stmt.kind {
            MirStmtKind::Assign { rvalue: MirRValue::Ref(_), .. } => continue,
            MirStmtKind::Assign { dst, rvalue } => (*dst, followed(rvalue)),
            // A call that answers a link got it from what it was handed:
            // `insert` from its rack, an element read from the list
            // `nodes()` built from its rack.
            MirStmtKind::Call { dst: Some(dst), args, .. } => {
                (*dst, args.first().and_then(|a| match a {
                    MirOperand::Local(l) => Some(*l),
                    _ => None,
                }))
            }
            _ => continue,
        };
        defs.entry(dst).or_default().push(from);
    }
    // The parameter or variable a link traces back to, and the first named
    // local along the way: the link as the program wrote it.
    let trace = |start: LocalId| -> (Root, Option<String>) {
        let mut name = None;
        let mut l = start;
        for _ in 0..32 {
            if name.is_none() {
                name = frame.name_of(l);
            }
            if let Some(i) = func.params.iter().position(|p| p.id == l) {
                return (Root::Param(i), name);
            }
            match defs.get(&l).map(Vec::as_slice) {
                Some([Some(from)]) => l = *from,
                Some([_]) | None => return (Root::Local(l), name),
                Some(_) => return (Root::Unknown, name),
            }
        }
        (Root::Unknown, name)
    };
    let through_view = |l: LocalId, link: String, at| {
        let v = &views[&l];
        Finding::NodeWriteNeedsWritableRack {
            lent_as: (v.param != link).then(|| v.param.clone()),
            of_closure: v.of_closure,
            link,
            rack: None,
            at,
        }
    };

    // The view link an argument reads its node through, and whether the
    // argument is an address into that node rather than a value copied out
    // of it: `_3 = p + 8` is the node's field, `q = p.pos` a copy of it.
    let mut rvalues: HashMap<LocalId, Vec<&MirRValue>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        if let MirStmtKind::Assign { dst, rvalue } = &stmt.kind {
            rvalues.entry(*dst).or_default().push(rvalue);
        }
    }
    let reached_view = |start: LocalId| -> Option<(LocalId, bool)> {
        let mut l = start;
        let mut by_address = false;
        for _ in 0..32 {
            if is_link(l) && views.contains_key(&l) {
                return Some((l, by_address));
            }
            let from = match rvalues.get(&l).map(Vec::as_slice) {
                Some([MirRValue::BinaryOp { op: crate::operand::BinOp::Add, left: MirOperand::Local(x), .. }])
                | Some([MirRValue::Ref(x)]) => {
                    by_address = true;
                    *x
                }
                Some([rv]) => followed(rv)?,
                _ => return None,
            };
            l = from;
        }
        None
    };

    let mut found = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        match &stmt.kind {
            MirStmtKind::Store { addr, .. } if is_link(*addr) => {
                let (root, name) = trace(*addr);
                let Some(link) = name else { continue };
                if views.contains_key(addr) {
                    found.push(through_view(*addr, link, stmt.span));
                    continue;
                }
                let rack = match root {
                    Root::Param(i) if declared(i).is_none() || writable(i) => continue,
                    Root::Param(i) => match param_ty(i) {
                        Some(t) if holds_rack(t) => func.params[i].name.clone(),
                        _ => continue,
                    },
                    Root::Local(l) if func.let_locals.contains(&l) && func.local_ty(l).is_some_and(holds_rack) => {
                        frame.name_of(l)
                    }
                    Root::Local(_) | Root::Unknown => continue,
                };
                found.push(Finding::NodeWriteNeedsWritableRack { link, rack, lent_as: None, of_closure: false, at: stmt.span });
            }
            // Lending a view as `mutate` or `deleting` (`heal(mutate p)`, or
            // a `mutate self` method called on it) is the same write. So is
            // lending a part of the node: `p.inner.bump()` hands the
            // method the field's address, and `p.kids.push(k)` the list's
            // handle, whose buffer the node shares.
            MirStmtKind::Call { func: callee, args, .. } => {
                let callee_modes = modes.of(callee);
                let deleting = callee.func_id().and_then(|id| program.deleting.get(&id));
                let stdlib = callee.native_name().and_then(rask_stdlib::mir_metadata::lookup).filter(|m| m.takes_self);
                for (i, a) in args.iter().enumerate() {
                    let MirOperand::Local(a) = a else { continue };
                    let lends = callee_modes.and_then(|m| m.get(i)) == Some(&ParamMode::Mutate)
                        || deleting.and_then(|d| d.get(i)).copied().unwrap_or(false)
                        || (callee_modes.is_none() && i == 0 && stdlib.is_some_and(|m| m.mutate_self));
                    if !lends {
                        continue;
                    }
                    let Some((l, by_address)) = reached_view(*a) else { continue };
                    let shares_node = by_address
                        || is_link(*a)
                        || matches!(func.local_ty(*a), Some(MirType::Container(_)));
                    if !shares_node {
                        continue;
                    }
                    let Some(link) = frame.name_of(l) else { continue };
                    found.push(through_view(l, link, stmt.span));
                }
            }
            _ => {}
        }
    }
    found
}

/// The local an assignment's value was read out of: a copy, a pointer
/// read, or a field of it, the edge a link followed.
fn followed(rvalue: &MirRValue) -> Option<LocalId> {
    match rvalue {
        MirRValue::Use(MirOperand::Local(s))
        | MirRValue::Deref(MirOperand::Local(s))
        | MirRValue::Field { base: MirOperand::Local(s), .. } => Some(*s),
        _ => None,
    }
}
