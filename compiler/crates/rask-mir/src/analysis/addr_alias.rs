// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Address aliasing — which locals hold a raw address of another local's storage.
//!
//! `unsafe { native_fn(fd, s as i64) }` casts a string to an integer. The
//! integer is the address of `s`'s storage, so everything the native call reads
//! through it belongs to `s`. Liveness only sees a scalar, and without help it
//! calls the cast the last use of `s` and releases the buffer one statement
//! before the call that reads it (#1036).
//!
//! A closure that borrows its captures is the same thing wearing a different
//! name: the environment holds the address of each captured local's storage, so
//! everything the body reads through the closure belongs to those locals. Only
//! the `ClosureCreate` itself named them, so a string captured by ref was
//! released right there and the closure then read a freed buffer — an empty line
//! from `fns.push(|x| "{prefix}:{x}")` (#1160).
//!
//! The map here says "this scalar points into that local", so liveness can keep
//! the pointee alive for as long as the address is.

use std::collections::HashMap;

use crate::analysis::uses;
use crate::{LocalId, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator, MirType};

/// Scalar locals that hold the address of an aggregate local's storage.
#[derive(Debug, Default)]
pub struct AddrAliases {
    /// Address local → every aggregate its address may point into.
    ///
    /// More than one is normal before SSA, where `p = a as i64` in one arm and
    /// `p = b as i64` in the other both reach the same name. Keeping only the
    /// last one seen would leave whichever lost the race releasable while `p`
    /// is still live, which is the bug this whole map exists to stop.
    pointees: HashMap<LocalId, Vec<LocalId>>,
}

impl AddrAliases {
    pub fn build(func: &MirFunction) -> Self {
        let types: HashMap<LocalId, &MirType> = func
            .locals
            .iter()
            .chain(func.params.iter())
            .map(|l| (l.id, &l.ty))
            .collect();

        let mut pointees: HashMap<LocalId, Vec<LocalId>> = HashMap::new();

        // An address escapes into a scalar either by casting the aggregate
        // directly or by copying an address that already exists. Copies can
        // precede the cast in block order, so run to a fixed point.
        let mut changed = true;
        while changed {
            changed = false;
            for block in &func.blocks {
                for stmt in &block.statements {
                    // A borrowing closure: the environment holds each captured
                    // local's address, and the closure local is the handle onto
                    // that environment. So the closure points into every local
                    // it captured by ref.
                    if let MirStmtKind::ClosureCreate { dst, captures, .. } = &stmt.kind {
                        for c in captures.iter().filter(|c| c.by_ref) {
                            let entry = pointees.entry(*dst).or_default();
                            if !entry.contains(&c.local_id) {
                                entry.push(c.local_id);
                                changed = true;
                            }
                        }
                        continue;
                    }
                    // A call answering a raw pointer points into the storage
                    // of each argument it was handed, and wherever a pointer
                    // argument already pointed (mem.unsafe/PT1).
                    if let MirStmtKind::Call { dst: Some(dst), func: f, args } = &stmt.kind {
                        if f.points_into_args {
                            let mut found: Vec<LocalId> = Vec::new();
                            for arg in args {
                                let MirOperand::Local(a) = arg else { continue };
                                let holds_storage = types.get(a).is_some_and(|t| {
                                    t.passed_by_address()
                                        || matches!(t, MirType::Container(_) | MirType::Heap(_))
                                });
                                if holds_storage {
                                    found.push(*a);
                                }
                                found.extend(pointees.get(a).cloned().unwrap_or_default());
                            }
                            for p in found {
                                let entry = pointees.entry(*dst).or_default();
                                if !entry.contains(&p) {
                                    entry.push(p);
                                    changed = true;
                                }
                            }
                        }
                        continue;
                    }
                    let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
                    // The destination has to be a scalar — a cast that produces
                    // another aggregate is a conversion, not an address.
                    if types.get(dst).is_some_and(|t| t.passed_by_address()) {
                        continue;
                    }
                    let found: Vec<LocalId> = match rvalue {
                        MirRValue::Cast { value: MirOperand::Local(src), .. } => types
                            .get(src)
                            .is_some_and(|t| t.passed_by_address())
                            .then(|| vec![*src])
                            .unwrap_or_default(),
                        MirRValue::Ref(src) => vec![*src],
                        // An offset into an aggregate (`arr + i * 24`, a
                        // field's address) still points into it.
                        MirRValue::BinaryOp {
                            op: crate::operand::BinOp::Add,
                            left: MirOperand::Local(src),
                            ..
                        } => {
                            let mut into = pointees.get(src).cloned().unwrap_or_default();
                            if types.get(src).is_some_and(|t| t.passed_by_address()) {
                                into.push(*src);
                            }
                            into
                        }
                        MirRValue::Use(MirOperand::Local(src)) => {
                            pointees.get(src).cloned().unwrap_or_default()
                        }
                        _ => Vec::new(),
                    };
                    for p in found {
                        let entry = pointees.entry(*dst).or_default();
                        if !entry.contains(&p) {
                            entry.push(p);
                            changed = true;
                        }
                    }
                }
            }
        }

        Self { pointees }
    }

    pub fn is_empty(&self) -> bool {
        self.pointees.is_empty()
    }

    /// Every local whose storage `local` may point into.
    pub fn pointees(&self, local: LocalId) -> &[LocalId] {
        self.pointees.get(&local).map_or(&[], |v| v.as_slice())
    }

    fn any_points_into(&self, addrs: &[LocalId], target: LocalId) -> bool {
        !self.pointees.is_empty()
            && addrs.iter().any(|a| self.pointees(*a).contains(&target))
    }

    /// True if `stmt` reads `local`, either by name or through an address of it.
    pub fn stmt_reads(&self, stmt: &MirStmt, local: LocalId) -> bool {
        uses::stmt_reads(stmt, local)
            || self.any_points_into(&uses::stmt_uses(stmt), local)
    }

    /// Every local `stmt` reads, by name or through an address of it. The set
    /// form of `stmt_reads`, for a caller that wants all of them: asking
    /// `stmt_reads` once per local made liveness cost statements × locals ×
    /// statement size, and a long `main` calling into C took minutes.
    pub fn stmt_read_set(&self, stmt: &MirStmt) -> Vec<LocalId> {
        self.with_pointees(uses::stmt_uses(stmt))
    }

    /// `stmt_read_set` for a terminator.
    pub fn terminator_read_set(&self, term: &MirTerminator) -> Vec<LocalId> {
        self.with_pointees(uses::terminator_uses(term))
    }

    fn with_pointees(&self, mut read: Vec<LocalId>) -> Vec<LocalId> {
        let named = read.len();
        for i in 0..named {
            read.extend_from_slice(self.pointees(read[i]));
        }
        read
    }

    /// True if `term` reads `local`, either by name or through an address of it.
    pub fn terminator_reads(&self, term: &MirTerminator, local: LocalId) -> bool {
        uses::terminator_reads(term, local)
            || self.any_points_into(&uses::terminator_uses(term), local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlockId, MirBlock, MirConst, MirLocal, MirStmt, MirTerminator, MirTerminatorKind,
    };

    fn func_with(locals: Vec<(u32, MirType)>, statements: Vec<MirStmt>) -> MirFunction {
        MirFunction {
            id: crate::fid("t"),
            name: "t".into(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::Void,
            locals: locals
                .into_iter()
                .map(|(id, ty)| MirLocal { id: LocalId(id), name: None, ty, is_param: false })
                .collect(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements,
                terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
            }],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }
    }

    fn cast(dst: u32, src: u32) -> MirStmt {
        MirStmt::dummy(MirStmtKind::Assign {
            dst: LocalId(dst),
            rvalue: MirRValue::Cast {
                value: MirOperand::Local(LocalId(src)),
                target_ty: MirType::I64,
            },
        })
    }

    fn copy(dst: u32, src: u32) -> MirStmt {
        MirStmt::dummy(MirStmtKind::Assign {
            dst: LocalId(dst),
            rvalue: MirRValue::Use(MirOperand::Local(LocalId(src))),
        })
    }

    #[test]
    fn string_cast_to_int_is_an_address() {
        let f = func_with(
            vec![(0, MirType::Buffer), (1, MirType::I64)],
            vec![cast(1, 0)],
        );
        let a = AddrAliases::build(&f);
        assert_eq!(a.pointees(LocalId(1)), &[LocalId(0)]);
    }

    #[test]
    fn address_survives_a_copy() {
        let f = func_with(
            vec![(0, MirType::Buffer), (1, MirType::I64), (2, MirType::I64)],
            vec![cast(1, 0), copy(2, 1)],
        );
        let a = AddrAliases::build(&f);
        assert_eq!(a.pointees(LocalId(2)), &[LocalId(0)]);
    }

    #[test]
    fn scalar_casts_are_not_addresses() {
        let f = func_with(
            vec![(0, MirType::I32), (1, MirType::I64)],
            vec![cast(1, 0)],
        );
        assert!(AddrAliases::build(&f).is_empty());
    }

    /// Before SSA the same name can be assigned an address twice. Both
    /// strings have to stay alive — keeping only the last one seen would
    /// release the other while the address is still in use.
    #[test]
    fn two_definitions_keep_both_strings() {
        let f = func_with(
            vec![(0, MirType::Buffer), (1, MirType::Buffer), (2, MirType::I64)],
            vec![cast(2, 0), cast(2, 1)],
        );
        let a = AddrAliases::build(&f);
        assert_eq!(a.pointees(LocalId(2)), &[LocalId(0), LocalId(1)]);
    }

    /// A call lowering marked as answering a raw pointer points into the
    /// storage it was handed, and through a pointer argument to wherever that
    /// pointed (mem.unsafe/PT1). A scalar argument is no storage.
    #[test]
    fn a_pointer_call_points_into_its_arguments() {
        let call = |dst: u32, args: Vec<MirOperand>| {
            MirStmt::dummy(MirStmtKind::Call {
                dst: Some(LocalId(dst)),
                func: crate::FunctionRef { points_into_args: true, ..crate::FunctionRef::native("f") },
                args,
            })
        };
        let f = func_with(
            vec![(0, MirType::Buffer), (1, MirType::Ptr), (2, MirType::I64), (3, MirType::Ptr)],
            vec![
                call(1, vec![MirOperand::Local(LocalId(0))]),
                call(3, vec![MirOperand::Local(LocalId(1)), MirOperand::Local(LocalId(2))]),
            ],
        );
        let a = AddrAliases::build(&f);
        assert_eq!(a.pointees(LocalId(1)), &[LocalId(0)]);
        assert_eq!(a.pointees(LocalId(3)), &[LocalId(0)]);
    }

    #[test]
    fn a_call_on_the_address_reads_the_string() {
        let call = MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: crate::FunctionRef::extern_c("rask_io_write_string".into()),
            args: vec![
                MirOperand::Constant(MirConst::Int(1)),
                MirOperand::Local(LocalId(1)),
            ],
        });
        let f = func_with(
            vec![(0, MirType::Buffer), (1, MirType::I64)],
            vec![cast(1, 0), call.clone()],
        );
        let a = AddrAliases::build(&f);
        assert!(a.stmt_reads(&call, LocalId(0)));
    }
}
