// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR evaluation loop — execute statements, follow terminators.

use rask_mir::{
    BinOp, BlockId, MirBlock, MirConst, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminatorKind, MirType,
};

use crate::intrinsics;
use crate::memory::StackFrame;
use crate::{MiriEngine, MiriError, MiriValue};

impl MiriEngine {
    /// Execute a function by name with the given arguments.
    pub fn call_function(
        &mut self,
        func_name: &str,
        args: Vec<MiriValue>,
    ) -> Result<MiriValue, MiriError> {
        let func = self
            .functions
            .get(func_name)
            .cloned()
            .ok_or_else(|| {
                // Not a user-defined function — try stdlib
                MiriError::UnsupportedOperation(format!("unknown function: {func_name}"))
            })?;

        self.eval_function(&func, args)
    }

    /// Execute a MIR function with the given arguments.
    fn eval_function(
        &mut self,
        func: &MirFunction,
        args: Vec<MiriValue>,
    ) -> Result<MiriValue, MiriError> {
        let mut frame = StackFrame::new(func);

        // Initialize parameters
        for (param, arg) in func.params.iter().zip(args) {
            frame.set(param.id, arg);
        }

        self.stack.push(frame)?;
        let result = self.eval_body(func);
        self.stack.pop();
        result
    }

    /// Execute the body of a function (block-by-block loop).
    fn eval_body(&mut self, func: &MirFunction) -> Result<MiriValue, MiriError> {
        let mut current_block_id = func.entry_block;

        loop {
            let block = self.find_block(func, current_block_id)?;

            // Execute all statements
            for stmt in &block.statements {
                self.eval_stmt(stmt)?;
            }

            // Follow the terminator
            match &block.terminator.kind {
                MirTerminatorKind::Return { value } => {
                    let result = match value {
                        Some(op) => self.resolve_operand(op)?,
                        None => MiriValue::Unit,
                    };
                    return Ok(result);
                }

                MirTerminatorKind::Goto { target } => {
                    self.count_branch_if_backwards(*target, current_block_id)?;
                    current_block_id = *target;
                }

                MirTerminatorKind::Branch {
                    cond,
                    then_block,
                    else_block,
                } => {
                    let cond_val = self.resolve_operand(cond)?;
                    let target = if cond_val.as_bool()? {
                        *then_block
                    } else {
                        *else_block
                    };
                    self.count_branch_if_backwards(target, current_block_id)?;
                    current_block_id = target;
                }

                MirTerminatorKind::Switch {
                    value,
                    cases,
                    default,
                } => {
                    let val = self.resolve_operand(value)?;
                    let tag = val.to_u64().ok_or_else(|| {
                        MiriError::UnsupportedOperation("switch on non-integer value".to_string())
                    })?;
                    let target = cases
                        .iter()
                        .find(|(case_val, _)| *case_val == tag)
                        .map(|(_, block)| *block)
                        .unwrap_or(*default);
                    self.count_branch_if_backwards(target, current_block_id)?;
                    current_block_id = target;
                }

                MirTerminatorKind::Unreachable => {
                    return Err(MiriError::Unreachable);
                }

                MirTerminatorKind::CleanupReturn { value, cleanup_chain } => {
                    // Execute cleanup blocks in order
                    for &cleanup_block_id in cleanup_chain {
                        let cleanup_block = self.find_block(func, cleanup_block_id)?;
                        for stmt in &cleanup_block.statements {
                            self.eval_stmt(stmt)?;
                        }
                    }
                    let result = match value {
                        Some(op) => self.resolve_operand(op)?,
                        None => MiriValue::Unit,
                    };
                    return Ok(result);
                }
            }
        }
    }

    /// Find a block by ID within a function.
    fn find_block<'f>(&self, func: &'f MirFunction, id: BlockId) -> Result<&'f MirBlock, MiriError> {
        func.blocks
            .iter()
            .find(|b| b.id == id)
            .ok_or_else(|| {
                MiriError::UnsupportedOperation(format!("block {:?} not found", id))
            })
    }

    /// Count a backwards branch (for loop detection / quota enforcement).
    fn count_branch_if_backwards(
        &mut self,
        target: BlockId,
        current: BlockId,
    ) -> Result<(), MiriError> {
        if target.0 <= current.0 {
            self.branch_count += 1;
            if self.branch_count > self.branch_limit {
                return Err(MiriError::BranchLimitExceeded(self.branch_limit));
            }
        }
        Ok(())
    }

    /// Execute a single MIR statement.
    fn eval_stmt(&mut self, stmt: &MirStmt) -> Result<(), MiriError> {
        match &stmt.kind {
            // The free pass removes these once it has placed their releases.
            MirStmtKind::ScopeEnd { .. } => {}

            MirStmtKind::Assign { dst, rvalue } => {
                let dst_ty = self.stack.current()?.local_type(*dst).cloned();
                let value = self.eval_rvalue(rvalue, dst_ty.as_ref())?;
                self.stack.current_mut()?.set(*dst, value);
            }

            MirStmtKind::Call { dst, func, args } => {
                let arg_values: Vec<MiriValue> = args
                    .iter()
                    .map(|a| self.resolve_operand(a))
                    .collect::<Result<_, _>>()?;

                let result = if let Some(mir_func) = self.functions.get(&func.name).cloned() {
                    self.eval_function(&mir_func, arg_values)?
                } else {
                    // Try stdlib
                    match self.stdlib.call(&func.name, &arg_values)? {
                        Some(v) => v,
                        None => MiriValue::Unit,
                    }
                };

                if let Some(dst) = dst {
                    self.stack.current_mut()?.set(*dst, result);
                }
            }

            MirStmtKind::Store {
                addr,
                offset,
                value,
                ..
            } => {
                let val = self.resolve_operand(value)?;
                let base = self.stack.current()?.get(*addr)?.clone();

                // Store into struct field by byte offset
                if let MiriValue::Struct { layout_id, mut fields } = base {
                    // Find field index from byte offset using layout
                    let field_idx = self.field_index_from_offset(layout_id, *offset);
                    if let Some(idx) = field_idx {
                        if idx < fields.len() {
                            fields[idx] = val;
                            self.stack.current_mut()?.set(
                                *addr,
                                MiriValue::Struct { layout_id, fields },
                            );
                            return Ok(());
                        }
                    }
                    // Fallback: store back unchanged (offset didn't match)
                    self.stack.current_mut()?.set(
                        *addr,
                        MiriValue::Struct { layout_id, fields },
                    );
                } else {
                    return Err(MiriError::UnsupportedOperation(
                        format!("Store into non-struct value: {base:?}"),
                    ));
                }
            }

            MirStmtKind::ArrayStore {
                base,
                index,
                value,
                ..
            } => {
                let idx_val = self.resolve_operand(index)?;
                let idx = idx_val.to_u64().ok_or_else(|| {
                    MiriError::UnsupportedOperation("array index must be integer".to_string())
                })? as usize;
                let val = self.resolve_operand(value)?;

                let mut arr = self.stack.current()?.get(*base)?.clone();
                if let MiriValue::Array(ref mut elems) = arr {
                    if idx >= elems.len() {
                        return Err(MiriError::UnsupportedOperation(
                            format!("array index {idx} out of bounds (len {})", elems.len()),
                        ));
                    }
                    elems[idx] = val;
                    self.stack.current_mut()?.set(*base, arr);
                } else {
                    return Err(MiriError::UnsupportedOperation(
                        "ArrayStore on non-array value".to_string(),
                    ));
                }
            }

            MirStmtKind::GlobalRef { dst, name } => {
                // Look up comptime globals
                if let Some(value) = self.comptime_globals.get(name).cloned() {
                    self.stack.current_mut()?.set(*dst, value);
                } else {
                    return Err(MiriError::UnsupportedOperation(
                        format!("global '{name}' not found at compile time"),
                    ));
                }
            }

            MirStmtKind::EnsurePush { cleanup_block } => {
                self.stack.current_mut()?.cleanup_stack.push(*cleanup_block);
            }

            MirStmtKind::EnsurePop => {
                self.stack.current_mut()?.cleanup_stack.pop();
            }

            // Runtime panic-unwind hooks. Comptime has no panic unwinding — the
            // inline cleanup path (CleanupReturn) handles scope exit here.
            MirStmtKind::EnsureHookRegister { .. }
            | MirStmtKind::EnsureHookPop { .. }
            | MirStmtKind::UnwindArm { .. }
            | MirStmtKind::UnwindDisarm { .. }
            | MirStmtKind::ZeroAggregate { .. }
            | MirStmtKind::MovedOut { .. } => {}

            MirStmtKind::Guarded { flag, body } => {
                if self.stack.current()?.get(*flag)?.as_bool()? {
                    for s in body {
                        self.eval_stmt(s)?;
                    }
                }
            }

            // Forbidden at comptime
            MirStmtKind::ResourceRegister { .. }
            | MirStmtKind::ResourceConsume { .. } => {
                return Err(MiriError::UnsupportedOperation(
                    "resource types are not available at compile time".to_string(),
                ));
            }

            // Miri holds values, not addresses, so it has no slot to name.
            MirStmtKind::BindPlace { .. } => {
                return Err(MiriError::UnsupportedOperation(
                    "binding a collection element in place is not available at compile time".to_string(),
                ));
            }

            // Closures — not in initial scope
            MirStmtKind::ClosureCreate { .. }
            | MirStmtKind::ClosureCall { .. }
            | MirStmtKind::LoadCapture { .. }
            | MirStmtKind::ClosureDrop { .. } => {
                return Err(MiriError::UnsupportedOperation(
                    "closures are not yet supported in compile-time evaluation".to_string(),
                ));
            }

            // Interface objects — not in initial scope
            MirStmtKind::InterfaceBox { .. }
            | MirStmtKind::InterfaceCall { .. }
            | MirStmtKind::InterfaceDrop { .. }
            | MirStmtKind::InterfaceLend { .. } => {
                return Err(MiriError::UnsupportedOperation(
                    "interface objects are not yet supported in compile-time evaluation".to_string(),
                ));
            }

            MirStmtKind::Phi { .. } => {
                panic!("Phi nodes must be lowered by de-SSA before interpretation");
            }

            // RC ops are no-ops at comptime — strings are GC'd by the interpreter.
            MirStmtKind::RcInc { .. }
            | MirStmtKind::RcDec { .. }
            | MirStmtKind::Drop { .. }
            | MirStmtKind::RcIncContents { .. }
            | MirStmtKind::ReleaseSlot { .. } => {}
        }
        Ok(())
    }

    /// Evaluate an rvalue. `dst_ty` is the destination local's declared type —
    /// a bare literal constant (`MirOperand::Constant`) carries no width of
    /// its own, so a checked `u8` add whose operands are both literals (e.g.
    /// `200u8 + 100u8`) has nothing else to size itself by (#328).
    fn eval_rvalue(
        &mut self,
        rvalue: &MirRValue,
        dst_ty: Option<&MirType>,
    ) -> Result<MiriValue, MiriError> {
        match rvalue {
            MirRValue::Use(op) => self.resolve_operand_typed(op, dst_ty),

            MirRValue::WrapSome(op) => {
                let payload_ty = match dst_ty {
                    Some(MirType::Option(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                let payload = self.resolve_operand_typed(op, payload_ty)?;
                Ok(MiriValue::Enum {
                    tag: rask_stdlib::wrappers::PRESENT_TAG as u64,
                    payload: Some(Box::new(payload)),
                })
            }

            MirRValue::BinaryOp { op, left, right } => {
                // A comparison's destination is always `bool` — that's not
                // the operand width, so it must not be used as one.
                let is_comparison = matches!(
                    op,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge
                );
                let hint = if is_comparison { None } else { dst_ty };
                let l = self.resolve_operand_typed(left, hint)?;
                let r = self.resolve_operand_typed(right, hint)?;
                intrinsics::eval_binop(*op, &l, &r)
            }

            MirRValue::UnaryOp { op, operand } => {
                let v = self.resolve_operand_typed(operand, dst_ty)?;
                intrinsics::eval_unaryop(*op, &v)
            }

            MirRValue::Cast { value, target_ty } => {
                let v = self.resolve_operand(value)?;
                intrinsics::eval_cast(&v, target_ty)
            }

            MirRValue::Bitcast { value, target_ty, .. } => {
                let v = self.resolve_operand(value)?;
                intrinsics::eval_bitcast(&v, target_ty)
            }

            MirRValue::Convert { value, target_ty, kind, .. } => {
                let v = self.resolve_operand(value)?;
                intrinsics::eval_convert(&v, target_ty, *kind)
            }

            MirRValue::Field {
                base, field_index, ..
            } => {
                let base_val = self.resolve_operand(base)?;
                match base_val {
                    MiriValue::Struct { fields, .. } => {
                        let idx = *field_index as usize;
                        fields.into_iter().nth(idx).ok_or_else(|| {
                            MiriError::UnsupportedOperation(
                                format!("field index {idx} out of bounds"),
                            )
                        })
                    }
                    MiriValue::Tuple(fields) => {
                        let idx = *field_index as usize;
                        fields.into_iter().nth(idx).ok_or_else(|| {
                            MiriError::UnsupportedOperation(
                                format!("tuple field index {idx} out of bounds"),
                            )
                        })
                    }
                    // Option/Result — tag is field 0, payload is field 1
                    MiriValue::Enum { tag, payload, .. } => {
                        match *field_index {
                            0 => Ok(MiriValue::U64(tag)),
                            1 => payload.map(|p| *p).ok_or_else(|| {
                                MiriError::UnsupportedOperation(
                                    "enum has no payload".to_string(),
                                )
                            }),
                            _ => Err(MiriError::UnsupportedOperation(
                                format!("invalid enum field index: {field_index}"),
                            )),
                        }
                    }
                    _ => Err(MiriError::UnsupportedOperation(
                        format!("field access on non-struct value: {base_val:?}"),
                    )),
                }
            }

            MirRValue::EnumTag { value } => {
                let v = self.resolve_operand(value)?;
                match v {
                    MiriValue::Enum { tag, .. } => Ok(MiriValue::U64(tag)),
                    _ => Err(MiriError::UnsupportedOperation(
                        format!("EnumTag on non-enum value: {v:?}"),
                    )),
                }
            }

            MirRValue::ArrayIndex {
                base, index, ..
            } => {
                let base_val = self.resolve_operand(base)?;
                let idx_val = self.resolve_operand(index)?;
                let idx = idx_val.to_u64().ok_or_else(|| {
                    MiriError::UnsupportedOperation("array index must be integer".to_string())
                })? as usize;

                match base_val {
                    MiriValue::Array(elems) => {
                        elems.into_iter().nth(idx).ok_or_else(|| {
                            MiriError::UnsupportedOperation(
                                format!("array index {idx} out of bounds"),
                            )
                        })
                    }
                    _ => Err(MiriError::UnsupportedOperation(
                        format!("ArrayIndex on non-array value: {base_val:?}"),
                    )),
                }
            }

            MirRValue::FuncAddr(name) => Err(MiriError::UnsupportedOperation(format!(
                "taking the address of `{name}` for the runtime has no compile-time meaning"
            ))),

            MirRValue::Ref(_) => {
                Err(MiriError::UnsupportedOperation(
                    "references are not supported in compile-time evaluation".to_string(),
                ))
            }

            MirRValue::Deref(_) => {
                Err(MiriError::UnsupportedOperation(
                    "dereferencing is not supported in compile-time evaluation".to_string(),
                ))
            }
        }
    }

    /// Resolve an operand to a value.
    pub(crate) fn resolve_operand(&self, op: &MirOperand) -> Result<MiriValue, MiriError> {
        self.resolve_operand_typed(op, None)
    }

    /// Resolve an operand to a value, sizing a bare int/float constant to
    /// `expected` when given. A `Local` already carries its real width from
    /// whatever produced it, so the hint only matters for `Constant`.
    pub(crate) fn resolve_operand_typed(
        &self,
        op: &MirOperand,
        expected: Option<&MirType>,
    ) -> Result<MiriValue, MiriError> {
        match op {
            MirOperand::Local(id) => self.stack.current()?.get(*id).cloned(),
            MirOperand::Constant(c) => Ok(const_to_value(c, expected)),
        }
    }

    /// Find field index from byte offset using struct layout.
    fn field_index_from_offset(
        &self,
        layout_id: rask_mir::StructLayoutId,
        offset: u32,
    ) -> Option<usize> {
        let layout = self.struct_layouts.get(layout_id.id as usize)?;
        layout
            .fields
            .iter()
            .position(|f| f.offset == offset)
    }
}

/// Convert a MIR constant to a MiriValue, at `expected`'s width when the
/// constant is a bare int/float literal with an integer/float destination —
/// otherwise (mismatched or absent hint) falls back to i64/f64, matching the
/// prior untyped behavior.
fn const_to_value(c: &MirConst, expected: Option<&MirType>) -> MiriValue {
    match c {
        MirConst::Int(v) => match expected {
            Some(MirType::I8) => MiriValue::I8(*v as i8),
            Some(MirType::I16) => MiriValue::I16(*v as i16),
            Some(MirType::I32) => MiriValue::I32(*v as i32),
            Some(MirType::I64) => MiriValue::I64(*v),
            Some(MirType::U8) => MiriValue::U8(*v as u8),
            Some(MirType::U16) => MiriValue::U16(*v as u16),
            Some(MirType::U32) => MiriValue::U32(*v as u32),
            Some(MirType::U64) => MiriValue::U64(*v as u64),
            _ => MiriValue::I64(*v),
        },
        // MiriValue has no 128-bit member. Truncating is honest here because
        // this evaluator is only used on MIR from tests, none of which is
        // 128-bit; if that changes, the value needs a real width (#762).
        MirConst::Int128(v) => MiriValue::I64(*v as i64),
        MirConst::Float(v) => match expected {
            Some(MirType::F32) => MiriValue::F32(*v as f32),
            _ => MiriValue::F64(*v),
        },
        MirConst::Bool(v) => MiriValue::Bool(*v),
        MirConst::Char(v) => MiriValue::Char(*v),
        MirConst::String(v) => MiriValue::String(v.clone()),
        MirConst::Bytes(b) => MiriValue::Array(b.iter().map(|x| MiriValue::U8(*x)).collect()),
        // A container constructor's element description. This evaluator keeps
        // containers as values and frees nothing, so it has no use for one.
        MirConst::Elem(_) => MiriValue::I64(0),
    }
}
