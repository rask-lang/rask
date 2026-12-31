// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Dead code elimination — removes unreachable blocks and dead assignments.
//!
//! Phase 1: Remove blocks not reachable from the entry block.
//! Phase 2: Remove pure assignments to locals that are never read.
//!
//! Calls, stores, and resource operations are always kept (side effects).

use crate::analysis::cfg;
use crate::analysis::dominators::DominatorTree;
use crate::analysis::liveness;
use crate::{MirFunction, MirStmtKind};

/// Run dead code elimination on a single function.
/// Returns the number of items removed (blocks + statements).
pub fn eliminate_dead_code(func: &mut MirFunction) -> usize {
    let mut removed = 0;
    removed += remove_unreachable_blocks(func);
    removed += remove_dead_assignments_with_liveness(func);
    removed
}

/// Remove blocks not reachable from the entry block.
pub fn remove_unreachable_blocks(func: &mut MirFunction) -> usize {
    let reachable = cfg::reachable_blocks(func);
    let before = func.blocks.len();
    func.blocks.retain(|b| reachable.contains(&b.id));
    // A phi input from a block that's gone names a path that never runs.
    for block in &mut func.blocks {
        for stmt in &mut block.statements {
            if let MirStmtKind::Phi { args, .. } = &mut stmt.kind {
                args.retain(|(from, _)| reachable.contains(from));
            }
        }
    }
    before - func.blocks.len()
}

/// Remove dead assignments using liveness analysis.
///
/// More precise than global read-set: catches assignments that are always
/// overwritten before being read, not just locals that are never read anywhere.
/// Only removes pure assignments (Assign with no side effects in rvalue).
fn remove_dead_assignments_with_liveness(func: &mut MirFunction) -> usize {
    let dom = DominatorTree::build(func);
    let live = liveness::analyze(func, &dom);

    // An unwind arm isn't a read (`uses`), but it stores the value.
    let armed: std::collections::HashSet<crate::LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::UnwindArm { value, .. } => Some(*value),
            _ => None,
        })
        .collect();

    let mut removed = 0;
    for block_idx in 0..func.blocks.len() {
        let block_id = func.blocks[block_idx].id;
        let block = &func.blocks[block_idx];
        let stmts_len = block.statements.len();
        let mut dead_indices = Vec::new();

        for si in 0..stmts_len {
            // Pure assignments and phi nodes can be eliminated if their dst is dead.
            let dst = match &block.statements[si].kind {
                MirStmtKind::Assign { dst, .. } => *dst,
                MirStmtKind::Phi { dst, .. } => *dst,
                _ => continue,
            };
            if armed.contains(&dst) {
                continue;
            }

            // Check if dst is used in remaining stmts or terminator
            let mut used_after = false;
            for later in (si + 1)..stmts_len {
                if crate::analysis::uses::stmt_reads(&block.statements[later], dst) {
                    used_after = true;
                    break;
                }
                // If later stmt redefines dst, stop looking
                if let Some(def) = crate::analysis::uses::stmt_def(&block.statements[later]) {
                    if def == dst {
                        break;
                    }
                }
            }
            if !used_after {
                if crate::analysis::uses::terminator_reads(&block.terminator, dst) {
                    used_after = true;
                }
            }
            if !used_after && !live.live_at_exit(block_id, dst) {
                dead_indices.push(si);
            }
        }

        // Remove dead statements in reverse order to preserve indices
        for &si in dead_indices.iter().rev() {
            func.blocks[block_idx].statements.remove(si);
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, LocalId, MirBlock, MirOperand, MirRValue, MirStmt, MirTerminator, MirTerminatorKind, MirType, MirLocal, BinOp};

    fn local(n: u32) -> LocalId { LocalId(n) }
    fn block(n: u32) -> BlockId { BlockId(n) }

    fn make_local(id: u32) -> MirLocal { MirLocal { id: local(id), name: Some(format!("_{}", id)), ty: MirType::I64, is_param: false } }

    #[test]
    fn removes_unreachable_block() {
        let mut func = MirFunction {
            id: crate::fid("test"),
            name: "test".to_string(),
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
            locals: vec![make_local(0)].into(),
            blocks: vec![
                MirBlock {
                    id: block(0),
                    statements: vec![],
                    terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
                },
                MirBlock {
                    id: block(1),
                    statements: vec![
                        MirStmt::dummy(MirStmtKind::Assign {
                            dst: local(0),
                            rvalue: MirRValue::Use(MirOperand::Constant(crate::MirConst::Int(42))),
                        }),
                    ],
                    terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
                },
            ],
            entry_block: block(0),
            ret_ty: MirType::Void,
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let removed = eliminate_dead_code(&mut func);
        assert_eq!(func.blocks.len(), 1);
        assert!(removed >= 1);
    }

    #[test]
    fn removes_dead_assignment() {
        let mut func = MirFunction {
            id: crate::fid("test"),
            name: "test".to_string(),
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
            locals: vec![make_local(0), make_local(1)].into(),
            blocks: vec![
                MirBlock {
                    id: block(0),
                    statements: vec![
                        // _0 = 42 (dead — never read)
                        MirStmt::dummy(MirStmtKind::Assign {
                            dst: local(0),
                            rvalue: MirRValue::Use(MirOperand::Constant(crate::MirConst::Int(42))),
                        }),
                        // _1 = 10 (live — returned)
                        MirStmt::dummy(MirStmtKind::Assign {
                            dst: local(1),
                            rvalue: MirRValue::Use(MirOperand::Constant(crate::MirConst::Int(10))),
                        }),
                    ],
                    terminator: MirTerminator::dummy(MirTerminatorKind::Return {
                        value: Some(MirOperand::Local(local(1))),
                    }),
                },
            ],
            entry_block: block(0),
            ret_ty: MirType::I64,
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let removed = eliminate_dead_code(&mut func);
        assert_eq!(removed, 1);
        assert_eq!(func.blocks[0].statements.len(), 1);
    }

    #[test]
    fn keeps_live_assignment() {
        let mut func = MirFunction {
            id: crate::fid("test"),
            name: "test".to_string(),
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
            locals: vec![make_local(0), make_local(1)].into(),
            blocks: vec![
                MirBlock {
                    id: block(0),
                    statements: vec![
                        MirStmt::dummy(MirStmtKind::Assign {
                            dst: local(0),
                            rvalue: MirRValue::Use(MirOperand::Constant(crate::MirConst::Int(1))),
                        }),
                        MirStmt::dummy(MirStmtKind::Assign {
                            dst: local(1),
                            rvalue: MirRValue::BinaryOp {
                                op: BinOp::Add,
                                left: MirOperand::Local(local(0)),
                                right: MirOperand::Constant(crate::MirConst::Int(2)),
                            },
                        }),
                    ],
                    terminator: MirTerminator::dummy(MirTerminatorKind::Return {
                        value: Some(MirOperand::Local(local(1))),
                    }),
                },
            ],
            entry_block: block(0),
            ret_ty: MirType::I64,
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let removed = eliminate_dead_code(&mut func);
        assert_eq!(removed, 0);
        assert_eq!(func.blocks[0].statements.len(), 2);
    }
}
