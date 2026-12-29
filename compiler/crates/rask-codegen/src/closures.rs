// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Closure environment support — allocation, capture storage, and indirect calls.
//!
//! Closure layout (same for heap and stack):
//!   [-32..0] header: block size, owned entries, entry count, flags
//!   [0..8]   function pointer (address of the closure's compiled code)
//!   [8..]    captured variables at known offsets
//!
//! The closure value is a single i64 pointer to this block. When calling
//! through a closure, (closure_ptr + 8) is passed as the environment
//! pointer — the implicit first argument to the closure function.
//!
//! Allocation strategy is chosen per-closure by the MIR escape analysis pass:
//! - `heap: true`  → rask_alloc (escaping closures: returned, stored, spawned)
//! - `heap: false` → stack slot (non-escaping: used locally via ClosureCall)

use rask_mono::runtime_abi::{
    RASK_CLOSURE_ALIGN_SHIFT, RASK_CLOSURE_HEADER_WORDS, RASK_CLOSURE_TASK_BOUND,
};
use cranelift::prelude::*;
use cranelift_codegen::ir::{FuncRef, InstBuilder, MemFlags, StackSlotData, StackSlotKind};
use cranelift_frontend::FunctionBuilder;
use rask_mir::LocalId;
use std::collections::HashMap;

use crate::{CodegenError, CodegenResult};

/// Byte offset of func_ptr within the closure block.
pub const CLOSURE_FUNC_OFFSET: i32 = 0;

/// Byte offset where captured variables begin (right after func_ptr).
pub const CLOSURE_ENV_OFFSET: i64 = 8;

/// Tracks captured variables and their layout in a closure environment.
pub struct ClosureEnvLayout {
    /// Total environment size in bytes (captures only, excludes func_ptr header)
    pub size: u32,
    /// Captured variables: (local_id, offset, byte_size)
    pub captures: Vec<CaptureInfo>,
    /// The largest alignment a capture held by value needs. MIR lays the
    /// captures out from the environment's start, so the environment has to
    /// start on a multiple of this for an `@align(64)` capture to land on one.
    pub align: u32,
}

pub struct CaptureInfo {
    pub local_id: LocalId,
    pub offset: u32,
    pub size: u32,
    /// True when the capture holds aggregate data (String, Struct, etc.)
    /// that must be deep-copied from the pointer rather than stored as-is.
    /// Meaningless for a by-ref capture, which stores a pointer either way.
    pub is_aggregate: bool,
    /// The slot holds the variable's address rather than a copy of it — a
    /// scope-limited closure borrows what it captures (#1038).
    pub by_ref: bool,
}

impl ClosureEnvLayout {
    pub fn new() -> Self {
        ClosureEnvLayout {
            size: 0,
            captures: Vec::new(),
            align: 8,
        }
    }

    /// Add a captured variable at the offset MIR laid it out at
    /// (`rask_mir::lay_out_captures`), which is where `LoadCapture`
    /// reads it back.
    pub fn add_capture(
        &mut self,
        local_id: LocalId,
        offset: u32,
        size: u32,
        is_aggregate: bool,
        by_ref: bool,
    ) {
        self.captures.push(CaptureInfo {
            local_id,
            offset,
            size,
            is_aggregate,
            by_ref,
        });
        self.size = self.size.max(offset + size);
    }
}

/// The header in front of every closure value (`RASK_CLOSURE_HEADER_WORDS`).
const CLOSURE_HEADER_BYTES: i64 = RASK_CLOSURE_HEADER_WORDS * 8;

fn closure_flags(task_bound: bool) -> i64 {
    if task_bound { RASK_CLOSURE_TASK_BOUND } else { 0 }
}

/// Heap-allocate a closure: `[header | func_ptr | captures...]`.
///
/// `rask_closure_alloc(8 + env_size, entries, count, flags, env_align, clone)`
/// writes the header. `clone` is the closure's own clone function's address,
/// or 0 (alloc.c says when there is one). Whoever frees or clones the block is usually not the frame that
/// built it, so the byte count and what the environment owns travel with it.
/// `entries` is null for a closure that owns nothing. `task_bound` says it
/// captured a link or a `Local` box, which `spawn` refuses (#1356).
#[allow(clippy::too_many_arguments)]
pub fn allocate_closure_heap(
    builder: &mut FunctionBuilder,
    func_ptr: Value,
    layout: &ClosureEnvLayout,
    var_map: &HashMap<LocalId, Variable>,
    alloc_func: FuncRef,
    entries: Value,
    count: Value,
    clone: Value,
    task_bound: bool,
) -> CodegenResult<Value> {
    let total_size = 8 + layout.size as i64;

    let size_val = builder.ins().iconst(types::I64, total_size);
    let flags = builder.ins().iconst(types::I64, closure_flags(task_bound));
    let align = builder.ins().iconst(types::I64, i64::from(layout.align));
    let call_inst = builder.ins().call(alloc_func, &[size_val, entries, count, flags, align, clone]);
    let closure_ptr = builder.inst_results(call_inst)[0];

    store_closure_data(builder, closure_ptr, func_ptr, layout, var_map)
}

/// Stack-allocate a closure: `[header | func_ptr | captures...]` in a frame
/// slot, with the header written here and its heap flag clear. A `func` value
/// can be either kind, so dropping or cloning one reads the same header.
pub fn allocate_closure_stack(
    builder: &mut FunctionBuilder,
    func_ptr: Value,
    layout: &ClosureEnvLayout,
    var_map: &HashMap<LocalId, Variable>,
    entries: Value,
    count: Value,
    clone: Value,
    task_bound: bool,
) -> CodegenResult<Value> {
    let total_size = 8 + layout.size;
    let lead = CLOSURE_HEADER_BYTES as u32;

    // The environment is the block past the function pointer, so it's the
    // environment that has to land aligned. Past the frame's 16 the slot is
    // over-allocated and the block placed by hand.
    let closure_ptr = if layout.align <= 16 {
        // The slot is 16-aligned; the closure value sits past the header,
        // moved up so the word after it starts on a 16.
        let at = (lead + 8).next_multiple_of(16) - 8;
        let ss = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            at + total_size,
            4,
        ));
        builder.ins().stack_addr(types::I64, ss, at as i32)
    } else {
        let align = layout.align;
        let ss = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            lead + total_size + align,
            4,
        ));
        let raw = builder.ins().stack_addr(types::I64, ss, lead as i32);
        let bumped = builder.ins().iadd_imm(raw, i64::from(align - 1) + CLOSURE_ENV_OFFSET);
        let env = builder.ins().band_imm(bumped, -i64::from(align));
        builder.ins().iadd_imm(env, -CLOSURE_ENV_OFFSET)
    };

    let block = builder.ins().iconst(types::I64, i64::from(total_size) + CLOSURE_HEADER_BYTES);
    let log2 = i64::from(layout.align.max(1).trailing_zeros());
    let flags = builder.ins().iconst(
        types::I64,
        closure_flags(task_bound) | (log2 << RASK_CLOSURE_ALIGN_SHIFT),
    );
    let header = -(CLOSURE_HEADER_BYTES as i32);
    builder.ins().store(MemFlags::new(), block, closure_ptr, header);
    builder.ins().store(MemFlags::new(), entries, closure_ptr, header + 8);
    builder.ins().store(MemFlags::new(), count, closure_ptr, header + 16);
    builder.ins().store(MemFlags::new(), flags, closure_ptr, header + 24);
    builder.ins().store(MemFlags::new(), clone, closure_ptr, header + 32);

    store_closure_data(builder, closure_ptr, func_ptr, layout, var_map)
}

/// Store func_ptr and captures into an already-allocated closure block.
fn store_closure_data(
    builder: &mut FunctionBuilder,
    closure_ptr: Value,
    func_ptr: Value,
    layout: &ClosureEnvLayout,
    var_map: &HashMap<LocalId, Variable>,
) -> CodegenResult<Value> {
    // Store func_ptr at offset 0
    builder
        .ins()
        .store(MemFlags::new(), func_ptr, closure_ptr, CLOSURE_FUNC_OFFSET);

    // Store captured variables at offset 8+
    for capture in &layout.captures {
        let var = var_map.get(&capture.local_id)
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                format!("Closure capture variable {:?} not found", capture.local_id)
            ))?;
        let val = builder.use_var(*var);
        let store_offset = CLOSURE_ENV_OFFSET as i32 + capture.offset as i32;

        if capture.by_ref {
            // Borrow: the variable already holds the address of its storage —
            // a stack slot for an aggregate or an address-taken scalar, the
            // caller's own pointer for a by-ref parameter. Store that, and the
            // body's loads and stores land on the enclosing variable.
            builder
                .ins()
                .store(MemFlags::new(), val, closure_ptr, store_offset);
        } else if capture.is_aggregate {
            // Aggregate: val is a pointer to data on the parent's stack.
            // Deep-copy the data into the closure environment so it survives
            // after the parent's stack slot is reused (e.g., in a loop).
            crate::builder::copy_bytes(
                builder, val, 0, closure_ptr, store_offset, capture.size,
            );
        } else {
            // Scalar: store the value directly
            builder
                .ins()
                .store(MemFlags::new(), val, closure_ptr, store_offset);
        }
    }

    Ok(closure_ptr)
}

/// Load a captured variable from a closure environment.
pub fn load_capture(
    builder: &mut FunctionBuilder,
    env_ptr: Value,
    offset: u32,
    ty: Type,
) -> Value {
    builder
        .ins()
        .load(ty, MemFlags::new(), env_ptr, offset as i32)
}

/// Extract the function pointer from a closure value.
pub fn load_func_ptr(builder: &mut FunctionBuilder, closure_ptr: Value) -> Value {
    builder
        .ins()
        .load(types::I64, MemFlags::new(), closure_ptr, CLOSURE_FUNC_OFFSET)
}

/// Call through a closure value.
///
/// Loads func_ptr from offset 0, computes env_ptr = closure_ptr + 8,
/// prepends env_ptr to the argument list, and performs an indirect call.
/// `dst` is the destination pointer for a closure whose answer is wider than a
/// machine word — the same first-parameter convention every Rask function uses
/// (#1109). It goes ahead of the environment, because that is the order the
/// closure body's own signature was declared in.
pub fn call_closure(
    builder: &mut FunctionBuilder,
    closure_ptr: Value,
    mut sig: Signature,
    args: &[Value],
    dst: Option<Value>,
) -> cranelift_codegen::ir::Inst {
    let func_ptr = load_func_ptr(builder, closure_ptr);
    let env_ptr = builder.ins().iadd_imm(closure_ptr, CLOSURE_ENV_OFFSET);

    sig.params
        .insert(0, AbiParam::new(types::I64));
    let mut all_args = Vec::with_capacity(args.len() + 2);
    all_args.push(env_ptr);
    all_args.extend_from_slice(args);

    if let Some(dst) = dst {
        sig.params.insert(
            0,
            AbiParam::special(types::I64, cranelift_codegen::ir::ArgumentPurpose::StructReturn),
        );
        sig.returns.clear();
        all_args.insert(0, dst);
    }

    let sig_ref = builder.import_signature(sig);
    builder.ins().call_indirect(sig_ref, func_ptr, &all_args)
}

/// Drop a closure: release what its environment owns, and the block too when
/// it is a heap one.
pub fn free_closure(
    builder: &mut FunctionBuilder,
    closure_ptr: Value,
    free_func: FuncRef,
) {
    builder.ins().call(free_func, &[closure_ptr]);
}

/// Perform a plain indirect call through a function pointer (no closure env).
pub fn call_indirect(
    builder: &mut FunctionBuilder,
    func_ptr: Value,
    sig: Signature,
    args: &[Value],
) -> cranelift_codegen::ir::Inst {
    let sig_ref = builder.import_signature(sig);
    builder.ins().call_indirect(sig_ref, func_ptr, args)
}
