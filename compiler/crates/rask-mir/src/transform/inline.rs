// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Function inlining — cross-function MIR transform (Phase F).
//!
//! Replaces Call statements with the callee's body, renumbering all
//! BlockIds and LocalIds to avoid conflicts. Source spans are preserved
//! on inlined code (IN4).
//!
//! Heuristics (from comp.architecture):
//! - IN2: Functions ≤ MAX_INLINE_STMTS, counting what is inlined into them → inline
//! - IN3: Functions called once → always inline (no code size cost)
//! - `@inline` → inline whatever the size
//! - Recursive functions → never inline
//! - Extern functions → never inline
//! - A frame over `FRAME_CHECKED_IN_PLACE` → never inline: in the caller it
//!   would make the caller's frame that big, and the stack check for it would
//!   fire at the caller's entry, ahead of code that runs before the call
//! - A callee with locals in memory → never into a recursive caller, which
//!   would pay for them at every level

use std::collections::HashMap;

use rask_ast::ty::ParamMode;

use crate::analysis::call_graph::CallGraph;
use crate::operand::{BinOp, MirConst};
use crate::{
    FuncId,
    BlockId, LocalId, MirBlock, MirFunction, MirLocal, MirOperand,
    MirRValue, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind, MirType, Span,
};

/// DI5: metadata for a region of inlined code within a function.
/// Returned as a side-channel from the inlining pass — not stored on MirFunction.
#[derive(Debug, Clone)]
pub struct InlineRegion {
    /// Name of the callee function that was inlined.
    pub callee_name: String,
    /// Span of the call site in the caller (for DW_AT_call_line).
    pub call_site: Span,
    /// Source byte offset range of the callee's body.
    /// Used to identify which native srclocs belong to this inline region.
    pub callee_body_span: Span,
}

/// For each block inlining copied into a caller, the calls it was copied for,
/// innermost first. A statement whose span names no source file (a stdlib
/// body written in Rask) is reported at the first of these that does: a
/// panic in an inlined `Vec.to_vec` names the user's line that called it.
pub type InlineSites = HashMap<FuncId, HashMap<BlockId, Vec<Span>>>;

/// Maximum MIR statement count for size-based inlining (IN2).
const MAX_INLINE_STMTS: usize = 20;

/// Maximum inlining depth to prevent unbounded growth from chains of
/// always-inline (called-once) functions.
const MAX_INLINE_DEPTH: usize = 8;

/// Run the inlining pass over all functions.
///
/// Returns DI5 inline region metadata as a side-channel (caller name → regions).
/// This keeps debug concerns out of MirFunction.
pub fn inline_functions(
    fns: &mut Vec<MirFunction>,
    target: rask_ast::Target,
) -> (HashMap<FuncId, Vec<InlineRegion>>, InlineSites) {
    let mut inline_metadata: HashMap<FuncId, Vec<InlineRegion>> = HashMap::new();
    let mut sites: InlineSites = HashMap::new();

    // Build call graph for heuristics
    let cg = CallGraph::build(fns);

    // Snapshot callee bodies (we read callees while mutating callers).
    // Only snapshot functions that are candidates for inlining.
    //
    // Skip functions whose body writes through a parameter (mutate-param
    // writeback). Inlining copies args into fresh locals before lowering the
    // body, so the writeback would land in the fresh local instead of the
    // caller's storage.
    let writers = params_written_through(fns);
    let candidates: HashMap<FuncId, &MirFunction> = fns
        .iter()
        .filter(|f| !cg.is_recursive(f.id))
        .filter(|f| !writers.get(&f.id).is_some_and(|s| !s.is_empty()))
        .filter(|f| !builds_borrowing_closure(f))
        .filter(|f| locals_size(f, target) <= crate::FRAME_CHECKED_IN_PLACE)
        .map(|f| (f.id, f))
        .collect();
    let mut sizes = HashMap::new();
    let chosen: Vec<FuncId> = candidates
        .keys()
        .copied()
        .filter(|&id| inlines(&cg, &candidates, &mut sizes, id))
        .collect();
    let callee_bodies: HashMap<FuncId, MirFunction> =
        chosen.into_iter().map(|id| (id, candidates[&id].clone())).collect();

    if callee_bodies.is_empty() {
        return (inline_metadata, sites);
    }

    // Inline into each function
    for func in fns.iter_mut() {
        let mut own = HashMap::new();
        inline_into_function(func, &callee_bodies, &cg, 0, &mut inline_metadata, &mut own, target);
        if !own.is_empty() {
            sites.insert(func.id, own);
        }
    }

    (inline_metadata, sites)
}

/// True if the function builds a closure that borrows what it captures.
///
/// Such a function can't be inlined. `transform::addr_taken` has already given
/// each captured scalar a home in memory and rewritten the body's reads and
/// writes to go through it, but it ran before this pass. Copying the statements
/// into a caller moves the `ClosureCreate` away from that preparation: the
/// caller's fresh locals hold values, so the closure would take the address of
/// a variable nothing made memory-resident, and codegen would find a local
/// declared as a pointer being assigned an `i32` (#1038).
///
/// Same shape as the `mutate`-parameter exclusion below — inlining copies the
/// argument into a fresh local, and anything that depended on the original
/// storage is left pointing at the wrong thing.
fn builds_borrowing_closure(func: &MirFunction) -> bool {
    func.blocks
        .iter()
        .flat_map(|b| &b.statements)
        .any(|s| match &s.kind {
            MirStmtKind::ClosureCreate { captures, .. }
            | MirStmtKind::EnsureHookRegister { captures, .. } => {
                captures.iter().any(|c| c.by_ref)
            }
            _ => false,
        })
}

/// Storage a body reaches by address and can write for someone else: one
/// of its parameters, or a variable of the frame that made it, captured by
/// reference and found at that offset of the environment.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Root {
    Param(usize),
    Capture(u32),
}

/// Locals that name a parameter's or a by-reference capture's storage: the
/// local itself, plus whatever is derived from it by a copy or by adding a
/// field offset. Both `Store` and a forwarded call argument are checked
/// against this rather than against the ids, so an address computed on the
/// way to a write still counts.
fn storage_aliases(f: &MirFunction) -> HashMap<LocalId, Root> {
    let mut alias: HashMap<LocalId, Root> =
        f.params.iter().enumerate().map(|(i, p)| (p.id, Root::Param(i))).collect();
    for s in f.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let MirStmtKind::LoadCapture { dst, offset, access, .. } = &s.kind {
            if matches!(access, crate::CaptureAccess::Borrowed | crate::CaptureAccess::Out) {
                alias.insert(*dst, Root::Capture(*offset));
            }
        }
    }
    let placed = placed_locals(f);
    // A derived local can be defined after the one it comes from is itself
    // discovered, so iterate rather than assuming a single pass reaches all.
    loop {
        let mut changed = false;
        for b in &f.blocks {
            for s in &b.statements {
                // A name bound where an element sits (`for mutate e in a`,
                // `with a[1] as e`) is that element.
                if let MirStmtKind::BindPlace { dst, addr } = &s.kind {
                    if let Some(&r) = alias.get(addr) {
                        changed |= alias.insert(*dst, r).is_none();
                    }
                    continue;
                }
                // A lend's data pointer is the lent storage, so a call that
                // writes through the lend writes the parameter.
                if let MirStmtKind::InterfaceLend { dst, addr: MirOperand::Local(a), .. } = &s.kind {
                    if let Some(&r) = alias.get(a) {
                        changed |= alias.insert(*dst, r).is_none();
                    }
                    continue;
                }
                let MirStmtKind::Assign { dst, rvalue } = &s.kind else { continue };
                let src = match rvalue {
                    MirRValue::Use(MirOperand::Local(id)) => *id,
                    // Only `base + offset`: the base is the address, and a
                    // constant offset keeps it inside the same storage.
                    MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(id), .. } => *id,
                    // The address of a bound element is the element's
                    // address (`f(mutate e)` inside `for mutate e in a`).
                    // A parameter's address is its storage: a `mutate
                    // string` is forwarded as `&p`, and inlined onto a fresh
                    // local the inner write landed there (#2860). The address
                    // of a copy of a parameter is the copy's, so only the
                    // parameter itself.
                    MirRValue::Ref(id) if placed.contains(id) || f.params.iter().any(|p| p.id == *id) => *id,
                    _ => continue,
                };
                let Some(&r) = alias.get(&src) else { continue };
                if alias.insert(*dst, r).is_none() {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    alias
}

fn placed_locals(f: &MirFunction) -> std::collections::HashSet<LocalId> {
    f.blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::BindPlace { dst, .. } => Some(*dst),
            _ => None,
        })
        .collect()
}

/// Which parameter positions a function can write through, by name.
///
/// A direct `Store` to a parameter is the obvious case, and it's all this used
/// to look for. But *forwarding* a parameter to something that writes through
/// it is every bit as unsafe to inline, and that was missed:
///
/// ```text
/// func bump(mutate c: Ctr) { c.n += 1 }                // stores to param: excluded
/// func bump_nested(mutate c: Ctr) { bump(mutate c) }    // only forwards: inlined
/// ```
///
/// Inlining `bump_nested` copies the argument into a fresh local first, so the
/// inner `bump` incremented the copy and the caller never saw it. One call deep
/// worked, two didn't (#702).
///
/// So the property is transitive: a function writes through parameter `i` if it
/// stores to it, or it passes it as argument `j` to a callee that writes through
/// its own parameter `j`. Iterated to a fixpoint over the known functions.
///
/// The same hole exists one level down, and cost the rack its root edges (#984).
/// An edge write does not pass the parameter — it passes an address computed
/// from it:
///
/// ```text
/// func attach(mutate h: Holder, n: Link<Node>) { h.root = n }
///
///     _5 = _0 + 0            // the parameter, plus the field's offset
///     rask_link_set(_5, _1)  // the argument is _5, never _0
/// ```
///
/// Matching arguments against parameter ids alone misses that, so `attach`
/// looked inlinable, the argument was copied into a fresh local, and the write
/// landed on the copy. So an argument counts when it *aliases* a parameter —
/// the parameter itself, or anything derived from it by a copy or by address
/// arithmetic.
///
/// Only pointer-shaped parameters are tracked. A scalar passed by value can't be
/// written through, so a function forwarding an `i64` stays inlinable. An
/// unknown callee (extern, stdlib) is assumed to write through any pointer-shaped
/// argument, because there's nothing here that could prove otherwise.
///
/// A callee reached through a value is unknown too, and only plain `Call`
/// statements were looked at, so a parameter handed to a closure or to an
/// interface method was never seen as forwarded:
///
/// ```text
/// func write<R>(mutate self, body: |mutate i64| -> R) -> R {
///     return body(mutate self.value)      // closure_call(_1, _0): _0 is self
/// }
/// ```
///
/// `write` was inlined, `self` became a copy of the caller's struct, and the
/// closure's store landed on the copy: `c.write(|mutate v| { v += 41 })` left
/// `c.value` alone (#1659). A scalar `mutate` parameter survived the same
/// shape only because it is a pointer *value*, which still points at the
/// caller's variable after being copied; an aggregate's local *is* the
/// storage, so copying it is what loses the write.
pub(crate) fn params_written_through(fns: &[MirFunction]) -> HashMap<FuncId, std::collections::HashSet<usize>> {
    use std::collections::HashSet;

    let known: HashMap<FuncId, &MirFunction> =
        fns.iter().map(|f| (f.id, f)).collect();

    // What each body writes, parameters and by-reference captures alike. A
    // `for` body over a sequence is a closure that reaches the loop's
    // variables by reference, so `w = Bag(...)` in it writes the `mutate w`
    // of the function around the loop. Counting parameters only, that
    // function looked like it left `w` alone, the caller kept freeing its own
    // copy of the old value, and the value the loop handed on was freed
    // twice (#2182).
    let mut written: HashMap<FuncId, HashSet<Root>> = HashMap::new();

    // Seed with direct stores. An element store is one: `a[0] = x` on a
    // `mutate a: [string; 2]` writes the caller's array, and inlined onto a
    // copy of it the caller never saw the write.
    for f in fns {
        let mut set = HashSet::new();
        let alias = storage_aliases(f);
        // Assigning a bound element writes the element; assigning a copy
        // of a parameter writes only the copy. A by-reference capture's own
        // local is the creator's variable: assigning it writes there.
        let placed = placed_locals(f);
        for b in &f.blocks {
            for s in &b.statements {
                let written = match &s.kind {
                    MirStmtKind::Assign { dst, .. } if placed.contains(dst) => Some(dst),
                    MirStmtKind::Assign { dst, .. } if loads_capture(f, *dst) => Some(dst),
                    MirStmtKind::Store { addr, .. } => Some(addr),
                    MirStmtKind::ArrayStore { base, .. } => Some(base),
                    MirStmtKind::LaneOp { dst, .. } => Some(dst),
                    MirStmtKind::ZeroAggregate { local } => Some(local),
                    _ => None,
                };
                if let Some(&r) = written.and_then(|w| alias.get(w)) {
                    set.insert(r);
                }
            }
        }
        written.insert(f.id, set);
    }

    // Propagate through forwarding and through closures made over the
    // storage until nothing changes.
    loop {
        let mut changed = false;
        for f in fns {
            let alias = storage_aliases(f);
            let shaped = |id: &LocalId, r: Root| match r {
                Root::Param(i) => pointer_shaped(&f.params[i].ty),
                Root::Capture(_) => f.locals.iter().any(|l| l.id == *id && pointer_shaped(&l.ty)),
            };
            let mut add: HashSet<Root> = HashSet::new();
            for b in &f.blocks {
                for s in &b.statements {
                    // A closure made here over the storage by reference
                    // writes it wherever its body writes that capture.
                    if let MirStmtKind::ClosureCreate { func: body_id, captures, .. } = &s.kind {
                        let body = known.get(body_id).map(|_| written.get(body_id));
                        for c in captures.iter().filter(|c| c.by_ref) {
                            let Some(&r) = alias.get(&c.local_id) else { continue };
                            let writes = match body {
                                Some(set) => set.is_some_and(|set| set.contains(&Root::Capture(c.offset))),
                                // Nothing to inspect — assume the worst.
                                None => true,
                            };
                            if writes {
                                add.insert(r);
                            }
                        }
                        continue;
                    }
                    // Every statement that hands arguments to a callee. A
                    // closure or an interface method has no body here to
                    // inspect, so it is an unknown callee.
                    let (callee, args, receiver) = match &s.kind {
                        MirStmtKind::Call { func, args, .. } => (func.func_id(), args, None),
                        MirStmtKind::ClosureCall { args, .. } => (None, args, None),
                        // The receiver too: a `mutate self` method writes
                        // through it, and a lent one is the caller's storage.
                        MirStmtKind::InterfaceCall { args, interface_object, .. } => {
                            (None, args, Some(*interface_object))
                        }
                        _ => continue,
                    };
                    // Positions matter for a known callee; the receiver only
                    // comes with an unknown one, so it needs none.
                    let args = args.iter().map(|a| match a {
                        MirOperand::Local(id) => Some(*id),
                        _ => None,
                    });
                    for (j, id) in args.enumerate().chain(receiver.map(|r| (usize::MAX, Some(r)))) {
                        let Some(id) = id else { continue };
                        let Some(&r) = alias.get(&id) else { continue };
                        if !shaped(&id, r) {
                            continue;
                        }
                        let callee_writes = match callee.filter(|id| known.contains_key(id)) {
                            Some(id) => written.get(&id).is_some_and(|s| s.contains(&Root::Param(j))),
                            // Nothing to inspect — assume the worst.
                            None => true,
                        };
                        if callee_writes {
                            add.insert(r);
                        }
                    }
                }
            }
            if let Some(set) = written.get_mut(&f.id) {
                for r in add {
                    changed |= set.insert(r);
                }
            }
        }
        if !changed {
            break;
        }
    }

    written
        .into_iter()
        .map(|(name, set)| {
            let params = set.into_iter().filter_map(|r| match r {
                Root::Param(i) => Some(i),
                Root::Capture(_) => None,
            });
            (name, params.collect())
        })
        .collect()
}

/// `id` is where a body keeps a variable it captured by reference.
fn loads_capture(f: &MirFunction, id: LocalId) -> bool {
    f.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| {
        matches!(&s.kind, MirStmtKind::LoadCapture { dst, access: crate::CaptureAccess::Borrowed | crate::CaptureAccess::Out, .. } if *dst == id)
    })
}

fn pointer_shaped(ty: &MirType) -> bool {
    matches!(
        ty,
        MirType::Ptr
            | MirType::Container(_)
            | MirType::Struct(_)
            | MirType::Enum(_)
            | MirType::Tuple(_)
            | MirType::Array { .. }
            | MirType::Buffer
            | MirType::Option(_)
            | MirType::Result { .. }
            // A fat pointer whose data is the value: a lent one is the
            // caller's own storage.
            | MirType::InterfaceObject { .. }
    )
}

fn locals_size(f: &MirFunction, target: rask_ast::Target) -> u32 {
    f.locals.iter().fold(0u32, |sum, l| sum.saturating_add(rask_layout::size_of(&l.ty, target)))
}

/// Whether calls to a candidate get inlined: `@inline`, called once (IN3), or
/// small (IN2). Small counts what the body becomes once its own calls are
/// inlined, since that is what each call site receives. Counting only its
/// own statements let a chain of small functions, each calling the next
/// twice, copy the bottom one 2^depth times: a derived `{:debug}` of
/// structs nested eight deep took a minute to compile (#2897).
fn inlines(
    cg: &CallGraph,
    candidates: &HashMap<FuncId, &MirFunction>,
    sizes: &mut HashMap<FuncId, usize>,
    id: FuncId,
) -> bool {
    candidates[&id].inline_hint
        || cg.called_once(id)
        || inlined_size(cg, candidates, sizes, id) <= MAX_INLINE_STMTS
}

/// A candidate's statement count with its inlined calls in place. Candidates
/// aren't recursive, so the walk ends.
fn inlined_size(
    cg: &CallGraph,
    candidates: &HashMap<FuncId, &MirFunction>,
    sizes: &mut HashMap<FuncId, usize>,
    id: FuncId,
) -> usize {
    if let Some(&n) = sizes.get(&id) {
        return n;
    }
    let mut n = 0usize;
    for stmt in candidates[&id].blocks.iter().flat_map(|b| &b.statements) {
        n += 1;
        if let MirStmtKind::Call { func, .. } = &stmt.kind {
            if let Some(callee) = func.func_id().filter(|c| candidates.contains_key(c)) {
                if inlines(cg, candidates, sizes, callee) {
                    n = n.saturating_add(inlined_size(cg, candidates, sizes, callee));
                }
            }
        }
    }
    sizes.insert(id, n);
    n
}

/// Inline eligible calls within a single function.
///
/// Processes blocks iteratively. When a Call is inlined, the current block
/// is split: pre-call statements stay, callee blocks are appended, and a
/// merge block receives post-call statements.
fn inline_into_function(
    func: &mut MirFunction,
    callee_bodies: &HashMap<FuncId, MirFunction>,
    cg: &CallGraph,
    depth: usize,
    inline_metadata: &mut HashMap<FuncId, Vec<InlineRegion>>,
    sites: &mut HashMap<BlockId, Vec<Span>>,
    target: rask_ast::Target,
) {
    if depth >= MAX_INLINE_DEPTH {
        return;
    }

    // A recursive function pays for its frame once per level, so its frame
    // sets how deep it can go. A callee with locals in memory would add them
    // to every level, even when it only runs at the bottom: a 4.8K array in
    // a base-case helper overflowed `rec(3000)` natively.
    let caller_recursive = cg.is_recursive(func.id);

    // Process block by block. We may add new blocks during iteration,
    // but only process the original ones for inlining candidates.
    let mut block_idx = 0;
    while block_idx < func.blocks.len() {
        let mut stmt_idx = 0;
        while stmt_idx < func.blocks[block_idx].statements.len() {
            let should = {
                let stmt = &func.blocks[block_idx].statements[stmt_idx];
                match &stmt.kind {
                    MirStmtKind::Call { func: callee_ref, .. } => {
                        callee_ref.func_id().and_then(|id| callee_bodies.get(&id)).is_some_and(|callee| {
                                !caller_recursive || !callee.locals.iter().any(|l| l.ty.needs_slot())
                            })
                    }
                    _ => false,
                }
            };

            if should {
                let did_inline = try_inline_call(func, block_idx, stmt_idx, callee_bodies, cg, depth, inline_metadata, sites, target);
                if did_inline {
                    // After inlining, the block was split. The current block_idx
                    // now ends with a Goto into the inlined code. Don't advance
                    // stmt_idx — re-examine from the same position in case the
                    // merge block has further inline candidates (handled when we
                    // reach that block_idx later).
                    break;
                }
            }
            stmt_idx += 1;
        }
        block_idx += 1;
    }
}

/// Try to inline a specific call. Returns true if inlining happened.
fn try_inline_call(
    caller: &mut MirFunction,
    block_idx: usize,
    stmt_idx: usize,
    callee_bodies: &HashMap<FuncId, MirFunction>,
    _cg: &CallGraph,
    _depth: usize,
    inline_metadata: &mut HashMap<FuncId, Vec<InlineRegion>>,
    sites: &mut HashMap<BlockId, Vec<Span>>,
    target: rask_ast::Target,
) -> bool {
    // Extract call info
    let (dst, callee_id, args, call_span) = {
        let stmt = &caller.blocks[block_idx].statements[stmt_idx];
        match &stmt.kind {
            MirStmtKind::Call { dst, func, args } => {
                let Some(id) = func.func_id() else { return false };
                (dst.clone(), id, args.clone(), stmt.span)
            }
            _ => return false,
        }
    };

    let callee = match callee_bodies.get(&callee_id) {
        Some(c) => c,
        None => return false,
    };

    // Don't inline into self
    if caller.id == callee_id {
        return false;
    }

    // Don't inline empty functions (no blocks)
    if callee.blocks.is_empty() {
        return false;
    }

    // Don't inline Result/Option-returning functions where some return paths carry
    // a non-Result/Option value. The codegen wraps these in lower_terminator, but
    // the inline pass can't emit that wrapping logic, so the inlined code would
    // assign a raw scalar to a Result-typed variable and crash when the caller
    // later dereferences it as a struct pointer.
    // Band-aid: it can drop once lowering emits uniform return wraps (#376).
    if is_result_or_option(&callee.ret_ty) && has_unwrapped_return(callee) {
        return false;
    }

    // --- Renumbering ---

    // Find the next available LocalId and BlockId in the caller
    let mut next_local = next_local_id(caller);
    let mut next_block = next_block_id(caller);

    // Map callee LocalIds → new caller LocalIds
    let mut local_map: HashMap<LocalId, LocalId> = HashMap::new();

    // A `mutate` aggregate is the caller's own storage: the callee's
    // parameter is the caller's variable, not a copy of it. Bound to a copy,
    // the drop pass followed the value into the copy (a call given its
    // address writes there) and never freed the caller's variable: two
    // `w.flush()` calls inlined into one frame leaked `w`.
    let caller_ty: HashMap<LocalId, MirType> =
        caller.locals.iter().chain(caller.params.iter()).map(|l| (l.id, l.ty.clone())).collect();
    let mut same_storage: std::collections::HashSet<LocalId> = std::collections::HashSet::new();
    for (i, param) in callee.params.iter().enumerate() {
        let Some(MirOperand::Local(a)) = args.get(i) else { continue };
        if callee.param_modes.get(i) == Some(&rask_ast::ty::ParamMode::Mutate)
            && !matches!(param.ty, MirType::Ptr)
            && pointer_shaped(&param.ty)
            && caller_ty.get(a) == Some(&param.ty)
            && same_storage.insert(*a)
        {
            local_map.insert(param.id, *a);
        }
    }

    // Map the other callee params to fresh locals the arguments are copied into
    for param in callee.params.iter() {
        if local_map.contains_key(&param.id) {
            continue;
        }
        let new_id = LocalId(next_local);
        next_local += 1;
        local_map.insert(param.id, new_id);
        caller.locals.push(MirLocal {
            id: new_id,
            name: param.name.clone(),
            ty: param.ty.clone(),
            is_param: false,
        });
    }

    // Map callee locals to new caller locals
    for local in &callee.locals {
        if local_map.contains_key(&local.id) {
            continue; // Already mapped as param
        }
        let new_id = LocalId(next_local);
        next_local += 1;
        local_map.insert(local.id, new_id);
        caller.locals.push(MirLocal {
            id: new_id,
            name: local.name.clone(),
            ty: local.ty.clone(),
            is_param: false,
        });
    }

    // The free pass runs after inlining and reads which wrappers only lend.
    caller.lent_wraps.extend(callee.lent_wraps.iter().filter_map(|w| local_map.get(w).copied()));

    // Map callee BlockIds → new caller BlockIds
    let mut block_map: HashMap<BlockId, BlockId> = HashMap::new();
    for block in &callee.blocks {
        let new_id = BlockId(next_block);
        next_block += 1;
        block_map.insert(block.id, new_id);
    }

    // Merge block: where control flows after the inlined body returns
    let merge_block_id = BlockId(next_block);

    // Return value local (if callee returns something)
    let ret_local = dst.map(|d| d);

    // --- Split the caller block ---

    // Statements after the call go to the merge block
    let post_stmts: Vec<MirStmt> = caller.blocks[block_idx]
        .statements
        .split_off(stmt_idx + 1);

    // Remove the call statement itself
    caller.blocks[block_idx].statements.pop();

    // Save the original terminator for the merge block
    let original_terminator = caller.blocks[block_idx].terminator.clone();

    // The current block now jumps to the callee's entry
    let callee_entry = block_map[&callee.entry_block];
    caller.blocks[block_idx].terminator = MirTerminator::new(
        MirTerminatorKind::Goto { target: callee_entry },
        call_span,
    );

    // --- Copy callee blocks with renumbering ---

    // The callee's frame ends at each of its returns: what its own
    // variables and `take` parameters still own goes there, as it would out
    // of line, not at the caller's end (#1527). A borrowed or `mutate`
    // parameter's value is the caller's, and stays. Ahead of the copy of the
    // returned value into the caller's destination, which reads it.
    let ended: Vec<LocalId> = callee
        .locals
        .iter()
        .filter(|l| match callee.params.iter().position(|p| p.id == l.id) {
            Some(i) => callee.param_modes.get(i) == Some(&ParamMode::Take),
            None => true,
        })
        .filter_map(|l| local_map.get(&l.id).copied())
        .collect();

    // First, assign args to param locals.
    //
    // A parameter `addr_taken` made memory-resident is only ever an address
    // in the callee's body: every read loads through it. Out of line, codegen
    // stores the incoming argument into its slot. Inlined, the argument has
    // to go into the slot the same way; assigned as a value, the local held
    // the vec handle itself and the body loaded through *that* (`take self`
    // lent to a Rask-bodied `mutate self` method read a length of garbage).
    let resident = crate::transform::addr_taken::analyze(callee).owned;
    let mut entry_prefix: Vec<MirStmt> = Vec::new();
    for (i, param) in callee.params.iter().enumerate() {
        if i < args.len() {
            let new_param_local = local_map[&param.id];
            if matches!(args[i], MirOperand::Local(a) if a == new_param_local) {
                continue;
            }
            let kind = if resident.contains(&param.id) {
                MirStmtKind::Store {
                    addr: new_param_local,
                    offset: 0,
                    value: args[i].clone(),
                    store_size: rask_layout::size_of(&param.ty, target),
                    field: None,
                }
            } else {
                MirStmtKind::Assign { dst: new_param_local, rvalue: MirRValue::Use(args[i].clone()) }
            };
            entry_prefix.push(MirStmt::new(kind, call_span));
        }
    }

    for callee_block in &callee.blocks {
        let new_block_id = block_map[&callee_block.id];

        // Remap statements
        let mut new_stmts: Vec<MirStmt> = Vec::new();

        // Prepend arg assignments to entry block
        if callee_block.id == callee.entry_block {
            new_stmts.extend(entry_prefix.drain(..));
        }

        for stmt in &callee_block.statements {
            new_stmts.push(remap_stmt(stmt, &local_map, &block_map));
        }
        let returns = matches!(
            callee_block.terminator.kind,
            MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. }
        );
        if returns && !ended.is_empty() {
            new_stmts.push(MirStmt::new(MirStmtKind::ScopeEnd { locals: ended.clone() }, callee_block.terminator.span));
        }

        // CleanupReturn: jump through the remapped chain blocks.
        // Don't inline statements — the chain blocks may have sub-CFGs
        // (branches for else handlers) that require their own blocks.
        // The chain blocks already exist as remapped copies in the caller.
        // remap_terminator converts CleanupReturn to Goto(first_chain_block)
        // or Goto(merge_block) if chain is empty.

        // Remap terminator — Return/CleanupReturn become Goto merge_block
        let new_terminator = remap_terminator(
            &callee_block.terminator,
            &local_map,
            &block_map,
            merge_block_id,
        );

        caller.blocks.push(MirBlock {
            id: new_block_id,
            statements: new_stmts,
            terminator: new_terminator,
        });
    }

    // --- Create merge block ---
    let caller_block_id = caller.blocks[block_idx].id;

    // The callee's blocks run for this call, and for whatever call the split
    // block itself was copied for; the merge block continues the split one.
    // Callee bodies are snapshots taken before any inlining, so they carry no
    // sites of their own.
    let outer = sites.get(&caller_block_id).cloned().unwrap_or_default();
    let mut chain = Vec::with_capacity(outer.len() + 1);
    chain.push(call_span);
    chain.extend(outer.iter().copied());
    for new_id in block_map.values() {
        sites.insert(*new_id, chain.clone());
    }
    if !outer.is_empty() {
        sites.insert(merge_block_id, outer);
    }
    caller.blocks.push(MirBlock {
        id: merge_block_id,
        statements: post_stmts,
        terminator: original_terminator,
    });

    // Successor phis previously listed `caller_block_id` as the predecessor;
    // after the split, the merge block is the real predecessor. Without this
    // fixup, SSA destruct emits the phi-copy in `caller_block_id` (which no
    // longer defines the copied local), so reads in successors see undef.
    let merge_succs = crate::analysis::cfg::successors(
        &caller.blocks.last().unwrap().terminator,
    );
    for succ_id in merge_succs {
        if let Some(succ_block) = caller.blocks.iter_mut().find(|b| b.id == succ_id) {
            for stmt in &mut succ_block.statements {
                if let MirStmtKind::Phi { args, .. } = &mut stmt.kind {
                    for (pred, _) in args.iter_mut() {
                        if *pred == caller_block_id {
                            *pred = merge_block_id;
                        }
                    }
                }
            }
        }
    }

    // --- Fixup return values ---
    // For callee blocks that ended with Return/CleanupReturn { value: Some(op) },
    // insert an Assign to the caller's destination local.
    // For Return: assignment goes in the block itself (before the Goto merge).
    // For CleanupReturn: assignment goes in the block (before the Goto chain).
    if let Some(ret_dst) = ret_local {
        fixup_return_values(caller, callee, &block_map, &local_map, ret_dst);
    }

    // --- Fixup cleanup chain exits ---
    // CleanupReturn chains jump through remapped cleanup blocks. The exit
    // sentinels (Unreachable in cleanup sub-CFGs) must be redirected to
    // the next chain block or merge_block.
    fixup_cleanup_exits(caller, callee, &block_map, merge_block_id);

    // DI5: record inline region so DWARF can emit DW_TAG_inlined_subroutine
    let callee_body_span = compute_body_span(callee);
    if callee_body_span.end > 0 {
        inline_metadata
            .entry(caller.id)
            .or_default()
            .push(InlineRegion {
                callee_name: callee.name.clone(),
                call_site: call_span,
                callee_body_span,
            });
    }

    true
}

/// Compute the min..max source byte offset range across all statements
/// and terminators in a function. Returns Span(0, 0) if no real spans found.
fn compute_body_span(func: &MirFunction) -> Span {
    let mut min_start = u32::MAX;
    let mut max_end = 0u32;
    // Offsets only mean something against a file, so carry the one they came
    // from. A merged span that dropped it claimed file 0 and pointed into
    // whatever sits at that offset there.
    let mut file_id = 0u16;
    for block in &func.blocks {
        for stmt in &block.statements {
            let s = stmt.span;
            if s.end > 0 {
                if min_start == u32::MAX { file_id = s.file_id; }
                min_start = min_start.min(s.start as u32);
                max_end = max_end.max(s.end as u32);
            }
        }
        let t = block.terminator.span;
        if t.end > 0 {
            if min_start == u32::MAX { file_id = t.file_id; }
            min_start = min_start.min(t.start as u32);
            max_end = max_end.max(t.end as u32);
        }
    }
    if max_end == 0 {
        Span::new(0, 0)
    } else {
        Span::with_file(min_start as usize, max_end as usize, file_id)
    }
}

// --- Renumbering helpers ---

fn next_local_id(func: &MirFunction) -> u32 {
    let from_locals = func.locals.iter().map(|l| l.id.0 + 1).max().unwrap_or(0);
    let from_params = func.params.iter().map(|p| p.id.0 + 1).max().unwrap_or(0);
    from_locals.max(from_params)
}

fn next_block_id(func: &MirFunction) -> u32 {
    func.blocks.iter().map(|b| b.id.0 + 1).max().unwrap_or(0)
}

fn remap_operand(op: &MirOperand, local_map: &HashMap<LocalId, LocalId>) -> MirOperand {
    match op {
        MirOperand::Local(id) => {
            MirOperand::Local(local_map.get(id).copied().unwrap_or(*id))
        }
        MirOperand::Constant(c) => MirOperand::Constant(c.clone()),
    }
}

fn remap_rvalue(rv: &MirRValue, local_map: &HashMap<LocalId, LocalId>) -> MirRValue {
    match rv {
        MirRValue::Use(op) => MirRValue::Use(remap_operand(op, local_map)),
        MirRValue::Ref(id) => MirRValue::Ref(local_map.get(id).copied().unwrap_or(*id)),
        MirRValue::Deref(op) => MirRValue::Deref(remap_operand(op, local_map)),
        MirRValue::FuncAddr(name) => MirRValue::FuncAddr(name.clone()),
        MirRValue::WrapSome(op) => MirRValue::WrapSome(remap_operand(op, local_map)),
        MirRValue::BinaryOp { op, left, right } => MirRValue::BinaryOp {
            op: *op,
            left: remap_operand(left, local_map),
            right: remap_operand(right, local_map),
        },
        MirRValue::UnaryOp { op, operand } => MirRValue::UnaryOp {
            op: *op,
            operand: remap_operand(operand, local_map),
        },
        MirRValue::Cast { value, target_ty } => MirRValue::Cast {
            value: remap_operand(value, local_map),
            target_ty: target_ty.clone(),
        },
        MirRValue::Bitcast { value, source_ty, target_ty } => MirRValue::Bitcast {
            value: remap_operand(value, local_map),
            source_ty: source_ty.clone(),
            target_ty: target_ty.clone(),
        },
        MirRValue::Convert { value, source_ty, target_ty, kind } => MirRValue::Convert {
            value: remap_operand(value, local_map),
            source_ty: source_ty.clone(),
            target_ty: target_ty.clone(),
            kind: *kind,
        },
        MirRValue::Field {
            base,
            field_index,
            byte_offset,
            access,
        } => MirRValue::Field {
            base: remap_operand(base, local_map),
            field_index: *field_index,
            byte_offset: *byte_offset,
            access: access.clone(),
        },
        MirRValue::EnumTag { value } => MirRValue::EnumTag {
            value: remap_operand(value, local_map),
        },
        MirRValue::ArrayIndex {
            base,
            index,
            elem_size,
            inline,
        } => MirRValue::ArrayIndex {
            base: remap_operand(base, local_map),
            index: remap_operand(index, local_map),
            elem_size: *elem_size,
            inline: *inline,
        },
    }
}

fn remap_stmt(
    stmt: &MirStmt,
    local_map: &HashMap<LocalId, LocalId>,
    block_map: &HashMap<BlockId, BlockId>,
) -> MirStmt {
    let kind = match &stmt.kind {
        MirStmtKind::Assign { dst, rvalue } => MirStmtKind::Assign {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            rvalue: remap_rvalue(rvalue, local_map),
        },
        MirStmtKind::Store {
            addr,
            offset,
            value,
            store_size,
            field,
        } => MirStmtKind::Store {
            addr: local_map.get(addr).copied().unwrap_or(*addr),
            offset: *offset,
            value: remap_operand(value, local_map),
            store_size: *store_size,
            field: *field,
        },
        MirStmtKind::Call { dst, func, args } => MirStmtKind::Call {
            dst: dst.map(|d| local_map.get(&d).copied().unwrap_or(d)),
            func: func.clone(),
            args: args.iter().map(|a| remap_operand(a, local_map)).collect(),
        },
        MirStmtKind::ResourceRegister {
            dst,
            type_name,
            slot,
        } => MirStmtKind::ResourceRegister {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            type_name: type_name.clone(),
            slot: slot.map(|s| local_map.get(&s).copied().unwrap_or(s)),
        },
        MirStmtKind::ResourceConsume { resource_id } => MirStmtKind::ResourceConsume {
            resource_id: local_map.get(resource_id).copied().unwrap_or(*resource_id),
        },
        MirStmtKind::EnsurePush { cleanup_block } => MirStmtKind::EnsurePush {
            cleanup_block: block_map.get(cleanup_block).copied().unwrap_or(*cleanup_block),
        },
        MirStmtKind::EnsurePop => MirStmtKind::EnsurePop,
        MirStmtKind::ClosureCreate {
            dst,
            func,
            captures,
            heap,
            task_bound,
            clone,
        } => MirStmtKind::ClosureCreate {
            task_bound: *task_bound,
            clone: *clone,
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            func: *func,
            captures: captures
                .iter()
                .map(|c| crate::ClosureCapture {
                    local_id: local_map.get(&c.local_id).copied().unwrap_or(c.local_id),
                    offset: c.offset,
                    size: c.size,
                    by_ref: c.by_ref,
                    copy: c.copy,
                    lent: c.lent,
                    owns: c.owns.clone(),
                })
                .collect(),
            heap: *heap,
        },
        MirStmtKind::ClosureCall { dst, closure, args, modes } => MirStmtKind::ClosureCall {
            dst: dst.map(|d| local_map.get(&d).copied().unwrap_or(d)),
            closure: local_map.get(closure).copied().unwrap_or(*closure),
            args: args.iter().map(|a| remap_operand(a, local_map)).collect(),
            modes: modes.clone(),
        },
        MirStmtKind::BindPlace { dst, addr } => MirStmtKind::BindPlace {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            addr: local_map.get(addr).copied().unwrap_or(*addr),
        },
        MirStmtKind::LoadCapture {
            dst,
            env_ptr,
            offset,
            access,
        } => MirStmtKind::LoadCapture {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            env_ptr: local_map.get(env_ptr).copied().unwrap_or(*env_ptr),
            offset: *offset,
            access: *access,
        },
        MirStmtKind::ClosureDrop { closure, made } => MirStmtKind::ClosureDrop {
            closure: local_map.get(closure).copied().unwrap_or(*closure),
            made: made.map(|m| local_map.get(&m).copied().unwrap_or(m)),
        },
        MirStmtKind::ArrayStore {
            base,
            index,
            elem_size,
            inline,
            value,
        } => MirStmtKind::ArrayStore {
            base: local_map.get(base).copied().unwrap_or(*base),
            index: remap_operand(index, local_map),
            elem_size: *elem_size,
            inline: *inline,
            value: remap_operand(value, local_map),
        },
        MirStmtKind::LaneOp { dst, op, left, right, elem, lanes } => MirStmtKind::LaneOp {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            op: *op,
            left: remap_operand(left, local_map),
            right: right.as_ref().map(|r| match r {
                crate::LaneRight::Vector(o) => crate::LaneRight::Vector(remap_operand(o, local_map)),
                crate::LaneRight::Scalar(o) => crate::LaneRight::Scalar(remap_operand(o, local_map)),
            }),
            elem: elem.clone(),
            lanes: *lanes,
        },
        MirStmtKind::GlobalRef { dst, name } => MirStmtKind::GlobalRef {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            name: name.clone(),
        },
        MirStmtKind::InterfaceBox {
            dst,
            value,
            concrete_type,
            interface_name,
            concrete_size,
            concrete_align,
            vtable_name,
            owns_value,
        } => MirStmtKind::InterfaceBox {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            value: remap_operand(value, local_map),
            concrete_type: concrete_type.clone(),
            interface_name: interface_name.clone(),
            concrete_size: *concrete_size,
            concrete_align: *concrete_align,
            vtable_name: vtable_name.clone(),
            owns_value: *owns_value,
        },
        MirStmtKind::InterfaceLend {
            dst, addr, concrete, concrete_size, concrete_align, concrete_type, interface_name, vtable_name,
        } => {
            MirStmtKind::InterfaceLend {
                dst: local_map.get(dst).copied().unwrap_or(*dst),
                addr: remap_operand(addr, local_map),
                concrete: concrete.clone(),
                concrete_size: *concrete_size,
                concrete_align: *concrete_align,
                concrete_type: concrete_type.clone(),
                interface_name: interface_name.clone(),
                vtable_name: vtable_name.clone(),
            }
        }
        MirStmtKind::InterfaceCall {
            dst,
            interface_object,
            method_name,
            vtable_offset,
            args,
            takes_receiver,
            mutated,
            taken,
        } => MirStmtKind::InterfaceCall {
            dst: dst.map(|d| local_map.get(&d).copied().unwrap_or(d)),
            interface_object: local_map.get(interface_object).copied().unwrap_or(*interface_object),
            method_name: method_name.clone(),
            vtable_offset: *vtable_offset,
            args: args.iter().map(|a| remap_operand(a, local_map)).collect(),
            takes_receiver: *takes_receiver,
            mutated: mutated.clone(),
            taken: taken.clone(),
        },
        MirStmtKind::InterfaceDrop { interface_object, release } => MirStmtKind::InterfaceDrop {
            interface_object: local_map.get(interface_object).copied().unwrap_or(*interface_object),
            release: *release,
        },
        MirStmtKind::Phi { dst, args } => MirStmtKind::Phi {
            dst: local_map.get(dst).copied().unwrap_or(*dst),
            args: args
                .iter()
                .map(|(bid, op)| {
                    (
                        block_map.get(bid).copied().unwrap_or(*bid),
                        remap_operand(op, local_map),
                    )
                })
                .collect(),
        },
        MirStmtKind::RcInc { local } => MirStmtKind::RcInc {
            local: local_map.get(local).copied().unwrap_or(*local),
        },
        MirStmtKind::RcDec { local } => MirStmtKind::RcDec {
            local: local_map.get(local).copied().unwrap_or(*local),
        },
        MirStmtKind::Drop { local } => MirStmtKind::Drop {
            local: local_map.get(local).copied().unwrap_or(*local),
        },
        MirStmtKind::ScopeEnd { locals } => MirStmtKind::ScopeEnd {
            locals: locals.iter().map(|l| local_map.get(l).copied().unwrap_or(*l)).collect(),
        },
        MirStmtKind::RcIncContents { local, for_hand_off } => MirStmtKind::RcIncContents {
            local: local_map.get(local).copied().unwrap_or(*local),
            for_hand_off: *for_hand_off,
        },
        MirStmtKind::ZeroAggregate { local } => MirStmtKind::ZeroAggregate {
            local: local_map.get(local).copied().unwrap_or(*local),
        },
        MirStmtKind::MovedOut { local } => MirStmtKind::MovedOut {
            local: local_map.get(local).copied().unwrap_or(*local),
        },
        MirStmtKind::Guarded { .. } => unreachable!("a release pass expands its guarded releases before it returns"),
        MirStmtKind::ReleaseSlot { addr, offset, ty } => MirStmtKind::ReleaseSlot {
            addr: local_map.get(addr).copied().unwrap_or(*addr),
            offset: *offset,
            ty: ty.clone(),
        },
        MirStmtKind::EnsureHookRegister { thunk, captures } => MirStmtKind::EnsureHookRegister {
            thunk: thunk.clone(),
            captures: captures
                .iter()
                .map(|c| crate::ClosureCapture {
                    local_id: local_map.get(&c.local_id).copied().unwrap_or(c.local_id),
                    offset: c.offset,
                    size: c.size,
                    by_ref: c.by_ref,
                    copy: c.copy,
                    lent: c.lent,
                    owns: c.owns.clone(),
                })
                .collect(),
        },
        MirStmtKind::EnsureHookPop { kept } => MirStmtKind::EnsureHookPop {
            kept: kept.iter().map(|l| local_map.get(l).copied().unwrap_or(*l)).collect(),
        },
        // Inlining runs before any release pass arms a slot, so these never
        // reach here; copied, they'd keep the callee's slot numbers.
        MirStmtKind::UnwindArm { slot, value, release } => MirStmtKind::UnwindArm {
            slot: *slot,
            value: local_map.get(value).copied().unwrap_or(*value),
            release: release.clone(),
        },
        MirStmtKind::UnwindDisarm { slot } => MirStmtKind::UnwindDisarm { slot: *slot },
    };

    // IN4: preserve original spans from callee
    MirStmt::new(kind, stmt.span)
}

fn remap_terminator(
    term: &MirTerminator,
    local_map: &HashMap<LocalId, LocalId>,
    block_map: &HashMap<BlockId, BlockId>,
    merge_block: BlockId,
) -> MirTerminator {
    let kind = match &term.kind {
        MirTerminatorKind::Return { .. } => {
            // Return value (if any) is appended to this block as an Assign by
            // fixup_return_values; the terminator itself just jumps to merge.
            MirTerminatorKind::Goto { target: merge_block }
        }
        MirTerminatorKind::Goto { target } => MirTerminatorKind::Goto {
            target: block_map.get(target).copied().unwrap_or(*target),
        },
        MirTerminatorKind::Branch {
            cond,
            then_block,
            else_block,
        } => MirTerminatorKind::Branch {
            cond: remap_operand(cond, local_map),
            then_block: block_map.get(then_block).copied().unwrap_or(*then_block),
            else_block: block_map.get(else_block).copied().unwrap_or(*else_block),
        },
        MirTerminatorKind::Switch {
            value,
            cases,
            default,
        } => MirTerminatorKind::Switch {
            value: remap_operand(value, local_map),
            cases: cases
                .iter()
                .map(|(v, bid)| (*v, block_map.get(bid).copied().unwrap_or(*bid)))
                .collect(),
            default: block_map.get(default).copied().unwrap_or(*default),
        },
        MirTerminatorKind::Unreachable => MirTerminatorKind::Unreachable,
        MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => {
            // Jump through the remapped chain blocks, which run their
            // sub-CFGs (including else handler branches). The chain's
            // exit sentinels (Unreachable) are redirected to merge_block
            // by fixup_cleanup_exits.
            if let Some(first) = cleanup_chain.first() {
                let remapped = block_map.get(first).copied().unwrap_or(*first);
                MirTerminatorKind::Goto { target: remapped }
            } else {
                MirTerminatorKind::Goto { target: merge_block }
            }
        }
    };

    MirTerminator::new(kind, term.span)
}

/// Fixup: for each inlined block whose original callee terminator was
/// Return { value: Some(op) }, insert an Assign to the caller's dst local.
///
/// A valueless `return` needs the same treatment when the callee hands back a
/// Result or Option: the bare form is the success exit of a `void or E` (or the
/// `none` exit of a `T?`), so the destination still has to be given a tag. Out
/// of line the return terminator synthesizes one; skipping it here left the
/// caller branching on whatever the stack slot happened to hold, which read as
/// Ok only while the stack was still zeroed (#577).
fn fixup_return_values(
    caller: &mut MirFunction,
    callee: &MirFunction,
    block_map: &HashMap<BlockId, BlockId>,
    local_map: &HashMap<LocalId, LocalId>,
    ret_dst: LocalId,
) {
    for callee_block in &callee.blocks {
        let (ret_value, is_return) = match &callee_block.terminator.kind {
            MirTerminatorKind::Return { value } => (value.as_ref(), true),
            MirTerminatorKind::CleanupReturn { value, .. } => (value.as_ref(), true),
            _ => (None, false),
        };
        if !is_return {
            continue;
        }
        let new_block_id = block_map[&callee_block.id];
        let Some(block) = caller.blocks.iter_mut().find(|b| b.id == new_block_id) else {
            continue;
        };
        let span = callee_block.terminator.span;

        if let Some(op) = ret_value {
            let remapped_op = remap_operand(op, local_map);
            block.statements.push(MirStmt::new(
                MirStmtKind::Assign {
                    dst: ret_dst,
                    rvalue: MirRValue::Use(remapped_op),
                },
                span,
            ));
            continue;
        }

        for (offset, value, size) in empty_return_stores(&callee.ret_ty) {
            block.statements.push(MirStmt::new(
                MirStmtKind::Store {
                    addr: ret_dst,
                    offset,
                    value: MirOperand::Constant(MirConst::Int(value)),
                    store_size: size,
                    field: None,
                },
                span,
            ));
        }
    }
}

/// The (offset, value) stores that spell out what a valueless `return` means
/// for a Result- or Option-returning callee. These match the slots the return
/// terminator builds out of line, so inlining a function can't change what it
/// means. Empty for every other return type, where a bare `return` has nothing
/// to write.
///
/// A bare `return` carries no value, so on the Option side it can only mean
/// absence. Nothing reaches that arm today — the checker rejects `return` with
/// no value in a `-> T?` function (E0308) — but if a lowering path ever
/// produces one, `none` is the only reading of it that isn't a fabricated
/// payload.
fn empty_return_stores(ret_ty: &MirType) -> Vec<(u32, i64, u32)> {
    use rask_mono::runtime_abi::{RASK_TAG_ABSENT, RASK_TAG_PRESENT};
    use rask_types::abi;
    match ret_ty {
        // Ok, no origin. The payload is `void`: nothing to write.
        MirType::Result { .. } => vec![
            (abi::TAG_OFFSET, RASK_TAG_PRESENT, abi::TAG_BYTES),
            (abi::RESULT_ORIGIN_LINE_OFFSET, 0, abi::RESULT_ORIGIN_LINE_BYTES),
            (abi::RESULT_ORIGIN_FILE_OFFSET, 0, 8),
        ],
        // none: the payload is dead.
        MirType::Option(_) => vec![(abi::TAG_OFFSET, RASK_TAG_ABSENT, abi::TAG_BYTES)],
        _ => Vec::new(),
    }
}

/// Redirect Unreachable sentinels in cleanup sub-CFGs to the next chain
/// block or merge_block. For each CleanupReturn in the callee, find the
/// sub-blocks reachable from its chain and redirect their Unreachable exits.
fn fixup_cleanup_exits(
    caller: &mut MirFunction,
    callee: &MirFunction,
    block_map: &HashMap<BlockId, BlockId>,
    merge_block: BlockId,
) {
    use std::collections::{HashSet, VecDeque};

    for callee_block in &callee.blocks {
        let cleanup_chain = match &callee_block.terminator.kind {
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => cleanup_chain,
            _ => continue,
        };
        if cleanup_chain.is_empty() { continue; }

        // For each chain block, find all Unreachable exits in its sub-CFG
        // and redirect to next chain block or merge.
        for (i, chain_bid) in cleanup_chain.iter().enumerate() {
            let next_target = if let Some(next_bid) = cleanup_chain.get(i + 1) {
                block_map.get(next_bid).copied().unwrap_or(*next_bid)
            } else {
                merge_block
            };

            // BFS from this chain block to find all reachable blocks in cleanup sub-CFG
            let mut visited = HashSet::new();
            let mut queue = VecDeque::new();
            queue.push_back(*chain_bid);
            while let Some(bid) = queue.pop_front() {
                if !visited.insert(bid) { continue; }
                if let Some(cb) = callee.blocks.iter().find(|b| b.id == bid) {
                    for succ in crate::analysis::cfg::successors(&cb.terminator) {
                        queue.push_back(succ);
                    }
                }
            }

            // Redirect Unreachable → next chain block or merge
            for orig_bid in &visited {
                let remapped = block_map.get(orig_bid).copied().unwrap_or(*orig_bid);
                if let Some(block) = caller.blocks.iter_mut().find(|b| b.id == remapped) {
                    if matches!(block.terminator.kind, MirTerminatorKind::Unreachable) {
                        block.terminator = MirTerminator::new(
                            MirTerminatorKind::Goto { target: next_target },
                            block.terminator.span,
                        );
                    }
                }
            }
        }
    }
}

fn is_result_or_option(ty: &MirType) -> bool {
    matches!(ty, MirType::Result { .. } | MirType::Option(_))
}

/// True if the callee has any Return/CleanupReturn that carries a value whose
/// type is NOT a Result or Option. These returns need codegen-level wrapping
/// that the inline pass can't reproduce.
fn has_unwrapped_return(callee: &MirFunction) -> bool {
    for block in &callee.blocks {
        let ret_val = match &block.terminator.kind {
            MirTerminatorKind::Return { value: Some(op) } => Some(op),
            MirTerminatorKind::CleanupReturn { value: Some(op), .. } => Some(op),
            _ => None,
        };
        if let Some(MirOperand::Local(id)) = ret_val {
            // The value has to already *be* the return type. Merely being some
            // Result or Option isn't enough: a `T? or E` function that returns
            // a bare `T?` is one Ok layer short, and inlining it dropped that
            // layer — the caller then read the option's tag as the Result's and
            // took the error branch (#383).
            let ty = callee
                .locals
                .iter()
                .find(|l| l.id == *id)
                .map(|l| &l.ty)
                .or_else(|| callee.params.iter().find(|p| p.id == *id).map(|p| &p.ty));
            match ty {
                Some(t) if *t == callee.ret_ty => {}
                _ => return true,
            }
        }
        // Constant returns (e.g. return 0) are scalars and would also need wrapping
        if let Some(MirOperand::Constant(_)) = ret_val {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BinOp, FunctionRef, MirConst};

    fn make_local(id: u32, name: &str, ty: MirType, is_param: bool) -> MirLocal {
        MirLocal {
            id: LocalId(id),
            name: Some(name.to_string()),
            ty,
            is_param,
        }
    }

    fn make_simple_callee() -> MirFunction {
        // func double(x: i32) -> i32 { return x * 2 }
        MirFunction {
            id: crate::fid("double"),
            name: "double".to_string(),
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
            params: vec![make_local(0, "x", MirType::I32, true)],
            ret_ty: MirType::I32,
            locals: vec![
                make_local(0, "x", MirType::I32, true),
                make_local(1, "_ret", MirType::I32, false),
            ].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![MirStmt::dummy(MirStmtKind::Assign {
                    dst: LocalId(1),
                    rvalue: MirRValue::BinaryOp {
                        op: BinOp::Mul,
                        left: MirOperand::Local(LocalId(0)),
                        right: MirOperand::Constant(MirConst::Int(2)),
                    },
                })],
                terminator: MirTerminator::dummy(MirTerminatorKind::Return {
                    value: Some(MirOperand::Local(LocalId(1))),
                }),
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

    fn make_caller() -> MirFunction {
        // func main() -> i32 { let y = double(5); return y }
        MirFunction {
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
            ret_ty: MirType::I32,
            locals: vec![make_local(0, "y", MirType::I32, false)].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![
                    MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(LocalId(0)),
                        func: FunctionRef::func(crate::fid("double")),
                        args: vec![MirOperand::Constant(MirConst::Int(5))],
                    }),
                ],
                terminator: MirTerminator::dummy(MirTerminatorKind::Return {
                    value: Some(MirOperand::Local(LocalId(0))),
                }),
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

        }
    }

    /// `big` is past the size limit and called twice, so only `@inline` gets
    /// it inlined. Whether the caller still calls it afterwards.
    fn big_callee_still_called(hint: bool) -> bool {
        let mut callee = make_simple_callee();
        callee.name = "big".to_string();
        callee.id = crate::fid("big");
        callee.inline_hint = hint;
        let stmt = callee.blocks[0].statements[0].clone();
        callee.blocks[0].statements = vec![stmt; MAX_INLINE_STMTS + 10];
        let call = MirStmt::dummy(MirStmtKind::Call {
            dst: Some(LocalId(0)),
            func: FunctionRef::func(crate::fid("big")),
            args: vec![MirOperand::Constant(MirConst::Int(5))],
        });
        let mut caller = make_caller();
        caller.blocks[0].statements = vec![call.clone(), call];
        let mut fns = vec![caller, callee];
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);
        fns[0].blocks.iter().flat_map(|b| &b.statements).any(|s| {
            matches!(&s.kind, MirStmtKind::Call { func, .. } if func.func_id() == Some(crate::fid("big")))
        })
    }

    #[test]
    fn inline_attribute_lifts_the_size_limit() {
        assert!(big_callee_still_called(false), "without @inline a big function called twice stays a call");
        assert!(!big_callee_still_called(true), "@inline inlines it whatever its size");
    }

    #[test]
    fn basic_inline() {
        let mut fns = vec![make_caller(), make_simple_callee()];
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);

        let main = &fns[0];
        // Original block should now end with Goto (not the call)
        assert!(matches!(
            main.blocks[0].terminator.kind,
            MirTerminatorKind::Goto { .. }
        ));
        // Should have more blocks than before (inlined body + merge)
        assert!(main.blocks.len() >= 3, "expected ≥3 blocks, got {}", main.blocks.len());
        // Should have more locals (callee's locals remapped)
        assert!(main.locals.len() > 1, "expected >1 locals, got {}", main.locals.len());
    }

    /// Inline a callee whose only exit is a valueless `return`, and report the
    /// (destination, tag) the caller's result slot ends up with — None when
    /// nothing wrote the tag at all.
    fn inline_bare_return(ret_ty: MirType) -> Option<(LocalId, i64)> {
        let callee = MirFunction {
            id: crate::fid("check"),
            name: "check".to_string(),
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
            ret_ty: ret_ty.clone(),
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
        };
        let caller = MirFunction {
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
            locals: vec![make_local(0, "r", ret_ty, false)].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(LocalId(0)),
                    func: FunctionRef::func(crate::fid("check")),
                    args: vec![],
                })],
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
        };

        let mut fns = vec![caller, callee];
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);

        fns[0].blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
            MirStmtKind::Store { addr, offset, value: MirOperand::Constant(MirConst::Int(v)), .. }
                if *offset == rask_types::abi::TAG_OFFSET => Some((*addr, *v)),
            _ => None,
        })
    }

    /// #577: a `void or E` callee whose success exit is a bare `return` has to
    /// leave an Ok tag in the caller's destination. Without it the caller's `try`
    /// branched on an untouched stack slot — Ok while the stack was still zeroed,
    /// a spurious error (with a payload nobody wrote) once it wasn't.
    #[test]
    fn bare_return_writes_ok_tag() {
        let found = inline_bare_return(MirType::Result {
            ok: Box::new(MirType::Void),
            err: Box::new(MirType::I32),
        });
        assert_eq!(
            found,
            Some((LocalId(0), 0)),
            "inlined bare `return` left the caller's Result slot unwritten",
        );
    }

    /// A `return` with no value can only mean absence on the Option side, so it
    /// writes the none tag rather than wrapping a zero as `Some`. Unreachable
    /// from source — the checker rejects the form — but it has to agree with
    /// what codegen's empty_return_value builds out of line.
    #[test]
    fn bare_return_writes_none_tag() {
        let found = inline_bare_return(MirType::Option(Box::new(MirType::I32)));
        assert_eq!(
            found,
            Some((LocalId(0), 1)),
            "inlined bare `return` should leave `none`, not a fabricated Some",
        );
    }

    #[test]
    fn no_inline_recursive() {
        let mut fns = vec![
            MirFunction {
                id: crate::fid("factorial"),
                name: "factorial".to_string(),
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
                params: vec![make_local(0, "n", MirType::I32, true)],
                ret_ty: MirType::I32,
                locals: vec![
                    make_local(0, "n", MirType::I32, true),
                    make_local(1, "_ret", MirType::I32, false),
                ].into(),
                blocks: vec![MirBlock {
                    id: BlockId(0),
                    statements: vec![MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(LocalId(1)),
                        func: FunctionRef::func(crate::fid("factorial")),
                        args: vec![MirOperand::Local(LocalId(0))],
                    })],
                    terminator: MirTerminator::dummy(MirTerminatorKind::Return {
                        value: Some(MirOperand::Local(LocalId(1))),
                    }),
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
    
            },
        ];
        let blocks_before = fns[0].blocks.len();
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);
        // Should NOT have inlined — block count unchanged
        assert_eq!(fns[0].blocks.len(), blocks_before);
    }

    /// `func write(mutate self: Cell, body: |mutate i64|) { body(mutate self.value) }`
    /// hands `self`'s storage to a closure, so it writes through parameter 0
    /// and must not be inlined (#1659). The same through an interface method.
    fn forwards_param_to(call: MirStmtKind) -> MirFunction {
        let cell = MirType::Struct(crate::types::StructLayoutId::new(0, 8, 8));
        MirFunction {
            id: crate::fid("write"),
            name: "write".to_string(),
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
            params: vec![
                make_local(0, "self", cell.clone(), true),
                make_local(1, "body", MirType::Ptr, true),
            ],
            ret_ty: MirType::Void,
            locals: vec![
                make_local(0, "self", cell, true),
                make_local(1, "body", MirType::Ptr, true),
            ].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![MirStmt::dummy(call)],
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

    #[test]
    fn a_param_handed_to_a_closure_counts_as_written_through() {
        let f = forwards_param_to(MirStmtKind::ClosureCall {
            dst: None,
            closure: LocalId(1),
            args: vec![MirOperand::Local(LocalId(0))],
            modes: vec![rask_ast::ty::ParamMode::Borrow; 1],
        });
        let written = params_written_through(&[f]);
        assert!(written[&crate::fid("write")].contains(&0), "self goes to the closure by address");
        assert!(!written[&crate::fid("write")].contains(&1), "the closure value itself is only read");
    }

    #[test]
    fn a_param_handed_to_an_interface_method_counts_as_written_through() {
        let f = forwards_param_to(MirStmtKind::InterfaceCall {
            dst: None,
            interface_object: LocalId(1),
            method_name: "add".to_string(),
            vtable_offset: 0,
            args: vec![MirOperand::Local(LocalId(0))],
            takes_receiver: false,
            mutated: vec![false],
            taken: vec![false],
        });
        let written = params_written_through(&[f]);
        assert!(written[&crate::fid("write")].contains(&0));
    }

    #[test]
    fn no_inline_extern() {
        let mut fns = vec![MirFunction {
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
            locals: vec![].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: vec![MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::extern_c("puts".to_string()),
                    args: vec![],
                })],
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

        }];
        let blocks_before = fns[0].blocks.len();
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);
        assert_eq!(fns[0].blocks.len(), blocks_before);
    }

    /// `name(x) -> i32`, its body `stmts` then `return _1`.
    fn callee_with(name: &str, stmts: Vec<MirStmt>) -> MirFunction {
        let mut f = make_simple_callee();
        f.name = name.to_string();
        f.id = crate::fid(name);
        f.blocks[0].statements = stmts;
        f
    }

    fn call_to(name: &str) -> MirStmt {
        MirStmt::dummy(MirStmtKind::Call {
            dst: Some(LocalId(1)),
            func: FunctionRef::func(crate::fid(name)),
            args: vec![MirOperand::Local(LocalId(0))],
        })
    }

    fn calls(f: &MirFunction, name: &str) -> bool {
        f.blocks.iter().flat_map(|b| &b.statements).any(|s| {
            matches!(&s.kind, MirStmtKind::Call { func, .. } if func.func_id() == Some(crate::fid(name)))
        })
    }

    #[test]
    fn a_function_called_once_inlines_whatever_its_size() {
        let mut big = make_simple_callee();
        let stmt = big.blocks[0].statements[0].clone();
        big.blocks[0].statements = vec![stmt; MAX_INLINE_STMTS + 30];
        let mut fns = vec![make_caller(), big];
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);
        assert!(!calls(&fns[0], "double"));
    }

    /// Small is measured with what gets inlined into the function. `mid` is
    /// two calls to an 8-statement `leaf`, 18 with them in place, so it
    /// inlines; `top` is two calls to `mid`, 38, so it stays a call. Measured
    /// on their own statements, `top` was 2 and every level doubled what
    /// `main` received.
    #[test]
    fn small_counts_what_is_inlined_into_the_function() {
        let stmt = make_simple_callee().blocks[0].statements[0].clone();
        let leaf = callee_with("leaf", vec![stmt; 8]);
        let mid = callee_with("mid", vec![call_to("leaf"), call_to("leaf")]);
        let top = callee_with("top", vec![call_to("mid"), call_to("mid")]);
        let mut main = make_caller();
        let call = MirStmt::dummy(MirStmtKind::Call {
            dst: Some(LocalId(0)),
            func: FunctionRef::func(crate::fid("top")),
            args: vec![MirOperand::Constant(MirConst::Int(5))],
        });
        main.blocks[0].statements = vec![call.clone(), call];
        let mut fns = vec![main, top, mid, leaf];
        let _ = inline_functions(&mut fns, rask_ast::Target::LP64);
        assert!(calls(&fns[0], "top"), "top is 38 statements inlined, past the limit");
        assert!(!calls(&fns[1], "mid") && !calls(&fns[1], "leaf"), "mid is 18, under it");
    }
}
