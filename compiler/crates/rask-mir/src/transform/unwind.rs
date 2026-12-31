// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Frame unwind records (ctrl.panic/U6).
//!
//! A panic leaves its frames by `longjmp`, straight past every release the
//! compiler put at their ends. The release passes arm a slot of the frame's
//! unwind record while a value is the frame's and disarm it when it stops
//! being (`analysis::ownership::place_unwind`); this pass, last, does the same
//! for strings and then builds what reads the record: `<fn>__unwind`, which
//! releases each slot still armed. Codegen pushes the record on entry, after
//! nothing, so the frame's own `ensure`s run first and still see what it owns.
//!
//! A string released by an `rc_dec` isn't on the ownership plan. It holds a
//! reference of its own from where it is written to that `rc_dec`, so it is
//! read off the finished MIR: the frame's wherever an `rc_dec` of it is still
//! ahead.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::analysis::{cfg, uses};
use crate::{
    BlockId, LocalId, MirBlock, MirConst, MirFunction, MirLocal, MirOperand, MirRValue, MirStmt,
    MirStmtKind, MirTerminator, MirTerminatorKind, MirType, UnwindRelease,
};

/// The suffix of the function that releases what a frame's record holds.
/// Codegen looks it up by name.
pub const UNWIND_SUFFIX: &str = "__unwind";

/// Bytes ahead of the first slot: the record's link and its `run` pointer
/// (`RaskUnwindRec` in the runtime).
pub fn record_header(target: rask_ast::Target) -> u32 {
    2 * target.word()
}

/// Where slot `i` sits in a record. Each slot is one word.
pub fn slot_offset(i: u32, target: rask_ast::Target) -> u32 {
    record_header(target) + target.word() * i
}

/// Arm the strings, then build every function's unwind glue.
pub fn build_unwind_records(fns: &mut Vec<MirFunction>, ctx: &mut crate::transform::pass::PassContext) {
    let mut glue = Vec::new();
    for func in fns.iter_mut() {
        arm_strings(func);
        drop_unreleasable_slots(func);
        if let Some(g) = unwind_glue(func, ctx) {
            func.unwind_glue = Some(g.id);
            glue.push(g);
        }
    }
    fns.extend(glue);
}

/// Arm each string local wherever an `rc_dec` of it is still ahead.
///
/// Backwards first: a string is pending where some path reaches an `rc_dec`
/// of it without writing it again. Then forwards: armed after each write it
/// is pending past, disarmed before each `rc_dec`, and disarmed on an edge
/// into a block where it isn't pending any more (it went to a keeper on that
/// side, or into a phi).
fn arm_strings(func: &mut MirFunction) {
    let params: HashSet<LocalId> = func.params.iter().map(|p| p.id).collect();
    let addr = crate::transform::addr_taken::analyze(func);
    let strings: BTreeSet<LocalId> = func
        .locals_of_type(&MirType::Buffer)
        .into_iter()
        .filter(|l| !params.contains(l) && !addr.contains(*l))
        .collect();
    let released: BTreeSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::RcDec { local } if strings.contains(local) => Some(*local),
            _ => None,
        })
        .collect();
    if released.is_empty() {
        return;
    }

    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let succs: Vec<Vec<usize>> = func
        .blocks
        .iter()
        .map(|b| cfg::successors(&b.terminator).iter().filter_map(|s| index.get(s).copied()).collect())
        .collect();
    // Before statement `si` of a block, from what is pending after it.
    let step = |stmt: &MirStmt, after: &mut BTreeSet<LocalId>| {
        if let Some(d) = uses::stmt_def(stmt) {
            after.remove(&d);
        }
        if let MirStmtKind::RcDec { local } = &stmt.kind {
            if released.contains(local) {
                after.insert(*local);
            }
        }
    };
    let n = func.blocks.len();
    let mut pending_in: Vec<BTreeSet<LocalId>> = vec![BTreeSet::new(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..n).rev() {
            let mut p: BTreeSet<LocalId> = BTreeSet::new();
            for &s in &succs[bi] {
                p.extend(pending_in[s].iter().copied());
            }
            for stmt in func.blocks[bi].statements.iter().rev() {
                step(stmt, &mut p);
            }
            if p != pending_in[bi] {
                pending_in[bi] = p;
                changed = true;
            }
        }
    }

    // Nothing is armed in an `ensure` body a cleanup return runs: the frame
    // released what it owned at the cleanup return.
    let cleanup = cfg::cleanup_only_blocks(func);
    let base = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::UnwindArm { slot, .. } | MirStmtKind::UnwindDisarm { slot } => Some(*slot + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let slot_of: HashMap<LocalId, u32> = released.iter().enumerate().map(|(i, l)| (*l, base + i as u32)).collect();
    let arm = |l: LocalId| MirStmt::dummy(MirStmtKind::UnwindArm {
        slot: slot_of[&l],
        value: l,
        release: UnwindRelease {
            placeholder: l,
            stmts: vec![MirStmt::dummy(MirStmtKind::RcDec { local: l })],
        },
    });
    let disarm = |l: LocalId| MirStmt::dummy(MirStmtKind::UnwindDisarm { slot: slot_of[&l] });

    let mut edges: Vec<(BlockId, BlockId, Vec<MirStmt>)> = Vec::new();
    for bi in 0..n {
        let id = func.blocks[bi].id;
        let mut out_pending: BTreeSet<LocalId> = BTreeSet::new();
        for &s in &succs[bi] {
            out_pending.extend(pending_in[s].iter().copied());
        }
        if !matches!(func.blocks[bi].terminator.kind, MirTerminatorKind::CleanupReturn { .. }) {
            for &s in &succs[bi] {
                let gone: Vec<MirStmt> =
                    out_pending.difference(&pending_in[s]).map(|l| disarm(*l)).collect();
                if !gone.is_empty() {
                    edges.push((id, func.blocks[s].id, gone));
                }
            }
        }
        // Pending after each statement, back to front.
        let stmts = &func.blocks[bi].statements;
        let mut after: Vec<BTreeSet<LocalId>> = vec![BTreeSet::new(); stmts.len()];
        let mut p = out_pending;
        for (si, stmt) in stmts.iter().enumerate().rev() {
            after[si] = p.clone();
            step(stmt, &mut p);
        }
        let phis = stmts.iter().take_while(|s| matches!(s.kind, MirStmtKind::Phi { .. })).count();
        let armable = !cleanup.contains(&id);
        let old = std::mem::take(&mut func.blocks[bi].statements);
        let mut out: Vec<MirStmt> = Vec::with_capacity(old.len());
        let mut phi_arms: Vec<MirStmt> = Vec::new();
        for (si, stmt) in old.into_iter().enumerate() {
            if let MirStmtKind::RcDec { local } = &stmt.kind {
                if released.contains(local) {
                    out.push(disarm(*local));
                }
            }
            let def = uses::stmt_def(&stmt).filter(|d| armable && released.contains(d) && after[si].contains(d));
            out.push(stmt);
            if let Some(d) = def {
                if si < phis {
                    phi_arms.push(arm(d));
                } else {
                    out.push(arm(d));
                }
            }
            if si + 1 == phis {
                out.append(&mut phi_arms);
            }
        }
        func.blocks[bi].statements = out;
    }
    crate::analysis::ownership::insert_on_edges(func, edges);
}

/// Locals a release reads that it doesn't write first, other than the value.
fn reads_outside(release: &UnwindRelease) -> bool {
    let mut defined: HashSet<LocalId> = HashSet::from([release.placeholder]);
    for stmt in &release.stmts {
        if uses::stmt_uses(stmt).iter().any(|l| !defined.contains(l)) {
            return true;
        }
        if let Some(d) = uses::stmt_def(stmt) {
            defined.insert(d);
        }
    }
    false
}

/// Take out every slot whose release needs more of the frame than its value:
/// a closure freed along with the environments it swallowed names each of
/// them. Left unarmed, a panic leaks what it holds rather than reading a local
/// the glue doesn't have.
fn drop_unreleasable_slots(func: &mut MirFunction) {
    let bad: HashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::UnwindArm { slot, release, .. } if reads_outside(release) => Some(*slot),
            _ => None,
        })
        .collect();
    if bad.is_empty() {
        return;
    }
    for block in &mut func.blocks {
        block.statements.retain(|s| match &s.kind {
            MirStmtKind::UnwindArm { slot, .. } | MirStmtKind::UnwindDisarm { slot } => !bad.contains(slot),
            _ => true,
        });
    }
}

/// `<fn>__unwind(record)`: for each slot, if it holds something, release it
/// the way the frame would have. `None` for a frame that arms nothing, which
/// then gets no record at all.
fn unwind_glue(func: &MirFunction, ctx: &mut crate::transform::pass::PassContext) -> Option<MirFunction> {
    let target = ctx.target;
    let mut releases: BTreeMap<u32, &UnwindRelease> = BTreeMap::new();
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let MirStmtKind::UnwindArm { slot, release, .. } = &stmt.kind {
            releases.entry(*slot).or_insert(release);
        }
    }
    if releases.is_empty() {
        return None;
    }
    let original: HashMap<LocalId, &MirLocal> = func.locals.iter().chain(func.params.iter()).map(|l| (l.id, l)).collect();
    // A scalar that lives in a cell (its address went to a `mutate` call or a
    // closure) is armed as the cell's address, which codegen keeps in its
    // variable; the same analysis says which.
    let in_cell = crate::transform::addr_taken::analyze(func);

    let record = LocalId(0);
    let record_local =
        MirLocal { id: record, name: Some("record".to_string()), ty: MirType::Ptr, is_param: true };
    let mut locals: Vec<MirLocal> = vec![record_local.clone()];
    let mut fresh = |ty: MirType| -> LocalId {
        let id = LocalId(locals.len() as u32);
        locals.push(MirLocal { id, name: None, ty, is_param: false });
        id
    };

    // Slots in a row that release the same way become one loop over the
    // record instead of a branch each. A long function arms a slot per
    // string temporary, and a chain of thousands of blocks here took
    // Cranelift longer than the function itself (#3162).
    let shape = |release: &UnwindRelease| -> String {
        let ph = LocalId(u32::MAX);
        let map = HashMap::from([(release.placeholder, ph)]);
        let stmts: Vec<MirStmtKind> = release
            .stmts
            .iter()
            .map(|s| {
                let mut s = s.clone();
                rename(&mut s, &map);
                s.kind
            })
            .collect();
        let ty = original.get(&release.placeholder).map(|l| l.ty.clone());
        format!("{:?}|{:?}|{}", ty, stmts, in_cell.contains(release.placeholder))
    };
    let mut runs: Vec<(u32, u32)> = Vec::new();
    let mut last: Option<(u32, String)> = None;
    for (&i, release) in &releases {
        let key = shape(release);
        match (&last, runs.last_mut()) {
            (Some((prev, k)), Some(run)) if *prev + 1 == i && *k == key => run.1 = i + 1,
            _ => runs.push((i, i + 1)),
        }
        last = Some((i, key));
    }
    // A run this short costs fewer blocks unrolled than as a loop.
    const LOOP_FROM: u32 = 3;
    let runs: Vec<(u32, u32)> = runs
        .into_iter()
        .flat_map(|(a, b)| if b - a >= LOOP_FROM { vec![(a, b)] } else { (a..b).map(|i| (i, i + 1)).collect() })
        .collect();

    // Each run starts at block `k`; the blocks inside a run come after.
    let entry = |k: usize| BlockId(k as u32);
    let mut next_id = runs.len() as u32 + 1;
    let mut new_block = || {
        let id = BlockId(next_id);
        next_id += 1;
        id
    };
    let word = target.word();
    let load = |raw: LocalId, index: MirOperand| {
        MirStmt::dummy(MirStmtKind::Assign {
            dst: raw,
            rvalue: MirRValue::ArrayIndex { base: MirOperand::Local(record), index, elem_size: word, inline: false },
        })
    };
    let is_armed = |armed: LocalId, raw: LocalId| {
        MirStmt::dummy(MirStmtKind::Assign {
            dst: armed,
            rvalue: MirRValue::BinaryOp {
                op: crate::BinOp::Ne,
                left: MirOperand::Local(raw),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        })
    };
    let goto = |target: BlockId| MirTerminator::dummy(MirTerminatorKind::Goto { target });
    let mut blocks: Vec<MirBlock> = Vec::new();
    for (k, &(a, b)) in runs.iter().enumerate() {
        let next = entry(k + 1);
        let release = releases[&a];
        let raw = fresh(MirType::Ptr);
        let armed = fresh(MirType::Bool);
        let body_id = new_block();
        let index_of = |i: u32| (slot_offset(i, target) / word) as i64;
        // `then` is where the body goes once it has released the slot.
        let then = if b - a == 1 {
            blocks.push(MirBlock {
                id: entry(k),
                statements: vec![
                    load(raw, MirOperand::Constant(MirConst::Int(index_of(a)))),
                    is_armed(armed, raw),
                ],
                terminator: MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(armed),
                    then_block: body_id,
                    else_block: next,
                }),
            });
            next
        } else {
            // entry: at = first; goto cond
            // cond:  if at < end goto step else next
            // step:  raw = record[at]; at += 1; if raw != 0 goto body else cond
            let at = fresh(MirType::I64);
            let more = fresh(MirType::Bool);
            let cond_id = new_block();
            let step_id = new_block();
            blocks.push(MirBlock {
                id: entry(k),
                statements: vec![MirStmt::dummy(MirStmtKind::Assign {
                    dst: at,
                    rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(index_of(a)))),
                })],
                terminator: goto(cond_id),
            });
            blocks.push(MirBlock {
                id: cond_id,
                statements: vec![MirStmt::dummy(MirStmtKind::Assign {
                    dst: more,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::BinOp::Lt,
                        left: MirOperand::Local(at),
                        right: MirOperand::Constant(MirConst::Int(index_of(b))),
                    },
                })],
                terminator: MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(more),
                    then_block: step_id,
                    else_block: next,
                }),
            });
            blocks.push(MirBlock {
                id: step_id,
                statements: vec![
                    load(raw, MirOperand::Local(at)),
                    MirStmt::dummy(MirStmtKind::Assign {
                        dst: at,
                        rvalue: MirRValue::BinaryOp {
                            op: crate::BinOp::Add,
                            left: MirOperand::Local(at),
                            right: MirOperand::Constant(MirConst::Int(1)),
                        },
                    }),
                    is_armed(armed, raw),
                ],
                terminator: MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(armed),
                    then_block: body_id,
                    else_block: cond_id,
                }),
            });
            cond_id
        };

        // The value is one word whatever it is: a handle, a string pointer,
        // or the address of what the frame holds in place. A local of an
        // aggregate type would get a slot of its own and be copied into, so
        // it is a pointer here, and a walk over what sits at that address
        // says the type it walks (`ReleaseSlot`) instead of reading it off
        // the local.
        let mut map: HashMap<LocalId, LocalId> = HashMap::new();
        let ph_ty = original.get(&release.placeholder).map(|l| l.ty.clone()).unwrap_or(MirType::Ptr);
        // A string released by value (`rc_dec`) is read out of its slot; one
        // released in place (`ReleaseSlot`) is walked at the slot's address.
        let in_place = release.stmts.iter().any(|s| {
            matches!(&s.kind,
                MirStmtKind::Drop { local: l } | MirStmtKind::ReleaseSlot { addr: l, .. }
                    if *l == release.placeholder)
        });
        // A value held in a register (a handle, a container, a heap block)
        // is the word itself, released as the normal path releases it.
        let at_address = ph_ty.passed_by_address() || in_cell.contains(release.placeholder);
        let value = fresh(match ph_ty {
            _ if !at_address => ph_ty.clone(),
            MirType::Buffer if !in_place => MirType::Buffer,
            _ => MirType::Ptr,
        });
        map.insert(release.placeholder, value);
        let mut stmts = vec![MirStmt::dummy(MirStmtKind::Assign {
            dst: value,
            rvalue: MirRValue::Use(MirOperand::Local(raw)),
        })];
        for stmt in &release.stmts {
            let mut stmt = match &stmt.kind {
                MirStmtKind::Drop { local } if *local == release.placeholder && at_address => {
                    MirStmt::new(
                        MirStmtKind::ReleaseSlot { addr: *local, offset: 0, ty: ph_ty.clone() },
                        stmt.span,
                    )
                }
                _ => stmt.clone(),
            };
            if let Some(d) = uses::stmt_def(&stmt) {
                let ty = original.get(&d).map(|l| l.ty.clone()).unwrap_or(MirType::Ptr);
                let id = fresh(ty);
                map.insert(d, id);
            }
            rename(&mut stmt, &map);
            stmts.push(stmt);
        }
        blocks.push(MirBlock { id: body_id, statements: stmts, terminator: goto(then) });
    }
    blocks.push(MirBlock {
        id: entry(runs.len()),
        statements: Vec::new(),
        terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
    });
    blocks.sort_by_key(|b| b.id.0);

    let params = vec![record_local];
    Some(MirFunction {
        id: ctx.fresh_func(),
        name: format!("{}{}", func.name, UNWIND_SUFFIX),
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
        params,
        ret_ty: MirType::Void,
        locals: locals.into(),
        blocks,
        entry_block: entry(0),
        is_extern_c: false,
        is_entry: false,
        span: rask_ast::Span::new(0, 0),
        inline_hint: false,
        param_modes: vec![rask_ast::ty::ParamMode::Borrow],
        item_mode_from_body: false,
        seq_body: None,
        returns_frame_pointer: false,
    })
}

/// Point a copied release statement at the glue's own locals.
fn rename(stmt: &mut MirStmt, map: &HashMap<LocalId, LocalId>) {
    uses::visit_stmt_use_locals_mut(stmt, &mut |id, _| {
        if let Some(n) = map.get(id) {
            *id = *n;
        }
    });
    let def = match &mut stmt.kind {
        MirStmtKind::Assign { dst, .. } => Some(dst),
        MirStmtKind::Call { dst: Some(d), .. } => Some(d),
        _ => None,
    };
    if let Some(d) = def {
        if let Some(n) = map.get(d) {
            *d = *n;
        }
    }
}
