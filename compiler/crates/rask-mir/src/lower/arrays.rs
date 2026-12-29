// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `[T]`, a view of a run of elements (type.arrays): two words, the first
//! element's address and the count. Built from a `Vec` or a fixed array,
//! cut with a range, indexed, walked.

use super::{LoweringError, MirLowerer, TypedOperand};
use crate::operand::{BinOp, MirConst};
use crate::{
    FieldAccess, FunctionRef, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator,
    MirTerminatorKind, MirType,
};
use rask_ast::expr::{CallArg, Expr, ExprKind};
use rask_types::Type;

impl<'a> MirLowerer<'a> {
    /// The element type when the checker typed `expr` as a `[T]`.
    pub(crate) fn view_elem_of(&self, expr: &Expr) -> Option<Type> {
        match self.checked_type_of(expr)? {
            Type::ArrayView(elem) => Some(*elem),
            _ => None,
        }
    }

    fn word_ty(&self) -> (MirType, u32) {
        let ty = MirType::usize_ty(self.ctx.target());
        let size = rask_layout::size_of(&ty, self.ctx.target());
        (ty, size)
    }

    fn is_vec_type(&self, ty: &Type) -> bool {
        super::MirContext::type_prefix(ty, self.ctx.type_names).is_some_and(|p| p.trim() == "Vec")
    }

    /// The first element's address and the count of the run `op` holds,
    /// read without copying. `src` is `op`'s checked type: a `Vec`, a fixed
    /// array or a `[T]`. `None` for anything else.
    pub(crate) fn run_parts(&mut self, op: MirOperand, op_ty: &MirType, src: &Type) -> Option<(LocalId, LocalId)> {
        let (word, word_size) = self.word_ty();
        let ptr = self.builder.alloc_temp(MirType::RawPtr);
        let len = self.builder.alloc_temp(word.clone());
        match src {
            Type::ArrayView(_) => {
                for (dst, index, offset) in [(ptr, 0, 0), (len, 1, word_size)] {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst,
                        rvalue: MirRValue::Field {
                            base: op.clone(),
                            field_index: index,
                            byte_offset: Some(offset),
                            access: FieldAccess::Sized(word_size),
                        },
                    }));
                }
            }
            Type::Array { .. } => {
                let MirType::Array { len: count, .. } = op_ty else { return None };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: ptr,
                    rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: op, right: MirOperand::Constant(MirConst::Int(0)) },
                }));
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: len,
                    rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(i64::from(*count)))),
                }));
            }
            _ if self.is_vec_type(src) => {
                for (dst, sym, declared) in [(ptr, "rask_vec_as_ptr", "Vec_as_ptr"), (len, "rask_vec_len", "Vec_len")] {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(dst),
                        // The pointer is into `op`'s buffer (mem.unsafe/PT1),
                        // so a resize or a return past `op` is caught.
                        func: FunctionRef { points_into_args: dst == ptr, ..FunctionRef::like(sym, declared) },
                        args: vec![op.clone()],
                    }));
                }
            }
            _ => return None,
        }
        Some((ptr, len))
    }

    /// A `[T]` value from its two words.
    fn build_view(&mut self, ptr: MirOperand, len: MirOperand) -> TypedOperand {
        let (_, word_size) = self.word_ty();
        let ty = MirType::array_view(self.ctx.target());
        let view = self.builder.alloc_temp(ty.clone());
        self.builder.note_array_view(view);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: view }));
        for (value, offset) in [(ptr, 0), (len, word_size)] {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: view,
                offset,
                value,
                store_size: word_size,
                field: None,
            }));
        }
        (MirOperand::Local(view), ty)
    }

    /// AR2: `op`, typed `src` by the checker, handed where a `[T]` is wanted.
    /// A `Vec` or fixed array passes as all of itself; a `[T]` as it is.
    pub(crate) fn whole_view(&mut self, op: MirOperand, op_ty: MirType, src: &Type) -> TypedOperand {
        if matches!(src, Type::ArrayView(_)) {
            return (op, op_ty);
        }
        match self.run_parts(op.clone(), &op_ty, src) {
            Some((ptr, len)) => self.build_view(MirOperand::Local(ptr), MirOperand::Local(len)),
            None => (op, op_ty),
        }
    }

    fn as_i64(&mut self, op: MirOperand) -> MirOperand {
        let dst = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Cast { value: op, target_ty: MirType::I64 },
        }));
        MirOperand::Local(dst)
    }

    fn binop(&mut self, op: BinOp, left: MirOperand, right: MirOperand, ty: MirType) -> MirOperand {
        let dst = self.builder.alloc_temp(ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::BinaryOp { op, left, right },
        }));
        MirOperand::Local(dst)
    }

    /// Unsigned `a <= b`: a negative number reads as a huge one, so one
    /// compare covers both ends.
    fn unsigned_le(&mut self, a: MirOperand, b: MirOperand) -> MirOperand {
        let a = self.cast_u64(a);
        let b = self.cast_u64(b);
        self.binop(BinOp::Le, a, b, MirType::Bool)
    }

    fn cast_u64(&mut self, op: MirOperand) -> MirOperand {
        let dst = self.builder.alloc_temp(MirType::U64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Cast { value: op, target_ty: MirType::U64 },
        }));
        MirOperand::Local(dst)
    }

    /// Continue when `cond` holds; otherwise call the panicking `func`.
    fn guard(&mut self, cond: MirOperand, func: &str, args: Vec<MirOperand>) {
        let fail = self.builder.create_block();
        let ok = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond,
            then_block: ok,
            else_block: fail,
        }));
        self.builder.switch_to_block(fail);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime(func.to_string()),
            args,
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.builder.switch_to_block(ok);
    }

    /// AR1: `xs[a..b]` on a `Vec`, fixed array or `[T]`. The `[T]` points
    /// into `xs`'s buffer; a cut past the end or backwards panics.
    pub(super) fn lower_view_cut(
        &mut self,
        expr: &Expr,
        object: &Expr,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let Some(Type::ArrayView(elem)) = self.checked_type_of(expr) else { return Ok(None) };
        let Some(src) = self.checked_type_of(object) else { return Ok(None) };
        let [start, end, through] = args else { return Ok(None) };
        let (op, op_ty) = self.lower_expr(object)?;
        let Some((ptr, len)) = self.run_parts(op, &op_ty, &src) else {
            return Err(LoweringError::InvalidConstruct("a range index on a value with no run of elements".into()));
        };
        let len = self.as_i64(MirOperand::Local(len));
        let (start_op, _) = self.lower_expr(&start.expr)?;
        let start_op = self.as_i64(start_op);
        let end_op = match &end.expr.kind {
            ExprKind::None => len.clone(),
            _ => {
                let (op, _) = self.lower_expr(&end.expr)?;
                let op = self.as_i64(op);
                match through.expr.kind {
                    // `..=m` names element `m` as the last one, so `m` must be
                    // an index. Checked before the `+ 1`, which wraps for `usize.MAX`.
                    ExprKind::Bool(true) => {
                        let below = self.cast_u64(op.clone());
                        let limit = self.cast_u64(len.clone());
                        let inside = self.binop(BinOp::Lt, below, limit, MirType::Bool);
                        self.guard(inside, "rask_panic_index", vec![op.clone(), len.clone()]);
                        self.binop(BinOp::Add, op, MirOperand::Constant(MirConst::Int(1)), MirType::I64)
                    }
                    _ => op,
                }
            }
        };
        let ordered = self.unsigned_le(start_op.clone(), end_op.clone());
        let inside = self.unsigned_le(end_op.clone(), len.clone());
        let fits = self.binop(BinOp::And, ordered, inside, MirType::Bool);
        self.guard(fits, "rask_panic_range", vec![start_op.clone(), end_op.clone(), len]);

        let elem_size = rask_layout::size_of(&self.ctx.type_to_mir(&elem), self.ctx.target());
        let skip = self.binop(BinOp::Mul, start_op.clone(), MirOperand::Constant(MirConst::Int(elem_size as i64)), MirType::I64);
        // A `rawptr`, not a `ptr`: the pointer check follows where a raw
        // pointer points, so a resize of `xs` or a return past it is caught.
        let first = self.builder.alloc_temp(MirType::RawPtr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: first,
            rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(ptr), right: skip },
        }));
        let (word, _) = self.word_ty();
        let count = self.binop(BinOp::Sub, end_op, start_op, MirType::I64);
        let count = {
            let dst = self.builder.alloc_temp(word.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::Cast { value: count, target_ty: word },
            }));
            MirOperand::Local(dst)
        };
        Ok(Some(self.build_view(MirOperand::Local(first), count)))
    }

    /// `xs[i]` on a `[T]`: the element at `i`, still the source's, after a
    /// check against the view's own length.
    pub(super) fn lower_view_index(&mut self, object: &Expr, index: &Expr, elem: &Type) -> Result<TypedOperand, LoweringError> {
        let (op, op_ty) = self.lower_expr(object)?;
        let src = Type::ArrayView(Box::new(elem.clone()));
        let (ptr, len) = self.run_parts(op, &op_ty, &src).expect("a `[T]` has parts");
        let at = self.lower_position(index)?;
        let at = self.as_i64(at);
        let len = self.as_i64(MirOperand::Local(len));
        let below = self.cast_u64(at.clone());
        let limit = self.cast_u64(len.clone());
        let inside = self.binop(BinOp::Lt, below, limit, MirType::Bool);
        self.guard(inside, "rask_panic_index", vec![at.clone(), len]);
        let elem_ty = self.ctx.type_to_mir(elem);
        let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
        let result = self.builder.alloc_temp(elem_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::ArrayIndex {
                base: MirOperand::Local(ptr),
                index: at,
                elem_size,
                inline: elem_ty.stored_inline_in_array(),
            },
        }));
        // The source still holds the element (mem.ownership/O14).
        self.builder.note_lent_answer(result);
        Ok((MirOperand::Local(result), elem_ty))
    }

    /// `len` and `is_empty` on a `[T]` (AR11): the second word.
    pub(super) fn lower_view_method(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        if !args.is_empty() || !matches!(method, "len" | "is_empty") {
            return Ok(None);
        }
        let Some(elem) = self.view_elem_of(object) else { return Ok(None) };
        let (op, op_ty) = self.lower_expr(object)?;
        let src = Type::ArrayView(Box::new(elem));
        let (_, len) = self.run_parts(op, &op_ty, &src).expect("a `[T]` has parts");
        let (word, _) = self.word_ty();
        Ok(Some(match method {
            "len" => (MirOperand::Local(len), word),
            _ => {
                let empty = self.binop(BinOp::Eq, MirOperand::Local(len), MirOperand::Constant(MirConst::Int(0)), MirType::Bool);
                (empty, MirType::Bool)
            }
        }))
    }
}
