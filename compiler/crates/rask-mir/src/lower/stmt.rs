// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Statement lowering.

use crate::FieldAccess;
use super::{LoopContext, LoweringError, MirLowerer};
use crate::{
    operand::{BinOp, MirConst},
    types::StructLayoutId,
    FunctionRef, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind,
    MirType,
};
use rask_ast::{
    expr::{Expr, ExprKind, Pattern, PatternKind, UnaryOp},
    stmt::{ForBinding, Stmt, StmtKind, TuplePat},
};

/// A range with its ctrl.ranges adapters already peeled off.
struct AdaptedRange<'e> {
    start: Option<&'e Expr>,
    end: Option<&'e Expr>,
    inclusive: bool,
    /// `None` means stride 1.
    step: Option<&'e Expr>,
    rev: bool,
}

impl<'a> MirLowerer<'a> {
    /// A `Vec<(A, B)>`'s element as a MIR tuple, for `for (a, b) in v`.
    fn vec_tuple_elem_type(&self, iter_expr: &Expr) -> Option<MirType> {
        use rask_types::{GenericArg, Type};
        let ty = self.ctx.lookup_raw_type(iter_expr.id)?;
        let args = match &*ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args,
            _ => return None,
        };
        let GenericArg::Type(elem) = args.first()? else { return None };
        let Type::Tuple(parts) = elem.as_ref() else { return None };
        Some(MirType::Tuple(
            parts.iter().map(|p| self.ctx.type_to_mir(p)).collect(),
        ))
    }

    /// The MIR types of a map's (key, value) pair, for iterating its entries.
    /// Falls back to two words when the checker didn't resolve `Map<K, V>`.
    fn map_entry_pair_types(&self, iter_expr: &Expr) -> Vec<MirType> {
        use rask_types::{GenericArg, Type};
        let pair = self.ctx.lookup_raw_type(iter_expr.id).and_then(|ty| {
            let args = match &*ty {
                Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args,
                _ => return None,
            };
            let mut out = Vec::new();
            for a in args.iter().take(2) {
                let GenericArg::Type(t) = a else { return None };
                out.push(self.ctx.type_to_mir(t));
            }
            (out.len() == 2).then_some(out)
        });
        pair.unwrap_or_else(|| vec![MirType::I64, MirType::I64])
    }

    /// Whether a delete can drop entries of the map being walked: its key or
    /// value reaches a link (mem.racks/RK15). Unresolved types count as yes.
    fn map_entries_can_drop(&self, iter_expr: &Expr) -> bool {
        use rask_types::{GenericArg, Type};
        let Some(ty) = self.ctx.lookup_raw_type(iter_expr.id) else { return true };
        let args = match &*ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args,
            _ => return true,
        };
        args.iter().take(2).any(|a| match a {
            GenericArg::Type(t) => self.ctx.type_holds_link(t, 0),
            _ => true,
        })
    }

    /// OPT6/#380: wrap a value stored into an optional place in the layers the
    /// place has and the value doesn't. Returns the value unchanged when no
    /// wrap applies.
    ///
    /// Layers are counted, as everywhere else (`coerce_into_wrapper`). This
    /// used to wrap whenever the value wasn't an option at all, which is one
    /// layer and only from zero: in a generic body instantiated with an
    /// optional `T`, `best = x` into a `T?` stored an `i64?` into an `i64??`
    /// unwrapped, and `max_by_key` over optional items answered `none` inside
    /// the `some` (#2044).
    pub(super) fn wrap_for_option_place(
        &mut self,
        val_op: MirOperand,
        val_ty: MirType,
        place_ty: &MirType,
    ) -> (MirOperand, MirType) {
        if !matches!(place_ty, MirType::Option(_)) {
            return (val_op, val_ty);
        }
        let wraps = Self::wrapper_layers(place_ty).0.len() > Self::wrapper_layers(&val_ty).0.len();
        if !wraps {
            return (val_op, val_ty);
        }
        let op = self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::Assignment,
            val_op,
            &val_ty,
            place_ty,
        );
        (op, place_ty.clone())
    }

    /// Project a nested place (`base.f.g`, tuples included) to a base local plus
    /// a byte offset, so an assignment stores straight into the base's storage
    /// rather than materializing an intermediate field as a value copy — the
    /// copy is what dropped `ln.a.x = v` on native (#411). Returns `None` for
    /// anything not rooted at an aggregate local (pool index, Vec element,
    /// function result), which the caller lowers separately.
    /// Root local, byte offset, type at the end of the chain, and the layout's
    /// byte size for that field (the whole local's at the root).
    pub(crate) fn lower_place_chain(
        &self,
        expr: &Expr,
    ) -> Option<(crate::LocalId, u32, MirType, u32)> {
        match &expr.kind {
            ExprKind::Ident(name) => {
                let (id, ty) = self.locals.get(name).cloned()?;
                match ty {
                    // A link local holds the node's address, which is the same
                    // thing an aggregate local holds — so it roots a place chain
                    // the same way, and `n.field = v` is one store rather than a
                    // write into a copy.
                    MirType::Link(ref sid) => Some((id, 0, ty.clone(), sid.byte_size)),
                    MirType::Struct(_) | MirType::Tuple(_) => Some((id, 0, ty.clone(), rask_layout::size_of(&ty, self.ctx.target()))),
                    _ => None,
                }
            }
            ExprKind::Field { object, field, .. } => {
                let (base, off, oty, _) = self.lower_place_chain(object)?;
                let (foff, fty, fsize) = self.field_offset_ty_size(&oty, field)?;
                Some((base, off + foff, fty, fsize))
            }
            _ => None,
        }
    }

    /// mem.linear/L1: `place = value` over a place that may still hold a
    /// value to consume, when the place isn't a plain variable the move
    /// check follows: a field, a `mutate` parameter, a link's or an
    /// element's field. The check refuses it unless the old value was moved
    /// out first (#2222). A whole element (`v[i] = x`) is E0823's.
    fn note_linear_write(&mut self, target: &Expr, value: &MirOperand, holds_nothing: bool) {
        let tracked = match &target.kind {
            ExprKind::Field { .. } => true,
            // A binding placed over storage it doesn't own (`with m.write()
            // as c`, `with v[i] as c`) writes over that storage, as a
            // `mutate` parameter does.
            ExprKind::Ident(name) => {
                self.meta(name).is_some_and(|m| m.assigns_through)
                    || self.locals.get(name).is_some_and(|(l, _)| self.placed_locals.contains_key(l))
            }
            _ => self.heap_deref_operand(target).is_some(),
        };
        if !tracked {
            return;
        }
        let Some(ty) = self.ctx.lookup_raw_type(target.id).map(std::borrow::Cow::into_owned) else { return };
        if !self.ctx.type_defs.release_loses(&ty) {
            return;
        }
        // A whole payload reads as `*h`, not the `(*h)` a field path on it needs.
        let shown = match self.heap_deref_operand(target) {
            Some(boxed) => format!("*{}", Self::place_text(boxed)),
            None => Self::place_text(target),
        };
        let mut through = None;
        let mut cur = target;
        while let ExprKind::Field { object, .. } = &cur.kind {
            let link = self.ctx.lookup_raw_type(object.id).is_some_and(|t| self.ctx.is_link_type(&t));
            if through.is_none() && link {
                through = Some(crate::Through::Link(Self::place_text(object)));
            } else if through.is_none() && matches!(object.kind, ExprKind::Index { .. }) {
                through = Some(crate::Through::Element(Self::place_text(object)));
            }
            cur = object;
        }
        let empty_tags = self.empty_tags(&ty);
        // A whole `mutate` parameter can't be moved out, so writing over it
        // loses what the caller lent. An optional or an enum can hold
        // nothing, though: `if o != none { return }; o = Conn(6)` and a
        // payload consumed then refilled are checked like a field.
        let whole = matches!(target.kind, ExprKind::Ident(_));
        if whole && empty_tags.is_empty() {
            through = Some(crate::Through::Caller);
        } else if !whole && through.is_none() && !matches!(cur.kind, ExprKind::Ident(_)) && self.heap_deref_operand(cur).is_none() {
            through = Some(crate::Through::Element(Self::place_text(cur)));
        }
        // A part of a `mutate` parameter can be moved out (`let old = h.c`)
        // but not consumed in place: `h.c.close()` gives away part of a
        // borrow. Offer only the move-out form there.
        let borrowed_root = matches!(&cur.kind, ExprKind::Ident(root) if self.meta(root).is_some_and(|m| m.assigns_through)
            || self.locals.get(root).is_some_and(|(l, _)| self.placed_locals.contains_key(l)));
        let consume = if borrowed_root { Vec::new() } else { self.ctx.type_defs.consume_calls(&ty, &shown) };
        let value = match value {
            MirOperand::Local(l) => Some(*l),
            _ => None,
        };
        let at = self.builder.current_span();
        let mut parts = Vec::new();
        self.linear_parts(&ty, 0, &mut parts);
        let payload = self.heap_deref_operand(target).is_some();
        self.builder.note_linear_write(crate::LinearWrite { value, at, shown, consume, through, parts, empty_tags, holds_nothing, payload });
    }

    /// The byte ranges of a `ty` at `base` that hold something to consume.
    /// A plain struct is followed into its fields; anything else that holds
    /// such a value (a resource, an optional, an enum, a tuple) counts
    /// whole, since its tag or its other parts go with it.
    fn linear_parts(&self, ty: &rask_types::Type, base: u32, out: &mut Vec<(u32, u32)>) {
        if !self.ctx.type_defs.release_loses(ty) {
            return;
        }
        let mir = self.ctx.type_to_mir(ty);
        let own_resource = match ty {
            rask_types::Type::Named(id) | rask_types::Type::Generic { base: id, .. } => {
                self.ctx.type_defs.is_resource_type_by_id(*id)
            }
            _ => true,
        };
        if let MirType::Struct(sid) = &mir {
            if !own_resource {
                if let Some(layout) = self.ctx.struct_layouts.get(sid.id as usize) {
                    for f in &layout.fields {
                        self.linear_parts(&f.ty, base + f.offset, out);
                    }
                    return;
                }
            }
        }
        out.push((base, base + rask_layout::size_of(&mir, self.ctx.target())));
    }

    /// The tags of `ty` that carry nothing to consume: an optional's `none`,
    /// an enum's variants with no such payload.
    pub(super) fn empty_tags(&self, ty: &rask_types::Type) -> Vec<u64> {
        match self.ctx.type_to_mir(ty) {
            MirType::Option(_) => vec![crate::OPTION_NONE_TAG],
            MirType::Enum(eid) => self.ctx.enum_layouts.get(eid.id as usize).map_or(Vec::new(), |layout| {
                layout
                    .variants
                    .iter()
                    .filter(|v| v.fields.iter().all(|f| !self.ctx.type_defs.release_loses(&f.ty)))
                    .map(|v| v.tag)
                    .collect()
            }),
            _ => Vec::new(),
        }
    }

    /// `x = v` where `x` is a `mutate` parameter that is an `any I` here:
    /// a generic body's `mutate x: T` called with a lent `any I` (TR18).
    fn note_lent_replacement(&mut self, target: &Expr, at: rask_ast::Span) {
        let ExprKind::Ident(name) = &target.kind else { return };
        let Some((id, ty)) = self.locals.get(name).cloned() else { return };
        if !matches!(ty, MirType::InterfaceObject { .. }) {
            return;
        }
        let captured = self.lent_captures.contains(name);
        if !captured && !self.builder.mutate_param(id) {
            return;
        }
        let shown = self
            .ctx
            .lookup_raw_type(target.id)
            .map(|t| self.ctx.type_defs.display_type_names(&t).to_string())
            .unwrap_or_else(|| "any".to_string());
        let replacement = crate::LentReplacement { param: name.clone(), ty: shown, at };
        self.note_lent_replacement_record(replacement);
    }

    /// `*b` on a `Heap`: the operand, when `expr` is one. The payload lives
    /// in the block the box points at, so `*b` is a place of its own, not
    /// the box.
    pub(crate) fn heap_deref_operand<'e>(&self, expr: &'e Expr) -> Option<&'e Expr> {
        let ExprKind::Unary { op: rask_ast::expr::UnaryOp::Deref, operand } = &expr.kind else { return None };
        let heap = self
            .ctx
            .lookup_raw_type(operand.id)
            .is_some_and(|t| matches!(self.ctx.type_to_mir(&t), MirType::Heap(_)));
        heap.then_some(&**operand)
    }

    /// True when `expr` is a `Vec`.
    pub(crate) fn is_vec_expr(&self, expr: &Expr) -> bool {
        self.lang_of_expr(expr) == Some(rask_types::LangItem::Vec)
    }

    /// True when `expr` is a `Map`.
    pub(crate) fn is_map_expr(&self, expr: &Expr) -> bool {
        self.lang_of_expr(expr) == Some(rask_types::LangItem::Map)
    }

    /// Peel a `.f.g.h` chain off a place, returning what it's rooted at and the
    /// field names in outermost-last order.
    pub(crate) fn peel_field_path(expr: &Expr) -> (&Expr, Vec<&str>) {
        let mut fields = Vec::new();
        let mut base = expr;
        while let ExprKind::Field { object, field, .. } = &base.kind {
            fields.push(field.as_str());
            base = object;
        }
        fields.reverse();
        (base, fields)
    }

    /// A loop body that holds a place in the collection it walks, which
    /// `source` holds or points at: nothing in it may resize or replace that
    /// collection (ctrl.loops/LP8, LP14).
    pub(crate) fn lower_held_body(
        &mut self,
        source: Option<crate::LocalId>,
        walked: &Expr,
        mutate: bool,
        bindings: Vec<(crate::LocalId, String)>,
        part: Option<(u32, u32)>,
        body: &[Stmt],
        ensure_depth: usize,
        next: crate::BlockId,
    ) -> Result<(), LoweringError> {
        let Some(source) = source else { return self.lower_loop_body(body, ensure_depth, next) };
        let form = if mutate { crate::HoldForm::ForMutate } else { crate::HoldForm::For };
        let h = self.builder.open_hold(source, part, Self::held_name(walked), form, walked.span, bindings);
        let lowered = self.lower_loop_body(body, ensure_depth, next);
        self.builder.close_hold(h);
        lowered
    }

    /// The collection a loop or `with` block holds, as written: `h.items` for
    /// `h.items[0]`, `nested` for `nested[0]`, whose element sits in it.
    pub(crate) fn held_name(expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Index { object, .. } => Self::held_name(object),
            ExprKind::Field { object, field, .. } => format!("{}.{field}", Self::held_name(object)),
            // A walk over what a call returned: the loop holds the result.
            ExprKind::Call { func, .. } => format!("{}()", Self::held_name(func)),
            ExprKind::MethodCall { object, method, .. } => format!("{}.{method}()", Self::held_name(object)),
            _ => expr.name().unwrap_or("the collection").to_string(),
        }
    }

    /// Summed byte offset of a whole field path within `base_ty`.
    /// Byte offset of a field path, and how many bytes sit at the end of it.
    /// The width is what tells a store how much to copy — without it a 16-byte
    /// string field got an 8-byte pointer store.
    ///
    /// The size comes from the layout, not from the field type's nominal size.
    /// A niche-packed `Handle?` is 8 bytes where its type reports 16, and a
    /// 16-byte copy from an integer sentinel dereferences it.
    pub(crate) fn field_path_offset_ty(&self, base_ty: &MirType, fields: &[&str]) -> Option<(u32, u32, MirType)> {
        let mut offset = 0;
        let mut ty = base_ty.clone();
        let mut size = None;
        for field in fields {
            let (off, fty, fsize) = self.field_offset_ty_size(&ty, field)?;
            offset += off;
            ty = fty;
            size = Some(fsize);
        }
        Some((offset, size?, ty))
    }

    /// Does `base_ty.f.g…` lie inside `base_ty`'s own bytes? Not when the
    /// value, or a field before the last, is a link or a `Heap`: what it names
    /// lives behind the pointer, so a flat offset from `base_ty` is wrong.
    fn field_path_stays_inline(&self, base_ty: &MirType, fields: &[&str]) -> bool {
        let mut ty = base_ty.clone();
        for field in fields {
            if matches!(ty, MirType::Link(_) | MirType::Heap(_)) {
                return false;
            }
            let Some((_, fty, _)) = self.field_offset_ty_size(&ty, field) else { return false };
            ty = fty;
        }
        true
    }

    /// Store `val_op` at `offset` into the aggregate `base` holds the address
    /// of, `fty` wide: what a field assignment comes to once its place is an
    /// address. Edges go through the rack, and the value the slot is about to
    /// lose is released.
    #[allow(clippy::too_many_arguments)]
    fn store_into_place(
        &mut self,
        base: crate::LocalId,
        offset: u32,
        fty: MirType,
        fsize: u32,
        slot: Option<crate::FieldSlot>,
        val_op: MirOperand,
        val_ty: MirType,
        target: &Expr,
        reuses_old: bool,
        holder: Option<&ElementHolder>,
    ) -> Result<(), LoweringError> {
        // An edge write is not a plain store: the rack
        // records who points at whom, so `delete` can find
        // this slot later and null it (mem.racks/RK3). The
        // runtime does the recording and the store together,
        // which is also what makes re-pointing an edge forget
        // its old target.
        if fty.is_link_slot() {
            // A bare `none` on the right lowers as a tagged
            // option whenever the checker hasn't settled its
            // type, and the field is a niche — it wants the
            // sentinel word. Without this, `n.peer = none`
            // stored the *address* of the tagged local and
            // the rack recorded an edge to the stack.
            let val_op = self.wrap_sum_field_value(
                Some(&fty), fty.niche_none(), &val_ty, val_op,
            );
            self.emit_link_store(base, MirOperand::Constant(MirConst::Int(offset as i64)), val_op, holder);
            return Ok(());
        }
        self.emit_aggregate_edge_stores(base, MirOperand::Constant(MirConst::Int(offset as i64)), &fty, &val_op, true, holder);
        // The store may switch a variant whose payload holds
        // links: the live one's go before, the new one's after.
        let guarded = match &val_op {
            MirOperand::Local(v) if self.ctx.mir_has_guarded_link(&fty) => {
                let addr = self.emit_address_at(
                    MirOperand::Local(base),
                    MirOperand::Constant(MirConst::Int(offset as i64)),
                );
                self.emit_link_guarded(MirOperand::Local(addr), *v, false);
                Some((addr, *v))
            }
            _ => None,
        };
        // The value the slot is about to lose. A field
        // assignment is always a replacement — a struct
        // literal builds the slot on a different path — so
        // there is no "is this the first write" to get
        // wrong here, which is why this is lowering's job
        // rather than a pass's (#1198).
        if let Some(old) = self.replaced_slot_type(target, reuses_old, &fty) {
            self.builder.push_stmt(MirStmt::dummy(
                MirStmtKind::ReleaseSlot { addr: base, offset, ty: old },
            ));
        }
        // The field's own width, not None. Codegen only
        // copies the bytes when the size says the value is
        // wider than a pointer; with no size it stored the
        // 8-byte pointer instead, so `s.text = "lit"` left
        // the address of the constant in a 16-byte string
        // field and the field read back as garbage.
        // `*hv = …` writes the payload: named `*hv`, not the box.
        let shown = match self.heap_deref_operand(target) {
            Some(boxed) => format!("*{}", Self::place_text(boxed)),
            None => Self::place_text(target),
        };
        self.builder.note_stored_place(shown);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: base,
            offset,
            value: val_op,
            store_size: fsize,
            field: slot,
        }));
        if let Some((addr, v)) = guarded {
            self.emit_link_guarded(MirOperand::Local(addr), v, true);
        }
        Ok(())
    }

    /// What a field slot holds that has to be given back before it is written
    /// over, or `None` when it holds nothing the release walks.
    ///
    /// A container or a self-freeing handle comes from the checker's type of
    /// the place: the field's MIR type can be a bare `Ptr` where lowering only
    /// had an address. A string, struct, enum or
    /// tuple the field's own MIR type already says, and codegen walks it for
    /// whatever it holds. Leaving the aggregates out leaked the old value of
    /// `self.active = MemTable.new()` (tiered_store).
    ///
    /// `reuses_old` is the ownership pass's word that the new value was built
    /// out of the old one — `self.list = More(h, Heap(self.list))` — so the
    /// old value is the new one's now, and releasing it would free what the
    /// new one points at. Only a string is released anyway: it is counted,
    /// and one moved into the new value took its own reference.
    fn replaced_slot_type(&self, target: &Expr, reuses_old: bool, fty: &MirType) -> Option<MirType> {
        if reuses_old && !matches!(fty, MirType::Buffer) {
            return None;
        }
        if let Some(ty) = self.ctx.lookup_raw_type(target.id) {
            if let container @ MirType::Container(_) = self.ctx.type_to_mir(&ty) {
                return Some(container);
            }
        }
        // A closure in a field is the aggregate's, released with it (#1253),
        // so writing a new one over it gives the old one back the same way.
        // Left out, `p.run = || …` leaked the closure it replaced. An array's
        // elements are walked like a tuple's; left out, `b.v = [s1, s2]` on a
        // `[string; 2]` field leaked the strings it replaced. A box or a
        // `Heap` block in a field is the aggregate's the same way; left out,
        // `h.label = Tag(…)` leaked the box it replaced.
        // An optional or a result holds what it wraps, so it gives that back
        // the same way. Where the old value was moved out first (`let old =
        // self.spare` before `self.spare = …`), the ownership pass marks the
        // write (`field_reuses`) and `reuses_old` stops the release above.
        // Limited to Copy payloads, `h.opt = [mk(5)]` over a `[string; 1]?`
        // field leaked the string it replaced once arrays stopped copying.
        matches!(
            fty,
            MirType::Buffer | MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)
                | MirType::Array { .. } | MirType::FuncPtr(_)
                | MirType::InterfaceObject { .. } | MirType::Heap(_)
                | MirType::Option(_) | MirType::Result { .. }
        )
        .then(|| fty.clone())
    }

    /// What writing over a variable reached through a pointer — a `mutate`
    /// parameter, a closure's capture — gives back: the value it held, which
    /// `mem.parameters/PM2` says is always there. A struct or enum, a tuple
    /// or an array, a string, a container. A scalar holds nothing to give
    /// back.
    /// `closures`: whether a closure held there is this write's to give back.
    fn released_on_overwrite(&self, target: &Expr, reuses_old: bool, ty: &MirType, closures: bool) -> Option<MirType> {
        self.replaced_slot_type(target, reuses_old, ty)
            .filter(|t| {
                matches!(
                    t,
                    MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. }
                        | MirType::Buffer | MirType::Container(_) | MirType::Heap(_)
                        | MirType::InterfaceObject { .. }
                ) || (closures && matches!(t, MirType::FuncPtr(_)))
            })
            // An optional or a result holds what it wraps, and the slot is
            // always filled (`none` counts): `best = x` in a loop body over a
            // `T?` captured by address replaced the hit it held without
            // giving it back (`max_by_key`, #1871).
            .or_else(|| {
                (!reuses_old && matches!(ty, MirType::Option(_) | MirType::Result { .. }))
                    .then(|| ty.clone())
            })
    }

    /// Byte offset, MIR type and recorded byte size of `field` within an
    /// aggregate MIR type. Tuple fields carry their size in the layout too.
    pub(crate) fn field_offset_ty_size(
        &self,
        oty: &MirType,
        field: &str,
    ) -> Option<(u32, MirType, u32)> {
        // A link is the node's address, so a field through it projects exactly
        // as it would through an aggregate local — same base, same offsets.
        let oty = match oty {
            MirType::Link(sid) => &MirType::Struct(sid.clone()),
            other => other,
        };
        if let MirType::Struct(StructLayoutId { id, .. }) = oty {
            let layout = self.ctx.struct_layouts.get(*id as usize)?;
            let fl = layout.fields.iter().find(|f| f.name == *field)?;
            let ty = self.ctx.type_to_mir(&fl.ty);
            return Some((fl.offset, ty, fl.size));
        }
        if let Some((_, ety, Some(off), Some(fsize))) = Self::resolve_tuple_field(oty, field, self.ctx.target()) {
            return Some((off, ety, fsize));
        }
        None
    }

    /// Which struct field `field` names within `oty`, for a store to record.
    fn field_slot_of(&self, oty: &MirType, field: &str) -> Option<crate::FieldSlot> {
        let sid = match oty {
            MirType::Struct(sid) | MirType::Link(sid) => sid,
            _ => return None,
        };
        let layout = self.ctx.struct_layouts.get(sid.id as usize)?;
        let index = layout.fields.iter().position(|f| f.name == field)?;
        Some(crate::FieldSlot { layout: sid.id, field: index as u32 })
    }

    /// The field at the end of `path` within `base_ty`.
    fn field_path_slot(&self, base_ty: &MirType, path: &[&str]) -> Option<crate::FieldSlot> {
        let (last, owner) = path.split_last()?;
        let mut ty = base_ty.clone();
        for field in owner {
            ty = self.field_offset_ty_size(&ty, field)?.1;
        }
        self.field_slot_of(&ty, last)
    }

    /// Record the edges a struct's own fields carry, against the storage it
    /// just landed in.
    ///
    /// An assignment writes one edge and can register it as it goes. A *literal*
    /// can't: `Cursor(at: victim)` fills the field before the value has an
    /// address, so nothing knew which slot to record. This runs once the
    /// destination is settled, which is the first moment there is a slot.
    ///
    /// Not emitted for the temporary that feeds `rack.insert(...)` — that one is
    /// stack scratch about to be copied into a node, and registering it would
    /// leave the rack holding the address of a dead frame. `insert` records the
    /// node's own copy from the same descriptor.
    pub(crate) fn emit_struct_link_registration(&mut self, dst: crate::LocalId, ty: &MirType) {
        if self.ctx.struct_carries_links(ty) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::runtime("rask_link_register_struct".to_string()).storing_link(),
                args: vec![MirOperand::Local(dst)],
            }));
        }
        // Links behind a tag go by the variant that is live (#1801).
        if matches!(
            ty,
            MirType::Struct(_) | MirType::Tuple(_) | MirType::Array { .. } | MirType::Enum(_)
                | MirType::Option(_) | MirType::Result { .. }
        ) && self.ctx.mir_has_guarded_link(ty)
        {
            self.emit_link_guarded(MirOperand::Local(dst), dst, true);
        }
    }

    /// If `target`'s place is rooted at a `mutate` parameter holding a link by
    /// address, load the link into a local typed as the link and bind the name
    /// to it; hands back the name and its old binding to restore once the
    /// place is resolved.
    fn node_through_mutate_link(&mut self, target: &Expr) -> Option<(String, (crate::LocalId, MirType))> {
        let mut root = target;
        while let ExprKind::Field { object, .. } = &root.kind {
            root = object;
        }
        let ExprKind::Ident(name) = &root.kind else { return None };
        let link_ty = self.meta(name).and_then(|m| m.scalar_through_ptr.clone())?;
        let link_ty = match link_ty {
            MirType::Link(_) => link_ty,
            _ => return None,
        };
        let saved = self.locals.get(name).cloned()?;
        let node = self.builder.alloc_temp(link_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: node,
            rvalue: MirRValue::Deref(MirOperand::Local(saved.0)),
        }));
        self.locals.insert(name.clone(), (node, link_ty));
        Some((name.clone(), saved))
    }

    /// Record (`reg`) or forget the links behind a tag in the value at `addr`,
    /// whose type is `value`'s. Forget before a store that may switch the
    /// variant, record after it.
    pub(crate) fn emit_link_guarded(&mut self, addr: MirOperand, value: crate::LocalId, reg: bool) {
        let func = FunctionRef::runtime("rask_link_guarded".to_string());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: if reg { func.storing_link() } else { func },
            args: vec![addr, MirOperand::Local(value), MirOperand::Constant(MirConst::Int(reg as i64))],
        }));
    }

    /// `place = value` where the value is an aggregate with edges inside it —
    /// `h.cur = Cursor(at: b)`. The plain store that follows copies the bytes
    /// and tells the rack nothing, so the slot kept its record on the old
    /// target and the new one never heard about it (#1795).
    ///
    /// Each link goes through the rack first, which forgets the old target and
    /// records the new one; the store then writes the same word again. A
    /// container of links inside the aggregate is about to be replaced
    /// wholesale, so its records are dropped and the incoming one's are made,
    /// as a direct container field assignment does.
    ///
    /// `offset` is where the aggregate starts inside `base`; it is a value
    /// rather than a constant because an array element's offset can be.
    ///
    /// `old_held` is false when the release pass decides the old value's
    /// fate: freeing its containers drops their records, and a container
    /// handed on keeps them.
    fn emit_aggregate_edge_stores(
        &mut self,
        base: crate::LocalId,
        offset: MirOperand,
        ty: &MirType,
        value: &MirOperand,
        old_held: bool,
        holder: Option<&ElementHolder>,
    ) {
        if !self.ctx.struct_carries_links(ty) {
            return;
        }
        use rask_mono::runtime_abi::{RASK_RACK_FIELD_LINK, RASK_RACK_FIELD_MAP, RASK_RACK_FIELD_VEC};
        let ctx = self.ctx;
        let slots = crate::types::link_slots_by(ty, &|id| ctx.struct_link_slots(id as usize), ctx.target());
        for slot in slots {
            let incoming = self.emit_word_at(value.clone(), MirOperand::Constant(MirConst::Int(slot.offset as i64)));
            let at = self.emit_offset_plus(&offset, slot.offset);
            let (forget, register) = match slot.kind {
                k if k == RASK_RACK_FIELD_LINK as i32 => {
                    self.emit_link_store(base, at, incoming, holder);
                    continue;
                }
                k if k == RASK_RACK_FIELD_VEC as i32 => ("rask_link_forget_vec", "rask_link_register_vec"),
                k if k == RASK_RACK_FIELD_MAP as i32 => ("rask_link_forget_map", "rask_link_register_map"),
                _ => continue,
            };
            let mut calls = Vec::with_capacity(2);
            if old_held {
                calls.push((forget, self.emit_word_at(MirOperand::Local(base), at)));
            }
            calls.push((register, incoming));
            for (func, arg) in calls {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::runtime(func.to_string()),
                    args: vec![arg],
                }));
            }
        }
    }

    /// `offset + k`, folded when `offset` is a constant.
    fn emit_offset_plus(&mut self, offset: &MirOperand, k: u32) -> MirOperand {
        if let MirOperand::Constant(MirConst::Int(c)) = offset {
            return MirOperand::Constant(MirConst::Int(c + k as i64));
        }
        if k == 0 {
            return offset.clone();
        }
        let sum = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: sum,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: offset.clone(),
                right: MirOperand::Constant(MirConst::Int(k as i64)),
            },
        }));
        MirOperand::Local(sum)
    }

    /// `from + at`, as an address.
    fn emit_address_at(&mut self, from: MirOperand, at: MirOperand) -> crate::LocalId {
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::Add, left: from, right: at },
        }));
        addr
    }

    /// The word at `from + at`, by address. A field read names a field, and
    /// these offsets can land inside a nested one or an array element.
    fn emit_word_at(&mut self, from: MirOperand, at: MirOperand) -> MirOperand {
        let addr = self.emit_address_at(from, at);
        let word = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: word,
            rvalue: MirRValue::Deref(MirOperand::Local(addr)),
        }));
        MirOperand::Local(word)
    }

    /// Write a link into a slot through the rack, so the target learns who
    /// points at it. `base + offset` is the slot's address; the runtime writes
    /// it, unregisters whatever edge it held, and registers the new one.
    ///
    /// A slot inside a vector element or map value is recorded against the
    /// container instead: the element moves when the vector regrows and dies
    /// with it, and a record naming the slot would outlive both (#2069). That
    /// covers a store through an index (`holder`) and one through a binding
    /// placed in the element.
    fn emit_link_store(
        &mut self,
        base: crate::LocalId,
        offset: MirOperand,
        value: MirOperand,
        holder: Option<&ElementHolder>,
    ) {
        // A `with v[i] as e` or `for mutate e in v` binding sits in the element.
        let bound = self.placed_locals.get(&base).cloned().flatten();
        if let Some(holder) = holder.or(bound.as_ref()) {
            let slot = self.emit_address_at(MirOperand::Local(base), offset);
            let func = if holder.map { "rask_link_set_in_map" } else { "rask_link_set_in_vec" };
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::runtime(func.to_string()).storing_link(),
                args: vec![holder.coll.clone(), MirOperand::Local(slot), value],
            }));
            return;
        }
        // A node's own link slots keep their edge records inline in the node
        // header, so the runtime reaches the record from the offset instead of
        // scanning the old target's incoming list. Only the base tells them
        // apart: a link base means the holder is a node, anything else is
        // foreign storage that keeps a heap record.
        if matches!(self.builder.local_type(base), Some(MirType::Link(_))) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::runtime("rask_link_set_node".to_string()).storing_link(),
                args: vec![MirOperand::Local(base), offset, value],
            }));
            return;
        }
        let slot = self.emit_address_at(MirOperand::Local(base), offset);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime("rask_link_set".to_string()).storing_link(),
            args: vec![MirOperand::Local(slot), value],
        }));
    }

    pub(super) fn lower_stmt(&mut self, stmt: &Stmt) -> Result<(), LoweringError> {
        let outer = self.assign_loan.take();
        let lowered = self.lower_stmt_here(stmt);
        if let Some((coll, release)) = self.assign_loan.take() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: crate::operand::Mint::borrowing(release).call(),
                args: vec![coll],
            }));
        }
        self.assign_loan = outer;
        lowered
    }

    /// `x = value` with `x` a `with`/`for mutate` binding (or a `modify`
    /// closure's parameter) sitting in an element that holds links. The store
    /// writes the element's bytes whole, so nothing counted the new links
    /// against the container or took the old ones off; once another entry
    /// naming the old node left, the container's record ran out and `delete`
    /// left a dangling link (#1818). Lent for the store, the runtime moves the
    /// element's links to slot records and counts whatever the element holds
    /// afterwards. Called once the value is lowered, so nothing between here
    /// and the end of the statement can leave it.
    fn open_assign_loan(&mut self, name: &str) {
        let Some((local, _)) = self.locals.get(name).cloned() else { return };
        let Some(Some(holder)) = self.placed_locals.get(&local).cloned() else { return };
        if !self.builder.local_type(local).is_some_and(|ty| self.ctx.mir_holds_link(&ty, 0)) {
            return;
        }
        let (lend, release) = holder.loan_syms();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime(lend.to_string()),
            args: vec![holder.coll.clone(), MirOperand::Local(holder.slot)],
        }));
        self.assign_loan = Some((holder.coll, release));
    }

    fn lower_stmt_here(&mut self, stmt: &Stmt) -> Result<(), LoweringError> {
        self.builder.set_span(stmt.span);
        // The block already ended — a `{ … }`, `unsafe` or `with` body before
        // this statement finished with `return`. Unreachable code goes in a
        // block of its own: appended to the ended one, its own terminator
        // replaced the `return`, and `with v[0] as s { return s }` returned
        // whatever the code after it did.
        if !self.builder.current_block_unterminated() {
            let dead = self.builder.create_block();
            self.builder.switch_to_block(dead);
        }
        let start = self.builder.position();
        let result = self.lower_stmt_kind(stmt);
        if self.in_ensure_body == 0 {
            let kind = match &stmt.kind {
                StmtKind::Ensure { .. } => crate::WindowKind::Ensure,
                StmtKind::Return(_) | StmtKind::Break { .. } | StmtKind::Continue(_) => crate::WindowKind::Leaves,
                _ => crate::WindowKind::Plain,
            };
            self.builder.note_window(start, stmt.span, kind);
        }
        result
    }

    fn lower_stmt_kind(&mut self, stmt: &Stmt) -> Result<(), LoweringError> {
        match &stmt.kind {
            StmtKind::Expr(e) => {
                let (value, ty) = self.lower_expr(e)?;
                self.note_unnamed_linear(e, &value);
                self.last_stmt_value = Some((value, ty));
                Ok(())
            }

            StmtKind::Mut { name, ty, init, .. } => {
                // A `mut` can be reassigned, so whatever this name meant to
                // `value.(name)` before, it doesn't now.
                self.comptime_strings.remove(name);
                let r = if self.mut_takes_field(init) {
                    self.lower_binding(name, ty.as_ref().map(|_| stmt.id), init, Some(stmt.span), true)
                } else {
                    self.lower_binding(name, ty.as_ref().map(|_| stmt.id), init, None, true)
                };
                self.mark_consumed_by(init);
                self.bind_view(name, init, stmt.span, true);
                r
            }

            StmtKind::Let { name, ty, init, .. } => {
                // A `let` bound to a compile-time string can name a field:
                // `let which = comptime { "y" }` then `p.(which)` (#930).
                // Recorded here because lowering the initializer turns it into
                // an ordinary runtime value and the fact is gone.
                // Errors are not this statement's to report: a `comptime`
                // block that fails here is still lowered as an ordinary
                // initializer below, and gets to fail on its own terms. Only a
                // name that folded to a string is worth remembering.
                match self.comptime_field_name(init) {
                    Ok(Some(s)) => { self.comptime_strings.insert(name.clone(), s); }
                    _ => { self.comptime_strings.remove(name); }
                }
                let r = self.lower_binding(name, ty.as_ref().map(|_| stmt.id), init, None, false);
                if let Some(&(l, _)) = self.locals.get(name) {
                    self.builder.note_let(l);
                }
                self.mark_consumed_by(init);
                self.bind_view(name, init, stmt.span, false);
                r
            }

            StmtKind::Return(opt_expr) => {
                let mut returned_ty = None;
                let value = if let Some(e) = opt_expr {
                    // `return *hb` hands the payload on: out of a box this
                    // function owns it moves and the box is freed empty; out
                    // of a lent one it is a view, which can't be returned.
                    let (op, op_ty) = self.lower_moved_value(e, None)?;
                    // `return c` hands the value itself to the caller, so the
                    // ensure is cancelled before the cleanup chain runs —
                    // without it the cleanup ran as part of returning and the
                    // caller was given a closed handle.
                    self.mark_consumed_by(e);
                    returned_ty = Some(op_ty.clone());
                    // Wrap a bare value into whatever the return type asks for:
                    // `func -> User? { return User { ... } }` needs one layer,
                    // `func -> T? or E { return t }` needs two (ER9). Returned
                    // unwrapped, the caller reads the value's first word as the
                    // tag (#274, #383).
                    //
                    // In a `for` over a sequence the body is the yield closure,
                    // whose own return type is `bool`; the `return` is the
                    // enclosing function's, so that function's type decides.
                    let seq_ret = self.inline_return_target.as_ref().and_then(|t| t.2.clone());
                    // An inlined closure's `return` answers the closure, not
                    // the function it was inlined into, so the enclosing
                    // function's type has no say in its shape: the slot it
                    // lands in is widened below. Coerced against the enclosing
                    // `-> Vec<T>?`, `m.modify(k, |b| { return b.v.clone() })`
                    // came back as `Some(Some(v))` and the caller read the
                    // inner option's address as the vector (#1498).
                    let inlined_closure = self.inline_return_target.is_some() && seq_ret.is_none();
                    let ret_ty = self.return_ty();
                    // ER9: the checker picked the side when it accepted the
                    // return. Comparing types here again got it wrong for a
                    // `type Code = i64` error in a `string or Code` function:
                    // to MIR that's an `i64`, and the function handed back a
                    // bare 3 the caller read as a string.
                    if inlined_closure {
                        Some(op)
                    } else if matches!(ret_ty, MirType::Void) && matches!(op_ty, MirType::Void) {
                        // `return apply(f)` in a void function: the call ran
                        // for its effect and there is no value to hand back.
                        // Returning its void local gave Cranelift a return
                        // value the signature doesn't have (#2924).
                        None
                    } else {
                        Some(self.shape_returned(e.id, op, &op_ty, &ret_ty)?)
                    }
                } else if self.inline_return_target.as_ref().is_some_and(|t| t.2.is_none()) {
                    // An inlined closure's empty `return` answers the closure.
                    None
                } else {
                    self.empty_return_value()
                };
                // Inside an inlined closure (e.g. fold callback), redirect
                // return to an assignment + goto instead of a real return.
                if let Some((dst_local, cont_block, seq_ret)) = self.inline_return_target.clone() {
                    if let Some(val) = value {
                        // `return x` from a function that answers `T?` hands
                        // back a bare payload, and the slot it lands in is the
                        // whole option — so it needs the same widen an ordinary
                        // assignment gets (OPT6). Without it the value went in
                        // at offset 0, where the tag lives: `find(…)` answered
                        // 4 through `??` (which reads the payload it was
                        // written into) and `== 4` was false (which reads the
                        // tag it never got).
                        // Already shaped above when the return is a sequence
                        // loop's enclosing function's.
                        let place_ty = self.builder.local_type(dst_local).filter(|_| seq_ret.is_none());
                        let (val, _) = match &place_ty {
                            Some(pt) => {
                                let val_ty = returned_ty.clone().unwrap_or(MirType::Void);
                                self.wrap_for_option_place(val, val_ty, pt)
                            }
                            None => (val, MirType::Void),
                        };
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: dst_local,
                            rvalue: MirRValue::Use(val),
                        }));
                    }
                    if seq_ret.is_some() {
                        // Leaving the body for the enclosing function's
                        // return: the body's own `ensure`s run first, as on
                        // any other way out of a loop turn (EN7). The stack
                        // holds only this body's; the enclosing frame's run
                        // when that frame returns (#2756).
                        self.emit_scope_cleanup(0);
                        self.raise_seq_exit();
                    }
                    self.inline_return_taken =
                        Some(returned_ty.unwrap_or(MirType::Void));
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: cont_block }));
                } else {
                    let value = match (value, opt_expr) {
                        (Some(v), Some(e)) => Some(self.returned_copy(v, e)),
                        (v, _) => v,
                    };
                    self.terminate_return(value);
                }
                Ok(())
            }

            StmtKind::Assign { target, value, .. } => {
                // `(unsafe *p) = v` stores where `*p` does.
                let mut target = target;
                while let Some(inner) = Self::unsafe_operand(target) {
                    target = inner;
                }
                let reuses_old = self.ctx.field_reuses.contains(&stmt.id) || self.take_writes.contains(&stmt.id);
                self.note_lent_replacement(target, stmt.span);
                // `c = if cond { c } else { new }`: on one way in the new value
                // is the old one, on the other the old one is garbage. Which
                // way is only known at run time, and the release pass can't
                // name one holder for it, so the assignment goes into each arm:
                // `c = c` writes nothing, and `c = new` releases the old `c`
                // like any other write over it (#1841).
                if let Some(split) = Self::assign_into_arms(stmt, target, value) {
                    self.lower_expr(&split)?;
                    return Ok(());
                }
                // `p = p`, `s.f = s.f`: nothing changes, and releasing the
                // slot before the store would free the value being stored.
                if same_place(target, value) {
                    return Ok(());
                }
                let (val_op, val_ty) = self.lower_moved_value(value, Self::peel_field_path(target).0.name())?;
                // Before any widening into `T?`: a link stored into a slot is
                // registered as the link, not as the optional around it.
                let unwrapped_val = val_op.clone();
                self.last_stmt_value = Some((val_op.clone(), val_ty.clone()));
                self.mark_consumed_by(value);
                // OPT6/#380: widen a bare `T` into `Some(T)` when the lvalue is an
                // `Option<T>` place (reassignment or index/field store). The checker
                // accepts the widening; without the wrap the bare value lands in the
                // slot and a later `?` read misses the `Some` (or corrupts the tag).
                let place_ty = self
                    .ctx
                    .lookup_raw_type(target.id)
                    .map(std::borrow::Cow::into_owned)
                    .map(|t| self.ctx.type_to_mir(&t));
                let (val_op, val_ty) = match &place_ty {
                    // CV1a: a narrower integer widens into the place. A field
                    // store converted it on its own; `v[i] = a` and
                    // `m[k] = a` handed the runtime the narrow bytes, so an
                    // `i32` -7 read back from an `i64` slot as 4294967289.
                    Some(pt) if pt.is_int_like() && val_ty.is_int_like() && *pt != val_ty => {
                        (self.widen_operand(val_op, pt), pt.clone())
                    }
                    Some(pt) => self.wrap_for_option_place(val_op, val_ty, pt),
                    None => (val_op, val_ty),
                };
                self.note_linear_write(target, &val_op, matches!(value.kind, ExprKind::None));
                // The container this place *held* is about to be nobody's, and
                // its records name it by address on every target it points at.
                // Drop them before the store — a target deleted later would
                // otherwise walk a record for storage the program has finished
                // with (#983). Read the place first, so this is the old value.
                if matches!(&target.kind, ExprKind::Field { .. } | ExprKind::Ident(_)) {
                    if let Some(func) = self
                        .ctx
                        .lookup_raw_type(target.id)
                        .map(std::borrow::Cow::into_owned)
                        .and_then(|t| self.ctx.container_link_forget(&t))
                    {
                        let (old_op, _) = self.lower_expr(target)?;
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                            dst: None,
                            func: FunctionRef::runtime(func.to_string()),
                            args: vec![old_op],
                        }));
                    }
                }
                // A container of links that arrived whole — a `filter` result,
                // say — carries edges nothing recorded. Register them here; the
                // records dedupe per (container, target), so this is free where
                // the pushes already did it.
                if let Some(func) = self
                    .ctx
                    .lookup_raw_type(value.id)
                    .map(std::borrow::Cow::into_owned)
                    .and_then(|t| self.ctx.container_link_registration(&t))
                {
                    // The container itself, not the optional a `T?` place
                    // wrapped it in: the runtime reads the handle as a vector.
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: FunctionRef::runtime(func.to_string()),
                        args: vec![unwrapped_val.clone()],
                    }));
                }
                // A whole aggregate written over a name carries whatever edges
                // its fields hold, and nothing recorded them against this slot —
                // a literal filled its fields before it had one, and a tuple or
                // a function result was recorded, if at all, somewhere else.
                let struct_assigned = matches!(&target.kind, ExprKind::Ident(_));
                // `p.x = v`, `(*p).x = v`, `p[i] = v`: the store lands at the
                // address the pointer reaches, not in a copy of what it points
                // at. A copy is what `(*p).y = v` wrote into, and the write
                // was lost without a word.
                if matches!(&target.kind, ExprKind::Field { .. } | ExprKind::Index { .. })
                    && self.through_pointer(target)
                {
                    let (addr, ty) = self.pointer_place_address(target, true)?;
                    self.emit_pointer_check(&addr, true, rask_layout::size_of(&ty, self.ctx.target()) as i64);
                    let addr = match addr {
                        MirOperand::Local(id) => id,
                        other => {
                            let tmp = self.builder.alloc_temp(MirType::Ptr);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: tmp,
                                rvalue: MirRValue::Use(other),
                            }));
                            tmp
                        }
                    };
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                        addr,
                        offset: 0,
                        value: val_op,
                        store_size: rask_layout::size_of(&ty, self.ctx.target()),
                        field: None,
                    }));
                    return Ok(());
                }
                match &target.kind {
                    ExprKind::Ident(name) => {
                        self.open_assign_loan(name);
                        let (local_id, dst_ty) = self
                            .locals
                            .get(name)
                            .cloned()
                            .ok_or_else(|| LoweringError::UnresolvedVariable(name.clone()))?;
                        // A link slot bound where it sits in a fixed array
                        // (`for mutate l in arr`, or a tuple's link part) is an
                        // edge write into that array, as `arr[i] = b` is: the
                        // rack records the slot, so a delete clears it. A plain
                        // store left the slot naming a freed node.
                        let array_slot = matches!(self.placed_locals.get(&local_id), Some(None))
                            .then(|| self.place_addrs.get(&local_id).copied())
                            .flatten();
                        if let (Some(slot), true) = (array_slot, dst_ty.is_link_slot()) {
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                dst: None,
                                func: FunctionRef::runtime("rask_link_set".to_string()).storing_link(),
                                args: vec![MirOperand::Local(slot), val_op],
                            }));
                            return Ok(());
                        }
                        // mem.borrowing/M-rules: `p = expr` on an aggregate `mutate`
                        // param copies bytes through the caller's pointer. Aggregates
                        // are passed by pointer, so lower as a Store — DCE keeps it and
                        // codegen emits the through-pointer copy so the caller sees the
                        // reassignment. Scalar (Copy) params are passed by value, not
                        // by pointer: storing through them would dereference the value
                        // as an address (segfault), so they fall through to a plain
                        // local Assign — the Copy is mutated in place with no writeback,
                        // matching `modify_int(x)` in the spec.
                        let assigns_through = self.meta(name)
                            .map(|m| m.assigns_through)
                            .unwrap_or(false);
                        // #270: a scalar `mutate` param's local is a pointer — the
                        // store must use the *scalar* size, not the pointer's, or it
                        // clobbers the adjacent field (e.g. `swap_fields(p.x, p.y)`).
                        let scalar_mutate = self.meta(name).and_then(|m| m.scalar_through_ptr.clone());
                        // A cell is an address whether or not it came from a
                        // parameter, so the scalar case doesn't need the
                        // `mutate` half of the test any more (#1011).
                        // A local whose links the rack records by its address
                        // is written in place, so it keeps that address for
                        // its whole life. An `Assign` would make a new SSA
                        // version in a new slot, leaving the old one's bytes
                        // naming a node its record no longer covers, and the
                        // forget at return then read a freed rack through them.
                        //
                        // Not a parameter: its name is the caller's storage,
                        // so a write in place would land in the caller's slot,
                        // and what the old value was is the caller's to free.
                        //
                        // A name an `ensure` reads is written in place too: the
                        // hook holds its address, and the ensure reads whatever
                        // it holds when the block ends. As an `Assign` the new
                        // value was a store into that address that nothing
                        // paired with a release of the old one (#1895). In the
                        // hook's own copy of the body the name is the frame's
                        // cell, an addressed local, and takes the other path
                        // below, which releases the old value the same way.
                        let in_place = struct_assigned
                            && scalar_mutate.is_none()
                            && !assigns_through
                            && !self.builder.is_param(local_id)
                            && !self.addressed_locals.contains(&local_id)
                            && matches!(
                                dst_ty,
                                MirType::Struct(_) | MirType::Tuple(_) | MirType::Array { .. }
                                    | MirType::Enum(_) | MirType::Option(_) | MirType::Result { .. }
                            )
                            && (self.ctx.mir_has_guarded_link(&dst_ty)
                                || self.ctx.struct_carries_links(&dst_ty)
                                || self.ensure_read_names.contains(name));
                        let store_through_ptr = scalar_mutate.is_some()
                            || (assigns_through && mutate_param_by_pointer(&dst_ty))
                            || in_place;
                        if store_through_ptr {
                            let store_size = match &scalar_mutate {
                                Some(sty) => rask_layout::size_of(sty, self.ctx.target()),
                                None => rask_layout::size_of(&dst_ty, self.ctx.target()),
                            };
                            let _ = val_ty;
                            // What the caller's slot is about to lose. Same
                            // reasoning as a field assignment one level out:
                            // mem.parameters/PM2 says a `mutate` slot always
                            // arrives holding a value, so writing a new one over
                            // it is always a replacement, and the containers the
                            // old one held had nowhere to go (#1198).
                            //
                            // Two shapes reach this. An aggregate's slot holds
                            // the value, so the walk over `dst_ty` finds what it
                            // holds. A container's slot holds the handle, and
                            // where `dst_ty` there is a bare `Ptr` the written
                            // type is where the kind comes from, the same way a
                            // field assignment gets it.
                            //
                            // A plain scalar goes through this branch too, with
                            // a cell for a destination, and a cell's contents
                            // are the release pass's to place.
                            //
                            // An in-place local's old value may have been
                            // handed on first (`v.push(t)` then `t = …`), and
                            // then the bytes still in the slot are the new
                            // owner's. Whether the frame still owns it is the
                            // release pass's to say: a `ZeroAggregate` before
                            // the store makes a new value in the slot, and that
                            // pass releases the old one there exactly when it
                            // is still ours — under a drop flag when that holds
                            // on some paths only. Its vectors take their link
                            // records with them when they're freed. A field
                            // the new value took from the old one was zeroed by
                            // the take, so releasing the rest is safe too.
                            //
                            // A `mutate` aggregate that isn't Copy is the same:
                            // the frame holds the caller's slot for the call,
                            // so whether the
                            // old value is still there to release — it may have
                            // moved out on some paths — is the release pass's
                            // to say (#1903).
                            let held_param = assigns_through
                                && scalar_mutate.is_none()
                                && self.builder.is_param(local_id)
                                && matches!(
                                    dst_ty,
                                    MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)
                                        | MirType::Array { .. } | MirType::Option(_) | MirType::Result { .. }
                                )
                                && !self
                                    .ctx
                                    .lookup_raw_type(target.id)
                                    .is_some_and(|t| self.ctx.is_copy(&t));
                            let renew = in_place || held_param;
                            // A whole variable given away is taken when the
                            // slot isn't the frame's own (a `mutate` parameter,
                            // an addressed variable: `moving_reads`), leaving
                            // it empty. So the write that refills it can always
                            // release what the slot holds: the old value on a
                            // path that never gave it away, nothing on one
                            // that did (#1903).
                            // `c = c` (or `c = { c }`): the value is the slot.
                            // Renewing would release it and then copy the
                            // released bytes back.
                            if renew && matches!(&val_op, MirOperand::Local(v) if *v == local_id) {
                                return Ok(());
                            }
                            let replaced = if renew {
                                None
                            } else if assigns_through {
                                // A closure slot is a scalar one: the local is
                                // the pointer, and the closure's type is the
                                // one released. The checker refuses to keep a
                                // borrowed closure in a variable, so whatever
                                // the caller's slot holds is its own.
                                self.released_on_overwrite(target, false, scalar_mutate.as_ref().unwrap_or(&dst_ty), true)
                            } else {
                                None
                            };
                            // A link is an edge write: through the rack, into
                            // the caller's slot.
                            if scalar_mutate.as_ref().is_some_and(MirType::is_link_slot) {
                                self.emit_link_store(local_id, MirOperand::Constant(MirConst::Int(0)), val_op, None);
                                return Ok(());
                            }
                            // The caller's slot keeps its address, so its edges
                            // move with the store, as a field store's do.
                            let guarded = match &val_op {
                                MirOperand::Local(v)
                                    if scalar_mutate.is_none() && self.ctx.mir_has_guarded_link(&dst_ty) =>
                                {
                                    self.emit_link_guarded(MirOperand::Local(local_id), *v, false);
                                    Some(*v)
                                }
                                _ => None,
                            };
                            if scalar_mutate.is_none() {
                                self.emit_aggregate_edge_stores(
                                    local_id,
                                    MirOperand::Constant(MirConst::Int(0)),
                                    &dst_ty,
                                    &val_op,
                                    !in_place,
                                    None,
                                );
                            }
                            if let Some(ty) = replaced {
                                self.builder.push_stmt(MirStmt::dummy(
                                    MirStmtKind::ReleaseSlot { addr: local_id, offset: 0, ty },
                                ));
                            }
                            if renew {
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: local_id }));
                            }
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                                addr: local_id,
                                offset: 0,
                                value: val_op,
                                store_size,
                                field: None,
                            }));
                            if let Some(v) = guarded {
                                self.emit_link_guarded(MirOperand::Local(local_id), v, true);
                            }
                        } else {
                            // A closure writing over a capture it reaches by
                            // address replaces the value its creating frame (or
                            // its environment) holds: the same write a `mutate`
                            // parameter's is above, and the same release.
                            // `|| { line = Line { … } }` leaked the line it
                            // replaced (#1448), and a `lines()` loop body doing
                            // `block = Vec.new()` every block. A closure too:
                            // the checker refuses to keep a borrowed one in a
                            // variable, so the one replaced is the variable's.
                            let replaced = if self.addressed_locals.contains(&local_id) {
                                self.released_on_overwrite(target, false, &dst_ty, true)
                            } else {
                                None
                            };
                            if let Some(ty) = replaced {
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ReleaseSlot {
                                    addr: local_id,
                                    offset: 0,
                                    ty,
                                }));
                            }
                            // The value being replaced may hold links behind a
                            // tag; they go before the new one is recorded below.
                            if struct_assigned && self.ctx.mir_has_guarded_link(&dst_ty) {
                                self.emit_link_guarded(MirOperand::Local(local_id), local_id, false);
                            }
                            // `t = a` copies the array the way `let t = a`
                            // does; aliased, `a = …` after it changed `t`.
                            // The `ZeroAggregate` makes a new value in the
                            // slot, so the release pass gives back the old one
                            // while it is still the frame's.
                            if !self.addressed_locals.contains(&local_id)
                                && self.reads_caller_array_slot(value, &dst_ty)
                            {
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: local_id }));
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                                    addr: local_id,
                                    offset: 0,
                                    value: val_op,
                                    store_size: rask_layout::size_of(&dst_ty, self.ctx.target()),
                                    field: None,
                                }));
                            } else {
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                    dst: local_id,
                                    rvalue: MirRValue::Use(val_op),
                                }));
                            }
                            self.retain_copy_of_place(local_id, value);
                        }
                        // After the write, not before: the slots have to hold the
                        // links before there is anything to record. Through a
                        // pointer the edge stores above already did it.
                        if struct_assigned && !store_through_ptr {
                            let dst_ty = dst_ty.clone();
                            self.emit_struct_link_registration(local_id, &dst_ty);
                        }
                    }
                    // Field assignment: obj.field = value → Store at field offset
                    ExprKind::Field { object, .. }
                        if self.ctx.stand_in
                            && self.ctx.lookup_raw_type(object.id).is_some_and(|t| {
                                matches!(*t, rask_types::Type::Error) || t.has_unsolved_var()
                            }) =>
                    {
                        // A store into a value of unknown type
                        // (`lower_unknown`): the value is read, not handed on.
                        self.read_for_unknown(val_op, val_ty)?;
                        let (obj_op, obj_ty) = self.lower_expr(object)?;
                        self.read_for_unknown(obj_op, obj_ty)?;
                    }
                    ExprKind::Field { object, field, .. } => {
                        // `box.write().field = v`. The receiver is a lock chain,
                        // so lowering it as an ordinary expression takes the
                        // lock and gives it straight back — the store then
                        // landed after the release, through a guard nobody
                        // held, and with no field type to size it by: a string
                        // went into a 16-byte slot as a bare word and read back
                        // as garbage. The `with` form was right all along, which
                        // is what made this look like a string bug (#1232).
                        if let Some((box_obj, acquire, release)) = self.sync_guard(object) {
                            let (box_op, _, guard_local, guard_ty) =
                                self.acquire_sync_guard(box_obj, acquire)?;
                            if let Some((offset, fty, fsize)) =
                                self.field_offset_ty_size(&guard_ty, field)
                            {
                                // The value the slot is about to lose, exactly
                                // as the place-chain path below gives it back.
                                if let Some(old) = self.replaced_slot_type(target, reuses_old, &fty) {
                                    self.builder.push_stmt(MirStmt::dummy(
                                        MirStmtKind::ReleaseSlot { addr: guard_local, offset, ty: old },
                                    ));
                                }
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                                    addr: guard_local,
                                    offset,
                                    value: val_op,
                                    store_size: fsize,
                                    field: self.field_slot_of(&guard_ty, field),
                                }));
                                if let Some(release) = release {
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                        dst: None,
                                        func: release.call(),
                                        args: vec![box_op],
                                    }));
                                }
                                return Ok(());
                            }
                            // No layout for the payload — release and fall
                            // through rather than leave the lock held.
                            if let Some(release) = release {
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                    dst: None,
                                    func: release.call(),
                                    args: vec![box_op],
                                }));
                            }
                        }
                        // A `mutate h: Link<T>` holds the caller's slot. The
                        // node is what the slot names now, read into a link
                        // local for the length of this store, so the write is
                        // an edge write against the node like any other.
                        let rebound = self.node_through_mutate_link(target);
                        let chain = self.lower_place_chain(target);
                        if let Some((name, saved)) = rebound {
                            self.locals.insert(name, saved);
                        }
                        // #411: a place rooted at an aggregate local (`p.x`,
                        // `ln.a.x`, tuple fields) projects straight to base+offset
                        // as one store. This avoids loading an intermediate field
                        // as a value copy and losing the write on native.
                        if let Some((base, offset, fty, fsize)) = chain {
                            let slot = self
                                .lower_place_chain(object)
                                .and_then(|(_, _, oty, _)| self.field_slot_of(&oty, field));
                            return self.store_into_place(base, offset, fty, fsize, slot, val_op, val_ty, target, reuses_old, None);
                        }
                        // A place rooted at an index, with any number of fields
                        // after it. #411 fixed the one-field forms; two dropped
                        // the write again, silently, on native only:
                        // `pool[h].health.current = 42` read back 100, and
                        // `v[i].a.x = 88` read back the original. The old code
                        // matched on `object` being the index, which only ever
                        // sees the last field, and everything deeper fell through
                        // to the generic path — which loads the intermediate
                        // aggregate as a value copy and stores into the copy.
                        let (index_base, path) = Self::peel_field_path(target);
                        if let ExprKind::Index { object: coll, index: idx } = &index_base.kind {
                            let map = if self.is_vec_expr(coll) {
                                Some(false)
                            } else if self.is_map_expr(coll) {
                                Some(true)
                            } else {
                                None
                            };
                            if let Some(map) = map {
                                // Reading `v[i]` or `m[k]` copies the element
                                // (value semantics for `let p = v[i]`), so a
                                // store into that copy is lost. The store goes
                                // to the element's own address instead. A Map
                                // took the plain read and dropped the write
                                // (#1440).
                                let elem_ty = self
                                    .ctx
                                    .lookup_raw_type(index_base.id)
                                    .map(|t| self.ctx.type_to_mir(&t))
                                    .or_else(|| self.collection_elem_of_expr(coll));
                                // Only while the path stays in the element's own
                                // bytes. An element that is a link or a `Heap`, or
                                // a field on the way that is one, points at the
                                // value: `links[0].n = 8` wrote into the vector's
                                // word instead of the node (#2293). `place_addr`
                                // follows those pointers.
                                let elem_ty = elem_ty.filter(|t| self.field_path_stays_inline(t, &path));
                                if let Some(elem_ty) = elem_ty {
                                    if let Some((offset, fsize, fty)) = self.field_path_offset_ty(&elem_ty, &path) {
                                        let slot = self.field_path_slot(&elem_ty, &path);
                                        let (coll_op, _) = self.lower_expr(coll)?;
                                        let idx_op = self.lower_index_of(coll, idx)?;
                                        let base = self.emit_element_slot(coll_op.clone(), idx_op, map);
                                        let holder = ElementHolder { coll: coll_op, map, slot: base };
                                        return self.store_into_place(
                                            base, offset, fty, fsize, slot, val_op, val_ty, target, reuses_old,
                                            Some(&holder),
                                        );
                                    }
                                }
                            }
                        }
                        // Anything else with storage of its own (`ps[1].x`,
                        // `h.pts[1].y` through a Heap, `p.pts[1].y` through a
                        // pointer) is stored into at its address. Reading
                        // the object would give a copy to store into.
                        if let Some((addr, oty)) = self.place_addr(object)? {
                            let (addr, oty) = self.follow_boxes(addr, oty);
                            if let (MirOperand::Local(base), Some((offset, fty, fsize))) =
                                (&addr, self.field_offset_ty_size(&oty, field))
                            {
                                let slot = self.field_slot_of(&oty, field);
                                return self.store_into_place(*base, offset, fty, fsize, slot, val_op, val_ty, target, reuses_old, None);
                            }
                        }
                        let (obj_op, obj_ty) = self.lower_expr(object)?;
                        let slot = self.field_slot_of(&obj_ty, field);
                        // A base with no layout to say where the field is gets
                        // no store. It used to get one at offset 0, over
                        // whatever field sits there.
                        let Some((offset, _, fsize)) = self.field_offset_ty_size(&obj_ty, field) else {
                            return Err(LoweringError::InvalidConstruct(format!(
                                "no layout for `.{field}` on a {obj_ty:?} to assign through"
                            )));
                        };
                        let base_local = match obj_op {
                            MirOperand::Local(id) => id,
                            _ => {
                                let tmp = self.builder.alloc_temp(obj_ty);
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                    dst: tmp,
                                    rvalue: MirRValue::Use(obj_op),
                                }));
                                tmp
                            }
                        };
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                            addr: base_local,
                            offset,
                            value: val_op,
                            store_size: fsize,
                            field: slot,
                        }));
                    }
                    // Index assignment: a[i] = val
                    ExprKind::Index { object, index } if self.view_elem_of(object).is_some() => {
                        let elem = self.view_elem_of(object).expect("checked by the guard");
                        let old = self.replaced_slot_type(target, reuses_old, &self.ctx.type_to_mir(&elem));
                        return self.lower_view_store(object, index, &elem, val_op, old);
                    }
                    ExprKind::Index { object, index } => {
                        // A pool index is a handle, not a position. Falling through
                        // to the vector store below used it as one, and a
                        // handle is `index:32 | generation:32` — so the store landed
                        // far outside the arena and `pool[h] = 7` segfaulted for any
                        // element type with no field to write (#719). The field-path
                        // case above already routed pools correctly; a bare element
                        // never reached it.
                        // An array inside other storage (`self.buf[i] = b`,
                        // `grid[0][1] = 9`) is stored into at its own address.
                        // Reading it gives a copy, and the store landed in the
                        // copy, so `Blocks.push` in digest lost every byte.
                        let addressed = if self.is_fixed_array(object) { self.place_addr(object)? } else { None };
                        let (obj_op, obj_ty) = match addressed {
                            Some(found) => found,
                            None => self.lower_expr(object)?,
                        };
                        let idx_op = self.lower_index_of(object, index)?;

                        // A lane vector's lanes sit in its slot like an
                        // array's elements (type.simd/LA1).
                        if let MirType::Array { ref elem, len } | MirType::SimdVector { ref elem, lanes: len } = obj_ty {
                            self.guard_array_index(&idx_op, len);
                            // Fixed-size array: direct store at base + index * elem_size
                            if let MirOperand::Local(base_id) = obj_op {
                                // An element that is or holds a link is an edge
                                // write: `h.to[i] = b` must move the slot's
                                // record like `h.to = …` does, or delete nulls
                                // the wrong slot and teardown trusts a record
                                // that isn't where the slot says (#1795).
                                if elem.is_link_slot() || self.ctx.struct_carries_links(elem) {
                                    let (root, at) = match self.lower_place_chain(object) {
                                        Some((root, off, _, _)) => (root, off),
                                        None => (base_id, 0),
                                    };
                                    let scaled = self.builder.alloc_temp(MirType::I64);
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                        dst: scaled,
                                        rvalue: MirRValue::BinaryOp {
                                            op: crate::operand::BinOp::Mul,
                                            left: idx_op.clone(),
                                            right: MirOperand::Constant(MirConst::Int(rask_layout::size_of(elem.as_ref(), self.ctx.target()) as i64)),
                                        },
                                    }));
                                    let elem_at = if at == 0 {
                                        MirOperand::Local(scaled)
                                    } else {
                                        let sum = self.builder.alloc_temp(MirType::I64);
                                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                            dst: sum,
                                            rvalue: MirRValue::BinaryOp {
                                                op: crate::operand::BinOp::Add,
                                                left: MirOperand::Local(scaled),
                                                right: MirOperand::Constant(MirConst::Int(at as i64)),
                                            },
                                        }));
                                        MirOperand::Local(sum)
                                    };
                                    if elem.is_link_slot() {
                                        self.emit_link_store(root, elem_at, val_op, None);
                                        return Ok(());
                                    }
                                    let elem_ty = (**elem).clone();
                                    self.emit_aggregate_edge_stores(root, elem_at, &elem_ty, &val_op, true, None);
                                }
                                // The element the slot is about to lose, as a
                                // field store gives its old value back. Left
                                // out, `a[0] = s` on a `[string; 2]` leaked the
                                // string it replaced (#1884).
                                //
                                // Through a field (`s.v[1] = t`) the store lands
                                // in a copy of `s`, which is the value from then
                                // on; the release pass reads the write as one
                                // into the aggregate the array sits in, so the frame
                                // releases that copy and not the stale original.
                                let elem_ty = (**elem).clone();
                                if let Some(old) = self.replaced_slot_type(target, reuses_old, &elem_ty) {
                                    let scaled = self.builder.alloc_temp(MirType::I64);
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                        dst: scaled,
                                        rvalue: MirRValue::BinaryOp {
                                            op: crate::operand::BinOp::Mul,
                                            left: idx_op.clone(),
                                            right: MirOperand::Constant(MirConst::Int(rask_layout::size_of(&elem_ty, self.ctx.target()) as i64)),
                                        },
                                    }));
                                    let at = self.builder.alloc_temp(MirType::Ptr);
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                        dst: at,
                                        rvalue: MirRValue::BinaryOp {
                                            op: crate::operand::BinOp::Add,
                                            left: MirOperand::Local(base_id),
                                            right: MirOperand::Local(scaled),
                                        },
                                    }));
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ReleaseSlot {
                                        addr: at,
                                        offset: 0,
                                        ty: old,
                                    }));
                                }
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ArrayStore {
                                    base: base_id,
                                    index: idx_op,
                                    elem_size: rask_layout::size_of(elem.as_ref(), self.ctx.target()),
                                    inline: elem.stored_inline_in_array(),
                                    value: val_op,
                                }));
                            }
                        } else {
                            // A map key is not a position: a vector store on
                            // a map took the key's address as the index, and
                            // `m["a"] = 1` panicked with `index is
                            // 140728023345216 but length is 8`.
                            if self.is_map_expr(object) {
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                    dst: None,
                                    func: crate::runtime_ops::map_set(),
                                    args: vec![obj_op, idx_op, val_op],
                                }));
                            } else {
                                // `v[i] = x` is `v.replace(i, x)` with the old
                                // element handed to a temporary the frame
                                // releases, so a slot has one way to be written.
                                let old = self.builder.alloc_temp(val_ty.clone());
                                let edge = self.container_edge_call(
                                    "Vec_replace",
                                    &[obj_op.clone(), idx_op.clone(), unwrapped_val.clone()],
                                );
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                    dst: Some(old),
                                    func: FunctionRef::native("Vec_replace".to_string()),
                                    args: vec![obj_op, idx_op, val_op],
                                }));
                                // A link written into a slot is an edge its
                                // node's delete has to reach (mem.racks/RK3).
                                if let Some((func, args)) = edge {
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                        dst: None,
                                        func: FunctionRef::runtime(func.to_string()).storing_link(),
                                        args,
                                    }));
                                }
                            }
                        }
                    }
                    // `*b = v` on a `Heap` writes the payload: the value in
                    // the block goes back first (a no-op on one moved out,
                    // whose slot the take zeroed), and the box keeps the
                    // block. Read as `b = v` it overwrote the box (#2637).
                    ExprKind::Unary { op: UnaryOp::Deref, .. } if self.heap_deref_operand(target).is_some() => {
                        let boxed = self.heap_deref_operand(target).expect("just checked");
                        let Some((MirOperand::Local(base), payload)) = self.place_addr(boxed)? else {
                            return Err(LoweringError::InvalidConstruct("`*b = v` on a box with no block to write".into()));
                        };
                        let size = rask_layout::size_of(&payload, self.ctx.target());
                        let val_op = self.as_slot_value(val_op, &payload);
                        return self.store_into_place(base, 0, payload, size, None, val_op, val_ty, target, reuses_old, None);
                    }
                    // Deref assignment: *ptr = value → Store through pointer
                    ExprKind::Unary { op: UnaryOp::Deref, operand } => {
                        let (addr_op, _) = self.lower_expr(operand)?;
                        let addr_local = match addr_op {
                            MirOperand::Local(id) => id,
                            _ => {
                                let tmp = self.builder.alloc_temp(MirType::Ptr);
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                    dst: tmp,
                                    rvalue: MirRValue::Use(addr_op),
                                }));
                                tmp
                            }
                        };
                        // As wide as the pointee. A raw pointer's MIR type is
                        // a bare `Ptr` — the pointee only survives in the
                        // checker's type — and a whole-word store through a
                        // `*u8` clobbered the seven bytes after it, running
                        // off the end of the allocation on the last one
                        // (#1128).
                        let pointee = self
                            .ctx
                            .lookup_raw_type(operand.id)
                            .and_then(|t| match &*t {
                                rask_types::Type::RawPtr(inner) => Some(self.ctx.type_to_mir(inner)),
                                _ => None,
                            })
                            .or_else(|| place_ty.clone())
                            .unwrap_or_else(|| val_ty.clone());
                        let val_op = self.as_slot_value(val_op, &pointee);
                        let store_size = rask_layout::size_of(&pointee, self.ctx.target());
                        if matches!(self.ctx.lookup_raw_type(operand.id).as_deref(), Some(rask_types::Type::RawPtr(_))) {
                            self.emit_pointer_check(&MirOperand::Local(addr_local), true, store_size as i64);
                        }
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                            addr: addr_local,
                            offset: 0,
                            value: val_op,
                            store_size,
                            field: None,
                        }));
                    }
                    // The checker rejects every other target (E0916).
                    _ => {
                        return Err(LoweringError::InvalidConstruct(format!(
                            "can't assign to a {} — an assignment target has to be a variable, \
                             a field, or an index",
                            rask_ast::expr::expr_kind_name(&target.kind)
                        )));
                    }
                }
                Ok(())
            }

            // While loop (spec L5)
            StmtKind::While { label, cond, body } => self.lower_while(label.as_deref(), cond, body),

            // For loop - desugar to while with iterator
            StmtKind::For {
                label,
                binding,
                mutate,
                iter,
                body,
            } => self.lower_for(label.as_deref(), binding, *mutate, iter, body),

            // Infinite loop
            StmtKind::Loop { label, body } => self.lower_loop(label.as_deref(), body),

            // Break
            StmtKind::Break { label, value } => self.lower_break(label.as_deref(), value.as_ref()),

            // Continue
            StmtKind::Continue(label) => self.lower_continue(label.as_deref()),

            // Tuple destructuring
            StmtKind::MutTuple { patterns, init }
            | StmtKind::LetTuple { patterns, init } => {
                // Flattening the pattern to a name list loses the shape: a
                // nested `((a, b), c)` then read a, b and c off the *outer*
                // tuple at flat positions 0, 1, 2, and a wildcard shifted
                // everything after it up one (#442). Only a pattern that's
                // already flat can use the name-list path — which is also where
                // channel handles and type-prefix tracking live.
                if patterns.iter().all(|p| matches!(p, TuplePat::Name(_))) {
                    let names: Vec<String> = rask_ast::stmt::tuple_pats_flat_names(patterns)
                        .into_iter().map(|s| s.to_string()).collect();
                    self.lower_tuple_destructure(&names, init)
                } else {
                    let taken = self.destructured_slot(init);
                    let (init_op, init_ty) = match &taken {
                        Some((id, ty)) => (MirOperand::Local(*id), ty.clone()),
                        None => self.lower_expr(init)?,
                    };
                    let copied_from = self.reads_borrowed_storage(init)
                        .then(|| self.ctx.lookup_raw_type(init.id).map(std::borrow::Cow::into_owned))
                        .flatten();
                    let checked = self.ctx.lookup_raw_type(init.id).map(std::borrow::Cow::into_owned);
                    self.destructure_tuple_pattern(
                        patterns,
                        &init_op,
                        &init_ty,
                        copied_from.as_ref(),
                        checked.as_ref().map(|t| (init, "", t)),
                        taken.map(|(id, _)| (id, 0, Vec::new())),
                    )
                }
            }

            // `let Point(x, y) = p` reads each field into its name. Any other
            // pattern, one with an `else`, or one with a pattern inside a
            // field (`Line(a: Point(x, y), b)`), is lowered the way `is`
            // lowers it; without an `else` the checker proved it can't fail.
            StmtKind::LetPattern { pattern, init, else_branch: None, .. }
                if matches!(&pattern.kind, PatternKind::Struct { fields, .. }
                    if fields.iter().all(|(_, _, p)| matches!(p.kind, PatternKind::Ident(_)))) =>
            {
                self.lower_struct_destructure(pattern, init)
            }
            StmtKind::LetPattern { pattern, init, else_branch, .. } => {
                self.lower_let_pattern(pattern, init, else_branch.as_deref())
            }

            // While-let pattern loop
            StmtKind::WhileLet { label, pattern, expr, body } => {
                let check_block = self.builder.create_block();
                let body_block = self.builder.create_block();
                let exit_block = self.builder.create_block();

                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

                self.builder.switch_to_block(check_block);
                let (val, val_ty) = self.lower_scrutinee(expr)?;
                // Same test `if … is` makes: type-context routing, so `while
                // c() is Reading as r` against `Reading or RecvErr` is the ok
                // side, and both tags of a flat `T? or E`.
                let niche = self.option_niche(expr, &val_ty);
                let is_niche = niche.is_some();
                let test = self.emit_is_test(expr, &val, &val_ty, niche, pattern, exit_block)?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: body_block }));

                self.builder.switch_to_block(body_block);
                // The pattern's names are one turn's, like the body's own
                // variables: they end at the end of each turn and at `break`
                // and `continue`. Bound outside any scope, they lived as long
                // as the function, so what each turn's binding held was only
                // let go of once, at the function's end.
                let scope_depth = self.builder.scope_depth();
                let saved_locals = self.locals.clone();
                self.builder.open_scope();
                // Bind payload variables from the pattern
                // Optional: a Constructor pattern on a user enum takes each
                // field's type from the enum layout and never looks at this.
                let payload_ty = self.payload_type_of_niche(expr, &val_ty, is_niche);
                self.bind_tested_pattern(&test, pattern, expr, val, payload_ty, is_niche, &val_ty);
                let ensure_depth = self.ensure_stack.len();
                self.loop_stack.push(LoopContext {
                    label: label.clone(),
                    continue_block: check_block,
                    exit_block,
                    result_local: None,
                    ensure_depth,
                    scope_depth,
                });
                let lowered = self.lower_loop_body(body, ensure_depth, check_block);
                self.builder.close_scope();
                self.locals = saved_locals;
                lowered?;
                self.loop_stack.pop();
                self.ensure_stack.truncate(ensure_depth);

                self.builder.switch_to_block(exit_block);
                Ok(())
            }

            // Ensure (EN1–EN7): schedule cleanup to run at scope exit.
            // Body is lowered into a cleanup block; CleanupReturn terminators
            // at return/try sites chain through these blocks.
            StmtKind::Ensure { body, catch_handler } => {
                let cleanup_block = self.builder.create_block();
                let continue_block = self.builder.create_block();

                // Marker for MIRI/analysis
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePush { cleanup_block }));

                // C1/C2: an ensure the checker found something to cancel
                // gets a flag, set where that happens.
                let flag = if self.ctx.ensure_cancels.values().any(|es| es.contains(&stmt.id)) {
                    let receiver = self.ctx.ensure_subjects.get(&stmt.id).cloned();
                    let slot = receiver.as_ref().and_then(|n| self.locals.get(n)).map(|(id, _)| *id);
                    let flag = self.builder.alloc_local(format!("__ensure_res_{}", cleanup_block.0), MirType::I64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ResourceRegister {
                        dst: flag,
                        type_name: receiver.unwrap_or_else(|| "ensure".to_string()),
                        slot,
                    }));
                    self.ensure_flags.insert(stmt.id, flag);
                    Some(flag)
                } else {
                    None
                };
                self.ensure_stack.push(cleanup_block);

                // Reify a runtime hook so the body also runs if the scope unwinds
                // on a native panic (ctrl.panic/U1). Registered in the main flow at
                // schedule time; popped by the inline cleanup on a normal exit, so
                // only a panic reaches it via rask_ensure_run_all.
                let hook = self.try_reify_ensure_hook(body, catch_handler, flag);
                if let Some((thunk, captures)) = &hook {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsureHookRegister {
                        thunk: *thunk,
                        captures: captures.clone(),
                    }));
                }

                // Main flow skips to continue block (body runs at scope exit)
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: continue_block }));

                // Lower ensure body into cleanup block.
                // C1/C2: if receiver has a resource_id, check consumption first.
                self.builder.switch_to_block(cleanup_block);
                // Normal exit runs the inline cleanup — deregister the panic hook
                // first so it can't double-run.
                if let Some((_, captures)) = &hook {
                    let kept = captures.iter().filter(|c| c.by_ref).map(|c| c.local_id).collect();
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsureHookPop { kept }));
                }
                if let Some(resource_id) = flag {
                    // Check if resource was consumed → skip cleanup
                    let consumed = self.builder.alloc_temp(MirType::I64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(consumed),
                        func: crate::FunctionRef::reading(crate::RESOURCE_IS_CONSUMED),
                        args: vec![MirOperand::Local(resource_id)],
                    }));
                    let body_block = self.builder.create_block();
                    let skip_block = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: MirOperand::Local(consumed),
                        then_block: skip_block,
                        else_block: body_block,
                    }));
                    // skip_block: sentinel (consumed → skip cleanup)
                    self.builder.switch_to_block(skip_block);
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
                    // body_block: run the actual cleanup
                    self.builder.switch_to_block(body_block);
                }

                self.lower_ensure_body(body, catch_handler)?;
                // Sentinel for the end of the cleanup sub-CFG: control never
                // falls out of a cleanup block, it is spliced in at each exit.
                if self.builder.current_block_unterminated() {
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
                }

                self.builder.switch_to_block(continue_block);
                Ok(())
            }

            // Discard (D1): the value is released here and the name is
            // spent. The name stays in scope so the ownership check sees a
            // later use and reports it against this `discard`.
            StmtKind::Discard { name, .. } => {
                if let Some(&(local, _)) = self.locals.get(name) {
                    let ty = self
                        .ctx
                        .lookup_raw_type(stmt.id)
                        .map(std::borrow::Cow::into_owned)
                        .or_else(|| self.meta(name).and_then(|m| m.checked_type.clone()));
                    if let Some(ty) = &ty {
                        self.note_carrier_loss(ty, "discard", stmt.span);
                    }
                    let moves = ty.filter(|t| !self.ctx.is_copy(t));
                    if let Some(ty) = &moves {
                        let cause = self.ctx.move_cause_of(ty);
                        self.builder.note_moving(local, cause);
                    }
                    // A sequence loop's body reaches the loop's variables by
                    // address: take the value out, so the slot the enclosing
                    // frame frees on its way out is empty. Dropped in place,
                    // the frame freed it a second time.
                    let local = match &moves {
                        Some(_) if self.addressed_locals.contains(&local) => {
                            let mty = self.locals.get(name).map(|(_, t)| t.clone()).expect("a local found above");
                            self.take_through_address(local, &mty)
                        }
                        _ => local,
                    };
                    self.builder.push_stmt(MirStmt::new(MirStmtKind::Drop { local }, stmt.span));
                    self.builder.note_free(stmt.span, crate::FreedBy::Discard);
                }
                Ok(())
            }

            StmtKind::ComptimeIf(if_expr) => {
                // A condition the comptime interpreter can't see, because the
                // fact lives in lowering: `field.has<A>()` inside an unrolled
                // `comptime for` (type.annotations/AN6). Asked first: the
                // interpreter would only fail on it.
                if let Some(taken) = self.try_eval_comptime_if_locally(stmt) {
                    for s in taken {
                        self.lower_stmt(s)?;
                    }
                    return Ok(());
                }
                match self.ctx.folded.statements.get(&stmt.id) {
                    Some(super::FoldedStmt::Branch(arm)) => {
                        let taken = rask_ast::comptime_if::parts(stmt)
                            .and_then(|(_, then_branch, else_branch)| {
                                rask_ast::comptime_if::arm(then_branch, else_branch, *arm)
                            })
                            .ok_or_else(|| {
                                LoweringError::InvalidConstruct(
                                    "a settled `comptime if` has no branch to keep".to_string(),
                                )
                            })?;
                        for s in taken {
                            self.lower_stmt(s)?;
                        }
                        Ok(())
                    }
                    // Running while compiling: a `comptime if` is an `if`.
                    _ if self.runs_while_compiling() => self.lower_expr(if_expr).map(|_| ()),
                    _ => Err(LoweringError::InvalidConstruct(
                        "a `comptime if` reached lowering unsettled: its condition depends on \
                         something only an unrolled `comptime for` knows, and that isn't known here"
                            .to_string(),
                    )),
                }
            }

            // A `comptime { … }` block runs while compiling; the fold ran it.
            StmtKind::Comptime(stmts) => match self.ctx.folded.statements.get(&stmt.id) {
                Some(super::FoldedStmt::Ran) => Ok(()),
                None if self.runs_while_compiling() => self.lower_block(stmts).map(|_| ()),
                _ => Err(LoweringError::InvalidConstruct(
                    "a `comptime` block reached lowering without having run".to_string(),
                )),
            },

            // Every `comptime for` is written out before lowering, as a
            // plain body per instance (`rask-template`, ctrl.comptime/CT50).
            StmtKind::ComptimeFor { .. } => Err(LoweringError::InvalidConstruct(
                "internal: a `comptime for` reached lowering without being written out".to_string(),
            )),
            StmtKind::NamedArg { .. } => Err(LoweringError::InvalidConstruct(
                "internal: a `comptime for` field entry reached lowering without being written out".to_string(),
            )),
        }
    }

    /// A loop body: its statements in their own scope, then, if control
    /// reaches the end, one turn's close: the loop-scoped ensures (EN7), the
    /// end of the body's variables, and a jump to `next`.
    ///
    /// The ensures run before the variables end, as they do at `break` and
    /// `continue`. The other way round, `let t = Rack.new(); ensure
    /// println(t[l].name)` read the rack after the end of the turn had freed
    /// it.
    ///
    /// A body that already terminated has nothing to hand on. `return` is the
    /// case that matters: it terminates the block and leaves it that way, so
    /// terminating again overwrote the `return` with this goto and the value
    /// was silently thrown away — `for x in xs { return x }` ran the loop out
    /// and fell through to whatever followed (#635). `break` and `continue`
    /// leave a fresh dead block behind instead, so they still land here and
    /// still get their unreachable goto, same as before.
    ///
    /// `lower_block` snapshots `locals` for a braced block, but a loop body is
    /// lowered statement-by-statement and never goes through it. That's
    /// invisible for `locals` — the checker settled every name long before —
    /// and not for comptime-known strings, where a `let w = "limit"` shadowing
    /// an outer `let w = "spent"` outlived its loop and changed which field a
    /// later `value.(w)` read. Restores on the error path too, so a body that
    /// fails to lower doesn't leave its names behind.
    ///
    /// Every loop body goes through here rather than each writing the close
    /// out, so the next loop added gets it without anyone remembering to.
    pub(super) fn lower_loop_body(&mut self, body: &[Stmt], ensure_depth: usize, next: crate::BlockId) -> Result<(), LoweringError> {
        let saved = self.comptime_strings.clone();
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        let mut result = Ok(());
        for stmt in body {
            result = self.lower_stmt(stmt);
            if result.is_err() {
                break;
            }
        }
        let falls_through = self.builder.current_block_unterminated();
        if falls_through {
            self.emit_scope_cleanup(ensure_depth);
        }
        self.comptime_strings = saved;
        self.builder.close_scope();
        self.locals = saved_locals;
        if falls_through {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: next }));
        }
        result
    }

    /// The same field metadata, by type name — shared with the value form in
    /// `expr.rs`, which builds a runtime `Vec<FieldInfo>` out of it.
    pub(super) fn reflect_field_consts(
        &self,
        ty: &rask_types::Type,
    ) -> Result<Vec<super::ReflectFieldConst>, LoweringError> {
        use rask_ast::decl::field_attrs;

        // The layout is the one the type is laid out by: an instantiation's
        // own when mono made one, else the declaration's (#968). The shared
        // layout records a field's declared type, `Vec<T>` where the
        // instantiation says `Vec<i64>`, so the arguments are substituted back
        // in below.
        let checked = Some(ty);
        let found = self.ctx.struct_of(ty);
        let type_subst = rask_check::reflect::instance_subst(self.ctx.type_defs, ty);

        let Some((_, layout)) = found else {
            // The uninstantiated generic template gets lowered too (alongside
            // every real instantiation), with its type params still literal.
            // It's never actually run — type.generics/G2 treats an
            // uninstantiated generic body as a template, not code that has to
            // fully resolve — so one of its own parameters unrolls to nothing
            // instead of hard-erroring the whole compile. A non-struct type
            // still errors.
            if matches!(ty, rask_types::Type::UnresolvedNamed(n) if self.ctx.is_own_type_param(n)) {
                return Ok(Vec::new());
            }
            return Err(LoweringError::InvalidConstruct(format!(
                "reflect.fields<{}>(): not a struct type",
                rask_check::reflect::type_label(self.ctx.type_defs, ty).source()
            )));
        };

        let ordered: Vec<&rask_layout::FieldLayout> =
            layout.fields_in_declaration_order().into_iter().map(|(_, f)| f).collect();

        // The type each field was declared with. A shared layout — which an
        // instance keeps when its arguments fit it, `Holder<f64>` — holds a
        // word where the declaration says `T`, and the name read off it was
        // `i64`.
        let declared_fields = match checked {
            Some(rask_types::Type::Named(id) | rask_types::Type::Generic { base: id, .. }) => {
                match self.ctx.type_defs.get(*id) {
                    Some(rask_types::TypeDef::Struct { fields, .. }) => Some(fields),
                    _ => None,
                }
            }
            _ => None,
        };

        Ok(ordered
            .into_iter()
            .map(|fl| {
                let declared = declared_fields
                    .and_then(|fs| fs.iter().find(|(n, _)| *n == fl.name))
                    .map_or(&fl.ty, |(_, t)| t);
                let type_name =
                    rask_check::reflect::substituted_label(self.ctx.type_defs, declared, &type_subst);
                let wire = rask_check::reflect::wire_form(self.ctx.type_defs, declared, &type_subst);
                super::ReflectFieldConst {
                    name: fl.name.clone(),
                    type_name,
                    wire,
                    offset: fl.offset,
                    size: fl.size,
                    is_public: fl.is_public,
                    serial_name: field_attrs::serial_name(&fl.attrs, &fl.name),
                    serialized: fl.serialized,
                    has_default: fl.has_declared_default
                        || field_attrs::default_value(&fl.attrs).is_some(),
                    attrs: fl.attrs.clone(),
                }
            })
            .collect())
    }

    /// A `comptime if` whose condition only lowering can answer.
    ///
    /// `field.has<A>()` is a fact about the loop iteration being unrolled, and
    /// that state lives here, not in the comptime interpreter — so the
    /// interpreter reports "unknown method" and the branch used to survive as a
    /// runtime `if` on a constant. Cranelift folded the test, but both branches
    /// were still lowered, and lowering the untaken one is not harmless:
    /// `field.get<A>().weight` in the body has no annotation to read on a field
    /// that doesn't carry it (type.annotations/AN6). Folding here is what makes
    /// `comptime if` actually remove the branch.
    ///
    /// Returns the taken branch's statements, or `None` when the condition
    /// isn't one of these — the caller then tries the comptime interpreter.
    pub(super) fn try_eval_comptime_if_locally<'b>(&mut self, stmt: &'b Stmt) -> Option<&'b [Stmt]> {
        use rask_ast::comptime_if;
        let (cond, then_branch, else_branch) = comptime_if::parts(stmt)?;
        comptime_if::choose(cond, then_branch, else_branch, &mut |fact| {
            let answer = match &fact.kind {
                // A module const with a literal value.
                ExprKind::Ident(name) => {
                    let name = self.ctx.const_key_at(fact.id).unwrap_or(name);
                    let fact = self.const_facts.get(name)?;
                    let still_the_const = self.locals.get(name).is_none_or(|(l, _)| self.builder.is_const(*l));
                    return still_the_const.then(|| fact.clone());
                }
                // `reflect.name_of<T>()` (or `name_of<T>()` imported by
                // name) and the other answers that are one constant. The
                // list-valued ones build a vector, which a condition can't
                // compare.
                ExprKind::MethodCall { .. } | ExprKind::Call { .. } => {
                    let (module, method) = self.ctx.module_function(fact.id)?;
                    if module != "reflect"
                        || matches!(method.as_str(), "fields" | "methods" | "variants" | "interfaces" | "params")
                    {
                        return None;
                    }
                    let args = match &fact.kind {
                        ExprKind::MethodCall { args, .. } | ExprKind::Call { args, .. } => args,
                        _ => return None,
                    };
                    self.try_lower_reflect_call(fact.id, &method, args).ok()??
                }
                _ => return None,
            };
            match answer.0 {
                MirOperand::Constant(MirConst::Bool(b)) => Some(comptime_if::Fact::Bool(b)),
                MirOperand::Constant(MirConst::Int(n)) => {
                    // A reflect property's own type (`offset` is a `usize`).
                    let range = match &answer.1 {
                        MirType::U8 => comptime_if::int_range("u8"),
                        MirType::U16 => comptime_if::int_range("u16"),
                        MirType::U32 => comptime_if::int_range("u32"),
                        MirType::U64 => comptime_if::int_range("u64"),
                        MirType::I8 => comptime_if::int_range("i8"),
                        MirType::I16 => comptime_if::int_range("i16"),
                        MirType::I32 => comptime_if::int_range("i32"),
                        _ => None,
                    };
                    Some(comptime_if::Fact::Int(n as i128, range))
                }
                MirOperand::Constant(MirConst::String(s)) => Some(comptime_if::Fact::Str(s)),
                _ => None,
            }
        })
    }

    /// Try to evaluate a `comptime if` block at compile time.
    ///
    /// Returns `Some(stmts)` with the taken branch's statements if the condition
    /// evaluates successfully, or `None` if the block isn't a comptime if pattern.

    /// Give a copy of a Copy aggregate references of its own.
    ///
    /// `let p = items[0]` copies the bytes, and the bytes include the source's
    /// string pointers. Without references of its own the copy was a second
    /// name for the source's strings, so anything that released them while
    /// the copy lived freed what it read: `items[0].text = t`, a `with` block
    /// writing the field, `items[0] = x`, or `a.text = t` after `let c = a`.
    /// The source can be a collection slot, a `with` or `for mutate` binding,
    /// a `mutate` parameter, a field, or a local of the frame's own; all of
    /// them keep their references and can drop them while the copy lives.
    /// Should `let t = init` copy an array out of a place into `t`'s own
    /// slot? An array-to-array `Use` names the place's storage.
    ///
    /// A Copy array, from any place: `let t = s.one` then `s.one = …` changed
    /// what `t` read. A whole `mutate` array parameter too, which is moved
    /// out (taken, `TypedProgram::moving_reads`) and refilled. Not a non-Copy array
    /// read out of a field or an element: unpaired with a refill that read
    /// is a view of the slot (mem.borrowing/S1), and the checker stops it
    /// being read once the slot is written over.
    fn reads_caller_array_slot(&self, init: &Expr, ty: &MirType) -> bool {
        if !matches!(ty, MirType::Array { .. }) {
            return false;
        }
        let copy = self
            .ctx
            .lookup_raw_type(init.id)
            .is_some_and(|t| self.ctx.is_copy(&t));
        match &init.kind {
            ExprKind::Ident(name) => copy || self.meta(name).is_some_and(|m| m.assigns_through),
            ExprKind::Field { .. } | ExprKind::Index { .. } => copy,
            _ => false,
        }
    }

    pub(crate) fn retain_copy_of_place(&mut self, local: crate::LocalId, init: &Expr) {
        if !self.reads_borrowed_storage(init) {
            return;
        }
        let Some(ty) = self.ctx.lookup_raw_type(init.id).map(std::borrow::Cow::into_owned) else { return };
        // `v.get(i)` copies a Copy `T` out as a `T?`, which can be too wide
        // to be Copy itself. It is a copy all the same, and holds what `T`
        // holds.
        let ty = match (&init.kind, ty.as_option()) {
            (ExprKind::MethodCall { .. }, Some(inner)) => inner.clone(),
            _ => ty,
        };
        self.retain_bound_copy(local, &ty);
    }

    /// Does `expr` hand back bytes out of storage that keeps owning them?
    ///
    /// A place does: a name, a field, an index. So does a stdlib read that
    /// points into its receiver (`v.get(i)`, `m.get(k)`: `T?` copied out of
    /// the slot), and a `!` on either. A call of the program's own, a
    /// literal, or arithmetic builds a value nobody else holds.
    pub(crate) fn reads_borrowed_storage(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. } => true,
            ExprKind::Unwrap { expr: inner, .. } => self.reads_borrowed_storage(inner),
            ExprKind::MethodCall { method, .. } => {
                let Some(prefix) = self.ctx.recorded_prefix(expr.id) else { return false };
                let name = format!("{prefix}_{method}");
                rask_stdlib::mir_metadata::declared_shape(&name).is_some_and(|s| s.returns_a_view())
            }
            _ => false,
        }
    }

    /// `return p` on a Copy aggregate parameter, or on a part of one
    /// (`return w.line`), hands the caller a copy with references of its own.
    /// So does `return x` on a name for storage held elsewhere: a `with`
    /// binding, which is the element where it sits in its collection.
    ///
    /// The caller still owns `p`'s strings and releases them itself; a Copy
    /// argument can be passed again after the call. Returned as is, the
    /// result was a second owner of the same strings, and the container pass
    /// read the return as the callee keeping `p`, so the caller handed `p`
    /// over at every call: two calls, two releases of one string (#1447).
    /// The copy is a name of its own, so the parameter is only read, which
    /// is what a borrowed parameter is. A non-Copy parameter can only be
    /// returned when it was taken (`mem.parameters/PM6`), and moves out.
    ///
    /// A Copy part of a local (`return t.a`, `return v[0]` on a fixed array)
    /// is copied the same way, as `let x = v[0]` is. Returned as is, the
    /// release pass read the return as handing on the whole local, and the
    /// parts left behind were never released (#2067).
    ///
    /// A non-Copy part moves out instead (`return t.a`), and the release pass
    /// empties its slot and releases the rest of the local. An aggregate part
    /// is read as the address of its slot, so it gets its own bytes here,
    /// ahead of the emptying (#2072).
    fn returned_copy(&mut self, value: MirOperand, expr: &Expr) -> MirOperand {
        let mut root = expr;
        let mut part = false;
        loop {
            match &root.kind {
                ExprKind::Field { object, .. } => root = object,
                ExprKind::Index { object, .. } if self.is_fixed_array(object) => root = object,
                _ => break,
            }
            part = true;
        }
        let ExprKind::Ident(name) = &root.kind else { return value };
        let Some(&(root_local, _)) = self.locals.get(name) else { return value };
        if !part && !self.builder.is_param(root_local) && !self.addressed_locals.contains(&root_local) {
            return value;
        }
        let MirOperand::Local(returned) = value else { return value };
        let Some(ty) = self.ctx.lookup_raw_type(expr.id).map(std::borrow::Cow::into_owned) else { return value };
        if !part && !self.ctx.is_copy(&ty) {
            return value;
        }
        let Some(mir_ty) = self.builder.local_type(returned) else { return value };
        if !matches!(
            mir_ty,
            MirType::Struct(_)
                | MirType::Enum(_)
                | MirType::Tuple(_)
                | MirType::Array { .. }
                | MirType::Option(_)
                | MirType::Result { .. }
        ) {
            return value;
        }
        let copy = self.builder.alloc_temp(mir_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: copy,
            rvalue: MirRValue::Use(MirOperand::Local(returned)),
        }));
        self.retain_bound_copy(copy, &ty);
        MirOperand::Local(copy)
    }

    /// The address of the storage a place names, and the place's type.
    ///
    /// Reading a field or an element gives a copy (`let p = ps[1]` is one by
    /// definition), so anything that writes into a place has to write at its
    /// address instead: a store, an element store, a `mutate` argument or
    /// receiver, a `for mutate` or `with` binding. This is the one place that
    /// works that address out, at any depth:
    ///
    /// - a local is its own storage; a `Heap` or link local holds the address
    ///   of the value it names;
    /// - `x.f` is `f`'s offset from `x`'s address;
    /// - `a[i]` on a fixed array is `i` elements on from `a`'s address;
    /// - `v[i]` and `m[k]` are the slot the runtime hands back;
    /// - anything reached through a raw pointer is where the pointer says.
    ///
    /// `None` for a place with no storage of its own to write into (a call's
    /// result, a temporary).
    pub(crate) fn place_addr(&mut self, expr: &Expr) -> Result<Option<(MirOperand, MirType)>, LoweringError> {
        if self.through_pointer(expr) {
            let (addr, ty) = self.pointer_place_address(expr, true)?;
            self.emit_pointer_check(&addr, true, rask_layout::size_of(&ty, self.ctx.target()) as i64);
            return Ok(Some((addr, ty)));
        }
        // A box already names its payload here (`h` and `*h` are the same
        // place), so a deref adds a step only when what it reaches is itself
        // a box or link: in `**hh` the outer box's payload is a word that has
        // to be loaded to reach the inner one. Peeling both derefs handed
        // `mutate **hh` the outer block, and the callee wrote past it (#2522).
        if let Some(boxed) = self.heap_deref_operand(expr) {
            if self.deref_reaches_word(expr) {
                return Ok(self.place_slot(expr)?.map(|(at, ty)| self.held_value(at, ty)));
            }
            return self.place_addr(boxed);
        }
        match &expr.kind {
            ExprKind::Ident(name) => {
                // A module const is a local once something reads it, and a
                // place like any other from then on. Taken as a place before
                // any read, `&TABLE[0]` found no local, fell back to copying
                // the element into a temp, and `p[1]` read past it.
                let Some(name) = self.ctx.value_key(expr.id, name).map(str::to_string) else { return Ok(None) };
                if self.comptime_len_here(&name).is_some() {
                    return Ok(None);
                }
                if !self.locals.contains_key(&name) {
                    self.materialize_module_const(&name)?;
                }
                let name = name.as_str();
                let Some((id, ty)) = self.locals.get(name).cloned() else { return Ok(None) };
                // A `mutate h: Heap<T>` or `mutate p: Link<T>` holds the
                // caller's slot: the block or node is what the slot names
                // now. Left as the slot, `mutate p.inner` on a link
                // parameter copied the field out and the callee wrote the
                // copy (#2329).
                let through = self.local_meta.get(name).and_then(|m| m.scalar_through_ptr.clone());
                if let Some(word_ty @ (MirType::Heap(_) | MirType::Link(_))) = through {
                    let place_ty = match &word_ty {
                        MirType::Heap(inner) => (**inner).clone(),
                        _ => word_ty.clone(),
                    };
                    let word = self.builder.alloc_temp(word_ty);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: word,
                        rvalue: MirRValue::Deref(MirOperand::Local(id)),
                    }));
                    return Ok(Some((MirOperand::Local(word), place_ty)));
                }
                Ok(match ty {
                    MirType::Heap(inner) => Some((MirOperand::Local(id), *inner)),
                    MirType::Link(_) => Some((MirOperand::Local(id), ty)),
                    _ if ty.passed_by_address() => Some((MirOperand::Local(id), ty)),
                    _ => None,
                })
            }
            ExprKind::Field { .. } | ExprKind::Index { .. } => {
                Ok(self.place_slot(expr)?.map(|(at, ty)| self.held_value(at, ty)))
            }
            _ => Ok(None),
        }
    }

    /// Where a field or element is kept, and its declared type. For a `Heap`
    /// or link that is the word holding it, not the value it points at, which
    /// is what `place_addr` names: `mutate o.h` lends the word, so the callee
    /// can put a new box in it, while `o.h.x = 5` writes the value.
    ///
    /// A place reached through a raw pointer isn't one this answers:
    /// `place_addr` takes those first.
    pub(crate) fn place_slot(&mut self, expr: &Expr) -> Result<Option<(crate::LocalId, MirType)>, LoweringError> {
        match &expr.kind {
            // `*hh` keeps its value in the payload of `hh`.
            ExprKind::Unary { op: rask_ast::expr::UnaryOp::Deref, operand } => {
                Ok(self.place_addr(operand)?.map(|(at, ty)| (self.operand_local(at, MirType::Ptr), ty)))
            }
            ExprKind::Field { object, field, .. } => {
                let Some((base, base_ty)) = self.place_addr(object)? else { return Ok(None) };
                // `hh.n` on a `Heap<Heap<Item>>` reaches through every box
                // (mem.heap/HP5).
                let (base, base_ty) = self.follow_boxes(base, base_ty);
                let Some((foff, fty, fsize)) = self.field_offset_ty_size(&base_ty, field) else { return Ok(None) };
                let at = self.offset_address(base, MirOperand::Constant(MirConst::Int(foff as i64)));
                self.builder.note_field_addr(at, fsize);
                Ok(Some((at, fty)))
            }
            ExprKind::Index { object, index } if self.is_fixed_array(object) => {
                let Some((base, base_ty)) = self.place_addr(object)? else { return Ok(None) };
                let (MirType::Array { elem, len } | MirType::SimdVector { elem, lanes: len }) = base_ty else { return Ok(None) };
                let idx_op = self.lower_position(index)?;
                self.guard_array_index(&idx_op, len);
                let scaled = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: scaled,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Mul,
                        left: idx_op,
                        right: MirOperand::Constant(MirConst::Int(rask_layout::size_of(elem.as_ref(), self.ctx.target()) as i64)),
                    },
                }));
                let at = self.offset_address(base, MirOperand::Local(scaled));
                Ok(Some((at, *elem)))
            }
            ExprKind::Index { object, index } if self.view_elem_of(object).is_some() => {
                let elem = self.view_elem_of(object).expect("checked by the guard");
                self.view_slot(object, index, &elem).map(Some)
            }
            ExprKind::Index { object, index } => {
                let map = if self.is_vec_expr(object) {
                    false
                } else if self.is_map_expr(object) {
                    true
                } else {
                    return Ok(None);
                };
                let Some(elem_ty) = self
                    .ctx
                    .lookup_raw_type(expr.id)
                    .map(|t| self.ctx.type_to_mir(&t))
                    .or_else(|| self.collection_elem_of_expr(object))
                else {
                    return Ok(None);
                };
                let (coll_op, _) = self.lower_expr(object)?;
                let idx_op = self.lower_index_of(object, index)?;
                let slot = self.emit_element_slot(coll_op, idx_op, map);
                Ok(Some((slot, elem_ty)))
            }
            _ => Ok(None),
        }
    }

    /// A `Heap` or link stored in a field or element is a word pointing at
    /// the value, and the place names the value (`o.h.x = 5` writes the
    /// `Inner` the field points at), the same as a `Heap` or link local does.
    /// True when `*e` reaches a box or link rather than plain data.
    fn deref_reaches_word(&self, deref: &Expr) -> bool {
        matches!(
            self.ctx.lookup_raw_type(deref.id).map(|t| self.ctx.type_to_mir(&t)),
            Some(MirType::Heap(_) | MirType::Link(_))
        )
    }

    /// `op` as a local, copying a constant into a temp.
    fn operand_local(&mut self, op: MirOperand, ty: MirType) -> crate::LocalId {
        if let MirOperand::Local(id) = op {
            return id;
        }
        let dst = self.builder.alloc_temp(ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) }));
        dst
    }

    /// A place holding boxes in boxes, as the innermost payload: what a
    /// field is read from, `hh.n` on a `Heap<Heap<Item>>` (mem.heap/HP5).
    fn follow_boxes(&mut self, mut addr: MirOperand, mut ty: MirType) -> (MirOperand, MirType) {
        while matches!(ty, MirType::Heap(_)) {
            let slot = self.operand_local(addr, MirType::Ptr);
            (addr, ty) = self.held_value(slot, ty);
        }
        (addr, ty)
    }

    fn held_value(&mut self, slot: crate::LocalId, ty: MirType) -> (MirOperand, MirType) {
        let ty = match ty {
            MirType::Heap(inner) => *inner,
            MirType::Link(_) => ty,
            _ => return (MirOperand::Local(slot), ty),
        };
        let word = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: word, rvalue: MirRValue::Deref(MirOperand::Local(slot)) }));
        (MirOperand::Local(word), ty)
    }

    /// `base + by`, as a pointer.
    pub(crate) fn offset_address(&mut self, base: MirOperand, by: MirOperand) -> crate::LocalId {
        let dst = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::Add, left: base, right: by },
        }));
        dst
    }

    /// Panic unless `0 <= index < len`, before a fixed-size array is read or
    /// written at `index`. A vector checks inside the runtime call that
    /// reaches its buffer; an array is plain memory with nothing in between,
    /// so without this `a[5]` on a `[i64; 3]` read whatever came next (#1724).
    /// A constant index the length already admits needs no check.
    pub(crate) fn guard_array_index(&mut self, index: &MirOperand, len: u32) {
        if let MirOperand::Constant(MirConst::Int(i)) = index {
            if *i >= 0 && *i < i64::from(len) {
                return;
            }
        }
        use crate::operand::BinOp as Op;
        // One unsigned compare covers both ends: a negative index is a huge
        // unsigned one.
        let in_range = self.builder.alloc_temp(MirType::Bool);
        let as_unsigned = self.builder.alloc_temp(MirType::U64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: as_unsigned,
            rvalue: MirRValue::Cast { value: index.clone(), target_ty: MirType::U64 },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: in_range,
            rvalue: MirRValue::BinaryOp {
                op: Op::Lt,
                left: MirOperand::Local(as_unsigned),
                right: MirOperand::Constant(MirConst::Int(i64::from(len))),
            },
        }));
        let fail = self.builder.create_block();
        let ok = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(in_range),
            then_block: ok,
            else_block: fail,
        }));
        self.builder.switch_to_block(fail);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime("rask_panic_index".to_string()),
            args: vec![index.clone(), MirOperand::Constant(MirConst::Int(i64::from(len)))],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.builder.switch_to_block(ok);
    }

    /// Lower the index of `object[index]`: a position for a Vec, array or
    /// string (narrowed by `lower_position`), anything else (a Map key) as is.
    pub(crate) fn lower_index_of(&mut self, object: &Expr, index: &Expr) -> Result<MirOperand, LoweringError> {
        let by_position = self.is_fixed_array(object)
            || self.lang_of_expr(object) == Some(rask_types::LangItem::Vec)
            || self.type_base_of(object).as_deref() == Some("string");
        if by_position {
            self.lower_position(index)
        } else {
            Ok(self.lower_expr(index)?.0)
        }
    }

    /// Lower a position index (into a Vec, array or string) as an i64.
    ///
    /// Every bounds check after this works in 64 bits, so a 128-bit index
    /// cast straight down turned 2^64 + 1 into 1 and read the wrong element
    /// (#2103). An index outside i64 is past every length, so it panics here;
    /// one inside narrows without loss and the usual check takes over.
    /// The test is a round trip: narrow to i64, widen back, compare. Widening
    /// from signed i64 sign-extends, so a u128 at 2^63 or above fails it too.
    pub(crate) fn lower_position(&mut self, index: &Expr) -> Result<MirOperand, LoweringError> {
        let (op, ty) = self.lower_expr(index)?;
        let panic = match ty {
            MirType::I128 => "rask_panic_index_i128",
            MirType::U128 => "rask_panic_index_u128",
            _ => return Ok(op),
        };
        let narrow = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: narrow,
            rvalue: MirRValue::Cast { value: op.clone(), target_ty: MirType::I64 },
        }));
        let back = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: back,
            rvalue: MirRValue::Cast { value: MirOperand::Local(narrow), target_ty: ty },
        }));
        let fits = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: fits,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Eq,
                left: MirOperand::Local(back),
                right: op.clone(),
            },
        }));
        let fail = self.builder.create_block();
        let ok = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(fits),
            then_block: ok,
            else_block: fail,
        }));
        self.builder.switch_to_block(fail);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime(panic.to_string()),
            args: vec![op],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.builder.switch_to_block(ok);
        Ok(MirOperand::Local(narrow))
    }

    /// Whether `expr` is a fixed array or a lane vector: elements in its own
    /// slot, one after another, indexed by position.
    pub(crate) fn is_fixed_array(&self, expr: &Expr) -> bool {
        self.ctx
            .lookup_raw_type(expr.id)
            .is_some_and(|t| matches!(t.as_ref(), rask_types::Type::Array { .. } | rask_types::Type::SimdVector { .. }))
    }

    /// Retain what `local` holds when the checker says `ty` is Copy: `local`
    /// was just bound to a copy of borrowed storage.
    ///
    /// Copy-ness is the checker's answer, so the decision is made here and
    /// handed down as the retain itself: the free pass reads a `RcIncContents`
    /// it finds already in place as "this name owns what it holds" and
    /// releases it where the name dies. A non-Copy aggregate is moved, not
    /// copied, or can't be bound at all (mem.borrowing/E4). A Copy one holds
    /// no container, so the retain is strings only, never a deep clone. A bare
    /// string copy takes its reference in the free pass, like any string local.
    pub(crate) fn retain_bound_copy(&mut self, local: crate::LocalId, ty: &rask_types::Type) {
        if !self.ctx.is_copy(ty) {
            return;
        }
        self.builder.note_own_copy(local);
        let aggregate = matches!(
            self.builder.local_type(local),
            Some(
                MirType::Struct(_)
                    | MirType::Enum(_)
                    | MirType::Tuple(_)
                    | MirType::Array { .. }
                    | MirType::Option(_)
                    | MirType::Result { .. }
            )
        );
        if aggregate {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::RcIncContents { local, for_hand_off: false }));
        }
    }

    /// Lower a let/const binding: evaluate init, assign to a new local.
    /// `annotated` is the statement, when it writes the binding's type: the
    /// checker's type for the statement is that type.
    /// `let tmp = src.items`: the same view under a name of its own.
    fn bind_view(&mut self, name: &str, init: &Expr, at: rask_ast::Span, mutable: bool) {
        let bound = self.locals.get(name).map(|(l, _)| *l);
        let Some(t) = self.viewing_local(init) else {
            // Which path a join took is known only once the view check has
            // seen them all.
            if let (true, Some(l)) = (mutable, bound) {
                self.builder.note_mut_join(l, name, at);
            }
            return;
        };
        // `let m = n` with `n` a box view hands the box to `m`: a second
        // owner, which the check reports, not a second name for the view.
        let view = self.builder.view(t).filter(|v| !matches!(v.kind, crate::ViewKind::Box { .. })).cloned();
        if let (Some(l), Some(mut view)) = (bound, view) {
            view.bound = Some((name.to_string(), at));
            view.mutable = mutable;
            self.builder.note_view(l, view);
        }
    }

    /// `let (n, list) = t` read in place: each part that isn't Copy views
    /// `t.i`, as `let list = t.1` does (mem.borrowing/S1). A part of a value
    /// that is itself a view (`let (a, b) = v[0]`) views the same storage one
    /// step further down.
    /// `let (n, list) = t`, `let Pair(n, list) = p`: the part named `seg`
    /// read where `init` keeps it, as `t.1` or `p.list` would read it.
    fn part_view(&self, init: &Expr, seg: &str, ty: Option<&rask_types::Type>) -> Option<crate::View> {
        let ty = ty.filter(|t| !self.ctx.is_copy(t))?;
        let ty_text = self.ctx.type_defs.display_type_names(ty).to_string();
        let carried = self
            .viewing_local(init)
            .and_then(|t| self.builder.view(t))
            .filter(|v| !matches!(v.kind, crate::ViewKind::Box { .. }))
            .cloned();
        if let Some(mut view) = carried {
            view.path = if view.path.starts_with('*') { format!("({}).{}", view.path, seg) } else { format!("{}.{}", view.path, seg) };
            view.ty = ty_text;
            view.at = init.span;
            view.bound = None;
            view.mutable = false;
            return Some(view);
        }
        let ExprKind::Ident(root) = &init.kind else { return None };
        if !self.locals.contains_key(root) {
            return None;
        }
        Some(crate::View {
            path: format!("{}.{}", root, seg),
            root: root.clone(),
            ty: ty_text,
            at: init.span,
            bound: None,
            mutable: false,
            kind: crate::ViewKind::Field,
            bound_out_of: None,
            by_instance: false,
            owed: None,
        })
    }

    /// A name bound to a viewed value as a whole (`y => …` over
    /// `rows.find(…)`) views what that value views.
    pub(super) fn carry_view(&mut self, bound: crate::LocalId, name: &str, from: &MirOperand, at: rask_ast::Span) {
        let MirOperand::Local(src) = from else { return };
        if self.builder.is_own_copy(bound) {
            return;
        }
        if let Some(mut view) = self.builder.view(*src).cloned() {
            view.bound = Some((name.to_string(), at));
            self.builder.note_view(bound, view);
        }
    }

    /// A place this frame can see, rendered for a message, with the variable
    /// it starts from: `s.next`, `(*first).next`, `xs[0]`, `*l`. `None` for
    /// anything else, such as a call's result, which nothing goes on holding.
    pub(super) fn holder_place(&self, expr: &Expr) -> Option<(String, String)> {
        match &expr.kind {
            ExprKind::Ident(name) => self.locals.contains_key(name).then(|| (name.clone(), name.clone())),
            ExprKind::Field { object, field, .. } => {
                let (place, root) = self.holder_place(object)?;
                Some(match &object.kind {
                    ExprKind::Unary { op: UnaryOp::Deref, .. } => (format!("({place}).{field}"), root),
                    _ => (format!("{place}.{field}"), root),
                })
            }
            ExprKind::Index { object, index } => {
                let (place, root) = self.holder_place(object)?;
                // A literal or a name reads back as written; anything longer
                // would be a hint the user can't paste.
                let at = match &index.kind {
                    ExprKind::Int(n, _) => n.to_string(),
                    ExprKind::Ident(i) => i.clone(),
                    ExprKind::String(s) if !s.contains(['"', '\\', '{', '}']) && !s.contains(char::is_control) => {
                        format!("\"{s}\"")
                    }
                    _ => "…".to_string(),
                };
                Some((format!("{place}[{at}]"), root))
            }
            ExprKind::Unary { op: UnaryOp::Deref, operand } => {
                let (place, root) = self.holder_place(operand)?;
                Some((format!("*{place}"), root))
            }
            _ => None,
        }
    }

    /// Whether a box read out of `holder` stays where it is: `s.next`,
    /// `xs[0]` and `*l` are aggregates that go on holding it, and so is a
    /// box view's own optional. A bare optional or result local is a
    /// wrapper, not an aggregate: reading it hands the box over.
    pub(super) fn holds_in_place(&self, holder: &Expr) -> bool {
        match &holder.kind {
            ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Unary { op: UnaryOp::Deref, .. } => true,
            ExprKind::Ident(n) => self.locals.get(n).is_some_and(|(l, _)| self.builder.is_box_view(*l)),
            _ => false,
        }
    }

    /// The variable `place` starts from is one `take` may write through: a
    /// `mut` binding, a `mutate` or `take` parameter, or a name for storage
    /// a collection holds that the frame may write (`for mutate s in v`,
    /// `with a[0] as s`). A `let`, a pattern's binding or a borrowing
    /// parameter refuses it (E0366). Through an element (`v[0].next`), the
    /// collection's variable decides.
    pub(super) fn root_is_writable(&self, place: &Expr) -> bool {
        use rask_resolve::SymbolKind as K;
        match &place.kind {
            ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => self.root_is_writable(object),
            ExprKind::Ident(n) => {
                if self.locals.get(n).is_some_and(|(l, _)| self.read_only_withs.contains(l)) {
                    return false;
                }
                matches!(
                    self.ctx.symbol_at(place.id).map(|s| &s.kind),
                    Some(K::Variable { mutable: true } | K::Parameter { is_take: true, .. } | K::Parameter { is_mutate: true, .. })
                )
            }
            _ => false,
        }
    }

    /// `name`, bound at `local` to a box read out of `holder`, borrows it:
    /// the holder's release frees it (mem.heap/HP3).
    pub(super) fn note_box_binding(&mut self, local: crate::LocalId, name: &str, holder: &Expr, ty: Option<&rask_types::Type>) {
        let Some((path, root)) = self.holder_place(holder) else { return };
        // `take` empties an optional slot. A binding that reads its box out of
        // another value (`Link(_, next)`) is a view, not a slot: `take next`
        // is refused (E0366), so only a field is offered it, and only in a
        // value this function may write. A path with an index it can't spell
        // (`v[i + 1].next`) isn't offered either: the hint must paste.
        let takeable = matches!(holder.kind, ExprKind::Field { .. })
            && !path.contains('…')
            && self.ctx.lookup_raw_type(holder.id).is_some_and(|t| t.as_option().is_some())
            && self.root_is_writable(holder);
        let ty = ty.map(|t| self.ctx.type_defs.display_type_names(t).to_string()).unwrap_or_default();
        self.builder.note_box_view(
            local,
            crate::View {
                path,
                root,
                ty,
                at: holder.span,
                bound: Some((name.to_string(), holder.span)),
                mutable: false,
                kind: crate::ViewKind::Box { takeable },
                bound_out_of: None,
                by_instance: false,
                owed: None,
            },
        );
    }

    /// `takes_field` is the statement's span when it is a `mut` binding that
    /// takes a field out of its value (`mut_takes_field`): the binding owns
    /// what it read, and the take carries the name, so the ownership check
    /// can refuse it where the value isn't the frame's to take apart.
    fn lower_binding(
        &mut self,
        name: &str,
        annotated: Option<rask_ast::NodeId>,
        init: &Expr,
        takes_field: Option<rask_ast::Span>,
        mutable: bool,
    ) -> Result<(), LoweringError> {
        let is_closure = matches!(&init.kind, ExprKind::Closure { .. });
        let (init_op, inferred_ty) = match takes_field {
            Some(at) => {
                let read = self.lower_field_move_out(init, false)?;
                if let MirOperand::Local(t) = read.0 {
                    let (base, fields) = Self::peel_field_path(init);
                    let root = base.name().unwrap_or_default().to_string();
                    let ty = self.ctx.lookup_raw_type(init.id).map(|t| self.ctx.type_defs.display_type_names(&t).to_string()).unwrap_or_default();
                    let view = crate::View {
                        path: std::iter::once(root.as_str()).chain(fields).collect::<Vec<_>>().join("."),
                        root,
                        ty,
                        at: init.span,
                        bound: Some((name.to_string(), at)),
                        mutable: true,
                        kind: crate::ViewKind::Field,
                        bound_out_of: None,
                        by_instance: false,
                        owed: None,
                    };
                    self.builder.bind_field_move(t, view);
                }
                read
            }
            None if mutable => self.lower_moved_value(init, None)?,
            None => self.lower_payload_view(init)?,
        };
        // A container of links that arrives whole — `let w = h.v.clone()`, a
        // `filter` result — carries edges nothing recorded, the same gap an
        // assignment closes: every stored link is an edge, a local container's
        // included (mem.racks/RK3). Records dedupe per (container, target), so
        // a vector whose pushes already recorded them costs a probe per entry.
        // Registered before any wrapping into `T?`: the runtime reads the
        // handle as the container, and a wrapper's bytes are not one.
        if let Some(func) = self
            .ctx
            .lookup_raw_type(init.id)
            .map(std::borrow::Cow::into_owned)
            .and_then(|t| self.ctx.container_link_registration(&t))
        {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::runtime(func.to_string()),
                args: vec![init_op.clone()],
            }));
        }

        // `let b = Heap(Big { … })` takes over the block rather than copying out
        // of it. A struct-typed destination copies its bytes on assignment,
        // which is right for every other aggregate and wrong here: it left `b`
        // naming a stack copy and orphaned the heap value, so `drop(b)` had a
        // stack address to free and a field storing `b` held an address that
        // dangled at scope exit (#739). The binding aliases the block instead.
        //
        // Only when the name is itself a `Heap<T>`. `let o: Heap<i64>? = Heap(42)`
        // is an option holding one, and taking the block's local as the binding
        // skipped the wrap: the tag was read out of the block's first word and
        // `o? as v` took the `none` branch.
        let declared = annotated.and_then(|stmt| self.ctx.lookup_raw_type(stmt)).map(std::borrow::Cow::into_owned);
        let var_ty = match annotated {
            Some(stmt) => self.checked_mir_type(stmt, "annotated binding")?,
            None => inferred_ty.clone(),
        };
        // The checker's type for the binding, for later uses of the name it
        // left untyped.
        let binding_checked = declared
            .clone()
            .or_else(|| self.ctx.lookup_raw_type(init.id).map(std::borrow::Cow::into_owned))
            .filter(|t| !crate::fallback::type_is_open(t));
        // A name for an element the container still holds (`let h = boxes[0]`
        // of a `[Heap<T>; N]`) is a view: the container's release pays for
        // it, so the name owes nothing (mem.borrowing/E4). So is one that
        // wraps it (`let o: Heap<T>? = boxes[0]`).
        // A name for a box's payload (`let hi = *ho` of a `Heap<Heap<T>>`)
        // is lent the same way: `ho`'s drop frees what it holds.
        // So is a name for a field (`let x = p.a` of a `Heap<T>` field):
        // `p` frees it unless the name hands it on, which moves the part
        // out (mem.ownership/O12).
        //
        // An `if`/`match` whose every arm is such a read is one too (#2480):
        // `let x = if k == 1 { c[0] } else { c[1] }` names whichever element
        // the arms picked, and `c` still pays for both.
        let joined_views = matches!(init_op, MirOperand::Local(l) if self.builder.is_held_join(l));
        let held_view = joined_views
            || self.viewing_local(init).and_then(|v| self.builder.view(v)).is_some_and(crate::View::held_where_read);
        let linear = !held_view && binding_checked.as_ref().is_some_and(|t| self.ctx.type_defs.is_linear_value(t));
        let local_box = binding_checked.as_ref().is_some_and(|t| self.ctx.type_defs.holds_local_box(t));
        let debts = binding_checked.as_ref().filter(|_| linear).map(|t| self.field_debts(t, 0)).unwrap_or_default();
        let consume = binding_checked.as_ref().filter(|_| linear).map(|t| self.owed(t, name)).unwrap_or_default();
        if let Some(ty) = binding_checked {
            self.meta_mut(name).checked_type = Some(ty);
        }
        //
        // Only a temporary is taken over. `let m = n` with `n` a variable
        // hands `n`'s box to `m`, and the ownership check has to see that
        // move; renaming `n`'s local to `m` hid it.
        //
        // Nor a join of elements: renamed, each arm's element would be stored
        // into a name, which the view check reads as a second owner. Left
        // unnamed, the view check joins the arms' views into it.
        if matches!(var_ty, MirType::Heap(_)) && !joined_views {
            if let MirOperand::Local(src) = init_op {
                if matches!(self.builder.local_type(src), Some(MirType::Heap(_))) && self.builder.is_temp(src) {
                    self.builder.name_local(src, name.to_string());
                    if linear {
                        self.builder.note_linear(src, consume);
                    }
                    if local_box {
                        self.builder.note_local_box(src);
                    }
                    self.locals.insert(name.to_string(), (src, var_ty));
                    return Ok(());
                }
            }
        }
        // A `mut` scalar that an `ensure` reads and this function writes again
        // gets a cell of its own (#1011).
        //
        // An ensure's cleanup runs from a hook during unwind, and the hook can
        // only reach what it captured. An aggregate is already an address, so
        // capturing it by reference shows the cleanup whatever the function did
        // before it panicked. A scalar has no address — its value lives in an
        // SSA variable — so all a hook could hold is a snapshot from where the
        // ensure was scheduled, which for a name the function writes again is a
        // stale number. The ensure stayed inline-only rather than print one, and
        // then didn't run at all on a panic.
        //
        // So give it an address: a one-word stack slot, with reads loading
        // through it and writes storing through it, exactly the way a scalar
        // `mutate` parameter already works. Only for the names that need it —
        // read by an ensure *and* written afterwards — because a plain SSA local
        // is cheaper everywhere else.
        let wants_cell = self.ensure_read_names.contains(name)
            && self.reassigned_names.contains(name)
            && !Self::is_ref_capturable(&var_ty);
        if wants_cell {
            let cell = self.builder.alloc_local(
                name.to_string(),
                MirType::Array { elem: Box::new(MirType::I64), len: 1 },
            );
            // Registered as an address, which is what makes the ensure hook
            // capture the cell by reference rather than snapshot its contents.
            self.locals.insert(name.to_string(), (cell, MirType::Ptr));
            self.meta_mut(name).scalar_through_ptr = Some(var_ty.clone());
            let init_op = self.coerce_into_wrapper(
                rask_ast::coercion::CoercionSite::AnnotatedBinding,
                init_op, &inferred_ty, &var_ty,
            );
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: cell,
                offset: 0,
                value: init_op,
                store_size: rask_layout::size_of(&var_ty, self.ctx.target()),
                field: None,
            }));
            return Ok(());
        }
        let local_id = self.builder.alloc_local(name.to_string(), var_ty.clone());
        if linear {
            self.builder.note_linear(local_id, consume);
            self.note_field_debts(local_id, name, debts);
        }
        if local_box {
            self.builder.note_local_box(local_id);
        }
        self.locals.insert(name.to_string(), (local_id, var_ty.clone()));
        // A pointer binding keeps its block (PT7) while every value it holds
        // came from that block: never reassigned, or only stepped along from
        // itself. One assigned anything else could point elsewhere by the time
        // it's read.
        if !self.pointer_rebound.contains(name) {
            self.carry_ptr_block(&init_op, local_id);
        }
        // An annotated binding is a coercion site like any other: `let b: T?? = t`
        // needs both layers built here rather than left for codegen to infer from
        // the depth mismatch, which only ever added Option layers and typed the
        // payload one layer too shallow (#637).
        let init_op = self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::AnnotatedBinding,
            init_op, &inferred_ty, &var_ty,
        );
        // `let t = a`, `let t = s.one`, `let t = g[1]` on an array: an
        // array-to-array `Use` names the place's storage (`for mutate` and
        // `with` bind that way on purpose). A `let` is a value, so the bytes
        // are copied into `t`'s own slot, and the RC pass gives the copy
        // references of its own while the place lives on. Aliased, `a = b`
        // changed what `t` read and a swap gave `b, b` (#1877).
        if self.reads_caller_array_slot(init, &var_ty) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: local_id }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: local_id,
                offset: 0,
                value: init_op.clone(),
                store_size: rask_layout::size_of(&var_ty, self.ctx.target()),
                field: None,
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: local_id,
                rvalue: MirRValue::Use(init_op.clone()),
            }));
        }
        self.retain_copy_of_place(local_id, init);
        // The struct may carry edges nothing has recorded — a literal writes its
        // fields before the value has anywhere to live, so there was no slot to
        // register (mem.racks/RK3). Now there is.
        self.emit_struct_link_registration(local_id, &var_ty);
        // A fused `collect()` records its element type against the local it
        // built; carry it onto the binding so `for v in page` iterates the right
        // stride and dispatches methods on the right type.
        if let MirOperand::Local(src) = &init_op {
            if let Some(elem) = self.collected_elem_types.get(src).cloned() {
                self.collected_elem_types.insert(local_id, elem);
            }
        }

        // A synthesized alias (`let players = __ctx_players`, the hidden
        // parameter pass's SIG2) has no checked type of its own: it is the
        // source's.
        if let ExprKind::Ident(src) = &init.kind {
            if self.meta(name).and_then(|m| m.checked_type.as_ref()).is_none() {
                if let Some(ty) = self.meta(src).and_then(|m| m.checked_type.clone()) {
                    self.meta_mut(name).checked_type = Some(ty);
                }
            }
        }

        Ok(())
    }

    /// Lower tuple destructuring: evaluate init, extract each element by field index.
    /// Bind a tuple pattern against `base`, following the pattern's shape.
    /// A nested pattern reads its own sub-tuple out first, so element indices
    /// always match the tuple they're read from.
    ///
    /// `copied_from`: the checker's type for `base` when it was read out of
    /// borrowed storage, so each Copy element bound takes references of its
    /// own (`retain_bound_copy`).
    /// `viewed` is the variable read and the path inside it so far, with
    /// its checked type: each name bound out of it views its part, as a
    /// flat `let (n, list) = t` does.
    /// `taken_from` is the slot of a variable this frame owns
    /// (`destructured_slot`), with the offset and field indices of `base`
    /// inside it: each part that isn't Copy is taken out of it, as a flat
    /// `let (n, list) = t` takes them.
    pub(super) fn destructure_tuple_pattern(
        &mut self,
        pats: &[TuplePat],
        base: &MirOperand,
        base_ty: &MirType,
        copied_from: Option<&rask_types::Type>,
        viewed: Option<(&Expr, &str, &rask_types::Type)>,
        taken_from: Option<(crate::LocalId, u32, Vec<u32>)>,
    ) -> Result<(), LoweringError> {
        let elem_types = match base_ty {
            MirType::Tuple(fields) => Some(fields.clone()),
            _ => None,
        };
        let checker_elems = match copied_from {
            Some(rask_types::Type::Tuple(elems)) => Some(elems.clone()),
            _ => None,
        };
        for (i, pat) in pats.iter().enumerate() {
            if matches!(pat, TuplePat::Wildcard) {
                continue;
            }
            let elem_ty = elem_types.as_ref()
                .and_then(|f| f.get(i).cloned())
                .unwrap_or_else(|| crate::fallback::unknown_type("lower/stmt:1220"));
            let dst = match pat {
                TuplePat::Name(name) => {
                    let local_id = self.builder.alloc_local(name.clone(), elem_ty.clone());
                    self.locals.insert(name.clone(), (local_id, elem_ty.clone()));
                    local_id
                }
                _ => self.builder.alloc_temp(elem_ty.clone()),
            };
            let rvalue = self.tuple_part(base.clone(), elem_types.as_deref().unwrap_or(&[]), i);
            let seg = match viewed {
                Some((_, prefix, _)) if !prefix.is_empty() => format!("{prefix}.{i}"),
                _ => i.to_string(),
            };
            let part_ty = match viewed {
                Some((_, _, rask_types::Type::Tuple(elems))) => elems.get(i),
                _ => None,
            };
            let offset = elem_types.as_ref().and_then(|f| rask_layout::tuple_offsets(f, self.ctx.target()).get(i).copied());
            let part_from = taken_from.as_ref().zip(offset).map(|((slot, at, down), off)| {
                (*slot, at + off, down.iter().copied().chain([i as u32]).collect::<Vec<u32>>())
            });
            let takes = matches!(pat, TuplePat::Name(_)) && part_ty.is_some_and(|t| !self.ctx.is_copy(t));
            if let (true, Some((slot, off, down)), Some((ExprKind::Ident(root), init))) =
                (takes, part_from.clone(), viewed.map(|(init, ..)| (&init.kind, init)))
            {
                self.take_part(dst, slot, off, down, &elem_ty, format!("{root}.{seg}"), init.span);
                continue;
            }
            let view = match (pat, viewed) {
                (TuplePat::Name(name), Some((init, ..))) => self.part_view(init, &seg, part_ty).map(|v| (name, init, v)),
                _ => None,
            };
            match view {
                Some((name, init, view)) => {
                    let read = self.builder.alloc_temp(elem_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: read, rvalue }));
                    self.builder.note_view(read, view.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(read)) }));
                    self.builder.note_view(dst, crate::View { bound: Some((name.clone(), init.span)), ..view });
                }
                None => self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue })),
            }
            let checker_elem = checker_elems.as_ref().and_then(|e| e.get(i));
            match pat {
                TuplePat::Nested(inner) => {
                    let inner_view = viewed.zip(part_ty).map(|((init, ..), t)| (init, seg.as_str(), t));
                    self.destructure_tuple_pattern(inner, &MirOperand::Local(dst), &elem_ty, checker_elem, inner_view, part_from)?;
                }
                TuplePat::Name(_) => {
                    if let Some(t) = checker_elem {
                        self.retain_bound_copy(dst, t);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// `let Point { x, y } = p` — read each named field into its binding.
    ///
    /// One read per field the pattern names, which is what the source says: the
    /// alternative, binding the whole struct and projecting later, would make the
    /// bindings views into `p` rather than values of their own. Only a pattern
    /// whose fields are all names reaches here.
    fn lower_struct_destructure(
        &mut self,
        pattern: &Pattern,
        init: &Expr,
    ) -> Result<(), LoweringError> {
        let PatternKind::Struct { fields, .. } = &pattern.kind else {
            return Err(LoweringError::InvalidConstruct(
                "destructuring binding needs a struct pattern".into(),
            ));
        };
        let slot = self.destructured_slot(init);
        let taken = slot.as_ref().map(|(id, _)| *id);
        // A `Heap<Bag>` destructures as the `Bag` it holds (HP5); its names
        // view the block's fields, which the views pass refuses to hand on.
        let (src_op, src_ty) = match slot {
            Some((id, ty)) => (MirOperand::Local(id), ty),
            None => self.lower_scrutinee(init)?,
        };
        // The checker's field types, for a copy out of borrowed storage. The
        // layout's are as written, so a struct-typed field there is a name
        // rather than a type the Copy rule can answer for.
        let checked_fields = self.ctx.lookup_raw_type(init.id).and_then(|t| self.struct_fields_of(t.peel_heap()));
        let copied_fields = if self.reads_borrowed_storage(init) { checked_fields.clone() } else { None };
        for (field_name, _, field_pat) in fields {
            let PatternKind::Ident(binding) = &field_pat.kind else {
                return Err(LoweringError::InvalidConstruct(format!(
                    "field `{}` in a destructuring binding must bind a name",
                    field_name
                )));
            };
            let Some((field_idx, field_layout)) = self.struct_field(&src_ty, field_name) else {
                return Err(LoweringError::InvalidConstruct(format!(
                    "no field `{}` to bind",
                    field_name
                )));
            };
            let field_ty = self.ctx.type_to_mir(&field_layout.ty);
            let (offset, size) = (field_layout.offset, field_layout.size);
            let local = self.builder.alloc_local(binding.clone(), field_ty.clone());
            let rvalue = MirRValue::Field {
                base: src_op.clone(),
                field_index: field_idx as u32,
                byte_offset: Some(offset),
                access: FieldAccess::for_field(&field_ty, size),
            };
            // The same shape `let list = p.list` lowers to: the read into a
            // temporary that views the place, then the name, a view under a
            // name of its own. A linear part or a link is judged elsewhere.
            let checked = checked_fields.as_ref().and_then(|f| f.iter().find(|(n, _)| n == field_name)).map(|(_, t)| t);
            if let (Some(slot), Some(true), ExprKind::Ident(root)) =
                (taken, checked.map(|t| !self.ctx.is_copy(t)), &init.kind)
            {
                self.take_part(local, slot, offset, vec![field_idx as u32], &field_ty, format!("{root}.{field_name}"), init.span);
                self.locals.insert(binding.clone(), (local, field_ty));
                continue;
            }
            let view = checked
                .filter(|t| !self.ctx.type_defs.is_linear_value(t) && !self.ctx.is_link_type(t))
                .and_then(|t| self.part_view(init, field_name, Some(t)));
            match view {
                Some(view) => {
                    let read = self.builder.alloc_temp(field_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: read, rvalue }));
                    self.builder.note_view(read, view.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue: MirRValue::Use(MirOperand::Local(read)) }));
                    self.builder.note_view(local, crate::View { bound: Some((binding.clone(), init.span)), ..view });
                }
                None => self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue })),
            }
            if let Some((_, ty)) = copied_fields.as_ref()
                .and_then(|f| f.iter().find(|(n, _)| n == field_name))
            {
                self.retain_bound_copy(local, ty);
            }
            self.locals.insert(binding.clone(), (local, field_ty));
        }
        // The names are parts of `init`'s storage: a borrowed item's fields
        // are as borrowed as the item (#1594).
        let names: Vec<String> = fields
            .iter()
            .filter_map(|(_, _, p)| match &p.kind {
                PatternKind::Ident(n) => Some(n.clone()),
                _ => None,
            })
            .collect();
        self.note_parts_named(init, &names, pattern.span);
        Ok(())
    }

    /// The variable a destructure takes its parts out of: `init` names a
    /// tuple or struct this frame owns, that isn't Copy. A lent one (a
    /// loop's item, a borrowed parameter) is the lender's, and its parts
    /// are read as views instead. A resource keeps its parts: they leave
    /// only through its own `take self` methods (mem.ownership/O15), so
    /// destructuring one consumes it whole.
    ///
    /// Read in place, so `lower_expr` never sees it: the variable's move is
    /// noted here, and an ensure on it stands down.
    fn destructured_slot(&mut self, init: &Expr) -> Option<(crate::LocalId, MirType)> {
        let ExprKind::Ident(name) = &init.kind else { return None };
        let checked = self.ctx.lookup_raw_type(init.id)?;
        if self.ctx.is_copy(&checked) || self.ctx.type_defs.is_linear_value(&checked) {
            return None;
        }
        let (id, ty) = self.locals.get(name).cloned()?;
        if !matches!(ty, MirType::Tuple(_) | MirType::Struct(_)) || self.builder.reads_elsewhere(id) {
            return None;
        }
        if let Some(cause) = self.ctx.move_cause(init.id) {
            self.builder.note_moving(id, cause);
        }
        self.mark_consumed_by(init);
        Some((id, ty))
    }

    /// `dst` takes the part `offset` bytes into `slot` (`path`, `down` the
    /// field indices to it): the bytes move to `dst` and the slot is zeroed
    /// there, so `slot` has nothing left to release at that part. Reading
    /// the part, or the variable whole, is an error until it's assigned
    /// again (mem.ownership/O12, O13).
    #[allow(clippy::too_many_arguments)]
    fn take_part(
        &mut self,
        dst: crate::LocalId,
        slot: crate::LocalId,
        offset: u32,
        down: Vec<u32>,
        ty: &MirType,
        path: String,
        at: rask_ast::Span,
    ) {
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(slot),
                right: MirOperand::Constant(MirConst::Int(offset as i64)),
            },
        }));
        self.builder.note_part_addr(addr, slot, down);
        self.builder.note_field_move(dst, crate::FieldMove { path, at, refilled: false, bound: None, walk: false });
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: crate::runtime_ops::field_take(),
            args: vec![
                MirOperand::Local(addr),
                MirOperand::Constant(MirConst::Int(rask_layout::size_of(ty, self.ctx.target()) as i64)),
            ],
        }));
    }

    fn lower_tuple_destructure(&mut self, names: &[String], init: &Expr) -> Result<(), LoweringError> {
        // `let (a, b) = t` on a tuple that isn't Copy takes each part out of
        // `t`'s own slot below, so `t` itself is read in place. Read as a move
        // (a `mutate` parameter's or an addressed variable's), the whole
        // tuple was taken first and the parts were then taken from the
        // emptied slot: `list` came out empty.
        let in_place = match &init.kind {
            ExprKind::Ident(name)
                if self.ctx.lookup_raw_type(init.id).is_some_and(|t| {
                    matches!(&*t, rask_types::Type::Tuple(_)) && !self.ctx.is_copy(&t)
                }) =>
            {
                self.locals.get(name).cloned().filter(|(_, ty)| matches!(ty, MirType::Tuple(_)))
            }
            _ => None,
        };
        let (init_op, init_mir_ty) = match in_place {
            Some((id, ty)) => {
                if let Some(cause) = self.ctx.move_cause(init.id) {
                    self.builder.note_moving(id, cause);
                }
                // Read in place, so `lower_expr` never saw it: an ensure on
                // the tuple stands down here.
                self.mark_consumed_by(init);
                (MirOperand::Local(id), ty)
            }
            None => self.lower_expr(init)?,
        };
        // The checker's element types, for what each name owes.
        let tuple_elems: Option<Vec<rask_types::Type>> =
            self.ctx.lookup_raw_type(init.id).and_then(|ty| {
                if let rask_types::Type::Tuple(elems) = &*ty {
                    Some(elems.clone())
                } else {
                    None
                }
            });

        let borrowed = self.reads_borrowed_storage(init);

        // Extract per-element MIR types from the tuple type.
        let mir_elem_types: Option<Vec<MirType>> = match &init_mir_ty {
            MirType::Tuple(fields) => Some(fields.clone()),
            _ => None,
        };

        // `let (name, list) = t` on a tuple that isn't Copy moves every part
        // out of `t`. Each non-Copy part is taken (`rask_field_take`: the bytes go
        // to the new name, the slot is zeroed), so the name owns what the
        // tuple held and `t` is left holding nothing there to release. Read
        // as a plain field copy, `name` added a reference of its own and `t`
        // still counted as the owner, so handing `list` on made the release
        // pass read the whole tuple as given away and nothing ever released
        // the string (#1902); and when `t` was released later, it freed a
        // part a new name was still using (#1870).
        //
        // Only from a tuple this frame owns. A loop's item or a borrowed
        // parameter is the lender's: taking from it emptied a copy of the
        // element, the name freed the vector, and the collection freed it
        // again (`for val in v { let (n, vv) = val }`). Those read their
        // parts as `let vv = val.1` does. So does a name holding a view
        // (`let e = v[0]`, `if v.get(0)? as e`): the element is the
        // collection's.
        // A tuple a call just handed back is this frame's as much as a named
        // one, and nobody else will read it: each name takes its part too.
        // Read as field copies, every name stood for the same temporary, and
        // a task borrowing `rx` clashed with `tx` used beside it (#2319).
        let fresh = matches!(&init.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) && !borrowed;
        let takes_parts = (fresh
            || matches!(&init.kind, ExprKind::Ident(n) if self.locals.get(n).is_some_and(|(l, _)| !self.builder.reads_elsewhere(*l))))
            && matches!(&init_mir_ty, MirType::Tuple(_))
            && matches!(&init_op, MirOperand::Local(l) if !self.builder.reads_elsewhere(*l))
            && tuple_elems.as_ref().is_some_and(|_| {
                self.ctx
                    .lookup_raw_type(init.id)
                    .is_some_and(|t| !self.ctx.is_copy(&t))
            });
        let part_offsets: Vec<u32> = match &mir_elem_types {
            Some(fields) if takes_parts => rask_layout::tuple_offsets(fields, self.ctx.target()),
            _ => Vec::new(),
        };
        // The tuple's own slot: reading `t` made a copy of its bytes, and a
        // take through the copy would zero the copy, not `t`.
        let tuple_slot = match (&init.kind, &init_op) {
            (ExprKind::Ident(name), _) if takes_parts => self.locals.get(name).map(|(l, _)| *l),
            (_, MirOperand::Local(l)) if takes_parts => Some(*l),
            _ => None,
        };

        for (i, name) in names.iter().enumerate() {
            let elem_ty = mir_elem_types.as_ref()
                .and_then(|elems| elems.get(i).cloned())
                .or_else(|| self.lookup_expr_type(init))
                .unwrap_or_else(|| crate::fallback::unknown_type("lower/stmt:1285"));
            let local_id = self.builder.alloc_local(name.clone(), elem_ty.clone());
            self.locals.insert(name.clone(), (local_id, elem_ty.clone()));

            if let (true, Some(&offset), Some(base)) =
                (takes_parts, part_offsets.get(i), tuple_slot)
            {
                let part_is_copy = tuple_elems
                    .as_ref()
                    .and_then(|e| e.get(i))
                    .is_some_and(|t| self.ctx.is_copy(t));
                if part_is_copy {
                    let rvalue = self.tuple_part(init_op.clone(), mir_elem_types.as_deref().unwrap_or(&[]), i);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local_id, rvalue }));
                    if !fresh {
                        if let Some(elem) = tuple_elems.as_ref().and_then(|e| e.get(i)) {
                            self.retain_bound_copy(local_id, elem);
                        }
                    }
                } else {
                    let path = match &init.kind {
                        ExprKind::Ident(tuple) => format!("{tuple}.{i}"),
                        _ => name.clone(),
                    };
                    self.take_part(local_id, base, offset, vec![i as u32], &elem_ty, path, init.span);
                }
            } else {
                let rvalue = self.tuple_part(init_op.clone(), mir_elem_types.as_deref().unwrap_or(&[]), i);
                // The same shape `let list = t.1` lowers to: the read into a
                // temporary that views the place, then the name, a view under
                // a name of its own.
                match self.part_view(init, &i.to_string(), tuple_elems.as_ref().and_then(|e| e.get(i))) {
                    Some(view) => {
                        let read = self.builder.alloc_temp(elem_ty.clone());
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: read, rvalue }));
                        self.builder.note_view(read, view.clone());
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local_id, rvalue: MirRValue::Use(MirOperand::Local(read)) }));
                        self.builder.note_view(local_id, crate::View { bound: Some((name.clone(), init.span)), ..view });
                    }
                    None => self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local_id, rvalue })),
                }
                // `let (l, n) = v[0]` copies `l` out of the slot, the same
                // as `let l = v[0].0` would.
                if borrowed {
                    if let Some(elem) = tuple_elems.as_ref().and_then(|e| e.get(i)) {
                        self.retain_bound_copy(local_id, elem);
                    }
                }
            }
        }
        // `let (req, responder) = try server.accept()`: each name holding
        // a resource owes its consume, as if bound on its own.
        if let Some(elems) = &tuple_elems {
            let bound: Vec<(String, rask_types::Type)> = names
                .iter()
                .zip(elems)
                .filter(|(n, t)| n.as_str() != "_" && self.part_owes(t))
                .map(|(n, t)| (n.clone(), t.clone()))
                .collect();
            self.note_linear_bindings(&bound);
        }
        // As for a struct pattern: the names are parts of `init`'s storage.
        let named: Vec<String> = names.iter().filter(|n| n.as_str() != "_").cloned().collect();
        self.note_parts_named(init, &named, init.span);
        Ok(())
    }

    // =================================================================
    // Loop lowering
    // =================================================================

    /// While loop (spec L5).
    fn lower_while(&mut self, label: Option<&str>, cond: &Expr, body: &[Stmt]) -> Result<(), LoweringError> {
        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: check_block,
        }));

        // The condition runs once per iteration in the check block. Its
        // bindings (`while next()? as v && v > 0`) reach the body and end with
        // the loop.
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        self.builder.switch_to_block(check_block);
        self.lower_cond_to(cond, body_block, exit_block)?;

        self.builder.switch_to_block(body_block);
        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: check_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });

        self.lower_loop_body(body, ensure_depth, check_block)?;

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.close_scope();
        self.locals = saved_locals;
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// For loop: counter-based while for ranges, iterator protocol otherwise.
    ///
    /// The loop binding is scoped to the loop. Each lowering below binds it
    /// into `locals`, and without the restore it outlived the loop: a
    /// `let p = "outer"` before `for p in [1, 2]` read `2` afterwards.
    fn lower_for(
        &mut self,
        label: Option<&str>,
        binding: &ForBinding,
        mutate: bool,
        iter_expr: &Expr,
        body: &[Stmt],
    ) -> Result<(), LoweringError> {
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        let result = self.lower_for_unscoped(label, binding, mutate, iter_expr, body);
        self.builder.close_scope();
        self.locals = saved_locals;
        result
    }

    fn lower_for_unscoped(
        &mut self,
        label: Option<&str>,
        binding: &ForBinding,
        mutate: bool,
        iter_expr: &Expr,
        body: &[Stmt],
    ) -> Result<(), LoweringError> {
        // Extract single name for range/iter-chain delegation (tuple not supported there)
        let single_name = match binding {
            ForBinding::Single(name) => name.as_str(),
            ForBinding::Tuple(names) => names.first().map_or("_", |n| n.as_str()),
        };

        // Range expressions desugar to a simple counter loop
        if let ExprKind::Range { start, end, inclusive } = &iter_expr.kind {
            return self.lower_for_range(label, single_name, start.as_deref(), end.as_deref(), *inclusive, body);
        }

        // `(0..10).step(2)` / `(0..5).rev()` — peel the adapters off and run a
        // count-driven loop instead of the plain counter one.
        if let Some(adapted) = Self::peel_range_adapters(iter_expr) {
            return self.lower_for_adapted_range(label, single_name, &adapted, body);
        }

        // A `Range<T>` held in a value: its own `as_sequence` walks it (SEQ48).
        // Before this, any range not written in the loop fell through to the
        // collection loop, which read the struct as a `Vec` (#2167).
        if let Some(ty) = self.ctx.lookup_raw_type(iter_expr.id) {
            if let Some(call) = self.ctx.symbols.range_sequence(&ty, self.ctx.type_defs) {
                let elem = match &*ty {
                    rask_types::Type::Generic { args, .. } => match args.first() {
                        Some(rask_types::GenericArg::Type(t)) => self.ctx.type_to_mir(t),
                        None => return Err(LoweringError::InvalidConstruct("Range with no element type".to_string())),
                    },
                    _ => unreachable!("range_sequence answers only for Range<T>"),
                };
                let (range_op, _) = self.lower_expr(iter_expr)?;
                let seq = self.builder.alloc_temp(MirType::FuncPtr(crate::types::SignatureId(0)));
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(seq),
                    func: self.ctx.call_ref(super::resolved_callee(call)),
                    args: vec![range_op],
                }));
                return self.lower_for_sequence_value(label, binding, iter_expr, MirOperand::Local(seq), body, elem, mutate);
            }
        }

        // A `[T]` walks its own two words: no chain to fuse, no sequence.
        if let Some(elem) = self.view_elem_of(iter_expr) {
            return self.lower_for_view(label, binding, iter_expr, &elem, body, mutate);
        }

        // Iterator chain: for x in vec.iter().filter(...).map(...) { ... }
        // Fuse into index loop with inlined adapter closures.
        //
        // Not for `for mutate`: the fused loop has no writeback, so the body's
        // changes went into a local copy and the collection never saw them
        // (LP11-LP12). A bare `for mutate x in v` parses as a trivial chain, so
        // it was landing here.
        // The expression as written, kept because the `.iter()` unwrapping just
        // below loses it and SEQ6 has to be asked about the method's *result*.
        let as_written = iter_expr;

        // Fusion first, and it has to stay first. `for x in v.iter()` fuses into
        // an index loop with no closure at all; asking SEQ6 before this would
        // send it through a yield closure per element instead, once a
        // collection's `iter()` returns a `Sequence<T>`. That is the language's
        // most common loop, so the fast path wins the tie.
        if !mutate {
            if let Some(chain) = self.try_parse_iter_chain(iter_expr).filter(|c| !self.adapters_name_mutable(c)) {
                let quiet = self.ctx.quiet_loops.contains(&iter_expr.id);
                return self.lower_for_iter_chain(label, single_name, &chain, body, binding, quiet);
            }
            // A rack walks its links in slot order (mem.racks/RK12): the walk
            // of `for n in rack.nodes()`, so it takes that loop. Its own copy
            // of the walk had a plain index and no cursor, and a node the body
            // deleted was still visited (#2871).
            if self.is_rack(iter_expr) {
                let chain = super::IterChain { source: iter_expr, adapters: Vec::new() };
                let quiet = self.ctx.quiet_loops.contains(&iter_expr.id);
                return self.lower_for_iter_chain(label, single_name, &chain, body, binding, quiet);
            }
        }

        // type.sequence/SEQ6, asked of the expression as written. A method that
        // hands back a `Sequence<T>` is the thing to call, and the unwrapping
        // above would ask its receiver instead — so `for x in bag.iter()` looked
        // at `Bag`, found no element type, and gave up in MIR while the
        // interpreter ran the same program fine.
        if let Some(elem) = self.sequence_elem_ty(as_written) {
            return self.lower_for_sequence(label, binding, as_written, body, elem, mutate);
        }

        // The same question about the unwrapped receiver: a `Sequence<T>` held
        // in a variable, rather than one a method just returned.
        if let Some(elem) = self.sequence_elem_ty(iter_expr) {
            return self.lower_for_sequence(label, binding, iter_expr, body, elem, mutate);
        }

        // LP13: Detect Map iteration for correct writeback target.
        let is_map = self
            .ctx
            .lookup_raw_type(iter_expr.id)
            .is_some_and(|ty| self.ctx.lang_of(&ty) == Some(rask_types::LangItem::Map));

        // Index-based iteration: for item in collection { ... }
        // Desugars to: _i = 0; _len = collection.len(); while _i < _len { item = collection[_i]; ...; _i += 1 }
        // `for mutate` over a fixed array walks the array where it sits.
        // Reading it gives a copy, and the body's writes went into the copy:
        // `for mutate row in grid { row[0] = 0 }` left `grid` alone.
        let placed_array = if mutate && self.is_fixed_array(iter_expr) {
            self.place_addr(iter_expr)?
        } else {
            None
        };
        let in_place = placed_array.is_some();
        let (iter_op, iter_ty) = match placed_array {
            Some(found) => found,
            None => self.lower_expr(iter_expr)?,
        };

        // LP13: the map itself, kept aside because the loop goes on to walk a
        // snapshot of its entries. `for mutate` writes back into the map, not
        // into the snapshot, so `Map_set` needs this one and not `collection`.
        let mut map_local = None;
        let mut map_walk: Option<(crate::LocalId, usize)> = None;

        let (iter_op, iter_ty) = if is_map {
            // LP13: a map iterates over its entries. Without this the loop ran
            // `Vec_len`/`Vec_get` straight on the map pointer, and reading a
            // field off whatever came back segfaulted. `Map_entries` snapshots
            // it as a Vec of (key, value) tuples, which the tuple
            // destructuring below already knows how to read.
            let map_tmp = self.builder.alloc_temp(iter_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: map_tmp,
                rvalue: MirRValue::Use(iter_op),
            }));
            map_local = Some(map_tmp);
            let pair = self.map_entry_pair_types(iter_expr);
            let entries_vec = self.emit_map_entries(MirOperand::Local(map_tmp), &pair[0], &pair[1]);
            // A delete in the body can drop entries the snapshot still points
            // into (mem.racks/RK15). The walk keeps what they own alive until
            // the loop ends and tells the loop which ones to skip.
            if self.map_entries_can_drop(iter_expr) {
                let walk = self.builder.alloc_temp(MirType::Ptr);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(walk),
                    func: FunctionRef::runtime("rask_map_walk_open".to_string()),
                    args: vec![MirOperand::Local(map_tmp)],
                }));
                let depth = self.ensure_stack.len();
                self.push_map_walk_cleanup(walk);
                map_walk = Some((walk, depth));
            }
            (MirOperand::Local(entries_vec), MirType::Container(crate::types::ContainerKind::Vec))
        } else {
            (iter_op, iter_ty)
        };

        let array_len = match &iter_ty {
            MirType::Array { len, .. } => Some(*len),
            _ => None,
        };

        let collection = if in_place {
            self.offset_address(iter_op, MirOperand::Constant(MirConst::Int(0)))
        } else {
            let collection = self.builder.alloc_temp(iter_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: collection,
                rvalue: MirRValue::Use(iter_op),
            }));
            collection
        };

        // _len = collection.len()
        let len_local = self.builder.alloc_temp(MirType::I64);
        if let Some(arr_len) = array_len {
            // Fixed-size array: compile-time constant length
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

        // _i = 0
        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();


        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        // check: _i < _len
        self.builder.switch_to_block(check_block);
        let cond = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: cond,
            rvalue: MirRValue::BinaryOp {
                op: BinOp::Lt,
                left: MirOperand::Local(idx),
                right: MirOperand::Local(len_local),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(cond),
            then_block: body_block,
            else_block: exit_block,
        }));

        // body: item = collection[_i]
        self.builder.switch_to_block(body_block);
        if let Some((walk, _)) = map_walk {
            // An entry a delete dropped earlier in the loop is skipped.
            let gone = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(gone),
                func: FunctionRef::runtime("rask_map_walk_gone".to_string()),
                args: vec![MirOperand::Local(walk), MirOperand::Local(idx)],
            }));
            let live_block = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(gone),
                then_block: inc_block,
                else_block: live_block,
            }));
            self.builder.switch_to_block(live_block);
        }
        let elem_ty = if is_map {
            // A map entry is a (key, value) pair, laid out like a tuple. Typed
            // as a bare i64 the element load came back as just the key, and
            // reading field 1 off it dereferenced that value as a pointer.
            MirType::Tuple(self.map_entry_pair_types(iter_expr))
        } else {
            self.extract_iterator_elem_type(iter_expr)
                // A comptime-built global records what it holds beside its bytes.
                .or_else(|| self.collection_elem_of_expr(iter_expr))
                // Walking a value of unknown type, in a stand-in for a
                // function no call reached: its elements are as unknown, a
                // placeholder word (`lower_unknown`).
                .or_else(|| (self.ctx.stand_in && self.ctx.lookup_raw_type(iter_expr.id)
                    .is_some_and(|t| matches!(*t, rask_types::Type::Error))).then_some(MirType::Ptr))
                .unwrap_or_else(|| crate::fallback::unknown_type("lower/stmt:for_loop_elem"))
        };
        let (pair_tys, _binding_ty, binding_local, elem_slot) =
            self.alloc_destructure_slots(&elem_ty, binding, single_name);
        let mut placed = None;
        if let (MirType::Array { elem, .. }, true) = (&iter_ty, in_place) {
            // The binding is the element where it sits.
            let at = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: at,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Mul,
                    left: MirOperand::Local(idx),
                    right: MirOperand::Constant(MirConst::Int(rask_layout::size_of(elem.as_ref(), self.ctx.target()) as i64)),
                },
            }));
            let slot = self.offset_address(MirOperand::Local(collection), MirOperand::Local(at));
            self.bind_place(elem_slot, slot);
            placed = Some(Placed { addr: slot, holder: None });
        } else if let MirType::Array { elem, .. } = &iter_ty {
            self.read_array_element(elem_slot, collection, idx, elem);
        } else if mutate && !is_map {
            // A `for mutate` binding is the element where it sits.
            let slot = self.bind_element_in_place(
                elem_slot, MirOperand::Local(collection), MirOperand::Local(idx), false,
            );
            placed = Some(Placed {
                addr: slot,
                holder: Some(ElementHolder { coll: MirOperand::Local(collection), map: false, slot }),
            });
        } else {
            // A map's binding comes from its entries snapshot; a `for mutate`
            // binds the value below.
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(elem_slot),
                func: crate::runtime_ops::vec_index(),
                args: vec![MirOperand::Local(collection), MirOperand::Local(idx)],
            }));
        }

        // Tuple destructuring: for (a, b) in collection { ... }
        // Extract fields from the loaded element into each binding. A `for
        // mutate` over a map binds the value in the map itself rather than in
        // the snapshot, because that is the entry it writes.
        let mut placed_names = Vec::new();
        if let ForBinding::Tuple(names) = binding {
            let lend_from = map_local.filter(|_| mutate);
            placed_names = self.split_destructured_element(names, &pair_tys, elem_slot, binding_local, lend_from, placed);
        }

        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: inc_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });

        // A fixed array can't be resized, so a plain walk over a copy of one
        // holds nothing. A `for mutate` walk holds the array where it sits:
        // its binding is the element in place, lent like a vector's, so
        // moving out of it or replacing the array under it is caught.
        let held = (array_len.is_none() || in_place).then(|| map_local.unwrap_or(collection));
        // A `for mutate` binding is the element where it sits; a tuple
        // pattern's names are its fields where they sit.
        let in_place_binding = match binding {
            ForBinding::Single(name) if mutate && !is_map && (array_len.is_none() || in_place) => {
                vec![(elem_slot, name.clone())]
            }
            _ => placed_names,
        };
        if !mutate {
            self.note_loop_items(binding, elem_slot, map_local.unwrap_or(collection), iter_expr);
        }
        // An array walked where it sits is held by its address: its own
        // bytes, not everything past them (`g.name = …` beside `g.cells`).
        let part = in_place.then(|| (0, rask_layout::size_of(&iter_ty, self.ctx.target())));
        self.lower_held_body(held, iter_expr, mutate, in_place_binding, part, body, ensure_depth, inc_block)?;

        // inc: _i = _i + 1
        self.builder.switch_to_block(inc_block);
        let incremented = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: incremented,
            rvalue: MirRValue::BinaryOp {
                op: BinOp::Add,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Local(incremented)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        // Off the end or a `break`: the walk ends here, releasing what the
        // body's deletes dropped.
        if let Some((_, depth)) = map_walk {
            self.emit_scope_cleanup(depth);
            self.ensure_stack.truncate(depth);
        }
        Ok(())
    }

    /// `for x in xs` over a `[T]` (type.arrays/AR11): an index walk from the
    /// view's address up to its length. The bindings are lent from the
    /// source, as a vector's are.
    fn lower_for_view(
        &mut self,
        label: Option<&str>,
        binding: &ForBinding,
        iter_expr: &Expr,
        elem: &rask_types::Type,
        body: &[Stmt],
        mutate: bool,
    ) -> Result<(), LoweringError> {
        let elem_ty = self.ctx.type_to_mir(elem);
        if mutate {
            self.refuse_view_links(&elem_ty, elem)?;
        }
        let single_name = match binding {
            ForBinding::Single(name) => name.as_str(),
            ForBinding::Tuple(names) => names.first().map_or("_", |n| n.as_str()),
        };
        let (op, op_ty) = self.lower_expr(iter_expr)?;
        let view = self.builder.alloc_temp(op_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: view, rvalue: MirRValue::Use(op) }));
        let src = rask_types::Type::ArrayView(Box::new(elem.clone()));
        let (ptr, len) = self
            .run_parts(MirOperand::Local(view), &op_ty, &src)
            .expect("a `[T]` has parts");
        let len_local = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: len_local,
            rvalue: MirRValue::Cast { value: MirOperand::Local(len), target_ty: MirType::I64 },
        }));
        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.builder.switch_to_block(check_block);
        let cond = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: cond,
            rvalue: MirRValue::BinaryOp { op: BinOp::Lt, left: MirOperand::Local(idx), right: MirOperand::Local(len_local) },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(cond),
            then_block: body_block,
            else_block: exit_block,
        }));

        self.builder.switch_to_block(body_block);
        let (pair_tys, _, binding_local, elem_slot) = self.alloc_destructure_slots(&elem_ty, binding, single_name);
        let mut placed = None;
        if mutate {
            // The binding is the element where it sits, as over a fixed array.
            let size = rask_layout::size_of(&elem_ty, self.ctx.target());
            let at = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: at,
                rvalue: MirRValue::BinaryOp { op: BinOp::Mul, left: MirOperand::Local(idx), right: MirOperand::Constant(MirConst::Int(size as i64)) },
            }));
            let slot = self.offset_address(MirOperand::Local(ptr), MirOperand::Local(at));
            self.bind_place(elem_slot, slot);
            placed = Some(Placed { addr: slot, holder: None });
        } else {
            self.read_array_element(elem_slot, ptr, idx, &elem_ty);
        }
        let mut placed_names = Vec::new();
        if let ForBinding::Tuple(names) = binding {
            placed_names = self.split_destructured_element(names, &pair_tys, elem_slot, binding_local, None, placed);
        }

        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: inc_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });
        if mutate {
            // Held like a vector walked with `for mutate`: the binding is lent
            // from the run, so moving out of it is caught. A tuple pattern's
            // names are its fields where they sit.
            let in_place = match binding {
                ForBinding::Single(name) => vec![(elem_slot, name.clone())],
                ForBinding::Tuple(_) => placed_names,
            };
            self.lower_held_body(Some(view), iter_expr, true, in_place, None, body, ensure_depth, inc_block)?;
        } else {
            self.note_loop_items(binding, elem_slot, view, iter_expr);
            self.lower_held_body(None, iter_expr, false, Vec::new(), None, body, ensure_depth, inc_block)?;
        }

        self.builder.switch_to_block(inc_block);
        let incremented = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: incremented,
            rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(idx), right: MirOperand::Constant(MirConst::Int(1)) },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Local(incremented)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// The names a value-mode `for` binds are copies of an element `source`
    /// still owns: the body may read them, not carry them off (ctrl.loops/LP6).
    /// Every shape counts: a vector, a map, a fixed array, a tuple pattern.
    fn note_loop_items(&mut self, binding: &ForBinding, elem_slot: crate::LocalId, source: crate::LocalId, walked: &Expr) {
        let locals: Vec<crate::LocalId> = match binding {
            ForBinding::Single(_) => vec![elem_slot],
            ForBinding::Tuple(names) => names
                .iter()
                .filter(|n| n.as_str() != "_")
                .filter_map(|n| self.locals.get(n).map(|&(l, _)| l))
                .collect(),
        };
        let collection = Self::held_name(walked);
        for local in locals {
            self.builder.note_loop_item(crate::LoopItem { local, source, collection: collection.clone(), at: walked.span });
        }
    }

    /// Work out where a `for` loop's element and its destructured pieces live.
    ///
    /// Destructuring reads the whole element, then splits it. The binding named
    /// first carries the *first field's* type, so it can't double as the slot
    /// holding the pair — codegen reads a local's declared type, and a `string`
    /// key binding would make the field-1 read offset into a RaskStr instead of
    /// the pair. So a destructuring loop gets a separate slot for the element.
    ///
    /// Returns the field types (empty when there's nothing to destructure), the
    /// first binding's local, and the slot the element itself goes in.
    fn alloc_destructure_slots(
        &mut self,
        elem_ty: &MirType,
        binding: &ForBinding,
        first_name: &str,
    ) -> (Vec<MirType>, MirType, crate::LocalId, crate::LocalId) {
        let pair_tys: Vec<MirType> = match (elem_ty, binding) {
            (MirType::Tuple(tys), ForBinding::Tuple(_)) => tys.clone(),
            _ => Vec::new(),
        };
        let binding_ty = pair_tys.first().cloned().unwrap_or_else(|| elem_ty.clone());
        let binding_local = self.builder.alloc_local(first_name.to_string(), binding_ty.clone());
        let elem_slot = if pair_tys.is_empty() {
            binding_local
        } else {
            self.builder.alloc_temp(elem_ty.clone())
        };
        self.locals.insert(first_name.to_string(), (binding_local, binding_ty.clone()));
        (pair_tys, binding_ty, binding_local, elem_slot)
    }

    /// Copy each field of the element in `elem_slot` into its own binding.
    /// Field 0 goes to the binding named first, which already has a local.
    /// `lend_from`: the map a `for mutate (k, v)` writes into. The value is
    /// then bound to the entry where it sits in the map, by key, instead of
    /// read off the entries snapshot.
    /// `placed`: the element sits in the collection (`for mutate (a, b) in
    /// xs`), so each name is bound to its field where it sits. Copied out,
    /// writes to `a` and `b` changed copies and were lost (#2942).
    fn split_destructured_element(
        &mut self,
        names: &[String],
        pair_tys: &[MirType],
        elem_slot: crate::LocalId,
        binding_local: crate::LocalId,
        lend_from: Option<crate::LocalId>,
        placed: Option<Placed>,
    ) -> Vec<(crate::LocalId, String)> {
        if let Some(placed) = placed {
            let mut bound = Vec::new();
            let offsets = rask_layout::tuple_offsets(pair_tys, self.ctx.target());
            // The checker matched the names against the tuple's fields, so
            // each name has a field type and an offset.
            for (i, (name, field_ty)) in names.iter().zip(pair_tys).enumerate() {
                let local = if i == 0 {
                    binding_local
                } else {
                    let local = self.builder.alloc_local(name.clone(), field_ty.clone());
                    self.locals.insert(name.clone(), (local, field_ty.clone()));
                    local
                };
                let off = offsets[i];
                let addr = self.offset_address(MirOperand::Local(placed.addr), MirOperand::Constant(MirConst::Int(i64::from(off))));
                self.bind_place(local, addr);
                // A field holding links is counted against the container
                // like the whole element is (`emit_link_store`).
                if let Some(holder) = &placed.holder {
                    self.placed_locals.insert(local, Some(holder.clone()));
                }
                bound.push((local, name.clone()));
            }
            return bound;
        }
        let mut second = None;
        for (i, name) in names.iter().enumerate() {
            if i == 0 { continue; }
            let field_ty = pair_tys.get(i).cloned().unwrap_or_else(|| crate::fallback::unknown_type("lower/stmt:1828"));
            let field_local = self.builder.alloc_local(name.clone(), field_ty.clone());
            self.locals.insert(name.clone(), (field_local, field_ty.clone()));
            if i == 1 {
                second = Some(field_local);
                if lend_from.is_some() {
                    continue;
                }
            }
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: field_local,
                rvalue: MirRValue::Field {
                    base: MirOperand::Local(elem_slot),
                    field_index: i as u32,
                    byte_offset: None,
                    access: FieldAccess::Word,
                },
            }));
        }
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: binding_local,
            rvalue: MirRValue::Field {
                base: MirOperand::Local(elem_slot),
                field_index: 0,
                byte_offset: None,
                access: FieldAccess::Word,
            },
        }));
        if let (Some(map), Some(value)) = (lend_from, second) {
            self.bind_element_in_place(value, MirOperand::Local(map), MirOperand::Local(binding_local), true);
        }
        Vec::new()
    }


    /// Range for-loop: `for i in start..end` desugars to a counter-based while.
    fn lower_for_range(
        &mut self,
        label: Option<&str>,
        binding: &str,
        start: Option<&Expr>,
        end: Option<&Expr>,
        inclusive: bool,
        body: &[Stmt],
    ) -> Result<(), LoweringError> {
        let (start_op, start_ty) = if let Some(s) = start {
            self.lower_expr(s)?
        } else {
            (MirOperand::Constant(MirConst::Int(0)), MirType::I64)
        };
        // `for i in (5..)` has no end to compare against, so it gets no
        // comparison — the loop runs until something in the body leaves it, or
        // the counter's `+ 1` overflows and panics. That is what R3 asks for
        // ("terminates via `break`, `return`, `.take()`, or overflow panic"),
        // and it used to be an outright lowering error: the interpreter ran
        // `for x in (5..) { … break }` and native refused to compile it.
        let end_op = match end {
            Some(e) => Some(self.lower_expr(e)?.0),
            None => None,
        };

        // Mutable counter initialized to start
        let counter = self.builder.alloc_local(binding.to_string(), start_ty.clone());
        self.locals.insert(binding.to_string(), (counter, start_ty.clone()));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: counter,
            rvalue: MirRValue::Use(start_op),
        }));

        // Evaluate end once
        let end_local = end_op.map(|op| {
            let local = self.builder.alloc_temp(start_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: local,
                rvalue: MirRValue::Use(op),
            }));
            local
        });

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));
        self.builder.switch_to_block(check_block);

        // counter < end (or <= for inclusive)
        match end_local {
            Some(end_local) => {
                let cmp_op = if inclusive { BinOp::Le } else { BinOp::Lt };
                let cond = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: cond,
                    rvalue: MirRValue::BinaryOp {
                        op: cmp_op,
                        left: MirOperand::Local(counter),
                        right: MirOperand::Local(end_local),
                    },
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(cond),
                    then_block: body_block,
                    else_block: exit_block,
                }));
            }
            None => {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: body_block,
                }));
            }
        }

        self.builder.switch_to_block(body_block);
        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: inc_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });

        self.lower_loop_body(body, ensure_depth, inc_block)?;

        // counter = counter + 1, at the counter's own width: an `i64` sum
        // cut a `u128` counter above `u64::MAX` to its low half (#2273).
        self.builder.switch_to_block(inc_block);
        // `a..=end` stops at `end` before stepping, so a range that ends at
        // its type's largest value (`250u8..=255u8`) never computes the
        // overflowing `end + 1`.
        if let (true, Some(end_local)) = (inclusive, end_local) {
            let at_end = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: at_end,
                rvalue: MirRValue::BinaryOp {
                    op: BinOp::Eq,
                    left: MirOperand::Local(counter),
                    right: MirOperand::Local(end_local),
                },
            }));
            let step_block = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(at_end),
                then_block: exit_block,
                else_block: step_block,
            }));
            self.builder.switch_to_block(step_block);
        }
        let incremented = self.builder.alloc_temp(start_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: incremented,
            rvalue: MirRValue::BinaryOp {
                op: BinOp::Add,
                left: MirOperand::Local(counter),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: counter,
            rvalue: MirRValue::Use(MirOperand::Local(incremented)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// Strip `.rev()` / `.step(n)` off a range expression, innermost first.
    /// Returns `None` for anything that isn't a range under those adapters, so
    /// the caller falls through to normal iteration.
    fn peel_range_adapters(expr: &Expr) -> Option<AdaptedRange<'_>> {
        let mut rev = false;
        let mut step: Option<&Expr> = None;
        let mut cursor = expr;
        let mut saw_adapter = false;
        loop {
            match &cursor.kind {
                ExprKind::MethodCall { object, method, args, .. } if method == "rev" && args.is_empty() => {
                    rev = !rev;
                    saw_adapter = true;
                    cursor = object;
                }
                ExprKind::MethodCall { object, method, args, .. } if method == "step" && args.len() == 1 => {
                    // Outermost `.step()` wins if somebody writes two.
                    if step.is_none() {
                        step = Some(&args[0].expr);
                    }
                    saw_adapter = true;
                    cursor = object;
                }
                ExprKind::Range { start, end, inclusive } if saw_adapter => {
                    return Some(AdaptedRange {
                        start: start.as_deref(),
                        end: end.as_deref(),
                        inclusive: *inclusive,
                        step,
                        rev,
                    });
                }
                _ => return None,
            }
        }
    }

    /// `for i in (a..b).step(s)` / `.rev()`.
    ///
    /// Counts the elements up front and then walks an index, rather than
    /// stepping a value and testing it against the end. The count is what makes
    /// `.rev()` possible at all — you can't start from the last element without
    /// knowing how many there are — and it makes the wrong-direction cases fall
    /// out for free: `(0..10).step(-1)` counts -10, so the loop never runs,
    /// which is the empty range SP1/SP2 ask for.
    fn lower_for_adapted_range(
        &mut self,
        label: Option<&str>,
        binding: &str,
        range: &AdaptedRange<'_>,
        body: &[Stmt],
    ) -> Result<(), LoweringError> {
        let (start_op, start_ty) = if let Some(s) = range.start {
            self.lower_expr(s)?
        } else {
            (MirOperand::Constant(MirConst::Int(0)), MirType::I64)
        };
        let end_op = match range.end {
            Some(e) => Some(self.lower_expr(e)?.0),
            None => None,
        };
        let (step_op, _) = match range.step {
            Some(s) => self.lower_expr(s)?,
            None => (MirOperand::Constant(MirConst::Int(1)), start_ty.clone()),
        };

        let define = |this: &mut Self, ty: &MirType, rvalue: MirRValue| {
            let local = this.builder.alloc_temp(ty.clone());
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue }));
            local
        };
        let start_l = define(self, &start_ty, MirRValue::Use(start_op));
        let step_l = define(self, &start_ty, MirRValue::Use(step_op));

        if matches!(start_ty, MirType::F32 | MirType::F64) {
            let end_l = end_op.map(|op| define(self, &start_ty, MirRValue::Use(op)));
            return self.lower_for_float_step(label, binding, start_l, end_l, step_l, range.inclusive, body);
        }

        let bin = |op: BinOp, left: MirOperand, right: MirOperand| MirRValue::BinaryOp { op, left, right };

        // No end, no count — the loop below is `value = start + k * step` over
        // a rising `k`, and without a bound it just never stops on its own.
        // What decides whether it runs at all is the step's sign: upward from
        // an unbounded start runs until the body leaves or the arithmetic
        // overflows and panics (R3), while a negative step has nowhere to
        // descend to, which SP2 answers with an empty range — the same answer
        // `(0..10).step(-1)` gives, and the one `(5..).step(-2).take(4)` gives
        // through `Range.step`. `step` doesn't change inside the loop, so this
        // is a loop-invariant compare rather than a real test.
        //
        // Before this, both shapes were a lowering error and the interpreter
        // ran them: `for x in (5..).step(2) { … break }` didn't compile.
        let count = match end_op {
            None => None,
            Some(end_op) => {
                let end_l = define(self, &start_ty, MirRValue::Use(end_op));
                let diff = define(self, &start_ty, bin(
                    BinOp::Sub, MirOperand::Local(end_l), MirOperand::Local(start_l),
                ));
                let q = define(self, &start_ty, bin(
                    BinOp::Div, MirOperand::Local(diff), MirOperand::Local(step_l),
                ));
                Some((diff, q))
            }
        };
        let (diff, q) = match count {
            Some(pair) => pair,
            // `.rev()` has no last value to start from without an end, so it
            // reverses nothing and the loop runs zero times — which is what
            // `Range.rev()` answers for the same range, and what SP1/SP2 give
            // a direction mismatch. Passing a step of zero is how that's said
            // here: the loop below runs while the step is positive.
            None if range.rev => {
                let zero = define(self, &start_ty, MirRValue::Use(
                    MirOperand::Constant(MirConst::Int(0)),
                ));
                return self.lower_for_unbounded_range(label, binding, start_l, zero, body);
            }
            None => return self.lower_for_unbounded_range(label, binding, start_l, step_l, body),
        };

        // Element count. Inclusive is q+1 flat; exclusive is q, rounded up when
        // the span doesn't divide evenly ((0..10).step(3) → 0,3,6,9, not 3).
        let count = self.builder.alloc_temp(start_ty.clone());
        if range.inclusive {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: count,
                rvalue: bin(BinOp::Add, MirOperand::Local(q), MirOperand::Constant(MirConst::Int(1))),
            }));
        } else {
            let prod = define(self, &start_ty, bin(
                BinOp::Mul, MirOperand::Local(q), MirOperand::Local(step_l),
            ));
            let exact = define(self, &MirType::Bool, bin(
                BinOp::Eq, MirOperand::Local(prod), MirOperand::Local(diff),
            ));
            let exact_bb = self.builder.create_block();
            let round_bb = self.builder.create_block();
            let joined = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(exact),
                then_block: exact_bb,
                else_block: round_bb,
            }));
            self.builder.switch_to_block(exact_bb);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: count,
                rvalue: MirRValue::Use(MirOperand::Local(q)),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: joined }));
            self.builder.switch_to_block(round_bb);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: count,
                rvalue: bin(BinOp::Add, MirOperand::Local(q), MirOperand::Constant(MirConst::Int(1))),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: joined }));
            self.builder.switch_to_block(joined);
        }

        // A negative count needs no clamp: `k < count` is false from the start.
        let k = self.builder.alloc_temp(start_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: k,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        let value = self.builder.alloc_local(binding.to_string(), start_ty.clone());
        self.locals.insert(binding.to_string(), (value, start_ty.clone()));

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));
        self.builder.switch_to_block(check_block);
        let cond = define(self, &MirType::Bool, bin(
            BinOp::Lt, MirOperand::Local(k), MirOperand::Local(count),
        ));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(cond),
            then_block: body_block,
            else_block: exit_block,
        }));

        self.builder.switch_to_block(body_block);
        // `.rev()` walks the same elements from the far end: index count-1-k.
        let index = if range.rev {
            let last = define(self, &start_ty, bin(
                BinOp::Sub, MirOperand::Local(count), MirOperand::Constant(MirConst::Int(1)),
            ));
            define(self, &start_ty, bin(
                BinOp::Sub, MirOperand::Local(last), MirOperand::Local(k),
            ))
        } else {
            k
        };
        let offset = define(self, &start_ty, bin(
            BinOp::Mul, MirOperand::Local(index), MirOperand::Local(step_l),
        ));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: value,
            rvalue: bin(BinOp::Add, MirOperand::Local(start_l), MirOperand::Local(offset)),
        }));

        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: inc_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });
        self.lower_loop_body(body, ensure_depth, inc_block)?;

        self.builder.switch_to_block(inc_block);
        let next = self.builder.alloc_temp(start_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: next,
            rvalue: bin(BinOp::Add, MirOperand::Local(k), MirOperand::Constant(MirConst::Int(1))),
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: k,
            rvalue: MirRValue::Use(MirOperand::Local(next)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// `for i in (start..).step(s)` — a stepped range with no end.
    ///
    /// Same shape as the counted loop above, `value = start + k * step` over a
    /// rising `k`, minus the count: what gates it is the step's sign, which
    /// doesn't change, so `step > 0` runs until the body leaves or `start + k *
    /// step` overflows and panics (R3), and a negative step runs zero times
    /// (SP2's direction mismatch, the empty range).
    fn lower_for_unbounded_range(
        &mut self,
        label: Option<&str>,
        binding: &str,
        start_l: crate::LocalId,
        step_l: crate::LocalId,
        body: &[Stmt],
    ) -> Result<(), LoweringError> {
        let ty = self.builder.local_type(start_l).unwrap_or(MirType::I64);
        let define = |this: &mut Self, t: &MirType, rvalue: MirRValue| {
            let local = this.builder.alloc_temp(t.clone());
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue }));
            local
        };
        let bin = |op: BinOp, left: MirOperand, right: MirOperand| MirRValue::BinaryOp { op, left, right };

        let k = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: k,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        let value = self.builder.alloc_local(binding.to_string(), ty.clone());
        self.locals.insert(binding.to_string(), (value, ty.clone()));

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));
        self.builder.switch_to_block(check_block);
        let rising = define(self, &MirType::Bool, bin(
            BinOp::Gt, MirOperand::Local(step_l), MirOperand::Constant(MirConst::Int(0)),
        ));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(rising),
            then_block: body_block,
            else_block: exit_block,
        }));

        self.builder.switch_to_block(body_block);
        let offset = define(self, &ty, bin(
            BinOp::Mul, MirOperand::Local(k), MirOperand::Local(step_l),
        ));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: value,
            rvalue: bin(BinOp::Add, MirOperand::Local(start_l), MirOperand::Local(offset)),
        }));

        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: inc_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });
        self.lower_loop_body(body, ensure_depth, inc_block)?;

        self.builder.switch_to_block(inc_block);
        let next = define(self, &ty, bin(
            BinOp::Add, MirOperand::Local(k), MirOperand::Constant(MirConst::Int(1)),
        ));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: k,
            rvalue: MirRValue::Use(MirOperand::Local(next)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// `for x in (a..b).step(s)` over floats (ctrl.ranges/R9).
    ///
    /// No count up front: a float span divided by a float step is a rounded
    /// number, and its ceiling is off by one whenever the division lands a hair
    /// above a whole number. Each value is `start + k * step` instead, so the
    /// error doesn't build up from one element to the next, and the loop runs
    /// while that value is still short of the end in the step's direction. A
    /// step that points away from the end, or a NaN anywhere, fails the first
    /// test: the empty range SP1/SP2 ask for. With no end, a rising step runs
    /// until the body leaves and a falling one doesn't run (SP5).
    ///
    /// `k` is an `f64`, exact up to 2^53. An `f32` loop works in `f64` and
    /// rounds each value once: an `f32` counter stops counting at 2^24, where
    /// `k + 1` rounds back to `k`, and the loop never reached its end.
    #[allow(clippy::too_many_arguments)]
    fn lower_for_float_step(
        &mut self,
        label: Option<&str>,
        binding: &str,
        start_l: crate::LocalId,
        end_l: Option<crate::LocalId>,
        step_l: crate::LocalId,
        inclusive: bool,
        body: &[Stmt],
    ) -> Result<(), LoweringError> {
        let ty = self.builder.local_type(start_l).unwrap_or(MirType::F64);
        let define = |this: &mut Self, t: &MirType, rvalue: MirRValue| {
            let local = this.builder.alloc_temp(t.clone());
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue }));
            local
        };
        let bin = |op: BinOp, left: MirOperand, right: MirOperand| MirRValue::BinaryOp { op, left, right };
        let zero = || MirOperand::Constant(MirConst::Float(0.0));

        let wide = MirType::F64;
        let narrow = ty != wide;
        let (start_w, step_w) = if narrow {
            let widen = |this: &mut Self, l: crate::LocalId| {
                define(this, &wide, MirRValue::Cast { value: MirOperand::Local(l), target_ty: wide.clone() })
            };
            (widen(self, start_l), widen(self, step_l))
        } else {
            (start_l, step_l)
        };
        let k = define(self, &wide, MirRValue::Use(zero()));
        let value = self.builder.alloc_local(binding.to_string(), ty.clone());
        self.locals.insert(binding.to_string(), (value, ty.clone()));

        let check_block = self.builder.create_block();
        let body_block = self.builder.create_block();
        let inc_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));
        self.builder.switch_to_block(check_block);
        let offset = define(self, &wide, bin(BinOp::Mul, MirOperand::Local(k), MirOperand::Local(step_w)));
        let rvalue = bin(BinOp::Add, MirOperand::Local(start_w), MirOperand::Local(offset));
        let rvalue = if narrow {
            let x = define(self, &wide, rvalue);
            MirRValue::Cast { value: MirOperand::Local(x), target_ty: ty.clone() }
        } else {
            rvalue
        };
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: value, rvalue }));
        let rising = define(self, &MirType::Bool, bin(BinOp::Gt, MirOperand::Local(step_l), zero()));
        match end_l {
            None => {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(rising),
                    then_block: body_block,
                    else_block: exit_block,
                }));
            }
            Some(end_l) => {
                let up_block = self.builder.create_block();
                let not_up_block = self.builder.create_block();
                let down_block = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(rising),
                    then_block: up_block,
                    else_block: not_up_block,
                }));
                let (below, above) = if inclusive { (BinOp::Le, BinOp::Ge) } else { (BinOp::Lt, BinOp::Gt) };

                self.builder.switch_to_block(up_block);
                let short = define(self, &MirType::Bool, bin(below, MirOperand::Local(value), MirOperand::Local(end_l)));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(short),
                    then_block: body_block,
                    else_block: exit_block,
                }));

                self.builder.switch_to_block(not_up_block);
                let falling = define(self, &MirType::Bool, bin(BinOp::Lt, MirOperand::Local(step_l), zero()));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(falling),
                    then_block: down_block,
                    else_block: exit_block,
                }));

                self.builder.switch_to_block(down_block);
                let short = define(self, &MirType::Bool, bin(above, MirOperand::Local(value), MirOperand::Local(end_l)));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(short),
                    then_block: body_block,
                    else_block: exit_block,
                }));
            }
        }

        self.builder.switch_to_block(body_block);
        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: inc_block,
            exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });
        self.lower_loop_body(body, ensure_depth, inc_block)?;

        self.builder.switch_to_block(inc_block);
        let next = define(self, &wide, bin(BinOp::Add, MirOperand::Local(k), MirOperand::Constant(MirConst::Float(1.0))));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: k,
            rvalue: MirRValue::Use(MirOperand::Local(next)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check_block }));

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// Infinite loop.
    pub(super) fn lower_loop(&mut self, label: Option<&str>, body: &[Stmt]) -> Result<(), LoweringError> {
        let loop_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: loop_block,
        }));

        self.builder.switch_to_block(loop_block);

        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: loop_block,
            exit_block,
            // A statement `loop` has no value: what `break v` hands out goes
            // nowhere, as an `if` statement's arm values do. `lower_break`
            // treats it as a dropped statement value.
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });

        self.lower_loop_body(body, ensure_depth, loop_block)?;

        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);
        self.builder.switch_to_block(exit_block);
        Ok(())
    }

    /// Break statement - jump to enclosing loop's exit block.
    /// EX4: runs loop-scoped ensures before exiting.
    pub(super) fn lower_break(
        &mut self,
        label: Option<&str>,
        value: Option<&Expr>,
    ) -> Result<(), LoweringError> {
        if let Some(lbl) = label.filter(|l| self.leaves_sequence_body(l)) {
            if value.is_some() {
                return Err(LoweringError::InvalidConstruct(format!(
                    "`break {lbl}` with a value from inside a loop over a sequence is not supported"
                )));
            }
            return self.leave_sequence_body(lbl, false);
        }
        let ctx = self.find_loop(label)?;
        let exit_block = ctx.exit_block;
        let result_local = ctx.result_local;
        let ensure_depth = ctx.ensure_depth;
        let scope_depth = ctx.scope_depth;

        if let Some(val_expr) = value {
            let (val_op, _) = self.lower_expr(val_expr)?;
            // `lower_expr` already stood down an `ensure` that `break a`
            // carries `a` past, ahead of `emit_scope_cleanup` below; a
            // statement loop carries nothing, so none is recorded for it.
            if let Some(result) = result_local {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result,
                    rvalue: MirRValue::Use(val_op),
                }));
            } else {
                // A statement `loop`: the value is dropped here, so a fresh
                // linear one is refused as a dropped statement value is, and
                // a named one stays owed by its variable.
                self.note_unnamed_linear(val_expr, &val_op);
            }
        }

        self.emit_scope_cleanup(ensure_depth);
        self.builder.leave_scopes_above(scope_depth);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: exit_block,
        }));

        let dead_block = self.builder.create_block();
        self.builder.switch_to_block(dead_block);

        Ok(())
    }

    /// Continue statement - jump to enclosing loop's check block.
    /// EX4: runs loop-scoped ensures before continuing.
    pub(super) fn lower_continue(&mut self, label: Option<&str>) -> Result<(), LoweringError> {
        if let Some(lbl) = label.filter(|l| self.leaves_sequence_body(l)) {
            return self.leave_sequence_body(lbl, true);
        }
        let ctx = self.find_loop(label)?;
        let continue_block = ctx.continue_block;
        let ensure_depth = ctx.ensure_depth;
        let scope_depth = ctx.scope_depth;

        self.emit_scope_cleanup(ensure_depth);
        self.builder.leave_scopes_above(scope_depth);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: continue_block,
        }));

        let dead_block = self.builder.create_block();
        self.builder.switch_to_block(dead_block);

        Ok(())
    }

    /// Whether `label` names a loop outside the sequence body being lowered.
    fn leaves_sequence_body(&self, label: &str) -> bool {
        self.seq_exits.is_some() && !self.loop_stack.iter().any(|c| c.label.as_deref() == Some(label))
    }

    /// Find the loop context for a break/continue, optionally by label.
    fn find_loop(&self, label: Option<&str>) -> Result<&LoopContext, LoweringError> {
        match label {
            None => self.loop_stack.last().ok_or_else(|| {
                LoweringError::InvalidConstruct("break/continue outside of loop".to_string())
            }),
            Some(lbl) => self
                .loop_stack
                .iter()
                .rev()
                .find(|ctx| ctx.label.as_deref() == Some(lbl))
                .ok_or_else(|| {
                    LoweringError::InvalidConstruct(format!("No loop with label '{}'", lbl))
                }),
        }
    }

    /// For-in over an iterator chain: fused index loop with inlined adapters.
    fn lower_for_iter_chain(
        &mut self,
        label: Option<&str>,
        binding_name: &str,
        chain: &super::IterChain<'_>,
        body: &[Stmt],
        for_binding: &ForBinding,
        quiet: bool,
    ) -> Result<(), LoweringError> {
        // A loop no delete can reach can't lose an entry, so it walks the
        // list by index with nothing recorded (mem.racks/RK16).
        let setup = if quiet {
            self.setup_iter_chain_loop_quiet(chain)?
        } else {
            self.setup_iter_chain_loop_tracked(chain)?
        };
        let (final_op, final_ty) = self.apply_iter_adapters(
            chain, MirOperand::Local(setup.elem_local), setup.elem_ty.clone(),
            &setup,
        )?;

        // Destructuring needs the element's real shape. A `Vec<(string, i64)>`
        // element is 24 bytes; typed as a word, field 1 was read 8 bytes in and
        // the string binding had no type to dispatch `.len()` on (#535).
        let final_ty = match (for_binding, &final_ty) {
            (ForBinding::Tuple(_), MirType::Tuple(_)) => final_ty,
            (ForBinding::Tuple(_), _) => self
                .vec_tuple_elem_type(chain.source)
                .unwrap_or(final_ty),
            _ => final_ty,
        };
        // `for x in v.take_all()` owns each element (ctrl.loops/LP7). The read
        // above is a view the filters look at; the binding takes the element
        // out of the vector, so moving it on doesn't leave the vector's free a
        // second owner. A `map` or `enumerate` builds a new value, and the
        // source element then stays the vector's.
        let passes_element = chain.adapters.iter().all(|a| matches!(
            a,
            super::IterAdapter::Filter { .. }
                | super::IterAdapter::Skip { .. }
                | super::IterAdapter::Take { .. }
                | super::IterAdapter::TakeWhile { .. }
                | super::IterAdapter::SkipWhile { .. }
        ));
        let consumes = Self::is_take_all_call(chain.source) && passes_element;
        let final_ty = if consumes {
            self.handed_over_elem(chain.source, final_ty)
        } else {
            final_ty
        };
        let (pair_tys, _binding_ty, binding_local, elem_slot) =
            self.alloc_destructure_slots(&final_ty, for_binding, binding_name);
        if consumes {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(elem_slot),
                func: crate::runtime_ops::vec_move_out(),
                args: vec![MirOperand::Local(setup.collection), MirOperand::Local(setup.idx)],
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: elem_slot,
                rvalue: MirRValue::Use(final_op),
            }));
        }

        if let ForBinding::Tuple(names) = for_binding {
            self.split_destructured_element(names, &pair_tys, elem_slot, binding_local, None, None);
        }

        let ensure_depth = self.ensure_stack.len();
        self.loop_stack.push(super::LoopContext {
            label: label.map(|s| s.to_string()),
            continue_block: setup.inc_block,
            exit_block: setup.exit_block,
            result_local: None,
            ensure_depth,
            scope_depth: self.builder.scope_depth(),
        });

        // A fixed array is held too: its items are read where they sit, so
        // `arr[0] = …` would free the item the loop is reading (#2941).
        let held = Some(setup.collection);
        // Otherwise the binding is the element the source still owns, or,
        // through `enumerate`, a pair holding it.
        let lends = !Self::is_take_all_call(chain.source)
            && chain.adapters.iter().all(|a| matches!(
                a,
                super::IterAdapter::Filter { .. }
                    | super::IterAdapter::Skip { .. }
                    | super::IterAdapter::Take { .. }
                    | super::IterAdapter::TakeWhile { .. }
                    | super::IterAdapter::SkipWhile { .. }
                    | super::IterAdapter::Enumerate
            ));
        if lends {
            self.note_loop_items(for_binding, elem_slot, setup.collection, chain.source);
        }
        self.lower_held_body(held, chain.source, false, Vec::new(), None, body, ensure_depth, setup.inc_block)?;
        self.loop_stack.pop();
        self.ensure_stack.truncate(ensure_depth);

        self.emit_iter_increment(setup.idx, setup.inc_block, setup.check_block);
        self.builder.switch_to_block(setup.exit_block);
        // The loop ran off its end or broke out: either way it reaches here,
        // and the cursor comes off the vector before anything else touches it.
        if let Some(depth) = setup.cursor_depth {
            self.emit_scope_cleanup(depth);
            self.ensure_stack.truncate(depth);
        }
        Ok(())
    }

    /// `v.take_all()`, the one loop source whose elements the loop owns.
    fn is_take_all_call(expr: &Expr) -> bool {
        matches!(&expr.kind, ExprKind::MethodCall { method, args, .. }
            if method == "take_all" && args.is_empty())
    }

    /// An `ensure` body, as the block it is (ctrl.ensure/EN1): what it binds
    /// stays in it, and an `ensure` inside it runs when the body ends.
    ///
    /// The body is lowered into a cleanup block that control only ever enters
    /// at a scope exit, so an inner `ensure` there is registered on the same
    /// stack as the frame's own and nothing popped it. It stayed on the stack
    /// for the rest of the function, and the exits of the frame ran its body
    /// where the variables it reads don't exist (#1915: a segfault in
    /// `rask_resource_is_consumed`).
    ///
    /// Shared with the hook thunk, which lowers the same body for a panic.
    pub(super) fn lower_ensure_body(
        &mut self,
        body: &[Stmt],
        catch_handler: &Option<(String, Vec<Stmt>)>,
    ) -> Result<(), LoweringError> {
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        let saved_strings = self.comptime_strings.clone();
        let depth = self.ensure_stack.len();
        let mut result = Ok(());
        self.in_ensure_body += 1;
        for s in body {
            self.last_stmt_value = None;
            result = self.lower_stmt(s);
            if result.is_err() {
                break;
            }
        }
        self.in_ensure_body -= 1;
        // The body's value is its last statement's: an expression's own, or
        // what a binding or an assignment stores, as the checker types `e`
        // from (`ensure_body_value`). Read before the body's scope closes,
        // while the names it bound are still in `locals`.
        let tail = match body.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(_)) => self.last_stmt_value.take(),
            Some(StmtKind::Let { name, .. } | StmtKind::Mut { name, .. }) => self
                .locals
                .get(name)
                .map(|(l, ty)| (MirOperand::Local(*l), ty.clone())),
            Some(StmtKind::Assign { op: None, .. }) => self.last_stmt_value.take(),
            _ => None,
        };
        if result.is_ok() {
            if let Some((param_name, handler_body)) = catch_handler {
                result = self.lower_ensure_catch_handler(tail, param_name, handler_body);
            }
        }
        if result.is_ok() && self.builder.current_block_unterminated() {
            self.emit_scope_cleanup(depth);
        }
        self.ensure_stack.truncate(depth);
        self.builder.close_scope();
        self.locals = saved_locals;
        self.comptime_strings = saved_strings;
        result
    }

    /// Route an error out of an `ensure` body into its `catch` handler.
    ///
    /// `tail` is the body's value: its last statement's, when that is an
    /// expression. Only a `T or E` there can send control to the handler. The
    /// last `Call` statement in the block used to stand in for it, which an
    /// interface call (a different statement kind) never was: the handler
    /// bound nothing and an `any I` cleanup failed to lower (#2859), or it
    /// branched on whatever call came before.
    ///
    /// Leaves the builder on the merge block, unterminated: the caller decides
    /// how a cleanup that ran to completion continues (the inline path splices
    /// a sentinel, the panic thunk returns).
    ///
    /// Shared by both so the handler's shape can't drift between the exit a
    /// normal return takes and the one a panic takes.
    pub(super) fn lower_ensure_catch_handler(
        &mut self,
        tail: Option<super::TypedOperand>,
        param_name: &str,
        handler_body: &[Stmt],
    ) -> Result<(), LoweringError> {
        let handler_block = self.builder.create_block();
        let done_block = self.builder.create_block();

        let Some((value, MirType::Result { ok, err })) = tail else {
            // Not a result, so nothing can fail and the handler never fires.
            if self.builder.current_block_unterminated() {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));
            }
            self.builder.switch_to_block(done_block);
            return Ok(());
        };
        let result_ty = MirType::Result { ok, err: err.clone() };
        let err_ty = *err;
        let call_dst = match value {
            MirOperand::Local(l) => l,
            other => {
                let l = self.builder.alloc_temp(result_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: l,
                    rvalue: MirRValue::Use(other),
                }));
                l
            }
        };

        // Result tag: 0 = ok, 1 = err.
        let tag = self.builder.alloc_temp(MirType::U8);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tag,
            rvalue: MirRValue::EnumTag { value: MirOperand::Local(call_dst) },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(tag),
            then_block: handler_block,
            else_block: done_block,
        }));

        // The handler binds the error payload.
        self.builder.switch_to_block(handler_block);
        let err_local = self.builder.alloc_local(param_name.to_string(), err_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: err_local,
            rvalue: self.payload_field(MirOperand::Local(call_dst), &result_ty, &err_ty),
        }));
        self.locals.insert(param_name.to_string(), (err_local, err_ty));
        for s in handler_body {
            self.lower_stmt(s)?;
        }
        if self.builder.current_block_unterminated() {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));
        }

        self.builder.switch_to_block(done_block);
        Ok(())
    }

}

/// A `mutate` param is passed by pointer only for aggregate types (structs,
/// enums, tuples, and other by-reference layouts). Reassigning such a param
/// stores bytes through the caller's pointer so the change is visible. Scalar
/// Copy types are passed by value — reassignment stays local (no writeback).
pub(crate) fn mutate_param_by_pointer(ty: &MirType) -> bool {
    // A link is one word, `Link<T>?` too — its `none` is the null address
    // rather than a tag — and `mutate` on one reassigns it. Treated as an
    // aggregate, the callee stored through the link itself and overwrote the
    // node it named (#1808). A field write through it (`h.next = c`) loads the
    // node's address from the caller's slot first (`node_through_mutate_link`).
    !matches!(
        ty,
        MirType::Void
            | MirType::Bool
            | MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
            | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
            | MirType::F32 | MirType::F64
            | MirType::Char
            | MirType::FuncPtr(_)
    ) && !ty.is_link_slot()
}

/// A one-word runtime handle: the local holds the handle, not the address of a
/// slot holding it.
///
/// That distinction is the whole of #1197. An aggregate's local *is* an
/// address, so a `mutate` callee storing through it writes the caller's bytes.
/// A container's local is the handle, so the same store landed on the vector's
/// own header — `data` overwritten, `len` left from the old vector, which is
/// why `xs.len()` still answered 1 after the whole thing was replaced.
pub(crate) fn is_runtime_handle(ty: &MirType) -> bool {
    matches!(ty, MirType::Ptr | MirType::RawPtr | MirType::Container(_) | MirType::Heap(_))
}

/// Does this `mutate` parameter need a pointer of its own?
///
/// Every scalar does, which is what #270 built. A container does too, and for
/// the same reason — its local is a value, not a place — with one exception.
///
/// The receiver of a native method is the exception. Its C function takes the
/// handle: hand `Vec.push(mutate self, …)` a pointer to a handle and the
/// runtime reads the pointer as the vector. A receiver with a Rask body is an
/// ordinary variable the caller lends: given the handle itself, `self = …`
/// stored the new vector over the old one's header and freed it while the
/// caller still held it (#2508).
pub(crate) fn mutate_param_needs_own_pointer(native_receiver: bool, ty: &MirType) -> bool {
    !mutate_param_by_pointer(ty) || (!native_receiver && is_runtime_handle(ty))
}

/// Do two expressions name the same place — the same binding and the same
/// field path?
impl MirLowerer<'_> {
    /// `target = if cond { … tail } else { … tail }`, or a `match`, as the same
    /// expression whose arms each end in an assignment of their own tail, or
    /// `None` when the value isn't that shape.
    ///
    /// An arm that doesn't name the target builds its value from nothing the
    /// slot holds, so its write is an ordinary one that releases the old value.
    /// One that does (`c = Wrap(inner: c)`) keeps the statement's own id, so it
    /// is still read as built from the old value.
    fn assign_into_arms(stmt: &Stmt, target: &Expr, value: &Expr) -> Option<Expr> {
        let ExprKind::Ident(name) = &target.kind else { return None };
        // Only a value that reads the slot it writes: the others have no
        // join with the old value to untangle.
        let mut reads_target = false;
        rask_ast::visit::walk_expr(value, &mut |e| {
            if matches!(&e.kind, ExprKind::Ident(n) if n == name) {
                reads_target = true;
            }
        });
        if !reads_target {
            return None;
        }
        // The arm's own statements, then the write of its tail. A bare
        // expression body is a tail with no statements before it.
        let arm = |branch: &Expr| -> Option<Expr> {
            let (init, tail, span): (Vec<Stmt>, &Expr, _) = match &branch.kind {
                ExprKind::Block(stmts) => {
                    let (last, init) = stmts.split_last()?;
                    let StmtKind::Expr(tail) = &last.kind else { return None };
                    (init.to_vec(), tail, last.span)
                }
                _ => (Vec::new(), branch, branch.span),
            };
            let mut mentions = false;
            rask_ast::visit::walk_expr(tail, &mut |e| {
                if matches!(&e.kind, ExprKind::Ident(n) if n == name) {
                    mentions = true;
                }
            });
            let id = if mentions { stmt.id } else { rask_ast::NodeId::DUMMY };
            let mut out = init;
            out.push(Stmt {
                id,
                kind: StmtKind::Assign { target: target.clone(), value: tail.clone(), op: None },
                span,
            });
            Some(Expr { id: branch.id, span: branch.span, kind: ExprKind::Block(out) })
        };
        let kind = match &value.kind {
            ExprKind::If { cond, then_branch, else_branch: Some(else_branch) } => {
                ExprKind::If {
                    cond: cond.clone(),
                    then_branch: Box::new(arm(then_branch)?),
                    else_branch: Some(Box::new(arm(else_branch)?)),
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                let mut split = Vec::with_capacity(arms.len());
                for a in arms {
                    split.push(rask_ast::expr::MatchArm {
                        pattern: a.pattern.clone(),
                        guard: a.guard.clone(),
                        body: Box::new(arm(&a.body)?),
                    });
                }
                ExprKind::Match { scrutinee: scrutinee.clone(), arms: split }
            }
            _ => return None,
        };
        Some(Expr { id: value.id, span: value.span, kind })
    }
}

fn same_place(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Ident(x), ExprKind::Ident(y)) => x == y,
        (ExprKind::Field { object: oa, field: fa, .. }, ExprKind::Field { object: ob, field: fb, .. }) => {
            fa == fb && same_place(oa, ob)
        }
        _ => false,
    }
}

/// The container an element being written into lives in: `v` in
/// `v[i].at = b`. A link stored anywhere inside the element is recorded
/// Where a `for mutate` element sits: its address, and the container that
/// owns it when that is a vector.
pub(crate) struct Placed {
    pub(crate) addr: crate::LocalId,
    pub(crate) holder: Option<ElementHolder>,
}

/// against it (`emit_link_store`).
#[derive(Clone)]
pub(crate) struct ElementHolder {
    pub(crate) coll: MirOperand,
    pub(crate) map: bool,
    /// The element's address in the container's storage.
    pub(crate) slot: crate::LocalId,
}

impl ElementHolder {
    /// The runtime calls that lend this element and release the loan.
    pub(crate) fn loan_syms(&self) -> (&'static str, &'static str) {
        if self.map {
            ("rask_map_lend_value", "rask_map_release_elem")
        } else {
            ("rask_vec_lend_elem", "rask_vec_release_elem")
        }
    }
}
