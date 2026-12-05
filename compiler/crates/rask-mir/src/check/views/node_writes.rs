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

use std::collections::HashMap;

use rask_ast::ty::ParamMode;

use super::{Frame, Program};
use crate::check::Finding;
use crate::{LocalId, MirOperand, MirRValue, MirStmtKind, MirType};

/// Where a link's node was reached from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Param(usize),
    Local(LocalId),
    Unknown,
}

pub(super) fn check(frame: &Frame, program: &Program) -> Vec<Finding> {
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
    let rack_granted =
        (0..func.params.len()).any(|i| declared(i).is_some() && writable(i) && param_ty(i).is_some_and(holds_rack));

    let mut defs: HashMap<LocalId, Vec<Option<LocalId>>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let (dst, from) = match &stmt.kind {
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

    let mut found = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let MirStmtKind::Store { addr, .. } = &stmt.kind else { continue };
        if !is_link(*addr) {
            continue;
        }
        let (root, name) = trace(*addr);
        let Some(link) = name else { continue };
        let rack = match root {
            Root::Param(i) if declared(i).is_none() || writable(i) => continue,
            Root::Param(i) => match param_ty(i) {
                Some(t) if holds_rack(t) => func.params[i].name.clone(),
                Some(t) if t.as_link().is_some() && !rack_granted => None,
                _ => continue,
            },
            Root::Local(l) if func.let_locals.contains(&l) && func.local_ty(l).is_some_and(holds_rack) => {
                frame.name_of(l)
            }
            Root::Local(_) | Root::Unknown => continue,
        };
        found.push(Finding::NodeWriteNeedsWritableRack { link, rack, at: stmt.span });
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
