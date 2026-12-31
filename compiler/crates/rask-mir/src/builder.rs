// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! BlockBuilder - helper for CFG construction during lowering.

use crate::{BlockId, LocalId, MirBlock, Locals, MirFunction, MirLocal, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind, MirType};
use rask_ast::Span;

pub struct BlockBuilder {
    function: MirFunction,
    current_block: BlockId,
    next_local_id: u32,
    next_block_id: u32,
    /// Current source span — stamped onto statements/terminators with dummy spans.
    current_span: Span,
    /// Answers built from an element where its collection keeps it, with no
    /// viewing call to say so: a pick over a fixed array or an `enumerate`.
    lent_answers: std::collections::HashSet<LocalId>,
    /// Values a read took out of a borrowed name's slot (`a` of `with v[0] as
    /// a`, read by address): still the borrowed name's value, not a new one.
    lent_takes: std::collections::HashSet<LocalId>,
    /// As a sequence loop's body, `SeqBody::lenders`, for a body nested in
    /// this one to ask.
    seq_lenders: Vec<(LocalId, crate::check::Lender)>,
    /// Copy values bound out of borrowed storage with references of their own.
    own_copies: std::collections::HashSet<LocalId>,
    /// The holds whose bodies are being lowered: every statement pushed
    /// meanwhile is part of each.
    open_holds: Vec<usize>,
    /// The block scopes being lowered, innermost last.
    scope_stack: Vec<u32>,
    /// Box views still in scope, with the scope each ends with: every
    /// statement pushed meanwhile runs while it borrows its box.
    open_box_views: Vec<(LocalId, u32)>,
    /// Blocks where a failed `try` starts leaving the function.
    try_err_blocks: Vec<BlockId>,
}

impl BlockBuilder {
    /// Return type of the function being built (read-only).
    pub fn ret_ty(&self) -> &MirType {
        &self.function.ret_ty
    }

    pub fn new(id: crate::FuncId, name: String, ret_ty: MirType) -> Self {
        let entry_block = BlockId(0);
        let function = MirFunction {
            id,
            name,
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
            ret_ty,
            locals: Locals::new(),
            blocks: vec![MirBlock {
                id: entry_block,
                statements: Vec::new(),
                terminator: MirTerminator::dummy(MirTerminatorKind::Unreachable),
            }],
            entry_block,
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
        };

        Self {
            function,
            current_block: entry_block,
            next_local_id: 0,
            next_block_id: 1,
            current_span: Span::new(0, 0),
            lent_answers: Default::default(),
            lent_takes: Default::default(),
            seq_lenders: Vec::new(),
            own_copies: Default::default(),
            open_holds: Vec::new(),
            scope_stack: Vec::new(),
            open_box_views: Vec::new(),
            try_err_blocks: Vec::new(),
        }
    }

    pub fn create_block(&mut self) -> BlockId {
        let id = BlockId(self.next_block_id);
        self.next_block_id += 1;
        self.function.blocks.push(MirBlock {
            id,
            statements: Vec::new(),
            terminator: MirTerminator::dummy(MirTerminatorKind::Unreachable),
        });
        id
    }

    pub fn switch_to_block(&mut self, block: BlockId) {
        self.current_block = block;
    }

    /// The block statements are currently being appended to. Needed when a
    /// lowering builds several blocks and has to come back to terminate the
    /// one it started from.
    pub fn current_block(&self) -> BlockId {
        self.current_block
    }

    /// How many locals this function has so far. Used to mint unique synthetic
    /// binding names.
    pub fn local_count(&self) -> u32 {
        self.next_local_id
    }

    pub fn alloc_temp(&mut self, ty: MirType) -> LocalId {
        let id = LocalId(self.next_local_id);
        self.next_local_id += 1;
        self.function.locals.push(MirLocal {
            id,
            name: None,
            ty,
            is_param: false,
        });
        id
    }

    /// `id` is a variable whose value moves rather than copies.
    pub fn note_moving(&mut self, id: LocalId, cause: rask_check::MoveCause) {
        self.function.moving_locals.insert(id, cause);
    }

    /// `id` holds a module const's value.
    pub fn note_const(&mut self, id: LocalId) {
        self.function.const_locals.insert(id);
    }

    /// Whether `id` holds a module const's value (`note_const`).
    pub fn is_const(&self, id: LocalId) -> bool {
        self.function.const_locals.contains(&id)
    }

    pub fn alloc_local(&mut self, name: String, ty: MirType) -> LocalId {
        let id = LocalId(self.next_local_id);
        self.next_local_id += 1;
        self.function.locals.push(MirLocal {
            id,
            name: Some(name),
            ty,
            is_param: false,
        });
        self.note_scope(id);
        id
    }

    fn note_scope(&mut self, id: LocalId) {
        if let Some(&s) = self.scope_stack.last() {
            self.function.local_scopes.insert(id, s);
        }
    }

    /// A block scope starts: variables declared until `close_scope` end
    /// with it.
    pub fn open_scope(&mut self) {
        if self.function.scopes.is_empty() {
            self.function.scopes.push(crate::Scope { parent: 0, end: None });
        }
        let parent = self.scope_stack.last().copied().unwrap_or(0);
        let id = self.function.scopes.len() as u32;
        self.function.scopes.push(crate::Scope { parent, end: None });
        self.scope_stack.push(id);
    }

    pub fn close_scope(&mut self) {
        if let Some(s) = self.scope_stack.pop() {
            let at = self.current_block;
            let n = self.function.blocks[at.0 as usize].statements.len();
            self.function.scopes[s as usize].end = Some((at, n));
            // What its variables still own goes here, not at the function's
            // end: a channel end let go of in a block closes at its brace.
            self.push_scope_end(s);
            self.open_box_views.retain(|(_, of)| *of != s);
        }
    }

    /// How many scopes are open; `leave_scopes_above` takes it back.
    pub fn scope_depth(&self) -> usize {
        self.scope_stack.len()
    }

    /// A jump out of the scopes opened past `depth` (`break`, `continue`):
    /// their variables end on this path as they would at the braces, innermost
    /// first. The scopes stay open for the code after the jump's own block.
    pub fn leave_scopes_above(&mut self, depth: usize) {
        let open: Vec<u32> = self.scope_stack.get(depth..).unwrap_or_default().to_vec();
        for s in open.into_iter().rev() {
            self.push_scope_end(s);
        }
    }

    fn push_scope_end(&mut self, s: u32) {
        let locals: Vec<LocalId> =
            self.function.local_scopes.iter().filter(|(_, sc)| **sc == s).map(|(l, _)| *l).collect();
        if !locals.is_empty() {
            let at = self.current_block;
            self.function.blocks[at.0 as usize]
                .statements
                .push(MirStmt::dummy(MirStmtKind::ScopeEnd { locals }));
        }
    }

    /// `local` borrows a box its holder keeps (`s.next? as n`) until the
    /// current scope ends.
    pub fn note_box_view(&mut self, local: LocalId, view: crate::View) {
        self.function.views.insert(local, view);
        self.function.box_scopes.entry(local).or_default();
        let scope = self.scope_stack.last().copied().unwrap_or(0);
        self.open_box_views.push((local, scope));
    }

    pub fn note_field_move(&mut self, local: LocalId, m: crate::FieldMove) {
        self.function.field_moves.insert(local, m);
    }

    pub fn note_mut_join(&mut self, local: LocalId, name: &str, at: rask_ast::Span) {
        self.function.mut_joins.push((local, name.to_string(), at));
    }

    /// The take landing in `local` is a `mut` binding's (`FieldMove::bound`).
    pub fn bind_field_move(&mut self, local: LocalId, view: crate::View) {
        if let Some(m) = self.function.field_moves.get_mut(&local) {
            m.bound = Some(view);
        }
    }

    pub fn is_box_view(&self, local: LocalId) -> bool {
        self.function.box_scopes.contains_key(&local)
    }

    /// Give an existing local a name. Used when a binding takes over a temp
    /// rather than copying out of it, so the dump still shows the source name.
    pub fn name_local(&mut self, id: LocalId, name: String) {
        self.function.locals.set_name(id, Some(name));
        self.note_scope(id);
    }

    /// A parameter, with how it is passed. Every parameter has a mode: what
    /// the call does with an argument is read off it (`params_a_callee_keeps`).
    pub fn add_param(&mut self, name: String, ty: MirType, mode: rask_ast::ty::ParamMode) -> LocalId {
        let id = LocalId(self.next_local_id);
        self.next_local_id += 1;
        let local = MirLocal {
            id,
            name: Some(name),
            ty,
            is_param: true,
        };
        self.function.params.push(local.clone());
        self.function.param_modes.push(mode);
        self.function.locals.push(local);
        id
    }

    /// `local` holds a value that has to be consumed exactly once.
    pub fn note_linear(&mut self, local: LocalId, owed: crate::Owed) {
        self.function.linear_locals.insert(local, owed);
    }

    /// Whether `local` owes the part it spells `shown` (`s.c`) on its own.
    pub fn owes_part(&self, local: LocalId, shown: &str) -> bool {
        self.function.field_debts.iter().any(|d| d.owner == local && d.shown == shown)
    }

    /// Copying an unnamed temp `from` into `to` hands its debt on: `to` is
    /// now what has to be consumed. A named local keeps its own debt, which
    /// the copy pays by moving it, as any `let b = a` does.
    pub fn pass_unnamed_linear(&mut self, from: LocalId, to: LocalId) {
        if self.function.linear_locals.get(&from).is_some_and(|o| o.discarded.is_some()) {
            let owed = self.function.linear_locals.remove(&from).expect("checked above");
            self.function.linear_locals.insert(to, owed);
        }
    }

    /// `from` was a pattern's name only for its guard: `to` takes over the
    /// name and what it owes, and `from` becomes the unnamed read it is.
    pub fn hand_binding_on(&mut self, from: LocalId, to: LocalId) {
        if let Some(owed) = self.function.linear_locals.remove(&from) {
            self.function.linear_locals.insert(to, owed);
        }
        for d in self.function.field_debts.iter_mut().filter(|d| d.owner == from) {
            d.owner = to;
        }
        self.function.locals.set_name(from, None);
        self.function.local_scopes.remove(&from);
    }

    pub fn note_part_variants(&mut self, part: LocalId, variants: Vec<(u64, bool)>) {
        self.function.part_variants.insert(part, variants);
    }

    pub fn has_part_variants(&self, local: LocalId) -> bool {
        self.function.part_variants.contains_key(&local)
    }

    pub fn is_linear(&self, local: LocalId) -> bool {
        self.function.linear_locals.contains_key(&local)
    }

    /// `local` holds `none`, which owes nothing.
    pub fn note_empty(&mut self, local: LocalId) {
        self.function.empty_values.insert(local);
    }

    /// A pattern bound `part.local` out of `part.root`'s storage.
    pub fn note_loop_item(&mut self, item: crate::LoopItem) {
        self.function.loop_items.push(item);
    }


    /// `addr` is the address of the part of `root` that `path` indexes down to.
    pub fn note_part_addr(&mut self, addr: LocalId, root: LocalId, path: Vec<u32>) {
        self.function.part_addrs.insert(addr, (root, path));
    }

    /// `addr` is the address of a field `size` bytes long.
    pub fn note_field_addr(&mut self, addr: LocalId, size: u32) {
        self.function.field_addrs.insert(addr, size);
    }

    /// The assignment being lowered writes `shown`.
    pub fn note_stored_place(&mut self, shown: String) {
        self.function.stored_places.insert(self.current_span, shown);
    }

    pub fn note_linear_write(&mut self, write: crate::LinearWrite) {
        self.function.linear_writes.push(write);
    }

    pub fn note_part(&mut self, part: crate::Part) {
        self.function.parts.push(part);
    }

    pub fn note_dropped_part(&mut self, part: crate::DroppedPart) {
        if !self.function.dropped_parts.contains(&part) {
            self.function.dropped_parts.push(part);
        }
    }

    pub fn note_field_debt(&mut self, debt: crate::FieldDebt) {
        self.function.field_debts.push(debt);
    }

    /// `local` holds a field read whose value moves.
    pub fn note_moving_part(&mut self, local: LocalId, shown: String) {
        self.function.moving_parts.insert(local, shown);
    }

    pub fn note_taking_temp(&mut self, local: LocalId) {
        self.function.taking_temps.insert(local);
    }

    pub fn note_handle_temp(&mut self, local: LocalId) {
        self.function.handle_temps.insert(local);
    }

    pub fn note_branch_result(&mut self, local: LocalId) {
        self.function.branch_results.insert(local);
    }

    pub fn note_held_join(&mut self, local: LocalId) {
        self.function.held_joins.insert(local);
    }

    pub fn note_mixed_join(&mut self, join: crate::MixedJoin) {
        self.function.mixed_joins.push(join);
    }

    /// `local` is a join with an arm held where it was read and an arm
    /// that isn't (`if k == 1 { c[0] } else { mk(7) }`): the held arm's
    /// view, or `None` when an arm is an inner join already found mixed.
    pub fn mixed_join(&self, local: LocalId) -> Option<Option<crate::View>> {
        if !self.function.branch_results.contains(&local) {
            return None;
        }
        let live = crate::analysis::cfg::reachable_blocks(&self.function);
        let mut held = None;
        let mut other = false;
        for s in self.function.blocks.iter().filter(|b| live.contains(&b.id)).flat_map(|b| &b.statements) {
            let crate::MirStmtKind::Assign { dst, rvalue } = &s.kind else { continue };
            if *dst != local {
                continue;
            }
            let view = match rvalue {
                // An inner join already reported as mixed is the one mistake.
                crate::MirRValue::Use(crate::MirOperand::Local(v))
                    if self.is_held_join(*v) && !self.joins_held_views_from(*v, &live, &mut Vec::new()) =>
                {
                    return Some(None);
                }
                // A borrowed name (a parameter, a loop item, a `with` alias),
                // or the value a read took out of one's slot, is no new
                // value: this join only ever borrows, which the move check
                // judges by the name.
                crate::MirRValue::Use(crate::MirOperand::Local(v)) if self.lent(*v) || self.lent_takes.contains(v) => {
                    return None
                }
                crate::MirRValue::Use(crate::MirOperand::Local(v)) => {
                    self.view(*v).filter(|w| w.held_where_read()).or_else(|| self.held_join_view(*v, &live))
                }
                // A read through a place (a `with` alias) is no value of
                // this frame's own either.
                _ => return None,
            };
            match view {
                Some(v) => held = held.or(Some(v.clone())),
                None => other = true,
            }
        }
        held.filter(|_| other).map(Some)
    }

    /// One arm's view of a nested join of held views.
    fn held_join_view(
        &self,
        local: LocalId,
        live: &std::collections::HashSet<crate::BlockId>,
    ) -> Option<&crate::View> {
        if !self.joins_held_views_from(local, live, &mut Vec::new()) {
            return None;
        }
        self.function.blocks.iter().filter(|b| live.contains(&b.id)).flat_map(|b| &b.statements).find_map(|s| match &s.kind {
            crate::MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Use(crate::MirOperand::Local(v)) } if *dst == local => {
                self.view(*v).filter(|w| w.held_where_read()).or_else(|| self.held_join_view(*v, live))
            }
            _ => None,
        })
    }

    pub fn is_held_join(&self, local: LocalId) -> bool {
        self.function.held_joins.contains(&local)
    }

    /// First note wins: `(a? as x && b) && c` blames `b`, the test right after.
    pub fn note_chain_binding(&mut self, binding: crate::ChainBinding) {
        if !self.function.chain_bindings.iter().any(|b| b.local == binding.local) {
            self.function.chain_bindings.push(binding);
        }
    }

    pub fn note_hand_drop(&mut self, drop: crate::HandDrop) {
        self.function.hand_drops.push(drop);
    }

    pub fn note_free(&mut self, at: rask_ast::Span, by: crate::FreedBy) {
        self.function.frees.push((at, by));
    }

    /// The part `local` is, if a pattern bound it.
    pub fn part(&self, local: LocalId) -> Option<&crate::Part> {
        self.function.parts.iter().find(|p| p.local == local)
    }

    /// `local` holds a field read that isn't Copy.
    pub fn note_view(&mut self, local: LocalId, view: crate::View) {
        self.function.views.insert(local, view);
    }

    /// `local` holds a `[T]`.
    pub fn note_array_view(&mut self, local: LocalId, source: Option<LocalId>) {
        let at = self.function.array_views.entry(local).or_default();
        *at = at.or(source);
    }

    /// `local` is a `[T]` a `with` binds, which writes its source's elements.
    pub fn note_writable_view(&mut self, local: LocalId) {
        self.function.writable_views.insert(local);
    }

    /// The function's declaration says its result points into parameter `i`.
    pub fn note_lends_from(&mut self, i: usize) {
        self.function.lends_from = Some(i);
    }

    /// A `with` block's value, which outlives its bindings.
    pub fn note_with_value(&mut self, value: crate::WithValue) {
        self.function.with_values.push(value);
    }

    pub fn set_seq_lenders(&mut self, lenders: Vec<(LocalId, crate::check::Lender)>) {
        self.seq_lenders = lenders;
    }

    /// Who lends `id` to this frame, for a sequence loop body that captures
    /// it (`SeqBody::lenders`): this frame's loop item, `mutate` parameter
    /// or closure capture, or what lends this body's own capture. A
    /// parameter the caller lent is `lent_param`'s.
    pub fn seq_lender(&self, id: LocalId) -> Option<crate::check::Lender> {
        use crate::check::Lender;
        use rask_ast::ty::ParamMode;
        let f = &self.function;
        if let Some((_, l)) = self.seq_lenders.iter().find(|(c, _)| *c == id) {
            return Some(l.clone());
        }
        if let Some(h) = f.loop_items.iter().find(|h| h.local == id) {
            return Some(Lender::LoopItem { collection: h.collection.clone(), loop_at: h.at });
        }
        if let Some(c) = f.borrowed_captures.iter().find(|c| c.local == id && c.param.is_none()) {
            return Some(Lender::Capture { closure_at: c.closure_at, ty: c.ty.clone(), linear: c.linear });
        }
        if let Some(i) = f.params.iter().position(|p| p.id == id).filter(|&i| f.param_modes.get(i) == Some(&ParamMode::Mutate)) {
            let d = f.declared_params.iter().find(|d| d.local == f.params[i].id)?;
            return Some(Lender::Param { declared_at: d.at, is_mutate: true, of_closure: d.of_closure, cloneable: d.cloneable, captured: true });
        }
        let q = f.inlined_params.iter().find(|q| q.local == id && q.mode == ParamMode::Mutate)?;
        Some(Lender::Param { declared_at: q.at, is_mutate: true, of_closure: true, cloneable: false, captured: true })
    }

    /// `local` holds an element where its collection keeps it.
    pub fn note_lent_answer(&mut self, local: LocalId) {
        self.lent_answers.insert(local);
    }

    /// `local` is the value a read took out of borrowed name `from`'s slot.
    pub fn note_lent_take(&mut self, local: LocalId, from: LocalId) {
        if self.lent(from) {
            self.lent_takes.insert(local);
        }
    }

    /// Does `local` read what one of the call's arguments still holds: last
    /// made, in the current block, by a call that hands back a view, or an
    /// answer noted as lent?
    pub fn reads_in_place(&self, local: LocalId) -> bool {
        if self.lent_answers.contains(&local) {
            return true;
        }
        // Stops at the latest statement that makes `local`, usually the one
        // just pushed: scanning past a definition that isn't a call made
        // every read of a non-call temporary walk the whole block, which is
        // quadratic in a long straight-line function (#2982).
        let block = &self.function.blocks[self.current_block.0 as usize];
        block.statements.iter().rev().find(|s| crate::analysis::uses::stmt_def(s) == Some(local)).is_some_and(|s| {
            matches!(&s.kind, crate::MirStmtKind::Call { func, .. } if func.returns_a_view())
        })
    }

    /// Building `local` copies what goes into it and hands nothing on.
    pub fn note_copy_in(&mut self, local: LocalId) {
        self.function.copies_in.insert(local);
    }

    /// `local` is a wrapper that only lends what goes into it.
    pub fn note_lent_wrap(&mut self, local: LocalId) {
        self.function.lent_wraps.insert(local);
    }

    /// `local`, captured by a closure, may not go to another task.
    pub fn note_task_bound(&mut self, local: LocalId, var: crate::TaskBoundVar) {
        self.function.task_bound.insert(local, var);
    }

    /// A value converted here to an `any I` its type rules out.
    pub fn note_refused_box(&mut self, interface: String, why: crate::BoxRefused) {
        let at = self.current_span;
        self.function.refused_boxes.push(crate::RefusedBox { at, interface, why });
    }

    /// `local` is a variable declared `let`.
    pub fn note_source_name(&mut self, name: String) {
        self.function.source_name = Some(name);
    }

    pub fn note_let(&mut self, local: LocalId) {
        self.function.let_locals.insert(local);
    }

    /// `local` holds a `Local` box, or something with one inside.
    pub fn note_local_box(&mut self, local: LocalId) {
        self.function.local_boxes.insert(local);
    }

    /// `local`'s checked type holds a rack (`rack_locals`).
    pub fn note_rack_local(&mut self, local: LocalId) {
        self.function.rack_locals.insert(local);
    }

    /// `local`'s checked type is or holds a link or a rack (`graph_locals`).
    pub fn note_graph_local(&mut self, local: LocalId) {
        self.function.graph_locals.insert(local);
    }

    pub fn note_carrying_task(&mut self, closure: LocalId, at: rask_ast::Span, sources: Vec<(u32, LocalId)>) {
        self.function.carrying_tasks.push(crate::CarryingTask { closure, at, sources });
    }

    pub fn note_borrowing_task(&mut self, handle: LocalId, closure: LocalId, at: rask_ast::Span) {
        self.function.borrowing_tasks.push(crate::BorrowingTask { handle, closure, at });
    }

    /// `local` is a Copy value with references of its own: no view of where
    /// it was copied from.
    pub fn note_own_copy(&mut self, local: LocalId) {
        self.function.views.remove(&local);
        self.own_copies.insert(local);
    }

    pub fn is_own_copy(&self, local: LocalId) -> bool {
        self.own_copies.contains(&local)
    }

    /// The view `local` holds, if it holds one.
    pub fn view(&self, local: LocalId) -> Option<&crate::View> {
        self.function.views.get(&local)
    }

    /// `local` is an `if`/`match`/`loop` join whose every value is held
    /// where it was read ([`crate::View::held_where_read`]): an element a
    /// container still holds (`if k == 1 { c[0] } else { c[1] }` on a
    /// `[Heap<T>; N]`) or a field its struct still holds (`if k == 1 { p.a }
    /// else { p.b }`). A name for it is a view like a name for either arm.
    /// A join with no value yet, or with any value that isn't such a read,
    /// is not.
    ///
    /// An arm that panics, breaks or continues still writes its "value" into
    /// the join, in the dead block lowering opens after the jump. Nothing
    /// runs there, so only blocks the entry reaches count: counted,
    /// `match k { 1 => c[1], _ => panic("no") }` read as a second owner.
    pub fn joins_held_views(&self, local: LocalId) -> bool {
        let live = crate::analysis::cfg::reachable_blocks(&self.function);
        self.joins_held_views_from(local, &live, &mut Vec::new())
    }

    fn joins_held_views_from(
        &self,
        local: LocalId,
        live: &std::collections::HashSet<crate::BlockId>,
        seen: &mut Vec<LocalId>,
    ) -> bool {
        if !self.function.branch_results.contains(&local) || seen.contains(&local) {
            return false;
        }
        seen.push(local);
        let mut any = false;
        for block in self.function.blocks.iter().filter(|b| live.contains(&b.id)) {
            for s in &block.statements {
                let crate::MirStmtKind::Assign { dst, rvalue } = &s.kind else { continue };
                if *dst != local {
                    continue;
                }
                let crate::MirRValue::Use(crate::MirOperand::Local(v)) = rvalue else { return false };
                let held = self.view(*v).is_some_and(crate::View::held_where_read);
                if !held && !self.joins_held_views_from(*v, live, seen) {
                    return false;
                }
                any = true;
            }
        }
        any
    }

    /// `local` is a parameter the program wrote, declared at `at`.
    /// `id` as a parameter the program wrote without `take` or `mutate`.
    pub fn borrowed_param(&self, id: LocalId) -> Option<crate::DeclaredParam> {
        let i = self.function.params.iter().position(|p| p.id == id)?;
        (self.function.param_modes.get(i) == Some(&rask_ast::ty::ParamMode::Borrow))
            .then(|| self.function.declared_params.iter().find(|d| d.local == id).cloned())
            .flatten()
    }

    /// `id` as something a caller lent this frame: a parameter without
    /// `take`, a sequence loop's item, or a capture of either from an
    /// enclosing closure or loop body. With why its type moves, when it does.
    pub fn lent_param(&self, id: LocalId) -> Option<(crate::DeclaredParam, Option<rask_check::MoveCause>)> {
        let d = self.borrowed_param(id).or_else(|| {
            self.function.borrowed_captures.iter().find(|c| c.local == id).and_then(|c| c.param.clone())
        })?;
        Some((d, self.function.moving_locals.get(&id).cloned()))
    }

    /// `id` is a `mutate` parameter, written or inlined.
    pub fn mutate_param(&self, id: LocalId) -> bool {
        use rask_ast::ty::ParamMode;
        let f = &self.function;
        f.params.iter().position(|p| p.id == id).is_some_and(|i| f.param_modes.get(i) == Some(&ParamMode::Mutate))
            || f.inlined_params.iter().any(|q| q.local == id && q.mode == ParamMode::Mutate)
    }

    /// `id` names storage this frame only borrows: a loop's item, a `with`
    /// binding, a parameter without `take` (written or inlined, read-only or
    /// `mutate`), a borrowed capture, a module const, or a part a pattern
    /// read out of one of those. Moving out of it would empty the lender's
    /// copy.
    pub fn lent(&self, id: LocalId) -> bool {
        use rask_ast::ty::ParamMode;
        let f = &self.function;
        let param_lent = f
            .params
            .iter()
            .position(|p| p.id == id)
            .is_some_and(|i| f.param_modes.get(i).is_some_and(|m| *m != ParamMode::Take));
        f.loop_items.iter().any(|h| h.local == id)
            || f.holds.iter().any(|h| h.bindings.iter().any(|(l, _)| *l == id))
            || param_lent
            || f.inlined_params.iter().any(|q| q.local == id && q.mode != ParamMode::Take)
            || f.borrowed_captures.iter().any(|c| c.local == id)
            || f.const_locals.contains(&id)
            || f.parts.iter().any(|p| p.local == id && p.root != id && self.lent(p.root))
    }

    /// `id` holds storage something else keeps: a borrowed name (`lent`),
    /// a field or element read (`let e = v[0]`, `let e = x.inner`), what a
    /// call lent back (`v.get(0)? as e`), or a part a pattern read out of
    /// one of those. Taking a part out of it would empty the keeper's copy.
    pub fn reads_elsewhere(&self, id: LocalId) -> bool {
        self.reads_elsewhere_within(id, 8)
    }

    fn reads_elsewhere_within(&self, id: LocalId, depth: u32) -> bool {
        let f = &self.function;
        if depth == 0 || self.lent(id) || f.views.contains_key(&id) || self.lent_answers.contains(&id) {
            return true;
        }
        if f.local(id).is_some_and(|l| matches!(l.ty, MirType::Ptr)) {
            return true;
        }
        if let Some(p) = f.parts.iter().find(|p| p.local == id && p.root != id) {
            return self.reads_elsewhere_within(p.root, depth - 1);
        }
        let defs: Vec<_> = f
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                crate::MirStmtKind::Assign { dst, rvalue } if *dst == id => Some(Some(rvalue)),
                crate::MirStmtKind::Call { dst: Some(d), func, .. } if *d == id => {
                    if func.returns_a_view() { Some(None) } else { None }
                }
                _ => None,
            })
            .collect();
        defs.iter().any(|d| match d {
            None => true,
            Some(crate::MirRValue::Use(crate::MirOperand::Local(src))) => self.reads_elsewhere_within(*src, depth - 1),
            // The payload of a value a call just made (`work.pop()? as hb`,
            // `maybe(3)!`) is this frame's: nothing else holds the temporary.
            Some(crate::MirRValue::Field { base: crate::MirOperand::Local(b), .. }) => !self.made_by_call(*b),
            Some(crate::MirRValue::Field { .. } | crate::MirRValue::Deref(_)) => true,
            _ => false,
        })
    }

    /// `t` is an unnamed temporary whose only definition is a call that
    /// hands back a value of its own, not a view.
    fn made_by_call(&self, t: LocalId) -> bool {
        let f = &self.function;
        if f.locals.get(t).is_some_and(|l| l.name.is_some()) || f.views.contains_key(&t) {
            return false;
        }
        let mut defs = f.blocks.iter().flat_map(|b| &b.statements).filter(|s| crate::analysis::uses::stmt_def(s) == Some(t));
        let first = defs.next();
        defs.next().is_none()
            && first.is_some_and(|s| {
                matches!(&s.kind, crate::MirStmtKind::Call { dst: Some(d), func, .. } if *d == t && !func.returns_a_view())
            })
    }

    pub fn borrow_capture(&mut self, capture: crate::BorrowedCapture) {
        self.function.borrowed_captures.push(capture);
    }

    /// Blocks made as a copy of a cleanup's body (`MirFunction::cleanup_copies`).
    /// A copy of a copy maps to the first original: an ensure inside
    /// another ensure's body is copied once with the inner body, then again
    /// with the outer one.
    pub fn note_cleanup_copies(&mut self, blocks: impl IntoIterator<Item = (BlockId, BlockId)>) {
        for (copy, orig) in blocks {
            let first = self.function.cleanup_copies.get(&orig).copied().unwrap_or(orig);
            self.function.cleanup_copies.insert(copy, first);
        }
    }

    pub fn declare_param(&mut self, param: crate::function::DeclaredParam) {
        self.function.declared_params.push(param);
    }

    pub fn inline_param(&mut self, param: crate::function::InlinedParam) {
        self.function.inlined_params.push(param);
    }

    /// Is this local one of the function's parameters?
    /// A local lowering made, not one the program named.
    pub fn is_temp(&self, id: LocalId) -> bool {
        self.function.locals.get(id).is_some_and(|l| l.name.is_none())
    }

    pub fn is_param(&self, id: LocalId) -> bool {
        self.function.params.iter().any(|p| p.id == id)
    }

    /// Look up the MIR type of a local by its ID.
    pub fn local_type(&self, id: LocalId) -> Option<MirType> {
        self.function.locals.get(id)
            .map(|l| l.ty.clone())
    }

    /// Retype an already-allocated local.
    ///
    /// For inlining a closure body that returns early: the `return` needs a
    /// destination local before the body is lowered, but the body's type isn't
    /// known until after.
    pub fn set_local_type(&mut self, id: LocalId, ty: MirType) {
        self.function.locals.set_ty(id, ty);
    }

    /// Set the current source span. Subsequent push_stmt/terminate calls
    /// will stamp this span onto any statement/terminator with a dummy span.
    pub fn set_span(&mut self, span: Span) {
        self.current_span = span;
    }

    pub fn current_span(&self) -> Span {
        self.current_span
    }

    pub fn push_stmt(&mut self, mut stmt: MirStmt) {
        // Stamp current span onto dummy-spanned statements
        if stmt.span.start == 0 && stmt.span.end == 0 && self.current_span.end > 0 {
            stmt.span = self.current_span;
        }
        let block = &mut self.function.blocks[self.current_block.0 as usize];
        let at = (self.current_block, block.statements.len());
        block.statements.push(stmt);
        for &h in &self.open_holds {
            self.function.holds[h].body.push(at);
        }
        for (v, _) in &self.open_box_views {
            self.function.box_scopes.entry(*v).or_default().push(at);
        }
    }

    pub fn note_lent_entry(&mut self, entry: crate::LentEntry) {
        self.function.lent_entries.push(entry);
    }

    /// Start a hold: the statements pushed until `close_hold` are its body.
    pub fn open_hold(
        &mut self,
        source: LocalId,
        part: Option<(u32, u32)>,
        collection: String,
        form: crate::HoldForm,
        at: Span,
        bindings: Vec<(LocalId, String)>,
    ) -> usize {
        self.function.holds.push(crate::Hold { source, part, collection, form, at, bindings, body: Vec::new() });
        let h = self.function.holds.len() - 1;
        self.open_holds.push(h);
        h
    }

    pub fn close_hold(&mut self, h: usize) {
        self.open_holds.retain(|&o| o != h);
    }

    pub fn terminate(&mut self, mut term: MirTerminator) {
        if term.span.start == 0 && term.span.end == 0 && self.current_span.end > 0 {
            term.span = self.current_span;
        }
        let block = &mut self.function.blocks[self.current_block.0 as usize];
        block.terminator = term;
    }

    /// Rewrite the function name of the last Call statement in the current block.
    /// Returns true if a Call was found and rewritten.
    pub fn rewrite_last_call(&mut self, from: &str, to: &str) -> bool {
        let block = &mut self.function.blocks[self.current_block.0 as usize];
        for stmt in block.statements.iter_mut().rev() {
            if let MirStmtKind::Call { func, .. } = &mut stmt.kind {
                if func.is_native(from) {
                    func.callee = crate::Callee::Native(to.to_string());
                    return true;
                }
            }
        }
        false
    }

    /// Mark the last call in the current block that fills `dst` as answering a
    /// pointer into its arguments. Returns whether one was found.
    pub fn mark_points_into_args(&mut self, dst: LocalId) -> bool {
        let block = &mut self.function.blocks[self.current_block.0 as usize];
        for stmt in block.statements.iter_mut().rev() {
            if let MirStmtKind::Call { dst: Some(d), func, .. } = &mut stmt.kind {
                if *d == dst {
                    func.points_into_args = true;
                    return true;
                }
            }
        }
        false
    }

    /// Replace the args of the call to `name` at `(block, index)`. Callers that
    /// only learn a call's argument later — `collect()` doesn't know its element
    /// size until the loop body has been lowered — record the position when they
    /// emit the call and fill it in afterwards.
    pub fn set_call_args(&mut self, block: BlockId, index: usize, name: &str, args: Vec<crate::MirOperand>) -> bool {
        let Some(stmt) = self.function.blocks
            .get_mut(block.0 as usize)
            .and_then(|b| b.statements.get_mut(index))
        else {
            return false;
        };
        match &mut stmt.kind {
            MirStmtKind::Call { func, args: call_args, .. } if func.is_native(name) => {
                *call_args = args;
                true
            }
            _ => false,
        }
    }

    /// `set_call_args`, and call `callee` instead: a constructor whose
    /// spelling depends on a type the adapters only settle later.
    pub fn set_call(
        &mut self,
        block: BlockId,
        index: usize,
        name: &str,
        callee: &crate::Callee,
        args: Vec<crate::MirOperand>,
    ) -> bool {
        if !self.set_call_args(block, index, name, args) {
            return false;
        }
        if let Some(MirStmtKind::Call { func, .. }) = self
            .function
            .blocks
            .get_mut(block.0 as usize)
            .and_then(|b| b.statements.get_mut(index))
            .map(|s| &mut s.kind)
        {
            func.callee = callee.clone();
        }
        true
    }

    /// Block and index the next pushed statement will land at.
    pub fn next_stmt_pos(&self) -> (BlockId, usize) {
        (
            self.current_block,
            self.function.blocks[self.current_block.0 as usize].statements.len(),
        )
    }

    /// Read statements from a block (for inlining cleanup at exit points).
    pub fn block_stmts(&self, block: BlockId) -> &[MirStmt] {
        &self.function.blocks[block.0 as usize].statements
    }

    /// Read terminator kind from a block (to check if cleanup has sub-CFG).
    pub fn block_terminator_kind(&self, block: BlockId) -> Option<MirTerminatorKind> {
        self.function.blocks.get(block.0 as usize)
            .map(|b| b.terminator.kind.clone())
    }

    /// A block's terminator, as written so far.
    pub fn block_terminator(&self, block: BlockId) -> MirTerminator {
        self.function.blocks[block.0 as usize].terminator.clone()
    }

    /// Check if the current block still has the default Unreachable terminator.
    /// Does any terminator jump to `target`?
    ///
    /// Asked after a body has been lowered, so the answer is what lowering
    /// actually produced rather than a prediction from the source. A block
    /// nothing jumps to is dead: its statements never run, and a `Return` in it
    /// is a path the frame can't take.
    pub fn any_jump_to(&self, target: BlockId) -> bool {
        self.function.blocks.iter().any(|b| match &b.terminator.kind {
            MirTerminatorKind::Goto { target: t } => *t == target,
            MirTerminatorKind::Branch { then_block, else_block, .. } => {
                *then_block == target || *else_block == target
            }
            MirTerminatorKind::Switch { cases, default, .. } => {
                *default == target || cases.iter().any(|(_, b)| *b == target)
            }
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => {
                cleanup_chain.contains(&target)
            }
            MirTerminatorKind::Return { .. } | MirTerminatorKind::Unreachable => false,
        })
    }

    pub fn current_block_unterminated(&self) -> bool {
        matches!(
            self.function.blocks[self.current_block.0 as usize].terminator.kind,
            MirTerminatorKind::Unreachable
        )
    }

    /// Where the next statement goes: the current block and its length.
    /// With the block count, so a window knows which blocks it made.
    pub fn position(&self) -> crate::Position {
        crate::Position {
            block: self.current_block,
            index: self.function.blocks[self.current_block.0 as usize].statements.len(),
            blocks: self.next_block_id,
        }
    }

    /// A source statement lowered from `start` to here.
    pub fn note_window(&mut self, start: crate::Position, at: Span, kind: crate::WindowKind) {
        let end = self.position();
        self.function.windows.push(crate::StmtWindow { start, end, at, kind });
    }

    /// The current block is where a failed `try` starts leaving the
    /// function, with no handler to catch the error.
    pub fn note_try_exit(&mut self) {
        self.try_err_blocks.push(self.current_block);
    }

    pub fn finish(mut self) -> MirFunction {
        self.function.try_exits = self.try_returns();
        self.function
    }

    /// The returns each failed `try` reaches. The error path builds its
    /// result over a few blocks before it returns.
    fn try_returns(&self) -> std::collections::BTreeSet<BlockId> {
        let mut found = std::collections::BTreeSet::new();
        let mut seen = std::collections::HashSet::new();
        let mut work = self.try_err_blocks.clone();
        while let Some(b) = work.pop() {
            if !seen.insert(b) {
                continue;
            }
            let term = &self.function.blocks[b.0 as usize].terminator;
            match &term.kind {
                MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. } => {
                    found.insert(b);
                }
                _ => work.extend(crate::analysis::cfg::successors(term)),
            }
        }
        found
    }
}
