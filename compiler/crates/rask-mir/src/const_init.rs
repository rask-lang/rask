// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// The function that runs every module const's init thunk, in the order
// `rask_compiler::const_order` worked out: each const after the ones it reads.

use crate::function::{BlockId, Locals, MirBlock, MirFunction};
use crate::lower::CONST_INIT_ALL_FN;
use crate::operand::FunctionRef;
use crate::stmt::{MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind};
use crate::types::MirType;

/// `CONST_INIT_ALL_FN` as function `id`, calling `thunks` in order.
pub fn build_const_init_all(id: crate::FuncId, thunks: &[crate::FuncId]) -> MirFunction {
    let statements = thunks
        .iter()
        .map(|thunk| MirStmt::dummy(MirStmtKind::Call { dst: None, func: FunctionRef::func(*thunk), args: Vec::new() }))
        .collect();
    MirFunction {
        id,
        name: CONST_INIT_ALL_FN.to_string(),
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
        handle_temps: Default::default(),
        parts: Default::default(),
        frees: Default::default(),
        hand_drops: Default::default(),
        dropped_parts: Default::default(),
        mixed_joins: Default::default(),
        chain_bindings: Default::default(),
        taking_temps: Default::default(),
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
        params: Vec::new(),
        ret_ty: MirType::Void,
        locals: Locals::new(),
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

