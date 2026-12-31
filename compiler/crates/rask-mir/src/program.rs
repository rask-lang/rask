// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MirProgram — unified container for all MIR-level program data.
//!
//! Consolidates functions, type layouts, globals, and metadata into a single
//! value that flows through optimization and codegen. Eliminates the 10+
//! loose variables currently threaded through the compile pipeline.

use std::collections::HashMap;

use rask_layout::{EnumLayout, StructLayout};

use crate::lower::ComptimeGlobalMeta;
use crate::MirFunction;

/// Complete MIR program — everything needed after lowering.
#[derive(Debug, Clone)]
pub struct MirProgram {
    /// All lowered (and optimized) functions.
    pub functions: Vec<MirFunction>,

    /// Struct layouts indexed by StructLayoutId.
    pub struct_layouts: Vec<StructLayout>,

    /// Enum layouts indexed by EnumLayoutId.
    pub enum_layouts: Vec<EnumLayout>,

    /// Compile-time evaluated global data sections.
    pub comptime_globals: HashMap<String, ComptimeGlobalMeta>,

    /// Interface name → method names, for vtable construction.
    pub interface_methods: HashMap<String, Vec<String>>,
}

impl MirProgram {
    /// Look up a struct layout by id.
    pub fn struct_layout(&self, id: crate::StructLayoutId) -> &StructLayout {
        &self.struct_layouts[id.id as usize]
    }

    /// Look up an enum layout by id.
    pub fn enum_layout(&self, id: crate::EnumLayoutId) -> &EnumLayout {
        &self.enum_layouts[id.id as usize]
    }

    /// Iterate over all functions.
    pub fn functions(&self) -> &[MirFunction] {
        &self.functions
    }

    /// Mutable access to all functions (for optimization passes).
    pub fn functions_mut(&mut self) -> &mut Vec<MirFunction> {
        &mut self.functions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, MirBlock, MirLocal, MirTerminator, MirTerminatorKind, MirType};

    fn empty_program() -> MirProgram {
        MirProgram {
            functions: vec![],
            struct_layouts: vec![],
            enum_layouts: vec![],
            comptime_globals: HashMap::new(),
            interface_methods: HashMap::new(),
        }
    }

    #[test]
    fn empty_program_has_no_functions() {
        let prog = empty_program();
        assert!(prog.functions().is_empty());
    }

    #[test]
    fn add_and_access_function() {
        let mut prog = empty_program();
        prog.functions.push(MirFunction {
            id: crate::fid("main"),
            name: "main".to_string(),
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
            locals: vec![MirLocal {
                id: crate::LocalId(0),
                name: Some("x".to_string()),
                ty: MirType::I32,
                is_param: false,
            }].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![],
                terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
            }],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: true,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        });
        assert_eq!(prog.functions().len(), 1);
        assert_eq!(prog.functions()[0].name, "main");
    }

    #[test]
    fn struct_layout_lookup() {
        let mut prog = empty_program();
        prog.struct_layouts.push(StructLayout {
            key: None,
            name: "Point".to_string(),
            size: 16,
            align: 8,
            fields: vec![],
            is_resource: false,
        });
        let layout = prog.struct_layout(crate::StructLayoutId::new(0, 16, 8));
        assert_eq!(layout.name, "Point");
        assert_eq!(layout.size, 16);
    }

    #[test]
    fn mutable_function_access() {
        let mut prog = empty_program();
        prog.functions.push(MirFunction {
            id: crate::fid("foo"),
            name: "foo".to_string(),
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
            locals: vec![].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![],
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
        });
        prog.functions_mut()[0].name = "bar".to_string();
        assert_eq!(prog.functions()[0].name, "bar");
    }
}
