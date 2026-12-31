// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Iterator chain recognition and fused loop lowering.
//!
//! Recognizes patterns like `vec.iter().filter(|x| p(x)).map(|x| f(x)).collect()`
//! and fuses them into a single index-based loop at MIR level.

use super::{LoweringError, MirLowerer, TypedOperand};
use crate::{
    operand::MirConst, BlockId, FieldAccess, FunctionRef, LocalId, MirOperand, MirRValue, MirStmt,
    MirStmtKind, MirTerminator, MirTerminatorKind, MirType,
};
use rask_ast::expr::{Expr, ExprKind};
use rask_types::Type;

/// Internal state for iterator chain loop setup.
pub(super) struct IterLoopSetup {
    /// The vector the loop indexes — the source, or what it materialized into.
    pub(super) collection: LocalId,
    pub(super) idx: LocalId,
    pub(super) elem_local: LocalId,
    pub(super) elem_ty: MirType,
    pub(super) inc_block: BlockId,
    pub(super) exit_block: BlockId,
    pub(super) check_block: BlockId,
    /// `skip`/`take` that a `filter` upstream forced into a runtime counter,
    /// keyed by position in the adapter list: counter local, and the limit.
    pub(super) counted: std::collections::HashMap<usize, (LocalId, MirOperand)>,
    /// `skip_while` adapters, keyed by position: the flag that stays set
    /// until the predicate first fails.
    pub(super) skipping: std::collections::HashMap<usize, LocalId>,
    /// Set when the loop walks the vector through a registered cursor: the
    /// `ensure_stack` depth below the cleanup that unregisters it, which the
    /// loop's exit runs (`setup_iter_chain_loop_tracked`).
    pub(super) cursor_depth: Option<usize>,
    /// A counter per `enumerate`, keyed by position in the adapter list: how
    /// many elements have reached it. Not the source index, which a `skip`
    /// or `filter` upstream has already moved past (`v.skip(1).enumerate()`
    /// numbers from 0), and which a cursor loop moves back on a removal.
    pub(super) numbering: std::collections::HashMap<usize, LocalId>,
}

/// Which `skip`/`take` adapters can't be loop bounds.
///
/// `take(3)` normally lowers to "stop at source index 3", which is only the
/// same thing as "three elements out" while every element upstream survives.
/// Put a `filter` in front and the two part company: `v.filter(p).take(3)` was
/// stopping after three *candidates*, so `[0..9].filter(%3==0).take(3)` yielded
/// one element instead of three. Everything downstream of a filter counts.
///
/// So does everything downstream of an `enumerate`, which has to see every
/// element it numbers: `v.enumerate().skip(1)` as a start index skipped the
/// element before `enumerate` could count it, and numbered from 0.
fn counted_skip_take(adapters: &[super::IterAdapter<'_>]) -> std::collections::HashSet<usize> {
    let mut dropping = false;
    let mut out = std::collections::HashSet::new();
    for (i, adapter) in adapters.iter().enumerate() {
        match adapter {
            super::IterAdapter::Filter { .. }
            | super::IterAdapter::SkipWhile { .. }
            | super::IterAdapter::Enumerate => dropping = true,
            super::IterAdapter::Skip { .. } | super::IterAdapter::Take { .. } if dropping => {
                out.insert(i);
            }
            _ => {}
        }
    }
    out
}

impl<'a> MirLowerer<'a> {
    /// Walk a method call chain backward to its source and collect adapters.
    ///
    /// vec.filter(|x| p(x)).map(|x| f(x))
    ///                          ↑ start here, walk left
    ///
    /// Returns None if the walk finds no iterable source, or hits an adapter
    /// fusion doesn't handle.
    pub(super) fn try_parse_iter_chain<'e>(&self, expr: &'e Expr) -> Option<super::IterChain<'e>> {
        let mut adapters = Vec::new();
        let mut current = expr;

        loop {
            match &current.kind {
                ExprKind::MethodCall { object, method, args, .. } => {
                    match method.as_str() {
                        // A closure written in place is inlined; any other
                        // function value is lowered once ahead of the loop and
                        // called per element (`fused_fns`).
                        "filter" if args.len() == 1 => {
                            adapters.push(super::IterAdapter::Filter { closure: &args[0].expr });
                            current = object;
                        }
                        "map" if args.len() == 1 => {
                            adapters.push(super::IterAdapter::Map { closure: &args[0].expr });
                            current = object;
                        }
                        "take_while" if args.len() == 1 => {
                            adapters.push(super::IterAdapter::TakeWhile { closure: &args[0].expr });
                            current = object;
                        }
                        "skip_while" if args.len() == 1 => {
                            adapters.push(super::IterAdapter::SkipWhile { closure: &args[0].expr });
                            current = object;
                        }
                        // A collection's own chain head (SEQ49): the walk it
                        // stands for is the loop's.
                        "as_sequence" if args.is_empty() && self.is_iterable_source(object) => {
                            current = object;
                        }
                        "take" if args.len() == 1 => {
                            adapters.push(super::IterAdapter::Take { count: &args[0].expr });
                            current = object;
                        }
                        "skip" if args.len() == 1 => {
                            adapters.push(super::IterAdapter::Skip { count: &args[0].expr });
                            current = object;
                        }
                        "enumerate" if args.is_empty() => {
                            adapters.push(super::IterAdapter::Enumerate);
                            current = object;
                        }
                        // Not an adapter. If the receiver is itself a
                        // collection, it's the source — see below.
                        _ => {
                            if self.is_iterable_source(current) {
                                adapters.reverse();
                                return Some(super::IterChain { source: current, adapters });
                            }
                            return None;
                        }
                    }
                }
                // `v.fold(...)` with no `.iter()` in between. A collection is
                // its own iteration source, so this is the same chain as
                // `v.iter().fold(...)` — without this the terminal fell through
                // to `{Type}_{method}` dispatch looking for a `Vec_fold` that
                // was never implemented (#462).
                _ => {
                    if self.is_iterable_source(current) {
                        adapters.reverse();
                        return Some(super::IterChain { source: current, adapters });
                    }
                    return None;
                }
            }
        }
    }

    /// Whether an adapter closure names a variable that can change while the
    /// loop runs: a `mut` local, a `mutate` or `take` parameter, or `self`
    /// (a method's `self` may be inferred `mutate`). Such a loop is lowered as
    /// a sequence, whose closures the ownership checks see; inlined into the
    /// fused loop they are invisible, so a filter reading `seen` while the
    /// body pushes to it went unreported (#2487).
    pub(super) fn adapters_name_mutable(&self, chain: &super::IterChain<'_>) -> bool {
        use rask_resolve::SymbolKind;
        let mut mutable = false;
        for adapter in &chain.adapters {
            let (super::IterAdapter::Filter { closure }
            | super::IterAdapter::Map { closure }
            | super::IterAdapter::TakeWhile { closure }
            | super::IterAdapter::SkipWhile { closure }) = adapter
            else {
                continue;
            };
            rask_ast::visit::walk_expr(closure, &mut |e| {
                let rask_ast::expr::ExprKind::Ident(name) = &e.kind else { return };
                mutable |= match self.ctx.symbol_at(e.id).map(|s| &s.kind) {
                    Some(SymbolKind::Variable { mutable }) => *mutable,
                    Some(SymbolKind::Parameter { is_take, is_mutate, .. }) => *is_take || *is_mutate || name == "self",
                    _ => false,
                };
            });
        }
        mutable
    }

    /// Whether the checker typed `expr` as a rack.
    pub(super) fn is_rack(&self, expr: &Expr) -> bool {
        self.ctx.lookup_raw_type(expr.id).is_some_and(|t| self.ctx.lang_of(&t) == Some(rask_types::LangItem::Rack))
    }

    /// Whether an expression can be iterated directly — a Vec or an array.
    ///
    /// Deliberately narrow: `setup_iter_chain_loop` indexes the source with
    /// `Vec_len` plus element loads, so anything that isn't laid out that way
    /// must keep falling through to normal method dispatch.
    fn is_iterable_source(&self, expr: &Expr) -> bool {
        let laid_out = |t: &Type| matches!(t, Type::Array { .. }) || self.ctx.lang_of(t) == Some(rask_types::LangItem::Vec);
        if self.ctx.lookup_raw_type(expr.id).is_some_and(|t| laid_out(&t)) {
            return true;
        }
        // A name lowering made up (a lock guard) has no node the checker
        // typed; it answers with the type recorded when it was bound.
        if self.checked_type_of(expr).is_some_and(|t| laid_out(&t)) {
            return true;
        }
        if let ExprKind::Ident(name) = &expr.kind {
            if let Some((local_id, _)) = self.locals.get(name) {
                if matches!(self.builder.local_type(*local_id), Some(MirType::Array { .. })) {
                    return true;
                }
            }
        }
        false
    }

    /// Record the links in a container the fused loop just filled. Its pushes
    /// record nothing, and the container may never be bound to a name — a
    /// `return [a, b].to_vec()`, or one wrapped straight into a struct or
    /// another container — so this is the one point every such vector passes
    /// (#3042).
    fn register_fresh_container(&mut self, op: &MirOperand, expr: &Expr) {
        let Some(func) = self
            .ctx
            .lookup_raw_type(expr.id)
            .map(std::borrow::Cow::into_owned)
            .and_then(|t| self.ctx.container_link_registration(&t))
        else {
            return;
        };
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime(func.to_string()),
            args: vec![op.clone()],
        }));
    }

    /// Try to handle an iterator terminal method (.collect, .fold, .any, etc.)
    /// by recognizing the chain and emitting a fused loop.
    ///
    /// Returns Some if handled, None to fall through to regular method call.
    pub(super) fn try_lower_iter_terminal(
        &mut self,
        _full_expr: &Expr,
        object: &Expr,
        method: &str,
        args: &[rask_ast::expr::CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        match method {
            "to_vec" if args.is_empty() => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let elem = self.container_elem_mir_type(_full_expr.id, 0);
                    let result = self.lower_iter_collect(&chain, elem)?;
                    self.register_fresh_container(&result.0, _full_expr);
                    return Ok(Some(result));
                }
            }
            // SEQ29: same fused loop, `Map_insert` per pair instead of a push.
            // The checker has already rejected a non-pair element type.
            "to_map" if args.is_empty() => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let key = self.container_elem_mir_type(_full_expr.id, 0);
                    let value = self.container_elem_mir_type(_full_expr.id, 1);
                    let result = self.lower_iter_to_map(&chain, key, value, _full_expr.id)?;
                    self.register_fresh_container(&result.0, _full_expr);
                    return Ok(Some(result));
                }
            }
            // SEQ30: materialize the chain, then the existing string join. The
            // separator is the one argument.
            //
            // Only for a real chain. `try_parse_iter_chain` also succeeds on a
            // bare Vec, and `Vec.join` already picks between the string and i64
            // runtime by element type — taking this path for `numbers.join(", ")`
            // on a `Vec<i64>` sent it to the string one and printed nothing.
            "join" if args.len() == 1 => {
                if let Some(chain) = self.try_parse_iter_chain(object)
                    .filter(|c| !c.adapters.is_empty())
                {
                    // `join` is over strings, and the collected ones are the
                    // temporary vector's to release.
                    let (vec_op, _) = self.lower_iter_collect(&chain, Some(MirType::Buffer))?;
                    let (sep_op, _) = self.lower_expr(&args[0].expr)?;
                    let dst = self.builder.alloc_temp(MirType::Buffer);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(dst),
                        func: FunctionRef::native("Vec_join".to_string()),
                        args: vec![vec_op, sep_op],
                    }));
                    return Ok(Some((MirOperand::Local(dst), MirType::Buffer)));
                }
            }
            // `min`/`max` — the same fused loop, keeping the running extreme.
            // They were the only iterator terminals without a lowering, so
            // `v.iter().min()` reached codegen as a call to `Vec_iter`, which
            // doesn't exist: "Function not found: Vec_iter".
            //
            // Only for an element a one-word `<` orders the way its `compare`
            // does. Anything else goes to the Rask body (`Vec.min`,
            // `Sequence.min`), which asks the element: the loop here compared
            // a struct's address and stored it as the payload, and segfaulted
            // (#1406).
            "min" | "max" if args.is_empty() && self.extreme_fuses(_full_expr) => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_extreme(&chain, method == "max")?;
                    return Ok(Some(result));
                }
            }
            "fold" if args.len() == 2 => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_fold(&chain, &args[0].expr, &args[1].expr)?;
                    return Ok(Some(result));
                }
            }
            // `v.map(f)` / `v.filter(f)` standing on their own produce a Vec, so
            // they're a chain with an implicit `.collect()`. Reaching here at
            // all means this adapter is the outermost call — when it's part of
            // a longer chain the terminal consumes it and this never runs.
            //
            // Without it these fell through to `Vec_map`, a runtime function
            // that ignores the closure-object/env ABI and segfaulted (#441).
            // There is no arm for a bare adapter here any more. `map`,
            // `filter`, `skip`, `take` and `enumerate` used to be treated as a
            // chain with an implicit `.to_vec()`, which is what made them eager.
            // SEQ41 made them lazy: a bare `v.filter(p)` is a `Sequence<T>`, so
            // materializing it handed the caller a Vec pointer where its type
            // said closure, and `Sequence_count` jumped through it. Their Rask
            // bodies forward to `self.as_sequence().<adapter>(…)` instead.
            //
            // A chain that *is* terminated still fuses: the terminal arms above
            // match first and consume the whole chain, so `v.filter(p).to_vec()`
            // and `for x in v.filter(p)` are the same index loop they were.
            "any" if args.len() == 1 => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_any(&chain, &args[0].expr)?;
                    return Ok(Some(result));
                }
            }
            "all" if args.len() == 1 => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_all(&chain, &args[0].expr)?;
                    return Ok(Some(result));
                }
            }
            "count" if args.is_empty() => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_count(&chain)?;
                    return Ok(Some(result));
                }
            }
            "sum" if args.is_empty() => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_sum(&chain, _full_expr)?;
                    return Ok(Some(result));
                }
            }
            "find" | "min" | "max" | "min_by" | "max_by" | "min_by_key" | "max_by_key" => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    if let Some(result) = self.lower_iter_pick(_full_expr, &chain, method, args)? {
                        return Ok(Some(result));
                    }
                    // A `map` made the items: the answer is the one kept.
                    if method == "find" && args.len() == 1 {
                        let result = self.lower_iter_find(&chain, &args[0].expr)?;
                        return Ok(Some(result));
                    }
                }
            }
            // Same loop as `find`, keeping the count of yielded elements
            // instead of the element. Without it `v.position(p)` reached
            // codegen as a call to `Vec_position`, which doesn't exist (#842).
            "position" if args.len() == 1 => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_position(&chain, &args[0].expr)?;
                    return Ok(Some(result));
                }
            }
            // `v.read(i, f)` and `v.modify(i, f)`. Not an iterator chain — an
            // index and one call — but this is where a collection method with a
            // closure gets its chance, and both reached codegen as "Function not
            // found: Vec_read" while the interpreter ran them (#842).
            "read" | "modify" if args.len() == 2 => {
                // Only for a Vec. A Map is a pointer too, and taking this path
                // for `m.modify(key, f)` ran `Vec_len`/`Vec_get` over a Map — no
                // crash, just `none` for a key that was there. The checker's
                // recorded receiver is the one thing that tells them apart.
                let on_vec = self.ctx.receiver_lang(_full_expr.id) == Some(rask_types::LangItem::Vec);
                if on_vec && matches!(&args[1].expr.kind, ExprKind::Closure { .. }) {
                    if let Some(result) =
                        self.lower_vec_element_closure(method, object, args)?
                    {
                        return Ok(Some(result));
                    }
                }
                let on_map = self.ctx.receiver_lang(_full_expr.id) == Some(rask_types::LangItem::Map);
                if on_map && matches!(&args[1].expr.kind, ExprKind::Closure { .. }) {
                    if let Some(result) =
                        self.lower_map_value_closure(method, object, args)?
                    {
                        return Ok(Some(result));
                    }
                }
            }
            // The entry API: insert the default when the key is missing, then
            // modify whatever is there. Answers `R`, not `R?` — after the
            // insert there is always a value.
            "modify_with_default" if args.len() == 3 => {
                let on_map = self.ctx.receiver_lang(_full_expr.id) == Some(rask_types::LangItem::Map);
                let both_closures = matches!(&args[1].expr.kind, ExprKind::Closure { .. })
                    && matches!(&args[2].expr.kind, ExprKind::Closure { .. });
                if on_map && both_closures {
                    if let Some(result) = self.lower_map_entry_modify(object, args)? {
                        return Ok(Some(result));
                    }
                }
            }
            // `reduce` is `fold` with the first element as the seed, so it has
            // no value for an empty source and answers `T?`.
            "reduce" if args.len() == 1 => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let result = self.lower_iter_reduce(&chain, &args[0].expr)?;
                    return Ok(Some(result));
                }
            }
            // `v.zip(other)` pairs elements at matching indices, stopping at
            // the shorter side, and materializes. It is not an adapter:
            // SEQ14/SEQ39 keep lockstep on the indexable source, because a push
            // source can't hold two positions. Without this it reached codegen
            // as a call to `Vec_zip`, which nothing emits (#887).
            "zip" if args.len() == 1 => {
                if let Some(chain) = self.try_parse_iter_chain(object) {
                    let pair = self.container_elem_mir_type(_full_expr.id, 0);
                    let result = self.lower_iter_zip(&chain, &args[0].expr, pair)?;
                    return Ok(Some(result));
                }
            }
            // `v.sort_by_key(f)` — in place, answers unit. Not an iterator
            // chain (it mutates rather than produces a value) but it's a Vec
            // method with a closure the same way `read`/`modify` are, and it
            // reached codegen as a call to `Vec_sort_by_key`, which nothing
            // emits (#842).
            "sort_by_key" if args.len() == 1 => {
                if matches!(&args[0].expr.kind, ExprKind::Closure { .. }) {
                    let result = self.lower_iter_sort_by_key(object, &args[0].expr)?;
                    return Ok(Some(result));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    /// The base name of a recorded receiver prefix, which can carry its generic
    /// arguments — `Vec<i64>` is still a Vec.
    /// `m.modify_with_default(k, || default, f)`: insert the default when `k`
    /// is missing, then hand the value to `f` and keep what it leaves.
    ///
    /// Answers `R` rather than `R?` — after the insert there is always a value,
    /// which is the whole point of the entry API (one lookup, no absent case for
    /// the caller to handle).
    fn lower_map_entry_modify(
        &mut self,
        object: &Expr,
        args: &[rask_ast::expr::CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let (obj_op, obj_ty) = self.lower_expr(object)?;
        let value_ty = self
            .collection_elem_of_expr(object)
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/iterators:map_entry_modify"));

        let map = self.builder.alloc_temp(obj_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: map,
            rvalue: MirRValue::Use(obj_op),
        }));
        let (key_op, key_ty) = self.lower_expr(&args[0].expr)?;
        let key = self.builder.alloc_temp(key_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: key,
            rvalue: MirRValue::Use(key_op),
        }));

        let present = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(present),
            func: FunctionRef::native("Map_contains".to_string()),
            args: vec![MirOperand::Local(map), MirOperand::Local(key)],
        }));

        let insert_block = self.builder.create_block();
        let have_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(present),
            then_block: have_block,
            else_block: insert_block,
        }));

        // Missing: run the factory and put its value in, so the modify path
        // below has something to read either way.
        self.builder.switch_to_block(insert_block);
        let (default_op, default_ty) = self.inline_closure_no_arg(&args[1].expr)?;
        let default_op = self.as_slot_value(default_op, &default_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("Map_insert".to_string()),
            args: vec![MirOperand::Local(map), MirOperand::Local(key), default_op],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: have_block,
        }));

        // The closure works on the value where it sits, like a `with m[k]`
        // binding.
        self.builder.switch_to_block(have_block);
        let (body_op, body_ty) = self.inline_closure_with_param(
            &args[2].expr,
            ClosureArg::InPlace { collection: MirOperand::Local(map), at: MirOperand::Local(key), map: true },
            value_ty,
        )?;
        Ok(Some((body_op, body_ty)))
    }

    /// Inline a closure that takes nothing — `|| default`. The same machinery as
    /// `inline_closure_with_param` without a parameter to bind.
    fn inline_closure_no_arg(
        &mut self,
        closure: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let ExprKind::Closure { body, .. } = &closure.kind else {
            return Err(LoweringError::InvalidConstruct("expected closure".to_string()));
        };
        let result_local = self.builder.alloc_temp(MirType::I64);
        let cont_block = self.builder.create_block();
        let saved_return_target = self.inline_return_target.take();
        let saved_return_taken = self.inline_return_taken.take();
        self.inline_return_target = Some((result_local, cont_block, None));

        let (body_op, body_ty) = self.lower_expr(body)?;

        let returned_ty = self.inline_return_taken.take();
        self.inline_return_target = saved_return_target;
        self.inline_return_taken = saved_return_taken;
        if self.builder.current_block_unterminated() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Use(body_op),
            }));
        }
        let body_ty = returned_ty.unwrap_or(body_ty);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: cont_block,
        }));
        self.builder.switch_to_block(cont_block);
        self.builder.set_local_type(result_local, body_ty.clone());
        Ok((MirOperand::Local(result_local), body_ty))
    }

    /// `read(k, f)` and `modify(k, f)` on a Map: hand the value at `k` to the
    /// closure, answer `R?`, and for `modify` put back whatever the closure left
    /// in its parameter.
    ///
    /// `Map_contains` decides the branch rather than `Map_get`, so the
    /// present path can use `Map_get_unwrap` and get the value itself instead of
    /// an optional to unwrap.
    fn lower_map_value_closure(
        &mut self,
        method: &str,
        object: &Expr,
        args: &[rask_ast::expr::CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let (obj_op, obj_ty) = self.lower_expr(object)?;
        let value_ty = self
            .collection_elem_of_expr(object)
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/iterators:map_value_closure"));

        let map = self.builder.alloc_temp(obj_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: map,
            rvalue: MirRValue::Use(obj_op),
        }));
        let (key_op, key_ty) = self.lower_expr(&args[0].expr)?;
        let key = self.builder.alloc_temp(key_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: key,
            rvalue: MirRValue::Use(key_op),
        }));

        let present = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(present),
            func: FunctionRef::native("Map_contains".to_string()),
            args: vec![MirOperand::Local(map), MirOperand::Local(key)],
        }));

        let result = self.builder.alloc_temp(MirType::Option(Box::new(MirType::I64)));
        let present_block = self.builder.create_block();
        let absent_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(present),
            then_block: present_block,
            else_block: absent_block,
        }));

        self.builder.switch_to_block(present_block);
        // `modify` works on the value where it sits; `read` only looks.
        let arg = if method == "modify" {
            ClosureArg::InPlace { collection: MirOperand::Local(map), at: MirOperand::Local(key), map: true }
        } else {
            let value = self.builder.alloc_temp(value_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(value),
                func: crate::runtime_ops::map_index(),
                args: vec![MirOperand::Local(map), MirOperand::Local(key)],
            }));
            ClosureArg::Value(MirOperand::Local(value))
        };
        let (body_op, body_ty) = self.inline_closure_with_param(&args[1].expr, arg, value_ty)?;
        // The slot's payload is what the closure answered, known only now.
        let result_ty = MirType::Option(Box::new(body_ty));
        self.builder.set_local_type(result, result_ty.clone());
        self.fill_present(result, body_op);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: merge_block,
        }));

        self.builder.switch_to_block(absent_block);
        self.fill_absent(result);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: merge_block,
        }));

        self.builder.switch_to_block(merge_block);
        Ok(Some((MirOperand::Local(result), result_ty)))
    }

    /// `read(i, f)` and `modify(i, f)` on a Vec: hand element `i` to the
    /// closure, answer `R?`, and for `modify` keep whatever the closure left in
    /// its parameter.
    ///
    /// Out of range is `none` and touches nothing — the bounds check is here
    /// rather than in the runtime because the answer is a `T?`, and the runtime
    /// can't build one.
    ///
    /// The result slot is allocated before its payload type is known and
    /// retyped once the body has been lowered, the same way
    /// `inline_closure_with_param` handles its own result local: `R` is
    /// whatever the closure returns, and there's no way to know that without
    /// lowering it.
    fn lower_vec_element_closure(
        &mut self,
        method: &str,
        object: &Expr,
        args: &[rask_ast::expr::CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let (obj_op, obj_ty) = self.lower_expr(object)?;
        if !matches!(obj_ty, MirType::Ptr | MirType::Container(_)) {
            return Ok(None);
        }
        let elem_ty = self
            .collection_elem_of_expr(object)
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/iterators:element_closure"));

        let collection = self.builder.alloc_temp(obj_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: collection,
            rvalue: MirRValue::Use(obj_op),
        }));

        let (index_op, _) = self.lower_expr(&args[0].expr)?;
        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(index_op),
        }));

        let len = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(len),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![MirOperand::Local(collection)],
        }));

        let non_negative = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: non_negative,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Ge,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        let below_len = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: below_len,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(idx),
                right: MirOperand::Local(len),
            },
        }));
        let in_range = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: in_range,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::And,
                left: MirOperand::Local(non_negative),
                right: MirOperand::Local(below_len),
            },
        }));

        let result = self.builder.alloc_temp(MirType::Option(Box::new(MirType::I64)));
        let present_block = self.builder.create_block();
        let absent_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(in_range),
            then_block: present_block,
            else_block: absent_block,
        }));

        self.builder.switch_to_block(present_block);
        // `modify` works on the element where it sits; `read` only looks.
        let arg = if method == "modify" {
            ClosureArg::InPlace { collection: MirOperand::Local(collection), at: MirOperand::Local(idx), map: false }
        } else {
            let elem = self.builder.alloc_temp(elem_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(elem),
                func: crate::runtime_ops::vec_index(),
                args: vec![MirOperand::Local(collection), MirOperand::Local(idx)],
            }));
            ClosureArg::Value(MirOperand::Local(elem))
        };
        let (body_op, body_ty) = self.inline_closure_with_param(&args[1].expr, arg, elem_ty)?;
        // The slot's payload is what the closure answered, known only now.
        let result_ty = MirType::Option(Box::new(body_ty));
        self.builder.set_local_type(result, result_ty.clone());
        self.fill_present(result, body_op);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: merge_block,
        }));

        self.builder.switch_to_block(absent_block);
        self.fill_absent(result);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: merge_block,
        }));

        self.builder.switch_to_block(merge_block);
        Ok(Some((MirOperand::Local(result), result_ty)))
    }

    /// Inline a closure body: substitute the closure parameter with a value
    /// and lower the body expression. Used to fuse iterator adapters.
    ///
    /// |x| x * 2  +  arg_op  →  lower(x * 2) with x bound to arg_op
    pub(super) fn inline_closure_body(
        &mut self,
        closure: &Expr,
        arg_op: MirOperand,
        arg_ty: MirType,
    ) -> Result<TypedOperand, LoweringError> {
        self.inline_closure_with_param(closure, ClosureArg::Value(arg_op), arg_ty)
    }

    /// The same, with the parameter bound either to a value or, for
    /// `modify`, to the element where it sits: the closure is given mutable
    /// access to the element, so whatever it leaves there is the new element.
    pub(super) fn inline_closure_with_param(
        &mut self,
        closure: &Expr,
        arg: ClosureArg,
        arg_ty: MirType,
    ) -> Result<TypedOperand, LoweringError> {
        self.inline_closure_call(closure, vec![(arg, arg_ty)])
    }

    /// Lower a function value a fused chain calls per element, once, ahead
    /// of the loop. A closure written in place is inlined instead, and needs
    /// nothing here.
    pub(super) fn lower_fused_fn(&mut self, f: &Expr) -> Result<(), LoweringError> {
        if matches!(f.kind, ExprKind::Closure { .. }) {
            return Ok(());
        }
        let ty = self.ctx.lookup_raw_type(f.id).ok_or_else(|| LoweringError::no_checked_type("fused function value"))?;
        let (ret, modes) = self
            .ctx
            .callable_sig(&ty, self.ctx.type_names)
            .ok_or_else(|| LoweringError::InvalidConstruct(format!("internal compiler error: calling a `{ty}`, which isn't a function")))?;
        let (op, op_ty) = self.lower_expr(f)?;
        let local = self.builder.alloc_temp(op_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: local,
            rvalue: MirRValue::Use(op),
        }));
        self.fused_fns.insert(f.id, (local, ret, modes));
        Ok(())
    }

    /// Tell the ownership check which locals stand in for an inlined
    /// closure's parameters, with the modes the checker gave them, and which
    /// local receives the closure's answer. Without this, `|r| { return r }`
    /// fused into a chain reads as handing on a local the frame owns, and a
    /// borrowed element escapes (#2153).
    fn record_inlined_params(&mut self, closure: &Expr, locals: &[LocalId], result: LocalId) {
        let ExprKind::Closure { params, .. } = &closure.kind else { return };
        for (i, (&local, param)) in locals.iter().zip(params).enumerate() {
            let mode = self.inlined_param_mode(closure, i);
            self.builder.inline_param(crate::InlinedParam { local, at: param.name_span, mode, result });
        }
    }

    /// The mode the closure's checked type gives parameter `i`: a `take`
    /// the slot asked for counts though nothing was written.
    fn inlined_param_mode(&self, closure: &Expr, i: usize) -> rask_ast::ty::ParamMode {
        let ExprKind::Closure { params, .. } = &closure.kind else {
            return self
                .fused_fns
                .get(&closure.id)
                .and_then(|(_, _, modes)| modes.get(i).copied())
                .unwrap_or(rask_ast::ty::ParamMode::Borrow);
        };
        let checked = self.ctx.lookup_raw_type(closure.id);
        if let Some(rask_types::Type::Fn { params: fn_params, .. }) = checked.as_deref() {
            if let Some(p) = fn_params.get(i) {
                return p.mode;
            }
        }
        params
            .get(i)
            .map(|p| rask_ast::ty::ParamMode::from_flags(p.is_take, p.is_mutate))
            .unwrap_or(rask_ast::ty::ParamMode::Borrow)
    }

    /// Call `closure` with `args`: inline a closure written in place, binding
    /// each parameter, or call the function value `lower_fused_fn` lowered.
    pub(super) fn inline_closure_call(
        &mut self,
        closure: &Expr,
        args: Vec<(ClosureArg, MirType)>,
    ) -> Result<TypedOperand, LoweringError> {
        if !matches!(closure.kind, ExprKind::Closure { .. }) {
            let Some((local, ret, modes)) = self.fused_fns.get(&closure.id).cloned() else {
                return Err(LoweringError::InvalidConstruct("expected closure".to_string()));
            };
            let mut ops = Vec::with_capacity(args.len());
            for (arg, _) in args {
                let ClosureArg::Value(op) = arg else {
                    return Err(LoweringError::InvalidConstruct(
                        "a function value can't be handed an element in place".to_string(),
                    ));
                };
                ops.push(op);
            }
            let dst = self.builder.alloc_temp(ret.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall {
                dst: Some(dst),
                closure: local,
                args: ops,
                modes,
            }));
            return Ok((MirOperand::Local(dst), ret));
        }
        if let ExprKind::Closure { params, body, .. } = &closure.kind {
            if params.len() >= args.len() && !args.is_empty() {
                let mut bound = Vec::with_capacity(args.len());
                let mut inlined = Vec::with_capacity(args.len());
                for (param, (arg, arg_ty)) in params.iter().zip(args) {
                    let param_name = &param.name;
                    let saved = self.locals.remove(param_name);
                    let param_local = self.builder.alloc_local(param_name.clone(), arg_ty.clone());
                    match arg {
                        ClosureArg::Value(op) => self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: param_local,
                            rvalue: MirRValue::Use(op),
                        })),
                        ClosureArg::InPlace { collection, at, map } => {
                            self.bind_element_in_place(param_local, collection, at, map);
                        }
                    }
                    self.locals.insert(param_name.clone(), (param_local, arg_ty));
                    bound.push((param_name.clone(), saved));
                    inlined.push(param_local);
                }

                // `|x| { return x % 2 == 0 }` is the ordinary way to write this
                // — Rask functions return explicitly. Lowering it with no
                // return target emitted a real Return terminator, which the
                // caller then overwrote with its own branch/goto. The computed
                // value was left dangling and the caller used the block's
                // fall-off value instead, so a predicate always read as its
                // placeholder (#462: the filter branched on a constant 0 and
                // every element was skipped).
                //
                // Give the body somewhere to return *to*: a result local and a
                // continuation block. The local's type isn't known until the
                // body is lowered, so it's allocated as a placeholder and
                // retyped afterwards.
                //
                // The checker's type for the closure says what it answers. A
                // body of type `T` in a closure written `-> T?` answers
                // `Some(t)`, as the closure lowered on its own does: fused
                // without the widen, `xs.map(|x| -> i64? x * 2).to_vec()`
                // pushed bare integers into a `Vec<i64?>` and every element
                // read back as `none` (#1999).
                let declared_ret = self
                    .ctx
                    .lookup_raw_type(closure.id)
                    .and_then(|ty| match &*ty {
                        rask_types::Type::Fn { ret, .. } => Some(self.ctx.type_to_mir(ret.as_ref())),
                        _ => None,
                    })
                    .filter(|t| matches!(t, MirType::Option(_) | MirType::Result { .. }));
                let result_local = self.builder.alloc_temp(declared_ret.clone().unwrap_or(MirType::I64));
                let cont_block = self.builder.create_block();
                self.record_inlined_params(closure, &inlined, result_local);

                let saved_return_target = self.inline_return_target.take();
                let saved_return_taken = self.inline_return_taken.take();
                self.inline_return_target = Some((result_local, cont_block, None));

                let (body_op, body_ty) = self.lower_expr(body)?;

                let returned_ty = self.inline_return_taken.take();
                self.inline_return_target = saved_return_target;
                self.inline_return_taken = saved_return_taken;

                // A body that falls off its end leaves its block open: route
                // that value through the same local, so every path leaves the
                // caller in the continuation block. A body may do both — `if
                // x == 1 { return x }` then `x + 10` — and asking only whether
                // something returned dropped the fall-off value: `map` answered
                // `1 1 1` for `1 12 13`.
                if self.builder.current_block_unterminated() {
                    let body_op = match &declared_ret {
                        Some(ret) => self.shape_returned(body.id, body_op, &body_ty, ret)?,
                        None => body_op,
                    };
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: result_local,
                        rvalue: MirRValue::Use(body_op),
                    }));
                }
                // The returned expression's type is the real one; a body that
                // ends in `return` leaves lower_expr reporting its fall-off
                // placeholder instead.
                let body_ty = declared_ret.or(returned_ty).unwrap_or(body_ty);
                self.builder.terminate(MirTerminator::dummy(
                    MirTerminatorKind::Goto { target: cont_block },
                ));
                self.builder.switch_to_block(cont_block);
                self.builder.set_local_type(result_local, body_ty.clone());

                for (param_name, saved) in bound.into_iter().rev() {
                    self.locals.remove(&param_name);
                    if let Some(prev) = saved {
                        self.locals.insert(param_name, prev);
                    }
                }
                return Ok((MirOperand::Local(result_local), body_ty));
            }
        }
        Err(LoweringError::InvalidConstruct("expected closure".to_string()))
    }

    /// Set up the index loop infrastructure for an iterator chain.
    pub(super) fn setup_iter_chain_loop(
        &mut self,
        chain: &super::IterChain<'_>,
    ) -> Result<IterLoopSetup, LoweringError> {
        self.setup_iter_chain_loop_inner(chain, false, &[])
    }

    /// The same, for a terminal that calls `fns` per element: a function
    /// value among them is evaluated once, with the chain's own, ahead of the
    /// loop.
    pub(super) fn setup_iter_chain_loop_calling(
        &mut self,
        chain: &super::IterChain<'_>,
        fns: &[&Expr],
    ) -> Result<IterLoopSetup, LoweringError> {
        self.setup_iter_chain_loop_inner(chain, false, fns)
    }

    /// The same, for a `for` loop whose body runs user code. A body can delete
    /// nodes the vector links to, and each delete takes that node's entry out
    /// of the vector under the loop (mem.racks/RK3). Read up front, the length
    /// and the index then skip the entry after each removal and run off the
    /// end. So a vector of links is walked through a cursor the vector moves
    /// back on removal, and the caller runs the cleanup that unregisters it
    /// where the loop exits (`cursor_depth`).
    pub(super) fn setup_iter_chain_loop_tracked(
        &mut self,
        chain: &super::IterChain<'_>,
    ) -> Result<IterLoopSetup, LoweringError> {
        self.setup_iter_chain_loop_inner(chain, true, &[])
    }

    /// The same loop for a body no delete can reach: nothing to record, no
    /// cursor to move.
    pub(super) fn setup_iter_chain_loop_quiet(
        &mut self,
        chain: &super::IterChain<'_>,
    ) -> Result<IterLoopSetup, LoweringError> {
        self.setup_iter_chain_loop_inner(chain, false, &[])
    }

    fn setup_iter_chain_loop_inner(
        &mut self,
        chain: &super::IterChain<'_>,
        tolerate_removal: bool,
        terminal_fns: &[&Expr],
    ) -> Result<IterLoopSetup, LoweringError> {
        let (source_op, source_ty) = self.lower_expr(chain.source)?;
        // A rack is walked over a snapshot of its links, the vector
        // `rack.nodes()` hands back.
        let rack = self.is_rack(chain.source);
        let (source_op, source_ty) = if rack {
            let links = self.builder.alloc_temp(MirType::Container(crate::types::ContainerKind::Vec));
            let mut func = FunctionRef::native("Rack_nodes".to_string());
            func.shape = rask_stdlib::mir_metadata::declared_shape("Rack_nodes").or(func.shape);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(links),
                func,
                args: vec![source_op],
            }));
            (MirOperand::Local(links), MirType::Container(crate::types::ContainerKind::Vec))
        } else {
            (source_op, source_ty)
        };
        let (array_len, array_elem_size) = match &source_ty {
            MirType::Array { elem, len } => (Some(*len), Some(rask_layout::size_of(elem.as_ref(), self.ctx.target()))),
            _ => (None, None),
        };

        // An array the chain owns is walked where it is: a move out zeroes
        // its slot, and the array's release has to see that, not a copy's.
        let in_place = match &source_op {
            MirOperand::Local(l) if array_len.is_some() && self.chain_owns_items(chain) => Some(*l),
            _ => None,
        };
        let collection = match in_place {
            Some(l) => l,
            None => {
                let collection = self.builder.alloc_temp(source_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: collection,
                    rvalue: MirRValue::Use(source_op),
                }));
                collection
            }
        };

        // len
        let len_local = self.builder.alloc_temp(MirType::I64);
        if let Some(arr_len) = array_len {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: len_local,
                rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(arr_len as i64))),
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(len_local),
                func: FunctionRef::native("Vec_len".to_string()),
                args: vec![MirOperand::Local(collection)],
            }));
        }

        // Function values the loop calls, in the order they're written, and
        // a flag per `skip_while`.
        let mut skipping = std::collections::HashMap::new();
        let mut numbering = std::collections::HashMap::new();
        for (adapter_idx, adapter) in chain.adapters.iter().enumerate() {
            match adapter {
                super::IterAdapter::Filter { closure }
                | super::IterAdapter::Map { closure }
                | super::IterAdapter::TakeWhile { closure } => self.lower_fused_fn(closure)?,
                super::IterAdapter::SkipWhile { closure } => {
                    self.lower_fused_fn(closure)?;
                    let flag = self.builder.alloc_temp(MirType::Bool);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: flag,
                        rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(true))),
                    }));
                    skipping.insert(adapter_idx, flag);
                }
                super::IterAdapter::Enumerate => {
                    let counter = self.builder.alloc_temp(MirType::I64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: counter,
                        rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
                    }));
                    numbering.insert(adapter_idx, counter);
                }
                _ => {}
            }
        }
        for f in terminal_fns {
            self.lower_fused_fn(f)?;
        }

        // Process Skip/Take adapters to adjust start/end bounds. The ones a
        // filter has already made non-positional get a counter instead.
        let counted_idx = counted_skip_take(&chain.adapters);
        let mut counted: std::collections::HashMap<usize, (LocalId, MirOperand)> =
            std::collections::HashMap::new();
        let mut start_val: Option<MirOperand> = None;
        let mut end_op = MirOperand::Local(len_local);
        let mut took = false;

        for (adapter_idx, adapter) in chain.adapters.iter().enumerate() {
            if counted_idx.contains(&adapter_idx) {
                let count = match adapter {
                    super::IterAdapter::Skip { count } | super::IterAdapter::Take { count } => count,
                    _ => unreachable!("only skip/take are counted"),
                };
                let (limit, _) = self.lower_expr(count)?;
                let counter = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: counter,
                    rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
                }));
                counted.insert(adapter_idx, (counter, limit));
                continue;
            }
            match adapter {
                super::IterAdapter::Skip { count } => {
                    let (skip_op, _) = self.lower_expr(count)?;
                    start_val = Some(skip_op);
                }
                super::IterAdapter::Take { count } => {
                    let (take_op, _) = self.lower_expr(count)?;
                    took = true;
                    if let Some(ref start) = start_val {
                        let adjusted = self.builder.alloc_temp(MirType::I64);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: adjusted,
                            rvalue: MirRValue::BinaryOp {
                                op: crate::operand::BinOp::Add,
                                left: start.clone(),
                                right: take_op,
                            },
                        }));
                        end_op = MirOperand::Local(adjusted);
                    } else {
                        end_op = take_op;
                    }
                }
                _ => {} // Filter/Map/Enumerate handled inside the loop body
            }
        }

        // `take(n)` asks for at most n, not exactly n — clamp the end to the
        // source length. Unclamped, `.skip(0).take(50)` over three elements ran
        // the loop to index 50 and panicked on the first read past the end.
        if took {
            let end_local = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: end_local,
                rvalue: MirRValue::Use(end_op),
            }));
            let over = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: over,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Gt,
                    left: MirOperand::Local(end_local),
                    right: MirOperand::Local(len_local),
                },
            }));
            let clamp_block = self.builder.create_block();
            let after_block = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(over),
                then_block: clamp_block,
                else_block: after_block,
            }));
            self.builder.switch_to_block(clamp_block);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: end_local,
                rvalue: MirRValue::Use(MirOperand::Local(len_local)),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: after_block,
            }));
            self.builder.switch_to_block(after_block);
            end_op = MirOperand::Local(end_local);
        }

        let rack_link = || match self.ctx.lookup_raw_type(chain.source.id).map(|t| self.ctx.type_to_mir(&t)) {
            Some(MirType::Container(crate::types::ContainerKind::Rack(Some(node)))) => Some(MirType::Link(node)),
            _ => None,
        };
        let elem_ty = if rack { rack_link() } else { self.extract_iterator_elem_type(chain.source) }
            .or_else(|| self.collection_elem_of_expr(chain.source))
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/iterators:chain_elem"));

        // A `skip`/`take` that sets the bounds hands them to the cursor, which
        // moves them back with every removal the same as it moves itself.
        let start_op = start_val.clone().unwrap_or(MirOperand::Constant(MirConst::Int(0)));
        // A delete takes out an entry that is a link or holds a plain one
        // (mem.racks/RK15), so either kind of vector needs the cursor.
        let removable = elem_ty.is_link_slot()
            || !crate::required_links_by(&elem_ty, &|id| {
                self.ctx.struct_layouts.get(id as usize)
                    .map(|l| l.fields.iter().map(|f| self.ctx.type_to_mir(&f.ty)).collect())
                    .unwrap_or_default()
            }).is_empty();
        let cursor = (tolerate_removal && array_len.is_none() && removable)
            .then(|| {
                // The vector may be one nothing has registered: a temporary
                // (`for c in n.children.clone()`), or a parameter a caller
                // filled from one. Unregistered, a delete in the body leaves
                // its entry naming a freed node. A field was registered where
                // it was stored; anything else is registered here, which for a
                // vector already registered costs a probe per entry.
                if rack || !matches!(chain.source.kind, ExprKind::Field { .. }) {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: FunctionRef::runtime("rask_link_register_vec".to_string()),
                        args: vec![MirOperand::Local(collection)],
                    }));
                }
                // A temporary is nobody's once the loop is done, though its
                // free may come later; its records go with the loop.
                let temporary = rack || !matches!(chain.source.kind, ExprKind::Field { .. } | ExprKind::Ident(_));
                let depth = self.ensure_stack.len();
                let cursor = self.builder.alloc_temp(MirType::Tuple(vec![
                    MirType::I64, MirType::I64, MirType::I64, MirType::Ptr,
                ]));
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::runtime("rask_vec_iter_begin".to_string()),
                    args: vec![
                        MirOperand::Local(collection),
                        MirOperand::Local(cursor),
                        start_op.clone(),
                        end_op.clone(),
                    ],
                }));
                self.push_cursor_cleanup(collection, cursor, temporary);
                (cursor, depth)
            });

        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(start_val.unwrap_or(MirOperand::Constant(MirConst::Int(0)))),
        }));

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        // check: idx < end, or the cursor's next index is a real one
        self.builder.switch_to_block(check_block);
        let cond = self.builder.alloc_temp(MirType::Bool);
        if let Some((cursor, _)) = cursor {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(idx),
                func: FunctionRef::runtime("rask_vec_iter_next".to_string()),
                args: vec![MirOperand::Local(collection), MirOperand::Local(cursor)],
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: cond,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Ge,
                    left: MirOperand::Local(idx),
                    right: MirOperand::Constant(MirConst::Int(0)),
                },
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: cond,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Lt,
                    left: MirOperand::Local(idx),
                    right: end_op,
                },
            }));
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(cond),
            then_block: body_block,
            else_block: exit_block,
        }));

        // body: load element
        self.builder.switch_to_block(body_block);
        let elem_local = self.builder.alloc_temp(elem_ty.clone());
        if array_elem_size.is_some() {
            self.read_array_element(elem_local, collection, idx, &elem_ty);
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(elem_local),
                func: crate::runtime_ops::vec_index(),
                args: vec![MirOperand::Local(collection), MirOperand::Local(idx)],
            }));
        }

        Ok(IterLoopSetup {
            collection,
            idx,
            elem_local,
            elem_ty,
            inc_block,
            exit_block,
            check_block,
            counted,
            skipping,
            cursor_depth: cursor.map(|(_, depth)| depth),
            numbering,
        })
    }

    /// Schedule the cursor's unregistration as a scope cleanup, the shape a
    /// `with` guard uses: every exit from the function chains through it, and
    /// the loop's own exit runs it inline.
    fn push_cursor_cleanup(&mut self, collection: LocalId, cursor: LocalId, temporary: bool) {
        let cleanup_block = self.builder.create_block();
        let continue_block = self.builder.create_block();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePush { cleanup_block }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: continue_block }));
        self.builder.switch_to_block(cleanup_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime("rask_vec_iter_end".to_string()),
            args: vec![
                MirOperand::Local(collection),
                MirOperand::Local(cursor),
                MirOperand::Constant(MirConst::Int(temporary as i64)),
            ],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.ensure_stack.push(cleanup_block);
        self.builder.switch_to_block(continue_block);
    }

    /// The map walk's end as a scope cleanup, the same shape as a cursor's.
    pub(super) fn push_map_walk_cleanup(&mut self, walk: LocalId) {
        let cleanup_block = self.builder.create_block();
        let continue_block = self.builder.create_block();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePush { cleanup_block }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: continue_block }));
        self.builder.switch_to_block(cleanup_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime("rask_map_walk_close".to_string()),
            args: vec![MirOperand::Local(walk)],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.ensure_stack.push(cleanup_block);
        self.builder.switch_to_block(continue_block);
    }

    /// Apply filter/map/enumerate adapters inside a loop body.
    /// Returns the final (operand, type) after all adapters.
    /// For filter adapters, emits a branch that skips to inc_block on false.
    pub(super) fn apply_iter_adapters(
        &mut self,
        chain: &super::IterChain<'_>,
        elem_op: MirOperand,
        elem_ty: MirType,
        setup: &IterLoopSetup,
    ) -> Result<TypedOperand, LoweringError> {
        let inc_block = setup.inc_block;
        let mut current_op = elem_op;
        let mut current_ty = elem_ty;

        for (adapter_idx, adapter) in chain.adapters.iter().enumerate() {
            match adapter {
                super::IterAdapter::Filter { closure } => {
                    let (pred_op, _) = self.inline_closure_body(closure, current_op.clone(), current_ty.clone())?;
                    let pass_block = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: pred_op,
                        then_block: pass_block,
                        else_block: inc_block,
                    }));
                    self.builder.switch_to_block(pass_block);
                }
                super::IterAdapter::TakeWhile { closure } => {
                    let (pred_op, _) = self.inline_closure_body(closure, current_op.clone(), current_ty.clone())?;
                    let pass_block = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: pred_op,
                        then_block: pass_block,
                        else_block: setup.exit_block,
                    }));
                    self.builder.switch_to_block(pass_block);
                }
                super::IterAdapter::SkipWhile { closure } => {
                    // While the flag is up, an element the predicate accepts
                    // is dropped; the first it refuses lowers the flag for good.
                    let flag = setup.skipping[&adapter_idx];
                    let test_block = self.builder.create_block();
                    let pass_block = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: MirOperand::Local(flag),
                        then_block: test_block,
                        else_block: pass_block,
                    }));
                    self.builder.switch_to_block(test_block);
                    let (pred_op, _) = self.inline_closure_body(closure, current_op.clone(), current_ty.clone())?;
                    let stop_block = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: pred_op,
                        then_block: inc_block,
                        else_block: stop_block,
                    }));
                    self.builder.switch_to_block(stop_block);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: flag,
                        rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
                    }));
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: pass_block }));
                    self.builder.switch_to_block(pass_block);
                }
                super::IterAdapter::Map { closure } => {
                    let (mapped_op, mapped_ty) = self.inline_closure_body(closure, current_op, current_ty)?;
                    current_op = mapped_op;
                    current_ty = mapped_ty;
                }
                super::IterAdapter::Enumerate => {
                    // The pair lends the element for one turn; the collection
                    // still owns it, so releasing the pair mustn't free it.
                    let tuple_ty = MirType::Tuple(vec![MirType::I64, current_ty.borrowed()]);
                    let tuple_local = self.builder.alloc_temp(tuple_ty.clone());
                    // A new pair each turn: a string in it holds a reference
                    // of its own, which a pair a later filter turns away has
                    // to release. Unmarked, the pair counted as nobody's and
                    // that reference leaked.
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: tuple_local }));
                    let counter = setup.numbering[&adapter_idx];
                    let n = self.builder.alloc_temp(MirType::I64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: n,
                        rvalue: MirRValue::Use(MirOperand::Local(counter)),
                    }));
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: counter,
                        rvalue: MirRValue::BinaryOp {
                            op: crate::operand::BinOp::Add,
                            left: MirOperand::Local(counter),
                            right: MirOperand::Constant(MirConst::Int(1)),
                        },
                    }));
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                        addr: tuple_local,
                        offset: 0,
                        value: MirOperand::Local(n),
                        store_size: rask_layout::size_of(&MirType::I64, self.ctx.target()),
                        field: None,
                    }));
                    // The element follows the index at its own alignment,
                    // which a word already satisfies.
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                        addr: tuple_local,
                        offset: rask_layout::size_of(&MirType::I64, self.ctx.target()),
                        value: current_op,
                        store_size: self.aggregate_size(&current_ty),
                        field: None,
                    }));
                    current_op = MirOperand::Local(tuple_local);
                    current_ty = tuple_ty;
                }
                super::IterAdapter::Skip { .. } => {
                    // A skip a filter didn't disturb is the loop's start index.
                    if let Some(&(counter, ref limit)) = setup.counted.get(&adapter_idx) {
                        // while counter < n: burn this element and count it
                        let under = self.builder.alloc_temp(MirType::Bool);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: under,
                            rvalue: MirRValue::BinaryOp {
                                op: crate::operand::BinOp::Lt,
                                left: MirOperand::Local(counter),
                                right: limit.clone(),
                            },
                        }));
                        let burn_block = self.builder.create_block();
                        let pass_block = self.builder.create_block();
                        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                            cond: MirOperand::Local(under),
                            then_block: burn_block,
                            else_block: pass_block,
                        }));
                        self.builder.switch_to_block(burn_block);
                        self.bump_counter(counter);
                        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                            target: inc_block,
                        }));
                        self.builder.switch_to_block(pass_block);
                    }
                }
                super::IterAdapter::Take { .. } => {
                    // A take a filter didn't disturb is the loop's end index.
                    if let Some(&(counter, ref limit)) = setup.counted.get(&adapter_idx) {
                        // once n have come through, the loop is done
                        let done = self.builder.alloc_temp(MirType::Bool);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: done,
                            rvalue: MirRValue::BinaryOp {
                                op: crate::operand::BinOp::Ge,
                                left: MirOperand::Local(counter),
                                right: limit.clone(),
                            },
                        }));
                        let pass_block = self.builder.create_block();
                        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                            cond: MirOperand::Local(done),
                            then_block: setup.exit_block,
                            else_block: pass_block,
                        }));
                        self.builder.switch_to_block(pass_block);
                        self.bump_counter(counter);
                    }
                }
            }
        }

        Ok((current_op, current_ty))
    }

    /// `counter = counter + 1`.
    fn bump_counter(&mut self, counter: LocalId) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: counter,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(counter),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
    }

    /// Emit the increment block: idx += 1, goto check
    pub(super) fn emit_iter_increment(
        &mut self,
        idx: LocalId,
        inc_block: BlockId,
        check_block: BlockId,
    ) {
        self.builder.switch_to_block(inc_block);
        let incremented = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: incremented,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Local(incremented)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));
    }

    /// .collect() — fused loop that pushes each result into a new Vec.
    ///
    /// `elem` is the checker's element type, with its containers named, for
    /// the vector to describe its elements by when they're its own. Without it
    /// `Vec_free` thought they owned nothing: `v.map(|x| mk(x)).to_vec()` over
    /// a `mk` returning a `Vec` leaked every inner vector (#1412).
    ///
    /// They're always its own. A `map` makes values the chain owns, and the
    /// push moves them in (SEQ47). A chain of only `filter`/`take`/`skip`
    /// pushes items it was lent — Copy ones, the checker sees to that — and
    /// the push is a hand-over of a view, which takes a reference of its own
    /// the way any view given to a keeper does (`frees`). Before that, a
    /// lent chain built a vector that owned nothing, so describing its
    /// elements released what the source still held (#1419). Over a vector
    /// made for the chain each item is moved out of it (`chain_owns_items`).
    pub(super) fn lower_iter_collect(
        &mut self,
        chain: &super::IterChain<'_>,
        elem: Option<MirType>,
    ) -> Result<TypedOperand, LoweringError> {
        let result_vec = self.builder.alloc_temp(MirType::Container(crate::types::ContainerKind::Vec));
        // Without a checker type the element size isn't known until the
        // adapters have been lowered — `.map(|r| r.view.clone())` collects
        // whatever the closure returns. Note where the call lands and fill the
        // size in below.
        let vec_new_pos = self.builder.next_stmt_pos();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(result_vec),
            func: FunctionRef::native("Vec_new".to_string()),
            args: vec![],
        }));

        let setup = self.setup_iter_chain_loop(chain)?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;
        // The vector holds the checker's element type. A `map` whose closure
        // body computes an `i32` can still yield `i64`s, widened on the way
        // out because the binding asked for a `Vec<i64>`; sized by the body,
        // the vector held 4-byte elements that every reader took 8 at a time.
        let slot_ty = elem.unwrap_or_else(|| final_ty.clone());
        let (ctor, args) = self.internal_ctor("Vec_new", &[slot_ty.clone()], None)?;
        self.builder.set_call(vec_new_pos.0, vec_new_pos.1, "Vec_new", &ctor.callee, args);
        self.collected_elem_types.insert(result_vec, slot_ty.clone());

        let final_op = self.owned_item(chain, &setup, final_op, &final_ty);
        let final_op = self.as_slot_value(final_op, &slot_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("Vec_push".to_string()),
            args: vec![MirOperand::Local(result_vec), final_op],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result_vec), MirType::Container(crate::types::ContainerKind::Vec)))
    }

    /// `.to_map()` — the collect loop, inserting each pair instead of pushing.
    ///
    /// Later keys overwrite earlier ones, which is what repeated `insert` does
    /// anyway (SEQ29). The element is a 2-tuple, so the key and value come out
    /// of its two slots.
    ///
    /// `key` and `value` are the checker's types, with their containers named,
    /// for the map to describe what it holds by. Built the way `Map.new()` is:
    /// a bare `Map_new` freed none of its strings or vectors and hashed a
    /// string key by its header word, so `m.get(k)` found nothing (#1416).
    pub(super) fn lower_iter_to_map(
        &mut self,
        chain: &super::IterChain<'_>,
        key: Option<MirType>,
        value: Option<MirType>,
        call: rask_ast::NodeId,
    ) -> Result<TypedOperand, LoweringError> {
        let result_map = self.builder.alloc_temp(MirType::Container(crate::types::ContainerKind::Map));
        // With the checker's key and value types the constructor goes out
        // complete, a key's own `hash`/`eq` included: their addresses are
        // computed here, ahead of the call. Without them it waits for the
        // adapters to settle what the loop produces.
        let map_new_pos = self.builder.next_stmt_pos();
        let (ctor, args) = match (&key, &value) {
            (Some(k), Some(v)) => self.internal_ctor("Map_new", &[k.clone(), v.clone()], Some(call))?,
            _ => (FunctionRef::native("Map_new".to_string()), vec![]),
        };
        let deferred = args.is_empty();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(result_map),
            func: ctor,
            args,
        }));

        let setup = self.setup_iter_chain_loop(chain)?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        let (key_ty, val_ty) = match &final_ty {
            MirType::Tuple(parts) if parts.len() == 2 => (parts[0].clone(), parts[1].clone()),
            other => {
                return Err(LoweringError::InvalidConstruct(format!(
                    "to_map needs a sequence of pairs, got {:?}",
                    other
                )))
            }
        };
        // The map's slots are the checker's types when it has them, so a
        // key the loop computes narrower goes in widened, as `collect` does.
        let key_slot = key.unwrap_or_else(|| key_ty.clone());
        let val_slot = value.unwrap_or_else(|| val_ty.clone());
        if deferred {
            // A key with its own `hash`/`eq` has them on record only when the
            // checker typed this call, and then the constructor went out
            // complete above. Built here without them, such a map would bucket
            // by the key's bytes.
            if self.ctx.map_key_fns.get(&call).is_some() {
                return Err(LoweringError::InvalidConstruct(format!(
                    "to_map at {call:?}: the key has its own hash/eq but the map's types weren't known up front"
                )));
            }
            let (ctor, args) = self.internal_ctor("Map_new", &[key_slot.clone(), val_slot.clone()], None)?;
            self.builder.set_call(map_new_pos.0, map_new_pos.1, "Map_new", &ctor.callee, args);
        }

        // The pair is a `(key, value)` tuple, each field at its own offset
        // and width.
        let offsets = rask_layout::tuple_offsets(&[key_ty.clone(), val_ty.clone()], self.ctx.target());
        let key = self.builder.alloc_temp(key_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: key,
            rvalue: MirRValue::Field {
                base: final_op.clone(),
                field_index: 0,
                byte_offset: Some(offsets[0]),
                access: FieldAccess::for_field(&key_ty, rask_layout::size_of(&key_ty, self.ctx.target())),
            },
        }));
        let val = self.builder.alloc_temp(val_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: val,
            rvalue: MirRValue::Field {
                base: final_op,
                field_index: 1,
                byte_offset: Some(offsets[1]),
                access: FieldAccess::for_field(&val_ty, rask_layout::size_of(&val_ty, self.ctx.target())),
            },
        }));
        let key = self.as_slot_value(MirOperand::Local(key), &key_slot);
        let val = self.as_slot_value(MirOperand::Local(val), &val_slot);
        // SEQ29: a later key overwrites an earlier one. `Map_set`, because
        // nothing takes the value it displaces, so the map releases it.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: crate::runtime_ops::map_set(),
            args: vec![MirOperand::Local(result_map), key, val],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result_map), MirType::Container(crate::types::ContainerKind::Map)))
    }

    /// .fold(init, |acc, x| body) — fused loop with accumulator.
    pub(super) fn lower_iter_fold(
        &mut self,
        chain: &super::IterChain<'_>,
        init: &Expr,
        closure: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let (init_op, init_ty) = self.lower_expr(init)?;
        let acc = self.builder.alloc_temp(init_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(init_op),
        }));

        let setup = self.setup_iter_chain_loop_calling(chain, &[closure])?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        // A named function, `v.fold(0, mymax)`, is called once per element.
        // Only a closure written in place used to be handled, so a function
        // value left the loop empty and the fold answered its init (#1782).
        if !matches!(closure.kind, ExprKind::Closure { .. }) {
            let (next, _) = self.inline_closure_call(
                closure,
                vec![
                    (ClosureArg::Value(MirOperand::Local(acc)), init_ty.clone()),
                    (ClosureArg::Value(final_op), final_ty),
                ],
            )?;
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: acc,
                rvalue: MirRValue::Use(next),
            }));
        } else if let ExprKind::Closure { params, body, .. } = &closure.kind {
            if params.len() != 2 {
                return Err(LoweringError::InvalidConstruct(format!(
                    "internal compiler error: a fold closure takes 2 parameters, this one takes {}",
                    params.len()
                )));
            }
            {
                let acc_name = &params[0].name;
                let elem_name = &params[1].name;

                let saved_acc = self.locals.remove(acc_name);
                let saved_elem = self.locals.remove(elem_name);

                let acc_param = self.builder.alloc_local(acc_name.clone(), init_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: acc_param,
                    rvalue: MirRValue::Use(MirOperand::Local(acc)),
                }));
                self.locals.insert(acc_name.clone(), (acc_param, init_ty.clone()));

                let elem_param = self.builder.alloc_local(elem_name.clone(), final_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: elem_param,
                    rvalue: MirRValue::Use(final_op),
                }));
                self.locals.insert(elem_name.clone(), (elem_param, final_ty));

                let after_body = self.builder.create_block();
                self.record_inlined_params(closure, &[acc_param, elem_param], acc);

                let saved_return_target = self.inline_return_target.take();
                let saved_return_taken = self.inline_return_taken.take();
                self.inline_return_target = Some((acc, setup.inc_block, None));

                let (result_op, _) = self.lower_expr(body)?;

                self.inline_return_taken.take();
                self.inline_return_target = saved_return_target;
                self.inline_return_taken = saved_return_taken;

                // `|acc, x| { return acc + x }` already stored the result and
                // jumped; the body has no fall-off value to take. Assigning one
                // anyway overwrote the accumulator with a placeholder on every
                // iteration, so the fold produced its init value (#462). A body
                // that returns on one path and falls off on another leaves its
                // last block open, and that path's value is the result.
                if self.builder.current_block_unterminated() {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: acc,
                        rvalue: MirRValue::Use(result_op),
                    }));
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: after_body }));
                }

                self.builder.switch_to_block(after_body);

                self.locals.remove(acc_name);
                self.locals.remove(elem_name);
                if let Some(prev) = saved_acc { self.locals.insert(acc_name.clone(), prev); }
                if let Some(prev) = saved_elem { self.locals.insert(elem_name.clone(), prev); }
            }
        }

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));
        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(acc), init_ty))
    }

    /// .any(|x| pred) — fused loop, short-circuit on first true.
    pub(super) fn lower_iter_any(
        &mut self,
        chain: &super::IterChain<'_>,
        predicate: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let result = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
        }));

        let setup = self.setup_iter_chain_loop_calling(chain, &[predicate])?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        let (pred_op, _) = self.inline_closure_body(predicate, final_op, final_ty)?;
        let found_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: pred_op,
            then_block: found_block,
            else_block: setup.inc_block,
        }));

        self.builder.switch_to_block(found_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(true))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.exit_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result), MirType::Bool))
    }

    /// .all(|x| pred) — fused loop, short-circuit on first false.
    pub(super) fn lower_iter_all(
        &mut self,
        chain: &super::IterChain<'_>,
        predicate: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let result = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(true))),
        }));

        let setup = self.setup_iter_chain_loop_calling(chain, &[predicate])?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        let (pred_op, _) = self.inline_closure_body(predicate, final_op, final_ty)?;
        let fail_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: pred_op,
            then_block: setup.inc_block,
            else_block: fail_block,
        }));

        self.builder.switch_to_block(fail_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.exit_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result), MirType::Bool))
    }

    /// .count() — fused loop counting elements that pass filters.
    pub(super) fn lower_iter_count(
        &mut self,
        chain: &super::IterChain<'_>,
    ) -> Result<TypedOperand, LoweringError> {
        let counter = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: counter,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let setup = self.setup_iter_chain_loop(chain)?;
        let _ = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        let incremented = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: incremented,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(counter),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: counter,
            rvalue: MirRValue::Use(MirOperand::Local(incremented)),
        }));

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));
        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(counter), MirType::I64))
    }

    /// .sum() — fused loop accumulating with Add.
    pub(super) fn lower_iter_sum(
        &mut self,
        chain: &super::IterChain<'_>,
        call: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        // The sum's type is the checker's, not a guess: the accumulator used
        // to be an `i64` starting at integer zero whatever the elements were,
        // so `[0.5, 1.25, 2.0].sum()` added up the floats' bits and came out 3
        // (#1287).
        let Some(sum_ty) = self.lookup_expr_type(call) else {
            return Err(LoweringError::InvalidConstruct(
                "the checker recorded no type for this `sum()`".to_string(),
            ));
        };
        let zero = if sum_ty.is_float() { MirConst::Float(0.0) } else { MirConst::Int(0) };
        let acc = self.builder.alloc_temp(sum_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(MirOperand::Constant(zero)),
        }));

        let setup = self.setup_iter_chain_loop(chain)?;
        let (final_op, _) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        let sum = self.builder.alloc_temp(sum_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: sum,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(acc),
                right: final_op,
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(MirOperand::Local(sum)),
        }));

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));
        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(acc), sum_ty))
    }

    /// Can `lower_iter_extreme` answer this `min()`/`max()` call? Its loop
    /// keeps one signed word and compares with `<`, which is the element's own
    /// order only for an integer that fits a signed word, a char or a bool. A
    /// u64 above i64::MAX would come out smallest; a float's `compare` is the
    /// total order, not IEEE `<`; a string, a 128-bit integer or an aggregate
    /// isn't one comparable word at all.
    fn extreme_fuses(&self, call: &Expr) -> bool {
        let Some(elem) = self.ctx.lookup_raw_type(call.id).and_then(|t| t.as_option().cloned()) else {
            return false;
        };
        // A newtype over an integer orders by its own `compare` (#3194).
        if self.own_method(&elem, "compare").is_some() {
            return false;
        }
        matches!(
            self.ctx.type_to_mir(&elem),
            MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
                | MirType::U8 | MirType::U16 | MirType::U32
                | MirType::Char | MirType::Bool
        )
    }

    /// `.min()` / `.max()` — fused loop keeping the running extreme, `none` for
    /// an empty sequence.
    ///
    /// The comparison is on the element as the loop produces it, so an adapter
    /// ahead of the terminal is already applied — `.map(f).max()` is the max of
    /// the mapped values, not of the sources.
    pub(super) fn lower_iter_extreme(
        &mut self,
        chain: &super::IterChain<'_>,
        want_max: bool,
    ) -> Result<TypedOperand, LoweringError> {
        // The slot holds the element as the loop produces it, after adapters,
        // so its type is known only once they're applied. `none` until the
        // first element lands.
        let result = self.builder.alloc_temp(MirType::Option(Box::new(MirType::I64)));
        self.fill_absent(result);

        let setup = self.setup_iter_chain_loop(chain)?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;
        let opt_ty = MirType::Option(Box::new(final_ty.clone()));
        self.builder.set_local_type(result, opt_ty.clone());

        // Take this element when the slot is still empty, or when it beats what's
        // there. Reading the tag is how "still empty" is asked.
        let tag = self.builder.alloc_temp(MirType::U8);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tag,
            rvalue: MirRValue::EnumTag { value: MirOperand::Local(result) },
        }));
        let is_empty = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: is_empty,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Eq,
                left: MirOperand::Local(tag),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        let current = self.builder.alloc_temp(final_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: current,
            rvalue: self.payload_field(MirOperand::Local(result), &opt_ty, &final_ty),
        }));
        let beats = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: beats,
            rvalue: MirRValue::BinaryOp {
                op: if want_max {
                    crate::operand::BinOp::Gt
                } else {
                    crate::operand::BinOp::Lt
                },
                left: final_op.clone(),
                right: MirOperand::Local(current),
            },
        }));
        let take = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: take,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Or,
                left: MirOperand::Local(is_empty),
                right: MirOperand::Local(beats),
            },
        }));

        let store_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(take),
            then_block: store_block,
            else_block: setup.inc_block,
        }));

        self.builder.switch_to_block(store_block);
        self.fill_present(result, final_op);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result), opt_ty))
    }

    /// .find(|x| pred) — fused loop, return Some on first match, None otherwise.
    /// SEQ: `position(p)` — the index of the first yielded element the
    /// predicate accepts, counted over what the chain *yields*, so a `filter`
    /// in front of it doesn't leave gaps in the numbering.
    pub(super) fn lower_iter_position(
        &mut self,
        chain: &super::IterChain<'_>,
        predicate: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let opt_ty = MirType::Option(Box::new(MirType::I64));
        let result = self.builder.alloc_temp(opt_ty.clone());
        self.fill_absent(result);
        let pos = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: pos,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let setup = self.setup_iter_chain_loop_calling(chain, &[predicate])?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        // This element's own position, before the counter moves on.
        let here = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: here,
            rvalue: MirRValue::Use(MirOperand::Local(pos)),
        }));
        let next = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: next,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(pos),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: pos,
            rvalue: MirRValue::Use(MirOperand::Local(next)),
        }));

        let (pred_op, _) = self.inline_closure_body(predicate, final_op, final_ty)?;
        let found_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: pred_op,
            then_block: found_block,
            else_block: setup.inc_block,
        }));

        self.builder.switch_to_block(found_block);
        self.fill_present(result, MirOperand::Local(here));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.exit_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result), opt_ty))
    }

    /// SEQ: `reduce(f)` — `fold` seeded with the first yielded element. The
    /// answer is `T?` because an empty source has no seed.
    ///
    /// The accumulator is that `T?` itself, `none` until the first element
    /// lands, the way `Sequence.reduce` is written. A bare `T` plus a "have
    /// one" flag left the `T` unset until the first element and the flag
    /// unset altogether: the release pass gave back whatever the stack held
    /// when the seed went in, and again on the way out of an empty source
    /// (#1980).
    pub(super) fn lower_iter_reduce(
        &mut self,
        chain: &super::IterChain<'_>,
        closure: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        if let ExprKind::Closure { params, .. } = &closure.kind {
            if params.len() != 2 {
                return Err(LoweringError::InvalidConstruct(
                    "reduce's closure takes two parameters".to_string(),
                ));
            }
        }

        // The element's type is known only once the adapters are applied, so
        // the option is retyped then, as `lower_iter_extreme` does.
        let empty = self.builder.alloc_temp(MirType::Option(Box::new(MirType::I64)));
        self.fill_absent(empty);
        let acc = self.builder.alloc_temp(MirType::Option(Box::new(MirType::I64)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(MirOperand::Local(empty)),
        }));

        // A function value, `v.reduce(add)`, is lowered once before the loop
        // and called per element. Only a closure written in place used to be
        // handled, so a named one reached codegen as `Vec_reduce`.
        let setup = self.setup_iter_chain_loop_calling(chain, &[closure])?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;
        let opt_ty = MirType::Option(Box::new(final_ty.clone()));
        self.builder.set_local_type(empty, opt_ty.clone());
        self.builder.set_local_type(acc, opt_ty.clone());

        // What the closure answers, or the first element: wrapped and made
        // the accumulator in `store_block`.
        let next = self.builder.alloc_temp(final_ty.clone());
        let seed_block = self.builder.create_block();
        let combine_block = self.builder.create_block();
        let store_block = self.builder.create_block();

        let tag = self.builder.alloc_temp(MirType::U8);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tag,
            rvalue: MirRValue::EnumTag { value: MirOperand::Local(acc) },
        }));
        let is_empty = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: is_empty,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Eq,
                left: MirOperand::Local(tag),
                right: MirOperand::Constant(MirConst::Int(rask_mono::runtime_abi::RASK_TAG_ABSENT)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(is_empty),
            then_block: seed_block,
            else_block: combine_block,
        }));

        // The seed is the element where it sits, so it goes into the
        // accumulator on a way of its own: stored into the option there, it
        // is a view handed to a keeper, and the free pass gives the accumulator
        // its own copy. Joined with the closure's answer on the way into
        // `store_block`, it was half view and half owned, so nobody copied it
        // and replacing the accumulator freed the source's first element.
        self.builder.switch_to_block(seed_block);
        let seeded = self.builder.alloc_temp(opt_ty.clone());
        let seed = self.owned_item(chain, &setup, final_op.clone(), &final_ty);
        self.fill_present(seeded, seed);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(MirOperand::Local(seeded)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));

        self.builder.switch_to_block(combine_block);
        let is_niche = rask_layout::wrapper_of(&opt_ty, self.ctx.target()).is_none();
        let held = self.emit_option_payload(MirOperand::Local(acc), final_ty.clone(), is_niche);
        // A `take` element is the closure's to keep or drop, so it leaves the
        // storage first. Handed over where it sits, returning it put the one
        // value in both the accumulator and the source, and both freed it.
        let elem_taken = self.inlined_param_mode(closure, 1) == rask_ast::ty::ParamMode::Take;
        let elem_op = if elem_taken {
            self.owned_item(chain, &setup, final_op, &final_ty)
        } else {
            final_op
        };

        let ExprKind::Closure { params, body, .. } = &closure.kind else {
            let (answer, _) = self.inline_closure_call(
                closure,
                vec![
                    (ClosureArg::Value(MirOperand::Local(held)), final_ty.clone()),
                    (ClosureArg::Value(elem_op), final_ty.clone()),
                ],
            )?;
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: next,
                rvalue: MirRValue::Use(answer),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: store_block }));
            return Ok(self.finish_iter_reduce(&setup, store_block, next, acc, opt_ty));
        };
        let acc_name = &params[0].name;
        let elem_name = &params[1].name;
        let saved_acc = self.locals.remove(acc_name);
        let saved_elem = self.locals.remove(elem_name);

        let acc_param = self.builder.alloc_local(acc_name.clone(), final_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc_param,
            rvalue: MirRValue::Use(MirOperand::Local(held)),
        }));
        self.locals.insert(acc_name.clone(), (acc_param, final_ty.clone()));
        let elem_param = self.builder.alloc_local(elem_name.clone(), final_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: elem_param,
            rvalue: MirRValue::Use(elem_op),
        }));
        self.locals.insert(elem_name.clone(), (elem_param, final_ty.clone()));
        self.record_inlined_params(closure, &[acc_param, elem_param], next);

        let saved_return_target = self.inline_return_target.take();
        let saved_return_taken = self.inline_return_taken.take();
        self.inline_return_target = Some((next, store_block, None));
        let (result_op, _) = self.lower_expr(body)?;
        self.inline_return_taken.take();
        self.inline_return_target = saved_return_target;
        self.inline_return_taken = saved_return_taken;
        if self.builder.current_block_unterminated() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: next,
                rvalue: MirRValue::Use(result_op),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: store_block }));
        }

        self.locals.remove(acc_name);
        self.locals.remove(elem_name);
        if let Some(prev) = saved_acc { self.locals.insert(acc_name.clone(), prev); }
        if let Some(prev) = saved_elem { self.locals.insert(elem_name.clone(), prev); }
        Ok(self.finish_iter_reduce(&setup, store_block, next, acc, opt_ty))
    }

    /// `reduce`'s tail: wrap the combined value as the new accumulator and
    /// close the loop.
    fn finish_iter_reduce(
        &mut self,
        setup: &IterLoopSetup,
        store_block: BlockId,
        next: LocalId,
        acc: LocalId,
        opt_ty: MirType,
    ) -> TypedOperand {
        self.builder.switch_to_block(store_block);
        let wrapped = self.builder.alloc_temp(opt_ty.clone());
        self.fill_present(wrapped, MirOperand::Local(next));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(MirOperand::Local(wrapped)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        (MirOperand::Local(acc), opt_ty)
    }

    /// A chain over a vector or array made for it (`load().find(p)`,
    /// `v.take_all().to_vec()`, `[a, b].to_vec()`) owns its items: nothing
    /// else holds that storage, so a terminal that keeps an item moves it out
    /// and the storage's release frees the rest (type.sequence/SEQ47). Only
    /// through adapters that hand on the element itself; an `enumerate` pair
    /// or a `map`'s value is built around it.
    ///
    /// A function's result is its caller's (mem.borrowing/S3), a literal is a
    /// temporary that owns what was put in it, and a lookup that lends
    /// (`rows.get(i)`) answers an option, never a bare `Vec`, so a call typed
    /// `Vec` or an array is storage made for the chain.
    pub(super) fn chain_owns_items(&self, chain: &super::IterChain<'_>) -> bool {
        let made = match &chain.source.kind {
            ExprKind::Array(_) => true,
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => self.checked_type_of(chain.source).is_some_and(|t| {
                matches!(t, Type::Array { .. }) || self.ctx.lang_of(&t) == Some(rask_types::LangItem::Vec)
            }),
            _ => false,
        };
        made && chain.adapters.iter().all(|a| matches!(
                a,
                super::IterAdapter::Filter { .. }
                    | super::IterAdapter::Skip { .. }
                    | super::IterAdapter::Take { .. }
                    | super::IterAdapter::TakeWhile { .. }
                    | super::IterAdapter::SkipWhile { .. }
            ))
    }

    /// The item a keeping terminal stores: moved out of the storage when the
    /// chain owns its items, else `item` as the chain yields it.
    fn owned_item(
        &mut self,
        chain: &super::IterChain<'_>,
        setup: &IterLoopSetup,
        item: MirOperand,
        item_ty: &MirType,
    ) -> MirOperand {
        if !self.chain_owns_items(chain) {
            return item;
        }
        let ty = self.handed_over_elem(chain.source, item_ty.clone());
        MirOperand::Local(self.move_out_element(setup, setup.idx, ty))
    }

    /// Element `at` of the chain's storage, handed over: the slot is zeroed,
    /// so the storage's release frees only what nothing took. Every release
    /// reads an all-zero element as owning nothing (`rask_vec_move_out`).
    fn move_out_element(&mut self, setup: &IterLoopSetup, at: LocalId, ty: MirType) -> LocalId {
        let moved = self.builder.alloc_temp(ty);
        let Some(MirType::Array { elem, .. }) = self.builder.local_type(setup.collection) else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(moved),
                func: crate::runtime_ops::vec_move_out(),
                args: vec![MirOperand::Local(setup.collection), MirOperand::Local(at)],
            }));
            return moved;
        };
        if elem.is_plain_scalar() {
            self.read_array_element(moved, setup.collection, at, &elem);
            return moved;
        }
        // `Field_take` copies the slot out and zeroes it, so the array's
        // release skips it and the copy is the one owner.
        let size = rask_layout::size_of(elem.as_ref(), self.ctx.target());
        let offset = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: offset,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Mul,
                left: MirOperand::Local(at),
                right: MirOperand::Constant(MirConst::Int(size as i64)),
            },
        }));
        let slot = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: slot,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(setup.collection),
                right: MirOperand::Local(offset),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(moved),
            func: crate::runtime_ops::field_take(),
            args: vec![MirOperand::Local(slot), MirOperand::Constant(MirConst::Int(size as i64))],
        }));
        moved
    }

    /// A pick (`find`, `min`/`max`, `_by`, `_by_key`) over a vector held in a
    /// place, or over a vector made for the chain, fused into one loop that remembers where
    /// the winner sits (type.sequence/SEQ34).
    ///
    /// Over a held vector the answer is the element where it sits, read with
    /// `Vec_get` once the loop is done, so it is a view of the vector like
    /// `v.get(i)`. Copying each candidate into the answer is what the generic
    /// body did, and for a vector of vectors that meant a clone per winner the
    /// program never wrote. Over `take_all()` the chain owns its items, so the
    /// winner moves out of the vector and the rest go with it.
    ///
    /// `None` when the chain isn't one of these: a `map` makes the items, so
    /// keeping one is the generic body's move.
    pub(super) fn lower_iter_pick(
        &mut self,
        call: &Expr,
        chain: &super::IterChain<'_>,
        method: &str,
        args: &[rask_ast::expr::CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // How the winner is chosen, and whether the larger one wins.
        enum Rank { Find, Plain, By, ByKey }
        let (rank, want_max) = match method {
            "find" => (Rank::Find, false),
            "min" => (Rank::Plain, false),
            "max" => (Rank::Plain, true),
            "min_by" => (Rank::By, false),
            "max_by" => (Rank::By, true),
            "min_by_key" => (Rank::ByKey, false),
            "max_by_key" => (Rank::ByKey, true),
            _ => return Ok(None),
        };
        let arity = if matches!(rank, Rank::Plain) { 0 } else { 1 };
        if args.len() != arity {
            return Ok(None);
        }
        let enumerates = chain.adapters.iter().filter(|a| matches!(a, super::IterAdapter::Enumerate)).count();
        if enumerates > 1 || chain.adapters.iter().any(|a| matches!(a, super::IterAdapter::Map { .. })) {
            return Ok(None);
        }
        let takes = self.chain_owns_items(chain);
        let held = matches!(chain.source.kind, ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. });
        let on_vec = self.checked_type_of(chain.source).is_some_and(|t| {
            matches!(t, Type::Array { .. }) || self.ctx.lang_of(&t) == Some(rask_types::LangItem::Vec)
        });
        if !on_vec || !(held || takes) {
            return Ok(None);
        }
        let f = args.first().map(|a| &a.expr);

        let found = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: found,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(-1))),
        }));
        let found_pos = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: found_pos,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        // The winner's key, for `_by_key`: `none` until the first take, so
        // replacing it never releases a key nobody computed. Typed, and set
        // to `none` here before the loop, once the key is lowered.
        let best_key = self.builder.alloc_temp(MirType::I64);
        let before_loop = self.builder.current_block();

        let fns: Vec<&Expr> = f.into_iter().collect();
        let setup = self.setup_iter_chain_loop_calling(chain, &fns)?;
        let (item_op, item_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        let take_block = self.builder.create_block();
        match rank {
            Rank::Find => {
                let (pred, _) = self.inline_closure_body(f.unwrap(), item_op.clone(), item_ty.clone())?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: pred,
                    then_block: take_block,
                    else_block: setup.inc_block,
                }));
            }
            _ => {
                let key = if matches!(rank, Rank::ByKey) {
                    let (k, k_ty) = self.inline_closure_body(f.unwrap(), item_op.clone(), item_ty.clone())?;
                    let k_local = self.builder.alloc_temp(k_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: k_local,
                        rvalue: MirRValue::Use(k),
                    }));
                    self.builder.set_local_type(best_key, MirType::Option(Box::new(k_ty.clone())));
                    let here = self.builder.current_block();
                    self.builder.switch_to_block(before_loop);
                    self.fill_absent(best_key);
                    self.builder.switch_to_block(here);
                    Some((k_local, k_ty))
                } else {
                    None
                };
                // `min`/`max` answer `T?`; a key is what the closure's body gives.
                let item_checked = self.checked_type_of(call).and_then(|t| t.as_option().cloned());
                let key_checked = match f.map(|f| &f.kind) {
                    Some(ExprKind::Closure { body, .. }) => self.checked_type_of(body),
                    _ => None,
                };
                let first = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: first,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Lt,
                        left: MirOperand::Local(found),
                        right: MirOperand::Constant(MirConst::Int(0)),
                    },
                }));
                let compare_block = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(first),
                    then_block: take_block,
                    else_block: compare_block,
                }));
                self.builder.switch_to_block(compare_block);
                let beats = match &key {
                    // Ties keep the first item seen, so the test is strict.
                    Some((k, k_ty)) => {
                        let opt_ty = MirType::Option(Box::new(k_ty.clone()));
                        let best = self.builder.alloc_temp(k_ty.clone());
                        let rvalue = if rask_layout::wrapper_of(&opt_ty, self.ctx.target()).is_none() {
                            MirRValue::Use(MirOperand::Local(best_key))
                        } else {
                            self.payload_field(MirOperand::Local(best_key), &opt_ty, k_ty)
                        };
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: best, rvalue }));
                        if want_max {
                            self.emit_ordered_less(k_ty, key_checked.as_ref(), MirOperand::Local(best), MirOperand::Local(*k))
                        } else {
                            self.emit_ordered_less(k_ty, key_checked.as_ref(), MirOperand::Local(*k), MirOperand::Local(best))
                        }
                    }
                    None => {
                        let best = self.pick_winner(&setup, found, found_pos, enumerates > 0);
                        if matches!(rank, Rank::By) {
                            let (ord, _) = self.inline_closure_call(
                                f.unwrap(),
                                vec![
                                    (ClosureArg::Value(item_op.clone()), item_ty.clone()),
                                    (ClosureArg::Value(best), item_ty.clone()),
                                ],
                            )?;
                            let tag = self.emit_ordering_tag_i64(ord);
                            let beats = self.builder.alloc_temp(MirType::Bool);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: beats,
                                rvalue: MirRValue::BinaryOp {
                                    op: crate::operand::BinOp::Eq,
                                    left: MirOperand::Local(tag),
                                    // Less 0, Greater 2.
                                    right: MirOperand::Constant(MirConst::Int(if want_max { 2 } else { 0 })),
                                },
                            }));
                            beats
                        } else if want_max {
                            self.emit_ordered_less(&item_ty, item_checked.as_ref(), best, item_op.clone())
                        } else {
                            self.emit_ordered_less(&item_ty, item_checked.as_ref(), item_op.clone(), best)
                        }
                    }
                };
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(beats),
                    then_block: take_block,
                    else_block: setup.inc_block,
                }));
                if let Some((k, _)) = key {
                    // The key goes with the winner.
                    self.builder.switch_to_block(take_block);
                    self.fill_present(best_key, MirOperand::Local(k));
                    let rest = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: rest }));
                    return self.finish_pick(call, chain, &setup, rest, found, found_pos, enumerates > 0, takes, false).map(Some);
                }
            }
        }
        self.finish_pick(call, chain, &setup, take_block, found, found_pos, enumerates > 0, takes, matches!(rank, Rank::Find))
            .map(Some)
    }

    /// The take block of a pick, the loop's end, and the answer.
    #[allow(clippy::too_many_arguments)]
    fn finish_pick(
        &mut self,
        call: &Expr,
        chain: &super::IterChain<'_>,
        setup: &IterLoopSetup,
        take_block: BlockId,
        found: LocalId,
        found_pos: LocalId,
        enumerated: bool,
        takes: bool,
        first_wins: bool,
    ) -> Result<TypedOperand, LoweringError> {
        self.builder.switch_to_block(take_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: found,
            rvalue: MirRValue::Use(MirOperand::Local(setup.idx)),
        }));
        // The number the one `enumerate` gave this element: it has counted
        // it already, so one less than it holds now.
        if let Some(&counter) = setup.numbering.values().next() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: found_pos,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Sub,
                    left: MirOperand::Local(counter),
                    right: MirOperand::Constant(MirConst::Int(1)),
                },
            }));
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: if first_wins { setup.exit_block } else { setup.inc_block },
        }));
        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);

        let on_array = matches!(self.builder.local_type(setup.collection), Some(MirType::Array { .. }));
        if !takes && !enumerated && !on_array {
            // `Vec_get` answers `none` for -1.
            let opt_ty = match self.ctx.lookup_raw_type(call.id) {
                Some(t) => self.ctx.type_to_mir(&t),
                None => MirType::Option(Box::new(setup.elem_ty.clone())),
            };
            let answer = self.builder.alloc_temp(opt_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(answer),
                func: FunctionRef::like("Vec_get", "Vec_get"),
                args: vec![MirOperand::Local(setup.collection), MirOperand::Local(found)],
            }));
            return Ok((MirOperand::Local(answer), opt_ty));
        }

        let payload_ty = if takes {
            self.handed_over_elem(chain.source, setup.elem_ty.clone())
        } else if enumerated {
            MirType::Tuple(vec![MirType::I64, setup.elem_ty.borrowed()])
        } else {
            setup.elem_ty.borrowed()
        };
        let opt_ty = MirType::Option(Box::new(payload_ty.clone()));
        let answer = self.builder.alloc_temp(opt_ty.clone());
        let none_block = self.builder.create_block();
        let some_block = self.builder.create_block();
        let done_block = self.builder.create_block();
        let missing = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: missing,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(found),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(missing),
            then_block: none_block,
            else_block: some_block,
        }));
        self.builder.switch_to_block(none_block);
        self.fill_absent(answer);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));
        self.builder.switch_to_block(some_block);
        let value = if takes {
            MirOperand::Local(self.move_out_element(setup, found, payload_ty))
        } else {
            self.pick_winner(setup, found, found_pos, enumerated)
        };
        self.fill_present(answer, value);
        if !takes {
            self.builder.note_lent_answer(answer);
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));
        self.builder.switch_to_block(done_block);
        Ok((MirOperand::Local(answer), opt_ty))
    }

    /// The pick's current winner where it sits, as the chain yields it: the
    /// element, or the `enumerate` pair around it.
    fn pick_winner(&mut self, setup: &IterLoopSetup, found: LocalId, found_pos: LocalId, enumerated: bool) -> MirOperand {
        let elem = self.builder.alloc_temp(setup.elem_ty.clone());
        match self.builder.local_type(setup.collection) {
            Some(MirType::Array { elem: of, .. }) => {
                self.read_array_element(elem, setup.collection, found, &of);
            }
            _ => self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(elem),
                func: crate::runtime_ops::vec_index(),
                args: vec![MirOperand::Local(setup.collection), MirOperand::Local(found)],
            })),
        }
        if !enumerated {
            return MirOperand::Local(elem);
        }
        let word = rask_layout::size_of(&MirType::I64, self.ctx.target());
        let pair = self.builder.alloc_temp(MirType::Tuple(vec![MirType::I64, setup.elem_ty.borrowed()]));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: pair }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: pair,
            offset: 0,
            value: MirOperand::Local(found_pos),
            store_size: word,
            field: None,
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: pair,
            offset: word,
            value: MirOperand::Local(elem),
            store_size: self.aggregate_size(&setup.elem_ty),
            field: None,
        }));
        MirOperand::Local(pair)
    }

    /// `left < right` in the type's own order: a string through `string_lt`,
    /// a struct or enum through its `compare` when it has one, anything else
    /// through `<`, which codegen orders field by field for an aggregate.
    ///
    /// `checked` is the values' checked type when known: a newtype over a
    /// string or a number is a `Buffer` or an `I64` here, and only the
    /// checked type says it writes its own `compare` (#3194).
    pub(super) fn emit_ordered_less(&mut self, ty: &MirType, checked: Option<&Type>, left: MirOperand, right: MirOperand) -> LocalId {
        let less = self.builder.alloc_temp(MirType::Bool);
        let own = checked.and_then(|t| self.own_method(t, "compare"));
        if own.is_none() && matches!(ty, MirType::Buffer) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(less),
                func: FunctionRef::borrowing("rask_string_lt"),
                args: vec![left, right],
            }));
            return less;
        }
        let compare = own
            .or_else(|| self.ctx.declared_type(ty).and_then(|t| self.ctx.method_on(&t, "compare")))
            .and_then(|c| self.signature(&c).map(|s| (c.clone(), s.ret_ty.clone())));
        if let Some((callee, ret)) = compare {
            let ord = self.builder.alloc_temp(ret);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(ord),
                func: self.ctx.call_ref(callee),
                args: vec![left, right],
            }));
            let tag = self.emit_ordering_tag_i64(MirOperand::Local(ord));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: less,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Eq,
                    left: MirOperand::Local(tag),
                    right: MirOperand::Constant(MirConst::Int(0)),
                },
            }));
            return less;
        }
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: less,
            rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::Lt, left, right },
        }));
        less
    }

    pub(super) fn lower_iter_find(
        &mut self,
        chain: &super::IterChain<'_>,
        predicate: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        // `none` until a match; the payload type is the element's after
        // adapters, known once they're applied.
        let result = self.builder.alloc_temp(MirType::Option(Box::new(MirType::I64)));
        self.fill_absent(result);

        let setup = self.setup_iter_chain_loop_calling(chain, &[predicate])?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;
        let opt_ty = MirType::Option(Box::new(final_ty.clone()));
        self.builder.set_local_type(result, opt_ty.clone());

        let (pred_op, _) = self.inline_closure_body(predicate, final_op.clone(), final_ty)?;
        let found_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: pred_op,
            then_block: found_block,
            else_block: setup.inc_block,
        }));

        self.builder.switch_to_block(found_block);
        self.fill_present(result, final_op);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.exit_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result), opt_ty))
    }

    /// `v.zip(other)` — pairs elements at matching indices, stopping at the
    /// shorter side.
    ///
    /// `other`'s element type (U) never surfaces on the MIR side of a Vec —
    /// it's opaque there — so it's read off the checker's type for the
    /// `other` argument. Before this, nothing tied the checker's
    /// own `U` to anything either, so the mangled name carried an unresolved
    /// type parameter and the pair's second slot got the wrong width (#887).
    ///
    /// `pair` is the checker's element type, for the result to describe its
    /// pairs by. Each side is read out of its vector and stored into the
    /// pair, which takes a reference of its own, so the pairs are the
    /// result's to release.
    pub(super) fn lower_iter_zip(
        &mut self,
        chain: &super::IterChain<'_>,
        other: &Expr,
        pair: Option<MirType>,
    ) -> Result<TypedOperand, LoweringError> {
        let other_elem_ty = self.collection_elem_of_expr(other)
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/iterators:zip_elem"));

        let (other_op, other_ty) = self.lower_expr(other)?;
        let other_vec = self.builder.alloc_temp(other_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: other_vec,
            rvalue: MirRValue::Use(other_op),
        }));
        let other_len = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(other_len),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![MirOperand::Local(other_vec)],
        }));

        let result_vec = self.builder.alloc_temp(MirType::Container(crate::types::ContainerKind::Vec));
        // The pair's size isn't known until the self side's adapters (if any)
        // have been lowered — same reasoning as `lower_iter_collect`'s
        // deferred `Vec_new` size.
        let vec_new_pos = self.builder.next_stmt_pos();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(result_vec),
            func: FunctionRef::native("Vec_new".to_string()),
            args: vec![],
        }));

        // Counts pairs actually produced so far, separately from `setup.idx`
        // (which walks self's *underlying array*, before `skip`/`filter` have
        // any say). Indexing `other` by `setup.idx` instead of this paired a
        // self element with the wrong slot of `other` the moment either
        // adapter was in the chain: `skip(2)` starts `setup.idx` at 2 while
        // the first produced pair still wants `other[0]`, and `filter` moves
        // `setup.idx` once per source slot even on the slots it drops.
        let pair_idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: pair_idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let setup = self.setup_iter_chain_loop(chain)?;
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        // `zip` stops at the shorter Vec. Filter may have skipped straight to
        // `inc_block` above without reaching here, so this only runs for a
        // self element that survived adapters and is about to be paired.
        let past_other = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: past_other,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Ge,
                left: MirOperand::Local(pair_idx),
                right: MirOperand::Local(other_len),
            },
        }));
        let continue_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(past_other),
            then_block: setup.exit_block,
            else_block: continue_block,
        }));
        self.builder.switch_to_block(continue_block);

        let other_elem = self.builder.alloc_temp(other_elem_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(other_elem),
            func: crate::runtime_ops::vec_index(),
            args: vec![MirOperand::Local(other_vec), MirOperand::Local(pair_idx)],
        }));

        // Each half at the width the checker's pair type gives it, so the
        // tuple's layout is the one the vector is described with.
        let (first_ty, second_ty) = match &pair {
            Some(MirType::Tuple(parts)) if parts.len() == 2 => (parts[0].clone(), parts[1].clone()),
            _ => (final_ty, other_elem_ty),
        };
        let first = self.as_slot_value(final_op, &first_ty);
        let second = self.as_slot_value(MirOperand::Local(other_elem), &second_ty);
        let (pair_op, pair_ty) = self.build_pair_tuple((first, first_ty), (second, second_ty));
        let (ctor, args) = self.internal_ctor("Vec_new", &[pair_ty.clone()], None)?;
        self.builder.set_call(vec_new_pos.0, vec_new_pos.1, "Vec_new", &ctor.callee, args);
        self.collected_elem_types.insert(result_vec, pair_ty);

        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("Vec_push".to_string()),
            args: vec![MirOperand::Local(result_vec), pair_op],
        }));
        let pair_idx_next = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: pair_idx_next,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(pair_idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: pair_idx,
            rvalue: MirRValue::Use(MirOperand::Local(pair_idx_next)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: setup.inc_block }));

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        Ok((MirOperand::Local(result_vec), MirType::Container(crate::types::ContainerKind::Vec)))
    }

    /// Packs two already-typed values into a tuple local at natural offsets —
    /// the same layout rule `(a, b)` uses as a literal in `lower/expr.rs`,
    /// without that path's coercion (both operands already carry their final,
    /// resolved element type here, so there's nothing to widen).
    fn build_pair_tuple(
        &mut self,
        first: (MirOperand, MirType),
        second: (MirOperand, MirType),
    ) -> (MirOperand, MirType) {
        let tuple_ty = MirType::Tuple(vec![first.1.clone(), second.1.clone()]);
        let result_local = self.builder.alloc_temp(tuple_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result_local }));
        let offsets = rask_layout::tuple_offsets(&[first.1.clone(), second.1.clone()], self.ctx.target());
        for ((op, ty), offset) in [first, second].into_iter().zip(offsets) {
            let elem_size = rask_layout::size_of(&ty, self.ctx.target());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: result_local,
                offset,
                value: op,
                store_size: elem_size,
                field: None,
            }));
        }
        (MirOperand::Local(result_local), tuple_ty)
    }

    /// `key_j < min_key`, choosing how by the key's MIR type.
    ///
    /// A raw `BinOp::Lt` already does the right thing for numbers (Cranelift
    /// icmp/fcmp) and for structs/enums/tuples/arrays (codegen's own
    /// field-by-field ordering, `is_structural_ord_type`) — but `String` isn't
    /// in that structural set, so a bare `Lt` on two strings compares their
    /// 16-byte representation as if it were a number, the same bug
    /// `rask_vec_sort` needed `rask_vec_sort_str` to avoid. `string_lt` is the
    /// runtime's own lexicographic compare, so route there instead.
    fn emit_key_less(&mut self, key_ty: &MirType, left: LocalId, right: LocalId) -> LocalId {
        let less = self.builder.alloc_temp(MirType::Bool);
        if matches!(key_ty, MirType::Buffer) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(less),
                func: FunctionRef::borrowing("rask_string_lt"),
                args: vec![MirOperand::Local(left), MirOperand::Local(right)],
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: less,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Lt,
                    left: MirOperand::Local(left),
                    right: MirOperand::Local(right),
                },
            }));
        }
        less
    }

    /// A standalone three-way comparison over two keys, as a closure block.
    ///
    /// The runtime's sorts take the comparison as a closure — a code pointer
    /// plus an environment — and answer in `Ordering` tags, which its adapter
    /// turns into a sign by subtracting one. So: Less 0, Equal 1, Greater 2,
    /// built from two `<` tests, because `<` is the one comparison that works
    /// for every key type (numbers through Cranelift, aggregates through
    /// codegen's field-by-field ordering, strings through `string_lt`).
    ///
    /// No captures — the keys arrive as arguments — so the environment is empty
    /// and there is nothing for the caller to free.
    fn emit_key_comparator(&mut self, key_ty: &MirType) -> MirOperand {
        let wrapper_name = format!("{}__keycmp_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;

        let wrapper_id = self.ctx.fresh_func();
        let mut wb = crate::BlockBuilder::new(wrapper_id, wrapper_name, MirType::I64);
        wb.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);
        let a = wb.add_param("__a".to_string(), key_ty.clone(), rask_ast::ty::ParamMode::Borrow);
        let b = wb.add_param("__b".to_string(), key_ty.clone(), rask_ast::ty::ParamMode::Borrow);

        let saved = std::mem::replace(&mut self.builder, wb);

        let check_greater = self.builder.create_block();
        let ret_less = self.builder.create_block();
        let ret_greater = self.builder.create_block();
        let ret_equal = self.builder.create_block();

        let a_lt_b = self.emit_key_less(key_ty, a, b);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(a_lt_b),
            then_block: ret_less,
            else_block: check_greater,
        }));

        self.builder.switch_to_block(check_greater);
        let b_lt_a = self.emit_key_less(key_ty, b, a);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(b_lt_a),
            then_block: ret_greater,
            else_block: ret_equal,
        }));

        for (block, tag) in [(ret_less, 0), (ret_equal, 1), (ret_greater, 2)] {
            self.builder.switch_to_block(block);
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
                value: Some(MirOperand::Constant(MirConst::Int(tag))),
            }));
        }

        // No trailing `terminate` here: every block above ends in its own
        // return, and terminating again would land on whichever block is
        // current — it overwrote `return Greater` with `return Equal`, so a
        // comparator that could say "less" and "equal" but never "greater"
        // sorted 200 elements into 78 out-of-order pairs.
        let wb = std::mem::replace(&mut self.builder, saved);
        self.synthesized_functions.push(wb.finish());

        let block = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCreate {
            dst: block,
            func: wrapper_id,
            captures: Vec::new(),
            heap: false,
            task_bound: false,
            clone: None,
        }));
        MirOperand::Local(block)
    }

    /// `v.sort_by_key(f)` — in place, and stable (SO1). Two elements whose keys
    /// tie can differ in every other field, so their order is observable — the
    /// argument that lets `sort` use the platform sort doesn't reach here.
    ///
    /// Extracts each element's key once into a parallel `keys` Vec, then
    /// selection-sorts on `keys`, swapping the same pair in both `vec` and
    /// `keys` whenever a new minimum is found — so the closure runs exactly
    /// once per element and the sort itself only ever compares already-
    /// computed keys.
    pub(super) fn lower_iter_sort_by_key(
        &mut self,
        object: &Expr,
        closure: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let (obj_op, obj_ty) = self.lower_expr(object)?;
        let vec_local = self.builder.alloc_temp(obj_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: vec_local,
            rvalue: MirRValue::Use(obj_op),
        }));
        let elem_ty = self.collection_elem_of_expr(object)
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/iterators:sort_by_key_elem"));

        let n = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(n),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![MirOperand::Local(vec_local)],
        }));

        // keys[i] = f(vec[i]), extracted once up front.
        let keys = self.builder.alloc_temp(MirType::I64);
        let keys_new_pos = self.builder.next_stmt_pos();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(keys),
            func: FunctionRef::native("Vec_new".to_string()),
            args: vec![],
        }));

        let ex_idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: ex_idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        let ex_check = self.builder.create_block();
        let ex_body = self.builder.create_block();
        let ex_inc = self.builder.create_block();
        let ex_done = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: ex_check }));

        self.builder.switch_to_block(ex_check);
        let ex_cond = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: ex_cond,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(ex_idx),
                right: MirOperand::Local(n),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(ex_cond),
            then_block: ex_body,
            else_block: ex_done,
        }));

        self.builder.switch_to_block(ex_body);
        let elem = self.builder.alloc_temp(elem_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(elem),
            func: crate::runtime_ops::vec_index(),
            args: vec![MirOperand::Local(vec_local), MirOperand::Local(ex_idx)],
        }));
        let (key_op, key_ty) = self.inline_closure_body(closure, MirOperand::Local(elem), elem_ty)?;
        let key_op = self.as_slot_value(key_op, &key_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("Vec_push".to_string()),
            args: vec![MirOperand::Local(keys), key_op],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: ex_inc }));

        self.builder.switch_to_block(ex_inc);
        let ex_next = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: ex_next,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(ex_idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: ex_idx,
            rvalue: MirRValue::Use(MirOperand::Local(ex_next)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: ex_check }));

        self.builder.switch_to_block(ex_done);
        // The keys vector owns its keys: each is the closure's result, a new
        // reference or a new value, and freeing the vector releases them.
        let (ctor, args) = self.internal_ctor("Vec_new", &[key_ty.clone()], None)?;
        self.builder.set_call(keys_new_pos.0, keys_new_pos.1, "Vec_new", &ctor.callee, args);

        // The sort itself is the runtime's merge sort, over the keys.
        //
        // This used to be an insertion sort emitted right here — correct and
        // stable and O(n²), which on a large Vec is dramatically slower than
        // `sort_by` over the same data. The reason was that the runtime's sorts
        // need the comparison as something callable from C, and the key
        // comparison is generated MIR: that is what lets an arbitrary key type
        // work, since a struct, enum or tuple key goes through codegen's own
        // field-by-field ordering and a string key routes to `string_lt`.
        //
        // So the comparison becomes a standalone function and its address goes
        // over as a closure block, the same shape `sort_by` already takes
        // (#942). The runtime sorts an index permutation and moves the elements
        // once; stability comes from the merge sort plus indices that start in
        // order, which is what `sort_by_key` has to guarantee because the
        // interpreter's Rust sort does.
        let cmp = self.emit_key_comparator(&key_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::like("rask_vec_sort_by_keys", "Vec_sort_by"),
            args: vec![
                MirOperand::Local(vec_local),
                MirOperand::Local(keys),
                cmp,
                Self::sort_pass(&key_ty),
            ],
        }));

        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::releasing("rask_vec_free"),
            args: vec![MirOperand::Local(keys)],
        }));

        Ok((MirOperand::Constant(MirConst::Int(0)), MirType::Void))
    }
}

/// What an inlined closure's parameter is bound to.
pub(super) enum ClosureArg {
    Value(MirOperand),
    /// The element `collection[at]` where it sits (`modify`).
    InPlace { collection: MirOperand, at: MirOperand, map: bool },
}
