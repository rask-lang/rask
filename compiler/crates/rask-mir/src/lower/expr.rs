// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Expression lowering.

use crate::call_abi::CallAbi;
use crate::FieldAccess;
use super::{
    binop_result_type, is_comparison, is_widening_arithmetic, lower_binop,
    lower_unaryop, operator_method_to_binop, operator_method_to_unaryop, LoopContext, TailRead,
    LoweringError, MirLowerer, TypedOperand,
};
use crate::{
    operand::MirConst, LocalId, types::{EnumLayoutId, StructLayoutId}, FunctionRef, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator,
    MirTerminatorKind, MirType,
};
use rask_ast::expr::WITH_ALIAS_PANIC;
use rask_ast::ty::TypeExpr;

/// An element a `with` binding was bound to: where it was looked up and the
/// slot the lookup found.
#[derive(Clone)]
pub(super) struct PlacedElement {
    collection: MirOperand,
    at: MirOperand,
    /// Compare the slots themselves to find two names for one element (a
    /// Map value or a fixed-array element), instead of the collection and
    /// index (a Vec element).
    by_slot: bool,
    slot: LocalId,
    /// The element's type. Two slots of one type are one element when they
    /// sit at one address; slots of different types overlap when one's bytes
    /// lie inside the other's (`arr[1]` and `arr[1].bs[0]`).
    elem: MirType,
    /// The name the block binds it to.
    name: String,
    /// The variable the source starts from: `o` for `o.bs[0]`. A slot
    /// reached through an open binding is a part of that binding's element,
    /// not a second name for it.
    via: Option<String>,
}

impl PlacedElement {
    /// The variable `source` starts from: `arr` for `arr[1].bs[0]`.
    fn root_name(source: &Expr) -> Option<String> {
        match &source.kind {
            ExprKind::Index { object, .. } | ExprKind::Field { object, .. } => Self::root_name(object),
            _ => source.name().map(str::to_string),
        }
    }
}
use rask_types::Type;
use rask_ast::{
    expr::{BinOp, CallArg, ConvertKind, Expr, ExprKind, FieldInit, Pattern, PatternKind, UnaryOp, WithBinding},
    stmt::{Stmt, StmtKind},
    token::{FloatSuffix, IntSuffix},
    Span,
};

/// The longest `[x; n]` written out as one store per element. Longer ones
/// fill in a loop: straight-line stores beat a loop's branch for a handful of
/// elements, and past that they only grow the function.
const REPEAT_UNROLLED_UP_TO: u32 = 16;

/// What a passed `emit_is_test` leaves for binding: for a flat `T? or E`
/// leaf, the inner `T?` the payload binds out of, with `T`.
pub(super) struct PatternTest {
    pub(super) flat_payload: Option<(crate::LocalId, MirType)>,
}

/// Detect comparison patterns in assert conditions for smart failure messages.
///
/// Returns `Some((left_expr, right_expr, op_str))` if the condition is a
/// desugared comparison. After desugar: `a == b` → `a.eq(b)`,
/// `a != b` → `!(a.eq(b))`, `a < b` → `a.lt(b)`, etc.
///
/// Which fail helper the operands need is the caller's decision, made from the
/// lowered types. This used to answer "is it a string?" here from the source
/// shape — true only when one side was written as a literal — so `assert a == b`
/// on two string variables took the i64 helper and printed the two `RaskStr`
/// slot addresses (#897).
/// Which operand-carrying fail helper a comparison needs, and the width its
/// operands have to be widened to.
///
/// `assert` and `check` ask the same question and differ only in what happens
/// after the answer, so they pick the helper the same way. Every branch here is
/// a bug someone already paid for — #897 (two string variables reached the i64
/// helper and reported their slot addresses), #834 (an optional operand
/// reinterpreted as a number), #762 (128-bit values narrowed to the wrong
/// digits), #332 (an f32 or char reaching the f64/i64 helper at its own width,
/// which Cranelift rejects outright). `check` used to skip all of it and report
/// the bare words "check failed"; giving it a second copy would have been a
/// second place to relearn them.
enum CmpFailHelper {
    /// Not a scalar: a Vec, a struct, an optional, a tuple, `bytes`. The typed
    /// helpers take raw scalars, so each side is rendered to text in `{:debug}`
    /// form first and the runtime prints the two strings. That is the renderer
    /// `{x:debug}` uses and the interpreter's `debug_format` is its reference,
    /// so a failed `assert v == w` reads the same on both backends.
    Debug,
    /// Helper suffix, plus the width both operands are widened to.
    Typed(&'static str, MirType),
}

/// `text` says either operand is a `string`: the checker's answer, since a
/// buffer alone doesn't say whether its bytes are text.
fn classify_cmp_fail(left_ty: &MirType, right_ty: &MirType, text: bool) -> CmpFailHelper {
    // Keyed off the lowered types, not the source shape: guessing from the
    // source meant only a written literal counted as a string (#897).
    //
    // An optional against a scalar (`f == 2.5` with `f: f64?`) is a slot with a
    // present flag beside the payload, so no scalar helper can take that side.
    // Checked ahead of `text` too: the checker calls `s? == "a"` text, and the
    // string helper reads the optional as a string.
    if matches!(left_ty, MirType::Option(_)) || matches!(right_ty, MirType::Option(_)) {
        return CmpFailHelper::Debug;
    }
    if text {
        // Strings pass by reference; nothing to widen, and the width is unused.
        return CmpFailHelper::Typed("str", MirType::Buffer);
    }
    // Anything that isn't one number in a register is passed by address (a
    // struct, a tuple, `bytes`) or as a container handle (a Vec, a Map). The
    // `i64` helper would print that address:
    //
    //   assertion failed: 140737253693408 == 140737253693424
    //
    // The comparison itself is right; there is just no scalar to report, so
    // the operands are rendered the way `{:debug}` renders them.
    if !is_machine_scalar(left_ty) || !is_machine_scalar(right_ty) {
        return CmpFailHelper::Debug;
    }
    // Both sides f32 keeps the operands at that width. The shortest decimal that
    // reads back as the same value depends on the width you check against, so an
    // f32 widened to double reports 1.100000023841858 for 1.1 — a number no
    // `println` of the same value would ever print.
    if matches!(left_ty, MirType::F32) && matches!(right_ty, MirType::F32) {
        return CmpFailHelper::Typed("f32", MirType::F32);
    }
    if matches!(left_ty, MirType::F32 | MirType::F64)
        || matches!(right_ty, MirType::F32 | MirType::F64)
    {
        return CmpFailHelper::Typed("f64", MirType::F64);
    }
    if matches!(left_ty, MirType::Char) && matches!(right_ty, MirType::Char) {
        return CmpFailHelper::Typed("char", MirType::I64);
    }
    // `true`/`false`, not `1`/`0`. Bool fell through to the integer helper, so
    // `assert a == b` on two bools reported `1 == 0` compiled and
    // `true == false` interpreted — the two backends disagreeing on the one
    // type where the representation and the value read differently.
    if matches!(left_ty, MirType::Bool) && matches!(right_ty, MirType::Bool) {
        return CmpFailHelper::Typed("bool", MirType::I64);
    }
    if matches!(left_ty, MirType::U128) || matches!(right_ty, MirType::U128) {
        return CmpFailHelper::Typed("u128", MirType::U128);
    }
    if matches!(left_ty, MirType::I128) || matches!(right_ty, MirType::I128) {
        return CmpFailHelper::Typed("i128", MirType::I128);
    }
    CmpFailHelper::Typed("i64", MirType::I64)
}

/// How a newtype renders under `{:debug}` (`debug_newtype`).
enum NewtypeDebug {
    /// Its own `debug`'s answer.
    Own(MirOperand),
    /// What it wraps, rendered in its place.
    Wraps(rask_types::Type),
}

/// The `links` a `{:debug}` rendering starts from: none followed yet.
pub(super) fn no_links() -> MirOperand {
    MirOperand::Constant(MirConst::Int(0))
}

/// A value that is one number in a register, which the `i64` helper reads as
/// what it is. Everything else keeps its meaning in memory it points at.
fn is_machine_scalar(ty: &MirType) -> bool {
    ty.is_int_like()
        || matches!(
            ty,
            MirType::Bool
                | MirType::Char
                | MirType::F32
                | MirType::F64
                | MirType::RawPtr
                | MirType::FuncPtr(_)
        )
}

/// Could evaluating this twice do something the second run would notice?
///
/// Only used to decide whether an assert operand needs parking in a temp, so it
/// leans the safe way: anything not obviously a read of something already there
/// counts as work. Reads stay as they were written, which matters — lowering
/// special-cases whole shapes like `x == none`, and swapping a side for a
/// temporary would step past them.
fn expr_may_do_work(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(_)
        | ExprKind::Int(..)
        | ExprKind::Float(..)
        | ExprKind::String(_)
        | ExprKind::Bytes(_)
        | ExprKind::Bool(_)
        | ExprKind::Char(_)
        | ExprKind::None => false,
        ExprKind::Field { object, .. } => expr_may_do_work(object),
        ExprKind::Index { object, index } => expr_may_do_work(object) || expr_may_do_work(index),
        ExprKind::Unary { operand, .. } => expr_may_do_work(operand),
        _ => true,
    }
}

/// Rebuild `a.eq(b)` (or `!a.eq(b)`) with the two sides swapped for expressions
/// that just read an already-computed value. The node ids are carried over, so
/// method dispatch still sees the same checker types it would have.
fn rebuild_assert_condition(condition: &Expr, left: Expr, right: Expr) -> Expr {
    let rebuild_call = |call: &Expr, left: Expr, right: Expr| -> Expr {
        let ExprKind::MethodCall { method, args, type_args, .. } = &call.kind else {
            return call.clone();
        };
        let mut args = args.clone();
        args[0].expr = right;
        Expr {
            id: call.id,
            span: call.span,
            kind: ExprKind::MethodCall {
                object: Box::new(left),
                method: method.clone(),
                args,
                type_args: type_args.clone(), method_span: rask_ast::Span::new(0, 0)
            },
        }
    };
    match &condition.kind {
        ExprKind::Unary { op: UnaryOp::Not, operand } => Expr {
            id: condition.id,
            span: condition.span,
            kind: ExprKind::Unary {
                op: UnaryOp::Not,
                operand: Box::new(rebuild_call(operand, left, right)),
            },
        },
        _ => rebuild_call(condition, left, right),
    }
}

/// Extract pattern name from an `is` pattern in an assert condition.
/// Returns the pattern name as a string for the failure message.
fn extract_assert_is_pattern(condition: &Expr) -> Option<String> {
    use rask_ast::expr::PatternKind;
    match &condition.kind {
        ExprKind::IsPattern { pattern, .. } => {
            let name = match &pattern.kind {
                PatternKind::Constructor { name, .. } => name.clone(),
                PatternKind::Ident(n) => n.clone(),
                _ => return None,
            };
            Some(name)
        }
        _ => None,
    }
}

/// An annotation attachment's value as a MIR constant
/// (type.annotations/AN1, AN6). The declared type decides how the value reads —
/// `3` is an integer for `weight: i64` and a float for `scale: f64` — so this
/// takes the declaration's answer rather than guessing from the literal.
fn annotation_const(value: &rask_ast::attr::AttrValue, ty: &MirType) -> Option<MirConst> {
    use rask_ast::expr::Literal;
    match (value.literal()?, ty) {
        (Literal::Bool(b), MirType::Bool) => Some(MirConst::Bool(b)),
        (Literal::Float(f), MirType::F32 | MirType::F64) => Some(MirConst::Float(f)),
        (Literal::Int(n), MirType::F32 | MirType::F64) => Some(MirConst::Float(n as f64)),
        (Literal::Str(s), MirType::Buffer) => Some(MirConst::String(s)),
        (Literal::Int(n), _) if ty.is_int_like() => i64::try_from(n).ok().map(MirConst::Int),
        _ => None,
    }
}

/// A numeric type's associated constant (type.primitives/NT1) as a MIR
/// constant. u64::MAX rides in an i64 constant as its two's-complement bit
/// pattern; the width in the type is what tells codegen to read it unsigned.
pub(super) fn primitive_type_constant(type_name: &str, field: &str, target: rask_ast::Target) -> Option<TypedOperand> {
    use rask_ast::expr::Literal;
    let ty = match type_name {
        "i8" => MirType::I8,
        "i16" => MirType::I16,
        "i32" => MirType::I32,
        "i64" => MirType::I64,
        "i128" => MirType::I128,
        "isize" => MirType::isize_ty(target),
        "u8" => MirType::U8,
        "u16" => MirType::U16,
        "u32" => MirType::U32,
        "u64" => MirType::U64,
        "u128" => MirType::U128,
        "usize" => MirType::usize_ty(target),
        "f32" => MirType::F32,
        "f64" => MirType::F64,
        _ => return None,
    };
    let value = match target.numeric_constant(type_name, field)? {
        Literal::Float(f) => MirConst::Float(f),
        Literal::Int(n) if matches!(ty, MirType::I128 | MirType::U128) => MirConst::Int128(n),
        Literal::Int(n) => MirConst::Int(n as i64),
        _ => return None,
    };
    Some((MirOperand::Constant(value), ty))
}


impl<'a> MirLowerer<'a> {
    /// A scalar whose layout is known here and now. Deliberately not `Ptr` or
    /// any aggregate: `Ptr` is what an unsubstituted generic parameter looks like
    /// by the time it reaches MIR, and taking it for a real layout gave a
    /// monomorphized tuple a slot shaped for neither instantiation.
    ///
    /// Floats are in the set even though float widening isn't implicit yet. The
    /// restriction that mattered was always the `Ptr` exclusion; keying it to
    /// integers was incidental, and left `(f64, f32)` primed to reproduce the
    /// tuple-literal layout bug the moment #624 makes `f32` → `f64` implicit —
    /// 4-and-8 element offsets against a declared 0-and-8 shape, which reads
    /// back as a plausible wrong number rather than a crash (#660).
    /// Whether an array element of this type lives *inline* in its slot.
    ///
    /// By-value aggregates do: the slots are `i * size` apart and the reader
    /// takes the slot address. A `string` doesn't — an array of strings holds
    /// pointers, and the read path depends on that (#414). Scalars need no size
    /// on the store either way.
    fn is_sized_scalar(ty: &MirType) -> bool {
        matches!(
            ty,
            MirType::I8
                | MirType::I16
                | MirType::I32
                | MirType::I64
                | MirType::U8
                | MirType::U16
                | MirType::U32
                | MirType::U64
                | MirType::F32
                | MirType::F64
                | MirType::Bool
                | MirType::Char
        )
    }

    /// A declared return type, unless the declaration is a stdlib stub saying `T`.
    ///
    /// The signatures are seeded from the stub metadata, and a `-> T` was baked into
    /// it as `i64` — so the signature lookup answered with a width the stub
    /// never knew, in front of everything that could have done better. That is
    /// what each per-call-site arm in this file was reaching around. Refusing
    /// the entry here lets the chain fall through to the checker instead
    /// (#1020).
    fn sig_ret_ty(&self, callee: &crate::Callee) -> Option<MirType> {
        let stub_says_t = callee
            .native()
            .and_then(rask_stdlib::mir_metadata::lookup)
            .is_some_and(|m| m.ret_category.names_a_type_param());
        if stub_says_t {
            return None;
        }
        self.signature(callee).map(|s| s.ret_ty.clone())
    }

    /// The type of a call's result: the declared return, else what
    /// `call_ret_ty` finds.
    ///
    /// A rack's node type is a type argument, and a signature written
    /// `-> Rack<T>` can't name it, so the declared return says "a rack" without
    /// saying of what. The checker's type for the call has `T` filled in.
    /// Taken from the signature, `mut r = Rack.new<Node>()` made `r` a rack of
    /// unknown nodes: `for n in r` had no element type (#2871), and a
    /// `r.clear()` killed every link in the function, ones into other racks
    /// included, since it couldn't say which rack's nodes went.
    fn call_result_ty(&self, callee: &crate::Callee, node: rask_ast::NodeId) -> MirType {
        let ty = self.sig_ret_ty(callee).unwrap_or_else(|| self.call_ret_ty(callee, node));
        if ty != MirType::Container(crate::types::ContainerKind::Rack(None)) {
            return ty;
        }
        match self.ctx.lookup_node_type(node) {
            Some(checked @ MirType::Container(crate::types::ContainerKind::Rack(Some(_)))) => checked,
            _ => ty,
        }
    }

    /// The return type of a call once the declared signatures have had their
    /// say — the stdlib's stub metadata, then the checker's own type for the
    /// call expression.
    ///
    /// The checker comes after the stubs because a declared return beats an
    /// inference variable. But it has to be asked at all, and it wasn't: a
    /// method no stub declares ran off the end of the chain into a bare `i64`.
    /// `s.clone()` is exactly that method. Nothing declares `string_clone`, so
    /// the destination was an 8-byte slot, the 16-byte string was half-copied
    /// with no `rc_inc`, and `println` printed the address as a number (#1020).
    ///
    /// When nobody knows, that is a lowering failure naming the site rather
    /// than a slot sized by hope.
    fn call_ret_ty(&self, callee: &crate::Callee, node: rask_ast::NodeId) -> MirType {
        callee
            .native()
            .and_then(|name| super::stdlib_return_mir_type_known(name, Some(self.ctx)))
            .or_else(|| self.ctx.lookup_node_type(node))
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:call-return"))
    }

    /// Whether the call's receiver type declares `method` with a body: one
    /// somebody wrote, or one the checker derived and wrote (`eq`, `hash`,
    /// `clone`). A `Structural` method has no body, and the call is answered
    /// in place.
    ///
    /// Asked of this instance: a method written in `extend Gx<i64>` is filed
    /// under a name of its own (`clone__i64`) and is `Gx<i64>`'s alone.
    /// Matched by plain name across the declaration, `g.clone()` on a
    /// `Gx<i64>` missed that body and copied the fields (#2464).
    ///
    /// The checker's own answer comes first: it records the body it resolved
    /// the call to. The lookup by type can't answer for a receiver that still
    /// names a type parameter, as in the stand-in that checks a generic body
    /// once (`reflect` takes only concrete types). Asked there, `self.s.clone()`
    /// on a `Slot<T>` read as having no `clone`, was copied in place, and the
    /// copy was refused as sharing `self.s` (#2971).
    fn receiver_declares_method(&self, call: rask_ast::NodeId, method: &str) -> bool {
        let Some(target) = self.ctx.call_targets.get(&call) else { return false };
        let rask_check::Callee::Method { recv, body, .. } = &*target else { return false };
        if body.is_some() {
            return true;
        }
        target.recv_type_id().is_some()
            && rask_check::reflect::instance_method(self.ctx.type_defs, recv, method)
                .is_some_and(|m| m.origin.has_body())
    }

    /// Is this receiver a Copy scalar — a number, a bool, a char?
    ///
    /// Asked of the checker rather than of MIR, because MIR types a channel's
    /// `Sender<T>` and several other runtime handles as `I64`, and `.clone()`
    /// on one of those is a reference count rather than nothing.
    ///
    /// `false` for a receiver whose type isn't recorded: that answer keeps the
    /// call, which is what happened before this question was asked at all.
    fn receiver_is_copy_scalar(&self, object: &Expr) -> bool {
        use rask_types::Type;
        // A newtype that writes no `clone` clones as what it wraps: `T` bound
        // to `type Id = i64` is an `i64` here.
        let ty = self.ctx.lookup_raw_type(object.id).map(|t| self.ctx.type_defs.clone_as(&t));
        matches!(
            ty.as_ref(),
            Some(
                Type::Bool
                    | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                    | Type::F32 | Type::F64
                    | Type::Char
            )
        )
    }

    /// Is this receiver a handle that owns nothing (`Link<T>`, or `Link<T>?`)?
    /// Its clone is the same word: the rack owns the node. A handle that
    /// releases what it holds has no structural `clone` to reach here, and one
    /// that counts (`Sender`) declares its own.
    fn receiver_is_unowned_handle(&self, object: &Expr) -> bool {
        use rask_types::Type;
        let Some(ty) = self.ctx.lookup_raw_type(object.id) else { return false };
        let ty = ty.as_option().unwrap_or(&ty);
        let (Type::Named(id) | Type::Generic { base: id, .. }) = ty else { return false };
        self.ctx
            .type_defs
            .get(*id)
            .and_then(|def| def.runtime_handle())
            .is_some_and(|h| h.release.is_none())
    }

    /// Does this Vec receiver hold string elements? Drives the dispatch choice
    /// for the runtime entry points that need a real string compare.
    fn vec_elem_is_buffer(&self, object: &Expr) -> bool {
        self.collection_elem_of_expr(object)
            .map_or(false, |ty| matches!(ty, MirType::Buffer))
    }

    /// How the runtime's sorts hand a comparator two elements of this type,
    /// as the `RASK_SORT_PASS_*` value `rask_vec_sort_by` takes.
    ///
    /// An aggregate or a string is passed by address in generated code,
    /// whatever its size, so the runtime can't tell from the slot width:
    /// guessing "wider than a word" handed an eight-byte struct's field over as
    /// if it were its address, and sorting a `Vec` of `struct { n: i64 }`
    /// segfaulted. A 128-bit integer is a value in two words, and passing it as
    /// one gave `|a, b| a.compare(b)` half of each element (#1408).
    pub(super) fn sort_pass(ty: &MirType) -> MirOperand {
        use rask_mono::runtime_abi::{
            RASK_SORT_PASS_ADDRESS as ADDRESS, RASK_SORT_PASS_F32, RASK_SORT_PASS_F64,
            RASK_SORT_PASS_WIDE as WIDE, RASK_SORT_PASS_WORD as WORD,
        };
        let pass = match ty {
            MirType::Buffer
            | MirType::Struct(_)
            | MirType::Enum(_)
            | MirType::Array { .. }
            | MirType::Tuple(_)
            | MirType::Option(_)
            | MirType::Result { .. }
            | MirType::Union(_)
            | MirType::SimdVector { .. }
            | MirType::InterfaceObject { .. } => ADDRESS,
            MirType::I128 | MirType::U128 => WIDE,
            // A float travels in a float register, so the runtime has to call
            // the comparator through a float signature.
            MirType::F64 => RASK_SORT_PASS_F64,
            MirType::F32 => RASK_SORT_PASS_F32,
            _ => WORD,
        };
        MirOperand::Constant(MirConst::Int(pass))
    }

    /// `Vec_sort_by`'s last argument: how the comparator takes this Vec's
    /// elements.
    fn sort_pass_arg(&self, object: &Expr) -> MirOperand {
        let elem = self.collection_elem_of_expr(object)
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:sort_by_elem"));
        Self::sort_pass(&elem)
    }

    /// The `compare` function for this Vec's element type, when it has one.
    ///
    /// `sort()` is `T: Comparable` (std.collections/SO3), so an element type
    /// that defines or derives `compare` has to be sorted by it. Only
    /// aggregates ask this question — a scalar or a string is sorted by the
    /// type-specific runtime comparator, which is the same order its `compare`
    /// would give and cheaper to reach.
    fn vec_elem_compare_fn(&self, object: &Expr) -> Option<crate::Callee> {
        let elem = self.collection_elem_of_expr(object)?;
        if !matches!(elem, MirType::Struct(_) | MirType::Enum(_)) {
            // A newtype over a string or a number sorts by its own `compare`.
            return self.vec_elem_checked(object).and_then(|t| self.own_method(&t, "compare"));
        }
        // The checked element type names the instance (`Bx<string>`); a
        // generic layout's key may still read `Bx<T>`.
        let recv = match self.vec_elem_checked(object) {
            Some(t) => t,
            None => self.ctx.declared_type(&elem)?,
        };
        let callee = self.ctx.method_on(&recv, "compare")?;
        self.signature(&callee).is_some().then_some(callee)
    }

    /// The checked element type of a `Vec<T>` expression.
    fn vec_elem_checked(&self, object: &Expr) -> Option<Type> {
        match self.checked_type_of(object) {
            Some(Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. }) => match args.first() {
                Some(rask_types::GenericArg::Type(t)) => Some((**t).clone()),
                None => None,
            },
            _ => None,
        }
    }

    /// `ty`'s own `name` method, when its declaration writes one: a newtype
    /// over a string or a number with its own `compare` or `eq`, not the
    /// one it would answer as the value it wraps.
    pub(super) fn own_method(&self, ty: &Type, name: &str) -> Option<crate::Callee> {
        rask_check::reflect::instance_method(self.ctx.type_defs, ty, name).filter(|m| m.origin.has_body())?;
        let callee = self.ctx.method_on(ty, name)?;
        self.signature(&callee).is_some().then_some(callee)
    }


    /// Wrap a plain value for a struct field declared `T?` or `T or E`.
    /// Returns the operand unchanged when no wrapping is needed — the field
    /// isn't a sum type, the value already has the sum shape, or the option
    /// uses a niche (a `Handle?` is a sentinel, not a tag plus payload).
    ///
    /// The layers themselves come from `coerce_into_wrapper`, shared with
    /// `return` and the annotated bindings. Only the niche `Handle?` is special
    /// here: a bare `none` at that field has to become the sentinel, because the
    /// generic `none` lowering builds a tagged option and storing that into the
    /// field left a tag where the handle belongs (#438).
    pub(super) fn wrap_sum_field_value(
        &mut self,
        field_ty: Option<&MirType>,
        field_niche: Option<i64>,
        val_ty: &MirType,
        val: MirOperand,
    ) -> MirOperand {
        let Some(field_ty) = field_ty else { return val };
        // The declared type is the better witness — it says which niche this is
        // even when `T` has no layout to hang a `Link` on — but the lowered type
        // still answers for the fields no declaration reached.
        let niche = field_niche.or_else(|| crate::lower::mir_niche_none(field_ty));
        if let Some(sentinel) = niche {
            // A source already carrying `Option(Handle)` is already
            // niche-encoded — the same sentinel scheme the field uses — so its
            // operand IS the value to store, real handle or sentinel alike.
            // Only a `none` that slipped through the generic tagged-Option
            // path (its inner type isn't Handle, so the niche check missed it
            // before this field's type was known) needs converting to the
            // sentinel here; storing a real `Handle?` value used to be
            // overwritten by this same branch and silently became `none` (#733).
            if matches!(val_ty, MirType::Option(inner) if !inner.is_niche_payload()) {
                return MirOperand::Constant(MirConst::Int(sentinel));
            }
            return val;
        }
        self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::StructField,
            val, val_ty, field_ty,
        )
    }

    /// A collection literal's element, wrapped into the slot it fills.
    ///
    /// Same job `wrap_sum_field_value` does for a struct field — a `T` going
    /// into a `T?` slot acquires the tag — with the niche `Handle<T>?` carved out
    /// the same way, because there the handle *is* the value.
    /// A scalar operand at a slot of another word-sized scalar type, moved
    /// through an Assign so it is widened (or zero-extended, #326) once
    /// before it is stored.
    fn widen_scalar_into(&mut self, op: MirOperand, target_ty: &MirType) -> MirOperand {
        let src_ty = match &op {
            MirOperand::Local(id) => self.builder.local_type(*id),
            MirOperand::Constant(_) => None,
        };
        let coerces = src_ty.as_ref().is_some_and(|s| {
            s != target_ty
                && rask_layout::size_of(s, self.ctx.target()) <= 8
                && rask_layout::size_of(target_ty, self.ctx.target()) <= 8
        });
        if !coerces {
            return op;
        }
        let widened = self.builder.alloc_temp(target_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: widened, rvalue: MirRValue::Use(op) }));
        MirOperand::Local(widened)
    }

    pub(super) fn wrap_collection_element(
        &mut self,
        elem_ty: &MirType,
        val_ty: &MirType,
        val: MirOperand,
    ) -> MirOperand {
        if let Some(sentinel) = crate::lower::mir_niche_none(elem_ty) {
            // Same carve-out, plus the `none` case: a bare `none` whose type
            // the checker never settled lowers as a tagged option, and a niche
            // slot wants that type's sentinel word instead of its address.
            if matches!(val_ty, MirType::Option(inner) if !inner.is_niche_payload()) {
                return MirOperand::Constant(MirConst::Int(sentinel));
            }
            return val;
        }
        self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::CollectionElement,
            val, val_ty, elem_ty,
        )
    }

    /// Lower an absent optional. `none` and `None` are the same value written
    /// two ways, and both land here.
    ///
    /// A `Handle?` is a niche — the sentinel *is* the none, with no tag beside
    /// it. The checker's type is the primary signal for that, but at a bare
    /// `none` it's usually still unresolved, so the lowered type gets a look
    /// too; without the second check this built a tagged option for a slotless
    /// niche and stored its tag through a null address (#438).
    fn lower_none(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let option_ty = self.lookup_expr_type(expr)
            .filter(|t| matches!(t, MirType::Option(_)))
            .unwrap_or_else(|| MirType::Option(Box::new(MirType::I64)));
        if let Some(sentinel) = self.option_niche(expr, &option_ty) {
            // The type this operand carries has to be the one `type_to_mir`
            // would give, or the next coercion sees a layer missing and wraps
            // the sentinel: `v.push(none)` into a `Vec<Link<T>?>` built
            // `Some(0)` in a 16-byte slot instead of writing the one word.
            //
            return Ok((MirOperand::Constant(MirConst::Int(sentinel)), option_ty.clone()));
        }
        let result_local = self.fresh_aggregate(option_ty.clone());
        self.store_wrapper_tag(result_local, &option_ty, rask_mono::runtime_abi::RASK_TAG_ABSENT);
        self.builder.note_empty(result_local);
        Ok((MirOperand::Local(result_local), option_ty))
    }

    /// Emit the operand-carrying failure call for a comparison, into the block
    /// that is already current.
    ///
    /// `prefix` is `"assert_fail"` or `"check_fail"` — the runtime pairs one
    /// message formatter with both, so the only difference downstream is
    /// whether the call unwinds or records.
    fn emit_cmp_fail_call(
        &mut self,
        (left_expr, left_op, left_ty): (&Expr, MirOperand, &MirType),
        (right_expr, right_op, right_ty): (&Expr, MirOperand, &MirType),
        op_str: &str,
        prefix: &str,
    ) -> Result<(), LoweringError> {
        let op_const = MirOperand::Constant(MirConst::String(op_str.to_string()));
        let text = [left_expr, right_expr]
            .iter()
            .any(|e| self.ctx.node_is_text(e.id));
        match classify_cmp_fail(left_ty, right_ty, text) {
            CmpFailHelper::Debug => {
                let left_decl = self.ctx.node_types.get(&left_expr.id).map(std::borrow::Cow::into_owned);
                let right_decl = self.ctx.node_types.get(&right_expr.id).map(std::borrow::Cow::into_owned);
                let left_text = self.debug_render_value(&left_op, left_ty, left_decl.as_ref(), &no_links())?;
                let right_text = self.debug_render_value(&right_op, right_ty, right_decl.as_ref(), &no_links())?;
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading(format!("{}_cmp_debug", prefix)),
                    args: vec![left_text, right_text, op_const],
                }));
            }
            CmpFailHelper::Typed(suffix, want) => {
                // Each helper has one fixed signature, so a narrower operand has
                // to be widened to it (#332). Strings pass by reference and are
                // left alone.
                let (left_op, right_op) = if suffix == "str" {
                    (left_op, right_op)
                } else {
                    (
                        self.widen_for_assert_helper(left_op, left_ty, &want),
                        self.widen_for_assert_helper(right_op, right_ty, &want),
                    )
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading(format!("{}_cmp_{}", prefix, suffix)),
                    args: vec![left_op, right_op, op_const],
                }));
            }
        }
        Ok(())
    }

    /// Park an assert operand in a named local and hand back an expression that
    /// reads it. Keeps the original node id so the comparison built around it
    /// still resolves to the same type. A plain ident needs no parking — it's
    /// already a name, and re-reading it costs nothing.
    fn bind_assert_operand(&mut self, src: &Expr, op: &MirOperand, ty: &MirType) -> Expr {
        if !expr_may_do_work(src) {
            return src.clone();
        }
        let name = format!("__assert_operand_{}", self.closure_counter);
        self.closure_counter += 1;
        let local = match op {
            MirOperand::Local(id) => *id,
            other => {
                let local = self.builder.alloc_local(name.clone(), ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: local,
                    rvalue: MirRValue::Use(other.clone()),
                }));
                local
            }
        };
        self.locals.insert(name.clone(), (local, ty.clone()));
        Expr { id: src.id, span: src.span, kind: ExprKind::Ident(name) }
    }

    /// Widen a scalar operand to the width an assert-failure helper takes.
    /// Aggregates and strings pass through — they reach the helper as pointers,
    /// which is what it already expects.
    fn widen_for_assert_helper(
        &mut self,
        op: MirOperand,
        from: &MirType,
        want: &MirType,
    ) -> MirOperand {
        let needs_widening = match want {
            MirType::F64 => matches!(from, MirType::F32),
            MirType::I64 => matches!(from,
                MirType::I8 | MirType::I16 | MirType::I32
                | MirType::U8 | MirType::U16 | MirType::U32
                | MirType::Bool | MirType::Char),
            _ => false,
        };
        if !needs_widening {
            return op;
        }
        let dst = self.builder.alloc_temp(want.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Cast { value: op, target_ty: want.clone() },
        }));
        MirOperand::Local(dst)
    }

    /// `x.to_int()` on a float and `n.to_float()` on an integer — a single
    /// convert instruction, not a runtime call. Dispatching them by name sent
    /// codegen looking for `f64_to_int`/`i64_to_float`, which no backend has:
    /// the float side died with "Function not found" and the integer side never
    /// even resolved a type prefix.
    fn try_lower_numeric_conversion(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Option<TypedOperand> {
        if !args.is_empty() {
            return None;
        }
        let target = match method {
            "to_int" if matches!(obj_ty, MirType::F32 | MirType::F64) => MirType::I64,
            "to_float" if matches!(
                obj_ty,
                MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
                | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
            ) => MirType::F64,
            _ => return None,
        };
        let dst = self.builder.alloc_temp(target.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Cast { value: obj_op.clone(), target_ty: target.clone() },
        }));
        Some((MirOperand::Local(dst), target))
    }

    /// Resolve a MirType to its named type prefix using struct/enum layouts.
    /// Whether a `!` operand is a `T or E` rather than a `T?`. Decides which
    /// panic message the runtime prints: an error branch that got thrown away
    /// reads nothing like an absent value, and both used to say "None".
    ///
    /// A type it can't read counts as an optional — that's the far commoner
    /// form, and it is what both backends said before either distinguished.
    pub(super) fn forced_operand_was_result(&self, operand: &Expr) -> bool {
        // A `T?` reaches the checker as a `Result` whose error side is `none`,
        // so the error side is what tells the two apart.
        matches!(
            self.ctx.lookup_raw_type(operand.id).as_deref(),
            Some(crate::lower::Type::Result { err, .. }) if **err != crate::lower::Type::None
        )
    }

    /// Emit `panic_forced_error(err.message())` in the panic block of a `r!`.
    /// `false` when there's nothing to call, and the caller falls back to the
    /// message that only says which kind of `!` failed.
    fn lower_forced_error_panic(
        &mut self,
        inner: &Expr,
        val: &MirOperand,
    ) -> Result<bool, LoweringError> {
        let Some(messages) = self.ctx.error_messages(inner.id) else {
            return Ok(false);
        };
        let found = self.ctx.lookup_raw_type(inner.id);
        let Some(result @ crate::lower::Type::Result { err, .. }) = found.as_deref()
        else {
            return Ok(false);
        };
        let err_ty = self.ctx.type_to_mir(err);
        let result_ty = self.ctx.type_to_mir(&result);
        let payload = self.builder.alloc_temp(err_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: payload,
            rvalue: self.payload_field(val.clone(), &result_ty, &err_ty),
        }));

        let Some(text) = self.emit_error_message_text(&messages, payload, &err_ty) else {
            return Ok(false);
        };

        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::reading("panic_forced_error"),
            args: vec![MirOperand::Local(text)],
        }));
        Ok(true)
    }

    /// Call the error's `message()` and hand back the string local.
    ///
    /// `messages` is how to reach it for each error the value can be
    /// (`MirContext::error_messages`): one for a concrete error type, one per
    /// member for a union, where which member is present isn't known until
    /// run time, so the calls sit behind a switch on the member index.
    pub(super) fn emit_error_message_text(
        &mut self,
        messages: &[rask_mono::MessageCall],
        payload: crate::LocalId,
        err_ty: &MirType,
    ) -> Option<crate::LocalId> {
        let err_ty = err_ty.clone();
        let text = self.builder.alloc_temp(MirType::Buffer);
        let MirType::Union(members) = err_ty.clone() else {
            let [only] = messages else { return None };
            return self.emit_message_call(only, payload, text).then_some(text);
        };
        if members.len() != messages.len() {
            return None;
        }
        // A union discriminates by the member index it carries at offset
        // 0, not by a one-byte tag — the same read `match` does.
        let idx = self.emit_enum_tag(MirOperand::Local(payload));
        let merge = self.builder.create_block();
        let blocks: Vec<crate::BlockId> = members.iter().map(|_| self.builder.create_block()).collect();
        let cases: Vec<(u64, crate::BlockId)> = blocks.iter().enumerate().map(|(i, b)| (i as u64, *b)).collect();
        let default = blocks.first().copied().unwrap_or(merge);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: MirOperand::Local(idx),
            cases,
            default,
        }));
        for (i, (member_ty, call)) in members.into_iter().zip(messages.iter()).enumerate() {
            self.builder.switch_to_block(blocks[i]);
            let member_size = rask_layout::size_of(&member_ty, self.ctx.target());
            let member = self.builder.alloc_temp(member_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: member,
                rvalue: MirRValue::Field {
                    base: MirOperand::Local(payload),
                    field_index: 0,
                    byte_offset: Some(rask_layout::payload_offset_of(&err_ty, self.ctx.target())),
                    access: FieldAccess::for_field(&member_ty, member_size),
                },
            }));
            if !self.emit_message_call(call, member, text) {
                return None;
            }
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
        }
        self.builder.switch_to_block(merge);
        Some(text)
    }

    /// `text = error.message()`, by symbol or through an `any I` box's vtable.
    /// `false` when the interface has no `message` to call.
    fn emit_message_call(
        &mut self,
        call: &rask_mono::MessageCall,
        error: crate::LocalId,
        text: crate::LocalId,
    ) -> bool {
        match call {
            rask_mono::MessageCall::Direct(call) => {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(text),
                    func: self.ctx.call_ref(super::resolved_callee(call.clone())),
                    args: vec![MirOperand::Local(error)],
                }));
            }
            rask_mono::MessageCall::Vtable { interface } => {
                let Some(idx) = self
                    .ctx
                    .interface_methods
                    .get(interface)
                    .and_then(|methods| methods.iter().position(|m| m == "message"))
                else {
                    return false;
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::InterfaceCall {
                    dst: Some(text),
                    interface_object: error,
                    method_name: "message".to_string(),
                    vtable_offset: crate::vtable_layout::method_offset(idx),
                    args: Vec::new(),
                    mutated: Vec::new(),
                    taken: Vec::new(),
                    takes_receiver: self
                        .ctx
                        .interface_take_self
                        .get(interface)
                        .is_some_and(|methods| methods.contains("message")),
                }));
            }
        }
        true
    }

    pub(super) fn mir_type_name(&self, ty: &MirType) -> Option<String> {
        match ty {
            MirType::Struct(crate::types::StructLayoutId { id, .. }) => {
                self.ctx.struct_layouts.get(*id as usize).map(|l| l.name.clone())
            }
            MirType::Enum(crate::types::EnumLayoutId { id, .. }) => {
                self.ctx.enum_layouts.get(*id as usize).map(|l| l.name.clone())
            }
            MirType::F64 | MirType::F32 => Some("f64".to_string()),
            MirType::Bool => Some("bool".to_string()),
            MirType::Char => Some("char".to_string()),
            _ => None,
        }
    }

    /// A fieldless variant of the enum `enum_ty` lowers to: `Color.Red`, and
    /// the same through a module, `io.IoError.BrokenPipe`. The enum comes from
    /// the checked type, never from the spelling, so `Holder<i64>.Empty` and a
    /// variant reached through an alias land on the right layout.
    pub(super) fn lower_enum_variant(&mut self, enum_ty: &MirType, variant: &str) -> Option<TypedOperand> {
        let MirType::Enum(eid) = enum_ty else { return None };
        let layout = self.ctx.enum_layouts.get(eid.id as usize)?;
        let v = layout.variants.iter().find(|v| v.name == variant)?;
        let (tag, tag_offset, tag_bytes) = (v.tag as i64, layout.tag_offset, layout.tag_bytes());
        // Fresh, so the ownership passes see a value made here. Bare tag
        // bytes in an unmarked slot read as somebody else's, and `List.Nil`
        // stored into a `Heap(…)` made the box, and every cell built round
        // it, borrowed: the list leaked.
        let result_local = self.fresh_aggregate(enum_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: result_local,
            offset: tag_offset,
            value: MirOperand::Constant(MirConst::Int(tag)),
            store_size: tag_bytes,
            field: None,
        }));
        Some((MirOperand::Local(result_local), enum_ty.clone()))
    }

    /// The MIR type the checker gave a node, when it is an enum.
    pub(super) fn enum_type_of_node(&self, id: rask_ast::NodeId) -> Option<MirType> {
        let ty = self.ctx.lookup_raw_type(id)?;
        self.ctx.enum_of(&ty).map(|(idx, l)| MirType::Enum(EnumLayoutId::new(idx, l.size, l.align)))
    }

    /// Whether a box made at `site` from `value` owns what it holds. It does
    /// unless a named value is boxed straight into a borrowing parameter:
    /// that box lives for the call and lends the value, which stays usable.
    /// Anywhere else a named value moves into the box (a counted one, a
    /// string, gives it a reference of its own), so the box can be stored,
    /// pushed or returned and its release is the only one (#2310, #2311).
    fn box_owns_value(&self, site: rask_ast::NodeId, value: &ExprKind) -> bool {
        self.borrowed_arg != Some(site) || Self::builds_its_value(value)
    }

    /// Is the expression a value written right here, which nothing else names?
    /// A box made from one is its only owner. A call's result is the caller's
    /// and has no name, so `pile() as any Keeper` owns its `Pile`; a box
    /// that borrowed it would leave nobody to release it once the box is
    /// stored in a field, whose release owns what the box holds.
    ///
    /// A block is its last expression: an `if` arm `{ Tag(…) }` coerced to
    /// `any Label` builds the `Tag` as much as a bare `Tag(…)` does. A box
    /// that borrowed it joined, at the `if`, with a field's box that owns its
    /// value, and no one release kind fit the joined name.
    fn builds_its_value(kind: &ExprKind) -> bool {
        if let ExprKind::Block(stmts) = kind {
            return match stmts.last().map(|s| &s.kind) {
                Some(rask_ast::stmt::StmtKind::Expr(e)) => Self::builds_its_value(&e.kind),
                _ => false,
            };
        }
        matches!(
            kind,
            ExprKind::StructLit { .. }
                | ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::StringInterp(_)
                | ExprKind::Array(_)
                | ExprKind::Tuple(_)
                | ExprKind::Int(..)
                | ExprKind::Float(..)
                | ExprKind::String(_)
                | ExprKind::Char(_)
                | ExprKind::Bool(_)
        )
    }

    /// Why a value of this type may not go to another task, for the message.
    pub(super) fn task_bound_var(&self, checked: &rask_types::Type, ty: &MirType) -> Option<crate::TaskBoundVar> {
        let reason = self.ctx.type_defs.task_bound(checked)?;
        let bare_link = ty.as_link().is_some() || matches!(ty, MirType::Option(inner) if inner.as_link().is_some());
        let marked = match reason {
            // An interface's mark keeps its `any` here (type.interfaces/TR17).
            rask_check::TaskBound::Marked(id) => Some(match self.ctx.type_defs.get(id) {
                Some(rask_types::TypeDef::Interface { name, .. }) => format!("any {name}"),
                _ => self.ctx.type_defs.type_name(id),
            }),
            _ => None,
        };
        let ty = self.ctx.type_defs.display_type_names(checked).to_string();
        Some(crate::TaskBoundVar { reason, ty, bare_link, marked })
    }

    /// The vtable for viewing `concrete` as `any interface_name`, and the
    /// concrete type's name. Also where TR17 is judged: every conversion,
    /// boxed or lent, passes here with its concrete type, once per generic
    /// instance.
    fn interface_vtable(
        &mut self,
        concrete_mir_ty: &MirType,
        concrete: Option<&rask_types::Type>,
        boxed: &rask_check::BoxedAs,
    ) -> Result<(String, String), LoweringError> {
        let interface_name = boxed.interface.as_str();
        let vtable_name = concrete
            .and_then(|t| self.ctx.vtables.get(&(t.clone(), boxed.clone())))
            .map(|vt| vt.name.clone())
            .ok_or_else(|| LoweringError::InvalidConstruct(format!(
                "no vtable was made for `{}` as `any {}`",
                concrete.map(|t| self.ctx.type_defs.display_type_names(t).to_string()).unwrap_or_else(|| "?".into()),
                interface_name,
            )))?;
        // A layout names itself; a buffer doesn't say whether it's a string or
        // bytes, so that name comes from the checker.
        let concrete_type = self.mir_type_name(concrete_mir_ty)
            .or_else(|| concrete.and_then(|t| super::MirContext::conformance_prefix(t, self.ctx.type_names)))
            .unwrap_or_else(|| "unknown".to_string());
        // A plain `any I` may cross tasks, so what can't cross may not go
        // into one; a `@local` interface's `any` stays and may hold it
        // (type.interfaces/TR17).
        let local = boxed.decl.is_some_and(|id| self.ctx.type_defs.interface_is_local(id));
        let refused = concrete.filter(|_| !local).and_then(|t| self.task_bound_var(t, concrete_mir_ty));
        if let Some(var) = refused {
            self.builder.note_refused_box(self.written_interface(boxed), crate::BoxRefused::TaskBound(var));
        }
        Ok((vtable_name, concrete_type))
    }

    /// The interface of a box as the source wrote it, for a message.
    fn written_interface(&self, boxed: &rask_check::BoxedAs) -> String {
        boxed.decl.map_or_else(|| boxed.interface.clone(), |id| self.ctx.type_defs.written_type_name(id))
    }

    /// Emit a InterfaceBox instruction: heap-allocate `value` and produce an interface object.
    /// Used for both explicit `as any Interface` casts and implicit TR5 coercions.
    /// The vtable is the one monomorphization made for this type and interface.
    pub(super) fn emit_interface_box(
        &mut self,
        val: MirOperand,
        concrete_mir_ty: &MirType,
        concrete: Option<&rask_types::Type>,
        boxed: &rask_check::BoxedAs,
        owns_value: bool,
    ) -> Result<(MirOperand, MirType), LoweringError> {
        let (vtable_name, concrete_type) = self.interface_vtable(concrete_mir_ty, concrete, boxed)?;
        let interface_name = boxed.interface.as_str();
        // A plain box releases what it holds without calling anything on it,
        // so a value that has to be consumed can't go in (type.interfaces/TR19).
        // A lent box releases nothing, and the box of a `@resource` interface
        // is consumed itself, by a `take self` method (TR20).
        let consumed_box = boxed.decl.is_some_and(|id| self.ctx.type_defs.interface_is_resource(id));
        if let Some(t) = concrete.filter(|t| owns_value && !consumed_box && self.ctx.type_defs.is_linear_value(t)) {
            let interface = self.written_interface(boxed);
            let ty = self.ctx.type_defs.display_type_names(t).to_string();
            let consumer = self.ctx.interface_take_self.get(interface_name).and_then(|m| m.iter().min().cloned());
            self.builder.note_refused_box(interface, crate::BoxRefused::Linear { ty, consumer });
        }
        let concrete_size = (rask_layout::size_of(concrete_mir_ty, self.ctx.target()) as i64) as u32;
        let concrete_align = rask_layout::align_of(concrete_mir_ty, self.ctx.target());
        let interface_obj_ty = MirType::InterfaceObject { interface_name: interface_name.to_string() };
        let result_local = self.builder.alloc_temp(interface_obj_ty.clone());

        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::InterfaceBox {
            dst: result_local,
            value: val,
            concrete_type,
            interface_name: interface_name.to_string(),
            concrete_size,
            concrete_align,
            vtable_name,
            owns_value,
        }));

        Ok((MirOperand::Local(result_local), interface_obj_ty))
    }

    /// Wrap a lowered closure into the layers its parameter declares.
    ///
    /// Every other argument shape reaches `coerce_into_wrapper` through the
    /// non-closure branch; a closure literal was lowered and passed straight
    /// through, so a `func(…) -> … ?` parameter got a bare closure pointer
    /// where the callee reads a tag. It answered `none` with the closure
    /// sitting right there — and only when the callee was too big to inline,
    /// because the inliner substitutes the argument instead of going through
    /// the ABI (#1275).
    ///
    /// Wrapping means *storing* the closure into the option slot, which the
    /// escape analysis reads as a hand-over: the environment goes on the heap
    /// and the frame stops owning it. That is what made the first attempt leak
    /// 32 bytes a call and got it reverted. The slot is the owner now — a
    /// `FuncPtr` in an aggregate is released with the aggregate (#1253) — so
    /// the hand-over lands somewhere.
    fn wrap_closure_arg(
        &mut self,
        op: MirOperand,
        mir_ty: MirType,
        declared: Option<&Type>,
    ) -> (MirOperand, MirType) {
        let Some(dst_ty) = declared.map(|t| self.ctx.type_to_mir(t)) else {
            return (op, mir_ty);
        };
        self.coerce_arg(op, mir_ty, &dst_ty, false)
    }

    /// Parameter types a closure argument at position `i` should take, read off
    /// the callee's declared `func(...)` parameter. Empty when the callee is
    /// unknown or that parameter isn't a function type.
    fn expected_closure_param_tys(&self, callee_params: &[Option<Type>], i: usize) -> Vec<MirType> {
        match callee_params.get(i) {
            Some(Some(Type::Fn { params, .. })) => params.iter().map(|p| self.ctx.type_to_mir(&p.ty)).collect(),
            _ => Vec::new(),
        }
    }

    /// How many element-typed parameters a collection method hands its closure.
    /// `sort_by(|a, b| …)` gets two elements, `any(|x| …)` one. `fold` isn't here
    /// — its first parameter is the accumulator, not an element.
    fn elem_closure_arity(method: &str) -> Option<usize> {
        Some(match method {
            "sort_by" | "min_by" | "max_by" => 2,
            "sort_by_key" | "min_by_key" | "max_by_key" | "any" | "all" | "find"
            | "position" | "retain" | "for_each" | "each" | "count_by" => 1,
            _ => return None,
        })
    }

    /// Parameter types for a closure whose arguments are collection elements.
    /// Without them the parameters default to `i64`, so a field read inside the
    /// body picks its index from whatever struct happens to declare that field
    /// name — `|a, b| a.priority.compare(b.priority)` on a `Vec<Ranked>`
    /// compiled to field 2 of an unrelated struct and a string comparison.
    fn elem_closure_param_tys(&self, object: &Expr, method: &str) -> Vec<MirType> {
        let Some(arity) = Self::elem_closure_arity(method) else { return Vec::new() };
        let Some(elem) = self.collection_elem_of_expr(object) else { return Vec::new() };
        vec![elem; arity]
    }

    /// Resolve a numeric field name on a tuple type.
    /// Returns (field_index, element_type, byte_offset, field_size).
    /// `(Sender<T>, Receiver<T>)` from the channel the runtime's constructor
    /// returned: one handle of each kind, built from it, in an ordinary tuple.
    /// From there it is a tuple like any other: returned from a generic
    /// function, read with `.0`, destructured or dropped whole (#2319). Each
    /// handle holds one of the channel's two counts, so the channel goes with
    /// the last of them and nothing else owns it.
    fn channel_pair(&mut self, chan: LocalId) -> TypedOperand {
        let halves = ["rask_channel_get_tx", "rask_channel_get_rx"];
        let elem_types: Vec<MirType> = halves.iter().map(|h| super::channel_half_ty(h)).collect();
        let tuple_ty = MirType::Tuple(elem_types.clone());
        let pair = self.builder.alloc_temp(tuple_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: pair }));
        let offsets = rask_layout::tuple_offsets(&elem_types, self.ctx.target());
        for ((half, ty), offset) in halves.into_iter().zip(&elem_types).zip(offsets) {
            let end = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(end),
                func: super::channel_half(half),
                args: vec![MirOperand::Local(chan)],
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: pair,
                offset,
                value: MirOperand::Local(end),
                store_size: rask_layout::size_of(ty, self.ctx.target()),
                field: None,
            }));
        }
        (MirOperand::Local(pair), tuple_ty)
    }

    pub(super) fn resolve_tuple_field(
        ty: &MirType,
        field: &str,
        target: rask_ast::Target,
    ) -> Option<(u32, MirType, Option<u32>, Option<u32>)> {
        let fields = match ty {
            MirType::Tuple(fields) => fields,
            _ => return None,
        };
        let idx: usize = field.parse().ok()?;
        if idx >= fields.len() {
            return None;
        }
        let elem_ty = fields[idx].clone();
        let offset = rask_layout::tuple_offsets(fields, target)[idx];
        let size = rask_layout::size_of(&elem_ty, target);
        Some((idx as u32, elem_ty, Some(offset), Some(size)))
    }

    /// #270: lower a call argument for a callee param. When `scalar_mutate` is
    /// `Some(scalar_ty)` the callee expects a by-pointer scalar `mutate` param, so
    /// pass an address instead of a value:
    ///   - a field/index projection → the place's address (write-back visible);
    ///   - a chained scalar-mutate param → its pointer, passed through;
    ///   - anything else (a whole Copy var) → the address of a spilled copy, so the
    ///     write-back is discarded (matching `modify_int(x)`).
    /// Does the method call `call` write through its receiver? An array's
    /// methods are `Vec`'s, which no call target names for it.
    fn call_mutates_receiver(&self, call: &Expr, object: &Expr, method: &str) -> bool {
        if matches!(self.ctx.lookup_raw_type(object.id).as_deref(), Some(rask_types::Type::Array { .. })) {
            return Self::vec_method_mutates(method);
        }
        self.callee_sig(call.id).is_some_and(|s| s.mutates_self)
    }

    /// Does the method call `call` consume its receiver (`take self`)?
    /// A call through an `any I` box has no callee to ask: the interface
    /// says which of its methods take `self`.
    fn call_takes_receiver(&self, call: &Expr) -> bool {
        if self.callee_sig(call.id).is_some_and(|s| s.take_self) {
            return true;
        }
        let ExprKind::MethodCall { object, method, .. } = &call.kind else { return false };
        match self.ctx.lookup_raw_type(object.id).map(|t| self.ctx.type_to_mir(&t)) {
            Some(MirType::InterfaceObject { interface_name }) => self
                .ctx
                .interface_take_self
                .get(&interface_name)
                .is_some_and(|methods| methods.contains(method)),
            _ => false,
        }
    }

    /// Address of a field/index place, as a `Ptr` holding `base + offset`.
    /// `None` when the chain isn't a place this can take the address of.
    ///
    /// A pointer even at offset 0: handing back `base` itself typed the first
    /// field as the whole aggregate, so `self.active.put(..)` inlined with its
    /// `self` bound to the outer struct (#1555).
    pub(super) fn place_address(&mut self, place: &Expr) -> Option<MirOperand> {
        let (base, offset, _, _) = self.lower_place_chain(place)?;
        let tmp = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tmp,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(base),
                right: MirOperand::Constant(MirConst::Int(offset as i64)),
            },
        }));
        Some(MirOperand::Local(tmp))
    }

    /// `&x.field`: the field's address in `x`'s own slot. Taken through
    /// `Ref` so `x` stays in that slot. Written as `x + offset`, nothing
    /// pinned `x`, so `x = v` built the new value in a fresh slot and the
    /// pointer kept reading the old one, freed if it owned anything (#2607).
    fn slot_field_address(&mut self, place: &Expr) -> Option<MirOperand> {
        let (base, offset, _, _) = self.lower_place_chain(place)?;
        // A link's node isn't the variable's: the variable holds its address.
        if !matches!(self.builder.local_type(base), Some(MirType::Struct(_) | MirType::Tuple(_))) {
            return self.place_address(place);
        }
        let slot = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: slot, rvalue: MirRValue::Ref(base) }));
        let tmp = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tmp,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(slot),
                right: MirOperand::Constant(MirConst::Int(offset as i64)),
            },
        }));
        Some(MirOperand::Local(tmp))
    }

    /// Borrow `v[i]` as a pointer into the buffer, for an element about to be
    /// handed to something that writes through it.
    ///
    /// Lowering `v[i]` the ordinary way produces a *copy*: `rask_vec_get` returns a
    /// pointer into the buffer, but codegen copies those bytes into the
    /// destination's own slot — it has to, because the same lowering serves
    /// `let e = v[i]`, which is a copy by definition. A callee handed that copy
    /// writes into it and the collection never sees it.
    ///
    /// So a `mutate` use borrows the real element instead. The runtime counts
    /// the borrow and panics if anything would move the buffer out from under
    /// it, which is what keeps the pointer from going stale.
    ///
    /// `None` when this isn't a Vec element, or the element type isn't known;
    /// the caller then lowers it the ordinary way.
    fn lower_elem_for_mutate(&mut self, place: &Expr) -> Option<TypedOperand> {
        self.lower_elem_for_mutate_inner(place, ElemBorrow::Aggregate)
    }

    /// The same borrow for a method's `mutate self`, except that a container
    /// element is handed over as itself. A container's `self` is its handle,
    /// never the address of a slot holding one (`mutate_param_needs_own_pointer`),
    /// and the handle already reaches the vector the buffer holds. Given the
    /// slot's address, `vv[0].remove_unordered(0)` read the slot as the vector
    /// and its `len` as garbage (#1991).
    fn lower_elem_receiver_for_mutate(&mut self, place: &Expr) -> Option<TypedOperand> {
        self.lower_elem_for_mutate_inner(place, ElemBorrow::Receiver)
    }

    /// The same borrow for a *scalar* element. The aggregate rule doesn't apply
    /// here: a scalar `mutate` parameter is itself a pointer, so the borrowed
    /// address is exactly what the callee wants.
    ///
    /// Without it a scalar element fell through to the spill-a-copy path, and
    /// `bump(mutate arr[0])` left the element alone natively while the
    /// interpreter wrote it back — the same call on a struct field wrote back on
    /// both (#879).
    fn lower_elem_for_mutate_scalar(&mut self, place: &Expr) -> Option<TypedOperand> {
        self.lower_elem_for_mutate_inner(place, ElemBorrow::Scalar)
    }

    fn lower_elem_for_mutate_inner(
        &mut self,
        place: &Expr,
        mode: ElemBorrow,
    ) -> Option<TypedOperand> {
        // `v[i].f.g` borrows the element and points `.f.g`'s offset into it:
        // the field lives in the buffer too, and a copy of it is what the
        // callee wrote to while the element kept its old value (#2020). A
        // fixed array's slot on the way (`v[i].arr[j]`) is in the buffer as
        // well; left out, the call wrote the element unlent and a link it
        // stored there wasn't counted against `v` (#2334).
        let (root, steps) = self.peel_element_steps(place);
        let ExprKind::Index { object, index } = &root.kind else {
            return None;
        };
        let (borrow, release) = if self.is_vec_expr(object) {
            (
                FunctionRef::like("rask_vec_borrow_elem", "Vec_get"),
                crate::operand::Mint::borrowing("rask_vec_release_elem"),
            )
        } else if self.is_map_expr(object) {
            (
                crate::runtime_ops::map_borrow_elem(),
                crate::operand::Mint::borrowing("rask_map_release_elem"),
            )
        } else {
            return None;
        };
        let elem_ty = self
            .ctx
            .lookup_raw_type(root.id)
            .map(|t| self.ctx.type_to_mir(&t))
            .or_else(|| self.collection_elem_of_expr(object))?;
        let place_ty = self.element_step_type(elem_ty.clone(), &steps)?;
        // On the aggregate path, only aggregates: a scalar element is passed by
        // value there, and handing over its address would have the callee read
        // the pointer as the value.
        if mode != ElemBorrow::Scalar && !crate::lower::stmt::mutate_param_by_pointer(&place_ty) {
            return None;
        }
        if mode == ElemBorrow::Receiver && crate::lower::stmt::is_runtime_handle(&place_ty) {
            return None;
        }
        let (coll_op, _) = self.lower_expr(object).ok()?;
        let idx_op = self.lower_index_of(object, index).ok()?;
        // Ptr, not the element type: an aggregate-typed destination is what
        // makes codegen copy the bytes into a slot, which is the copy being
        // avoided. The callee wants an address either way.
        let ptr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(ptr),
            func: borrow,
            args: vec![coll_op.clone(), idx_op],
        }));
        self.elem_writebacks.push(super::ElemWriteback::ReleaseBorrow {
            collection: coll_op,
            release,
        });
        let lent = |arg| crate::LentEntry {
            arg,
            entry: elem_ty.clone(),
            collection: Self::held_name(object),
            at: place.span,
        };
        if steps.is_empty() {
            // The element itself crosses the call: a `take self` method on it
            // would take what the container still holds (mem.borrowing/S3).
            self.builder.note_lent_entry(lent(ptr));
            self.note_element_view(root, &MirOperand::Local(ptr));
            self.note_moving_part(place, &MirOperand::Local(ptr));
            return Some((MirOperand::Local(ptr), place_ty));
        }
        let at = self.element_step_address(ptr, elem_ty.clone(), &steps)?;
        self.builder.note_lent_entry(lent(at));
        self.note_moving_part(place, &MirOperand::Local(at));
        Some((MirOperand::Local(at), place_ty))
    }

    /// The element a place sits in, and the fields and fixed-array slots
    /// from it to the place, outermost first. Stops at anything else, so the
    /// root is whatever holds the element (`v[i]` when the place is in one).
    fn peel_element_steps<'e>(&self, place: &'e Expr) -> (&'e Expr, Vec<ElementStep<'e>>) {
        let mut steps = Vec::new();
        let mut cur = place;
        loop {
            match &cur.kind {
                ExprKind::Field { object, field, .. } => {
                    steps.push(ElementStep::Field(field.as_str()));
                    cur = object;
                }
                ExprKind::Index { object, index } if self.is_fixed_array(object) => {
                    steps.push(ElementStep::Slot(index));
                    cur = object;
                }
                _ => break,
            }
        }
        steps.reverse();
        (cur, steps)
    }

    /// The type at the end of `steps` from a value of type `ty`. `None` when
    /// a step goes behind a pointer (a link or a `Heap`): that place isn't in
    /// the element's bytes, so lending the element covers nothing.
    fn element_step_type(&self, mut ty: MirType, steps: &[ElementStep<'_>]) -> Option<MirType> {
        for step in steps {
            if matches!(ty, MirType::Link(_) | MirType::Heap(_)) {
                return None;
            }
            ty = match step {
                ElementStep::Field(f) => self.field_offset_ty_size(&ty, f)?.1,
                ElementStep::Slot(_) => match ty {
                    MirType::Array { elem, .. } => *elem,
                    _ => return None,
                },
            };
        }
        Some(ty)
    }

    /// `base` moved along `steps`, as a pointer: field offsets folded into
    /// one constant, a slot's index checked against the array's length and
    /// scaled by its element size.
    fn element_step_address(&mut self, base: crate::LocalId, mut ty: MirType, steps: &[ElementStep<'_>]) -> Option<crate::LocalId> {
        let mut at = base;
        let mut pending: i64 = 0;
        for step in steps {
            match step {
                ElementStep::Field(f) => {
                    let (off, fty, _) = self.field_offset_ty_size(&ty, f)?;
                    pending += i64::from(off);
                    ty = fty;
                }
                ElementStep::Slot(index) => {
                    let MirType::Array { elem, len } = ty else { return None };
                    if pending != 0 {
                        at = self.offset_address(MirOperand::Local(at), MirOperand::Constant(MirConst::Int(pending)));
                        pending = 0;
                    }
                    let idx = self.lower_position(index).ok()?;
                    self.guard_array_index(&idx, len);
                    let scaled = self.builder.alloc_temp(MirType::I64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: scaled,
                        rvalue: MirRValue::BinaryOp {
                            op: crate::operand::BinOp::Mul,
                            left: idx,
                            right: MirOperand::Constant(MirConst::Int(
                                rask_layout::size_of(elem.as_ref(), self.ctx.target()) as i64,
                            )),
                        },
                    }));
                    at = self.offset_address(MirOperand::Local(at), MirOperand::Local(scaled));
                    ty = *elem;
                }
            }
        }
        if pending != 0 || at == base {
            at = self.offset_address(MirOperand::Local(at), MirOperand::Constant(MirConst::Int(pending)));
        }
        Some(at)
    }

    /// Lend the element a `with` or `for mutate` binding sits in, for a call
    /// that writes through `arg` (the binding or a field path off it).
    ///
    /// The callee sees a plain slot, so a link it writes there gets a slot
    /// record instead of being counted against the container. Lent like
    /// `f(mutate v[i])` borrows, the runtime moves the element's links to slot
    /// records for the call and back to the container after it; otherwise
    /// the container's record could run out while the element still named
    /// the node, and `delete` left the link dangling (#1818). Only for an
    /// element that can hold a link: anything else has nothing to move.
    fn lend_placed_element(&mut self, arg: &Expr) {
        let (root, _) = Self::peel_field_path(arg);
        let ExprKind::Ident(name) = &root.kind else { return };
        let Some((local, _)) = self.locals.get(name).cloned() else { return };
        let Some(Some(holder)) = self.placed_locals.get(&local).cloned() else { return };
        let holds_link = self
            .builder
            .local_type(local)
            .is_some_and(|ty| self.ctx.mir_holds_link(&ty, 0));
        if !holds_link {
            return;
        }
        let (lend, release) = holder.loan_syms();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::runtime(lend.to_string()),
            args: vec![holder.coll.clone(), MirOperand::Local(holder.slot)],
        }));
        self.elem_writebacks.push(super::ElemWriteback::ReleaseBorrow {
            collection: holder.coll,
            release: crate::operand::Mint::borrowing(release),
        });
    }

    /// Settle every `mutate` argument opened since `mark`. Called right after
    /// the call statement, so a borrow covers exactly the call that writes
    /// through it and a spilled scalar is read back before anything else runs.
    /// How a call through a function value passes each argument, read off the
    /// value's type. A `mutate` parameter goes by address exactly as it would
    /// to a declared function (`mutate_param_needs_own_pointer`), which is
    /// what the closure literal or the named function behind the value
    /// expects. `None` when the callee isn't a function value.
    fn value_call_sig(&self, func: &Expr) -> Option<super::FuncSig> {
        // A name that holds no value is a function, a constructor or an
        // intrinsic, and has its own signature.
        if func.name().is_some() && !self.holds_a_value(func) {
            return None;
        }
        self.fn_type_sig(func.id, None)
    }

    /// The signature the checker's function type at `node` spells out.
    ///
    /// For a generic function named at a call, that type is the declaration's,
    /// in the callee's own parameters; `call` puts in what the call binds them
    /// to. Read as written, `inner<comptime M>` called from `fwd<comptime N>`
    /// left `[i64; M]` with no length, and lowering panicked (#3026).
    fn fn_type_sig(&self, node: rask_ast::NodeId, call: Option<rask_ast::NodeId>) -> Option<super::FuncSig> {
        let found = self.ctx.lookup_raw_type(node)?;
        let applied;
        let ty = match call.map(|c| self.ctx.call_bindings(c)).filter(|b| !b.is_empty()) {
            Some(bindings) => {
                let map: std::collections::HashMap<String, rask_types::Type> =
                    bindings.into_iter().map(|b| (b.param, b.ty)).collect();
                applied = rask_check::substitute_type(&found, &map);
                &applied
            }
            None => &*found,
        };
        let rask_types::Type::Fn { params, ret } = ty else {
            return None;
        };
        let mut scalar_mutate_params = Vec::with_capacity(params.len());
        let mut aggregate_mutate_params = Vec::with_capacity(params.len());
        for p in params {
            let ty = self.ctx.type_to_mir(&p.ty);
            let (scalar, aggregate) = super::mutate_param_passing(p.mode, false, &ty);
            scalar_mutate_params.push(scalar);
            aggregate_mutate_params.push(aggregate);
        }
        Some(super::FuncSig {
            scalar_mutate_params,
            aggregate_mutate_params,
            takes: params.iter().enumerate().filter(|(_, p)| p.mode == rask_ast::ty::ParamMode::Take).map(|(i, _)| i).collect(),
            // What each argument is coerced into: a bare `3` handed to a
            // `func(i64?)` is wrapped like one handed to a declared
            // function, or the body reads the number as an optional (#2063).
            param_tys: params.iter().map(|p| Some(p.ty.clone())).collect(),
            ..super::FuncSig::returning(self.ctx.type_to_mir(ret))
        })
    }

    fn flush_elem_writebacks(&mut self, mark: usize) {
        for wb in self.elem_writebacks.split_off(mark) {
            match wb {
                super::ElemWriteback::ReleaseBorrow { collection, release } => {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: release.call(),
                        args: vec![collection],
                    }));
                }
                super::ElemWriteback::ScalarCopyBack { dst, addr } => {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst,
                        rvalue: MirRValue::Deref(MirOperand::Local(addr)),
                    }));
                }
            }
        }
    }

    /// Lower one non-closure argument into parameter `param` of `sig`: by
    /// address when the parameter is `mutate`, wrapped into the `T?`/`T or E`
    /// layers the parameter declares. Every call shape — plain, method,
    /// static — goes through here, so none of them can drop one of the two.
    fn lower_arg_for_param(
        &mut self,
        arg: &Expr,
        sig: Option<&super::FuncSig>,
        param: usize,
    ) -> Result<TypedOperand, LoweringError> {
        let smut = sig.and_then(|s| s.scalar_mutate_params.get(param).cloned().flatten());
        let agg_mut = sig
            .and_then(|s| s.aggregate_mutate_params.get(param).copied())
            .unwrap_or(false);
        let into_any = (agg_mut || smut.is_some()) && self.ctx.interface_coercions.contains_key(&arg.id);
        let lowered = match into_any {
            true => self.lower_mutate_into_any(arg)?,
            false => None,
        };
        let borrowed = smut.is_none() && !agg_mut && sig.is_some_and(|s| !s.takes.contains(&param));
        let (op, mir_ty) = match lowered {
            Some(r) => r,
            // `keep.push(*hb)` gives the payload away: out of a box this
            // function owns it moves, leaving the box to free empty; out of
            // a lent one it is a view the ownership check refuses to give.
            None if sig.is_some() && !borrowed && smut.is_none() && !agg_mut
                && matches!(arg.kind, ExprKind::Unary { op: UnaryOp::Deref, .. }) =>
            {
                self.lower_moved_value(arg, None)?
            }
            None => {
                // `eat(if k { *h1 } else { mk() })` gives the payload away on
                // the path that reads it, as a bare `*h1` does (#2783).
                if sig.is_some() && !borrowed && smut.is_none() && !agg_mut {
                    self.mark_box_tails(arg, &TailRead::Move(None));
                }
                let outer = std::mem::replace(&mut self.borrowed_arg, borrowed.then_some(arg.id));
                let r = self.lower_call_arg(arg, smut.as_ref(), agg_mut);
                self.borrowed_arg = outer;
                r?
            }
        };
        let declared = sig
            .and_then(|s| s.param_tys.get(param))
            .and_then(|o| o.as_ref())
            .map(|t| self.ctx.type_to_mir(t));
        // AR2: a `Vec` or fixed array where a `[T]` is wanted passes as all
        // of itself.
        let wants_view = sig
            .and_then(|s| s.param_tys.get(param))
            .and_then(|o| o.as_ref())
            .is_some_and(|t| matches!(t, Type::ArrayView(_)));
        let (op, mir_ty) = match (wants_view, self.checked_type_of(arg)) {
            (true, Some(src)) => self.whole_view(op, mir_ty, &src),
            _ => (op, mir_ty),
        };
        let passed = match declared {
            Some(dst_ty) => self.coerce_arg(op, mir_ty, &dst_ty, borrowed),
            None => (op, mir_ty),
        };
        // A fresh resource passed by value owes a consume from here: the
        // arguments after it still run before the call takes it, and a
        // `try` among them that fails leaves it open (#2710).
        if smut.is_none() && !agg_mut {
            self.note_unnamed_linear(arg, &passed.0);
        }
        Ok(passed)
    }

    /// `read_two(mutate src)` where the parameter is `any Reader` and `src`
    /// is a concrete value: lend `src` itself. The object's data pointer is
    /// `src`'s storage, so the callee's writes are `src`'s and nothing is
    /// copied in or out.
    ///
    /// Boxing a copy and copying it back after the call lost both ways: a
    /// panic in the callee skipped the copy-back, so the unwind freed what
    /// the copy and `src` both held (#2340), and a `Vec` element wasn't a
    /// place the copy-back could name, so `mutate v[0]` boxed what the
    /// element held without owning it (#2341).
    ///
    /// `None` for an argument that names no place, which the ordinary path
    /// boxes.
    fn lower_mutate_into_any(&mut self, arg: &Expr) -> Result<Option<TypedOperand>, LoweringError> {
        let Some(boxed) = self.ctx.interface_coercions.get(&arg.id).cloned() else {
            return Ok(None);
        };
        if !matches!(&arg.kind, ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. }) {
            return Ok(None);
        }
        let Some(concrete) = self.ctx.lookup_raw_type(arg.id).map(std::borrow::Cow::into_owned) else {
            return Ok(None);
        };
        let concrete_mir = self.ctx.type_to_mir(&concrete);
        let addr = if concrete_mir.passed_by_address() {
            if let Some((op, _)) = self.lower_elem_for_mutate(arg) {
                op
            } else {
                match self.place_addr(arg)? {
                    Some((op, ty)) if ty == concrete_mir => op,
                    _ => return Ok(None),
                }
            }
        } else {
            // A scalar, string or container handle: the address of the slot
            // that holds it, which is what a box's data pointer gives too.
            self.scalar_mutate_address(arg, &concrete_mir, None)?.0
        };
        let (vtable_name, concrete_type) = self.interface_vtable(&concrete_mir, Some(&concrete), &boxed)?;
        let interface_name = boxed.interface;
        let obj_ty = MirType::InterfaceObject { interface_name: interface_name.clone() };
        let dst = self.builder.alloc_temp(obj_ty.clone());
        let target = self.ctx.target();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::InterfaceLend {
            dst,
            addr,
            concrete_size: rask_layout::size_of(&concrete_mir, target),
            concrete_align: rask_layout::align_of(&concrete_mir, target),
            concrete: concrete_mir,
            concrete_type,
            interface_name,
            vtable_name,
        }));
        Ok(Some((MirOperand::Local(dst), obj_ty)))
    }

    fn lower_call_arg(
        &mut self,
        arg: &Expr,
        scalar_mutate: Option<&MirType>,
        aggregate_mutate: bool,
    ) -> Result<TypedOperand, LoweringError> {
        let sty = match scalar_mutate {
            Some(t) => t.clone(),
            None => {
                // An aggregate `mutate` param is supposed to get the caller's
                // storage, but lowering a place as an expression hands over a
                // copy. #702 fixed that for method receivers and left the
                // free-function form — `bump(mutate h.c)` — still writing to a
                // copy nobody reads.
                if aggregate_mutate {
                    self.lend_placed_element(arg);
                    // A Vec element has no storage to point at: it was copied
                    // out of the buffer, so it gets a write-back instead.
                    if let Some(r) = self.lower_elem_for_mutate(arg) {
                        return Ok(r);
                    }
                    // A field does have storage — point at it, *if* pointing at
                    // it is what the callee reads.
                    //
                    // A runtime handle is already an address: a `Vec`,
                    // `Map` or `Rack` field holds the pointer, and the callee's
                    // local is typed to be that pointer. Handing over the
                    // field's address instead added a level nothing removes, so
                    // `move(mutate state.entities)` gave the callee a pointer to
                    // the *struct* and it read the struct's bytes as a
                    // container header. That was benign only while it landed on
                    // a zero field; real field widths moved it onto something
                    // else and `examples/game_loop` segfaulted (#1083).
                    // `*hb` names the block the same way; lowered as a value,
                    // a `Heap<i64?>` payload was read into a copy (#2522).
                    if matches!(&arg.kind, ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Unary { op: UnaryOp::Deref, .. }) {
                        let field_ty = self
                            .ctx
                            .lookup_raw_type(arg.id)
                            .map(|t| self.ctx.type_to_mir(&t))
                            .unwrap_or(MirType::Ptr);
                        if field_ty.passed_by_address() {
                            if let Some((addr, _)) = self.place_addr(arg)? {
                                return Ok((addr, field_ty));
                            }
                        }
                    }
                    // A string variable is lent by address, the way a scalar
                    // or a container handle is: an explicit `Ref`, so the
                    // passes after this see that the callee may write a new
                    // string into it. Passed as itself, it read as a plain use
                    // — a `mut s = ""` lent to `grow(mutate s)` still looked
                    // like the literal, and its last string was never freed.
                    if let ExprKind::Ident(name) = &arg.kind {
                        if let Some((id, MirType::Buffer)) = self.locals.get(name).cloned() {
                            let addr = self.builder.alloc_temp(MirType::Ptr);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: addr,
                                rvalue: MirRValue::Ref(id),
                            }));
                            return Ok((MirOperand::Local(addr), MirType::Buffer));
                        }
                    }
                }
                return self.lower_expr(arg);
            }
        };
        self.scalar_mutate_address(arg, &sty, None)
    }

    /// The address a scalar `mutate` parameter gets for `arg`: the variable, the
    /// field, or the element itself where there is one, a spilled copy where
    /// there isn't. `lowered` is `arg`'s value when the caller has it already —
    /// a method receiver is lowered before its callee is known — so a
    /// temporary isn't evaluated twice.
    fn scalar_mutate_address(
        &mut self,
        arg: &Expr,
        sty: &MirType,
        lowered: Option<MirOperand>,
    ) -> Result<TypedOperand, LoweringError> {
        // Chained: the arg is itself a by-pointer scalar mutate param — pass the
        // pointer straight through rather than loading + re-spilling it.
        if let ExprKind::Ident(name) = &arg.kind {
            if self.meta(name).and_then(|m| m.scalar_through_ptr.clone()).is_some() {
                if let Some((id, _)) = self.locals.get(name).cloned() {
                    return Ok((MirOperand::Local(id), MirType::Ptr));
                }
            }
        }
        self.lend_placed_element(arg);
        // A Vec or Map element has no base+offset place to point at — it lives in
        // the collection's own buffer — so borrow it for the length of the call.
        if let Some(borrowed) = self.lower_elem_for_mutate_scalar(arg) {
            return Ok(borrowed);
        }
        // A `Heap` or link in a field, an element or another box (`*hh`):
        // lend the word that holds it, so the callee's `h = Heap(..)` replaces the caller's box and its
        // `h.n += 10` reaches the block through it. The place itself is the
        // block, and handing that over made the callee read the payload's
        // first word as the box (#2522).
        if matches!(sty, MirType::Heap(_) | MirType::Link(_))
            && matches!(
                &arg.kind,
                ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Unary { op: UnaryOp::Deref, .. }
            )
            && lowered.is_none()
            && !self.through_pointer(arg)
        {
            if let Some((slot, _)) = self.place_slot(arg)? {
                return Ok((MirOperand::Local(slot), MirType::Ptr));
            }
        }
        // Field/index projection: pass the address of the place so the callee's
        // store lands in the caller's storage. `*hb` and `*p` name the block
        // or the pointee, which is where the callee's store has to land too;
        // lowered as a value, `bump(mutate *hb)` edited a copy (#2522).
        // A receiver lowered already is only re-pointed where that emits
        // nothing that runs twice: a field chain off a local.
        if matches!(&arg.kind, ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Unary { op: UnaryOp::Deref, .. }) {
            if lowered.is_none() {
                if let Some((addr, _)) = self.place_addr(arg)? {
                    return Ok((addr, MirType::Ptr));
                }
            } else if self.lower_place_chain(arg).is_some() {
                if let Some(addr) = self.place_address(arg) {
                    return Ok((addr, MirType::Ptr));
                }
            }
        }
        // A whole variable: point at the variable itself.
        //
        // This used to spill a copy and pass the copy's address, so the callee's
        // store landed somewhere nobody read — `func bump(mutate c: i32) { c = c
        // + 1 }` left the caller's `n` alone while the identical one-field
        // struct wrapping it wrote back fine (#899). `Ref` on a scalar keeps the
        // variable in memory now (`transform::addr_taken`), which is what makes
        // pointing at it possible at all.
        if let ExprKind::Ident(name) = &arg.kind {
            if let Some((id, _)) = self.locals.get(name).cloned() {
                let addr = self.builder.alloc_temp(MirType::Ptr);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: addr,
                    rvalue: MirRValue::Ref(id),
                }));
                return Ok((MirOperand::Local(addr), MirType::Ptr));
            }
        }
        // Anything else is a temporary with no storage of its own to point at —
        // spill it and pass that address, so the callee still has somewhere to
        // write even though nothing reads it back.
        let val = match lowered {
            Some(v) => v,
            None => self.lower_expr(arg)?.0,
        };
        let tmp = self.builder.alloc_temp(sty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tmp,
            rvalue: MirRValue::Use(val),
        }));
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::Ref(tmp),
        }));
        // A named variable is the caller's storage and PM2 says the caller sees
        // the write. The spill above is unavoidable — a scalar lives in a
        // register, so there is no address to hand over — so read the slot back
        // into the variable once the call returns. Without it `bump(mutate n)`
        // incremented a copy nobody looked at again (#899).
        if let ExprKind::Ident(name) = &arg.kind {
            if let Some((id, _)) = self.locals.get(name).cloned() {
                self.elem_writebacks.push(super::ElemWriteback::ScalarCopyBack {
                    dst: id,
                    addr,
                });
            }
        }
        Ok((MirOperand::Local(addr), MirType::Ptr))
    }

    // `lower_expr` → `lower_expr_inner` → the form's own lowering is the
    // recursion every nested expression goes through, so the first two stay
    // dispatchers: a debug build gives each local its own slot, and whatever
    // they hold is held once per level of nesting (#2725). The work around
    // a lowered value happens in `finish_expr`, after the recursion is back.
    pub(super) fn lower_expr(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        if self.pending_try_step.is_some_and(|(_, step)| step == expr.id) {
            return self.lower_try_step(expr);
        }
        // Each expression stamps its span on what it emits. Put the caller's
        // back afterwards: left alone, whatever the parent emitted next
        // carried the span of its last operand, which is how a panic on a
        // multi-line call reported the line of its last argument (#1372).
        let parent_span = self.builder.current_span();
        let lowered = self.lower_expr_inner(expr);
        self.builder.set_span(parent_span);
        let (op, ty) = lowered?;
        self.finish_expr(expr, op, ty)
    }

    /// A field, method, index or call on a value whose type the checker
    /// couldn't know: an untyped parameter of a function no call reached
    /// (type.gradual/GC17), or what came out of one. Only such a function's
    /// stand-in meets one.
    fn reads_unknown_type(&self, expr: &Expr) -> bool {
        // An element of an unknown value can come out as a type the checker
        // never solved, unknown the same way.
        let unknown = |id| {
            self.ctx.lookup_raw_type(id).is_some_and(|t| matches!(*t, rask_types::Type::Error) || t.has_unsolved_var())
        };
        match &expr.kind {
            ExprKind::Field { object, .. }
            | ExprKind::OptionalField { object, .. }
            | ExprKind::DynamicField { object, .. }
            | ExprKind::MethodCall { object, .. }
            | ExprKind::Index { object, .. } => unknown(object.id) || unknown(expr.id),
            ExprKind::Call { .. } => unknown(expr.id),
            _ => false,
        }
    }

    /// What a field, method, index or call on a value of unknown type does
    /// with its operands is unknown too, so each operand is only read: a
    /// moved one is still a use after move, and none counts as handed on.
    /// The result is a placeholder word that owns nothing. Nothing compiles
    /// a stand-in, so the placeholder never runs.
    ///
    /// A resource operand can't be judged either way: read, it would never
    /// be consumed; handed on, its later use would be a move. Such a body
    /// stays unchecked (the stand-in's lowering fails and is dropped).
    #[inline(never)]
    fn lower_unknown(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let operands: Vec<&Expr> = match &expr.kind {
            ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => vec![object],
            ExprKind::DynamicField { object, field_expr } => vec![object, field_expr],
            ExprKind::MethodCall { object, args, .. } => {
                std::iter::once(&**object).chain(args.iter().map(|a| &a.expr)).collect()
            }
            ExprKind::Index { object, index } => vec![object, index],
            // The callee is a function's name, not a value read.
            ExprKind::Call { func, args } => {
                let value = self.holds_a_value(func).then_some(&**func);
                value.into_iter().chain(args.iter().map(|a| &a.expr)).collect()
            }
            _ => unreachable!("reads_unknown_type admits these only"),
        };
        for operand in operands {
            let (op, ty) = self.lower_expr(operand)?;
            self.read_for_unknown(op, ty)?;
        }
        let placeholder = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: placeholder,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        Ok((MirOperand::Local(placeholder), MirType::Ptr))
    }

    /// `op` handed to something of unknown type: read where it is.
    pub(super) fn read_for_unknown(&mut self, op: MirOperand, ty: MirType) -> Result<(), LoweringError> {
        let MirOperand::Local(src) = op else { return Ok(()) };
        if self.builder.is_linear(src) {
            return Err(LoweringError::InvalidConstruct("a resource handed to a value of unknown type".into()));
        }
        let read = self.builder.alloc_temp(ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: read,
            rvalue: MirRValue::Use(MirOperand::Local(src)),
        }));
        self.builder.note_copy_in(read);
        Ok(())
    }

    /// ER16a: this is the chain step an enclosing `try` attached to. Lower it,
    /// then branch right here — the rest of the chain then works on the
    /// payload, which is what `(try read_file(p)).len()` means.
    #[inline(never)]
    fn lower_try_step(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let (try_id, _) = self.pending_try_step.take().expect("a pending try step");
        let (op, ty) = self.lower_expr_inner(expr)?;
        self.mark_consumed_by(expr);
        self.emit_try_branch(try_id, expr, op, ty)
    }

    /// What every lowered expression goes through on its way out.
    #[inline(never)]
    fn finish_expr(&mut self, expr: &Expr, op: MirOperand, ty: MirType) -> Result<TypedOperand, LoweringError> {
        // A variable standing in for its own `.clone()`, which the checker
        // found to be a byte copy: the read is a copy, not `t` handed on.
        // Read as `t` itself, `let u = t.clone()` moved a 24-byte tuple (#2169).
        let op = match (&expr.kind, op) {
            (ExprKind::Ident(_), MirOperand::Local(src)) if self.ctx.copied_reads.contains(&expr.id) => {
                let copy = self.builder.alloc_temp(ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: copy,
                    rvalue: MirRValue::Use(MirOperand::Local(src)),
                }));
                self.builder.note_copy_in(copy);
                MirOperand::Local(copy)
            }
            (_, op) => op,
        };
        self.mark_consumed_by(expr);
        self.note_element_view(expr, &op);
        if let MirOperand::Local(l) = &op {
            if let Some(t) = self.ctx.lookup_raw_type(expr.id) {
                if self.ctx.type_defs.holds_rack(&t) {
                    self.builder.note_rack_local(*l);
                }
                if self.ctx.type_defs.side_bound(&t).is_some() {
                    self.builder.note_graph_local(*l);
                }
            }
        }
        // `panic(…)`, `std.exit(…)`: control never comes back. Code after it
        // (a `catch` arm's value flowing to the merge) goes in a block nothing
        // reaches, so no pass reads it as a path that runs. Without this,
        // `return f() catch _ => { panic(…) }` looked like it could return the
        // panic's "value", and the container `f` built was nobody's to free.
        // A method-style call (`std.exit(2)`) counts the same: missed, its
        // `void` result was assigned into the arm's value as a struct.
        if matches!(expr.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. })
            && matches!(self.ctx.lookup_raw_type(expr.id).as_deref(), Some(rask_types::Type::Never))
            && self.builder.current_block_unterminated()
        {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
            let dead = self.builder.create_block();
            self.builder.switch_to_block(dead);
        }
        // A call that answers a raw pointer answers one into its arguments
        // (mem.unsafe/PT1): `s.as_ptr()` points into `s`. Said on the call, so
        // liveness keeps `s` for as long as the pointer is in use. Without it
        // the string was released at `as_ptr`, its last use by name.
        if let (ExprKind::Call { .. } | ExprKind::MethodCall { .. }, MirOperand::Local(id)) = (&expr.kind, &op) {
            if matches!(self.ctx.lookup_raw_type(expr.id).as_deref(), Some(rask_types::Type::RawPtr(_))) {
                self.builder.mark_points_into_args(*id);
            }
        }
        if let MirOperand::Local(id) = &op {
            // A value holding one (`Vec<[T]>`, a struct with a `[T]` field)
            // counts too: what it points into dies the same way.
            if self.ctx.lookup_raw_type(expr.id).is_some_and(|t| self.ctx.type_defs.holds_view(&t)) {
                self.builder.note_array_view(*id, None);
            }
        }
        // Lowering works each expression's type out as it goes, and lands on
        // `Ptr` — "some address, contents unknown" — whenever it can't. The
        // checker already answered the question; ask it here, once, instead of
        // at each of the sites that would otherwise guess downstream (#725).
        //
        // Only `Ptr` defers. Anything lowering actually determined stays, because
        // lowering knows things the checker doesn't — niche layouts, and the
        // concrete shape a generic took after monomorphization.
        let ty = if matches!(ty, MirType::Ptr) {
            self.ctx.lookup_node_type(expr.id)
                .filter(|t| !matches!(t, MirType::Ptr | MirType::Void))
                .unwrap_or(ty)
        } else {
            ty
        };
        // A container is a word either way, so a temporary lowering typed as
        // a bare address takes the checker's kind in place. The local and the
        // operand then say the same thing, and what frees it is in the type.
        if let (MirType::Container(_), MirOperand::Local(id)) = (&ty, &op) {
            if self.builder.local_type(*id) == Some(MirType::Ptr) {
                self.builder.set_local_type(*id, ty.clone());
            }
        }
        // OPT6: an `if`/`match` arm that's a bare `T` where another arm is a
        // `T?` gains the layer here, at the arm's own value, so every way an
        // arm is lowered gets it (#1692).
        if let Some(whole) = self.ctx.arm_widening(expr.id) {
            let want = self.ctx.type_to_mir(&whole);
            let wrapped = self.coerce_into_wrapper(
                rask_ast::coercion::CoercionSite::Branch,
                op,
                &ty,
                &want,
            );
            return Ok((wrapped, want));
        }
        // TR5: a concrete value the checker flagged as flowing into an
        // `any Interface` position gets its vtable here — at the value, so every
        // use site is covered by one rule. Boxing at the call argument alone
        // left an annotated binding, a struct field and a collection element
        // holding a bare struct pointer that the first method call dispatched
        // through (#335, #474, #481).
        if !matches!(ty, MirType::InterfaceObject { .. }) {
            if let Some(boxed) = self.ctx.interface_coercions.get(&expr.id).cloned() {
                let concrete = self.ctx.lookup_raw_type(expr.id).map(std::borrow::Cow::into_owned);
                let owns_value = self.box_owns_value(expr.id, &expr.kind);
                return self.emit_interface_box(op, &ty, concrete.as_ref(), &boxed, owns_value);
            }
        }
        Ok((op, ty))
    }

    fn lower_expr_inner(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        self.builder.set_span(expr.span);
        if let Some(done) = self.lower_already_known(expr) {
            return done;
        }
        // Cleared when this expression's lowering ends, however it ends, so a
        // lookup from outside any expression is reported as `<outside>` rather
        // than inheriting the last one walked.
        let _kind_scope = self.enter_expr_kind(expr);
        if self.ctx.stand_in && self.reads_unknown_type(expr) {
            return self.lower_unknown(expr);
        }
        // One call an arm: an arm's locals sit in this frame at every level of
        // nesting in a debug build (see `lower_expr`).
        match &expr.kind {
            // Literals
            ExprKind::Int(val, suffix) => self.lower_int(expr, val, suffix),
            ExprKind::Float(val, suffix) => self.lower_float(expr, val, suffix),
            ExprKind::String(s) => Ok((
                MirOperand::Constant(MirConst::String(s.clone())),
                MirType::Buffer,
            )),
            ExprKind::Bytes(b) => Ok((
                MirOperand::Constant(MirConst::Bytes(b.clone())),
                MirType::Buffer,
            )),
            ExprKind::EmbedFile { .. } => self.lower_embed_file(expr),
            ExprKind::Char(c) => Ok((MirOperand::Constant(MirConst::Char(*c)), MirType::Char)),
            ExprKind::Bool(b) => Ok((MirOperand::Constant(MirConst::Bool(*b)), MirType::Bool)),
            // StringInterp is desugared to concat chains before MIR lowering
            ExprKind::StringInterp(_) => unreachable!("StringInterp should be desugared before MIR"),
            ExprKind::None => self.lower_none(expr),
            // Variable reference (or bare enum variant like None)
            ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => self.lower_ident(expr, name),
            ExprKind::Type(t) => Err(type_is_not_a_value(t)),

            ExprKind::Binary { op, left, right } => self.lower_binary(*op, left, right),

            // Unary operations (only !, &, * survive desugar)
            ExprKind::Unary { op, operand } => match self.tail_reads.remove(&expr.id) {
                Some(TailRead::View) => self.lower_payload_view(expr),
                Some(TailRead::Move(into)) => self.lower_moved_value(expr, into.as_deref()),
                None => {
                    let lowered = self.lower_unary(*op, operand)?;
                    if let (UnaryOp::Deref, MirOperand::Local(dst)) = (op, &lowered.0) {
                        self.note_pointee_view(expr, operand, *dst);
                    }
                    Ok(lowered)
                }
            },

            // Function call — direct or through closure
            ExprKind::Call { func, args } => self.lower_call(expr, func, args),

            // If expression (spec L1)
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => self.lower_if_expr(expr, cond, then_branch, else_branch.as_deref()),

            // Match expression (spec L2)
            ExprKind::Match { scrutinee, arms } => self.lower_match_expr(expr, scrutinee, arms),

            // Block expression
            ExprKind::Block(stmts) => self.lower_block(stmts),

            // Method call — operator methods from desugar become BinaryOp/UnaryOp,
            // type constructors become enum construction or static calls.
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => self.lower_method_call(expr, object, method, args),

            // Field access
            ExprKind::Field { .. } => self.lower_field_read(expr),

            // Dynamic field access: value.(expr) — CT49 resolves this to a
            // direct field access once `expr` is comptime-known. See
            // `comptime_field_name` for what counts as known.
            ExprKind::DynamicField { object, field_expr } => {
                self.lower_dynamic_field(expr, object, field_expr)
            }

            // Index access
            ExprKind::Index { .. } => self.lower_index_read(expr),

            // Array literal
            ExprKind::Array(elems) => self.lower_array(expr, elems),

            // Tuple literal
            ExprKind::Tuple(elems) if elems.is_empty() => self.lower_unit(),

            ExprKind::Tuple(elems) => self.lower_tuple(expr, elems),

            // Struct literal
            ExprKind::StructLit { comptime_fields, .. } if !comptime_fields.is_empty() => {
                Err(comptime_fields_not_written_out())
            }
            ExprKind::StructLit { name, fields, spread, .. } => {
                self.lower_struct_lit(expr, name, fields, spread.as_deref())
            }

            // If-let (if expr is Pattern { then } else { else })
            ExprKind::IfLet { expr: tested, pattern, then_branch, else_branch, else_binding } => {
                self.lower_if_let_expr(expr, tested, pattern, then_branch, else_branch.as_deref(), else_binding.as_deref())
            }

            // Pattern test (expr is Pattern) — evaluates to bool
            ExprKind::IsPattern { expr: inner, pattern } => self.lower_is_pattern(expr, inner, pattern),

            // ER16: `try` propagates; ER17: a block operand propagates per `try`.
            ExprKind::Try { expr: inner } => self.lower_try(expr.id, inner),

            // ER14: `r catch <binder> => <body>`.
            ExprKind::Catch { value, ref clause } => self.lower_catch(expr.id, value, clause),

            // OPT32: hand back what the slot held, and leave `none` in it.
            //
            // Rebuilt branch by branch rather than copied whole: a copy of the
            // option's own storage aliases the slot, and the write-back then
            // overwrites the value that was just read.
            ExprKind::Take { place } => self.lower_take(expr, place),

            // Presence predicate (postfix ?) — evaluates to bool.
            // Some/Ok tag is 0 (present/ok); None/Err tag is 1.
            ExprKind::IsPresent { expr: inner, .. } => self.lower_is_present(inner),

            // Unwrap (postfix !) - panic on None/Err
            ExprKind::Unwrap { expr: inner, message, bang } => {
                self.lower_unwrap(expr, inner, message.as_deref(), *bang)
            }

            // Null coalescing (a ?? b)
            ExprKind::NullCoalesce { value, default } => self.lower_null_coalesce(expr, value, default),

            // Range expression
            // A range *value* — `let r = 0..n`, `(0..n).map(f)`. `for i in 0..n`
            // and `s[a..b]` never reach here: both match the range in place,
            // above, and stay a fused loop and a substring.
            //
            // `Range<T>` is one ordinary stdlib struct (ctrl.ranges/R6), so the
            // literal is six field stores. It used to call a `range()` the
            // runtime never had, which is why a range bound to a name failed to
            // link at all (#920).
            ExprKind::Range { start, end, inclusive } => {
                self.lower_range(expr, start.as_deref(), end.as_deref(), *inclusive)
            }

            // Array repeat ([value; count])
            ExprKind::ArrayRepeat { value, count } => self.lower_array_repeat(expr, value, count),

            // Optional chaining (a?.b)
            ExprKind::OptionalField { object, field, .. } => self.lower_optional_field_read(expr, object, field),

            // Closure — synthesize a separate MIR function and emit ClosureCreate
            ExprKind::Closure { params, ret_ty, body } => self.lower_closure_expr(expr, params, ret_ty.as_ref(), body),

            // Task block — its body goes to the runtime as a carrying closure.
            ExprKind::Spawn { target, args, body, .. } => self.lower_spawn(expr, *target, args, body),

            // Cast
            ExprKind::Cast { expr: inner, ty } => self.lower_cast(expr.id, inner, ty),

            // Explicit lossy conversion (CV5–CV10).
            ExprKind::Convert { expr: inner, kind, .. } => self.lower_convert(expr.id, inner, *kind),

            // Using block — bracket the body with the context's install/teardown.
            // The two runtime contexts are independent (conc.async): Multitasking
            // starts the green scheduler, ThreadPool starts a bounded worker
            // pool. They used to emit the same call, so `using ThreadPool` spun
            // up a green scheduler that ThreadPool.spawn never looked at and the
            // `workers:` count was accepted and ignored (#686).
            ExprKind::UsingBlock { name, args, body } => self.lower_using_block(name, args, body),

            // With-as binding
            ExprKind::WithAs { bindings, body } => self.lower_with_as(bindings, body),

            // Unsafe block
            ExprKind::Unsafe { body } => self.lower_unsafe(body),

            // CF25: loop expression — allocate result slot for break-with-value
            ExprKind::Loop { body, label } => {
                let is_stmt = self.discards_value(expr);
                let lowered = self.lower_loop_expr(expr, body, label.as_deref())?;
                self.note_branch_value(expr, is_stmt, &lowered.0);
                Ok(lowered)
            }

            // Comptime expression — try compile-time evaluation (CC1)
            ExprKind::Comptime { body } => self.lower_comptime(body),

            // Select (channel multiplexing)
            ExprKind::Select { arms, is_priority } => self.lower_select(expr, arms, *is_priority),

            // Assert
            ExprKind::Assert { condition, message } => self.lower_assert(condition, message.as_deref()),

            // Check (like assert but continues)
            ExprKind::Check { condition, message } => self.lower_check(condition, message.as_deref()),
        }
    }

    /// An expression an earlier pass already answered: a C function used as
    /// a pointer, a folded `comptime` value, a literal converted in place.
    #[inline(never)]
    fn lower_already_known(&mut self, expr: &Expr) -> Option<Result<TypedOperand, LoweringError>> {
        if self.ctx.c_fn_pointers.contains(&expr.id) {
            return Some(self.lower_c_fn_pointer(expr));
        }
        // A `comptime` block or a call to a `comptime func`: the fold already
        // computed it, and the value is all that's left of it.
        if let Some(folded) = self.ctx.folded.nodes.get(&expr.id).cloned() {
            return Some(self.load_folded(&folded, expr.id));
        }
        if self.ctx.comptime_inline {
            if let Some(conv) = self.ctx.typed.and_then(|t| t.literal_conversions.get(&expr.id)) {
                return Some(self.lower_literal_conversion(conv));
            }
        }
        None
    }

    /// Which expression form we're walking, for the type-coverage report.
    /// A `node_types` miss records this, so `RASK_TRACE_TYPE_COVERAGE=1`
    /// says which forms the checker doesn't record rather than only how
    /// many (#725). No-op unless that variable is set.
    #[inline(never)]
    fn enter_expr_kind(&self, expr: &Expr) -> crate::fallback::KindScope {
        crate::fallback::set_current_kind(rask_ast::expr::expr_kind_name(&expr.kind));
        crate::fallback::set_current_detail(
            &self.parent_name,
            match &expr.kind {
                ExprKind::Ident(name) => name.as_str(),
                ExprKind::Field { field, .. } => field.as_str(),
                ExprKind::MethodCall { method, .. } => method.as_str(),
                _ => "",
            },
        );
        crate::fallback::KindScope
    }

    fn lower_if_expr(&mut self, expr: &Expr, cond: &Expr, then_branch: &Expr, else_branch: Option<&Expr>) -> Result<TypedOperand, LoweringError> {
        let is_stmt = self.discards_value(expr);
        let lowered = self.lower_if(cond, then_branch, else_branch, is_stmt)?;
        self.note_branch_value(expr, is_stmt, &lowered.0);
        Ok(lowered)
    }

    fn lower_match_expr(&mut self, expr: &Expr, scrutinee: &Expr, arms: &[rask_ast::expr::MatchArm]) -> Result<TypedOperand, LoweringError> {
        let is_stmt = self.discards_value(expr);
        let var = scrutinee.name().and_then(|n| {
            self.locals.get(n).map(|(id, ty)| (scrutinee.id, n.to_string(), *id, ty.clone()))
        });
        let outer = std::mem::replace(&mut self.matched_var, var);
        let names = self.save_names(arms.iter().flat_map(|a| a.pattern.bound_names()).collect());
        let outer_names = std::mem::replace(&mut self.arm_names, Some(names));
        let lowered = self.lower_match(scrutinee, arms, is_stmt);
        if let Some(names) = std::mem::replace(&mut self.arm_names, outer_names) {
            self.restore_names(names);
        }
        self.matched_var = outer;
        let lowered = lowered?;
        self.note_branch_value(expr, is_stmt, &lowered.0);
        Ok(lowered)
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_if_let_expr(
        &mut self,
        expr: &Expr,
        tested: &Expr,
        pattern: &Pattern,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
        else_binding: Option<&str>,
    ) -> Result<TypedOperand, LoweringError> {
        let is_stmt = self.discards_value(expr);
        let lowered = self.lower_if_let(tested, pattern, then_branch, else_branch, else_binding, is_stmt)?;
        self.note_branch_value(expr, is_stmt, &lowered.0);
        Ok(lowered)
    }

    fn lower_field_read(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        if self.ctx.field_reuses.contains(&expr.id) {
            return self.lower_field_move_out(expr, true);
        }
        // Through a pointer the pointee view is the whole story: a field
        // view rooted at `pn` in `pn.tags` would replace it with a view of
        // the pointer variable, which owns nothing.
        let read = if self.through_pointer(expr) {
            let read = self.read_pointer_place(expr)?;
            self.note_pointer_place_view(expr, &read.0);
            read
        } else {
            let ExprKind::Field { object, field, .. } = &expr.kind else { unreachable!("a field read") };
            let read = self.lower_field(expr, object, field)?;
            self.note_field_view(expr, &read.0);
            // `(*(*p)).v` reads the payload of a box reached through a raw
            // pointer: what it reads is the pointee's, as `(*p).v` is.
            if self.reaches_pointer(object) {
                self.note_pointer_place_view(expr, &read.0);
            }
            read
        };
        self.note_moving_part(expr, &read.0);
        Ok(read)
    }

    fn lower_index_read(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        if self.through_pointer(expr) {
            let read = self.read_pointer_place(expr)?;
            self.note_pointer_place_view(expr, &read.0);
            self.note_field_view(expr, &read.0);
            self.note_moving_part(expr, &read.0);
            return Ok(read);
        }
        let ExprKind::Index { object, index } = &expr.kind else { unreachable!("an index read") };
        let read = self.lower_index(expr, object, index)?;
        self.note_moving_part(expr, &read.0);
        Ok(read)
    }

    /// `()` is the unit value, and MIR spells unit `Void`. Lowered as an
    /// empty tuple it got a local of its own, which every "does this operand
    /// carry a value?" test downstream answered yes to: `return ()` out of a
    /// `void or E` function with an `ensure` handed the cleanup path a zero
    /// and the caller read a Result tag out of address 0.
    fn lower_unit(&mut self) -> Result<TypedOperand, LoweringError> {
        let local = self.builder.alloc_temp(MirType::Void);
        Ok((MirOperand::Local(local), MirType::Void))
    }

    fn lower_optional_field_read(&mut self, expr: &Expr, object: &Expr, field: &str) -> Result<TypedOperand, LoweringError> {
        let read = self.lower_optional_field(object, field)?;
        self.note_field_view(expr, &read.0);
        Ok(read)
    }

    fn lower_closure_expr(
        &mut self,
        expr: &Expr,
        params: &[rask_ast::expr::ClosureParam],
        ret_ty: Option<&TypeExpr>,
        body: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let carries = self.closure_carries(Some(expr.id));
        self.lower_closure(params, ret_ty, body, carries, Some(expr.id))
    }

    fn lower_int(&mut self, expr: &Expr, val: &i128, suffix: &Option<IntSuffix>) -> Result<TypedOperand, LoweringError> {
            // Suffixed literals carry their type explicitly. Unsuffixed
            // literals follow the type checker's inference (default i64).
            let ty = match suffix {
                Some(IntSuffix::I8) => MirType::I8,
                Some(IntSuffix::I16) => MirType::I16,
                Some(IntSuffix::I32) => MirType::I32,
                Some(IntSuffix::I64) => MirType::I64,
                Some(IntSuffix::U8) => MirType::U8,
                Some(IntSuffix::U16) => MirType::U16,
                Some(IntSuffix::U32) => MirType::U32,
                Some(IntSuffix::U64) | Some(IntSuffix::U64ByMagnitude) => MirType::U64,
                Some(IntSuffix::Isize) => MirType::isize_ty(self.ctx.target()),
                Some(IntSuffix::Usize) => MirType::usize_ty(self.ctx.target()),
                Some(IntSuffix::I128) | Some(IntSuffix::I128ByMagnitude) => MirType::I128,
                Some(IntSuffix::U128) | Some(IntSuffix::U128ByMagnitude) => MirType::U128,
                // An unsuffixed literal the checker didn't pin down takes the
                // language's own default rather than counting as a failure to
                // resolve — type.primitives/L1 says an integer literal
                // defaults to i64, the same answer the checker gives.
                None => {
                    // `let x: f64 = 1` — the checker settles the literal as a
                    // float, and the integer filter below dropped that answer
                    // and fell back to i64. An `Int` constant then went into
                    // an f64 slot and Cranelift's verifier hit `unreachable`,
                    // so a three-line program crashed the *compiler*. Take the
                    // checker's answer: the literal is a float, so is the
                    // constant.
                    let settled = self.ctx.lookup_node_type(expr.id);
                    if let Some(float_ty @ (MirType::F32 | MirType::F64)) = settled {
                        return Ok((
                            MirOperand::Constant(MirConst::Float(*val as f64)),
                            float_ty,
                        ));
                    }
                    settled
                        .filter(|t| matches!(t,
                            MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
                            | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
                            | MirType::I128 | MirType::U128))
                        .unwrap_or(MirType::I64)
                }
            };
            // A literal too big for `i64` gets `U64ByMagnitude` from the
            // lexer — that's about how it was *written*, not what it is. If
            // the checker settled the node at 128 bits, take that: otherwise
            // `let u: u128 = 18446744073709551615` came out a `u64` (#762).
            let ty = if matches!(
                suffix,
                None | Some(IntSuffix::U64ByMagnitude) | Some(IntSuffix::I128ByMagnitude)
            ) {
                match self.ctx.lookup_node_type(expr.id) {
                    Some(wide @ (MirType::I128 | MirType::U128)) => wide,
                    _ => ty,
                }
            } else {
                ty
            };
            // The token already holds the literal's own value at 128 bits,
            // so a wide slot just takes it. `MirConst::Int128` is a bit
            // pattern either way, which is what the one range `i128` can't
            // represent — a `u128` above `i128::MAX` — needs (#800).
            let konst = match ty {
                MirType::I128 | MirType::U128 => MirConst::Int128(*val),
                // Anything that doesn't fit a narrower slot was already
                // reported out of range by the checker.
                _ => MirConst::Int(*val as i64),
            };
            Ok((MirOperand::Constant(konst), ty))
        }

    fn lower_float(&mut self, expr: &Expr, val: &f64, suffix: &Option<FloatSuffix>) -> Result<TypedOperand, LoweringError> {
            // An unsuffixed literal takes the type the checker gave it
            // (type.primitives/L1). Calling it an `f64` outright left an
            // `f32` slot being filled with a double — harmless where the
            // callee's declared signature is on hand to convert against,
            // and not harmless through a closure, where the caller's own
            // argument types *are* the signature. `yield(1.5)` into a
            // `func(f32) -> bool` passed eight bytes, the callee read the
            // low four, and every f32 through a Sequence collected as 0
            // (#1243).
            //
            // The narrow one goes through a local of its own so the width
            // travels with the value: a bare `MirConst::Float` carries
            // none, and every reader that has no expected type to hand
            // defaults to f64.
            let ty = match suffix {
                Some(FloatSuffix::F32) => MirType::F32,
                Some(FloatSuffix::F64) => MirType::F64,
                None => self
                    .ctx
                    .lookup_raw_type(expr.id)
                    .map(|t| self.ctx.type_to_mir(&t))
                    .filter(|t| matches!(t, MirType::F32))
                    .unwrap_or(MirType::F64),
            };
            if ty == MirType::F32 {
                let local = self.builder.alloc_temp(MirType::F32);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: local,
                    rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Float(*val))),
                }));
                return Ok((MirOperand::Local(local), MirType::F32));
            }
            Ok((MirOperand::Constant(MirConst::Float(*val)), ty))
        }

    fn lower_binary(&mut self, op: BinOp, left: &Expr, right: &Expr) -> Result<TypedOperand, LoweringError> {
            // Short-circuit `&&`/`||`: evaluate rhs only if lhs doesn't decide
            // the result.
            if matches!(op, BinOp::And | BinOp::Or) {
                return self.lower_cond_value(|this, yes, no| this.lower_logic_to(op, left, right, yes, no));
            }

            let (left_op, left_ty) = self.lower_expr(left)?;
            let (right_op, right_ty) = self.lower_expr(right)?;
            let mir_op = lower_binop(op);
            // `x == v` with a `T?` on one side and a bare `T` on the other:
            // wrap the bare side, which is what every other position does
            // and what the interpreter answers (#834).
            let (left_op, right_op) = if matches!(mir_op, crate::operand::BinOp::Eq | crate::operand::BinOp::Ne) {
                match self.align_optional_compare(mir_op, left_op, &left_ty, right_op, &right_ty) {
                    super::OptionalCompare::Operands(l, r) => (l, r),
                    super::OptionalCompare::Answered(v) => return Ok((v, MirType::Bool)),
                }
            } else {
                (left_op, right_op)
            };
            let (left_op, right_op, left_ty) = self.widen_int_operands(&mir_op, left_op, &left_ty, right_op, &right_ty);
            let result_ty = binop_result_type(&mir_op, &left_ty);
            let result_local = self.builder.alloc_temp(result_ty.clone());

            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::BinaryOp {
                    op: mir_op,
                    left: left_op,
                    right: right_op,
                },
            }));

            Ok((MirOperand::Local(result_local), result_ty))
        }

    fn lower_dynamic_field(&mut self, expr: &Expr, object: &Expr, field_expr: &Expr) -> Result<TypedOperand, LoweringError> {
            let Some(name) = self.comptime_field_name(field_expr)? else {
                return Err(LoweringError::InvalidConstruct(
                    "the field name in `value.(expr)` has to be known at compile time — \
                     write a string literal, a `comptime { … }` block, or a `comptime for` \
                     binding's `.name`".into()
                ));
            };
            // Ordinary field lowering answers "field 0" for a name it can't
            // find, which is right nowhere and only safe because the checker
            // rejects `p.nope` long before. A name that arrived through the
            // unroller was never checked against anything, so a typo in
            // `p.(f.name)` would read the wrong field and say nothing. Check
            // it here, where the struct is known.
            self.check_dynamic_field_exists(object, &name)?;
            let synthetic = Expr {
                id: expr.id,
                span: expr.span,
                kind: ExprKind::Field { object: Box::new(object.clone()), field: name, reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0) },
            };
            self.lower_expr(&synthetic)
        }

    /// A test used as a value. A struct pattern or an or-pattern tests in
    /// several steps, so it takes the condition's jumps; anything else is
    /// one comparison.
    fn lower_is_pattern(&mut self, expr: &Expr, inner: &Expr, pattern: &Pattern) -> Result<TypedOperand, LoweringError> {
            if matches!(&pattern.kind, PatternKind::Struct { .. }) || super::match_lower::contains_or(pattern) {
                return self.lower_cond_value(|this, yes, no| this.lower_cond_to(expr, yes, no));
            }
            let (val, val_ty) = self.lower_scrutinee(inner)?;
            let niche = self.option_niche(inner, &val_ty);
            let matches = self.collect_branch_test(|this, fail| {
                this.emit_is_test(inner, &val, &val_ty, niche, pattern, fail).map(|_| ())
            })?;
            Ok((MirOperand::Local(matches), MirType::Bool))
        }

    fn lower_is_present(&mut self, inner: &Expr) -> Result<TypedOperand, LoweringError> {
            let (val, _ty) = self.lower_expr(inner)?;
            let niche = self.option_niche(inner, &_ty);
            let tag = self.emit_option_tag(&val, niche);
            let result = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Eq,
                    left: MirOperand::Local(tag),
                    right: MirOperand::Constant(MirConst::Int(0)),
                },
            }));
            Ok((MirOperand::Local(result), MirType::Bool))
        }

    fn lower_unwrap(&mut self, expr: &Expr, inner: &Expr, message: Option<&Expr>, bang: Span) -> Result<TypedOperand, LoweringError> {
            let (val, _inner_ty) = self.lower_expr(inner)?;
            let niche = self.option_niche(inner, &_inner_ty);
            let is_niche = niche.is_some();
            let tag_local = self.emit_option_tag(&val, niche);

            let ok_block = self.builder.create_block();
            let panic_block = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(tag_local),
                then_block: panic_block,
                else_block: ok_block,
            }));

            self.builder.switch_to_block(panic_block);
            // The panic is the `!`'s, so it reports the `!`'s line, whatever
            // line the operand started or ended on (ctrl.panic/S6, #1372).
            let operand_span = self.builder.current_span();
            self.builder.set_span(bang);

            // ER15: `!` panics *using* the error's `message()`, and
            // ctrl.panic/F3 wants the message to be a function of the
            // failing operation's operands. The operand here is the error,
            // it's in the slot we're standing on, and every error type has
            // a `message()` — so "was an error" alone threw away the one
            // thing the reader wanted (#1009).
            //
            // Reachability picked the method and queued its body;
            // naming it here instead is how `json.encode` once reached
            // codegen as a function nothing emits.
            // ER15's other half: `r! "msg"` says what to print instead.
            // The parser kept the string on the node and nothing here read
            // it, so native printed neither the override nor the fallback —
            // `panic at f.rk:2: ! on a value that was an error` where the
            // interpreter printed `panic: PORT must be a number` (#1257).
            // Built here, on the panic path only: `x! "no {key}"` costs a
            // formatted string only when it fails.
            if let Some(message) = message {
                let (text, _) = self.lower_expr(message)?;
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::native("panic".to_string()),
                    args: vec![text],
                }));
            } else if !self.lower_forced_error_panic(inner, &val)? {
                // No message to reach for: an absent `T?`, or an error
                // type whose `message()` has no body to instantiate.
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading("panic_unwrap"),
                    args: vec![MirOperand::Constant(crate::operand::MirConst::Int(
                        self.forced_operand_was_result(inner) as i64,
                    ))],
                }));
            }
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
            self.builder.set_span(operand_span);

            self.builder.switch_to_block(ok_block);
            let payload_ty = self.extract_payload_type(inner)
                .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:2073"));
            if self.ctx.field_reuses.contains(&expr.id) {
                if let Some(taken) = self.take_payload(expr, inner, &payload_ty, is_niche)? {
                    return Ok((MirOperand::Local(taken), payload_ty));
                }
            }
            let result_local = self.emit_option_payload(val, payload_ty.clone(), is_niche);
            let checked_payload = self.ctx.lookup_raw_type(expr.id);
            let shown = format!("{}!", Self::place_text(inner));
            self.note_forced_part(inner, result_local, checked_payload.as_deref(), expr.span, shown);
            Ok((MirOperand::Local(result_local), payload_ty))
        }

    /// `let a = o!` ahead of `o = …` (mem.parameters/PM7, #2566): the
    /// payload's bytes are taken out of `o` where it sits, as
    /// `lower_field_move_out` takes a field. Read as a plain payload, `a`
    /// was a view of `o`, and on a `mutate` parameter the slot was emptied
    /// only where `a` was handed on, after the refill, wiping out the new
    /// value. `None` when `o` has no address to take from.
    fn take_payload(&mut self, expr: &Expr, inner: &Expr, payload_ty: &MirType, is_niche: bool) -> Result<Option<LocalId>, LoweringError> {
        let Some((base, wrapper_ty)) = self.place_addr(inner)? else { return Ok(None) };
        let offset = if is_niche { 0 } else { rask_layout::payload_offset_of(&wrapper_ty, self.ctx.target()) };
        let size = rask_layout::size_of(payload_ty, self.ctx.target());
        let at = self.offset_address(base, MirOperand::Constant(MirConst::Int(offset as i64)));
        let dst = self.builder.alloc_temp(payload_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: crate::runtime_ops::field_take(),
            args: vec![MirOperand::Local(at), MirOperand::Constant(MirConst::Int(size as i64))],
        }));
        let path = format!("{}!", Self::place_text(inner));
        self.builder.note_field_move(dst, crate::FieldMove { path, at: expr.span, refilled: true, bound: None, walk: false });
        Ok(Some(dst))
    }

    /// What `name` reads as when it is a `comptime N` parameter here. The
    /// parameter shadows a module const of its name (whose value every
    /// function binds at entry), and a local shadows the parameter.
    pub(super) fn comptime_len_here(&self, name: &str) -> Option<usize> {
        let n = self.ctx.comptime_len(name)?;
        let shadowed = self.locals.get(name).is_some_and(|(l, _)| {
            !self.const_facts.contains_key(name) || !self.builder.is_const(*l)
        });
        (!shadowed).then_some(n)
    }

    /// The length of `[x; count]` when `count` is known at compile time: a
    /// literal, a `comptime N` parameter at this instance, or a module const
    /// that folds to an integer (`[0; N]`). A local of the same name as the
    /// const is not the const.
    fn constant_array_length(&self, count: &Expr) -> Option<u32> {
        match &count.kind {
            ExprKind::Int(n, _) => u32::try_from(*n).ok(),
            ExprKind::Ident(name) if self.comptime_len_here(name).is_some() => {
                self.comptime_len_here(name).and_then(|n| u32::try_from(n).ok())
            }
            ExprKind::Ident(name) => {
                let name = self.ctx.const_key_at(count.id).unwrap_or(name);
                let fact = self.const_facts.get(name)?;
                let still_the_const = self.locals.get(name).is_none_or(|(l, _)| self.builder.is_const(*l));
                match fact {
                    rask_ast::comptime_if::Fact::Int(n, _) if still_the_const => u32::try_from(*n).ok(),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// `array[i] = val` for every `i` below `len`, as a loop.
    ///
    /// One store per element made `[0u8; 1000000000]` a billion statements,
    /// and the compiler ran out of memory before anything could refuse it
    /// (#2055). Storing a value that is still needed afterwards is a copy to
    /// the release pass, so each turn takes a reference of its own, the way
    /// the unrolled stores do.
    /// What `[x; n]` stores in one slot: `x` itself when it copies, else a
    /// copy of it holding references of its own (`t = x; rc_inc_contents(t)`,
    /// which the release pass reads as a fresh value, not `x` handed on).
    fn slot_copy(&mut self, val: &MirOperand, array_ty: &MirType, copy_per_slot: bool) -> MirOperand {
        let (true, MirOperand::Local(src), MirType::Array { elem, .. }) = (copy_per_slot, val, array_ty) else {
            return val.clone();
        };
        let t = self.builder.alloc_temp((**elem).clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: t,
            rvalue: MirRValue::Use(MirOperand::Local(*src)),
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::RcIncContents { local: t, for_hand_off: false }));
        // A copy with references of its own: `[t; 3]` reads `t` and leaves
        // it where it was. Counted as a move, the second slot was "use of
        // moved value" (#2830).
        self.builder.note_copy_in(t);
        MirOperand::Local(t)
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_in_a_loop(
        &mut self,
        array: crate::LocalId,
        val: MirOperand,
        array_ty: &MirType,
        copy_per_slot: bool,
        elem_size: u32,
        inline: bool,
        len: u32,
    ) {
        let i = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: i,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        let check = self.builder.create_block();
        let body = self.builder.create_block();
        let done = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check }));

        self.builder.switch_to_block(check);
        let more = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: more,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(i),
                right: MirOperand::Constant(MirConst::Int(i64::from(len))),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(more),
            then_block: body,
            else_block: done,
        }));

        self.builder.switch_to_block(body);
        let value = self.slot_copy(&val, array_ty, copy_per_slot);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ArrayStore {
            base: array,
            index: MirOperand::Local(i),
            elem_size,
            inline,
            value,
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: i,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(i),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: check }));

        self.builder.switch_to_block(done);
    }

    /// A signed integer's magnitude: the value, negated when it's below zero.
    /// The negation is the ordinary checked one, so the minimum of a width,
    /// which has no positive counterpart, panics the way `-x` does (OV1).
    fn emit_signed_abs(&mut self, value: MirOperand, ty: MirType) -> TypedOperand {
        let result = self.builder.alloc_temp(ty.clone());
        let negative = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: negative,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: value.clone(),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        let negate = self.builder.create_block();
        let keep = self.builder.create_block();
        let done = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(negative),
            then_block: negate,
            else_block: keep,
        }));

        self.builder.switch_to_block(negate);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::UnaryOp { op: crate::operand::UnaryOp::Neg, operand: value.clone() },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done }));

        self.builder.switch_to_block(keep);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(value),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done }));

        self.builder.switch_to_block(done);
        (MirOperand::Local(result), ty)
    }

    fn lower_array_repeat(&mut self, expr: &Expr, value: &Expr, count: &Expr) -> Result<TypedOperand, LoweringError> {
            // Expand to a fixed-size array, the same as a literal.
            if let Some(len) = self.constant_array_length(count) {
                let (val, val_ty) = self.lower_expr(value)?;
                // Built at the checker's element type, as a literal is: the
                // value was coerced to the slot, so `[7; 3]` into `[i64?; 3]`
                // stores `7` with its tag and `[b; 2]` into `[i64; 2]` a
                // widened `b` (#2429).
                let node_ty = self.ctx.node_types.get(&expr.id).map(std::borrow::Cow::into_owned);
                let simd = matches!(node_ty, Some(rask_types::Type::SimdVector { .. }));
                let elem_ty = match node_ty {
                    Some(rask_types::Type::Array { elem, .. } | rask_types::Type::SimdVector { elem, .. }) => {
                        self.ctx.type_to_mir(&elem)
                    }
                    _ => val_ty.clone(),
                };
                let val = self.wrap_collection_element(&elem_ty, &val_ty, val);
                let val = self.widen_scalar_into(val, &elem_ty);
                // An element that moves (a tuple or array of strings, plain
                // data under VS11) can't be stored n times as itself: n slots
                // would share its one reference and the array's release would
                // free it n times. Each slot gets a copy with references of
                // its own, and the value itself is released where it dies.
                let copy_per_slot = self.ctx.lookup_raw_type(value.id).is_some_and(|t| !self.ctx.is_copy(&t));
                let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
                let inline = elem_ty.stored_inline_in_array();
                let array_ty = if simd {
                    MirType::SimdVector { elem: Box::new(elem_ty), lanes: len }
                } else {
                    MirType::Array { elem: Box::new(elem_ty), len }
                };
                let result_local = self.builder.alloc_temp(array_ty.clone());
                // The array starts here, as a literal does. The loop's stores
                // index at run time, so they can't say so themselves, and the
                // release pass never took the filled array for a value of its
                // own: its strings were never released.
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result_local }));
                if len <= REPEAT_UNROLLED_UP_TO {
                    for i in 0..len {
                        let value = self.slot_copy(&val, &array_ty, copy_per_slot);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                            addr: result_local,
                            offset: i * elem_size,
                            value,
                            store_size: elem_size,
                            field: None,
                        }));
                    }
                } else {
                    self.fill_in_a_loop(result_local, val, &array_ty, copy_per_slot, elem_size, inline, len);
                }
                return Ok((MirOperand::Local(result_local), array_ty));
            }

            // The checker refuses any other count (E0984).
            Err(LoweringError::InvalidConstruct(
                "an array repeat whose count isn't known at compile time reached lowering".to_string(),
            ))
        }

    /// `cast` is the cast expression itself: the checker's type for it is the
    /// target.
    /// `@embed_file("path")`: the file's text as a static string, or its
    /// bytes copied into a fresh `Vec<u8>`, whichever the checker gave it.
    fn lower_embed_file(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let ExprKind::EmbedFile { path, contents: Some(Ok(bytes)) } = &expr.kind else {
            return Err(LoweringError::InvalidConstruct("`@embed_file` reached lowering unread".into()));
        };
        if matches!(self.checked_type_of(expr), Some(Type::String)) {
            let text = String::from_utf8(bytes.clone()).map_err(|_| {
                LoweringError::InvalidConstruct(format!("embedded `{path}` isn't UTF-8"))
            })?;
            return Ok((MirOperand::Constant(MirConst::String(text)), MirType::Buffer));
        }
        let vec_ty = MirType::Container(crate::types::ContainerKind::Vec);
        let vec_local = self.builder.alloc_temp(vec_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(vec_local),
            func: FunctionRef::like("rask_bytes_to_vec", "bytes_to_vec"),
            args: vec![MirOperand::Constant(MirConst::Bytes(bytes.clone()))],
        }));
        Ok((MirOperand::Local(vec_local), vec_ty))
    }

    fn lower_cast(&mut self, cast: rask_ast::NodeId, expr: &Expr, ty: &TypeExpr) -> Result<TypedOperand, LoweringError> {
            // Interface object boxing: `value as any Interface`
            if let Some(boxed) = self.ctx.interface_casts.get(&cast).cloned() {
                let (val, concrete_mir_ty) = self.lower_expr(expr)?;
                let concrete = self.ctx.lookup_raw_type(expr.id).map(std::borrow::Cow::into_owned);
                let owns_value = self.box_owns_value(cast, &expr.kind);
                return self.emit_interface_box(val, &concrete_mir_ty, concrete.as_ref(), &boxed, owns_value);
            }

            let (val, source_ty) = self.lower_expr(expr)?;
            let target_ty = self.checked_mir_type(cast, "cast")?;

            // E18: `e as i64` on a fieldless enum extracts the discriminant.
            // An enum value is passed by address, so casting it directly
            // handed back the *address* — 140726462192184 where the tag was
            // wanted, and a different number every run. `& 0xFF` in a wire
            // encoder masks that into a plausible wrong byte, so a packed
            // instruction came out with an arbitrary opcode and nothing
            // crashed (#796). Read the tag the way `.discriminant()` does,
            // then cast that.
            let val = if matches!(source_ty, MirType::Enum(_)) && target_ty.is_int_like() {
                let tag_local = self.builder.alloc_temp(MirType::U16);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: tag_local,
                    rvalue: MirRValue::EnumTag { value: val },
                }));
                MirOperand::Local(tag_local)
            } else {
                val
            };

            let result_local = self.builder.alloc_temp(target_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Cast {
                    value: val,
                    target_ty: target_ty.clone(),
                },
            }));
            Ok((MirOperand::Local(result_local), target_ty))
        }

    /// `convert` is the conversion expression itself. The checker's type for
    /// it is the whole result: the target, or the target wrapped the way a
    /// conversion that can fail is (CV11, CV14–CV16).
    fn lower_convert(&mut self, convert: rask_ast::NodeId, expr: &Expr, kind: ConvertKind) -> Result<TypedOperand, LoweringError> {
            let (val, source_ty) = self.lower_expr(expr)?;
            let Some(checked) = self.ctx.lookup_raw_type(convert).map(std::borrow::Cow::into_owned) else {
                return Err(LoweringError::no_checked_type("conversion"));
            };
            let result_ty = self.ctx.type_to_mir(&checked);
            // A conversion's target is a number, never a wrapper itself, so a
            // wrapper here is the one the conversion added.
            let target = match &checked {
                rask_types::Type::Result { ok, .. } => (**ok).clone(),
                other => other.clone(),
            };
            let target_ty = self.ctx.type_to_mir(&target);
            let result_local = self.builder.alloc_temp(result_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Convert {
                    value: val,
                    source_ty,
                    target_ty,
                    kind,
                },
            }));
            Ok((MirOperand::Local(result_local), result_ty))
        }

    /// A block's value is what its last expression gave as the block
    /// ended, before the block's own `ensure`s run. Read in place after
    /// them, `{ mut r = f(); ensure { r = g() }; r }` gave `g()`'s value.
    /// Moved out first, an ensure that writes `r` writes the variable, and
    /// one that reads it is refused as reading a value given away, as with
    /// `return r`.
    pub(super) fn settle_block_value(&mut self, value: TypedOperand, depth: usize, span: Span) -> TypedOperand {
        let (MirOperand::Local(l), ty) = &value else { return value };
        if self.ensure_stack.len() <= depth {
            return value;
        }
        let t = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::new(MirStmtKind::Assign { dst: t, rvalue: MirRValue::Use(MirOperand::Local(*l)) }, span));
        // The temporary takes the value as `return r` would: without this
        // the variable still looked whole, and an ensure writing `r.a`
        // freed what the block's value held.
        self.builder.note_taking_temp(t);
        (MirOperand::Local(t), ty.clone())
    }

    fn lower_unsafe(&mut self, body: &[Stmt]) -> Result<TypedOperand, LoweringError> {
            self.lower_block(body)
        }

    fn lower_loop_expr(&mut self, expr: &Expr, body: &[Stmt], label: Option<&str>) -> Result<TypedOperand, LoweringError> {
            // The slot holds whatever `break v` puts in it, so its type is
            // the loop's own. Hardcoding I64 meant `break s` on a string
            // stored the pointer and read it back as a number —
            // `let w = loop { break s }` then printed 140728353807216 and
            // compared unequal to every string but itself.
            let result_ty = self
                .ctx
                .lookup_node_type(expr.id)
                .unwrap_or(MirType::I64);
            // The slot is the loop's own value, not a name the program
            // wrote: what each `break v` puts in it is handed on wherever
            // the loop's value goes. Named, the move check left it to the
            // views check, which follows only written names, so
            // `eat(loop { break match p { Full(items) => items … } })`
            // gave the caller's vector away unnoticed.
            let result_local = self.builder.alloc_temp(result_ty.clone());
            self.builder.note_branch_result(result_local);
            let loop_block = self.builder.create_block();
            let exit_block = self.builder.create_block();

            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: loop_block,
            }));
            self.builder.switch_to_block(loop_block);

            let ensure_depth = self.ensure_stack.len();
            self.loop_stack.push(LoopContext {
                label: label.as_ref().map(|s| s.to_string()),
                continue_block: loop_block,
                exit_block,
                result_local: Some(result_local),
                ensure_depth,
            });

            for stmt in body {
                self.lower_stmt(stmt)?;
            }
            // EN7: run loop-scoped ensures at iteration end
            self.emit_scope_cleanup(ensure_depth);
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: loop_block,
            }));

            self.loop_stack.pop();
            self.ensure_stack.truncate(ensure_depth);
            self.builder.switch_to_block(exit_block);

            Ok((MirOperand::Local(result_local), result_ty))
        }

    /// A literal its type builds (type.primitives/L9), in a program that runs
    /// while compiling: a call to the type's conversion with the literal.
    fn lower_literal_conversion(&mut self, conv: &rask_check::LiteralConversion) -> Result<TypedOperand, LoweringError> {
        let typed = self.ctx.typed.ok_or_else(|| LoweringError::InvalidConstruct("a literal conversion with no checked program".into()))?;
        let symbol = self
            .ctx
            .method_on(&rask_types::Type::Named(conv.ty), &conv.method)
            .filter(|c| c.func().is_some())
            .ok_or_else(|| {
                LoweringError::InvalidConstruct(format!(
                    "`{}.{}` has no body to run while compiling",
                    typed.types.type_name(conv.ty),
                    conv.method
                ))
            })?;
        let arg = match conv.value {
            rask_check::LiteralValue::Int(n) => MirOperand::Constant(MirConst::Int(n)),
            rask_check::LiteralValue::Float(x) => MirOperand::Constant(MirConst::Float(x)),
        };
        let ret_ty = self
            .signature(&symbol)
            .map(|s| s.ret_ty.clone())
            .ok_or_else(|| LoweringError::InvalidConstruct(format!("no signature for `{symbol}`")))?;
        let func = self.ctx.call_ref(symbol);
        let result = self.builder.alloc_temp(ret_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(result),
            func,
            args: vec![arg],
        }));
        Ok((MirOperand::Local(result), ret_ty))
    }

    /// A `comptime` block the fold has no value for. In a program that runs
    /// while compiling, that is its code. Otherwise every block is folded
    /// before lowering or the program doesn't compile, so reaching this means
    /// a block was made after the fold ran.
    fn lower_comptime(&mut self, body: &[Stmt]) -> Result<TypedOperand, LoweringError> {
        if self.runs_while_compiling() {
            return self.lower_block(body);
        }
        Err(LoweringError::InvalidConstruct(
            "a `comptime` block reached lowering without a value: it was made after \
             the compile-time fold ran, so nothing computed it"
                .to_string(),
        ))
    }

    /// A `comptime if` giving its block's value: the kept branch's value, or,
    /// running while compiling, the `if`'s.
    fn lower_comptime_if_value(&mut self, stmt: &Stmt, if_expr: &Expr) -> Result<TypedOperand, LoweringError> {
        if let Some(taken) = self.try_eval_comptime_if_locally(stmt) {
            return self.lower_block(taken);
        }
        if let Some(super::FoldedStmt::Branch(arm)) = self.ctx.folded.statements.get(&stmt.id) {
            let taken = rask_ast::comptime_if::parts(stmt)
                .and_then(|(_, then_branch, else_branch)| rask_ast::comptime_if::arm(then_branch, else_branch, *arm))
                .ok_or_else(|| LoweringError::InvalidConstruct("a settled `comptime if` has no branch to keep".to_string()))?;
            return self.lower_block(taken);
        }
        if self.runs_while_compiling() {
            return self.lower_expr(if_expr);
        }
        Err(LoweringError::InvalidConstruct(
            "a `comptime if` reached lowering unsettled: its condition depends on \
             something only an unrolled `comptime for` knows, and that isn't known here"
                .to_string(),
        ))
    }

    fn lower_ident(&mut self, expr: &Expr, name: &str) -> Result<TypedOperand, LoweringError> {
            // A dependency's const goes by its key, not the name as written;
            // a function's name used as a value reads no local.
            let Some(name) = self.ctx.value_key(expr.id, name) else {
                return self.lower_named_fn_value(expr)
                    .ok_or_else(|| LoweringError::UnresolvedVariable(name.to_string()));
            };
            // A `comptime N` parameter: the number this instance was made for.
            // It shadows a module const of the same name, not a local.
            if let Some(n) = self.comptime_len_here(name) {
                let ty = MirType::usize_ty(self.ctx.target());
                return Ok((MirOperand::Constant(MirConst::Int(n as i64)), ty));
            }
            // A module-level const with a non-literal initializer is emitted
            // on first use, not at every function's entry — everything below
            // then finds it in `locals` like any other binding.
            self.materialize_module_const(name)?;
            // #270: a scalar `mutate` param is a pointer — a bare read loads
            // the scalar through it (writes store through it; see stmt.rs).
            if let Some(sty) = self.meta(name).and_then(|m| m.scalar_through_ptr.clone()) {
                if let Some((id, _)) = self.locals.get(name).cloned() {
                    if let Some(cause) = self.ctx.move_cause(expr.id) {
                        self.builder.note_moving(id, cause);
                    }
                    if self.ctx.moving_reads.contains(&expr.id) {
                        if let Some(taken) = self.take_given_away(expr.id, id, name, &sty) {
                            return Ok(taken);
                        }
                    }
                    let tmp = self.builder.alloc_temp(sty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: tmp,
                        rvalue: MirRValue::Field {
                            base: MirOperand::Local(id),
                            field_index: 0,
                            byte_offset: Some(0),
                            access: FieldAccess::Sized(rask_layout::size_of(&sty, self.ctx.target())),
                        },
                    }));
                    return Ok((MirOperand::Local(tmp), sty));
                }
            }
            if let Some((id, ty)) = self.locals.get(name).cloned() {
                if let Some(cause) = self.ctx.move_cause(expr.id) {
                    self.builder.note_moving(id, cause);
                }
                // A `Local` box is known by the type at its use, whatever bound
                // it: a `let` and a parameter say so when bound, but a `for`
                // or pattern binding doesn't, and the task check missed one
                // used on both sides of a join (#2328).
                if self.ctx.lookup_raw_type(expr.id).is_some_and(|t| self.ctx.type_defs.holds_local_box(&t)) {
                    self.builder.note_local_box(id);
                }
                if self.ctx.moving_reads.contains(&expr.id) {
                    if let Some(taken) = self.take_given_away(expr.id, id, name, &ty) {
                        return Ok(taken);
                    }
                }
                Ok((MirOperand::Local(id), ty))
            } else if name == "None" {
                self.lower_none(expr)
            } else if let Some(folded) = self
                .ctx
                .folded
                .consts
                .get(name)
                .and_then(|node| self.ctx.folded.nodes.get(node))
                .cloned()
            {
                // A module const the fold computed.
                self.load_folded(&folded, expr.id)
            } else if let Some(fnval) = self.lower_named_fn_value(expr) {
                // Not a variable: a function's name used as a value. A generic
                // one names the copy monomorphization made for this use.
                Ok(fnval)
            } else {
                Err(LoweringError::UnresolvedVariable(name.to_string()))
            }
        }

    /// Variable `id` (`name`), read at `read`, given away where its slot
    /// isn't the frame's own: taken, the bytes go to a new local and the
    /// slot is left empty. `None` when the slot keeps the value. `ty` is the
    /// value's type: for a scalar `mutate` parameter, the type behind it.
    ///
    /// A variable the body reaches by address: a `for` body over a sequence
    /// moving one of the loop's variables. The frame still frees its own
    /// slot on every way out, and only the body knows the value left.
    /// `let n = eat(g); return n` freed `g` in `eat` and again in the frame.
    ///
    /// A `mutate` parameter given away whole: the slot is the caller's, and
    /// it is the caller's unwinding that releases what is in it. Read in
    /// place, the new owner and the slot both held the value, and a panic
    /// before the refill freed it twice (#1937). A container's slot holds
    /// its handle, and the handle is what's taken.
    ///
    /// Only a value that moves at this instance: a generic `T` read as
    /// `string` is a copy with a reference of its own, and taking the
    /// frame's too leaked one.
    pub(super) fn take_given_away(
        &mut self,
        read: rask_ast::NodeId,
        id: crate::LocalId,
        name: &str,
        ty: &MirType,
    ) -> Option<TypedOperand> {
        if self.ctx.lookup_raw_type(read).is_none_or(|t| self.ctx.is_copy(&t)) {
            return None;
        }
        if self.addressed_locals.contains(&id) {
            let taken = self.take_through_address(id, ty);
            self.builder.note_lent_take(taken, id);
            return Some((MirOperand::Local(taken), ty.clone()));
        }
        let held = self.builder.is_param(id)
            && self.meta(name).is_some_and(|m| {
                m.scalar_through_ptr.is_some()
                    || m.assigns_through
                        && matches!(
                            ty,
                            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)
                                | MirType::Array { .. } | MirType::Option(_) | MirType::Result { .. }
                        )
            });
        if !held {
            return None;
        }
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(id),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        let dst = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: crate::runtime_ops::field_take(),
            args: vec![
                MirOperand::Local(addr),
                MirOperand::Constant(MirConst::Int(rask_layout::size_of(ty, self.ctx.target()) as i64)),
            ],
        }));
        self.builder.note_lent_take(dst, id);
        Some((MirOperand::Local(dst), ty.clone()))
    }

    /// Take the value out of a variable the body reaches by address: the
    /// bytes go to a new local and the variable's own slot is left empty, so
    /// the frame that owns it releases nothing there.
    pub(super) fn take_through_address(&mut self, id: crate::LocalId, ty: &MirType) -> crate::LocalId {
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: addr, rvalue: MirRValue::Ref(id) }));
        let dst = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: crate::runtime_ops::field_take(),
            args: vec![
                MirOperand::Local(addr),
                MirOperand::Constant(MirConst::Int(rask_layout::size_of(ty, self.ctx.target()) as i64)),
            ],
        }));
        dst
    }

    /// Whether the field-and-index chain `place` names indexes a fixed
    /// array somewhere along it (`b[i]`, `s.grid[i].x`).
    fn reaches_fixed_element(&self, place: &Expr) -> bool {
        match &place.kind {
            ExprKind::Index { object, .. } => self.is_fixed_array(object) || self.reaches_fixed_element(object),
            ExprKind::Field { object, .. } => self.reaches_fixed_element(object),
            _ => false,
        }
    }

    fn lower_unary(&mut self, op: UnaryOp, operand: &Expr) -> Result<TypedOperand, LoweringError> {
            // `&a.b` / `&v[i]`: the field's or element's own address, not a
            // copy's. A variable's is `Ref` below, which also keeps a scalar
            // in memory so writes through the pointer land in it.
            if op == UnaryOp::Ref && matches!(operand.kind, ExprKind::Field { .. } | ExprKind::Index { .. }) {
                if let Some(addr) = self.pointee_field_address(operand)? {
                    return Ok((addr, MirType::Ptr));
                }
                if let Some(addr) = self.slot_field_address(operand) {
                    return Ok((addr, MirType::Ptr));
                }
                if let ExprKind::Index { object, index } = &operand.kind {
                    if self.is_vec(object) {
                        return self.vec_element_address(operand, object, index);
                    }
                }
                // A fixed array's element, or a field inside one, lives in
                // the array's own storage. Lowered as a value it was a copy:
                // `&b[0]` pointed at a temp, so `pb[0] = 9` left `b` alone
                // and `pb[1]` read whatever sat next to the temp (#2457).
                if self.reaches_fixed_element(operand) {
                    if let Some((at, _)) = self.place_slot(operand)? {
                        return Ok((MirOperand::Local(at), MirType::Ptr));
                    }
                }
            }
            // `&n` on a scalar `mutate` parameter: the parameter already holds
            // the caller's address. Read as a value it was a copy, and the
            // returned pointer missed every later write to the caller's `n`.
            if op == UnaryOp::Ref {
                if let ExprKind::Ident(name) = &operand.kind {
                    if self.meta(name).is_some_and(|m| m.scalar_through_ptr.is_some()) {
                        if let Some((id, _)) = self.locals.get(name).cloned() {
                            let addr = self.builder.alloc_temp(MirType::Ptr);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: addr,
                                rvalue: MirRValue::Use(MirOperand::Local(id)),
                            }));
                            return Ok((MirOperand::Local(addr), MirType::Ptr));
                        }
                    }
                }
            }
            let (operand_op, operand_ty) = self.lower_expr(operand)?;
            // `!mask` flips every lane (type.simd/K2).
            if let (UnaryOp::Not, MirType::SimdVector { elem, lanes }) = (op, &operand_ty) {
                return Ok(self.lane_not(&operand_op, elem, *lanes));
            }
            let (result_ty, rvalue) = match op {
                UnaryOp::Ref => {
                    let rv = match operand_op {
                        MirOperand::Local(id) => MirRValue::Ref(id),
                        _ => MirRValue::Use(operand_op),
                    };
                    (MirType::Ptr, rv)
                }
                // `own expr` heap-allocates (mem.owned) at the point of
                // evaluation — not just when the value happens to land in a
                // struct field or enum payload declared `Owned<T>` (#739).
                // `Heap(x)` allocates whatever the payload is, so the
                // result is the block's address and its type says so.
                //
                // A container payload keeps its kind: the handle sits at
                // the block's start, and `drop` has to free the vector as
                // well as the block.
                UnaryOp::Heap => {
                    let payload = self.heap_payload_ty(operand, &operand_ty);
                    let boxed = self.box_into_owned(operand_op, &payload);
                    return Ok((boxed, MirType::Heap(Box::new(payload))));
                }
                // `*p` on a raw pointer reads exactly the pointee: its width,
                // its sign and its register class. A full-word load read
                // "hello" through a `*u8` as 1869376613 instead of 101 (#696),
                // a zeroed word made an `*i16` holding -2 read as 65534, and
                // an integer load printed a `*f64` holding 2.5 as
                // 4612811918334231000 (#1091). `p.read()` goes through the
                // same load.
                UnaryOp::Deref if self.scalar_pointee(operand).is_some() => {
                    let want = self.scalar_pointee(operand).expect("just checked");
                    return Ok(self.emit_pointee_load(operand_op, want));
                }
                // `*b` on a `Heap<T>` reads the block. An aggregate lives
                // at an address anyway, so the block's address *is* the
                // value; everything else comes out of the block at the
                // payload's own width.
                UnaryOp::Deref if matches!(operand_ty, MirType::Heap(_)) => {
                    let MirType::Heap(payload) = &operand_ty else {
                        unreachable!("just matched")
                    };
                    let payload = payload.as_ref().clone();
                    // A relabelled box can't stand in for an optional: a
                    // later `tag(..)` or `??` would read the box's own address
                    // as the optional (`*hs ?? "-"` gave ""). Read into a
                    // temporary of the payload's type, it reads the block
                    // (see `assign_shapes::wraps`).
                    //
                    // A payload that copies (an `@copies` struct, a string)
                    // is read into its own temporary too, and that temporary
                    // is a copy: the box stays with its owner. Relabelled, the
                    // box itself went on under the payload's type, so the
                    // move check saw `let c = *hp` or `let x: Pair? = *hp`
                    // hand the box away, and the next `*hp` was E0800
                    // (#2523, #2662). A payload that moves is still the box's
                    // to the move check.
                    let copies = self
                        .ctx
                        .lookup_raw_type(operand.id)
                        .is_some_and(|t| self.ctx.is_copy(t.peel_heap()));
                    if matches!(payload, MirType::Option(_)) || (copies && payload.passed_by_address()) {
                        let dst = self.builder.alloc_temp(payload.clone());
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst,
                            rvalue: MirRValue::Use(operand_op),
                        }));
                        if copies {
                            self.builder.note_copy_in(dst);
                        }
                        return Ok((MirOperand::Local(dst), payload));
                    }
                    if payload.passed_by_address() {
                        return Ok((operand_op, payload));
                    }
                    (payload, MirRValue::Deref(operand_op))
                }
                // A raw pointer needs the load. An `Owned<T>` doesn't —
                // it's transparent (OW5), so the checker's type for the
                // pointee is `T` itself, not a `RawPtr`. Once `own` boxes an
                // aggregate (#739) its MIR type is `Ptr` too, same as a raw
                // pointer — the checker's type is what tells them apart. For
                // an aggregate pointee, the pointer's value already *is* the
                // address its fields live at (every aggregate is addressed
                // this way), so deref is a relabel, not a load; a real load
                // here read whatever address the value's first word happened
                // to look like (segfault on `(*owned_point).x`), #737.
                UnaryOp::Deref if matches!(operand_ty, MirType::Ptr | MirType::RawPtr) => {
                    if matches!(self.ctx.lookup_raw_type(operand.id).as_deref(), Some(rask_types::Type::RawPtr(_))) {
                        let access = self.pointee_size(operand).unwrap_or(1);
                        self.emit_pointer_check(&operand_op, false, access);
                    }
                    // The pointee: a raw pointer's checker type is the pointer,
                    // an `Owned<T>`'s is `T` itself. Sizing the pointer read
                    // `(*p).y` on a `*Pt` as a word load of the struct's bytes,
                    // then dereferenced those bytes as an address.
                    let pointee_mir_ty = self.ctx.lookup_raw_type(operand.id)
                        .map(|t| match &*t {
                            rask_types::Type::RawPtr(inner) => self.ctx.type_to_mir(inner),
                            other => self.ctx.type_to_mir(&other),
                        });
                    match pointee_mir_ty {
                        Some(ty) if ty.passed_by_address() => {
                            let rvalue = self.aggregate_at(operand_op, &ty);
                            (ty, rvalue)
                        }
                        // Loaded at the pointee's type: a `*Vec<i64>` read
                        // labelled with the pointer's type lost the vector's
                        // kind on the way out.
                        Some(ty) if ty != MirType::Void => (ty, MirRValue::Deref(operand_op)),
                        _ => (operand_ty.clone(), MirRValue::Deref(operand_op)),
                    }
                }
                UnaryOp::Deref => (operand_ty.clone(), MirRValue::Use(operand_op)),
                // mem.owned/OW3: `own e` moves the value to the heap and the
                // pointer is its representation from here on. A scalar needs
                // no box — it already fits the slot — so `box_into_owned`
                // hands it straight back, and `drop` on one frees nothing.
                UnaryOp::Not => (MirType::Bool, MirRValue::UnaryOp {
                    op: lower_unaryop(op),
                    operand: operand_op,
                }),
                _ => (operand_ty.clone(), MirRValue::UnaryOp {
                    op: lower_unaryop(op),
                    operand: operand_op,
                }),
            };

            let result_local = self.builder.alloc_temp(result_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue,
            }));

            Ok((MirOperand::Local(result_local), result_ty))
        }

    /// mem.unsafe: `transmute` keeps the bytes and changes the type.
    ///
    /// Two scalars are a register bitcast — float↔int moves between register
    /// files, int↔int of one width is nothing. Anything held in memory goes
    /// through memory: the bytes are copied into a slot of the target type, or
    /// the scalar is loaded straight out of the source's.
    ///
    /// It reads its argument and hands nothing on.
    ///
    /// The checker's size test runs on the generic body's types; this is where
    /// an instantiation gets judged, so the sizes are checked again here.
    fn lower_transmute(&mut self, value: MirOperand, from: MirType, to: MirType) -> Result<TypedOperand, LoweringError> {
        if rask_layout::size_of(&from, self.ctx.target()) != rask_layout::size_of(&to, self.ctx.target()) {
            return Err(LoweringError::InvalidConstruct(format!(
                "`transmute` from {from} ({} bytes) to {to} ({} bytes): the sizes differ",
                rask_layout::size_of(&from, self.ctx.target()),
                rask_layout::size_of(&to, self.ctx.target()),
            )));
        }
        if from == to {
            return Ok((value, to));
        }
        let result = self.builder.alloc_temp(to.clone());
        let stmt = match (from.passed_by_address(), to.passed_by_address()) {
            (false, false) => MirStmtKind::Assign {
                dst: result,
                rvalue: MirRValue::Bitcast { value, source_ty: from, target_ty: to.clone() },
            },
            (_, true) => MirStmtKind::Store {
                addr: result,
                offset: 0,
                value,
                store_size: rask_layout::size_of(&to, self.ctx.target()),
                field: None,
            },
            (true, false) => MirStmtKind::Assign { dst: result, rvalue: MirRValue::Deref(value) },
        };
        self.builder.push_stmt(MirStmt::dummy(stmt));
        // The bits are copied and the source stays the owner: a target that
        // would own them too is the program's undefined behaviour.
        self.builder.note_copy_in(result);
        Ok((MirOperand::Local(result), to))
    }

    fn lower_call(&mut self, expr: &Expr, func: &Expr, args: &[CallArg]) -> Result<TypedOperand, LoweringError> {
            if self.ctx.typed.is_some_and(|t| t.lanewise_calls.contains(&expr.id)) {
                return self.lower_lanewise_call(expr, args);
            }
            // `Id(5)` on a nominal newtype is the value, not a call — there
            // is no `Id` function to dispatch to (#445). A function or closure
            // that returns an `Id` is a call: the checker resolved it to one,
            // or it names a local.
            if let Some(name) = func.name() {
                if args.len() == 1
                    && self.ctx.call_targets.get(&expr.id).is_none()
                    && self.local_at(func).is_none()
                {
                    if let Some((op, ty)) =
                        self.lower_newtype_wrap(expr, Some(&args[0].expr))?
                    {
                        return Ok((op, ty));
                    }
                }
            }
            // `encode(v)` after `import json.encode` is `json.encode(v)`.
            if func.name().is_some() && self.local_at(func).is_none() {
                if let Some((module, function)) = self.ctx.module_function(expr.id) {
                    if module == "reflect" {
                        if let Some(done) = self.try_lower_reflect_call(expr.id, &function, args)? {
                            return Ok(done);
                        }
                    }
                    if let Some(done) = self.lower_expanded_module_call(expr, &module, &function, args)? {
                        return Ok(done);
                    }
                }
            }
            // The callee's signature says which arguments go by address
            // (`mutate`) and which wrapper layers each parameter declares.
            // A function value has no declaration to read, so its type is the
            // signature: the modes are part of it (type.functions/FT1).
            // A stand-in calls generics at its own type parameters, and no
            // copy of the callee is lowered under that symbol: the checker's
            // type for the callee is its signature, modes and all.
            let stand_in_sig: Option<super::FuncSig> = (self.ctx.stand_in
                && func.name().is_some() && !self.holds_a_value(func)
                && self.callee_sig(expr.id).is_none())
            .then(|| self.fn_type_sig(func.id, Some(expr.id)))
            .flatten();
            // The builtin `drop` has no call target and no checked type, but
            // it is declared `drop(take ptr: Heap)`: `drop(*hh)` moves the
            // payload out like any `take` argument, leaving `hh` to free an
            // empty box. Read in place, the payload was freed here and again
            // with `hh` (#2781).
            let builtin_drop = func.name() == Some("drop")
                && self.local_at(func).is_none()
                && self.ctx.call_target(expr.id).is_none();
            let callee_sig: Option<super::FuncSig> = self
                .value_call_sig(func)
                .or_else(|| self.callee_sig(expr.id).cloned())
                .or_else(|| stand_in_sig.clone())
                .or_else(|| builtin_drop.then(|| super::FuncSig { takes: vec![0], ..super::FuncSig::returning(MirType::Void) }));
            let callee_params: Vec<Option<Type>> = callee_sig
                .as_ref()
                .map(|s| s.param_tys.clone())
                .unwrap_or_default();
            let wb_mark = self.elem_writebacks.len();
            let mut arg_operands = Vec::new();
            let mut arg_mir_types = Vec::new();
            for (i, a) in args.iter().enumerate() {
                // A C function pointer goes through `lower_expr` (CB2).
                let (op, mir_ty) = if let (ExprKind::Closure { params, ret_ty, body }, false) =
                    (&a.expr.kind, self.ctx.c_fn_pointers.contains(&a.expr.id))
                {
                    let expected = self.expected_closure_param_tys(&callee_params, i);
                    let carries = self.closure_carries(Some(a.expr.id));
                    let lowered = self.lower_closure_expecting(
                        params, ret_ty.as_ref(), body,
                        carries, &expected, Some(a.expr.id),
                        super::closures::TaskRole::NotTask,
                    )?;
                    let (op, mir_ty) = lowered;
                    self.wrap_closure_arg(op, mir_ty, callee_params.get(i).and_then(|o| o.as_ref()))
                } else {
                    self.lower_arg_for_param(&a.expr, callee_sig.as_ref(), i)?
                };
                // TR5 boxing happens in lower_expr, at the value — doing
                // it again here wrapped the box in another box, and the
                // outer one had no concrete type to name its vtable after.
                arg_operands.push(op);
                arg_mir_types.push(mir_ty);
            }
            let lent: Vec<_> = args.iter().zip(arg_operands.iter().cloned()).collect();
            self.guard_disjoint_views(&lent);

            // Non-ident callees (field access, returned functions) and module
            // consts holding a function: lower the callee expression and emit
            // an indirect ClosureCall. A local is called through below.
            let named_function = func.name().filter(|_| {
                self.local_at(func).is_some() || !self.holds_a_value(func)
            });
            // A builtin is a name with no Rask body behind it. `skip`, `drop`
            // and `expect_fail` aren't reserved, so a program's own function
            // can take the name, and then it's that function that runs.
            let mut builtin = false;
            let callee = match named_function {
                Some(name) => {
                    // What the checker resolved, at this instance; the written
                    // name only for what has no body in Rask (a builtin).
                    self.ctx.call_target(expr.id).unwrap_or_else(|| {
                        builtin = true;
                        crate::Callee::Native(name.to_string())
                    })
                }
                _ => {
                    let callee_ty = self.ctx.lookup_raw_type(func.id).ok_or_else(|| LoweringError::no_checked_type("callee"))?;
                    let (_, modes) = self
                        .ctx
                        .callable_sig(&callee_ty, self.ctx.type_names)
                        .ok_or_else(|| LoweringError::InvalidConstruct(format!("internal compiler error: calling a `{callee_ty}`, which isn't a function")))?;
                    let (callee_op, _callee_ty) = self.lower_expr(func)?;
                    let callee_local = match callee_op {
                        MirOperand::Local(id) => id,
                        _ => {
                            let tmp = self.builder.alloc_temp(MirType::Ptr);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: tmp,
                                rvalue: MirRValue::Use(callee_op),
                            }));
                            tmp
                        }
                    };
                    let ret_ty = self.lookup_expr_type(expr).unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:885"));
                    let result_local = self.builder.alloc_temp(ret_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(result_local),
                        closure: callee_local,
                        args: arg_operands,
                        modes,
                    }));
                    self.flush_elem_writebacks(wb_mark);
                    return Ok((MirOperand::Local(result_local), ret_ty));
                }
            };

            // A local that holds a function value is called through it. The
            // checker's type for the callee says so; asking each binding site
            // to register its name instead missed one form after another — a
            // `for` element, a `T?` payload, a `with` binding, a `Sequence`
            // element (#869, #1151, #1241, #1421).
            if let Some((closure_local, ret_ty, modes)) = self.callable_local(func)? {
                let result_local = self.builder.alloc_temp(ret_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall {
                    dst: Some(result_local),
                    closure: closure_local,
                    args: arg_operands,
                    modes,
                }));
                self.flush_elem_writebacks(wb_mark);
                return Ok((MirOperand::Local(result_local), ret_ty));
            }

            let func_name = callee.native().unwrap_or_default();
            if builtin && func_name == "transmute" {
                let (Some(value), Some(from)) = (arg_operands.into_iter().next(), arg_mir_types.into_iter().next()) else {
                    return Err(LoweringError::InvalidConstruct("`transmute` takes one value".to_string()));
                };
                let Some(to) = self.lookup_expr_type(expr) else {
                    return Err(LoweringError::UnknownType(vec![("lower/expr: transmute target", expr.id.0)]));
                };
                return self.lower_transmute(value, from, to);
            }

            // mem.owned/OW3: `drop(p)` frees the box `own` allocated. Exactly
            // one box — a type that owns further boxes frees them itself, per
            // OW1/OW2's "consumed exactly once by the program".
            //
            // A scalar `Owned` was never boxed (it fits the slot already), so
            // there is nothing to free and this is where that ends. Anything
            // else lowering can't see as a box is left alone too: freeing a
            // stack address aborts the process, and refusing here would reject
            // shapes linearity should be judging instead.
            // todo()/unreachable() — desugar to panic() with descriptive message
            if builtin && (func_name == "todo" || func_name == "unreachable") {
                let prefix = if func_name == "todo" { crate::TODO_PANIC } else { crate::UNREACHABLE_PANIC };
                let msg = if let Some(MirOperand::Constant(MirConst::String(s))) = arg_operands.first() {
                    format!("{}: {}", prefix, s)
                } else {
                    prefix.to_string()
                };
                let msg_op = MirOperand::Constant(MirConst::String(msg));
                let result_local = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: FunctionRef::native("panic".to_string()),
                    args: vec![msg_op],
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
                let cont = self.builder.create_block();
                self.builder.switch_to_block(cont);
                return Ok((MirOperand::Local(result_local), MirType::I64));
            }


            // skip("reason") — set skip flag then unwind via rask_test_skip
            if builtin && func_name == "skip" {
                let msg_op = arg_operands.first().cloned()
                    .unwrap_or_else(|| MirOperand::Constant(MirConst::String("skipped".to_string())));
                let result_local = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: FunctionRef::reading("rask_test_skip"),
                    args: vec![msg_op],
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
                let cont = self.builder.create_block();
                self.builder.switch_to_block(cont);
                return Ok((MirOperand::Local(result_local), MirType::I64));
            }

            // expect_fail() — mark test as expecting failure (returns, not noreturn)
            if builtin && func_name == "expect_fail" {
                let result_local = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: FunctionRef::reading("rask_test_expect_fail"),
                    args: vec![],
                }));
                return Ok((MirOperand::Constant(MirConst::Int(0)), MirType::Void));
            }

            // expect_text(text, "…") — compare against the written literal
            // (std.testing/T21–T22). The call's position is its site id, so
            // the runner can map a reported text back to the call it rewrites.
            if builtin && func_name == "expect_text" {
                let actual = arg_operands.first().cloned()
                    .unwrap_or_else(|| MirOperand::Constant(MirConst::String(String::new())));
                let written = arg_operands.len() > 1;
                let expected = arg_operands.get(1).cloned()
                    .unwrap_or_else(|| MirOperand::Constant(MirConst::String(String::new())));
                let site = crate::expect_text_site(expr.span);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading("rask_test_expect_text"),
                    args: vec![
                        actual,
                        expected,
                        MirOperand::Constant(MirConst::Int(written as i64)),
                        MirOperand::Constant(MirConst::Int(site)),
                    ],
                }));
                return Ok((MirOperand::Constant(MirConst::Int(0)), MirType::Void));
            }

            // drop(p) — consume a `Heap<T>` (mem.heap/HP3): release what
            // the block holds, then free the block.
            //
            // The type is the whole test now. It used to be a flag on the
            // binding, because `Heap<T>` erases to `T` in the checker (HP5)
            // and lowering had no type that said "block" — so `drop` asked
            // whether the name had been bound to something that allocated,
            // and got it wrong for every payload that reached it through a
            // carrier (#1234, #1256).
            //
            // `ReleaseSlot` covers both halves of what a block can hold: an
            // aggregate spread across it, and a container handle sitting at
            // its start. A closure is neither and is released by the frame
            // that built it — a second release there is a double free.
            if builtin && func_name == "drop" {
                let arg_expr = args.first().map(|a| &a.expr);
                let heap_payload = arg_mir_types.first().and_then(|t| match t {
                    MirType::Heap(payload) => Some(payload.as_ref().clone()),
                    _ => None,
                });
                if let (Some(payload), Some(op)) = (heap_payload, arg_operands.first().cloned())
                {
                    let block = self.as_local(op);
                    // The check rejects a block that came out of a field: the
                    // aggregate's release owns it (#1202).
                    if let Some(e) = arg_expr {
                        let (root, fields) = Self::peel_field_path(e);
                        let path = root
                            .name()
                            .filter(|_| !fields.is_empty())
                            .map(|r| std::iter::once(r).chain(fields).collect::<Vec<_>>().join("."));
                        let raw = self.ctx.lookup_raw_type(e.id);
                        let defs = self.ctx.type_defs;
                        let ty = raw.as_ref().map(|t| defs.display_type_names(t).to_string()).unwrap_or_default();
                        // Freeing a box still holding a resource loses it;
                        // the check sees whether `mut c = *h` emptied it first.
                        let loses = raw
                            .as_ref()
                            .and_then(|t| t.heap_payload())
                            .filter(|p| defs.release_loses(p))
                            .map(|p| defs.display_type_names(p).to_string());
                        let loses_param = loses.as_ref().and(raw.as_ref()).and_then(|t| self.linear_param_in(t));
                        self.builder.note_hand_drop(crate::HandDrop { block, path, ty, loses, loses_param, at: e.span });
                    }
                    // One handle in the block — a vector, a map, a closure,
                    // a box — is freed by name; `rask_mono::drop_names` is
                    // the same table codegen releases a *field* by, which
                    // is the same question about the same handle. Anything
                    // else spread across the block is walked. Only this
                    // block's own payload counts: in `Heap<Heap<Vec>>` the
                    // block holds a Heap, which `ReleaseSlot` frees with
                    // everything under it.
                    let handle_free = arg_expr
                        .and_then(|e| self.ctx.lookup_raw_type(e.id))
                        .and_then(|t| {
                            let held = t.heap_payload().unwrap_or(&t);
                            rask_mono::drop_names::container_free_for(held, self.ctx.type_names, &self.ctx.handle_releases)
                                .map(str::to_string)
                        });
                    match handle_free {
                        Some(free_fn) => {
                            let handle = self.builder.alloc_temp(MirType::Ptr);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: handle,
                                rvalue: MirRValue::Deref(MirOperand::Local(block)),
                            }));
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                dst: None,
                                func: FunctionRef::releasing(free_fn),
                                args: vec![MirOperand::Local(handle)],
                            }));
                        }
                        None => {
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ReleaseSlot {
                                addr: block,
                                offset: 0,
                                ty: payload,
                            }));
                        }
                    }
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: FunctionRef::keeping("rask_free", &[0]),
                        args: vec![MirOperand::Local(block)],
                    }));
                } else if let Some(op) = arg_operands.first().cloned() {
                    // Anything else is released here by its type's own
                    // release, as `discard` does, so the free happens where
                    // the program wrote it and the link check sees it (#2266).
                    let local = self.as_local(op);
                    let ty = arg_expr.and_then(|e| self.ctx.lookup_raw_type(e.id));
                    if let Some(ty) = &ty {
                        self.note_carrier_loss(ty, "drop", expr.span);
                    }
                    if let Some(ty) = ty.filter(|t| !self.ctx.is_copy(t)) {
                        let cause = self.ctx.move_cause_of(&ty);
                        self.builder.note_moving(local, cause);
                    }
                    self.builder.push_stmt(MirStmt::new(MirStmtKind::Drop { local }, expr.span));
                    self.builder.note_free(expr.span, crate::FreedBy::Drop);
                }
                return Ok((MirOperand::Constant(MirConst::Int(0)), MirType::Void));
            }

            // Built-in variant constructors: Ok(v), Err(v), Some(v)
            match func_name {
                "Some" if self.is_niche_option_expr(expr) => {
                    // Niche: `Some(link)` is just the link value.
                    let val = arg_operands.into_iter().next()
                        .unwrap_or(MirOperand::Constant(MirConst::Int(0)));
                    let ty = self.ctx.lookup_node_type(expr.id)
                        .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:niche_some"));
                    return Ok((val, ty));
                }
                "Ok" | "Some" | "Err" => {
                    let tag = rask_stdlib::wrappers::wrapper_tag(func_name).unwrap_or(0) as i64;
                    // Derive the result MirType from type checker info if available.
                    // Fallback uses the payload's actual type so aggregate payloads
                    // get a correctly-sized stack slot.
                    let payload_ty = arg_mir_types.first().cloned().unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:1084"));
                    let fallback_ty = if func_name == "Some" {
                        MirType::Option(Box::new(payload_ty.clone()))
                    } else if func_name == "Ok" {
                        MirType::Result {
                            ok: Box::new(payload_ty.clone()),
                            err: Box::new(MirType::I64),
                        }
                    } else {
                        // Err
                        MirType::Result {
                            ok: Box::new(MirType::I64),
                            err: Box::new(payload_ty.clone()),
                        }
                    };
                    let result_ty = self.lookup_expr_type(expr)
                        .filter(|t| match t {
                            MirType::Result { .. } => true,
                            MirType::Option(_) => true,
                            _ => false,
                        })
                        .unwrap_or(fallback_ty);
                    let result_local = self.fresh_aggregate(result_ty.clone());
                    self.store_wrapper_tag(result_local, &result_ty, tag);
                    if let Some(payload) = arg_operands.into_iter().next() {
                        // The slot is sized by the wrapper's own arm, not by
                        // whatever the argument lowered to.
                        let arm_ty = match &result_ty {
                            MirType::Option(inner) => (**inner).clone(),
                            MirType::Result { err, .. } if func_name == "Err" => (**err).clone(),
                            MirType::Result { ok, .. } => (**ok).clone(),
                            _ => payload_ty,
                        };
                        self.store_wrapper_payload(result_local, &result_ty, payload, &arm_ty);
                    }
                    return Ok((MirOperand::Local(result_local), result_ty));
                }
                _ => {}
            }

            // A C macro's declaration says `_`: the type is this call's.
            let c_macro = self.ctx.c_macro_calls.get(&expr.id).cloned();
            let ret_ty = match &c_macro {
                Some(call) => c_macro_result(call, self.ctx.target()),
                None => self
                    .signature(&callee)
                    .or(stand_in_sig.as_ref())
                    .map(|s| s.ret_ty.clone())
                    .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:1156")),
            };

            let result_local = self.builder.alloc_temp(ret_ty.clone());

            let c_context = match &callee {
                crate::Callee::Extern(name) => self.ctx.c_contexts.get(name).map(|cc| (name.clone(), cc)),
                _ => None,
            };
            let arg_operands = match c_context {
                Some((name, cc)) => self.thread_context(&name, cc, arg_operands),
                None => arg_operands,
            };
            let mut func_ref = self.ctx.call_ref(callee);
            if let Some(sig) = stand_in_sig {
                func_ref.shape = Some(rask_stdlib::mir_metadata::CallShape::of_modes(
                    rask_stdlib::mir_metadata::Receiver::Absent,
                    &sig.takes,
                ));
            }
            func_ref.c_macro = c_macro.map(Box::new);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(result_local),
                func: func_ref,
                args: arg_operands,
            }));
            self.flush_elem_writebacks(wb_mark);

            Ok((MirOperand::Local(result_local), ret_ty))
        }

    /// CB3: a call to an extern whose callback takes a closure through its
    /// context pointer. The program passed the closure where the callback
    /// goes; C gets a trampoline there, and the closure as the context. The
    /// trampoline is entered the C way, finds the closure in the argument the
    /// context arrives as, and calls it with the rest.
    ///
    /// The closure was taken (`take`, by the checker's view of the extern),
    /// so this frame doesn't free it: C keeps it (CB5).
    fn thread_context(
        &mut self,
        extern_name: &str,
        cc: &rask_check::CContext,
        mut args: Vec<MirOperand>,
    ) -> Vec<MirOperand> {
        let closure = args[cc.spec.callback].clone();
        let tramp_name = format!("{}__ctx_{}_{}", self.parent_name, extern_name, self.closure_counter);
        self.closure_counter += 1;
        let tramp_id = self.ctx.fresh_func();

        let ret_ty = self.ctx.type_to_mir(&cc.ret);
        let mut tb = crate::BlockBuilder::new(tramp_id, tramp_name, ret_ty.clone());
        let params: Vec<crate::LocalId> = cc
            .c_params
            .iter()
            .enumerate()
            .map(|(i, t)| tb.add_param(format!("a{}", i), self.ctx.type_to_mir(t), rask_ast::ty::ParamMode::Borrow))
            .collect();
        let rest: Vec<MirOperand> = params
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != cc.spec.at)
            .map(|(_, p)| MirOperand::Local(*p))
            .collect();
        let dst = if ret_ty == MirType::Void { None } else { Some(tb.alloc_temp(ret_ty.clone())) };
        tb.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall { dst, closure: params[cc.spec.at], modes: vec![rask_ast::ty::ParamMode::Borrow; rest.len()], args: rest }));
        tb.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: dst.map(MirOperand::Local) }));
        let mut tramp = tb.finish();
        tramp.is_extern_c = true;
        self.synthesized_functions.push(tramp);

        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::FuncAddr(crate::Callee::Func(tramp_id)),
        }));
        args[cc.spec.callback] = MirOperand::Local(addr);
        args.insert(cc.spec.context, closure);
        args
    }

    /// `mut body = req.body` takes the field out of a value the frame holds
    /// in a variable of its own (mem.ownership/O12), where a `let` would view
    /// it: a second writable name for storage `req` still holds would make
    /// every write through one a write through both. Whether the frame owns
    /// `req` outright is the ownership check's to say; it refuses the take
    /// where `req` was lent.
    pub(super) fn mut_takes_field(&self, init: &Expr) -> bool {
        if !matches!(init.kind, ExprKind::Field { .. }) || self.ctx.field_reuses.contains(&init.id) {
            return false;
        }
        let Some(ty) = self.ctx.lookup_raw_type(init.id) else { return false };
        let views = self.ctx.declared_moves(init.id)
            && !self.ctx.is_copy(&ty)
            && !self.ctx.type_defs.is_linear_value(&ty)
            && !self.ctx.is_link_type(&ty)
            && !self.ctx.copied_reads.contains(&init.id);
        if !views || self.through_pointer(init) {
            return false;
        }
        // A name that is itself a view (`let r = v[0]`) holds no part of its
        // own to give up.
        let (base, _) = Self::peel_field_path(init);
        let ExprKind::Ident(root) = &base.kind else { return false };
        let owned_shape = matches!(self.locals.get(root), Some((_, MirType::Struct(_) | MirType::Tuple(_))));
        owned_shape && self.viewing_local(base).is_none() && self.lower_place_chain(init).is_some()
    }

    /// A field read that moves the value out: `let old = self.memtable`
    /// before `self.memtable = Memtable.new()` (mem.parameters/PM7).
    ///
    /// The ownership pass marks it (`field_reuses`), and marks the refill so
    /// the slot isn't released there. The read itself goes through
    /// `rask_field_take`, which copies the bytes like any read but hands them over:
    /// the frame owns what came back and frees it, where a plain read would
    /// be a view of a slot that is about to hold something else.
    pub(super) fn lower_field_move_out(&mut self, expr: &Expr, refilled: bool) -> Result<TypedOperand, LoweringError> {
        let ExprKind::Field { object, field, .. } = &expr.kind else {
            unreachable!("lower_field_move_out is only called on a field read");
        };
        // The field's own slot: on a local, its offset from the local; behind
        // an element or a pointer (`rows[i].items`), its offset from where
        // that place lives. Read as a plain field, the element's copy went to
        // `old` while the refill skipped its release, and nothing freed it.
        let (addr, fty, fsize) = if let Some((base, offset, fty, fsize)) = self.lower_place_chain(expr) {
            let at = self.offset_address(MirOperand::Local(base), MirOperand::Constant(MirConst::Int(offset as i64)));
            (at, fty, fsize)
        } else {
            let Some((base, base_ty)) = self.place_addr(object)? else {
                return self.lower_field(expr, object, field);
            };
            let Some((foff, fty, fsize)) = self.field_offset_ty_size(&base_ty, field) else {
                return self.lower_field(expr, object, field);
            };
            let at = self.offset_address(base, MirOperand::Constant(MirConst::Int(foff as i64)));
            (at, fty, fsize)
        };
        // Which container a field is decides its free. Where the layout only
        // says `Ptr`, it comes from the checker's type.
        let ty = match (&fty, self.ctx.lookup_raw_type(expr.id)) {
            (MirType::Ptr, Some(t)) => self.ctx.type_to_mir(&t),
            _ => fty.clone(),
        };
        let size = fsize;
        let dst = self.builder.alloc_temp(ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: crate::runtime_ops::field_take(),
            args: vec![
                MirOperand::Local(addr),
                MirOperand::Constant(MirConst::Int(size as i64)),
            ],
        }));
        let (root, fields) = Self::peel_field_path(expr);
        if let Some(root) = root.name() {
            let path = std::iter::once(root).chain(fields).collect::<Vec<_>>().join(".");
            self.builder.note_field_move(dst, crate::FieldMove { path, at: expr.span, refilled, bound: None, walk: false });
        }
        Ok((MirOperand::Local(dst), fty))
    }

    /// A value going into a binding: `mut x = e`, `x = e` (`into` is `x`).
    ///
    /// `rest = *next` on a `Heap` of something that owns parts moves the
    /// payload out of the block. Read as a place, `*next` is the block's
    /// address, and `rest` became a name for the block: nothing freed it once
    /// the walk moved on, one leaked block per list cell. The payload's bytes
    /// are taken out instead and the block left zeroed, so the block goes
    /// with whoever holds `next` and releases as an empty block.
    pub(super) fn lower_moved_value(&mut self, expr: &Expr, into: Option<&str>) -> Result<TypedOperand, LoweringError> {
        let ExprKind::Unary { op: UnaryOp::Deref, operand } = &expr.kind else {
            self.mark_box_tails(expr, &TailRead::Move(into.map(str::to_string)));
            return self.lower_expr(expr);
        };
        let moves = self
            .ctx
            .lookup_raw_type(expr.id)
            .is_some_and(|t| !self.ctx.is_copy(&t));
        if !moves {
            return self.lower_expr(expr);
        }
        // Only a box this function owns outright gives its payload up
        // (mem.ownership/O12, O14). One it was lent, one reached through a
        // `mutate` parameter, a field or an element goes back whole, so the
        // read stays a view and the ownership check refuses taking it.
        // The walk `rest = *next` or `h.t = *n`, with the box inside what
        // the assignment writes over, takes from the box and writes over it
        // in the same step: the hole goes with the old value. `into` is the
        // variable the assignment writes into; the ownership check confirms
        // the write covers the box (`h.u = *n` doesn't).
        // A box a call just made (`*mk()`, `*hb.clone()`) is this
        // expression's alone: the payload leaves it and the empty block is
        // freed with the temporary.
        let fresh = matches!(operand.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. });
        // `**hh` takes from the box inside `hh`'s block: owned outright when
        // `hh` is, and `hh` keeps the emptied inner box.
        let mut owner = &**operand;
        while let Some(inner) = self.heap_deref_operand(owner) {
            owner = inner;
        }
        let local = owner.name().and_then(|n| self.locals.get(n)).map(|&(id, _)| id);
        let outright = fresh || local.is_some_and(|id| !self.builder.reads_elsewhere(id));
        // The box named in place, `rest.next!` or `h.t.a!`, is inside
        // whatever the path starts at.
        let place_root = match local {
            Some(id) => self.builder.view(id).map(|v| v.root.clone()),
            None => self.box_place_root(operand).filter(|n| self.locals.contains_key(*n)).map(str::to_string),
        };
        let walk = !outright && into.is_some_and(|into| place_root.as_deref() == Some(into));
        if !outright && !walk {
            return self.lower_payload_view(expr);
        }
        let (block, block_ty) = self.lower_expr(operand)?;
        let MirType::Heap(payload) = block_ty else {
            return self.lower_expr(expr);
        };
        // A one-word payload (a `Heap`, a `Vec`) is taken out the same way.
        // Read as a plain copy, the box and the new owner both freed it
        // (#2657).
        let payload = *payload;
        let size = rask_layout::size_of(&payload, self.ctx.target());
        let dst = self.builder.alloc_temp(payload.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: crate::runtime_ops::field_take(),
            args: vec![block, MirOperand::Constant(MirConst::Int(size as i64))],
        }));
        // The box is empty until a new payload goes in: reading `*hb` again
        // is reading a moved-out part, as `p.f` is after `mut x = p.f`.
        if self.box_place_root(operand).is_some_and(|n| self.locals.contains_key(n)) {
            let path = format!("*{}", Self::place_text(operand));
            self.builder.note_field_move(dst, crate::FieldMove { path, at: expr.span, refilled: false, bound: None, walk });
        }
        Ok((MirOperand::Local(dst), payload))
    }

    /// A value that comes out of a branch, `let c = if k { *h1 } else { *h2 }`,
    /// takes each `*hb` it can come from the way the binding takes a bare
    /// one: a view for `let`, the payload moved out for `mut` or a move.
    /// Lowered as a plain read, the branch handed the box itself on, so the
    /// `if` moved `h1` on one path and `h2` on the other (#2646).
    fn mark_box_tails(&mut self, expr: &Expr, read: &TailRead) {
        match &expr.kind {
            ExprKind::Unary { op: UnaryOp::Deref, .. } => {
                self.tail_reads.insert(expr.id, read.clone());
            }
            ExprKind::Block(stmts) => {
                if let Some(rask_ast::stmt::Stmt { kind: rask_ast::stmt::StmtKind::Expr(tail), .. }) = stmts.last() {
                    self.mark_box_tails(tail, read);
                }
            }
            ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => {
                self.mark_box_tails(then_branch, read);
                if let Some(e) = else_branch {
                    self.mark_box_tails(e, read);
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.mark_box_tails(&arm.body, read);
                }
            }
            _ => {}
        }
    }

    /// The variable a box named in place starts at: `hb`, `s.h`, `rest.next!`.
    fn box_place_root<'e>(&self, operand: &'e Expr) -> Option<&'e str> {
        self.box_place_base(operand).name()
    }

    /// Where the place a box sits in starts: `h` for `h.t.a!`, and for
    /// `*hh`, the box inside `hh`'s block. Stopping at the inner `*`, a
    /// `**hh` had no root: the payload was neither moved out nor tracked as
    /// a view, so `*h1 = **hh` copied it into a second owner.
    fn box_place_base<'e>(&self, mut e: &'e Expr) -> &'e Expr {
        loop {
            e = match &e.kind {
                ExprKind::Unwrap { expr: inner, .. } => inner,
                ExprKind::Field { object, .. } => object,
                _ => match self.heap_deref_operand(e) {
                    Some(inner) => inner,
                    None => return e,
                },
            };
        }
    }

    /// `let c = *hb` on a `Heap` of something that owns parts borrows the
    /// payload where the block keeps it (mem.heap/HP3), as `let c = s.v`
    /// borrows a field: `c` reads the block in place, `hb` still owns and
    /// frees it, and the views check holds `hb` still while `c` lives.
    /// Lowered as the box itself under the payload's type, `c` was a second
    /// owner of the block; taken out (`lower_moved_value`), it emptied the
    /// box behind its owner's back (#2513).
    pub(super) fn lower_payload_view(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let ExprKind::Unary { op: UnaryOp::Deref, operand } = &expr.kind else {
            self.mark_box_tails(expr, &TailRead::View);
            return self.lower_expr(expr);
        };
        if matches!(operand.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) {
            return self.lower_moved_value(expr, None);
        }
        let Some(ty) = self.ctx.lookup_raw_type(expr.id) else { return self.lower_expr(expr) };
        let base = self.box_place_base(operand);
        let named = base.name().filter(|n| self.locals.contains_key(*n)).map(str::to_string);
        // A box an element holds (`*v[0]`, `*m["a"]`) is lent with the
        // element: the payload is on the element's loan.
        if named.is_none() && !matches!(base.kind, ExprKind::Index { .. }) {
            return self.lower_expr(expr);
        }
        // A `@resource` payload is lent like any other: `let c = *hc` reads
        // it in place, and only a move (`mut c = *hc`) takes it out. Handed
        // to plain lowering, `*hc` stood for the box itself, so `c.close()`
        // consumed the box and leaked its block (#2782).
        if self.ctx.is_copy(&ty) {
            return self.lower_expr(expr);
        }
        let (block, block_ty) = self.lower_expr(operand)?;
        let MirType::Heap(payload) = block_ty else {
            return self.lower_expr(expr);
        };
        let payload = *payload;
        let (root, path, kind) = match named {
            Some(root) => (root, Self::place_text(operand), crate::ViewKind::Payload),
            None => {
                let lent = match &block {
                    MirOperand::Local(b) => self.builder.view(*b).cloned(),
                    _ => None,
                };
                // Not on a loan (an element the container doesn't lend):
                // `*b` on a block of an aggregate is the block's address.
                let Some(lent) = lent else { return Ok((block, payload)) };
                (lent.root, lent.path, lent.kind)
            }
        };
        let size = rask_layout::size_of(&payload, self.ctx.target());
        let dst = self.builder.alloc_temp(payload.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Field { base: block, field_index: 0, byte_offset: Some(0), access: FieldAccess::for_field(&payload, size as u32) },
        }));
        let view = crate::View {
            path: format!("*{path}"),
            root,
            ty: self.ctx.type_defs.display_type_names(&ty).to_string(),
            at: expr.span,
            bound: None,
            mutable: false,
            kind,
            bound_out_of: None,
            by_instance: self.ctx.moves_by_instance(expr.id),
            owed: self.ctx.type_defs.release_loses(&ty).then(|| self.ctx.type_defs.display_type_names(&ty).to_string()),
        };
        self.builder.note_view(dst, view);
        self.expr_views.insert(expr.id, dst);
        Ok((MirOperand::Local(dst), payload))
    }

    /// `*p` on a raw pointer to a value that moves reads it where it lies:
    /// whatever `p` points at still owns it and frees it. So the read is a
    /// view, and handing it to a `take`, binding it `mut` or returning it
    /// is refused, as for an element a container lends. Taken as an owned
    /// value, `ns.push(unsafe *p)` left two owners of one buffer (#2805).
    fn note_pointee_view(&mut self, expr: &Expr, operand: &Expr, dst: LocalId) {
        let Some(rask_types::Type::RawPtr(inner)) = self.ctx.lookup_raw_type(operand.id).as_deref().cloned() else { return };
        if self.ctx.is_copy(&inner) {
            return;
        }
        let pointer = Self::place_text(operand);
        let view = crate::View {
            path: format!("*{pointer}"),
            root: pointer,
            ty: self.ctx.type_defs.display_type_names(&inner).to_string(),
            at: expr.span,
            bound: None,
            mutable: false,
            kind: crate::ViewKind::Pointee,
            bound_out_of: None,
            by_instance: self.ctx.moves_by_instance(expr.id),
            owed: None,
        };
        self.builder.note_view(dst, view);
        self.expr_views.insert(expr.id, dst);
    }

    /// `(*p).tags`, `p.tags` or `p[i]` read straight through a raw pointer
    /// lands in a temporary holding the part where it lies, which the
    /// pointee still owns: a view of it, as `(unsafe *p).tags` is. Without
    /// one, `unsafe { (*p).tags }` returned the vec and both owners freed
    /// it (#2845).
    fn note_pointer_place_view(&mut self, expr: &Expr, op: &MirOperand) {
        let MirOperand::Local(dst) = op else { return };
        if !self.builder.is_temp(*dst) || self.builder.view(*dst).is_some() {
            return;
        }
        let Some(ty) = self.ctx.lookup_raw_type(expr.id) else { return };
        if self.ctx.is_copy(&ty) || self.ctx.is_link_type(&ty) {
            return;
        }
        let mut pointer = expr;
        loop {
            pointer = match &pointer.kind {
                ExprKind::Unary { op: UnaryOp::Deref, operand } => operand,
                ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => object,
                _ => break,
            };
            if matches!(self.ctx.lookup_raw_type(pointer.id).as_deref(), Some(rask_types::Type::RawPtr(_))) {
                break;
            }
        }
        let view = crate::View {
            path: Self::place_text(expr),
            root: Self::place_text(pointer),
            ty: self.ctx.type_defs.display_type_names(&ty).to_string(),
            at: expr.span,
            bound: None,
            mutable: false,
            kind: crate::ViewKind::Pointee,
            bound_out_of: None,
            by_instance: self.ctx.moves_by_instance(expr.id),
            owed: None,
        };
        self.builder.note_view(*dst, view);
        self.expr_views.insert(expr.id, *dst);
    }

    /// `expr` is a field read that landed in temporary `op`: when the
    /// field isn't Copy, the temporary is a view of it (mem.borrowing/S1),
    /// which the ownership check follows.
    /// A linear field or element read (`p.a`, `v[i]` of resources) moves
    /// the part out wherever its value is handed on; any other read copies
    /// or is a view. The ownership check reads this to tell `let x = p.a`
    /// from `let n = p.id`, and to refuse handing on a part of something
    /// the frame doesn't own.
    fn note_moving_part(&mut self, expr: &Expr, op: &MirOperand) {
        let MirOperand::Local(t) = op else { return };
        if !matches!(expr.kind, ExprKind::Field { .. } | ExprKind::Index { .. }) || !self.builder.is_temp(*t) {
            return;
        }
        if self.ctx.lookup_raw_type(expr.id).is_some_and(|ty| self.ctx.type_defs.is_linear_value(&ty)) {
            self.builder.note_moving_part(*t, Self::place_text(expr));
        }
    }

    /// `w.h`, `(*h).a`, `*hh`, `*vs[0]`: fields and box payloads down from a
    /// local or from a value something lends.
    fn box_path_of_name(&self, expr: &Expr) -> bool {
        // A value already lent from somewhere: an element (`vs[0]` in
        // `(**vs[0]).v`) or a field view.
        if self.viewing_local(expr).is_some() {
            return true;
        }
        match &expr.kind {
            ExprKind::Field { object, .. } => self.box_path_of_name(object),
            ExprKind::Unary { op: UnaryOp::Deref, operand } => {
                matches!(self.ctx.lookup_node_type(operand.id), Some(MirType::Heap(_))) && self.box_path_of_name(operand)
            }
            ExprKind::Ident(n) => self.locals.contains_key(n),
            _ => false,
        }
    }

    /// A field or element path as written, for messages: `p.a`, `v[i].c`.
    pub(super) fn place_text(expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Ident(n) => n.to_string(),
            ExprKind::Field { object, field, .. } => format!("{}.{field}", Self::place_text(object)),
            ExprKind::OptionalField { object, field, .. } => format!("{}?.{field}", Self::place_text(object)),
            ExprKind::Unwrap { expr: inner, .. } => format!("{}!", Self::place_text(inner)),
            ExprKind::NullCoalesce { value, .. } => format!("({} ?? …)", Self::place_text(value)),
            // `(**hh)`, not `(*(*hh))`.
            ExprKind::Unary { op: UnaryOp::Deref, operand } => match &operand.kind {
                ExprKind::Unary { op: UnaryOp::Deref, .. } => {
                    let inner = Self::place_text(operand);
                    format!("(*{})", inner.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or(&inner))
                }
                _ => format!("(*{})", Self::place_text(operand)),
            },
            ExprKind::Index { object, index } => {
                let i = match &index.kind {
                    ExprKind::Int(n, _) => n.to_string(),
                    ExprKind::Ident(n) => n.to_string(),
                    _ => "…".to_string(),
                };
                format!("{}[{i}]", Self::place_text(object))
            }
            ExprKind::If { .. } | ExprKind::IfLet { .. } => "(if …)".to_string(),
            ExprKind::Match { .. } => "(match …)".to_string(),
            _ => "…".to_string(),
        }
    }

    fn note_field_view(&mut self, expr: &Expr, op: &MirOperand) {
        let MirOperand::Local(t) = op else { return };
        if !matches!(expr.kind, ExprKind::Field { .. } | ExprKind::OptionalField { .. }) || !self.builder.is_temp(*t) {
            return;
        }
        let Some(ty) = self.ctx.lookup_raw_type(expr.id) else { return };
        // `a.profile?.nickname` wraps the field in a fresh `T?`: what it
        // reads is the field, so a `string` there is a copy.
        let read = match expr.kind {
            ExprKind::OptionalField { .. } => ty.as_option().unwrap_or(&ty),
            _ => &ty,
        };
        // A link copies. A field of type `T` is judged by the generic body,
        // which can't tell. One the body copies and this instance moves (a
        // `Pair<T>` field at `T = i128`) is a view here, blamed on the call
        // (type.generics/G1b).
        let by_instance = self.ctx.moves_by_instance(expr.id);
        if !(self.ctx.declared_moves(expr.id) || by_instance) || self.ctx.is_copy(read) || self.ctx.is_link_type(&ty) {
            return;
        }
        // The receiver of a `.clone()` that is a byte copy stands in for the
        // call: what it reads is a copy.
        if self.ctx.copied_reads.contains(&expr.id) {
            return;
        }
        // `o.h?.v` reads `o`'s storage as `o.h.v` does, on the path where
        // `o.h` is there.
        // `o!.tags` reads `o`'s storage too, on the path where `o` is
        // present: the payload read is a part of `o` (#2578).
        let mut base = expr;
        let mut fields = Vec::new();
        let mut forced = false;
        let mut through_box = false;
        loop {
            match &base.kind {
                ExprKind::Field { object, field, .. } | ExprKind::OptionalField { object, field, .. } => {
                    fields.push(field.as_str());
                    base = object;
                }
                // An unwrapped lookup (`rows.get(i)!.name`) is an element
                // view of its own, handled below.
                ExprKind::Unwrap { expr: inner, .. } if !self.views_an_element(base) => {
                    forced = true;
                    base = inner;
                }
                // `(o ?? fresh()).tags` reads `o`'s storage on the path
                // where `o` is present, as `o!.tags` does (#2599). Where the
                // other side reads storage too (`(o ?? p!).tags`, `(o ?? p)
                // ?? x`) it reads `o`'s or `p`'s, which one view can't say:
                // no view.
                ExprKind::NullCoalesce { value: inner, default }
                    if !self.views_an_element(base)
                        && !matches!(inner.kind, ExprKind::NullCoalesce { .. })
                        && !Self::reads_storage(default) =>
                {
                    forced = true;
                    base = inner;
                }
                // `(o ?? p!).tags` reads `o`'s storage on the path where `o`
                // is present, and the fallback's on the other. One view
                // can't say which, so the view is rooted at `o` and the
                // checker reads both sides from the join's MIR places
                // (`collect_handed_parts`): a move out of it is refused
                // when either side can't lose the field. With no view,
                // `eat((o ?? p!).items)` on a borrowed `o` freed the
                // caller's vector (#2691).
                ExprKind::NullCoalesce { value: inner, .. } if !self.views_an_element(base) => {
                    forced = true;
                    base = inner;
                }
                // `(*hb).v` reads the storage of the block `hb` owns
                // (mem.heap/HP3): a view of `hb`, which can't lose it.
                // `(*w.h).v` is one of `w`, through its field `h`, and
                // `(*(*h).a).y` and `(**hh).y` are `h`'s and `hh`'s,
                // through each box on the way (#2888). `(*vs[0]).v` and
                // `(*ws[0].h).v` are part of the element the container
                // lends (#2896).
                ExprKind::Unary { op: UnaryOp::Deref, operand }
                    if operand.name().is_some_and(|n| matches!(self.locals.get(n), Some((_, MirType::Heap(_)))))
                        || (self.box_path_of_name(operand)
                            && matches!(self.ctx.lookup_node_type(operand.id), Some(MirType::Heap(_)))) =>
                {
                    forced = true;
                    through_box = true;
                    base = operand;
                }
                // `(if k { h.b } else { h.c }).items` reads `h.b`'s storage
                // or `h.c`'s. As with `(o ?? p!).tags`, the view is rooted at
                // the first arm that reads storage and the checker reads
                // every arm from the join's MIR places. With no view,
                // `eat((if k { h.b } else { h.c }).items)` on a borrowed `h`
                // freed the caller's vector (#2873).
                ExprKind::If { .. } | ExprKind::IfLet { .. } | ExprKind::Match { .. } | ExprKind::Block(_) => {
                    let Some(arm) = Self::first_storage_arm(base) else { break };
                    forced = true;
                    base = arm;
                }
                _ => break,
            }
        }
        fields.reverse();
        let ty_text = self.ctx.type_defs.display_type_names(&ty).to_string();
        // A field of an element (`s.boxes[0].names`) is part of what the
        // container lends: an element view of its own.
        // So is a field owing a consume read through a box's lent payload
        // (`h.c` after `let h = *hh`): the linear pass below follows parts
        // of what the frame owns, and the box still owns this one.
        let owes = self.ctx.type_defs.release_loses(&ty);
        let element = self
            .viewing_local(base)
            .and_then(|v| self.builder.view(v))
            .filter(|v| matches!(v.kind, crate::ViewKind::Element { .. } | crate::ViewKind::Pointee) || (owes && v.kind == crate::ViewKind::Payload))
            .cloned();
        if let Some(mut view) = element {
            {
                // Through a name bound to the element (`r.body` with `r`
                // from `v.first()`), the path is the one written.
                // A field of `*p` reads `(*p).tags`, not `*(p.tags)`.
                let head = match &base.kind {
                    ExprKind::Ident(name) => name.to_string(),
                    _ if view.path.starts_with('*') => format!("({})", view.path),
                    _ => view.path.clone(),
                };
                // The fields don't say which boxes were followed.
                view.path = if through_box {
                    Self::place_text(expr)
                } else {
                    std::iter::once(head.as_str()).chain(fields).collect::<Vec<_>>().join(".")
                };
                view.ty = ty_text;
                view.at = expr.span;
                view.bound = None;
                view.mutable = false;
                self.builder.note_view(*t, view);
                self.expr_views.insert(expr.id, *t);
            }
            return;
        }
        // A field owing a consume (`@resource`, `Heap<Conn>`) is tracked by
        // path in the checker's linear pass, which already rejects a second
        // move. A plain `Heap` owes nothing and moves like any part (#2562).
        if owes {
            return;
        }
        // `IoError.Eof` names a variant, not a variable's field.
        let Some(root) = base.name().filter(|n| self.locals.contains_key(*n)) else { return };
        let path = if forced || matches!(expr.kind, ExprKind::OptionalField { .. }) {
            Self::place_text(expr)
        } else {
            std::iter::once(root).chain(fields).collect::<Vec<_>>().join(".")
        };
        let view = crate::View {
            path,
            root: root.to_string(),
            ty: ty_text,
            at: expr.span,
            bound: None,
            mutable: false,
            kind: crate::ViewKind::Field,
            bound_out_of: None,
            by_instance,
            owed: None,
        };
        self.builder.note_view(*t, view);
        self.expr_views.insert(expr.id, *t);
    }

    /// The first value an `if`, `match` or block can produce that reads
    /// part of other storage (`h.b` in `if k { h.b } else { mk() }`). A bare
    /// name moves whole into the join: the join owns it, nothing views it.
    fn first_storage_arm(expr: &Expr) -> Option<&Expr> {
        let arms: Vec<&Expr> = match &expr.kind {
            ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => {
                std::iter::once(&**then_branch).chain(else_branch.as_deref()).collect()
            }
            ExprKind::Match { arms, .. } => arms.iter().map(|a| &*a.body).collect(),
            ExprKind::Block(stmts) => match stmts.last().map(|s| &s.kind) {
                Some(StmtKind::Expr(e)) => vec![e],
                _ => vec![],
            },
            ExprKind::Ident(_) => return None,
            _ => return Self::reads_storage(expr).then_some(expr),
        };
        arms.into_iter().find_map(Self::first_storage_arm)
    }

    /// `expr` reads a value that already sits somewhere (a name, a field,
    /// an unwrap or an index of one), rather than making a new one.
    fn reads_storage(expr: &Expr) -> bool {
        matches!(
            expr.kind,
            ExprKind::Ident(_)
                | ExprKind::Field { .. }
                | ExprKind::OptionalField { .. }
                | ExprKind::Unwrap { .. }
                | ExprKind::NullCoalesce { .. }
                | ExprKind::Index { .. }
        )
    }

    /// `expr` reads an element a container lends (`rows.get(i)!`), not a
    /// field: `h.o!` carries `h.o`'s field view, and its fields are `h`'s
    /// (#2638).
    fn views_an_element(&self, expr: &Expr) -> bool {
        self.viewing_local(expr)
            .and_then(|v| self.builder.view(v))
            .is_some_and(|v| !matches!(v.kind, crate::ViewKind::Field))
    }

    /// `rows[i]`, `rows.get(i)`: a lookup whose call hands back what the
    /// container still holds. `rows.get(i)!` and `m.get(k) ?? d` are that
    /// view unwrapped, or one side of a choice.
    /// The local holding what `expr` views: the temp it lowered to, or the
    /// variable it names.
    pub(super) fn viewing_local(&self, expr: &Expr) -> Option<crate::LocalId> {
        if let Some(t) = self.expr_views.get(&expr.id) {
            return Some(*t);
        }
        // `(unsafe *p).tags`: the block is its one expression.
        if let Some(e) = Self::unsafe_operand(expr) {
            return self.viewing_local(e);
        }
        let ExprKind::Ident(name) = &expr.kind else { return None };
        self.locals.get(name).map(|(l, _)| *l).filter(|l| self.builder.view(*l).is_some())
    }

    fn note_element_view(&mut self, expr: &Expr, op: &MirOperand) {
        let MirOperand::Local(t) = op else { return };
        if !self.builder.is_temp(*t) {
            return;
        }
        let (object, call) = match &expr.kind {
            ExprKind::Unwrap { expr: inner, .. } | ExprKind::NullCoalesce { value: inner, .. } | ExprKind::Try { expr: inner } => {
                // The payload is what's read: a `string` out of a `string?`
                // field is Copy, a `Vec` out of a `Vec?` still views it.
                // `try (unsafe *po)` hands on the payload `po` points at.
                let Some(ty) = self.ctx.lookup_raw_type(expr.id) else { return };
                // A box the container's release covers is lent like any
                // element (see below): `c[0]!` of a `[Heap<T>?; N]`.
                let defs = &self.ctx.type_defs;
                let owes_own = defs.is_linear_value(&ty) && defs.release_loses(&ty);
                if self.ctx.is_copy(&ty) || owes_own || self.ctx.is_link_type(&ty) {
                    return;
                }
                if let Some(mut view) = self.viewing_local(inner).and_then(|v| self.builder.view(v)).cloned() {
                    view.ty = self.ctx.type_defs.display_type_names(&ty).to_string();
                    self.builder.note_view(*t, view);
                    self.expr_views.insert(expr.id, *t);
                }
                return;
            }
            ExprKind::Index { object, .. } => (object, None),
            ExprKind::MethodCall { object, method, .. } => (object, Some(method)),
            _ => return,
        };
        if !self.builder.reads_in_place(*t) {
            return;
        }
        let Some(ty) = self.ctx.lookup_raw_type(expr.id) else { return };
        // An index reads the element itself, so `names[0]` on a `Vec<string?>`
        // is a `string?`, which moves. A lending method wraps the element in a
        // fresh `T?`, and only the element inside is lent.
        let elem = if call.is_some() { ty.as_option().unwrap_or(&ty) } else { &ty };
        // A linear element the container's release covers (a `Heap` in a
        // fixed array) is lent like any other: taking it would leave the
        // array freeing it again. One that owes a consume of its own is the
        // container's type check's to refuse.
        let defs = &self.ctx.type_defs;
        let owes_own = defs.is_linear_value(elem) && (call.is_some() || defs.release_loses(elem));
        if self.ctx.is_copy(elem) || owes_own || self.ctx.is_link_type(elem) {
            return;
        }
        // An element of what a pointer points at (`(*p)[0]`) is the
        // pointee's, as a field of it is.
        let pointee = self.viewing_local(object).and_then(|v| self.builder.view(v)).filter(|v| v.kind == crate::ViewKind::Pointee).cloned();
        if let Some(mut view) = pointee {
            view.path = match call {
                Some(m) => format!("({}).{m}(…)", view.path),
                None => format!("({}){}", view.path, index_text(expr)),
            };
            view.ty = self.ctx.type_defs.display_type_names(elem).to_string();
            view.at = expr.span;
            view.bound = None;
            view.mutable = false;
            self.builder.note_view(*t, view);
            self.expr_views.insert(expr.id, *t);
            return;
        }
        // `rows.skip(1).min_by_key(…)`: adapters that hand on what they were
        // given leave the pick an element of the collection they walk;
        // `enumerate` pairs it with its index.
        let object = match self.try_parse_iter_chain(object) {
            Some(chain) if call.is_some() && !chain.adapters.iter().any(|a| matches!(a, super::IterAdapter::Map { .. })) => {
                chain.source
            }
            _ => object,
        };
        // The holder can itself be an element: in `c[1][0]` the box lives in
        // `c[1]`, which lives in `c`. Stopping at fields only, a nested index
        // found no named root, recorded nothing, and `drop(c[1][0])` freed a
        // box `c` frees again (#2477).
        let Some((root, holder)) = self.held_place_text(object) else { return };
        let path = match call {
            Some(m) => format!("{holder}.{m}(…)"),
            None => format!("{holder}{}", index_text(expr)),
        };
        let defs = &self.ctx.type_defs;
        let lender = match self.ctx.lookup_raw_type(object.id).as_deref() {
            Some(Type::Named(id) | Type::Generic { base: id, .. }) => defs.written_type_name(*id),
            Some(other) => defs.display_type_names(other).to_string(),
            None => String::new(),
        };
        let view = crate::View {
            path,
            root: root.to_string(),
            ty: defs.display_type_names(elem).to_string(),
            at: expr.span,
            bound: None,
            mutable: false,
            kind: crate::ViewKind::Element { holder, lender },
            bound_out_of: None,
            by_instance: self.ctx.moves_by_instance(expr.id),
            owed: None,
        };
        self.builder.note_view(*t, view);
        self.expr_views.insert(expr.id, *t);
    }

    /// A place written as a variable followed by fields and indexes
    /// (`c`, `s.rows`, `c[1]`, `g.cells[i].items`): the variable, and the
    /// place as the program wrote it.
    fn held_place_text<'e>(&self, place: &'e Expr) -> Option<(&'e str, String)> {
        match &place.kind {
            ExprKind::Ident(n) if self.locals.contains_key(n.as_str()) => Some((n.as_str(), n.clone())),
            ExprKind::Field { object, field, .. } => {
                let (root, text) = self.held_place_text(object)?;
                Some((root, format!("{text}.{field}")))
            }
            ExprKind::Index { object, .. } => {
                let (root, text) = self.held_place_text(object)?;
                Some((root, format!("{text}{}", index_text(place))))
            }
            // What a box holds is its holder's, and `hb[0]` reaches it
            // through `*hb`: the element is `hb`'s (#3143).
            ExprKind::Unary { op: UnaryOp::Deref, operand }
                if self.ctx.lookup_raw_type(operand.id).is_some_and(|t| t.heap_payload().is_some()) =>
            {
                self.held_place_text(operand)
            }
            _ => None,
        }
    }

    fn lower_field(&mut self, expr: &Expr, object: &Expr, field: &str) -> Result<TypedOperand, LoweringError> {
            // `fs.exists` named as a value is the module's function, not a
            // field of `fs` (#1783).
            if let Some(fnval) = self.lower_named_fn_value(expr) {
                return Ok(fnval);
            }
            // Primitive type constants: i64.MAX, i32.MIN, etc.
            if let Some(name) = object.name() {
                if let Some(val) = primitive_type_constant(name, field, self.ctx.target()) {
                    return Ok(val);
                }
            }

            // Unwrapping a nominal newtype is a no-op — `id.value` IS `id`.
            // It's transparent in MIR, so there's no aggregate to offset
            // into and a field load would dereference the value (#445).
            if field == "value" && self.expr_is_transparent_newtype(object) {
                return self.lower_expr(object);
            }

            // Cross-package type access: pkg.Type → treat field as the type name.
            // Subsequent field access (pkg.DbError.NotFound) chains through
            // enum variant resolution on the resolved type.
            if let Some(name) = object.name() {
                if self.ctx.package_modules.contains(name) {
                    // `libpkg.LIMIT`, a value, arrives as the bare `LIMIT`
                    // (`call_module_functions_bare`); what's left is a type.
                    // A type reached through the package: what the checker
                    // typed the path as.
                    let named = self.ctx.lookup_raw_type(expr.id).map(|t| self.ctx.type_to_mir(&t));
                    if let Some(enum_ty @ MirType::Enum(eid)) = &named {
                        let layout = &self.ctx.enum_layouts[eid.id as usize];
                        let (tag_offset, tag_bytes) = (layout.tag_offset, layout.tag_bytes());
                        let result_local = self.builder.alloc_temp(enum_ty.clone());
                        // Default-initialize (tag 0) — caller will likely access a variant
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                            addr: result_local,
                            offset: tag_offset,
                            value: MirOperand::Constant(MirConst::Int(0)),
                            store_size: tag_bytes,
                            field: None,
                        }));
                        return Ok((MirOperand::Local(result_local), enum_ty.clone()));
                    }
                    if let Some(struct_ty @ MirType::Struct(_)) = &named {
                        let result_local = self.builder.alloc_temp(struct_ty.clone());
                        return Ok((MirOperand::Local(result_local), struct_ty.clone()));
                    }
                    // Fallback: treat as an opaque type reference
                    let result_local = self.builder.alloc_temp(MirType::I64);
                    return Ok((MirOperand::Local(result_local), MirType::I64));
                }
            }

            // `io.IoError.BrokenPipe` — a variant reached through the
            // module that exports its enum, which is the spelling IM1 asks
            // for. MIR's path handling stopped at two segments, so the
            // third was read as a field: it warned, defaulted the type to
            // `i64`, and the program segfaulted (#1108).
            //
            // The head isn't checked against a module list, for the same
            // reason `module_qualified_mir_type` doesn't — `import http as
            // h` gives a name no list knows. What makes this a variant path
            // is the middle segment naming an enum that has this variant,
            // with the head naming no local.
            if let ExprKind::Field { object: head, .. } = &object.kind {
                if matches!(&head.kind, ExprKind::Ident(_)) && !self.holds_a_value(head) {
                    if let Some(op) = self.enum_type_of_node(expr.id).and_then(|t| self.lower_enum_variant(&t, field)) {
                        return Ok(op);
                    }
                    if let Some(op) = self.lower_variant_fn_value(expr, field) {
                        return Ok(op);
                    }
                }
            }

            // Enum variant access: Color.Red (no parens, fieldless variant).
            //
            // A module const isn't a local either, and it holds a value:
            // `ORIGIN.y` on `const ORIGIN: Point` read as a variant of a type
            // named `ORIGIN`, came back as the tag stub, and printed 0.
            if object.name().is_some() {
                if !self.holds_a_value(object) {
                    if let Some(op) = self.enum_type_of_node(expr.id).and_then(|t| self.lower_enum_variant(&t, field)) {
                        return Ok(op);
                    }
                    if let Some(op) = self.lower_variant_fn_value(expr, field) {
                        return Ok(op);
                    }
                }
            }

            // `box.lock()/.read()/.write().field` — read a field of the
            // locked value: acquire → field access → release.
            if let Some((box_obj, acquire, release)) = self.sync_guard(object) {
                let field = field.to_string();
                let ret_hint = self.ctx.lookup_raw_type(expr.id).map(|t| self.ctx.type_to_mir(&t));
                // Same access, so the same node — anything the checker
                // recorded about it stays reachable.
                let (access_id, access_span) = (expr.id, expr.span);
                return self.lower_sync_guard_access(box_obj, acquire, release, ret_hint, move |g| Expr {
                    id: access_id,
                    span: access_span,
                    kind: ExprKind::Field {
                        object: Box::new(g),
                        field: field.to_string(),
                        reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0)
                    },
                });
            }

            let (mut obj_op, mut obj_ty) = self.lower_expr(object)?;
            // `hh.tag` on a `Heap<Heap<Item>>` reads through every box: each
            // outer block holds the address of the next one. Read as one box,
            // the field's layout wasn't found and lowering failed (#2680).
            while let MirType::Heap(inner) = &obj_ty {
                if !matches!(**inner, MirType::Heap(_)) {
                    break;
                }
                let inner = (**inner).clone();
                let next = self.builder.alloc_temp(inner.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: next, rvalue: MirRValue::Deref(obj_op) }));
                (obj_op, obj_ty) = (MirOperand::Local(next), inner);
            }
            // `make().id`, `Conn(id: 1).id`: a resource nobody named is
            // dropped right after the read, so it owes a consume like a
            // discarded statement's value does (#2708). A variable's field
            // is owed by the variable.
            self.note_unnamed_linear(object, &obj_op);

            // Resolve field index, type, and byte offset from struct layout.
            // byte_offset is passed to codegen so it doesn't need to re-derive
            // the offset (which would require knowing the struct type).
            // A link is the node's address and carries the node's layout, so
            // `l.field` is an ordinary base+offset projection
            // (mem.racks/RK2) — the same resolution a struct gets. Left
            // out, the index fell back to 0, which is right only when the
            // field happens to be laid out first: a node with its `Vec`
            // there worked, and one with a `string` there read the string's
            // header as a vector handle. Two racks over different node
            // types in one program was enough, and it printed
            // 2336353779914121313 for a length of 0.
            let node_layout = match &obj_ty {
                MirType::Struct(StructLayoutId { id, .. }) => Some(*id),
                other => other.as_link().map(|s| s.id),
            };
            // A `@bits` field, wherever below its layout is found.
            let mut bits: Option<rask_layout::BitSlot> = None;
            let (field_index, result_ty, byte_offset, field_size) = if let Some(id) = &node_layout {
                if let Some(layout) = self.ctx.struct_layouts.get(*id as usize) {
                    if let Some((idx, fl)) = layout.fields.iter().enumerate()
                        .find(|(_, f)| f.name == *field)
                    {
                        // Resolve field type from layout; if generic/unresolved,
                        // prefer the type checker's type for this expression.
                        let mut ft = self.ctx.type_to_mir(&fl.ty);
                        if matches!(ft, MirType::Ptr | MirType::I64) {
                            if let Some(raw) = self.ctx.lookup_raw_type(expr.id) {
                                let tc_ty = self.ctx.type_to_mir(&raw);
                                if !matches!(tc_ty, MirType::Ptr) {
                                    ft = tc_ty;
                                }
                            }
                        }
                        bits = fl.bits;
                        (idx as u32, ft, Some(fl.offset), Some(fl.size))
                    } else {
                        (0, MirType::I64, None, None)
                    }
                } else {
                    (0, MirType::I64, None, None)
                }
            } else if let Some(resolved) = Self::resolve_tuple_field(&obj_ty, field, self.ctx.target()) {
                resolved
            } else {
                // Object isn't MirType::Struct — try the type checker to
                // resolve struct info (e.g. pool[h] returns Ptr but the
                // type checker knows it's a struct).
                let mut resolved = false;
                let mut fi = 0u32;
                let mut rt = MirType::I64;
                let mut bo: Option<u32> = None;
                let mut fs: Option<u32> = None;

                // Strategy 1: Check type checker's node_types for the object
                if let Some(raw_ty) = self.ctx.lookup_raw_type(object.id) {
                    // A `Heap` local reads its fields through the pointer it
                    // holds. Not seen through, the lookup fell to the search
                    // by field name below, which took the first struct with a
                    // `name` field anywhere and read the wrong slot.
                    let mut obj_mir = self.ctx.type_to_mir(&raw_ty);
                    while let MirType::Heap(inner) = obj_mir {
                        obj_mir = *inner;
                    }
                    if let MirType::Struct(StructLayoutId { id: sid, .. }) = &obj_mir {
                        if let Some(layout) = self.ctx.struct_layouts.get(*sid as usize) {
                            if let Some((idx, fl)) = layout.fields.iter().enumerate()
                                .find(|(_, f)| f.name == *field)
                            {
                                fi = idx as u32;
                                rt = self.ctx.type_to_mir(&fl.ty);
                                bo = Some(fl.offset);
                                fs = Some(fl.size);
                                bits = fl.bits;
                                resolved = true;
                            }
                        }
                    } else if let Some(tuple_resolved) = Self::resolve_tuple_field(&obj_mir, field, self.ctx.target()) {
                        return {
                            let (ti, trt, tbo, tfs) = tuple_resolved;
                            let result_local = self.builder.alloc_temp(trt.clone());
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: result_local,
                                rvalue: MirRValue::Field {
                                    base: obj_op,
                                    field_index: ti,
                                    byte_offset: tbo,
                                    access: tfs.map_or(FieldAccess::Word, FieldAccess::Sized),
                                },
                            }));
                            Ok((MirOperand::Local(result_local), trt))
                        };
                    }
                }

                // Strategy 2: If object is a variable, check its MIR local type
                if !resolved {
                    if let Some(var_name) = object.name() {
                        if let Some((local_id, _)) = self.locals.get(var_name) {
                            let local_ty = self.builder.local_type(*local_id).map(|t| match t {
                                MirType::Heap(inner) => *inner,
                                other => other,
                            });
                            if let Some(MirType::Struct(StructLayoutId { id: sid, .. })) = local_ty {
                                if let Some(layout) = self.ctx.struct_layouts.get(sid as usize) {
                                    if let Some((idx, fl)) = layout.fields.iter().enumerate()
                                        .find(|(_, f)| f.name == *field)
                                    {
                                        fi = idx as u32;
                                        rt = self.ctx.type_to_mir(&fl.ty);
                                        bo = Some(fl.offset);
                                        fs = Some(fl.size);
                                        bits = fl.bits;
                                        resolved = true;
                                    }
                                }
                            } else if let Some(MirType::Tuple(_)) = &local_ty {
                                if let Some(tuple_resolved) = Self::resolve_tuple_field(&local_ty.unwrap(), field, self.ctx.target()) {
                                    fi = tuple_resolved.0;
                                    rt = tuple_resolved.1;
                                    bo = tuple_resolved.2;
                                    fs = tuple_resolved.3;
                                    resolved = true;
                                }
                            }
                        }
                    }
                }

                // The checker typed every field access. Neither the object's
                // checked type nor its local named a struct with this field,
                // so guessing a layout by field name would read some other
                // struct's slot (#1856).
                if !resolved {
                    return Err(LoweringError::InvalidConstruct(format!(
                        "internal compiler error: no struct layout for field `{}` (object type {:?})",
                        field,
                        self.ctx.lookup_raw_type(object.id),
                    )));
                }

                (fi, rt, bo, fs)
            };

            // A field declared `Owned<T>` holds the *pointer* to its value
            // (#705 put it there), so the read has to load that word. Every
            // other aggregate field lives inline, where base+offset is the
            // answer — and taking the address here handed back the address of
            // the slot instead of what it points to, so `h.inner.v` read the
            // pointer's own bits as the first field (#739).
            //
            // A field's *size* is enough to tell the two apart everywhere
            // except one place: a generic type's shared layout gives every
            // type parameter one word, so a field declared `T` reports 8
            // bytes and an integer type no matter what T is. Fill it with a
            // struct that happens to fit — `Wrap<Wrap<i64>>` — and the write
            // copied the 8 bytes in while the read loaded them as a pointer
            // and dereferenced it. The type at the read site is the one that
            // knows (#871).
            //
            // Struct, enum and tuple only. A `Handle<T>?` field is 8 bytes
            // because it's a niche — the handle *is* the value, `none` is the
            // all-ones sentinel — so its word is the answer, not its address.
            let access = {
                field_size.map_or(FieldAccess::Word, |size| {
                    let lives_inline = matches!(
                        result_ty,
                        MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)
                    );
                    if size <= 8 && lives_inline {
                        FieldAccess::InPlace(size)
                    } else if size > 8 && !result_ty.passed_by_address() {
                        // A scalar wider than a word — a 128-bit integer is
                        // the only one. It rides in a register pair, so it
                        // comes back loaded; `Sized` reads a size over a
                        // word as "aggregate" and handed back the field's
                        // address, so `ledger.balance` printed a stack
                        // address (#933).
                        FieldAccess::InRegister(size)
                    } else {
                        FieldAccess::Sized(size)
                    }
                })
            };
            let result_local = self.builder.alloc_temp(result_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Field {
                    base: obj_op,
                    field_index,
                    byte_offset,
                    access,
                },
            }));
            if let Some(slot) = bits {
                return Ok((self.extract_bits(MirOperand::Local(result_local), &result_ty, slot), result_ty));
            }
            Ok((MirOperand::Local(result_local), result_ty))
        }

    /// Read `fl` out of `base` into `dst`, a bitfield included.
    pub(crate) fn read_layout_field(
        &mut self,
        dst: crate::LocalId,
        base: MirOperand,
        field_index: u32,
        fl: &rask_layout::FieldLayout,
        field_ty: &MirType,
        byte_offset: u32,
    ) {
        let rvalue = MirRValue::Field {
            base,
            field_index,
            byte_offset: Some(byte_offset),
            access: FieldAccess::for_field(field_ty, fl.size),
        };
        let Some(slot) = fl.bits else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue }));
            return;
        };
        let unit = self.builder.alloc_temp(field_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: unit, rvalue }));
        let value = self.extract_bits(MirOperand::Local(unit), field_ty, slot);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(value) }));
    }

    /// Whether `e` is a `Vec`, by the checker's type.
    fn is_vec(&self, e: &Expr) -> bool {
        self.ctx
            .lookup_raw_type(e.id)
            .is_some_and(|ty| self.ctx.lang_of(&ty) == Some(rask_types::LangItem::Vec))
    }

    /// `&v[i]`: the element's address in the vector's buffer, bounds-checked
    /// as `v[i]` is. The buffer moves when the vector grows, which is the
    /// same "may dangle" every raw pointer carries (mem.unsafe).
    fn vec_element_address(&mut self, place: &Expr, object: &Expr, index: &Expr) -> Result<TypedOperand, LoweringError> {
        use crate::operand::BinOp as Op;
        let (vec, _) = self.lower_expr(object)?;
        let idx = self.lower_position(index)?;
        let elem_size = self
            .ctx
            .lookup_raw_type(place.id)
            .map(|t| rask_layout::size_of(&self.ctx.type_to_mir(&t), self.ctx.target()))
            .unwrap_or(8) as i64;

        let len = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(len),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![vec.clone()],
        }));
        let bin = |this: &mut Self, op: Op, left: MirOperand, right: MirOperand, ty: MirType| {
            let dst = this.builder.alloc_temp(ty);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::BinaryOp { op, left, right },
            }));
            MirOperand::Local(dst)
        };
        let zero = MirOperand::Constant(MirConst::Int(0));
        let not_negative = bin(self, Op::Ge, idx.clone(), zero, MirType::Bool);
        let below_len = bin(self, Op::Lt, idx.clone(), MirOperand::Local(len), MirType::Bool);
        let in_range = bin(self, Op::And, not_negative, below_len, MirType::Bool);

        let fail = self.builder.create_block();
        let ok = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: in_range,
            then_block: ok,
            else_block: fail,
        }));
        self.builder.switch_to_block(fail);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("panic".to_string()),
            args: vec![MirOperand::Constant(MirConst::String("index out of bounds in `&v[i]`".to_string()))],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.builder.switch_to_block(ok);

        let data = self.builder.alloc_temp(MirType::RawPtr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(data),
            func: FunctionRef::native("Vec_as_mut_ptr".to_string()),
            args: vec![vec],
        }));
        // The element's address points into the vector, so it dies when
        // the vector's buffer moves (mem.unsafe/PT3).
        self.builder.mark_points_into_args(data);
        let offset = bin(self, Op::Mul, idx, MirOperand::Constant(MirConst::Int(elem_size)), MirType::I64);
        let addr = bin(self, Op::Add, MirOperand::Local(data), offset, MirType::RawPtr);
        Ok((addr, MirType::RawPtr))
    }

    /// A bitfield's value out of its loaded storage unit: shifted down and
    /// masked, or for a signed field shifted to the top and back down so the
    /// sign comes along (struct.c-interop/TM7).
    pub(crate) fn extract_bits(
        &mut self,
        unit: MirOperand,
        ty: &MirType,
        slot: rask_layout::BitSlot,
    ) -> MirOperand {
        let unit_bits = (rask_layout::size_of(ty, self.ctx.target()) * 8) as i64;
        use crate::operand::BinOp as Op;
        let op = |this: &mut Self, op: Op, left: MirOperand, right: i64| {
            let dst = this.builder.alloc_temp(ty.clone());
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::BinaryOp { op, left, right: MirOperand::Constant(MirConst::Int(right)) },
            }));
            MirOperand::Local(dst)
        };
        if slot.signed {
            let up = unit_bits - slot.shift as i64 - slot.width as i64;
            let raised = if up > 0 { op(self, Op::Shl, unit, up) } else { unit };
            op(self, Op::Shr, raised, unit_bits - slot.width as i64)
        } else {
            let down = if slot.shift > 0 { op(self, Op::Shr, unit, slot.shift as i64) } else { unit };
            op(self, Op::BitAnd, down, slot.mask() as i64)
        }
    }

    fn lower_index(&mut self, expr: &Expr, object: &Expr, index: &Expr) -> Result<TypedOperand, LoweringError> {
            if let Some(elem) = self.view_elem_of(object) {
                return self.lower_view_index(object, index, &elem);
            }
            let (obj_op, obj_ty) = self.lower_expr(object)?;
            let idx_op = self.lower_index_of(object, index)?;

            // Fixed-size arrays and lane vectors (type.simd/LA1): direct
            // memory access (base + index * elem_size)
            if let MirType::Array { ref elem, len } | MirType::SimdVector { ref elem, lanes: len } = obj_ty {
                self.guard_array_index(&idx_op, len);
                let elem_size = rask_layout::size_of(elem.as_ref(), self.ctx.target());
                let result_ty = *elem.clone();
                let result_local = self.builder.alloc_temp(result_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::ArrayIndex {
                        base: obj_op,
                        index: idx_op,
                        elem_size,
                        inline: elem.stored_inline_in_array(),
                    },
                }));
                // The array still holds the element: handing it on, or a
                // part of it, makes a second owner (mem.ownership/O14).
                self.builder.note_lent_answer(result_local);
                return Ok((MirOperand::Local(result_local), result_ty));
            }

            // Vec/Map/etc: dispatch through runtime
            let result_ty = self.index_result_ty(expr, object);
            let type_prefix = self.type_base_of(object);
            let lang = self.lang_of_expr(object);

            let func = match type_prefix.as_deref() {
                _ if lang == Some(rask_types::LangItem::Map) => crate::runtime_ops::map_index(),
                _ if lang == Some(rask_types::LangItem::Vec) => crate::runtime_ops::vec_index(),
                // One byte read out of the text; nothing is kept.
                Some("string") => FunctionRef::borrowing("rask_string_index"),
                Some(_) => match self.checked_type_of(object).and_then(|t| self.ctx.method_on(&t, "index")) {
                    Some(callee) => self.ctx.call_ref(callee),
                    None => {
                        return Err(LoweringError::InvalidConstruct(
                            "indexing a value whose type has no `index`".into(),
                        ))
                    }
                },
                None => {
                    return Err(LoweringError::InvalidConstruct(
                        "indexing a value whose type couldn't be worked out".into(),
                    ))
                }
            };
            let result_local = self.builder.alloc_temp(result_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(result_local),
                func,
                args: vec![obj_op, idx_op],
            }));
            Ok((MirOperand::Local(result_local), result_ty))
        }

    /// What `object[index]` reads, for a Vec or a Map.
    ///
    /// The checker's type for the index node first, then what the receiver
    /// holds. Without the second, an index node the checker left untyped
    /// — a field of a struct returned from a call, or of a `json.decode`
    /// result — fell through to i64 and `h.names[0]` printed a string's
    /// first bytes as a number.
    fn index_result_ty(&mut self, expr: &Expr, object: &Expr) -> MirType {
        self.ctx.lookup_node_type(expr.id)
            .or_else(|| self.collection_elem_of_expr(object))
            .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:vec_index_elem"))
    }

    fn lower_array(&mut self, expr: &Expr, elems: &[Expr]) -> Result<TypedOperand, LoweringError> {
            // std.collections: `[1, 2, 3]` *is* a Vec value; it's a fixed
            // array only where the slot it fills says so. The checker records
            // which of the two this literal is, and reading that is the whole
            // rule — built as a stack array regardless, `let xs: Vec<i64> =
            // [1, 2, 3]` handed `xs.len()` a length nobody wrote (#771).
            if let Some(node_ty) = self.ctx.node_types.get(&expr.id).map(std::borrow::Cow::into_owned) {
                if self.ctx.lang_of(&node_ty) == Some(rask_types::LangItem::Vec) {
                    let elem_hint = self.collection_elem_of_checker_type(&node_ty);
                    return self.lower_vec_from_array_with(elems, elem_hint, Some(expr.id));
                }
            }
            // The element type is the checker's, not the first element's.
            // CV1a makes it the type every element fits, so `[small_u8,
            // big_u64]` is a `[u64; 2]` — taking the first element's type
            // laid the array out at one byte per slot and stored the u64
            // truncated (#649).
            // A lane literal (type.simd/C1) is built the same way, into a
            // vector slot.
            let mut simd = false;
            let checked_elem = match self.ctx.node_types.get(&expr.id).map(std::borrow::Cow::into_owned) {
                Some(rask_types::Type::Array { elem, .. }) => {
                    Some(self.ctx.type_to_mir(&elem))
                }
                Some(rask_types::Type::SimdVector { elem, .. }) => {
                    simd = true;
                    Some(self.ctx.type_to_mir(&elem))
                }
                _ => None,
            };
            let mut lowered = Vec::new();
            let mut elem_ty = MirType::I32;
            for (i, elem) in elems.iter().enumerate() {
                let (elem_op, ty) = self.lower_literal_part(elem, i + 1 == elems.len())?;
                if i == 0 {
                    elem_ty = ty.clone();
                }
                lowered.push((elem_op, ty));
            }
            // The checker's element type wins: it keeps a container element's
            // kind, or the release reads a `Vec` as a plain word and leaks it
            // (#1403).
            if let Some(ty) = checked_elem {
                elem_ty = ty;
            }
            let kept_elem = elem_ty.clone();
            // A bare `T` filling a `T?` slot gets its layers here, the same
            // way a struct field's does. `[1, none, 3]` in a `[i32?; 3]` used
            // to store the bare 1 where the tag belongs, so the second read
            // came back as the first element's value (#783).
            let lowered: Vec<MirOperand> = lowered
                .into_iter()
                .map(|(op, val_ty)| {
                    self.wrap_collection_element(&elem_ty, &val_ty, op)
                })
                .collect();
            let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
            let array_ty = if simd {
                MirType::SimdVector { elem: Box::new(kept_elem), lanes: elems.len() as u32 }
            } else {
                MirType::Array { elem: Box::new(kept_elem), len: elems.len() as u32 }
            };
            let result_local = self.builder.alloc_temp(array_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result_local }));
            for (i, elem_op) in lowered.into_iter().enumerate() {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: result_local,
                    offset: i as u32 * elem_size,
                    value: elem_op,
                    // Exactly the element's width. Wider, each write spills
                    // over the elements after it: an f32 promoted to f64 made
                    // `[1.5, 2.5, 3.5]` read back as zeroes (#902).
                    store_size: elem_size,
                    field: None,
                }));
            }
            Ok((MirOperand::Local(result_local), array_ty))
        }

    /// One element of a tuple or list literal. Each element moves in as it
    /// is read (mem.ownership/O2), but the literal is stored only once all
    /// of them are evaluated. A variable is moved into a temporary on the
    /// spot, so a later element that reads it (`(c, c.len())`) reads a moved
    /// value, as it would in a struct literal.
    pub(super) fn lower_literal_part(&mut self, elem: &Expr, last: bool) -> Result<TypedOperand, LoweringError> {
        // `[*make(2), o]`: the literal is the payload's new owner.
        let (op, ty) = self.lower_moved_value(elem, None)?;
        // A function handed on as its code address is a plain word, not the
        // function value moving (struct.c-interop/CB1).
        let moves = !last
            && matches!(elem.kind, ExprKind::Ident(_))
            && !self.ctx.c_fn_pointers.contains(&elem.id)
            && self.ctx.lookup_raw_type(elem.id).is_some_and(|t| !self.ctx.is_copy(&t));
        match op {
            MirOperand::Local(l) if moves => {
                let tmp = self.builder.alloc_temp(ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: tmp,
                    rvalue: MirRValue::Use(MirOperand::Local(l)),
                }));
                self.builder.note_taking_temp(tmp);
                Ok((MirOperand::Local(tmp), ty))
            }
            op => Ok((op, ty)),
        }
    }

    fn lower_tuple(&mut self, expr: &Expr, elems: &[Expr]) -> Result<TypedOperand, LoweringError> {
            let mut elem_types = Vec::new();
            let mut lowered_elems = Vec::new();
            for (i, elem) in elems.iter().enumerate() {
                let (elem_op, elem_ty) = self.lower_literal_part(elem, i + 1 == elems.len())?;
                lowered_elems.push(elem_op);
                elem_types.push(elem_ty);
            }
            // CV1a: the tuple is built at the *destination's* layout, not the
            // elements'. `let t: (i64, i32) = (u32_val, u16_val)` type-checks
            // by widening each element, so the slot has to be the annotated
            // shape — built from the element types it packed a u32 at offset 0
            // and a u16 at offset 4, then copied those bytes into an
            // `(i64, i32)` slot whose fields live at 0 and 8. Reading `t.0`
            // took eight bytes spanning both, and printed
            // `60000 << 32 | 3000000000`.
            // Only an integer element is overridden, and only by another
            // integer type. In a generic body the checker's type is the
            // *unsubstituted* parameter — `-> (A, B)` — which reaches MIR as a
            // pointer, and taking that as the layout gave the monomorphized
            // copy of `both<i64, string>` a slot shaped for neither.
            let target_elems = match self.ctx.lookup_node_type(expr.id) {
                Some(MirType::Tuple(target)) if target.len() == elem_types.len() => Some(target),
                _ => None,
            };
            let got_types = elem_types.clone();
            let elem_types: Vec<MirType> = match target_elems {
                None => elem_types,
                Some(target) => elem_types
                    .into_iter()
                    .zip(target.into_iter())
                    .map(|(got, want)| {
                        // A bare value filling an optional or result slot
                        // gains its layer: `(5, 3)` into `(i64?, i64)` (#2429).
                        if want != got && matches!(want, MirType::Option(_) | MirType::Result { .. }) {
                            return want;
                        }
                        // A part the checker knows is a container keeps that
                        // kind where lowering only had an address, or the
                        // temporary's release reads `Vec` as a plain word and
                        // leaks it (#1403).
                        if (Self::is_sized_scalar(&got) && Self::is_sized_scalar(&want))
                            || want == got
                            || (matches!(want, MirType::Container(_)) && got == MirType::Ptr)
                        {
                            want
                        } else {
                            got
                        }
                    })
                    .collect(),
            };
            let tuple_ty = MirType::Tuple(elem_types.clone());
            let result_local = self.builder.alloc_temp(tuple_ty.clone());
            // Widen each element into the slot's type first. Going through an
            // Assign rather than extending in the store keeps one place that
            // knows unsigned widening zero-extends (#326) instead of two.
            let lowered_elems: Vec<MirOperand> = lowered_elems
                .into_iter()
                .zip(got_types.iter())
                .zip(elem_types.iter())
                .map(|((op, got_ty), target_ty)| {
                    if got_ty != target_ty && matches!(target_ty, MirType::Option(_) | MirType::Result { .. }) {
                        return self.wrap_collection_element(target_ty, got_ty, op);
                    }
                    self.widen_scalar_into(op, target_ty)
                })
                .collect();
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result_local }));
            let offsets = rask_layout::tuple_offsets(&elem_types, self.ctx.target());
            for ((elem_op, elem_ty), offset) in lowered_elems.into_iter().zip(elem_types.iter()).zip(offsets) {
                let elem_size = rask_layout::size_of(elem_ty, self.ctx.target());
                // The element's own size, both ways. Wider than a word and
                // the operand is a pointer to the data, not the data: a
                // string constant lowers to the address of its 16-byte
                // blob, and without a size that address landed in the slot,
                // so reading `t.1` back gave garbage (#442). Narrower than
                // a word and the store has to be narrow too — the offsets
                // here are packed, so a full-word store of a 4-byte element
                // runs into the next one (#548).
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: result_local,
                    offset,
                    value: elem_op,
                    store_size: elem_size,
                    field: None,
                }));
            }
            Ok((MirOperand::Local(result_local), tuple_ty))
        }

    fn lower_struct_lit(&mut self, expr: &Expr, name: &str, fields: &[FieldInit], spread: Option<&Expr>) -> Result<TypedOperand, LoweringError> {
            // A nominal newtype is transparent: `Id(5)` IS 5.
            // There's no layout to store into — treating it as an aggregate
            // stored through an uninitialised pointer (#445).
            if let Some((op, ty)) = self.lower_newtype_wrap(expr, fields.first().map(|f| &f.value))? {
                return Ok((op, ty));
            }
            // The checker's type for this node is what the literal builds. The
            // written name can't say: `Shape.Circle { … }` is a variant and
            // `http.Response { … }` a struct, and guessing which from the dots
            // fell through to a bare pointer whenever the guess missed (#1113,
            // #1461), which segfaulted at the first field store. An enum's literal names one
            // of its variants, and that's the name's last segment.
            //
            // A generic type's instance has a layout of its own: `Slot<string>`'s
            // `Pair` holds two 16-byte strings where the bare `Slot` has
            // word-sized placeholders (#781, #1473).
            let ty = self.ctx.lookup_raw_type(expr.id);
            let (result_ty, layout, enum_variant_info) = if let Some((idx, el)) =
                ty.as_deref().and_then(|t| self.ctx.enum_of(t))
            {
                let variant_name = name.rsplit_once('.').map_or(name, |(_, v)| v);
                let Some(v) = el.variants.iter().find(|v| v.name == variant_name) else {
                    return Err(LoweringError::InvalidConstruct(format!(
                        "`{name} {{ … }}` builds `{}`, which has no variant `{variant_name}`",
                        el.name
                    )));
                };
                let info = ((el.tag_offset, el.tag_bytes()), v.tag, v.payload_offset, v.fields.clone());
                (MirType::Enum(EnumLayoutId::new(idx, el.size, el.align)), None, Some(info))
            } else if let Some((idx, sl)) = ty.as_deref().and_then(|t| self.ctx.struct_of(t)) {
                (MirType::Struct(StructLayoutId::new(idx, sl.size, sl.align)), Some(sl), None)
            } else {
                // Without a layout every field store goes through an address
                // nobody wrote, so this is a compiler bug to report, not
                // something to lower and segfault on.
                return Err(LoweringError::InvalidConstruct(format!(
                    "`{name} {{ … }}` has no layout to build into; the checker typed it as {ty:?}"
                )));
            };

            let mut lit = self.begin_literal(&result_ty);

            // For enum variants, store the tag first
            if let Some(((tag_offset, tag_bytes), tag, payload_offset, ref variant_fields)) = enum_variant_info {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: lit.local,
                    offset: tag_offset,
                    value: MirOperand::Constant(MirConst::Int(tag as i64)),
                    store_size: tag_bytes,
                    field: None,
                }));
                for field in fields.iter() {
                    let Some(i) = variant_fields.iter().position(|f| f.name == field.name) else {
                        return Err(LoweringError::InvalidConstruct(format!(
                            "`{name}` has no field `{}`", field.name
                        )));
                    };
                    let (val, val_ty) = self.lower_moved_value(&field.value, None)?;
                    self.start_at_linear_field(expr, &mut lit, &field.value);
                    let store = self.variant_store(lit.local, payload_offset, variant_fields, i, val, &val_ty);
                    self.builder.push_stmt(store);
                }
            } else {
            for field in fields.iter() {
                // The field's declared type is the only place a `Map.new()`
                // initializer can learn its key/value sizes when the checker
                // never typed this node (every stdlib body).
                let saved_hint = self.field_type_hint.take();
                self.field_type_hint = layout
                    .and_then(|sl| sl.fields.iter().find(|f| f.name == field.name))
                    .map(|f| f.ty.clone());
                let lowered = self.lower_moved_value(&field.value, None);
                self.field_type_hint = saved_hint;
                let (val_op, val_ty) = lowered?;
                // Look up field offset and size from layout
                let Some(fl) = layout
                    .and_then(|sl| sl.fields.iter().find(|f| f.name == field.name))
                else {
                    return Err(LoweringError::InvalidConstruct(format!(
                        "`{name}` has no field `{}`", field.name
                    )));
                };
                let offset = fl.offset;
                let store_size = fl.size;
                // A generic type gets one layout for every instantiation, laid
                // out with a word-sized placeholder per type parameter. An
                // aggregate type argument is bigger than that, so the store
                // runs past its own slot and the read comes back garbage —
                // `One(only: Big(…))` with a 24-byte Big segfaulted,
                // silently (#781). Refuse instead, at the field whose two
                // sizes disagree.
                //
                // Only when the value is stored *inline*. A field that holds a
                // reference has a word-sized slot on purpose and its value's
                // own size says nothing about it:
                //
                //   `Owned<T>` heap-allocates just below, so any size fits.
                //   `Handle<T>?` is a niche — the handle *is* the value and
                //   `none` is the all-ones sentinel — so it occupies 8 bytes
                //   even though `Option(Handle).size()` reports 16.
                //   `Link<T>?` is the same niche, and its `none` is often
                //   still an untyped tagged option at this point — the
                //   field's own declared type is what settles it.
                let stores_a_reference = self.owned_payload(&fl.ty).is_some()
                    || self.ctx.niche_option_sentinel(&fl.ty).is_some()
                    || matches!(&val_ty, MirType::Option(inner) if inner.is_niche_payload())
                    || val_ty.is_niche_payload();
                let value_size = rask_layout::size_of(&val_ty, self.ctx.target());
                if !stores_a_reference
                    && val_ty.passed_by_address()
                    && !matches!(val_ty, MirType::Buffer)
                    && value_size > fl.size
                {
                    // Only a field whose slot came from a substituted
                    // type parameter has the generic explanation. Saying
                    // it either way sent anyone reading it looking for a
                    // generic that isn't there — a plain `[i32; 4]`
                    // field the layout pass couldn't size reported
                    // itself as a generic instantiation problem (#895).
                    let cause = if fl.is_type_param {
                        " — this instantiation is using the shared layout of a \
                         generic type, which gives every type parameter one word, \
                         and an aggregate that size doesn't fit. A settled \
                         instantiation gets a layout of its own; this one wasn't \
                         settled at the point the layout was picked. Hold the \
                         aggregate behind a field of its own, or use a concrete \
                         type here (#781, #814)"
                    } else {
                        ". The layout gave this field a slot too small for the \
                         value being stored, so the store would run past it into \
                         the next field. That is a compiler bug, not something \
                         the program can be rewritten around — please report it \
                         with this declaration"
                    };
                    return Err(LoweringError::InvalidConstruct(format!(
                        "field `{}` holds {} bytes but its slot is {}{}",
                        field.name, value_size, fl.size, cause
                    )));
                }

                // A `T?` or `T or E` field given a plain `T` has to be
                // wrapped here. Stored bare, the value landed where the tag
                // belongs — `Row { name: "bo" }` for a `string?` field put
                // the string's first word in the tag slot and left the
                // payload unwritten, so reading it back crashed (#376).
                // A niche field is a sentinel where a tag would be.
                // `type_to_mir` doesn't always keep the payload inside the
                // option, so read the declared type — and keep which niche it
                // is, since a handle's `none` and a link's `none` are
                // different words.
                let field_mir_ty = self.ctx.niche_option_mir_type(&fl.ty)
                    .unwrap_or_else(|| self.ctx.type_to_mir(&fl.ty));
                let field_niche = self.ctx.niche_option_sentinel(&fl.ty);
                let val_op = self.wrap_sum_field_value(
                    Some(&field_mir_ty), field_niche, &val_ty, val_op,
                );
                // A field declared `Owned<T>` given a `T` goes on the heap —
                // same boundary as an enum payload declared `Owned<T>` (#705).
                let val_op = match self.owned_payload(&fl.ty) {
                    Some(_) => self.box_into_owned_slot(val_op, &val_ty),
                    None => val_op,
                };
                self.start_at_linear_field(expr, &mut lit, &field.value);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: lit.local,
                    offset,
                    value: val_op,
                    store_size,
                    field: field_slot(&result_ty, layout, &field.name),
                }));
            }

            // Struct update syntax: `Point(x: 10, ..p)`. Every field not
            // given explicitly is copied from the spread base. Without this
            // the un-listed fields are left uninitialized and read garbage on
            // native (interp happens to zero-init).
            if let Some(spread_expr) = spread {
                if let Some(sl) = layout {
                    let explicit: std::collections::HashSet<&str> =
                        fields.iter().map(|f| f.name.as_str()).collect();
                    // Clone the field layouts we need before lowering the
                    // spread expression (which borrows self mutably).
                    let missing: Vec<(usize, MirType, u32, u32)> = sl.fields.iter()
                        .enumerate()
                        .filter(|(_, f)| !explicit.contains(f.name.as_str()))
                        .map(|(i, f)| (i, self.ctx.type_to_mir(&f.ty), f.offset, f.size))
                        .collect();
                    // The fields the spread fills that aren't Copy move out
                    // of the base (mem.ownership/O2), the same as if each were
                    // listed: `Holder(n: 2, ..a)` takes `a`, and `..o.h` would
                    // store parts `o` still owns.
                    let checked = self.ctx.lookup_raw_type(expr.id).and_then(|t| self.struct_fields_of(&t)).unwrap_or_default();
                    let moved_field = |this: &Self, name: &str| {
                        !explicit.contains(name)
                            && checked.iter().any(|(n, t)| n == name && !this.ctx.is_copy(t))
                    };
                    let takes_owned = sl.fields.iter().any(|f| moved_field(self, &f.name));
                    let (base_op, _) = if takes_owned {
                        self.lower_literal_part(spread_expr, false)?
                    } else {
                        self.lower_expr(spread_expr)?
                    };
                    let viewed: Vec<(usize, String, rask_types::Type)> = if matches!(spread_expr.kind, ExprKind::Field { .. }) {
                        checked
                            .iter()
                            .filter(|(n, _)| moved_field(self, n))
                            .filter(|(_, t)| !self.ctx.type_defs.is_linear_value(t) && !self.ctx.is_link_type(t))
                            .filter_map(|(n, t)| Some((sl.fields.iter().position(|f| &f.name == n)?, n.clone(), t.clone())))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    self.start_literal(expr, &mut lit);
                    for (idx, field_ty, offset, size) in missing {
                        let tmp = self.builder.alloc_temp(field_ty);
                        if let Some((_, name, ty)) = viewed.iter().find(|(i, ..)| *i == idx) {
                            let (base, fields) = Self::peel_field_path(spread_expr);
                            if let Some(root) = base.name().filter(|n| self.locals.contains_key(*n)) {
                                let path = std::iter::once(root).chain(fields).chain([name.as_str()]).collect::<Vec<_>>().join(".");
                                let view = crate::View {
                                    path,
                                    root: root.to_string(),
                                    ty: self.ctx.type_defs.display_type_names(ty).to_string(),
                                    at: spread_expr.span,
                                    bound: None,
                                    mutable: false,
                                    kind: crate::ViewKind::Field,
                                    bound_out_of: None,
                                    by_instance: false,
                                    owed: None,
                                };
                                self.builder.note_view(tmp, view);
                            }
                        }
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: tmp,
                            rvalue: MirRValue::Field {
                                base: base_op.clone(),
                                field_index: idx as u32,
                                byte_offset: Some(offset),
                                access: FieldAccess::Sized(size),
                            },
                        }));
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                            addr: lit.local,
                            offset,
                            value: MirOperand::Local(tmp),
                            store_size: size,
                            field: match &result_ty {
                                MirType::Struct(sid) => Some(crate::FieldSlot { layout: sid.id, field: idx as u32 }),
                                _ => None,
                            },
                        }));
                    }
                }
            }
            } // end else (non-enum-variant struct literal)
            self.start_literal(expr, &mut lit);
            Ok((MirOperand::Local(lit.local), result_ty))
        }

    /// Clear a literal's storage. Fields are stored into it as each is
    /// evaluated, in source order.
    fn begin_literal(&mut self, ty: &MirType) -> Literal {
        let local = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local }));
        Literal { local, ty: ty.clone(), started: false }
    }

    /// Start the literal before storing a field that holds a resource.
    fn start_at_linear_field(&mut self, literal: &Expr, lit: &mut Literal, field: &Expr) {
        if !lit.started && self.checked_type_of(field).is_some_and(|t| self.ctx.type_defs.is_linear_value(&t)) {
            self.start_literal(literal, lit);
        }
    }

    /// From here on a resource literal owes its cleanup: at its first field
    /// that holds a resource, or once complete. Before that point only plain
    /// fields are in it, so a `try` there leaks nothing: `Conn(id: try
    /// get(n))` (#2710's review). A `try` in a later field leaves the
    /// half-built value open and is refused (#2710). The plain part is
    /// built in a temp of its own, moved into the owing one here, since the
    /// ownership check starts a temp's debt where its storage is cleared.
    fn start_literal(&mut self, literal: &Expr, lit: &mut Literal) {
        if std::mem::replace(&mut lit.started, true) {
            return;
        }
        if !self.checked_type_of(literal).is_some_and(|t| self.ctx.type_defs.is_linear_value(&t)) {
            return;
        }
        let owing = self.builder.alloc_temp(lit.ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: owing, rvalue: MirRValue::Use(MirOperand::Local(lit.local)) }));
        self.note_unnamed_linear(literal, &MirOperand::Local(owing));
        lit.local = owing;
    }

    /// Store an already-lowered value as field `i` of a variant's payload.
    pub(super) fn store_variant_operand(
        &mut self,
        result_local: crate::LocalId,
        payload_offset: u32,
        fields: &[rask_layout::FieldLayout],
        i: usize,
        val: MirOperand,
        val_ty: &MirType,
    ) {
        let store = self.variant_store(result_local, payload_offset, fields, i, val, val_ty);
        self.builder.push_stmt(store);
    }

    /// The store of field `i` of a variant's payload, after wrapping or
    /// boxing the value as the field's declared type asks.
    fn variant_store(
        &mut self,
        result_local: crate::LocalId,
        payload_offset: u32,
        fields: &[rask_layout::FieldLayout],
        i: usize,
        val: MirOperand,
        val_ty: &MirType,
    ) -> MirStmt {
        let (offset, field_size) = match fields.get(i) {
            Some(f) => (payload_offset + f.offset, f.size),
            None => (payload_offset + (i as u32 * 8), 8),
        };
        // A `T?` or `T or E` payload given a plain `T` is wrapped, as a
        // struct field's is. Stored bare, `Sh.Opt(o: [1, 2], w: 3)` put the
        // vector's pointer where the option's tag belongs: the match read `o`
        // as absent, and dropping the enum freed the tag word as a vector.
        let val = match fields.get(i) {
            Some(f) => {
                let field_ty = self.ctx.niche_option_mir_type(&f.ty).unwrap_or_else(|| self.ctx.type_to_mir(&f.ty));
                let niche = self.ctx.niche_option_sentinel(&f.ty);
                self.wrap_sum_field_value(Some(&field_ty), niche, val_ty, val)
            }
            None => val,
        };
        // A payload declared `Owned<T>` is a pointer slot, and the value
        // arriving is a `T` — OW5 lets a `T` stand where `Owned<T>` is asked
        // for. Put it on the heap and store the pointer. Storing the value
        // instead wrote 16 bytes of enum into an 8-byte slot, clobbering the
        // next payload, and the recursive read came back as a tag used for an
        // address (#705).
        let val = match fields.get(i).and_then(|f| self.owned_payload(&f.ty)) {
            Some(_) => self.box_into_owned_slot(val, val_ty),
            None => val,
        };
        // The field's own width: an aggregate (a string's 16 bytes, an
        // embedded struct) is copied whole (#387), and a scalar is stored at
        // its declared size, never widened into the next field.
        MirStmt::dummy(MirStmtKind::Store {
            addr: result_local,
            offset,
            value: val,
            store_size: field_size,
            field: None,
        })
    }

    /// ER23: what a tested pattern binds from `expr`. `Type as v` binds the
    /// matching side's payload; which side is decided by type identity.
    fn tested_bind_type(&mut self, expr: &Expr, pattern: &Pattern, val_ty: &MirType, is_niche: bool) -> Result<Option<MirType>, LoweringError> {
        let PatternKind::TypePat { ty, .. } = &pattern.kind else {
            return Ok(self.payload_type_of_niche(expr, val_ty, is_niche));
        };
        let err_side = self.pattern_is_err_side(pattern, &super::type_pat_name(ty), val_ty)?;
        Ok(if let MirType::Result { ok, err } = val_ty {
            Some(if err_side { *err.clone() } else { *ok.clone() })
        } else if err_side {
            self.err_type_of(expr, val_ty)
        } else {
            self.payload_type_of_niche(expr, val_ty, is_niche)
        })
    }

    /// `let P = init` with a pattern that tests, and the guard
    /// `let P = init else { … }`. The pattern is tested as `if init is P`
    /// tests it, the `else` runs when it fails and leaves, and the bindings
    /// stay in scope for the rest of the block. Without an `else` the checker
    /// proved the test can't fail.
    pub(super) fn lower_let_pattern(&mut self, pattern: &Pattern, init: &Expr, else_branch: Option<&Expr>) -> Result<(), LoweringError> {
        // The `else` sees the names the pattern shadows as they were before.
        let outer = self.save_names(pattern.bound_names());
        let ok_block = self.builder.create_block();
        let else_block = self.builder.create_block();
        self.lower_is_pattern_to(init, pattern, ok_block, else_block)?;
        self.guard_else(ok_block, else_block, else_branch, pattern, outer)
    }

    /// The guard's two ways out of a test that jumped to `ok_block` or
    /// `else_block`; lowering carries on in `ok_block`.
    fn guard_else(&mut self, ok_block: crate::BlockId, else_block: crate::BlockId, else_branch: Option<&Expr>, pattern: &Pattern, outer: Vec<super::SavedName>) -> Result<(), LoweringError> {
        self.builder.switch_to_block(else_block);
        if let Some(else_branch) = else_branch {
            let inner = self.save_names(pattern.bound_names());
            self.restore_names(outer);
            self.lower_expr(else_branch)?;
            self.restore_names(inner);
        }
        if self.builder.current_block_unterminated() {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        }
        self.builder.switch_to_block(ok_block);
        Ok(())
    }

    fn lower_if_let(&mut self, expr: &Expr, pattern: &Pattern, then_branch: &Expr, else_branch: Option<&Expr>, else_binding: Option<&str>, is_stmt: bool) -> Result<TypedOperand, LoweringError> {
            // `if s is Circle(r) | Square(r)`: the condition lowering tests each
            // alternative and merges what they bind, so this is a plain `if` on
            // that condition. The checker gives an or-pattern no `else as`.
            if super::match_lower::contains_or(pattern) && else_binding.is_none() {
                let cond = Expr {
                    id: rask_ast::NodeId::DUMMY,
                    kind: ExprKind::IsPattern { expr: Box::new(expr.clone()), pattern: pattern.clone() },
                    span: expr.span,
                };
                return self.lower_if(&cond, then_branch, else_branch, is_stmt);
            }
            let (val, val_ty) = self.lower_scrutinee(expr)?;

            // `if p is Point(x: 0, y) { … }` on a plain struct tests fields,
            // not a tag: it's the two-arm struct match `Point(…) => then,
            // _ => else`, which has the per-field tests already.
            if matches!(val_ty, MirType::Struct(_)) && matches!(&pattern.kind, PatternKind::Struct { .. }) {
                let otherwise = else_branch.cloned().unwrap_or_else(|| Expr {
                    id: then_branch.id,
                    kind: ExprKind::Block(Vec::new()),
                    span: then_branch.span,
                });
                let arms = [
                    rask_ast::expr::MatchArm { pattern: pattern.clone(), guard: None, body: Box::new(then_branch.clone()) },
                    rask_ast::expr::MatchArm { pattern: Pattern::new(rask_ast::NodeId::DUMMY, PatternKind::Wildcard, rask_ast::Span::new(0, 0)), guard: None, body: Box::new(otherwise) },
                ];
                // The `is` lowering puts its own names back.
                let outer_names = self.arm_names.take();
                let lowered = self.lower_struct_match(expr, val, val_ty, &arms, is_stmt);
                self.arm_names = outer_names;
                return lowered;
            }
            let niche = self.option_niche(expr, &val_ty);
            let is_niche = niche.is_some();

            // Type-context resolution, so `if r is ErrEnum [as e]` against
            // `T or ErrEnum` routes to the err side (tag 1) instead of
            // falling through to 0 like the bare `pattern_tag` does — and a
            // variant of that error enum tests both layers.
            let then_block = self.builder.create_block();
            let else_block = self.builder.create_block();
            let merge_block = self.builder.create_block();

            let test = self.emit_is_test(expr, &val, &val_ty, niche, pattern, else_block)?;
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: then_block }));

            // Then block: bind payload, evaluate body
            self.builder.switch_to_block(then_block);
            // ER23: `Type as v` binds the matching side's payload. Which side
            // is decided by type identity (capitalization only as last resort,
            // inside pattern_is_err_side).
            let bind_ty = self.tested_bind_type(expr, pattern, &val_ty, is_niche)?;
            let outer = self.save_names(pattern.bound_names());
            self.bind_tested_pattern(&test, pattern, expr, val.clone(), bind_ty, is_niche, &val_ty);
            let (then_val, then_ty) = self.lower_expr(then_branch)?;
            self.restore_names(outer);
            let result_slot = self.match_result_slot(is_stmt);
            // The type of a branch that reaches the merge, as `lower_if` does.
            let mut result_ty = None;
            if self.builder.current_block_unterminated() {
                if !self.leaves(then_branch) {
                    result_ty = Some(then_ty.clone());
                }
                self.assign_arm_result(result_slot, then_val, then_branch.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));
            }

            // Else block: evaluate else branch or default to zero-value
            self.builder.switch_to_block(else_block);
            if let Some(else_expr) = else_branch {
                // ER22: `else as e` binds what the test ruled out.
                let mut shadowed = None;
                if let Some(name) = else_binding {
                    let (rest, other_ty) = self.else_binding_value(&val, &val_ty, pattern)?;
                    let local = self.builder.alloc_local(name.to_string(), other_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: local,
                        rvalue: MirRValue::Use(rest),
                    }));
                    shadowed = Some((name.to_string(), self.locals.insert(name.to_string(), (local, other_ty))));
                }
                let (else_val, else_ty) = self.lower_expr(else_expr)?;
                if let Some((name, prev)) = shadowed {
                    match prev {
                        Some(p) => { self.locals.insert(name, p); }
                        None => { self.locals.remove(&name); }
                    }
                }
                if self.builder.current_block_unterminated() && !self.leaves(else_expr) {
                    result_ty.get_or_insert(else_ty);
                }
                if self.builder.current_block_unterminated() {
                    self.assign_arm_result(result_slot, else_val, else_expr.span);
                }
            } else if self.builder.current_block_unterminated() {
                // No else branch — initialize to default zero value
                self.assign_arm_result(result_slot, MirOperand::Constant(MirConst::Int(0)), expr.span);
            }
            if self.builder.current_block_unterminated() {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));
            }

            self.builder.switch_to_block(merge_block);
            Ok(self.match_result(result_slot, result_ty.unwrap_or(then_ty)))
        }

    /// ER22: what `else as e` holds after `if val is <pattern>` missed — the
    /// value without the leaf the pattern named, and its type.
    ///
    /// On a two-branch value that's the other side's payload. A flat `T? or E`
    /// has three leaves, so two are left and they make a new value: testing
    /// `T` leaves `E?`, testing `none` leaves `T or E`. Neither is a payload
    /// the scrutinee holds, so it's built here. Testing `E` leaves the `T?`
    /// that is the success side's payload as it stands (#1454). A union error
    /// less the member tested is still a result, over the members left.
    fn else_binding_value(
        &mut self,
        val: &MirOperand,
        val_ty: &MirType,
        pattern: &rask_ast::expr::Pattern,
    ) -> Result<(MirOperand, MirType), LoweringError> {
        if let (MirType::Result { ok, err }, Some(path)) = (val_ty, self.deep_result_path(pattern, val_ty)) {
            if let Some(inner_path) = &path.inner {
                return self.nested_rest_after_leaf(val, ok, err, inner_path);
            }
            if let (Some((tested, _)), None) = (path.member, &path.variant) {
                return Ok(self.union_rest_after_member(val, ok, err, tested));
            }
        }
        if let MirType::Result { ok, err } = val_ty {
            if let MirType::Option(payload) = ok.as_ref() {
                match self.flat_leaf_named(pattern, val_ty)? {
                    Some(0) => return Ok(self.flat_rest_after_payload(val, err)),
                    Some(1) => return Ok(self.flat_rest_after_none(val, ok, payload, err)),
                    _ => {}
                }
            }
        }
        let other_ty = match val_ty {
            MirType::Result { ok, err } => {
                // The test may be bare, `is MyErr` with no `as` (#1516).
                let err_side = match &pattern.kind {
                    rask_ast::expr::PatternKind::TypePat { .. } | rask_ast::expr::PatternKind::Ident(_) => {
                        match super::match_lower::pattern_name(pattern) {
                            Some(name) => self.pattern_is_err_side(pattern, &name, val_ty)?,
                            None => false,
                        }
                    }
                    _ => false,
                };
                if err_side { (**ok).clone() } else { (**err).clone() }
            }
            _ => MirType::I64,
        };
        let local = self.builder.alloc_temp(other_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: local,
            rvalue: self.payload_field(val.clone(), val_ty, &other_ty),
        }));
        Ok((MirOperand::Local(local), other_ty))
    }

    /// `E?` out of a flat `T? or E` that isn't a `T`: the error as `Some`,
    /// or `none` when the success side held none.
    fn flat_rest_after_payload(&mut self, val: &MirOperand, err_ty: &MirType) -> (MirOperand, MirType) {
        let rest_ty = MirType::Option(Box::new(err_ty.clone()));
        let dst = self.builder.alloc_temp(rest_ty.clone());
        let (err_blk, ok_blk, done_blk) = self.branch_on_err_tag(val);

        self.builder.switch_to_block(err_blk);
        let e = self.emit_option_payload(val.clone(), err_ty.clone(), false);
        let some = self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::AnnotatedBinding,
            MirOperand::Local(e),
            err_ty,
            &rest_ty,
        );
        self.assign_and_goto(dst, some, done_blk);

        self.builder.switch_to_block(ok_blk);
        let none = self.builder.alloc_temp(rest_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: none,
            offset: rask_types::abi::TAG_OFFSET,
            value: MirOperand::Constant(MirConst::Int(1)),
            store_size: 8,
            field: None,
        }));
        self.assign_and_goto(dst, MirOperand::Local(none), done_blk);

        self.builder.switch_to_block(done_blk);
        (MirOperand::Local(dst), rest_ty)
    }

    /// `T or E` out of a flat `T? or E` that isn't `none`: the error stays
    /// the error, with its origin; the success side's option holds a `T`,
    /// which becomes the result's payload.
    fn flat_rest_after_none(
        &mut self,
        val: &MirOperand,
        opt_ty: &MirType,
        payload_ty: &MirType,
        err_ty: &MirType,
    ) -> (MirOperand, MirType) {
        let rest_ty = MirType::Result { ok: Box::new(payload_ty.clone()), err: Box::new(err_ty.clone()) };
        let dst = self.builder.alloc_temp(rest_ty.clone());
        let (err_blk, ok_blk, done_blk) = self.branch_on_err_tag(val);

        self.builder.switch_to_block(err_blk);
        let e = self.emit_option_payload(val.clone(), err_ty.clone(), false);
        let failed = self.rewrap_err(val, MirOperand::Local(e), err_ty, &rest_ty);
        self.assign_and_goto(dst, failed, done_blk);

        self.builder.switch_to_block(ok_blk);
        // The option sits inline in the payload slot: its address, not a load.
        let inner = self.builder.alloc_temp(opt_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: inner,
            rvalue: self.payload_field(val.clone(), &MirType::Result { ok: Box::new(opt_ty.clone()), err: Box::new(err_ty.clone()) }, opt_ty),
        }));
        let t = self.emit_option_payload(MirOperand::Local(inner), payload_ty.clone(), false);
        let succeeded = self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::AnnotatedBinding,
            MirOperand::Local(t),
            payload_ty,
            &rest_ty,
        );
        self.assign_and_goto(dst, succeeded, done_blk);

        self.builder.switch_to_block(done_blk);
        (MirOperand::Local(dst), rest_ty)
    }

    /// What is left of `(A or B) or E` once `A` (or `B`) is ruled out: the
    /// other leaf of the inner result and `E`, as one `B or E` (or `A or E`).
    /// The error stays the error, with its origin; when the success side's
    /// inner result held the leaf that is left, that becomes the payload.
    ///
    /// A member of the inner result's error union leaves the inner result over
    /// the members that are left, still inside the join's: `(T or (A | B)) or
    /// J` less `A` is `(T or B) or J`, the type the checker gives it
    /// (`without_leaf`). A variant can't be tested this way (`else as` needs a
    /// leaf of the type to take out), so none arrives here.
    fn nested_rest_after_leaf(
        &mut self,
        val: &MirOperand,
        inner_ty: &MirType,
        err_ty: &MirType,
        tested: &super::result_path::ResultPath,
    ) -> Result<(MirOperand, MirType), LoweringError> {
        let MirType::Result { ok: inner_ok, err: inner_err } = inner_ty else {
            unreachable!("an inner path is only made for a success side that is a result")
        };
        if tested.variant.is_some() || tested.inner.is_some() {
            return Err(LoweringError::InvalidConstruct(
                "`else as` after a test that names a variant inside a join's own `T or E`: \
                 the checker only binds the rest after a leaf type"
                    .to_string(),
            ));
        }
        // What is left of the inner result. A member of its error union
        // leaves a result over the other members; a plain side leaves the
        // other side.
        let member = tested.member.as_ref().map(|(i, _)| *i);
        let left_ty = match member {
            Some(_) => MirType::Result {
                ok: inner_ok.clone(),
                err: Box::new(Self::union_without_member(inner_err, member.unwrap())),
            },
            // Testing the inner success side leaves the inner error, and the
            // other way round.
            None if tested.err => (**inner_ok).clone(),
            None => (**inner_err).clone(),
        };
        let outer_ty = MirType::Result { ok: Box::new(inner_ty.clone()), err: Box::new(err_ty.clone()) };
        let rest_ty = MirType::Result { ok: Box::new(left_ty.clone()), err: Box::new(err_ty.clone()) };
        let dst = self.builder.alloc_temp(rest_ty.clone());
        let (err_blk, ok_blk, done_blk) = self.branch_on_err_tag(val);

        self.builder.switch_to_block(err_blk);
        let e = self.emit_option_payload(val.clone(), err_ty.clone(), false);
        let failed = self.rewrap_err(val, MirOperand::Local(e), err_ty, &rest_ty);
        self.assign_and_goto(dst, failed, done_blk);

        // The inner result sits inline in the payload slot, so it is read by
        // address, and its payload is the one leaf the test left.
        self.builder.switch_to_block(ok_blk);
        let inner = self.builder.alloc_temp(inner_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: inner,
            rvalue: self.payload_field(val.clone(), &outer_ty, inner_ty),
        }));
        let left = match member {
            Some(i) => self.union_rest_after_member(&MirOperand::Local(inner), inner_ok, inner_err, i).0,
            None => MirOperand::Local(self.emit_option_payload(MirOperand::Local(inner), left_ty.clone(), false)),
        };
        let succeeded = self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::AnnotatedBinding,
            left,
            &left_ty,
            &rest_ty,
        );
        self.assign_and_goto(dst, succeeded, done_blk);

        self.builder.switch_to_block(done_blk);
        Ok((MirOperand::Local(dst), rest_ty))
    }

    /// The union of the members left once member `tested` is out, or the one
    /// member standing alone.
    fn union_without_member(union_ty: &MirType, tested: usize) -> MirType {
        let MirType::Union(members) = union_ty else { unreachable!("a union member path is only made for a union") };
        let rest: Vec<MirType> =
            members.iter().enumerate().filter(|(i, _)| *i != tested).map(|(_, m)| m.clone()).collect();
        match &rest[..] {
            [only] => only.clone(),
            _ => MirType::Union(rest),
        }
    }

    /// `T or B` out of a `T or (A | B)` that isn't an `A`: the success side as
    /// it was, and the error moved into the union of the members left, or
    /// standing alone when one is left.
    fn union_rest_after_member(
        &mut self,
        val: &MirOperand,
        ok_ty: &MirType,
        union_ty: &MirType,
        tested: usize,
    ) -> (MirOperand, MirType) {
        let MirType::Union(members) = union_ty else { unreachable!("a union member path is only made for a union") };
        let rest: Vec<(usize, MirType)> =
            members.iter().cloned().enumerate().filter(|(i, _)| *i != tested).collect();
        let rest_err = Self::union_without_member(union_ty, tested);
        let rest_ty = MirType::Result { ok: Box::new(ok_ty.clone()), err: Box::new(rest_err.clone()) };
        let dst = self.builder.alloc_temp(rest_ty.clone());
        let (err_blk, ok_blk, done_blk) = self.branch_on_err_tag(val);

        // A union carries its member index ahead of the member's bytes.
        self.builder.switch_to_block(err_blk);
        let union_val = self.emit_option_payload(val.clone(), union_ty.clone(), false);
        let index = self.emit_enum_tag(MirOperand::Local(union_val));
        let blocks: Vec<crate::BlockId> = rest.iter().map(|_| self.builder.create_block()).collect();
        let cases = rest.iter().zip(&blocks).map(|((i, _), b)| (*i as u64, *b)).collect();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: MirOperand::Local(index),
            cases,
            default: blocks[0],
        }));
        for ((_, member_ty), block) in rest.iter().zip(blocks) {
            self.builder.switch_to_block(block);
            let member = self.builder.alloc_temp(member_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: member,
                rvalue: MirRValue::Field {
                    base: MirOperand::Local(union_val),
                    field_index: 0,
                    byte_offset: Some(rask_layout::payload_offset_of(union_ty, self.ctx.target())),
                    access: FieldAccess::for_field(member_ty, rask_layout::size_of(member_ty, self.ctx.target())),
                },
            }));
            let err_val = match &rest_err {
                MirType::Union(_) => self
                    .wrap_operand_into_union(&MirOperand::Local(member), member_ty, &rest_err)
                    .expect("a member of the union it came from"),
                _ => MirOperand::Local(member),
            };
            let failed = self.rewrap_err(val, err_val, &rest_err, &rest_ty);
            self.assign_and_goto(dst, failed, done_blk);
        }

        self.builder.switch_to_block(ok_blk);
        let t = self.emit_option_payload(val.clone(), ok_ty.clone(), false);
        let succeeded = self.coerce_into_wrapper(
            rask_ast::coercion::CoercionSite::AnnotatedBinding,
            MirOperand::Local(t),
            ok_ty,
            &rest_ty,
        );
        self.assign_and_goto(dst, succeeded, done_blk);

        self.builder.switch_to_block(done_blk);
        (MirOperand::Local(dst), rest_ty)
    }

    /// `err` as the error side of `rest_ty`, keeping the origin `from` (a
    /// failed result) recorded.
    fn rewrap_err(&mut self, from: &MirOperand, err: MirOperand, err_ty: &MirType, rest_ty: &MirType) -> MirOperand {
        let failed = self
            .wrap_err_branch(&err, err_ty, rest_ty)
            .expect("an error is the err side of its own result");
        if let MirOperand::Local(slot) = &failed {
            for (offset, ty) in [
                (crate::types::RESULT_ORIGIN_LINE_OFFSET, MirType::U32),
                (crate::types::RESULT_ORIGIN_FILE_OFFSET, MirType::Ptr),
            ] {
                let size = rask_layout::size_of(&ty, self.ctx.target());
                let word = self.builder.alloc_temp(ty);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: word,
                    rvalue: MirRValue::Field {
                        base: from.clone(),
                        field_index: 0,
                        byte_offset: Some(offset),
                        access: FieldAccess::Sized(size),
                    },
                }));
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: *slot,
                    offset,
                    value: MirOperand::Local(word),
                    store_size: size,
                    field: None,
                }));
            }
        }
        failed
    }

    /// Branch on a result's tag: (err block, ok block, the block both reach).
    fn branch_on_err_tag(&mut self, val: &MirOperand) -> (crate::BlockId, crate::BlockId, crate::BlockId) {
        let tag = self.emit_option_tag(val, None);
        let err_blk = self.builder.create_block();
        let ok_blk = self.builder.create_block();
        let done_blk = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(tag),
            then_block: err_blk,
            else_block: ok_blk,
        }));
        (err_blk, ok_blk, done_blk)
    }

    fn assign_and_goto(&mut self, dst: crate::LocalId, value: MirOperand, target: crate::BlockId) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Use(value),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target }));
    }

    fn lower_take(&mut self, expr: &Expr, place: &Expr) -> Result<TypedOperand, LoweringError> {
            // A field's bytes are moved out and its slot zeroed, as `let old =
            // self.f` ahead of a refill does: what comes back is this frame's
            // wherever the field sits. Read as a plain field, a field of an
            // element (`take v[0].next`) was a view of the element, and the
            // taken value was released by nobody (#2411).
            // A fixed array's element is a slot the same way (`take a[1]`):
            // read as a value it was a view of the array, and the taken
            // value went unreleased.
            // A place behind a raw pointer (`take p.v`, `take p[1]`) is a slot
            // too. Read as a plain value it was a view of whatever the
            // pointer reaches, and the taken value leaked.
            let slot = match &place.kind {
                _ if self.through_pointer(place) => self.place_addr(place)?,
                ExprKind::Index { object, .. } if self.is_fixed_array(object) => self.place_addr(place)?,
                _ => None,
            };
            let (val, ty) = if let Some((addr, elem_ty)) = slot {
                let size = rask_layout::size_of(&elem_ty, self.ctx.target());
                let dst = self.builder.alloc_temp(elem_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(dst),
                    func: crate::runtime_ops::field_take(),
                    args: vec![addr, MirOperand::Constant(MirConst::Int(size as i64))],
                }));
                self.builder.note_taking_temp(dst);
                (MirOperand::Local(dst), elem_ty)
            } else if matches!(place.kind, ExprKind::Field { .. }) {
                let (val, ty) = self.lower_field_move_out(place, true)?;
                if let MirOperand::Local(l) = &val {
                    self.builder.note_taking_temp(*l);
                }
                match (ty, self.ctx.lookup_raw_type(place.id)) {
                    (MirType::Ptr, Some(t)) => (val, self.ctx.type_to_mir(&t)),
                    (ty, _) => (val, ty),
                }
            } else {
                let (val, ty) = self.lower_expr(place)?;
                if let (ExprKind::Field { .. }, MirOperand::Local(l)) = (&place.kind, &val) {
                    self.builder.note_taking_temp(*l);
                }
                (val, ty)
            };
            let niche = self.option_niche(place, &ty);
            let is_niche = niche.is_some();
            let payload_ty = match &ty {
                MirType::Option(inner) => (**inner).clone(),
                MirType::Result { ok, .. } => (**ok).clone(),
                _ => MirType::I64,
            };
            let name = format!("__taken_{}", self.closure_counter);
            self.closure_counter += 1;
            let taken = self.builder.alloc_local(name, ty.clone());

            let tag = self.emit_option_tag(&val, niche);
            let present_block = self.builder.create_block();
            let absent_block = self.builder.create_block();
            let merge_block = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(tag),
                then_block: absent_block,
                else_block: present_block,
            }));

            // Present: the payload is wrapped into an option built here,
            // rather than named where it sits. The place is about to hold
            // `none`, so what it held belongs to this frame now, whoever owned
            // the place. Named in place, it stayed part of the place's owner,
            // and `take self.pending` in a `mutate self` method was released
            // by nobody: the caller's struct holds `none` (tiered_store).
            self.builder.switch_to_block(present_block);
            let payload = self.emit_option_payload(val.clone(), payload_ty.clone(), is_niche);
            let (wrapped, _) = self.wrap_for_option_place(MirOperand::Local(payload), payload_ty, &ty);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: taken,
                rvalue: MirRValue::Use(wrapped),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));

            self.builder.switch_to_block(absent_block);
            self.fill_absent(taken);
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));

            self.builder.switch_to_block(merge_block);
            // The `none` carries the place's own node id so it picks up the
            // slot's option layout (niche or tagged) instead of guessing.
            // The write releases nothing: the payload is `taken`'s now.
            // Released, `take v[0].next` freed the box the taker then freed
            // again (#2411).
            self.take_writes.insert(expr.id);
            let absent = Expr {
                id: place.id,
                kind: ExprKind::None,
                span: expr.span,
            };
            self.lower_stmt(&rask_ast::stmt::Stmt {
                id: expr.id,
                kind: rask_ast::stmt::StmtKind::Assign {
                    target: place.clone(),
                    value: absent,
                    op: None,
                },
                span: expr.span,
            })?;
            Ok((MirOperand::Local(taken), ty))
        }

    fn lower_null_coalesce(&mut self, expr: &Expr, value: &Expr, default: &Expr) -> Result<TypedOperand, LoweringError> {
            let (val, val_ty) = self.lower_expr(value)?;
            // Nothing to fall back from. `if x? { … x ?? -1 … }` rebinds `x`
            // to the payload inside the block, so by the time `??` sees it
            // the value is a bare `i32` — and reading a tag out of one and
            // dereferencing at that offset segfaulted. The interpreter hands
            // the value straight back, so that is the answer.
            let is_two_branch = matches!(
                val_ty,
                MirType::Option(_) | MirType::Result { .. }
            ) || self.option_is_niche(value, &val_ty);
            if !is_two_branch {
                return Ok((val, val_ty));
            }
            let niche = self.option_niche(value, &val_ty);
            let is_niche = niche.is_some();
            let tag_local = self.emit_option_tag(&val, niche);

            let some_block = self.builder.create_block();
            let none_block = self.builder.create_block();
            let merge_block = self.builder.create_block();

            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(tag_local),
                then_block: none_block,
                else_block: some_block,
            }));

            self.builder.switch_to_block(some_block);
            // ER14a: a still-wrapped right side means the chain carries the
            // layer onward, so a present left operand goes back untouched.
            // Only a collapsing `??` reads the payload out.
            let keeps_shape = self.ctx.fallback_keeps_shape.contains(&expr.id);
            // The checker often leaves this node's type an unresolved var,
            // and reading the payload as an opaque pointer hands back the
            // slot's address instead of the value. The lowered receiver
            // knows its own ok type — take that when the checker has
            // nothing better.
            let payload_ty = if keeps_shape {
                val_ty.clone()
            } else {
                Self::better_payload_ty(
                    self.extract_payload_type(value),
                    match &val_ty {
                        MirType::Result { ok, .. } => Some((**ok).clone()),
                        MirType::Option(inner) => Some((**inner).clone()),
                        _ => None,
                    },
                ).unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:coalesce_payload"))
            };
            let result_local = if keeps_shape {
                let slot = self.builder.alloc_temp(payload_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: slot,
                    rvalue: MirRValue::Use(val),
                }));
                slot
            } else {
                let payload = self.emit_option_payload(val, payload_ty.clone(), is_niche);
                // Either side may be a copy out of borrowed storage
                // (`v.get(i) ?? fallback`), and the result is one value
                // whichever side it came from. So each side that copies takes
                // its references here, and the result owns what it holds on
                // both paths.
                let inner = self.ctx.lookup_raw_type(value.id).and_then(|t| t.as_option().cloned());
                if self.reads_borrowed_storage(value) {
                    if let Some(inner) = &inner {
                        self.retain_bound_copy(payload, inner);
                    }
                }
                // A payload that isn't Copy has no copy to take: on the
                // present path the result is the left side's own storage,
                // as `o!` is. Out of a borrowed `o` that is the caller's,
                // so returning it or giving it to a `take` is two owners
                // (`return o ?? fresh()` freed the caller's value at its
                // second release, #2547).
                if let Some(inner) = inner.filter(|t| !self.ctx.is_copy(t)) {
                    // In parentheses (see `place_text`), so a fix that appends `.clone()` reads right.
                    let shown = Self::place_text(expr);
                    self.note_forced_part(value, payload, Some(&inner), expr.span, shown);
                }
                payload
            };
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

            self.builder.switch_to_block(none_block);
            let (default_val, default_ty) = self.lower_expr(default)?;
            // Guard against a divergent default (`?? continue` / `?? break` /
            // `?? return`): if it already terminated the block, don't emit
            // the assignment+goto into a dead block.
            if self.builder.current_block_unterminated() {
                // The fallback is the other arm of the same value: `x ?? 5`
                // on an `i64??` is an `i64?`, and the `5` gains the layer.
                let default_val = self.coerce_into_wrapper(
                    rask_ast::coercion::CoercionSite::Branch,
                    default_val, &default_ty, &payload_ty,
                );
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::Use(default_val),
                }));
                if !keeps_shape && self.reads_borrowed_storage(default) {
                    if let Some(ty) = self.ctx.lookup_raw_type(default.id).map(std::borrow::Cow::into_owned) {
                        self.retain_bound_copy(result_local, &ty);
                    }
                }
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));
            }

            self.builder.switch_to_block(merge_block);
            Ok((MirOperand::Local(result_local), payload_ty))
        }

    fn lower_range(&mut self, expr: &Expr, start: Option<&Expr>, end: Option<&Expr>, inclusive: bool) -> Result<TypedOperand, LoweringError> {
            // The instance layout when there is one, else the declaration's
            // own — a `Range<T>`'s fields are all `T` or `bool`, so its
            // layout doesn't vary with the element and mono keeps one
            // (`struct#N` for every instantiation of the methods too).
            let range_ty = self.ctx.lookup_raw_type(expr.id);
            let Some((idx, sl)) = range_ty.as_deref().and_then(|t| self.ctx.struct_of(t)) else {
                return Err(LoweringError::InvalidConstruct(
                    "no layout for `Range` — the stdlib declaration is missing".into()
                ));
            };
            let layout_ty = MirType::Struct(StructLayoutId::new(idx, sl.size, sl.align));
            let offsets: Vec<(String, u32, u32)> = sl
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.offset, f.size))
                .collect();
            let result_local = self.builder.alloc_temp(layout_ty.clone());

            let start = start.map(|s| self.lower_expr(s)).transpose()?;
            let end = end.map(|e| self.lower_expr(e)).transpose()?;
            // The element type, for the constants this writes into its
            // fields: an `i128` field takes a 16-byte constant, and a plain
            // `1` stored there was read back as an address (#2272).
            let elem_ty = start.as_ref().or(end.as_ref()).map(|(_, t)| t.clone()).unwrap_or(MirType::I64);
            let int = |v: i64| match elem_ty {
                MirType::I128 | MirType::U128 => MirOperand::Constant(MirConst::Int128(v as i128)),
                MirType::F32 | MirType::F64 => MirOperand::Constant(MirConst::Float(v as f64)),
                _ => MirOperand::Constant(MirConst::Int(v)),
            };
            let bounded = end.is_some();
            let start_op = start.map(|(op, _)| op).unwrap_or_else(|| int(0));
            // An unbounded `0..` has no end to store; `bounded` is what the
            // sequence reads, and the slot keeps `start` so it is never a
            // stale word (R3).
            let end_op = end.map(|(op, _)| op).unwrap_or_else(|| start_op.clone());
            let one = int(1);
            let values: [(&str, MirOperand); 6] = [
                ("start", start_op),
                ("end", end_op),
                ("stride", one),
                ("inclusive", MirOperand::Constant(MirConst::Bool(inclusive))),
                ("descending", MirOperand::Constant(MirConst::Bool(false))),
                ("bounded", MirOperand::Constant(MirConst::Bool(bounded))),
            ];
            for (name, value) in values {
                let Some((_, offset, size)) = offsets.iter().find(|(n, _, _)| n == name) else {
                    continue;
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: result_local,
                    offset: *offset,
                    value,
                    store_size: *size,
                    field: None,
                }));
            }
            Ok((MirOperand::Local(result_local), layout_ty))
        }

    fn lower_optional_field(&mut self, object: &Expr, field: &str) -> Result<TypedOperand, LoweringError> {
            // `obj?.field` lowers to:
            //   if obj is Some(t): Some(t.field)
            //   if obj is None:    None
            // The result type is Option<typeof(t.field)>, NOT the payload
            // type. Earlier lowering ignored the field name and just
            // unwrapped the Option, which collapsed the chain to garbage
            // for any non-leaf access (#271).
            let (obj, obj_opt_ty) = self.lower_expr(object)?;
            let niche = self.option_niche(object, &obj_opt_ty);
            let is_niche = niche.is_some();
            let tag_local = self.emit_option_tag(&obj, niche);

            // Resolve the payload struct's layout to find the field's
            // index, type, and offset. Required for the Some-branch
            // load and to size the Option<field_ty> result.
            // Peel off any extra Option layers — the type checker's flatten
            // logic only fires when constraints have already resolved at
            // OptionalField time, so chained `?.` can store an
            // `Option<Option<T>>` raw type for the inner expression. We
            // want the bare T to look up the field on.
            // A linear field read out of the payload moves the part, as
            // `o.f` would.
            let mut moving = None;
            let mut payload_ty = self.extract_payload_type(object)
                .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:2206"));
            while let MirType::Option(inner) = payload_ty {
                payload_ty = *inner;
            }
            // `Heap<T>?`: the payload is the block, and the field lives in
            // the `T` it holds (#2260).
            let block_ty = payload_ty.clone();
            if let MirType::Heap(inner) = payload_ty {
                payload_ty = *inner;
            }
            // `Link<T>?`: the payload is the node's address, and the field
            // lives in the node it names, as for `l.field`.
            if let MirType::Link(node) = payload_ty {
                payload_ty = MirType::Struct(node);
            }
            let struct_field = match &payload_ty {
                MirType::Struct(StructLayoutId { id, .. }) => self.ctx.struct_layouts
                    .get(*id as usize)
                    .and_then(|layout| layout.fields.iter().enumerate().find(|(_, f)| f.name == *field))
                    .map(|(idx, fl)| {
                        if self.ctx.type_defs.is_linear_value(&fl.ty) {
                            moving = Some(format!("{}?.{field}", Self::place_text(object)));
                        }
                        (idx as u32, self.ctx.type_to_mir(&fl.ty), fl.offset, fl.size)
                    }),
                _ => None,
            };
            let tuple_field = || Self::resolve_tuple_field(&payload_ty, field, self.ctx.target())
                .and_then(|(idx, ty, off, size)| Some((idx, ty, off?, size?)));
            let Some((field_index, field_ty, byte_offset, field_size)) = struct_field.or_else(tuple_field) else {
                return Err(LoweringError::InvalidConstruct(format!(
                    "`?.{field}` on a payload of type {payload_ty:?} that has no field `{field}`"
                )));
            };

            // Flatten: if the field is already T?, the result stays T?
            // (matches check_expr.rs behavior). In that case the Some
            // branch just copies the field-Option through; no extra wrap.
            let field_is_option = matches!(field_ty, MirType::Option(_));
            let result_ty = if field_is_option {
                field_ty.clone()
            } else {
                MirType::Option(Box::new(field_ty.clone()))
            };
            let result_local = self.builder.alloc_temp(result_ty.clone());

            let some_block = self.builder.create_block();
            let none_block = self.builder.create_block();
            let merge_block = self.builder.create_block();

            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(tag_local),
                then_block: none_block,
                else_block: some_block,
            }));

            // Some branch: read field, then either copy through (flattened)
            // or wrap as Some.
            self.builder.switch_to_block(some_block);
            let value = {
                // A niche option is the payload itself: the address with
                // null for `none`. The field is read through it all the
                // same; handing back the address was the link, not its
                // field (#1732).
                let base = if is_niche {
                    obj.clone()
                } else {
                    let payload_local = self.emit_option_payload(obj.clone(), block_ty.clone(), false);
                    self.peel_heap_value(MirOperand::Local(payload_local), block_ty.clone()).0
                };
                let field_local = self.builder.alloc_temp(field_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: field_local,
                    rvalue: MirRValue::Field {
                        base,
                        field_index,
                        byte_offset: Some(byte_offset),
                        access: FieldAccess::Sized(field_size),
                    },
                }));
                if let Some(shown) = moving.take() {
                    self.builder.note_moving_part(field_local, shown);
                }
                MirOperand::Local(field_local)
            };
            if field_is_option {
                // The result is the same `X?` shape: copy it through.
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::Use(value),
                }));
            } else {
                // Filled as a new value, so the release pass gives the
                // result its own release. Written tag and payload apart, it
                // was never a value of the frame's, and the field copy it
                // held leaked: `println(o?.s ?? "n")` lost the string (#2226).
                self.fill_present(result_local, value);
            }
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

            self.builder.switch_to_block(none_block);
            self.fill_absent(result_local);
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

            self.builder.switch_to_block(merge_block);
            Ok((MirOperand::Local(result_local), result_ty))
        }

    fn lower_using_block(&mut self, name: &str, args: &[CallArg], body: &[Stmt]) -> Result<TypedOperand, LoweringError> {
            let ctx_fns = match name {
                "Multitasking" =>
                    Some(("rask_runtime_init", "rask_runtime_shutdown")),
                "ThreadPool" =>
                    Some(("rask_threadpool_init", "rask_threadpool_shutdown")),
                _ => None,
            };
            if let Some((init_fn, shutdown_fn)) = ctx_fns {
                // Worker count, or 0 for "one per core"
                let worker_count = if let Some(arg) = args.first() {
                    let (op, _ty) = self.lower_expr(&arg.expr)?;
                    op
                } else {
                    MirOperand::Constant(crate::operand::MirConst::Int(0))
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading(init_fn),
                    args: vec![worker_count],
                }));

                // The teardown is a scope exit, not a trailing statement. It
                // used to be pushed after the body and nothing else, so a
                // `return` inside the block walked straight past it: the
                // scheduler was never shut down, its workers were never
                // joined, and a task still releasing its closure raced the
                // process to the exit-time leak check (#1320, ~1 run in 5).
                // Registered the way `ensure` is, so every path out of the
                // body runs it — `return`, `try`'s error path, the tail.
                let cleanup_block = self.builder.create_block();
                let continue_block = self.builder.create_block();
                self.builder
                    .push_stmt(MirStmt::dummy(MirStmtKind::EnsurePush { cleanup_block }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: continue_block,
                }));
                self.builder.switch_to_block(cleanup_block);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading(shutdown_fn),
                    args: vec![],
                }));
                self.builder
                    .terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
                self.ensure_stack.push(cleanup_block);
                self.builder.switch_to_block(continue_block);

                let result = self.lower_block(body);

                // Leaving the block normally: stop the cleanup chain covering
                // it, then call the teardown here. A body that ends in a
                // `return` has terminated its block and leaves through the
                // cleanup chain; statements pushed after that still ran
                // before the return, so the teardown ran twice.
                self.ensure_stack.pop();
                if self.builder.current_block_unterminated() {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePop));
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: FunctionRef::reading(shutdown_fn),
                        args: vec![],
                    }));
                }
                result
            } else {
                self.lower_block(body)
            }
        }

    fn lower_with_as(&mut self, bindings: &[WithBinding], body: &[Stmt]) -> Result<TypedOperand, LoweringError> {
            // `with shared.read() as d { body }` / `.write()`: acquire, run the
            // body in this frame, release. It used to build a closure and hand it to Shared_read, and the
            // closure's return type was hardcoded i64: a block ending in a
            // string printed the pointer as a number, and a block ending in a
            // struct returned the address of a slot in the closure's own
            // frame — dead by the time the caller read it, so
            // `with db.write() as d { Out { id: d.next_id, name: "hi" } }`
            // came back with the id intact and the name gone.
            if bindings.len() == 1 {
                let binding = &bindings[0];
                if let ExprKind::MethodCall { object, method, args: call_args, .. } = &binding.source.kind {
                    let is_shared_access =
                        matches!(method.as_str(), "read" | "write" | "staged")
                        && call_args.is_empty();
                    if is_shared_access {
                        if self.is_shared_expr(object) {
                            // Which lock the block takes is the strategy's
                            // business (SH5) — the verb only says read or
                            // write. A `Local` box takes none. `staged` takes
                            // the exclusive lock either way and binds a copy.
                            let strategy = self.shared_strategy(object);
                            let syms = if method == "staged" {
                                strategy.staged_syms()
                            } else {
                                strategy.with_syms(method == "write")
                            };
                            return self.lower_box_with_block(object, binding, method == "read", body, &syms);
                        }
                    }
                }
            }

            // Default: simple alias binding (Vec/Map element, ...)
            // A `with v[i]` / `with m[k]` binding names the element where it
            // sits, so a write through it is a write to the element.
            let mut placed: Vec<PlacedElement> = Vec::new();
            let mut holds = Vec::new();
            let mut array_holds = Vec::new();
            let mut part_holds = Vec::new();
            let mut cuts: Vec<(&Expr, MirOperand)> = Vec::new();
            let mut elements: Vec<(&Expr, LocalId)> = Vec::new();
            for binding in bindings {
                // An element of a value this frame can't write is read-only,
                // as the checker binds it.
                let read_only = matches!(binding.source.kind, ExprKind::Index { .. })
                    && !self.root_is_writable(&binding.source);
                // Reached through a field (`self.items[0]`) just as much as by
                // bare name.
                let element = if let ExprKind::Index { object, index } = &binding.source.kind {
                    let map = match self.lang_of_expr(object) {
                        Some(rask_types::LangItem::Vec) => Some(false),
                        Some(rask_types::LangItem::Map) => Some(true),
                        _ => None,
                    };
                    if let Some(map) = map {
                        let (obj_op, _) = self.lower_expr(object)?;
                        let idx_op = self.lower_index_of(object, index)?;
                        // The alias check of a nested `with` reads this index
                        // later, after the body may have changed the variable
                        // it came from (`with v[i] as cur { i += 1; with v[i] … }`),
                        // so it keeps the value the element was opened at.
                        // A Map element is compared by slot, so its key stays as is.
                        let idx_op = match idx_op {
                            MirOperand::Local(l) if !map => {
                                let ty = self.builder.local_type(l).expect("a local has a type");
                                let at = self.builder.alloc_temp(ty);
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                    dst: at,
                                    rvalue: MirRValue::Use(MirOperand::Local(l)),
                                }));
                                MirOperand::Local(at)
                            }
                            other => other,
                        };
                        let elem_ty = self.index_result_ty(&binding.source, object);
                        Some((obj_op, idx_op, map, elem_ty))
                    } else {
                        None
                    }
                } else {
                    None
                };

                // A fixed-array element (`with rs[1]`, `with h.rooms[0]`) is
                // named where it sits too. Read as a value it was a copy, and
                // the body's writes never reached the array.
                // The block holds the array by its own bytes, as a `for mutate`
                // walk does, so handing the element or a linear part of it on
                // is caught: `with c[0] as s { v.push(s.h) }` freed the box
                // once in the vector and again with the array.
                let array_element = match &binding.source.kind {
                    ExprKind::Index { object, .. } if element.is_none() && self.is_fixed_array(object) => {
                        let array = self.place_addr(object)?;
                        // The slot, not what it points at: a `Heap` element
                        // binds the box, so `e = mk(5)` or `mutate e` replaces
                        // it in the array, as `for mutate` does (#2771).
                        let found = self.place_slot(&binding.source)?.map(|(at, ty)| (MirOperand::Local(at), ty));
                        if let (Some((array_addr, array_ty)), Some(_)) = (array, &found) {
                            let at = self.offset_address(array_addr, MirOperand::Constant(MirConst::Int(0)));
                            let size = rask_layout::size_of(&array_ty, self.ctx.target());
                            array_holds.push((at, size));
                        }
                        found
                    }
                    _ => None,
                };

                match (element, array_element) {
                    (Some((collection, at, map, elem_ty)), _) => {
                        let local = self.builder.alloc_local(binding.name.clone(), elem_ty.clone());
                        if let MirOperand::Local(c) = &collection {
                            holds.push((*c, Self::held_name(&binding.source), binding.source.span, (local, binding.name.clone())));
                        }
                        self.locals.insert(binding.name.clone(), (local, elem_ty.clone()));
                        if read_only {
                            self.read_only_withs.insert(local);
                        }
                        let slot = self.bind_element_in_place(local, collection.clone(), at.clone(), map);
                        if !map {
                            elements.push((&binding.source, slot));
                        }
                        placed.push(PlacedElement {
                            collection,
                            at,
                            by_slot: map,
                            slot,
                            elem: elem_ty.clone(),
                            name: binding.name.clone(),
                            via: PlacedElement::root_name(&binding.source),
                        });
                    }
                    (None, Some((addr, elem_ty))) => {
                        let local = self.builder.alloc_local(binding.name.clone(), elem_ty.clone());
                        if let Some((at, size)) = array_holds.pop() {
                            part_holds.push((at, size, Self::held_name(&binding.source), binding.source.span, (local, binding.name.clone())));
                        }
                        self.locals.insert(binding.name.clone(), (local, elem_ty.clone()));
                        if read_only {
                            self.read_only_withs.insert(local);
                        }
                        let slot = self.offset_address(addr, MirOperand::Constant(MirConst::Int(0)));
                        self.bind_place(local, slot);
                        elements.push((&binding.source, slot));
                        let none = MirOperand::Constant(MirConst::Int(0));
                        placed.push(PlacedElement {
                            collection: none.clone(),
                            at: none,
                            by_slot: true,
                            slot,
                            elem: elem_ty.clone(),
                            name: binding.name.clone(),
                            via: PlacedElement::root_name(&binding.source),
                        });
                    }
                    (None, None) => {
                        let (val, val_ty) = self.lower_expr(&binding.source)?;
                        let local = self.builder.alloc_local(binding.name.clone(), val_ty.clone());
                        self.locals.insert(binding.name.clone(), (local, val_ty));
                        if read_only {
                            self.read_only_withs.insert(local);
                        }
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: local,
                            rvalue: MirRValue::Use(val),
                        }));
                        if matches!(self.checked_type_of(&binding.source), Some(Type::ArrayView(_))) {
                            self.builder.note_writable_view(local);
                            cuts.push((&binding.source, MirOperand::Local(local)));
                        }
                    }
                }
            }
            let names: Vec<&str> = bindings.iter().map(|b| b.name.as_str()).collect();
            self.guard_with_cuts_disjoint(&cuts, &elements, &names);
            self.emit_with_alias_check(&placed);
            let opened = placed.len();
            self.open_with_elements.extend(placed);
            let mut opened_holds = Vec::new();
            for (c, name, at, b) in holds {
                opened_holds.push(self.builder.open_hold(c, None, name, crate::HoldForm::With, at, vec![b]));
            }
            for (c, size, name, at, b) in part_holds {
                opened_holds.push(self.builder.open_hold(c, Some((0, size)), name, crate::HoldForm::With, at, vec![b]));
            }
            let holds = opened_holds;
            let lent = self.lend_captured_elements(bindings, body);
            let value = self.lower_block(body);
            // Leaving normally: stop each cleanup and release here. A body
            // that ended in `return` already left through the cleanups.
            let ends_here = self.builder.current_block_unterminated();
            for release in lent.into_iter().rev() {
                self.ensure_stack.pop();
                if ends_here {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePop));
                    self.builder.push_stmt(release);
                }
            }
            let still_open = self.open_with_elements.len() - opened;
            self.open_with_elements.truncate(still_open);
            for h in holds {
                self.builder.close_hold(h);
            }
            let value = value?;
            if let (MirOperand::Local(l), Some(rask_ast::stmt::StmtKind::Expr(tail))) =
                (&value.0, body.last().map(|s| &s.kind))
            {
                self.builder.note_with_value(crate::WithValue {
                    value: *l,
                    bindings: bindings.iter().map(|b| b.name.clone()).collect(),
                    at: tail.span,
                });
            }
            Ok(value)
        }

    /// Lend, for the whole body, each element a `with` binding names that a
    /// closure in the body captures and that can hold a link. Returns the
    /// release of each, in lending order; each also has a cleanup on
    /// `ensure_stack`.
    ///
    /// A closure reaches the element through the binding's address, so a
    /// link it writes there gets a slot record, the way a `mutate` callee's
    /// does, and the per-call loans (`lend_placed_element`) can't see that
    /// call. Lent for the body, the entry counts as a foreign slot the whole
    /// time and whatever it holds at the end is counted back against the
    /// container. Without it the container's record ran out while the entry
    /// still named the node, and `delete` left the link dangling (#2334).
    /// The release runs on every way out of the body, the way `ensure` does.
    fn lend_captured_elements(&mut self, bindings: &[WithBinding], body: &[Stmt]) -> Vec<MirStmt> {
        let mut lent = Vec::new();
        for binding in bindings {
            let Some((local, _)) = self.locals.get(&binding.name).cloned() else { continue };
            let Some(Some(holder)) = self.placed_locals.get(&local).cloned() else { continue };
            if !self.builder.local_type(local).is_some_and(|ty| self.ctx.mir_holds_link(&ty, 0)) {
                continue;
            }
            if !self.closure_in_captures(body, &binding.name) {
                continue;
            }
            let (lend, release) = holder.loan_syms();
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::runtime(lend.to_string()),
                args: vec![holder.coll.clone(), MirOperand::Local(holder.slot)],
            }));
            let release = MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: crate::operand::Mint::borrowing(release).call(),
                args: vec![holder.coll],
            });
            let cleanup_block = self.builder.create_block();
            let continue_block = self.builder.create_block();
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePush { cleanup_block }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: continue_block }));
            self.builder.switch_to_block(cleanup_block);
            self.builder.push_stmt(release.clone());
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
            self.ensure_stack.push(cleanup_block);
            self.builder.switch_to_block(continue_block);
            lent.push(release);
        }
        lent
    }

    /// Does a closure written in `body` capture `name`?
    fn closure_in_captures(&self, body: &[Stmt], name: &str) -> bool {
        let mut found = false;
        for stmt in body {
            rask_ast::visit::walk_stmt_pruned(stmt, &mut |e| {
                if found {
                    return false;
                }
                if let ExprKind::Closure { params, body, .. } = &e.kind {
                    found = self.collect_free_vars(body, params).iter().any(|v| v.name == *name);
                }
                !found
            });
        }
        found
    }

    /// Two bindings of one `with` that name the same element would be two
    /// writable names for one slot, so the block panics before the body runs
    /// (`with v[i] as a, v[j] as b` when `i == j`).
    ///
    /// A Vec element is the same slot when the vector and the index are the
    /// same, which is also right for elements that take no space. A Map value
    /// has no index to compare, and its key type decides what equal means, so
    /// the slots the lookups returned are compared instead.
    ///
    /// An element an enclosing `with` holds open counts the same way, so
    /// `with v[i] as a { with v[j] as b { … } }` panics when `i == j`.
    ///
    /// Slots of different types, or one a Vec element and one not, are
    /// compared by their bytes: `with arr[1] as o, arr[1].bs[0] as e` names
    /// the bytes of `e` twice. A slot reached through the binding itself
    /// (`with arr[1] as o { with o.bs[0] as e { … } }`) is a part of `o`
    /// taken through `o`, which is allowed (#3202).
    fn emit_with_alias_check(&mut self, placed: &[PlacedElement]) {
        let open = self.open_with_elements.clone();
        for (j, later) in placed.iter().enumerate() {
            for earlier in open.iter().chain(&placed[..j]) {
                let alike = earlier.by_slot == later.by_slot && earlier.elem == later.elem;
                if !alike && later.via.as_deref() == Some(earlier.name.as_str()) {
                    continue;
                }
                let same = if !alike {
                    self.emit_slots_overlap(earlier, later)
                } else if later.by_slot {
                    self.emit_eq(MirOperand::Local(earlier.slot), MirOperand::Local(later.slot))
                } else {
                    let same_vec = self.emit_eq(earlier.collection.clone(), later.collection.clone());
                    let same_at = self.emit_eq(earlier.at.clone(), later.at.clone());
                    let both = self.builder.alloc_temp(MirType::Bool);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: both,
                        rvalue: MirRValue::BinaryOp {
                            op: crate::operand::BinOp::And,
                            left: MirOperand::Local(same_vec),
                            right: MirOperand::Local(same_at),
                        },
                    }));
                    both
                };
                let alias_block = self.builder.create_block();
                let ok_block = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(same),
                    then_block: alias_block,
                    else_block: ok_block,
                }));
                self.builder.switch_to_block(alias_block);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::native("panic".to_string()),
                    args: vec![MirOperand::Constant(MirConst::String(WITH_ALIAS_PANIC.to_string()))],
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
                self.builder.switch_to_block(ok_block);
            }
        }
    }

    /// Do the bytes of two held slots overlap? `a` starts before `b` ends
    /// and `b` starts before `a` ends. A slot that takes no space overlaps
    /// nothing.
    fn emit_slots_overlap(&mut self, a: &PlacedElement, b: &PlacedElement) -> LocalId {
        let target = self.ctx.target();
        let ends = |this: &mut Self, p: &PlacedElement| {
            let size = rask_layout::size_of(&p.elem, target) as i64;
            let end = this.offset_address(MirOperand::Local(p.slot), MirOperand::Constant(MirConst::Int(size)));
            let start = this.cast_u64(MirOperand::Local(p.slot));
            (start, this.cast_u64(MirOperand::Local(end)))
        };
        let (a_start, a_end) = ends(self, a);
        let (b_start, b_end) = ends(self, b);
        let mut lt = |this: &mut Self, left: MirOperand, right: MirOperand| {
            let dst = this.builder.alloc_temp(MirType::Bool);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::Lt, left, right },
            }));
            MirOperand::Local(dst)
        };
        let a_first = lt(self, a_start, b_end);
        let b_first = lt(self, b_start, a_end);
        let both = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: both,
            rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::And, left: a_first, right: b_first },
        }));
        both
    }

    fn emit_eq(&mut self, left: MirOperand, right: MirOperand) -> LocalId {
        let dst = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::Eq, left, right },
        }));
        dst
    }

    fn lower_assert(&mut self, condition: &Expr, message: Option<&Expr>) -> Result<TypedOperand, LoweringError> {
            // Detect comparison patterns for smart failure messages.
            // After desugaring, `a == b` → `a.eq(b)`, `a != b` → `!a.eq(b)`.
            let cmp_info = if message.is_none() {
                condition.assert_comparison()
            } else {
                None
            };

            if let Some((left_expr, right_expr, op_str)) = cmp_info {
                // Lower both sides first to capture their values + types
                let (left_op, left_ty) = self.lower_expr(left_expr)?;
                let (right_op, right_ty) = self.lower_expr(right_expr)?;

                // Then compare the values we already have. Lowering the whole
                // condition here instead would run both sides a second time,
                // so `assert push(v) == 1` pushed twice.
                let (cond_op, _) = if expr_may_do_work(left_expr) || expr_may_do_work(right_expr) {
                    let left_ref = self.bind_assert_operand(left_expr, &left_op, &left_ty);
                    let right_ref = self.bind_assert_operand(right_expr, &right_op, &right_ty);
                    let rebuilt = rebuild_assert_condition(condition, left_ref, right_ref);
                    self.lower_expr(&rebuilt)?
                } else {
                    self.lower_expr(condition)?
                };
                let ok_block = self.builder.create_block();
                let fail_block = self.builder.create_block();

                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: cond_op,
                    then_block: ok_block,
                    else_block: fail_block,
                }));

                self.builder.switch_to_block(fail_block);
                self.emit_cmp_fail_call(
                    (left_expr, left_op, &left_ty),
                    (right_expr, right_op, &right_ty),
                    op_str,
                    "assert_fail",
                )?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));

                self.builder.switch_to_block(ok_block);
                Ok((MirOperand::Constant(MirConst::Bool(true)), MirType::Bool))
            } else {
                // Check for `is` pattern: assert x is Some
                let is_msg = if message.is_none() {
                    extract_assert_is_pattern(condition)
                        .map(|pat| format!("assertion failed: expected {}", pat))
                } else {
                    None
                };

                // Generic path: lower condition, pass optional message
                let (cond_op, _) = self.lower_expr(condition)?;
                let ok_block = self.builder.create_block();
                let fail_block = self.builder.create_block();

                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: cond_op,
                    then_block: ok_block,
                    else_block: fail_block,
                }));

                self.builder.switch_to_block(fail_block);
                let mut args = Vec::new();
                if let Some(msg) = message {
                    let (msg_op, _) = self.lower_expr(msg)?;
                    args.push(msg_op);
                } else if let Some(is_msg) = is_msg {
                    args.push(MirOperand::Constant(MirConst::String(is_msg)));
                }
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::reading("assert_fail"),
                    args,
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));

                self.builder.switch_to_block(ok_block);
                Ok((MirOperand::Constant(MirConst::Bool(true)), MirType::Bool))
            }
        }

    fn lower_check(&mut self, condition: &Expr, message: Option<&Expr>) -> Result<TypedOperand, LoweringError> {
            // Same comparison path as `assert` (A1/A2 differ in what happens
            // after the failure, not in what the failure is). Without it
            // native reported the bare words "check failed" while the
            // interpreter reported the expression and both values.
            let cmp_info = if message.is_none() {
                condition.assert_comparison()
            } else {
                None
            };

            if let Some((left_expr, right_expr, op_str)) = cmp_info {
                let (left_op, left_ty) = self.lower_expr(left_expr)?;
                let (right_op, right_ty) = self.lower_expr(right_expr)?;
                // Compare the values already lowered rather than the whole
                // condition again — re-lowering runs both sides twice, so
                // `check push(v) == 1` would push twice.
                let (cond_op, _) = if expr_may_do_work(left_expr) || expr_may_do_work(right_expr) {
                    let left_ref = self.bind_assert_operand(left_expr, &left_op, &left_ty);
                    let right_ref = self.bind_assert_operand(right_expr, &right_op, &right_ty);
                    let rebuilt = rebuild_assert_condition(condition, left_ref, right_ref);
                    self.lower_expr(&rebuilt)?
                } else {
                    self.lower_expr(condition)?
                };
                let ok_block = self.builder.create_block();
                let fail_block = self.builder.create_block();
                let merge_block = self.builder.create_block();
                let result_local = self.builder.alloc_temp(MirType::Bool);

                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: cond_op,
                    then_block: ok_block,
                    else_block: fail_block,
                }));

                self.builder.switch_to_block(fail_block);
                self.emit_cmp_fail_call(
                    (left_expr, left_op, &left_ty),
                    (right_expr, right_op, &right_ty),
                    op_str,
                    "check_fail",
                )?;
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

                self.builder.switch_to_block(ok_block);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(true))),
                }));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

                self.builder.switch_to_block(merge_block);
                return Ok((MirOperand::Local(result_local), MirType::Bool));
            }

            let (cond_op, _) = self.lower_expr(condition)?;
            let ok_block = self.builder.create_block();
            let fail_block = self.builder.create_block();
            let merge_block = self.builder.create_block();
            let result_local = self.builder.alloc_temp(MirType::Bool);

            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: cond_op,
                then_block: ok_block,
                else_block: fail_block,
            }));

            self.builder.switch_to_block(fail_block);
            let mut args = Vec::new();
            if let Some(msg) = message {
                let (msg_op, _) = self.lower_expr(msg)?;
                args.push(msg_op);
            }
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::reading("check_fail"),
                args,
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

            self.builder.switch_to_block(ok_block);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(true))),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

            self.builder.switch_to_block(merge_block);
            Ok((MirOperand::Local(result_local), MirType::Bool))
        }

    // =================================================================
    // comptime for (CT48–CT54)
    // =================================================================

    /// Reject `value.(name)` where `name` isn't a field of `value`, when the
    /// struct is knowable here. Silent otherwise — an object whose type this
    /// pass can't pin down is lowered the way it always was.
    fn check_dynamic_field_exists(&self, object: &Expr, name: &str) -> Result<(), LoweringError> {
        let Some(raw) = self.ctx.lookup_raw_type(object.id) else { return Ok(()) };
        let MirType::Struct(StructLayoutId { id, .. }) = self.ctx.type_to_mir(&raw) else {
            return Ok(());
        };
        let Some(layout) = self.ctx.struct_layouts.get(id as usize) else { return Ok(()) };
        if layout.fields.iter().any(|f| f.name == name) {
            return Ok(());
        }
        let known = layout
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        Err(LoweringError::InvalidConstruct(format!(
            "`{}` has no field `{}` — it has: {}",
            layout.name, name, known
        )))
    }

    /// CT53: the expression in `value.(expr)` must be comptime-known. Every
    /// spelling SYNTAX.md gives the feature folds through here — a bare literal
    /// `p.("x")`, a `comptime { … }` block, a binding whose initializer was one
    /// of those, and a `comptime for` loop binding's string-valued FieldInfo
    /// members (`field.name`, `.serial_name`, `.type_name`).
    ///
    /// `Ok(None)` means "not one of these forms", which the caller turns into
    /// the user-facing "has to be known at compile time" error. `Err` means it
    /// *was* a `comptime` block and evaluating it went wrong — telling someone
    /// who already wrote one to write one is no help, so that error carries the
    /// reason instead. Only the loop-binding arm used to exist, so the literal
    /// form — the one you write to try the feature out, needing neither
    /// `reflect` nor a loop — reached MIR unresolved and failed the build (#930).
    pub(super) fn comptime_field_name(
        &self,
        expr: &Expr,
    ) -> Result<Option<String>, LoweringError> {
        Ok(match &expr.kind {
            ExprKind::String(s) => Some(s.clone()),

            // A name bound earlier in this body to a comptime-known string.
            ExprKind::Ident(name) => self.comptime_strings.get(name).cloned(),

            // Folded with every other block; the checker already said a block
            // here has to answer with a string (E0866).
            ExprKind::Comptime { .. } => {
                let text = self
                    .ctx
                    .folded
                    .nodes
                    .get(&expr.id)
                    .and_then(|f| self.ctx.folded.data.get(&f.symbol))
                    .filter(|meta| meta.form == super::FoldedForm::Text)
                    .and_then(|meta| String::from_utf8(meta.bytes.clone()).ok());
                match text {
                    Some(t) => Some(t),
                    None => {
                        return Err(LoweringError::InvalidConstruct(
                            "a `comptime` block naming a field has no folded string".to_string(),
                        ))
                    }
                }
            }

            _ => None,
        })
    }

    /// If expression lowering (spec L1).
    ///
    /// ```text
    /// [current]  cond → branch then_block / else_block
    /// [then]     result = then_val; goto merge
    /// [else]     result = else_val; goto merge
    /// [merge]    continue with result
    /// ```
    /// Lower `object.method(args)`. An ordered chain of dispatch attempts;
    /// the order is the dispatch precedence and is load-bearing.
    /// mem.resources/RC5 in a generic copy: a method that drops or copies
    /// elements, on a container whose elements here must be consumed. The
    /// checker passed the generic body, where `T` is no resource.
    /// mem.resources/RC5 and mem.ownership/D3 in a generic copy: `drop(h)` or
    /// `discard x` frees a `Heap<T>` or a container of `T`, which the checker
    /// passed where `T` is no resource. Freeing can't consume what this copy
    /// puts inside.
    pub(super) fn note_carrier_loss(&mut self, ty: &rask_types::Type, method: &str, at: rask_ast::Span) {
        if !self.instance_is_linear() {
            return;
        }
        use crate::LossHolder as H;
        let defs = self.ctx.type_defs;
        let container_args = match ty {
            rask_types::Type::Generic { args, .. } if defs.is_obligation_container(ty) => Some(args),
            _ => None,
        };
        let holder = if let Some(payload) = ty.heap_payload() {
            defs.holds_linear_value(payload.peel_heap()).then_some(H::Heap)
        } else if let Some(args) = container_args {
            args.iter()
                .any(|a| matches!(a, rask_types::GenericArg::Type(t) if defs.holds_linear_value(t)))
                .then_some(H::Container)
        } else {
            defs.is_linear_value(ty).then_some(H::Itself)
        };
        if let Some(holder) = holder {
            self.note_element_loss_record(crate::ElementLoss {
                method: method.to_string(),
                kind: rask_ast::decl::ElementLoss::Drops,
                holder,
                param: self.linear_param_in(ty),
                at,
            });
        }
    }

    fn note_element_loss(&mut self, expr: &Expr, method: &str) {
        if !self.instance_is_linear() {
            return;
        }
        let Some(typed) = self.ctx.typed else { return };
        let Some(kind) = typed.declared_effects(expr.id).loses_elements() else { return };
        let Some(callee) = self.ctx.call_targets.get(&expr.id) else { return };
        let rask_check::Callee::Method { recv: callee_ty @ rask_types::Type::Generic { args, .. }, .. } = &*callee else { return };
        if !self.ctx.type_defs.is_obligation_container(callee_ty) {
            return;
        }
        let holds = |a: &rask_types::GenericArg| matches!(a, rask_types::GenericArg::Type(t) if self.ctx.type_defs.holds_linear_value(t));
        if args.iter().any(holds) {
            self.note_element_loss_record(crate::ElementLoss {
                method: method.to_string(),
                kind,
                holder: crate::LossHolder::Container,
                param: self.linear_param_in(callee_ty),
                at: expr.span,
            });
        }
    }

    /// A stand-in's call through a bound on its own type parameter
    /// (`x.name()` with `T: Named`). There is no body to name, so the call is
    /// opaque, and what it does with its arguments comes from the interface's
    /// declaration: `take self` consumes `x`, a `take` parameter is kept.
    /// Nothing compiles a stand-in, so the symbol is never emitted.
    fn lower_bound_call(&mut self, expr: &Expr, method: &str, args: &[MirOperand]) -> Option<(MirOperand, MirType)> {
        use rask_stdlib::mir_metadata::{CallShape, Receiver};
        if !self.ctx.stand_in {
            return None;
        }
        let target = self.ctx.call_targets.get(&expr.id)?;
        let rask_check::Callee::Method { recv: Type::UnresolvedNamed(param), .. } = &*target else {
            return None;
        };
        // An operator's method carries its right operand's type (`mul$T`);
        // the interface declares it bare.
        let method = method.split('$').next().unwrap_or(method);
        let (interface, sig) = self.ctx.bound_method(param, method).or_else(|| {
            // A method the compiler provides for every type needs no bound.
            EVERY_TYPE_INTERFACES
                .iter()
                .filter(|i| rask_check::interface_requires(i, method))
                .find_map(|i| self.ctx.interface_method(i, method))
        })?;
        let receiver = match sig.self_param {
            rask_types::SelfParam::Take => Receiver::Consumed,
            rask_types::SelfParam::None => Receiver::Absent,
            rask_types::SelfParam::Value | rask_types::SelfParam::Mutate => Receiver::Borrowed,
        };
        let first = usize::from(receiver != Receiver::Absent);
        let given: Vec<usize> = sig
            .params
            .iter()
            .enumerate()
            .filter(|(_, (_, mode))| *mode == rask_ast::ty::ParamMode::Take)
            .map(|(i, _)| i + first)
            .collect();
        let ret_ty = self.ctx.lookup_node_type(expr.id)?;
        let dst = self.builder.alloc_temp(ret_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(dst),
            func: FunctionRef::shaped(format!("{interface}_{method}"), CallShape::of_modes(receiver, &given)),
            args: args.to_vec(),
        }));
        Some((MirOperand::Local(dst), ret_ty))
    }

    /// type.interfaces/TR11 per instance: `clone`, or a method that copies a
    /// container's elements into storage (`chunks`, `push_all`), on a value
    /// that here holds an `any I` box or a handle with no `clone`. The checker
    /// passed the generic body, where `T` clones, so a generic copy records
    /// it for the call that chose the type. Returns the handle for a `clone`,
    /// which has nothing to run.
    fn note_handle_copy(&mut self, expr: &Expr, object: &Expr, method: &str, args: &[CallArg]) -> Option<String> {
        let recv = self.ctx.lookup_raw_type(object.id)?;
        let defs = self.ctx.type_defs;
        let cloned = method == "clone" && args.is_empty();
        let (handle, kind) = if cloned {
            // A `@resource` is consumed exactly once, so a copy is a second
            // close: the same refusal concrete code gets (E0917), here for
            // the instance that chose the type (#2552).
            match defs.clone_call_handle(&recv) {
                Some(h) => (h, None),
                None => (defs.clone_refusing_part(&recv)?, Some(crate::CopiedKind::Linear)),
            }
        } else {
            if !self.in_instance() {
                return None;
            }
            let Type::Generic { base, args } = &*recv else { return None };
            if !defs.is_obligation_container(&recv)
                || !defs.copies_into_storage(*base, method)
            {
                return None;
            }
            let h = args.iter().find_map(|a| match a {
                rask_types::GenericArg::Type(t) => defs.uncloneable_handle(t),
            })?;
            (h, None)
        };
        let shown = defs.display_type_names(&handle).to_string();
        self.note_handle_copy_record(crate::HandleCopy {
            method: method.to_string(),
            ty: defs.display_type_names(&recv).to_string(),
            handle: shown.clone(),
            kind: kind.unwrap_or(if matches!(handle, Type::InterfaceObject { .. }) {
                crate::CopiedKind::Boxed
            } else {
                crate::CopiedKind::Freed
            }),
            at: expr.span,
        });
        cloned.then_some(shown)
    }

    // A method call is on the recursive path of every chain: `a.f().g().h()`
    // lowers `h`'s receiver inside `h`'s frame. A debug build gives every
    // local of a function its own slot, so this function stays a dispatcher
    // and the forms that don't need the receiver lowered first, the
    // receiver's placement, and the dispatch on it each live in their own
    // frame. All in one, the frame came to 15 KB and a 30-deep chain ran a
    // 1 MB thread out of stack (#2725).
    fn lower_method_call(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<TypedOperand, LoweringError> {
        let method = &method.to_string();
        let made = match self.lower_method_before_receiver(expr, object, method, args)? {
            Some(r) => r,
            None => {
                let wb_mark = self.elem_writebacks.len();
                let (obj_op, obj_ty) = match self.lower_placed_receiver(expr, object, method)? {
                    Some(r) => r,
                    None => self.lower_expr(object)?,
                };
                // `Conn(id: 2).peek()`, `mk(2).peek()`: a resource nobody named that
                // a method only borrows is dropped after the call, so it owes a
                // consume like `Conn(id: 1).id` does (#2708).
                if self.callee_sig(expr.id).is_some_and(|s| !s.take_self) {
                    self.note_unnamed_linear(object, &obj_op);
                }
                self.lower_method_on_receiver(expr, object, method, args, obj_op, obj_ty, wb_mark)?
            }
        };
        self.note_ptr_block(object, method, &made.0);
        Ok(made)
    }

    /// The method forms decided before the receiver is lowered as a value.
    #[inline(never)]
    fn lower_method_before_receiver(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        self.note_element_loss(expr, method);
        if let Some(handle) = self.note_handle_copy(expr, object, method, args) {
            // Nothing runs this. In a generic copy the call that chose the
            // type is refused; elsewhere it's a stdlib body (`push_all`)
            // reached only through a method that declares it copies
            // elements, which its caller is refused for. The panic is the
            // backstop if a declaration is missing.
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::native("panic".to_string()),
                args: vec![MirOperand::Constant(MirConst::String(format!(
                    "compiler bug: a clone of `{handle}`, which has no `clone`, was let through"
                )))],
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
            let after = self.builder.create_block();
            self.builder.switch_to_block(after);
            let ty = self.ctx.lookup_node_type(expr.id).unwrap_or(MirType::Void);
            let dst = self.builder.alloc_temp(ty.clone());
            return Ok(Some((MirOperand::Local(dst), ty)));
        }
        if let Some(param) = self.ctx.typed.and_then(|t| t.generic_shared_takes.get(&expr.id)) {
            self.note_generic_take(param, expr.span);
        }

        // `x == none` is a tag test, decided before any other dispatch gets to
        // treat it as a call to the optional's `eq`. That call copies `x` and
        // compares it with a built `none`, which the ownership check can't
        // follow, so `if r != none { r!.close() }` read as leaving `r` owed
        // on the `none` path (#2244).
        if let Some(r) = self.try_lower_option_none_cmp(object, method, args)? {
            return Ok(Some(r));
        }

        if method == rask_ast::operators::SLICE_METHOD {
            if let Some(r) = self.lower_view_cut(expr, object, args)? {
                return Ok(Some(r));
            }
        }
        if let Some(r) = self.lower_view_method(object, method, args)? {
            return Ok(Some(r));
        }

        // `io.IoError.NotFound("x")` — a payload-carrying variant reached
        // through the module that exports its enum, which is the spelling IM1
        // asks for. The `module.Type.method()` flattening below turned it into
        // a call to `IoError_NotFound`, which nobody declares; the variant
        // constructor is the two-segment path, and it reads the enum's name off
        // an `Ident`. So the receiver is rewritten to the bare enum name and
        // the whole dispatch runs again on it (#1108).
        //
        // Keeping the object's own node id, so anything the checker recorded
        // about the receiver stays reachable.
        if let Some(bare) = self.module_qualified_enum_receiver(object, method) {
            let receiver = Expr { id: object.id, span: object.span, kind: ExprKind::Ident(bare) };
            return self.lower_method_call(expr, &receiver, method, args).map(Some);
        }

        // `from.make<T>()` in a generator: a `T` built like a claim's input
        // (type.claims/IN2), not noted as one.
        if method == "make" && args.is_empty() && self.is_claim_choices(object) {
            let Some(target) = self.ctx.lookup_raw_type(expr.id).filter(|t| !matches!(&**t, rask_types::Type::Var(_))) else {
                return Err(LoweringError::InvalidConstruct("Choices.make needs to know what to build".to_string()));
            };
            let (value, ty) = self.build_claim_value(&target)?;
            return Ok(Some((MirOperand::Local(value), ty)));
        }
        // Iterator terminal methods: .collect(), .fold(), .any(), .all(), etc.
        // Try to recognize an iterator chain on the receiver and fuse it inline.
        if let Some(result) = self.try_lower_iter_terminal(expr, object, method, args)? {
            return Ok(Some(result));
        }

        if let Some(r) = self.try_lower_reflect_call(expr.id, method, args)? {
            return Ok(Some(r));
        }

        if let Some(r) = self.try_lower_enum_from_value(expr, object, method, args)? {
            return Ok(Some(r));
        }

        if let Some(r) = self.try_lower_origin(expr.id, object, method, args)? {
            return Ok(Some(r));
        }

        if let Some(r) = self.try_lower_discriminant(object, method, args)? {
            return Ok(Some(r));
        }

        if let Some(r) = self.try_lower_type_name_call(expr, object, method, args)? {
            return Ok(Some(r));
        }

        if matches!(method.as_str(), "try_read" | "try_write") && args.len() == 1 && self.is_shared_expr(object) {
            return self.lower_shared_try(expr, object, method == "try_write", &args[0].expr).map(Some);
        }

        // A bare `box.lock()` / `.read()` / `.write()` whose value is used
        // directly, with nothing chained onto it. `sync_guard` only fires when
        // the guard is the *object* of a trailing field or method access, so
        // this form fell through to plain dispatch and mangled a closure-taking
        // runtime entry point with no closure to give it, which failed the
        // Cranelift verifier on argument count (#479).
        //
        // Same acquire / use / release shape as the chained form, with the
        // guard itself as the value.
        if let Some((box_obj, acquire, release)) = self.sync_guard(expr) {
            let ret_hint = self.ctx.lookup_raw_type(expr.id).map(|t| self.ctx.type_to_mir(&t));
            return self.lower_sync_guard_access(box_obj, acquire, release, ret_hint, |g| g).map(Some);
        }

        // `box.lock()/.read()/.write().method(args)` — the guard result is a
        // scoped lock, so run the trailing call between acquire and release
        // (lock → call → unlock) instead of lowering the guard to a bare 1-arg
        // call the closure-based runtime can't service directly.
        if let Some((box_obj, acquire, release)) = self.sync_guard(object) {
            let method = method.to_string();
            let args = args.to_vec();
            let ret_hint = self.ctx.lookup_raw_type(expr.id).map(|t| self.ctx.type_to_mir(&t));
            // The rebuilt call is the same call — same method, same arguments,
            // the guard standing in for the receiver — so it keeps the original
            // node's id and span. A `DUMMY` id here threw away the checker's
            // recorded dispatch target, and `store.lock().create_task(…)` fell
            // back to guessing the receiver's type from the variable name
            // (#425).
            let (call_id, call_span) = (expr.id, expr.span);
            return self.lower_sync_guard_access(box_obj, acquire, release, ret_hint, move |g| Expr {
                id: call_id,
                span: call_span,
                kind: ExprKind::MethodCall {
                    object: Box::new(g),
                    method,
                    type_args: None,
                    args, method_span: rask_ast::Span::new(0, 0)
                },
            }).map(Some);
        }
        Ok(None)
    }

    /// A receiver lowered as a place rather than as a value: an element
    /// copied out and written back, a place's own storage, or a handle moved
    /// out of its field. `None` when it's lowered as a plain value.
    #[inline(never)]
    fn lower_placed_receiver(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // `v[i].bump()` has the same problem as `bump(mutate v[i])`: the receiver
        // is a copy of the element, so the write never reaches the collection.
        // `place_address` below can't help — a Vec element has no base+offset to
        // point at — so take the copy and write it back after the call.
        let elem_receiver = if self.call_mutates_receiver(expr, object, method) {
            self.lower_elem_receiver_for_mutate(object)
        } else {
            None
        };
        // A receiver reached through a field or index is a *place*, and lowering
        // it as an expression loads a copy of the aggregate:
        //
        //   _3 = _2.0                 // copy of o.inner
        //   _4 = Inner_bump(_3)       // mutates the copy
        //
        // So `o.inner.bump()` and `ps[1].bump()` mutated something nobody could
        // see afterwards (#702). A method that writes through `self` gets the
        // place's real storage instead. Not a `take self` method: that one is
        // handed the value, which leaves the place. Handed the place's address
        // instead, it was an interior pointer the frame didn't know about —
        // `self.mt.take()` inside a `take self` body released the whole of
        // `self` before the callee read `mt` out of it, and then released `mt`
        // again (#1497). Read-only methods keep the value: clone's lowering in
        // `.map(|r| r.view.clone())` wants the value it was handed, not an
        // address into someone else's storage.
        // A box's payload (`(*h).shift()`) is a place the same way: lowered
        // as a value it is a copy when the payload copies, and the method
        // wrote the copy (#2523).
        let placed_receiver = if elem_receiver.is_none()
            && matches!(object.kind, ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Unary { op: UnaryOp::Deref, .. })
            && self.call_mutates_receiver(expr, object, method)
            && !self.call_takes_receiver(expr)
        {
            match self.ctx.lookup_raw_type(object.id).map(|t| self.ctx.type_to_mir(&t)) {
                Some(ty @ (MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. })) => {
                    self.place_addr(object)?.map(|(addr, _)| (addr, ty))
                }
                _ => None,
            }
        } else {
            None
        };
        // A `take self` method on a handle held in a field consumes it: `w.tx.close()`
        // drops the end. The struct still has the word in its slot and gives a
        // handle back when it goes, so the end would be dropped twice. The
        // field is moved out instead, leaving the slot empty; releasing a null
        // handle does nothing.
        let taken_handle = elem_receiver.is_none()
            && placed_receiver.is_none()
            && matches!(object.kind, ExprKind::Field { .. })
            && self.call_takes_receiver(expr)
            && matches!(
                self.ctx.lookup_raw_type(object.id).map(|t| self.ctx.type_to_mir(&t)),
                Some(MirType::Container(crate::types::ContainerKind::Handle(_)))
            );
        // `c.point(b)` with `c` a `with`/`for mutate` binding: the method
        // writes into the element where it sits, so the element is lent for
        // the call like `v[i].point(b)` borrows it.
        if elem_receiver.is_none()
            && self.call_mutates_receiver(expr, object, method)
            && !self.call_takes_receiver(expr)
            && matches!(
                self.ctx.lookup_raw_type(object.id).map(|t| self.ctx.type_to_mir(&t)),
                Some(MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. })
            )
        {
            self.lend_placed_element(object);
        }
        if let Some(r) = elem_receiver.or(placed_receiver) {
            return Ok(Some(r));
        }
        if taken_handle {
            return self.lower_field_move_out(object, false).map(Some);
        }
        // `(*h).close()` hands the payload to a `take self` method, the way
        // `eat(*h)` hands it to a `take` parameter: out of a box this
        // function owns it moves and the box stays to be dropped empty; out
        // of a lent one it is a view the ownership check refuses to give.
        // Lowered as a value, `*h` was the box's address under the payload's
        // type: the method consumed the payload and nothing freed the block.
        if matches!(object.kind, ExprKind::Unary { op: UnaryOp::Deref, .. }) && self.call_takes_receiver(expr) {
            return self.lower_moved_value(object, None).map(Some);
        }
        Ok(None)
    }

    /// Dispatch on a lowered receiver.
    #[allow(clippy::too_many_arguments)]
    fn lower_method_on_receiver(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: MirOperand,
        obj_ty: MirType,
        wb_mark: usize,
    ) -> Result<TypedOperand, LoweringError> {
        if let Some(r) = self.try_lower_raw_ptr_method(object, method, args, &obj_op, &obj_ty)? {
            return Ok(r);
        }


        if let Some(r) =
            self.try_lower_operator_method(expr.id, object, method, args, &obj_op, &obj_ty)?
        {
            return Ok(r);
        }

        // A newtype over a number or a string that writes its own `eq` or
        // `compare` is compared by that method, not by the bytes it wraps:
        // `Rev("a") < Rev("b")` with a reversed `compare` answered as the
        // strings do (#3194).
        if !self.receiver_declares_method(expr.id, method) {
            if let Some(r) = self.try_lower_primitive_compare(method, args, &obj_op, &obj_ty)? {
                return Ok(r);
            }

            if let Some(r) = self.try_lower_string_compare(object, method, args, &obj_op, &obj_ty)? {
                return Ok(r);
            }
        }

        if let Some(r) = self.try_lower_string_concat(method, args, &obj_op, &obj_ty)? {
            return Ok(r);
        }

        if let Some(r) = self.try_lower_fmt(expr, object, method, args, &obj_op, &obj_ty)? {
            return Ok(r);
        }

        if let Some(r) = self.try_lower_to_string(expr, object, method, args, &obj_op, &obj_ty)? {
            return Ok(r);
        }

        // `x.debug()` with no `debug` of the type's own is the derived
        // rendering, the one `{x:debug}` writes (std.fmt/G2). There's no
        // function behind it: `Point_debug` and `i64_debug` don't exist. A box
        // dispatches through its vtable instead.
        if method == "debug" && args.is_empty() && !matches!(obj_ty, MirType::InterfaceObject { .. }) {
            let text = self.lower_debug(expr, object, &obj_op, &obj_ty)?;
            return Ok((text, MirType::Buffer));
        }

        if let Some(r) = self.try_lower_array_intrinsic(object, method, args, &obj_op, &obj_ty)? {
            return Ok(r);
        }

        if let Some(r) = self.try_lower_interface_object(expr, method, args, &obj_op, &obj_ty)? {
            return Ok(r);
        }

        // Anything left on an array goes to the shared `Vec` lowering, which
        // reads a `RaskVec` header the array doesn't have. Give it a real one.
        // A method that writes through `self` changes the view, so its
        // elements are copied back into the array afterwards.
        let write_back = match &obj_ty {
            MirType::Array { .. } if Self::vec_method_mutates(method) => Some(obj_op.clone()),
            _ => None,
        };
        let (obj_op, obj_ty) = match self.array_receiver_as_vec(&obj_op, &obj_ty) {
            Some(v) => v,
            None => (obj_op, obj_ty),
        };
        let view = obj_op.clone();

        let result = self.lower_regular_method_call(
            expr, object, method, args, obj_op, obj_ty, wb_mark,
        )?;
        if let Some(array) = write_back {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::reading("rask_vec_copy_back").writing_into(1),
                args: vec![view, array],
            }));
        }
        Ok(result)
    }

    /// Is argument `i` of `object.<method>` an array standing in for a `Vec`?
    ///
    /// True when the receiver is a fixed array and `Vec` declares that
    /// parameter as its own type (`other: Vec<T>` in `eq`), which is where the
    /// checker let an array of the receiver's type through.
    fn array_takes_own_type_arg(&self, object: &Expr, method: &str, i: usize) -> bool {
        matches!(self.ctx.lookup_raw_type(object.id).as_deref(), Some(rask_types::Type::Array { .. }))
            && rask_stdlib::stubs::StubRegistry::load()
                .lookup_method("Vec", method)
                .is_some_and(|m| m.own_type_params.get(i).copied().unwrap_or(false))
    }

    /// Does the stdlib's `Vec.<method>` take `mutate self`?
    ///
    /// Asked for an array receiver, which borrows `Vec`'s methods: no call
    /// target names them for it.
    fn vec_method_mutates(method: &str) -> bool {
        rask_stdlib::stubs::StubRegistry::load()
            .methods("Vec")
            .iter()
            .any(|m| m.name == method && m.mutate_self)
    }

    /// A `Vec` view over a `[T; N]` receiver, for the methods an array borrows
    /// from `Vec`.
    ///
    /// An array local *is* its buffer — no header, no length word — so handing
    /// it to `Vec_join` or `Vec_contains` made those read the first element as
    /// a `RaskVec` and walk off whatever it spelled (#1021, and #946 before it
    /// for `as_ptr`). Copy the elements into a real vector instead.
    ///
    /// The copy is a view: the array still owns its elements. It used to be
    /// built with `rask_vec_from_static`, which takes the elements over, so two
    /// calls on one `[string; 3]` made two vectors that each released all three
    /// strings at scope end. `rask_vec_view` keeps the element description —
    /// a write still has to release the value it overwrites — and its free gives
    /// back only the copy (#1405).
    fn array_receiver_as_vec(
        &mut self,
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Option<(MirOperand, MirType)> {
        let MirType::Array { elem, len } = obj_ty else {
            return None;
        };
        // An array and a Vec lay their elements out alike, each at its own
        // size, so the buffer is handed over as it is. Typed as a handle its
        // free releases, so dropping it gives back only the copy.
        let view_ty = MirType::Container(crate::types::ContainerKind::Handle("rask_vec_free_view"));
        let vec_local = self.builder.alloc_temp(view_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(vec_local),
            func: FunctionRef::reading("rask_vec_view").handing_back("rask_vec_free_view"),
            args: vec![
                obj_op.clone(),
                MirOperand::Constant(MirConst::Int(*len as i64)),
                MirOperand::Constant(MirConst::Int(rask_layout::size_of(elem.as_ref(), self.ctx.target()) as i64)),
                crate::elem_strs::elem((**elem).clone()),
            ],
        }));
        Some((MirOperand::Local(vec_local), view_ty))
    }

    /// Calls where the receiver is a type or module name, not a value:
    /// `Vec.new()`, `pkg.func()`, `Shape.Circle(r)`, `json.encode(x)`, enum
    /// variants, etc. Returns None when the receiver is a local variable or
    /// the form isn't a recognized type-name call.
    /// The module functions lowering writes out in place, because what they
    /// do depends on the argument's type: `json.encode(v)`, `json.decode<T>`,
    /// `claims.input<T>`. Reached from `json.encode(v)` and from a bare
    /// `encode(v)` after `import json.encode` alike, both by the module the
    /// checker bound the call to.
    fn lower_expanded_module_call(
        &mut self,
        expr: &Expr,
        module: &str,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // json.encode — expand struct/vec/primitive serialization at MIR level
        // `encode_pretty` differs only in which Rask body
        // reachability names for a JsonValue; the struct and Vec
        // paths below are shared.
        if module == "json"
            && matches!(method, "encode" | "encode_pretty")
            && args.len() == 1
        {
            // The struct and Vec encoders below write compact
            // text, not a value tree, so the pretty variant came
            // back identical to `encode` while the interpreter —
            // which routes a JsonValue through the Rask pretty
            // printer — indented. Indent the text afterwards
            // (#847). The JsonValue path is already right: it
            // picks the pretty body by name.
            let pretty = method == "encode_pretty";
            let (arg_op, arg_ty) = self.lower_expr(&args[0].expr)?;
            let written = self
                .ctx
                .lookup_raw_type(args[0].expr.id)
                .filter(|t| !matches!(&**t, rask_types::Type::Var(_)));
            // A JsonValue's pretty form is its own Rask
            // printer's, not the compact text re-indented.
            if written.as_deref().is_some_and(|t| self.ctx.type_defs.is_lang(t, rask_types::LangItem::JsonValue)) {
                let dst = self.json_value_text(arg_op, pretty)?;
                return Ok(Some((MirOperand::Local(dst), MirType::Buffer)));
            }
            // A call returning `Vec<T>` doesn't always carry a
            // type on the argument node; the callee's declared
            // return type says what the elements are.
            if written.is_none() {
                if let Some(elem_mir) = self.vec_elem_of_expr(&args[0].expr) {
                    let encoded = self.lower_json_encode_vec(arg_op, None, Some(elem_mir))?;
                    return Ok(Some(self.maybe_json_pretty(encoded, pretty)));
                }
            }
            // Everything else is written by the encoder every
            // nested value goes through. This used to be a
            // list of its own, and what it missed fell to the
            // integer encoder: `json.encode(n)` on a `Node?`
            // wrote the address of its storage.
            let value = match arg_op {
                MirOperand::Local(l) => l,
                other => {
                    let tmp = self.builder.alloc_temp(arg_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: tmp,
                        rvalue: MirRValue::Use(other),
                    }));
                    tmp
                }
            };
            let dst = self.builder.alloc_temp(MirType::Buffer);
            self.emit_json_value(&super::collections::JsonSink::Text { dst }, value, written.as_deref())?;
            let encoded = (MirOperand::Local(dst), MirType::Buffer);
            return Ok(Some(self.maybe_json_pretty(encoded, pretty)));
        }

        // claims.input<T>(name), claims.input_optional<T>(name) —
        // build a claim's input (type.claims) of the call's own type
        if module == "claims" && (method == "input" || method == "input_optional") && args.len() == 1 {
            let Some(target) = self.ctx.lookup_raw_type(expr.id).filter(|t| !matches!(&**t, rask_types::Type::Var(_))) else {
                return Err(LoweringError::InvalidConstruct(
                    "claims.input needs to know what to build".to_string(),
                ));
            };
            return self.lower_claim_input(&args[0].expr, &target).map(Some);
        }

        // json.decode<T> — describe T to the runtime, decode into it
        if module == "json" && method == "decode" && args.len() == 1 {
            let (str_op, _) = self.lower_expr(&args[0].expr)?;
            let target = self.json_decode_target(expr)?;
            let call_ty = self.ctx.lookup_raw_type(expr.id);
            return self.lower_json_decode(expr.id, str_op, &target, call_ty.as_deref()).map(Some);
        }
        Ok(None)
    }

    fn try_lower_type_name_call(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // A template copy names its type by declaration (#2369). The checker
        // resolved the call against that declaration; the name is only the
        // fallback spelling of the callee.
        //
        // A type reached through its module (`collections.Vec`, `sync.Atomic`)
        // is the same type as the bare spelling, so it takes the same road:
        // the builtin constructors below fill in arguments the program never
        // wrote (element size, alignment), keyed on the type's name. A path
        // that only called `Vec_new` with the written arguments left those
        // out (#2491). Its name is settled by the resolver, so neither a
        // local nor an alias of the same spelling stands in for it.
        let (name, declared) = match &object.kind {
            ExprKind::Type(rask_ast::ty::TypeExpr::Declared { name, .. }) => (Some(name.as_str()), true),
            ExprKind::Field { object: head, field, .. }
                if self.ctx.names_a_module(head.id) && self.ctx.names_a_type(object.id) =>
            {
                (Some(field.as_str()), true)
            }
            _ => (object.name(), false),
        };
        if let Some(name) = name {
            // IM3: a transparent alias is the target type, so every prefix this
            // function mangles has to be the target's name. `import time.Duration
            // as Span` reached codegen as `Span_from_millis`, which no function
            // is called — while `d.as_millis()` right after it mangled to
            // `Duration_as_millis`, because an instance call takes its prefix
            // from the receiver's *type* rather than its spelling (#923).
            //
            // Done once here rather than at each mangling site below: the alias
            // is a property of the name, not of which call shape found it.
            //
            // A module alias is the same: `import fs as files` makes
            // `files.exists` the call `fs.exists`.
            let aliased = self
                .ctx
                .type_defs
                .alias_head_name_at(name, object.span);
            let name = match &aliased {
                _ if declared || self.locals.contains_key(name) => name,
                Some(target) => target.as_str(),
                None => self.ctx.type_defs.module_named(name).unwrap_or(name),
            };
            // A `comptime N` is the number this instance binds, not a type.
            if declared || (!self.locals.contains_key(name) && self.comptime_len_here(name).is_none()) {
                        // Cross-package call: pkg.func() → direct call to func
                        // Skip builtin stdlib modules — they use prefixed names
                        // (e.g. net.tcp_listen → net_tcp_listen) handled by
                        // the is_known_type path below.
                        if self.ctx.package_modules.contains(name)
                            && !self.ctx.names_a_type(object.id)
                            && !self.ctx.names_a_stdlib_module(object.id)
                        {
                            // The function the checker resolved: a package's
                            // declarations are renamed apart when they collide
                            // (`shout_liba`), so the written name may be none.
                            let callee = self
                                .ctx
                                .call_target(expr.id)
                                .unwrap_or_else(|| crate::Callee::Native(method.clone()));
                            let mut arg_operands = Vec::new();
                            for arg in args {
                                let (op, _) = self.lower_expr(&arg.expr)?;
                                arg_operands.push(op);
                            }
                            let ret_ty = self
                                .signature(&callee)
                                .map(|s| s.ret_ty.clone())
                                .unwrap_or_else(|| self.call_ret_ty(&callee, expr.id));
                            let result_local = self.builder.alloc_temp(ret_ty.clone());
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                dst: Some(result_local),
                                func: self.ctx.call_ref(callee),
                                args: arg_operands,
                            }));
                            return Ok(Some((MirOperand::Local(result_local), ret_ty)));
                        }

                        // A folded comptime const is *not* handled here. It
                        // used to be — this arm built the receiver itself and
                        // dispatched `{type_prefix}_{method}` — and that second
                        // implementation of receiver lowering got everything wrong
                        // that the ordinary path gets right: it wrapped scalars in
                        // a Vec, spelled the prefix with Miri's Rust variant names,
                        // and skipped the arithmetic/bit/hash lowering entirely, so
                        // `N + 1` on a comptime const emitted a call to `i64_add`
                        // (#824). Declining leaves the receiver to `lower_expr`,
                        // whose `Ident` arm knows how to read a folded const, and
                        // the rest of the method chain then treats it like any
                        // other value of its type.

                        // Enum variant constructor: Shape.Circle(r). The enum is
                        // the one the checker typed the call as, which carries a
                        // generic's instantiation the written name can't
                        // (`Holder.Full(Big { … })` says only "Holder", #781).
                        // The checker records one as a method with no body; a
                        // call it resolved to a function body is not one.
                        let call_ty = self.ctx.lookup_raw_type(expr.id);
                        let runs_a_body = matches!(
                            self.ctx.call_targets.get(&expr.id).as_deref(),
                            Some(rask_check::Callee::Free(_)) | Some(rask_check::Callee::Method { body: Some(_), .. })
                        );
                        let enum_variant = call_ty
                            .as_deref()
                            .filter(|_| !runs_a_body)
                            .and_then(|t| self.ctx.enum_of(t))
                            .and_then(|(idx, layout)| {
                            let variant = layout.variants.iter().find(|v| v.name == *method)?;
                            Some((
                                idx,
                                layout.size,
                                layout.align,
                                (layout.tag_offset, layout.tag_bytes()),
                                variant.tag,
                                variant.payload_offset,
                                variant.fields.clone(),
                            ))
                        });

                        if let Some((idx, enum_size, enum_align, (tag_offset, tag_bytes), tag_val, payload_offset, fields)) =
                            enum_variant
                        {
                            let enum_ty = MirType::Enum(EnumLayoutId::new(idx, enum_size, enum_align));
                            // Started at the first resource payload, as a
                            // struct literal is (`lower_struct_lit`).
                            let mut lit = self.begin_literal(&enum_ty);
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                                addr: lit.local,
                                offset: tag_offset,
                                value: MirOperand::Constant(MirConst::Int(tag_val as i64)),
                                store_size: tag_bytes,
                                field: None,
                            }));

                            for (i, arg) in args.iter().enumerate() {
                                let (val, val_ty) = self.lower_moved_value(&arg.expr, None)?;
                                self.start_at_linear_field(expr, &mut lit, &arg.expr);
                                let store = self.variant_store(lit.local, payload_offset, &fields, i, val, &val_ty);
                                self.builder.push_stmt(store);
                            }
                            self.start_literal(expr, &mut lit);

                            return Ok(Some((MirOperand::Local(lit.local), enum_ty)));
                        }

                        // .variants() on enum types: build a Vec of tag values
                        if method == "variants" && args.is_empty() {
                            // `Vec<E>`, as the checker typed the call.
                            let elem = match call_ty.as_deref() {
                                Some(rask_types::Type::Generic { args, .. })
                                | Some(rask_types::Type::UnresolvedGeneric { args, .. }) => match args.first() {
                                    Some(rask_types::GenericArg::Type(t)) => Some((**t).clone()),
                                    _ => None,
                                },
                                _ => None,
                            };
                            if let Some((idx, layout)) = elem.as_ref().and_then(|t| self.ctx.enum_of(t)) {
                                // A `Vec` of the enum itself: each element is a
                                // value with only its tag written.
                                let enum_ty = MirType::Enum(crate::types::EnumLayoutId::new(
                                    idx as u32, layout.size, layout.align,
                                ));
                                let (tag_offset, tag_bytes) =
                                    (layout.tag_offset as u32, layout.tag_bytes());
                                let vec_local = self.builder.alloc_temp(MirType::Ptr);
                                let (ctor, args) = self.internal_ctor("Vec_new", &[enum_ty.clone()], None)?;
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                    dst: Some(vec_local),
                                    func: ctor,
                                    args,
                                }));
                                for variant in &layout.variants {
                                    let value = self.builder.alloc_temp(enum_ty.clone());
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                                        addr: value,
                                        offset: tag_offset,
                                        value: MirOperand::Constant(MirConst::Int(variant.tag as i64)),
                                        store_size: tag_bytes,
                                        field: None,
                                    }));
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                        dst: None,
                                        func: FunctionRef::native("Vec_push".to_string()),
                                        args: vec![MirOperand::Local(vec_local), MirOperand::Local(value)],
                                    }));
                                }
                                return Ok(Some((MirOperand::Local(vec_local), MirType::Ptr)));
                            }
                        }

                        if let Some(done) = self.lower_expanded_module_call(expr, name, method, args)? {
                            return Ok(Some(done));
                        }

                        // Vec.from([...]) → stack array + rask_vec_from_static(ptr, count)
                        // Map.from([("k", "v"), ...]) → Map.new() + Map.insert() per pair
                        {
                            let on = |item| self.ctx.receiver_lang(expr.id) == Some(item);
                            if on(rask_types::LangItem::Vec) && method == "from" && args.len() == 1 {
                                if let ExprKind::Array(elems) = &args[0].expr.kind {
                                    return self.lower_vec_from_array_with(elems, None, Some(expr.id)).map(Some);
                                }
                                // An array held somewhere: the Vec gets copies
                                // and the array keeps its own elements, so it's
                                // the view an array method borrows, cloned.
                                let (arr_op, arr_ty) = self.lower_expr(&args[0].expr)?;
                                if let Some((view, _)) = self.array_receiver_as_vec(&arr_op, &arr_ty) {
                                    // Each element through its own clone where
                                    // that runs program code: `Vec.clone` on the
                                    // view, which monomorphization queued
                                    // (type.generics/CL1). Otherwise the
                                    // runtime's copy does the same in one call.
                                    let own = self.ctx.lookup_raw_type(expr.id).and_then(|made| {
                                        if self.ctx.type_defs.clones_by_runtime_copy(&made) {
                                            return None;
                                        }
                                        self.ctx.elem_clones.get(&self.ctx.type_defs.resolve_type_names(&made)).copied()
                                    });
                                    let func = match own {
                                        Some(own) => self.ctx.call_func(own),
                                        None => FunctionRef::native("Vec_copy_clone".to_string()),
                                    };
                                    let vec_local = self.builder.alloc_temp(MirType::Ptr);
                                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                        dst: Some(vec_local),
                                        func,
                                        args: vec![view],
                                    }));
                                    return Ok(Some((MirOperand::Local(vec_local), MirType::Ptr)));
                                }
                                return Err(LoweringError::InvalidConstruct(format!(
                                    "Vec.from takes a fixed array, and this argument lowered as {arr_ty:?}"
                                )));
                            }
                            if on(rask_types::LangItem::Map) && method == "from" && args.len() == 1 {
                                return self.lower_map_from_pairs(expr, &args[0].expr).map(Some);
                            }
                        }

                        // Static method on a type, a type parameter or a stdlib
                        // module function: `Vec.new()`, `T.make(0)`,
                        // `fs.exists(p)`. The resolver and the instance say
                        // which a name is; its spelling doesn't (#2364).
                        let is_known_type = declared
                            || self.ctx.names_a_type(object.id)
                            || self.ctx.names_a_stdlib_module(object.id)
                            || (!self.locals.contains_key(name) && self.ctx.binds_type_param(name));

                        // CH3: char.from_u32(n) → char?. Reuse the Convert→Option
                        // codegen path (same as `try convert`) with a Char target.
                        if name == "char" && method == "from_u32" {
                            let (n, _) = self.lower_expr(&args[0].expr)?;
                            let result_ty = MirType::Option(Box::new(MirType::Char));
                            let result_local = self.builder.alloc_temp(result_ty.clone());
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: result_local,
                                rvalue: MirRValue::Convert {
                                    value: n,
                                    source_ty: MirType::U32,
                                    target_ty: MirType::Char,
                                    kind: rask_ast::expr::ConvertKind::CheckedOption,
                                },
                            }));
                            return Ok(Some((MirOperand::Local(result_local), result_ty)));
                        }

                        if is_known_type {
                            let base_name = name;
                            let func_name = format!("{}_{}", base_name, method);
                            // What the checker resolved the call to. A function
                            // of the program is called by its id; the stdlib
                            // rules below key on a native's symbol.
                            let program = match self.ctx.call_target(expr.id) {
                                Some(crate::Callee::Func(id)) => Some(id),
                                _ => None,
                            };
                            // Arguments go in the same way as a plain call's:
                            // by address for `mutate`, wrapped into the layers a
                            // `T?` parameter declares. Lowering them as bare
                            // expressions handed `Canvas.maybe(v)` a Vec pointer
                            // where the callee read an option's tag (#1348).
                            let callee_sig: Option<super::FuncSig> = self.callee_sig(expr.id).cloned();
                            let callee_params: Vec<Option<Type>> = callee_sig
                                .as_ref()
                                .map(|s| s.param_tys.clone())
                                .unwrap_or_default();
                            let wb_mark = self.elem_writebacks.len();
                            let mut arg_operands = Vec::new();
                            let mut arg_tys = Vec::new();
                            for (i, arg) in args.iter().enumerate() {
                                // An unannotated closure parameter takes its type
                                // from the callee's declared `func(...)` parameter;
                                // `|req| req.method` on a `func(Request) -> Response`
                                // otherwise defaulted to i64 (#463).
                                let (op, ty) = if let (ExprKind::Closure { params, ret_ty, body, .. }, false) =
                                    (&arg.expr.kind, self.ctx.c_fn_pointers.contains(&arg.expr.id))
                                {
                                    let expected = self.expected_closure_param_tys(&callee_params, i);
                                    let carries = self.closure_carries(Some(arg.expr.id));
                                    let lowered = self.lower_closure_expecting(
                                        params, ret_ty.as_ref(), body,
                                        carries, &expected,
                                        Some(arg.expr.id),
                                        super::closures::TaskRole::NotTask,
                                    )?;
                                    let (op, mir_ty) = lowered;
                                    self.wrap_closure_arg(
                                        op,
                                        mir_ty,
                                        callee_params.get(i).and_then(|o| o.as_ref()),
                                    )
                                } else {
                                    self.lower_arg_for_param(&arg.expr, callee_sig.as_ref(), i)?
                                };
                                arg_operands.push(op);
                                arg_tys.push(ty);
                            }

                            // A constructor whose runtime takes facts about
                            // the element type the program never wrote — its
                            // size, what it owns — says which and where in its
                            // declaration (`@runtime_args`).
                            let declared = program
                                .is_none()
                                .then(|| rask_stdlib::mir_metadata::lookup(&func_name))
                                .flatten()
                                .and_then(|m| Some((m, m.runtime_args.as_deref()?)));
                            let mut keyed_map = false;
                            let mut key_ty: Option<MirType> = None;
                            if let Some((meta, decl)) = declared {
                                let tparams = self.decl_type_args(expr.id, meta);
                                key_ty = tparams.first().and_then(Option::as_ref).map(|t| t.mir.clone());
                                let written = arg_operands.into_iter().zip(arg_tys.iter().cloned()).map(Some).collect();
                                let built = self.runtime_call_args(decl, None, written, &tparams, Some(expr.id))?;
                                arg_operands = built.args;
                                keyed_map = built.keyed;
                            }

                            // `Shared.new/mutex/local` settle the strategy, so
                            // the constructor call resolves to that strategy's
                            // runtime family (conc.sync/SH2).
                            let (callee, shape, abi) = match program {
                                Some(id) => (crate::Callee::Func(id), None, CallAbi::DIRECT),
                                None => {
                                    let name = super::runtime_args::ctor_callee(&func_name, keyed_map, key_ty.as_ref());
                                    let (name, shape, abi) = self.resolve_shared_strategy_call(&name, object);
                                    (crate::Callee::Native(name), shape, abi)
                                }
                            };

                            let ret_ty = self.call_result_ty(&callee, expr.id);
                            // The runtime's constructor hands back the channel
                            // itself in one word; the pair is built from it below.
                            let channel_pair = matches!(callee.native(), Some("Channel_buffered" | "Channel_unbuffered"));
                            let ret_ty = if channel_pair { MirType::I64 } else { ret_ty };
                            // A generic body checked at its own type parameters
                            // calls `GBox$T_swallow`, which no lowered function
                            // carries, so its modes come from the checker (#2194).
                            let shape = shape.or_else(|| {
                                if !self.ctx.stand_in || self.signature(&callee).is_some() {
                                    return None;
                                }
                                let modes = self.ctx.typed.and_then(|t| t.call_modes.get(&expr.id))?;
                                let given: Vec<usize> = modes.params.iter().enumerate()
                                    .filter(|(_, m)| **m == rask_ast::ty::ParamMode::Take).map(|(i, _)| i).collect();
                                Some(rask_stdlib::mir_metadata::CallShape::of_modes(
                                    rask_stdlib::mir_metadata::Receiver::Absent, &given))
                            });
                            let result_local = self.builder.alloc_temp(ret_ty.clone());
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                dst: Some(result_local),
                                func: {
                                    let f = callee
                                        .native()
                                        .and_then(crate::elem_strs::map_ctor_ref)
                                        .unwrap_or_else(|| self.ctx.call_ref(callee.clone()));
                                    let mut f = f.with_abi(abi);
                                    f.shape = shape.or(f.shape);
                                    f
                                },
                                args: arg_operands,
                            }));
                            self.flush_elem_writebacks(wb_mark);

                            if channel_pair {
                                return Ok(Some(self.channel_pair(result_local)));
                            }
                            return Ok(Some((MirOperand::Local(result_local), ret_ty)));
                        }
            }
        }
        Ok(None)
    }

    /// Ordinary method dispatch: mangle the method to `{Type}_{method}` from
    /// the resolved receiver type, then emit the call. Also carries the inline
    /// Result/Option handling, struct/enum clone, and collection element
    /// tracking the plain call path needs.
    fn lower_regular_method_call(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: MirOperand,
        obj_ty: MirType,
        // Where the caller's element write-backs start — the receiver may
        // already have queued one before this was reached.
        wb_mark: usize,
    ) -> Result<TypedOperand, LoweringError> {
        // OR4: an operator the pair resolved is filed under the applied
        // argument (`mul$f64`), because two conformances of one operator on one
        // type both call their method `mul`. That's the name the body was
        // emitted under, so it's the name to call.
        // GT7 the same for any generic interface: a call through a bound
        // reaches whichever conformance this instantiation's type has filed
        // it under (`render$0`), which monomorphization recorded.
        let filed = self
            .ctx
            .operator_targets
            .get(&expr.id)
            .map(|t| t.method.clone())
            .or_else(|| self.ctx.recorded_filed_method(expr.id, method));
        let method = filed.as_ref().unwrap_or(method).clone();

        // Regular method call. Clone the receiver operand so obj_op stays
        // available for the inline Result/Option dispatch below (which
        // must reuse it rather than re-lower `object` — see #349).
        let mut all_args = vec![obj_op.clone()];
        let mut arg_types = Vec::new();
        // What the call runs, as the checker resolved it: a closure argument
        // needs its parameter types up front, and a `mutate` argument goes by
        // address.
        let callee_sig = self.callee_sig(expr.id).cloned();
        let elem_params = self.elem_closure_param_tys(object, &method);
        // #270 write-back applies to methods too. A `mutate` param that isn't
        // passed by pointer already (a Copy scalar, or a stdlib handle like
        // StringBuilder) is registered in the callee as a `ptr`, so the caller
        // has to hand over an address. Only the plain-call path did that, so
        // every `mutate` argument to a *method* passed its value into a
        // parameter typed as a pointer, and the callee dereferenced it:
        //
        //   caller:  Word_render(_3, _1)     // _1 is the 8-byte handle
        //   callee:  Word_render(self, b: ptr) { _2 = _1.0 }
        //
        // which read the handle as the address of one. Natively that was a
        // segfault as soon as any interface rendered into a builder (#693).
        let callee_params: Vec<Option<Type>> = callee_sig
            .as_ref()
            .map(|s| s.param_tys.clone())
            .unwrap_or_default();
        // A `mutate self` on a type that lowers to one word — a nominal over
        // `i64`, a `File`, whose value is the `FILE *` itself — is a scalar
        // `mutate` parameter like any other: the callee reads and writes it
        // through a pointer. The receiver went in by value, so the callee
        // dereferenced the handle and crashed (#1350).
        if let Some(sty) = callee_sig
            .as_ref()
            .and_then(|s| s.scalar_mutate_params.first().cloned().flatten())
        {
            let (addr, _) = self.scalar_mutate_address(object, &sty, Some(obj_op.clone()))?;
            all_args[0] = addr;
        }
        for (i, arg) in args.iter().enumerate() {
            // all_args[0] is the receiver, so callee param i+1 is this argument.
            let (op, ty) = if let (ExprKind::Closure { params, ret_ty, body, .. }, false) =
                (&arg.expr.kind, self.ctx.c_fn_pointers.contains(&arg.expr.id))
            {
                let mut expected = self.expected_closure_param_tys(&callee_params, i + 1);
                if expected.is_empty() {
                    expected = elem_params.clone();
                }
                let carries = self.closure_carries(Some(arg.expr.id));
                let (op, mir_ty) = self.lower_closure_expecting(
                    params, ret_ty.as_ref(), body, carries, &expected, Some(arg.expr.id), super::closures::TaskRole::NotTask,
                )?;
                self.wrap_closure_arg(op, mir_ty, callee_params.get(i + 1).and_then(|o| o.as_ref()))
            } else {
                self.lower_arg_for_param(&arg.expr, callee_sig.as_ref(), i + 1)?
            };
            // An array receiver borrows `Vec`'s method, and a parameter `Vec`
            // declares as its own type took an array of the same type (the
            // checker's `resolve_array_method`). It needs the receiver's `Vec`
            // view too: `Vec_eq` reads a header the array doesn't have (#1413).
            let (op, ty) = if self.array_takes_own_type_arg(object, &method, i) {
                self.array_receiver_as_vec(&op, &ty).unwrap_or((op, ty))
            } else {
                (op, ty)
            };
            all_args.push(op);
            arg_types.push(ty);
        }
        let lent: Vec<_> = args.iter().zip(all_args[1..].iter().cloned()).collect();
        self.guard_disjoint_views(&lent);

        // A union receiver has no single target — the member it holds decides.
        // Switch on the member index and call that member's own method.
        if let MirType::Union(_) = &obj_ty {
            if let Some(handled) =
                self.lower_union_method(expr, &obj_op, &obj_ty, method.as_str(), &all_args)?
            {
                return Ok(handled);
            }
        }

        // A tuple, optional or result declares no methods. Through a bound
        // (`k.hash()` with `K: Hashable`), an instance where `K` is one runs
        // the function the checker wrote for its type, or is the value itself
        // when copying it already clones it (#1976).
        if let Some(handled) = self.lower_wrapper_method(expr, object, &method, &all_args)? {
            return Ok(handled);
        }

        // CALL6: what dispatch actually resolved to.
        let recorded_prefix = self.ctx.recorded_prefix(expr.id)
        // An integer method is declared once per width (stdlib/int.rk), and
        // the checker records the width it resolved on. The runtime has one
        // entry per family, so the name collapses the way an undeclared one
        // always did.
        .map(|prefix| {
            if rask_ast::primitives::is_machine_integer(&prefix) {
                super::builtin_method_prefix_for_name(&prefix)
                    .map(str::to_string)
                    .unwrap_or(prefix)
            } else {
                prefix
            }
        });
        // `to_int` / `to_float` are one machine instruction, so lower them to a
        // Cast instead of hunting for a `f64_to_int` symbol that never existed.
        if let Some(handled) =
            self.try_lower_numeric_conversion(method.as_str(), args, &obj_op, &obj_ty)
        {
            return Ok(handled);
        }
        // An unsigned value is its own magnitude.
        if method == "abs" && args.is_empty() && obj_ty.is_unsigned() {
            return Ok((obj_op, obj_ty));
        }
        if method == "abs" && args.is_empty() && obj_ty.is_int_like() {
            return Ok(self.emit_signed_abs(obj_op, obj_ty));
        }

        // A function value is always a closure block, a named function
        // included (`main__fnval_0`). Its clone is a heap block with its
        // own copy of the environment (mem.closures/CV2), owned here.
        if method == "clone" && matches!(obj_ty, MirType::FuncPtr(_)) {
            let cloned = self.builder.alloc_temp(obj_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(cloned),
                func: FunctionRef::copying("rask_closure_clone"),
                args: vec![obj_op.clone()],
            }));
            return Ok((MirOperand::Local(cloned), obj_ty));
        }

        // Resolve the receiver's stdlib type prefix, then mangle to
        // `{Type}_{method}`. Dispatch is driven by the resolved receiver
        // type and the stub-derived metadata — not a hand-maintained
        // method-name table. Priority:
        // Two sources, both authoritative:
        //
        //   0. what dispatch resolved to (CALL6) — the checker's own answer,
        //      which covers everything the checker saw.
        //   1. a MIR-synthesized local's recorded type. A `store.lock().put(x)`
        //      guard is invented *here*, during lowering — the checker never saw
        //      that node, so there can be no record of it. Lowering writes the
        //      guard's type down where it creates the local and reads it back.
        //
        // Neither guesses from the method's name, which is what the seven
        // deleted steps did. `RASK_TRACE_DISPATCH=1` tallies which one answered:
        // over 914 method calls across the examples, suite, fixtures and
        // compile-error cases, 912 come from the checker and 2 are lock guards.
        let mut prefix_of: Option<String> = None;
        let mut answered_by: &'static str = "9_unresolved";
        macro_rules! step {
            ($name:expr, $e:expr) => {
                if prefix_of.is_none() {
                    let candidate: Option<String> = $e;
                    if candidate.is_some() {
                        answered_by = $name;
                        prefix_of = candidate;
                    }
                }
            };
        }

        step!("0_checker_recorded", recorded_prefix);
        // Nothing else. Eight more steps used to follow: a variable's tracked
        // prefix, the checker's node type for the receiver, a struct field's
        // declared type read off the layout, the receiver type when a stub
        // declared the method, the method's sole defining stdlib type, a
        // name-to-type policy table, the MIR type, and a struct/enum layout name.
        // All eight are gone — each went dead once the real gap behind it closed,
        // and the tally above is how that was established and how it stays true
        // (#425).
        //
        // The last one out was the variable's tracked prefix, and it was holding
        // up four separate gaps in the *checker*, each of which left a binding
        // with no type at all:
        //
        //   - a binding from an `is` test inside a condition (`m is Msg.Text(t)
        //     && t.len() > 1`) — the bindings were computed and discarded
        //   - a tuple `for` binding (`for (k, v) in m`) — each name got a fresh
        //     unconstrained variable rather than its slot in the element tuple
        //   - a struct-shaped enum variant pattern (`Outer.Named { code, kind }`)
        //     — the name isn't a type, so the struct lookup missed and every
        //     field got a fresh variable
        //   - `box.lock().method(…)` — lowering rebuilds the call and used to
        //     stamp it `NodeId::DUMMY`, discarding the record
        //
        // A receiver that resolves to nothing now fails lowering with the method
        // named, which is the same trade `fallback::unknown_type` makes: a
        // missing answer reported beats a wrong one emitted.


        let qualified_name = prefix_of
            .map(|prefix| {
                // Strip generic params from the prefix before mangling:
                // "Vec<T>" → "Vec", "Map<K, V>" → "Map". Otherwise the
                // call name is `Vec<T>_len` which has no codegen entry.
                let base = prefix.as_str().trim();
                format!("{}_{}", base, method)
            });
        let qualified_name = match qualified_name {
            Some(name) => {
                crate::dispatch_trace::record(answered_by, &method);
                name
            }
            // Type-driven dispatch failed for a call the checker accepted
            // — an internal invariant violation, surfaced through the
            // MIR-lowering error path rather than a stray print.
            None => {
                // A receiver of type `T` in a generic body's stand-in: the
                // method is the bound's (`clone` on a `T: Clone`).
                if let Some(done) = self.lower_bound_call(expr, &method, &all_args) {
                    crate::dispatch_trace::record("2_type_param_bound", &method);
                    return Ok(done);
                }
                crate::dispatch_trace::record(answered_by, &method);
                return Err(LoweringError::InvalidConstruct(format!(
                    "method `{}` on receiver of unresolved type — dispatch could \
                     not determine a stdlib type prefix",
                    method
                )));
            }
        };

        // A method with its own type parameters was monomorphized per call, so
        // dispatch has to name the copy rather than the generic body.
        // The declaration, under its own name: a monomorphized copy's symbol
        // isn't one.
        // What the checker resolved the call to. A function of the program is
        // called by its id, and every rule below keyed on a stdlib symbol is
        // for a native only: a program's own `Vec.remove` is none of them.
        let program = match self.ctx.call_target(expr.id) {
            Some(crate::Callee::Func(id)) => Some(id),
            _ => None,
        };
        // `Vec.clone` and `Map.clone` are Rask loops calling each element's
        // own clone (type.generics/CL1). Where none of those runs program
        // code, the runtime's one-pass copy makes the same container: call
        // that, under the stdlib's `copy_clone`.
        // Monomorphization queued no `Vec_clone` copy for such an element
        // type, so inside a generic instance there may be no target at all.
        let (program, qualified_name) = if method == "clone"
            && matches!(qualified_name.as_str(), "Vec_clone" | "Map_clone")
            && self
                .ctx
                .lookup_raw_type(object.id)
                .is_some_and(|ty| self.ctx.type_defs.clones_by_runtime_copy(&ty))
        {
            (None, format!("{}_copy_clone", qualified_name.trim_end_matches("_clone")))
        } else {
            (program, qualified_name)
        };
        let declared = program.is_none().then(|| rask_stdlib::mir_metadata::lookup(&qualified_name)).flatten();

        // `Shared<T, S>` is one type over three runtime families (conc.sync/SH2).
        // The strategy is a type argument, so which family a call lands in is
        // settled here and nothing about the choice survives into the emitted
        // code — a `Local` box calls the no-lock runtime directly.
        // How the C call lines up with this one: the box's runtime call, or
        // one a branch below picks.
        let (qualified_name, mut shape, mut abi) = match program {
            Some(_) => (qualified_name, None, CallAbi::DIRECT),
            None => self.resolve_shared_strategy_call(&qualified_name, object),
        };
        let is_native = |name: &str| program.is_none() && qualified_name == name;
        let callee_of = |name: &str| match program {
            Some(id) => crate::Callee::Func(id),
            None => crate::Callee::Native(name.to_string()),
        };

        // A value going into a container's slot — an element, a key, a box's
        // payload — is an argument position, so it gains wrapper layers the
        // same way any other one does. Nothing did that here: a stdlib method
        // has no `param_ty_strs` to coerce against, so `v.push(1)` on a
        // `Vec<i32?>` stored a bare 1 into a `[tag][payload]` slot. Reading it
        // back said absent natively and handed the interpreter a bare i64.
        //
        // A scalar is then handed over as a local of the slot's own type. The
        // runtime copies the slot's width out of it, so a literal `5` going
        // into a `Vec<u8>` has to be one byte, and a `2.5` into a `Vec<f32>`
        // an f32.
        //
        // Which arguments those are comes from the declaration: a parameter
        // declared as one of the type's own (`value: T`, `key: K`). The
        // declaration is `Shared`'s for all three box families.
        let slot_args: Vec<(usize, usize)> = declared
            .map(|m| m.slot_params().collect())
            .unwrap_or_default();
        for (arg_index, type_arg_index) in slot_args {
            let (Some(slot_ty), Some(src_ty)) = (
                self.container_elem_mir_type(object.id, type_arg_index),
                arg_types.get(arg_index).cloned(),
            ) else {
                continue;
            };
            if let Some(arg) = all_args.get(arg_index + 1).cloned() {
                let arg = self.coerce_into_wrapper(
                    rask_ast::coercion::CoercionSite::Argument,
                    arg,
                    &src_ty,
                    &slot_ty,
                );
                all_args[arg_index + 1] = self.as_slot_value(arg, &slot_ty);
            }
        }

        // A call whose runtime takes more than the program wrote — the
        // receive buffer's element size — builds its arguments from the
        // declaration (`@runtime_args`). The receiver stays first.
        if let Some((meta, decl)) = declared
            .and_then(|m| Some((m, m.runtime_args.as_deref()?)))
        {
            if !meta.takes_self {
                return Err(LoweringError::InvalidConstruct(format!(
                    "`{qualified_name}` is called on its type, and reached the method path"
                )));
            }
            let tparams = self.decl_type_args(expr.id, meta);
            let mut rest = std::mem::take(&mut all_args).into_iter();
            let receiver = rest.next();
            let written = rest.zip(arg_types.iter().cloned()).map(Some).collect();
            all_args = self.runtime_call_args(decl, receiver, written, &tparams, Some(expr.id))?.args;
        }

        // What the call hands back is the checker's type for the call node,
        // read with this instance's type arguments in. The declaration's
        // `-> T` only says "a type parameter", which reaches MIR as a bare word:
        // a `Map<string, string>.get` answered `i64?` and read a string's
        // first eight bytes as the payload (#903).
        //
        // An element taken out of a collection keeps which container it is
        // (`handed_over_elem`), so the frame frees a `Vec<Vec<T>>`'s element
        // with `Vec_free`.
        let ret_ty = match self.ctx.lookup_node_type(expr.id) {
            Some(t) if is_native("Vec_remove") => self.handed_over_elem(object, t),
            Some(MirType::Option(t)) if is_native("Vec_pop") => {
                super::option_of(self.handed_over_elem(object, *t))
            }
            Some(t) => t,
            // `Type_method` names exactly one function. The bare method name
            // is whatever free function shares it, so it is never asked: when
            // the stub's return names `T`, a program's own `func join(n) -> i64`
            // typed `h.join()` as an `i64` and the `!` after it segfaulted.
            None => {
                let callee = callee_of(&qualified_name);
                self.call_result_ty(&callee, expr.id)
            }
        };

        // A method on a generic type is lowered once, so its signature says `T`
        // — which reaches MIR as a bare `Ptr`. The call site knows what `T`
        // became: `Box<string>.get()` returning `Ptr` meant the caller printed
        // the string's address as a number (#272). That substitution now happens
        // for every expression kind on the way out of `lower_expr`, not just here.

        // Struct clone: inline field-by-field copy with deep clone for
        // heap fields (string, Vec, Map), for a type whose `clone` has no
        // body. One that has a body — written in an `extend` block, or derived
        // and written by the checker — is called like any method. Copied in
        // place instead, a hand-written `clone` never ran, and a recursive
        // enum's copy shared its vector with the source and read it after the
        // source was freed (#1428). Generic types have a body too now (#1434).
        //
        // What still copies in place: a stdlib struct or enum whose name the
        // program reuses. Its derived body would have to name the type, and
        // the name means the program's own type there (derive.rs,
        // `check_pending_derived`). The enum copy below still frees the source
        // before its deep copies, which is #1434's bug on that one shape.
        if method == "clone" && !self.receiver_declares_method(expr.id, "clone") {
            // A Copy scalar's clone is the value, and there is nothing to
            // call: no `i64_clone` exists and none should. The call only
            // reaches MIR at all because a generic body written for `T` keeps
            // it after substitution — `Map<string, i64>.get_clone(k)` is
            // `v.clone()` with `V` now `i64`, and that failed codegen outright
            // rather than compiling to nothing (#1210).
            //
            // The *checker's* type, not the MIR one, and that distinction is
            // the whole of it. MIR types several runtime handles as `I64` — a
            // channel's `Sender<T>` among them, which is `let tx: i64` in the
            // dump. Asked over `MirType` this reads a sender as a number, so
            // `tx.clone()` became a no-op: three names for one sender, each
            // dropped, and `t57_spawn.rk` died on a signal 11.
            //
            // Unknown means not a scalar, which leaves today's behaviour.
            if self.receiver_is_copy_scalar(object) || self.receiver_is_unowned_handle(object) {
                return Ok((all_args[0].clone(), obj_ty));
            }
            // A block has one owner, so its clone is a block of its own
            // holding a copy of the value (mem.heap, Cloneable).
            if matches!(obj_ty, MirType::Heap(_)) {
                let cloned = self.emit_heap_clone(all_args[0].clone(), &obj_ty);
                return Ok((MirOperand::Local(cloned), obj_ty));
            }
            // A buffer's clone shares it: one more count, whether the bytes
            // are a `string` or `bytes`.
            if matches!(obj_ty, MirType::Buffer) {
                let cloned = self.builder.alloc_temp(obj_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(cloned),
                    func: crate::runtime_ops::string_clone(),
                    args: vec![all_args[0].clone()],
                }));
                return Ok((MirOperand::Local(cloned), obj_ty));
            }
            if let MirType::Struct(StructLayoutId { id, .. }) = &obj_ty {
                if let Some(layout) = self.ctx.struct_layouts.get(*id as usize).cloned() {
                    let result_local = self.builder.alloc_temp(obj_ty.clone());
                    let src = all_args[0].clone();
                    for (idx, field) in layout.fields.iter().enumerate() {
                        // `field_index` is an index — codegen resolves the offset
                        // from the layout. Passing the byte offset here indexed past
                        // the end of the field list for every field but the first,
                        // and the out-of-range fallback read offset 0, so a
                        // `port: u16` at offset 16 cloned as whatever the first
                        // field's bytes happened to say (11824 for a host string).
                        //
                        // A field wider than a word comes back as a pointer into the
                        // source struct. Its clone needs a destination of the field's
                        // real type so `string_clone` has the 16-byte slot it copies
                        // into, and the store has to write all of it — as an i64 temp
                        // a `string` field was truncated to its first 8 bytes (#463).
                        // A struct/enum field also comes back as a pointer, even
                        // when it fits in a word — reading one gives the address
                        // of the field inside the source. Typed as an i64 temp
                        // that address got stored where the value belongs, so a
                        // `priority: Priority` field cloned to a stack address
                        // and every later read of it saw an out-of-range tag.
                        //
                        // Every field is read and written at its own type and
                        // width. A narrow one read as a word took the next
                        // field's bytes with it.
                        // A niche option is the one word it's loaded as.
                        //
                        // An edge to a rack node is a plain word: the rack owns
                        // the node, and the copy has no part in anything the
                        // struct owns. Typed as a pointer the release pass read
                        // it as a part of the source, and handing it to the new
                        // struct handed the whole source over (#1842).
                        let field_mir_ty = self.ctx.type_to_mir(&field.ty);
                        let field_mir_ty = if field_mir_ty.is_link_slot() {
                            MirType::I64
                        } else if field_mir_ty.niche_none().is_some() {
                            MirType::Ptr
                        } else {
                            field_mir_ty
                        };
                        let field_val = self.builder.alloc_temp(field_mir_ty.clone());
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: field_val,
                            rvalue: MirRValue::Field {
                                base: src.clone(),
                                field_index: idx as u32,
                                byte_offset: None,
                                access: FieldAccess::for_field(&field_mir_ty, field.size),
                            },
                        }));
                        // Deep clone heap types
                        let clone_fn = Self::clone_fn_for_type(&field.ty);
                        let store_val = if matches!(field_mir_ty, MirType::Heap(_)) {
                            MirOperand::Local(self.emit_heap_clone(MirOperand::Local(field_val), &field_mir_ty))
                        } else if let Some(cfn) = clone_fn {
                            let cloned = self.builder.alloc_temp(field_mir_ty.clone());
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                                dst: Some(cloned),
                                func: Self::clone_call(cfn),
                                args: vec![MirOperand::Local(field_val)],
                            }));
                            MirOperand::Local(cloned)
                        } else {
                            MirOperand::Local(field_val)
                        };
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                            addr: result_local,
                            offset: field.offset,
                            value: store_val,
                            store_size: field.size,
                            field: None,
                        }));
                    }
                    return Ok((MirOperand::Local(result_local), obj_ty));
                }
            }
            // Enum clone: copy tag, then switch on tag to deep-clone
            // heap fields per variant.
            if let MirType::Enum(EnumLayoutId { id, .. }) = &obj_ty {
                if let Some(layout) = self.ctx.enum_layouts.get(*id as usize).cloned() {
                    return self.lower_enum_clone(&layout, &all_args[0], obj_ty);
                }
            }
        }

        // Built before the chain below: emitting the wrapper mutates the
        // builder, and the arms are an expression.
        let sort_scalar = if is_native("Vec_sort") && self.vec_elem_checked(object).and_then(|t| self.own_method(&t, "compare")).is_none() {
            self.collection_elem_of_expr(object).and_then(|elem| self.sort_scalar_key(&elem))
        } else {
            None
        };
        let sort_comparator = if is_native("Vec_sort") && sort_scalar.is_none() {
            self.vec_elem_compare_fn(object)
                .and_then(|callee| self.lower_compare_as_comparator(callee))
                .map(|(op, _)| op)
        } else {
            None
        };

        let (final_name, final_args) = if let Some(entry) = is_native("string_parse")
            .then(|| match &ret_ty {
                MirType::Result { ok, .. } => crate::parse_runtime::entry_for_slot(ok),
                _ => None,
            })
            .flatten()
        {
            // The parse entry has to agree with the slot it writes into. The
            // target comes from the call's checked type, and the slot's own
            // payload type decides: `"2.25".parse<f32>() ?? -1.0` with no
            // annotation is an `f64 or E` slot (the fallback literal is f64),
            // and an `f32` entry wrote four bytes where eight were read.
            //
            // Integers get the same treatment, and it isn't only about width:
            // each narrow entry range-checks against its own type, so
            // `let a: u8 = "300".parse()` is `ParseError.OutOfRange` instead of
            // 44 (native) or 300 in a u8 (interp) (#919). Without this the
            // inferred call kept the bare 64-bit parse.
            shape = rask_stdlib::mir_metadata::declared_shape("string_parse");
            (entry.to_string(), all_args)
        } else if is_native("Vec_join") {
            // `Vec_join` takes strings. Anything else is written the way it
            // prints, which the runtime can't tell from a width: a one-byte
            // element is a u8, an i8 or a bool.
            if self.vec_elem_is_buffer(object) {
                (qualified_name.clone(), all_args)
            } else {
                let kind = self.collection_elem_of_expr(object)
                    .and_then(|elem| Self::debug_elem_kind(&elem))
                    .ok_or_else(|| LoweringError::InvalidConstruct(
                        "join on a Vec whose elements have no text form".into(),
                    ))?;
                let mut args = all_args;
                args.push(MirOperand::Constant(MirConst::Int(kind)));
                shape = rask_stdlib::mir_metadata::declared_shape("Vec_join");
                abi = crate::call_abi::CallAbi::STRING_OUT;
                ("rask_vec_join_scalar".to_string(), args)
            }
        } else if let Some((kind, size)) = sort_scalar {
            // A scalar or a string: the runtime compares it as what it is.
            // The default sort reads every slot as an int64_t, which orders
            // negative floats backwards, a u64 above i64::MAX first, an i128
            // by its low word, and a string by its inline bytes or its heap
            // pointer.
            let mut args = all_args;
            args.push(MirOperand::Constant(MirConst::Int(kind)));
            args.push(MirOperand::Constant(MirConst::Int(size)));
            shape = rask_stdlib::mir_metadata::declared_shape("Vec_sort");
            ("rask_vec_sort_scalar".to_string(), args)
        } else if is_native("Vec_sort") && sort_comparator.is_some() {
            // An aggregate with a `compare`: sort by it. The default runtime
            // comparator reads the first eight bytes, which for a struct is
            // whichever field landed there — `sort()` on a `{name, rank}`
            // ordered by name however the type's own `compare` was written.
            //
            // Going through `sort_by` also picks up its stable merge sort,
            // which is what SO1 asks for and what matters here: a comparator
            // that reads one field of several has ties, and ties are where
            // stability is observable.
            let mut args = all_args;
            args.push(sort_comparator.expect("checked above"));
            args.push(self.sort_pass_arg(object));
            ("Vec_sort_by".to_string(), args)
        } else if is_native("Vec_sort") {
            // `sort` is `T: Comparable` (SO3), so one of the two above always
            // answers for a type that was worked out.
            return Err(LoweringError::InvalidConstruct(
                "sort() on a Vec whose element type couldn't be worked out — \
                 annotate the vector's type"
                    .into(),
            ));
        } else if is_native("Vec_sort_by") {
            let mut args = all_args;
            args.push(self.sort_pass_arg(object));
            (qualified_name.clone(), args)
        } else {
            (qualified_name.clone(), all_args)
        };

        let result_local = self.builder.alloc_temp(ret_ty.clone());
        let container_edge = program.is_none().then(|| self.container_edge_call(&final_name, &final_args)).flatten();
        // A container of links stored whole — `m.insert(1, [b, c].to_vec())`,
        // `v.push(w.filter(…))` — carries edges nothing recorded, since it was
        // never bound to a name (#3042). Recorded before the call: the records
        // name the container itself, which the store hands over unchanged.
        if program.is_none() {
            if let Some((func, value)) = self.stored_container_registration(&final_name, &final_args, args) {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::runtime(func.to_string()),
                    args: vec![value],
                }));
            }
        }
        let mut func = self.ctx.call_ref(callee_of(&final_name)).with_abi(abi);
        func.shape = shape.or(func.shape);
        // A method the compiler provides for every type (`clone`, `hash`, `eq`,
        // `compare`, `to_string`, `debug`) on a receiver no declaration covers
        // — a channel end, a task handle, a link — reads it and hands back
        // something fresh, as the interface it comes from says.
        if func.shape.is_none()
            && self.signature(&callee_of(&final_name)).is_none()
            && EVERY_TYPE_INTERFACES.iter().any(|i| rask_check::interface_requires(i, &method))
        {
            func.shape = Some(rask_stdlib::mir_metadata::CallShape::borrows_receiver());
        }
        // A stand-in calls its own type's methods at its type parameters, and
        // no copy of the callee is lowered under that symbol, so nothing
        // answers for it by name: the checker's record of the call's modes
        // says what it does with what it's handed. Without it,
        // `ensure self.done()` in `extend GBox<T>` read `self` instead of
        // consuming it, and giving `self` away was refused (#2188).
        if func.shape.is_none() && self.ctx.stand_in && self.signature(&callee_of(&final_name)).is_none() {
            if let Some(modes) = self.ctx.typed.and_then(|t| t.call_modes.get(&expr.id)) {
                use rask_stdlib::mir_metadata::{CallShape, Receiver};
                let receiver = if modes.takes_self { Receiver::Consumed } else { Receiver::Borrowed };
                let given: Vec<usize> = modes
                    .params
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| **m == rask_ast::ty::ParamMode::Take)
                    .map(|(i, _)| i + 1)
                    .collect();
                func.shape = Some(CallShape::of_modes(receiver, &given));
            }
        }
        func.elidable_clone = method == "clone"
            && final_args.len() == 1
            && self
                .ctx
                .lookup_raw_type(object.id)
                .is_some_and(|ty| !self.ctx.type_defs.clone_runs_program_code(&ty));
        // Dropping a rack element frees its nodes; MIR can't see that the
        // elements are racks, so the call says so (#2160). `pop` and `remove`
        // hand the rack out instead, and its nodes live on in it. A stdlib
        // method with a Rask body (`remove_where`) counts too: its
        // declaration says what it drops, so the caller answers for it and
        // the body doesn't (#2667).
        let frees = func.effects().loses_any() && !func.moves_out()
            && self.ctx.lookup_raw_type(object.id).is_some_and(|ty| {
                !self.ctx.type_defs.is_rack(&ty) && self.carries_nodes(&ty)
            });
        func.nodes_gone = frees.then_some(crate::NodesGone::Freed);
        // A rack handed to another task leaves no link to its nodes on this
        // side (mem.racks/RK24). The channel cuts it as it takes it, so a
        // send it turns away hands back a value nobody touched; what the call
        // says here is that the caller's local links into it die either way.
        if func.effects().crosses_task {
            // Argument 0 is the receiver, argument i the call's (i - 1)th.
            let leaving = (0..final_args.len())
                .filter(|&i| func.gives(i))
                .filter_map(|i| if i == 0 { Some(object) } else { args.get(i - 1).map(|a| &a.expr) })
                .filter_map(|e| self.ctx.lookup_raw_type(e.id))
                .filter(|checked| self.carries_nodes(checked))
                .collect::<Vec<_>>();
            if !leaving.is_empty() {
                func.nodes_gone = Some(self.left_nodes(&leaving.iter().map(|t| &**t).collect::<Vec<_>>()));
            }
        }
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(result_local),
            func,
            args: final_args,
        }));
        // A link put into a container is an edge like any other, so the target
        // has to learn about it (mem.racks/RK3). The record names the container
        // rather than a position — a push or a rehash moves entries around, and
        // a record naming an index would be wrong by the next call.
        if let Some((func, args)) = container_edge {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::runtime(func.to_string()).storing_link(),
                args,
            }));
        }
        self.flush_elem_writebacks(wb_mark);

        // An `f32` receiver dispatches to the `f64` symbol — there's one `sqrt`
        // in libm and one entry per method in the table — so the argument is
        // promoted on the way in and the answer comes back at double width.
        // Handing that straight back left `(2.0 as f32).sqrt()` as
        // 1.4142135623730951 while the interpreter, which computes at the
        // receiver's own width, said 1.4142135. The checker typed the call at
        // `f32`; round the answer back to that (#844).
        if matches!(ret_ty, MirType::F64)
            && matches!(self.ctx.lookup_node_type(expr.id), Some(MirType::F32))
        {
            let narrowed = self.builder.alloc_temp(MirType::F32);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: narrowed,
                rvalue: MirRValue::Cast {
                    value: MirOperand::Local(result_local),
                    target_ty: MirType::F32,
                },
            }));
            return Ok((MirOperand::Local(narrowed), MirType::F32));
        }

        Ok((MirOperand::Local(result_local), ret_ty))
    }

    /// Rewrite a `Shared_*` call to the runtime family its strategy names,
    /// and an `Atomic_*` call to its runtime symbol.
    ///
    /// Constructors pick the strategy by their own name — `Shared.new` is
    /// `Shared.mutex` and `Shared.local` say which lock they want; `new` takes
    /// the default.
    /// Everything else reads it off the receiver's type.
    ///
    /// Answers the spelling and, for a family spelling no declaration lists,
    /// what it does: the same as the declared operation it realises, or a
    /// borrowing clone.
    fn resolve_shared_strategy_call(
        &self,
        qualified: &str,
        object: &Expr,
    ) -> (String, Option<rask_stdlib::mir_metadata::CallShape>, CallAbi) {
        use super::concurrency::SharedStrategy;
        use crate::runtime_ops::{BOX_NEW, BOX_REPLACE, BOX_SET};
        use rask_stdlib::mir_metadata::{declared_shape, CallShape};
        if let Some((symbol, abi)) = crate::runtime_ops::atomic(qualified) {
            return (symbol, declared_shape(qualified), abi);
        }
        let Some(rest) = qualified.strip_prefix("Shared_") else {
            return (qualified.to_string(), None, CallAbi::DIRECT);
        };
        let strategy = match rest {
            "new" => SharedStrategy::Readers,
            "mutex" => SharedStrategy::Mutex,
            "local" => SharedStrategy::Local,
            _ => self.shared_strategy(object),
        };
        if matches!(rest, "new" | "mutex" | "local") {
            // The new box is the caller's, freed by its strategy's release.
            let shape = declared_shape(qualified).map(|s| s.handing_back(strategy.release()));
            let ctor = match strategy {
                SharedStrategy::Local => "rask_cell_new",
                SharedStrategy::Mutex => "rask_mutex_new_ptr",
                SharedStrategy::Readers => "rask_shared_new_ptr",
            };
            return (ctor.to_string(), shape, BOX_NEW);
        }
        // Each strategy's spelling of a verb is the declared `Shared` verb: the
        // same operation over a different runtime object.
        let same_as = |verb: &str| declared_shape(&format!("Shared_{verb}"));
        let clone_shape = || Some(CallShape::borrows_receiver().handing_back(strategy.release()));
        let (name, shape, abi) = match (strategy, rest) {
            // A `Local` box takes nothing, so both verbs are the same call: the
            // slot's address. `read` versus `write` is intent the reader can
            // see, not a different operation here.
            (SharedStrategy::Local, "read" | "write") => {
                ("rask_cell_get", same_as("read"), CallAbi::BOX_PAYLOAD)
            }
            // Every strategy's clone hands back another handle on the same
            // cell, so the receiver is borrowed and the result is the caller's.
            (SharedStrategy::Local, "clone") => ("rask_cell_clone", clone_shape(), CallAbi::DIRECT),
            (SharedStrategy::Mutex, "clone") => ("rask_mutex_clone", clone_shape(), CallAbi::DIRECT),
            (SharedStrategy::Readers, "clone") => ("rask_shared_clone_i64", clone_shape(), CallAbi::DIRECT),
            // `get`/`set`/`replace`/`take` exist under every strategy (CE6),
            // each the declared `Shared` verb over that strategy's runtime.
            (_, "get" | "set" | "replace" | "take") => {
                let abi = match rest {
                    "get" => CallAbi::DEREF,
                    "set" => BOX_SET,
                    "replace" => BOX_REPLACE,
                    _ => CallAbi::APPEND_OUT,
                };
                let sym = match strategy {
                    SharedStrategy::Local => "rask_cell_",
                    SharedStrategy::Mutex => "rask_mutex_",
                    SharedStrategy::Readers => "rask_shared_",
                };
                return (format!("{sym}{rest}"), same_as(rest), abi);
            }
            _ => return (qualified.to_string(), None, CallAbi::DIRECT),
        };
        (name.to_string(), shape, abi)
    }

    /// The edge-registration call a container mutator needs, if its value is a
    /// link. `None` for everything else, which is almost every call.
    ///
    /// The value is the argument the declaration types as what the container
    /// stores: `T` of `Vec<T>`, `V` of `Map<K, V>`. A name list kept here
    /// instead had `Vec_insert_at`, a name nothing lowers to, so
    /// `v.insert(0, link)` never registered and a delete left the dead link in
    /// the vector.
    pub(super) fn container_edge_call(
        &self,
        name: &str,
        args: &[MirOperand],
    ) -> Option<(&'static str, Vec<MirOperand>)> {
        let container = args.first()?;
        let MirOperand::Local(container_id) = container else { return None };
        let func = match self.builder.local_type(*container_id)? {
            MirType::Container(crate::types::ContainerKind::Vec) => "rask_link_register_element",
            MirType::Container(crate::types::ContainerKind::Map) => "rask_link_register_entry",
            _ => return None,
        };
        let declared = rask_stdlib::mir_metadata::lookup(name)?;
        if !declared.takes_self {
            return None;
        }
        let stored = declared.extended_type_params.checked_sub(1)?;
        let (param_index, _) = declared.slot_params().find(|&(_, t)| t == stored)?;
        let value = args.get(param_index + 1)?;
        // `Link<T>?` too: a `none` registers nothing, and a delete removes
        // an entry naming the node either way (mem.racks/RK15).
        let is_link = match value {
            MirOperand::Local(id) => match self.builder.local_type(*id) {
                Some(MirType::Link(_)) => true,
                Some(MirType::Option(inner)) => matches!(*inner, MirType::Link(_)),
                _ => false,
            },
            _ => false,
        };
        is_link.then(|| (func, vec![container.clone(), value.clone()]))
    }

    /// What records the edges inside a container stored whole into another
    /// one: the stored argument of a `push`/`insert`-like method, when its type
    /// is a container that holds links.
    fn stored_container_registration(
        &self,
        name: &str,
        final_args: &[MirOperand],
        args: &[CallArg],
    ) -> Option<(&'static str, MirOperand)> {
        let MirOperand::Local(container_id) = final_args.first()? else { return None };
        if !matches!(self.builder.local_type(*container_id)?, MirType::Container(_)) {
            return None;
        }
        let declared = rask_stdlib::mir_metadata::lookup(name)?;
        if !declared.takes_self {
            return None;
        }
        let stored = declared.extended_type_params.checked_sub(1)?;
        let (param_index, _) = declared.slot_params().find(|&(_, t)| t == stored)?;
        let value = final_args.get(param_index + 1)?;
        let ty = self.ctx.lookup_raw_type(args.get(param_index)?.expr.id)?.into_owned();
        let func = self.ctx.container_link_registration(&ty)?;
        Some((func, value.clone()))
    }

    /// `Enum.from_value(n)` on a fieldless enum → `Enum?`.
    ///
    /// E18: auto-generated for every fieldless enum, `none` when the number
    /// isn't a discriminant. The checker implements it and the interpreter runs
    /// it; native had no lowering, so a program using it type-checked, ran on
    /// one backend, and failed codegen on the other with "Function not found:
    /// Colour_from_value" (#795).
    ///
    /// A fieldless enum value *is* its discriminant, so the construction is:
    /// test `n` against each variant's tag, and on a hit store `n` into the
    /// option's payload. No per-variant construction needed.
    fn try_lower_enum_from_value(
        &mut self,
        call: &Expr,
        object: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        if method != "from_value" || args.len() != 1 {
            return Ok(None);
        }
        let Some(enum_name) = object.name() else {
            return Ok(None);
        };
        if self.holds_a_value(object) {
            return Ok(None);
        }
        // `E?`, as the checker typed the call.
        let call_ty = self.ctx.lookup_raw_type(call.id);
        let Some(rask_types::Type::Result { ok: enum_ty, .. }) = call_ty.as_deref() else {
            return Ok(None);
        };
        let Some((layout_id, layout)) = self.ctx.enum_of(enum_ty) else {
            return Ok(None);
        };
        if !layout.variants.iter().all(|v| v.fields.is_empty()) {
            return Ok(None);
        }
        let tags: Vec<u64> = layout.variants.iter().map(|v| v.tag).collect();
        let enum_ty = MirType::Enum(crate::types::EnumLayoutId {
            id: layout_id,
            byte_size: layout.size,
            align: layout.align,
        });
        let opt_ty = MirType::Option(Box::new(enum_ty));

        let (n_op, _) = self.lower_expr(&args[0].expr)?;

        let slot = self.fresh_aggregate(opt_ty.clone());
        let some_block = self.builder.create_block();
        let none_block = self.builder.create_block();
        let done_block = self.builder.create_block();

        // One case per discriminant. A switch rather than a chain of compares
        // so the cost doesn't grow with the enum — raido's Opcode has 42.
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: n_op.clone(),
            cases: tags.iter().map(|t| (*t, some_block)).collect(),
            default: none_block,
        }));

        self.builder.switch_to_block(some_block);
        self.store_wrapper_tag(slot, &opt_ty, rask_mono::runtime_abi::RASK_TAG_PRESENT);
        // A fieldless enum is its tag: `n`, at the tag's width.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: slot,
            offset: rask_layout::payload_offset_of(&opt_ty, self.ctx.target()) + layout.tag_offset,
            value: n_op,
            store_size: layout.tag_bytes(),
            field: None,
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: done_block,
        }));

        self.builder.switch_to_block(none_block);
        self.store_wrapper_tag(slot, &opt_ty, rask_mono::runtime_abi::RASK_TAG_ABSENT);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: done_block,
        }));

        self.builder.switch_to_block(done_block);
        Ok(Some((MirOperand::Local(slot), opt_ty)))
    }

    /// `a.mod(b)` — the Euclidean remainder (type.operators/AR3).
    ///
    /// `%` takes the dividend's sign (AR2), so `-1 % 10` is `-1` and every ring
    /// buffer and calendar calculation writes `((a % n) + n) % n` by hand. This
    /// is that expression with a name, and with each operand evaluated once —
    /// the hand-written form evaluates both twice, so `i.mod(next())` would
    /// call `next()` twice if this were a desugar.
    ///
    /// Lowered as `r = a % b` then a branch, rather than a new MIR operator:
    /// `Mod` and `Add` already exist and codegen already knows both widths and
    /// both signednesses for them.
    fn lower_int_mod(
        &mut self,
        lhs: &MirOperand,
        rhs: MirOperand,
        ty: &MirType,
    ) -> Result<TypedOperand, LoweringError> {
        let result = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Mod,
                left: lhs.clone(),
                right: rhs.clone(),
            },
        }));

        // An unsigned remainder is already in range, so `mod` and `%` coincide
        // and there is nothing to correct.
        if ty.is_unsigned() {
            return Ok((MirOperand::Local(result), ty.clone()));
        }

        // Signed: a negative remainder is one divisor away from the answer,
        // and which way depends on the divisor's sign — `r + b` for a positive
        // divisor, `r - b` for a negative one. Both land non-negative, which is
        // the mathematical definition the name promises: `(-1).mod(10)` and
        // `(-1).mod(-10)` are both 9.
        //
        // Two branches and no new MIR operator: `Mod`, `Lt`, `Add` and `Sub`
        // all exist and codegen already handles every width for them.
        let is_neg = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: is_neg,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(result),
                right: MirOperand::Constant(crate::operand::MirConst::Int(0)),
            },
        }));

        let fix_block = self.builder.create_block();
        let done_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(is_neg),
            then_block: fix_block,
            else_block: done_block,
        }));

        self.builder.switch_to_block(fix_block);
        let divisor_neg = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: divisor_neg,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: rhs.clone(),
                right: MirOperand::Constant(crate::operand::MirConst::Int(0)),
            },
        }));
        let sub_block = self.builder.create_block();
        let add_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(divisor_neg),
            then_block: sub_block,
            else_block: add_block,
        }));

        self.builder.switch_to_block(sub_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Sub,
                left: MirOperand::Local(result),
                right: rhs.clone(),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: done_block,
        }));

        self.builder.switch_to_block(add_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(result),
                right: rhs,
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: done_block,
        }));

        self.builder.switch_to_block(done_block);
        Ok((MirOperand::Local(result), ty.clone()))
    }

    /// `reflect.<method><T>()` → the constant it answers.
    ///
    /// Every reflect method is compile-time known once mono has picked `T`
    /// (std.reflect/R5), so there is nothing to call — the answer becomes a
    /// literal here. Only `reflect.fields()` was handled before, and only as the
    /// iterable of a `comptime for`; everywhere else the `reflect` name was left
    /// for ordinary local lookup to trip over, and the failure came out as
    /// "unresolved variable `reflect`" — a diagnosis pointing at name
    /// resolution, which was fine (#775).
    ///
    /// The answers come from `rask_check::reflect` so the interpreter folds the
    /// same ones. Where neither backend can answer — anything needing layout —
    /// it says so instead of picking a number.
    /// `call` is the call node: `reflect.name_of<T>()` and a bare
    /// `name_of<T>()` after `import reflect.name_of` are the same call on the
    /// `reflect` namespace to the checker, and both expand here (#2268).
    pub(super) fn try_lower_reflect_call(
        &mut self,
        call: rask_ast::NodeId,
        method: &str,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        use rask_check::reflect::{self, ReflectAnswer};

        if !self.ctx.module_function(call).is_some_and(|(module, _)| module == "reflect") {
            return Ok(None);
        }
        let types = self.ctx.call_types(call);
        let Some(ty) = types.first() else {
            return Err(LoweringError::InvalidConstruct(format!(
                "reflect.{method}() needs the type it's asking about: \
                 write `reflect.{method}<T>()`"
            )));
        };
        if let Some(r) = self.try_lower_reflect_table_query(method, &types, args)? {
            return Ok(Some(r));
        }
        // `fields` as the iterable of a `comptime for` is unrolled before
        // lowering and never reaches here. Reaching here means it was used as
        // an ordinary value — `let v = reflect.fields<T>()` — which the
        // declaration promises, so it builds the vector out of the same
        // constants (#997).
        if method == "fields" {
            return self.lower_reflect_fields_value(ty).map(Some);
        }

        let answer = reflect::answer(self.ctx.type_defs, method, ty);
        Ok(Some(match answer {
            ReflectAnswer::Bool(b) => (
                MirOperand::Constant(crate::operand::MirConst::Bool(b)),
                MirType::Bool,
            ),
            ReflectAnswer::Int(n) => (
                MirOperand::Constant(crate::operand::MirConst::Int(n as i64)),
                MirType::U64,
            ),
            ReflectAnswer::Str(s) => (
                MirOperand::Constant(crate::operand::MirConst::String(s)),
                MirType::Buffer,
            ),
            ReflectAnswer::Unsupported(why) => {
                return Err(LoweringError::InvalidConstruct(format!(
                    "reflect.{method}<{}>() can't be answered: {why}",
                    reflect::type_label(self.ctx.type_defs, ty).source()
                )));
            }
            ReflectAnswer::NoSuchMethod => {
                return Err(LoweringError::InvalidConstruct(format!(
                    "no reflect method `{method}` — see specs/stdlib/reflect.md \
                     for the surface"
                )));
            }
        }))
    }

    /// `.origin()` on a Result → formatted origin string.
    fn try_lower_origin(
        &mut self,
        call: rask_ast::NodeId,
        object: &Expr,
        method: &String,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // ER16: .origin() on Result — read origin fields and format as string.
        // A type with a method of its own by that name (`Point.origin()`)
        // means that method.
        if method == "origin" && args.is_empty() && !self.receiver_declares_method(call, "origin") {
            let (obj_op, obj_ty) = self.lower_expr(object)?;
            if matches!(obj_ty, MirType::Result { .. }) {
                let result_local = self.builder.alloc_temp(MirType::Buffer);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: crate::FunctionRef::runtime("rask_result_origin".to_string()).writing_string(),
                    args: vec![obj_op],
                }));
                return Ok(Some((MirOperand::Local(result_local), MirType::Buffer)));
            }
            // Non-Result: return "<no origin>"
            return Ok(Some((
                MirOperand::Constant(crate::operand::MirConst::String("<no origin>".to_string())),
                MirType::Buffer,
            )));
        }
        Ok(None)
    }

    /// `.discriminant()` on an enum value → tag via EnumTag.
    fn try_lower_discriminant(
        &mut self,
        object: &Expr,
        method: &String,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // E9: .discriminant() on enum values — extract tag via EnumTag
        if method == "discriminant" && args.is_empty() {
            let (obj_op, obj_ty) = self.lower_expr(object)?;
            if matches!(obj_ty, MirType::Enum(_)) {
                let result_local = self.builder.alloc_temp(MirType::U16);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::EnumTag { value: obj_op },
                }));
                return Ok(Some((MirOperand::Local(result_local), MirType::U16)));
            }
        }
        Ok(None)
    }

    /// `io.IoError` as a method receiver, when `method` names one of its
    /// variants — the enum's own name, or `None` if this isn't that shape.
    ///
    /// The resolver bound the head to a module and the whole to the enum, so
    /// `Level.Low.label()`, a method on the *value* `Level.Low` (#400), and a
    /// local that happens to be called `io` never get here.
    fn module_qualified_enum_receiver(&self, object: &Expr, method: &str) -> Option<String> {
        let ExprKind::Field { object: head, field: type_name, .. } = &object.kind else { return None };
        if !self.ctx.names_a_module(head.id) {
            return None;
        }
        let mut variants = self.ctx.enum_variants_at(object.id)?;
        (variants.any(|v| v == method) || rask_ast::decl::GENERATED_ENUM_STATICS.contains(&method))
            .then(|| type_name.clone())
    }

    /// Byte size of what `expr`'s pointer points at — `*u8` → 1, `*i64` → 8.
    /// The size the pointee has in memory, struct or not. Only scalars used to
    /// answer, so `p.add(1)` on a `*Point` stepped one word instead of one
    /// `Point`. `*void` has no size and answers `None`.
    fn pointee_size(&self, expr: &Expr) -> Option<i64> {
        match &*self.ctx.lookup_raw_type(expr.id)? {
            rask_types::Type::RawPtr(inner) => {
                Some(rask_layout::size_of(&self.ctx.type_to_mir(inner), self.ctx.target()) as i64).filter(|n| *n > 0)
            }
            _ => None,
        }
    }

    /// The pointee's type, whatever it is.
    fn pointee_ty(&self, expr: &Expr) -> Option<MirType> {
        match &*self.ctx.lookup_raw_type(expr.id)? {
            rask_types::Type::RawPtr(inner) => Some(self.ctx.type_to_mir(inner)),
            _ => None,
        }
    }

    /// The pointer in a local of its own, typed as a raw pointer so the view
    /// check sees a store through it as a write through a pointer (PT4).
    fn pointer_local(&mut self, ptr: &MirOperand) -> LocalId {
        match ptr {
            MirOperand::Local(id) => *id,
            other => {
                let tmp = self.builder.alloc_temp(MirType::RawPtr);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: tmp,
                    rvalue: MirRValue::Use(other.clone()),
                }));
                tmp
            }
        }
    }

    /// Does the pointee of `expr`'s pointer hold something a store over it
    /// would lose: a `string`, a `Vec`, a resource? A type parameter does,
    /// since one of its instances is a `Vec`. Unknown answers no.
    fn pointee_holds_something(&self, expr: &Expr) -> bool {
        match self.ctx.lookup_raw_type(expr.id).as_deref() {
            Some(rask_types::Type::RawPtr(inner)) => {
                self.ctx.type_defs.holds_nothing(inner, &|n| self.ctx.is_own_type_param(n)) == Some(false)
            }
            _ => false,
        }
    }

    /// The pointee's own type, for a pointer to something that lives at an
    /// address (a struct, an enum, a tuple, an array).
    /// `&p.f` (or `&p.f.g`) where `p` is a raw pointer: the pointer plus the
    /// field's offset. Lowered as a value, `p.f` is a copy of the field, and a
    /// pointer to the copy made `let f = &p.items; f.replace(v)` hand back the
    /// live buffer as the old value and free it under the struct.
    fn pointee_field_address(&mut self, place: &Expr) -> Result<Option<MirOperand>, LoweringError> {
        let mut fields = Vec::new();
        let mut root = place;
        while let ExprKind::Field { object, field, .. } = &root.kind {
            fields.push(field.clone());
            root = object;
        }
        let Some(mut ty) = self.aggregate_pointee(root) else { return Ok(None) };
        if fields.is_empty() {
            return Ok(None);
        }
        let mut offset = 0u32;
        for field in fields.iter().rev() {
            let Some((foff, fty, _)) = self.field_offset_ty_size(&ty, field) else { return Ok(None) };
            offset += foff;
            ty = fty;
        }
        let (base, _) = self.lower_expr(root)?;
        let addr = self.builder.alloc_temp(MirType::RawPtr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: addr,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: base,
                right: MirOperand::Constant(MirConst::Int(offset as i64)),
            },
        }));
        Ok(Some(MirOperand::Local(addr)))
    }

    fn aggregate_pointee(&self, expr: &Expr) -> Option<MirType> {
        match &*self.ctx.lookup_raw_type(expr.id)? {
            rask_types::Type::RawPtr(inner) => {
                Some(self.ctx.type_to_mir(inner)).filter(|t| t.passed_by_address())
            }
            _ => None,
        }
    }

    /// Is `expr` a place reached through a raw pointer: `(*p).x`, `p.x`,
    /// `p[i]`, or a field of one of those? Read off the checker's types, so it
    /// emits nothing and can guard the lowering below.
    /// A place whose chain of derefs, fields and indexes passes through a
    /// raw pointer somewhere, not only at its head.
    fn reaches_pointer(&self, expr: &Expr) -> bool {
        let mut e = expr;
        loop {
            if self.through_pointer(e) {
                return true;
            }
            e = match &e.kind {
                ExprKind::Unary { op: UnaryOp::Deref, operand } => operand,
                ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => object,
                _ => return false,
            };
        }
    }

    pub(crate) fn through_pointer(&self, expr: &Expr) -> bool {
        let raw = |e: &Expr| matches!(self.ctx.lookup_raw_type(e.id).as_deref(), Some(rask_types::Type::RawPtr(_)));
        match &expr.kind {
            ExprKind::Unary { op: UnaryOp::Deref, operand } => raw(operand),
            ExprKind::Index { object, .. } => raw(object),
            ExprKind::Field { object, .. } => raw(object) || self.through_pointer(object),
            _ => Self::unsafe_operand(expr).is_some_and(|e| self.through_pointer(e)),
        }
    }

    /// `unsafe e`: the one expression an `unsafe` block is. It names the
    /// place `e` does, so `(unsafe *p).x = v` writes through `p`.
    pub(crate) fn unsafe_operand(expr: &Expr) -> Option<&Expr> {
        let ExprKind::Unsafe { body } = &expr.kind else { return None };
        match body.as_slice() {
            [rask_ast::stmt::Stmt { kind: rask_ast::stmt::StmtKind::Expr(e), .. }] => Some(e),
            _ => None,
        }
    }

    /// The address of a place `through_pointer` accepts, and the place's type.
    ///
    /// `p.x` is `(*p).x`, C's `p->x`: the field sits at its offset from the
    /// pointer. `p[i]` is `*p.add(i)`, `i` elements of the pointee's size on.
    /// Each step is a new pointer into the block the first one points into,
    /// so the debug bounds check (mem.unsafe/PT7) sees the address accessed.
    ///
    /// The caller checks the address it accesses. That catches a null `p`
    /// only while the address is `p` itself: `p.b` on a null `*Two` reads
    /// address 8, which isn't null. So the pointer a step moves away from is
    /// checked for null here, once, when the first step does (`write` picks
    /// the message).
    pub(crate) fn pointer_place_address(&mut self, expr: &Expr, write: bool) -> Result<(MirOperand, MirType), LoweringError> {
        let (addr, ty, _) = self.pointer_place_steps(expr, write)?;
        Ok((addr, ty))
    }

    /// `pointer_place_address`, and whether the address is already some
    /// steps on from a checked pointer.
    fn pointer_place_steps(&mut self, expr: &Expr, write: bool) -> Result<(MirOperand, MirType, bool), LoweringError> {
        use crate::operand::BinOp as Op;
        let pointee = |this: &Self, e: &Expr| match this.ctx.lookup_raw_type(e.id).as_deref() {
            Some(rask_types::Type::RawPtr(inner)) => Some(this.ctx.type_to_mir(inner)),
            _ => None,
        };
        let offset = |this: &mut Self, base: MirOperand, moved: bool, by: MirOperand| {
            if !moved {
                this.emit_null_check(&base, write);
            }
            let dst = this.builder.alloc_temp(MirType::Ptr);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::BinaryOp { op: Op::Add, left: base.clone(), right: by },
            }));
            this.carry_ptr_block(&base, dst);
            MirOperand::Local(dst)
        };
        match &expr.kind {
            ExprKind::Unary { op: UnaryOp::Deref, operand } => {
                let ty = pointee(self, operand).ok_or_else(|| LoweringError::InvalidConstruct(
                    "`*p` on something the checker didn't type as a pointer".to_string(),
                ))?;
                let (p, _) = self.lower_expr(operand)?;
                Ok((p, ty, false))
            }
            ExprKind::Index { object, index } => {
                let ty = pointee(self, object).ok_or_else(|| LoweringError::InvalidConstruct(
                    "`p[i]` on something the checker didn't type as a pointer".to_string(),
                ))?;
                let (p, _) = self.lower_expr(object)?;
                let (i, _) = self.lower_expr(index)?;
                let bytes = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: bytes,
                    rvalue: MirRValue::BinaryOp {
                        op: Op::Mul,
                        left: i,
                        right: MirOperand::Constant(MirConst::Int(rask_layout::size_of(&ty, self.ctx.target()) as i64)),
                    },
                }));
                Ok((offset(self, p, false, MirOperand::Local(bytes)), ty, true))
            }
            ExprKind::Field { object, field, .. } => {
                let (base, base_ty, moved) = match pointee(self, object) {
                    Some(ty) => (self.lower_expr(object)?.0, ty, false),
                    None => self.pointer_place_steps(object, write)?,
                };
                let (foff, fty, _) = self.field_offset_ty_size(&base_ty, field).ok_or_else(|| {
                    LoweringError::InvalidConstruct(format!("no layout for `.{}` through a pointer", field))
                })?;
                if foff == 0 {
                    return Ok((base, fty, moved));
                }
                Ok((offset(self, base, moved, MirOperand::Constant(MirConst::Int(foff as i64))), fty, true))
            }
            _ => match Self::unsafe_operand(expr) {
                Some(e) => self.pointer_place_steps(e, write),
                None => Err(LoweringError::InvalidConstruct("not a place through a pointer".to_string())),
            },
        }
    }

    /// Read a place through a pointer. An aggregate is used where it lies,
    /// the way `*p` on one is; anything else is loaded at its own width.
    fn read_pointer_place(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let (addr, ty) = self.pointer_place_address(expr, false)?;
        if ty.passed_by_address() {
            self.emit_pointer_check(&addr, false, rask_layout::size_of(&ty, self.ctx.target()) as i64);
            return Ok((self.copy_aggregate_at(addr, &ty), ty));
        }
        Ok(self.emit_pointee_load(addr, ty))
    }

    /// A temporary holding a copy of the aggregate at `addr`.
    fn copy_aggregate_at(&mut self, addr: MirOperand, ty: &MirType) -> MirOperand {
        let dst = self.builder.alloc_temp(ty.clone());
        let rvalue = self.aggregate_at(addr, ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue }));
        MirOperand::Local(dst)
    }

    /// The aggregate of type `ty` lying at `addr`, for an assignment to copy.
    ///
    /// `dst = addr` says that for a struct, but into an optional it says
    /// "wrap this word": a plain value assigned to a `T?` is a present one,
    /// and `assign_shapes` writes it as `Some(addr)`. Reading `p.n` on an
    /// `n: i64?` came back present with the address as its payload, and
    /// `take p.s` handed back an empty string (#2432); so did `p.read()`. A
    /// field read at offset zero is the copy-from-here form an optional
    /// destination keeps.
    pub(crate) fn aggregate_at(&self, addr: MirOperand, ty: &MirType) -> MirRValue {
        match ty {
            MirType::Option(_) => MirRValue::Field {
                base: addr,
                field_index: 0,
                byte_offset: Some(0),
                access: FieldAccess::InPlace(rask_layout::size_of(ty, self.ctx.target())),
            },
            _ => MirRValue::Use(addr),
        }
    }

    /// The pointee's own type, for a pointer to a number, a bool or a char.
    fn scalar_pointee(&self, expr: &Expr) -> Option<MirType> {
        use rask_types::Type as T;
        match &*self.ctx.lookup_raw_type(expr.id)? {
            T::RawPtr(inner) => Some(match inner.as_ref() {
                T::Bool => MirType::Bool,
                T::U8 => MirType::U8,
                T::I8 => MirType::I8,
                T::U16 => MirType::U16,
                T::I16 => MirType::I16,
                T::U32 => MirType::U32,
                T::I32 => MirType::I32,
                T::U64 => MirType::U64,
                T::I64 => MirType::I64,
                T::Usize => MirType::usize_ty(self.ctx.target()),
                T::Isize => MirType::isize_ty(self.ctx.target()),
                T::F32 => MirType::F32,
                T::F64 => MirType::F64,
                T::Char => MirType::Char,
                _ => return None,
            }),
            _ => None,
        }
    }

    /// Load a scalar through a raw pointer at its own width and signedness.
    ///
    /// This went through `rask_ptr_read`, which copies the bytes into a zeroed
    /// word, and the result was labelled `i64` whatever the pointee. So every
    /// signed narrow read came back zero-extended: `*p` on an `*i16` holding -2
    /// was 65534, and so was anything computed from it.
    fn emit_pointee_load(&mut self, ptr: MirOperand, want: MirType) -> TypedOperand {
        self.emit_pointer_check(&ptr, false, rask_layout::size_of(&want, self.ctx.target()) as i64);
        let value = self.builder.alloc_temp(want.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: value,
            rvalue: MirRValue::Deref(ptr),
        }));
        (MirOperand::Local(value), want)
    }

    /// The parameter modes of the function value `expr` is, from the
    /// checker's type for it.
    pub(super) fn param_modes_of(&self, expr: &Expr) -> Vec<rask_ast::ty::ParamMode> {
        match self.ctx.lookup_raw_type(expr.id).as_deref() {
            Some(rask_types::Type::Fn { params, .. }) => params.iter().map(|p| p.mode).collect(),
            _ => Vec::new(),
        }
    }

    /// A null check before going through a raw pointer, unless the function
    /// is `@unchecked_unsafe`. `ptr_check(p, always, write)`: codegen emits it
    /// in a debug build, and in every build when `always` (`@checked_unsafe`).
    ///
    /// When lowering knows the pointer's block (`PtrBlock`), the call also
    /// carries `access` bytes, the block's kind, its root and an array's size,
    /// and the check covers bounds too (PT7).
    pub(crate) fn emit_pointer_check(&mut self, ptr: &MirOperand, write: bool, access: i64) {
        let always = match self.pointer_checks {
            super::PointerChecks::Never => return,
            super::PointerChecks::Always => true,
            super::PointerChecks::DebugOnly => false,
        };
        let mut args = vec![
            ptr.clone(),
            MirOperand::Constant(MirConst::Bool(always)),
            MirOperand::Constant(MirConst::Bool(write)),
        ];
        let block = match ptr {
            MirOperand::Local(id) => self.ptr_blocks.get(id).copied(),
            _ => None,
        };
        if let Some(block) = block {
            let (kind, root, bytes) = match block {
                super::PtrBlock::Vec { root } => (1, root, 0),
                super::PtrBlock::Str { root } => (2, root, 0),
                super::PtrBlock::Array { root, bytes } => (3, root, bytes),
            };
            args.extend([
                MirOperand::Constant(MirConst::Int(access)),
                MirOperand::Constant(MirConst::Int(kind)),
                MirOperand::Local(root),
                MirOperand::Constant(MirConst::Int(bytes)),
            ]);
        }
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::probing("ptr_check"),
            args,
        }));
    }

    /// The null half of `emit_pointer_check`, for a pointer a place steps
    /// away from: it isn't the address accessed, so it gets no bounds check.
    fn emit_null_check(&mut self, ptr: &MirOperand, write: bool) {
        let always = match self.pointer_checks {
            super::PointerChecks::Never => return,
            super::PointerChecks::Always => true,
            super::PointerChecks::DebugOnly => false,
        };
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::probing("ptr_check"),
            args: vec![
                ptr.clone(),
                MirOperand::Constant(MirConst::Bool(always)),
                MirOperand::Constant(MirConst::Bool(write)),
            ],
        }));
    }

    /// `xs.as_ptr()` on a local `Vec`, `string` or array: the pointer it made
    /// points into `xs`'s storage (PT7). Only a binding counts, because only a
    /// binding can be read again at the access.
    fn note_ptr_block(&mut self, object: &Expr, method: &str, made: &MirOperand) {
        if !matches!(method, "as_ptr" | "as_mut_ptr") {
            return;
        }
        let (ExprKind::Ident(name), MirOperand::Local(ptr)) = (&object.kind, made) else {
            return;
        };
        let Some((root, root_ty)) = self.locals.get(name).cloned() else { return };
        let block = match (self.ctx.lookup_raw_type(object.id).as_deref(), &root_ty) {
            (Some(rask_types::Type::String), MirType::Buffer) => super::PtrBlock::Str { root },
            (Some(_), MirType::Container(crate::ContainerKind::Vec)) => super::PtrBlock::Vec { root },
            (Some(rask_types::Type::Array { .. }), MirType::Array { .. }) => {
                super::PtrBlock::Array { root, bytes: rask_layout::size_of(&root_ty, self.ctx.target()) as i64 }
            }
            _ => return,
        };
        self.ptr_blocks.insert(*ptr, block);
    }

    /// `p.add(n)` and friends point into the block `p` does.
    pub(crate) fn carry_ptr_block(&mut self, from: &MirOperand, to: crate::LocalId) {
        if let MirOperand::Local(id) = from {
            if let Some(block) = self.ptr_blocks.get(id).copied() {
                self.ptr_blocks.insert(to, block);
            }
        }
    }

    /// HP5 on the lowering side: a `Heap<T>` standing where a `T` is expected.
    ///
    /// An aggregate payload lives at an address anyway, so the block's address
    /// *is* the value and this is a relabel. A payload that fits its slot has
    /// to come out of the block, at its own width. `*b` is the same operation
    /// written down; this is the one the transparency rule performs for you —
    /// `match rest` on a `Cons(i64, Heap<List>)` tail, say.
    ///
    /// Every layer comes off, as the checker sees through every layer: a
    /// `Heap<Heap<Bag>>` matched with `Bag(items, n)` reads the inner box's
    /// pointer out of the outer block, then the `Bag` behind it.
    pub(crate) fn peel_heap_value(&mut self, op: MirOperand, ty: MirType) -> (MirOperand, MirType) {
        let MirType::Heap(payload) = ty else { return (op, ty) };
        let payload = *payload;
        if payload.passed_by_address() {
            return (op, payload);
        }
        let local = self.builder.alloc_temp(payload.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: local,
            rvalue: MirRValue::Deref(op),
        }));
        self.peel_heap_value(MirOperand::Local(local), payload)
    }

    /// The value a pattern is tested against: `lower_expr`, then every `Heap`
    /// layer off, as `match` does. `if h is Tree.Leaf(xs)` on a `Heap<Tree>`
    /// read the box's address as the enum and found no payload type.
    ///
    /// A box's payload named in place (`match *h`, `if *w.h is …`) is read
    /// as a view, as `let s = *h` reads it: what the pattern binds stays in
    /// the block, so writing or dropping the box while a binding lives is
    /// refused. Read plainly, the bindings viewed nothing and `*h = …` in an
    /// arm freed what they still read.
    pub(crate) fn lower_scrutinee(&mut self, expr: &Expr) -> Result<TypedOperand, LoweringError> {
        let (op, ty) = if self.heap_deref_operand(expr).is_some() {
            self.lower_payload_view(expr)?
        } else {
            self.lower_expr(expr)?
        };
        // `if make_holder(1) is Holder.Empty`: a resource nobody named owes
        // a consume, which the test only pays on a path that binds and
        // consumes its payload (#2709).
        self.note_unnamed_linear(expr, &op);
        Ok(self.peel_heap_value(op, ty))
    }

    fn heap_payload_ty(&self, operand: &Expr, operand_ty: &MirType) -> MirType {
        let from_checker = self
            .ctx
            .lookup_raw_type(operand.id)
            .filter(|t| !t.has_unsolved_var())
            .map(|t| self.ctx.type_to_mir(&t));
        match from_checker {
            Some(t) if t != MirType::Ptr => t,
            _ => operand_ty.clone(),
        }
    }

    /// Raw-pointer methods (`.read()`, `.init()`, `.replace()`, `.add()`, `.cast()`, ...)
    /// dispatched to their `rask_ptr_*` C functions. Skips smart-pointer types.
    fn try_lower_raw_ptr_method(
        &mut self,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // Raw-pointer methods dispatch straight to the `rask_ptr_*` C functions,
        // so the receiver has to actually be a `*T` — which only the checker
        // knows. `MirType::Ptr` is every value reached by address: a Pool, a
        // Rack, a Shared, a Channel, a box. The test used to be "Ptr, and not
        // one of these five smart-pointer names", so every by-address type
        // nobody had thought to list took the raw-pointer path — `pool.read(h,
        // f)` became `RawPtr_read(pool, h, f, 8)` and Cranelift rejected a
        // 4-argument call against a 2-argument signature. Asking the checker
        // instead of keeping a list is the same move #725 argues for; the list
        // could only ever be wrong in one direction.
        //
        // When the checker has nothing for the receiver, this isn't a raw
        // pointer call. A `*T` is written in an `unsafe` block from a cast or
        // an `as_ptr()`, both of which the checker types.
        let is_raw_ptr = matches!(
            self.ctx.lookup_raw_type(object.id).as_deref(),
            Some(rask_types::Type::RawPtr(_))
        );
        if matches!(obj_ty, MirType::Ptr | MirType::RawPtr) && is_raw_ptr {
            let entry = rask_stdlib::ptr_methods::lookup(method.as_str());
            if method == "cast" {
                // Cast is a no-op at runtime — pointer value unchanged
                return Ok(Some((obj_op.clone(), MirType::RawPtr)));
            }

            // `p.read()` on a float goes through the same typed load `*p`
            // does — the C helpers move an `int64_t`, which is the wrong
            // register class for a float (#1091).
            //
            // Every other pointee goes the same way, for the same reason: the C
            // helpers move one `int64_t`, so a `*Point` read gave back its first
            // word. `p.read()` is `*p`: an aggregate copied out of where it
            // lies, anything else loaded at its own type. Relabelling the
            // pointer instead left a `*string` read typed as a pointer, so
            // `println` printed the address and `push` stored the string
            // without counting the new reference (#2617, #2610).
            if method == "read" && args.is_empty() {
                if let Some(want) = self.scalar_pointee(object) {
                    return Ok(Some(self.emit_pointee_load(obj_op.clone(), want)));
                }
                if let Some(want) = self.aggregate_pointee(object) {
                    self.emit_pointer_check(obj_op, false, rask_layout::size_of(&want, self.ctx.target()) as i64);
                    // The checker lets only a type that copies be read
                    // (E1028), so this is a copy: it takes references of its
                    // own to the strings it holds, and owns them from here.
                    let copy = self.copy_aggregate_at(obj_op.clone(), &want);
                    if let MirOperand::Local(local) = copy {
                        self.builder.note_own_copy(local);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::RcIncContents { local, for_hand_off: false }));
                    }
                    return Ok(Some((copy, want)));
                }
                if let Some(want) = self.pointee_ty(object).filter(|t| *t != MirType::Void) {
                    return Ok(Some(self.emit_pointee_load(obj_op.clone(), want)));
                }
            }
            // `p.init(v)`: the runtime copies `v`'s bytes to the pointer,
            // whatever their type, and drops nothing that was there. `v` goes
            // in by address, so a float, a struct and a present optional
            // (`po.init(5)` on a `*i64?`) all arrive whole. When `T` holds
            // something, the call says so, and the pointer view refuses it on
            // a pointer it can trace to a live value (mem.unsafe/PT8).
            if method == "init" && args.len() == 1 {
                let want = self
                    .scalar_pointee(object)
                    .or_else(|| self.pointee_ty(object))
                    .ok_or_else(|| LoweringError::InvalidConstruct("`init` on a pointer with no known pointee".to_string()))?;
                let fills = self.pointee_holds_something(object);
                let (val, val_ty) = self.lower_expr(&args[0].expr)?;
                let (val, _) = self.coerce_arg(val, val_ty, &want, false);
                let val = self.as_slot_value(val, &want);
                let addr = self.pointer_local(obj_op);
                let size = rask_layout::size_of(&want, self.ctx.target()) as i64;
                self.emit_pointer_check(&MirOperand::Local(addr), true, size);
                let mut func = FunctionRef::keeping("rask_ptr_init", &[1])
                    .written_as("init")
                    .writing_pointee()
                    .with_abi(crate::runtime_ops::BOX_SET);
                if fills {
                    func = func.filling_pointee();
                }
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func,
                    args: vec![MirOperand::Local(addr), val, MirOperand::Constant(MirConst::Int(size))],
                }));
                return Ok(Some((MirOperand::Constant(MirConst::Int(0)), MirType::Void)));
            }
            // `p.replace(v)`: the runtime copies the old value into the
            // result's slot, then `v` over it. A call, so the result is a
            // value of the caller's own and drops like one; a load through
            // the pointer would be a view of someone else's bytes.
            if method == "replace" && args.len() == 1 {
                let want = self
                    .scalar_pointee(object)
                    .or_else(|| self.pointee_ty(object))
                    .ok_or_else(|| LoweringError::InvalidConstruct("`replace` on a pointer with no known pointee".to_string()))?;
                let (val, val_ty) = self.lower_expr(&args[0].expr)?;
                let (val, _) = self.coerce_arg(val, val_ty, &want, false);
                let val = self.as_slot_value(val, &want);
                let addr = self.pointer_local(obj_op);
                let size = rask_layout::size_of(&want, self.ctx.target()) as i64;
                self.emit_pointer_check(&MirOperand::Local(addr), true, size);
                let old = self.builder.alloc_temp(want.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(old),
                    func: FunctionRef::keeping("rask_ptr_replace", &[1])
                        .written_as("replace")
                        .writing_pointee()
                        .with_abi(crate::runtime_ops::BOX_REPLACE),
                    args: vec![MirOperand::Local(addr), val, MirOperand::Constant(MirConst::Int(size))],
                }));
                return Ok(Some((MirOperand::Local(old), want)));
            }
            let ptr_method = entry
                .and_then(|e| e.c_symbol)
                .map(str::to_string);
            if let Some(func_name) = ptr_method {
                let elem_size = self.pointee_size(object).unwrap_or(8);
                if method == "read" {
                    self.emit_pointer_check(obj_op, false, elem_size);
                }

                let mut all_args = vec![obj_op.clone()];
                for arg in args {
                    let (op, _) = self.lower_expr(&arg.expr)?;
                    all_args.push(op);
                }
                // read/write/add/sub/offset step by whole elements, so the
                // runtime needs the pointee's size.
                if entry.map(|e| e.scales_by_elem).unwrap_or(false) {
                    all_args.push(MirOperand::Constant(crate::operand::MirConst::Int(elem_size)));
                }
                let ret_ty = match entry.map(|e| e.sig) {
                    Some(rask_stdlib::PtrSig::Arith) => MirType::RawPtr,
                    Some(rask_stdlib::PtrSig::Predicate)
                    | Some(rask_stdlib::PtrSig::PredicateInt)
                    | Some(rask_stdlib::PtrSig::Comparison) => MirType::Bool,
                    _ => MirType::I64,
                };
                let result_local = self.builder.alloc_temp(ret_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: FunctionRef::reading(func_name),
                    args: all_args,
                }));
                if ret_ty == MirType::RawPtr {
                    self.carry_ptr_block(obj_op, result_local);
                }
                return Ok(Some((MirOperand::Local(result_local), ret_ty)));
            }
        }
        Ok(None)
    }

    /// `x == none` / `x != none` → option-tag comparison.
    fn try_lower_option_none_cmp(
        &mut self,
        object: &Expr,
        method: &String,
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // `x == none` / `x != none`: desugared to x.eq(none) / !(x.eq(none)).
        // Lower as a tag comparison — emit the option tag and compare to 1 (None).
        let is_option_none_cmp = (method == "eq" || method == "ne")
            && args.len() == 1
            && matches!(args[0].expr.kind, ExprKind::None)
            && self.ctx.lookup_raw_type(object.id)
                .map_or(false, |ty| ty.is_option());
        if is_option_none_cmp {
            let (obj_op, _) = self.lower_expr(object)?;
            let niche = self.option_operand_niche(object, &obj_op);
            let tag_local = self.emit_option_tag(&obj_op, niche);
            let result = self.builder.alloc_temp(MirType::Bool);
            // tag == 1 means None; tag == 0 means Some.
            // eq(none) → true when None (tag == 1)
            // ne(none) → true when Some (tag == 0), i.e. tag != 1
            let cmp_op = if method == "eq" {
                crate::operand::BinOp::Eq
            } else {
                crate::operand::BinOp::Ne
            };
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result,
                rvalue: MirRValue::BinaryOp {
                    op: cmp_op,
                    left: MirOperand::Local(tag_local),
                    right: MirOperand::Constant(MirConst::Int(1)),
                },
            }));
            return Ok(Some((MirOperand::Local(result), MirType::Bool)));
        }
        Ok(None)
    }

    /// Desugared operator methods (`a + b` -> `a.add(b)`, `-a` -> `a.neg()`).
    /// Emits a native BinaryOp/UnaryOp unless the receiver needs a runtime
    /// call (strings) or has a user operator overload.
    fn try_lower_operator_method(
        &mut self,
        call: rask_ast::NodeId,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // OR1: a pair the checker resolved to a conformance is a call, whatever
        // the operands look like here. `2.0 * meters` has an `f64` receiver and
        // is not a float multiply; only the right operand says so, and only the
        // checker looked at it.
        //
        // Unless the conformance has no body: `instant - instant` is a
        // conformance the stdlib *declares* — it's where the pair's result type
        // is written down — and a machine subtraction on two nanosecond counts
        // is what it means. There's no function to call, so the lowering below
        // is the answer.
        // `a == b` on a wrapper at an instance runs the function the checker
        // wrote for it (`lower_wrapper_method`): a `(Vec<i64>, i64)` compared
        // as bytes compared the vectors' addresses.
        if matches!(self.ctx.call_targets.get(&call).as_deref(), Some(rask_check::Callee::Free(_))) {
            return Ok(None);
        }
        // OR12: `@builtin` is the conformance saying the arithmetic is the
        // compiler's — `instant - instant` is a machine subtraction on two
        // nanosecond counts. Everything else is a call, and the checker
        // already decided which.
        let builtin = match self.ctx.operator_targets.get(&call) {
            Some(target) if !target.builtin => return Ok(None),
            Some(_) => true,
            None => false,
        };
        // On a `@runtime_scalar` type (`Duration`, `Instant`) the builtin pair
        // is the scalar's wrapping instruction: time.md says nanosecond
        // arithmetic wraps rather than traps.
        let wraps = builtin && match self.ctx.lookup_raw_type(object.id).as_deref() {
            Some(rask_types::Type::Named(id)) => self.ctx.type_defs.get(*id).is_some_and(|d| d.runtime_scalar().is_some()),
            _ => false,
        };
        // `a + b` desugars to `a.add(b)`, so a method call here may be either.
        // Whether it is the machine instruction is a question about the
        // receiver's type: if that type declares a method of this name with a
        // body, the call is that method, however it was written. `bag.add(v)`
        // on a `Bag<Vec<i64>>` used to lower as a pointer add that nothing
        // read, so the push inside never happened; `a < b` on a `Tag` with its
        // own `lt` calls it (#400). A derived `eq`/`lt` has no body, and
        // reaches codegen's structural comparison as a BinaryOp, whether
        // written `a == b` or `a.eq(b)` (#399/#463).
        //
        // The receiver comes from the checker's record of the call, the method
        // from the type table. This replaces guessing from the function table,
        // which looked for `{Type}_{method}` under the receiver's names and
        // missed whenever the layout's name and mono's mangling disagreed:
        // `Bag$Vec$i64_add` against the registered `Bag_add$Vec$i64` (#838,
        // #445 were earlier shapes of the same miss). Calls that resolved to an
        // `implements` conformance already returned above.
        //
        // The receiver's checked type answers the rest. A number, `bool` or
        // `char` has the machine instruction; a string or a raw pointer (`p.add(n)`
        // is pointer arithmetic, not `+`) is a runtime call.
        // Anything else is a call when its type declares the method or it is an
        // `any I` (`adder.add(mutate n)` lowered as `+` vanished, #1676), and
        // otherwise the structural comparison a derived `eq`/`lt` stands for.
        if let MirType::SimdVector { elem, lanes } = obj_ty {
            return self.lower_lane_operator(method, args, obj_op, elem, *lanes);
        }
        if let ([arg], Some(bin)) = (args, operator_method_to_binop(method)) {
            if matches!(self.ctx.lookup_raw_type(arg.expr.id).as_deref(), Some(rask_types::Type::SimdVector { .. })) {
                return self.lower_scalar_lane_operator(bin, obj_op, &arg.expr).map(Some);
            }
        }
        // A builtin operator is the instruction whatever the receiver declares.
        // The checker records its `@builtin` stub as the declaration the call
        // resolved to, so asking whether the type declares the method answers
        // yes, and `d1 + d2` on two `Duration`s became a call to
        // `Duration_add$Duration`, a function nothing emits (#3074).
        let skip_binop = !builtin && {
            use rask_types::Type;
            match self.ctx.lookup_raw_type(object.id).as_deref() {
                Some(
                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                    | Type::F32 | Type::F64 | Type::Bool | Type::Char,
                ) => false,
                Some(Type::String | Type::Bytes | Type::RawPtr(_)) => true,
                _ => {
                    matches!(obj_ty, MirType::Buffer | MirType::InterfaceObject { .. })
                        || self.receiver_declares_method(call, method)
                }
            }
        };

        // std.bits B1 on an integer receiver. These aren't operator methods —
        // they're named calls — but they lower the same way, to a single
        // machine instruction on the receiver's own width, so they belong here
        // rather than in the `{Type}_{method}` dispatch chain (which had no
        // `i64_count_ones` to find, #397).
        // `x.hash()` on any of the scalar Hashable types (HA1). Not an operator
        // method, but like the bit methods it's a single call on the receiver's own
        // width rather than a `{Type}_{method}` body, and there was no `u64_hash`
        // for the dispatch chain to find (#813).
        if method == "hash" && args.is_empty() {
            if let Some(handled) = self.lower_scalar_hash(&obj_op, obj_ty) {
                return Ok(Some(handled));
            }
            // A link hashes as its pointer, the way a map keyed on links does.
            if matches!(obj_ty, MirType::Link(_)) {
                let out = self.builder.alloc_temp(MirType::U64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(out),
                    func: FunctionRef::reading("rask_link_hash"),
                    args: vec![obj_op.clone()],
                }));
                return Ok(Some((MirOperand::Local(out), MirType::U64)));
            }
        }

        if matches!(obj_ty, MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
                          | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
                          | MirType::I128 | MirType::U128)
        {
            if let Some(handled) = self.lower_int_bit_method(method, args, &obj_op, obj_ty)? {
                return Ok(Some(handled));
            }
            if method == "mod" && args.len() == 1 {
                let (rhs, _) = self.lower_expr(&args[0].expr)?;
                return Ok(Some(self.lower_int_mod(&obj_op, rhs, obj_ty)?));
            }
        }

        // Detect binary operator methods (desugared from a + b → a.add(b))
        // Skip for SIMD types and raw pointers — they use method dispatch.
        if !skip_binop {
        if let Some(mir_binop) = operator_method_to_binop(method) {
            use crate::operand::BinOp;
            let mir_binop = match mir_binop {
                BinOp::Add if wraps => BinOp::WrappingAdd,
                BinOp::Sub if wraps => BinOp::WrappingSub,
                BinOp::Mul if wraps => BinOp::WrappingMul,
                op => op,
            };
            if args.len() == 1 {
                let (rhs, rhs_ty) = self.lower_expr(&args[0].expr)?;
                // `a == v` is `a.eq(v)` after desugaring, so the optional/bare
                // mismatch arrives here rather than at the `Binary` arm (#834).
                let (lhs, rhs) = if matches!(mir_binop, crate::operand::BinOp::Eq | crate::operand::BinOp::Ne) {
                    match self.align_optional_compare(mir_binop, obj_op.clone(), obj_ty, rhs, &rhs_ty) {
                        super::OptionalCompare::Operands(l, r) => (l, r),
                        super::OptionalCompare::Answered(v) => return Ok(Some((v, MirType::Bool))),
                    }
                } else {
                    (obj_op.clone(), rhs)
                };
                let (lhs, rhs, obj_ty) = self.widen_int_operands(&mir_binop, lhs, obj_ty, rhs, &rhs_ty);
                let obj_ty = &obj_ty;
                let result_ty = binop_result_type(&mir_binop, obj_ty);
                let result_local = self.builder.alloc_temp(result_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::BinaryOp {
                        op: mir_binop,
                        left: lhs,
                        right: rhs,
                    },
                }));
                return Ok(Some((MirOperand::Local(result_local), result_ty)));
            }
        }

        // Detect unary operator methods (desugared from -a → a.neg())
        if let Some(mir_unop) = operator_method_to_unaryop(method) {
            if args.is_empty() {
                let result_local = self.builder.alloc_temp(obj_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::UnaryOp {
                        op: mir_unop,
                        operand: obj_op.clone(),
                    },
                }));
                return Ok(Some((MirOperand::Local(result_local), obj_ty.clone())));
            }
        }
        } // end if !skip_binop
        Ok(None)
    }

    /// A lane-wise operator on a `Lanes<T, N>` (type.simd/A1–A4): the scalar
    /// operation once per lane, into a new vector. Each lane is the scalar
    /// instruction, so it gives the scalar's exact bits and integer lanes trap
    /// on overflow like any integer (DT1). A scalar operand fills every lane
    /// (A3).
    fn lower_lane_operator(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        elem: &MirType,
        lanes: u32,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        if let Some(reduced) = self.lower_lane_reduction(method, args, obj_op, elem, lanes)? {
            return Ok(Some(reduced));
        }
        if let Some(done) = self.lower_lane_mask_method(method, args, obj_op, elem, lanes)? {
            return Ok(Some(done));
        }
        let elem_size = rask_layout::size_of(elem, self.ctx.target());
        enum Op {
            Binary(crate::operand::BinOp, MirOperand, bool),
            Unary(crate::operand::UnaryOp),
            // `clone` (T6): the lanes copied into a fresh vector.
            Copy,
        }
        // type.simd/BW2: the wrapping shifts are lane-wise shifts that mask
        // the amount, the scalar `.wrapping_shl(n)` once per lane.
        let bin = operator_method_to_binop(method).or(match method {
            "wrapping_shl" => Some(crate::operand::BinOp::WrappingShl),
            "wrapping_shr" => Some(crate::operand::BinOp::WrappingShr),
            _ => None,
        });
        let op = match (bin, operator_method_to_unaryop(method), args) {
            (Some(bin), _, [arg]) => {
                let (rhs, rhs_ty) = self.lower_expr(&arg.expr)?;
                Op::Binary(bin, rhs, matches!(rhs_ty, MirType::SimdVector { .. }))
            }
            (_, Some(un), []) => Op::Unary(un),
            _ if method == "clone" && args.is_empty() => Op::Copy,
            // `{v:debug}` renders it as an array's lanes, further on.
            _ => return Ok(None),
        };
        // A comparison fills a mask: one `bool` per lane (type.simd/CMP1).
        let out_elem = match &op {
            Op::Binary(bin, ..) if is_comparison(bin) => MirType::Bool,
            _ => elem.clone(),
        };
        let out_size = rask_layout::size_of(&out_elem, self.ctx.target());
        let vec_ty = MirType::SimdVector { elem: Box::new(out_elem.clone()), lanes };
        let result = self.builder.alloc_temp(vec_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
        // An operation whose vector instruction gives each lane the scalar
        // instruction's bits stays whole, for codegen to emit as vector
        // instructions (type.simd/DT1). The rest are one scalar operation
        // per lane, below.
        let whole = match &op {
            Op::Binary(bin, rhs, rhs_is_vector) => Some((
                crate::LaneOp::Binary(*bin),
                Some(if *rhs_is_vector {
                    crate::LaneRight::Vector(rhs.clone())
                } else {
                    crate::LaneRight::Scalar(rhs.clone())
                }),
            )),
            Op::Unary(un) => Some((crate::LaneOp::Unary(*un), None)),
            Op::Copy => None,
        };
        if let Some((lane_op, right)) = whole.filter(|(o, _)| o.takes_whole_vectors(elem)) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::LaneOp {
                dst: result,
                op: lane_op,
                left: obj_op.clone(),
                right,
                elem: elem.clone(),
                lanes,
            }));
            return Ok(Some((MirOperand::Local(result), vec_ty)));
        }
        let lane_of = |this: &mut Self, base: &MirOperand, i: u32| -> MirOperand {
            let lane = this.builder.alloc_temp(elem.clone());
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: lane,
                rvalue: MirRValue::ArrayIndex {
                    base: base.clone(),
                    index: MirOperand::Constant(MirConst::Int(i as i64)),
                    elem_size,
                    inline: false,
                },
            }));
            MirOperand::Local(lane)
        };
        for i in 0..lanes {
            let left = lane_of(self, obj_op, i);
            let rvalue = match &op {
                Op::Binary(bin, rhs, rhs_is_vector) => {
                    let right = if *rhs_is_vector { lane_of(self, rhs, i) } else { rhs.clone() };
                    MirRValue::BinaryOp { op: *bin, left, right }
                }
                Op::Unary(un) => MirRValue::UnaryOp { op: *un, operand: left },
                Op::Copy => MirRValue::Use(left),
            };
            let out = self.builder.alloc_temp(out_elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: out, rvalue }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: result,
                offset: i * out_size,
                value: MirOperand::Local(out),
                store_size: out_size,
                field: None,
            }));
        }
        Ok(Some((MirOperand::Local(result), vec_ty)))
    }

    /// Each lane of a vector, read into its own local.
    fn lanes_of(&mut self, vector: &MirOperand, elem: &MirType, lanes: u32) -> Vec<MirOperand> {
        let elem_size = rask_layout::size_of(elem, self.ctx.target());
        (0..lanes)
            .map(|i| {
                let lane = self.builder.alloc_temp(elem.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: lane,
                    rvalue: MirRValue::ArrayIndex {
                        base: vector.clone(),
                        index: MirOperand::Constant(MirConst::Int(i as i64)),
                        elem_size,
                        inline: false,
                    },
                }));
                MirOperand::Local(lane)
            })
            .collect()
    }

    /// type.simd/MM1: `min(a, b)` on two vectors is the scalar function,
    /// called once per lane. The checker bound the callee's type parameter to
    /// the lane type, so the call target is the scalar instance (`min<f32>`)
    /// and its body's total order decides each lane.
    fn lower_lanewise_call(&mut self, expr: &Expr, args: &[CallArg]) -> Result<TypedOperand, LoweringError> {
        let vec_ty = self.lookup_expr_type(expr).ok_or_else(|| LoweringError::no_checked_type("lane-wise call"))?;
        let MirType::SimdVector { elem, lanes } = &vec_ty else {
            return Err(LoweringError::InvalidConstruct(format!(
                "internal compiler error: lane-wise call gives a `{vec_ty:?}`, not a vector"
            )));
        };
        let (elem, lanes) = ((**elem).clone(), *lanes);
        let callee = self.ctx.call_target(expr.id).ok_or_else(|| {
            LoweringError::InvalidConstruct("internal compiler error: lane-wise call names no function".to_string())
        })?;
        // Every argument is evaluated whole, in the order written, before
        // any lane is computed. The function takes its arguments, so a vector
        // that moves (`f32x8`, type.simd/T6) moves into the call: it goes on
        // the way a struct literal's part does, and using it afterwards is a
        // use after move. The per-lane calls only read scalars out of it, so
        // nothing else would show the move check that it went.
        let mut vectors = Vec::with_capacity(args.len());
        for a in args {
            let (op, _) = self.lower_literal_part(&a.expr, false)?;
            vectors.push(op);
        }
        let per_arg: Vec<Vec<MirOperand>> = vectors.iter().map(|v| self.lanes_of(v, &elem, lanes)).collect();
        let size = rask_layout::size_of(&elem, self.ctx.target());
        let result = self.builder.alloc_temp(vec_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
        for i in 0..lanes as usize {
            let lane = self.builder.alloc_temp(elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(lane),
                func: self.ctx.call_ref(callee.clone()),
                args: per_arg.iter().map(|lanes| lanes[i].clone()).collect(),
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: result,
                offset: i as u32 * size,
                value: MirOperand::Local(lane),
                store_size: size,
                field: None,
            }));
        }
        Ok((MirOperand::Local(result), vec_ty))
    }

    /// type.simd/K1 `a.where(mask, else: b)` and the K2 queries `.any()`,
    /// `.all()`, `.none()`, `.count()`, or `None` for any other method.
    fn lower_lane_mask_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        elem: &MirType,
        lanes: u32,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        use crate::operand::BinOp;
        match (method, args) {
            ("where", [mask, other]) => {
                // Both operands are evaluated whole, in the order written:
                // every lane is computed whichever the mask picks (A4).
                let (mask, _) = self.lower_expr(&mask.expr)?;
                let (other, other_ty) = self.lower_expr(&other.expr)?;
                let picks = self.lanes_of(&mask, &MirType::Bool, lanes);
                let mine = self.lanes_of(obj_op, elem, lanes);
                // A scalar `else:` fills every lane (A3).
                let theirs = match other_ty {
                    MirType::SimdVector { .. } => self.lanes_of(&other, elem, lanes),
                    _ => vec![other; lanes as usize],
                };
                let size = rask_layout::size_of(elem, self.ctx.target());
                let vec_ty = MirType::SimdVector { elem: Box::new(elem.clone()), lanes };
                let result = self.builder.alloc_temp(vec_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
                for (i, ((pick, a), b)) in picks.into_iter().zip(mine).zip(theirs).enumerate() {
                    let lane = self.builder.alloc_temp(elem.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: lane, rvalue: MirRValue::Use(b) }));
                    self.assign_when(pick, lane, a);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                        addr: result,
                        offset: i as u32 * size,
                        value: MirOperand::Local(lane),
                        store_size: size,
                        field: None,
                    }));
                }
                Ok(Some((MirOperand::Local(result), vec_ty)))
            }
            ("any" | "all" | "none", []) => {
                let vals = self.lanes_of(obj_op, elem, lanes);
                let op = if method == "all" { BinOp::BitAnd } else { BinOp::BitOr };
                let mut vals = vals.into_iter();
                let first = vals.next().unwrap_or(MirOperand::Constant(MirConst::Bool(method == "all")));
                let folded = vals.fold(first, |acc, v| self.lane_binop(op, acc, v, &MirType::Bool));
                let answer = if method == "none" {
                    let flipped = self.builder.alloc_temp(MirType::Bool);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: flipped,
                        rvalue: MirRValue::UnaryOp { op: crate::operand::UnaryOp::Not, operand: folded },
                    }));
                    MirOperand::Local(flipped)
                } else {
                    folded
                };
                Ok(Some((answer, MirType::Bool)))
            }
            ("count", []) => {
                let vals = self.lanes_of(obj_op, elem, lanes);
                let mut total = MirOperand::Constant(MirConst::Int(0));
                for v in vals {
                    let one = self.builder.alloc_temp(MirType::U64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: one,
                        rvalue: MirRValue::Cast { value: v, target_ty: MirType::U64 },
                    }));
                    // At most N lanes, so it can't overflow.
                    total = self.lane_binop(BinOp::WrappingAdd, total, MirOperand::Local(one), &MirType::U64);
                }
                Ok(Some((total, MirType::U64)))
            }
            _ => Ok(None),
        }
    }

    /// `!mask`: a new mask with every lane flipped.
    fn lane_not(&mut self, mask: &MirOperand, elem: &MirType, lanes: u32) -> TypedOperand {
        let vec_ty = MirType::SimdVector { elem: Box::new(elem.clone()), lanes };
        let size = rask_layout::size_of(elem, self.ctx.target());
        let result = self.builder.alloc_temp(vec_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
        for i in 0..lanes {
            let lane = self.builder.alloc_temp(elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: lane,
                rvalue: MirRValue::ArrayIndex {
                    base: mask.clone(),
                    index: MirOperand::Constant(MirConst::Int(i as i64)),
                    elem_size: size,
                    inline: false,
                },
            }));
            let out = self.builder.alloc_temp(elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: MirRValue::UnaryOp { op: crate::operand::UnaryOp::Not, operand: MirOperand::Local(lane) },
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: result,
                offset: i * size,
                value: MirOperand::Local(out),
                store_size: size,
                field: None,
            }));
        }
        (MirOperand::Local(result), vec_ty)
    }

    /// type.simd/R1: `.sum()`, `.product()`, `.min()`, `.max()` and
    /// `.reduce(f)` collapse the lanes to one value of the lane type, or
    /// `None` for any other method.
    fn lower_lane_reduction(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        elem: &MirType,
        lanes: u32,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        use crate::operand::BinOp;
        if !matches!((method, args), ("sum" | "product" | "min" | "max", []) | ("reduce", [_])) {
            return Ok(None);
        }
        // The operation first: `f` is an argument, evaluated after the
        // receiver, which is already in `obj_op`.
        let f = match args {
            [f] => {
                let (op, _) = self.lower_expr(&f.expr)?;
                let local = match op {
                    MirOperand::Local(id) => id,
                    other => {
                        let tmp = self.builder.alloc_temp(MirType::Ptr);
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: tmp, rvalue: MirRValue::Use(other) }));
                        tmp
                    }
                };
                Some((local, self.param_modes_of(&f.expr)))
            }
            _ => None,
        };
        let elem_size = rask_layout::size_of(elem, self.ctx.target());
        let vals: Vec<MirOperand> = (0..lanes)
            .map(|i| {
                let lane = self.builder.alloc_temp(elem.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: lane,
                    rvalue: MirRValue::ArrayIndex {
                        base: obj_op.clone(),
                        index: MirOperand::Constant(MirConst::Int(i as i64)),
                        elem_size,
                        inline: false,
                    },
                }));
                MirOperand::Local(lane)
            })
            .collect();
        let value = match (method, f) {
            ("sum" | "product", None) if elem.is_int_like() => {
                self.checked_int_lane_reduction(method, vals, elem)?
            }
            ("sum" | "product", None) => {
                let op = if method == "sum" { BinOp::Add } else { BinOp::Mul };
                self.lane_tree(vals, |this, a, b| Ok(this.lane_binop(op, a, b, elem)))?
            }
            ("min" | "max", None) => self.lane_extreme(vals, elem, method == "max"),
            (_, Some((closure, modes))) => self.lane_tree(vals, |this, a, b| {
                let dst = this.builder.alloc_temp(elem.clone());
                this.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall {
                    dst: Some(dst),
                    closure,
                    args: vec![a, b],
                    modes: modes.clone(),
                }));
                Ok(MirOperand::Local(dst))
            })?,
            _ => return Ok(None),
        };
        Ok(Some((value, elem.clone())))
    }

    /// type.simd/R3: combine the low half with the high half, lane by lane,
    /// with the low lane on the left, until one value is left. `[a, b, c, d]`
    /// is `(a + c) + (b + d)` on every target. The lane count is a power of
    /// two (T3).
    fn lane_tree(
        &mut self,
        mut vals: Vec<MirOperand>,
        mut op: impl FnMut(&mut Self, MirOperand, MirOperand) -> Result<MirOperand, LoweringError>,
    ) -> Result<MirOperand, LoweringError> {
        while vals.len() > 1 {
            let half = vals.len() / 2;
            let high = vals.split_off(half);
            vals = vals.into_iter().zip(high).map(|(a, b)| op(self, a, b)).collect::<Result<_, _>>()?;
        }
        vals.pop().ok_or_else(|| LoweringError::InvalidConstruct("a vector with no lanes".to_string()))
    }

    fn lane_binop(&mut self, op: crate::operand::BinOp, left: MirOperand, right: MirOperand, ty: &MirType) -> MirOperand {
        let dst = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue: MirRValue::BinaryOp { op, left, right } }));
        MirOperand::Local(dst)
    }

    /// `dst = value` only when `cond` holds.
    fn assign_when(&mut self, cond: MirOperand, dst: LocalId, value: MirOperand) {
        let then_block = self.builder.create_block();
        let join = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch { cond, then_block, else_block: join }));
        self.builder.switch_to_block(then_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(value) }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: join }));
        self.builder.switch_to_block(join);
    }

    /// type.simd/R4: an integer `.sum()` or `.product()` panics only when the
    /// exact answer doesn't fit the lane type. The lanes add and multiply in
    /// 128 bits: 64 lanes of 64 bits sum to under 2^71. A product is held
    /// to just past the 64-bit range after each step, keeping its sign, so
    /// it never overflows 128 bits and a value out of range stays out of
    /// range until a zero lane brings it back. `[i64.MIN, -1, -1]` is
    /// `i64.MIN`, though `MIN * -1` alone doesn't fit.
    fn checked_int_lane_reduction(
        &mut self,
        method: &str,
        vals: Vec<MirOperand>,
        elem: &MirType,
    ) -> Result<MirOperand, LoweringError> {
        use crate::operand::BinOp;
        let unsigned = elem.is_unsigned();
        let wide = if unsigned { MirType::U128 } else { MirType::I128 };
        let bits = rask_layout::size_of(elem, self.ctx.target()) * 8;
        if bits > 64 {
            return Err(LoweringError::InvalidConstruct(format!("`{elem}` isn't a lane type (type.simd/T2)")));
        }
        let (lo, hi): (i128, i128) = if unsigned { (0, (1i128 << bits) - 1) } else { (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1) };
        let product = method == "product";
        let mut vals = vals.into_iter().map(|v| {
            let w = self.builder.alloc_temp(wide.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: w, rvalue: MirRValue::Cast { value: v, target_ty: wide.clone() } }));
            MirOperand::Local(w)
        }).collect::<Vec<_>>().into_iter();
        let acc = self.builder.alloc_temp(wide.clone());
        let first = vals.next().ok_or_else(|| LoweringError::InvalidConstruct("a vector with no lanes".to_string()))?;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: acc, rvalue: MirRValue::Use(first) }));
        let cap = if unsigned { 1i128 << 64 } else { (1i128 << 63) + 1 };
        for v in vals {
            let op = if product { BinOp::Mul } else { BinOp::Add };
            let next = self.lane_binop(op, MirOperand::Local(acc), v, &wide);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: acc, rvalue: MirRValue::Use(next) }));
            if product {
                let above = self.lane_binop(BinOp::Gt, MirOperand::Local(acc), MirOperand::Constant(MirConst::Int128(cap)), &MirType::Bool);
                self.assign_when(above, acc, MirOperand::Constant(MirConst::Int128(cap)));
                if !unsigned {
                    let below = self.lane_binop(BinOp::Lt, MirOperand::Local(acc), MirOperand::Constant(MirConst::Int128(-cap)), &MirType::Bool);
                    self.assign_when(below, acc, MirOperand::Constant(MirConst::Int128(-cap)));
                }
            }
        }
        let ge = self.lane_binop(BinOp::Ge, MirOperand::Local(acc), MirOperand::Constant(MirConst::Int128(lo)), &MirType::Bool);
        let le = self.lane_binop(BinOp::Le, MirOperand::Local(acc), MirOperand::Constant(MirConst::Int128(hi)), &MirType::Bool);
        let fits = self.lane_binop(BinOp::And, ge, le, &MirType::Bool);
        let fail = self.builder.create_block();
        let ok = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch { cond: fits, then_block: ok, else_block: fail }));
        self.builder.switch_to_block(fail);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("panic".to_string()),
            args: vec![MirOperand::Constant(MirConst::String(format!(
                "integer overflow: the lanes' `.{method}()` exceeds {elem} range [{lo}, {hi}]"
            )))],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.builder.switch_to_block(ok);
        let narrow = self.builder.alloc_temp(elem.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: narrow,
            rvalue: MirRValue::Cast { value: MirOperand::Local(acc), target_ty: elem.clone() },
        }));
        Ok(MirOperand::Local(narrow))
    }

    /// type.simd/R5: `.min()` and `.max()` by the total order, which gives
    /// one answer in any order. A float lane compares by `compare()`
    /// (MM1): `-0.0` below `0.0`, NaN above everything, so `min` keeps the
    /// number and `max` the NaN.
    fn lane_extreme(&mut self, vals: Vec<MirOperand>, elem: &MirType, want_max: bool) -> MirOperand {
        use crate::operand::BinOp;
        let mut vals = vals.into_iter();
        let acc = self.builder.alloc_temp(elem.clone());
        if let Some(first) = vals.next() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: acc, rvalue: MirRValue::Use(first) }));
        }
        for v in vals {
            let beats = if elem.is_float() {
                let as_f64 = |this: &mut Self, x: MirOperand| -> MirOperand {
                    if *elem == MirType::F64 {
                        return x;
                    }
                    let w = this.builder.alloc_temp(MirType::F64);
                    this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: w, rvalue: MirRValue::Cast { value: x, target_ty: MirType::F64 } }));
                    MirOperand::Local(w)
                };
                let (a, b) = (as_f64(self, v.clone()), as_f64(self, MirOperand::Local(acc)));
                let tag = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(tag),
                    func: FunctionRef::borrowing("rask_f64_compare_total"),
                    args: vec![a, b],
                }));
                // Less is 0, Greater is 2.
                let want = MirOperand::Constant(MirConst::Int(if want_max { 2 } else { 0 }));
                self.lane_binop(BinOp::Eq, MirOperand::Local(tag), want, &MirType::Bool)
            } else {
                let op = if want_max { BinOp::Gt } else { BinOp::Lt };
                self.lane_binop(op, v.clone(), MirOperand::Local(acc), &MirType::Bool)
            };
            self.assign_when(beats, acc, v);
        }
        MirOperand::Local(acc)
    }

    /// `k * v`: a scalar on the left of a lane-wise operator fills every lane
    /// (type.simd/A3). The scalar stays on the left of each lane's
    /// operation, so `k - v` is `k - v[i]`.
    fn lower_scalar_lane_operator(
        &mut self,
        bin: crate::operand::BinOp,
        scalar: &MirOperand,
        vector: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let (vec_op, vec_ty) = self.lower_expr(vector)?;
        let MirType::SimdVector { ref elem, lanes } = vec_ty else {
            return Err(LoweringError::InvalidConstruct(
                "the checker typed a lane vector where lowering found none".to_string(),
            ));
        };
        let elem_size = rask_layout::size_of(&**elem, self.ctx.target());
        // A comparison fills a mask (type.simd/CMP2).
        let out_elem = if is_comparison(&bin) { MirType::Bool } else { (**elem).clone() };
        let out_size = rask_layout::size_of(&out_elem, self.ctx.target());
        let vec_ty = MirType::SimdVector { elem: Box::new(out_elem.clone()), lanes };
        let result = self.builder.alloc_temp(vec_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
        for i in 0..lanes {
            let lane = self.builder.alloc_temp((**elem).clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: lane,
                rvalue: MirRValue::ArrayIndex {
                    base: vec_op.clone(),
                    index: MirOperand::Constant(MirConst::Int(i as i64)),
                    elem_size,
                    inline: false,
                },
            }));
            let out = self.builder.alloc_temp(out_elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: MirRValue::BinaryOp { op: bin, left: scalar.clone(), right: MirOperand::Local(lane) },
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: result,
                offset: i * out_size,
                value: MirOperand::Local(out),
                store_size: out_size,
                field: None,
            }));
        }
        Ok((MirOperand::Local(result), vec_ty))
    }

    /// Integer arithmetic on two widths, with the narrower operand widened to
    /// the other, and the type they now share. The checker allowed it only
    /// where one holds every value of the other and typed the answer as that
    /// one; computed at the left operand's width, `u32 + u64` truncated.
    fn widen_int_operands(
        &mut self,
        op: &crate::operand::BinOp,
        lhs: MirOperand,
        lhs_ty: &MirType,
        rhs: MirOperand,
        rhs_ty: &MirType,
    ) -> (MirOperand, MirOperand, MirType) {
        if !lhs_ty.is_int_like() || !rhs_ty.is_int_like() || lhs_ty == rhs_ty {
            return (lhs, rhs, lhs_ty.clone());
        }
        // A compare of one signedness meets at the wider width too; codegen
        // otherwise read the right side at the left's width and cut it down,
        // so `1u8 == 257u16` was true. A signed and an unsigned side have no
        // common type in general (none over `u128`), and codegen answers that
        // pair by value from each side's own width.
        let widens = is_widening_arithmetic(op)
            || (is_comparison(op) && lhs_ty.is_unsigned() == rhs_ty.is_unsigned());
        if !widens {
            return (lhs, rhs, lhs_ty.clone());
        }
        if rask_layout::size_of(rhs_ty, self.ctx.target()) > rask_layout::size_of(lhs_ty, self.ctx.target()) {
            (self.widen_operand(lhs, rhs_ty), rhs, rhs_ty.clone())
        } else {
            let rhs = self.widen_operand(rhs, lhs_ty);
            (lhs, rhs, lhs_ty.clone())
        }
    }

    /// `value` converted to the wider integer type `to`. Lossless: the checker
    /// only lets an operand widen to a type that holds every value of it.
    pub(crate) fn widen_operand(&mut self, value: MirOperand, to: &MirType) -> MirOperand {
        let wide = self.builder.alloc_temp(to.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: wide,
            rvalue: MirRValue::Cast { value, target_ty: to.clone() },
        }));
        MirOperand::Local(wide)
    }

    /// A method on a wrapper value at an instance of a generic body. The
    /// instance's call target names the checker's function for the wrapper
    /// (`Instance::call_target`); a clone that is a copy has none to name.
    fn lower_wrapper_method(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &str,
        all_args: &[MirOperand],
    ) -> Result<Option<super::TypedOperand>, LoweringError> {
        let Some(typed) = self.ctx.typed else { return Ok(None) };
        let Some(recv) = self.ctx.lookup_raw_type(object.id) else { return Ok(None) };
        match typed.wrapper_method(&recv, method) {
            Some(rask_check::WrapperMethod::IsCopy) => {
                let ty = self.ctx.lookup_node_type(object.id).ok_or_else(|| {
                    LoweringError::InvalidConstruct(format!("`.clone()` on a `{recv}` with no MIR type"))
                })?;
                Ok(Some((all_args[0].clone(), ty)))
            }
            Some(rask_check::WrapperMethod::Runs(_)) => {
                let callee = self.ctx.call_target(expr.id).ok_or_else(|| {
                    LoweringError::InvalidConstruct(format!(
                        "`.{method}()` on a `{recv}` names no function at this instance"
                    ))
                })?;
                let ret_ty = self.ctx.lookup_node_type(expr.id).ok_or_else(|| {
                    LoweringError::InvalidConstruct(format!("`.{method}()` on a `{recv}` has no MIR type"))
                })?;
                let out = self.builder.alloc_temp(ret_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(out),
                    func: self
                        .ctx
                        .call_ref(callee)
                        .with_shape(rask_stdlib::mir_metadata::CallShape::borrows_receiver()),
                    args: all_args.to_vec(),
                }));
                Ok(Some((MirOperand::Local(out), ret_ty)))
            }
            None => Ok(None),
        }
    }

    /// `x.hash()` on an integer, a bool or a char — FNV-1a over the value's
    /// little-endian bytes, which is what an int-keyed Map buckets with, so a
    /// value and the same value used as a key agree (HA1, #813).
    ///
    /// The runtime takes the bytes as two words plus a width rather than an
    /// address: a 128-bit value lives in a register pair and has no address to
    /// spell here.
    pub(super) fn lower_scalar_hash(
        &mut self,
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Option<super::TypedOperand> {
        let width = match obj_ty {
            MirType::Bool | MirType::I8 | MirType::U8 => 1,
            MirType::I16 | MirType::U16 => 2,
            MirType::I32 | MirType::U32 | MirType::Char => 4,
            MirType::I64 | MirType::U64 => 8,
            MirType::I128 | MirType::U128 => 16,
            _ => return None,
        };
        // Widened to a word for the call. Sign or zero extension makes no
        // difference: only the low `width` bytes are read.
        let (lo, hi) = if width == 16 {
            let low = self.builder.alloc_temp(MirType::U64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: low,
                rvalue: MirRValue::Cast { value: obj_op.clone(), target_ty: MirType::U64 },
            }));
            let shifted = self.builder.alloc_temp(obj_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: shifted,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Shr,
                    left: obj_op.clone(),
                    right: MirOperand::Constant(MirConst::Int(64)),
                },
            }));
            let high = self.builder.alloc_temp(MirType::U64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: high,
                rvalue: MirRValue::Cast {
                    value: MirOperand::Local(shifted),
                    target_ty: MirType::U64,
                },
            }));
            (MirOperand::Local(low), MirOperand::Local(high))
        } else {
            (obj_op.clone(), MirOperand::Constant(MirConst::Int(0)))
        };
        let out = self.builder.alloc_temp(MirType::U64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(out),
            func: FunctionRef::reading("rask_int_hash"),
            args: vec![lo, hi, MirOperand::Constant(MirConst::Int(width))],
        }));
        Some((MirOperand::Local(out), MirType::U64))
    }

    /// std.bits B1 bit methods on an integer receiver.
    ///
    /// The "ones" counts are the "zeros" counts of the complement, and
    /// `count_zeros` is `count_ones` of the complement, so those three compose
    /// from a BitNot rather than carrying MIR ops of their own. Every result
    /// keeps the receiver's type, matching what the checker unified.
    /// OV5's fallible forms: `checked_add`/`sub`/`mul`/`div` answering `T?`, and
    /// `overflowing_add`/`sub`/`mul` answering `(T, bool)`.
    ///
    /// These can't be a `BinOp` the way the wrapping and saturating forms are —
    /// a `BinOp` produces one scalar and these produce an aggregate. So the
    /// pieces come from two ops that do fit: `Wrapping*` for the number and
    /// `Overflow*` for the flag, assembled into the slot the checker typed the
    /// call as.
    ///
    /// `checked_div` is the odd one out. There's no "wrapping div" to compute
    /// unconditionally — dividing by zero traps — so the division happens only
    /// in the branch where the flag already said it's safe, and the guards
    /// codegen puts around `Div` are provably dead there.
    fn lower_fallible_arith(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<super::TypedOperand>, LoweringError> {
        use crate::operand::BinOp;

        let (flag_op, value_op, wraps) = match method {
            "checked_add" => (BinOp::OverflowAdd, BinOp::WrappingAdd, false),
            "checked_sub" => (BinOp::OverflowSub, BinOp::WrappingSub, false),
            "checked_mul" => (BinOp::OverflowMul, BinOp::WrappingMul, false),
            "checked_div" => (BinOp::OverflowDiv, BinOp::Div, false),
            "overflowing_add" => (BinOp::OverflowAdd, BinOp::WrappingAdd, true),
            "overflowing_sub" => (BinOp::OverflowSub, BinOp::WrappingSub, true),
            "overflowing_mul" => (BinOp::OverflowMul, BinOp::WrappingMul, true),
            _ => return Ok(None),
        };
        if args.len() != 1 {
            return Ok(None);
        }
        let (rhs, _) = self.lower_expr(&args[0].expr)?;

        let flag = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: flag,
            rvalue: MirRValue::BinaryOp {
                op: flag_op,
                left: obj_op.clone(),
                right: rhs.clone(),
            },
        }));

        // `overflowing_*` reports the wrap instead of refusing it, so both
        // halves are always computed and there's no branch.
        if wraps {
            let wrapped = self.builder.alloc_temp(obj_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: wrapped,
                rvalue: MirRValue::BinaryOp {
                    op: value_op,
                    left: obj_op.clone(),
                    right: rhs,
                },
            }));
            let pair_ty = MirType::Tuple(vec![obj_ty.clone(), MirType::Bool]);
            let pair = self.builder.alloc_temp(pair_ty.clone());
            let value_size = rask_layout::size_of(obj_ty, self.ctx.target());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: pair,
                offset: 0,
                value: MirOperand::Local(wrapped),
                store_size: value_size,
                field: None,
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: pair,
                offset: value_size,
                value: MirOperand::Local(flag),
                store_size: rask_layout::size_of(&MirType::Bool, self.ctx.target()),
                field: None,
            }));
            return Ok(Some((MirOperand::Local(pair), pair_ty)));
        }

        // `T?`: present with the answer, or absent.
        let opt_ty = MirType::Option(Box::new(obj_ty.clone()));
        let result = self.builder.alloc_temp(opt_ty.clone());
        let none_block = self.builder.create_block();
        let some_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(flag),
            then_block: none_block,
            else_block: some_block,
        }));

        self.builder.switch_to_block(some_block);
        let value = self.builder.alloc_temp(obj_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: value,
            rvalue: MirRValue::BinaryOp {
                op: value_op,
                left: obj_op.clone(),
                right: rhs,
            },
        }));
        self.fill_present(result, MirOperand::Local(value));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: merge_block,
        }));

        self.builder.switch_to_block(none_block);
        self.fill_absent(result);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: merge_block,
        }));

        self.builder.switch_to_block(merge_block);
        Ok(Some((MirOperand::Local(result), opt_ty)))
    }

    fn lower_int_bit_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<super::TypedOperand>, LoweringError> {
        use crate::operand::UnaryOp as MirUnaryOp;

        // `checked_*` and `overflowing_*` answer with an aggregate, so they're
        // built rather than emitted as one op.
        if let Some(result) = self.lower_fallible_arith(method, args, obj_op, obj_ty)? {
            return Ok(Some(result));
        }

        // Rotations take an amount; the rest are nullary. The overflow escape
        // hatches (OV5/SH2) ride along — same shape, one operand in, the
        // receiver's type out.
        if let Some(rot) = match method {
            "rotate_left" => Some(crate::operand::BinOp::RotateLeft),
            "rotate_right" => Some(crate::operand::BinOp::RotateRight),
            // UN1: `.unchecked_*()` has no defined behavior on overflow, but
            // there's no separate "don't check" instruction to emit — a plain
            // add/sub/mul *is* the unchecked op, which is exactly what the
            // wrapping variant already lowers to (no overflow branch, just
            // the raw instruction). Reusing it costs nothing: whenever the
            // overflow the caller promised not to hit doesn't happen, wrapping
            // and unchecked compute the identical bits.
            "wrapping_add" | "unchecked_add" => Some(crate::operand::BinOp::WrappingAdd),
            "wrapping_sub" | "unchecked_sub" => Some(crate::operand::BinOp::WrappingSub),
            "wrapping_mul" | "unchecked_mul" => Some(crate::operand::BinOp::WrappingMul),
            "wrapping_shl" => Some(crate::operand::BinOp::WrappingShl),
            "wrapping_shr" => Some(crate::operand::BinOp::WrappingShr),
            "saturating_add" => Some(crate::operand::BinOp::SaturatingAdd),
            "saturating_sub" => Some(crate::operand::BinOp::SaturatingSub),
            "saturating_mul" => Some(crate::operand::BinOp::SaturatingMul),
            _ => None,
        } {
            if args.len() != 1 {
                return Ok(None);
            }
            let (amount, _) = self.lower_expr(&args[0].expr)?;
            let out = self.builder.alloc_temp(obj_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: MirRValue::BinaryOp { op: rot, left: obj_op.clone(), right: amount },
            }));
            return Ok(Some((MirOperand::Local(out), obj_ty.clone())));
        }

        if !args.is_empty() {
            return Ok(None);
        }
        let (op, complement) = match method {
            "count_ones" => (MirUnaryOp::CountOnes, false),
            "count_zeros" => (MirUnaryOp::CountOnes, true),
            "leading_zeros" => (MirUnaryOp::LeadingZeros, false),
            "leading_ones" => (MirUnaryOp::LeadingZeros, true),
            "trailing_zeros" => (MirUnaryOp::TrailingZeros, false),
            "trailing_ones" => (MirUnaryOp::TrailingZeros, true),
            "reverse_bits" => (MirUnaryOp::ReverseBits, false),
            // Little-endian hosts: to_be swaps, to_le is already in order.
            "swap_bytes" | "to_be" => (MirUnaryOp::SwapBytes, false),
            "to_le" => return Ok(Some((obj_op.clone(), obj_ty.clone()))),
            _ => return Ok(None),
        };

        let input = if complement {
            let flipped = self.builder.alloc_temp(obj_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: flipped,
                rvalue: MirRValue::UnaryOp { op: MirUnaryOp::BitNot, operand: obj_op.clone() },
            }));
            MirOperand::Local(flipped)
        } else {
            obj_op.clone()
        };

        let out = self.builder.alloc_temp(obj_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: out,
            rvalue: MirRValue::UnaryOp { op, operand: input },
        }));
        Ok(Some((MirOperand::Local(out), obj_ty.clone())))
    }

    /// True when this MIR type is the `Ordering` enum.
    pub(super) fn is_ordering_ty(&self, ty: &MirType) -> bool {
        let MirType::Enum(EnumLayoutId { id, .. }) = ty else { return false };
        let ordering = self.ctx.type_defs.lang(rask_types::LangItem::Ordering).map(rask_layout::LayoutKey::of);
        self.ctx
            .enum_layouts
            .get(*id as usize)
            .is_some_and(|l| l.key.is_some() && l.key == ordering)
    }

    /// An `Ordering`'s tag, widened to `i64`.
    ///
    /// For the boundaries that still want a number rather than the value: the
    /// C comparator ABI, and the assert-failure helpers.
    pub(super) fn emit_ordering_tag_i64(&mut self, value: MirOperand) -> crate::LocalId {
        let tag = self.emit_enum_tag(value);
        let wide = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: wide,
            rvalue: MirRValue::Cast {
                value: MirOperand::Local(tag),
                target_ty: MirType::I64,
            },
        }));
        wide
    }

    /// Wrap a computed Ordering tag into an actual `Ordering` value.
    ///
    /// `compare` used to hand the tag back as a bare `i64`. Matching still
    /// worked — the match lowering special-cased `Ordering` against a raw tag —
    /// but nothing downstream knew the value was an enum, so `{a.compare(b)}`
    /// formatted it as the integer it claimed to be and printed `0` for Less,
    /// and a user's `Ordering implements Displayable` was never consulted
    /// (#729). Storing the tag into a properly laid out slot makes it the same
    /// shape as any other fieldless enum value.
    fn wrap_ordering(&mut self, tag: MirOperand) -> TypedOperand {
        let ordering = self.ctx.type_defs.lang(rask_types::LangItem::Ordering).map(rask_types::Type::Named);
        let Some((id, layout)) = ordering.as_ref().and_then(|t| self.ctx.enum_of(t)) else {
            // No layout registered — a bare context in a unit test. The raw tag
            // is what this used to produce, so fall back rather than fail.
            return (tag, MirType::I64);
        };
        let ty = MirType::Enum(EnumLayoutId::new(id, layout.size, layout.align));
        let slot = self.builder.alloc_temp(ty.clone());
        // The tag is the whole of a fieldless enum, so a tag-wide store fills
        // the slot. Narrower, structural `==` compared bytes the store never
        // wrote: three asserts in a row passed in `main` and the third failed
        // in a `test` block, purely on what the stack happened to hold.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: slot,
            offset: layout.tag_offset,
            value: tag,
            store_size: layout.tag_bytes(),
            field: None,
        }));
        (MirOperand::Local(slot), ty)
    }

    /// String comparison operators → `string_lt`, `string_ge`, etc.
    /// Read an enum's variant tag into a fresh local.
    /// `scrutinee is <pattern>`, `val` being its lowered value: the bool, and
    /// where a match binds from.
    ///
    /// Two shapes need two tags. A pattern naming a variant of the error enum
    /// is one: the value's own tag says ok vs err, and the variant tag lives
    /// one layer down in the payload. Comparing the variant tag against the
    /// outer tag put `MyErr.Bad`'s 0 up against the ok tag 0, so the test
    /// answered about the wrong layer — the same two-layer mixup `match` had
    /// in #677.
    ///
    /// A flat `T? or E` is the other: its success side is itself an option, so
    /// `T` and `none` both sit under the ok tag. Testing only that tag let
    /// `none` answer to `is string`, and binding the result's payload as the
    /// `T` read the inner option's tag word as the string (#1451). The inner
    /// tag tells those two apart, and the payload binds out of the inner
    /// option. A `match` on a flat value runs this same test per arm.
    pub(super) fn emit_is_test(
        &mut self,
        scrutinee: &Expr,
        val: &MirOperand,
        val_ty: &MirType,
        niche: Option<i64>,
        pattern: &rask_ast::expr::Pattern,
        fail: crate::BlockId,
    ) -> Result<PatternTest, LoweringError> {
        let checked = self.ctx.lookup_raw_type(scrutinee.id);
        self.emit_is_test_typed(checked.as_deref(), val, val_ty, niche, pattern, fail)
    }

    /// `emit_is_test` for a value that isn't an expression, a struct's field,
    /// say. `checked` is the checker's type of `val`: a generic enum's payload
    /// takes its type from there, not from the shared layout's placeholder.
    pub(super) fn emit_is_test_typed(
        &mut self,
        checked: Option<&Type>,
        val: &MirOperand,
        val_ty: &MirType,
        niche: Option<i64>,
        pattern: &rask_ast::expr::Pattern,
        fail: crate::BlockId,
    ) -> Result<PatternTest, LoweringError> {
        let unbound = PatternTest { flat_payload: None };
        // `n is 3`, `n is 1..5`, `n is MAX` on a plain value: no tag, just the
        // value compared. This used to fall through to the tag test, which
        // read a tag out of an integer and crashed.
        if !matches!(val_ty, MirType::Option(_) | MirType::Result { .. }) {
            if let Some(matches) = self.emit_value_matches(val, pattern)? {
                self.pass_or(matches, fail);
                return Ok(unbound);
            }
        }
        // A tuple has no tag: its parts are the test. This fell through to
        // the tag test, which read a tag out of the tuple, so `t is (3, 10)`
        // was never true.
        // A variant nested inside a variant: the inner tag means nothing
        // until the outer one has passed (#1645).
        if matches!(pattern.kind, rask_ast::expr::PatternKind::Tuple(_))
            || (matches!(val_ty, MirType::Enum(_)) && self.has_nested_variant(pattern))
        {
            self.emit_subpattern_test(val, val_ty, checked, pattern, fail)?;
            return Ok(unbound);
        }
        // A union member or a variant inside a `T or E`: the side tag, then
        // the member index, then the variant tag, each read only once the
        // one above it held.
        if let Some(path) = self.deep_result_path(pattern, val_ty) {
            self.emit_result_path_test(val, val_ty, checked, &path, pattern, fail)?;
            return Ok(unbound);
        }
        let tag = self.emit_option_tag(val, niche);
        if let (MirType::Result { ok, .. }, Some(want)) = (val_ty, self.flat_leaf_named(pattern, val_ty)?) {
            let payload_ty = match ok.as_ref() {
                MirType::Option(inner) => (**inner).clone(),
                _ => unreachable!("checked by is_flat_two_layer"),
            };
            let (inner, leaf) = self.emit_flat_leaf(val, ok);
            let matches = self.emit_eq_const(leaf, want as i64);
            self.pass_or(matches, fail);
            return Ok(PatternTest { flat_payload: Some((inner, payload_ty)) });
        }
        let expected = self.pattern_tag_in_type_context(pattern, val_ty)?;
        let matches = self.emit_eq_const(tag, expected);
        self.pass_or(matches, fail);
        // A literal or range inside the variant's pattern has to match too:
        // `s is Sq(0)` isn't true of every `Sq` (#1532).
        for (field, wanted) in self.tested_variant_fields(val, val_ty, checked, pattern) {
            if let Some(ok) = self.emit_value_matches(&field, &wanted)? {
                self.pass_or(ok, fail);
            }
        }
        Ok(unbound)
    }

    /// Run a test that branches to `fail` when it doesn't hold, and collect
    /// its answer in a bool.
    fn collect_branch_test(
        &mut self,
        test: impl FnOnce(&mut Self, crate::BlockId) -> Result<(), LoweringError>,
    ) -> Result<crate::LocalId, LoweringError> {
        let matches = self.builder.alloc_temp(MirType::Bool);
        let fail = self.builder.create_block();
        let done = self.builder.create_block();
        test(self, fail)?;
        for (block, answer) in [(None, true), (Some(fail), false)] {
            if let Some(b) = block {
                self.builder.switch_to_block(b);
            }
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: matches,
                rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(answer))),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done }));
        }
        self.builder.switch_to_block(done);
        Ok(matches)
    }

    /// Whether a variant pattern has another variant pattern, or a type test,
    /// in a field.
    fn has_nested_variant(&self, pattern: &rask_ast::expr::Pattern) -> bool {
        use rask_ast::expr::{Pattern, PatternKind};
        let nested = |p: &Pattern| match &p.kind {
            PatternKind::Constructor { .. } | PatternKind::Struct { .. } | PatternKind::TypePat { .. }
            | PatternKind::Tuple(_) => true,
            PatternKind::Ident(_) => !self.pattern_binds(p),
            _ => false,
        };
        match &pattern.kind {
            PatternKind::Constructor { fields, .. } => fields.iter().any(nested),
            PatternKind::Struct { fields, .. } => fields.iter().any(|(_, _, p)| nested(p)),
            _ => false,
        }
    }

    /// The fields a variant pattern on a user enum tests with a literal or a
    /// range, read out of `val`, with what each has to match.
    fn tested_variant_fields(
        &mut self,
        val: &MirOperand,
        val_ty: &MirType,
        checked: Option<&rask_types::Type>,
        pattern: &rask_ast::expr::Pattern,
    ) -> Vec<(MirOperand, rask_ast::expr::Pattern)> {
        use rask_ast::expr::{Pattern, PatternKind};
        let tested = |p: &Pattern| matches!(&p.kind, PatternKind::Literal(_) | PatternKind::Range { .. });
        let (name, positional): (&str, Vec<Pattern>) = match &pattern.kind {
            PatternKind::Constructor { name, fields, .. } if fields.iter().any(tested) => (name, fields.clone()),
            PatternKind::Struct { name, fields, .. } if fields.iter().any(|(_, _, p)| tested(p)) => {
                let Some(names) = self.variant_field_names(val_ty, name) else { return Vec::new() };
                let positional = names
                    .iter()
                    .map(|n| fields.iter().find(|(f, _, _)| f == n).map_or_else(|| Pattern::new(rask_ast::NodeId::DUMMY, PatternKind::Wildcard, rask_ast::Span::new(0, 0)), |(_, _, p)| p.clone()))
                    .collect();
                (name, positional)
            }
            _ => return Vec::new(),
        };
        let Some(layout) = self.variant_field_types(val_ty, checked, name) else { return Vec::new() };
        let mut out = Vec::new();
        for (i, p) in positional.into_iter().enumerate() {
            if !tested(&p) {
                continue;
            }
            let Some((ty, offset, size)) = layout.get(i).cloned() else { continue };
            let local = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: local,
                rvalue: MirRValue::Field {
                    base: val.clone(),
                    field_index: i as u32,
                    byte_offset: Some(offset),
                    access: FieldAccess::for_field(&ty, size),
                },
            }));
            out.push((MirOperand::Local(local), p));
        }
        out
    }

    /// Whether `value` matches a literal, range or constant pattern, as a
    /// bool local. `None` for any other pattern.
    fn emit_value_matches(
        &mut self,
        value: &MirOperand,
        pattern: &rask_ast::expr::Pattern,
    ) -> Result<Option<crate::LocalId>, LoweringError> {
        use rask_ast::expr::PatternKind;
        let compare = |this: &mut Self, op: crate::operand::BinOp, right: MirOperand| {
            let out = this.builder.alloc_temp(MirType::Bool);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: MirRValue::BinaryOp { op, left: value.clone(), right },
            }));
            out
        };
        match &pattern.kind {
            PatternKind::Literal(lit) => Ok(Some(self.emit_literal_eq(value, lit)?)),
            PatternKind::Ident(name) if self.pattern_constant(pattern) => {
                Ok(Some(self.emit_constant_eq(value, pattern.id, name)?))
            }
            PatternKind::Ident(_) => Ok(None),
            PatternKind::Range { start, end } => {
                let (lo, _) = self.lower_expr(start)?;
                let (hi, _) = self.lower_expr(end)?;
                let above = compare(self, crate::operand::BinOp::Ge, lo);
                let below = compare(self, crate::operand::BinOp::Le, hi);
                Ok(Some(self.emit_and(above, below)))
            }
            _ => Ok(None),
        }
    }

    fn emit_and(&mut self, a: crate::LocalId, b: crate::LocalId) -> crate::LocalId {
        let out = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: out,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::And,
                left: MirOperand::Local(a),
                right: MirOperand::Local(b),
            },
        }));
        out
    }

    /// The payload or `none` leaf of a flat `T? or E` that `pattern` names.
    /// `None` for anything else, including a written `T?`, which names the
    /// whole success side rather than a leaf inside it.
    fn flat_leaf_named(
        &self,
        pattern: &rask_ast::expr::Pattern,
        val_ty: &MirType,
    ) -> Result<Option<u64>, LoweringError> {
        use rask_ast::expr::PatternKind;
        if !Self::is_flat_two_layer(val_ty) || self.deep_result_path(pattern, val_ty).is_some() {
            return Ok(None);
        }
        let name = match &pattern.kind {
            PatternKind::TypePat { ty: TypeExpr::Optional(_), .. } => return Ok(None),
            PatternKind::TypePat { ty, .. } => super::type_pat_name(ty),
            PatternKind::Ident(name) => name.clone(),
            _ => return Ok(None),
        };
        Ok(match self.flat_leaf_of(pattern, &name, val_ty)? {
            2 => None,
            leaf => Some(leaf),
        })
    }

    /// Bind what `test` matched. A flat leaf binds out of the inner option;
    /// everything else out of `val`, as `payload_ty`.
    pub(super) fn bind_tested_pattern(
        &mut self,
        test: &PatternTest,
        pattern: &rask_ast::expr::Pattern,
        scrutinee: &Expr,
        val: MirOperand,
        payload_ty: Option<MirType>,
        is_niche: bool,
        val_ty: &MirType,
    ) {
        let checked = self.ctx.lookup_raw_type(scrutinee.id);
        self.bind_tested_pattern_typed(test, pattern, checked.as_deref(), val.clone(), payload_ty, is_niche, val_ty);
        let retained_ty = match &test.flat_payload {
            Some((_, leaf)) => MirType::Option(Box::new(leaf.clone())),
            None => val_ty.clone(),
        };
        self.pattern_bound(pattern, scrutinee, &retained_ty);
    }

    /// `bind_tested_pattern` for a value that isn't an expression. Retaining
    /// the copies it binds out of borrowed storage is the caller's, which
    /// knows where the value was read from.
    pub(super) fn bind_tested_pattern_typed(
        &mut self,
        test: &PatternTest,
        pattern: &rask_ast::expr::Pattern,
        checked: Option<&Type>,
        val: MirOperand,
        payload_ty: Option<MirType>,
        is_niche: bool,
        val_ty: &MirType,
    ) {
        match &test.flat_payload {
            Some((inner, inner_payload)) => {
                let opt_ty = MirType::Option(Box::new(inner_payload.clone()));
                self.bind_pattern_fields(
                    pattern, MirOperand::Local(*inner), Some(inner_payload.clone()), false, &opt_ty, checked,
                );
            }
            None => match self.bindable_result_path(pattern, val_ty) {
                Some(path) => self.bind_result_path(&val, val_ty, checked, &path, pattern),
                None => {
                    self.bind_pattern_fields(pattern, val, payload_ty, is_niche, val_ty, checked);
                }
            },
        }
    }

    /// The path a passed test binds along: any deep one, and on a plain
    /// `T or E` a side test too. A flat `T? or E` keeps its own leaf
    /// numbering for its sides, where `none` is recorded as the error side.
    fn bindable_result_path(
        &self,
        pattern: &rask_ast::expr::Pattern,
        val_ty: &MirType,
    ) -> Option<super::result_path::ResultPath> {
        if Self::is_flat_two_layer(val_ty) {
            self.deep_result_path(pattern, val_ty)
        } else {
            self.result_path(pattern, val_ty)
        }
    }

    /// `e.message()` where `e` is a union — dispatch by member index.
    ///
    /// Every member satisfies the same obligation (ER4: an error type provides
    /// `message`), so there is one method per member and they agree on the return
    /// type. Which one to call is a runtime fact, so this is a switch on the
    /// member index with one arm per member, each calling that member's method
    /// on the member's own bytes. Which function that is comes from the symbol
    /// table, as for any method call: gluing `{Member}_{method}` together named
    /// `GrowError$f64_message` for a generic member, a function nothing emits.
    ///
    /// `None` when any member's method has no body in Rask — better to fall
    /// through to the ordinary dispatch error, which names the method, than to
    /// emit a call to a symbol that doesn't exist.
    fn lower_union_method(
        &mut self,
        expr: &Expr,
        obj_op: &MirOperand,
        obj_ty: &MirType,
        method: &str,
        all_args: &[MirOperand],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let MirType::Union(members) = obj_ty else {
            return Ok(None);
        };
        let Some(names) = self.ctx.union_method_calls(expr.id) else {
            return Ok(None);
        };
        if names.is_empty() || names.len() != members.len() {
            return Ok(None);
        }

        // The member's bytes sit past the index.
        let payload = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: payload,
            rvalue: MirRValue::Field {
                base: obj_op.clone(),
                field_index: 0,
                byte_offset: Some(rask_layout::payload_offset_of(obj_ty, self.ctx.target())),
                access: FieldAccess::InPlace(8),
            },
        }));
        let member = self.emit_enum_tag(obj_op.clone());

        // The checker typed the call, so the result slot is known before any arm
        // is built — the arms only have to agree with it, which ER4 guarantees.
        let ret_ty = self
            .ctx
            .lookup_node_type(expr.id)
            .unwrap_or(MirType::Buffer);
        let result = self.builder.alloc_temp(ret_ty.clone());

        let merge_block = self.builder.create_block();
        let arm_blocks: Vec<crate::BlockId> =
            names.iter().map(|_| self.builder.create_block()).collect();
        let cases: Vec<(u64, crate::BlockId)> = arm_blocks
            .iter()
            .enumerate()
            .map(|(i, b)| (i as u64, *b))
            .collect();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: MirOperand::Local(member),
            cases,
            // Member 0's arm, not `unreachable`: the index is written by the
            // compiler at every production site, so an out-of-range one is a
            // compiler bug, and trapping on it would turn that into a SIGILL
            // with nothing to read.
            default: arm_blocks[0],
        }));

        for (i, name) in names.iter().enumerate() {
            self.builder.switch_to_block(arm_blocks[i]);
            let mut args = vec![MirOperand::Local(payload)];
            args.extend(all_args.iter().skip(1).cloned());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(result),
                func: self.ctx.call_ref(name.clone()),
                args,
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));
        }

        self.builder.switch_to_block(merge_block);
        Ok(Some((MirOperand::Local(result), ret_ty)))
    }

    /// `local == k` as a fresh bool temp.
    pub(super) fn emit_eq_const(&mut self, local: crate::LocalId, k: i64) -> crate::LocalId {
        let result = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Eq,
                left: MirOperand::Local(local),
                right: MirOperand::Constant(MirConst::Int(k)),
            },
        }));
        result
    }

    pub(super) fn emit_enum_tag(&mut self, value: MirOperand) -> crate::LocalId {
        let tag = self.builder.alloc_temp(MirType::U16);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tag,
            rvalue: MirRValue::EnumTag { value },
        }));
        tag
    }

    /// `a.compare(b)` on a number, char, bool, or fieldless enum → inline
    /// three-way compare (-1 / 0 / 1), the same shape the auto-derived struct
    /// `compare` emits.
    ///
    /// Neither has a `compare` anywhere: primitives have no runtime one, and the
    /// derive pass writes bodies only for structs and enums with payloads. The fallback for an
    /// unqualified `compare` is `string_compare`, so comparing two integers read
    /// their values as string pointers and dereferenced them. For an enum,
    /// declaration order is the ordering (`type.enums`/CO1), so comparing tags is
    /// the whole operation.
    fn try_lower_primitive_compare(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        if method != "compare" || args.len() != 1 {
            return Ok(None);
        }
        // Floats can't use the `<`/`>` chain below. Those operators are IEEE, so
        // NaN answers false to both and lands on Equal, and -0 vs +0 compares
        // equal — but `compare` is the *total* order (type.operators/ORD3),
        // where -0 < +0 and NaN sorts to an end. One call to the runtime's
        // total-order comparator instead.
        if matches!(obj_ty, MirType::F32 | MirType::F64) {
            let (rhs, _) = self.lower_expr(&args[0].expr)?;
            let result = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(result),
                func: FunctionRef::borrowing("rask_f64_compare_total"),
                args: vec![obj_op.clone(), rhs],
            }));
            // `rask_f64_compare_total` already answers in tag values (0/1/2),
            // unlike `string_compare`'s -1/0/1 — no shift here.
            return Ok(Some(self.wrap_ordering(MirOperand::Local(result))));
        }
        let scalar = matches!(
            obj_ty,
            MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
                | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
                | MirType::I128 | MirType::U128
                | MirType::F32 | MirType::F64
                | MirType::Char | MirType::Bool
        );
        // Only fieldless enums: a payload-carrying variant needs the payloads
        // compared too, which is the derive pass's job, not a tag compare.
        let fieldless_enum = match obj_ty {
            MirType::Enum(EnumLayoutId { id, .. }) => self
                .ctx
                .enum_layouts
                .get(*id as usize)
                .is_some_and(|l| l.variants.iter().all(|v| v.fields.is_empty())),
            _ => false,
        };
        if !scalar && !fieldless_enum {
            return Ok(None);
        }
        let (rhs, _) = self.lower_expr(&args[0].expr)?;
        let (obj_op, rhs) = if fieldless_enum {
            (
                MirOperand::Local(self.emit_enum_tag(obj_op.clone())),
                MirOperand::Local(self.emit_enum_tag(rhs)),
            )
        } else {
            (obj_op.clone(), rhs)
        };
        let obj_op = &obj_op;
        let result = self.builder.alloc_temp(MirType::I64);

        let lt_cond = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: lt_cond,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: obj_op.clone(),
                right: rhs.clone(),
            },
        }));

        let less_block = self.builder.create_block();
        let not_less_block = self.builder.create_block();
        let greater_block = self.builder.create_block();
        let equal_block = self.builder.create_block();
        let done_block = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(lt_cond),
            then_block: less_block,
            else_block: not_less_block,
        }));

        self.builder.switch_to_block(less_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(rask_stdlib::ORDERING_LESS))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));

        self.builder.switch_to_block(not_less_block);
        let gt_cond = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: gt_cond,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Gt,
                left: obj_op.clone(),
                right: rhs,
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(gt_cond),
            then_block: greater_block,
            else_block: equal_block,
        }));

        self.builder.switch_to_block(greater_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(rask_stdlib::ORDERING_GREATER))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));

        self.builder.switch_to_block(equal_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: result,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(rask_stdlib::ORDERING_EQUAL))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_block }));

        self.builder.switch_to_block(done_block);
        Ok(Some(self.wrap_ordering(MirOperand::Local(result))))
    }

    fn try_lower_string_compare(
        &mut self,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // String comparison operators: route to string_lt, string_ge, etc.
        let is_string_obj = matches!(obj_ty, MirType::Buffer) || self.ctx.lookup_raw_type(object.id)
            .map(|ty| matches!(&*ty, rask_types::Type::String))
            .unwrap_or(false);
        // `compare` answers with an Ordering, not the C runtime's -1/0/1
        // (ORD1). The tags run Less, Equal, Greater, so the shift is +1.
        if is_string_obj && args.len() == 1 && method == "compare" {
            let (rhs, _) = self.lower_expr(&args[0].expr)?;
            let raw = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(raw),
                func: FunctionRef::borrowing("rask_string_compare"),
                args: vec![obj_op.clone(), rhs],
            }));
            let tag = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: tag,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Add,
                    left: MirOperand::Local(raw),
                    right: MirOperand::Constant(MirConst::Int(rask_stdlib::ORDERING_EQUAL)),
                },
            }));
            return Ok(Some(self.wrap_ordering(MirOperand::Local(tag))));
        }
        if is_string_obj && args.len() == 1 {
            let string_cmp_fn = match method.as_str() {
                "eq" => Some("rask_string_eq"),
                "lt" => Some("rask_string_lt"),
                "gt" => Some("rask_string_gt"),
                "le" => Some("rask_string_le"),
                "ge" => Some("rask_string_ge"),
                _ => None,
            };
            if let Some(func_name) = string_cmp_fn {
                let (rhs, _) = self.lower_expr(&args[0].expr)?;
                let result_local = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: FunctionRef::borrowing(func_name),
                    args: vec![obj_op.clone(), rhs],
                }));
                return Ok(Some((MirOperand::Local(result_local), MirType::Bool)));
            }
        }
        Ok(None)
    }

    /// `concat()` string concatenation from interpolation.
    fn try_lower_string_concat(
        &mut self,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // concat(): string concatenation from interpolation
        if method == "__concat" && args.len() == 1 && matches!(obj_ty, MirType::Buffer) {
            let (arg_op, _) = self.lower_expr(&args[0].expr)?;
            let result_local = self.builder.alloc_temp(MirType::Buffer);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(result_local),
                func: FunctionRef::reading("rask_string_concat").writing_string(),
                args: vec![obj_op.clone(), arg_op],
            }));
            return Ok(Some((MirOperand::Local(result_local), MirType::Buffer)));
        }
        Ok(None)
    }

    /// `x.debug()` and `{x:debug}`: the type's own `debug` when it writes one
    /// (std.fmt/G3, G4), else the derived rendering. The checker records
    /// both as a call to `debug`, so the body is the call's.
    fn lower_debug(
        &mut self,
        call: &Expr,
        object: &Expr,
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<MirOperand, LoweringError> {
        if let Some(own) = self.ctx.method_call(call.id).map(super::resolved_callee) {
            let dst = self.builder.alloc_temp(MirType::Buffer);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(dst),
                func: self.ctx.call_ref(own),
                args: vec![obj_op.clone()],
            }));
            return Ok(MirOperand::Local(dst));
        }
        let decl = self.ctx.node_types.get(&object.id).map(std::borrow::Cow::into_owned);
        self.debug_render_value(obj_op, obj_ty, decl.as_ref(), &no_links())
    }

    /// Derived `Debug` for a struct or enum: the layout, written into `sink`.
    ///
    /// `Point(x: 1, y: 2)` for a struct, `Shape.Circle(1.5)` for an enum
    /// variant with a payload, `Shape.Empty` for one without. Strings and chars
    /// come out quoted, which is the whole reason `{:debug}` exists next to
    /// `{}` (std.fmt/G2, G4).
    ///
    /// The field names are constants and each field is written by its own
    /// type; a struct or enum field is held back in the sink for its type's
    /// renderer (`debug_defer`).
    ///
    /// `links` counts the links followed to get here (`debug_emit`).
    /// `false` when the type has no layout.
    fn lower_derived_debug(
        &mut self,
        sink: &MirOperand,
        obj_op: &MirOperand,
        obj_ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<bool, LoweringError> {
        match obj_ty {
            MirType::Struct(id) => {
                let Some(layout) = self.ctx.struct_layouts.get(id.id as usize).cloned() else {
                    return Ok(false);
                };
                let name = self.written_layout_name(&layout.name, layout.key.as_ref());
                // A generic struct's field declared as a type parameter has
                // only a placeholder in the layout; the checker's type says
                // what it holds.
                let instantiated = decl.and_then(|d| self.struct_fields_of(d));
                let mut pending = format!("{}(", name);
                // Declaration order, read from each field's layout slot:
                // `@layout(Rask)` sorts the slots by alignment (#2922).
                let ordered: Vec<(usize, rask_layout::FieldLayout)> = layout
                    .fields_in_declaration_order()
                    .into_iter()
                    .map(|(i, f)| (i, f.clone()))
                    .collect();
                for (n, (i, f)) in ordered.iter().enumerate() {
                    if n > 0 {
                        pending.push_str(", ");
                    }
                    pending.push_str(&format!("{}: ", f.name));
                    let field_decl = instantiated
                        .as_ref()
                        .and_then(|fs| fs.iter().find(|(n, _)| *n == f.name))
                        .map(|(_, t)| t.clone())
                        .unwrap_or_else(|| f.ty.clone());
                    let field_ty = if f.is_type_param {
                        self.ctx.type_to_mir(&field_decl)
                    } else {
                        self.ctx.type_to_mir(&f.ty)
                    };
                    let field = self.builder.alloc_temp(field_ty.clone());
                    self.read_layout_field(field, obj_op.clone(), *i as u32, f, &field_ty, f.offset);
                    self.debug_flush(sink, &mut pending);
                    self.debug_emit(sink, &MirOperand::Local(field), &field_ty, Some(&field_decl), links)?;
                }
                pending.push(')');
                self.debug_flush(sink, &mut pending);
                Ok(true)
            }
            MirType::Enum(id) => {
                let Some(layout) = self.ctx.enum_layouts.get(id.id as usize).cloned() else {
                    return Ok(false);
                };
                // One block per variant, each writing its own text. The tag at
                // its own width: a word read took the payload's first bytes
                // along with it.
                let tag = self.emit_enum_tag(obj_op.clone());
                let merge = self.builder.create_block();
                let arms: Vec<crate::BlockId> =
                    layout.variants.iter().map(|_| self.builder.create_block()).collect();
                let cases: Vec<(u64, crate::BlockId)> = layout
                    .variants
                    .iter()
                    .zip(&arms)
                    .map(|(v, b)| (v.tag, *b))
                    .collect();
                let default = arms.first().copied().unwrap_or(merge);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
                    value: MirOperand::Local(tag),
                    cases,
                    default,
                }));

                let name = self.written_layout_name(&layout.name, layout.key.as_ref());
                for (vi, variant) in layout.variants.iter().enumerate() {
                    self.builder.switch_to_block(arms[vi]);
                    let mut pending = format!("{}.{}", name, variant.name);
                    if !variant.fields.is_empty() {
                        pending.push('(');
                        for (fi, f) in variant.fields.iter().enumerate() {
                            if fi > 0 {
                                pending.push_str(", ");
                            }
                            if !rask_ast::decl::is_positional_field_name(&f.name) {
                                pending.push_str(&format!("{}: ", f.name));
                            }
                            // A payload declared as a type parameter has only a
                            // placeholder in the shared layout: read it at the
                            // type the checker's `decl` gives it.
                            let field_ty = self
                                .ctx
                                .variant_payload_mir(decl, &variant.name, fi)
                                .unwrap_or_else(|| self.ctx.type_to_mir(&f.ty));
                            let field_decl = self
                                .ctx
                                .variant_payload_type(decl, &variant.name, fi)
                                .unwrap_or_else(|| f.ty.clone());
                            let field = self.builder.alloc_temp(field_ty.clone());
                            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                dst: field,
                                rvalue: MirRValue::Field {
                                    base: obj_op.clone(),
                                    field_index: fi as u32,
                                    byte_offset: Some(variant.payload_offset + f.offset),
                                    access: FieldAccess::for_field(&field_ty, f.size),
                                },
                            }));
                            self.debug_flush(sink, &mut pending);
                            self.debug_emit(sink, &MirOperand::Local(field), &field_ty, Some(&field_decl), links)?;
                        }
                        pending.push(')');
                    }
                    self.debug_flush(sink, &mut pending);
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                        target: merge,
                    }));
                }

                self.builder.switch_to_block(merge);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// The field a struct reads as (type.reads-as/RA1): its index in the
    /// layout, and the field.
    fn reads_as_field(&self, ty: &MirType) -> Option<(usize, rask_layout::FieldLayout)> {
        let MirType::Struct(id) = ty else { return None };
        let layout = self.ctx.struct_layouts.get(id.id as usize)?;
        let key = layout.key.as_ref()?;
        let Some(rask_types::TypeDef::Struct { reads_as: Some(name), .. }) = self.ctx.type_defs.get(key.id) else {
            return None;
        };
        layout.fields.iter().enumerate().find(|(_, f)| &f.name == name).map(|(i, f)| (i, f.clone()))
    }

    /// The `debug` a struct or enum writes for itself
    /// (`rask_mono::MonoProgram::own_debugs`). By the checker's type: a
    /// generic declaration's instances share one layout, and each has its
    /// own `debug`. Without one, a layout made for a type with no type
    /// arguments still names it.
    fn own_debug(&self, ty: &MirType, decl: Option<&rask_types::Type>) -> Option<crate::FuncId> {
        if self.ctx.own_debugs.is_empty() {
            return None;
        }
        // A newtype is laid out as what it wraps, which can be anything.
        if !matches!(ty, MirType::Struct(_) | MirType::Enum(_)) && !decl.is_some_and(|d| self.is_newtype(d)) {
            return None;
        }
        let decl = match decl {
            Some(t) => t.clone(),
            None => {
                let key = match ty {
                    MirType::Struct(id) => self.ctx.struct_layouts.get(id.id as usize)?.key.as_ref(),
                    MirType::Enum(id) => self.ctx.enum_layouts.get(id.id as usize)?.key.as_ref(),
                    _ => None,
                }?;
                if !key.args.is_empty() {
                    return None;
                }
                rask_types::Type::Named(key.id)
            }
        };
        self.ctx.own_debugs.get(&self.ctx.type_defs.resolve_type_names(&decl)).copied()
    }

    /// A type's name as the program wrote it, for a printed value: the
    /// declaration's name, whichever instance's layout is being read. A
    /// program type sharing a stdlib type's name is laid out under a symbol
    /// of its own and prints as written.
    fn written_layout_name(&self, layout_name: &str, key: Option<&rask_layout::LayoutKey>) -> String {
        key.map_or_else(|| layout_name.to_string(), |k| self.ctx.type_defs.written_type_name(k.id))
    }

    /// `{:debug}` text for a value. A scalar or a string renders with one
    /// call. Anything that can hold a struct or enum is written into a sink
    /// (`rask_debug_open`), which holds each nested struct or enum back and
    /// renders it a level at a time, so a value as deep as a long list
    /// renders without a native frame per level (#2921).
    ///
    /// `decl` is the checked type when the caller has it. A Vec is `Ptr` by the
    /// time MIR sees it, so the element type only survives here — without it a
    /// Vec field printed the *address* of its buffer as an integer, which is
    /// how `Holder { items: 609538720 }` came out where the interpreter says
    /// `Holder { items: [1, 2] }`.
    pub(super) fn debug_render_value(
        &mut self,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<MirOperand, LoweringError> {
        match self.debug_newtype(op, ty, decl) {
            Some(NewtypeDebug::Own(text)) => return Ok(text),
            Some(NewtypeDebug::Wraps(wraps)) => return self.debug_render_value(op, ty, Some(&wraps), links),
            None => {}
        }
        if let Some((field, field_ty, field_decl)) = self.debug_read_through(op, ty, decl) {
            return self.debug_render_value(&MirOperand::Local(field), &field_ty, Some(&field_decl), links);
        }
        if let Some(text) = self.debug_leaf(op, ty, decl) {
            return Ok(text);
        }
        let sink = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(sink),
            func: FunctionRef::reading("rask_debug_open"),
            args: vec![],
        }));
        let sink = MirOperand::Local(sink);
        self.debug_emit(&sink, op, ty, decl, links)?;
        let text = self.builder.alloc_temp(MirType::Buffer);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(text),
            func: FunctionRef::borrowing("rask_debug_close").writing_string(),
            args: vec![sink],
        }));
        Ok(MirOperand::Local(text))
    }

    /// A newtype renders through its own `debug`, else as what it wraps: its
    /// bytes are the wrapped value's, so only the checked type changes.
    /// `None` when `decl` isn't a newtype.
    fn debug_newtype(
        &mut self,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
    ) -> Option<NewtypeDebug> {
        let decl = decl.filter(|d| self.is_newtype(d))?;
        if let Some(own) = self.own_debug(ty, Some(decl)) {
            let dst = self.builder.alloc_temp(MirType::Buffer);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(dst),
                func: self.ctx.call_func(own),
                args: vec![op.clone()],
            }));
            return Some(NewtypeDebug::Own(MirOperand::Local(dst)));
        }
        self.ctx.type_defs.newtype_wraps(decl).map(NewtypeDebug::Wraps)
    }

    /// A struct that reads as one of its fields renders as that field
    /// (type.reads-as/RA2): `{s.trim():debug}` reads through to the text, and
    /// a slice held anywhere else renders the same way. Its own `debug` wins
    /// (std.fmt/G3). The field, read out, with its MIR and checked types.
    fn debug_read_through(
        &mut self,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
    ) -> Option<(crate::LocalId, MirType, rask_types::Type)> {
        if self.own_debug(ty, decl).is_some() {
            return None;
        }
        let (i, f) = self.reads_as_field(ty)?;
        let field_decl = if f.is_type_param {
            decl.and_then(|d| self.struct_fields_of(d))
                .and_then(|fs| fs.into_iter().find(|(n, _)| *n == f.name))
                .map_or_else(|| f.ty.clone(), |(_, t)| t)
        } else {
            f.ty.clone()
        };
        let field_ty = self.ctx.type_to_mir(&field_decl);
        let field = self.builder.alloc_temp(field_ty.clone());
        self.read_layout_field(field, op.clone(), i as u32, &f, &field_ty, f.offset);
        Some((field, field_ty, field_decl))
    }

    /// The text of a value that holds nothing rendered on its own: a scalar,
    /// a string, a type with its own `debug`, a Vec the runtime reads a slot
    /// at a time. `None` for anything that holds values rendered in turn.
    fn debug_leaf(
        &mut self,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
    ) -> Option<MirOperand> {
        let call = |this: &mut Self, func: FunctionRef, args: Vec<MirOperand>| {
            let dst = this.builder.alloc_temp(MirType::Buffer);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(dst),
                func,
                args,
            }));
            MirOperand::Local(dst)
        };
        let elided = || MirOperand::Constant(MirConst::String("…".to_string()));

        Some(match ty {
            // Text renders quoted, bytes as the literal that makes it
            // (std.bytes/BY6). The buffer is the same either way; the checker
            // says which.
            MirType::Buffer => {
                let text = decl.is_none_or(|d| self.ctx.is_text(d));
                let render = if text { "rask_string_debug" } else { "rask_bytes_debug" };
                call(self, FunctionRef::borrowing(render).writing_string(), vec![op.clone()])
            }
            MirType::Char => call(self, FunctionRef::borrowing("rask_char_debug").writing_string(), vec![op.clone()]),
            // A box renders through the `debug` its vtable holds: the boxed
            // type's own, or the one the compiler writes for it. Rendering the
            // box itself has nothing to read, and printed `…` (#2407).
            MirType::InterfaceObject { interface_name } => {
                let slot = self
                    .ctx
                    .interface_methods
                    .get(interface_name)
                    .and_then(|ms| ms.iter().position(|m| m == "debug"));
                let Some(idx) = slot else { return Some(elided()) };
                let obj = match op {
                    MirOperand::Local(id) => *id,
                    other => {
                        let tmp = self.builder.alloc_temp(ty.clone());
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: tmp,
                            rvalue: MirRValue::Use(other.clone()),
                        }));
                        tmp
                    }
                };
                let dst = self.builder.alloc_temp(MirType::Buffer);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::InterfaceCall {
                    dst: Some(dst),
                    interface_object: obj,
                    method_name: "debug".to_string(),
                    vtable_offset: crate::vtable_layout::method_offset(idx),
                    args: vec![],
                    mutated: vec![],
                    taken: vec![],
                    takes_receiver: false,
                }));
                MirOperand::Local(dst)
            }
            // A type that writes its own `debug` renders through it, here as
            // when it is the whole value (std.fmt/G3, G6). Monomorphization
            // queued the body for every type a derived debug reaches (#2420).
            MirType::Struct(_) | MirType::Enum(_) if self.own_debug(ty, decl).is_some() => {
                let own = self.own_debug(ty, decl).expect("checked by the guard");
                call(self, self.ctx.call_func(own), vec![op.clone()])
            }
            MirType::Struct(_)
            | MirType::Enum(_)
            | MirType::Tuple(_)
            | MirType::Array { .. }
            | MirType::SimdVector { .. }
            | MirType::Option(_)
            | MirType::Result { .. }
            | MirType::Union(_)
            | MirType::Link(_)
            | MirType::Heap(_) => return None,
            // A Vec, or anything else that reached MIR as a bare pointer. The
            // element kind decides how the runtime reads a slot, and when the
            // element isn't one of those kinds there is nothing honest to print
            // element by element — `[…]` says that, where the old fallthrough
            // said `609538720`.
            MirType::Ptr | MirType::Container(_) => {
                if let Some(kind) = decl.and_then(|d| self.debug_vec_elem_kind(d)) {
                    return Some(call(
                        self,
                        FunctionRef::borrowing("rask_vec_debug").writing_string(),
                        vec![op.clone(), MirOperand::Constant(MirConst::Int(kind))],
                    ));
                }
                if decl.and_then(|d| self.debug_vec_walk(d)).is_some()
                    || decl.and_then(|d| self.map_kv_of_checker_type(d)).is_some()
                {
                    return None;
                }
                // Shape without contents, when the shape is at least known:
                // a Map whose key or value type didn't survive to here.
                match decl.and_then(|d| self.ctx.lang_of(d)) {
                    Some(rask_types::LangItem::Vec) => MirOperand::Constant(MirConst::String("[…]".to_string())),
                    Some(rask_types::LangItem::Map) => MirOperand::Constant(MirConst::String("{…}".to_string())),
                    _ => elided(),
                }
            }
            MirType::I64 | MirType::I32 | MirType::I16 | MirType::I8 => {
                call(self, FunctionRef::borrowing("rask_i64_to_string").writing_string(), vec![op.clone()])
            }
            MirType::U64 | MirType::U32 | MirType::U16 | MirType::U8 => {
                call(self, FunctionRef::borrowing("rask_u64_to_string").writing_string(), vec![op.clone()])
            }
            MirType::I128 => call(self, FunctionRef::borrowing("rask_i128_to_string").writing_string(), vec![op.clone()]),
            MirType::U128 => call(self, FunctionRef::borrowing("rask_u128_to_string").writing_string(), vec![op.clone()]),
            MirType::F64 => call(self, FunctionRef::borrowing("rask_f64_to_string").writing_string(), vec![op.clone()]),
            MirType::F32 => call(self, FunctionRef::borrowing("rask_f32_to_string").writing_string(), vec![op.clone()]),
            MirType::Bool => call(self, FunctionRef::borrowing("rask_bool_to_string").writing_string(), vec![op.clone()]),
            // Handles, slices, function pointers. Each is a machine word or a
            // fat pointer with no rendering of its own; printing the word was
            // the bug, so say nothing instead.
            _ => elided(),
        })
    }

    /// A Vec whose elements the runtime can't read a slot at a time — of
    /// structs, of tuples, of Vecs — walked here instead, one element per
    /// iteration: its element's MIR and checked types.
    ///
    /// An element that lives in its slot — a struct, an enum, a tuple — a box
    /// or link, one word that renders as what it points at (`Link<T>?` too,
    /// the same word with null for none), or one that is itself a container,
    /// which reaches MIR as a bare pointer and renders through the same path
    /// one level down.
    fn debug_vec_walk<'t>(&self, decl: &'t rask_types::Type) -> Option<(MirType, Option<&'t rask_types::Type>)> {
        if self.debug_vec_elem_kind(decl).is_some() {
            return None;
        }
        let elem_ty = self.vec_elem_of_checker_type(decl)?;
        let elem_decl = self.vec_elem_decl(decl);
        let walkable = elem_ty.passed_by_address()
            || elem_decl.is_some_and(|d| self.is_newtype(d))
            || matches!(elem_ty, MirType::Heap(_) | MirType::Link(_))
            || matches!(&elem_ty, MirType::Option(inner) if inner.niche_none().is_some())
            || matches!(
                elem_decl.and_then(|d| self.ctx.lang_of(d)),
                Some(rask_types::LangItem::Vec | rask_types::LangItem::Map)
            );
        walkable.then_some((elem_ty, elem_decl))
    }

    /// Write `text` into the sink.
    fn debug_put(&mut self, sink: &MirOperand, text: MirOperand) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::borrowing("rask_debug_text"),
            args: vec![sink.clone(), text],
        }));
    }

    /// Write the literal text gathered so far, as one call.
    fn debug_flush(&mut self, sink: &MirOperand, pending: &mut String) {
        if !pending.is_empty() {
            let text = std::mem::take(pending);
            self.debug_put(sink, MirOperand::Constant(MirConst::String(text)));
        }
    }

    /// Write a value's `{:debug}` text into `sink` (`debug_render_value`).
    fn debug_emit(
        &mut self,
        sink: &MirOperand,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        // A rack can link back to a node already printed, so following links
        // stops after this many; owned values can't cycle and render whole.
        const MAX_LINKS: i64 = 4;

        match self.debug_newtype(op, ty, decl) {
            Some(NewtypeDebug::Own(text)) => {
                self.debug_put(sink, text);
                return Ok(());
            }
            Some(NewtypeDebug::Wraps(wraps)) => {
                let decl = decl.expect("only a checked type is a newtype");
                let key: super::DebugKey = (ty.clone(), Some(self.ctx.type_defs.resolve_type_names(decl)));
                if self.debug_newtypes_open.contains(&key) {
                    return self.debug_defer_newtype(sink, op, &key, &wraps, links);
                }
                self.debug_newtypes_open.push(key);
                let done = self.debug_emit(sink, op, ty, Some(&wraps), links);
                self.debug_newtypes_open.pop();
                return done;
            }
            None => {}
        }
        if let Some((field, field_ty, field_decl)) = self.debug_read_through(op, ty, decl) {
            return self.debug_emit(sink, &MirOperand::Local(field), &field_ty, Some(&field_decl), links);
        }
        if let Some(text) = self.debug_leaf(op, ty, decl) {
            self.debug_put(sink, text);
            return Ok(());
        }
        match ty {
            MirType::Struct(_) | MirType::Enum(_) => self.debug_defer(sink, op, ty, decl, links),
            MirType::Tuple(fields) => self.debug_emit_tuple(sink, op, fields, decl, links),
            // An array's length is part of its type, so the elements unroll at
            // compile time — no runtime helper, no loop, and it works for an
            // element the helper can't read (a tuple, a struct). `[1, 2, 3]`
            // used to render as a bare `…` on native and `[1, 2, 3]` on the
            // interpreter.
            MirType::Array { elem, len } | MirType::SimdVector { elem, lanes: len } => {
                self.debug_emit_array(sink, op, elem, *len, decl, links)
            }
            MirType::Ptr | MirType::Container(_) => {
                let decl = decl.expect("debug_leaf renders a container with no checked type");
                if let Some((elem_ty, elem_decl)) = self.debug_vec_walk(decl) {
                    return self.debug_emit_vec_loop(sink, op, &elem_ty, elem_decl, links);
                }
                // A Map, walked through the (key, value) pairs `Map_entries`
                // builds.
                let (k, v) = self
                    .map_kv_of_checker_type(decl)
                    .expect("debug_leaf renders a container it can't walk");
                self.debug_emit_map(sink, op, &k, &v, Some(decl), links)
            }
            MirType::Option(_) | MirType::Result { .. } | MirType::Union(_) => {
                self.debug_emit_wrapper(sink, op, ty, decl, links)
            }
            // A link is the node's address (mem.racks/RK2), so it renders as
            // the node, as the interpreter prints it. A rack can link back to
            // a node already printed, so after `MAX_LINKS` links in a row the
            // node renders as `…`. The count is a runtime value: the node's
            // renderer is one function, called at every depth.
            // A node with its own `debug` renders through it, and one that
            // reads as a field as that field, as it would on its own.
            MirType::Link(sid) => {
                let node = MirType::Struct(*sid);
                let node_decl = decl.and_then(|d| match d {
                    rask_types::Type::Generic { args, .. } | rask_types::Type::UnresolvedGeneric { args, .. } => {
                        args.first().map(|rask_types::GenericArg::Type(t)| t.as_ref())
                    }
                    _ => None,
                });
                if self.own_debug(&node, node_decl).is_some() || self.reads_as_field(&node).is_some() {
                    return self.debug_emit(sink, op, &node, node_decl, links);
                }
                let next = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: next,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Add,
                        left: links.clone(),
                        right: MirOperand::Constant(MirConst::Int(1)),
                    },
                }));
                let follow = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: follow,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Lt,
                        left: MirOperand::Local(next),
                        right: MirOperand::Constant(MirConst::Int(MAX_LINKS)),
                    },
                }));
                let node_block = self.builder.create_block();
                let cut_block = self.builder.create_block();
                let merge = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(follow),
                    then_block: node_block,
                    else_block: cut_block,
                }));
                self.builder.switch_to_block(node_block);
                self.debug_defer(sink, op, &node, node_decl, &MirOperand::Local(next))?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
                self.builder.switch_to_block(cut_block);
                self.debug_put(sink, MirOperand::Constant(MirConst::String("…".to_string())));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
                self.builder.switch_to_block(merge);
                Ok(())
            }
            // A box renders as what it holds (std.fmt/G6), so a list built of
            // `Heap<List>` prints every cell.
            MirType::Heap(inner) => {
                let inner_decl = decl.and_then(|d| match d {
                    rask_types::Type::Generic { args, .. } | rask_types::Type::UnresolvedGeneric { args, .. } => {
                        args.first().map(|rask_types::GenericArg::Type(t)| t.as_ref())
                    }
                    _ => None,
                });
                // An aggregate is passed by its address, which the box is.
                // Anything else is read out of the block.
                if inner.passed_by_address() {
                    return self.debug_emit(sink, op, inner, inner_decl, links);
                }
                let value = self.builder.alloc_temp((**inner).clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: value,
                    rvalue: MirRValue::Deref(op.clone()),
                }));
                self.debug_emit(sink, &MirOperand::Local(value), inner, inner_decl, links)
            }
            _ => unreachable!("debug_leaf renders {ty:?}"),
        }
    }

    /// A struct or enum without a `debug` of its own, held back in the sink
    /// for its type's renderer (`debug_render_function`, one per type) with a
    /// copy of its bytes. The sink renders it after the text before it, a
    /// level at a time, so a type that holds itself (`Expr.Call(string,
    /// Vec<Expr>)`) renders as deep as the value goes (#2897) without a
    /// native frame per level (#2921). The value it points into lives until
    /// the text is done, so the copy only borrows.
    fn debug_defer(
        &mut self,
        sink: &MirOperand,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        let key: super::DebugKey = (ty.clone(), decl.map(|d| self.ctx.type_defs.resolve_type_names(d)));
        let id = match self.debug_renderers.iter().find(|(k, _)| *k == key).map(|(_, f)| *f) {
            Some(id) => id,
            None => self.debug_render_function(&key)?,
        };
        let render = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: render,
            rvalue: MirRValue::FuncAddr(crate::Callee::Func(id)),
        }));
        let size = rask_layout::size_of(ty, self.ctx.target()) as i64;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::borrowing("rask_debug_defer"),
            args: vec![
                sink.clone(),
                MirOperand::Local(render),
                op.clone(),
                MirOperand::Constant(MirConst::Int(size)),
                links.clone(),
            ],
        }));
        Ok(())
    }

    /// `func(value: borrow T, links: i64, sink)`, `T`'s derived rendering
    /// written into `sink`; `links` counts the links followed to reach the
    /// value. Registered before its body is lowered, so the body's own `T`s
    /// refer to it.
    fn debug_render_function(&mut self, key: &super::DebugKey) -> Result<crate::FuncId, LoweringError> {
        let (ty, decl) = key;
        let name = format!("{}__debug_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;
        let id = self.ctx.fresh_func();
        self.debug_renderers.push((key.clone(), id));
        let mut wb = crate::builder::BlockBuilder::new(id, name, MirType::Void);
        let param = wb.add_param("__value".to_string(), ty.clone(), rask_ast::ty::ParamMode::Borrow);
        let links = wb.add_param("__links".to_string(), MirType::I64, rask_ast::ty::ParamMode::Borrow);
        let sink = wb.add_param("__sink".to_string(), MirType::I64, rask_ast::ty::ParamMode::Borrow);
        let saved = std::mem::replace(&mut self.builder, wb);
        let done = self.lower_derived_debug(
            &MirOperand::Local(sink),
            &MirOperand::Local(param),
            ty,
            decl.as_ref(),
            &MirOperand::Local(links),
        );
        let mut wb = std::mem::replace(&mut self.builder, saved);
        if !done? {
            return Err(LoweringError::InvalidConstruct(format!("{{:debug}}: no layout for {ty:?}")));
        }
        wb.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: None }));
        self.synthesized_functions.push(wb.finish());
        Ok(id)
    }

    /// A newtype that holds itself (`type Tree = Vec<Tree>`), held back in
    /// the sink for its renderer like a struct is (`debug_defer`), so it
    /// renders as deep as the value goes without a native frame per level.
    /// The sink hands a renderer the address of its copy, so a value that
    /// isn't passed by address is put in a slot and the slot's address given.
    fn debug_defer_newtype(
        &mut self,
        sink: &MirOperand,
        op: &MirOperand,
        key: &super::DebugKey,
        wraps: &rask_types::Type,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        let ty = &key.0;
        let id = self.debug_newtype_function(key, wraps)?;
        let addr = if ty.passed_by_address() {
            op.clone()
        } else {
            let slot = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: slot,
                rvalue: MirRValue::Use(op.clone()),
            }));
            let addr = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: addr,
                rvalue: MirRValue::Ref(slot),
            }));
            MirOperand::Local(addr)
        };
        let render = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: render,
            rvalue: MirRValue::FuncAddr(crate::Callee::Func(id)),
        }));
        let size = rask_layout::size_of(ty, self.ctx.target()) as i64;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::borrowing("rask_debug_defer"),
            args: vec![
                sink.clone(),
                MirOperand::Local(render),
                addr,
                MirOperand::Constant(MirConst::Int(size)),
                links.clone(),
            ],
        }));
        Ok(())
    }

    /// `func(value, links: i64, sink)` for a newtype that holds itself,
    /// writing it as what it wraps (`debug_newtypes_open`). `value` is the
    /// address of the sink's copy: the value itself when it is passed by
    /// address, else read out of it.
    fn debug_newtype_function(
        &mut self,
        key: &super::DebugKey,
        wraps: &rask_types::Type,
    ) -> Result<crate::FuncId, LoweringError> {
        if let Some(id) = self.debug_newtype_renderers.iter().find(|(k, _)| k == key).map(|(_, f)| *f) {
            return Ok(id);
        }
        let ty = &key.0;
        let name = format!("{}__debug_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;
        let id = self.ctx.fresh_func();
        self.debug_newtype_renderers.push((key.clone(), id));
        let mut wb = crate::builder::BlockBuilder::new(id, name, MirType::Void);
        let by_address = ty.passed_by_address();
        let param_ty = if by_address { ty.clone() } else { MirType::Ptr };
        let param = wb.add_param("__value".to_string(), param_ty, rask_ast::ty::ParamMode::Borrow);
        let links = wb.add_param("__links".to_string(), MirType::I64, rask_ast::ty::ParamMode::Borrow);
        let sink = wb.add_param("__sink".to_string(), MirType::I64, rask_ast::ty::ParamMode::Borrow);
        let saved = std::mem::replace(&mut self.builder, wb);
        let value = if by_address {
            param
        } else {
            let value = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: value,
                rvalue: MirRValue::Deref(MirOperand::Local(param)),
            }));
            value
        };
        let open = std::mem::replace(&mut self.debug_newtypes_open, vec![key.clone()]);
        let done = self.debug_emit(
            &MirOperand::Local(sink),
            &MirOperand::Local(value),
            ty,
            Some(wraps),
            &MirOperand::Local(links),
        );
        self.debug_newtypes_open = open;
        let mut wb = std::mem::replace(&mut self.builder, saved);
        done?;
        wb.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: None }));
        self.synthesized_functions.push(wb.finish());
        Ok(id)
    }

    /// `2.5`, `none`, `3`, `Fault.Bad` — a wrapper renders as what it holds
    /// (fmt/G6): a present optional as its payload, an absent one as `none`, a
    /// result as whichever side it is. The tag picks a block and each block
    /// writes its payload through `debug_emit`, so a struct, a Vec or another
    /// wrapper inside reads as it does anywhere else. A union err side is the
    /// same shape one level down: the member index picks the block.
    ///
    /// A niche option (`Link<T>?`) is one word with no tag: the null address
    /// is `none`, and the link itself has no rendering.
    fn debug_emit_wrapper(
        &mut self,
        sink: &MirOperand,
        op: &MirOperand,
        ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        let lit = |text: &str| MirOperand::Constant(MirConst::String(text.to_string()));

        if let MirType::Option(inner) = ty {
            if let Some(none_word) = inner.niche_none() {
                let is_none = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: is_none,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Eq,
                        left: op.clone(),
                        right: MirOperand::Constant(MirConst::Int(none_word)),
                    },
                }));
                let none_block = self.builder.create_block();
                let some_block = self.builder.create_block();
                let merge = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(is_none),
                    then_block: none_block,
                    else_block: some_block,
                }));
                self.builder.switch_to_block(none_block);
                self.debug_put(sink, lit("none"));
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
                self.builder.switch_to_block(some_block);
                // Under the link's own type: codegen places a `Field` on an
                // Option base relative to the payload, and this word has none.
                let link = self.builder.alloc_temp((**inner).clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: link,
                    rvalue: MirRValue::Use(op.clone()),
                }));
                self.debug_emit(sink, &MirOperand::Local(link), inner, None, links)?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
                self.builder.switch_to_block(merge);
                return Ok(());
            }
        }

        // The checked payload types, when the checker's type for the wrapper
        // is in hand: `T?` and `T or E` are both `Type::Result`.
        let (decl_ok, decl_err) = match decl {
            Some(rask_types::Type::Result { ok, err }) => (Some(ok.as_ref()), Some(err.as_ref())),
            _ => (None, None),
        };
        let decl_member = |i: usize| match decl {
            Some(rask_types::Type::Union(members)) => members.get(i),
            _ => None,
        };

        // One arm per tag value: the text it is when it holds nothing, and what
        // sits in the payload slot when it holds something, which renders as
        // itself.
        type Arm<'t> = (u64, String, Option<(MirType, Option<&'t rask_types::Type>)>);
        let arms: Vec<Arm> = match ty {
            MirType::Option(inner) => vec![
                (0, String::new(), Some(((**inner).clone(), decl_ok))),
                (1, "none".to_string(), None),
            ],
            MirType::Result { ok, err } => vec![
                (0, String::new(), Some(((**ok).clone(), decl_ok))),
                (1, String::new(), Some(((**err).clone(), decl_err))),
            ],
            MirType::Union(members) => members
                .iter()
                .enumerate()
                .map(|(i, m)| (i as u64, String::new(), Some((m.clone(), decl_member(i)))))
                .collect(),
            _ => unreachable!("debug_emit_wrapper on a non-wrapper {ty:?}"),
        };

        let tag = self.emit_enum_tag(op.clone());
        let merge = self.builder.create_block();
        let blocks: Vec<crate::BlockId> = arms.iter().map(|_| self.builder.create_block()).collect();
        let cases: Vec<(u64, crate::BlockId)> =
            arms.iter().zip(&blocks).map(|((t, _, _), b)| (*t, *b)).collect();
        let default = blocks.first().copied().unwrap_or(merge);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: MirOperand::Local(tag),
            cases,
            default,
        }));

        for ((_, empty, payload), block) in arms.into_iter().zip(blocks) {
            self.builder.switch_to_block(block);
            match payload {
                None => self.debug_put(sink, lit(&empty)),
                Some((payload_ty, payload_decl)) => {
                    let slot = self.builder.alloc_temp(payload_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: slot,
                        rvalue: self.payload_field(op.clone(), ty, &payload_ty),
                    }));
                    self.debug_emit(sink, &MirOperand::Local(slot), &payload_ty, payload_decl, links)?;
                }
            }
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
        }
        self.builder.switch_to_block(merge);
        Ok(())
    }

    /// The checked element type of a `Vec<T>`, for handing down to the
    /// element's own rendering.
    fn vec_elem_decl<'t>(&self, decl: &'t rask_types::Type) -> Option<&'t rask_types::Type> {
        match self.ctx.lang_args(decl, rask_types::LangItem::Vec)?.first()? {
            rask_types::GenericArg::Type(inner) => Some(inner),
        }
    }

    /// `[Point(x: 1, y: 2), …]` — a Vec walked one element at a time.
    ///
    /// The runtime's `rask_vec_debug` reads a slot at a time and switches on a
    /// kind code, which covers the scalars and strings; there is no code for
    /// "aggregate", because C can't walk a Rask struct layout. So the loop is
    /// here, where the element type is known and `debug_render_value` is the
    /// same renderer a struct field goes through.
    ///
    /// Elements are read with `rask_vec_get`, which hands back the address of the
    /// element in place for anything that lives in its slot — nothing is copied
    /// out, so nothing needs releasing afterwards.
    fn debug_emit_vec_loop(
        &mut self,
        sink: &MirOperand,
        vec_op: &MirOperand,
        elem_ty: &MirType,
        elem_decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        self.debug_put(sink, MirOperand::Constant(MirConst::String("[".to_string())));

        let len = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(len),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![vec_op.clone()],
        }));

        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let head = self.builder.create_block();
        let body = self.builder.create_block();
        let sep = self.builder.create_block();
        let elem_block = self.builder.create_block();
        let exit = self.builder.create_block();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        // head: more elements?
        self.builder.switch_to_block(head);
        let more = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: more,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(idx),
                right: MirOperand::Local(len),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(more),
            then_block: body,
            else_block: exit,
        }));

        // body: everything but the first element is preceded by a comma.
        self.builder.switch_to_block(body);
        let not_first = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: not_first,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Gt,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(not_first),
            then_block: sep,
            else_block: elem_block,
        }));

        self.builder.switch_to_block(sep);
        self.debug_put(sink, MirOperand::Constant(MirConst::String(", ".to_string())));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: elem_block }));

        // elem: read it in place, write it, step.
        self.builder.switch_to_block(elem_block);
        let elem = self.builder.alloc_temp(elem_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(elem),
            func: crate::runtime_ops::vec_index(),
            args: vec![vec_op.clone(), MirOperand::Local(idx)],
        }));
        self.debug_emit(sink, &MirOperand::Local(elem), elem_ty, elem_decl, links)?;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        self.builder.switch_to_block(exit);
        self.debug_put(sink, MirOperand::Constant(MirConst::String("]".to_string())));
        Ok(())
    }


    /// A folded `Map` const: the entries out of the blob and into a real map.
    ///
    /// There is no static hash table to emit — the runtime seeds its bucket
    /// layout per process, so the same entries land in different slots on every
    /// run. What the constant holds is the entries, and this puts them in a map
    /// at startup. That still saves the whole fold: no loop, no arithmetic, no
    /// intermediate values, just N inserts of data that is already in the
    /// binary (#1075).
    ///
    /// The blob is a `(K, V)` tuple per entry. `rask_vec_from_static` reads
    /// it as a Vec of those pairs, the same shape `Map_entries` hands back
    /// going the other way.
    pub(super) fn build_comptime_map(
        &mut self,
        blob: crate::LocalId,
        entries: usize,
        key_ty: MirType,
        val_ty: MirType,
        at: rask_ast::NodeId,
    ) -> Result<TypedOperand, LoweringError> {
        let pair_ty = MirType::Tuple(vec![key_ty.clone(), val_ty.clone()]);
        let val_offset = rask_layout::tuple_offsets(&[key_ty.clone(), val_ty.clone()], self.ctx.target())[1];
        let stride = rask_layout::size_of(&pair_ty, self.ctx.target());

        let pairs = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(pairs),
            func: FunctionRef::keeping("rask_vec_from_static", &[0]).handing_back("rask_vec_free"),
            args: vec![
                MirOperand::Local(blob),
                MirOperand::Constant(MirConst::Int(entries as i64)),
                MirOperand::Constant(MirConst::Int(stride as i64)),
                // The pairs are this loop's own and every string in them is a
                // literal with a sentinel refcount, so there is nothing for the
                // vector to retain or release.
                crate::elem_strs::elem(MirType::I64),
            ],
        }));

        let map_ty = MirType::Container(crate::types::ContainerKind::Map);
        let map = self.builder.alloc_temp(map_ty.clone());
        let (ctor, args) = self.internal_ctor("Map_new", &[key_ty.clone(), val_ty.clone()], Some(at))?;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(map),
            func: ctor,
            args,
        }));

        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let head = self.builder.create_block();
        let body = self.builder.create_block();
        let exit = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        self.builder.switch_to_block(head);
        let more = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: more,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(entries as i64)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(more),
            then_block: body,
            else_block: exit,
        }));

        self.builder.switch_to_block(body);
        let pair = self.builder.alloc_temp(pair_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(pair),
            func: crate::runtime_ops::vec_index(),
            args: vec![MirOperand::Local(pairs), MirOperand::Local(idx)],
        }));
        let key_local = self.builder.alloc_temp(key_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: key_local,
            rvalue: MirRValue::Field {
                base: MirOperand::Local(pair),
                field_index: 0,
                byte_offset: Some(0),
                access: FieldAccess::for_field(&key_ty, rask_layout::size_of(&key_ty, self.ctx.target())),
            },
        }));
        let val_local = self.builder.alloc_temp(val_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: val_local,
            rvalue: MirRValue::Field {
                base: MirOperand::Local(pair),
                field_index: 1,
                byte_offset: Some(val_offset),
                access: FieldAccess::for_field(&val_ty, rask_layout::size_of(&val_ty, self.ctx.target())),
            },
        }));
        // `Map_set`: nothing takes a displaced value, so the map releases it.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: crate::runtime_ops::map_set(),
            args: vec![
                MirOperand::Local(map),
                MirOperand::Local(key_local),
                MirOperand::Local(val_local),
            ],
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        self.builder.switch_to_block(exit);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::releasing("rask_vec_free"),
            args: vec![MirOperand::Local(pairs)],
        }));
        Ok((MirOperand::Local(map), map_ty))
    }

    /// `Map { "a": 1, "b": 2 }` — the entries, in sorted order.
    ///
    /// The order is the whole difficulty. A map's iteration order is
    /// unspecified and seeded per process (`std.collections`, determinism/D7),
    /// and *both* backends honour that — native from the hash seed mixed into
    /// bucket placement, the interpreter by sorting its entries against the
    /// same kind of seed. So there is no runtime order to print: walking the
    /// table would give a different answer on every run, which is worse in a
    /// debug print than the `{…}` it replaces.
    ///
    /// So the renderer imposes its own: sorted by key, which is the order a
    /// reader expects and the same one on both backends and every run. A key
    /// the runtime can't read a slot of — a struct, a tuple — has no ordering
    /// to sort on, so those entries are sorted by their rendered text instead.
    /// Still one fixed order, just not the key's.
    ///
    /// `Map_entries` hands back a Vec of `(key, value)` pairs laid out the way
    /// codegen lays out a tuple, so the pair is read with the same field
    /// projection `debug_emit_tuple` uses.
    ///
    /// With a key the runtime can sort, the entries are sorted first and
    /// written straight into the caller's sink, so a value that holds a map
    /// that holds such a value (`Tr { kids: Map<i64, Tr> }`) is held back on
    /// the sink's work stack like any other part, as deep as it goes (#2999).
    /// It used to be rendered to text through a sink of its own, one native
    /// frame per level, and overflowed the stack around 2000 levels.
    ///
    /// A key sorted by its rendered text needs each whole entry as text before
    /// anything is written, so those entries still render through their own
    /// sinks (`debug_map_text`).
    fn debug_emit_map(
        &mut self,
        sink: &MirOperand,
        map_op: &MirOperand,
        key_ty: &MirType,
        val_ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        let Some(key_kind) = Self::debug_elem_kind(key_ty) else {
            let text = self.debug_map_text(map_op, key_ty, val_ty, decl, links)?;
            self.debug_put(sink, text);
            return Ok(());
        };
        let (key_decl, val_decl) = self.debug_map_args(decl);
        let entries = self.emit_map_entries(map_op.clone(), key_ty, val_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::like("rask_vec_sort_scalar", "Vec_sort"),
            args: vec![
                MirOperand::Local(entries),
                MirOperand::Constant(MirConst::Int(key_kind)),
                MirOperand::Constant(MirConst::Int(rask_layout::size_of(key_ty, self.ctx.target()) as i64)),
            ],
        }));
        let len = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(len),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![MirOperand::Local(entries)],
        }));
        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));
        self.debug_put(sink, MirOperand::Constant(MirConst::String("Map {".to_string())));

        let head = self.builder.create_block();
        let body = self.builder.create_block();
        let first = self.builder.create_block();
        let sep = self.builder.create_block();
        let entry = self.builder.create_block();
        let exit = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        self.builder.switch_to_block(head);
        let more = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: more,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(idx),
                right: MirOperand::Local(len),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(more),
            then_block: body,
            else_block: exit,
        }));

        // `Map { 1: a, 2: b }`: a space before the first entry, a comma
        // before the rest.
        self.builder.switch_to_block(body);
        let not_first = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: not_first,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Gt,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(not_first),
            then_block: sep,
            else_block: first,
        }));
        self.builder.switch_to_block(first);
        self.debug_put(sink, MirOperand::Constant(MirConst::String(" ".to_string())));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: entry }));
        self.builder.switch_to_block(sep);
        self.debug_put(sink, MirOperand::Constant(MirConst::String(", ".to_string())));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: entry }));

        self.builder.switch_to_block(entry);
        let (key_slot, val_slot) = self.debug_map_pair(entries, idx, key_ty, val_ty);
        self.debug_emit(sink, &MirOperand::Local(key_slot), key_ty, key_decl, links)?;
        self.debug_put(sink, MirOperand::Constant(MirConst::String(": ".to_string())));
        self.debug_emit(sink, &MirOperand::Local(val_slot), val_ty, val_decl, links)?;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        // An empty map is `Map {}`, a filled one ends ` }`.
        self.builder.switch_to_block(exit);
        let filled_end = self.builder.create_block();
        let merge = self.builder.create_block();
        let filled = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: filled,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Gt,
                left: MirOperand::Local(len),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(filled),
            then_block: filled_end,
            else_block: merge,
        }));
        self.builder.switch_to_block(filled_end);
        self.debug_put(sink, MirOperand::Constant(MirConst::String(" ".to_string())));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));
        self.builder.switch_to_block(merge);
        self.debug_put(sink, MirOperand::Constant(MirConst::String("}".to_string())));

        // A held-back value is a copy of its bytes, and whatever those bytes
        // point at is the map's own, so the pairs' Vec can go now.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::releasing("rask_vec_free"),
            args: vec![MirOperand::Local(entries)],
        }));
        Ok(())
    }

    /// The checked key and value types of a Map.
    fn debug_map_args<'t>(
        &self,
        decl: Option<&'t rask_types::Type>,
    ) -> (Option<&'t rask_types::Type>, Option<&'t rask_types::Type>) {
        match decl.and_then(|d| self.ctx.lang_args(d, rask_types::LangItem::Map)) {
            Some(args) => {
                let at = |i: usize| match args.get(i) {
                    Some(rask_types::GenericArg::Type(t)) => Some(&**t),
                    _ => None,
                };
                (at(0), at(1))
            }
            None => (None, None),
        }
    }

    /// Entry `idx` of the `(key, value)` pairs `Map_entries` builds, read
    /// into a key slot and a value slot.
    fn debug_map_pair(
        &mut self,
        entries: crate::LocalId,
        idx: crate::LocalId,
        key_ty: &MirType,
        val_ty: &MirType,
    ) -> (crate::LocalId, crate::LocalId) {
        let pair_ty = MirType::Tuple(vec![key_ty.clone(), val_ty.clone()]);
        let pair = self.builder.alloc_temp(pair_ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(pair),
            func: crate::runtime_ops::vec_index(),
            args: vec![MirOperand::Local(entries), MirOperand::Local(idx)],
        }));
        let key_slot = self.builder.alloc_temp(key_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: key_slot,
            rvalue: MirRValue::Field {
                base: MirOperand::Local(pair),
                field_index: 0,
                byte_offset: Some(0),
                access: FieldAccess::for_field(key_ty, rask_layout::size_of(key_ty, self.ctx.target())),
            },
        }));
        let val_slot = self.builder.alloc_temp(val_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: val_slot,
            rvalue: MirRValue::Field {
                base: MirOperand::Local(pair),
                field_index: 1,
                byte_offset: Some(rask_layout::tuple_offsets(&[key_ty.clone(), val_ty.clone()], self.ctx.target())[1]),
                access: FieldAccess::for_field(val_ty, rask_layout::size_of(val_ty, self.ctx.target())),
            },
        }));
        (key_slot, val_slot)
    }

    /// A map whose key the runtime can't sort (a struct, a tuple), as text:
    /// each entry rendered through its own sink, then sorted by that text.
    fn debug_map_text(
        &mut self,
        map_op: &MirOperand,
        key_ty: &MirType,
        val_ty: &MirType,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<MirOperand, LoweringError> {
        let (key_decl, val_decl) = self.debug_map_args(decl);

        let entries = self.emit_map_entries(map_op.clone(), key_ty, val_ty);

        // The rendered entries, one string each, so they can be sorted.
        let rendered = self.builder.alloc_temp(MirType::Ptr);
        let (ctor, args) = self.internal_ctor("Vec_new", &[MirType::Buffer], None)?;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(rendered),
            func: ctor,
            args,
        }));

        let len = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(len),
            func: FunctionRef::native("Vec_len".to_string()),
            args: vec![MirOperand::Local(entries)],
        }));

        let idx = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        let head = self.builder.create_block();
        let body = self.builder.create_block();
        let exit = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        self.builder.switch_to_block(head);
        let more = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: more,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Lt,
                left: MirOperand::Local(idx),
                right: MirOperand::Local(len),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(more),
            then_block: body,
            else_block: exit,
        }));

        self.builder.switch_to_block(body);
        let (key_slot, val_slot) = self.debug_map_pair(entries, idx, key_ty, val_ty);

        let key_text =
            self.debug_render_value(&MirOperand::Local(key_slot), key_ty, key_decl, links)?;
        let val_text =
            self.debug_render_value(&MirOperand::Local(val_slot), val_ty, val_decl, links)?;
        let entry = self.concat_all(vec![
            key_text,
            MirOperand::Constant(MirConst::String(": ".to_string())),
            val_text,
        ]);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("Vec_push".to_string()),
            args: vec![MirOperand::Local(rendered), entry],
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: idx,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(idx),
                right: MirOperand::Constant(MirConst::Int(1)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: head }));

        self.builder.switch_to_block(exit);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::like("rask_vec_sort_str", "Vec_sort"),
            args: vec![MirOperand::Local(rendered)],
        }));
        let joined = self.builder.alloc_temp(MirType::Buffer);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(joined),
            func: FunctionRef::native("Vec_join".to_string()),
            args: vec![
                MirOperand::Local(rendered),
                MirOperand::Constant(MirConst::String(", ".to_string())),
            ],
        }));

        // An empty map is `Map {}`, not `Map {  }` — the braces-with-a-space
        // template leaves two spaces around nothing, the same wart the struct
        // renderer already avoids.
        let out = self.builder.alloc_temp(MirType::Buffer);
        let empty_block = self.builder.create_block();
        let filled_block = self.builder.create_block();
        let merge = self.builder.create_block();
        let is_empty = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: is_empty,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Eq,
                left: MirOperand::Local(len),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(is_empty),
            then_block: empty_block,
            else_block: filled_block,
        }));

        self.builder.switch_to_block(empty_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: out,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::String("Map {}".to_string()))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));

        self.builder.switch_to_block(filled_block);
        let text = self.concat_all(vec![
            MirOperand::Constant(MirConst::String("Map { ".to_string())),
            MirOperand::Local(joined),
            MirOperand::Constant(MirConst::String(" }".to_string())),
        ]);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: out,
            rvalue: MirRValue::Use(text),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge }));

        self.builder.switch_to_block(merge);
        // Both vectors are this renderer's own — `Map_entries` builds a fresh
        // one and `Vec_new` above is the other — so nothing else can be holding
        // either after the text is built.
        for v in [entries, rendered] {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::releasing("rask_vec_free"),
                args: vec![MirOperand::Local(v)],
            }));
        }
        Ok(MirOperand::Local(out))
    }

    /// `(1, "x", true)` — positional, so no field names.
    fn debug_emit_tuple(
        &mut self,
        sink: &MirOperand,
        op: &MirOperand,
        fields: &[MirType],
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        let decl_fields = match decl {
            Some(rask_types::Type::Tuple(ts)) if ts.len() == fields.len() => Some(ts),
            _ => None,
        };
        let mut pending = String::from("(");
        let mut offset: u32 = 0;
        for (i, fty) in fields.iter().enumerate() {
            if i > 0 {
                pending.push_str(", ");
            }
            let size = rask_layout::size_of(fty, self.ctx.target());
            let slot = self.builder.alloc_temp(fty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: slot,
                rvalue: MirRValue::Field {
                    base: op.clone(),
                    field_index: i as u32,
                    byte_offset: Some(offset),
                    access: FieldAccess::for_field(fty, size),
                },
            }));
            let fdecl = decl_fields.and_then(|ts| ts.get(i));
            self.debug_flush(sink, &mut pending);
            self.debug_emit(sink, &MirOperand::Local(slot), fty, fdecl, links)?;
            offset += size;
        }
        pending.push_str(")");
        self.debug_flush(sink, &mut pending);
        Ok(())
    }

    /// `[1, 2, 3]` — every element written, up to a cap.
    ///
    /// A long array would otherwise unroll into as many writes as it has
    /// elements, so past `MAX_SHOWN` the rest is one ellipsis. That's the same
    /// bargain a debugger makes.
    fn debug_emit_array(
        &mut self,
        sink: &MirOperand,
        op: &MirOperand,
        elem: &MirType,
        len: u32,
        decl: Option<&rask_types::Type>,
        links: &MirOperand,
    ) -> Result<(), LoweringError> {
        const MAX_SHOWN: u32 = 32;
        let elem_decl = match decl {
            Some(rask_types::Type::Array { elem, .. }) => Some(&**elem),
            _ => None,
        };
        let shown = len.min(MAX_SHOWN);
        let size = rask_layout::size_of(elem, self.ctx.target());
        let mut pending = String::from("[");
        for i in 0..shown {
            if i > 0 {
                pending.push_str(", ");
            }
            let slot = self.builder.alloc_temp(elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: slot,
                rvalue: MirRValue::Field {
                    base: op.clone(),
                    field_index: i,
                    byte_offset: Some(i * size),
                    access: FieldAccess::for_field(elem, size),
                },
            }));
            self.debug_flush(sink, &mut pending);
            self.debug_emit(sink, &MirOperand::Local(slot), elem, elem_decl, links)?;
        }
        if len > shown {
            pending.push_str(", …");
        }
        pending.push_str("]");
        self.debug_flush(sink, &mut pending);
        Ok(())
    }

    /// The `RASK_DEBUG_ELEM_*` code for a `Vec<T>` whose element the runtime
    /// can read on its own, or `None` when it can't — a Vec of structs, of
    /// Vecs, of tuples. Kept next to the C `switch` it feeds.
    fn debug_vec_elem_kind(&self, decl: &rask_types::Type) -> Option<i64> {
        // A newtype element renders through its own `debug` or as what it
        // wraps, one element at a time (`debug_newtype`).
        if self.vec_elem_decl(decl).is_some_and(|d| self.is_newtype(d)) {
            return None;
        }
        let kind = Self::debug_elem_kind(&self.vec_elem_of_checker_type(decl)?)?;
        // The runtime renders a buffer slot as quoted text. Bytes aren't
        // text, so their elements are walked and each renders as itself.
        if kind == rask_mono::runtime_abi::RASK_ELEM_KIND_STRING
            && !self.vec_elem_decl(decl).is_some_and(|d| self.ctx.is_text(d))
        {
            return None;
        }
        Some(kind)
    }

    /// How the runtime should read a slot of this type: the `RASK_DEBUG_ELEM_*`
    /// codes, shared by `Vec_debug` and by the map renderer's key sort. `None`
    /// for anything the runtime can't read a slot at a time.
    /// How `rask_vec_sort_scalar` reads this element type as one number, and
    /// the slot width: `(RASK_ELEM_KIND_*, size)`.
    ///
    /// A fieldless enum is its tag and nothing else, so it sorts as that
    /// integer, in declaration (or discriminant) order — the order its
    /// `compare` gives, which is a tag compare too and has no body of its own
    /// to call. `Ordering` is one of these (#1574).
    fn sort_scalar_key(&self, elem: &MirType) -> Option<(i64, i64)> {
        let size = rask_layout::size_of(elem, self.ctx.target()) as i64;
        if let Some(kind) = Self::debug_elem_kind(elem) {
            return Some((kind, size));
        }
        let MirType::Enum(EnumLayoutId { id, .. }) = elem else { return None };
        let layout = self.ctx.enum_layouts.get(*id as usize)?;
        let tag_only = layout.variants.iter().all(|v| v.fields.is_empty())
            && layout.tag_offset == 0
            && layout.size == layout.tag_bytes();
        if !tag_only {
            return None;
        }
        Some((Self::debug_elem_kind(&self.ctx.type_to_mir(&layout.tag_ty))?, size))
    }

    fn debug_elem_kind(ty: &MirType) -> Option<i64> {
        use rask_mono::runtime_abi::*;
        Some(match ty {
            MirType::I64 | MirType::I32 | MirType::I16 | MirType::I8 | MirType::I128 => {
                RASK_ELEM_KIND_SIGNED
            }
            MirType::U64 | MirType::U32 | MirType::U16 | MirType::U8 | MirType::U128 => {
                RASK_ELEM_KIND_UNSIGNED
            }
            MirType::F64 | MirType::F32 => RASK_ELEM_KIND_FLOAT,
            MirType::Bool => RASK_ELEM_KIND_BOOL,
            MirType::Buffer => RASK_ELEM_KIND_STRING,
            MirType::Char => RASK_ELEM_KIND_CHAR,
            _ => return None,
        })
    }

    /// How an atomic cell does arithmetic on `payload`. A struct payload
    /// (GA2) is bits, compared and swapped but never added.
    pub(super) fn atomic_kind(payload: &MirType) -> i64 {
        Self::debug_elem_kind(payload).unwrap_or(rask_mono::runtime_abi::RASK_ELEM_KIND_UNSIGNED)
    }

    /// Concatenate a list of string operands left to right.
    pub(super) fn concat_all(&mut self, parts: Vec<MirOperand>) -> MirOperand {
        let mut iter = parts.into_iter();
        let Some(mut acc) = iter.next() else {
            return MirOperand::Constant(MirConst::String(String::new()));
        };
        for part in iter {
            let dst = self.builder.alloc_temp(MirType::Buffer);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(dst),
                func: FunctionRef::reading("rask_string_concat").writing_string(),
                args: vec![acc, part],
            }));
            acc = MirOperand::Local(dst);
        }
        acc
    }

    /// `x.__fmt(type, width, precision, align, fill)` — what desugaring makes
    /// of `{x:spec}`. The spec's already parsed, so this picks the base
    /// conversion by receiver type and then pads (std.fmt/CM5).
    fn try_lower_fmt(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        if method != "__fmt" || args.len() != 5 {
            return Ok(None);
        }

        // Every argument is a literal the desugar pass put there.
        let int_arg = |i: usize| match &args[i].expr.kind {
            ExprKind::Int(n, _) => *n as i64,
            _ => 0,
        };
        let fill = match &args[4].expr.kind {
            ExprKind::Char(c) => *c,
            _ => ' ',
        };
        let spec = rask_ast::fmt_spec::FormatSpec::decode(
            int_arg(0), int_arg(1), int_arg(2), int_arg(3), fill,
        );

        let is_unsigned = matches!(
            obj_ty,
            MirType::U64 | MirType::U32 | MirType::U16 | MirType::U8
        );
        let is_int = is_unsigned
            || matches!(obj_ty, MirType::I64 | MirType::I32 | MirType::I16 | MirType::I8);
        let is_float = matches!(obj_ty, MirType::F64 | MirType::F32);
        let numeric = is_int || is_float;

        // Stage 1: render the value. An unsupported pairing (a hex spec on a
        // string, say) falls back to the plain rendering rather than failing —
        // same as the interpreter.
        let call = |this: &mut Self, func: FunctionRef, args: Vec<MirOperand>| {
            let dst = this.builder.alloc_temp(MirType::Buffer);
            this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(dst),
                func,
                args,
            }));
            MirOperand::Local(dst)
        };
        let int_const = |n: i64| MirOperand::Constant(MirConst::Int(n));

        // A radix spec shows the bit pattern at the value's own width, so a
        // signed one says how wide it is: the call receives it sign-extended
        // to a word. An unsigned value is zero-extended and needs no mask.
        let radix = |this: &mut Self, base: i64, upper: bool| {
            if is_unsigned {
                call(this, FunctionRef::borrowing("rask_u64_to_base").writing_string(), vec![obj_op.clone(), int_const(base), int_const(upper as i64)])
            } else {
                let bits = rask_layout::size_of(obj_ty, self.ctx.target()) as i64 * 8;
                call(
                    this,
                    FunctionRef::borrowing("rask_i64_to_base").writing_string(),
                    vec![obj_op.clone(), int_const(base), int_const(upper as i64), int_const(bits)],
                )
            }
        };

        use rask_ast::fmt_spec::SpecType;
        let base: MirOperand = match spec.ty {
            SpecType::Hex { upper } if is_int => radix(self, 16, upper),
            SpecType::Binary if is_int => radix(self, 2, false),
            SpecType::Octal if is_int => radix(self, 8, false),
            // An integer prints in scientific form too — `{n:e}` of 1500 is
            // `1.5e3` — so it goes through the float renderer as a float.
            SpecType::Exp if numeric => {
                let prec = spec.precision.map(|p| p as i64).unwrap_or(-1);
                let value = if is_int {
                    let widened = self.builder.alloc_temp(MirType::F64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: widened,
                        rvalue: MirRValue::Cast { value: obj_op.clone(), target_ty: MirType::F64 },
                    }));
                    MirOperand::Local(widened)
                } else {
                    obj_op.clone()
                };
                call(self, FunctionRef::borrowing("rask_f64_to_exp").writing_string(), vec![value, int_const(prec)])
            }
            // std.fmt/G2: every type derives Debug. A struct or enum has no
            // `to_string` unless it opted into Displayable, and falling through
            // to one it doesn't have is what made the spec's own example fail —
            // `{:debug}` was checked against Displayable and rejected (#1032).
            //
            // Built here rather than as a runtime call: lowering knows the
            // layout, so `Point(x: 1, y: 2)` is a concat chain of constants
            // and field renders, decided at compile time. Same shape the rest
            // of formatting already has.
            //
            // One arm for every type, because the check is now unconditional:
            // routing the leftovers to `to_string` instead handed the receiver
            // to the padder as though the pointer were text, so `{v:debug}` on
            // a Vec printed its address.
            SpecType::Debug => self.lower_debug(expr, object, obj_op, obj_ty)?,
            SpecType::Display if is_float && spec.precision.is_some() => {
                let prec = spec.precision.unwrap() as i64;
                call(self, FunctionRef::borrowing("rask_f64_to_precision").writing_string(), vec![obj_op.clone(), int_const(prec)])
            }
            SpecType::Display
                if self.ctx.node_is_text(object.id)
                    && spec.precision.is_some() =>
            {
                let prec = spec.precision.unwrap() as i64;
                call(self, FunctionRef::borrowing("rask_string_truncate_chars").writing_string(), vec![obj_op.clone(), int_const(prec)])
            }
            // Everything else renders the ordinary way — including `debug` on
            // a struct or enum, which goes to the type's own to_string.
            _ => {
                // A struct or enum renders through its own body. Which one
                // that is — `to_string` or a `message` bridged to it — was
                // settled during reachability; without that name the receiver
                // would be handed to `string_pad` as if the pointer were text.
                match self.ctx.method_call(expr.id).map(super::resolved_callee) {
                    Some(renderer) => {
                        let func = self.ctx.call_ref(renderer);
                        call(self, func, vec![obj_op.clone()])
                    }
                    None => {
                        let (op, _) = self
                            .try_lower_to_string(expr, object, &"to_string".to_string(), &[], obj_op, obj_ty)?
                            .unwrap_or_else(|| (obj_op.clone(), MirType::Buffer));
                        op
                    }
                }
            }
        };

        // Stage 2: pad. Text reads left, numbers read right (S2).
        if spec.width == 0 {
            return Ok(Some((base, MirType::Buffer)));
        }
        let align = spec.effective_align(numeric).as_code();
        let padded = call(
            self,
            FunctionRef::borrowing("rask_string_pad").writing_string(),
            vec![
                base,
                int_const(spec.width as i64),
                int_const(align),
                MirOperand::Constant(MirConst::Char(spec.fill)),
            ],
        );
        Ok(Some((padded, MirType::Buffer)))
    }

    /// `.to_string()` on a primitive → type-specific runtime call. Types with
    /// their own to_string fall through to normal dispatch.
    ///
    /// An error union or an `any I` has no layout name, so it renders here
    /// too: a union through each member's body, an interface object through
    /// its vtable's `to_string`, or `message` for an error (std.fmt/D5).
    /// Both used to reach `rask_i64_to_string` and print the address (#1776).
    fn try_lower_to_string(
        &mut self,
        expr: &Expr,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // to_string(): route to type-specific runtime function.
        // Types with their own to_string in stdlib dispatch (Path, etc.)
        // fall through to normal method dispatch.
        if method == "to_string" && args.is_empty() {
            if let MirType::Union(_) = obj_ty {
                return self.lower_union_method(expr, obj_op, obj_ty, "to_string", &[obj_op.clone()]);
            }
            if let MirType::InterfaceObject { interface_name } = obj_ty {
                let has = |m: &str| {
                    self.ctx.interface_methods.get(interface_name).is_some_and(|ms| ms.iter().any(|x| x == m))
                };
                let render = if has("to_string") { "to_string" } else if has("message") { "message" } else {
                    return Ok(None);
                };
                return self.try_lower_interface_object(expr, &render.to_string(), &[], obj_op, obj_ty);
            }
            // Check if the type checker knows this is a type with its own to_string
            let has_own_to_string = self.ctx.lookup_raw_type(object.id)
                .and_then(|ty| super::MirContext::type_prefix(&ty, self.ctx.type_names))
                .map(|prefix| {
                    let qualified = format!("{}_to_string", prefix);
                    rask_stdlib::mir_metadata::lookup(&qualified).is_some()
                })
                .unwrap_or(false);

            // A struct or enum receiver has a layout name to dispatch on, so
            // its own `to_string` wins — including a user `Displayable` impl,
            // which the stdlib stub check above can't see. Without this the
            // catch-all below reached `i64_to_string` and printed the
            // receiver's address as a decimal number (#471).
            let is_user_aggregate = self.mir_aggregate_prefix(obj_ty).is_some();

            if self.ctx.node_is_text(object.id) {
                return Ok(Some((obj_op.clone(), MirType::Buffer)));
            }
            if !has_own_to_string && !is_user_aggregate {
                let func_name = scalar_render_fn(obj_ty);
                let result_local = self.builder.alloc_temp(MirType::Buffer);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(result_local),
                    func: FunctionRef::borrowing(func_name).writing_string(),
                    args: vec![obj_op.clone()],
                }));
                return Ok(Some((MirOperand::Local(result_local), MirType::Buffer)));
            }
        }
        Ok(None)
    }

    /// `reflect.fields<T>()` as a value: a real `Vec<FieldInfo>`, built from
    /// the same compile-time constants the `comptime for` unroller splices.
    ///
    /// Everything in a `FieldInfo` is known once mono has picked `T`, so this
    /// is a stack array of literals handed to `rask_vec_from_static` — the same
    /// shape `Vec.from([…])` takes. The container-drop pass frees it.
    fn lower_reflect_fields_value(
        &mut self,
        ty: &rask_types::Type,
    ) -> Result<TypedOperand, LoweringError> {
        let mut rows = Vec::new();
        for fc in self.reflect_field_consts(ty)? {
            let wire_kind = self.wire_kind_tag(fc.wire.kind)?;
            rows.push(
                vec![
                    ("name", MirConst::String(fc.name.clone())),
                    ("type_name", MirConst::String(fc.type_name.clone())),
                    ("wire_kind", MirConst::Int(wire_kind)),
                    ("wire_optional", MirConst::Bool(fc.wire.optional)),
                    ("has_decode", MirConst::Bool(fc.wire.own_decode)),
                    ("has_encode", MirConst::Bool(fc.wire.own_encode)),
                    ("offset", MirConst::Int(fc.offset as i64)),
                    ("size", MirConst::Int(fc.size as i64)),
                    ("is_public", MirConst::Bool(fc.is_public)),
                    ("serial_name", MirConst::String(fc.serial_name.clone())),
                    ("serialized", MirConst::Bool(fc.serialized)),
                    ("has_default", MirConst::Bool(fc.has_default)),
                ]
                .into_iter()
                .map(|(n, c)| (n, MirOperand::Constant(c)))
                .collect(),
            );
        }
        self.lower_info_vec(rask_types::LangItem::FieldInfo, rows)
    }

    /// The tag `reflect.WireKind` gives a kind. The value is a constant, so a
    /// field's `wire_kind` is stored as that tag.
    fn wire_kind_tag(&self, kind: rask_check::reflect::WireKind) -> Result<i64, LoweringError> {
        let declared = self.ctx.type_defs.lang(rask_types::LangItem::WireKind).map(rask_types::Type::Named);
        let Some((_, layout)) = declared.as_ref().and_then(|t| self.ctx.enum_of(t)) else {
            return Err(LoweringError::InvalidConstruct(
                "reflect needs `WireKind`, which this program never names — add \
                 `import std.reflect`"
                    .to_string(),
            ));
        };
        match layout.variants.iter().find(|v| v.name == kind.variant()) {
            Some(v) if layout.tag_offset == 0 => Ok(v.tag as i64),
            _ => Err(LoweringError::InvalidConstruct(format!(
                "`reflect.WireKind` has no payload-free `{}` variant at tag offset 0",
                kind.variant()
            ))),
        }
    }

    /// A `Vec<S>` of reflect info structs, element `i` built from `rows[i]`
    /// by field name. What `fields`, `methods` and `variants` hand back when
    /// used as a value.
    fn lower_info_vec(
        &mut self,
        info: rask_types::LangItem,
        rows: Vec<Vec<(&'static str, MirOperand)>>,
    ) -> Result<TypedOperand, LoweringError> {
        let declared = self.ctx.type_defs.lang(info).map(rask_types::Type::Named);
        let Some((idx, layout)) = declared.as_ref().and_then(|t| self.ctx.struct_of(t)) else {
            return Err(LoweringError::InvalidConstruct(format!(
                "reflect needs `{info:?}`, which this program never names — add \
                 `import std.reflect`"
            )));
        };
        // Offset and MIR type of each field, so the stores below don't depend
        // on the layout's field order.
        let slots: Vec<(String, u32, MirType)> = layout
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.offset, self.ctx.type_to_mir(&f.ty)))
            .collect();
        let elem_ty = MirType::Struct(crate::types::StructLayoutId::new(
            idx, layout.size, layout.align,
        ));
        let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());

        let arr = self.builder.alloc_temp(MirType::Array {
            elem: Box::new(elem_ty.clone()),
            len: rows.len() as u32,
        });
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: arr }));
        for (i, row) in rows.iter().enumerate() {
            let base = i as u32 * elem_size;
            for (name, value) in row {
                let Some((_, off, ty)) = slots.iter().find(|(n, _, _)| n == name) else {
                    continue;
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: arr,
                    offset: base + off,
                    value: value.clone(),
                    // A string is 16 bytes of value and the operand is their
                    // address; a bool is one byte and a wider store would run
                    // over the field beside it.
                    store_size: rask_layout::size_of(ty, self.ctx.target()),
                    field: None,
                }));
            }
        }
        Ok(self.vec_from_static(arr, rows.len(), elem_ty))
    }

    /// `rask_vec_from_static` over an array local already filled in.
    /// Typed as the vector it is: as an `i64` a result nobody bound, like
    /// `reflect.params<F>().len()`, was never freed.
    fn vec_from_static(&mut self, arr: crate::LocalId, len: usize, elem_ty: MirType) -> TypedOperand {
        let vec_ty = MirType::Container(crate::types::ContainerKind::Vec);
        let vec_local = self.builder.alloc_temp(vec_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(vec_local),
            func: FunctionRef::keeping("rask_vec_from_static", &[0]).handing_back("rask_vec_free"),
            args: vec![
                MirOperand::Local(arr),
                MirOperand::Constant(MirConst::Int(len as i64)),
                MirOperand::Constant(MirConst::Int(rask_layout::size_of(&elem_ty, self.ctx.target()) as i64)),
                crate::elem_strs::elem(elem_ty.clone()),
            ],
        }));
        self.collected_elem_types.insert(vec_local, elem_ty);
        (MirOperand::Local(vec_local), vec_ty)
    }

    /// A `Vec<string>` of constants.
    fn lower_string_vec(&mut self, items: Vec<String>) -> TypedOperand {
        let elem_ty = MirType::Buffer;
        let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
        let len = items.len();
        let arr = self.builder.alloc_temp(MirType::Array {
            elem: Box::new(elem_ty.clone()),
            len: len as u32,
        });
        for (i, item) in items.into_iter().enumerate() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: arr,
                offset: i as u32 * elem_size,
                value: MirOperand::Constant(MirConst::String(item)),
                store_size: elem_size,
                field: None,
            }));
        }
        self.vec_from_static(arr, len, elem_ty)
    }

    /// The `reflect` queries the checker's type table answers, plus
    /// `variants`. Each folds to constants: the answers are worked out in
    /// `rask_check::reflect` (and `rask_mono::reflect` for variants), from the
    /// same table and layouts the interpreter reads.
    fn try_lower_reflect_table_query(
        &mut self,
        method: &str,
        tys: &[rask_types::Type],
        args: &[CallArg],
    ) -> Result<Option<TypedOperand>, LoweringError> {
        use rask_check::reflect;
        if !matches!(
            method,
            "methods" | "has_method" | "has_field" | "interfaces" | "implements" | "variants" | "params"
        ) {
            return Ok(None);
        }
        let ty = &tys[0];
        let refused = LoweringError::InvalidConstruct;
        let types = self.ctx.type_defs;
        Ok(Some(match method {
            "methods" => {
                let rows = reflect::methods(types, ty)
                    .map_err(refused)?
                    .into_iter()
                    .map(|m| {
                        vec![
                            ("name", MirOperand::Constant(MirConst::String(m.name))),
                            ("is_public", MirOperand::Constant(MirConst::Bool(m.is_public))),
                            ("param_count", MirOperand::Constant(MirConst::Int(m.param_count as i64))),
                            ("return_type_name", MirOperand::Constant(MirConst::String(m.return_type_name))),
                        ]
                    })
                    .collect();
                self.lower_info_vec(rask_types::LangItem::MethodInfo, rows)?
            }
            "params" => {
                use rask_ast::ty::ParamMode;
                let rows = reflect::params(types, ty)
                    .map_err(refused)?
                    .into_iter()
                    .map(|p| {
                        vec![
                            ("index", MirOperand::Constant(MirConst::Int(p.index as i64))),
                            ("type_name", MirOperand::Constant(MirConst::String(p.type_name))),
                            ("is_mutate", MirOperand::Constant(MirConst::Bool(p.mode == ParamMode::Mutate))),
                            ("is_take", MirOperand::Constant(MirConst::Bool(p.mode == ParamMode::Take))),
                        ]
                    })
                    .collect();
                self.lower_info_vec(rask_types::LangItem::ParamInfo, rows)?
            }
            "has_method" => {
                let names: Vec<String> =
                    reflect::methods(types, ty).map_err(refused)?.into_iter().map(|m| m.name).collect();
                self.lower_name_in(method, args, &names)?
            }
            "has_field" => {
                let names = reflect::field_names(types, ty);
                self.lower_name_in(method, args, &names)?
            }
            "interfaces" => {
                let names = reflect::interfaces(types, ty).map_err(refused)?;
                self.lower_string_vec(names)
            }
            "implements" => {
                let Some(iface) = tys.get(1) else {
                    return Err(LoweringError::InvalidConstruct(
                        "reflect.implements needs the interface too: reflect.implements<T, I>()".into(),
                    ));
                };
                let b = reflect::implements(types, ty, iface).map_err(refused)?;
                (MirOperand::Constant(MirConst::Bool(b)), MirType::Bool)
            }
            _ => self.lower_reflect_variants_value(ty)?,
        }))
    }

    /// Is `args[0]` one of `names`? A name known at compile time — a literal,
    /// or `field.name` in an unrolled `comptime for` — folds; any other string
    /// is compared at run time against each.
    fn lower_name_in(
        &mut self,
        method: &str,
        args: &[CallArg],
        names: &[String],
    ) -> Result<TypedOperand, LoweringError> {
        let Some(arg) = args.first() else {
            return Err(LoweringError::InvalidConstruct(format!(
                "reflect.{method}<T>(name) needs the name it's asking about"
            )));
        };
        if let Some(name) = self.comptime_field_name(&arg.expr)? {
            return Ok((MirOperand::Constant(MirConst::Bool(names.contains(&name))), MirType::Bool));
        }
        let (op, _) = self.lower_expr(&arg.expr)?;
        let acc = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: acc,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
        }));
        for name in names {
            let hit = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(hit),
                func: FunctionRef::borrowing("rask_string_eq"),
                args: vec![op.clone(), MirOperand::Constant(MirConst::String(name.clone()))],
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: acc,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Or,
                    left: MirOperand::Local(acc),
                    right: MirOperand::Local(hit),
                },
            }));
        }
        Ok((MirOperand::Local(acc), MirType::Bool))
    }

    /// reflect.variants<T>() → Vec<VariantInfo>, each carrying its payload as
    /// a Vec<FieldInfo>.
    ///
    /// Same lookup as `fields`: the instance layout mono emitted for this
    /// instantiation when there is one, else the shared layout with the
    /// arguments substituted back into the payload types (#968).
    fn lower_reflect_variants_value(&mut self, ty: &rask_types::Type) -> Result<TypedOperand, LoweringError> {
        let layout = self.ctx.enum_of(ty).map(|(_, l)| l.clone()).ok_or_else(|| {
            LoweringError::InvalidConstruct(format!(
                "reflect.variants<{}>(): not an enum type",
                rask_check::reflect::type_label(self.ctx.type_defs, ty).source()
            ))
        })?;
        let subst = rask_check::reflect::instance_subst(self.ctx.type_defs, ty);
        let facts = rask_mono::reflect::variant_facts(&layout, self.ctx.type_defs, &subst);
        let mut rows = Vec::with_capacity(facts.len());
        for v in facts {
            let mut field_rows = Vec::new();
            for p in &v.fields {
                let wire_kind = self.wire_kind_tag(p.wire.kind)?;
                field_rows.push(
                    vec![
                        ("name", MirConst::String(p.name.clone())),
                        ("type_name", MirConst::String(p.type_name.clone())),
                        ("wire_kind", MirConst::Int(wire_kind)),
                        ("wire_optional", MirConst::Bool(p.wire.optional)),
                        ("has_decode", MirConst::Bool(p.wire.own_decode)),
                        ("has_encode", MirConst::Bool(p.wire.own_encode)),
                        ("offset", MirConst::Int(p.offset as i64)),
                        ("size", MirConst::Int(p.size as i64)),
                        // A payload has no visibility or wire annotations of
                        // its own.
                        ("is_public", MirConst::Bool(true)),
                        ("serial_name", MirConst::String(p.name.clone())),
                        ("serialized", MirConst::Bool(true)),
                        ("has_default", MirConst::Bool(p.has_default)),
                    ]
                    .into_iter()
                    .map(|(n, c)| (n, MirOperand::Constant(c)))
                    .collect(),
                );
            }
            let (fields_vec, _) = self.lower_info_vec(rask_types::LangItem::FieldInfo, field_rows)?;
            rows.push(vec![
                ("name", MirOperand::Constant(MirConst::String(v.name))),
                ("has_fields", MirOperand::Constant(MirConst::Bool(!v.fields.is_empty()))),
                ("field_count", MirOperand::Constant(MirConst::Int(v.fields.len() as i64))),
                ("fields", fields_vec),
                ("serial_name", MirOperand::Constant(MirConst::String(v.serial_name))),
            ]);
        }
        self.lower_info_vec(rask_types::LangItem::VariantInfo, rows)
    }

    /// The `[T; N]` methods that need no call — the answer is in the type or is
    /// the array itself.
    ///
    /// Everything not caught here falls through to the shared `Vec` lowering,
    /// which is right for the read-only surface and wrong for anything that
    /// reads a `RaskVec` header: an array local *is* its buffer, with no header
    /// in front of it, so `Vec_as_ptr` handed back whatever the first element
    /// spelled and dereferencing it segfaulted (#946).
    fn try_lower_array_intrinsic(
        &mut self,
        object: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let MirType::Array { len, .. } = obj_ty else {
            return Ok(None);
        };
        if !args.is_empty() {
            return Ok(None);
        }
        match method.as_str() {
            // Length is in the type — a compile-time constant, no runtime call.
            "len" => Ok(Some((
                MirOperand::Constant(MirConst::Int(*len as i64)),
                MirType::I64,
            ))),
            "is_empty" => Ok(Some((
                MirOperand::Constant(MirConst::Bool(*len == 0)),
                MirType::Bool,
            ))),
            // The array's own address is the pointer to its first element.
            "as_ptr" | "as_mut_ptr" => Ok(Some((
                obj_op.clone(),
                MirType::Ptr,
            ))),
            "clone" => self.lower_array_clone(object, obj_op, obj_ty).map(Some),
            _ => Ok(None),
        }
    }

    /// `[T; N].clone()`: a fresh array with the elements copied in, then a
    /// reference taken to everything they hold — a string retained, a nested
    /// `Vec` or `Map` cloned — the same walk a cloned vector does per element.
    ///
    /// It used to fall through to the `Vec` lowering, which handed back the
    /// borrowed view it builds over the source for read-only methods. The
    /// "clone" was then released as if it owned the strings, so the source's
    /// went with it and read back empty (#1453).
    fn lower_array_clone(
        &mut self,
        object: &Expr,
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<TypedOperand, LoweringError> {
        let MirType::Array { elem, len } = obj_ty else {
            unreachable!("try_lower_array_intrinsic matched an array");
        };
        let elem_ty = (**elem).clone();
        let elem_size = rask_layout::size_of(&elem_ty, self.ctx.target());
        // The copy's type keeps a container element's kind, from the checker
        // as `lower_array` does: the receiver's local may have lost it, and
        // without it the retain reads a nested `Vec` as a plain word and the
        // two arrays share it.
        let kept_ty = match self.ctx.node_types.get(&object.id).map(std::borrow::Cow::into_owned) {
            Some(rask_types::Type::Array { elem: checked, .. }) => MirType::Array {
                elem: Box::new(self.ctx.type_to_mir(&checked)),
                len: *len,
            },
            _ => obj_ty.clone(),
        };
        let result = self.builder.alloc_temp(kept_ty.clone());
        // An element whose clone runs program code is cloned by it, each in
        // turn (type.generics/CL1): copying its bytes skipped a `clone` the
        // element's type wrote (#2493).
        let checked_elem = match self.ctx.node_types.get(&object.id).map(std::borrow::Cow::into_owned) {
            Some(rask_types::Type::Array { elem, .. }) => Some(*elem),
            _ => None,
        };
        if let (Some(checked), MirType::Array { elem: kept_elem, .. }) = (checked_elem, &kept_ty) {
            if self.ctx.type_defs.clone_runs_program_code(&checked) {
                let kept_elem = (**kept_elem).clone();
                // Filled only by stores of fresh clones, as an array literal
                // is: zeroed first, which is what tells the free pass the
                // frame owns the copy. Without it nothing dropped the copy and
                // every element clone leaked.
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
                self.clone_elems_into(obj_op, result, 0, &kept_elem, &checked, *len)?;
                return Ok((MirOperand::Local(result), kept_ty));
            }
        }
        // Copied as raw words wherever the element is word-sized, which is
        // every element that can hold anything: a word local isn't a string
        // to the free pass, so the retain below is the only one taken. Copied
        // through string-typed locals, each element was retained twice.
        if elem_size % 8 == 0 {
            for word in 0..(*len * elem_size / 8) {
                let offset = word * 8;
                let w = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: w,
                    rvalue: MirRValue::Field {
                        base: obj_op.clone(),
                        field_index: offset,
                        byte_offset: Some(offset),
                        access: FieldAccess::Word,
                    },
                }));
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                    addr: result,
                    offset,
                    value: MirOperand::Local(w),
                    store_size: 8,
                    field: None,
                }));
            }
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::RcIncContents { local: result, for_hand_off: false }));
            return Ok((MirOperand::Local(result), kept_ty));
        }
        // A narrower element is a scalar and owns nothing.
        for i in 0..*len {
            let slot = self.builder.alloc_temp(elem_ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: slot,
                rvalue: MirRValue::ArrayIndex {
                    base: obj_op.clone(),
                    index: MirOperand::Constant(MirConst::Int(i as i64)),
                    elem_size,
                    inline: elem_ty.stored_inline_in_array(),
                },
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: result,
                offset: i * elem_size,
                value: MirOperand::Local(slot),
                store_size: elem_size,
                field: None,
            }));
        }
        Ok((MirOperand::Local(result), kept_ty))
    }

    /// Clone `len` elements of the array at `src` into `dst` from byte
    /// `offset`, each through its own type's `clone`. An element that is an
    /// array itself is walked the same way. Monomorphization queued each
    /// element type's clone (`rask_mono::MonoProgram::elem_clones`).
    pub(super) fn clone_elems_into(
        &mut self,
        src: &MirOperand,
        dst: crate::LocalId,
        offset: u32,
        elem: &MirType,
        checked: &rask_types::Type,
        len: u32,
    ) -> Result<(), LoweringError> {
        let size = rask_layout::size_of(elem, self.ctx.target());
        for i in 0..len {
            let slot = self.builder.alloc_temp(elem.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: slot,
                rvalue: MirRValue::Field {
                    base: src.clone(),
                    field_index: i,
                    byte_offset: Some(i * size),
                    access: FieldAccess::for_field(elem, size),
                },
            }));
            let at = offset + i * size;
            if let (rask_types::Type::Array { elem: inner, .. }, MirType::Array { elem: inner_mir, len: inner_len }) =
                (checked, elem)
            {
                self.clone_elems_into(&MirOperand::Local(slot), dst, at, inner_mir, inner, *inner_len)?;
                continue;
            }
            let cloned = self.clone_one(slot, checked, elem)?;
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: dst,
                offset: at,
                value: MirOperand::Local(cloned),
                store_size: size,
                field: None,
            }));
        }
        Ok(())
    }

    /// A clone of `value`, one element or part of type `checked`, through
    /// its own `clone`: the one queued for its type (`elem_clones`), or for
    /// a closure the runtime's copy, which runs the closure's clone function.
    pub(super) fn clone_one(
        &mut self,
        value: crate::LocalId,
        checked: &rask_types::Type,
        ty: &MirType,
    ) -> Result<crate::LocalId, LoweringError> {
        let checked = &self.ctx.type_defs.clone_as(checked);
        let func = if let rask_types::Type::Fn { .. } = checked {
            FunctionRef::copying("rask_closure_clone")
        } else {
            let key = self.ctx.type_defs.resolve_type_names(checked);
            let own = self.ctx.elem_clones.get(&key).copied().ok_or_else(|| {
                LoweringError::InvalidConstruct(format!("no `clone` was queued for type `{key:?}`"))
            })?;
            self.ctx.call_func(own)
        };
        let cloned = self.builder.alloc_temp(ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(cloned),
            func,
            args: vec![MirOperand::Local(value)],
        }));
        Ok(cloned)
    }

    /// Method call on `any Interface` -> vtable dispatch.
    fn try_lower_interface_object(
        &mut self,
        expr: &Expr,
        method: &String,
        args: &[CallArg],
        obj_op: &MirOperand,
        obj_ty: &MirType,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        // Interface object dispatch: method call on `any Interface`
        if let MirType::InterfaceObject { ref interface_name } = obj_ty {
            if let Some(methods) = self.ctx.interface_methods.get(interface_name) {
                if let Some(idx) = methods.iter().position(|m| m == method) {
                    let vtable_offset = crate::vtable_layout::method_offset(idx);
                    // A `mutate` argument goes by address, as it does to the
                    // conformer's method called directly — that body is the one
                    // the vtable lands in, and it reads its parameter through a
                    // pointer. Lowered as a plain expression it handed over the
                    // value, so `r.read(mutate buf)` through an `any Reader`
                    // filled nothing and read `buf.len()` as 0.
                    let mut sig = super::FuncSig::returning(MirType::Void);
                    // A `take` parameter keeps its argument, so an `any I`
                    // argument boxed for it must own the value. Read off the
                    // interface's declaration: the call site doesn't say
                    // `take`, and with `takes` empty the box only lent the
                    // value, which the callee then kept past its owner.
                    let declared = self.ctx.interface_method(interface_name, method).map(|(_, m)| m.params.clone());
                    sig.takes = declared
                        .iter()
                        .flatten()
                        .enumerate()
                        .filter(|(_, (_, mode))| *mode == rask_ast::ty::ParamMode::Take)
                        .map(|(i, _)| i)
                        .collect();
                    // The declared types, so an argument coerces as it does in
                    // a direct call: `b.show(5)` for an `x: i64?` parameter
                    // wraps the 5. Passed bare, the body read 5 as the address
                    // of an optional and crashed.
                    let box_args: Vec<rask_types::Type> = match &expr.kind {
                        ExprKind::MethodCall { object, .. } => match self.ctx.lookup_raw_type(object.id).as_deref() {
                            Some(rask_types::Type::InterfaceObject { args, .. }) => args.clone(),
                            _ => Vec::new(),
                        },
                        _ => Vec::new(),
                    };
                    sig.param_tys = self.ctx.interface_param_tys(interface_name, method, &box_args);
                    let mut arg_tys = Vec::with_capacity(args.len());
                    for arg in args {
                        let mode = match arg.mode {
                            rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting => {
                                rask_ast::ty::ParamMode::Mutate
                            }
                            _ => rask_ast::ty::ParamMode::Borrow,
                        };
                        let ty = self
                            .ctx
                            .lookup_raw_type(arg.expr.id)
                            .map(|t| self.ctx.type_to_mir(&t))
                            .unwrap_or(MirType::Ptr);
                        let (scalar, aggregate) = super::mutate_param_passing(mode, false, &ty);
                        sig.scalar_mutate_params.push(scalar);
                        sig.aggregate_mutate_params.push(aggregate);
                        arg_tys.push(ty);
                    }
                    let wb_mark = self.elem_writebacks.len();
                    let mut arg_operands = Vec::new();
                    for (i, arg) in args.iter().enumerate() {
                        let (op, _) = self.lower_arg_for_param(&arg.expr, Some(&sig), i)?;
                        // The callee is behind a vtable, so codegen builds the
                        // call's signature from the arguments' types, and a
                        // bare constant has none: `s.flt(0.25)` went in an
                        // integer register and the body read 0.0 (#2309).
                        let op = match op {
                            MirOperand::Constant(_) => {
                                let typed = self.builder.alloc_temp(arg_tys[i].clone());
                                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                                    dst: typed,
                                    rvalue: MirRValue::Use(op),
                                }));
                                MirOperand::Local(typed)
                            }
                            op => op,
                        };
                        arg_operands.push(op);
                    }
                    // Resolve return type from type checker or fall back to i64
                    let ret_ty = self.ctx.lookup_raw_type(expr.id)
                        .map(|t| self.ctx.type_to_mir(&t))
                        .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:4989"));
                    let result_local = self.builder.alloc_temp(ret_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::InterfaceCall {
                        dst: Some(result_local),
                        interface_object: match obj_op {
                            MirOperand::Local(id) => *id,
                            _ => return Err(LoweringError::InvalidConstruct(
                                "interface object must be a local variable".to_string()
                            )),
                        },
                        method_name: method.clone(),
                        vtable_offset,
                        args: arg_operands,
                        mutated: args.iter().map(|a| matches!(
                            a.mode,
                            rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting
                        )).collect(),
                        taken: (0..args.len()).map(|i| sig.takes.contains(&i)).collect(),
                        takes_receiver: self
                            .ctx
                            .interface_take_self
                            .get(interface_name)
                            .is_some_and(|methods| methods.contains(method)),
                    }));
                    self.flush_elem_writebacks(wb_mark);
                    return Ok(Some((MirOperand::Local(result_local), ret_ty)));
                }
            }
        }
        Ok(None)
    }

    /// The checker typed this branch as never finishing (`break`, `return`,
    /// a `panic`). Lowering carries on after it in a block nothing reaches,
    /// so an unterminated block doesn't mean the branch has a value.
    pub(super) fn leaves(&self, branch: &Expr) -> bool {
        matches!(self.checked_type_of(branch), Some(rask_types::Type::Never))
    }

    /// The checker typed this `if` or `match` as unit: its value is thrown
    /// away, so its branches needn't agree and nothing gathers them.
    pub(super) fn discards_value(&self, expr: &Expr) -> bool {
        matches!(self.checked_type_of(expr), Some(rask_types::Type::Unit))
    }

    /// `is_stmt`: the checker typed the `if` as unit, so each branch's value
    /// is thrown away and the branches needn't agree (`views.remove(k)` in one,
    /// `names.pop()` in another). Gathering them into one result anyway
    /// assigned a `string?` into a `usize?` slot.
    fn lower_if(
        &mut self,
        cond: &Expr,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        // The condition's bindings reach the then-branch and no further.
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        let then_block = self.builder.create_block();
        let else_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.lower_cond_to(cond, then_block, else_block)?;

        // Then branch
        self.builder.switch_to_block(then_block);
        let (then_val, then_ty) = self.lower_expr(then_branch)?;
        let result_local = (!is_stmt).then(|| self.builder.alloc_temp(then_ty.clone()));
        // The value's type is the type of a branch that reaches the merge:
        // `if i == 6 { break } else { mk(100) }` is `mk`'s, not `break`'s.
        let mut result_ty = None;
        // Only add merge-goto if the branch didn't already terminate (e.g. return)
        if self.builder.current_block_unterminated() {
            if !self.leaves(then_branch) {
                result_ty = Some(then_ty.clone());
            }
            if let Some(dst) = result_local {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst,
                    rvalue: MirRValue::Use(then_val),
                }));
            }
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));
        }

        // Else branch
        self.builder.close_scope();
        self.locals = saved_locals;
        self.builder.switch_to_block(else_block);
        if let Some(else_expr) = else_branch {
            let (else_val, else_ty) = self.lower_expr(else_expr)?;
            if self.builder.current_block_unterminated() {
                if !self.leaves(else_expr) {
                    result_ty.get_or_insert(else_ty);
                }
                if let Some(dst) = result_local {
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst,
                        rvalue: MirRValue::Use(else_val),
                    }));
                }
            }
        }
        if self.builder.current_block_unterminated() {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));
        }

        self.builder.switch_to_block(merge_block);

        match result_local {
            Some(local) => {
                let ty = result_ty.unwrap_or(then_ty);
                self.builder.set_local_type(local, ty.clone());
                Ok((MirOperand::Local(local), ty))
            }
            None => Ok((MirOperand::Constant(MirConst::Int(0)), MirType::Void)),
        }
    }

    /// A condition used as a value: its jumps, landing on a bool. The
    /// bindings it makes end with it: `let r = 5` before `let ok = s is
    /// Circle(r) && r > 1.0` is still 5 afterwards.
    fn lower_cond_value(
        &mut self,
        jumps: impl FnOnce(&mut Self, crate::BlockId, crate::BlockId) -> Result<(), LoweringError>,
    ) -> Result<TypedOperand, LoweringError> {
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        let yes = self.builder.create_block();
        let no = self.builder.create_block();
        let merge_block = self.builder.create_block();
        jumps(self, yes, no)?;
        self.builder.close_scope();
        self.locals = saved_locals;

        let result_local = self.builder.alloc_temp(MirType::Bool);
        for (block, value) in [(yes, 1), (no, 0)] {
            self.builder.switch_to_block(block);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result_local,
                rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(value))),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));
        }
        self.builder.switch_to_block(merge_block);
        Ok((MirOperand::Local(result_local), MirType::Bool))
    }

    /// Lower a condition as jumps: to `on_true` when it holds, to `on_false`
    /// when it doesn't. This terminates the current block. Used for an `if`
    /// or `while` condition, a match guard, and a chain used as a value.
    ///
    /// An `is` or `? as` test binds on its way to `on_true`, so a binding
    /// exists on exactly the paths that read it: the clauses to its right and
    /// the branch the chain guards (#256). The bindings stay in `locals`; the
    /// caller restores them where its branch ends.
    ///
    /// Nothing joins a failed test with a passed one before the branch. When
    /// a test yielded a bool instead, the binding reached that join unwritten
    /// on the failed path: it was released there as stack garbage, it leaked
    /// in a loop, and after SSA the branch read a join of the payload and
    /// nothing, which clone elision took for an owned value and turned a
    /// payload's `.clone()` into a move.
    pub(super) fn lower_cond_to(
        &mut self,
        expr: &Expr,
        on_true: crate::BlockId,
        on_false: crate::BlockId,
    ) -> Result<(), LoweringError> {
        match &expr.kind {
            ExprKind::Binary { op: op @ (BinOp::And | BinOp::Or), left, right } => {
                self.lower_logic_to(*op, left, right, on_true, on_false)
            }
            ExprKind::IsPattern { expr: scrutinee, pattern } => {
                self.lower_is_pattern_to(scrutinee, pattern, on_true, on_false)
            }
            ExprKind::IsPresent { expr: inner, binding: Some(name), .. } => {
                self.lower_is_present_to(inner, name, on_true, on_false)
            }
            _ => {
                let (cond, _) = self.lower_expr(expr)?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond,
                    then_block: on_true,
                    else_block: on_false,
                }));
                Ok(())
            }
        }
    }

    /// `left && right` or `left || right` as jumps. The right side runs only
    /// where the left didn't decide.
    fn lower_logic_to(
        &mut self,
        op: BinOp,
        left: &Expr,
        right: &Expr,
        on_true: crate::BlockId,
        on_false: crate::BlockId,
    ) -> Result<(), LoweringError> {
        let rhs_block = self.builder.create_block();
        if matches!(op, BinOp::And) {
            let before = self.locals.clone();
            self.lower_cond_to(left, rhs_block, on_false)?;
            // A resource bound on the left leaks where `right` fails: the
            // chain's else can't see it, so nothing could consume it.
            for (local, _) in self.locals.values() {
                if before.values().any(|(l, _)| l == local) {
                    continue;
                }
                if let Some(ty) = self.linear_bindings.get(local) {
                    let ty = ty.clone();
                    self.builder.note_chain_binding(crate::ChainBinding { local: *local, ty, at: left.span, next_test: right.span });
                }
            }
            self.builder.switch_to_block(rhs_block);
            return self.lower_cond_to(right, on_true, on_false);
        }
        // No binding crosses `||`: the right side runs where the left failed,
        // and the branch can't tell which side held.
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        self.lower_cond_to(left, on_true, rhs_block)?;
        self.locals = saved_locals.clone();
        self.builder.switch_to_block(rhs_block);
        self.lower_cond_to(right, on_true, on_false)?;
        self.builder.close_scope();
        self.locals = saved_locals;
        Ok(())
    }

    /// `inner? as name` as jumps: on to `on_true` with the payload bound, or
    /// to `on_false`.
    fn lower_is_present_to(
        &mut self,
        inner: &Expr,
        name: &str,
        on_true: crate::BlockId,
        on_false: crate::BlockId,
    ) -> Result<(), LoweringError> {
        let (val, scrutinee_ty) = self.lower_expr(inner)?;
        let niche = self.option_niche(inner, &scrutinee_ty);
        let is_niche = niche.is_some();
        let tag = self.emit_option_tag(&val, niche);
        // Tag 0 is present.
        let is_present = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: is_present,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Eq,
                left: MirOperand::Local(tag),
                right: MirOperand::Constant(MirConst::Int(0)),
            },
        }));
        let bind_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(is_present),
            then_block: bind_block,
            else_block: on_false,
        }));

        self.builder.switch_to_block(bind_block);
        let payload_ty = self.presence_payload_type(inner, &scrutinee_ty);
        self.bind_presence_payload(name, inner, &val, &payload_ty, is_niche);
        self.note_parts_named(inner, &[name.to_string()], inner.span);
        if let Some(Type::Result { ok, .. }) = self.ctx.lookup_raw_type(inner.id).as_deref() {
            if self.owns_scrutinee(inner) {
                self.note_linear_bindings(&[(name.to_string(), (**ok).clone())]);
            }
        }
        if let Some((bound, _)) = self.locals.get(name).cloned() {
            self.carry_view(bound, name, &val, inner.span);
            // `s.next? as n` reads the box where `s` keeps it; a bare
            // `o? as v` moves `o`'s box to `v` instead.
            if self.holds_in_place(inner) && matches!(payload_ty, MirType::Heap(_)) {
                let ty = self.ctx.lookup_raw_type(inner.id).map(std::borrow::Cow::into_owned);
                let payload = ty.as_ref().and_then(|t| t.as_option()).cloned();
                self.note_box_binding(bound, name, inner, payload.as_ref());
            }
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: on_true }));
        Ok(())
    }

    /// `scrutinee is Pattern` as jumps: on to `on_true` with the pattern's
    /// names bound, or to `on_false`. The bare `IsPattern` lowering, for a
    /// test used as a value, is just a tag comparison and binds nothing.
    fn lower_is_pattern_to(
        &mut self,
        scrutinee: &Expr,
        pattern: &rask_ast::expr::Pattern,
        on_true: crate::BlockId,
        on_false: crate::BlockId,
    ) -> Result<(), LoweringError> {
        let (val, val_ty) = self.lower_scrutinee(scrutinee)?;
        // An or-pattern first: one nested in a struct pattern's field splits
        // the whole pattern into alternatives (#2116).
        if super::match_lower::contains_or(pattern) {
            return self.lower_is_or_pattern_to(scrutinee, val, val_ty, pattern, on_true, on_false);
        }
        if matches!(val_ty, MirType::Struct(_)) && matches!(&pattern.kind, rask_ast::expr::PatternKind::Struct { .. }) {
            return self.lower_struct_is_to(scrutinee, val, val_ty, pattern, on_true, on_false);
        }
        let niche = self.option_niche(scrutinee, &val_ty);
        let is_niche = niche.is_some();
        let test = self.emit_is_test(scrutinee, &val, &val_ty, niche, pattern, on_false)?;
        let payload_ty = self.tested_bind_type(scrutinee, pattern, &val_ty, is_niche)?;
        self.bind_tested_pattern(&test, pattern, scrutinee, val, payload_ty, is_niche, &val_ty);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: on_true }));
        Ok(())
    }

    /// The payload type behind an `x?` scrutinee.
    pub(crate) fn presence_payload_type(&mut self, inner: &Expr, scrutinee_ty: &MirType) -> MirType {
        Self::better_payload_ty(
            self.extract_payload_type(inner),
            Self::payload_of_mir(scrutinee_ty),
        )
        .unwrap_or_else(|| crate::fallback::unknown_type("lower/expr:presence_payload"))
    }

    /// Bind an `x? as v` payload as a local in the current block. Shared by the
    /// `if` form and the `while` form, so a loop reads the payload exactly the
    /// way the branch does.
    ///
    /// `inner` is the scrutinee: a payload read out of borrowed storage
    /// (`v.get(i)? as l`, `slots[0]? as l`) is a copy, and takes references
    /// of its own when it's Copy.
    pub(crate) fn bind_presence_payload(
        &mut self,
        name: &str,
        inner: &Expr,
        val: &MirOperand,
        payload_ty: &MirType,
        is_niche: bool,
    ) {
        let local = self.builder.alloc_local(name.to_string(), payload_ty.clone());
        let rvalue = if is_niche {
            MirRValue::Use(val.clone())
        } else {
            self.payload_field(val.clone(), &MirType::Option(Box::new(payload_ty.clone())), payload_ty)
        };
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue }));
        if self.reads_borrowed_storage(inner) {
            let payload = self.ctx.lookup_raw_type(inner.id).and_then(|t| t.as_option().cloned());
            if let Some(payload) = payload {
                self.retain_bound_copy(local, &payload);
            }
        }
        self.locals.insert(name.to_string(), (local, payload_ty.clone()));
    }

    /// Block expression: lower each statement, last expression is the value.
    /// A fresh linear value no variable holds yet owes a consume like a
    /// named one (mem.linear/L1, conc.async/H1): a statement's value is
    /// dropped as soon as it's made, a block's last value unless the block
    /// hands it on. A bare name is a variable, owed where it was bound, and
    /// a field of one (`p.b`) is owed by its owner, field by field.
    /// The local an `if`/`match` joins its arms' values in, or a `loop` its
    /// `break` values, is a join: each
    /// arm's value pays its debt by moving there (`check::moves`), even when
    /// the other arms diverge. When the value is linear the join owes a
    /// consume of its own and pays by moving on. A statement's value is noted
    /// where the statement is lowered.
    fn note_branch_value(&mut self, e: &Expr, is_stmt: bool, value: &MirOperand) {
        if is_stmt {
            return;
        }
        if let MirOperand::Local(l) = value {
            self.builder.note_branch_result(*l);
            if self.builder.joins_held_views(*l) {
                self.builder.note_held_join(*l);
            } else if let Some(mixed) = self.builder.mixed_join(*l) {
                let ty = self.checked_type_of(e).filter(|t| self.ctx.type_defs.is_linear_value(t));
                if let Some(ty) = ty {
                    if let Some(view) = mixed {
                        let ty = self.ctx.type_defs.display_type_names(&ty).to_string();
                        let (part, holder, part_at) = (view.path, view.root, view.at);
                        self.builder.note_mixed_join(crate::MixedJoin { part, holder, ty, part_at, at: e.span });
                    }
                    // Reported as that, once: neither a view nor an owner.
                    self.builder.note_held_join(*l);
                }
            }
        }
        self.note_unnamed_linear(e, value);
    }

    pub(super) fn note_unnamed_linear(&mut self, e: &Expr, value: &MirOperand) {
        let (MirOperand::Local(l), Some(ty)) = (value, self.checked_type_of(e)) else { return };
        // A value read out of a place is owed by whoever holds the place: a
        // variable, a collection's element (`c[0]`), a box's payload (`*b`).
        // Only a value made right here (a call, a literal, a block) is
        // nobody's. `give(c[0])` once counted the element as made and
        // dropped by the call.
        let mut place = e;
        loop {
            place = match &place.kind {
                ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => object,
                ExprKind::Unwrap { expr, .. } => expr,
                ExprKind::NullCoalesce { value, .. } => value,
                _ => break,
            };
        }
        let held = matches!(
            place.kind,
            ExprKind::Ident(_)
                | ExprKind::Index { .. }
                | ExprKind::DynamicField { .. }
                | ExprKind::Unary { op: UnaryOp::Deref, .. }
        );
        if held || self.builder.is_linear(*l) || !self.ctx.type_defs.is_linear_value(&ty) {
            return;
        }
        // An element or field read stays where it was read, which pays for it.
        if self.builder.view(*l).is_some_and(crate::View::held_where_read) || self.builder.is_held_join(*l) {
            return;
        }
        let shown = self.ctx.type_defs.display_type_names(&ty).to_string();
        // Which variants owe, as a named one records: a `match` on the temp
        // then settles it on an arm whose variant holds nothing. Without
        // them `match { Holder.One(Conn(id: 3)) } { … Holder.Empty => {} }`
        // read the empty arm as dropping the value (#2425's review).
        let variants = self.variant_debts(&ty);
        self.builder.note_linear(*l, crate::Owed { discarded: Some(shown.clone()), variants, ..Default::default() });
        // A struct or tuple holding several resources is owed part by part,
        // as a named one is: `eat(Two(a: mk(1), b: mk(2)).a)` pays `a` and
        // leaves `b` owed, where taking `a` once paid for the whole temp
        // (#2874).
        let debts = self.field_debts(&ty, 0);
        let name = if matches!(ty, Type::Tuple(_)) { shown } else { format!("{shown}(…)") };
        self.note_field_debts(*l, &name, debts);
    }

    pub(super) fn lower_block(&mut self, stmts: &[Stmt]) -> Result<TypedOperand, LoweringError> {
        let mut last_val = MirOperand::Constant(MirConst::Int(0));
        let mut last_ty = MirType::Void;
        // Block scope: any const/mut declared inside the braces shadows but
        // doesn't leak out. Snapshot the locals map and restore after.
        //
        // Comptime-known strings are scoped the same way, and for the same
        // reason. A `let w = "limit"` inside the braces shadowing an outer
        // `let w = "spent"` used to overwrite the entry and keep it after the
        // block ended, so a later `b.(w)` read the inner name — the interpreter
        // said `spent`, native said `limit`, and nothing complained.
        let saved_locals = self.locals.clone();
        self.builder.open_scope();
        let saved_comptime_strings = self.comptime_strings.clone();
        // ctrl.ensure/EN1: an `ensure` runs when its *enclosing block* exits,
        // not when the function does. Loop bodies did this already (they lower
        // their statements directly and call `close_loop_body`), so a bare
        // block, an `if`/`else` body and a match arm — everything that reaches
        // MIR as a block expression — left their ensures on the stack for the
        // function's exit to drain: `{ ensure push(1); push(0) } push(2)` gave
        // 0,2,1 instead of 0,1,2, and a file opened in a block to bound its
        // lifetime stayed open for the whole function (#929).
        let ensure_depth = self.ensure_stack.len();
        for (i, stmt) in stmts.iter().enumerate() {
            if i == stmts.len() - 1 {
                if let StmtKind::Expr(e) = &stmt.kind {
                    let (val, ty) = self.lower_expr(e)?;
                    self.note_unnamed_linear(e, &val);
                    last_val = val;
                    last_ty = ty;
                    continue;
                }
                if let StmtKind::ComptimeIf(e) = &stmt.kind {
                    (last_val, last_ty) = self.lower_comptime_if_value(stmt, e)?;
                    continue;
                }
            }
            self.lower_stmt(stmt)?;
        }
        // An exit that already terminated ran its own chain — `return` emits a
        // CleanupReturn covering everything still on the stack, `break` and
        // `continue` drain back to the loop's depth. Only the fall-through
        // exit is left to us.
        if self.builder.current_block_unterminated() {
            let tail_span = stmts.last().map_or(Span::new(0, 0), |s| s.span);
            (last_val, last_ty) = self.settle_block_value((last_val, last_ty), ensure_depth, tail_span);
            self.emit_scope_cleanup(ensure_depth);
        }
        self.ensure_stack.truncate(ensure_depth);
        self.builder.close_scope();
        self.locals = saved_locals;
        self.comptime_strings = saved_comptime_strings;
        Ok((last_val, last_ty))
    }
} // end impl MirLowerer

/// The field a struct literal's store writes, named by its layout and position.
fn field_slot(
    result_ty: &MirType,
    layout: Option<&rask_layout::StructLayout>,
    name: &str,
) -> Option<crate::FieldSlot> {
    let MirType::Struct(sid) = result_ty else { return None };
    let index = layout?.fields.iter().position(|f| f.name == name)?;
    Some(crate::FieldSlot { layout: sid.id, field: index as u32 })
}

/// The MIR type a C macro call answers: the Rask number its C result type is,
/// as the checker settled it (struct.c-interop/PP4).
fn c_macro_result(call: &rask_c_parse::cexpr::MacroCall, target: rask_ast::Target) -> MirType {
    if let rask_c_parse::CType::Pointer(_) = rask_c_parse::cexpr::canonical(&call.result) {
        return MirType::Ptr;
    }
    match rask_c_parse::cexpr::rask_scalar(&call.result, target) {
        Some("bool") => MirType::Bool,
        Some("i8") => MirType::I8,
        Some("u8") => MirType::U8,
        Some("i16") => MirType::I16,
        Some("u16") => MirType::U16,
        Some("i32") => MirType::I32,
        Some("u32") => MirType::U32,
        Some("u64") => MirType::U64,
        Some("f32") => MirType::F32,
        Some("f64") => MirType::F64,
        // The checker records only numbers and pointers; i64 is the last.
        _ => MirType::I64,
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    fn constant(ty: &str, field: &str, target: rask_ast::Target) -> Option<(i64, MirType)> {
        match primitive_type_constant(ty, field, target)? {
            (MirOperand::Constant(MirConst::Int(n)), ty) => Some((n, ty)),
            _ => None,
        }
    }

    /// `usize.MAX` is the target's: a 32-bit pointer's largest value is
    /// `u32::MAX`, and `isize` ranges over 32 bits there. It was the 64-bit
    /// value on every target.
    #[test]
    fn pointer_sized_limits_follow_the_target() {
        let arm = rask_ast::Target::for_arch("arm");
        let x86 = rask_ast::Target::LP64;
        assert_eq!(constant("usize", "MAX", arm), Some((u32::MAX as i64, MirType::U32)));
        assert_eq!(constant("isize", "MIN", arm), Some((i32::MIN as i64, MirType::I32)));
        assert_eq!(constant("isize", "MAX", arm), Some((i32::MAX as i64, MirType::I32)));
        assert_eq!(constant("usize", "MAX", x86), Some((u64::MAX as i64, MirType::U64)));
        assert_eq!(constant("isize", "MIN", x86), Some((i64::MIN, MirType::I64)));
    }
}

/// One step from a container element to a place inside it.
enum ElementStep<'e> {
    Field(&'e str),
    /// A fixed array's slot, at this index.
    Slot(&'e Expr),
}

/// What a borrowed collection element is handed to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ElemBorrow {
    /// A `mutate` argument of aggregate type: the callee writes through it.
    Aggregate,
    /// A `mutate` argument of scalar type, itself passed as a pointer.
    Scalar,
    /// A `mutate self` receiver: as `Aggregate`, but a container is its handle.
    Receiver,
}

/// Interfaces the compiler provides for every type: their methods (`clone`,
/// `hash`, `eq`, `compare`, `to_string`, `debug`) can be called on any value.
const EVERY_TYPE_INTERFACES: [&str; 6] = ["Equal", "Comparable", "Hashable", "Cloneable", "Displayable", "Debug"];

/// The runtime function that writes a scalar as text, what `x.to_string()`
/// on a number, `bool` or `char` calls.
pub(crate) fn scalar_render_fn(ty: &MirType) -> &'static str {
    match ty {
        MirType::I64 | MirType::I32 | MirType::I16 | MirType::I8 => "rask_i64_to_string",
        // Unsigned values print unsigned. Shared with the signed
        // helper, `u8` 200 came out as -56 (#326).
        MirType::U64 | MirType::U32 | MirType::U16 | MirType::U8 => "rask_u64_to_string",
        // 128-bit values need their own renderers: the 64-bit ones
        // take the low half and print a different number (#762).
        MirType::I128 => "rask_i128_to_string",
        MirType::U128 => "rask_u128_to_string",
        MirType::F64 => "rask_f64_to_string",
        MirType::F32 => "rask_f32_to_string",
        MirType::Bool => "rask_bool_to_string",
        MirType::Char => "rask_char_to_string",
        _ => "rask_i64_to_string",
    }
}

/// `[0]`, `[i]` or `[…]`: how an index reads in a message.
fn index_text(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::Index { index, .. } => match &index.kind {
            ExprKind::Int(n, _) => format!("[{n}]"),
            ExprKind::Ident(n) => format!("[{n}]"),
            _ => "[…]".to_string(),
        },
        _ => "[…]".to_string(),
    }
}

fn type_is_not_a_value(t: &impl std::fmt::Display) -> LoweringError {
    LoweringError::InvalidConstruct(format!("the type `{t}` is not a value; only a call on it is"))
}

fn comptime_fields_not_written_out() -> LoweringError {
    LoweringError::InvalidConstruct(
        "internal: a struct literal's `comptime for` reached lowering without being written out".to_string(),
    )
}

/// A struct or variant literal being built (`begin_literal`).
struct Literal {
    local: crate::LocalId,
    ty: MirType,
    started: bool,
}
