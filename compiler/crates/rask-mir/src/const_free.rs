// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// Free what module-level consts hold, once the program is done with them.
//
// A `const` holding a container or a box was never freed. The drop pass places
// a release at the end of the scope that owns the value, and a module const has
// no such scope — its initializer runs before `main` and its lifetime is the
// process, so there was nowhere to put one (#1116).
//
// The frees go in a generated `rask_const_free`, which the runtime calls after
// `rask_main` returns *and after detached tasks have been awaited* — a detached
// task can still be reading a const while main is returning, so freeing at
// main's own exit would be too early.
//
// A panicking run doesn't reach it, deliberately: the process is going away, and
// walking half-built state during an abort buys nothing the OS isn't already
// doing. What freeing buys at all is the leak gate's signal — the OS reclaims
// the pages either way — and every file with a module-level container was on
// `known_leaks.txt` for this and nothing else, which hid the leaks that are real
// bugs.

use std::collections::HashMap;

use crate::function::{BlockId, LocalId, MirBlock, MirFunction, MirLocal};
use crate::lower::{const_slot_name, CONST_SLOT_PREFIX};
use crate::operand::{FunctionRef, MirOperand, MirRValue};
use crate::stmt::{MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind};
use crate::types::MirType;

/// The name the runtime calls. Declared in `runtime.c`, always emitted — an
/// empty body when the program has no const worth freeing, so the runtime has
/// one symbol to link against rather than a conditional one.
pub const CONST_FREE_FN: &str = "rask_const_free";

/// Add `rask_const_free` to the program. `thunks` names each const's init
/// thunk, as lowering made them.
pub fn add_const_free(fns: &mut Vec<MirFunction>, thunks: &std::collections::HashSet<crate::FuncId>, id: crate::FuncId) {
    if fns.iter().any(|f| f.name == CONST_FREE_FN) {
        return;
    }
    let mut owned: Vec<(String, Release, MirType)> = Vec::new();
    for func in fns.iter() {
        if !thunks.contains(&func.id) {
            continue;
        }
        if let Some((slot, free_fn, ty)) = const_a_thunk_owns(func) {
            owned.push((slot, free_fn, ty));
        }
    }
    // Last declared, first freed — the order a scope exit uses. Thunks come out
    // in declaration order, so reversing them is that.
    owned.reverse();
    fns.push(build(id, &owned));
}

/// How the value in a const's slot is given back.
enum Release {
    /// Passed to this runtime free.
    Call(&'static str),
    /// A block the value was copied into because it doesn't fit the slot:
    /// what the block holds (a string, a struct's fields) is released, then
    /// the block.
    Block(MirType),
    /// A heap closure: a const holding a function (`const PICK: func() -> i64
    /// = answer`) is one with nothing captured, since a const can't capture.
    Closure,
}

/// The const this init thunk builds, if the thing it built is ours to free.
///
/// Reads the thunk rather than the declaration: which release a value wants is
/// decided by the constructor that made it (its call's shape), and the
/// declaration only says what type it is. `const S: Shared<i64> = Shared.local(0)`
/// and `Shared.new(0)` are one declared type over two runtime objects with two
/// different releases.
fn const_a_thunk_owns(func: &MirFunction) -> Option<(String, Release, MirType)> {
    // Which locals hold the address of which slot, and which hold the result of
    // which call.
    let mut slot_of: HashMap<LocalId, String> = HashMap::new();
    let mut made_by: HashMap<LocalId, &FunctionRef> = HashMap::new();
    let mut copied_from: HashMap<LocalId, LocalId> = HashMap::new();
    let mut closures: std::collections::HashSet<LocalId> = std::collections::HashSet::new();
    let mut stored: Option<(String, LocalId)> = None;
    let mut written: HashMap<LocalId, LocalId> = HashMap::new();

    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                MirStmtKind::GlobalRef { dst, name } => {
                    if let Some(rest) = name.strip_prefix(CONST_SLOT_PREFIX) {
                        slot_of.insert(*dst, rest.to_string());
                    }
                }
                MirStmtKind::ClosureCreate { dst, heap: true, .. } => {
                    closures.insert(*dst);
                }
                MirStmtKind::Call { dst: Some(d), func: f, .. } => {
                    made_by.insert(*d, f);
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(src)) } => {
                    copied_from.insert(*dst, *src);
                }
                MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } => {
                    if let Some(slot) = slot_of.get(addr) {
                        stored = Some((slot.clone(), *v));
                    } else {
                        written.insert(*addr, *v);
                    }
                }
                _ => {}
            }
        }
    }

    let (slot, mut value) = stored?;
    // Walk back through the copies to the call that produced it.
    for _ in 0..func.locals.len().max(1) {
        if made_by.contains_key(&value) || closures.contains(&value) {
            break;
        }
        match copied_from.get(&value) {
            Some(prev) => value = *prev,
            None => return None,
        }
    }
    let ty = func
        .locals
        .iter()
        .find(|l| l.id == value)
        .map(|l| l.ty.clone())
        .unwrap_or(MirType::I64);
    if closures.contains(&value) {
        return Some((slot, Release::Closure, ty));
    }
    let ctor = made_by.get(&value)?;

    // A const whose value doesn't fit the slot is copied to the heap and the
    // slot holds that block — a `string` const is a 16-byte header, a struct
    // const its fields. Readers share the block rather than owning it, so
    // nothing freed it: `const LABEL: string = "n is {N}"` was one 16-byte
    // block, definitely lost, on every run.
    //
    // The thunk takes a reference to what it copies in, so the block owns its
    // contents too. Freeing only the block left a string built at startup
    // (`const B = "{A}x = \{"`) held forever (#1542).
    if ctor.is_native("rask_alloc") || ctor.is_native("rask_alloc_aligned") {
        let contents = written
            .get(&value)
            .and_then(|v| func.locals.get(*v))
            .map(|l| l.ty.clone())
            .unwrap_or(MirType::Ptr);
        return Some((slot, Release::Block(contents), MirType::Ptr));
    }

    let free_fn = free_for(ctor)?;
    Some((slot, Release::Call(free_fn), ty))
}

fn build(id: crate::FuncId, owned: &[(String, Release, MirType)]) -> MirFunction {
    let mut locals: Vec<MirLocal> = Vec::new();
    let mut statements: Vec<MirStmt> = Vec::new();
    let mut next = 0u32;
    let mut fresh = |locals: &mut Vec<MirLocal>, ty: MirType| {
        let id = LocalId(next);
        next += 1;
        locals.push(MirLocal { id, name: None, ty, is_param: false });
        id
    };

    for (slot, release, ty) in owned {
        let addr = fresh(&mut locals, MirType::Ptr);
        statements.push(MirStmt::dummy(MirStmtKind::GlobalRef {
            dst: addr,
            name: const_slot_name(slot),
        }));
        let value = fresh(&mut locals, ty.clone());
        statements.push(MirStmt::dummy(MirStmtKind::Assign {
            dst: value,
            rvalue: MirRValue::Deref(MirOperand::Local(addr)),
        }));
        let free = |free_fn: &str| MirStmtKind::Call {
            dst: None,
            func: free_call(free_fn),
            args: vec![MirOperand::Local(value)],
        };
        match release {
            Release::Call(free_fn) => statements.push(MirStmt::dummy(free(free_fn))),
            Release::Closure => statements.push(MirStmt::dummy(MirStmtKind::ClosureDrop { closure: value, made: None })),
            Release::Block(contents) => {
                statements.push(MirStmt::dummy(MirStmtKind::ReleaseSlot { addr: value, offset: 0, ty: contents.clone() }));
                statements.push(MirStmt::dummy(free("rask_free")));
            }
        }
    }

    MirFunction {
        id,
        name: CONST_FREE_FN.to_string(),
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
        params: Vec::new(),
        ret_ty: MirType::Void,
        locals: locals.into(),
        blocks: vec![MirBlock {
            id: BlockId(0),
            statements,
            terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
        }],
        entry_block: BlockId(0),
        is_extern_c: true,
        is_entry: false,
        span: rask_ast::Span::new(0, 0),
        inline_hint: false,
        param_modes: Vec::new(),
        item_mode_from_body: false,
        seq_body: None,
    }
}

/// What frees a value fresh out of a call to `ctor`, or `None` if the call
/// made nothing the caller owns. The call's shape says: a stdlib declaration's
/// gives it (`Vec.new()`, `Random.new()`), and a call lowering makes up states
/// it where it is emitted (`rask_vec_from_static`, a channel's ends).
pub(crate) fn free_for(ctor: &FunctionRef) -> Option<&'static str> {
    ctor.shape.and_then(|s| s.fresh_release())
}

/// The call that gives back what `free` frees. A handle's declared release is
/// a runtime symbol called as itself; anything else is a stdlib name codegen
/// dispatches.
pub(crate) fn free_call(free: &str) -> FunctionRef {
    if rask_stdlib::handles::is_declared_release(free) {
        FunctionRef::runtime(free.to_string())
    } else {
        FunctionRef::releasing(free)
    }
}
