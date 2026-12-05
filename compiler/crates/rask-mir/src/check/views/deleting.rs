// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A delete that picks its own victim has to say so (analysis.fourth-option).
//!
//! `delete(take link)` needs no annotation when the link is one the caller
//! watched die: one the body got from `insert`, or one a caller passed by
//! `take`. Anything else — a link out of iteration or an edge, a `clear`,
//! handing the rack to a `deleting` parameter — deletes nodes the caller
//! never named, so the parameter the rack came in through must be declared
//! `deleting`. A rack the body owns outright is exempt: nobody else holds
//! links into it.
//!
//! ```text
//! func drop_all(mutate g: Graph) {
//!     for n in g.nodes.nodes() { g.nodes.delete(n) }   // E0329: declare `deleting g`
//! }
//! ```

use std::collections::HashMap;

use rask_ast::ty::ParamMode;

use super::{Frame, Program};
use crate::analysis::uses;
use crate::check::{keeps_arg, Finding, Modes, UnnamedDelete};
use crate::{ContainerKind, LocalId, MirStmtKind, MirType};

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let deleting = program.deleting.get(&func.name);
    // A `mutate` rack parameter is passed by pointer: its type is what the
    // program wrote, not the `Ptr` its local holds.
    let ty = |l: LocalId| {
        func.declared_params.iter().find(|d| d.local == l).and_then(|d| d.pointee.as_ref()).or_else(|| func.local_ty(l))
    };
    // The parameter whose rack `l` is or is part of, when that parameter
    // doesn't say `deleting`.
    let undeclared = |l: LocalId| -> Option<String> {
        let root = frame.place(l).root;
        let i = func.params.iter().position(|p| p.id == root)?;
        if deleting.is_some_and(|d| d.get(i) == Some(&true)) {
            return None;
        }
        func.params[i].name.clone()
    };
    // Links from `insert`, by the local the call writes.
    let placed: HashMap<LocalId, ()> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Call { dst: Some(d), func: f, .. } if f.places_node() => Some((*d, ())),
            _ => None,
        })
        .collect();
    let identified = |mut l: LocalId| -> bool {
        for _ in 0..16 {
            if placed.contains_key(&l) {
                return true;
            }
            if let Some(i) = func.params.iter().position(|p| p.id == l) {
                return func.param_modes.get(i) == Some(&ParamMode::Take);
            }
            match frame.copied_from.get(&l) {
                Some(s) => l = *s,
                None => return false,
            }
        }
        false
    };
    let is_rack = |l: LocalId| matches!(ty(l), Some(MirType::Container(ContainerKind::Rack)));
    let mut found = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { continue };
        let arg = |i: usize| args.get(i).and_then(uses::operand_local);
        let mut report = |param: String, how: UnnamedDelete| {
            let finding = Finding::UndeclaredDelete { param, how, at: stmt.span };
            if !found.contains(&finding) {
                found.push(finding);
            }
        };
        if f.shape.is_some_and(|s| s.empties()) {
            if let Some(param) = arg(0).filter(|&r| is_rack(r)).and_then(undeclared) {
                report(param, UnnamedDelete::Clear);
            }
            continue;
        }
        if let Some(callee) = program.deleting.get(&f.name) {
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
        let how = if f.shape.is_some_and(|s| s.shrinks()) {
            UnnamedDelete::Delete
        } else {
            UnnamedDelete::Consumed(frame.name_of(link).unwrap_or_else(|| "the link".to_string()))
        };
        for r in (0..args.len()).filter_map(arg) {
            if ty(r).is_some_and(|t| program.edges.holds_rack(t)) {
                if let Some(param) = undeclared(r) {
                    report(param, how.clone());
                }
            }
        }
    }
    found
}
