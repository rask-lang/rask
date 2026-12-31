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

    /// A `[T]` value from its two words, pointing into `source`.
    fn build_view(&mut self, ptr: MirOperand, len: MirOperand, source: &MirOperand) -> TypedOperand {
        let (_, word_size) = self.word_ty();
        let ty = MirType::array_view(self.ctx.target());
        let view = self.builder.alloc_temp(ty.clone());
        self.builder.note_array_view(view, crate::analysis::uses::operand_local(source));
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
            Some((ptr, len)) => self.build_view(MirOperand::Local(ptr), MirOperand::Local(len), &op),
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

    pub(super) fn cast_u64(&mut self, op: MirOperand) -> MirOperand {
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
        // A fixed array is cut where it lives. Read as a value, a field or an
        // element is copied into a temporary first, and a `mutate` cut wrote
        // into the copy.
        let placed = match src {
            Type::Array { .. } => self.place_addr(object)?.filter(|(_, ty)| matches!(ty, MirType::Array { .. })),
            _ => None,
        };
        let (op, op_ty) = match placed {
            Some(p) => p,
            None => self.lower_expr(object)?,
        };
        let Some((ptr, len)) = self.run_parts(op.clone(), &op_ty, &src) else {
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
        Ok(Some(self.build_view(MirOperand::Local(first), count, &op)))
    }

    /// `xs[i]` on a `[T]`: the element at `i`, still the source's, after a
    /// check against the view's own length.
    /// The first element's address and a bounds-checked position in `object`.
    fn view_position(&mut self, object: &Expr, index: &Expr, elem: &Type) -> Result<(LocalId, MirOperand), LoweringError> {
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
        Ok((ptr, at))
    }

    /// `xs[i] = x` through a writable `[T]` (AR6): a store at the element's
    /// address. `old` is the type of the value the slot gives back, if any.
    pub(super) fn lower_view_store(
        &mut self,
        object: &Expr,
        index: &Expr,
        elem: &Type,
        value: MirOperand,
        old: Option<MirType>,
    ) -> Result<(), LoweringError> {
        let elem_ty = self.ctx.type_to_mir(elem);
        self.refuse_view_links(&elem_ty, elem)?;
        let (ptr, at) = self.view_position(object, index, elem)?;
        let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
        if let Some(old) = old {
            let scaled = self.binop(BinOp::Mul, at.clone(), MirOperand::Constant(MirConst::Int(elem_size as i64)), MirType::I64);
            let addr = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: addr,
                rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(ptr), right: scaled },
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ReleaseSlot { addr, offset: 0, ty: old }));
        }
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ArrayStore {
            base: ptr,
            index: at,
            elem_size,
            inline: elem_ty.stored_inline_in_array(),
            value,
        }));
        Ok(())
    }

    /// The address of `object[index]`, for a write into part of the element.
    pub(super) fn view_slot(&mut self, object: &Expr, index: &Expr, elem: &Type) -> Result<(LocalId, MirType), LoweringError> {
        let elem_ty = self.ctx.type_to_mir(elem);
        self.refuse_view_links(&elem_ty, elem)?;
        let (ptr, at) = self.view_position(object, index, elem)?;
        let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
        let scaled = self.binop(BinOp::Mul, at, MirOperand::Constant(MirConst::Int(elem_size as i64)), MirType::I64);
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(ptr), right: scaled },
        }));
        Ok((addr, elem_ty))
    }

    /// A link slot in a `Vec` keeps its edge record through the vector
    /// (`rask_link_set_in_vec`), so a later grow can move it. A view doesn't
    /// know which vector it was cut from, so it can't write one.
    pub(super) fn refuse_view_links(&self, elem_ty: &MirType, elem: &Type) -> Result<(), LoweringError> {
        if elem_ty.is_link_slot() || self.ctx.struct_carries_links(elem_ty) {
            let names = self.ctx.type_names;
            let elem = elem.to_type_expr(&|id| names.get(&id).cloned().unwrap_or_else(|| "_".to_string()));
            return Err(LoweringError::InvalidConstruct(format!(
                "writing an element that holds a link through a `[{elem}]` isn't supported yet; \
                 write through the vector it was cut from"
            )));
        }
        Ok(())
    }

    pub(super) fn lower_view_index(&mut self, object: &Expr, index: &Expr, elem: &Type) -> Result<TypedOperand, LoweringError> {
        let (ptr, at) = self.view_position(object, index, elem)?;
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

/// One end of a cut as AR8 compares it: an integer constant or a name.
#[derive(PartialEq)]
enum Bound<'e> {
    Int(i64),
    Name(&'e str),
}

/// `v[a..b]` as AR8 reads it: the source and both ends, `None` for an end
/// it can't compare (`..` to the end, or an expression).
struct Cut<'e> {
    source: &'e Expr,
    start: Option<Bound<'e>>,
    end: Option<Bound<'e>>,
}

fn bound(expr: &Expr) -> Option<Bound<'_>> {
    match &expr.kind {
        ExprKind::Int(n, _) => i64::try_from(*n).ok().map(Bound::Int),
        ExprKind::Ident(name) => Some(Bound::Name(name)),
        // Desugar converts a bound that isn't a `usize` (`v[..h]` with `h: i64`).
        ExprKind::Unwrap { expr, .. } => match &expr.kind {
            ExprKind::Convert { expr, .. } => bound(expr),
            _ => None,
        },
        _ => None,
    }
}

fn cut(expr: &Expr) -> Option<Cut<'_>> {
    let ExprKind::MethodCall { object, method, args, .. } = &expr.kind else { return None };
    let [start, end, through] = args.as_slice() else { return None };
    if method != rask_ast::operators::SLICE_METHOD {
        return None;
    }
    // `..=h` and `h..` share `h`, so an inclusive range is never known.
    if !matches!(through.expr.kind, ExprKind::Bool(false)) {
        return None;
    }
    Some(Cut { source: object, start: bound(&start.expr), end: bound(&end.expr) })
}

/// Whether evaluating `expr` can change a local: a call other than a cut, or
/// a block, whose statements may assign.
fn changes_something(expr: &Expr) -> bool {
    let mut found = false;
    rask_ast::visit::walk_expr(expr, &mut |e| {
        found |= match &e.kind {
            ExprKind::Call { .. } | ExprKind::Block(_) => true,
            ExprKind::MethodCall { method, .. } => method != rask_ast::operators::SLICE_METHOD,
            _ => false,
        };
    });
    found
}

fn same_place(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Ident(x), ExprKind::Ident(y)) => x == y,
        (ExprKind::Field { object: x, field: f, .. }, ExprKind::Field { object: y, field: g, .. }) => {
            f == g && same_place(x, y)
        }
        _ => false,
    }
}

/// AR8: whether two cuts are known not to overlap without running anything.
/// Bounds that are integer constants, or an end and a start that are the
/// same name or constant (`..h` and `h..`). An empty range overlaps nothing.
///
/// `names_hold` says every name reads the same in both cuts, so nothing
/// is known when it doesn't: `f(mutate v[h..bump(mutate h)], mutate v[0..h])`
/// reads `h` before and after, and in `with v[..k] as a, w[0] as k, v[k..]
/// as b` the second `k` is the binding, not the first.
fn known_disjoint(a: &Expr, b: &Expr, names_hold: bool) -> bool {
    if !names_hold {
        return false;
    }
    let (Some(a), Some(b)) = (cut(a), cut(b)) else { return false };
    if !same_place(a.source, b.source) {
        return false;
    }
    let empty = |c: &Cut| c.start.is_some() && c.start == c.end;
    if empty(&a) || empty(&b) {
        return true;
    }
    let meets = |x: &Option<Bound>, y: &Option<Bound>| x.is_some() && x == y;
    if meets(&a.end, &b.start) || meets(&b.end, &a.start) {
        return true;
    }
    let before = |x: &Option<Bound>, y: &Option<Bound>| matches!((x, y), (Some(Bound::Int(e)), Some(Bound::Int(s))) if e <= s);
    before(&a.end, &b.start) || before(&b.end, &a.start)
}

impl<'a> MirLowerer<'a> {
    /// AR6: two writable `[T]` arguments of one call must not share an
    /// element, or the callee would hold two names for one slot. Settled
    /// here when AR8 can tell from the bounds; otherwise checked on entry.
    pub(super) fn guard_disjoint_views(&mut self, args: &[(&CallArg, MirOperand)]) {
        let view_ty = MirType::array_view(self.ctx.target());
        // (expr, operand, element, writable) for every `[T]` argument. A
        // read-only one is compared against the writable ones: the callee
        // would see writes through one name show up in the other.
        let views: Vec<(&Expr, MirOperand, Type, bool)> = args
            .iter()
            .filter(|(_, op)| matches!(op, MirOperand::Local(l) if self.builder.local_type(*l).as_ref() == Some(&view_ty)))
            .filter_map(|(a, op)| {
                let elem = match self.checked_type_of(&a.expr)? {
                    Type::ArrayView(e) => *e,
                    other => self.collection_elem_type(&other)?,
                };
                Some((&a.expr, op.clone(), elem, a.mode == rask_ast::expr::ArgMode::Mutate))
            })
            .collect();
        let names_hold = !args.iter().any(|(a, _)| changes_something(&a.expr));
        self.guard_views_disjoint(&views, names_hold, false);
    }

    /// AR7/AR8: the cuts one `with` binds are each writable, so no two may
    /// share an element, and no element binding may sit inside a cut: an
    /// element binding counts as the range `i..i+1`. `elements` are the
    /// element bindings' sources and slots; `names` are every binding's name,
    /// which shadows an outer name in the bindings after it.
    pub(super) fn guard_with_cuts_disjoint(&mut self, cuts: &[(&Expr, MirOperand)], elements: &[(&Expr, LocalId)], names: &[&str]) {
        let views: Vec<(&Expr, MirOperand, Type, bool)> = cuts
            .iter()
            .filter_map(|(e, op)| match self.checked_type_of(e)? {
                Type::ArrayView(elem) => Some((*e, op.clone(), *elem, true)),
                _ => None,
            })
            .collect();
        let mentions_binding = |e: &Expr| {
            let mut found = false;
            rask_ast::visit::walk_expr(e, &mut |x| {
                found |= matches!(&x.kind, ExprKind::Ident(n) if names.contains(&n.as_str()));
            });
            found
        };
        let names_hold = !cuts.iter().any(|(e, _)| changes_something(e) || mentions_binding(e));
        self.guard_views_disjoint(&views, names_hold, true);
        let view_ty = MirType::array_view(self.ctx.target());
        for (cut, op, elem, _) in &views {
            for (source, slot) in elements {
                if self.checked_type_of(source).as_ref() != Some(elem) {
                    continue;
                }
                let src = Type::ArrayView(Box::new(elem.clone()));
                let (ap, al) = self.run_parts(op.clone(), &view_ty, &src).expect("a `[T]` has parts");
                let size = rask_layout::size_of(&self.ctx.type_to_mir(elem), self.ctx.target());
                let at = rask_ast::Span::new(cut.span.start.min(source.span.start), cut.span.end.max(source.span.end));
                self.builder.push_stmt(MirStmt::new(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::runtime("rask_views_disjoint".to_string()),
                    args: vec![
                        MirOperand::Local(ap),
                        MirOperand::Local(al),
                        MirOperand::Local(*slot),
                        MirOperand::Constant(MirConst::Int(1)),
                        MirOperand::Constant(MirConst::Int(i64::from(size))),
                        MirOperand::Constant(MirConst::Int(1)),
                    ],
                }, at));
            }
        }
    }

    /// Each pair with a writable side and one element type either is known
    /// disjoint from its bounds or is compared on entry, panicking on overlap.
    fn guard_views_disjoint(&mut self, views: &[(&Expr, MirOperand, Type, bool)], names_hold: bool, in_with: bool) {
        let view_ty = MirType::array_view(self.ctx.target());
        for (i, (a, a_op, elem, a_writes)) in views.iter().enumerate() {
            for (b, b_op, b_elem, b_writes) in &views[i + 1..] {
                // Runs of different element types can't be one run.
                if !(*a_writes || *b_writes) || elem != b_elem || known_disjoint(a, b, names_hold) {
                    continue;
                }
                let src = Type::ArrayView(Box::new(elem.clone()));
                let (ap, al) = self.run_parts(a_op.clone(), &view_ty, &src).expect("a `[T]` has parts");
                let (bp, bl) = self.run_parts(b_op.clone(), &view_ty, &src).expect("a `[T]` has parts");
                let size = rask_layout::size_of(&self.ctx.type_to_mir(elem), self.ctx.target());
                let at = rask_ast::Span::new(a.span.start, b.span.end);
                self.builder.push_stmt(MirStmt::new(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::runtime("rask_views_disjoint".to_string()),
                    args: vec![
                        MirOperand::Local(ap),
                        MirOperand::Local(al),
                        MirOperand::Local(bp),
                        MirOperand::Local(bl),
                        MirOperand::Constant(MirConst::Int(i64::from(size))),
                        MirOperand::Constant(MirConst::Int(i64::from(in_with))),
                    ],
                }, at));
            }
        }
    }
}
