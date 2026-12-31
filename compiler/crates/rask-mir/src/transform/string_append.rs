// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Self-concat → in-place append optimization.
//!
//! Detects the pattern:
//!     _t = call concat(s, arg)
//!     s = Use(_t)
//!
//! And rewrites to:
//!     call string_append(s, arg)
//!
//! Safe because Rask has single-owner semantics — when `s` is immediately
//! overwritten, the old value is dead and mutating in place is equivalent.
//! Eliminates O(n²) copying and per-iteration allocation.

use crate::analysis::uses;
use crate::{FunctionRef, LocalId, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind};

/// Rewrite self-concat patterns to in-place append across all functions.
pub fn optimize_string_concat(fns: &mut [MirFunction]) {
    for func in fns.iter_mut() {
        optimize_function(func);
    }
}

fn optimize_function(func: &mut MirFunction) {
    for block in &mut func.blocks {
        optimize_block(&mut block.statements);
    }
}

fn optimize_block(stmts: &mut Vec<MirStmt>) {
    // Scan for the pattern: Call{dst=Some(t), func="rask_string_concat", args=[Local(s), arg]}
    // followed by Assign{dst=s, rvalue=Use(Local(t))}
    let mut i = 0;
    while i + 1 < stmts.len() {
        if let Some((target_local, temp_local)) = match_self_concat(&stmts[i], &stmts[i + 1]) {
            // Verify the temp is only used in the assignment (not referenced elsewhere)
            if !temp_used_elsewhere(stmts, i, temp_local) {
                // Rewrite: call concat(s, arg) → call string_append(s, arg)
                rewrite_to_append(&mut stmts[i], target_local);
                // Remove the now-redundant assignment
                stmts.remove(i + 1);
                // Don't advance — check the new i+1 pair
                continue;
            }
        }
        i += 1;
    }
}

/// Check if stmts[i] and stmts[i+1] form the self-concat pattern.
/// Returns (target_local, temp_local) if matched.
fn match_self_concat(call_stmt: &MirStmt, assign_stmt: &MirStmt) -> Option<(LocalId, LocalId)> {
    // Match: _t = call concat(Local(s), arg)
    let (temp, target, _arg) = match &call_stmt.kind {
        MirStmtKind::Call {
            dst: Some(temp),
            func,
            args,
        } if func.is_native("rask_string_concat") && args.len() == 2 => {
            match &args[0] {
                MirOperand::Local(s) => (*temp, *s, &args[1]),
                _ => return None,
            }
        }
        _ => return None,
    };

    // Match: s = Use(Local(_t))
    match &assign_stmt.kind {
        MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Use(MirOperand::Local(src)),
        } if *dst == target && *src == temp => Some((target, temp)),
        _ => None,
    }
}

/// Check whether `temp` is *read* anywhere other than at the call (call_idx)
/// and the assignment (call_idx + 1). Stops forward scan at next redefine of
/// `temp` — reads after a redefine see the new value, not ours.
fn temp_used_elsewhere(stmts: &[MirStmt], call_idx: usize, temp: LocalId) -> bool {
    // Check before the pair
    for j in 0..call_idx {
        if uses::stmt_reads(&stmts[j], temp) {
            return true;
        }
    }
    // Check after the pair, stopping at the next redefine of temp
    for j in (call_idx + 2)..stmts.len() {
        if uses::stmt_reads(&stmts[j], temp) {
            return true;
        }
        if uses::stmt_def(&stmts[j]) == Some(temp) {
            break;
        }
    }
    false
}

/// Rewrite a `rask_string_concat` call to in-place append.
/// Uses `rask_string_append_cstr` when the second arg is a string constant
/// (avoids allocating a temporary RaskString for the literal).
/// The return value is captured because append may COW (copy-on-write)
/// when the string is shared via refcounting, returning a new pointer.
fn rewrite_to_append(stmt: &mut MirStmt, target: LocalId) {
    if let MirStmtKind::Call { dst, func, args } = &mut stmt.kind {
        let use_cstr = matches!(args.get(1), Some(MirOperand::Constant(crate::MirConst::String(_))));
        let append = if use_cstr { "rask_string_append_cstr" } else { "rask_string_append" };
        *func = FunctionRef::reading(append).writing_string();
        *dst = Some(target); // capture return — COW may return a new pointer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, MirTerminator, MirTerminatorKind, MirType};
    use crate::function::{MirBlock, MirLocal};

    fn local(id: u32) -> LocalId {
        LocalId(id)
    }

    fn make_fn(stmts: Vec<MirStmt>) -> MirFunction {
        MirFunction {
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
            ret_ty: MirType::Void,
            locals: vec![
                MirLocal { id: local(0), name: Some("s".into()), ty: MirType::Buffer, is_param: false },
                MirLocal { id: local(1), name: Some("_t".into()), ty: MirType::Buffer, is_param: false },
                MirLocal { id: local(2), name: Some("arg".into()), ty: MirType::Buffer, is_param: false },
                MirLocal { id: local(3), name: Some("other".into()), ty: MirType::I64, is_param: false },
            ].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: stmts,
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

    fn concat_call(dst: u32, src: u32, arg: MirOperand) -> MirStmt {
        MirStmt::dummy(MirStmtKind::Call {
            dst: Some(local(dst)),
            func: FunctionRef::reading("rask_string_concat").writing_string(),
            args: vec![MirOperand::Local(local(src)), arg],
        })
    }

    fn assign_use(dst: u32, src: u32) -> MirStmt {
        MirStmt::dummy(MirStmtKind::Assign {
            dst: local(dst),
            rvalue: MirRValue::Use(MirOperand::Local(local(src))),
        })
    }

    #[test]
    fn basic_self_concat_rewrite() {
        // _t = concat(s, arg) → s = Use(_t)  ⟹  s = string_append(s, arg)
        let mut f = make_fn(vec![
            concat_call(1, 0, MirOperand::Local(local(2))),
            assign_use(0, 1),
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 1);
        match &stmts[0].kind {
            MirStmtKind::Call { dst, func, args } => {
                assert!(func.is_native("rask_string_append"));
                // Return value captured — COW may return a new pointer
                assert_eq!(*dst, Some(local(0)));
                assert_eq!(args.len(), 2);
                assert!(matches!(&args[0], MirOperand::Local(id) if *id == local(0)));
            }
            other => panic!("expected Call, got {:?}", other),
        }
    }

    #[test]
    fn self_concat_with_string_literal_uses_cstr() {
        // _t = concat(s, "x") → s = Use(_t)  ⟹  s = string_append_cstr(s, "x")
        let mut f = make_fn(vec![
            concat_call(1, 0, MirOperand::Constant(crate::MirConst::String("x".into()))),
            assign_use(0, 1),
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 1);
        match &stmts[0].kind {
            MirStmtKind::Call { dst, func, .. } => {
                assert!(func.is_native("rask_string_append_cstr"));
                assert_eq!(*dst, Some(local(0)));
            }
            other => panic!("expected Call, got {:?}", other),
        }
    }

    #[test]
    fn no_rewrite_when_different_target() {
        // _t = concat(s, arg) → other = Use(_t)  — different target, don't rewrite
        let mut f = make_fn(vec![
            concat_call(1, 0, MirOperand::Local(local(2))),
            assign_use(3, 1), // assigns to `other`, not `s`
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 2); // no change
        match &stmts[0].kind {
            MirStmtKind::Call { func, .. } => assert!(func.is_native("rask_string_concat")),
            other => panic!("expected concat Call, got {:?}", other),
        }
    }

    #[test]
    fn no_rewrite_when_temp_used_elsewhere() {
        // _t = concat(s, arg) → s = Use(_t), then _t used again
        let mut f = make_fn(vec![
            concat_call(1, 0, MirOperand::Local(local(2))),
            assign_use(0, 1),
            // _t referenced in another statement
            MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::native("print_string".to_string()),
                args: vec![MirOperand::Local(local(1))],
            }),
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 3); // no change
        match &stmts[0].kind {
            MirStmtKind::Call { func, .. } => assert!(func.is_native("rask_string_concat")),
            other => panic!("expected concat Call, got {:?}", other),
        }
    }

    #[test]
    fn no_rewrite_non_adjacent() {
        // _t = concat(s, arg), <other stmt>, s = Use(_t) — not adjacent
        let mut f = make_fn(vec![
            concat_call(1, 0, MirOperand::Local(local(2))),
            MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::native("print_i64".to_string()),
                args: vec![MirOperand::Constant(crate::MirConst::Int(42))],
            }),
            assign_use(0, 1),
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 3); // no change
    }

    #[test]
    fn multiple_self_concats_in_sequence() {
        // Two self-concats: local arg → string_append, literal arg → string_append_cstr
        let mut f = make_fn(vec![
            concat_call(1, 0, MirOperand::Local(local(2))),
            assign_use(0, 1),
            concat_call(1, 0, MirOperand::Constant(crate::MirConst::String("y".into()))),
            assign_use(0, 1),
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 2);
        match &stmts[0].kind {
            MirStmtKind::Call { dst, func, .. } => {
                assert!(func.is_native("rask_string_append"));
                assert_eq!(*dst, Some(local(0)));
            }
            other => panic!("expected string_append, got {:?}", other),
        }
        match &stmts[1].kind {
            MirStmtKind::Call { dst, func, .. } => {
                assert!(func.is_native("rask_string_append_cstr"));
                assert_eq!(*dst, Some(local(0)));
            }
            other => panic!("expected string_append_cstr, got {:?}", other),
        }
    }

    #[test]
    fn constant_first_arg_not_rewritten() {
        // _t = concat("literal", arg) → not a self-concat (first arg isn't a local)
        let mut f = make_fn(vec![
            MirStmt::dummy(MirStmtKind::Call {
                dst: Some(local(1)),
                func: FunctionRef::reading("rask_string_concat").writing_string(),
                args: vec![
                    MirOperand::Constant(crate::MirConst::String("hello".into())),
                    MirOperand::Local(local(2)),
                ],
            }),
            assign_use(0, 1),
        ]);
        optimize_function(&mut f);
        let stmts = &f.blocks[0].statements;
        assert_eq!(stmts.len(), 2); // no change — can't mutate a constant
    }
}
