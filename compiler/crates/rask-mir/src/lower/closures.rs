// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Closure and task block lowering.

use rask_ast::ty::TypeExpr;
use super::{FreeVar, LoweringError, MirLowerer, TypedOperand};
use rask_ast::NodeId;
use crate::{
    BlockBuilder, FunctionRef, LocalId, MirOperand,
    MirRValue, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind, MirType,
};
use rask_ast::{
    expr::Expr,
    stmt::Stmt,
};

impl<'a> MirLowerer<'a> {
    /// A named function used as a value (`apply(double, 21)`, or the handler
    /// `http.serve` takes). Callers invoke it through
    /// `closure_call`, which passes an environment pointer first, but a
    /// top-level function has no such parameter — so wrap it in one that does
    /// and hand back a closure with an empty environment.
    ///
    /// Without this, lowering treated the bare name as a variable lookup and
    /// gave up: the flagship's `http.serve("0.0.0.0:8080", handle)`
    /// failed native compilation with "unresolved variable `handle`" while the
    /// interpreter ran it.
    ///
    /// Returns `None` if the name isn't a known function, so the caller can
    /// report its own unresolved-variable error.
    /// A function's name used as a value (`handle`, `make<i32>`,
    /// `fs.exists`): a closure over a wrapper that calls it. A native module
    /// function (`time.sleep`) has no declaration of its own here, so the
    /// wrapper takes its parameters from the type the checker gave the name.
    pub(super) fn lower_named_fn_value(&mut self, expr: &Expr) -> Option<TypedOperand> {
        let modes = self.param_modes_of(expr);
        if let Some(copy) = self.ctx.function_value(expr.id) {
            return self.lower_fn_as_value(copy, modes);
        }
        let native = self.ctx.native_function_value(expr.id)?;
        let fn_ty = self.ctx.lookup_raw_type(expr.id)?.into_owned();
        let rask_types::Type::Fn { params, ret } = fn_ty else { return None };
        let mut sig = super::FuncSig::returning(self.ctx.type_to_mir(&ret));
        sig.param_tys = params.into_iter().map(|p| Some(p.ty)).collect();
        self.wrap_fn_value(crate::Callee::Native(native), sig, modes)
    }

    /// `Shape.Circle` named without a call: a function that builds the
    /// variant from its arguments, handed back as a closure the way a named
    /// function is. `None` unless the checker typed the path as a function
    /// returning an enum with that variant.
    pub(super) fn lower_variant_fn_value(&mut self, expr: &Expr, variant: &str) -> Option<TypedOperand> {
        let rask_types::Type::Fn { params, ret } = self.ctx.lookup_raw_type(expr.id)?.into_owned() else {
            return None;
        };
        let (idx, layout) = self.ctx.enum_of(&ret)?;
        let enum_ty = MirType::Enum(crate::types::EnumLayoutId::new(idx, layout.size, layout.align));
        let v = layout.variants.iter().find(|v| v.name == variant)?;
        let (tag, tag_offset, tag_bytes) = (v.tag as i64, layout.tag_offset, layout.tag_bytes());
        let (payload_offset, fields) = (v.payload_offset, v.fields.clone());

        let wrapper_name = format!("{}__variant_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;
        let wrapper_id = self.ctx.fresh_func();
        let mut wb = BlockBuilder::new(wrapper_id, wrapper_name, enum_ty.clone());
        wb.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);
        let args: Vec<(MirOperand, MirType)> = params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let ty = self.ctx.type_to_mir(&p.ty);
                (MirOperand::Local(wb.add_param(format!("__a{}", i), ty.clone(), p.mode)), ty)
            })
            .collect();
        let saved = std::mem::replace(&mut self.builder, wb);
        let result = self.fresh_aggregate(enum_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: result,
            offset: tag_offset,
            value: MirOperand::Constant(crate::MirConst::Int(tag)),
            store_size: tag_bytes,
            field: None,
        }));
        for (i, (val, ty)) in args.into_iter().enumerate() {
            self.store_variant_operand(result, payload_offset, &fields, i, val, &ty);
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Local(result)),
        }));
        let wb = std::mem::replace(&mut self.builder, saved);
        self.synthesized_functions.push(wb.finish());

        let closure = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCreate {
            dst: closure,
            func: wrapper_id,
            captures: Vec::new(),
            heap: false,
            task_bound: false,
            clone: None,
        }));
        Some((MirOperand::Local(closure), MirType::Ptr))
    }

    pub(super) fn lower_fn_as_value(
        &mut self,
        callee: crate::Callee,
        modes: Vec<rask_ast::ty::ParamMode>,
    ) -> Option<TypedOperand> {
        let sig = self.signature(&callee)?.clone();
        self.wrap_fn_value(callee, sig, modes)
    }

    /// The closure `lower_fn_as_value` hands back, calling `callee` with `sig`.
    fn wrap_fn_value(
        &mut self,
        callee: crate::Callee,
        sig: super::FuncSig,
        modes: Vec<rask_ast::ty::ParamMode>,
    ) -> Option<TypedOperand> {
        let ret_ty = sig.ret_ty.clone();
        let param_tys = sig.param_tys.clone();

        // Named per use site, the way closure bodies are. A single global
        // `<name>__fnval` looks tidier but the dedup that would need is
        // per-lowerer, so passing the same function from two places emitted
        // the wrapper twice and Cranelift rejected the duplicate definition.
        let wrapper_name = format!("{}__fnval_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;
        let wrapper_id = self.ctx.fresh_func();
        // A closure returning `Ordering` answers with its tag, which is what a
        // closure written in place does (#729); calls through a closure value
        // turn it back. A function value has to agree, or `sort_by(cmp)` reads
        // the address of an `Ordering` as the answer (#1782).
        let returns_ordering = self.is_ordering_ty(&ret_ty);
        {
            let wrapper_ret = if returns_ordering { MirType::I64 } else { ret_ty.clone() };
            let mut wb = BlockBuilder::new(wrapper_id, wrapper_name, wrapper_ret);
            wb.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);

            let mut args = Vec::new();
            for (i, ty_str) in param_tys.iter().enumerate() {
                // A scalar `mutate` parameter arrives as the caller's address
                // and goes on to the function as one.
                let ty = if sig.scalar_mutate_params.get(i).is_some_and(Option::is_some) {
                    MirType::Ptr
                } else {
                    ty_str
                        .as_ref()
                        .map(|t| self.ctx.type_to_mir(t))
                        .unwrap_or_else(|| crate::fallback::unknown_type("lower/closures:fnval_param"))
                };
                let id = wb.add_param(format!("__a{}", i), ty, modes.get(i).copied().unwrap_or(rask_ast::ty::ParamMode::Borrow));
                args.push(MirOperand::Local(id));
            }

            let call_dst = if ret_ty == MirType::Void {
                None
            } else {
                Some(wb.alloc_temp(ret_ty.clone()))
            };
            wb.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: call_dst,
                func: self.ctx.call_ref(callee),
                args,
            }));
            let value = match call_dst {
                Some(answer) if returns_ordering => {
                    let saved = std::mem::replace(&mut self.builder, wb);
                    let tag = self.emit_ordering_tag_i64(MirOperand::Local(answer));
                    wb = std::mem::replace(&mut self.builder, saved);
                    Some(MirOperand::Local(tag))
                }
                other => other.map(MirOperand::Local),
            };
            wb.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value }));

            self.synthesized_functions.push(wb.finish());
        }

        let result_local = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCreate {
            dst: result_local,
            func: wrapper_id,
            captures: Vec::new(),
            heap: false,
            task_bound: false,
            clone: None,
        }));
        Some((MirOperand::Local(result_local), MirType::Ptr))
    }

    /// Wrap a type's `compare` into a comparator closure for `sort_by`.
    ///
    /// `sort()` is defined as `T: Comparable` (std.collections/SO3), so an
    /// element type that has a `compare` has to be sorted by it. This is the
    /// bridge: the sort runtime takes a closure, `compare` is a plain function,
    /// and the two disagree about the answer's shape — `compare` produces an
    /// `Ordering` while the C comparator ABI reads an integer. Same conversion
    /// the closure path does, for the same reason.
    ///
    /// Returns `None` when the type has no `compare`, or has one that doesn't
    /// answer with an `Ordering`, leaving the caller on the byte-comparing
    /// default. Bailing out sorts by the wrong key; guessing at an unknown
    /// return shape reads a tag out of whatever it is, which crashes.
    pub(super) fn lower_compare_as_comparator(&mut self, callee: crate::Callee) -> Option<TypedOperand> {
        let sig = self.signature(&callee)?;
        let param_tys = sig.param_tys.clone();
        let ret_ty = sig.ret_ty.clone();
        if param_tys.len() != 2 || !self.is_ordering_ty(&ret_ty) {
            return None;
        }

        let wrapper_name = format!("{}__cmpval_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;
        let wrapper_id = self.ctx.fresh_func();
        {
            let mut wb = BlockBuilder::new(wrapper_id, wrapper_name, MirType::I64);
            wb.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);

            let mut args = Vec::new();
            for (i, ty_str) in param_tys.iter().enumerate() {
                let ty = ty_str
                    .as_ref()
                    .map(|t| self.ctx.type_to_mir(t))
                    .unwrap_or_else(|| crate::fallback::unknown_type("lower/closures:cmp_param"));
                let id = wb.add_param(format!("__c{}", i), ty, rask_ast::ty::ParamMode::Borrow);
                args.push(MirOperand::Local(id));
            }

            let result = wb.alloc_temp(ret_ty.clone());
            wb.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(result),
                func: self.ctx.call_ref(callee),
                args,
            }));

            // `compare` answers with an `Ordering`; the C comparator ABI reads
            // an integer. Hand over the tag — Less 0, Equal 1, Greater 2 — and
            // the adapter's `tag - 1` turns it back into a sign.
            let saved = std::mem::replace(&mut self.builder, wb);
            let normalized = self.emit_ordering_tag_i64(MirOperand::Local(result));
            let mut wb = std::mem::replace(&mut self.builder, saved);
            wb.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
                value: Some(MirOperand::Local(normalized)),
            }));

            self.synthesized_functions.push(wb.finish());
        }

        let result_local = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCreate {
            dst: result_local,
            func: wrapper_id,
            captures: Vec::new(),
            heap: false,
            task_bound: false,
            clone: None,
        }));
        Some((MirOperand::Local(result_local), MirType::Ptr))
    }

    /// The `hash` and `eq` a map built at `node` calls on its keys, as the two
    /// function addresses the keyed constructor takes — `None` when the key's
    /// bytes are its identity and the runtime hashes it itself.
    ///
    /// Monomorphization chose the functions and queued them (#1391); this only
    /// adapts them to the runtime's callback shape. The runtime hands a key's
    /// *address* and its size, and wants `int` back from `eq`. A struct, enum,
    /// tuple, string or wrapper is passed by address anyway, so its address is the
    /// argument; a `Vec` key is a handle, loaded out of the slot.
    pub(super) fn map_key_fn_addrs(
        &mut self,
        node: NodeId,
        key_ty: &MirType,
    ) -> Option<(MirOperand, MirOperand)> {
        let fns = self.ctx.map_key_fns.get(&node)?.clone();
        let hash = self.key_callback(fns.hash, key_ty, false);
        let eq = self.key_callback(fns.eq, key_ty, true);
        let addr = |this: &mut Self, id: crate::FuncId| {
            let local = this.builder.alloc_temp(MirType::I64);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: local,
                rvalue: MirRValue::FuncAddr(crate::Callee::Func(id)),
            }));
            MirOperand::Local(local)
        };
        Some((addr(self, hash), addr(self, eq)))
    }

    /// `uint64_t (*)(const void *key, int64_t size)` around `target(key)`, or
    /// `int (*)(const void *a, const void *b, int64_t size)` around
    /// `target(a, b)` when `is_eq`.
    fn key_callback(&mut self, target: crate::FuncId, key_ty: &MirType, is_eq: bool) -> crate::FuncId {
        let name = format!(
            "{}__key_{}_{}",
            self.parent_name,
            if is_eq { "eq" } else { "hash" },
            self.closure_counter
        );
        self.closure_counter += 1;
        // Everything codegen passes by address: the slot holds the value, so
        // the slot's address is the argument. A private list here left out
        // `string`, so a newtype over one with its own `eq` read the string's
        // inline bytes as a pointer.
        let by_address = key_ty.passed_by_address();
        let ret_ty = if is_eq { MirType::I32 } else { MirType::U64 };
        let id = self.ctx.fresh_func();
        let mut wb = BlockBuilder::new(id, name, ret_ty.clone());
        // Every parameter before any temporary: a temporary allocated between
        // two parameters took the second one's local number.
        let param_ty = if by_address { key_ty.clone() } else { MirType::Ptr };
        let params: Vec<_> = (0..(if is_eq { 2 } else { 1 }))
            .map(|i| wb.add_param(format!("__k{i}"), param_ty.clone(), rask_ast::ty::ParamMode::Borrow))
            .collect();
        wb.add_param("__size".to_string(), MirType::I64, rask_ast::ty::ParamMode::Borrow);
        let mut args = Vec::new();
        for slot in params {
            if by_address {
                args.push(MirOperand::Local(slot));
            } else {
                let key = wb.alloc_temp(key_ty.clone());
                wb.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: key,
                    rvalue: MirRValue::Deref(MirOperand::Local(slot)),
                }));
                args.push(MirOperand::Local(key));
            }
        }
        let answer = wb.alloc_temp(if is_eq { MirType::Bool } else { MirType::U64 });
        wb.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(answer),
            func: self.ctx.call_func(target),
            args,
        }));
        let value = if is_eq {
            let widened = wb.alloc_temp(MirType::I32);
            wb.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: widened,
                rvalue: MirRValue::Cast { value: MirOperand::Local(answer), target_ty: MirType::I32 },
            }));
            widened
        } else {
            answer
        };
        wb.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Local(value)),
        }));
        self.synthesized_functions.push(wb.finish());
        id
    }

    /// Closure lowering: synthesize a separate MIR function for the body,
    /// build the environment, and emit ClosureCreate in the enclosing function.
    ///
    /// `carries` mirrors `mem.closures/CM1`: a closure that outlives its frame
    /// carries its captures and starts heap-allocated; one that stays puts its
    /// environment on the stack. `closure_carries` reads the checker's answer.
    /// `closure_id` is the closure expression's own node, which carries the
    /// checker's `Fn` type — the return type an unannotated closure would
    /// otherwise have to guess.
    pub(super) fn lower_closure(
        &mut self,
        params: &[rask_ast::expr::ClosureParam],
        ret_ty: Option<&TypeExpr>,
        body: &Expr,
        carries: bool,
        closure_id: Option<NodeId>,
    ) -> Result<TypedOperand, LoweringError> {
        self.lower_closure_expecting(params, ret_ty, body, carries, &[], closure_id, TaskRole::NotTask)
    }

    /// A function value where C wants a function pointer (CB1, CB2): the
    /// code address of an `extern "C"` function, or a closure that captures
    /// nothing, compiled as one. The checker has already refused a Rask
    /// function and a closure that captures (CB6), so the capture error
    /// below is an invariant, not a user's error.
    pub(super) fn lower_c_fn_pointer(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        match &expr.kind {
            rask_ast::expr::ExprKind::Ident(name) => {
                // A Rask body exported as `extern "C"` is the program's own
                // function (codegen hands C its thunk); a bodiless C
                // declaration is called by its symbol.
                let callee = match self.ctx.function_value(expr.id) {
                    Some(f @ crate::Callee::Func(_)) => f,
                    _ => match self.ctx.symbol_at(expr.id) {
                        Some(sym) if matches!(sym.kind, rask_resolve::SymbolKind::ExternFunction { .. }) => {
                            crate::Callee::Extern(sym.name.clone())
                        }
                        _ => {
                            return Err(LoweringError::InvalidConstruct(format!(
                                "`{name}` handed to C as a function pointer names no function"
                            )))
                        }
                    },
                };
                // A `*func` value, typed as the slot it fills. As a bare
                // `Ptr` it took the checker's type for the name, a Rask
                // function value, and a tuple holding it was never released
                // (#2429).
                let addr = self.builder.alloc_temp(MirType::RawPtr);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: addr,
                    rvalue: crate::MirRValue::FuncAddr(callee),
                }));
                Ok((MirOperand::Local(addr), MirType::RawPtr))
            }
            rask_ast::expr::ExprKind::Closure { params, ret_ty, body } => {
                let free = self.collect_free_vars(body, params);
                if !free.is_empty() {
                    let names: Vec<&str> = free.iter().map(|v| v.name.as_str()).collect();
                    return Err(LoweringError::InvalidConstruct(format!(
                        "a closure handed to C as a function pointer can't capture anything, and this one captures `{}`; \
                         pass the state through the C API's context pointer (struct.c-interop/CB3, CB6)",
                        names.join("`, `")
                    )));
                }
                self.c_callback = true;
                self.lower_closure_expecting(params, ret_ty.as_ref(), body, false, &[], Some(expr.id), TaskRole::NotTask)
            }
            _ => Err(LoweringError::InvalidConstruct(
                "only a named `extern \"C\"` function or a closure literal can be handed to C as a function pointer".to_string(),
            )),
        }
    }

    /// CM1: whether this closure outlives the frame that built it, as the
    /// checker worked out (`closures::find`).
    pub(super) fn closure_carries(&self, closure_id: Option<NodeId>) -> bool {
        closure_id.is_some_and(|id| self.ctx.escaping_closures.contains(&id))
    }

    /// As `lower_closure`, with the parameter types the callee declares for this
    /// argument position. An unannotated closure parameter takes its type from
    /// there — otherwise it defaults to i64 and field access and method dispatch
    /// inside the body run against the wrong type (`|req| req.method` on a
    /// `func(Request) -> Response` parameter read a pointer instead of the tag).
    pub(super) fn lower_closure_expecting(
        &mut self,
        params: &[rask_ast::expr::ClosureParam],
        ret_ty: Option<&TypeExpr>,
        body: &Expr,
        carries: bool,
        expected_param_tys: &[MirType],
        closure_id: Option<NodeId>,
        task: TaskRole,
    ) -> Result<TypedOperand, LoweringError> {
        let lowered =
            self.lower_closure_built(params, ret_ty, body, carries, expected_param_tys, closure_id, task)?;
        // What the closure captures it takes here. A closure handed straight
        // to a call or a spawn's block never passes through `lower_expr`,
        // so this is where the ensures its captures cancel get told.
        if let Some(id) = closure_id {
            self.mark_consumed_at(id);
        }
        Ok(lowered)
    }

    fn lower_closure_built(
        &mut self,
        params: &[rask_ast::expr::ClosureParam],
        ret_ty: Option<&TypeExpr>,
        body: &Expr,
        carries: bool,
        expected_param_tys: &[MirType],
        closure_id: Option<NodeId>,
        task: TaskRole,
    ) -> Result<TypedOperand, LoweringError> {
        let for_spawn = task != TaskRole::NotTask;
        // 1. Collect free variables (captures from enclosing scope)
        let free_vars = self.collect_free_vars(body, params);
        for FreeVar { name, outer, ty, read, .. } in &free_vars {
            // The checker's type where the body reads it is the variable's.
            // Everything below reads a capture's type from the name's
            // recorded one: its clone, its Cloneable check, whether a task
            // owes it. A name a pattern bound (`let (a, b) = …`, `if o? as c`,
            // `for c in …`) has none recorded, or still has the type of an
            // earlier `let` of the same name, so the read's type replaces it.
            // Without that a cloned closure copied such a capture's bytes and
            // two closures shared one `any I` box.
            let Some(checked) = read
                .and_then(|id| self.ctx.lookup_raw_type(id))
                .map(std::borrow::Cow::into_owned)
                .filter(|t| !crate::fallback::type_is_open(t))
            else {
                continue;
            };
            self.meta_mut(name).checked_type = Some(checked.clone());
            let Some(var) = self.task_bound_var(&checked, ty) else { continue };
            self.builder.note_task_bound(*outer, var);
        }

        // 2. Generate unique name for the closure function
        let closure_name = self.next_closure_name();
        self.closure_counter += 1;
        let body_id = self.ctx.fresh_func();

        // 3. Build the closure environment layout.
        //
        // A closure that stays in its frame borrows what it captures
        // (mem.closures/MC1): the env holds each variable's address and the
        // body reads and writes through it, so `let bump = || { n = n + 1 }`
        // bumps the caller's `n`. Copying instead is what lost every such write
        // on native (#1038).
        //
        // One that outlives its frame carries the values instead — pointing
        // into a dead frame is exactly what it must not do. Which one a closure
        // is comes from the checker (`escaping_closures`, CM1), not from
        // a word at the literal. Same split the interpreter draws between
        // `capture_shared` and `capture_snapshot`.
        //
        // Borrowing is safe here because a borrowing closure is never heap
        // allocated (`heap: carries`, step 5) and so cannot outlive the frame
        // it points into.
        //
        // A task that borrows its frame (conc.async/S5) points as well, and
        // its block lives in the frame like any closure that stays: the join
        // comes before the frame ends, and a panic before the join waits for
        // it (`rask_task_spawn_borrowed`).
        let by_ref = (!carries && !for_spawn) || task == TaskRole::Borrowing;
        // The environment slot holds a pointer for a borrow, and the value
        // itself otherwise — but for a carrying closure the value in the slot
        // *is* the variable, so the body has to write back into it rather than
        // into a loaded copy. A task's copy is its own and dies with it, so
        // there is nothing to write back to.
        let capture_access = if task == TaskRole::Borrowing {
            crate::CaptureAccess::Borrowed
        } else if for_spawn {
            crate::CaptureAccess::Taken
        } else if carries {
            crate::CaptureAccess::Owned
        } else {
            crate::CaptureAccess::Borrowed
        };
        // The checker's type of each capture, in capture order: the MIR type
        // of a `Vec` or a `Map` doesn't say what the elements are.
        let capture_types: Vec<Option<rask_types::Type>> = free_vars
            .iter()
            .map(|v| self.meta(&v.name).and_then(|m| m.checked_type.clone()))
            .collect();
        // CM3: a carried capture that is a lent parameter of this frame is the
        // caller's, held for it. The environment must not free it.
        let lent: Vec<bool> = match closure_id.and_then(|id| self.ctx.lent_captures.get(&id)) {
            Some(lent) => free_vars.iter().map(|v| lent.iter().any(|l| *l == v.name)).collect(),
            None => vec![false; free_vars.len()],
        };
        // A carried `mutate` parameter that is an aggregate is reached through
        // the caller's address, and the closure must write there: copying its
        // bytes into the environment left the caller's struct untouched by
        // every call. The slot holds that address, as a borrow's would. A
        // scalar or a container is passed as a pointer already, so its value
        // is the address.
        let points_at_caller: Vec<bool> = free_vars
            .iter()
            .zip(&lent)
            .map(|(v, lent)| {
                carries
                    && !for_spawn
                    && *lent
                    && self.builder.mutate_param(v.outer)
                    && crate::lower::mutate_param_by_pointer(&v.ty)
                    && !crate::lower::is_runtime_handle(&v.ty)
            })
            .collect();
        let mut captures = crate::stmt::lay_out_captures(
            free_vars
                .iter()
                .zip(&points_at_caller)
                .map(|(v, at)| (v.outer, v.ty.clone(), by_ref || *at, v.moves.is_none())),
            self.ctx.target(),
        );
        for (cap, lent) in captures.iter_mut().zip(lent) {
            cap.lent = lent;
        }
        // What the environment owns: everything carried in by value (CM2), and
        // a task's copies (conc.async/S6). A lent parameter stays the caller's,
        // except a copy: a string, or a Copy struct holding strings, whose slot
        // holds references taken at the create (`frees`) rather than the
        // caller's own. `keeper(l: Line) -> || l` leaked its string otherwise.
        for (cap, FreeVar { ty, .. }) in captures.iter_mut().zip(free_vars.iter()) {
            if cap.by_ref {
                continue;
            }
            cap.owns = if !cap.lent || cap.copy {
                Some(ty.clone())
            } else if *ty == MirType::Buffer {
                Some(MirType::Buffer)
            } else {
                None
            };
        }
        // A capture carried in by value moves the variable into the closure,
        // which the ownership check reads as a move like any other.
        for (cap, FreeVar { moves, .. }) in captures.iter().zip(free_vars.iter()) {
            if let (false, Some(cause), false, Some(_)) = (cap.by_ref, moves, cap.lent, &cap.owns) {
                self.builder.note_moving(cap.local_id, cause.clone());
            }
        }

        // 4. Synthesize a MIR function for the closure body.
        //
        // Prefer the written annotation, then what the checker inferred for the
        // closure, and only then guess. Guessing means i64, and i64 is only right
        // for a payload that already fits a machine word: an unannotated
        // `|| { return captured }` over a bool printed 1, over a char 120, over a
        // string or a struct its address. The checker had the type all along —
        // this just asks it.
        let inferred_void = ret_ty.is_none() && Self::body_has_bare_return(body);
        // Void counts as an answer. Filtering it out sent `|| { }` — nothing to
        // return, and the checker says so — down to the guess instead.
        let checked_ret = closure_id
            .and_then(|id| self.ctx.lookup_raw_type(id))
            .and_then(|ty| match &*ty {
                rask_types::Type::Fn { ret, .. } => Some(self.ctx.type_to_mir(ret.as_ref())),
                _ => None,
            });
        // The checker's type for the closure first: inside a generic body the
        // written annotation names a type parameter.
        let closure_ret = checked_ret
            .or_else(|| ret_ty.map(|t| self.ctx.resolve_type_expr(t)))
            .unwrap_or_else(|| if inferred_void {
                MirType::Void
            } else {
                crate::fallback::unknown_type("lower/closures:closure_ret")
            });
        // A comparator closure hands its answer to C code that reads a plain
        // integer — `rask_vec_sort_by`'s adapter tests the return against zero.
        // Returning an aggregate would return its address instead (#729).
        let returns_ordering = self.is_ordering_ty(&closure_ret);
        let closure_ret = if returns_ordering { MirType::I64 } else { closure_ret };
        let mut closure_builder = BlockBuilder::new(body_id, closure_name.clone(), closure_ret.clone());

        // A C callback is called with exactly the C arguments, and captured
        // nothing that would need an environment (CB2).
        let c_abi = std::mem::take(&mut self.c_callback);
        let env_param_id = if c_abi { None } else { Some(closure_builder.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow)) };

        // The checker's parameter list for this closure, for a parameter that
        // was neither annotated nor pinned by the callee's signature.
        // Its modes too: a parameter with no mode written is `take` when the
        // slot it filled takes (mem.closures/CP4), and only the checker knows.
        let checked_fn_params: Vec<rask_types::FnParam> = closure_id
            .and_then(|id| self.ctx.lookup_raw_type(id))
            .and_then(|ty| match &*ty {
                rask_types::Type::Fn { params, .. } => Some(params.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let checked_param_types: Vec<rask_types::Type> =
            checked_fn_params.iter().map(|p| p.ty.clone()).collect();
        let checked_params: Vec<MirType> = checked_param_types.iter()
            .map(|t| self.ctx.type_to_mir(t))
            .collect();

        // The parameters' metadata is the closure's own. One flat table holds
        // every name, so an outer binding the parameter shadows gets its own
        // back once the body is lowered.
        let outer_param_names = self.save_names(params.iter().map(|p| p.name.as_str()).collect());
        let mut closure_locals = std::collections::HashMap::new();
        // A `take` parameter is the closure's to consume, as a function's is.
        let mut taken_linear: Vec<(String, rask_types::Type)> = Vec::new();
        let mut own_copies: Vec<(String, LocalId, MirType)> = Vec::new();
        for (i, param) in params.iter().enumerate() {
            // What the checker inferred first, then the written annotation,
            // then the type the callee declares for this position — the last
            // two only for a closure made after checking.
            let written = param.ty.clone();
            let param_ty = checked_params.get(i).cloned()
                .or_else(|| written.as_ref().map(|t| self.ctx.resolve_type_expr(t)))
                .or_else(|| expected_param_tys.get(i).cloned())
                .unwrap_or_else(|| crate::fallback::unknown_type("lower/closures:param"));
            // A `mutate` parameter takes the caller's address the way a
            // declared function's does, so one function type means one calling
            // convention whichever kind of function is behind the value.
            let mode = checked_fn_params.get(i).map(|p| p.mode)
                .unwrap_or_else(|| rask_ast::ty::ParamMode::from_flags(param.is_take, param.is_mutate));
            let takes = mode == rask_ast::ty::ParamMode::Take;
            let (scalar_mutate, _) = super::mutate_param_passing(mode, false, &param_ty);
            let local_ty = if scalar_mutate.is_some() { MirType::Ptr } else { param_ty.clone() };
            let param_id = closure_builder.add_param(param.name.clone(), local_ty.clone(), mode);
            let checked = checked_param_types.get(i).cloned();
            if takes && self.ctx.take_gets_own_copy(&param_ty, checked.as_ref()) {
                own_copies.push((param.name.clone(), param_id, param_ty.clone()));
            }
            if let Some(t) = checked.as_ref().filter(|t| takes && self.part_owes(t)) {
                taken_linear.push((param.name.clone(), t.clone()));
            }
            closure_builder.declare_param(crate::DeclaredParam {
                local: param_id,
                at: param.name_span,
                of_closure: true,
                linear: checked.as_ref().is_some_and(|t| self.ctx.type_defs.is_linear_value(t)),
                declared: rask_check::CopyVerdict::Move,
                cloneable: checked.as_ref().is_some_and(|t| self.ctx.cloneable(t)),
                deleting: false,
                holds_rack: false,
                holds_view: checked.as_ref().is_some_and(|t| self.ctx.type_defs.holds_view(t)),
                sequence: false,
                holds_frame_pointer: true,
                holds_closure: checked.as_ref().is_some_and(|t| self.ctx.type_defs.holds_closure(t)),
                pointee: None,
                lent_by: None,
                moves_here: None,
            });
            closure_locals.insert(param.name.clone(), (param_id, local_ty));
            if mode == rask_ast::ty::ParamMode::Mutate {
                self.meta_mut(&param.name).assigns_through = true;
            }
            self.meta_mut(&param.name).scalar_through_ptr = scalar_mutate;
            self.meta_mut(&param.name).checked_type = checked;
        }

        // Emit LoadCapture for each free variable
        let mut addressed_locals = std::collections::HashSet::new();
        for (i, FreeVar { name, outer: outer_id, ty, .. }) in free_vars.iter().enumerate() {
            let cap = &captures[i];
            let access = if points_at_caller[i] { crate::CaptureAccess::Borrowed } else { capture_access };
            let local_ty = self.capture_local_type(*outer_id, ty, access);
            let local_id = closure_builder.alloc_local(name.clone(), local_ty);
            if self.meta(name).and_then(|m| m.checked_type.as_ref()).is_some_and(|t| self.ctx.type_defs.holds_local_box(t)) {
                closure_builder.note_local_box(local_id);
            }
            if access.is_addressed() {
                addressed_locals.insert(local_id);
            }
            closure_builder.push_stmt(MirStmt::dummy(MirStmtKind::LoadCapture {
                dst: local_id,
                env_ptr: env_param_id.expect("a C callback captures nothing"),
                offset: cap.offset,
                access,
            }));
            if access != crate::CaptureAccess::Taken {
                let checked = self.meta(name).and_then(|m| m.checked_type.clone());
                closure_builder.borrow_capture(crate::BorrowedCapture {
                    local: local_id,
                    closure_at: body.span,
                    ty: checked.as_ref().map(|t| self.ctx.type_defs.display_type_names(t).to_string()).unwrap_or_default(),
                    linear: checked.as_ref().is_some_and(|t| self.ctx.type_defs.is_linear_value(t)),
                    // A lent parameter is held for its caller, not moved in
                    // (mem.closures/CM3): the caller still consumes it (#2343).
                    carried: access == crate::CaptureAccess::Owned && !cap.lent,
                    cloneable: cap.lent
                        || checked.as_ref().is_none_or(|t| self.ctx.cloneable(t)),
                    // What this frame was lent stays lent in the closure,
                    // including a parameter that reached this frame as a
                    // capture itself (#2549).
                    param: self.builder.lent_param(*outer_id).map(|(d, _)| d),
                    callers: self.builder.callers_variable(*outer_id),
                });
            }
            closure_locals.insert(name.clone(), (local_id, ty.clone()));
        }
        // A capture the closure takes is the closure's to consume: a task
        // that only reads a `Conn` it carried away leaks it.
        if capture_access == crate::CaptureAccess::Taken {
            taken_linear.extend(
                free_vars
                    .iter()
                    .filter_map(|v| Some((v.name.clone(), self.meta(&v.name)?.checked_type.clone()?)))
                    .filter(|(_, t)| self.part_owes(t)),
            );
        }

        // After the parameters and captures, as for a function: passes expect
        // the parameters to be the first locals.
        for (name, param_local, ty) in own_copies {
            let copy = closure_builder.alloc_local(name.clone(), ty.clone());
            closure_builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: copy,
                rvalue: MirRValue::Use(MirOperand::Local(param_local)),
            }));
            closure_locals.insert(name, (copy, ty));
        }

        // Captures that are the enclosing function's lent `any I`, directly
        // or through an enclosing closure: replacing one inside this body
        // replaces the caller's value (TR18).
        let lent_here: std::collections::HashSet<String> = free_vars
            .iter()
            .filter(|v| {
                matches!(v.ty, MirType::InterfaceObject { .. })
                    && (self.builder.mutate_param(v.outer) || self.lent_captures.contains(&v.name))
            })
            .map(|v| v.name.clone())
            .collect();

        // Lower the closure body using a temporary lowerer
        {
            let saved_lent = std::mem::replace(&mut self.lent_captures, lent_here);
            let saved_builder = std::mem::replace(&mut self.builder, closure_builder);
            let saved_locals = std::mem::replace(&mut self.locals, closure_locals);
            let saved_captures = std::mem::replace(&mut self.addressed_locals, addressed_locals);
            let saved_placed = std::mem::take(&mut self.placed_locals);
            let saved_open_with = std::mem::take(&mut self.open_with_elements);
            let saved_loop_stack = std::mem::take(&mut self.loop_stack);
            // The cleanup chain belongs to the enclosing function, and its
            // blocks live in that function's MIR. A `return` inside this body
            // would drain it here, branching to block ids this function does
            // not have — Cranelift reports it as `invalid block reference`.
            let saved_ensure_stack = std::mem::take(&mut self.ensure_stack);
            let saved_ensure_flags = std::mem::take(&mut self.ensure_flags);
            // A closure is its own frame with its own return, so a `try` in it
            // leaves the closure even when the closure sits in a `test` block.
            let saved_in_test = std::mem::replace(&mut self.in_test_body, false);
            // So is a closure written inside a loop over a sequence, or inside
            // an inlined callback: its `return` answers the closure, not the
            // enclosing function, and what it moves stays its own. Kept, the
            // redirect sent the closure's `return` to a block id of the loop
            // body's function (#2010).
            let saved_inline = self.inline_return_target.take();
            let saved_exits = self.seq_exits.take();
            // Local ids restart in each function.
            let saved_linear = std::mem::take(&mut self.linear_bindings);
            self.note_linear_bindings(&taken_linear);

            // The tag read has to be emitted while the closure's own builder is
            // still installed, so it lands inside the closure body. An explicit
            // `return` in the body is converted by `terminate_return` instead.
            // A closure whose type returns `T or E` or `T?` with a body of
            // type `T` (`|x| x * 2` in a `func(i64) -> i64?` slot) hands back
            // the success side, as a function declared that way does. Lowering
            // builds that wrapper; codegen no longer adds it.
            let body_result = self.lower_expr(body).and_then(|(op, ty)| {
                Ok(if self.is_ordering_ty(&ty) && closure_ret == MirType::I64 {
                    let tag = self.emit_ordering_tag_i64(op);
                    (MirOperand::Local(tag), MirType::I64)
                } else if matches!(closure_ret, MirType::Result { .. } | MirType::Option(_))
                    && self.builder.current_block_unterminated()
                {
                    let shaped = self.shape_returned(body.id, op, &ty, &closure_ret)?;
                    (shaped, closure_ret.clone())
                } else {
                    (op, ty)
                })
            });

            closure_builder = std::mem::replace(&mut self.builder, saved_builder);
            self.locals = saved_locals;
            self.addressed_locals = saved_captures;
            self.placed_locals = saved_placed;
            self.open_with_elements = saved_open_with;
            self.loop_stack = saved_loop_stack;
            self.ensure_stack = saved_ensure_stack;
            self.ensure_flags = saved_ensure_flags;
            self.in_test_body = saved_in_test;
            self.inline_return_target = saved_inline;
            self.seq_exits = saved_exits;
            self.linear_bindings = saved_linear;
            self.lent_captures = saved_lent;
            self.restore_names(outer_param_names);

            let (body_val, _body_ty) = body_result?;

            if closure_builder.current_block_unterminated() {
                let ret_value = if closure_ret == MirType::Void { None } else { Some(body_val) };
                // The body is what's returned, so the return is at the body.
                closure_builder.terminate(MirTerminator::new(MirTerminatorKind::Return { value: ret_value }, body.span));
            }
        }

        let mut closure_fn = closure_builder.finish();
        // A stack overflow caught at this closure's entry is reported here
        // (ctrl.panics/S6: every panic has a location).
        closure_fn.span = body.span;
        closure_fn.is_extern_c = c_abi;


        self.synthesized_functions.push(closure_fn);

        // A spawned closure whose result doesn't fit the runtime's one-word
        // result slot gets a thunk in front of it: same environment, calls the
        // real closure, puts the answer on the heap and hands back its address.
        // The join side copies through that address.
        //
        // Without this the runtime called the closure through
        // `int64_t (*)(void *)` and kept whatever was in the integer return
        // register — a stale pointer for a task returning `2.5f64`, which read
        // back as 3.3e-310, and nothing at all for a string.
        let boxes_result = for_spawn && crate::types::spawn_payload_is_boxed(&closure_ret, self.ctx.target());
        let entry = if boxes_result {
            self.synthesize_spawn_box_thunk(body_id, &closure_name, &closure_ret)
        } else {
            body_id
        };
        // Handed straight to the spawn call being lowered, which is the next
        // thing that happens. The runtime has to know whether the word the task
        // hands back is a box it must free — see `GreenTask::result_owned` — and
        // this is the only place that knows, because it's the place that decided.
        if for_spawn {
            self.spawn_result_boxed = boxes_result;
        }

        if c_abi {
            let addr = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: addr,
                rvalue: crate::MirRValue::FuncAddr(crate::Callee::Func(entry)),
            }));
            return Ok((MirOperand::Local(addr), MirType::Ptr));
        }

        // 5. In the parent function, emit ClosureCreate.
        // Own closures may escape — start heap-allocated so escape analysis can
        // decide whether to downgrade. Scope-limited closures never escape; stack only.
        // A task that captures a lent closure gets a clone of it (CV2), the
        // way a lent string gets a count of its own. A carrying closure can
        // point at the caller's, since SL4 keeps the caller's alive as long;
        // nothing bounds a task's life that way.
        let mut captures = captures;
        // What a carrying task names, before clones and takes stand in for
        // it: the check asks whether each is this frame's to carry.
        if task == TaskRole::Carrying {
            self.task_sources =
                captures.iter().filter(|c| !c.by_ref && !c.copy).map(|c| (c.offset, c.local_id)).collect();
        }
        for cap in captures.iter_mut().filter(|c| for_spawn && c.lent && !c.by_ref) {
            let Some(ty @ MirType::FuncPtr(_)) = self.builder.local_type(cap.local_id) else { continue };
            let copy = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(copy),
                func: crate::FunctionRef::copying("rask_closure_clone"),
                args: vec![MirOperand::Local(cap.local_id)],
            }));
            cap.local_id = copy;
            cap.lent = false;
            cap.owns = Some(ty);
        }
        // A carrying closure built inside a body that reaches the variable by
        // address (a `for` body over a sequence) moves it out of the frame's
        // slot. Copied instead, `let k = || h.s.len(); return k` left `h` in
        // the frame too, which freed it while the closure still read it.
        for cap in captures.iter_mut().filter(|c| !c.by_ref && !c.copy && !c.lent && c.owns.is_some()) {
            if !self.addressed_locals.contains(&cap.local_id) {
                continue;
            }
            let Some(ty) = self.builder.local_type(cap.local_id) else { continue };
            cap.local_id = self.take_through_address(cap.local_id, &ty);
        }
        // A rack carried into a task leaves no link to its nodes on this side
        // (mem.racks/RK24).
        if task == TaskRole::Carrying {
            for (cap, checked) in captures.iter().zip(&capture_types) {
                if cap.by_ref || cap.copy || cap.lent {
                    continue;
                }
                if let Some(checked) = checked {
                    self.sever_racks(MirOperand::Local(cap.local_id), checked);
                }
            }
        }
        // A task's block is handed to the task and never cloned, and it may
        // carry what has no clone at all (an `any Job` with no clone slot).
        let clone = if carries && !for_spawn {
            self.synthesize_closure_clone(&closure_name, body.span, &captures, &capture_types)?
        } else {
            None
        };
        let result_local = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCreate {
            dst: result_local,
            func: entry,
            captures,
            heap: carries,
            task_bound: closure_id.is_some_and(|id| self.ctx.task_bound_closures.contains(&id)),
            clone,
        }));

        Ok((MirOperand::Local(result_local), MirType::Ptr))
    }



    /// The element type of a `Sequence<T>` / `SequenceMut<T>` iterable, or
    /// `None` for anything else.
    ///
    /// The checker's own type is the authority: `Sequence` is nominal (SEQ1), so
    /// a closure that fills the slot arrives already unified with the sequence
    /// shape and reads back as `Sequence<T>` rather than as its function type.
    pub(super) fn sequence_elem_ty(&self, iter_expr: &Expr) -> Option<MirType> {
        let ty = self.ctx.lookup_raw_type(iter_expr.id)?;
        // `type_prefix` is the shared answer to "what is this type called", and
        // it knows about stdlib types the local name table doesn't carry.
        let name = super::MirContext::type_prefix(&ty, self.ctx.type_names)?;
        if name != "Sequence" && name != "SequenceMut" {
            return None;
        }
        let args = match &*ty {
            rask_types::Type::Generic { args, .. }
            | rask_types::Type::UnresolvedGeneric { args, .. } => args,
            _ => return None,
        };
        match args.first()? {
            rask_types::GenericArg::Type(t) => Some(self.ctx.type_to_mir(t)),
        }
    }

    /// `for x in seq { … }` over a `Sequence<T>` (type.sequence/SEQ6).
    ///
    /// Iterating a sequence is *calling* it. The loop synthesizes a yield
    /// closure whose body is the loop body, hands it to the sequence, and waits;
    /// the sequence walks itself in its own frame, so nothing has to be stored
    /// between items (SEQ38).
    ///
    /// The control-flow translation (SEQ7, SEQ8) falls out of block structure
    /// rather than needing new machinery:
    ///
    /// - fall off the end → `return true`
    /// - `break` → the loop's exit block, which is `return false`
    /// - `continue` → the loop's continue block, which is `return true`
    /// - `return v` → write `v` and a flag through captures the enclosing frame
    ///   owns, then `return false`; the frame tests the flag after the call
    ///
    /// The last one is why SEQ8 records the answer beside the loop instead of
    /// unwinding: unwinding would cross adapter frames that would each have to
    /// know to pass it on, and `SEQ13a` is already load-bearing enough.
    ///
    /// Writing through a capture is exactly what #1038 unblocked, and so is the
    /// ordinary accumulating body — `for x in seq { total = total + x }` reaches
    /// `total` because the yield closure borrows it.
    /// `for k in m.keys()`: a sequence a method makes off a place walks that
    /// place as it goes (type.sequence), so the body, lowered as the yield
    /// function, holds it. The place is the yield's capture of its root.
    fn sequence_hold(&mut self, iter_expr: &Expr) -> Option<usize> {
        let rask_ast::expr::ExprKind::MethodCall { object, .. } = &iter_expr.kind else { return None };
        let mut place = object.as_ref();
        while let rask_ast::expr::ExprKind::Index { object, .. } = &place.kind {
            place = object;
        }
        let (base, fields) = Self::peel_field_path(place);
        let (local, ty) = self.locals.get(base.name()?)?.clone();
        let part = if fields.is_empty() {
            None
        } else {
            let (off, len, _) = self.field_path_offset_ty(&ty, &fields)?;
            Some((off, len))
        };
        Some(self.builder.open_hold(local, part, Self::held_name(object), crate::HoldForm::For, object.span, Vec::new()))
    }

    pub(super) fn lower_for_sequence(
        &mut self,
        label: Option<&str>,
        binding: &rask_ast::stmt::ForBinding,
        iter_expr: &Expr,
        body: &[Stmt],
        elem_ty: MirType,
        mutate: bool,
    ) -> Result<(), LoweringError> {
        let (seq_op, _) = self.lower_expr(iter_expr)?;
        self.lower_for_sequence_value(label, binding, iter_expr, seq_op, body, elem_ty, mutate)
    }

    /// The loop over a sequence already evaluated to `seq_op`. `iter_expr`
    /// is what the loop was written over: holds and lends are keyed on it.
    pub(super) fn lower_for_sequence_value(
        &mut self,
        label: Option<&str>,
        binding: &rask_ast::stmt::ForBinding,
        iter_expr: &Expr,
        seq_op: MirOperand,
        body: &[Stmt],
        elem_ty: MirType,
        mutate: bool,
    ) -> Result<(), LoweringError> {
        use rask_ast::stmt::ForBinding;

        // A sequence is a closure; typed as one so the checks see it
        // carry what that closure captured (#2487).
        let seq_local = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: seq_local,
            rvalue: MirRValue::Use(seq_op),
        }));

        // Where a `return` inside the body leaves its answer. The flag is
        // separate from the value because the value's type is the enclosing
        // function's return type, and `void` has no value to test.
        // The enclosing function's: inside another loop's body the builder's
        // own is that body's `bool`.
        let outer_ret = self.return_ty();
        let ret_flag = self.builder.alloc_local(
            format!("__seq_ret_flag_{}", self.closure_counter), MirType::I64,
        );
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: ret_flag,
            rvalue: MirRValue::Use(MirOperand::Constant(crate::operand::MirConst::Int(0))),
        }));
        // Inside another loop's body, a `return` here answers the same
        // function, so it writes the slot that body's `return` writes. With a
        // slot of its own, the outer body copied the answer on and nothing
        // released the copy it was made from (#2042).
        let enclosing_slot = match &self.inline_return_target {
            Some((dst, _, Some(_))) => Some(*dst),
            _ => None,
        };
        let ret_value = if outer_ret == MirType::Void {
            None
        } else if enclosing_slot.is_some() {
            enclosing_slot
        } else {
            Some(self.builder.alloc_local(
                format!("__seq_ret_value_{}", self.closure_counter), outer_ret.clone(),
            ))
        };

        let closure_name = format!("{}__yield_{}", self.parent_name, self.closure_counter);
        let yield_id = self.ctx.fresh_func();
        self.closure_counter += 1;

        // The yield takes one parameter: the item. A tuple binding unpacks it
        // inside the body, so the parameter needs a name of its own — using the
        // first of the tuple's names would shadow it, and `for (k, v) in seq`
        // then had no `v` at all.
        let names: Vec<String> = match binding {
            ForBinding::Single(name) => vec![name.clone()],
            ForBinding::Tuple(names) => names.clone(),
        };
        let param_name = match binding {
            ForBinding::Single(name) => name.clone(),
            ForBinding::Tuple(_) => format!("__seq_item_{}", self.closure_counter),
        };
        // The body's free variables, minus whatever the binding introduces.
        let mut free_vars: Vec<FreeVar> = self
            .collect_free_vars_block(body)
            .into_iter()
            .filter(|v| !names.contains(&v.name))
            .collect();
        // The two the loop just made are captured like any other local, so a
        // `return` in the body writes the enclosing frame's storage.
        free_vars.push(FreeVar { name: format!("__flag_{closure_name}"), outer: ret_flag, ty: MirType::I64, moves: None, read: None });
        if let Some(v) = ret_value {
            free_vars.push(FreeVar { name: format!("__value_{closure_name}"), outer: v, ty: outer_ret.clone(), moves: Some(rask_check::MoveCause::Unknown), read: None });
        }
        // The flags of the frame's ensures, so a `return g` in the body
        // stands down the `ensure eat(g)` it hands `g` past. Without them the
        // ensure still ran on the slot the return emptied (#2135).
        let mut ensure_flags: Vec<(rask_ast::NodeId, LocalId)> =
            self.ensure_flags.iter().map(|(e, f)| (*e, *f)).collect();
        ensure_flags.sort_by_key(|(_, f)| *f);
        for (i, (_, flag)) in ensure_flags.iter().enumerate() {
            free_vars.push(FreeVar { name: format!("__ensure_flag_{closure_name}_{i}"), outer: *flag, ty: MirType::I64, moves: None, read: None });
        }

        // A scope-limited closure borrows (mem.closures/MC1). The sequence
        // only calls it, so it never outlives this frame — see
        // `transform::addr_taken` for why that matters.
        let captures = crate::stmt::lay_out_captures(
            free_vars.iter().map(|v| (v.outer, v.ty.clone(), true, v.moves.is_none())),
            self.ctx.target(),
        );

        let mut yb = BlockBuilder::new(yield_id, closure_name.clone(), MirType::Bool);
        let env_param = yb.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);
        // A yield lends its item (type.sequence/SEQ34): the sequence that
        // called it releases what it made once the call returns, as `map`'s
        // does after `yield(f(x))`. For an item that owns only counted things
        // (a tuple or struct of strings and numbers) the body borrows it too:
        // it releases nothing, and one it keeps — `find` returning the hit —
        // is a copy with references of its own. Unmarked, the body counted as
        // the item's owner: it freed a miss and handed a hit on without a
        // reference, and the string inside came back freed (#1871).
        //
        // An item that owns a container can only be kept by moving it, so
        // a body that keeps one (`out.push(x)` in `to_vec`, `return x`,
        // `keep = x`) takes it: the sequence hands over an item the chain
        // owns, and a copy of one it was lent (SEQ47). Which bodies do is read
        // off this body once the whole program is lowered, since a call in it
        // may keep the item only through another body
        // (`callee_keeps::settle_loop_item_modes`).
        let counted_aggregate = matches!(
            elem_ty,
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Option(_)
                | MirType::Result { .. } | MirType::Array { .. }
        ) && self.ctx.mir_owns_only_counted(&elem_ty, 0);
        let item_param = yb.add_param(param_name.clone(), elem_ty.clone(), rask_ast::ty::ParamMode::Borrow);
        // The body may not keep the item, unless the loop walks the receiver
        // of a terminal that keeps its own items (`to_vec` over `self`).
        let lends = !mutate && !(self.keeps_own_items && rask_check::lent_items::rooted_at_self(iter_expr));
        if lends && matches!(binding, ForBinding::Single(_)) {
            yb.declare_param(crate::DeclaredParam {
                local: item_param,
                at: iter_expr.span,
                of_closure: true,
                linear: false,
                declared: rask_check::CopyVerdict::Unknown,
                cloneable: false,
                deleting: false,
                holds_rack: false,
                holds_view: false,
                sequence: false,
                holds_frame_pointer: true,
                holds_closure: false,
                pointee: None,
                lent_by: Some((Self::held_name(iter_expr), iter_expr.span)),
                moves_here: None,
            });
        }

        let mut yield_locals = std::collections::HashMap::new();
        if matches!(binding, ForBinding::Single(_)) {
            yield_locals.insert(param_name.clone(), (item_param, elem_ty.clone()));
        }

        let mut inner_flag = None;
        let mut inner_value = None;
        // The body reaches the loop's variables by address, like any borrowing
        // closure (`addressed_locals`).
        let mut body_captures = std::collections::HashSet::new();
        let mut body_ensure_flags = std::collections::HashMap::new();
        let mut owned_captures = Vec::new();
        let mut lenders = Vec::new();
        for (i, FreeVar { name, outer: outer_id, ty, .. }) in free_vars.iter().enumerate() {
            let out = Some(*outer_id) == ret_value;
            let local_ty = if out { ty.clone() } else { self.capture_local_type(*outer_id, ty, crate::CaptureAccess::Borrowed) };
            let dst = yb.alloc_local(name.clone(), local_ty);
            yb.push_stmt(MirStmt::dummy(MirStmtKind::LoadCapture {
                dst,
                env_ptr: env_param,
                offset: captures[i].offset,
                access: if out { crate::CaptureAccess::Out } else { crate::CaptureAccess::Borrowed },
            }));
            if let Some((ensure, _)) = ensure_flags.iter().find(|(_, f)| f == outer_id) {
                // A cancel writes through the flag's value, so it reads the
                // flag here, once (`addr_taken` loads it through the capture).
                let flag = yb.alloc_temp(MirType::I64);
                yb.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: flag,
                    rvalue: MirRValue::Use(MirOperand::Local(dst)),
                }));
                body_ensure_flags.insert(*ensure, flag);
            } else if *outer_id == ret_flag {
                inner_flag = Some(dst);
            } else if Some(*outer_id) == ret_value {
                inner_value = Some(dst);
            } else {
                // What the enclosing frame was lent is still only lent in
                // here. An enclosing loop's item: `for a in xs() { for b in
                // ys() { return a } }` gave `a` away while `xs()` still
                // released it (#2042). A parameter without `take`: `for c in
                // s.chars() { out.push(p) }` handed the caller's `p` out once
                // per pass and freed it each time (#2549).
                // What the enclosing frame owns, or holds for its caller
                // (`mutate p`), the body may give away: the move check
                // follows it through the body's passes and back out to the
                // enclosing frame, as round a `Vec` loop (#2624). A resource
                // is left to the checks that refuse carrying one in.
                if self.builder.lent_param(*outer_id).is_none() && !self.builder.is_linear(*outer_id) {
                    owned_captures.push((*outer_id, dst));
                    if let Some(l) = self.builder.seq_lender(*outer_id) {
                        lenders.push((dst, l));
                    }
                }
                if let Some((d, cause)) = self.builder.lent_param(*outer_id) {
                    if let Some(c) = cause {
                        yb.note_moving(dst, c);
                    }
                    yb.borrow_capture(crate::BorrowedCapture {
                        local: dst,
                        closure_at: iter_expr.span,
                        ty: String::new(),
                        linear: false,
                        carried: false,
                        cloneable: true,
                        param: Some(d),
                        callers: false,
                    });
                }
                yield_locals.insert(name.clone(), (dst, ty.clone()));
                body_captures.insert(dst);
            }
        }

        // Three exits, each a block that returns the right answer.
        let continue_block = yb.create_block();
        let exit_block = yb.create_block();
        let nonlocal_block = yb.create_block();
        // A labelled `break`/`continue` to a loop around this one.
        let outer_exit_block = yb.create_block();

        let mut body_result: Result<(), LoweringError> = Ok(());
        let outer_exits: Vec<(String, bool)>;
        {
            yb.set_seq_lenders(lenders.clone());
            let saved_builder = std::mem::replace(&mut self.builder, yb);
            let saved_locals = std::mem::replace(&mut self.locals, yield_locals);
            let saved_captures = std::mem::replace(&mut self.addressed_locals, body_captures);
            let saved_placed = std::mem::take(&mut self.placed_locals);
            let saved_open_with = std::mem::take(&mut self.open_with_elements);
            let saved_exits = std::mem::replace(
                &mut self.seq_exits,
                inner_flag.map(|flag| super::SeqExits { flag, stop_block: outer_exit_block, outer: Vec::new() }),
            );
            let saved_loops = std::mem::take(&mut self.loop_stack);
            // The cleanup chain belongs to the enclosing function, and its
            // blocks live in that function's MIR. A `return` inside this body
            // would drain it here, branching to block ids this function does
            // not have — Cranelift reports it as `invalid block reference`.
            let saved_ensure_stack = std::mem::take(&mut self.ensure_stack);
            let saved_ensure_flags = std::mem::replace(&mut self.ensure_flags, body_ensure_flags);
            let saved_inline = self.inline_return_target.take();

            // `break` and `continue` in the body are this loop's, and this loop
            // is one call of the yield.
            self.loop_stack.push(super::LoopContext {
                label: label.map(|s| s.to_string()),
                continue_block,
                exit_block,
                result_local: None,
                ensure_depth: self.ensure_stack.len(),
            });
            // `return v` assigns to the captured value local and jumps to the
            // block that raises the flag. Writing the local *is* a store through
            // the capture pointer — `transform::addr_taken` rewrites it.
            self.inline_return_target = inner_value
                .or(inner_flag)
                .map(|dst| (dst, nonlocal_block, Some(outer_ret.clone())));

            // `for (k, v) in seq` — read the names off the item, the same way
            // the index loop reads them off a Map entry. Has to happen with the
            // closure's builder and locals installed, so the reads land in the
            // yield body and the names resolve there.
            if let ForBinding::Tuple(tuple_names) = binding {
                let pats: Vec<rask_ast::stmt::TuplePat> = tuple_names
                    .iter()
                    .map(|n| rask_ast::stmt::TuplePat::Name(n.clone()))
                    .collect();
                if let Err(e) = self.destructure_tuple_pattern(
                    &pats, &MirOperand::Local(item_param), &elem_ty, None, None, None,
                ) {
                    body_result = Err(e);
                }
            }

            let hold = self.sequence_hold(iter_expr);
            for stmt in body {
                if let Err(e) = self.lower_stmt(stmt) {
                    body_result = Err(e);
                    break;
                }
            }
            // Fell off the end of the body: the pass's `ensure`s run, as at
            // the end of any loop turn (EN7). The stack holds only this
            // body's, since the enclosing frame's were set aside above.
            // Without this, `ensure c.close()` on a resource made in the body
            // never ran and the check reported `c` unconsumed (#2756).
            if self.builder.current_block_unterminated() {
                self.emit_scope_cleanup(0);
            }
            if let Some(h) = hold {
                self.builder.close_hold(h);
            }
            // Another item, please (SEQ3).
            if self.builder.current_block_unterminated() {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: continue_block,
                }));
            }

            self.loop_stack = saved_loops;
            self.ensure_stack = saved_ensure_stack;
            self.ensure_flags = saved_ensure_flags;
            self.inline_return_target = saved_inline;
            yb = std::mem::replace(&mut self.builder, saved_builder);
            self.locals = saved_locals;
            self.addressed_locals = saved_captures;
            self.placed_locals = saved_placed;
            self.open_with_elements = saved_open_with;
            outer_exits = std::mem::replace(&mut self.seq_exits, saved_exits)
                .map(|e| e.outer)
                .unwrap_or_default();
        }
        body_result?;

        // Whether any `return` in the body compiled to a jump into the
        // non-local exit. Read off what lowering emitted rather than scanned for
        // in the source: `try`, `??` and a `return` inside a nested `match` arm
        // all reach it, and a list of the constructs that do would go stale.
        let body_returns = yb.any_jump_to(nonlocal_block);

        yb.switch_to_block(continue_block);
        yb.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Constant(crate::operand::MirConst::Int(1))),
        }));
        yb.switch_to_block(exit_block);
        yb.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Constant(crate::operand::MirConst::Int(0))),
        }));
        yb.switch_to_block(nonlocal_block);
        yb.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Constant(crate::operand::MirConst::Int(0))),
        }));
        yb.switch_to_block(outer_exit_block);
        yb.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Constant(crate::operand::MirConst::Int(0))),
        }));

        let mut yield_fn = yb.finish();
        yield_fn.item_mode_from_body = !counted_aggregate;
        yield_fn.seq_body = Some(crate::SeqBody { next: continue_block, returns: nonlocal_block, outer: outer_exit_block, flag: inner_flag, lenders });
        // A variable the body gives away is one the enclosing frame moves.
        for (outer, dst) in owned_captures {
            if let Some(cause) = yield_fn.moving_locals.get(&dst) {
                self.builder.note_moving(outer, cause.clone());
            }
        }
        self.synthesized_functions.push(yield_fn);

        // Build the closure and hand it to the sequence.
        let closure_local = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCreate {
            dst: closure_local,
            func: yield_id,
            captures,
            heap: false,
            task_bound: false,
            clone: None,
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall {
            dst: None,
            closure: seq_local,
            args: vec![MirOperand::Local(closure_local)],
            modes: vec![rask_ast::ty::ParamMode::Borrow],
        }));

        // SEQ8: the body asked to leave the enclosing function. Test the flag
        // the yield raised and do it here, where `return` means what it says.
        //
        // Only when the body actually asked. Most loop bodies don't return, and
        // emitting the test anyway left the frame with a second `Return` — of a
        // slot nothing ever wrote — that no path could reach. It cost every
        // sequence terminal its drop: `functions_that_hand_a_container_back`
        // needs *every* returning path to hand back a container this frame made,
        // and that one handed back an unwritten slot, so `to_vec` and `to_map`
        // were freed by nobody (#1060).
        if !body_returns && outer_exits.is_empty() {
            return Ok(());
        }
        let done = self.builder.create_block();
        let taken = body_returns.then(|| self.builder.create_block());
        let outer_blocks: Vec<_> = outer_exits.iter().map(|_| self.builder.create_block()).collect();
        let mut cases: Vec<_> = taken.iter().map(|b| (1, *b)).collect();
        for (i, b) in outer_blocks.iter().enumerate() {
            cases.push(((super::OUTER_EXIT_BASE + i as i64) as u64, *b));
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: MirOperand::Local(ret_flag),
            cases,
            default: done,
        }));
        if let Some(taken) = taken {
            self.builder.switch_to_block(taken);
            // Already in the enclosing body's slot: leave with nothing to write.
            let answer = if enclosing_slot.is_some() { None } else { ret_value.map(MirOperand::Local) };
            self.terminate_return(answer);
        }
        // The labelled exits the body asked for, done where the loop they
        // name is in reach, or passed on again when it is further out.
        for ((label, is_continue), block) in outer_exits.iter().zip(outer_blocks) {
            self.builder.switch_to_block(block);
            if *is_continue {
                self.lower_continue(Some(label))?;
            } else {
                self.lower_break(Some(label), None)?;
            }
            if self.builder.current_block_unterminated() {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done }));
            }
        }
        self.builder.switch_to_block(done);
        Ok(())
    }

    /// Can a value of this type take rack nodes with it: does it hold a rack,
    /// or an `any I` box of a type that may?
    pub(super) fn carries_nodes(&self, checked: &rask_types::Type) -> bool {
        self.ctx.type_defs.rack_nodes(checked).is_none_or(|nodes| !nodes.is_empty())
    }

    /// The nodes that leave this task with values of these types: those of
    /// every rack they hold.
    pub(super) fn left_nodes(&self, checked: &[&rask_types::Type]) -> crate::NodesGone {
        let layouts = checked
            .iter()
            .map(|t| self.ctx.type_defs.rack_nodes(t))
            .collect::<Option<Vec<_>>>()
            .and_then(|nodes| {
                nodes
                    .into_iter()
                    .flatten()
                    .map(|node| match self.ctx.type_to_mir(&node) {
                        MirType::Struct(sid) => Some(sid),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()
            });
        crate::NodesGone::Left(layouts)
    }

    /// Cut every rack `value` reaches loose from this task as it leaves for
    /// another (mem.racks/RK24): itself, a field, an element of a `Vec` or
    /// `Map`, an enum payload, a `Heap` block. The runtime walks the value
    /// with the owned-entry map codegen reads off its type, and an `any I`
    /// box with the one its vtable carries (#2291).
    pub(super) fn sever_racks(&mut self, value: MirOperand, checked: &rask_types::Type) {
        if !self.ctx.type_defs.cut_on_crossing(checked) {
            return;
        }
        // To this side the nodes are gone, as if freed: a local link into
        // them is dead after the cut (E0328).
        let mut func = FunctionRef::borrowing("rask_owned_sever");
        func.nodes_gone = Some(self.left_nodes(&[checked]));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call { dst: None, func, args: vec![value] }));
    }

    /// A task block: `spawn { … }`, `Thread.spawn { … }`, `ThreadPool.spawn { … }`.
    ///
    /// The block is lowered as the carrying closure the parser wrapped it in,
    /// and the closure goes to the runtime entry for its target, with the flag
    /// saying whether the word the task hands back is a box the runtime owns
    /// (#963).
    pub(super) fn lower_spawn(
        &mut self,
        expr: &Expr,
        target: rask_ast::expr::SpawnTarget,
        args: &[rask_ast::expr::CallArg],
        body: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let rask_ast::expr::ExprKind::Closure { params, ret_ty, body: block } = &body.kind else {
            return Err(LoweringError::InvalidConstruct(
                "a task block's body is the closure the parser builds".to_string(),
            ));
        };
        // A closure value the block captures carries what it captured out of
        // sight of the checker. One holding a link or a `Local` box would hand
        // it to the task, so each is asked before the task starts (#1356).
        let borrows = !self.ctx.escaping_closures.contains(&body.id);
        for local in self.captured_closure_values(block, params).into_iter().filter(|_| !borrows) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                // Reads a closure's header before a task block captures it, and
                // keeps nothing of it.
                func: FunctionRef::shaped(
                    "rask_closure_refuse_crossing",
                    rask_stdlib::mir_metadata::CallShape::no_receiver().eager_callback(),
                ),
                args: vec![MirOperand::Local(local)],
            }));
        }
        let role = if borrows { TaskRole::Borrowing } else { TaskRole::Carrying };
        let (task, _) = self.lower_closure_expecting(
            params, ret_ty.as_ref(), block, !borrows, &[], Some(body.id), role,
        )?;
        let task_value = task.clone();
        let boxes_result = self.spawn_result_boxed;
        let entry = match target {
            rask_ast::expr::SpawnTarget::Green => crate::TASK_ENTRIES[0],
            rask_ast::expr::SpawnTarget::Thread => crate::TASK_ENTRIES[1],
            rask_ast::expr::SpawnTarget::Pool => crate::TASK_ENTRIES[2],
        };
        // `ThreadPool.spawn(requires_pool: false)`: with no pool, the task
        // runs right here (conc.async/S2). Written or not, the pool takes
        // the flag.
        let requires_pool = match args.first() {
            Some(a) => self.lower_expr(&a.expr)?.0,
            None => MirOperand::Constant(crate::operand::MirConst::Bool(true)),
        };
        let boxes = MirOperand::Constant(crate::operand::MirConst::Int(i64::from(boxes_result)));
        let (func, call_args) = if borrows {
            // The block points into this frame and lives in it; the task
            // doesn't own it, and a panic before the join waits for it.
            let which = match target {
                rask_ast::expr::SpawnTarget::Green => 0,
                rask_ast::expr::SpawnTarget::Thread => 1,
                rask_ast::expr::SpawnTarget::Pool => 2,
            };
            let which = MirOperand::Constant(crate::operand::MirConst::Int(which));
            (FunctionRef::runtime("rask_task_spawn_borrowed".to_string()), vec![which, task, boxes, requires_pool])
        } else if target == rask_ast::expr::SpawnTarget::Pool {
            (FunctionRef::keeping(entry, &[0]), vec![task, boxes, requires_pool])
        } else {
            (FunctionRef::keeping(entry, &[0]), vec![task, boxes])
        };
        let handle_ty = self.lookup_expr_type(expr).unwrap_or(MirType::Ptr);
        let handle = self.builder.alloc_temp(handle_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call { dst: Some(handle), func, args: call_args }));
        // The handle reaches into the block, and the block into the frame,
        // until the join: what it points at stays alive while the handle is.
        if borrows {
            self.builder.mark_points_into_args(handle);
            if let MirOperand::Local(closure) = task_value {
                self.builder.note_borrowing_task(handle, closure, expr.span);
            }
        } else if let MirOperand::Local(closure) = task_value {
            let sources = std::mem::take(&mut self.task_sources);
            self.builder.note_carrying_task(closure, expr.span, sources);
        }
        Ok((MirOperand::Local(handle), handle_ty))
    }

    /// The name the next closure `lower_closure_expecting` builds will get.
    fn next_closure_name(&self) -> String {
        format!("{}__closure_{}", self.parent_name, self.closure_counter)
    }


    /// The locals a task block captures that hold a function value, by the
    /// checker's type of the name where the block uses it.
    fn captured_closure_values(
        &self,
        block: &Expr,
        params: &[rask_ast::expr::ClosureParam],
    ) -> Vec<LocalId> {
        let captured: std::collections::HashMap<String, LocalId> = self
            .collect_free_vars(block, params)
            .into_iter()
            .map(|v| (v.name, v.outer))
            .collect();
        let mut out = Vec::new();
        rask_ast::visit::walk_expr(block, &mut |e| {
            let rask_ast::expr::ExprKind::Ident(name) = &e.kind else { return };
            let Some(&local) = captured.get(name) else { return };
            let is_fn = self
                .ctx
                .lookup_raw_type(e.id)
                .is_some_and(|t| matches!(&*t, rask_types::Type::Fn { .. }));
            if is_fn && !out.contains(&local) {
                out.push(local);
            }
        });
        out
    }

    /// Build the one-word entry point for a spawned closure whose result is
    /// wider than a word, and return its name.
    ///
    /// Same environment pointer, forwarded untouched — the captures the caller
    /// already built are still the ones the real closure reads.
    fn synthesize_spawn_box_thunk(&mut self, closure: crate::FuncId, closure_name: &str, ret: &MirType) -> crate::FuncId {
        let thunk_name = format!("{closure_name}__spawn_box");
        let thunk = self.ctx.fresh_func();
        let mut b = BlockBuilder::new(thunk, thunk_name, MirType::I64);
        let env = b.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);

        let value = b.alloc_local("__value".to_string(), ret.clone());
        b.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(value),
            func: FunctionRef::func(closure),
            args: vec![MirOperand::Local(env)],
        }));

        let boxed = b.alloc_local("__boxed".to_string(), MirType::Ptr);
        b.push_stmt(super::alloc_block_for(boxed, rask_layout::size_of(ret, self.ctx.target()), ret, self.ctx.target()));
        b.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: boxed,
            offset: 0,
            value: MirOperand::Local(value),
            store_size: rask_layout::size_of(ret, self.ctx.target()),
            field: None,
        }));
        b.terminate(MirTerminator::dummy(MirTerminatorKind::Return {
            value: Some(MirOperand::Local(boxed)),
        }));

        self.synthesized_functions.push(b.finish());
        thunk
    }

    /// A carrying closure's own clone function, when one of the values it
    /// carries has a clone that runs Rask code: a written `clone`, a derived
    /// one that reaches such, an `any I` box's, a carried closure's own
    /// (mem.closures/CV4). Cloning the closure by copying its bytes and
    /// taking references skipped that code, so the copy shared what the
    /// value's clone meant to copy (#2531).
    ///
    /// It runs after the runtime copied the environment's bytes, with the
    /// copy's environment and the source's. Each carried value with such a
    /// clone is cloned into the copy; every other carried value takes
    /// references of its own, as the whole environment's would without the
    /// function. What the environment only points at, and plain data, the
    /// byte copy already did.
    fn synthesize_closure_clone(
        &mut self,
        closure_name: &str,
        at: rask_ast::Span,
        captures: &[crate::ClosureCapture],
        capture_types: &[Option<rask_types::Type>],
    ) -> Result<Option<crate::FuncId>, LoweringError> {
        // A carried capture that can't be cloned at all makes the program
        // wrong, and the closure check refuses it (E0976); there is nothing
        // to build a clone from.
        let uncloneable = captures.iter().zip(capture_types).any(|(c, t)| {
            !c.by_ref && !c.copy && !c.lent && t.as_ref().is_some_and(|t| !self.ctx.cloneable(t))
        });
        if uncloneable {
            return Ok(None);
        }
        // Every slot the environment owns, a copied string or a lent closure
        // it holds a clone of as much as a value moved in: with a clone
        // function the runtime walks none of them itself, so each gets its
        // type's clone here or the reference the runtime's walk would take.
        let carried: Vec<(&crate::ClosureCapture, MirType, Option<rask_types::Type>)> = captures
            .iter()
            .zip(capture_types)
            .filter(|(c, _)| !c.by_ref)
            .filter_map(|(c, t)| {
                let owns = c.owns.clone()?;
                let by_code = t
                    .clone()
                    .filter(|t| !c.copy && !c.lent && self.ctx.type_defs.clone_runs_program_code(t));
                Some((c, owns, by_code))
            })
            .collect();
        if carried.iter().all(|(_, _, by_code)| by_code.is_none()) {
            return Ok(None);
        }
        let id = self.ctx.fresh_func();
        let b = BlockBuilder::new(id, format!("{closure_name}__clone"), MirType::Void);
        let saved = std::mem::replace(&mut self.builder, b);
        let copy = self.builder.add_param("__copy_env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);
        let src = self.builder.add_param("__src_env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);
        let result = self.fill_closure_clone(copy, src, at, &carried);
        let mut b = std::mem::replace(&mut self.builder, saved);
        result?;
        b.terminate(MirTerminator::new(MirTerminatorKind::Return { value: None }, at));
        let mut f = b.finish();
        f.span = at;
        self.synthesized_functions.push(f);
        Ok(Some(id))
    }

    fn fill_closure_clone(
        &mut self,
        copy: crate::LocalId,
        src: crate::LocalId,
        at: rask_ast::Span,
        carried: &[(&crate::ClosureCapture, MirType, Option<rask_types::Type>)],
    ) -> Result<(), LoweringError> {
        // Two passes. The first runs every clone that is program code and
        // keeps what each gives in this frame, where a panic releases it;
        // the second, which runs none, writes them into the copy and has the
        // other parts take their references. Writing as it went, a panic in
        // the second capture's clone left the first's clone in a copy nobody
        // would free (the runtime frees a copy whose function panicked as
        // bare bytes, `closure_copy`).
        let mut writes = Vec::new();
        for (cap, ty, by_code) in carried {
            let Some(checked) = by_code else {
                writes.push(CopyWrite::Retain { offset: cap.offset, ty: ty.clone() });
                continue;
            };
            // Read where it lies in the source, which keeps it: the clones
            // below only borrow it.
            let value = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::LoadCapture {
                dst: value,
                env_ptr: src,
                offset: cap.offset,
                access: crate::CaptureAccess::Value,
            }));
            self.builder.borrow_capture(crate::BorrowedCapture {
                local: value,
                closure_at: at,
                ty: self.ctx.type_defs.display_type_names(checked).to_string(),
                linear: false,
                carried: false,
                cloneable: true,
                param: None,
                callers: false,
            });
            self.clone_capture_part(value, checked, ty, cap.offset, &mut writes)?;
        }
        self.write_copy(copy, writes);
        Ok(())
    }

    /// The second pass: put each write into the copy.
    fn write_copy(&mut self, copy: crate::LocalId, writes: Vec<CopyWrite>) {
        for write in writes {
            match write {
                CopyWrite::Retain { offset, ty } => self.retain_capture_part(copy, offset, &ty),
                CopyWrite::Store { offset, cloned, ty } => self.store_capture_part(copy, offset, cloned, &ty),
                CopyWrite::Sides { tag, ok, err } => {
                    let err_blk = self.builder.create_block();
                    let ok_blk = self.builder.create_block();
                    let done = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: MirOperand::Local(tag),
                        then_block: err_blk,
                        else_block: ok_blk,
                    }));
                    for (blk, side) in [(ok_blk, ok), (err_blk, err)] {
                        self.builder.switch_to_block(blk);
                        self.write_copy(copy, side);
                        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done }));
                    }
                    self.builder.switch_to_block(done);
                }
            }
        }
    }

    /// The copy's bytes at `copy + offset`, a part of type `ty`, take
    /// references of their own: what the runtime's walk of the slots does
    /// without a clone function.
    fn retain_capture_part(&mut self, copy: crate::LocalId, offset: u32, ty: &MirType) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: crate::runtime_ops::closure_retain_slot(),
            args: vec![
                MirOperand::Local(copy),
                MirOperand::Constant(crate::MirConst::Int(i64::from(offset))),
                crate::elem_strs::capture_slot(ty.clone()),
            ],
        }));
    }

    /// Clone `value`, a carried value or a part of one, for the copy at
    /// `offset`, over the bytes the runtime already copied there: the clone
    /// is made now and its write into the copy queued on `writes`.
    ///
    /// A tuple, optional, result or array is cloned part by part, here: a
    /// part whose clone runs program code through that clone, any other by
    /// taking references in place. None of them declares a `clone` to call,
    /// and a generic body's `(T, i64)` only becomes `(Wrap, i64)` at its
    /// instance, after the checker wrote what it writes for wrappers.
    fn clone_capture_part(
        &mut self,
        value: crate::LocalId,
        checked: &rask_types::Type,
        ty: &MirType,
        offset: u32,
        writes: &mut Vec<CopyWrite>,
    ) -> Result<(), LoweringError> {
        use rask_types::Type;
        if !self.ctx.type_defs.clone_runs_program_code(checked) {
            writes.push(CopyWrite::Retain { offset, ty: ty.clone() });
            return Ok(());
        }
        let target = self.ctx.target();
        match (checked, ty) {
            (Type::Tuple(parts), MirType::Tuple(fields)) if parts.len() == fields.len() => {
                let offsets = rask_layout::tuple_offsets(fields, target);
                for (i, (part, field)) in parts.iter().zip(fields).enumerate() {
                    let size = rask_layout::size_of(field, target);
                    let held = self.builder.alloc_temp(field.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: held,
                        rvalue: MirRValue::Field {
                            base: MirOperand::Local(value),
                            field_index: i as u32,
                            byte_offset: Some(offsets[i]),
                            access: crate::FieldAccess::for_field(field, size),
                        },
                    }));
                    self.clone_capture_part(held, part, field, offset + offsets[i], writes)?;
                }
                Ok(())
            }
            (Type::Array { elem, .. }, MirType::Array { elem: elem_ty, len }) => {
                let size = rask_layout::size_of(elem_ty.as_ref(), target);
                for i in 0..*len {
                    let held = self.builder.alloc_temp((**elem_ty).clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: held,
                        rvalue: MirRValue::Field {
                            base: MirOperand::Local(value),
                            field_index: i,
                            byte_offset: Some(i * size),
                            access: crate::FieldAccess::for_field(elem_ty, size),
                        },
                    }));
                    self.clone_capture_part(held, elem, elem_ty, offset + i * size, writes)?;
                }
                Ok(())
            }
            // `T?` and `T or E`: only the side the tag names holds a value.
            // A niche option's payload is a link or a raw pointer, whose
            // clone never runs program code, so it never gets here.
            (Type::Result { ok, err }, MirType::Option(_) | MirType::Result { .. }) => {
                let (ok_ty, err_ty) = match ty {
                    MirType::Option(inner) => ((**inner).clone(), None),
                    MirType::Result { ok, err } => ((**ok).clone(), Some((**err).clone())),
                    _ => unreachable!(),
                };
                let payload_at = offset + rask_layout::payload_offset_of(ty, target);
                let tag = self.builder.alloc_temp(MirType::U8);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: tag,
                    rvalue: MirRValue::EnumTag { value: MirOperand::Local(value) },
                }));
                let err_blk = self.builder.create_block();
                let ok_blk = self.builder.create_block();
                let done = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(tag),
                    then_block: err_blk,
                    else_block: ok_blk,
                }));
                // The second pass branches on the same tag, so a side's
                // clone is written only where it was made.
                let sides = [(ok_blk, Some((ok.as_ref(), ok_ty))), (err_blk, err_ty.map(|t| (err.as_ref(), t)))];
                let mut side_writes = [Vec::new(), Vec::new()];
                for ((blk, side), out) in sides.into_iter().zip(side_writes.iter_mut()) {
                    self.builder.switch_to_block(blk);
                    if let Some((part, part_ty)) = side {
                        let held = self.builder.alloc_temp(part_ty.clone());
                        let rvalue = self.payload_field(MirOperand::Local(value), ty, &part_ty);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: held, rvalue }));
                        self.clone_capture_part(held, part, &part_ty, payload_at, out)?;
                    }
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done }));
                }
                self.builder.switch_to_block(done);
                let [ok, err] = side_writes;
                writes.push(CopyWrite::Sides { tag, ok, err });
                Ok(())
            }
            (_, MirType::InterfaceObject { interface_name }) => {
                let idx = self
                    .ctx
                    .interface_methods
                    .get(interface_name)
                    .and_then(|methods| methods.iter().position(|m| m == "clone"))
                    .ok_or_else(|| {
                        LoweringError::InvalidConstruct(format!(
                            "closure clone: `any {interface_name}` has no `clone` slot"
                        ))
                    })?;
                let cloned = self.builder.alloc_temp(ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::InterfaceCall {
                    dst: Some(cloned),
                    interface_object: value,
                    method_name: "clone".to_string(),
                    vtable_offset: crate::vtable_layout::method_offset(idx),
                    args: Vec::new(),
                    mutated: Vec::new(),
                    taken: Vec::new(),
                    takes_receiver: false,
                }));
                writes.push(CopyWrite::Store { offset, cloned, ty: ty.clone() });
                Ok(())
            }
            _ => {
                let cloned = self.clone_one(value, checked, ty)?;
                writes.push(CopyWrite::Store { offset, cloned, ty: ty.clone() });
                Ok(())
            }
        }
    }

    fn store_capture_part(&mut self, copy: crate::LocalId, offset: u32, cloned: crate::LocalId, ty: &MirType) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: copy,
            offset,
            value: MirOperand::Local(cloned),
            store_size: rask_layout::size_of(ty, self.ctx.target()),
            field: None,
        }));
    }


    /// Collect free variables from a block of statements (no params to bind).
    pub(super) fn collect_free_vars_block(
        &self,
        body: &[Stmt],
    ) -> Vec<FreeVar> {
        let mut free = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let bound = std::collections::HashSet::new();
        self.walk_free_vars_block(body, &bound, &mut seen, &mut free);
        free
    }

    /// Check if a closure body contains bare return statements (return without value).
    fn body_has_bare_return(expr: &rask_ast::expr::Expr) -> bool {
        use rask_ast::expr::ExprKind;
        match &expr.kind {
            ExprKind::Block(stmts) => stmts.iter().any(|s| Self::stmt_has_bare_return(s)),
            ExprKind::If { then_branch, else_branch, .. }
            | ExprKind::IfLet { then_branch, else_branch, .. } => {
                Self::body_has_bare_return(then_branch)
                || else_branch.as_ref().map_or(false, |e| Self::body_has_bare_return(e))
            }
            _ => false,
        }
    }

    fn stmt_has_bare_return(stmt: &rask_ast::stmt::Stmt) -> bool {
        use rask_ast::stmt::StmtKind;
        match &stmt.kind {
            StmtKind::Return(None) => true,
            StmtKind::Expr(e) => Self::body_has_bare_return(e),
            _ => false,
        }
    }
}

/// Whether a closure being lowered is a task's body, and if so how it holds
/// what it names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskRole {
    NotTask,
    /// Takes copies; the task may outlive the frame (conc.async/S5).
    Carrying,
    /// Points into a frame that joins it before it ends.
    Borrowing,
}

/// A write into a closure copy that its clone function makes once every
/// clone that is program code has run (`fill_closure_clone`).
enum CopyWrite {
    /// The part at `offset` takes references of its own.
    Retain { offset: u32, ty: MirType },
    /// The clone made into `cloned` goes to `offset`.
    Store { offset: u32, cloned: crate::LocalId, ty: MirType },
    /// The writes of an optional's or result's two sides, by its tag: `ok`
    /// where it is zero.
    Sides { tag: crate::LocalId, ok: Vec<CopyWrite>, err: Vec<CopyWrite> },
}
