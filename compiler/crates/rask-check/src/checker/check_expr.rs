// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Expression type inference and specific type checks.

use rask_ast::coercion::CoercionSite;
use rask_ast::expr::{BinOp, CallArg, ConvertKind, Expr, ExprKind, MatchArm, Pattern, PatternKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::{NodeId, Span};
use rask_resolve::{SymbolId, SymbolKind};

use rask_types::TypeDef;
use super::errors::{FreeConversion, IndexErrorKind, InvalidCastClass, TypeArgSite, TypeError};
use super::inference::{LiteralKind, TypeConstraint};
use super::parse_type::resolve_type_expr;
use rask_ast::ty::TypeExpr;
use super::TypeChecker;

use rask_types::{ArrayLen, FnParam, GenericArg, Type};
use rask_ast::ty::ParamMode;


/// A `_` standing in for a whole column of a tuple's coverage rows. Only ever
/// compared, never stored or looked up, so it needs no id of its own.
static WILDCARD: Pattern = Pattern { id: rask_ast::NodeId::DUMMY, kind: PatternKind::Wildcard, span: Span::new(0, 0) };

/// How one pattern bears on one branch of a `T or E` column.
enum LeafTest {
    Whole,
    Inside,
    Elsewhere,
}

/// What a matched value splits into for the coverage check.
enum Columns {
    Tuple(Vec<Type>),
    /// The struct's name and its fields in declared order.
    Struct(String, Vec<(String, Type)>),
    /// Each variant and its payload.
    Enum(Vec<(String, Vec<Type>)>),
    Bool,
    /// The branches of a `T or E` in a field or payload: a type test picks
    /// one, a variant pattern tests inside an enum branch.
    Leaves(Vec<Type>),
    /// Values that can't be listed.
    Opaque,
}

impl TypeChecker {
    /// Walk a block body and return the type it produces.
    ///
    /// Every statement is walked exactly once. A trailing expression statement
    /// is walked in *value* position (`infer_expr`) instead of statement
    /// position (`check_stmt`) — never both. Doing both is what printed the
    /// same error twice at the same span: once per walk, and four times at two
    /// levels of nesting, since each block's last statement is re-walked by its
    /// parent (#695).
    ///
    /// The two walks were never interchangeable. `check_stmt` sets
    /// `in_stmt_expr`, which makes a trailing `if` return unit and leaves its
    /// branches unconstrained. Value position is the right one for a block's
    /// result, so that's the one kept — plus the two things `check_stmt` would
    /// have done afterwards for an expression statement.
    pub(super) fn check_block_body(&mut self, body: &[Stmt]) -> Type {
        self.check_block_body_expecting(body, None)
    }

    /// A block whose value fills a slot of a known type: the tail is checked
    /// against it, the way a bare expression in that slot would be.
    /// A block whose value is discarded: its last expression is a statement.
    pub(super) fn check_block_body_as_stmt(&mut self, body: &[Stmt]) -> Type {
        self.check_block_tail(body, None, true, false)
    }

    pub(super) fn check_block_body_expecting(&mut self, body: &[Stmt], expected: Option<&Type>) -> Type {
        self.check_block_tail(body, expected, false, true)
    }

    /// `note` says whether the tail boxes into an interface slot itself, or
    /// whether whatever holds the block does it (an `if`/`match` arm's block).
    fn check_block_tail(&mut self, body: &[Stmt], expected: Option<&Type>, as_stmt: bool, note: bool) -> Type {
        let value_stmt_idx = match body.last() {
            Some(last) if matches!(last.kind, StmtKind::Expr(_) | StmtKind::ComptimeIf(_)) => Some(body.len() - 1),
            _ => None,
        };
        for (i, stmt) in body.iter().enumerate() {
            if Some(i) == value_stmt_idx {
                break;
            }
            self.check_stmt(stmt);
            self.solve_constraints();
        }
        match body.last() {
            Some(last) => match &last.kind {
                StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => {
                    if matches!(last.kind, StmtKind::ComptimeIf(_)) && !self.comptime_for_bindings.is_empty() {
                        self.check_unrolled_comptime_if(last);
                    }
                    let ty = match expected {
                        Some(want) => self.infer_in_slot(e, want, note),
                        None if as_stmt => self.infer_stmt_expr(e),
                        None => self.infer_expr(e),
                    };
                    self.check_bare_sync_access(e);
                    self.clear_expression_borrows();
                    self.solve_constraints();
                    ty
                }
                StmtKind::Return(_) | StmtKind::Break { .. } | StmtKind::Continue(_) => Type::Never,
                _ => Type::Unit,
            },
            None => Type::Unit,
        }
    }
    /// A lane literal's count against the slot's. A count still open (the
    /// `N` of `Shape<comptime N>` in `Shape.Full([1.0, 2.0, 3.0, 4.0])`,
    /// before the annotation has said `Shape<4>`) is bound to the literal's
    /// instead of refused (#2498).
    fn settle_lane_count(&mut self, elem: &Type, lanes: ArrayLen, found: ArrayLen, span: Span) -> ArrayLen {
        if found == lanes {
            return lanes;
        }
        let want = Type::SimdVector { elem: Box::new(elem.clone()), lanes: lanes.clone() };
        let open = matches!(&lanes, ArrayLen::Of(t) if matches!(self.ctx.apply(t), Type::Var(_)));
        if open {
            let got = Type::SimdVector { elem: Box::new(elem.clone()), lanes: found.clone() };
            if self.unify(&want, &got, span).is_ok() {
                return found;
            }
        }
        self.errors.push(TypeError::LaneCountMismatch { ty: want, lanes: lanes.clone(), found, span });
        lanes
    }

    /// Infer expression type with an expected type hint for unsuffixed literals.
    /// Falls through to normal inference for non-literal or suffixed expressions.
    pub(super) fn infer_expr_expecting(&mut self, expr: &Expr, expected: &Type) -> Type {
        self.infer_in_slot(expr, expected, true)
    }

    /// `infer_expr_expecting`, with `note` false when something outside
    /// `expr` boxes it into an interface slot: an `if`/`match` arm or a `??`
    /// fallback hands its value to the whole, which is what gets boxed.
    fn infer_in_slot(&mut self, expr: &Expr, expected: &Type, note: bool) -> Type {
        if matches!(expected, Type::Error) {
            self.refused_slot(expr);
        }
        // A bare number filling a `T?` slot is the payload, not the slot. An
        // optional expectation says nothing an integer literal can take, so the
        // literal stayed open and defaulted to `i32`: `a[1] = 5` into an
        // `[i64?; 3]` stored four bytes into an eight-byte payload, and the
        // upper half came back as whatever the stack held (#835).
        // A collection literal is the same case one shape out: `let o: Vec<i64>?
        // = [7, 42]` fills the *present* side, so what the literal is being
        // asked for is the `Vec<i64>` inside. Left unpeeled, the slot said
        // nothing the literal could read and it typed itself from its own
        // elements — `expected Vec<i64>, found [i32; 2]` (#1233). The layer it
        // skipped is added back by the ordinary optional widening at the
        // binding.
        // A tuple or struct literal is the same again: `Boxed(v: 10)` into
        // `Boxed<i64?>?` reads its type arguments from the `Boxed<i64?>`
        // (#2429).
        if matches!(
            expr.kind,
            ExprKind::Int(..) | ExprKind::Float(..) | ExprKind::Array(..) | ExprKind::ArrayRepeat { .. }
                | ExprKind::Tuple(..) | ExprKind::StructLit { .. }
        ) {
            if let Some(inner) = expected.as_option() {
                let inner = inner.clone();
                return self.infer_in_slot(expr, &inner, note);
            }
        }
        match &expr.kind {
            ExprKind::EmbedFile { .. } => return self.check_embed_file(expr, Some(expected)),
            // `comptime { [1, 2] }` in a `Vec<i64>` slot is the literal in that
            // slot: the block's value is what's being asked for. A field's
            // default is spliced in as one, so a `Vec` default written as a
            // list came out `[string; 2]` against its own field (type.structs/FD1).
            ExprKind::Comptime { body } => {
                let ty = self.check_block_body_expecting(body, Some(expected));
                self.node_types.insert(expr.id, ty.clone());
                self.note_node_origin(expr);
                return ty;
            }
            // An unsuffixed literal takes the slot's type, including the two
            // magnitude bands that only rule types out. Taking the expectation
            // is what turns `let a: i128 = <too big>` into "this literal is out
            // of range for `i128`" instead of a type mismatch against whatever
            // the literal would have defaulted to.
            ExprKind::Int(value, suffix)
                if Self::is_integer_type(expected) && Self::int_literal_is_open(suffix) =>
            {
                let ty = expected.clone();
                self.node_types.insert(expr.id, ty.clone());
                let bit_pattern = Self::int_literal_is_bit_pattern(*value, suffix);
                self.pending_int_literals.push((*value, bit_pattern, ty.clone(), expr.span));
                return ty;
            }
            ExprKind::Float(_, None) if Self::is_float_type(expected) => {
                let ty = expected.clone();
                self.node_types.insert(expr.id, ty.clone());
                return ty;
            }
            // `none` carries no payload type of its own, so the slot it lands in
            // is the only thing that can say what it's an absent *what*. Typed
            // from itself it comes out `Option<?>` and the variable is still
            // there at the end — the unification that should have closed it runs
            // after the node has been recorded.
            ExprKind::None if expected.is_option() => {
                let ty = expected.clone();
                self.node_types.insert(expr.id, ty.clone());
                self.note_node_origin(expr);
                return ty;
            }
            // CV1a: push the expectation into a tuple literal's elements, so each
            // one is checked against the slot it fills and the tuple's recorded
            // type is the annotated shape. Typed from its elements instead, the
            // literal's node type stayed `(u32, u16)` while the binding was
            // `(i64, i32)` — element-wise unification accepted the widening, but
            // MIR then built the slot at the *source* layout and the destination
            // read fields that were never at those offsets.
            ExprKind::Tuple(elements) => {
                if let Type::Tuple(expected_elems) = expected {
                    if expected_elems.len() == elements.len() && !elements.is_empty() {
                        // An element fills its slot as a collection element
                        // does: `(one, 3)` into `(*func(), i64)` passes `one`'s
                        // code address (struct.c-interop/CB1), `(v, 3)` into
                        // `(Sequence<i64>, i64)` starts a sequence (SEQ48), and
                        // `(5, 3)` into `(i64?, i64)` gains the layer (#2429).
                        for (e, want) in elements.iter().zip(expected_elems.iter()) {
                            let got = self.infer_expr_expecting(e, want);
                            self.coerce_into(CoercionSite::CollectionElement, got, want.clone(), Some(e.id), e.span);
                        }
                        let ty = expected.clone();
                        self.node_types.insert(expr.id, ty.clone());
                        return ty;
                    }
                }
            }
            // `return try n` is often the only thing in a body that can pin a
            // generic stub's success type — `let n = s.parse(); return try n`
            // has nothing else to say what `n` is. The expectation never reached
            // `try`, so the coercion queued behind the return waited on a
            // variable that only that same coercion could ever bind. The solver
            // stops when a pass makes no progress and drops what's left without
            // a word, so the binding came out "type is still open here" (#961).
            //
            // Only a last resort, once the solver has settled what it can:
            // pinned at once, `return try read(p).len()` in a `u64 or E`
            // function bound the deferred `len` call's result to `u64` before
            // the method said `usize`, and the two have to match exactly. The
            // `usize` widens into the return like any value does.
            ExprKind::Try { .. } => {
                let got = self.infer_expr(expr);
                // `try` peels one branch, so what's expected of it is the
                // success side of what's expected of the `return`.
                let want = match expected {
                    Type::Result { ok, .. } => (**ok).clone(),
                    other => other.clone(),
                };
                if matches!(self.ctx.apply(&got), Type::Var(_))
                    && !matches!(self.ctx.apply(&want), Type::Var(_))
                {
                    self.open_try_returns.push((got.clone(), want, expr.span));
                }
                // An arm of a branch leaves the boxing to the whole branch,
                // like every other arm: boxed here, a `try` arm next to a
                // plain one handed lowering two types for one result.
                if note {
                    self.note_interface_coercion(expr, expected, &got);
                }
                return got;
            }
            // std.collections: `[1, 2, 3]` is a collection literal, and the slot
            // it lands in says which collection and what element type. Typed from
            // its own elements instead, `let xs: [i64?; 3] = [1, 2, 3]` reported
            // "expected `i64?`, found `i64`" — the literal never learned that its
            // elements fill optional slots, so no element could widen (#771).
            ExprKind::Array(elements) => {
                // type.simd/C1: a lane literal lists every lane, each at the
                // lane type.
                if let Type::SimdVector { elem, lanes } = self.ctx.apply(expected) {
                    for element in elements.iter() {
                        let got = self.infer_expr_expecting(element, &elem);
                        self.coerce_into(
                            CoercionSite::CollectionElement,
                            got,
                            (*elem).clone(),
                            Some(element.id),
                            element.span,
                        );
                    }
                    let lanes = self.settle_lane_count(&elem, lanes, ArrayLen::Known(elements.len()), expr.span);
                    let ty = Type::SimdVector { elem, lanes };
                    self.node_types.insert(expr.id, ty.clone());
                    return ty;
                }
                if let Some(want_elem) = self.collection_elem_type(expected) {
                    for element in elements.iter() {
                        let got = self.infer_expr_expecting(element, &want_elem);
                        self.coerce_into(
                            CoercionSite::CollectionElement,
                            got,
                            want_elem.clone(),
                            Some(element.id),
                            element.span,
                        );
                    }
                    // The literal's own type is the destination's shape with the
                    // element type it was given — MIR builds the slot from this,
                    // so a `[i64?; 3]` has to say so here. An empty literal has
                    // nothing of its own to say and takes the shape whole.
                    let ty = match expected {
                        Type::Array { .. } => Type::Array {
                            elem: Box::new(want_elem),
                            len: elements.len().into(),
                        },
                        other => other.clone(),
                    };
                    self.node_types.insert(expr.id, ty.clone());
                    return ty;
                }
                // A `Vec` slot whose element type is still open — a generic
                // struct's `Vec<T>` field before anything has said what `T`
                // is. The slot still says which collection; only the element
                // type has to come from the elements. Without this the literal
                // stayed a fixed array and `Bag { items: ["a", "b"] }` failed
                // with "expected `Vec<_>`, found `[string; 2]`" (#1437).
                if let Some(open_elem) = self.open_vec_elem(expected) {
                    let own = self.infer_expr(expr);
                    if let Type::Array { elem, .. } = self.ctx.apply(&own) {
                        if let Err(e) = self.unify(&open_elem, &elem, expr.span) {
                            self.errors.push(e);
                        }
                    }
                    let ty = expected.clone();
                    self.node_types.insert(expr.id, ty.clone());
                    return ty;
                }
            }
            ExprKind::StructLit { .. } => {
                self.struct_lit_expectations.insert(expr.id, self.ctx.apply(expected));
            }
            // `[one; 2]` into `[*func(); 2]`: the repeated value fills an
            // element slot like any listed element does, so it is coerced to
            // it (struct.c-interop/CB1, SEQ48). Typed on its own it came out
            // `func()` and the array was refused (#2429).
            ExprKind::ArrayRepeat { .. } => {
                // type.simd/C2: `[x; N]` fills every lane with `x`.
                if let Type::SimdVector { elem, lanes } = self.ctx.apply(expected) {
                    let got = self.infer_array_repeat(expr, Some(&elem));
                    let lanes = match self.ctx.apply(&got) {
                        Type::Array { len: found, .. } => self.settle_lane_count(&elem, lanes, found, expr.span),
                        _ => lanes,
                    };
                    let ty = Type::SimdVector { elem, lanes };
                    self.node_types.insert(expr.id, ty.clone());
                    self.note_node_origin(expr);
                    return ty;
                }
                if let Type::Array { elem, .. } = self.ctx.apply(expected) {
                    let ty = self.infer_array_repeat(expr, Some(&elem));
                    self.node_types.insert(expr.id, ty.clone());
                    self.note_node_origin(expr);
                    return ty;
                }
            }
            // A closure's unannotated parameters take their types from the slot
            // before the body is checked. Typed from the body instead, a
            // `SequenceMut` source's `yield(c)` made `yield` a
            // `func(Counter) -> bool`; the missing `mutate` at that call then
            // surfaced as a function-type mismatch at the closure header, with
            // a fix that asked for a `mutate` closure parameter (#1514).
            ExprKind::Closure { params, .. } => {
                let want = self.ctx.apply(expected);
                let want = match self.sequence_element(&want) {
                    Some(elem) => Self::sequence_fn_shape(elem),
                    None => want,
                };
                if let Type::Fn { params: want_params, ret: want_ret } = want {
                    if want_params.len() == params.len() {
                        self.closure_param_expectations
                            .insert(expr.id, want_params);
                        // An integer return is a typed slot a narrower
                        // body widens into (CV1a): `|| a` with `a: i32`
                        // fills a `func() -> i64`.
                        let ret_now = self.ctx.apply(&want_ret);
                        if matches!(ret_now, Type::Result { .. }) || Self::is_integer_type(&ret_now) {
                            self.closure_return_expectations.insert(expr.id, *want_ret);
                        }
                    }
                }
            }
            // A branching expression hands the slot on to whatever produces
            // its value: each arm, a block's tail, a `??` fallback. Inferred
            // without it, `if c { [1, 2] } else { [3, 4] }` into `[i64?; 2]`
            // typed each arm from its own elements and then failed against
            // the slot (#2494).
            ExprKind::If { .. } | ExprKind::IfLet { .. } | ExprKind::Match { .. } | ExprKind::Block(_)
            | ExprKind::NullCoalesce { .. } => {
                let want = self.ctx.apply(expected);
                if !matches!(want, Type::Error | Type::Var(_)) {
                    self.slot_type = Some(want);
                }
            }
            _ => {}
        }
        let ty = self.infer_expr(expr);
        if note {
            self.note_interface_coercion(expr, expected, &ty);
        }
        ty
    }

    /// The element type a collection literal's members fill, for the shapes
    /// `[…]` can take: a fixed array, a slice, or a `Vec`.
    ///
    /// `None` when the destination isn't one of those, or when its element type
    /// is still open — an unresolved element says nothing to push into the
    /// members, and forcing one would pin them to a variable.
    fn collection_elem_type(&self, expected: &Type) -> Option<Type> {
        let elem = match expected {
            Type::Array { elem, .. } => (**elem).clone(),
            Type::Generic { base, args } if self.types.type_name(*base) == "Vec" => {
                match args.first()? {
                    GenericArg::Type(t) => (**t).clone(),
                }
            }
            Type::UnresolvedGeneric { name, args } if name == "Vec" => {
                match args.first()? {
                    GenericArg::Type(t) => (**t).clone(),
                }
            }
            _ => return None,
        };
        if matches!(elem, Type::Var(_) | Type::Error) {
            return None;
        }
        Some(elem)
    }

    /// `@embed_file("path")`: the file's bytes as the `string` or `Vec<u8>`
    /// the slot asks for (ctrl.comptime/CT40–CT44). Nothing else says which,
    /// so a slot that's neither, or no slot, is an error.
    fn check_embed_file(&mut self, expr: &Expr, expected: Option<&Type>) -> Type {
        let ExprKind::EmbedFile { path, contents } = &expr.kind else { unreachable!() };
        let span = expr.span;
        let bytes = match contents {
            Some(Ok(bytes)) => Some(bytes),
            Some(Err(reason)) => {
                self.errors.push(TypeError::EmbedFileUnreadable { path: path.clone(), reason: reason.clone(), span });
                None
            }
            None => {
                self.errors.push(TypeError::EmbedFileUnreadable {
                    path: path.clone(),
                    reason: "this program was given as text, with no file to find it beside".to_string(),
                    span,
                });
                None
            }
        };
        let expected = expected.map(|t| self.ctx.apply(t)).filter(|t| !matches!(t, Type::Var(_)));
        let ty = match &expected {
            Some(Type::String) => {
                if let Some(Err(e)) = bytes.map(|b| std::str::from_utf8(b)) {
                    self.errors.push(TypeError::EmbedFileNotUtf8 { path: path.clone(), offset: e.valid_up_to(), span });
                }
                Type::String
            }
            Some(t) if self.collection_elem_type(t).is_some_and(|e| e == Type::U8)
                && !matches!(t, Type::Array { .. }) =>
            {
                t.clone()
            }
            Some(Type::Error) => Type::Error,
            other => {
                self.errors.push(TypeError::EmbedFileNeedsType { found: other.clone(), span });
                Type::Error
            }
        };
        self.node_types.insert(expr.id, ty.clone());
        self.note_node_origin(expr);
        ty
    }

    /// The element variable of a `Vec` destination whose element type hasn't
    /// been decided yet. `collection_elem_type` covers the decided case.
    fn open_vec_elem(&self, expected: &Type) -> Option<Type> {
        let args = match expected {
            Type::Generic { base, args } if self.types.type_name(*base) == "Vec" => args,
            Type::UnresolvedGeneric { name, args } if name == "Vec" => args,
            _ => return None,
        };
        match args.first()? {
            GenericArg::Type(t) if matches!(self.ctx.apply(t), Type::Var(_)) => Some((**t).clone()),
            _ => None,
        }
    }

    /// Type a collection literal's elements now and its shape once its slot is
    /// known: a method argument whose method isn't known yet, because the
    /// receiver isn't. See `TypeConstraint::CollectionLiteral`.
    fn defer_collection_literal(&mut self, expr: &Expr, elements: &[Expr]) -> Type {
        let elems = elements
            .iter()
            .map(|e| {
                let (ty, nested) = match &e.kind {
                    ExprKind::Array(inner) => (self.defer_collection_literal(e, inner), true),
                    _ => (self.infer_expr(e), false),
                };
                super::inference::LiteralElem { ty, span: e.span, nested }
            })
            .collect();
        let literal = self.ctx.fresh_var();
        self.node_types.insert(expr.id, literal.clone());
        self.ctx.add_constraint(TypeConstraint::CollectionLiteral {
            literal: literal.clone(),
            elems,
            span: expr.span,
        });
        literal
    }

    /// A generic *enum* named with its type arguments written out —
    /// `Holder<i64>` — as the instantiated type. `None` for anything else, so a
    /// struct or container keeps whatever path it already took.
    ///
    /// The written count has to match the declared one; a mismatch is reported
    /// at `span` and answers `None`, so checking carries on as if none were
    /// written rather than cascading (#1480).
    ///
    /// An alias that fixes the arguments counts as writing them:
    /// `type alias OptI = Opt<i64>` makes `OptI.Empty` an `Opt<i64>`. It was
    /// left with `T` open, "couldn't work out the type" (#3128).
    fn spelled_out_enum(&mut self, name: &str, type_args: &[TypeExpr], span: Span) -> Option<Type> {
        let base = self.types.strip_module(name);
        let aliased = self.types.alias_target(base).is_some() && self.lookup_local(name).is_none();
        if type_args.is_empty() && !aliased {
            return None;
        }
        if !aliased {
            let type_id = self.types.get_type_id(base)?;
            if !matches!(self.types.get(type_id), Some(TypeDef::Enum { .. })) {
                return None;
            }
        }
        match resolve_type_expr(&TypeExpr::generic(base, type_args.to_vec()), &self.types) {
            Ok(Type::Generic { base: id, .. }) if !matches!(self.types.get(id), Some(TypeDef::Enum { .. })) => None,
            // A bare generic alias (`Sack<T> = Opt<T>`) written without
            // arguments infers them, as `Opt.Empty` does.
            Err(_) if aliased && type_args.is_empty() => None,
            Ok(ty @ Type::Generic { .. }) => match self.misplaced_type_arg(&ty, span) {
                Some(err) => {
                    self.errors.push(err);
                    None
                }
                None => Some(ty),
            },
            // Here writing none is fine too, so the fix says so.
            Err(TypeError::TypeArgCount { name, params, expected, found, .. }) => {
                self.errors.push(TypeError::TypeArgCount {
                    name,
                    params,
                    expected,
                    found,
                    site: super::errors::TypeArgSite::Variant,
                    span,
                });
                None
            }
            _ => None,
        }
    }

    /// The `any Interface` type arguments a container was instantiated with.
    fn interface_object_type_args(ty: &Type) -> Vec<Type> {
        let args = match ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args,
            _ => return Vec::new(),
        };
        args.iter()
            .filter_map(|a| match a {
                GenericArg::Type(t) if matches!(**t, Type::InterfaceObject { .. }) => {
                    Some((**t).clone())
                }
                _ => None,
            })
            .collect()
    }

    /// TR5: a concrete value flowing into an `any Interface` position gets boxed
    /// with a vtable. The site has to be recorded by NodeId or MIR emits the
    /// bare value and the first method call dispatches through whatever
    /// happened to be in memory.
    ///
    /// This used to be recorded for call arguments only. Every other position
    /// that knows its expected type — an annotated binding, a struct field, a
    /// collection element, a return value — type-checked and then segfaulted
    /// at the first method call (#335, #474, #481).
    /// An explicit `x as any Interface` boxes itself, so it needs no second box.
    fn is_any_cast(expr: &Expr) -> bool {
        matches!(&expr.kind, ExprKind::Cast { ty: TypeExpr::Any(_), .. })
    }

    /// The same question for a collection element whose container only settled
    /// after the call was walked. Runs after solving, from the same list of
    /// deferred checks as the rest.
    pub(super) fn validate_pending_interface_elem_coercions(&mut self) {
        // A value whose slot's type is known only after solving: a method's
        // own `any Interface` parameter (a method only knows its parameters
        // once the receiver resolves, inside the solver, so `coerce_arg`
        // queues it), a `catch` handler's value and a `??` default. Without
        // it `io.copy(mutate src, mutate dst)` and `c.scaled(Sq(…))` passed the bare struct
        // where the fat pointer goes, and the first call through it read a
        // vtable out of the struct.
        for (node, slot, value, package) in std::mem::take(&mut self.pending_interface_coercions) {
            self.note_interface_coercion_node(node, false, &slot, &value, package, true);
        }
        let pending = std::mem::take(&mut self.pending_interface_elem_coercions);
        for (node, is_any_cast, recv_ty, arg_ty, package) in pending {
            let applied = self.ctx.apply(&arg_ty);
            for elem in Self::interface_object_type_args(&self.ctx.apply(&recv_ty)) {
                let Type::InterfaceObject { ref interface_name, decl, ref args } = elem else { continue };
                if crate::interfaces::implements_interface_object(&self.types, &applied, interface_name, decl, &args) {
                    self.note_interface_coercion_node(node, is_any_cast, &elem, &arg_ty, package.clone(), true);
                }
            }
        }
    }

    pub(super) fn note_interface_coercion(&mut self, expr: &Expr, expected: &Type, found: &Type) {
        let package = self.boxing_package(expr.span);
        self.note_interface_coercion_node(expr.id, Self::is_any_cast(expr), expected, found, package, false)
    }

    /// The package whose code boxes a value at `span`, when the build has a
    /// foreign conformance for it to pick between (`BoxedAs`).
    pub(super) fn boxing_package(&self, span: rask_ast::Span) -> Option<String> {
        self.conformance_package_for_call(&Type::Error, "", span)
    }

    fn note_interface_coercion_node(
        &mut self,
        node: rask_ast::NodeId,
        is_any_cast: bool,
        expected: &Type,
        found: &Type,
        package: Option<String>,
        settled: bool,
    ) {
        // `let b: (any Shape)? = Sq { … }` boxes the value, then wraps the box.
        // Only the box is a coercion; the wrap is the ordinary one any `T?`
        // slot does. Without looking through the optional layer nothing was
        // recorded, and native stored the bare struct where the fat pointer
        // goes (#1308). A value that already is an optional fills the slot as
        // it is.
        let expected = self.ctx.apply(expected);
        if let Some(inner) = expected.as_option() {
            if self.ctx.apply(found).as_option().is_none() {
                self.note_interface_coercion_node(node, is_any_cast, inner, found, package, settled);
            }
            return;
        }
        let Type::InterfaceObject { interface_name, decl, args } = &expected else { return };
        if is_any_cast {
            return;
        }
        if matches!(self.ctx.apply(found), Type::InterfaceObject { .. } | Type::Error) {
            return;
        }
        // Only a value that actually implements the interface gets a vtable for it.
        //
        // The expected type arrives here already peeled of its wrappers, so a
        // value that isn't destined for the `any Interface` side looks like one that
        // is. Two ways that went wrong, both ending in a vtable that can't be
        // built:
        //
        //   `-> (any Shape)?` with `return none` — expected peels to `any Shape`
        //   and `none` is an `Option<_>`. MIR built the none Option, gave *that* a
        //   vtable, and wrapped the box in a second Option: "vtable method
        //   unknown.area".
        //
        //   `-> (any Shape) or Nope` with `return Nope {}` — the err branch, but
        //   expected peels to the ok side: "vtable method Nope.area".
        //
        // A value that doesn't implement the interface is either the other branch or
        // a type error reported elsewhere; boxing it is wrong either way (#764).
        // A value whose type isn't known yet is asked again once solving has
        // settled it: in the stdlib `return HttpError.Tls(e)` is still a
        // variable at the `return`, and a function returning
        // `(any Connection) or HttpError` boxed the error as a connection
        // ("vtable method HttpError.set_timeout"). Still unknown after
        // solving, it keeps the box: `implements_interface` can't answer for
        // a variable, and refusing on "don't know" would drop boxes the
        // checker had accepted.
        let resolved = self.ctx.apply(found);
        let undecided = matches!(
            resolved,
            Type::Var(_) | Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. }
        );
        if undecided && !settled {
            self.pending_interface_coercions.push((node, expected.clone(), found.clone(), package));
            return;
        }
        if !undecided
            && !crate::interfaces::implements_interface_object(&self.types, &resolved, interface_name, *decl, &args)
        {
            return;
        }
        let interface = self.types.interface_symbol(interface_name, *decl);
        let boxed = super::type_defs::BoxedAs { interface, package, decl: *decl, args: args.clone() };
        self.interface_coercions.insert(node, boxed);
    }

    /// Whether `ty` boxes as `any interface<args>`. A type parameter does when
    /// its bound says it implements the interface, or one extending it: each
    /// instance boxes its own type, checked per instantiation (TR17), and the
    /// bound is what every instance promises (#2323).
    pub(super) fn boxes_as(&self, ty: &Type, interface_name: &str, decl: Option<rask_types::TypeId>, args: &[Type]) -> bool {
        self.boxes_as_bounded(ty, self.param_bounds_of(ty), interface_name, decl, args)
    }

    /// `boxes_as`, with the bounds of `ty` (when it is a type parameter)
    /// given rather than read from the scope being checked now.
    pub(super) fn boxes_as_bounded(
        &self,
        ty: &Type,
        param_bounds: Option<Vec<TypeExpr>>,
        interface_name: &str,
        decl: Option<rask_types::TypeId>,
        args: &[Type],
    ) -> bool {
        if let Some(bounds) = param_bounds {
            let interface_id = |name: &str| {
                self.types.get_type_id(name).filter(|id| matches!(self.types.get(*id), Some(TypeDef::Interface { .. })))
            };
            let Some(target) = decl.or_else(|| interface_id(interface_name)) else { return false };
            return bounds.iter().any(|b| {
                // `interface_decl`, not the bound's name: `io.Reader` joins to
                // a name no type is filed under, and a bound written through
                // its module never boxed.
                let Some(id) = self.types.interface_decl(b) else { return false };
                let same_args = b.args().len() == args.len()
                    && b.args().iter().zip(args).all(|(w, a)| {
                        super::parse_type::resolve_type_expr(w, &self.types).is_ok_and(|t| &t == a)
                    });
                (id == target && same_args) || self.types.interface_extends(id, target, &mut Vec::new())
            });
        }
        crate::interfaces::implements_interface_object(&self.types, ty, interface_name, decl, args)
    }

    /// A `found` that can't be boxed as `any interface<args>`: it doesn't
    /// implement it. Named with its arguments, since `Report` can implement
    /// `Render<Html>` and not `Render<Text>` (#1759).
    pub(super) fn not_boxable(&self, found: &Type, interface_name: &str, args: &[Type], span: Span) -> TypeError {
        let ty = self.types.display_type(found);
        let namesake = self
            .types
            .conformance_target(found)
            .is_some_and(|id| self.types.conforms_to_namesake(id, interface_name));
        let undeclared = if args.is_empty() {
            crate::interfaces::InterfaceChecker::new(&self.types).undeclared_conformance(found, &TypeExpr::named(interface_name))
        } else {
            // No conformance at these arguments, and so no method taking them.
            Some(false)
        };
        let interface_name = if args.is_empty() {
            interface_name.to_string()
        } else {
            let args: Vec<String> = args.iter().map(|a| self.types.display_type(a)).collect();
            format!("{}<{}>", interface_name, args.join(", "))
        };
        TypeError::InterfaceNotSatisfied {
            ty,
            interface_name,
            context: super::InterfaceBoundContext::Boxing,
            missing: None,
            namesake,
            undeclared,
            span,
        }
    }

    /// True when the literal's own spelling doesn't pin a type, so the slot it
    /// lands in decides. The magnitude markers count: they say what a literal
    /// *can't* be, not what it is.
    fn int_literal_is_open(suffix: &Option<rask_ast::token::IntSuffix>) -> bool {
        use rask_ast::token::IntSuffix;
        matches!(
            suffix,
            None
                | Some(IntSuffix::U64ByMagnitude)
                | Some(IntSuffix::I128ByMagnitude)
                | Some(IntSuffix::U128ByMagnitude)
        )
    }

    /// Whether the token carries a bit pattern rather than a number. Only one
    /// band does: a `u128` above `i128::MAX`, which is the single value range
    /// the `i128` a token travels in can't represent.
    fn int_literal_is_bit_pattern(
        value: i128,
        suffix: &Option<rask_ast::token::IntSuffix>,
    ) -> bool {
        use rask_ast::token::IntSuffix;
        matches!(suffix, Some(IntSuffix::U128ByMagnitude))
            || (matches!(suffix, Some(IntSuffix::U128)) && value < 0)
    }

    pub(super) fn is_integer_type(ty: &Type) -> bool {
        matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize)
    }

    pub(super) fn is_float_type(ty: &Type) -> bool {
        matches!(ty, Type::F32 | Type::F64)
    }

    /// The type of `expr`, recorded against its node.
    ///
    /// The recording used to sit at the bottom of the match below, which a
    /// dozen arms never reach — they `return` out of it. So a `catch`, a `try`,
    /// a closure, a `??`, a `select` and seven others type-checked fine and
    /// left `node_types` with no entry, and everything downstream that asks
    /// "what is this expression" got nothing. MIR lowering is the one that
    /// notices: `let v = make() catch _ => { return }` bound a function value
    /// with no recorded type, so `v(2)` lowered as a call to a *function named
    /// `v`* and lowering gave up on the return type (#1244).
    pub(super) fn infer_expr(&mut self, expr: &Expr) -> Type {
        // Code the stdlib wrote reads names the way the stdlib does, wherever
        // it ends up: a default argument is copied into the call, and
        // `MemoryOrder.SeqCst` there means the stdlib's enum even in a program
        // that declares its own `MemoryOrder`.
        if !self.types.stdlib_mode && rask_stdlib::is_stdlib_span(expr.span) {
            return self.in_code_at(expr.span, |this| this.infer_expr(expr));
        }
        let reach = std::mem::replace(
            &mut self.binding_reach,
            super::BindingReach::Nowhere(super::DeadBinding::NotACondition),
        );
        // Statement position belongs to this expression alone. Taken here so
        // no operand or argument inherits it: `out.push(if b { "1" } else
        // { "0" })` as a statement once typed its argument `void`.
        let is_stmt = std::mem::take(&mut self.in_stmt_expr);
        let slot = self.slot_type.take();
        if let ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } = &expr.kind {
            self.slot_closures.extend(args.iter()
                .filter(|a| matches!(a.expr.kind, ExprKind::Closure { .. }))
                .map(|a| a.expr.id));
        }
        // RC6 judges values where they're made. A read of a binding, field
        // or element is one whose maker was judged already.
        if !self.types.stdlib_mode
            && !matches!(expr.kind, ExprKind::Ident(..) | ExprKind::GenericName { .. } | ExprKind::Field { .. }
                | ExprKind::OptionalField { .. } | ExprKind::Index { .. })
        {
            self.pending_array_values.push((expr.id, expr.span));
        }
        if !self.open_cut_sources.is_empty() {
            match &expr.kind {
                ExprKind::Ident(_) | ExprKind::Field { .. } => self.check_cut_source_reach(expr),
                // Only the source's own `len`: the source is a `Vec`, array
                // or `[T]`, whose `len` changes nothing. `s.len()` with the
                // source at `s.items` is whatever `s`'s type says it is.
                ExprKind::MethodCall { object, method, args, .. }
                    if method == "len"
                        && args.is_empty()
                        && Self::access_path(object).is_some_and(|p| self.open_cut_sources.iter().any(|c| c.path == p)) =>
                {
                    self.cut_source_exempt.insert(object.id);
                }
                _ => {}
            }
        }
        let ty = self.infer_expr_kind(expr, reach, is_stmt, slot.as_ref());
        self.node_types.insert(expr.id, ty.clone());
        self.note_node_origin(expr);
        ty
    }

    /// Infer a condition operand whose `is`/`? as` bindings reach `reach`.
    pub(super) fn infer_cond(&mut self, expr: &Expr, reach: super::BindingReach) -> Type {
        self.binding_reach = reach;
        self.infer_expr(expr)
    }

    /// Report an `is`/`? as` binding that nothing can read. The names are
    /// defined all the same, so a read of one isn't reported twice.
    fn note_dead_binding(&mut self, reach: super::BindingReach, names: Vec<String>, span: Span) {
        if let super::BindingReach::Nowhere(why) = reach {
            if !names.is_empty() {
                self.errors.push(TypeError::BindingReachesNothing { names, why, span });
            }
        }
    }

    /// Infer `expr` in statement position: its value is discarded. A
    /// statement's branches are statements too, so an `if`/`match` hands this
    /// down to its arms and a block to its last expression. Without that, an
    /// `else if` without `else` was checked as the outer `else`'s value (CF7)
    /// and `} else { m.remove(k) }` had to agree with the other branches.
    pub(super) fn infer_stmt_expr(&mut self, expr: &Expr) -> Type {
        self.in_stmt_expr = true;
        self.infer_expr(expr)
    }

    /// A branch of an `if` or `match`: a statement when the whole is one.
    /// `slot` is the type the whole `if`/`match` fills, when known.
    fn infer_branch(&mut self, expr: &Expr, is_stmt: bool, slot: Option<&Type>) -> Type {
        match slot {
            _ if is_stmt => self.infer_stmt_expr(expr),
            Some(want) => self.infer_in_slot(expr, want, false),
            None => self.infer_expr(expr),
        }
    }

    fn infer_expr_kind(&mut self, expr: &Expr, reach: super::BindingReach, is_stmt: bool, slot: Option<&Type>) -> Type {
        let ty = match &expr.kind {
            // Literals
            ExprKind::Int { .. } => return self.infer_int_expr(expr),
            ExprKind::Float { .. } => return self.infer_float_expr(expr),
            ExprKind::String(_) | ExprKind::StringInterp(_) => Type::String,
            ExprKind::Bytes(_) => Type::Bytes,
            ExprKind::EmbedFile { .. } => return self.check_embed_file(expr, None),
            ExprKind::Char(_) => Type::Char,
            ExprKind::Bool(_) => Type::Bool,
            // OPT3: `none` is `T?` with inner type inferred from context.
            ExprKind::None => Type::option(self.ctx.fresh_var()),

            ExprKind::Ident { .. } | ExprKind::GenericName { .. } => return self.infer_ident_expr(expr),
            // A type a template copy names by declaration: the receiver of
            // `T.zero()`, typed like a type's name is.
            ExprKind::Type(t) => self.resolve_written(t, expr.span).unwrap_or(Type::Error),

            // `&&` carries its left side's bindings to its right side and, when
            // the whole chain is a condition, on to the branch it guards. `||`
            // carries nothing: the side that held may not be the one that bound.
            ExprKind::Binary { op: BinOp::And, .. } => return self.infer_and_expr(expr, reach),
            ExprKind::Binary { op: BinOp::Or, left, right } => {
                let dead = super::BindingReach::Nowhere(super::DeadBinding::EitherSideOfOr);
                let left_ty = self.infer_cond(left, dead);
                let right_ty = self.infer_cond(right, dead);
                self.logical_operands(left_ty, right_ty, expr.span)
            }
            ExprKind::Binary { op, left, right } => {
                self.check_binary(*op, left, right, expr.span)
            }

            ExprKind::Unary { .. } => return self.infer_unary_expr(expr),

            ExprKind::Call { func, args } => {
                self.check_call(expr.id, func, args, expr.span)
            }

            ExprKind::MethodCall { .. } => return self.infer_method_call_expr(expr),

            ExprKind::Field { object, field, reflected, type_args, .. } => {
                if *reflected {
                    self.reflected_reads.insert(expr.span);
                }
                let named = self
                    .module_named_by(object)
                    .and_then(|module| self.module_function_value(expr.id, module, field, expr.span));
                let ty = named.unwrap_or_else(|| self.check_field_access(object, field, expr.span));
                // A type written through its package with its arguments,
                // `libpkg.Opt<i64>`, is that instance: `.Empty` on it is an
                // `Opt<i64>`. The arguments were dropped (#3129).
                match ty {
                    Type::Named(id)
                        if !type_args.is_empty()
                            && self.package_named_by(object).and_then(|p| self.types.package_type(p, field)) == Some(id) =>
                    {
                        self.static_receiver(id, type_args, expr.span).unwrap_or(ty)
                    }
                    ty => ty,
                }
            }

            ExprKind::DynamicField { .. } => return self.infer_dynamic_field_expr(expr),

            ExprKind::Index { .. } => return self.infer_index_expr(expr),

            ExprKind::If { .. } => return self.infer_if_expr(expr, is_stmt, slot),

            ExprKind::IfLet { .. } => return self.infer_if_let_expr(expr, is_stmt, slot),

            ExprKind::IsPattern { .. } => return self.infer_is_pattern_expr(expr, reach),

            ExprKind::Match { .. } => return self.infer_match_expr(expr, is_stmt, slot),

            ExprKind::Block { .. } => return self.infer_block_expr(expr, is_stmt, slot),

            ExprKind::StructLit { .. } => return self.infer_struct_lit_expr(expr),

            ExprKind::Array { .. } => return self.infer_array_expr(expr),

            ExprKind::Tuple { .. } => return self.infer_tuple_expr(expr),

            ExprKind::Range { .. } => return self.infer_range_expr(expr),

            ExprKind::Try { .. } => return self.infer_try_expr(expr),

            // ER14: `r catch e => body` / `r catch _ => body`. Results only.
            ExprKind::Catch { .. } => return self.infer_catch_expr(expr),

            // OPT32: `take slot` moves the payload out and leaves `none`.
            ExprKind::Take { .. } => return self.infer_take_expr(expr),

            // OPT9: postfix `?` is the presence test — a plain bool. It
            // narrows nothing; the payload comes from the `as v` bind.
            ExprKind::IsPresent { .. } => return self.infer_is_present_expr(expr, reach),

            ExprKind::Unwrap { .. } => return self.infer_unwrap_expr(expr),

            ExprKind::Closure { .. } => return self.infer_closure_expr(expr),

            // A task block. Its value is the task's result, so the expression
            // is a `Handle` of whatever the block produces (conc.async/H5).
            ExprKind::Spawn { .. } => return self.infer_spawn_expr(expr),

            ExprKind::Cast { .. } => return self.infer_cast_expr(expr),

            ExprKind::Convert { .. } => return self.infer_convert_expr(expr),

            ExprKind::Loop { .. } => return self.infer_loop_expr(expr),

            ExprKind::Unsafe { .. } => return self.infer_unsafe_expr(expr),

            // A scope of its own, like `unsafe` above (#2932).
            ExprKind::Comptime { body } => {
                self.push_scope();
                let ty = self.check_block_body(body);
                self.pop_scope();
                ty
            }


            ExprKind::UsingBlock { .. } => return self.infer_using_block_expr(expr),

            ExprKind::WithAs { .. } => return self.infer_with_as_expr(expr),

            ExprKind::ArrayRepeat { .. } => return self.infer_array_repeat(expr, None),


            ExprKind::NullCoalesce { .. } => return self.infer_null_coalesce_expr(expr, slot),

            ExprKind::OptionalField { .. } => return self.infer_optional_field_expr(expr),

            ExprKind::Select { .. } => return self.infer_select_expr(expr),

            ExprKind::Assert { .. } | ExprKind::Check { .. } => return self.infer_assert_expr(expr),
        };

        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_method_call_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::MethodCall { object, method, args, type_args, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let ty = self
                .check_method_call(expr.id, object, method, args, type_args.as_deref(), expr.span);
            if method == "eq" && args.len() == 1 && self.operator_calls.contains(&expr.id) {
                // Against a bare `none` only the tag is read, so the payload needs
                // no `eq` of its own.
                let against_none = matches!(object.kind, ExprKind::None) || matches!(args[0].expr.kind, ExprKind::None);
                self.pending_wrapper_eq.push((expr.id, object.id, args[0].expr.id, expr.span, against_none));
            }
            if method == "clone" && args.is_empty() {
                self.pending_wrapper_clone.push((expr.id, object.id));
            }
            // A cut of a writable array writes the same elements (AR6).
            if method == rask_ast::operators::SLICE_METHOD
                && self.operator_calls.contains(&expr.id)
                && self.writable_views.contains(&object.id)
            {
                self.writable_views.insert(expr.id);
            }
            for arg in args {
                if let ExprKind::Field { field, .. } = &arg.expr.kind {
                    self.pending_atomic_orders.push((expr.id, arg.expr.id, field.clone(), arg.expr.span));
                }
            }
            // ST1: `staged()` hands back a working copy and commits it when
            // a scope exits, so it only means anything as the source of
            // one. `let v = s.staged()` type-checked as an ordinary method
            // call and then neither backend had anything to run: native
            // stopped at "Function not found: Shared_staged", the
            // interpreter knows the name only as a `with` source (#1156).
            // The statement form was rejected already; every other position
            // reached codegen.
            if method == "staged"
                && args.is_empty()
                && !self.with_source_ids.contains(&expr.id)
                && self.staged_reported.insert(expr.id)
            {
                if self.sync_type_of(object).is_some() {
                    self.errors.push(TypeError::StagedOutsideWith {
                        name: Self::sync_source_text(object)
                            .unwrap_or_else(|| "shared".to_string()),
                        span: expr.span,
                    });
                }
            }
            ty
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_if_expr(&mut self, expr: &Expr, is_stmt: bool, slot: Option<&Type>) -> Type {
        let ExprKind::If { cond, then_branch, else_branch } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // The condition's bindings reach the then-branch and no
            // further: the else runs when a test failed.
            self.push_scope();
            let cond_ty = self.infer_cond(cond, super::BindingReach::Onward);
            self.ctx
                .add_constraint(TypeConstraint::Equal(Type::Bool, cond_ty, expr.span));
            let then_ty = self.infer_branch(then_branch, is_stmt, slot);
            self.pop_scope();

            if let Some(else_branch) = else_branch {
                let else_ty = self.infer_branch(else_branch, is_stmt, slot);
                let resolved_then = self.ctx.apply(&then_ty);
                let resolved_else = self.ctx.apply(&else_ty);
                // Never coerces to any type (CF32) — don't constrain
                if matches!(resolved_else, Type::Never) {
                    then_ty
                } else if matches!(resolved_then, Type::Never) {
                    else_ty
                } else if is_stmt {
                    // Statement position: value is discarded, branches
                    // don't need to agree. Return unit.
                    Type::Unit
                } else {
                    self.join_arms_in(
                        vec![(then_ty, then_branch.id), (else_ty, else_branch.id)],
                        slot,
                        expr.span,
                    )
                }
            } else {
                // CF7: with no `else`, the `if` is `void`, so a value from
                // the then-branch has nowhere to go. `let a = if c { 1 }`
                // printed `()` on the interpreter and 0 natively.
                if !is_stmt {
                    let then_resolved = self.ctx.apply(&then_ty);
                    if !matches!(then_resolved, Type::Never | Type::Error)
                        && self.unify(&then_ty, &Type::Unit, expr.span).is_err()
                    {
                        self.errors.push(TypeError::IfWithoutElseValue {
                            found: self.ctx.apply(&then_ty),
                            span: expr.span,
                        });
                    }
                }
                Type::Unit
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_if_let_expr(&mut self, expr: &Expr, is_stmt: bool, slot: Option<&Type>) -> Type {
        let ExprKind::IfLet { pattern, then_branch, else_branch, expr: value, else_binding } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let value_ty = self.infer_expr(value);
            self.push_scope();
            let bindings = self.check_pattern(pattern, &value_ty, expr.span);
            self.reject_irrefutable_test(pattern, &bindings, &value_ty, expr.span);
            self.reject_type_test_on_optional(value, pattern, &value_ty);
            self.reject_value_test(value, pattern);
            self.reject_pattern_hiding_constant(pattern);
            for (name, ty) in bindings {
                if !name.is_empty() {
                    self.define_local_bound(name, ty, super::BoundFrom::Payload);
                }
            }
            let then_ty = self.infer_branch(then_branch, is_stmt, slot);
            self.pop_scope();
            if let Some(else_branch) = else_branch {
                // ER22: `else as e` binds what the test ruled out — the
                // scrutinee without the leaf the pattern named.
                let complement = else_binding
                    .as_ref()
                    .and_then(|name| self.complement_branch(pattern, &value_ty).map(|t| (name.clone(), t)));
                if let Some((name, ty)) = complement {
                    self.else_binding_types.insert(expr.id, ty.clone());
                    self.push_scope();
                    self.define_local_bound(name, ty, super::BoundFrom::Payload);
                } else if let Some(name) = else_binding {
                    self.errors.push(TypeError::ElseBindingNotResult {
                        name: name.clone(),
                        span: expr.span,
                    });
                }
                let else_ty = self.infer_branch(else_branch, is_stmt, slot);
                if else_binding.is_some() {
                    self.pop_scope();
                }
                if !is_stmt {
                    if let Some(want) = self.integer_slot(slot) {
                        self.coerce_into(CoercionSite::Branch, then_ty.clone(), want.clone(), Some(then_branch.id), expr.span);
                        self.coerce_into(CoercionSite::Branch, else_ty, want.clone(), Some(else_branch.id), expr.span);
                        return self.settle_expr_kind(expr, want);
                    }
                    self.ctx.add_constraint(TypeConstraint::Equal(
                        then_ty.clone(),
                        else_ty,
                        expr.span,
                    ));
                }
            }
            // A statement's value is discarded, with or without an else.
            if is_stmt {
                return Type::Unit;
            }
            then_ty
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_float_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Float(value, suffix) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            use rask_ast::token::FloatSuffix;
            match suffix {
                Some(FloatSuffix::F32) => Type::F32,
                Some(FloatSuffix::F64) => Type::F64,
                None => {
                    self.pending_literals.push((expr.id, PendingLiteral::Float(*value), expr.span));
                    self.ctx.fresh_literal_var(LiteralKind::Float)
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_and_expr(&mut self, expr: &Expr, reach: super::BindingReach) -> Type {
        let ExprKind::Binary { op: BinOp::And, left, right } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            use super::BindingReach::*;
            let own_scope = matches!(reach, Nowhere(_));
            if own_scope {
                self.push_scope();
            }
            let left_ty = self.infer_cond(left, Onward);
            let right_ty = self.infer_cond(right, reach);
            if own_scope {
                self.pop_scope();
            }
            self.logical_operands(left_ty, right_ty, expr.span)
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_is_pattern_expr(&mut self, expr: &Expr, reach: super::BindingReach) -> Type {
        let ExprKind::IsPattern { expr: value, pattern } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let value_ty = self.infer_expr(value);
            // A binding reaches the rest of the `&&` chain and the branch it
            // guards: `m is Msg.Text(t) && t.len() > 1`. The caller has
            // pushed the scope that covers them; MIR reads the type from
            // here rather than guessing it (#256, #425).
            let bindings = self.check_pattern(pattern, &value_ty, expr.span);
            self.reject_irrefutable_test(pattern, &bindings, &value_ty, expr.span);
            self.reject_type_test_on_optional(value, pattern, &value_ty);
            self.reject_value_test(value, pattern);
            self.reject_pattern_hiding_constant(pattern);
            let names = bindings.iter().map(|(n, _)| n.clone()).filter(|n| !n.is_empty()).collect();
            self.note_dead_binding(reach, names, pattern.span);
            for (name, ty) in bindings {
                self.define_local_bound(name, ty, super::BoundFrom::Payload);
            }
            Type::Bool
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_block_expr(&mut self, expr: &Expr, is_stmt: bool, slot: Option<&Type>) -> Type {
        let ExprKind::Block(stmts) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            self.push_scope();
            let result = if is_stmt {
                self.check_block_body_as_stmt(stmts)
            } else {
                self.check_block_tail(stmts, slot, false, false)
            };
            self.pop_scope();
            result
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_tuple_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Tuple(elements) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let elem_types: Vec<_> = elements.iter().map(|e| self.infer_expr(e)).collect();
            // Empty tuple () is Unit type
            if elem_types.is_empty() {
                Type::Unit
            } else {
                let ty = Type::Tuple(elem_types);
                self.pending_value_sizes.push((ty.clone(), expr.span, self.types.type_params_in_scope()));
                ty
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_range_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Range { start, end, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // The bounds share one type, and it's the type the loop variable
            // takes. A bare `Range` threw that away, so `for i in 1..6` left
            // `i` a free variable — and anything it fed too:
            // `mut v = Vec.new()` filled by `v.push(i)` had no element type,
            // so `v[0]` and everything downstream of it came out open (#620).
            let elem = self.ctx.fresh_var();
            for bound in [start, end].into_iter().flatten() {
                let bound_ty = self.infer_expr(bound);
                if let Err(e) = self.unify(&bound_ty, &elem, bound.span) {
                    self.errors.push(e);
                }
            }
            self.pending_range_bounds.push((elem.clone(), expr.span));
            // The stdlib's `Range<T>` itself, so a range held in a value
            // is the declared struct to every later pass, not a name to
            // look up (#2167).
            let base = self
                .types
                .lang(rask_types::LangItem::Range)
                .expect("stdlib/range.rk declares `@lang(range)`");
            Type::Generic { base, args: vec![GenericArg::Type(Box::new(elem))] }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_loop_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Loop { body, label } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // Loop-as-expression gets its type from break values — each
            // `break v` unifies into this.
            let result = self.ctx.fresh_var();
            self.loop_forms.push(super::LoopFrame {
                form: "loop",
                header: expr.span,
                label: label.clone(),
                value: Some(result.clone()),
            });
            for stmt in body {
                self.check_stmt(stmt);
            }
            self.loop_forms.pop();
            result
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_unsafe_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Unsafe { body } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let was_unsafe = self.in_unsafe;
            self.in_unsafe = true;
            // Also #696: inferring the trailing expression twice built two
            // sets of type vars for the same call and handed back the
            // second, which nothing solved — `let v = unsafe p.as_ptr()`
            // came out "type is still open here". The shared helper walks
            // it once, same as every other block kind.
            // The block is a scope of its own, as the resolver has it: a
            // name bound inside ends with it. Without the push, `if unsafe
            // p.q? as q { return q }` typed the branch's `q` as the inner
            // binding while the resolver had it as the parameter (#2932).
            self.push_scope();
            let result = self.check_block_body(body);
            self.pop_scope();
            self.in_unsafe = was_unsafe;
            result
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_assert_expr(&mut self, expr: &Expr) -> Type {
        let (ExprKind::Assert { condition, message } | ExprKind::Check { condition, message }) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // Expected type first, found second — every other site in this
            // file does that, and these two had it the other way round. So
            // `assert opt()` reported "expected `i32?`, found `bool`",
            // naming what the code wrote as the requirement and what
            // `assert` requires as the mistake. `assert 1` read correctly
            // only because an unsolved literal is filled in from the other
            // side, which put the concrete type in the second slot by luck.
            let cond_ty = self.infer_expr(condition);
            self.ctx.add_constraint(TypeConstraint::Equal(
                Type::Bool,
                cond_ty,
                condition.span,
            ));
            if let Some(msg) = message {
                let msg_ty = self.infer_expr(msg);
                self.ctx.add_constraint(TypeConstraint::Equal(
                    Type::String,
                    msg_ty,
                    msg.span,
                ));
            }
            Type::Unit
        };
        self.settle_expr_kind(expr, ty)
    }

    /// What every expression's type goes through on its way out of
    /// `infer_expr_kind`: an arm that returns early skips it, as it always
    /// has, so the arms in their own functions below call it themselves.
    fn settle_expr_kind(&mut self, expr: &Expr, ty: Type) -> Type {
        // ER16a: this is a step of a postfix chain under a `try`. If it came
        // back wrapped, this is the fallible step — the `try` attaches here and
        // the rest of the chain works on the payload. The wrappers carry no
        // methods, so at most one step in a chain can do this.
        let ty = self.unwrap_try_chain_step(expr, ty);

        // AT6: a projection whose base has settled is read off the conformance
        // here. `doubled(Meters { … })` gets its `T.Out` back as `Meters` —
        // without this the call's type stays `T.Out` and every use of the
        // result reports against a type nobody wrote.
        self.resolve_assoc_projections(ty)
    }

    // The long arms of `infer_expr_kind`, one function each and never inlined
    // back. A debug build gives every local of every arm its own stack slot, so
    // while they were all in one function its frame was 61 KB and a method chain
    // two dozen calls long overflowed a 2 MB thread stack (#2090). The arms
    // that recurse the most (calls, methods, operators, blocks) are short and
    // stay in the match, so what a deep expression costs per level is the
    // frame of the small function.
    #[inline(never)]
    fn infer_int_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Int(value, suffix) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            use rask_ast::token::IntSuffix;
            let ty = match suffix {
                Some(IntSuffix::I8) => Type::I8,
                Some(IntSuffix::I16) => Type::I16,
                Some(IntSuffix::I32) => Type::I32,
                Some(IntSuffix::I64) => Type::I64,
                Some(IntSuffix::Isize) => Type::Isize,
                Some(IntSuffix::U8) => Type::U8,
                Some(IntSuffix::U16) => Type::U16,
                Some(IntSuffix::U32) => Type::U32,
                Some(IntSuffix::U64) => Type::U64,
                Some(IntSuffix::I128) => Type::I128,
                // Past `i128::MAX` only `u128` is left, so the magnitude
                // does pin the type. Below that it just rules types *out* —
                // `100000000000000000000` is as good a `u128` as an `i128`,
                // so it stays open like any other unsuffixed literal and
                // `validate_pending_int_literals` catches a bad landing.
                Some(IntSuffix::U128) | Some(IntSuffix::U128ByMagnitude) => Type::U128,
                Some(IntSuffix::Usize) => Type::Usize,
                None
                | Some(IntSuffix::U64ByMagnitude)
                | Some(IntSuffix::I128ByMagnitude) => {
                    let var = self.ctx.fresh_literal_var(LiteralKind::Integer);
                    // The default is i64 (type.primitives/L1), but a literal
                    // too big for i64 has to land somewhere it fits, or
                    // codegen silently keeps the low 64 bits.
                    if let Type::Var(id) = var {
                        self.ctx.record_literal_int(id, *value);
                    }
                    let bits = Self::int_literal_is_bit_pattern(*value, suffix);
                    self.pending_literals.push((expr.id, PendingLiteral::Int(*value, bits), expr.span));
                    var
                }
            };
            // Tokens carry an `i128`, so only the very top band — above
            // `i128::MAX`, where just `u128` reaches — still arrives as a
            // bit pattern. That shows up as a negative value under an
            // unsigned suffix; `-1u128` parses as `neg(1)`, never as
            // `Int(-1, u128)`, so the two cases don't collide.
            let bit_pattern = Self::int_literal_is_bit_pattern(*value, suffix);
            self.pending_int_literals.push((*value, bit_pattern, ty.clone(), expr.span));
            ty
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_ident_expr(&mut self, expr: &Expr) -> Type {
        let (ExprKind::Ident(name) | ExprKind::GenericName { name, .. }) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // `Holder<i64>.Empty`: the resolver points the name at the enum's
            // symbol, whose type carries no arguments, so the variant
            // reference came out with a fresh variable for `T` and the
            // binding was "type is still open". A fieldless variant has no
            // payload to infer from, so the written arguments are the only
            // place `T` can come from (#782).
            if let Some(ty) = self.spelled_out_enum(name, expr.written_type_args(), expr.span) {
                return ty;
            }
            if let Some(ty) = self.module_const_type(expr.id, name) {
                ty
            } else if let Some(ty) = self.lookup_local(name).filter(|_| self.local_is_meant(expr.id, name)) {
                if matches!(self.lookup_binding_kind(name), Some(super::BindingKind::MutateParam | super::BindingKind::WithView))
                    && matches!(self.resolve_named(&self.ctx.apply(&ty)), Type::ArrayView(_))
                {
                    self.writable_views.insert(expr.id);
                }
                ty
            } else if let Some(type_id) = self
                .types
                .alias_head(name)
                .and_then(|target| self.types.get_type_id(&target))
            {
                // A transparent alias used where a type name goes — the
                // receiver of `Zwibble.make(7)`, say. The resolver points
                // the name at the alias declaration, whose symbol carries no
                // type, so the node came back a fresh variable and stayed
                // one. An alias is the target under another spelling, so
                // answer the target (#1026).
                Type::Named(type_id)
            } else if let Some(&sym_id) = self.resolved.resolutions.get(&expr.id) {
                // Declared tentatively by `field: Type` in a pattern, and
                // the pattern bound nothing under it.
                if let Some(tentative) = self.resolved.field_type_pattern_names.get(&sym_id) {
                    self.errors.push(TypeError::NameNotBoundByTypePattern {
                        name: name.clone(),
                        ty: tentative.ty.clone(),
                        span: expr.span,
                    });
                    return Type::Error;
                }
                let as_value = (self.callee_ident != Some(expr.id))
                    .then(|| self.imported_module_function(expr))
                    .flatten()
                    .and_then(|(module, function)| self.module_function_value(expr.id, &module, &function, expr.span));
                if let Some(ty) = as_value {
                    return self.settle_expr_kind(expr, ty);
                }
                if self.is_gradual(sym_id) {
                    let callee = self.callee_ident == Some(expr.id);
                    let ty = self.gradual_reference(expr.id, sym_id, callee, expr.span);
                    if callee {
                        return ty;
                    }
                    ty
                } else {
                    let ty = self.get_symbol_type(sym_id);
                    if self.callee_ident == Some(expr.id) {
                        return ty;
                    }
                    self.instantiate_fn_value(expr.id, sym_id, ty, expr.span)
                }
            } else if let Some(type_id) = self.types.get_type_id(name) {
                // Imported type name (struct/enum) without resolver entry
                Type::Named(type_id)
            } else {
                self.errors.push(TypeError::UndefinedName {
                    name: name.clone(),
                    span: expr.span,
                });
                Type::Error
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_unary_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Unary { op, operand } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let operand_ty = if matches!(op, rask_ast::expr::UnaryOp::Not) {
                let ty = self.infer_cond(operand, super::BindingReach::Nowhere(super::DeadBinding::UnderNot));
                self.reject_negated_absence_test(operand, expr.span);
                ty
            } else {
                self.infer_expr(operand)
            };
            match op {
                // `&x` is `x`'s address, a `*T`. Only storage has one: a
                // variable, or a field or element inside one.
                rask_ast::expr::UnaryOp::Ref => {
                    if !is_place(operand) {
                        self.errors.push(TypeError::AddressOfValue { span: expr.span });
                        return Type::Error;
                    }
                    Type::RawPtr(Box::new(operand_ty))
                }
                rask_ast::expr::UnaryOp::Deref => {
                    // What `*x` means depends on what `x` is, not on the
                    // `*`. mem.unsafe's rule is about raw pointers; on an
                    // `Owned` it's an ordinary borrow that doesn't consume
                    // (mem.owned/OW3), which is how owned.md's own examples
                    // are written — and they didn't compile, because this
                    // fired on the syntax alone (#737).
                    //
                    // An operand whose type isn't worked out yet waits:
                    // `*hs.pop()?` is a `Heap` borrow, `*v.as_ptr()` a raw
                    // read, and only the solved type says which (#1700).
                    let resolved = self.ctx.apply(&operand_ty);
                    if matches!(resolved, Type::RawPtr(_)) {
                        self.note_pointer_deref(expr.span, self.in_unsafe, self.in_assign_target);
                    }
                    // *ptr where ptr: *T yields T. An `Owned<T>` is already
                    // `T` to the checker, so a borrow through it yields the
                    // same type it started with.
                    match resolved {
                        // `*b` on a `Heap<T>` borrows the `T` in the block
                        // (HP3). The wrapper used to be gone by now, so
                        // this was the identity.
                        ref t if t.heap_payload().is_some() => {
                            t.heap_payload().expect("just checked").clone()
                        }
                        Type::RawPtr(inner) => *inner,
                        // PT6: `*T?` may be the null address; the payload
                        // is reached through `??` or `as`, not `*`.
                        ref t if matches!(t.as_option(), Some(Type::RawPtr(_))) => {
                            self.errors.push(TypeError::DerefOptionalPointer {
                                found: t.clone(),
                                span: expr.span,
                            });
                            match t.as_option() {
                                Some(Type::RawPtr(inner)) => (**inner).clone(),
                                _ => unreachable!("matched above"),
                            }
                        }
                        // The operand's type isn't settled yet — it came out
                        // of another call, as in `*nums.as_ptr()` or
                        // `*hs.pop()?`. Returning the open var left the
                        // binding untypeable (#696); guessing "raw pointer"
                        // made a `Heap` borrow demand `unsafe` (#1700).
                        Type::Var(_) => {
                            let result = self.ctx.fresh_var();
                            self.ctx.add_constraint(TypeConstraint::Deref {
                                operand: operand_ty,
                                result: result.clone(),
                                span: expr.span,
                                in_unsafe: self.in_unsafe,
                                assign_target: self.in_assign_target,
                            });
                            result
                        }
                        _ => operand_ty,
                    }
                }
                rask_ast::expr::UnaryOp::Not => {
                    let result = self.ctx.fresh_var();
                    if let Err(e) = self.resolve_not(operand_ty, result.clone(), expr.span) {
                        self.errors.push(e);
                    }
                    self.ctx.apply(&result)
                }
                // `Heap(x)` is a block holding an `x`. The type used to be
                // the payload's, which said nothing about the block —
                // HP5's transparency lives in `unify` now instead, so a
                // `T` still fits a `Heap<T>` slot and the other way round
                // (#1256).
                rask_ast::expr::UnaryOp::Heap => Type::Heap(Box::new(operand_ty)),
                _ => operand_ty,
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_dynamic_field_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::DynamicField { object, field_expr } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // CT49: `value.("x")` is a field access spelled with the name in
            // quotes. When the name is right there in the source, check it as
            // one — that gives the expression the field's real type, and makes
            // a name that doesn't exist the same error `value.x` would give
            // instead of something for MIR to trip over later (#930).
            if let Some(name) = Self::literal_field_name(field_expr) {
                self.infer_expr(field_expr);
                return self.check_field_access(object, &name, expr.span);
            }
            // Anything else — a `comptime for` binding's `.name`, a binding
            // holding a comptime string — is only known once the loop is
            // unrolled, which happens after this pass. What *can* be
            // decided here is whether it will ever be knowable: a name that
            // came out of a call or an `if` never will (CT53). Native said
            // so as a MIR lowering failure and the interpreter looked the
            // field up at run time and carried on, so the same program ran
            // on one backend and wouldn't build on the other (#996).
            let _obj_ty = self.infer_expr(object);
            let field_ty = self.infer_expr(field_expr);
            // A `comptime` block names a field, so it has to produce a
            // name. `b.(comptime { 42 })` is an i64, and saying "has to be
            // known at compile time" to someone who has already written a
            // `comptime` block is no help — the block ran fine, it just
            // didn't answer with a string (#1090). Only when the type is
            // settled: the other spellings this position allows are open
            // here and resolve later.
            if matches!(field_expr.kind, ExprKind::Comptime { .. }) {
                // An unsuffixed literal has no type until defaults land, so
                // ask again after solving rather than guessing now.
                self.pending_comptime_field_names.push((field_ty, field_expr.span));
            }
            if !self.comptime_field_name_shape(field_expr) {
                // The whole access, not the name inside it: an
                // interpolation reparses its expression and the
                // sub-expressions come back without source spans, so a
                // caret on `field_expr` lands at the top of the file.
                self.errors.push(TypeError::DynamicFieldNameNotComptime {
                    span: expr.span,
                });
            }
            Type::Error
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_index_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Index { object, index } = &expr.kind else { unreachable!("dispatched on this variant") };
        self.index_objects.push((expr.id, object.id));
        let ty = {
            let raw_obj_ty = self.infer_expr(object);
            let idx_ty = self.infer_expr(index);

            // A range index never gets here: desugaring made it the `Slice`
            // operator.
            // Resolve type variables so Generic{} is visible
            let obj_ty = self.ctx.apply(&raw_obj_ty);
            // GC17: indexing what is waiting on a call waits too.
            if matches!(obj_ty, Type::Error) {
                return self.settle_expr_kind(expr, Type::Error);
            }
            // `p[i]` is `*p.add(i)`: C's indexing, and as unchecked, so it
            // needs `unsafe`. A container still open records the flag for
            // the solver.
            if matches!(obj_ty, Type::RawPtr(_) | Type::Var(_)) {
                self.ptr_method_sites.insert(expr.span, self.in_unsafe);
            }
            if let Type::RawPtr(inner) = &obj_ty {
                self.unsafe_ops.push((expr.span, super::UnsafeCategory::PointerDeref));
                if !self.in_unsafe {
                    self.errors.push(TypeError::UnsafeRequired {
                        operation: "indexing a pointer".to_string(),
                        span: expr.span,
                    });
                }
                self.check_index_types(&obj_ty, &idx_ty, index.span);
                return (**inner).clone();
            }
            if let Some(n) = self.constant_index(index) {
                self.pending_lane_index.push(PendingLaneIndex {
                    container: raw_obj_ty.clone(),
                    index: n,
                    span: index.span,
                });
            }
            // A rejected index has no result to constrain, and registering
            // one would report the same error a second time when the
            // deferred check runs.
            if self.check_index_types(&obj_ty, &idx_ty, index.span) {
                return Type::Error;
            }
            match self.index_result_type(&obj_ty) {
                Some(elem) => elem,
                None => {
                    // Shape unknown here — `state.entities[h]` waits on the
                    // field's type, which arrives as a deferred constraint of
                    // its own. Record the relationship rather than handing
                    // back a fresh variable with nothing tying it to the
                    // container, which left `let e = state.entities[h]` with
                    // an open type however the field later resolved (#632).
                    let elem = self.ctx.fresh_var();
                    self.ctx.add_constraint(TypeConstraint::Index {
                        object: raw_obj_ty,
                        // Carried so #310's index-type check can run again
                        // once the container is known. The call above had an
                        // unresolved container, so it classified nothing and
                        // a field-reached index went unchecked.
                        index: idx_ty.clone(),
                        result: elem.clone(),
                        span: expr.span,
                    });
                    elem
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_match_expr(&mut self, expr: &Expr, is_stmt: bool, slot: Option<&Type>) -> Type {
        let ExprKind::Match { scrutinee, arms } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let scrutinee_ty = self.infer_expr(scrutinee);
            let mut arm_types: Vec<(Type, rask_ast::NodeId)> = Vec::new();
            let mut every_arm_diverges = !arms.is_empty();
            let mut reach = ArmReach::default();
            for arm in arms {
                self.push_scope();
                let errors_before = self.errors.len();
                let bindings = self.check_pattern(&arm.pattern, &scrutinee_ty, expr.span);
                let pattern_failed = self.errors.len() > errors_before;
                // One name bound twice by an arm's pattern: `(a, a)`. Asked
                // here and not in the resolver, because only the checker
                // knows that `Red` in `(Red, Red)` tests a variant and
                // binds nothing, and an or-pattern's bindings are one
                // alternative's, not all of them.
                let mut seen: Vec<&str> = Vec::new();
                for (name, _) in &bindings {
                    if name.is_empty() {
                        continue;
                    }
                    if seen.contains(&name.as_str()) {
                        self.errors.push(TypeError::RepeatedBinding { name: name.clone(), span: expr.span });
                    }
                    seen.push(name);
                }
                // A pattern already reported reads as a binding that takes
                // everything, and would make each later arm "unreachable".
                if !pattern_failed {
                    self.note_arm_reach(&mut reach, arm, &bindings);
                }
                self.reject_pattern_hiding_constant(&arm.pattern);
                for (name, ty) in bindings {
                    self.define_local_bound(name, ty, super::BoundFrom::Payload);
                }
                if let Some(guard) = &arm.guard {
                    let guard_ty = self.infer_cond(guard, super::BindingReach::Onward);
                    self.ctx.add_constraint(TypeConstraint::Equal(
                        Type::Bool,
                        guard_ty,
                        expr.span,
                    ));
                }
                let arm_ty = self.infer_branch(&arm.body, is_stmt, slot);
                self.pop_scope();
                let resolved_arm_ty = self.ctx.apply(&arm_ty);
                // In statement position, arm types don't need to agree.
                if !is_stmt && !matches!(resolved_arm_ty, Type::Never) {
                    every_arm_diverges = false;
                    arm_types.push((arm_ty, arm.body.id));
                }
            }

            // Exhaustiveness check for enum scrutinees
            self.check_match_exhaustiveness(&scrutinee_ty, arms, expr.span);

            if is_stmt {
                Type::Unit
            } else if every_arm_diverges {
                // Every arm returns, so nothing comes back out of the match
                // and no arm ever constrained the result. It stayed a fresh
                // variable, which is the same "no type" a genuine inference
                // failure leaves behind (#1026).
                Type::Never
            } else {
                self.join_arms_in(arm_types, slot, expr.span)
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_struct_lit_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::StructLit { name, type_args, fields, spread, comptime_fields, declared, reflected, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        // `T(comptime for f in reflect.fields<T>() { (f.name): v })`: the
        // fields the loops write are known once template expansion unrolls
        // them, and the recheck after it checks the literal in full. Until
        // then, the loops and values are checked on their own.
        if !comptime_fields.is_empty() {
            self.push_scope();
            for s in comptime_fields {
                self.check_stmt(s);
            }
            self.pop_scope();
            if type_args.is_empty() && self.types.is_type_param_in_scope(name) {
                for f in fields {
                    self.in_code_at(f.value.span, |c| c.infer_expr(&f.value));
                }
                let ty = self.resolve_written(&TypeExpr::named(name.clone()), expr.span).unwrap_or(Type::Error);
                return self.settle_expr_kind(expr, ty);
            }
        }
        let ty = {
            let built = {
            // `Point(x: 1, x: 2)`: the last one won, silently.
            let mut given: Vec<&str> = Vec::new();
            for field in fields.iter() {
                if given.contains(&field.name.as_str()) {
                    self.errors.push(TypeError::FieldGivenTwice {
                        ty: name.clone(),
                        field: field.name.clone(),
                        span: field.value.span,
                    });
                }
                given.push(&field.name);
            }
            // A struct-lit name may carry the module that exports it. Types are filed
            // under the bare name, so `http.Response { … }` missed the
            // lookup and skipped *everything* below — the field types went
            // unchecked and FD4's "every field must be given" never fired,
            // which left `headers` uninitialized in a literal the checker
            // had accepted (the same last-segment rule as #1097, #1108 and
            // #1113). `strip_module` only strips a head that really is a
            // module, so an enum variant's `A4.N { v: 5 }` and a package's
            // `csv.Item(v: 3)` are untouched.
            let base_name = self.types.strip_module(name);
            // Annotations are comptime data — attached with @name(...),
            // read through reflect, never constructed as runtime values.
            if self.types.annotation_named(name, expr.span).is_some() {
                self.errors.push(TypeError::BadAnnotation {
                    name: base_name.to_string(),
                    problem: "annotations cannot be constructed as runtime values".to_string(),
                    fix: format!("attach it instead: @{}(...) — readers get the values through reflect", base_name),
                    why: "an annotation is metadata, not a value: nothing constructs one, so nothing at runtime can hold one either [type.annotations/AN3, AN8]",
                    span: expr.span,
                });
                return Type::Error;
            }
            // A template copy's `T(…)` names its declaration by id: a program
            // type and a stdlib type of the same name stay apart (#2369).
            let declared = declared.map(rask_types::TypeId);
            let explicit_args: Option<Vec<GenericArg>> = if type_args.is_empty() {
                None
            } else {
                let written = match declared {
                    Some(id) => TypeExpr::Declared { id: id.0, name: base_name.to_string(), args: type_args.clone() },
                    None => TypeExpr::generic(base_name, type_args.clone()),
                };
                match self.resolve_written(&written, expr.span) {
                    Some(Type::Generic { args, .. }) => Some(args),
                    _ => None,
                }
            };
            // The module's own type, even where the program declares one
            // of the same name (#1470).
            let module_type = declared.or_else(|| {
                name.split_once('.').and_then(|(module, member)| self.types.module_type_id(module, member))
            });
            if let Some(ty) = module_type.map(Type::Named).or_else(|| self.types.lookup(base_name)) {
                // A runtime handle (`Vec`, `Map`, `File`) has no fields:
                // its storage is the runtime's, so a literal builds
                // nothing either backend can use (#2112).
                if let Type::Named(type_id) = &ty {
                    if let Some(def) = self.types.get(*type_id) {
                        if def.runtime_handle().is_some() && !rask_stdlib::is_stdlib_span(expr.span) {
                            let has_new = matches!(def, TypeDef::Struct { methods, .. }
                                if methods.iter().any(|m| m.name == "new" && m.self_param == rask_types::SelfParam::None));
                            self.errors.push(TypeError::HandleLiteral {
                                ty: base_name.to_string(),
                                written_args: type_args.iter().map(|t| t.to_string()).collect(),
                                has_new,
                                span: expr.span,
                            });
                            for f in fields { self.in_code_at(f.value.span, |c| c.infer_expr(&f.value)); }
                            return Type::Error;
                        }
                    }
                }
                // UN1: a union is built from its one live member.
                if let Type::Named(type_id) = &ty {
                    if let Some(TypeDef::Union { fields: members, .. }) = self.types.get(*type_id) {
                        let members = members.clone();
                        let given: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
                        if given.len() != 1 || spread.is_some() {
                            self.errors.push(TypeError::UnionMemberCount {
                                ty: base_name.to_string(),
                                given: given.clone(),
                                members: members.iter().map(|(n, _)| n.clone()).collect(),
                                span: expr.span,
                            });
                        }
                        for field_init in fields {
                            match members.iter().find(|(n, _)| n == &field_init.name) {
                                Some((_, want)) => {
                                    let got = self.in_code_at(field_init.value.span, |c| c.infer_expr_expecting(&field_init.value, want));
                                    self.coerce_into(CoercionSite::StructField, got, want.clone(), Some(field_init.value.id), field_init.value.span);
                                }
                                None => {
                                    self.in_code_at(field_init.value.span, |c| c.infer_expr(&field_init.value));
                                    self.errors.push(TypeError::NoSuchField {
                                        ty: ty.clone(),
                                        field: field_init.name.clone(),
                                        span: field_init.value.span,
                                    });
                                }
                            }
                        }
                        return ty;
                    }
                }
                if let Type::Named(type_id) = &ty {
                    let (struct_fields, type_params) = match self.types.get(*type_id) {
                        Some(TypeDef::Struct { fields: sf, type_params: tp, .. }) => (sf.clone(), tp.clone()),
                        // A newtype built as `P2(value: …)` (derived code
                        // writes this) has the one field. Without it a generic
                        // newtype typed as `P2` with no arguments (E0308).
                        Some(TypeDef::NominalAlias { underlying, type_params: tp, .. }) => {
                            (vec![("value".to_string(), underlying.clone())], tp.clone())
                        }
                        _ => (vec![], vec![]),
                    };
                    let is_struct = matches!(self.types.get(*type_id), Some(TypeDef::Struct { .. }));

                    // A name the struct doesn't declare was inferred and
                    // dropped, so `Pt { x: 1, xx: 2 }` compiled (#1476).
                    if is_struct {
                        for field_init in fields.iter() {
                            if !struct_fields.iter().any(|(n, _)| n == &field_init.name) {
                                self.errors.push(TypeError::NoSuchField {
                                    ty: ty.clone(),
                                    field: field_init.name.clone(),
                                    span: field_init.value.span,
                                });
                            }
                        }
                    }

                    // V5, S4: every field the literal writes must be one this
                    // code may name. A field filled from its declared default
                    // counts too: the struct's table says who may build it,
                    // not which fields were typed out. A field a `comptime
                    // for` wrote or filled was checked against
                    // std.encoding/E26 when the loop was written out.
                    let inside = self.inside_type();
                    for field_init in fields.iter().filter(|f| !reflected.contains(&f.name)) {
                        // A default's expression sits in the declaring file;
                        // the literal's own position decides.
                        let at = if field_init.value.span.file_id == expr.span.file_id {
                            field_init.value.span
                        } else {
                            expr.span
                        };
                        if let Some(e) = self.field_not_visible(*type_id, &field_init.name, inside, at) {
                            self.errors.push(e);
                        }
                    }
                    // `..base` writes every field nobody listed: `Acct(name:
                    // "b", ..a)` built an `Acct` outside its extend blocks.
                    if let Some(base) = spread {
                        if let Some(e) = struct_fields
                            .iter()
                            .filter(|(n, _)| !fields.iter().any(|f| &f.name == n))
                            .find_map(|(n, _)| self.field_not_visible(*type_id, n, inside, base.span))
                        {
                            self.errors.push(e);
                        }
                    }

                    // FD4: every declared field must be provided. Desugar already
                    // filled in fields with declared defaults, so anything still
                    // missing is a defaultless field. A spread (`..base`) supplies
                    // all unlisted fields, so it satisfies the rest.
                    if spread.is_none() && comptime_fields.is_empty() {
                        let missing: Vec<String> = struct_fields.iter()
                            .filter(|(n, _)| !fields.iter().any(|fi| &fi.name == n))
                            .map(|(n, _)| n.clone())
                            .collect();
                        if !missing.is_empty() {
                            self.errors.push(TypeError::MissingFields {
                                ty: base_name.to_string(),
                                fields: missing,
                                span: expr.span,
                            });
                        }
                    }

                    if type_params.is_empty() {
                        // Non-generic struct: constrain directly
                        for field_init in fields {
                            let expected_field = struct_fields.iter()
                                .find(|(n, _)| n == &field_init.name)
                                .map(|(_, t)| t.clone());
                            let field_ty = if let Some(ref exp) = expected_field {
                                self.in_code_at(field_init.value.span, |c| c.infer_expr_expecting(&field_init.value, exp))
                            } else {
                                self.in_code_at(field_init.value.span, |c| c.infer_expr(&field_init.value))
                            };
                            if let Some(expected) = expected_field {
                                // OPT6: optional fields widen bare values at
                                // initialization. Bind position keeps non-optional
                                // sums strict (ER11).
                                self.coerce_into(
                                    CoercionSite::StructField,
                                    field_ty,
                                    expected,
                                    Some(field_init.value.id),
                                    field_init.value.span,
                                );
                            }
                        }
                        ty
                    } else {
                        // Generic struct: use explicit args if written
                        // (`Ring<i64> { }`), else fresh inference vars.
                        let from_slot = match self.struct_lit_expectations.remove(&expr.id) {
                            Some(Type::Generic { base, args }) if base == *type_id && args.len() == type_params.len() => Some(args),
                            _ => None,
                        };
                        let fresh_args: Vec<GenericArg> = match (&explicit_args, from_slot) {
                            (Some(args), _) if args.len() == type_params.len() => args.clone(),
                            (_, Some(args)) => args,
                            _ => type_params.iter()
                                .map(|_| GenericArg::Type(Box::new(self.ctx.fresh_var())))
                                .collect(),
                        };
                        let subst = Self::build_type_param_subst(&type_params, &fresh_args);

                        for field_init in fields {
                            let substituted = struct_fields.iter()
                                .find(|(n, _)| n == &field_init.name)
                                .map(|(_, t)| Self::substitute_type_params(t, &subst));
                            let field_ty = if let Some(ref sub) = substituted {
                                self.in_code_at(field_init.value.span, |c| c.infer_expr_expecting(&field_init.value, sub))
                            } else {
                                self.in_code_at(field_init.value.span, |c| c.infer_expr(&field_init.value))
                            };
                            if let Some(sub) = substituted {
                                self.coerce_into(
                                    CoercionSite::StructField,
                                    field_ty,
                                    sub,
                                    Some(field_init.value.id),
                                    field_init.value.span,
                                );
                            }
                        }

                        let built = Type::Generic { base: *type_id, args: fresh_args };
                        self.note_type_bounds(&built, expr.span);
                        built
                    }
                } else {
                    ty
                }
            } else if let Some((enum_path, variant_name)) = base_name.rsplit_once('.') {
                // Struct-style enum variant literal: `Shape.Circle { radius: 5.0 }`,
                // or through a module, `b.BinaryParseError.UnexpectedEnd { … }`
                // — the enum is the segment before the variant (#1461).
                // A dependency's enum keeps its package: `libpkg.Shape` is
                // libpkg's `Shape`, never the program's.
                let through_package = enum_path.split_once('.')
                    .is_some_and(|(head, _)| self.types.names_package(head));
                let enum_name = if through_package {
                    enum_path
                } else {
                    enum_path.rsplit('.').next().unwrap_or(enum_path)
                };
                // `json.JsonError.Refused { … }` is the module's enum even
                // where the program declares a `JsonError` (#2758).
                let module_enum = name.split_once('.').and_then(|(module, rest)| {
                    let (enum_member, _) = rest.rsplit_once('.')?;
                    self.types.module_type_id(module, enum_member)
                });
                // The value's type is the enum, not the variant, so methods
                // declared via `extend Enum` resolve.
                if let Some(type_id) = module_enum.or_else(|| self.types.get_type_id(enum_name)) {
                    let variant_types = match self.types.get(type_id) {
                        Some(TypeDef::Enum { variants, .. }) => variants.iter()
                            .find(|(v, _)| v == variant_name)
                            .map(|(_, tys)| tys.clone()),
                        _ => None,
                    };
                    if let Some(field_types) = variant_types {
                        // Same as `Slot.Full(x)`: a generic enum gets a fresh
                        // variable per parameter, and the field values bind
                        // them. Answering bare `Named` let `Slot.Pair { left:
                        // "a", right: 5 }` bind `T` to two types (#1473).
                        let params = self.enum_type_params(type_id);
                        // `Slot<i64>.Pair { … }` writes them (E4a). A wrong
                        // count is reported here, and the fields are still
                        // checked against fresh variables.
                        let written: Option<Vec<Type>> = match self.spelled_out_enum(enum_name, type_args, expr.span) {
                            Some(Type::Generic { args, .. }) => Some(
                                args.into_iter()
                                    .filter_map(|a| match a {
                                        GenericArg::Type(t) => Some(*t),
                                    })
                                    .collect(),
                            ),
                            _ => None,
                        };
                        let (declared, result_ty) = if params.is_empty() {
                            (self.instantiate_type_vars(&field_types), Type::Named(type_id))
                        } else {
                            let fresh: Vec<Type> = match written {
                                Some(w) if w.len() == params.len() => w,
                                _ => params.iter().map(|_| self.ctx.fresh_var()).collect(),
                            };
                            let subst: std::collections::HashMap<&str, Type> = params
                                .iter()
                                .map(|p| p.as_str())
                                .zip(fresh.iter().cloned())
                                .collect();
                            let declared: Vec<Type> = field_types
                                .iter()
                                .map(|t| Self::substitute_type_params(t, &subst))
                                .collect();
                            let ty = Type::Generic {
                                base: type_id,
                                args: fresh
                                    .into_iter()
                                    .map(|t| GenericArg::Type(Box::new(t)))
                                    .collect(),
                            };
                            self.note_type_bounds(&ty, expr.span);
                            (declared, ty)
                        };
                        let names = self.types.variant_field_names(type_id, variant_name)
                            .map(<[String]>::to_vec)
                            .unwrap_or_default();
                        for field_init in fields.iter() {
                            let want = names.iter()
                                .position(|n| n == &field_init.name)
                                .and_then(|i| declared.get(i).cloned());
                            match want {
                                Some(want) => {
                                    let got = self.in_code_at(field_init.value.span, |c| c.infer_expr_expecting(&field_init.value, &want));
                                    self.coerce_into(
                                        CoercionSite::StructField,
                                        got,
                                        want,
                                        Some(field_init.value.id),
                                        field_init.value.span,
                                    );
                                }
                                None => {
                                    self.in_code_at(field_init.value.span, |c| c.infer_expr(&field_init.value));
                                    // Counting fields alone let a misspelt
                                    // name stand in for the real one (#1476).
                                    self.errors.push(TypeError::NoSuchField {
                                        ty: result_ty.clone(),
                                        field: field_init.name.clone(),
                                        span: field_init.value.span,
                                    });
                                }
                            }
                        }
                        let missing: Vec<String> = names.iter()
                            .filter(|n| !fields.iter().any(|fi| &fi.name == *n))
                            .cloned()
                            .collect();
                        if !missing.is_empty() {
                            self.errors.push(TypeError::MissingFields {
                                ty: base_name.to_string(),
                                fields: missing,
                                span: expr.span,
                            });
                        }
                        result_ty
                    } else {
                        Type::UnresolvedNamed(name.clone())
                    }
                } else {
                    Type::UnresolvedNamed(name.clone())
                }
            } else {
                // No type of that name. Left unresolved, the literal got as
                // far as lowering and failed there with an internal error.
                self.errors.push(TypeError::UndefinedName { name: name.clone(), span: expr.span });
                for field_init in fields {
                    self.in_code_at(field_init.value.span, |c| c.infer_expr(&field_init.value));
                }
                Type::Error
            }
            };
            // `..base` supplies the fields nobody listed, so it has to be
            // the type being built. Nothing inferred it: `Pt(x: 5, ..q)`
            // with a `Qt` copied `q`'s fields across by name, and native
            // read a string's bytes as an `i32`.
            if let Some(base) = spread {
                let base_ty = self.infer_expr(base);
                if !matches!(built, Type::UnresolvedNamed(_) | Type::Error) {
                    self.ctx.add_constraint(TypeConstraint::Equal(built.clone(), base_ty, base.span));
                }
            }
            // A declared struct is measured at its declaration; a generic
            // one only has a size once its arguments are known.
            if matches!(built, Type::Generic { .. }) {
                self.pending_value_sizes.push((built.clone(), expr.span, self.types.type_params_in_scope()));
            }
            built
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_array_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Array(elements) = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            if elements.is_empty() {
                let elem_ty = self.ctx.fresh_var();
                Type::Array {
                    elem: Box::new(elem_ty),
                    len: 0.into(),
                }
            } else {
                let elem_types: Vec<Type> =
                    elements.iter().map(|e| self.infer_expr(e)).collect();
                // CV1a: the element type is the one every element fits, not
                // whichever element came first. `[small_u8, big_u64]` took
                // `u8` and silently narrowed the second — the interpreter
                // read 300 back and native read 44 (#649).
                let first_ty = self
                    .widest_integer(&elem_types)
                    .unwrap_or_else(|| elem_types[0].clone());
                for elem_ty in elem_types.into_iter().skip(1) {
                    self.ctx.add_constraint(TypeConstraint::Equal(
                        first_ty.clone(),
                        elem_ty,
                        expr.span,
                    ));
                }
                Type::Array {
                    elem: Box::new(first_ty),
                    len: elements.len().into(),
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_try_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Try { expr: inner } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // ER18: `try { … } catch e => …`. `catch` binds tighter than the
            // `try` prefix, so the parse is `Try(Catch(Block))` — the arm
            // below in `Catch` looks for the other nesting and never fired,
            // which is how the handler ended up covering nothing (#950).
            if let ExprKind::Catch { value: caught, clause } = &inner.kind {
                if matches!(caught.kind, ExprKind::Block(_)) {
                    return self.check_try_block_with_handler(
                        inner.id, caught, clause, expr.span,
                    );
                }
            }
            // ER17: `try { … }` block form. Inner `try`s propagate on their
            // own; the block's value is this expression's.
            if matches!(&inner.kind, ExprKind::Block(_)) {
                return self.infer_expr(inner);
            }
            // ER16a: `try` attaches to the fallible step of a postfix chain,
            // not to the whole of it — `try read_file(p).len()` is
            // `(try read_file(p)).len()`. Mark every step below the outermost
            // so the first one that comes back wrapped hands the rest of the
            // chain its payload instead of the wrapper.
            self.mark_try_chain_steps(inner);
            let inner_ty = self.infer_expr(inner);
            self.try_chain_steps.clear();
            if let Some((step_id, err_ty)) = self.try_chain_unwrapped.take() {
                // The chain already left through that step; this `try` has
                // nothing further to peel.
                self.record_try_placement(expr.id, step_id, &err_ty, expr.span);
                return inner_ty;
            }
            let resolved = self.settle_number(&inner_ty);
            match &resolved {
                // ER16 on an optional: the `none` leaves to the caller.
                Type::Result { ok, err } if **err == Type::None => {
                    self.check_absence_can_leave(expr.span);
                    *ok.clone()
                }
                Type::Result { ok, err } => {
                    // ER47: a flat `T? or E` has two branches that could
                    // leave. Only the `try … ??` composite says which.
                    if ok.is_option() && !self.flat_try_sites.contains(&expr.id) {
                        self.errors.push(TypeError::TryOnFlatShape {
                            found: resolved.clone(),
                            span: expr.span,
                        });
                        return Type::Error;
                    }
                    // ER18: inside `try { … } catch e => …` the handler
                    // covers the block, so this error goes to it and not to
                    // the enclosing function. It used to be matched against
                    // the function's error type — `try { try s.parse<f64>() }
                    // catch _e =>` in a `f64 or LowError` function propagated
                    // a `ParseError` past its own handler — and the mismatch
                    // was swallowed because a stdlib name deferred instead of
                    // resolving (#950). The block can leave through the
                    // handler whether or not the function has an error
                    // branch, so `error_can_leave` doesn't apply either.
                    if let Some(target) = self.try_block_errors.last().cloned() {
                        self.propagate_try_error(expr.id, err, &target, expr.span);
                        return *ok.clone();
                    }
                    if !self.error_can_leave(expr.span) {
                        return Type::Error;
                    }
                    if let Some(return_ty) = &self.current_return_type {
                        let resolved_ret = self.ctx.apply(return_ty);
                        if self.accumulate_errors {
                            self.inferred_errors.push((*err.clone(), expr.span));
                        } else if let Type::Result { err: ret_err, .. } = &resolved_ret {
                            let (err, ret_err) = (err.clone(), ret_err.clone());
                            self.propagate_try_error(expr.id, &err, &ret_err, expr.span);
                        } else if matches!(resolved_ret, Type::Var(_)) {
                            // GC7: the return type is still inferred — `try`
                            // says it has an error branch.
                            let ret_ok = self.ctx.fresh_var();
                            let ret_result = Type::Result {
                                ok: Box::new(ret_ok),
                                err: err.clone(),
                            };
                            let _ = self.unify(&resolved_ret, &ret_result, expr.span);
                        }
                    }
                    *ok.clone()
                }
                Type::Var(_) => {
                    // ER18 again, for an operand whose own type hasn't
                    // settled yet — `try s.parse<f64>()` inside a `try { … }
                    // catch`. The block's handler is the target, the same as
                    // in the resolved case above.
                    if let Some(target) = self.try_block_errors.last().cloned() {
                        let ok_ty = self.ctx.fresh_var();
                        let err_ty = self.ctx.fresh_var();
                        let result_ty = Type::Result {
                            ok: Box::new(ok_ty.clone()),
                            err: Box::new(err_ty.clone()),
                        };
                        let _ = self.unify(&inner_ty, &result_ty, expr.span);
                        self.propagate_try_error(expr.id, &err_ty, &target, expr.span);
                        return ok_ty;
                    }
                    if let Some(return_ty) = &self.current_return_type {
                        let resolved_ret = self.ctx.apply(return_ty);
                        match &resolved_ret {
                            _ if resolved_ret.is_option() => {
                                let inner_opt_ty = self.ctx.fresh_var();
                                let option_ty = Type::option(inner_opt_ty.clone());
                                let _ = self.unify(&inner_ty, &option_ty, expr.span);
                                inner_opt_ty
                            }
                            Type::Result { err: ret_err, .. } => {
                                let ok_ty = self.ctx.fresh_var();
                                let err_ty = self.ctx.fresh_var();
                                let result_ty = Type::Result {
                                    ok: Box::new(ok_ty.clone()),
                                    err: Box::new(err_ty.clone()),
                                };
                                let _ = self.unify(&inner_ty, &result_ty, expr.span);
                                if self.accumulate_errors {
                                    self.inferred_errors.push((err_ty, expr.span));
                                } else {
                                    let ret_err = ret_err.clone();
                                    self.propagate_try_error(expr.id, &err_ty, &ret_err, expr.span);
                                }
                                ok_ty
                            }
                            Type::Var(_) => {
                                // GC7: neither side is pinned yet. `try`
                                // implies a two-branch operand and return.
                                let ok_ty = self.ctx.fresh_var();
                                let err_ty = self.ctx.fresh_var();
                                let inner_result = Type::Result {
                                    ok: Box::new(ok_ty.clone()),
                                    err: Box::new(err_ty.clone()),
                                };
                                let _ = self.unify(&inner_ty, &inner_result, expr.span);
                                if self.accumulate_errors {
                                    // Collected, like a settled operand's:
                                    // the body's returns and its other
                                    // `try`s shape the return together
                                    // (`settle_open_return`). Pinned here
                                    // to this one error, a closure's
                                    // `return Bad(n: n)` became its
                                    // success (#3100).
                                    self.inferred_errors.push((err_ty, expr.span));
                                } else {
                                    let ret_ok = self.ctx.fresh_var();
                                    let ret_result = Type::Result {
                                        ok: Box::new(ret_ok),
                                        err: Box::new(err_ty),
                                    };
                                    let _ = self.unify(&resolved_ret, &ret_result, expr.span);
                                }
                                ok_ty
                            }
                            _ => {
                                self.errors.push(TypeError::TryInNonPropagatingContext {
                                    return_ty: resolved_ret.clone(),
                                    span: expr.span,
                                });
                                Type::Error
                            }
                        }
                    } else if !self.in_test_body {
                        self.errors.push(TypeError::TryOutsideFunction { span: expr.span });
                        Type::Error
                    } else {
                        // A `test` or `benchmark` body, where the error
                        // ends the test — the same answer the resolved
                        // case above gives (`error_can_leave`).
                        // A method call's result is often still a variable
                        // here, and treating that as "outside a function"
                        // rejected `try conn.read_text()` in a test while
                        // accepting `try fs.read_text(p)` beside it.
                        let ok_ty = self.ctx.fresh_var();
                        let result_ty = Type::Result {
                            ok: Box::new(ok_ty.clone()),
                            err: Box::new(self.ctx.fresh_var()),
                        };
                        let _ = self.unify(&inner_ty, &result_ty, expr.span);
                        ok_ty
                    }
                }
                // The operand's own error was already reported — saying
                // `try` needs a Result and found `<error>` on top of it
                // just buries the real one.
                Type::Error => Type::Error,
                _ => {
                    self.errors.push(TypeError::TryOnNonResult {
                        found: resolved,
                        op: "try",
                        span: expr.span,
                    });
                    Type::Error
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_catch_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Catch { value, ref clause } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // ER18: `try { … } catch e => …`. The handler covers the block,
            // so what it binds is the enclosing function's error type — the
            // block itself has an ordinary value type.
            let is_try_block = match &value.kind {
                ExprKind::Try { expr: inner } => matches!(inner.kind, ExprKind::Block(_)),
                _ => false,
            };
            if is_try_block {
                return self.check_try_block_with_handler(expr.id, value, clause, expr.span);
            }

            let val_ty = self.infer_expr(value);
            let resolved = self.settle_number(&val_ty);
            let (ok_ty, err_ty) = match &resolved {
                Type::Result { err, .. } if **err == Type::None => {
                    self.errors.push(TypeError::CatchOnOptional {
                        found: resolved.clone(),
                        span: expr.span,
                    });
                    return Type::Error;
                }
                Type::Result { ok, err } => (*ok.clone(), *err.clone()),
                Type::Var(_) => {
                    let ok = self.ctx.fresh_var();
                    let err = self.ctx.fresh_var();
                    let shape = Type::Result {
                        ok: Box::new(ok.clone()),
                        err: Box::new(err.clone()),
                    };
                    if let Err(e) = self.unify(&val_ty, &shape, expr.span) {
                        self.errors.push(e);
                    }
                    (ok, err)
                }
                Type::Error => return Type::Error,
                _ => {
                    self.errors.push(TypeError::TryOnNonResult {
                        found: resolved.clone(),
                        op: "catch",
                        span: expr.span,
                    });
                    return Type::Error;
                }
            };

            self.push_scope();
            if !clause.is_discard() {
                self.define_local_bound(
                    clause.binder.clone(),
                    err_ty,
                    super::BoundFrom::Payload,
                );
            }
            let body_ty = self.infer_expr(&clause.body);
            self.pop_scope();
            let resolved_body = self.ctx.apply(&body_ty);

            // ER14a, three cases in order: a still-wrapped body with the
            // same success type keeps the shape; `Never` and a bare `T`
            // both collapse to `T`.
            if matches!(resolved_body, Type::Never) {
                return ok_ty;
            }
            // `catch _ => none` is the acknowledged drop — the old `.ok()`.
            // The layers don't stack: on a success type that's already
            // optional, the drop lands on the outer one (OPT30).
            if matches!(clause.body.kind, ExprKind::None) {
                let ok_ty = self.ctx.apply(&ok_ty);
                // On a flat `T? or E` the success side is already the `T?`
                // the whole expression produces, so it passes straight
                // through — marking it "keeps shape" would make both
                // backends re-wrap and hand back a `T??` (#634).
                //
                // Either way the `none` is that same optional. Its own node
                // was typed before we knew which, from nothing but the word
                // `none`, so it kept an empty payload variable unless it's
                // tied to the answer here.
                if ok_ty.is_option() {
                    let _ = self.unify(&body_ty, &ok_ty, clause.body.span);
                    return ok_ty;
                }
                self.fallback_keeps_shape.insert(expr.id);
                let result = Type::option(ok_ty);
                let _ = self.unify(&body_ty, &result, clause.body.span);
                return result;
            }
            // Still wrapped with the same success type — the shape carries
            // on, and so does the chain.
            // On an optional success type, a body is only a step of the
            // chain when its own success side is that type. A `T?` body on
            // `T?? or E` is the `T` itself, which widens below: comparing
            // its `i64` with `i64?` reported `expected i64, found i64??`.
            let ok_now = self.ctx.apply(&ok_ty);
            let is_the_success_value = |body_ok: &Type| {
                ok_now.is_option() && !matches!(body_ok, Type::Var(_)) && *body_ok != ok_now
            };
            if let Type::Result { ok: body_ok, .. } = &resolved_body {
                let body_ok = self.ctx.apply(body_ok);
                if is_the_success_value(&body_ok) {
                    return self.catch_widens_into(&clause.body, body_ty, ok_ty, expr.span);
                }
                if let Err(e) = self.unify(&body_ok, &ok_ty, expr.span) {
                    self.errors.push(e);
                }
                self.fallback_keeps_shape.insert(expr.id);
                return resolved_body;
            }
            // A void body only fits a void success type, but here the
            // success type is still a guess (`resolved` was a `Type::Var`
            // above) — unifying eagerly would let this catch *decide* the
            // type instead of being checked against it. Whichever catch
            // ran first won that decision regardless of which one was
            // actually right, so a later catch or use of the same value
            // with a real type failed there instead (#876). Defer: settle
            // this once everything else that could pin the type has run.
            if matches!(resolved_body, Type::Unit)
                && matches!(self.ctx.apply(&ok_ty), Type::Var(_))
            {
                self.pending_catch_void_checks.push((ok_ty.clone(), expr.span));
                return ok_ty;
            }
            // The handler's value stands in for the success value, so an
            // erased success type boxes it. Without this `catch e => Tag(…)`
            // on an `any Label or E` handed the bare struct on as the box.
            // Asked once solving has settled both: after a method call
            // the success type is still open here, and `f.make(-1) catch
            // e => Tag(…)` was never boxed.
            if !Self::is_any_cast(&clause.body) {
                let package = self.boxing_package(clause.body.span);
                self.pending_interface_coercions.push((clause.body.id, ok_ty.clone(), body_ty.clone(), package));
            }
            // `one(1) catch _ => 7` on an `i64? or E` was a mismatch.
            if ok_now.is_option() && !resolved_body.is_option() {
                return self.catch_widens_into(&clause.body, body_ty, ok_ty, expr.span);
            }
            // A coercion, not an equality: into an erased success type the
            // handler's value is boxed (TR5), which only a coercion allows.
            self.catch_widens_into(&clause.body, body_ty, ok_ty, expr.span)
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_take_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Take { place } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let place_ty = self.infer_expr(place);
            let resolved = self.ctx.apply(&place_ty);
            // Through a raw pointer, `take p.f` empties the pointee, not `p`:
            // the binding holding the address isn't written.
            let through_pointer = {
                let mut at = &**place;
                loop {
                    match &at.kind {
                        ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => {
                            let ty = self.node_types.get(&object.id).map(|t| self.ctx.apply(t));
                            if matches!(ty, Some(Type::RawPtr(_))) {
                                break true;
                            }
                            at = object;
                        }
                        _ => break false,
                    }
                }
            };
            if let Some(name) = Self::place_root_name(place).filter(|_| !through_pointer) {
                if let Some(kind) = self.lookup_binding_kind(&name) {
                    if kind.is_read_only() {
                        self.errors.push(TypeError::TakeOnImmutablePlace {
                            name,
                            kind,
                            span: expr.span,
                        });
                    }
                }
            }
            match &resolved {
                Type::Result { err, .. } if **err == Type::None => resolved.clone(),
                Type::Var(_) => {
                    // The place resolves later — `take conn.pending` waits
                    // on the field's own constraint. Unifying it with `T?`
                    // here *decided* the place was optional, so a place
                    // that turned out to be a plain `i64` reported
                    // "expected `_?`, found `i64`" from the field's
                    // constraint: the guess this line made, not the
                    // mistake. Ask again once the place has settled (#645).
                    let result = self.ctx.fresh_var();
                    self.ctx.add_constraint(TypeConstraint::TakePlace {
                        place: place_ty.clone(),
                        result: result.clone(),
                        span: expr.span,
                    });
                    result
                }
                Type::Error => Type::Error,
                _ => {
                    self.errors.push(TypeError::TakeOnNonOptional {
                        found: resolved.clone(),
                        span: expr.span,
                    });
                    Type::Error
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_is_present_expr(&mut self, expr: &Expr, reach: super::BindingReach) -> Type {
        let ExprKind::IsPresent { expr: inner, binding, chain } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let inner_ty = self.infer_expr(inner);
            let resolved = self.settle_number(&inner_ty);
            // OPT19: `x? as v` binds the payload. A binding, not a
            // narrow: `x` keeps its own type everywhere.
            if let Some(name) = binding {
                let payload = self.presence_payload(&resolved, expr.span);
                self.note_dead_binding(reach, vec![name.clone()], expr.span);
                let from = if *chain {
                    self.chain_receivers.insert(name.clone(), Self::access_path(inner).map(|p| path_text(&p)));
                    super::BoundFrom::Chain
                } else {
                    super::BoundFrom::Payload
                };
                self.define_local_bound(name.clone(), payload, from);
            }
            match &resolved {
                // ER12: `?` marks absence. A result's other branch is an
                // error, which is tested with `is` and handled with `catch`.
                Type::Result { err, .. }
                    if **err != Type::None
                        && !matches!(**err, Type::Var(_) | Type::Error) =>
                {
                    self.errors.push(TypeError::PresenceTestOnResult {
                        found: resolved.clone(),
                        span: expr.span,
                    });
                    Type::Error
                }
                Type::Result { .. } => Type::Bool,
                Type::Var(_) => {
                    // Unresolved scrutinee — leave as bool, let later context constrain.
                    Type::Bool
                }
                // The operand's own error was already reported — saying
                // `try` needs a Result and found `<error>` on top of it
                // just buries the real one.
                Type::Error => Type::Error,
                _ => {
                    self.errors.push(TypeError::TryOnNonResult {
                        found: resolved,
                        op: "?",
                        span: expr.span,
                    });
                    Type::Error
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_unwrap_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Unwrap { expr: inner, message, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        if let Some(msg) = message {
            // ER15: the message is built on the way to the panic; a `try`
            // there would turn the force into an early return.
            Self::scan_expr_for_try(msg, &|span| TypeError::TryInUnwrapMessage { span }, &mut self.errors);
            let msg_ty = self.infer_expr(msg);
            self.ctx.add_constraint(TypeConstraint::Equal(Type::String, msg_ty, msg.span));
        }
        let ty = {
            let inner_ty = self.infer_expr(inner);
            let resolved = self.settle_number(&inner_ty);
            match &resolved {
                Type::Result { ok, err: _ } => {
                    // Extract the ok type (works for T? and T or E)
                    *ok.clone()
                }
                Type::Var(_) => {
                    // Shape unknown here — `v.get(0)!` waits on the method's
                    // return type. Record the relationship rather than
                    // handing back a fresh variable with nothing tying it to
                    // the operand, which left `let got = v.get(0)!` with an
                    // open type no matter what the operand turned out to be.
                    let payload = self.ctx.fresh_var();
                    self.ctx.add_constraint(TypeConstraint::Unwrap {
                        value: inner_ty.clone(),
                        result: payload.clone(),
                        span: expr.span,
                    });
                    payload
                }
                // The operand's own error was already reported. `fs.remov(p)!`
                // also said "`!` on `<error>`, there's no payload".
                Type::Error => Type::Error,
                _ => {
                    self.errors.push(TypeError::ForceUnwrapOnNonOptional {
                        found: resolved,
                        span: expr.span,
                    });
                    Type::Error
                }
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    /// The first value a `{ }` closure body leaves at its end without
    /// returning it: its last statement, or the last statement of a branch of
    /// an `if` or `match` standing there. `|x| { if x > 0 { "pos" } else {
    /// "neg" } }` leaves two strings, and the closure returns nothing.
    fn unreturned_value(&self, expr: &Expr) -> Option<(Span, Type)> {
        match &expr.kind {
            ExprKind::Block(stmts) => match stmts.last().map(|s| &s.kind) {
                Some(StmtKind::Expr(e)) => self.unreturned_value(e),
                _ => None,
            },
            ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => self
                .unreturned_value(then_branch)
                .or_else(|| else_branch.as_ref().and_then(|e| self.unreturned_value(e))),
            ExprKind::Match { arms, .. } => arms.iter().find_map(|a| self.unreturned_value(&a.body)),
            _ => {
                let ty = self.ctx.apply(self.node_types.get(&expr.id)?);
                (!matches!(ty, Type::Unit | Type::Never | Type::Error)).then_some((expr.span, ty))
            }
        }
    }

    fn infer_closure_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Closure { params, ret_ty: declared_ret, body, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // A closure's body is its own frame: the loops and the
            // `ensure` around the closure's definition aren't around its
            // calls.
            let outer_loops = std::mem::take(&mut self.loop_forms);
            let outer_floor = self.ensure_floor.take();
            let closure_ty = {
            // A slot type still naming a generic parameter (`func(T)` before
            // substitution) says nothing the body can use yet.
            let expected_params = self.closure_param_expectations.remove(&expr.id);
            // A parameter with no mode written takes the slot's `take`: the
            // slot says the closure gets the value, and `|a, b| a` handed a
            // `func(take T, take T) -> T` means to keep one (mem.closures/CP4).
            // `mutate` stays written, so a closure that writes through its
            // argument says so where it's defined.
            let modes: Vec<ParamMode> = params
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let written = ParamMode::from_flags(p.is_take, p.is_mutate);
                    let slot_takes = expected_params.as_ref()
                        .and_then(|e| e.get(i))
                        .is_some_and(|w| w.mode == ParamMode::Take);
                    if written == ParamMode::Borrow && slot_takes { ParamMode::Take } else { written }
                })
                .collect();
            let param_types: Vec<_> = params
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    match &p.ty {
                        Some(t) => self.resolve_written(t, p.name_span).unwrap_or(Type::Error),
                        None => match expected_params.as_ref().map(|e| &e[i].ty) {
                            Some(want) if !want.contains(&|t| matches!(t,
                                Type::UnresolvedNamed(_) | Type::Error)) => want.clone(),
                            _ => self.ctx.fresh_var(),
                        },
                    }
                })
                .collect();
            // Only a closure written straight into a call's argument list
            // fills a slot (mem.closures/CP1); anywhere else its unmarked
            // parameters are borrowed now. Left open, a `take` slot the
            // closure later reached through a variable flipped the closure's
            // own type but not the variable's, and a call through the
            // variable lent a value the body then freed.
            let in_slot = self.slot_closures.contains(&expr.id);
            for (i, (p, ty)) in params.iter().zip(&param_types).enumerate() {
                if let (Type::Var(id), ParamMode::Borrow, None, true) = (ty, modes[i], &expected_params, in_slot) {
                    if p.ty.is_none() {
                        self.open_closure_params.insert(*id, (expr.id, i));
                    }
                }
            }

            // ESAD Phase 2: Check for aliasing violations in closure body
            self.check_closure_aliasing(params, body);

            // Bind each parameter to the same variable the closure's `Fn`
            // type carries, so a caller that pins it (`map` unifying the
            // param with the iterator's element type) also pins the body's
            // view of it. Without this the body saw an unrelated variable:
            // `views().iter().map(|r| r.id).collect()` could never work out
            // `r.id`, so the element type of the collected Vec stayed open
            // and the binding was reported as un-inferrable (#620).
            self.push_scope();
            for ((p, ty), mode) in params.iter().zip(&param_types).zip(&modes) {
                if *mode == ParamMode::Mutate {
                    self.define_mutate_param(p.name.clone(), ty.clone());
                } else if *mode == ParamMode::Take {
                    self.define_local(p.name.clone(), ty.clone());
                } else {
                    self.define_local_param(p.name.clone(), ty.clone());
                }
            }

            // Save enclosing return type — `return` inside a closure
            // returns from the closure, not the enclosing function
            let outer_return_type = self.current_return_type.take();
            let outer_try_blocks = std::mem::take(&mut self.try_block_errors);
            // A slot that wants `T or E` gives the body its return type up
            // front, as a declaration gives a function's. Unified after the
            // fact instead, a body of type `void` met `void or E` as a
            // mismatch, so a consumer that can't fail couldn't fill a slot
            // whose error type was generic.
            //
            // A written return type is that declaration. Read only after the
            // body was checked, a `try` in the body met an open return type
            // and couldn't tell its error was being erased into `any I`, so
            // nothing boxed it.
            let mut refused_closure_return = None;
            let declared_ty = declared_ret.as_ref().map(|declared| {
                self.resolve_written_shape(declared, expr.span).unwrap_or_else(|shape| {
                    refused_closure_return = shape;
                    Type::Error
                })
            });
            let expected_ret = match &declared_ty {
                Some(declared) => Some(declared.clone()),
                None => self.closure_return_expectations.remove(&expr.id),
            };
            let closure_return_type = expected_ret.clone().unwrap_or_else(|| self.ctx.fresh_var());
            self.current_return_type = Some(closure_return_type.clone());
            // A `{ }` body with nothing saying what it returns has its return
            // inferred the way a function's with no `->` is: returns held
            // back, errors collected, so `return Bad(n: x)` beside `return x
            // * 3` makes `i64 or Bad` (GC7). Without this the first return
            // settled the type and the second was a mismatch (#3028). Any
            // other closure collects nothing: a slot's return type or a
            // written one decides.
            let open_block = expected_ret.is_none()
                && matches!(body.kind, ExprKind::Block(_))
                && !self.task_bodies.contains(&expr.id);
            let (outer_return, success_pinned) =
                self.open_return(if open_block { &closure_return_type } else { &Type::Unit });
            let outer_refused_return = std::mem::replace(&mut self.refused_return_shape, refused_closure_return);

            // A `{ }` body is statements, like a function's: its result
            // comes only from `return` (mem.closures). The last statement
            // is checked as one, and its value kept aside: thrown away
            // when the slot wants nothing, refused otherwise.
            let (inferred_ret, tail_value) = match &body.kind {
                ExprKind::Block(_) if !self.task_bodies.contains(&expr.id) => {
                    let tail_ty = self.infer_stmt_expr(body);
                    match self.ctx.apply(&tail_ty) {
                        Type::Never => (Type::Never, None),
                        Type::Error => (Type::Error, None),
                        _ => (Type::Unit, self.unreturned_value(body)),
                    }
                }
                _ => (self.infer_expr(body), None),
            };

            if let (true, ExprKind::Block(stmts)) = (open_block, &body.kind) {
                let falls_off = !self.has_explicit_return(stmts);
                self.settle_open_return(success_pinned, falls_off, expr.span);
            }
            self.close_return(outer_return);
            self.pop_scope();
            self.current_return_type = outer_return_type;
            self.refused_return_shape = outer_refused_return;
            self.try_block_errors = outer_try_blocks;

            // Unify the closure body type with the return type from
            // return statements (if any). A body that's an error makes the
            // return an error, not an open variable: `unify` leaves a
            // variable alone against `Error`, and the binding holding the
            // closure got "couldn't work out the type" on top (#1485).
            let unreturned_tail = tail_value.filter(|(_, ty)| {
                let ty = self.ctx.apply(ty);
                let ret = self.ctx.apply(&closure_return_type);
                ty != Type::Unit && ret != Type::Unit
            });
            if let Some((span, found)) = unreturned_tail {
                // Reported once: the slot takes the value's type, so a
                // caller using the result isn't refused a second time.
                let found = self.ctx.apply(&found);
                if matches!(self.ctx.apply(&closure_return_type), Type::Var(_)) {
                    let _ = self.unify(&found, &closure_return_type, span);
                }
                self.errors.push(TypeError::ClosureTailNotReturned { found, span });
            } else if matches!(self.ctx.apply(&inferred_ret), Type::Error) {
                self.poison(&closure_return_type);
            } else if let Some(want) = &expected_ret {
                if !matches!(self.ctx.apply(&inferred_ret), Type::Never) {
                    self.coerce_into(
                        CoercionSite::Return,
                        inferred_ret.clone(),
                        want.clone(),
                        Some(body.id),
                        body.span,
                    );
                }
                // Nothing in the body could fail, so nothing says what `E`
                // is: it can't fail. Last resort, the way a diverging body
                // defaults its return below; a failure in the body wins.
                if let Type::Result { err, .. } = self.ctx.apply(want) {
                    if let Type::Var(id) = self.ctx.apply(&err) {
                        self.ctx.default_var_to(id, Type::Never);
                    }
                }
            } else if self.tail_fills_error_slot(&inferred_ret, &closure_return_type) {
                // A `try` in the body made the return `T or E` (GC7), and
                // the body's own value is the `T`. That's a `return v`
                // through the success side, so it coerces the way one
                // would. Unified instead, `i64` met `? or E`, failed in
                // silence, and left `?` open: `|| try parse(s)` was "type
                // is still open", and the same block under `spawn` crashed.
                self.coerce_into(
                    CoercionSite::Return,
                    inferred_ret.clone(),
                    closure_return_type.clone(),
                    Some(body.id),
                    body.span,
                );
            } else {
                let _ = self.unify(&inferred_ret, &closure_return_type, expr.span);
            }

            // A path that runs off the end of a `{ }` body returns nothing,
            // while its `return`s give a value: a function with that shape
            // is E0318, and so is the closure. Before, each backend made up
            // the missing value (#2242). "Can it run off the end" is the
            // same test a function gets: a `loop` or a `match` whose every
            // arm returns can't.
            let falls_off = matches!(body.kind, ExprKind::Block(_))
                && !self.task_bodies.contains(&expr.id)
                && matches!(self.ctx.apply(&inferred_ret), Type::Unit)
                && body_returns_a_value(body)
                && !self.expr_always_returns(body);
            if falls_off && declared_ty.is_none() {
                let ret = self.ctx.apply(&closure_return_type);
                // `void or E` is what an error return beside the end of the
                // body makes (GC7): the end is its success.
                let void_or_error = matches!(&ret, Type::Result { ok, .. } if self.ctx.apply(ok) == Type::Unit);
                if !matches!(ret, Type::Unit | Type::Error) && !void_or_error {
                    let end = body.span.end;
                    self.errors.push(TypeError::MissingReturn {
                        function_name: None,
                        expected_type: ret,
                        span: Span::with_file(end.saturating_sub(1), end, body.span.file_id),
                    });
                }
            }

            let ret_ty = if let Some(declared) = declared_ty {
                declared
            } else {
                // A body that diverges returns nothing, so no constraint
                // reaches the return variable: `spawn { panic("boom") }`
                // finished inference with it open, and every consumer
                // downstream then invented a width for a value that never
                // exists. Register `Never` as the answer of last resort — a
                // `return` in the same body coerces later and wins.
                if matches!(inferred_ret, Type::Never) && !body_returns_a_value(body) {
                    if let Type::Var(id) = self.ctx.apply(&closure_return_type) {
                        self.ctx.default_var_to(id, Type::Never);
                    }
                }
                closure_return_type
            };

            Type::Fn {
                params: modes
                    .into_iter()
                    .zip(param_types)
                    .map(|(mode, ty)| FnParam { mode, ty })
                    .collect(),
                ret: Box::new(ret_ty),
            }
            };
            self.loop_forms = outer_loops;
            self.ensure_floor = outer_floor;
            closure_ty
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_spawn_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Spawn { target, args, body, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // `ThreadPool.spawn(requires_pool: false) { … }` (conc.async/S2):
            // one flag, and only on the pool form.
            let takes_flag = matches!(target, rask_ast::expr::SpawnTarget::Pool);
            for (i, a) in args.iter().enumerate() {
                let ok_label = a.name.as_deref().is_none_or(|l| l == "requires_pool");
                if !takes_flag || !ok_label || i > 0 {
                    self.errors.push(TypeError::ArgPlacement {
                        callee: target.spelling().to_string(),
                        problem: super::errors::ArgProblem::UnknownLabel(
                            a.name.clone().unwrap_or_else(|| "_".to_string()),
                        ),
                        params: Some(if takes_flag { vec!["requires_pool".to_string()] } else { Vec::new() }),
                        span: a.expr.span,
                    });
                    continue;
                }
                let ty = self.infer_expr(&a.expr);
                self.ctx.add_constraint(TypeConstraint::Equal(Type::Bool, ty, a.expr.span));
            }
            // What the block captures, and whether any of it may not cross
            // to another task, is answered later: `closures::find` works
            // out the captures, MIR's task view rejects the crossing.
            self.task_bodies.insert(body.id);
            let body_ty = self.infer_expr(body);
            let result = match self.ctx.apply(&body_ty) {
                Type::Fn { ret, .. } => *ret,
                _ => self.ctx.fresh_var(),
            };
            let args = vec![GenericArg::Type(Box::new(result))];
            match self.types.stdlib_type("Handle") {
                Some(base) => Type::Generic { base, args },
                None => Type::UnresolvedGeneric { name: "Handle".to_string(), args },
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_cast_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Cast { expr: inner, ty } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let inner_ty = self.infer_expr(inner);
            let target = self.resolve_written(ty, expr.span).unwrap_or(Type::Error);

            // Validate interface satisfaction for `as any Interface` casts
            if let Type::InterfaceObject { ref interface_name, decl, ref args } = target {
                self.note_container_site(expr.span, target.clone());
                let boxed = super::type_defs::BoxedAs {
                    interface: self.types.interface_symbol(interface_name, decl),
                    decl: decl,
                    args: args.clone(),
                    package: self.boxing_package(expr.span),
                };
                self.interface_casts.insert(expr.id, boxed);
                // The value's type may still be open here: `Holder(h: "q")`
                // is `Holder<_>` until the struct literal's constraints are
                // solved, and checking it now refused a conformance that
                // `Holder<string>` has (#2623). So it is checked once every
                // type is settled, with the bounds in scope at the cast.
                let boxing = self.pending_boxing(inner_ty, interface_name.clone(), decl, args.clone(), expr.span);
                self.pending_boxings.push(boxing);
            } else if is_scalar_ty(&target) || matches!(self.ctx.apply(&inner_ty), Type::Var(_)) {
                // CV1–CV4, CH5, BL3: `as` is lossless widening only. Defer the
                // check until literal defaults resolve `inner_ty` — for a
                // non-number target too, or `5 as string` slipped past
                // while the `5` was still a variable.
                let param_bounds = self.param_bounds_of(&inner_ty);
                self.pending_casts.push(PendingCast {
                    source: inner_ty,
                    target: target.clone(),
                    target_name: ty.to_string(),
                    convert: None,
                    in_unsafe: self.in_unsafe,
                    param_bounds,
                    span: expr.span,
                });
            } else if !matches!(target, Type::Error)
                && !matches!(inner_ty, Type::Var(_) | Type::Error)
                && inner_ty != target
            {
                // A number or an interface object are the only two things `as`
                // converts to. To anything else it reinterprets the bits,
                // which is what `transmute` needs `unsafe` for.
                //
                // This branch used to not exist: a non-scalar target fell
                // off the end of the `if` with no check at all and the
                // expression was simply declared to have the target type,
                // so `[1, 2, 3] as Vec<i64>` lowered to a stack array whose
                // address was handed to `Vec_len` — and indexing it
                // segfaulted from ordinary safe code (#862).
                self.unsafe_ops.push((expr.span, super::UnsafeCategory::Transmute));
                if !self.in_unsafe {
                    self.errors.push(TypeError::AsCastNotConvertible {
                        src_ty: inner_ty.clone(),
                        target_name: ty.to_string(),
                        span: expr.span,
                    });
                }
            }

            target
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_convert_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Convert { expr: inner, target, kind } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let inner_ty = self.infer_expr(inner);
            let target_ty = self.resolve_written(target, expr.span).unwrap_or(Type::Error);
            let param_bounds = self.param_bounds_of(&inner_ty);
            self.pending_casts.push(PendingCast {
                source: inner_ty,
                target: target_ty.clone(),
                target_name: target.to_string(),
                convert: Some(*kind),
                in_unsafe: self.in_unsafe,
                param_bounds,
                span: expr.span,
            });
            // CV7/CV10 yield `T?`. CV11/CV15/CV16 — and CV14 to an integer
            // target — yield `T or ConvertError`. Everything else yields a
            // bare `T`, which is the rule the spec states as "anything that
            // can fail yields a result".
            if kind.is_optional() {
                Type::option(target_ty)
            } else if kind.yields_result(matches!(prim_of(&target_ty), Some(Prim::Int { .. }))) {
                Type::Result {
                    ok: Box::new(target_ty),
                    err: Box::new(self.convert_error_type()),
                }
            } else {
                target_ty
            }
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_using_block_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::UsingBlock { name, args, body } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // Validate context name
            match name.as_str() {
                "Multitasking" | "ThreadPool" => {}
                _ => {
                    self.errors.push(TypeError::UnknownContext {
                        name: name.clone(),
                        span: expr.span,
                    });
                }
            }
            for arg in args {
                self.infer_expr(&arg.expr);
            }
            for stmt in body {
                self.check_stmt(stmt);
            }
            // Check if the block ends with a diverging statement (return/break/continue)
            if let Some(last) = body.last() {
                match &last.kind {
                    StmtKind::Return(_) | StmtKind::Break { .. } | StmtKind::Continue(_) => {
                        return Type::Never;
                    }
                    _ => {}
                }
            }
            Type::Unit
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_with_as_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::WithAs { bindings, body } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            self.push_scope();
            // Guard element types by binding name, so the tail expression
            // can be checked against the right one below — a binding's
            // own name shadows anything outer, and there can be several.
            let mut guard_elem_types: std::collections::HashMap<String, Type> =
                std::collections::HashMap::new();
            let mut cut_sources: Vec<super::OpenCut> = Vec::new();
            for binding in bindings {
                // Before inferring it: the `staged()` check runs while the
                // source is inferred and asks this set whether the call has
                // a block to commit at.
                self.with_source_ids.insert(binding.source.id);
                let raw_ty = self.infer_expr(&binding.source);
                // Deciding whether to unwrap needs the source's concrete type.
                // A module-level const initialized with `Mutex.new(...)` is still
                // an unsolved type var here (module consts are solved only at the
                // end), so resolve pending constraints before inspecting it —
                // otherwise the wrapper isn't recognized and `v` stays a `Mutex`.
                self.solve_constraints();
                let source_ty = self.ctx.apply(&raw_ty);
                // `with box as v { ... }` binds `v` to the inner T, never the
                // wrapper (`conc.sync/R1`, `R2`).
                // Access is held for the block's duration and dropped when
                // `with` exits.
                //
                // Shared<T> is here too: bare `with shared as v` is rejected by
                // R4 elsewhere, but if it slips through, the body should still
                // see the payload rather than the wrapper.
                //
                // Pool is deliberately absent — a pool is reached by element
                // (`with pool[h] as e`), so the source is already the payload.
                // `b.read()` already answers with the payload, so stripping
                // a wrapper off *that* reads through a box the program still
                // holds: one `with` on a `Shared<Shared<i64, Local>, Local>`
                // bound the `i64`, and `.get()` on the binding was "no method
                // `get` on i64" (#1242). One `with` opens one box. Only the
                // bare form has a wrapper left to strip.
                let names_a_lock = matches!(
                    &binding.source.kind,
                    ExprKind::MethodCall { method, .. }
                        if matches!(method.as_str(), "read" | "write" | "staged")
                );
                let unwrapped = match self.types.shared_args(&source_ty) {
                    Some(args) if !names_a_lock => match args.first() {
                        Some(GenericArg::Type(inner)) => Some((**inner).clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let is_box = unwrapped.is_some();
                let elem_ty = unwrapped.unwrap_or_else(|| source_ty.clone());
                // conc.sync/R4: bare `with shared as v` names no lock, and the
                // two locks don't behave the same — a read binding permits
                // other readers and never writes back, a write binding blocks
                // them and does. Nothing enforced this: the interpreter got as
                // far as a runtime error whose message contradicted itself
                // ("expected Cell, Mutex, Shared … got Shared") and native
                // compiled it and read the wrong bytes, printing 0 for a field
                // that held 4 (#880).
                // ST3a: `staged()` under `Local`. The strategy is in the
                // type, so the compiler can decide it — and ctrl.panic/S7
                // says a condition fixed at the declaration is a diagnostic,
                // not a runtime message.
                // `source_ty` is the type of the whole `box.staged()` call —
                // the payload — so the strategy has to come off the receiver.
                let staged_recv = match &binding.source.kind {
                    ExprKind::MethodCall { object, method, .. } if method == "staged" => {
                        let ty = self
                            .node_types
                            .get(&object.id)
                            .map(|t| self.resolve_named(&self.ctx.apply(t)));
                        ty.map(|t| (object.as_ref(), t))
                    }
                    _ => None,
                };
                if let Some((recv, recv_ty)) = staged_recv {
                    if Self::type_is_shared(&recv_ty, &self.types)
                        && self.shared_strategy_name(&recv_ty) == "Local"
                    {
                        self.errors.push(TypeError::StagedOnLocal {
                            name: Self::source_text_for(recv)
                                .unwrap_or_else(|| "shared".to_string()),
                            span: binding.source.span,
                        });
                    }
                    // ST1: the working copy is a clone taken at entry. A
                    // payload that can't be cloned (a rack, a file, a
                    // resource) would be shared by the copy, and the commit
                    // frees the original under it.
                    self.pending_staged.push(super::PendingStaged {
                        name: Self::source_text_for(recv).unwrap_or_else(|| "shared".to_string()),
                        payload: elem_ty.clone(),
                        bounds: self.current_type_param_bounds.clone(),
                        span: binding.source.span,
                    });
                }
                // W9 (tool.warnings, W0907): two or more fields of the
                // locked value written without staging. Checked here rather
                // than in a syntactic pass because it must not fire under
                // `Local` — there is nothing to tear and `staged()` is an
                // error there (ST3a), so the suggestion would be one.
                self.check_torn_lock_update(binding, body);

                // The three sources `with` has: an element reached by key,
                // a box's payload, and the lock a box hands out. A plain
                // place is none of them — there is no key to re-resolve
                // (W2a-W2d) and no lock to hold, so the block does nothing
                // the field access already does. The interpreter said so at
                // run time and native compiled it, which is the divergence
                // in #1114; the grammar in mem.borrowing takes an index.
                //
                // A call is a source only when it is the lock a `Shared`
                // hands out. Any other call — `read`/`write` on a user type
                // included — returns a value, so the binding is a copy and
                // the write-back at block exit has nowhere to go. Both
                // backends used to compile that and drop every write (#1658).
                let indexes = matches!(&binding.source.kind, ExprKind::Index { .. });
                // `with v[a..b] as part`: a writable `[T]` over the source's
                // elements, which writes them where they are (AR7).
                let cut_from = match &binding.source.kind {
                    ExprKind::MethodCall { object, method, .. }
                        if method == rask_ast::operators::SLICE_METHOD
                            && self.operator_calls.contains(&binding.source.id) =>
                    {
                        Some(object.as_ref())
                    }
                    _ => None,
                };
                let lock_on_shared = match &binding.source.kind {
                    ExprKind::MethodCall { object, .. } => {
                        names_a_lock && self.expr_is_shared(object)
                    }
                    _ => false,
                };
                if lock_on_shared {
                    if let ExprKind::MethodCall { object, .. } = &binding.source.kind {
                        let strategy = self
                            .node_types
                            .get(&object.id)
                            .map(|t| self.shared_strategy_name(&self.resolve_named(&self.ctx.apply(t))));
                        if strategy.as_deref() != Some("Local") {
                            self.lock_withs.insert(expr.id);
                        }
                    }
                }
                if !indexes && cut_from.is_none() && !is_box && !lock_on_shared {
                    match &binding.source.kind {
                        ExprKind::MethodCall { object, method, args, .. } => {
                            let receiver_ty = self
                                .node_types
                                .get(&object.id)
                                .map(|t| self.render_type(&self.ctx.apply(t)))
                                .unwrap_or_else(|| "value".to_string());
                            let receiver = Self::source_text_for(object)
                                .unwrap_or_else(|| "value".to_string());
                            let call = if args.is_empty() {
                                format!("{}.{}()", receiver, method)
                            } else {
                                format!("{}.{}(…)", receiver, method)
                            };
                            self.errors.push(TypeError::WithOverCall {
                                call,
                                receiver_ty,
                                result_ty: self.render_type(&self.ctx.apply(&source_ty)),
                                binding: binding.name.clone(),
                                span: binding.source.span,
                            });
                        }
                        _ => {
                            self.errors.push(TypeError::WithNeedsElementOrBox {
                                place: Self::source_text_for(&binding.source)
                                    .unwrap_or_else(|| "this".to_string()),
                                ty: self.render_type(&self.ctx.apply(&source_ty)),
                                binding: binding.name.clone(),
                                span: binding.source.span,
                            });
                        }
                    }
                }
                if !names_a_lock && Self::type_is_shared(&source_ty, &self.types) {
                    self.errors.push(TypeError::BareSharedWith {
                        name: Self::source_text_for(&binding.source)
                            .unwrap_or_else(|| "shared".to_string()),
                        binding: binding.name.clone(),
                        span: binding.source.span,
                    });
                }
                // Bindings are mutable, with one exception: conc.sync/R1 —
                // a shared read lock permits concurrent readers, so its
                // binding is read-only and never writes back. Mutation
                // through it is rejected at the mutation site.
                let is_read_lock = matches!(
                    &binding.source.kind,
                    ExprKind::MethodCall { object, method, .. }
                        if method == "read" && self.expr_is_shared(object)
                );
                guard_elem_types.insert(binding.name.clone(), elem_ty.clone());
                if indexes && self.place_through_view(&binding.source) {
                    self.errors.push(TypeError::ArrayViewWrite {
                        how: super::errors::ArrayViewWriteKind::With,
                        span: binding.source.span,
                    });
                }
                // An element of a read-only binding is read-only too: the
                // block writes it back into the source. `with m[1] as p
                // { p.x = 9 }` on a `let m` changed `m`.
                let read_only_source = indexes
                    && Self::root_ident_name(&binding.source).is_some_and(|root| {
                        matches!(
                            self.lookup_binding_kind(&root),
                            Some(super::BindingKind::Let
                                | super::BindingKind::Param
                                | super::BindingKind::ModuleConst
                                | super::BindingKind::WithRead
                                | super::BindingKind::Bound(_))
                        )
                    });
                if let Some(object) = cut_from {
                    self.check_mutate_target(&binding.source, false);
                    if let Some(path) = Self::cut_source_path(object) {
                        let depth = self.local_depth(&path[0]);
                        if !self.open_cut_sources.iter().any(|c| c.path == path && c.depth == depth) {
                            cut_sources.push(super::OpenCut {
                                path,
                                depth,
                                binding: binding.name.clone(),
                                span: binding.source.span,
                            });
                        }
                    }
                    self.define_with_view(binding.name.clone(), elem_ty);
                } else if is_read_lock {
                    self.define_local_with_read(binding.name.clone(), elem_ty);
                } else if read_only_source {
                    self.define_local_bound(
                        binding.name.clone(),
                        elem_ty,
                        super::BoundFrom::ReadOnlySource,
                    );
                } else {
                    self.define_local(binding.name.clone(), elem_ty);
                }
            }
            // A guard is access to the box's payload for this block only,
            // not a value (mem.shared-rack-heap, "Why scoped access, not guards") —
            // the bare identifier can't be the block's own produced value
            // when the payload is a struct/enum. A field read or a method
            // call already produces an independent value, so only the
            // plain identifier is checked. Reads `e` without walking it,
            // so it stays outside the single walk below.
            if let Some(last) = body.last() {
                if let StmtKind::Expr(e) = &last.kind {
                    if let ExprKind::Ident(name) = &e.kind {
                        if let Some(elem_ty) = guard_elem_types.get(name) {
                            if let Some(type_name) = self.guard_escape_type_name(elem_ty) {
                                self.errors.push(TypeError::WithGuardEscapes {
                                    name: name.clone(),
                                    type_name,
                                    span: e.span,
                                });
                            }
                        }
                    }
                }
            }
            let opened = cut_sources.len();
            self.open_cut_sources.extend(cut_sources);
            let result = self.check_block_body(body);
            let still_open = self.open_cut_sources.len() - opened;
            self.open_cut_sources.truncate(still_open);
            self.pop_scope();
            result
        };
        self.settle_expr_kind(expr, ty)
    }

    /// type.arrays/AR7: inside `with v[a..b] as part`, `v` is reached only
    /// through its bindings. `v.len()` is fine; nothing in the block can
    /// change it. Called on every place expression while a cut is open.
    fn check_cut_source_reach(&mut self, expr: &Expr) {
        if let ExprKind::Field { object, .. } = &expr.kind {
            self.cut_source_exempt.insert(object.id);
        }
        if self.cut_source_exempt.contains(&expr.id) {
            return;
        }
        let Some(path) = Self::access_path(expr) else { return };
        let depth = self.local_depth(&path[0]);
        let Some(open) = self
            .open_cut_sources
            .iter()
            .find(|c| c.depth == depth && (path.starts_with(&c.path) || c.path.starts_with(&path)))
        else {
            return;
        };
        self.errors.push(TypeError::WithCutSourceUsed {
            source_name: open.path.join("."),
            binding: open.binding.clone(),
            with_span: open.span,
            span: expr.span,
        });
    }

    /// The place a `with` cut's source is held as. An index the path can't
    /// pin down (`vs[k - 1]`) holds the whole collection it indexes.
    fn cut_source_path(expr: &Expr) -> Option<Vec<String>> {
        if let Some(path) = Self::access_path(expr) {
            return Some(path);
        }
        match &expr.kind {
            ExprKind::Index { object, .. } => Self::cut_source_path(object),
            _ => None,
        }
    }

    #[inline(never)]
    fn infer_array_repeat(&mut self, expr: &Expr, want_elem: Option<&Type>) -> Type {
        let ExprKind::ArrayRepeat { value, count } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let elem_ty = match want_elem {
                Some(want) => {
                    let got = self.infer_expr_expecting(value, want);
                    self.coerce_into(CoercionSite::CollectionElement, got, want.clone(), Some(value.id), value.span);
                    want.clone()
                }
                None => self.infer_expr(value),
            };
            // A length is a `usize`: `[0; -1]` asked the interpreter for
            // a capacity that overflowed and got native killed for memory.
            let count_ty = self.infer_expr_expecting(count, &Type::Usize);
            if let Err(e) = self.unify(&Type::Usize, &count_ty, count.span) {
                self.errors.push(e);
            }
            // A literal, a `comptime N` parameter, or a module const naming
            // a number (`[0; N]`). The parameter comes first: it is the
            // innermost name, and a module's `const N = 4` must not size
            // `splat`'s `[x; N]`. A local of the same name is not the const;
            // the const itself sits in the outermost scope as a
            // `ModuleConst`. Anything else has no length to put in the type:
            // a placeholder 0 unified with any array, and natively there was
            // nothing to lower it to (#2057). A literal that doesn't fit a
            // `usize` (`-1`) was just reported, and an array of that length
            // has no layout, so the expression has no type to hand on (#2051).
            let len = match &count.kind {
                ExprKind::Int(n, _) => match usize::try_from(*n) {
                    Ok(n) => ArrayLen::Known(n),
                    Err(_) => return Type::Error,
                },
                ExprKind::Ident(name) if self.is_length_param(name) => {
                    ArrayLen::Of(Box::new(Type::UnresolvedNamed(name.clone())))
                }
                ExprKind::Ident(name) if self.names_module_const(name) => match self
                    .module_const_decl(count.id)
                    .and_then(|d| self.types.const_int_of(d))
                    .and_then(|n| usize::try_from(n).ok())
                {
                    Some(n) => ArrayLen::Known(n),
                    None => {
                        self.errors.push(TypeError::ArrayRepeatCount { span: count.span });
                        return Type::Error;
                    }
                },
                _ => {
                    self.errors.push(TypeError::ArrayRepeatCount { span: count.span });
                    return Type::Error;
                }
            };
            let ty = Type::Array { elem: Box::new(elem_ty), len };
            self.pending_value_sizes.push((ty.clone(), expr.span, self.types.type_params_in_scope()));
            ty
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_null_coalesce_expr(&mut self, expr: &Expr, slot: Option<&Type>) -> Type {
        let ExprKind::NullCoalesce { value, default } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            // ER16b: `try f() ?? v` is the composite for a flat `T? or E`.
            // Tell the `try` it's the left half, so ER47 lets it through.
            if matches!(value.kind, ExprKind::Try { .. }) {
                self.flat_try_sites.insert(value.id);
            }
            // `m[k] ?? d` is the mistake worth its own advice, and the
            // syntax that identifies it is gone by the time the operand's
            // type settles (#645).
            if matches!(value.kind, ExprKind::Index { .. }) {
                self.coalesce_index_operands.insert(expr.id);
            }
            let val_ty = self.infer_expr(value);
            let resolved_val = self.ctx.apply(&val_ty);

            // ER12: `?` marks absence. A result's other branch is an error,
            // and dropping it should say so.
            if let Type::Result { err, .. } = &resolved_val {
                if **err != Type::None && !matches!(**err, Type::Var(_) | Type::Error) {
                    self.errors.push(TypeError::CoalesceOnResult {
                        found: resolved_val.clone(),
                        span: expr.span,
                    });
                    return Type::Error;
                }
            }

            // The fallback stands in for the payload, so it fills the
            // payload's slot: `o ?? [0.5; 4]` with `o: f32x4?` is a lane
            // literal, not an `[f64; 4]` (#2494). The boxing a fallback
            // needs is pushed below.
            let payload = resolved_val.as_option().cloned().filter(|t| !matches!(t, Type::Var(_)));
            let def_ty = match payload.as_ref().or(slot) {
                Some(want) => self.infer_in_slot(default, want, false),
                None => self.infer_expr(default),
            };
            // A narrower integer fallback widens into the payload (CV1a):
            // `m.get(k) ?? a` with an `i64?` operand and `a: i32`.
            let def_ty = match payload.as_ref().filter(|p| Self::is_integer_type(p)) {
                Some(want) if Self::is_integer_widening(&self.ctx.apply(&def_ty), want) && self.ctx.apply(&def_ty) != *want => {
                    self.coerce_into(CoercionSite::Branch, def_ty, want.clone(), Some(default.id), default.span);
                    want.clone()
                }
                _ => def_ty,
            };

            // ER12 from the other side: `??` supplies the value for a
            // miss, so an operand that can't miss leaves the fallback
            // dead. Reported here, while the type is already concrete,
            // rather than left to the solver — its unify against a
            // synthesized `T or _` blamed a shape the program never had.
            // Handing back the operand's own type also keeps the binding
            // typed, so the second error about the binding stops (#662).
            if !self.coalesce_operand_can_be_absent(&resolved_val) {
                self.errors.push(TypeError::CoalesceOnNonOptional {
                    found: resolved_val.clone(),
                    from_index: self.coalesce_index_operands.contains(&expr.id),
                    value_span: value.span,
                    default_span: default.span,
                    span: expr.span,
                });
                return resolved_val;
            }

            // Which of ER14a's three cases applies turns on the right
            // side's shape, and a method-call return type often isn't
            // known yet. Hand the whole decision to the solver.
            let result = self.ctx.fresh_var();
            // A default that never finishes — `?? { continue }`,
            // `?? return e` — can only leave the payload, and the operand's
            // type already says what that is. Settled now rather than by the
            // solver, because what comes next may need it: a `match` on the
            // result with bare `Insert(a, b)` arms types `b` from it, and
            // with a variable there `b` stayed one and native couldn't call
            // a method on it.
            if let (Some(inner), Type::Never) = (resolved_val.as_option(), self.ctx.apply(&def_ty)) {
                let inner = inner.clone();
                let _ = self.unify(&result, &inner, expr.span);
            }
            // The default stands in for the payload, so an erased payload
            // type boxes it, the way a `catch` handler's value is boxed.
            if !Self::is_any_cast(default) {
                let package = self.boxing_package(default.span);
                self.pending_interface_coercions.push((default.id, result.clone(), def_ty.clone(), package));
            }
            self.ctx.add_constraint(TypeConstraint::Coalesce {
                node: expr.id,
                default_node: default.id,
                value: val_ty,
                default: def_ty,
                result: result.clone(),
                value_span: value.span,
                default_span: default.span,
                span: expr.span,
            });
            result
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_optional_field_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::OptionalField { object, field, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            let inferred = self.infer_expr(object);
            let obj_ty = self.ctx.apply(&inferred);
            let field_ty = self.ctx.fresh_var();
            self.ctx.add_constraint(TypeConstraint::HasField {
                // The solver peels exactly one optional layer once the
                // object's type is known, and rejects a non-optional.
                through_chain: true,
                ty: obj_ty,
                field: field.clone(),
                expected: field_ty.clone(),
                span: expr.span,
                self_type: self.current_self_type.clone(),
            });
            // Flatten: a field that is already `T?` stays one layer deep
            // (OPT10). That can't be decided here — `field_ty` is the fresh
            // variable the `HasField` above will fill in, so asking "is it
            // an option?" now always answers no and the chain came out
            // `T??` (#938). Defer it: `OptionalChain` settles once the
            // field's type does.
            let result = self.ctx.fresh_var();
            self.ctx.add_constraint(TypeConstraint::OptionalChain {
                field: field_ty,
                result: result.clone(),
                span: expr.span,
            });
            result
        };
        self.settle_expr_kind(expr, ty)
    }

    #[inline(never)]
    fn infer_select_expr(&mut self, expr: &Expr) -> Type {
        let ExprKind::Select { arms, .. } = &expr.kind else { unreachable!("dispatched on this variant") };
        let ty = {
            if arms.is_empty() {
                self.errors.push(TypeError::GenericError(
                    "select must have at least one arm".to_string(),
                    expr.span,
                ));
                return Type::Unit;
            }
            let mut result_ty: Option<Type> = None;
            for arm in arms {
                // A receive arm binds its value for the body only, so each
                // arm gets its own scope. Skipping the binding left `v` as a
                // free variable, which spread to the whole select's type and
                // came out as "couldn't work out the type of" the binding it
                // fed (#620).
                self.push_scope();
                match &arm.kind {
                    rask_ast::expr::SelectArmKind::Recv { channel, binding } => {
                        let chan_ty = self.infer_expr(channel);
                        let elem = self.channel_end_element(&chan_ty, rask_types::LangItem::Receiver, channel.span);
                        self.define_local(binding.clone(), elem);
                    }
                    rask_ast::expr::SelectArmKind::Send { channel, value } => {
                        let chan_ty = self.infer_expr(channel);
                        let elem = self.channel_end_element(&chan_ty, rask_types::LangItem::Sender, channel.span);
                        let value_ty = self.infer_expr(value);
                        let _ = self.unify(&elem, &value_ty, value.span);
                    }
                    rask_ast::expr::SelectArmKind::Default => {}
                }
                let body_ty = self.infer_expr(&arm.body);
                self.pop_scope();
                if let Some(ref prev) = result_ty {
                    let _ = self.unify(prev, &body_ty, arm.body.span);
                } else {
                    result_ty = Some(body_ty);
                }
            }
            let arms_ty = result_ty.unwrap_or(Type::Unit);
            // A select that can wait can end without running an arm: every
            // channel closed, or the task cancelled. One with a `_:` arm
            // never waits, so it always runs one.
            let has_default = arms
                .iter()
                .any(|a| matches!(a.kind, rask_ast::expr::SelectArmKind::Default));
            if has_default {
                arms_ty
            } else {
                Type::Result { ok: Box::new(arms_ty), err: Box::new(self.select_error_type()) }
            }
        };
        self.settle_expr_kind(expr, ty)
    }


    /// AT6: read every settled projection in a type off its conformance.
    ///
    /// Cheap to skip: most types hold none, and the walk only runs when one is
    /// there.
    pub(super) fn resolve_assoc_projections(&self, ty: Type) -> Type {
        if !contains_assoc(&ty) {
            return ty;
        }
        self.resolve_named(&self.ctx.apply(&ty))
    }

    /// Remember where a node came from, for the open-node census. Off unless
    /// `RASK_TRACE_OPEN_NODES` is set — a span and a kind name per expression
    /// is not worth carrying otherwise.
    fn note_node_origin(&mut self, expr: &Expr) {
        if !crate::checker::resolved_types::tracing_open_nodes() {
            return;
        }
        let kind = rask_ast::expr::expr_kind_name(&expr.kind);
        self.node_origins.insert(expr.id, (expr.span, kind));
    }

    /// ER16a: mark every postfix step below `chain` as a candidate for the
    /// `try` to attach to. Receivers only — `try` does not slide into call
    /// arguments, so a fallible call in an argument list keeps its own `try`.
    fn mark_try_chain_steps(&mut self, chain: &Expr) {
        self.try_chain_steps.clear();
        self.try_chain_unwrapped = None;
        let mut node = chain;
        loop {
            let inner = match &node.kind {
                ExprKind::MethodCall { object, .. }
                | ExprKind::Field { object, .. }
                | ExprKind::Index { object, .. }
                | ExprKind::DynamicField { object, .. } => object,
                ExprKind::Call { func, .. } => func,
                _ => break,
            };
            self.try_chain_steps.insert(inner.id);
            node = inner;
        }
    }

    /// ER16a: strip the wrapper off the chain step the `try` attaches to.
    /// Only the first such step in a chain is taken.
    fn unwrap_try_chain_step(&mut self, expr: &Expr, ty: Type) -> Type {
        if self.try_chain_unwrapped.is_some() || !self.try_chain_steps.contains(&expr.id) {
            return ty;
        }
        let resolved = self.ctx.apply(&ty);
        let Type::Result { ok, err } = &resolved else { return ty };
        // A flat `T? or E` has two branches that could leave, so it needs the
        // `try … ??` composite and can't be resolved by placement alone (ER47).
        if ok.is_option() {
            return ty;
        }
        self.try_chain_unwrapped = Some((expr.id, (**err).clone()));
        (**ok).clone()
    }

    /// ER16a: record where a `try` landed and run the propagation bookkeeping
    /// for it — the same checks bare `try r` does, against the step's error.
    fn record_try_placement(&mut self, try_id: NodeId, step_id: NodeId, err: &Type, span: Span) {
        self.try_chain_placement.insert(try_id, step_id);
        if matches!(err, Type::None) {
            self.check_absence_can_leave(span);
            return;
        }
        if !self.error_can_leave(span) {
            return;
        }
        if self.accumulate_errors {
            self.inferred_errors.push((err.clone(), span));
            return;
        }
        let Some(return_ty) = self.current_return_type.clone() else { return };
        let resolved_ret = self.ctx.apply(&return_ty);
        if let Type::Result { err: ret_err, .. } = &resolved_ret {
            let ret_err = ret_err.clone();
            self.propagate_try_error(try_id, err, &ret_err, span);
        } else if matches!(resolved_ret, Type::Var(_)) {
            // GC7: the return type is still open — `try` says it has an error
            // branch, and this is it.
            let ret_ok = self.ctx.fresh_var();
            let ret_result = Type::Result {
                ok: Box::new(ret_ok),
                err: Box::new(err.clone()),
            };
            let _ = self.unify(&resolved_ret, &ret_result, span);
        }
    }

    // ------------------------------------------------------------------------
    // Specific Type Checks
    // ------------------------------------------------------------------------

    /// What `object[index]` yields, given the container's type. `None` means the
    /// container's shape isn't known yet — the caller defers instead of guessing.
    ///
    /// Shared with the deferred `Index` constraint so both readings of an index
    /// agree; they used to be the same match written once, inline, with a fresh
    /// variable where this returns `None`.
    /// What `container[index]` yields, for the shapes it can be read off the
    /// container's type. `None` means "nothing to say" — an unresolved container,
    /// or a generic whose argument list doesn't carry the element.
    /// The primitive a bare type name spells, for a receiver position.
    ///
    /// `string` is deliberately absent: the resolver already has a branch for
    /// it that handles the namespace calls (`string.from_utf8`).
    pub(super) fn primitive_type_named(name: &str) -> Option<Type> {
        Some(match name {
            "i8" => Type::I8,
            "i16" => Type::I16,
            "i32" => Type::I32,
            "i64" => Type::I64,
            "i128" => Type::I128,
            "u8" => Type::U8,
            "u16" => Type::U16,
            "u32" => Type::U32,
            "u64" => Type::U64,
            "u128" => Type::U128,
            "f32" => Type::F32,
            "f64" => Type::F64,
            "bool" => Type::Bool,
            "char" => Type::Char,
            _ => return None,
        })
    }

    /// The index expressions whose container sits in a box, with the
    /// derefs each object gets, innermost first (`TypedProgram::
    /// heap_index_derefs`). Each deref's type, the box's payload, goes
    /// into `node_types`.
    pub(super) fn heap_index_derefs(&mut self, node_types: &mut std::collections::HashMap<NodeId, Type>) -> std::collections::HashMap<NodeId, Vec<NodeId>> {
        let mut out = std::collections::HashMap::new();
        for (index, object) in std::mem::take(&mut self.index_objects) {
            let Some(mut ty) = node_types.get(&object).cloned() else { continue };
            let mut derefs = Vec::new();
            while let Some(payload) = ty.heap_payload().cloned() {
                let id = self.derived_id();
                node_types.insert(id, payload.clone());
                derefs.push(id);
                ty = payload;
            }
            if !derefs.is_empty() {
                out.insert(index, derefs);
            }
        }
        out
    }

    pub(super) fn index_result_type(&self, obj_ty: &Type) -> Option<Type> {
        // `hb[i]` on a `Heap<[T; N]>` indexes the array in the block (HP5),
        // not the box's own type argument.
        let obj_ty = obj_ty.peel_heap();
        match obj_ty {
            Type::Array { elem, .. }
            | Type::SimdVector { elem, .. }
            | Type::RawPtr(elem)
            | Type::ArrayView(elem) => Some(*elem.clone()),
            // `s[i]` reads one byte (std.strings/U1b). It used to yield a
            // `char` at a *character* index, so the same bracket counted two
            // different units and `s[i]` in a loop scanned from byte zero.
            Type::String => Some(Type::U8),
            // `b[i]` too (std.bytes/BY4).
            Type::Bytes => Some(Type::U8),
            // Vec<T>, Pool<T>, Handle<T> → element from first type arg.
            // Map<K,V> indexed by K → value type from second arg.
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
                let is_map = match obj_ty {
                    Type::UnresolvedGeneric { name, .. } => name == "Map",
                    Type::Generic { base, .. } => self
                        .types
                        .stdlib_type("Map")
                        .map_or(false, |id| id == *base),
                    _ => false,
                };
                let elem_arg = if is_map { args.get(1) } else { args.first() };
                match elem_arg {
                    Some(GenericArg::Type(elem)) => Some(*elem.clone()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn check_binary(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type {
        let left_ty = self.infer_expr(left);
        let right_ty = self.infer_expr(right);

        self.ctx.add_constraint(TypeConstraint::Equal(
            left_ty.clone(),
            right_ty.clone(),
            span,
        ));

        match op {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => Type::Bool,
            BinOp::And | BinOp::Or => {
                self.ctx
                    .add_constraint(TypeConstraint::Equal(Type::Bool, left_ty, span));
                Type::Bool
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => left_ty,
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => left_ty,
        }
    }

    pub(super) fn check_call(&mut self, call_id: NodeId, func: &Expr, args: &[CallArg], span: Span) -> Type {
        let ty = self.check_call_inner(call_id, func, args, span);
        // type.simd/MM1: `min(a, b)` on two vectors is `min` on each pair of
        // lanes. The arguments met a variable of their own, so a vector there
        // makes the type argument its lane type, which the bounds are checked
        // against; anything else is the type argument itself.
        if let Some((param, arg)) = self.lanewise_pending.remove(&call_id) {
            self.ctx.add_constraint(TypeConstraint::Lanewise { param, arg, call: call_id, span });
        }
        // A function checked per call: the arguments have settled its
        // instance, so the call can be pointed at its copy.
        self.finish_gradual_call(call_id, func.id, span);
        ty
    }

    fn check_call_inner(&mut self, call_id: NodeId, func: &Expr, args: &[CallArg], span: Span) -> Type {
        let written = func.name().unwrap_or("this function").to_string();
        self.check_argument_lending(&written, None, args);
        self.note_arg_labels(call_id, written, args, span);
        // A declared function: its arguments in parameter order, defaults
        // included.
        let placed;
        let callee = self.resolved.resolutions.get(&func.id).copied();
        let args = match callee.and_then(|sym| {
            let names = self.function_param_names(sym)?;
            let defaults = self.fn_defaults.get(&sym).cloned().unwrap_or_default();
            self.place_free_call(call_id, &names, &defaults, args)
        }) {
            Some(v) => {
                placed = v;
                &placed[..]
            }
            None => args,
        };
        if let Some((module, function)) = self.imported_module_function(func) {
            return self.check_imported_module_function(
                call_id, &module, &function, func.written_type_args(), args, span,
            );
        }
        if let Some(name) = func.name() {
            // OPT2/ER2: reject legacy `Some(x)`, `Ok(x)`, `Err(x)` constructors.
            // The new model auto-wraps bare values at return/assignment, and
            // error values use their own constructor (e.g., `DivError.ByZero`).
            if matches!(name, "Some" | "Ok" | "Err") {
                self.errors.push(TypeError::LegacyWrapperConstructor {
                    name: name.to_string(),
                    span,
                });
                for arg in args { self.infer_expr(&arg.expr); }
                return Type::Error;
            }

            // `i32(x)`: a primitive's name is a type, not a function. Left
            // alone it type-checked whenever the slot named the type, then
            // failed on both backends (#1577).
            let names_a_type = callee.map_or(true, |sym| {
                matches!(
                    self.resolved.symbols.get(sym).map(|s| &s.kind),
                    None | Some(SymbolKind::BuiltinType { .. })
                )
            });
            if names_a_type {
                if let Some(target) = Self::primitive_type_named(name) {
                    let from = match args {
                        [arg] => {
                            let ty = self.infer_expr(&arg.expr);
                            Some(self.ctx.apply(&ty))
                        }
                        _ => {
                            for arg in args { self.infer_expr(&arg.expr); }
                            None
                        }
                    };
                    let value = match args {
                        [arg] => arg.expr.name().map(str::to_string),
                        _ => None,
                    };
                    let from = from.filter(|t| !matches!(t, Type::Var(_) | Type::Error));
                    let conversion = match from.as_ref() {
                        Some(f) if *f == target || Self::is_integer_widening(f, &target) => FreeConversion::Implicit,
                        Some(f) if prim_of(f).zip(prim_of(&target)).is_some_and(|(s, t)| as_cast_is_lossless(f, &target, s, t)) => FreeConversion::As,
                        _ => FreeConversion::NeedsPolicy,
                    };
                    self.errors.push(TypeError::PrimitiveTypeCalled { target, from, conversion, value, span });
                    return Type::Error;
                }
            }

            // transmute(val) — reinterpret bits, requires unsafe
            if name == "transmute" {
                self.unsafe_ops.push((span, super::UnsafeCategory::Transmute));
                if !self.in_unsafe {
                    self.errors.push(TypeError::UnsafeRequired {
                        operation: "transmute".to_string(),
                        span,
                    });
                }
                if args.len() != 1 {
                    self.errors.push(TypeError::ArityMismatch {
                        expected: 1,
                        found: args.len(),
                        span,
                    });
                }
                let target = self.ctx.fresh_var();
                let mut sources = args.iter().map(|arg| self.infer_expr(&arg.expr)).collect::<Vec<_>>();
                if sources.len() == 1 {
                    let params = self.types.type_params_in_scope();
                    self.pending_transmutes.push((sources.remove(0), target.clone(), span, params));
                }
                return target;
            }

            // `skip`, `drop` and `expect_fail` aren't reserved, so a program's
            // own function can take the name; then the call is to that function.
            let builtin = callee.map_or(true, |sym| {
                matches!(
                    self.resolved.symbols.get(sym).map(|s| &s.kind),
                    Some(rask_resolve::SymbolKind::BuiltinFunction { .. })
                )
            });

            // mem.owned/OW3: `drop(p)` consumes one `Owned` and frees its value.
            // It takes whatever `own` produced — `Owned<T>` erases to `T` here
            // (OW5), so there is no type to check against; the arity is.
            if builtin && name == "drop" && args.len() != 1 {
                self.errors.push(TypeError::ArityMismatch {
                    expected: 1,
                    found: args.len(),
                    span,
                });
            }

            if builtin && self.is_builtin_function(name) {
                // CALL6 holds for a builtin too: the call reaches the symbol the
                // resolver bound, and leaving it unrecorded made `println` look
                // uncalled to anything reading targets (#1600).
                if let Some(sym) = callee {
                    self.call_targets.insert(call_id, super::Callee::Free(sym));
                    // `drop` takes the box it frees (mem.owned/OW3).
                    if matches!(
                        self.resolved.symbols.get(sym).map(|s| &s.kind),
                        Some(rask_resolve::SymbolKind::BuiltinFunction {
                            builtin: rask_resolve::BuiltinFunctionKind::Drop,
                            ..
                        })
                    ) {
                        self.call_modes
                            .insert(call_id, super::CallModes { takes_self: false, params: vec![ParamMode::Take] });
                    }
                }
                // std.fmt/D3/D4 on `print(x)` comes from the desugar pass, which
                // rewrites each argument to `x.to_string()` — the same shape
                // `{x}` becomes. Nothing to check here (#772).
                if name == "expect_text" {
                    self.check_expect_text_call(args, span);
                    return Type::Unit;
                }
                for arg in args {
                    self.infer_expr(&arg.expr);
                }
                // What the declaration in `builtins.rk` says it returns: a
                // `@noreturn` one (`panic`, `exit`) never comes back.
                return match name {
                    "format" => Type::String,
                    _ => rask_stdlib::StubRegistry::load()
                        .functions()
                        .iter()
                        .find(|f| f.name == name)
                        .map(|f| self.resolve_type_name(&f.ret_ty))
                        .unwrap_or(Type::Unit),
                };
            }

            // `Named("x")` on an interface: there's nothing to build.
            let names_an_interface = callee.map_or(true, |sym| {
                matches!(
                    self.resolved.symbols.get(sym).map(|s| &s.kind),
                    None | Some(SymbolKind::Interface { .. }) | Some(SymbolKind::BuiltinType { .. })
                )
            }) && self.types.get_type_id(name).is_some_and(|id| matches!(self.types.get(id), Some(TypeDef::Interface { .. })));
            if names_an_interface {
                self.errors.push(TypeError::InterfaceCalled { name: name.to_string(), span });
                for arg in args { self.infer_expr(&arg.expr); }
                return Type::Error;
            }

            // Nominal type constructor: UserId(42)
            if let Some(type_id) = self.types.get_type_id(name) {
                if let Some(TypeDef::NominalAlias { underlying, type_params, .. }) = self.types.get(type_id) {
                    let (underlying, type_params) = (underlying.clone(), type_params.clone());
                    if args.len() != 1 {
                        self.errors.push(TypeError::ArityMismatch {
                            expected: 1,
                            found: args.len(),
                            span,
                        });
                        for arg in args { self.infer_expr(&arg.expr); }
                        return Type::Error;
                    }
                    // A generic one gets a fresh variable per parameter, which
                    // the value then settles: `Wrapping(255u8)` is a
                    // `Wrapping<u8>`.
                    let fresh: Vec<Type> = type_params.iter().map(|_| self.ctx.fresh_var()).collect();
                    let subst: std::collections::HashMap<&str, Type> =
                        type_params.iter().map(String::as_str).zip(fresh.iter().cloned()).collect();
                    let underlying = Self::substitute_type_params(&underlying, &subst);
                    let arg_ty = self.infer_expr_expecting(&args[0].expr, &underlying);
                    self.ctx.add_constraint(TypeConstraint::Equal(
                        underlying,
                        arg_ty,
                        span,
                    ));
                    if fresh.is_empty() {
                        return Type::Named(type_id);
                    }
                    return Type::Generic {
                        base: type_id,
                        args: fresh.into_iter().map(|t| rask_types::GenericArg::Type(Box::new(t))).collect(),
                    };
                }
            }
        }

        // PP4: a C function-like macro, typed per call from its arguments.
        // `pa.F(x)` arrives bare: package references are rewritten first.
        {
                let def = self
                .resolved
                .resolutions
                .get(&func.id)
                .and_then(|&sym| self.resolved.symbols.get(sym))
                .and_then(|sym| match sym.kind {
                    SymbolKind::ExternFunction { decl, .. } => self.c_macros.get(&decl),
                    _ => None,
                })
                .cloned();
            if let Some(def) = def {
                return self.check_c_macro_call(call_id, &def, args, span);
            }
        }

        // Extern and unsafe function calls require unsafe context
        if let Some(_) = func.name() {
            if let Some(&sym_id) = self.resolved.resolutions.get(&func.id) {
                if let Some(sym) = self.resolved.symbols.get(sym_id) {
                    let unsafe_category = match &sym.kind {
                        SymbolKind::ExternFunction { .. } => Some(super::UnsafeCategory::ExternCall),
                        SymbolKind::Function { is_unsafe: true, .. } => Some(super::UnsafeCategory::UnsafeFuncCall),
                        _ => None,
                    };
                    if let Some(category) = unsafe_category {
                        self.unsafe_ops.push((span, category));
                        if !self.in_unsafe {
                            let operation = match category {
                                super::UnsafeCategory::ExternCall => "extern function call",
                                _ => "unsafe function call",
                            };
                            self.errors.push(TypeError::UnsafeRequired {
                                operation: operation.to_string(),
                                span,
                            });
                        }
                    }
                }
            }
        }

        // CALL6: record the resolved free-function target once, keyed by the
        // call node. Downstream passes read this instead of re-deriving the
        // callee from its name.
        if let Some(_) = func.name() {
            if let Some(&sym_id) = self.resolved.resolutions.get(&func.id) {
                self.call_targets.insert(call_id, super::Callee::Free(sym_id));
            }
        }

        // Call-site annotations (mutate/own) are optional — IDE shows ghost
        // annotations but the compiler doesn't require them (spec decision).
        // Validate when present, but don't error on missing annotations.
        self.check_call_annotations(call_id, func, args, span);

        // For generic function calls, create fresh type vars for each type param
        // and build a substitution map (param name → fresh var). After getting
        // the function type, we apply this substitution so that UnresolvedNamed("T")
        // in the param/return types becomes the fresh var. Constraint solving then
        // links the fresh vars to concrete types from the call arguments.
        //
        // `make<i32>(2)` — the parser keeps the written type arguments in the
        // callee's name, and nothing had ever read them back out. Inference
        // covered for that wherever a *parameter* also mentioned the type
        // parameter, so it only showed when none did: a parameter appearing
        // solely in the return type stayed a free variable, however explicitly
        // the call had spelled it (#712).
        let written_type_args: Vec<Type> = func
            .written_type_args()
            .iter()
            .map(|t| self.resolve_type_arg(t, span))
            .collect();
        // Type arguments on a function that declares fewer: `g<i32>(1)` on a
        // non-generic `g` ran, and on a method failed to link a mangled name
        // nothing defines.
        if !written_type_args.is_empty() {
            if let Some(&sym_id) = self.resolved.resolutions.get(&func.id) {
                let is_fn = self
                    .resolved
                    .symbols
                    .get(sym_id)
                    .is_some_and(|sym| matches!(sym.kind, SymbolKind::Function { .. }));
                if is_fn {
                    let params = self.fn_type_params.get(&sym_id).cloned().unwrap_or_default();
                    if params.len() < written_type_args.len() {
                        self.errors.push(TypeError::TypeArgCount {
                            name: func.name().unwrap_or_default().to_string(),
                            expected: params.len(),
                            params,
                            found: written_type_args.len(),
                            site: super::errors::TypeArgSite::Type,
                            span,
                        });
                    }
                }
            }
        }
        let generic_subst: Option<Vec<(String, Type)>> = if func.name().is_some() {
            // Resolve the callee's SymbolId, then look up its type params
            self.resolved.resolutions.get(&func.id).copied()
                .and_then(|sym_id| self.fn_type_params.get(&sym_id).cloned().map(|tp| (sym_id, tp)))
                .map(|(sym_id, type_params)| {
                    let bounds = self.fn_type_param_bounds.get(&sym_id).cloned();
                    let comptime = self.fn_comptime_params.get(&sym_id).cloned().unwrap_or_default();
                    let pairs: Vec<(String, Type)> = type_params.into_iter()
                        .enumerate()
                        .map(|(i, name)| {
                            let fresh = self.ctx.fresh_var();
                            // A written type argument pins the variable now.
                            // Inference still runs — a wrong one meets the
                            // argument types and reports an ordinary mismatch,
                            // which is the message that names both sides.
                            if let Some(written) = written_type_args.get(i) {
                                let resolved = self.resolve_named(written);
                                // A number for a type parameter, or a type
                                // for a `comptime N`, has nothing to bind.
                                let wants_len = comptime.contains(&name);
                                let is_len = match &resolved {
                                    Type::Len(_) => true,
                                    Type::UnresolvedNamed(n) => self.is_length_param(n),
                                    _ => false,
                                };
                                if !matches!(resolved, Type::Error) && wants_len != is_len {
                                    self.errors.push(TypeError::TypeArgKind {
                                        name: func.name().unwrap_or_default().to_string(),
                                        param: name.clone(),
                                        wants_length: wants_len,
                                        found: self.fmt_ty(&resolved),
                                        span,
                                    });
                                } else if !matches!(resolved, Type::Error) {
                                    let _ = self.unify(&fresh, &resolved, span);
                                }
                            }
                            (name, fresh)
                        })
                        .collect();
                    if let Some(bounds) = &bounds {
                        self.note_bound_obligations(&pairs, bounds, span);
                    }
                    self.pending_call_type_args.push((call_id, pairs.clone()));
                    self.note_call_type_args(func.id, &pairs);
                    // A `@lanewise` function's parameters are checked against
                    // a variable of their own, settled in `check_call`.
                    if let [(name, param)] = pairs.as_slice() {
                        if self.lanewise_fns.contains(&sym_id) {
                            let arg = self.ctx.fresh_var();
                            self.lanewise_pending.insert(call_id, (param.clone(), arg.clone()));
                            return vec![(name.clone(), arg)];
                        }
                    }
                    pairs
                })
        } else {
            None
        };

        let outer_callee = self.callee_ident.replace(func.id);
        let func_ty = self.infer_expr(func);
        // Taken by `gradual_reference` when the callee is checked per call.
        self.gradual.call_type_args.remove(&func.id);
        self.callee_ident = outer_callee;

        // Substitute type param names with fresh vars in the function signature.
        // Applied first: a return type the checker inferred sits behind a
        // variable, and substitution matches on the *name*, so `func f<T>(x: T)
        // { return x + 1 }` handed its callers the bare `T` — "no method `eq`
        // on `T`" for `f(4) == 5`.
        let func_ty = match &generic_subst {
            Some(_) => self.ctx.apply(&func_ty),
            None => func_ty,
        };
        let func_ty = if let Some(ref pairs) = generic_subst {
            let subst: std::collections::HashMap<&str, Type> = pairs.iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect();
            // ER3a: the callee's `T or E` nodes are disjointness obligations on
            // this call's type args. Read them off before substituting, while
            // the params are still spelled by name.
            let callee_name = match &func.kind {
                ExprKind::Ident(name) => name.clone(),
                _ => String::from("this function"),
            };
            self.note_disjointness_obligations(&callee_name, &func_ty, &subst, span);
            let bounds = self.resolved.resolutions.get(&func.id)
                .and_then(|sym| self.fn_type_param_bounds.get(sym))
                .cloned();
            let func_ty = match bounds {
                Some(b) => self.project_through_bounds(&func_ty, &b, pairs, span),
                None => func_ty,
            };
            // #2876: the inferred return is still open; see
            // `open_generic_return`. Test the return as declared: a written
            // `-> R` becomes a Var only through the substitution, and that
            // one is already the call's own type.
            //
            // Not for a function checked per call: `gradual_reference` gave
            // its instance this call's variables already, and its copy
            // settles the return. Settled, that return can name the
            // caller's own `T`; substituting it again by name read it as the
            // callee's `T` (`second(7, b, 1)` inside `relay_same<T>`).
            let per_call = self.resolved.resolutions.get(&func.id).is_some_and(|s| self.is_gradual(*s));
            let open_ret = match &func_ty {
                _ if per_call => None,
                Type::Fn { ret, .. } => match self.ctx.apply(ret) {
                    v @ Type::Var(_) => Some(v),
                    _ => None,
                },
                _ => None,
            };
            match (Self::substitute_type_params(&func_ty, &subst), open_ret) {
                (Type::Fn { params, .. }, Some(ret)) => {
                    Type::Fn { params, ret: Box::new(self.open_generic_return(ret, &subst, span)) }
                }
                (func_ty, _) => func_ty,
            }
        } else {
            func_ty
        };

        // type.sequence/SEQ36: calling a `Sequence<T>` is calling the function
        // it stands for. Expanding it here is what types the yield closure —
        // `self(|item| { … })` inside an adapter has nothing else to say what
        // `item` is, and the `Type::Fn` arm below is what propagates it.
        // Unifying the two shapes isn't enough on its own: unification happens
        // once the argument already has a type, and this is where it gets one.
        let func_ty = match self.sequence_element(&func_ty) {
            Some(elem) => Self::sequence_fn_shape(elem),
            None => func_ty,
        };

        match func_ty {
            Type::Fn { ref params, ref ret } => {
                if params.is_empty() && !args.is_empty() {
                    for arg in args { self.infer_expr(&arg.expr); }
                    return *ret.clone();
                }

                // `...` in a C declaration: the fixed parameters are checked
                // as usual, and what follows is anything C can be handed.
                let variadic = func.name().is_some_and(|n| self.variadic_externs.contains(n));
                if variadic && args.len() > params.len() {
                    for arg in &args[params.len()..] {
                        let ty = self.infer_expr(&arg.expr);
                        self.note_variadic_arg(ty, arg.expr.span);
                    }
                }
                let args = if variadic && args.len() > params.len() { &args[..params.len()] } else { args };
                if params.len() != args.len() {
                    for arg in args { self.infer_expr(&arg.expr); }
                    self.errors.push(TypeError::ArityMismatch {
                        expected: params.len(),
                        found: args.len(),
                        span,
                    });
                    return Type::Error;
                }

                let value_params = params.clone();
                self.check_value_call_annotations(call_id, func, args, &value_params);

                // Propagate expected param types to arguments
                let ret = *ret.clone();
                for (param, arg) in params.clone().iter().map(|p| &p.ty).zip(args.iter()) {
                    // TR5: record implicit interface coercion for MIR boxing
                    if let Type::InterfaceObject { ref interface_name, decl, ref args } = param {
                        let is_explicit_cast = matches!(
                            &arg.expr.kind,
                            ExprKind::Cast { ty: TypeExpr::Any(_), .. }
                        );
                        if !is_explicit_cast {
                            let arg_ty = self.infer_expr(&arg.expr);
                            if !matches!(arg_ty, Type::InterfaceObject { .. } | Type::Error) {
                                let boxed = super::type_defs::BoxedAs {
                                    interface: self.types.interface_symbol(interface_name, *decl),
                                    decl: *decl,
                                    args: args.clone(),
                                    package: self.boxing_package(arg.expr.span),
                                };
                                self.interface_coercions.insert(arg.expr.id, boxed);
                            }
                        }
                    }
                    let arg_ty = self.infer_expr_expecting(&arg.expr, param);
                    // OPT6: optional parameters widen bare arguments. Bind
                    // position keeps non-optional sums strict (ER11).
                    self.coerce_into(CoercionSite::Argument, arg_ty, param.clone(), Some(arg.expr.id), arg.expr.span);
                }

                // AT6: `func doubled<T: Mul<f64>>(x: T) -> T.Out` answers with
                // a projection whose base only settles once the arguments have
                // been checked. This is that moment — read it off T's
                // conformance now rather than handing the caller `T.Out`.
                self.resolve_assoc_projections(ret)
            }
            // `let n = 5; n(3)`: a number literal's type is still open, but it
            // only ever settles on a number.
            Type::Var(id) if self.literal_number_default(id).is_some() => {
                for arg in args { self.infer_expr(&arg.expr); }
                let ty = self.literal_number_default(id).unwrap_or(Type::Error);
                self.errors.push(TypeError::NotCallable { ty, span: func.span });
                Type::Error
            }
            Type::Var(_) => {
                // The call's own markers are all there is to say how each
                // argument goes in: `mutate x` lends it for writing, anything
                // else lends it to read. A `take` parameter has no marker, so
                // a callee that turns out to take one is a mode mismatch.
                self.check_marked_args_of_opaque_call(args);
                let params: Vec<_> = args
                    .iter()
                    .map(|a| FnParam {
                        mode: match a.mode {
                            // A spread never reaches here: desugar makes it a
                            // struct literal's base or reports it.
                            // Nor does a `comptime for`: it only builds struct literals.
                            rask_ast::expr::ArgMode::Default
                            | rask_ast::expr::ArgMode::Spread
                            | rask_ast::expr::ArgMode::ComptimeFor => ParamMode::Borrow,
                            rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting => {
                                ParamMode::Mutate
                            }
                        },
                        ty: self.infer_expr(&a.expr),
                    })
                    .collect();
                let ret = self.ctx.fresh_var();
                self.ctx.add_constraint(TypeConstraint::Equal(
                    func_ty,
                    Type::Fn {
                        params,
                        ret: Box::new(ret.clone()),
                    },
                    span,
                ));
                ret
            }
            Type::Error => {
                for arg in args { self.infer_expr(&arg.expr); }
                Type::Error
            }
            // A type name in call position. `TaskId(1)` looks like a
            // constructor but only nominal types have one (T7) — for a struct
            // or enum it used to slip through here and blow up much later, in
            // MIR lowering, as "method `next` on receiver of unresolved type".
            Type::Named(type_id) => {
                for arg in args { self.infer_expr(&arg.expr); }
                match self.types.get(type_id) {
                    Some(TypeDef::Struct { name, fields, .. }) => {
                        let (name, fields) = (
                            name.clone(),
                            fields.iter().map(|(f, _)| f.clone()).collect(),
                        );
                        self.errors.push(TypeError::TypeCalledAsFunction {
                            name,
                            kind: "a struct".to_string(),
                            fields,
                            span,
                        });
                        Type::Error
                    }
                    Some(TypeDef::Enum { name, .. }) => {
                        let name = name.clone();
                        self.errors.push(TypeError::TypeCalledAsFunction {
                            name,
                            kind: "an enum".to_string(),
                            fields: Vec::new(),
                            span,
                        });
                        Type::Error
                    }
                    _ => self.ctx.fresh_var(),
                }
            }
            // A value whose type is settled and has no `()`: `let n = 5; n(3)`.
            // A name that hasn't resolved yet, a type parameter or an
            // interface object still might be called, so those wait.
            ref other if Self::has_no_call(&self.ctx.apply(other)) => {
                for arg in args { self.infer_expr(&arg.expr); }
                let ty = self.ctx.apply(other);
                self.errors.push(TypeError::NotCallable { ty, span: func.span });
                Type::Error
            }
            _ => {
                self.check_marked_args_of_opaque_call(args);
                for arg in args { self.infer_expr(&arg.expr); }
                self.ctx.fresh_var()
            }
        }
    }

    /// The type an unsuffixed number literal's var defaults to, when `id` is
    /// one (through any chain of vars) and nothing has settled it yet.
    fn literal_number_default(&self, id: rask_types::TypeVarId) -> Option<Type> {
        let Type::Var(root) = self.ctx.apply(&Type::Var(id)) else { return None };
        if self.ctx.is_integer_literal_var(root) {
            Some(Type::I64)
        } else if self.ctx.is_float_literal_var(root) {
            Some(Type::F64)
        } else {
            None
        }
    }

    /// A type no call can ever apply to, whatever the rest of the program says.
    fn has_no_call(ty: &Type) -> bool {
        matches!(
            ty,
            Type::Unit
                | Type::Bool
                | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                | Type::F32 | Type::F64
                | Type::Char
                | Type::String
                | Type::Bytes
                | Type::Tuple(_)
                | Type::Array { .. }
                | Type::Result { .. }
                | Type::Union(_)
                | Type::RawPtr(_)
                | Type::SimdVector { .. }
                | Type::None
        )
    }

    /// The call as it should read once argument `index` carries `marker`:
    /// `apply(bump, mutate c)`. An argument with no short spelling prints as
    /// `…`, so the fix still shows where the marker goes.
    fn call_with_marker(callee: &str, args: &[CallArg], index: usize, marker: rask_ast::expr::ArgMode) -> String {
        use rask_ast::expr::ArgMode;
        let rendered: Vec<String> = args
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mode = if i == index { marker } else { a.mode };
                let prefix = match mode {
                    ArgMode::Default => "",
                    ArgMode::Mutate => "mutate ",
                    ArgMode::Deleting => "deleting ",
                    ArgMode::Spread => "..",
                    ArgMode::ComptimeFor => "",
                };
                let label = a.name.as_ref().map(|n| format!("{}: ", n)).unwrap_or_default();
                let text = match &a.expr.kind {
                    ExprKind::Int(v, None) => Some(v.to_string()),
                    ExprKind::Bool(b) => Some(b.to_string()),
                    _ => Self::argument_text(&a.expr),
                }
                .unwrap_or_else(|| "…".to_string());
                format!("{}{}{}", label, prefix, text)
            })
            .collect();
        format!("{}({})", callee, rendered.join(", "))
    }

    /// The argument as the reader wrote it, for PM4's message and its fix.
    ///
    /// Only the shapes a `mutate` argument can be — a name or a field path.
    /// Anything else has no place to write the value back to, so it can't reach
    /// a `mutate` parameter in the first place.
    fn argument_text(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            ExprKind::Field { object, field, .. } => {
                Some(format!("{}.{}", Self::argument_text(object)?, field))
            }
            _ => None,
        }
    }

    /// `expect_text(text)` or `expect_text(text, "…")` (std.testing/T21,
    /// T24): a string, then a literal the test runner can rewrite.
    fn check_expect_text_call(&mut self, args: &[rask_ast::expr::CallArg], span: Span) {
        if args.is_empty() || args.len() > 2 {
            self.errors.push(TypeError::ArityMismatch { expected: 2, found: args.len(), span });
        }
        if let Some(text) = args.first() {
            let ty = self.infer_expr(&text.expr);
            if let Err(e) = self.unify(&Type::String, &ty, text.expr.span) {
                self.errors.push(e);
            }
        }
        if let Some(expected) = args.get(1) {
            if !matches!(expected.expr.kind, ExprKind::String(_)) {
                self.errors.push(TypeError::ExpectTextMisuse {
                    why: super::errors::ExpectTextMisuse::NotLiteral,
                    span: expected.expr.span,
                });
            }
            self.infer_expr(&expected.expr);
        }
        for extra in args.iter().skip(2) {
            self.infer_expr(&extra.expr);
        }
    }

    pub(super) fn is_builtin_function(&self, name: &str) -> bool {
        matches!(name, "println" | "print" | "panic" | "todo" | "unreachable"
            | "assert" | "debug" | "format"
            | "skip" | "expect_fail" | "expect_text" | "drop")
    }


    /// Validate that call-site annotations match parameter declarations.
    /// Check that call-site `mutate`/`take` annotations match the declaration.
    ///
    /// This reads the callee's parameter *symbols*, so it does nothing for a
    /// callee that has none. Stdlib stubs used to be exactly that — the resolver
    /// registered them with an empty parameter list — which meant these rules
    /// silently did not apply to any stdlib call. Stubs carry their real
    /// parameters and modes now, so the checks apply there like anywhere else.
    ///
    /// Nothing changed for existing code: the only `public func` stub taking a
    /// mode is `drop(take ptr: Heap)`, and `drop` returns before reaching here.
    /// A stub added later with a `mutate` parameter will start enforcing at its
    /// call sites, which is the intent — noted because it turned on as a side
    /// effect of fixing the parameter list, not as a change written here.
    fn check_call_annotations(&mut self, call_id: NodeId, func: &Expr, args: &[CallArg], _span: Span) {
        use rask_resolve::SymbolKind;

        // Get the function's symbol ID
        let sym_id = if let Some(_) = func.name() {
            self.resolved.resolutions.get(&func.id).copied()
        } else {
            None
        };

        let Some(sym_id) = sym_id else { return };
        let Some(sym) = self.resolved.symbols.get(sym_id) else { return };

        // Get parameter symbols
        let param_ids = match &sym.kind {
            SymbolKind::Function { params, .. } => params.clone(),
            _ => return,
        };

        let callee_name = match &func.kind {
            ExprKind::Ident(n) => n.clone(),
            _ => sym.name.clone(),
        };

        self.call_modes.entry(call_id).or_insert_with(|| super::CallModes {
            takes_self: false,
            params: param_ids
                .iter()
                .map(|&id| match self.resolved.symbols.get(id).map(|p| &p.kind) {
                    Some(SymbolKind::Parameter { is_take: true, .. }) => ParamMode::Take,
                    Some(SymbolKind::Parameter { is_mutate: true, .. }) => ParamMode::Mutate,
                    _ => ParamMode::Borrow,
                })
                .collect(),
        });
        let params: Vec<Option<CallParam>> = param_ids
            .iter()
            .map(|&id| {
                let p = self.resolved.symbols.get(id)?;
                let SymbolKind::Parameter { is_take, is_mutate, is_deleting } = p.kind else {
                    return None;
                };
                Some(CallParam {
                    name: p.name.clone(),
                    is_take,
                    is_mutate,
                    is_deleting,
                    is_link: p
                        .ty
                        .as_ref()
                        .is_some_and(|t| t.name().as_deref() == Some("Link") && !t.args().is_empty()),
                })
            })
            .collect();
        self.check_arg_markers(&callee_name, args, &params);
    }

    /// The same checks for a call through a function value, read off the
    /// value's type: its modes are the callee's modes (type.functions/FT1).
    /// A function type has no parameter names, so a message names the
    /// parameter by its type.
    fn check_value_call_annotations(&mut self, call_id: NodeId, func: &Expr, args: &[CallArg], params: &[FnParam]) {
        use rask_resolve::SymbolKind;
        if func.name().is_some() {
            let sym = self.resolved.resolutions.get(&func.id).and_then(|&id| self.resolved.symbols.get(id));
            // A declared function was checked by name, with its parameter
            // names in the messages; a constructor has no modes to check.
            if !matches!(sym.map(|s| &s.kind), Some(SymbolKind::Variable { .. } | SymbolKind::Constant { .. } | SymbolKind::Parameter { .. })) {
                return;
            }
        }
        self.call_modes.entry(call_id).or_insert_with(|| super::CallModes {
            takes_self: false,
            params: params.iter().map(|p| p.mode).collect(),
        });
        let callee_name = Self::argument_text(func).unwrap_or_else(|| "this function".to_string());
        let params: Vec<Option<CallParam>> = params
            .iter()
            .map(|p| {
                Some(CallParam {
                    name: self.types.display_type_names(&p.ty).to_string(),
                    is_take: p.mode == ParamMode::Take,
                    is_mutate: p.mode == ParamMode::Mutate,
                    is_deleting: false,
                    is_link: false,
                })
            })
            .collect();
        self.check_arg_markers(&callee_name, args, &params);
    }

    /// What a write through `arg` would land in, read in the caller's scope:
    /// the binding at its root, and the field and index steps on the way.
    fn mutate_target_of(&self, arg: &Expr) -> Option<super::PendingMutation> {
        let root = Self::root_ident_name(arg)?;
        if !matches!(arg.kind, ExprKind::Ident(_)) && Self::place_object(arg).is_none() {
            return None;
        }
        let kind = self.lookup_binding_kind(&root)?;
        let steps = Self::place_steps(arg);
        Some(super::PendingMutation {
            ty: self.lookup_local(&root).unwrap_or(Type::Error),
            root,
            kind,
            span: arg.span,
            steps,
            call: None,
        })
    }

    /// A method call's arguments against the method it resolved to: the
    /// same marker and writable-place checks a free function's call gets.
    /// Only a call that resolved to a declared method has parameters to read;
    /// one that didn't has its own diagnostic.
    pub(super) fn validate_method_arg_markers(&mut self) {
        let pending = std::mem::take(&mut self.pending_method_args);
        for call in pending {
            let Some(declared) = self.method_call_params.get(&call.call).cloned() else { continue };
            // A labelled or defaulted call placed its arguments: parameter
            // `j` came from written argument `i`.
            let mut params: Vec<Option<CallParam>> = vec![None; call.args.len()];
            match self.arg_places.get(&call.call) {
                Some(placed) => {
                    for (j, place) in placed.iter().enumerate() {
                        if let (super::arg_labels::Placement::Written(i), Some(p)) = (place, declared.get(j)) {
                            if let Some(slot) = params.get_mut(*i) {
                                *slot = Some(p.clone());
                            }
                        }
                    }
                }
                None => {
                    for (slot, p) in params.iter_mut().zip(declared.iter()) {
                        *slot = Some(p.clone());
                    }
                }
            }
            for (target, param) in call.targets.iter().zip(params.iter()) {
                let (Some(target), Some(param)) = (target, param) else { continue };
                if !param.is_mutate || param.is_take {
                    continue;
                }
                // A link argument is exempt from the `let` half, as for a
                // free function (see `check_arg_markers`).
                if param.is_link && matches!(target.kind, super::BindingKind::Let) {
                    continue;
                }
                self.pending_mutations.push(target.clone());
            }
            self.check_arg_modes(&call.callee, &call.args, &params);
            // The receiver is borrowed for the call like a parameter (B3), so
            // it meets the arguments in the overlap check: `b.peek(mutate
            // b.data[..])` lent `b` to read while the call wrote its field.
            // `b.absorb(b)` on a `mutate self` method handed the body a
            // writable `self` and a read of the same value. A Copy receiver
            // passed as an argument is a copy there, so the two can't alias;
            // that covers every operator on a number (`x + x`).
            let recv_mode = self.method_self_params.get(&call.call).cloned();
            let recv_copy = call
                .receiver
                .name()
                .and_then(|n| call.roots.get(n))
                .map(|t| self.resolve_named(&self.ctx.apply(t)))
                .is_some_and(|t| matches!(t, Type::Var(_)) || self.types.is_copy_in_scope(&t));
            if let (Some(mode @ (rask_types::SelfParam::Value | rask_types::SelfParam::Mutate)), false) = (recv_mode, recv_copy) {
                let mut args = vec![CallArg {
                    name: None,
                    name_span: call.receiver.span,
                    mode: rask_ast::expr::ArgMode::Default,
                    expr: call.receiver.clone(),
                }];
                args.extend(call.args.iter().cloned());
                let mut with_recv = vec![Some(CallParam {
                    name: "self".to_string(),
                    is_take: false,
                    is_mutate: mode == rask_types::SelfParam::Mutate,
                    is_deleting: false,
                    is_link: call.receiver.name().is_some_and(|n| self.link_node(&call.roots, n).is_some()),
                })];
                with_recv.extend(params);
                self.check_overlapping_argument_borrows(&call.callee, &args, &with_recv, &call.roots);
            } else {
                self.check_overlapping_argument_borrows(&call.callee, &call.args, &params, &call.roots);
            }
        }
    }

    /// What a name handed to a `mutate` parameter must be: a place the caller
    /// may write. A `let`, a `with` read binding, a read-only parameter and a
    /// name an `as` binding copied out are all refused, whatever the callee is.
    ///
    /// A part of a name (`entry.1`, `v[0]`) is the same question one step
    /// down: the write lands in the name's storage. Judged after solving, like
    /// a field assignment, because whether a link or a pointer sits on the way
    /// depends on types that aren't settled yet.
    fn check_mutate_target(&mut self, arg: &Expr, arg_is_link: bool) {
        // A cut writes the elements of what it was cut from, so `mutate v[1..]`
        // asks the same of `v` (AR6).
        let mut arg = arg;
        while let ExprKind::MethodCall { object, method, .. } = &arg.kind {
            if method != rask_ast::operators::SLICE_METHOD || !self.operator_calls.contains(&arg.id) {
                break;
            }
            arg = object;
        }
        // The argument itself is a step: `mutate r` with `mut r = v[..]`, or
        // `mutate s.view`, writes through a read-only `[T]` (AR6).
        let leaf_and_steps = |arg: &Expr| {
            let mut steps = vec![arg.id];
            steps.extend(Self::place_steps(arg));
            steps
        };
        if Self::place_object(arg).is_some() {
            let Some(root) = Self::root_ident_name(arg) else { return };
            let Some(kind) = self.lookup_binding_kind(&root) else { return };
            let steps = leaf_and_steps(arg);
            self.pending_mutations.push(super::PendingMutation {
                root: root.clone(),
                ty: self.lookup_local(&root).unwrap_or(Type::Error),
                kind,
                span: arg.span,
                steps,
                call: None,
            });
            return;
        }
        let ExprKind::Ident(arg_name) = &arg.kind else { return };
        match self.lookup_binding_kind(arg_name) {
            Some(super::BindingKind::Mut) => {
                self.pending_mutations.push(super::PendingMutation {
                    root: arg_name.clone(),
                    ty: self.lookup_local(arg_name).unwrap_or(Type::Error),
                    kind: super::BindingKind::Mut,
                    span: arg.span,
                    steps: leaf_and_steps(arg),
                    call: None,
                });
            }
            Some(super::BindingKind::Let) if !arg_is_link => {
                self.errors.push(TypeError::MutateConst { name: arg_name.clone(), span: arg.span });
            }
            Some(super::BindingKind::WithRead) => {
                self.errors.push(TypeError::MutateWithBinding { name: arg_name.clone(), span: arg.span });
            }
            Some(super::BindingKind::Param) => {
                let declared = self.lookup_local(arg_name).unwrap_or(Type::Error);
                self.refuse_param_write(arg_name.clone(), arg.span, &declared);
            }
            Some(super::BindingKind::Bound(from)) => {
                self.errors.push(TypeError::MutateBoundName { name: arg_name.clone(), from, span: arg.span });
            }
            // PS2: a bare module const is one value every task reaches.
            Some(super::BindingKind::ModuleConst) => {
                let ty = self.resolve_named(&self.ctx.apply(&self.lookup_local(arg_name).unwrap_or(Type::Error)));
                if !matches!(ty, Type::Var(_) | Type::Error) && !self.is_sync_box(&ty) {
                    let ty = self.render_type(&ty);
                    self.errors.push(TypeError::MutatePackageState { name: arg_name.clone(), ty, span: arg.span });
                }
            }
            _ => {}
        }
    }

    /// A call through a value whose type says nothing about its modes (a
    /// type parameter, or a variable the solver hasn't placed): the markers
    /// are all there is to read, and a `mutate` argument is a write the callee
    /// may perform. It has to be a place the caller can write, the same as for
    /// a callee the checker can see (mem.parameters/PM1, PM4).
    fn check_marked_args_of_opaque_call(&mut self, args: &[CallArg]) {
        for arg in args {
            if matches!(arg.mode, rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting) {
                self.check_mutate_target(&arg.expr, false);
            }
        }
    }

    /// `params` has `None` for a parameter whose symbol didn't resolve:
    /// nothing to check that argument against.
    fn check_arg_markers(&mut self, callee_name: &str, args: &[CallArg], params: &[Option<CallParam>]) {
        // Deep const: passing a const binding to a `mutate` parameter is
        // rejected. `take` (ownership transfer) is still allowed — moving
        // a value is not mutation.
        //
        // A link argument is exempt from the *`let`* half of this, and only
        // that half. `mutate n: Link<T>` writes the node the link points at;
        // the link itself is a pointer that stays exactly as it was, so
        // demanding `mut` on a `let` binding asks permission to change the one
        // thing that isn't changing — and that demand is what would drag `mut`
        // into a link's type position, which the box family doesn't do.
        //
        // A read-only *parameter* is a different question and stays rejected:
        // there the caller never granted write access, so passing it on as
        // `mutate` would launder a view into a writer in one hop. That's the
        // guarantee that makes `n: Link<T>` a usable read-only view.
        for (arg, param) in args.iter().zip(params.iter()) {
            let Some(param) = param else { continue };
            if param.is_mutate && !param.is_take {
                self.check_mutate_target(&arg.expr, param.is_link);
            }
        }
        self.check_arg_modes(callee_name, args, params);
        let roots = self.root_types(args.iter().map(|a| &a.expr));
        self.check_overlapping_argument_borrows(callee_name, args, params, &roots);
    }

    /// Each argument's marker against its parameter's mode. Whether a `mutate` argument names a
    /// place the caller may write is asked separately: a free function asks
    /// it in the caller's scope, a method after it resolves.
    fn check_arg_modes(&mut self, callee_name: &str, args: &[CallArg], params: &[Option<CallParam>]) {
        use rask_ast::expr::ArgMode;
        let callee_name = callee_name.to_string();

        for (i, (arg, param)) in args.iter().zip(params.iter()).enumerate() {
            let Some(param) = param else { continue };
            let CallParam { is_take, is_mutate, is_deleting, .. } = *param;
            let param_name = &param.name;

            match (&arg.mode, is_take, is_mutate) {
                // PM4: an argument going into a `mutate` parameter is written
                // `mutate arg`. The checker backstops a misread *move* — using
                // a value after it's moved is an error — but nothing backstops
                // a misread *mutation*: both readings are legal code, so the
                // one the compiler can't catch is the one that gets marked.
                //
                // A `take` argument carries no marker (PM4), because a
                // wrong reading there does get caught.
                (ArgMode::Default, false, true) => {
                    let arg_text = Self::argument_text(&arg.expr)
                        .unwrap_or_else(|| param_name.clone());
                    self.errors.push(TypeError::MissingMutateMarker {
                        callee: callee_name.clone(),
                        arg: arg_text,
                        param_name: param_name.clone(),
                        call: Self::call_with_marker(&callee_name, args, i, ArgMode::Mutate),
                        span: arg.expr.span,
                    });
                }
                (ArgMode::Default, true, _) => {}
                // Correct annotations are fine
                (ArgMode::Mutate, _, true) if !is_deleting => {}
                (ArgMode::Deleting, _, _) if is_deleting => {}
                // PM5: the marker follows the signature. A `deleting` parameter is
                // a `mutate` parameter that may also delete nodes the caller
                // never named, so the call site says the more specific word —
                // otherwise two different contracts print identically.
                (ArgMode::Mutate, _, _) if is_deleting => {
                    let arg_text = Self::argument_text(&arg.expr)
                        .unwrap_or_else(|| param_name.clone());
                    self.errors.push(TypeError::MissingDeletingMarker {
                        callee: callee_name.clone(),
                        arg: arg_text,
                        param_name: param_name.clone(),
                        call: Self::call_with_marker(&callee_name, args, i, ArgMode::Deleting),
                        span: arg.expr.span,
                    });
                }
                (ArgMode::Deleting, _, _) => {
                    self.errors.push(TypeError::UnexpectedAnnotation {
                        annotation: "deleting".to_string(),
                        param_name: param_name.clone(),
                        param_index: i,
                        span: arg.expr.span,
                    });
                }
                // Wrong annotation type: `mutate` where `take` expected
                (ArgMode::Mutate, true, false) => {
                    self.errors.push(TypeError::UnexpectedAnnotation {
                        annotation: "mutate".to_string(),
                        param_name: param_name.clone(),
                        param_index: i,
                        span: arg.expr.span,
                    });
                }
                // Unexpected `mutate` annotation on borrow param
                (ArgMode::Mutate, _, false) => {
                    self.errors.push(TypeError::UnexpectedAnnotation {
                        annotation: "mutate".to_string(),
                        param_name: param_name.clone(),
                        param_index: i,
                        span: arg.expr.span,
                    });
                }
                // All other cases are valid
                _ => {}
            }
        }
    }

    /// F1-F3: two arguments of one call that reach the same storage, where at
    /// least one of them writes.
    ///
    /// Borrows are tracked per field, so `f(mutate p.health, p.score)` is fine —
    /// the two paths never meet (F2). What isn't fine is a path that contains
    /// another: `f(mutate p.health, p)` hands the callee a write to one field
    /// and a read of the whole struct at the same time, so `b.score` and `a` are
    /// two names for overlapping memory and the callee has no way to tell (F3).
    fn check_overlapping_argument_borrows(
        &mut self,
        callee: &str,
        args: &[CallArg],
        params: &[Option<CallParam>],
        roots: &std::collections::HashMap<String, Type>,
    ) {
        // (path, writes, span) for every argument that names a place.
        // (path, writes, opaque, span); `opaque` when the parameter's declared
        // type isn't a link, so a link handed to it can't be read through.
        let mut places: Vec<(Vec<String>, bool, bool, Span)> = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            let Some(path) = Self::access_path(&arg.expr) else { continue };
            let param = params.get(i).and_then(Option::as_ref);
            let writes = matches!(
                arg.mode,
                rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting
            ) || param.is_some_and(|p| p.is_mutate || p.is_deleting);
            places.push((path, writes, param.is_some_and(|p| !p.is_link), arg.expr.span));
        }

        for (i, (path, writes, opaque, span)) in places.iter().enumerate() {
            for (other, other_writes, other_opaque, _) in places.iter().skip(i + 1) {
                if !writes && !other_writes {
                    continue; // two reads never conflict
                }
                // A cut keeps its address and length from the call's entry,
                // so a second name for its storage frees what it reads. There
                // two index steps meet unless both are constants
                // (mem.aliasing/AL1), and so do two links of one node type.
                // Two whole cuts are left to the bounds check at the call
                // (type.arrays/AR8).
                let cut = path.iter().chain(other).any(|s| is_cut(s));
                if cut {
                    // Every link of one node type may name the same node:
                    // after `let b = a`, `a.v` and `b.v` are one field.
                    let loose = |p: &Vec<String>| {
                        let mut p = p.clone();
                        if let Some(node) = self.link_node(roots, &p[0]) {
                            p[0] = format!("@{node}");
                        }
                        p
                    };
                    if !cut_paths_overlap(&loose(path), &loose(other)) || (path.last().is_some_and(|s| is_cut(s)) && other.last().is_some_and(|s| is_cut(s))) {
                        continue;
                    }
                } else if !paths_overlap(path, other) {
                    continue;
                } else if self.link_node(roots, &path[0]).is_some()
                    && ((path.len() == 1 && other.len() > 1 && *opaque) || (other.len() == 1 && path.len() > 1 && *other_opaque))
                {
                    // `a.kids.push(a)` stores the link `a` while writing a
                    // field of its node: `push` takes a `T` and can't read
                    // through it. A parameter declared `Link<Node>` can, and
                    // `refill(mutate a.names, a)` would read the vector it
                    // writes.
                    continue;
                }
                let (write_path, read_path) = if *writes {
                    (path, other)
                } else {
                    (other, path)
                };
                self.errors.push(TypeError::OverlappingArgumentBorrow {
                    callee: callee.to_string(),
                    written: path_text(write_path),
                    other: path_text(read_path),
                    span: *span,
                });
                return; // one report per call is enough to act on
            }
        }
    }

    /// The node type a local of type `Link<T>` points at, for comparing.
    fn link_node(&self, roots: &std::collections::HashMap<String, Type>, name: &str) -> Option<String> {
        let ty = self.resolve_named(&self.ctx.apply(roots.get(name)?));
        Some(self.link_node_type(&ty)?.to_string())
    }

    /// The type of each local these expressions are rooted in.
    fn root_types<'e>(&self, exprs: impl Iterator<Item = &'e Expr>) -> std::collections::HashMap<String, Type> {
        exprs
            .filter_map(|e| Self::access_path(e).and_then(|p| p.into_iter().next()).or_else(|| Self::root_ident_name(e)))
            .filter_map(|n| Some((n.clone(), self.lookup_local(&n)?)))
            .collect()
    }

    /// The place an expression names, as a root plus field chain: `p.pos.x` is
    /// `["p", "pos", "x"]`. `None` for anything that isn't a place — a literal,
    /// a call, an index (the subscript decides which element at run time, so two
    /// index expressions can't be told apart here).
    pub(super) fn access_path(expr: &Expr) -> Option<Vec<String>> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(vec![name.clone()]),
            ExprKind::Field { object, field, .. } => {
                let mut path = Self::access_path(object)?;
                path.push(field.clone());
                Some(path)
            }
            // An index the source pins down: a literal, or one variable read
            // twice in the same call, is the same element both times.
            // `both(mutate v[0], mutate v[0])` handed the callee two writable
            // names for one element. A computed index stays unknown.
            ExprKind::Index { object, index } => {
                let step = match &index.kind {
                    ExprKind::Int(n, _) => format!("[{n}]"),
                    ExprKind::Ident(name) => format!("[{name}]"),
                    _ => return None,
                };
                let mut path = Self::access_path(object)?;
                path.push(step);
                Some(path)
            }
            // A cut is part of what it was cut from: `two(mutate v, mutate
            // v[1..])` let the callee grow `v` and then write through the
            // freed run. Two cuts of one place are left to the overlap check
            // at the call (type.arrays/AR8), which knows the bounds.
            ExprKind::MethodCall { object, method, args, .. }
                if method == rask_ast::operators::SLICE_METHOD && args.len() == 3 =>
            {
                let mut path = Self::access_path(object)?;
                path.push(cut_step(&args[0].expr, &args[1].expr, &args[2].expr));
                Some(path)
            }
            _ => None,
        }
    }

    /// True when a variable of this name is in scope and holds an ordinary
    /// value. `import os` also defines a local — a `__module_os` marker that
    /// carries field access like `os.Command` — and that one is the namespace,
    /// not a shadow of it.
    pub(super) fn local_shadows_namespace(&self, name: &str) -> bool {
        match self.lookup_local(name) {
            Some(Type::UnresolvedNamed(n)) => !n.starts_with("__module_"),
            Some(_) => true,
            None => false,
        }
    }

    /// `async.join_all(…)` — a call through a stdlib module to a function the
    /// module doesn't have, or doesn't make public. `Some(Type::Error)` once
    /// reported, `None` when the receiver isn't a module or the call is fine.
    ///
    /// A free function the module exports never gets here: the resolver points
    /// the call at it and `call_module_functions_bare` makes it a plain call. So
    /// what's left is a member of the module's namespace struct (`time.sleep`,
    /// `fs.read_text`), or nothing. A module with no namespace struct (`async`)
    /// fell through to a method lookup on its `__module_` placeholder, which the
    /// solver drops unreported, so the only symptom was "couldn't work out the
    /// type of `y`" — or nothing, and a crash in MIR lowering (#1404).
    fn check_unknown_module_function(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: Span,
    ) -> Option<Type> {
        let name = object.name()?;
        if self.local_shadows_namespace(name) {
            return None;
        }
        let &sym = self.resolved.resolutions.get(&object.id)?;
        let SymbolKind::BuiltinModule { module } = &self.resolved.symbols.get(sym)?.kind else {
            return None;
        };
        let module = module.name();
        // `env`, `core`, `cfg`: no `.rk` file, so the checker answers them by
        // name and there is no declaration list to check against.
        if rask_stdlib::modules::is_compiler_module(module) {
            return None;
        }
        let reg = rask_stdlib::StubRegistry::load();
        // The stdlib's own bodies see the whole module. A program sees what it
        // declares `public`: the stdlib is a package of its own, and a member
        // without the word is the module's (struct.modules/V1, V2). `json.parse`
        // is the body behind `json.decode<JsonValue>` and was callable anyway,
        // so the suite came to depend on it (#1410).
        let in_stdlib = self.types.stdlib_mode;
        match reg.lookup_method(module, method) {
            Some(m) if m.is_pub || in_stdlib => return None,
            Some(_) => {
                let public: Vec<String> = reg
                    .methods(module)
                    .iter()
                    .filter(|m| m.is_pub && !m.unimplemented)
                    .map(|m| m.name.clone())
                    .collect();
                for a in args {
                    self.infer_expr(&a.expr);
                }
                self.errors.push(TypeError::PrivateModuleFunction {
                    module: module.to_string(),
                    function: method.to_string(),
                    public,
                    span,
                });
                return Some(Type::Error);
            }
            None => {}
        }
        let exports = rask_stdlib::modules::exports(module);
        let owner = exports
            .types
            .iter()
            .chain(exports.enums.iter().map(|(n, _)| n))
            .find_map(|ty| {
                reg.lookup_method(ty, method)
                    .filter(|m| m.is_pub)
                    .map(|m| (ty.clone(), m.takes_self))
            });
        let mut available: Vec<String> = reg
            .methods(module)
            .iter()
            .filter(|m| (m.is_pub || in_stdlib) && !m.unimplemented)
            .map(|m| m.name.clone())
            .chain(exports.functions.iter().cloned())
            .collect();
        available.sort();
        available.dedup();
        for a in args {
            self.infer_expr(&a.expr);
        }
        self.errors.push(TypeError::NoSuchModuleFunction {
            module: module.to_string(),
            function: method.to_string(),
            owner,
            available,
            span,
        });
        Some(Type::Error)
    }

    /// A call into a dependency — `libpkg.make()`.
    ///
    /// The resolver already points the call node at the exported declaration's
    /// symbol; this reads it. `None` when the receiver isn't a package, so the
    /// caller falls through to the ordinary method-call path.
    fn check_package_call(
        &mut self,
        call_id: NodeId,
        object: &Expr,
        args: &[CallArg],
        span: Span,
    ) -> Option<Type> {
        let Some(ns) = object.name() else { return None };
        if self.local_shadows_namespace(ns) {
            return None;
        }
        let &ns_sym = self.resolved.resolutions.get(&object.id)?;
        if !matches!(
            self.resolved.symbols.get(ns_sym).map(|s| &s.kind),
            Some(SymbolKind::ExternalPackage { .. })
        ) {
            return None;
        }
        let &fn_sym = self.resolved.resolutions.get(&call_id)?;
        let Type::Fn { params, ret } = self.get_symbol_type(fn_sym) else {
            return None;
        };
        // The export carries the declaration's parameters, so its labels are
        // checked like a local call's.
        if let Some(names) = self.function_param_names(fn_sym) {
            self.note_param_names(call_id, names);
        }

        if args.len() != params.len() {
            for a in args {
                self.infer_expr(&a.expr);
            }
            self.errors.push(TypeError::ArityMismatch {
                expected: params.len(),
                found: args.len(),
                span,
            });
            return Some(*ret);
        }
        for (arg, want) in args.iter().zip(params.iter().map(|p| &p.ty)) {
            let got = self.infer_expr_expecting(&arg.expr, want);
            self.coerce_into(
                rask_ast::coercion::CoercionSite::Argument,
                got,
                want.clone(),
                Some(arg.expr.id),
                arg.expr.span,
            );
        }
        Some(*ret)
    }

    /// A bare name out of a C header, read as the namespace's type when there
    /// is one. `Rect` in `int area(Rect r)` is `c.Rect`.
    fn qualify_c_type(&self, ns: &str, ty: &Type) -> Type {
        match self.c_struct_name(ns, ty) {
            Some(name) => match self.types.get_type_id(&name) {
                Some(id) => Type::Named(id),
                None => ty.clone(),
            },
            None => ty.clone(),
        }
    }

    /// The qualified name of a header type, when the bare one names a struct
    /// the namespace registered.
    fn c_struct_name(&self, ns: &str, ty: &Type) -> Option<String> {
        let Type::UnresolvedNamed(name) = ty else { return None };
        let qualified = format!("{}.{}", ns, name);
        self.types.get_type_id(&qualified).map(|_| qualified)
    }

    /// M6: `h.run(5)` where `run` is a field holding a function.
    ///
    /// A field is not a method, so this is an error — but "no method `run`
    /// found" is the wrong sentence, because the name is right there. Say what
    /// is actually true and name the two ways to call it.
    ///
    /// Answers `None` when the receiver isn't a struct with a callable field of
    /// that name, so the ordinary method resolver carries on and reports what
    /// it always has.
    fn check_callable_field(
        &mut self,
        recv: &Type,
        name: &str,
        span: Span,
    ) -> Option<Type> {
        let (type_id, type_args) = match recv {
            Type::Named(id) => (*id, Vec::new()),
            Type::Generic { base, args } => (*base, args.clone()),
            _ => return None,
        };
        let Some(TypeDef::Struct {
            name: struct_name,
            type_params,
            fields,
            methods,
            ..
        }) = self.types.get(type_id)
        else {
            return None;
        };
        // A method of this name wins outright — and M7 means there isn't one.
        // Kept as a guard so a stdlib type that grows a same-named field later
        // can't silently reroute its own calls.
        if methods.iter().any(|m| m.name == name) {
            return None;
        }
        let field_ty = fields.iter().find(|(f, _)| f == name).map(|(_, t)| t.clone())?;
        let struct_name = struct_name.clone();
        let subst: std::collections::HashMap<&str, Type> = type_params
            .iter()
            .map(|p| p.as_str())
            .zip(type_args.iter().filter_map(|a| match a {
                GenericArg::Type(t) => Some((**t).clone()),
            }))
            .collect();
        let field_ty = Self::substitute_type_params(&field_ty, &subst);
        // Only a function-typed field reads as an attempted call. Anything else
        // stays the method resolver's problem, reported the way it always has
        // been — `h.name(5)` on a `string` field is a plain unknown method.
        let Type::Fn { ret, .. } = self.resolve_named(&field_ty) else {
            return None;
        };
        let ret = *ret;

        let inside = self.inside_type();
        if let Some(e) = self.field_not_visible(type_id, name, inside, span) {
            self.errors.push(e);
            return Some(Type::Error);
        }

        self.errors.push(TypeError::CallableFieldNotAMethod {
            ty: struct_name,
            field: name.to_string(),
            span,
        });
        // The field's own result type, so one rejected call doesn't cascade
        // into "couldn't work out the type of" on every line downstream.
        return Some(ret);
    }

    /// The part of `check_method_call` for a receiver that is a name rather
    /// than a value: a package, a primitive or stdlib type, a type parameter,
    /// an interface, an enum variant (`Vec.new()`, `Shape.Circle(1)`). `None`
    /// means the receiver is a value and the caller goes on to check it.
    ///
    /// Its own function so that the frame a method chain pays at every level
    /// holds only what a value receiver needs (#2090).
    #[inline(never)]
    fn check_method_call_on_a_name(
        &mut self,
        call_id: NodeId,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        type_args: Option<&[TypeExpr]>,
        via_alias: Option<&AliasReceiver>,
        span: Span,
    ) -> Option<Type> {
        // What was written after the method, kept apart from the receiver's
        // arguments the branches below call `type_args`.
        let after = type_args;
        // AN8: a `get<A>()` that reaches here wasn't field-projected — the
        // projection is handled in `check_field_access` and never recurses into
        // the receiver. So this is a bare read: a binding, an argument, a
        // returned value. There is no annotation value to be any of those.
        if method == "get" {
            if let Some(ty) = type_args.and_then(|ta| ta.first()) {
                if self.types.annotation_at(ty, span).is_some() {
                    let name = ty.to_string();
                    self.errors.push(TypeError::BadAnnotation {
                        name: name.to_string(),
                        problem: "an annotation read has to name a field".to_string(),
                        fix: format!("read one field: `.get<{}>().<field>`", name),
                        why: "there is no annotation value to hold — `get` splices the field's constant, so a read that names no field has no result [type.annotations/AN6, AN8]",
                        span,
                    });
                    return Some(Type::Error);
                }
            }
        }

        // `libpkg.make()` — a call into a dependency. It had no path at all: the call fell through to
        // the ordinary method resolver, which asked what methods
        // `__module_libpkg` has, found none, and left a fresh variable behind.
        // One variable per *module local*, so two calls on the same package
        // that answer different types fought over it — `libpkg.twice(21)` then
        // `libpkg.make()` reported "couldn't work out the type of `d`", and
        // annotating `d` moved the complaint to `t` (#1112).
        if let Some(ret) = self.check_package_call(call_id, object, args, span) {
            return Some(ret);
        }

        if let Some(ret) = self.check_unknown_module_function(object, method, args, span) {
            return Some(ret);
        }

        // Primitive type namespace: `char.from_u32(n)`. The name is a type
        // here, not a variable — route to the primitive's method resolver.
        //
        // Only `char` used to be recognized, so `i64.pow(10, n)` — which isn't
        // an API; `pow` is a method on an f64 *value* (std.math/N1) — got a
        // fresh variable for the receiver, another for the result, and no
        // complaint. It failed much later, in MIR, as "unresolved variable
        // `i64`", and only if that line was reached (#1026). raido's lexer has
        // been carrying one of these.
        if let Some(name) = object.name() {
            if let Some(prim) = Self::primitive_type_named(name) {
                if self.lookup_local(name).is_none() {
                    let arg_types: Vec<_> =
                        args.iter().map(|a| self.infer_expr(&a.expr)).collect();
                    let ret_ty = self.ctx.fresh_var();
                    self.ctx.add_constraint(TypeConstraint::HasMethod {
                        ty: prim,
                        method: method.to_string(),
                        args: arg_types,
                        ret: ret_ty.clone(),
                        span,
                        call_node: Some(call_id),
                    });
                    return Some(ret_ty);
                }
            }
        }

        // GF7: `T.zero()` calls a function `T`'s bounds require on the type
        // parameter itself. Resolved like a method on a `T` value: through the
        // bounds here, and per instance once `T` is known.
        if let ExprKind::Ident(name) = &object.kind {
            // A `comptime N: usize` is a number, so `N.to_string()` and the
            // `N + 1` that desugars to `N.add(1)` call the value's methods.
            if self.lookup_local(name).is_none()
                && self.types.is_type_param_in_scope(name)
                && !self.is_length_param(name)
            {
                self.type_param_static_calls.insert(call_id);
                let arg_types: Vec<_> = args.iter().map(|a| self.infer_expr(&a.expr)).collect();
                let ret_ty = self.ctx.fresh_var();
                self.ctx.add_constraint(TypeConstraint::HasMethod {
                    ty: Type::UnresolvedNamed(name.clone()),
                    method: method.to_string(),
                    args: arg_types,
                    ret: ret_ty.clone(),
                    span,
                    call_node: Some(call_id),
                });
                return Some(ret_ty);
            }
        }

        // MN1: `Labeled.label(d)` names the interface where a value belongs.
        // Without this it type-checked as a static call and died in lowering.
        if let Some(spelled) = object.name() {
            if self.lookup_local(spelled).is_none() {
                if let Some(id) = self.types.get_type_id(spelled) {
                    if matches!(self.types.get(id), Some(TypeDef::Interface { .. })) {
                        self.errors.push(TypeError::StaticCallOnInterface {
                            interface_name: spelled.to_string(),
                            method: method.to_string(),
                            span: object.span,
                        });
                        return Some(Type::Error);
                    }
                }
            }
        }
        // Type-level namespaces: Vec.new(), Map.new(), Rng.new(), Pool.new()
        // These are type names, not variables — skip ESAD borrow check and
        // emit UnresolvedNamed directly instead of calling infer_expr
        // (which would return Type::Error for unregistered type names).
        // Also handles generic forms like Vec<Route>.from().
        if let Some(spelled) = object.name() {
            let type_args = via_alias.map_or(object.written_type_args(), |a| a.args.as_slice());
            // IM3: a transparent alias names the same type, so a namespace call
            // through one is a call on the target. The gate below asks the stub
            // registry by spelling, and `import time.Duration as Span` puts
            // `Span` in scope under a name that isn't in there — so the branch
            // was skipped, the receiver went through `infer_expr`, and `let d =
            // Span.from_millis(1)` came back "couldn't work out the type of `d`"
            // (#923).
            let aliased = via_alias.map(|a| a.base.as_str());
            // `import fs as files` makes `files.exists(p)` the call `fs.exists(p)`,
            // on the module's namespace struct either way.
            let module = self.module_named_by(object);
            let base_name = aliased.or(module).unwrap_or(spelled);
            // A real local of the same name wins. The stub registry holds the
            // module namespaces (`fs`, `io`, `os`, `time`, `http`, …) as types,
            // so `let fs = Vec.new()` used to land here and answer "no method
            // `len` found for type `fs`".
            let shadowed = type_args.is_empty() && self.local_shadows_namespace(spelled);
            // A program type of a stdlib type's name is the program's: the
            // stub registry answers by spelling, so `Wide<4>.Full(…)` on a
            // program `enum Wide<comptime N>` was checked as a call on the
            // stdlib's `Wide<T>` and its payload never seen (#2650), and
            // `Rack.new<Pair>()` on a program `struct Rack<T>` built the
            // stdlib's rack and read its fields at the wrong offsets (#2872).
            let program_type = aliased.is_none() && module.is_none() && self.types.program_declares(spelled);
            if !shadowed
                && !program_type
                // `Heap` is in this list rather than in the stub registry
                // because it has no `extend Heap` block to be in: allocation is
                // the `Heap(expr)` operator and reading is `*ptr`, so it
                // declares no methods (mem.heap/HP3). Being *absent* is not the
                // same answer as having none — the branch was skipped, the
                // receiver went through `infer_expr`, and `Heap.new(1)`
                // reported "couldn't work out the type of `x`". With an
                // annotation it type-checked clean and died in codegen as
                // "Function not found: Heap_new". Every sibling — `Link`,
                // `Shared`, `Mutex` — says "no method `new` found for type";
                // `Heap` was the one stdlib name that didn't.
                && (Self::resolved_by_name(base_name)
                    || rask_stdlib::StubRegistry::load().get_type(base_name).is_some())
            {
                let base_name = base_name.to_string();
                let declared = via_alias.and_then(|a| a.declared);
                return Some(self.static_call_on_stdlib_type(call_id, declared, &base_name, type_args, after, object.span, method, args, span));
            }
        }

        // A template copy's `Vec<T>.new()` names `Vec` by declaration; its
        // methods resolve by name all the same (#2369).
        if let ExprKind::Type(TypeExpr::Declared { name, args: type_args, .. }) = &object.kind {
            if Self::resolved_by_name(name) && !self.types.program_declares(name) {
                return Some(self.static_call_on_stdlib_type(call_id, None, name, type_args, after, object.span, method, args, span));
            }
        }

        // `io.BufferedReader.new(src)`: a static call on a type a stdlib
        // module exports, written through the module. Pinned to the module's
        // declaration like the bare spelling; left to the general path, the
        // receiver was a bare `Named(id)` with no type arguments and the call
        // recorded no target, so a generic type's instance was never made
        // (#2472). An enum variant (`net.Shutdown.Read`) is the branch below.
        if let ExprKind::Field { object: head, field, type_args, .. } = &object.kind {
            // `sync.Shared.new(10)`: a compiler-provided type the module
            // brings into scope. It has no stdlib declaration to pin, so it
            // takes the same path as the imported spelling `Shared.new(10)`,
            // answered from the table `import sync.Shared` reads (#2497).
            if let Some(module) = self.module_named_by(head) {
                if rask_resolve::module_builtin_type(module, field).is_some()
                    && self.types.module_type_id(module, field).is_none()
                {
                    let (field, type_args) = (field.clone(), type_args.clone());
                    return Some(self.static_call_on_stdlib_type(call_id, None, &field, &type_args, after, object.span, method, args, span));
                }
            }
            if let Some(id) = self.module_member_type(head, field) {
                let is_variant = matches!(
                    self.types.get(id),
                    Some(TypeDef::Enum { variants, .. }) if variants.iter().any(|(v, _)| v == method)
                );
                if !is_variant {
                    let (field, type_args) = (field.clone(), type_args.clone());
                    return Some(self.static_call_on_stdlib_type(call_id, Some(id), &field, &type_args, after, object.span, method, args, span));
                }
            }
        }

        // User-defined enum variant construction: LexError.UnexpectedChar(c, line)
        // The name might be shadowed in scope by a same-named variant from
        // another enum (e.g. CompileError { LexError(LexError) }). Check the
        // type table directly — it's authoritative for type names.
        if let Some(path_id) = self.path_type_id(object) {
            // Look up the type table (not scope) to avoid variant-name shadowing.
            let variant_fields = Some(path_id).and_then(|type_id| {
                if let Some(TypeDef::Enum { variants, .. }) = self.types.get(type_id) {
                    variants.iter()
                        .find(|(v, _)| v == method)
                        .map(|(_, fields)| (type_id, fields.clone()))
                } else {
                    None
                }
            });
            if let Some((type_id, field_types)) = variant_fields {
                // A variant's field names are its parameter names. The parser
                // spells an unnamed field `_0`, `_1`, …: that variant has no
                // names, so any label on it is reported.
                if let Some(names) = self.types.variant_field_names(type_id, method).map(<[String]>::to_vec) {
                    let positional = |n: &String| {
                        n.strip_prefix('_').is_some_and(|d| d.parse::<usize>().is_ok())
                    };
                    if !names.iter().all(positional) {
                        let names = names.clone();
                        self.note_param_names(call_id, names);
                    }
                }
                // A generic enum written without type arguments takes them from
                // the payload: `GrowError.Full(item)` gives each declared
                // parameter a fresh variable that the argument binds. Answering
                // bare `Named(type_id)` dropped them, so the value never matched
                // a declared `void or GrowError<Item>` — the error branch of a
                // generic error type was unwritable (#666).
                // Written ones (`Shape<4>.Full(…)`) fill the parameters
                // instead, so the payload slot is known before the argument
                // is checked: an array literal then fills a `Lanes<f32, N>`
                // payload as it does with the type annotated (#2650).
                let params = self.enum_type_params(type_id);
                let written = object.written_type_args().to_vec();
                let (instantiated, result_ty) = if params.is_empty() {
                    // `Shape<i64>.Circle(…)` on an enum with no parameters:
                    // resolving the written type reports the count (E0885).
                    // Resolved by declaration id, so a package-qualified
                    // receiver (`liba.Plain<i64>.A`) is checked too.
                    let result_ty = match written.is_empty() {
                        false => {
                            let written_ty = TypeExpr::Declared {
                                id: type_id.0,
                                name: self.types.type_name(type_id),
                                args: written.clone(),
                            };
                            match self.resolve_written(&written_ty, object.span) {
                                Some(Type::Named(id)) if id == type_id => Type::Named(type_id),
                                _ => Type::Error,
                            }
                        }
                        _ => Type::Named(type_id),
                    };
                    (self.instantiate_type_vars(&field_types), result_ty)
                } else {
                    let fresh: Vec<Type> = match written.is_empty() {
                        false => {
                            match self.static_receiver(type_id, &written, object.span) {
                                Some(Type::Generic { args, .. }) if args.len() == params.len() => args
                                    .into_iter()
                                    .map(|GenericArg::Type(t)| *t)
                                    .collect(),
                                _ => params.iter().map(|_| Type::Error).collect(),
                            }
                        }
                        _ => params.iter().map(|_| self.ctx.fresh_var()).collect(),
                    };
                    let subst: std::collections::HashMap<&str, Type> = params
                        .iter()
                        .map(|p| p.as_str())
                        .zip(fresh.iter().cloned())
                        .collect();
                    let fields: Vec<Type> = field_types
                        .iter()
                        .map(|t| Self::substitute_type_params(t, &subst))
                        .collect();
                    let ty = Type::Generic {
                        base: type_id,
                        args: fresh
                            .into_iter()
                            .map(|t| rask_types::GenericArg::Type(Box::new(t)))
                            .collect(),
                    };
                    self.note_type_bounds(&ty, span);
                    (fields, ty)
                };
                // C9: the slot picks the shape, and a declared payload is a
                // slot. Inferring the argument on its own first made
                // `Node.Branch([1, 2, 3])` a `[i32; 3]` against a `Vec<i32>`
                // payload and rejected it — while the same literal filled a
                // struct field, an argument or a return with no trouble (#922).
                let arg_types: Vec<Type> = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| match instantiated.get(i) {
                        Some(want) => self.infer_expr_expecting(&a.expr, want),
                        None => self.infer_expr(&a.expr),
                    })
                    .collect();
                // Declared type first: `Equal` reports its left as "expected",
                // and the payload is what the reader has to match. Reversed, the
                // fix line told them to change their expression to the type they
                // had just written.
                //
                // A payload is a field, so it widens like one: `Po.Num(5)` fills
                // an `i64?` payload as `Po.Num(n: 5)` does (#2136).
                for ((arg_ty, field_ty), arg) in arg_types.iter().zip(instantiated.iter()).zip(args) {
                    self.coerce_into(
                        CoercionSite::StructField,
                        arg_ty.clone(),
                        field_ty.clone(),
                        Some(arg.expr.id),
                        span,
                    );
                }
                if arg_types.len() != instantiated.len() {
                    self.errors.push(TypeError::ArityMismatch {
                        expected: instantiated.len(),
                        found: arg_types.len(),
                        span,
                    });
                }
                return Some(result_ty);
            }
        }
        None
    }

    /// Arguments written after a method that has none of its own spell the
    /// type's: `Bag.new<i64>()` is `Bag<i64>.new()`, as `Vec.new<i64>()` is.
    /// Taken off the method, they answer here; left there, they bound nothing
    /// and the receiver's `T` stayed open (#2935).
    fn type_args_spelled_after<'a>(
        &mut self,
        call_id: NodeId,
        id: rask_types::TypeId,
        on_type: &[TypeExpr],
        method: &str,
        after: Option<&'a [TypeExpr]>,
    ) -> Option<&'a [TypeExpr]> {
        let after = after.filter(|_| {
            on_type.is_empty()
                && !self.declared_type_params(id).is_empty()
                && self.method_takes_no_type_params(id, method)
        })?;
        self.written_method_type_args.remove(&call_id);
        Some(after)
    }

    /// `Vec.new()`, `StringBuilder.new()`: a static call on a stdlib type,
    /// pinned where the code was written.
    fn static_call_on_stdlib_type(
        &mut self,
        call_id: NodeId,
        declared_id: Option<rask_types::TypeId>,
        base_name: &str,
        type_args: &[TypeExpr],
        after: Option<&[TypeExpr]>,
        object_span: Span,
        method: &str,
        args: &[CallArg],
        span: Span,
    ) -> Type {
        // A stdlib type declared in Rask (`Set<T>`, `StringBuilder`)
        // is a receiver like a program type's, pinned here, where the
        // code was written. Left as a bare name, the method resolved
        // later, outside the stdlib's scope, and a stdlib template
        // copied into a program that declares its own `StringBuilder`
        // called the program's (#2145). The types `resolve_method`
        // answers by name keep the bare spelling it matches on.
        let declared = declared_id
            .or_else(|| self.types.get_type_id(base_name).filter(|_| !Self::resolved_by_name(base_name)))
            .map(|id| {
                let written = match self.type_args_spelled_after(call_id, id, type_args, method, after) {
                    Some(after) => after,
                    None => type_args,
                };
                self.static_receiver(id, written, object_span)
                    .unwrap_or(Type::Named(id))
            });
        let obj_ty = if let Some(receiver) = declared {
            receiver
        } else if type_args.is_empty() {
            Type::UnresolvedNamed(base_name.to_string())
        } else {
            // `Vec<i64, i64>.new()` writes a type, so it's counted
            // like one.
            self.resolve_written(&TypeExpr::generic(base_name, type_args.to_vec()), object_span);
            Type::UnresolvedGeneric {
                name: base_name.to_string(),
                args: type_args
                    .iter()
                    .map(|a| GenericArg::Type(Box::new(self.resolve_type_name(a))))
                    .collect(),
            }
        };
        // The slot picks an array literal's shape (std.collections/C9).
        // The method resolves through a deferred constraint, but a
        // stdlib type's static method has its declaration right here in
        // the stub registry. `sim.require(faults: [Fault.IoError])`
        // typed the literal as `[Fault; 1]` and failed against
        // `Vec<Fault>`.
        let slots = if !type_args.is_empty() {
            Vec::new()
        } else {
            let base = base_name.to_string();
            self.stub_static_param_types(&base, method)
        };
        let arg_types: Vec<_> = args
            .iter()
            .enumerate()
            .map(|(i, a)| match (&a.expr.kind, slots.get(i).cloned().flatten()) {
                (ExprKind::Array(_) | ExprKind::ArrayRepeat { .. } | ExprKind::Tuple(_) | ExprKind::StructLit { .. }, Some(want)) => {
                        self.infer_expr_expecting(&a.expr, &want)
                    }
                _ => self.infer_expr(&a.expr),
            })
            .collect();
        let ret_ty = self.ctx.fresh_var();
        self.ctx.add_constraint(TypeConstraint::HasMethod {
            ty: obj_ty,
            method: method.to_string(),
            args: arg_types,
            ret: ret_ty.clone(),
            span,
            call_node: Some(call_id),
        });
        ret_ty
    }

    pub(super) fn check_method_call(
        &mut self,
        call_id: NodeId,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        type_args: Option<&[TypeExpr]>,
        span: Span,
    ) -> Type {
        self.method_call_args.insert(call_id, args.iter().map(|a| (a.expr.id, a.expr.span)).collect());
        let written = match object.name() {
            Some(o) => format!("{o}.{method}"),
            None => method.to_string(),
        };
        self.check_argument_lending(&written, Some(object), args);
        self.pending_method_args.push(PendingMethodArgs {
            call: call_id,
            callee: written.clone(),
            receiver: object.clone(),
            args: args.to_vec(),
            targets: args.iter().map(|a| self.mutate_target_of(&a.expr)).collect(),
            roots: self.root_types(std::iter::once(object).chain(args.iter().map(|a| &a.expr))),
        });
        self.note_arg_labels(call_id, written, args, span);
        // A module (`os.args()`, `cli.Parser.new(…)`) or a package
        // (`libpkg.Cat.named(…)`) is bound like a local but names a
        // namespace, not a value.
        let mut root = object;
        while let ExprKind::Field { object, .. } | ExprKind::Index { object, .. } = &root.kind {
            root = object;
        }
        let on_value = Self::root_ident_name(object).is_some_and(|name| {
            self.lookup_local(&name).is_some()
                && self.types.module_named(&name).is_none()
                && self.package_named_by(root).is_none()
        }) || !matches!(
            object.kind,
            ExprKind::Ident(_) | ExprKind::GenericName { .. } | ExprKind::Field { .. } | ExprKind::Type(_)
        );
        let on_type = matches!(object.kind, ExprKind::Type(_))
            || matches!(object.kind, ExprKind::Ident(_) | ExprKind::GenericName { .. })
                && object.name().is_some_and(|n| {
                    // An alias names its target's type: `Sack<i64>.size()`
                    // calls `Bag`'s method on no value.
                    let ty_name = self.types.alias_head(n).unwrap_or_else(|| n.to_string());
                    self.lookup_local(n).is_none() && self.types.get_type_id(&ty_name).is_some()
                });
        self.note_method_call(call_id, span, on_value, on_type);

        // What the call wrote between the angle brackets. `resolve_method` binds
        // the method's own type parameters to these instead of freshening them,
        // so `s.parse<i64>()` means i64 whether or not anything downstream would
        // have pinned it (#1029).
        //
        // Recorded before any dispatch, because several paths below file their
        // constraint and return. The type-namespace one is why `Vec.new<string>()`
        // lost its `<string>` (#1084). Before the alias too: a generic alias
        // takes them as its own (`Sack.new<string>()`), and recorded after
        // that they were counted against `new` as well.
        if let Some(ta) = type_args {
            let written = self.resolve_method_type_args(object.name(), method, ta, span);
            self.written_method_type_args.insert(call_id, written);
        }

        let via_alias = object
            .name()
            .filter(|n| self.lookup_local(n).is_none())
            .and_then(|n| self.alias_receiver(call_id, n, object.written_type_args(), method, type_args, object.span));
        if let Some(ret) = self.check_method_call_on_a_name(call_id, object, method, args, type_args, via_alias.as_ref(), span) {
            return ret;
        }

        // ESAD Phase 1: Push borrow for the object being called
        if let Some(var_name) = object.name() {
            let mode = self.method_borrow_mode(var_name, method);

            // Deep const: reject `mutate self` methods on const bindings and read-only params.
            // `take self` is allowed — it consumes the value, not mutates it.
            //
            // A receiver bound in the same block is often still a type variable
            // here — nothing solves between the statements of a loop body — and
            // `method_mutates_self` then falls back to "is this name `mutate
            // self` on *any* stdlib type", which says yes to `close`. That is
            // how `let h = Handle.open(i)` followed by `h.close()` — a `take
            // self` method on a user struct — was rejected inside a loop and
            // accepted outside one (#928). Defer to after solving, where the
            // receiver has a real type, exactly as field and index writes
            // already are.
            let recv_ty = self.lookup_local(var_name).unwrap_or(Type::Error);
            let recv_open = matches!(
                self.resolve_named(&self.ctx.apply(&recv_ty)),
                Type::Var(_)
            );
            if self.method_mutates_self(var_name, method) && recv_open {
                if let Some(kind) = self.lookup_binding_kind(var_name) {
                    self.pending_self_mutations.push(super::PendingSelfMutation {
                        root: var_name.to_string(),
                        ty: recv_ty.clone(),
                        kind,
                        method: method.to_string(),
                        span: object.span,
                        bounds: self.current_type_param_bounds.clone(),
                    });
                }
            } else if self.method_mutates_self(var_name, method) {
                match self.lookup_binding_kind(var_name) {
                    Some(super::BindingKind::Let) => {
                        self.errors.push(TypeError::MutateConst {
                            name: var_name.to_string(),
                            span: object.span,
                        });
                    }
                    // PS2: package-level state behind a sync box is the
                    // sanctioned shape; a bare one is the data race.
                    Some(super::BindingKind::ModuleConst)
                        if !self.is_sync_box(&self.resolve_named(&self.ctx.apply(&recv_ty))) =>
                    {
                        let ty = self.render_type(&self.resolve_named(&self.ctx.apply(&recv_ty)));
                        self.errors.push(TypeError::MutatePackageState {
                            name: var_name.to_string(),
                            ty,
                            span: object.span,
                        });
                    }
                    Some(super::BindingKind::WithRead) => {
                        self.errors.push(TypeError::MutateWithBinding {
                            name: var_name.to_string(),
                            span: object.span,
                        });
                    }
                    Some(super::BindingKind::Param) => {
                        let declared = self.lookup_local(var_name).unwrap_or(Type::Error);
                        self.refuse_param_write(var_name.to_string(), object.span, &declared);
                    }
                    Some(super::BindingKind::Bound(from)) => {
                        self.refuse_bound_write(var_name.to_string(), from, object.span, Some(method));
                    }
                    _ => {}
                }
            }


            let call = super::borrow::LendingCall {
                id: call_id,
                span,
                receiver_ty: recv_ty.clone(),
                method: method.to_string(),
                args: args
                    .iter()
                    .filter(|a| !matches!(a.expr.kind, ExprKind::Closure { .. }))
                    .map(|a| (a.expr.id, a.expr.span))
                    .collect(),
            };
            self.push_borrow(var_name.to_string(), mode, object.span, call);
        }

        let obj_ty_raw = match self.inferred_receiver.take() {
            Some((id, ty)) if id == object.id => ty,
            _ => self.infer_expr(object),
        };
        if matches!(method, "has" | "is") {
            self.check_unrolled_reflect_item(object, &obj_ty_raw, method, span);
        }
        // A mutating method on a field or element of a binding mutates the
        // binding: `b.items.push(2)` on a `let b`, `v[0].bump()` on a
        // read-only parameter. Only a bare receiver was checked, so a `let`
        // grew through any place one step down. Judged after solving, like
        // a field write, when the receiver's type says whether the method
        // writes and the steps say whether a link or pointer is in the way.
        if matches!(object.kind, ExprKind::Field { .. } | ExprKind::Index { .. }) {
            if let Some(root) = Self::root_ident_name(object) {
                if let Some(kind) = self.lookup_binding_kind(&root) {
                    let mut steps = vec![object.id];
                    let mut place: &Expr = object;
                    while let ExprKind::Field { object: o, .. } | ExprKind::Index { object: o, .. } = &place.kind {
                        steps.push(o.id);
                        place = o;
                    }
                    self.pending_mutations.push(super::PendingMutation {
                        root: root.clone(),
                        ty: self.lookup_local(&root).unwrap_or(Type::Error),
                        kind,
                        span: object.span,
                        steps,
                        call: Some(super::PendingCall {
                            recv: obj_ty_raw.clone(),
                            method: method.to_string(),
                            bounds: self.current_type_param_bounds.clone(),
                        }),
                    });
                }
            }
        }
        let obj_ty = self.resolve_named(&obj_ty_raw);
        // A type named bare or through its package: `libpkg.Buf<5>.new()`
        // is `Buf<5>.new()`. The qualified spelling was left a bare
        // `Named(id)`, so its arguments were dropped (#3129).
        let names_type = match &object.kind {
            ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => self.lookup_local(name).is_none(),
            ExprKind::Field { object: head, field, .. } => {
                let id = self.package_named_by(head).and_then(|p| self.types.package_type(p, field));
                id.is_some() && matches!(obj_ty, Type::Named(named) if Some(named) == id)
            }
            _ => false,
        };
        // An alias pins its target's declaration: `type alias LB =
        // libpkg.Buf<6>` names a type the importer can't spell bare, so the
        // receiver didn't infer to it and `LB.new()` stayed open.
        let obj_ty = match via_alias.as_ref().and_then(|a| a.declared) {
            Some(id) if !matches!(obj_ty, Type::Named(_) | Type::Generic { .. }) => Type::Named(id),
            _ => obj_ty,
        };
        let obj_ty = match &obj_ty {
            Type::Named(id) if names_type => {
                let id = *id;
                // Arguments written after a method that has none of its own
                // spell the type's: `Bag.new<i64>()` is `Bag<i64>.new()`, as
                // `Vec.new<i64>()` is. Left to the method, they bound nothing
                // and the receiver's `T` stayed open (#2935).
                let written = match &via_alias {
                    Some(alias) => alias.args.as_slice(),
                    None => self
                        .type_args_spelled_after(call_id, id, object.written_type_args(), method, type_args)
                        .unwrap_or(object.written_type_args()),
                };
                self.static_receiver(id, written, object.span)
                    .unwrap_or(obj_ty)
            }
            _ => obj_ty,
        };
        // std.collections/C9: the slot picks a collection literal's shape, and
        // for a method the slot is the parameter. A method resolves through a
        // deferred constraint, after the arguments have already been given
        // types, so the parameter is read off the declaration here, with the
        // receiver's type arguments substituted in. `vv.push([7, 42])` on a
        // `Vec<Vec<i64>>` (#1233), `index.insert("a", [1, 2])` on a
        // `Map<string, Vec<i64>>` (#1388) and `sink.feed([1, 2])` on a plain
        // struct each typed the literal from its own elements and then failed
        // against the parameter: "expected `Vec<i64>`, found `[i32; 2]`".
        // A tuple, repeat or struct literal takes its slot the same way, so
        // `v.push((add, s))` into `Vec<(*func(), string)>` passes `add`'s
        // address (#2429).
        //
        // A slot that still has unknowns in it, on a receiver whose element type
        // hasn't been pinned yet, says nothing, and the literal types itself.
        let declared_params = self.declared_method_params(object, &obj_ty, method);
        let arg_types: Vec<_> = args
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let slot = declared_params
                    .as_ref()
                    .and_then(|p| p.get(i))
                    .map(|t| self.ctx.apply(t))
                    .filter(|t| !t.has_unsolved_var());
                // A closure takes its slot even with open variables in it:
                // its parameters and its return are read from the slot's
                // shape, and an open part is filled in by the call later.
                if matches!(a.expr.kind, ExprKind::Closure { .. }) {
                    if let Some(want) = declared_params.as_ref().and_then(|p| p.get(i)).cloned() {
                        return self.infer_expr_expecting(&a.expr, &want);
                    }
                }
                match (&a.expr.kind, slot) {
                    (ExprKind::Array(_) | ExprKind::ArrayRepeat { .. } | ExprKind::Tuple(_) | ExprKind::StructLit { .. }, Some(want)) => {
                        self.infer_expr_expecting(&a.expr, &want)
                    }
                    // No declaration to read yet: the receiver is still a
                    // variable, as on `Bytes.new().add([7, 8])`. The literal
                    // waits for the call to resolve instead of typing itself
                    // as `[i32; 2]` and failing against `Vec<u8>` (#1457).
                    (ExprKind::Array(elements), None) if declared_params.is_none() => {
                        self.defer_collection_literal(&a.expr, elements)
                    }
                    _ => self.infer_expr(&a.expr),
                }
            })
            .collect();

        // TR5 for a collection element. `Vec<any Shape>.push(Circle { … })` has
        // to box, but the parameter type here is the container's element
        // variable, so the expected type isn't known at the argument. The
        // receiver's own type argument is: if it's `any Interface`, a concrete
        // argument can only be that element. Without this, push stored a bare
        // struct pointer into a 16-byte element slot and every element read
        // back through whichever vtable was written last (#335).
        //
        // Either side can still be a variable here, and then there's nothing to
        // compare yet: ask again once it has settled. The receiver reached
        // through a *field* arrives from a deferred constraint — `h.shapes.push(
        // Circle { r: 2 })` on a `Holder { shapes: Vec<any Shape> }` (#955). So
        // does an argument that is itself a static method call:
        // `ws.push(io.Buffer.new())` has no type until that call resolves.
        // Either way the value went in unboxed, a bare struct where the fat
        // pointer goes, and the first method call read its vtable out of the
        // struct (#1465).
        let recv = self.ctx.apply(&obj_ty);
        for (arg, arg_ty) in args.iter().zip(arg_types.iter()) {
            let applied = self.ctx.apply(arg_ty);
            if matches!(recv, Type::Var(_)) || matches!(applied, Type::Var(_)) {
                self.pending_interface_elem_coercions.push((
                    arg.expr.id,
                    Self::is_any_cast(&arg.expr),
                    obj_ty.clone(),
                    arg_ty.clone(),
                    self.boxing_package(arg.expr.span),
                ));
                continue;
            }
            for elem in Self::interface_object_type_args(&recv) {
                // Only an argument that satisfies the interface can be the element.
                // Without this a `Map<string, any Shape>`'s key was flagged too,
                // and codegen went looking for `string_area`.
                let Type::InterfaceObject { ref interface_name, decl, ref args } = elem else { continue };
                if crate::interfaces::implements_interface_object(&self.types, &applied, interface_name, decl, &args) {
                    self.note_interface_coercion(&arg.expr, &elem, arg_ty);
                }
            }
        }

        // SP3: zero step on range is a compile error
        // SP1/SP2: step direction mismatch is a warning
        if method == "step" {
            let is_range = self.types.is_lang(&self.ctx.apply(&obj_ty), rask_types::LangItem::Range);
            if is_range {
                if let Some(first_arg) = args.first() {
                    let is_zero = matches!(
                        &first_arg.expr.kind,
                        rask_ast::expr::ExprKind::Int(0, _)
                    );
                    if is_zero {
                        self.errors.push(TypeError::ZeroStep { span: first_arg.expr.span });
                    } else {
                        // SP1/SP2: check direction mismatch when literals are available
                        self.check_step_direction(object, first_arg);
                    }
                }
            }
        }

        // `p.cast<U>()` says what the result points at, and it used to be
        // thrown away: the result got a fresh type variable instead, so the
        // `*p` after it had no pointee width to read at and took a whole word.
        // `*p.cast<u8>()` on "abc" answered 6513249 — 0x636261, three bytes read
        // as one number — while the annotated `let q: *u8 = p.cast<u8>()` was
        // right, because the annotation supplied what the call already knew
        // (#986). Recorded before either path runs, since both need it.
        if method == "cast" {
            if let Some(first) = type_args.and_then(|a| a.first()) {
                if let Ok(target) = resolve_type_expr(first, &self.types) {
                    self.ptr_cast_targets.insert(span, target);
                }
            }
        }

        // Raw pointer methods — resolve directly instead of through HasMethod constraints
        let resolved_obj = self.ctx.apply(&obj_ty);

        // M6: `h.run(5)` where `run` is a function-typed field. Rejected, with
        // a message that says the name is a field and how to call it — rather
        // than "no method `run` found", which says it isn't there at all.
        if let Some(ret) = self.check_callable_field(&resolved_obj, method, span) {
            return ret;
        }
        if let Type::RawPtr(ref inner) = resolved_obj {
            // `init` and `replace` store a pointee, so their argument goes
            // where a pointee does, with the conversions any argument gets.
            // Untied, `p.replace(Vec.new())` left the element type unsolved,
            // and `p.replace(Dog(..))` into a `*any Named` or `p.init([4, 5])`
            // into a `*Vec<i64>` stored bytes that weren't the pointee's.
            if matches!(method, "init" | "replace") {
                if let (Some(arg), Some(arg_ty)) = (args.first(), arg_types.first()) {
                    self.coerce_into(CoercionSite::Argument, arg_ty.clone(), (**inner).clone(), Some(arg.expr.id), arg.expr.span);
                    // A concrete value stored into an `any I` slot is boxed
                    // at the value, as for any other argument (TR5).
                    let pointee = (**inner).clone();
                    self.note_interface_coercion(&arg.expr, &pointee, arg_ty);
                }
            }
            if let Some(ret) = self.check_raw_ptr_method(inner, method, &arg_types, span) {
                // Recorded like any method call, so reachability knows it's a
                // pointer operation and doesn't reach every `is_null` there is.
                self.call_targets.insert(
                    call_id,
                    super::Callee::Method {
                        recv: resolved_obj.clone(),
                        method: method.to_string(),
                        package: None,
                        body: None,
                    },
                );
                return ret;
            }
        }

        // The receiver's type may not be known yet — `s.as_ptr()` hands back a
        // fresh var that only becomes `*u8` once the constraints are solved. If
        // this call names a pointer method, remember whether we were inside
        // `unsafe`, so the solver can hold it to the same rule the branch above
        // applies (#696).
        if rask_stdlib::ptr_methods::lookup(method).is_some() {
            self.ptr_method_sites.insert(span, self.in_unsafe);
        }

        // `{:debug}` asks nothing of the value — every type derives Debug
        // (std.fmt/G2) — while `{}` goes through Displayable. Both desugar to
        // `__fmt`, and the spec's type code is the first argument, a literal
        // the desugar pass put there. Recorded here because the resolver sees
        // argument *types*, where a constant 1 and a constant 0 look the same.
        if method == "__fmt" && args.len() == 5 {
            if let ExprKind::Int(code, _) = &args[0].expr.kind {
                self.fmt_spec_calls.insert(call_id, rask_ast::fmt_spec::SpecType::from_code(*code as i64));
            }
        }

        let ret_ty = self.ctx.fresh_var();

        self.ctx.add_constraint(TypeConstraint::HasMethod {
            ty: obj_ty,
            method: method.to_string(),
            args: arg_types,
            ret: ret_ty.clone(),
            span,
            call_node: Some(call_id),
        });

        ret_ty
    }

    /// SP1/SP2: Check for step direction mismatch on range literals.
    /// Only fires when start, end, and step are all integer literals.
    /// What a `for` loop walks, and whether it's the fused float loop.
    ///
    /// `Range.step` is an integer method (ctrl.ranges/R9), so
    /// `for x in (0.0..1.0).step(0.1)` used to stop at "`f64` does not
    /// implement `Integer`". Written at a loop head it's a loop form of its
    /// own: the range is inferred first, and a float one takes its step as the
    /// element type with no method call. Anything else goes through the method
    /// as before, with the range handed over rather than inferred twice.
    pub(super) fn infer_loop_iterable(&mut self, iter: &Expr) -> (Type, bool) {
        let ExprKind::MethodCall { object, method, args, type_args: None, .. } = &iter.kind else {
            return (self.infer_expr(iter), false);
        };
        if method != "step" || args.len() != 1 || !matches!(object.kind, ExprKind::Range { .. }) {
            return (self.infer_expr(iter), false);
        }
        let range_ty = self.infer_expr(object);
        let elem = match self.ctx.apply(&range_ty) {
            Type::Generic { args: elems, .. } if self.types.is_lang(&range_ty, rask_types::LangItem::Range) => {
                match elems.as_slice() {
                    [GenericArg::Type(t)] => Some((**t).clone()),
                    _ => None,
                }
            }
            _ => None,
        };
        let float = elem.as_ref().is_some_and(|t| match self.ctx.apply(t) {
            Type::F32 | Type::F64 => true,
            Type::Var(v) => self.ctx.is_float_literal_var(v),
            // `T: Float`: each instance is an `f32` or `f64` loop.
            Type::UnresolvedNamed(p) => self
                .current_type_param_bounds
                .get(&p)
                .is_some_and(|bounds| bounds.iter().any(|b| b.is_name("Float"))),
            _ => false,
        });
        let Some(elem) = elem.filter(|_| float) else {
            self.inferred_receiver = Some((object.id, range_ty));
            return (self.infer_expr(iter), false);
        };
        let step = &args[0].expr;
        let step_ty = self.infer_expr_expecting(step, &elem);
        self.ctx.add_constraint(TypeConstraint::Equal(elem, step_ty, step.span));
        // SP3: a zero step never leaves the start. `0` counts: a whole-number
        // literal is a float where a float is wanted.
        if matches!(step.kind, ExprKind::Float(v, _) if v == 0.0) || matches!(step.kind, ExprKind::Int(0, _)) {
            self.errors.push(TypeError::ZeroStep { span: step.span });
        }
        self.node_types.insert(iter.id, range_ty.clone());
        self.note_node_origin(iter);
        (range_ty, true)
    }

    fn check_step_direction(&mut self, range_expr: &rask_ast::expr::Expr, step_arg: &rask_ast::expr::CallArg) {
        use rask_ast::expr::ExprKind;

        // Extract step value from literal
        let step_val: Option<i128> = match &step_arg.expr.kind {
            ExprKind::Int(v, _) => Some(*v),
            // After desugar, `-1` becomes `(1).neg()`
            ExprKind::MethodCall { object, method: neg_method, args: neg_args, .. }
                if neg_method == "neg" && neg_args.is_empty() =>
            {
                if let ExprKind::Int(v, _) = &object.kind {
                    Some(-v)
                } else {
                    None
                }
            }
            _ => None,
        };

        let step_val = match step_val {
            Some(v) => v,
            None => return, // non-literal step, can't check at compile time
        };

        // Extract start/end from Range expression
        let (start_val, end_val, range_span) = match &range_expr.kind {
            ExprKind::Range { start, end, .. } => {
                let s = start.as_ref().and_then(|e| {
                    if let ExprKind::Int(v, _) = &e.kind { Some(*v) } else { None }
                });
                let e = end.as_ref().and_then(|e| {
                    if let ExprKind::Int(v, _) = &e.kind { Some(*v) } else { None }
                });
                (s, e, range_expr.span)
            }
            _ => return,
        };

        let (start, end) = match (start_val, end_val) {
            (Some(s), Some(e)) => (s, e),
            _ => return, // non-literal bounds, can't check
        };

        // SP1: positive step requires start < end (ascending)
        // SP2: negative step requires start > end (descending)
        let mismatch = if step_val > 0 && start >= end {
            Some(("descending", "positive"))
        } else if step_val < 0 && start <= end {
            Some(("ascending", "negative"))
        } else {
            None
        };

        if let Some((range_dir, step_dir)) = mismatch {
            self.errors.push(TypeError::StepDirectionMismatch {
                range_span,
                step_span: step_arg.expr.span,
                range_direction: range_dir.to_string(),
                step_direction: step_dir.to_string(),
            });
        }
    }

    /// Resolve methods on raw pointer types (*T).
    /// Returns Some(return_type) if the method is recognized, None otherwise.
    ///
    /// Shape and unsafe-ness both come from `ptr_methods::PTR_METHODS` so this
    /// path and the constraint solver's can't drift apart.
    fn check_raw_ptr_method(
        &mut self,
        inner: &Type,
        method: &str,
        args: &[Type],
        span: Span,
    ) -> Option<Type> {
        let entry = rask_stdlib::ptr_methods::lookup(method)?;

        // Tie the argument to the pointee, the way the deferred path in
        // `resolve_raw_ptr_method` does. Only that path did it, so `ptr == null`
        // on an already-known `*u8` left `null` as a `*_` — its pointee a
        // variable nothing ever bound (#1026). `null` is deliberately typed
        // `*_`; the comparison is what says what it's being compared against.
        if let Some(arg) = args.first() {
            match entry.sig {
                rask_stdlib::PtrSig::Comparison => self.ctx.add_constraint(TypeConstraint::Equal(
                    arg.clone(),
                    Type::RawPtr(Box::new(inner.clone())),
                    span,
                )),
                _ => {}
            }
        }

        if entry.needs_unsafe {
            let category = match entry.sig {
                rask_stdlib::PtrSig::Arith => super::UnsafeCategory::PointerArithmetic,
                _ => super::UnsafeCategory::PointerMethod,
            };
            self.unsafe_ops.push((span, category));
            if !self.in_unsafe {
                self.errors.push(TypeError::UnsafeRequired {
                    operation: format!("pointer method .{}()", method),
                    span,
                });
            }
        }

        Some(self.raw_ptr_method_return(entry, inner, span))
    }

    /// The type a pointer method hands back, given the pointee.
    pub(super) fn raw_ptr_method_return(
        &mut self,
        entry: &rask_stdlib::PtrMethod,
        inner: &Type,
        span: Span,
    ) -> Type {
        use rask_stdlib::PtrSig;
        match entry.sig {
            PtrSig::Read | PtrSig::Replace => inner.clone(),
            PtrSig::Init => Type::Unit,
            PtrSig::Arith => Type::RawPtr(Box::new(inner.clone())),
            PtrSig::Predicate | PtrSig::PredicateInt | PtrSig::Comparison => Type::Bool,
            PtrSig::ToInt => Type::I64,
            // The written `<U>` when there is one. A bare `p.cast()` still gets
            // a variable, and the annotation on its binding settles it.
            PtrSig::Cast => match self.ptr_cast_targets.get(&span).cloned() {
                Some(target) => Type::RawPtr(Box::new(target)),
                None => Type::RawPtr(Box::new(self.ctx.fresh_var())),
            },
        }
    }

    /// `(module, function)` when `func` names a module function a selective
    /// import brought in bare — `sleep` after `import time.sleep`.
    fn imported_module_function(&self, func: &Expr) -> Option<(String, String)> {
        func.name()?;
        let &sym = self.resolved.resolutions.get(&func.id)?;
        match &self.resolved.symbols.get(sym)?.kind {
            SymbolKind::ModuleFunction { module, function } => {
                Some((module.clone(), function.clone()))
            }
            _ => None,
        }
    }

    /// A stdlib module's function named as a value: `exists` after `import
    /// fs.exists`, or `fs.exists`. Its type is the signature its `extend fs`
    /// block declares, with a fresh variable per type parameter the way a
    /// generic free function named as a value gets one, and the declaration
    /// is handed to lowering (`TypedProgram::module_function_values`). The
    /// name had no type at all before: `let n: i64 = fs.exists` checked, and
    /// natively the name was an unresolved variable or a crash (#1783).
    /// `None` when the module declares no such function.
    fn module_function_value(&mut self, node: NodeId, module: &str, function: &str, span: Span) -> Option<Type> {
        let id = self.types.get_type_id(module)?;
        let Some(TypeDef::Struct { methods, .. }) = self.types.get(id) else { return None };
        let sig = methods
            .iter()
            .find(|m| m.name == function && m.self_param == rask_types::SelfParam::None)?
            .clone();
        let decl = sig.decl?;
        let ty = Type::Fn {
            params: sig.params.iter().map(|(ty, mode)| FnParam { mode: *mode, ty: ty.clone() }).collect(),
            ret: Box::new(sig.ret.clone()),
        };
        self.module_function_values.insert(
            node,
            super::type_defs::ModuleFunctionValue { decl, module: module.to_string(), function: function.to_string() },
        );
        if sig.type_params.is_empty() {
            return Some(ty);
        }
        let pairs: Vec<(String, Type)> =
            sig.type_params.iter().map(|(name, _)| (name.clone(), self.ctx.fresh_var())).collect();
        self.note_bound_obligations(&pairs, sig.type_params.iter().map(|(n, b)| (n, b)), span);
        self.pending_call_type_args.push((node, pairs.clone()));
        let subst: std::collections::HashMap<&str, Type> =
            pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        Some(Self::substitute_type_params(&ty, &subst))
    }

    /// IM4: `sleep(d)` after `import time.sleep` is the call `time.sleep(d)`,
    /// checked the same way and recorded against the same target, so lowering
    /// reaches the same body. The name used to be bound as a variable with no
    /// type, so the call type-checked against nothing and neither backend
    /// could make it (#1359).
    fn check_imported_module_function(
        &mut self,
        call_id: NodeId,
        module: &str,
        function: &str,
        type_args: &[TypeExpr],
        args: &[CallArg],
        span: Span,
    ) -> Type {
        // A static call on the module's namespace struct,
        // which is what `time.sleep(d)` files too. The solved constraint
        // records the target.
        if !type_args.is_empty() {
            let written = self.resolve_method_type_args(Some(module), function, type_args, span);
            self.written_method_type_args.insert(call_id, written);
        }
        // The argument nodes, so a parameter that boxes (`any Writer`) can
        // record its coercion once the call resolves (`coerce_arg`).
        self.method_call_args.insert(call_id, args.iter().map(|a| (a.expr.id, a.expr.span)).collect());
        let slots = self.stub_static_param_types(module, function);
        let arg_types: Vec<_> = args
            .iter()
            .enumerate()
            .map(|(i, a)| match (&a.expr.kind, slots.get(i).cloned().flatten()) {
                (ExprKind::Array(_) | ExprKind::ArrayRepeat { .. } | ExprKind::Tuple(_) | ExprKind::StructLit { .. }, Some(want)) => {
                        self.infer_expr_expecting(&a.expr, &want)
                    }
                _ => self.infer_expr(&a.expr),
            })
            .collect();
        let ret_ty = self.ctx.fresh_var();
        self.ctx.add_constraint(TypeConstraint::HasMethod {
            ty: Type::UnresolvedNamed(module.to_string()),
            method: function.to_string(),
            args: arg_types,
            ret: ret_ty.clone(),
            span,
            call_node: Some(call_id),
        });
        ret_ty
    }

    /// The type arguments a method call wrote, resolved.
    ///
    /// `reflect.implements<T, I>()` is the one call whose second argument
    /// names an interface rather than a type — and `Equal` or `Hashable` has
    /// no declaration to resolve as a type at all. It stands as the interface's
    /// object type, which is what the name means anywhere a type is wanted.
    fn resolve_method_type_args(
        &mut self,
        receiver: Option<&str>,
        method: &str,
        written: &[TypeExpr],
        span: Span,
    ) -> Vec<Type> {
        let interface_slot = (receiver == Some("reflect") && method == "implements").then_some(1);
        written
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                if Some(i) == interface_slot {
                    self.check_interface_named(ty, span);
                    let args = ty.args().iter().map(|a| self.resolve_type_arg(a, span)).collect();
                    self.types.interface_object_written(ty, args)
                } else {
                    self.resolve_type_arg(ty, span)
                }
            })
            .collect()
    }

    /// A type written as a call's type argument: `json.decode<Vec<Point>>`.
    /// What's wrong with it is reported at `span`. A number there is a
    /// comptime argument, not a type, and isn't this function's to judge.
    fn resolve_type_arg(&mut self, ty: &TypeExpr, span: Span) -> Type {
        // `f<3>()`: a length, for a `comptime N: usize` parameter.
        if let TypeExpr::Int(n) = ty {
            return n.parse().map_or(Type::Error, Type::Len);
        }
        let resolved = self.resolve_written(ty, span).unwrap_or(Type::Error);
        match &resolved {
            Type::UnresolvedNamed(_) => self.resolve_named(&resolved),
            _ => resolved,
        }
    }

    /// `resolve_type_arg` for a type the program didn't write here, a stub's
    /// parameter: nothing to report.
    fn resolve_type_name(&self, ty: &TypeExpr) -> Type {
        let resolved = resolve_type_expr(ty, &self.types).unwrap_or(Type::Error);
        match &resolved {
            Type::UnresolvedNamed(_) => self.resolve_named(&resolved),
            _ => resolved,
        }
    }

    /// A type as a message reads it, with the name the program wrote.
    pub(super) fn fmt_ty(&self, ty: &Type) -> String {
        self.types.display_type(ty)
    }

    /// ER14 puts the handler's value where the `T` was, and a `T?` takes a
    /// value by widening (OPT31), the same as an `if` arm next to a `T?` one.
    fn catch_widens_into(&mut self, body: &Expr, body_ty: Type, ok_ty: Type, span: Span) -> Type {
        self.coerce_into(
            rask_ast::coercion::CoercionSite::Branch,
            body_ty,
            ok_ty.clone(),
            Some(body.id),
            span,
        );
        ok_ty
    }

    /// Hand a plain `try`'s error to the enclosing function: the same type, a
    /// member of its error union (ER31), or a variant of its error enum (ER31a).
    ///
    /// When the source error is still an unresolved variable and the target is
    /// an enum that could wrap it, the decision waits for
    /// `resolve_pending_try_wraps`. Unifying now would answer the question by
    /// force: `try dto.validate()` inside a `-> Response or ApiError` handler
    /// would pin `validate`'s own error type to `ApiError` before method
    /// resolution ever ran, and the real signature then looks like the mistake.
    /// ER18: `try { … } catch e => …`. The handler covers the whole block — the
    /// first error any inner `try` raises goes to it — so the binder is whatever
    /// the block propagates, not the enclosing function's error type.
    fn check_try_block_with_handler(
        &mut self,
        node: rask_ast::NodeId,
        block: &Expr,
        clause: &rask_ast::expr::CatchClause,
        span: Span,
    ) -> Type {
        let block_err = self.ctx.fresh_var();
        self.try_block_errors.push(block_err.clone());
        let block_ty = self.infer_expr(block);
        self.try_block_errors.pop();
        // A block with no `try` in it leaves the variable open; the enclosing
        // function's error type is the only other thing the binder could stand
        // for, and that's what this used to read in every case.
        let err_ty = match self.ctx.apply(&block_err) {
            Type::Var(_) => self
                .current_return_type
                .as_ref()
                .map(|t| self.ctx.apply(t))
                .and_then(|t| match t {
                    Type::Result { err, .. } => Some(*err),
                    _ => None,
                })
                .unwrap_or(block_err),
            settled => settled,
        };
        self.catch_block_errors.insert(node, err_ty.clone());
        self.push_scope();
        if !clause.is_discard() {
            self.define_local_bound(
                clause.binder.clone(),
                err_ty,
                super::BoundFrom::Payload,
            );
        }
        let handler_ty = self.infer_expr(&clause.body);
        self.pop_scope();
        let resolved = self.ctx.apply(&handler_ty);
        // A diverging handler produces nothing, and constraining it would drag
        // the whole expression's type down to `!`.
        if matches!(resolved, Type::Never) {
            return block_ty;
        }
        // The handler follows ER14 (ER18), so a two-branch handler value
        // keeps the expression wrapped in the handler's shape, as on the
        // one-expression form. Equating it with the block's value rejected
        // `try { … } catch e => fallback()` with both sides `i64 or Er`
        // (#3138).
        let block_now = self.ctx.apply(&block_ty);
        if matches!(clause.body.kind, ExprKind::None) {
            if block_now.is_option() {
                let _ = self.unify(&handler_ty, &block_now, clause.body.span);
                return block_ty;
            }
            self.fallback_keeps_shape.insert(node);
            let result = Type::option(block_ty);
            let _ = self.unify(&handler_ty, &result, clause.body.span);
            return result;
        }
        if let Type::Result { ok: body_ok, .. } = &resolved {
            let body_ok = self.ctx.apply(body_ok);
            // On a block value that is wrapped already, a handler of the
            // same wrapper is that value itself, not a step that keeps the
            // shape.
            let is_the_value = matches!(block_now, Type::Result { .. }) && !matches!(body_ok, Type::Var(_)) && body_ok != block_now;
            // A block value still open (an integer literal, or `v[0]` of a Vec
            // settled later) takes the handler's success type, as a settled one
            // would.
            if !is_the_value {
                if let Err(e) = self.unify(&body_ok, &block_ty, span) {
                    self.errors.push(e);
                }
                self.fallback_keeps_shape.insert(node);
                return resolved;
            }
        }
        // A plain value handler on an optional block value widens into the
        // option (ER14), as `try maybe() catch _ => 5` does.
        if let Type::Result { ok: inner, err } = &block_now {
            let plain = match &resolved {
                Type::Result { .. } => false,
                Type::Var(_) => self.is_literal_var(&resolved),
                _ => true,
            };
            if **err == Type::None && plain {
                if let Err(e) = self.unify(&handler_ty, inner, clause.body.span) {
                    self.errors.push(e);
                }
                return block_ty;
            }
        }
        self.ctx.add_constraint(TypeConstraint::Equal(block_ty.clone(), handler_ty, span));
        block_ty
    }

    pub(super) fn propagate_try_error(
        &mut self,
        node: rask_ast::NodeId,
        err: &Type,
        ret_err: &Type,
        span: Span,
    ) {
        let src = self.ctx.apply(err);
        let target = self.ctx.apply(ret_err);
        // An error type still open would be settled by the target itself:
        // unified with `any Error`, a `parse<i64>()`'s error became the box
        // instead of the `ParseError` going into one, and nothing boxed it.
        // Wait for the call to say what it is, as for an enum to wrap it in.
        // A union target waits too: unified with the union, a stdlib call's
        // `IoError` became the whole `A | IoError`, and lowering, which reads
        // the call's error to pick the member, found nothing to pick and left
        // the union's member index unwritten. A partly settled error
        // (`Gen<_>` from a generic call) waits as well: compared with the
        // union before its argument is known, it matched no member.
        let erasing = matches!(target, Type::InterfaceObject { .. });
        let union = matches!(target, Type::Union(_));
        if Self::contains_type_var(&src) && (erasing || union || self.wrap_candidate(&target)) {
            self.pending_try_errors.push((node, src, target, span));
            return;
        }
        self.settle_try_error(node, &src, &target, span);
    }

    /// Decide one `try` site's error propagation, source type in hand.
    fn settle_try_error(&mut self, node: rask_ast::NodeId, src: &Type, target: &Type, span: Span) {
        if self.try_wrap_error(node, src, target, span) {
            return;
        }
        // ER32: leaving into `any I` boxes the error, which is a coercion
        // with a direction; unification would refuse it.
        let boxes = match (self.resolve_named(&self.ctx.apply(target)), self.resolve_named(&self.ctx.apply(src))) {
            (Type::InterfaceObject { interface_name, decl, args }, error @ (Type::Named(_) | Type::Generic { .. })) => {
                crate::interfaces::implements_interface_object(&self.types, &error, &interface_name, decl, &args)
            }
            _ => false,
        };
        if !boxes && self.unify(src, target, span).is_err() {
            let inner_err = self.fmt_ty(&self.ctx.apply(src));
            let outer_err = self.fmt_ty(&self.ctx.apply(target));
            self.errors.push(TypeError::TryErrorMismatch { inner_err, outer_err, span });
            return;
        }
        // ER32: a concrete error leaving into `any I` is boxed there.
        if let Type::InterfaceObject { interface_name, decl, args } = self.ctx.apply(target) {
            let error = self.ctx.apply(src);
            if !matches!(error, Type::InterfaceObject { .. }) {
                let boxed = super::type_defs::BoxedAs {
                    interface: self.types.interface_symbol(&interface_name, decl),
                    decl: decl,
                    args: args.clone(),
                    package: self.boxing_package(span),
                };
                self.erased_try_errors.insert(node, super::type_defs::ErasedError { error, boxed });
            }
        }
    }

    /// Could this error type wrap something? True for an enum with at least one
    /// single-payload variant — the only shape ER31a can target.
    fn wrap_candidate(&self, ty: &Type) -> bool {
        let Type::Named(id) = ty else { return false };
        matches!(self.types.get(*id), Some(rask_types::TypeDef::Enum { variants, .. })
            if variants.iter().any(|(_, payload)| payload.len() == 1))
    }

    /// Settle the `try` sites that were waiting on their source error type.
    /// Runs after constraint solving, so a method call's real error type is in.
    pub(super) fn resolve_pending_try_wraps(&mut self) {
        for (node, src, target, span) in std::mem::take(&mut self.pending_try_errors) {
            let src = self.ctx.apply(&src);
            let target = self.ctx.apply(&target);
            self.settle_try_error(node, &src, &target, span);
        }
    }

    /// ER31a: can this `try` hand its error to the enclosing function by wrapping
    /// it in a variant of the function's error enum? The enum analogue of ER31's
    /// subset check — `StoreError` reaches an `ApiError` return because
    /// `ApiError.Store(StoreError)` is the one variant shaped to hold it.
    ///
    /// Records the variant for both backends and returns true when it applies.
    /// Two candidate variants is a compile error, not a coin flip.
    fn try_wrap_error(
        &mut self,
        node: rask_ast::NodeId,
        src: &Type,
        target: &Type,
        span: Span,
    ) -> bool {
        let src = self.ctx.apply(src);
        let target = self.ctx.apply(target);
        let mut variants = self.types.error_wrap_variants(&src, &target);
        if variants.is_empty() {
            variants = self.wrap_variants_with_holes(&src, &target, span);
        }
        match variants.len() {
            0 => false,
            1 => {
                // The interpreter files enum values under the merged name.
                let enum_name = format!("{}", self.types.resolve_type_names(&target));
                self.error_wraps.insert(
                    node,
                    rask_types::ErrorWrap { enum_ty: target.clone(), enum_name, variant: variants[0].clone() },
                );
                true
            }
            _ => {
                self.errors.push(TypeError::AmbiguousErrorWrap {
                    inner_err: self.fmt_ty(&src),
                    outer_err: self.fmt_ty(&target),
                    variants,
                    span,
                });
                // Reported — don't also report a plain mismatch on the same site.
                true
            }
        }
    }

    /// The variants of the error enum `target` whose payload `src` can become
    /// once its open type arguments settle: `try give(5)` propagates a
    /// `Gen<_>` whose argument is still a literal's variable, and only
    /// `G(Gen<i64>)` can hold it. One such variant settles `src` to its
    /// payload, the way a union member is picked.
    fn wrap_variants_with_holes(&mut self, src: &Type, target: &Type, span: Span) -> Vec<String> {
        if matches!(src, Type::Var(_)) || self.fits_with_holes(target, src) {
            return Vec::new();
        }
        let Type::Named(id) = target else { return Vec::new() };
        let Some(rask_types::TypeDef::Enum { variants, .. }) = self.types.get(*id) else { return Vec::new() };
        let fits: Vec<(String, Type)> = variants
            .clone()
            .into_iter()
            .filter(|(_, payload)| payload.len() == 1)
            .map(|(name, payload)| (name, self.resolve_named(&payload[0])))
            .filter(|(_, payload)| self.fits_with_holes(payload, src))
            .collect();
        if let [(_, payload)] = fits.as_slice() {
            let payload = payload.clone();
            if self.unify(src, &payload, span).is_err() {
                return Vec::new();
            }
        }
        fits.into_iter().map(|(name, _)| name).collect()
    }

    /// The declared type of `field` on the annotation `get<A>()` names, when
    /// `object` is such a call (type.annotations/AN6). `None` for anything else.
    ///
    /// An unknown field errors here rather than falling through, so the message
    /// names the annotation instead of blaming a missing method on a value that
    /// was never going to exist.
    fn annotation_projection_type(&mut self, object: &Expr, field: &str, span: Span) -> Option<Type> {
        let ExprKind::MethodCall { object: item, method, type_args, .. } = &object.kind else { return None };
        if method != "get" {
            return None;
        }
        let written = type_args.as_ref()?.first()?;
        let (id, _) = self.types.annotation_at(written, object.span)?;
        let name = written.to_string();
        let item_ty = match &item.kind {
            ExprKind::Ident(n) => self.lookup_local(n),
            _ => Some(self.infer_expr(item)),
        };
        if let Some(item_ty) = item_ty {
            self.check_unrolled_reflect_item(item, &item_ty, method, object.span);
        }
        let fields = match self.types.get(id) {
            Some(TypeDef::Struct { fields, .. }) => fields.clone(),
            _ => return Some(Type::Error),
        };
        match fields.iter().find(|(n, _)| n == field) {
            Some((_, ty)) => Some(ty.clone()),
            None => {
                self.errors.push(TypeError::BadAnnotation {
                    name: name.clone(),
                    problem: format!("no field `{}` to read", field),
                    fix: format!(
                        "fields: {}",
                        fields.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                    why: "an annotation read names one of the fields the declaration lists — there is no value to look anything else up on [type.annotations/AN6]",
                    span,
                });
                Some(Type::Error)
            }
        }
    }

    /// The field name in `value.(expr)` when the source spells it out: a string
    /// literal, or a `comptime { … }` block whose value is one. Read off the
    /// syntax — this pass has no comptime evaluator, and doesn't need one for
    /// the shapes a reader actually writes.
    /// Whether `expr` is a shape whose value the compiler will know, and so
    /// can name a field in `value.(expr)`.
    ///
    /// The list is MIR's `comptime_field_name`, which is what does the rewrite:
    /// a string literal, a `comptime { … }` block, a `let` bound to either, or
    /// a `comptime for` binding's `.name`/`.serial_name`/`.type_name`. The last
    /// of those only resolves when the loop unrolls, so it's accepted here on
    /// its shape and settled in lowering.
    pub(super) fn comptime_field_name_shape(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::String(_) | ExprKind::Comptime { .. } => true,
            ExprKind::Ident(name) => self.is_comptime_string(name),
            ExprKind::Field { field, .. } => {
                matches!(field.as_str(), "name" | "serial_name" | "type_name")
            }
            _ => false,
        }
    }

    fn literal_field_name(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::String(s) => Some(s.clone()),
            ExprKind::Comptime { body } => match body.as_slice() {
                [Stmt { kind: StmtKind::Expr(e), .. }] => Self::literal_field_name(e),
                _ => None,
            },
            _ => None,
        }
    }

    /// `item.has<A>()`, `item.get<A>()` and `item.is<T>()` on a `FieldInfo`
    /// or `ParamInfo` are answered while a `comptime for` unrolls: the item is
    /// a fact about one iteration, not a value with the answer inside it. So
    /// the receiver has to be an enclosing `comptime for` binding. Anywhere
    /// else — an ordinary `for` over `reflect.fields<T>()`, a `Vec` element —
    /// native has nothing to fold and the call has no body to run.
    fn check_unrolled_reflect_item(&mut self, item: &Expr, item_ty: &Type, method: &str, span: Span) {
        if let ExprKind::Ident(n) = &item.kind {
            let defined_in = self.local_types.iter().rposition(|scope| scope.contains_key(n));
            if defined_in.is_some_and(|d| self.comptime_for_bindings.contains(&(n.clone(), d))) {
                return;
            }
        }
        // The receiver's type is often still open here — an ordinary `for`
        // over `reflect.fields<T>()` binds a variable solved later.
        self.pending_reflect_items.push((item_ty.clone(), method.to_string(), span));
    }

    pub(super) fn check_reflect_items(&mut self) {
        use rask_types::LangItem;
        for (ty, method, span) in std::mem::take(&mut self.pending_reflect_items) {
            let ty = self.ctx.apply(&ty);
            let info = if self.types.is_lang(&ty, LangItem::FieldInfo) {
                "FieldInfo"
            } else if self.types.is_lang(&ty, LangItem::ParamInfo) {
                "ParamInfo"
            } else {
                continue;
            };
            self.errors.push(TypeError::ReflectItemNotUnrolled { info, method, span });
        }
    }

    pub(super) fn check_field_access(&mut self, object: &Expr, field: &str, span: Span) -> Type {
        // AN6/AN8: `item.get<A>().weight` — the one legal shape for `get`. The
        // field's type comes straight from the annotation's declaration, and
        // the receiver is deliberately not checked: reaching `check_method_call`
        // for a `get<A>()` means it wasn't projected, which AN8 rejects.
        if let Some(ty) = self.annotation_projection_type(object, field, span) {
            return ty;
        }

        // Primitive type constants: u64.MAX, i32.MIN, etc.
        if let Some(name) = object.name() {
            if let Some(ty) = self.primitive_type_constant(name, field) {
                return ty;
            }

            // `io.IoError` — a type reached through the module that exports
            // it, which is what IM1 asks for. Only *method* calls through a
            // module were handled, so this was an ordinary field access on a
            // name with no type: `io.IoError.BrokenPipe` came back as an open
            // variable, MIR read the last segment as a field, warned, defaulted
            // it to `i64` and the program segfaulted (#1108).
            //
            // The head isn't checked against a module list — `import http as
            // h` gives a name no list knows, and what a type is reached through
            // says nothing about which type it is. What it must not be is a
            // local, or a type that already answers to this field:
            // `Method.Patch` is a variant of `Method`, and there is a `Patch`
            // type in scope for it to be mistaken for.
            if let Some(type_id) = self.module_member_type(object, field) {
                return Type::Named(type_id);
            }
            if let Some(ty) = self.no_such_module_member(object, field, span) {
                return ty;
            }
            if let Some(pkg) = self.package_named_by(object) {
                if let Some(type_id) = self.types.package_type(pkg, field) {
                    return Type::Named(type_id);
                }
            }
            if self.lookup_local(name).is_none() && !self.type_owns_member(name, field) {
                if let Some(type_id) = self.types.get_type_id(field) {
                    if self.types.get(type_id).is_some() {
                        return Type::Named(type_id);
                    }
                }
            }

            // `Error.NotFound` — the interface has no variants (#1095). Without
            // this the name handed back an open type variable, which then
            // unified with whatever the surrounding code wanted, so any
            // spelling at all type-checked and the two backends disagreed
            // about what it meant at runtime.
            if name == "Error"
                && self.types.get_type_id("Error").map_or(true, |id| {
                    matches!(self.types.get(id), Some(rask_types::TypeDef::Interface { .. }))
                })
            {
                self.errors.push(TypeError::ErrorInterfaceMember {
                    member: field.to_string(),
                    span,
                });
                return Type::Error;
            }
        }

        let obj_ty_raw = self.infer_expr(object);
        let obj_ty = self.resolve_named(&obj_ty_raw);
        // `p.x` through a raw pointer needs `unsafe`; the solver may only
        // learn that `p` is one later, so the site's flag goes where it reads.
        if matches!(self.ctx.apply(&obj_ty), Type::RawPtr(_) | Type::Var(_)) {
            self.ptr_method_sites.insert(span, self.in_unsafe);
        }
        if matches!(self.ctx.apply(&obj_ty), Type::RawPtr(_)) {
            self.unsafe_ops.push((span, super::UnsafeCategory::PointerDeref));
        }

        // UN2: union field reads require unsafe (UN3: writes are safe)
        if !self.in_assign_target {
            if let Type::Named(type_id) = &obj_ty {
                if let Some(TypeDef::Union { .. }) = self.types.get(*type_id) {
                    self.unsafe_ops.push((span, super::UnsafeCategory::UnionFieldAccess));
                    if !self.in_unsafe {
                        self.errors.push(TypeError::UnsafeRequired {
                            operation: "union field access".to_string(),
                            span,
                        });
                    }
                }
            }
        }

        // Answer now when the receiver's type is already known, instead of
        // handing back a variable and a constraint for later.
        //
        // `resolve_field` re-adds the constraint itself when the receiver is
        // still open, so the deferred case is unchanged — but a field on a type
        // the checker already knows shouldn't have to wait. It did, and a
        // pattern checked against such a field saw a variable:
        //
        //     match self.current {          // self.current is a `Token`
        //         Number(n) => "{n}"        // `n` had no type (#1026)
        //     }
        //
        // The variant lookup needs the scrutinee to name its enum, and the
        // scrutinee only named one after solving — by which time the pattern
        // had already bound `n` to a fresh variable.
        let field_ty = self.ctx.fresh_var();
        let self_type = self.current_self_type.clone();
        match self.resolve_field(obj_ty, field.to_string(), field_ty.clone(), span, self_type) {
            Ok(_) => self.ctx.apply(&field_ty),
            Err(e) => {
                self.errors.push(e);
                Type::Error
            }
        }
    }

    /// The type a path names, when it is a type it names: `IoError`, or
    /// `io.IoError` reached through the module that exports it (#1108).
    ///
    /// The head of the qualified form isn't checked against a module list —
    /// `import http as h` gives a name no list knows. It must name no local,
    /// and no type that already answers to this member, so `Method.Patch` stays
    /// a variant of `Method` rather than becoming the `Patch` type.
    fn path_type_id(&self, e: &Expr) -> Option<rask_types::TypeId> {
        match &e.kind {
            ExprKind::Ident(n) => self.types.get_type_id(n),
            ExprKind::GenericName { name, .. } if self.lookup_local(name).is_none() => self.types.get_type_id(name),
            ExprKind::Type(TypeExpr::Declared { id, .. }) => Some(rask_types::TypeId(*id)),
            ExprKind::Field { object, field, .. } => {
                if let Some(id) = self.module_member_type(object, field) {
                    return Some(id);
                }
                if let Some(pkg) = self.package_named_by(object) {
                    return self.types.package_type(pkg, field);
                }
                let head = object.name()?;
                if self.lookup_local(head).is_some() || self.type_owns_member(head, field) {
                    return None;
                }
                self.types.get_type_id(field)
            }
            _ => None,
        }
    }

    /// The dependency `head` names, when the resolver bound it to one.
    pub(super) fn package_named_by(&self, head: &Expr) -> Option<rask_resolve::PackageId> {
        let sym = self.resolved.resolutions.get(&head.id)?;
        match self.resolved.symbols.get(*sym).map(|s| &s.kind) {
            Some(SymbolKind::ExternalPackage { package_id }) => Some(*package_id),
            _ => None,
        }
    }

    /// `time.Duration`: the type a stdlib module exports, when `head` is a
    /// module the resolver bound (an alias counts). The module's declaration,
    /// never the program's type of the same name (#1470).
    fn module_member_type(&self, head: &Expr, member: &str) -> Option<rask_types::TypeId> {
        self.types.module_type_id(self.module_named_by(head)?, member)
    }

    /// `http.Nonexistent`: a field through a stdlib module that names neither
    /// a type it exports nor a function (those were answered before this).
    /// Reported here; left open, the name reached lowering as a variable.
    fn no_such_module_member(&mut self, head: &Expr, member: &str, span: Span) -> Option<Type> {
        let module = self.module_named_by(head)?;
        // `env`, `core`, `cfg` have no `.rk` file and are answered by name.
        if rask_stdlib::modules::is_compiler_module(module) {
            return None;
        }
        self.errors.push(TypeError::NoSuchModuleMember {
            module: module.to_string(),
            member: member.to_string(),
            available: module_members(module),
            span,
        });
        Some(Type::Error)
    }

    /// The stdlib module `head` names, by what the resolver bound it to: its
    /// own name or an `import m as alias`. `None` when a local shadows it.
    fn module_named_by(&self, head: &Expr) -> Option<&'static str> {
        let name = head.name()?;
        if self.local_shadows_namespace(name) {
            return None;
        }
        let &sym = self.resolved.resolutions.get(&head.id)?;
        let SymbolKind::BuiltinModule { module } = &self.resolved.symbols.get(sym)?.kind else {
            return None;
        };
        Some(module.name())
    }

    /// Does a declared type named `name` have a variant or field called
    /// `member`? Asked of the head of a two-segment path, to tell
    /// `Method.Patch` — a variant — from `io.IoError`, a type reached through
    /// the module that exports it.
    fn type_owns_member(&self, name: &str, member: &str) -> bool {
        let Some(id) = self.types.get_type_id(name) else { return false };
        match self.types.get(id) {
            Some(TypeDef::Enum { variants, .. }) => variants.iter().any(|(n, _)| n == member),
            Some(TypeDef::Struct { fields, .. }) => fields.iter().any(|(n, _)| n == member),
            _ => false,
        }
    }

    /// type.primitives/NT1 — `ZERO`, `ONE`, `MIN`, `MAX` on every numeric type,
    /// plus the float-only `EPSILON`/`NAN`/`INFINITY`.
    ///
    /// The constant has the type it names: `i32.MAX` is an `i32`. Handing back
    /// `UnresolvedNamed("i32")` instead meant nothing downstream could see a
    /// number there, so `i32.MAX == 2147483647` failed with "no method `eq`
    /// found for type `i32`".
    pub(super) fn primitive_type_constant(&self, type_name: &str, field: &str) -> Option<Type> {
        // Exists exactly when the backends can produce its value.
        self.types.target().numeric_constant(type_name, field)?;
        Some(match type_name {
            "u8" => Type::U8,
            "u16" => Type::U16,
            "u32" => Type::U32,
            "u64" => Type::U64,
            "u128" => Type::U128,
            "usize" => Type::Usize,
            "i8" => Type::I8,
            "i16" => Type::I16,
            "i32" => Type::I32,
            "i64" => Type::I64,
            "i128" => Type::I128,
            "isize" => Type::Isize,
            "f32" => Type::F32,
            "f64" => Type::F64,
            _ => return None,
        })
    }

    /// A symbol's type, with its own type parameters in scope while it parses.
    ///
    /// A callee's signature is parsed here — at the *call site* — so without
    /// this the scope in effect is the caller's, and a parameter named like a
    /// real type resolves to that type: `func first<Output>(…)` was read as the
    /// stdlib's `os.Output` from every call, and the argument mismatched
    /// against a type nobody wrote (#915). Wrapping rather than pushing inline
    /// because the scope has to come back off on every path out, and there are
    /// a dozen.
    pub(super) fn get_symbol_type(&mut self, sym_id: SymbolId) -> Type {
        let callee_params: Vec<String> =
            self.fn_type_params.get(&sym_id).cloned().unwrap_or_default();
        // The caller's parameters are out of scope too: a callee written
        // against the real `os.Output` called from inside `func f<Output>` is
        // still the real one.
        let caller = self.types.isolate_type_params();
        let _ = self.types.push_type_params(callee_params);
        // Its signature names types the way its own package does: a library's
        // `func check() -> void or SchemaError` means the library's type
        // whether or not the caller imported that name.
        let declared_at = self.resolved.symbols.get(sym_id).map(|s| s.span);
        let ty = match declared_at {
            Some(span) => self.in_code_at(span, |this| this.get_symbol_type_scoped(sym_id)),
            None => self.get_symbol_type_scoped(sym_id),
        };
        self.types.restore_type_params(caller);
        ty
    }

    fn get_symbol_type_scoped(&mut self, sym_id: SymbolId) -> Type {
        if let Some(ty) = self.symbol_types.get(&sym_id) {
            return ty.clone();
        }

        if let Some(sym) = self.resolved.symbols.get(sym_id) {
            match &sym.kind {
                SymbolKind::Function { ret_ty, params, .. } => {
                    let param_types: Vec<_> = params
                        .iter()
                        .filter_map(|pid| {
                            // A parameter whose type doesn't resolve stays in the
                            // list as `Error`: dropping it would make every call
                            // look like it passes one argument too many, on top
                            // of the error the signature already got.
                            self.resolved.symbols.get(*pid).and_then(|p| {
                                let mode = match p.kind {
                                    SymbolKind::Parameter { is_take, is_mutate, .. } => {
                                        ParamMode::from_flags(is_take, is_mutate)
                                    }
                                    _ => ParamMode::Borrow,
                                };
                                p.ty.as_ref().map(|t| FnParam {
                                    mode,
                                    ty: resolve_type_expr(t, &self.types).unwrap_or(Type::Error),
                                })
                            })
                        })
                        .collect();
                    let ret = ret_ty
                        .as_ref()
                        .map(|t| resolve_type_expr(t, &self.types).unwrap_or(Type::Error))
                        .unwrap_or(Type::Unit);
                    return Type::Fn {
                        params: param_types,
                        ret: Box::new(ret),
                    };
                }
                SymbolKind::ExternFunction { params, ret_ty, .. } => {
                    let param_types: Vec<_> = params
                        .iter()
                        .filter_map(|p| resolve_type_expr(p, &self.types).ok())
                        .collect();
                    let ret = ret_ty
                        .as_ref()
                        .and_then(|t| resolve_type_expr(t, &self.types).ok())
                        .unwrap_or(Type::Unit);
                    if let Some(view) = self.context_view(&sym.name, param_types.clone(), ret.clone()) {
                        return view;
                    }
                    return Type::fn_borrowing(param_types, ret);
                }
                SymbolKind::Variable { .. } | SymbolKind::Constant { .. } | SymbolKind::Parameter { .. } => {
                    if let Some(ty_str) = &sym.ty {
                        if let Ok(ty) = resolve_type_expr(ty_str, &self.types) {
                            return ty;
                        }
                    }
                }
                SymbolKind::Struct { .. } => {
                    if let Some(type_id) = self.types.get_type_id(&sym.name) {
                        return Type::Named(type_id);
                    }
                }
                SymbolKind::Enum { .. } => {
                    if let Some(type_id) = self.types.get_type_id(&sym.name) {
                        return Type::Named(type_id);
                    }
                }
                // A nominal newtype names its own type, as a struct does: the
                // receiver of `Money.zero()`. Left a fresh variable, the call
                // had no type to look `zero` up on, and its result took
                // whatever the context wanted (#2004). `Money(5)` is a
                // constructor call and never asks for this.
                SymbolKind::TypeAlias { .. } => {
                    if let Some(type_id) = self.types.get_type_id(&sym.name) {
                        if matches!(self.types.get(type_id), Some(TypeDef::NominalAlias { .. })) {
                            return Type::Named(type_id);
                        }
                    }
                }
                SymbolKind::EnumVariant { enum_id } => {
                    if let Some(enum_sym) = self.resolved.symbols.get(*enum_id) {
                        let type_id = if enum_sym.span == Span::new(0, 0) {
                            match enum_sym.name.as_str() {
                                "Result" => self.types.get_result_type_id(),
                                "Option" => self.types.get_option_type_id(),
                                _ => None,
                            }
                        } else {
                            self.types.get_type_id(&enum_sym.name)
                        };

                        if let Some(id) = type_id {
                            let variant_fields = self.types.get(id).and_then(|def| {
                                if let TypeDef::Enum { variants, .. } = def {
                                    variants.iter()
                                        .find(|(n, _)| n == &sym.name)
                                        .map(|(_, fields)| fields.clone())
                                } else {
                                    None
                                }
                            });

                            if let Some(fields) = variant_fields {
                                if fields.is_empty() {
                                    return Type::Named(id);
                                } else {
                                    let (param_types, ret_type) = if Some(id) == self.types.get_result_type_id() {
                                        let t_var = self.ctx.fresh_var();
                                        let e_var = self.ctx.fresh_var();
                                        let params = match sym.name.as_str() {
                                            "Ok" => vec![t_var.clone()],
                                            "Err" => vec![e_var.clone()],
                                            _ => fields.clone(),
                                        };
                                        let ret = Type::Result {
                                            ok: Box::new(t_var),
                                            err: Box::new(e_var),
                                        };
                                        (params, ret)
                                    } else if Some(id) == self.types.get_option_type_id() {
                                        let t_var = self.ctx.fresh_var();
                                        let params = if sym.name == "Some" {
                                            vec![t_var.clone()]
                                        } else {
                                            vec![]
                                        };
                                        let ret = Type::option(t_var);
                                        (params, ret)
                                    } else {
                                        // A generic enum takes its type args from
                                        // the payload: `GrowError.Full(item)` writes
                                        // no `<…>`, so each declared parameter gets
                                        // a fresh variable the argument then binds.
                                        // Typing the result as bare `Named(id)`
                                        // dropped them, and the value never matched
                                        // the declared `void or GrowError<Item>` —
                                        // so no generic error type could be returned
                                        // at all (#666).
                                        let params = self.enum_type_params(id);
                                        if params.is_empty() {
                                            let instantiated = self.instantiate_type_vars(&fields);
                                            (instantiated, Type::Named(id))
                                        } else {
                                            let fresh: Vec<Type> =
                                                params.iter().map(|_| self.ctx.fresh_var()).collect();
                                            let subst: std::collections::HashMap<&str, Type> = params
                                                .iter()
                                                .map(|p| p.as_str())
                                                .zip(fresh.iter().cloned())
                                                .collect();
                                            let instantiated: Vec<Type> = fields
                                                .iter()
                                                .map(|f| Self::substitute_type_params(f, &subst))
                                                .collect();
                                            let ret = Type::Generic {
                                                base: id,
                                                args: fresh
                                                    .into_iter()
                                                    .map(|t| rask_types::GenericArg::Type(Box::new(t)))
                                                    .collect(),
                                            };
                                            (instantiated, ret)
                                        }
                                    };

                                    return Type::fn_taking(param_types, ret_type);
                                }
                            } else {
                                return Type::Named(id);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let var = self.ctx.fresh_var();
        self.symbol_types.insert(sym_id, var.clone());
        var
    }

    /// Check that a match on an enum or `T or E` result covers all branches.
    ///
    /// A guarded arm covers nothing: its guard can be false, and then the
    /// value goes on to the arms below. Counting it let `match n { x if x > 5
    /// => … }` through the checker, to stop at runtime with "no matching arm"
    /// (#1402).
    fn check_match_exhaustiveness(&mut self, scrutinee_ty: &Type, arms: &[MatchArm], span: Span) {
        if arms.iter().any(|a| self.misshapen_patterns.contains(&a.pattern.id)) {
            return;
        }
        let guarded = arms.iter().any(|a| a.guard.is_some());
        let unguarded: Vec<&Pattern> = arms.iter().filter(|a| a.guard.is_none()).map(|a| &a.pattern).collect();
        if let Some(gap) = self.exhaustiveness_gap(scrutinee_ty, &unguarded, guarded, span) {
            self.errors.push(gap);
        }
    }

    /// A `let` pattern with no `else` that some value of `init_ty` gets past:
    /// `let Circle(r) = shape` on a `Shape` that also has `Square`.
    pub(super) fn reject_refutable_let(&mut self, pattern: &Pattern, init_ty: &Type, span: Span) {
        if matches!(self.ctx.apply(init_ty), Type::Var(_)) {
            self.solve_constraints();
        }
        if matches!(self.ctx.apply(init_ty), Type::Var(_) | Type::Error) {
            return;
        }
        let Some(gap) = self.exhaustiveness_gap(init_ty, &[pattern], false, span) else { return };
        let missing = match gap {
            TypeError::NonExhaustiveMatch { missing, .. } => missing,
            TypeError::MatchNeedsWildcard { ty, .. } => vec![format!("another `{}`", ty)],
            other => return self.errors.push(other),
        };
        self.errors.push(TypeError::LetPatternCanFail { missing, span });
    }

    /// A guard whose `else` can't run, or that picks a branch of an optional
    /// or a result: `??` and `catch` handle those inline, with the exit
    /// written out and the payload bound (ctrl.flow/CF14).
    pub(super) fn reject_needless_guard(&mut self, pattern: &Pattern, init_ty: &Type, else_span: Span, span: Span) {
        if matches!(self.ctx.apply(init_ty), Type::Var(_)) {
            self.solve_constraints();
        }
        let ty = self.ctx.apply(init_ty);
        if matches!(ty, Type::Var(_) | Type::Error) {
            return;
        }
        let (named, binding) = match &pattern.kind {
            PatternKind::TypePat { ty: TypeExpr::NoneType, binding } => (Some(Type::None), binding.clone()),
            PatternKind::TypePat { ty, binding } => (resolve_type_expr(ty, &self.types).ok(), binding.clone()),
            PatternKind::Ident(name) if self.type_test_patterns.contains_key(&pattern.id) => {
                (self.pattern_type_name(name), None)
            }
            _ => (None, None),
        };
        if let (Some(named), Type::Result { ok, err }) = (named, &ty) {
            let optional = matches!(**err, Type::None);
            let ok = super::check_pattern::normalize_type(&self.ctx.apply(ok), &self.types);
            let picks_value = super::check_pattern::normalize_type(&named, &self.types) == ok;
            self.errors.push(TypeError::GuardPicksBranch {
                ty: named,
                binding,
                optional,
                picks_value,
                span: pattern.span,
            });
            return;
        }
        if self.exhaustiveness_gap(init_ty, &[pattern], false, span).is_some() {
            return;
        }
        let binding = match &pattern.kind {
            PatternKind::Ident(n) if n.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') => Some(n.clone()),
            _ => None,
        };
        let shape = match &ty {
            Type::Result { err, .. } if matches!(**err, Type::None) => super::errors::TwoBranch::Optional,
            Type::Result { .. } => super::errors::TwoBranch::Result,
            _ => super::errors::TwoBranch::Neither,
        };
        self.errors.push(TypeError::GuardNeverFails { binding, shape, else_span });
    }

    /// The error for `patterns` leaving some value of `scrutinee_ty` unmatched,
    /// or `None` when they cover it. `guarded` says arms were left out for
    /// having a guard, which the message mentions.
    fn exhaustiveness_gap(
        &mut self,
        scrutinee_ty: &Type,
        patterns: &[&Pattern],
        guarded: bool,
        span: Span,
    ) -> Option<TypeError> {
        let resolved = self.ctx.apply(scrutinee_ty);

        // ER30: exhaustiveness check for `T or E` result matches.
        // Collect required coverage: ok type + all error leaf types.
        if matches!(resolved, Type::Result { .. }) {
            // Every branch the value could actually be. A flat `T? or E` has
            // three (`T`, `none`, `E`) — the layers are matched apart, not
            // collapsed (OPT30).
            let leaves = super::check_pattern::two_branch_leaves(
                &mut self.ctx,
                &self.types,
                &resolved,
            );

            // Arms are compared with the branches as resolved types, not by
            // spelling: the checker has already turned the result's `usize`
            // into `u64`, and a `usize as n` arm has to count for it (#1385).
            let mut has_wildcard = false;
            let mut covered = vec![false; leaves.len()];
            let mut variants_hit: std::collections::HashMap<
                rask_types::TypeId,
                std::collections::HashSet<String>,
            > = std::collections::HashMap::new();
            for pattern in patterns {
                self.collect_result_covered(
                    pattern, &leaves, &mut covered, &mut variants_hit, &mut has_wildcard,
                );
            }

            if has_wildcard {
                return None;
            }

            // An error enum is covered by an arm per variant as well as by
            // naming it: `JoinError.Panicked(msg)` covers a `JoinError` that
            // has no other variant.
            for (leaf, hit_leaf) in leaves.iter().zip(covered.iter_mut()) {
                let (Type::Named(id) | Type::Generic { base: id, .. }) = leaf else { continue };
                let Some(TypeDef::Enum { variants, .. }) = self.types.get(*id) else { continue };
                let Some(hit) = variants_hit.get(id) else { continue };
                if variants.iter().all(|(v, _)| hit.contains(v)) {
                    *hit_leaf = true;
                }
            }

            let missing: Vec<String> = leaves
                .iter()
                .zip(&covered)
                .filter(|(_, c)| !**c)
                .map(|(t, _)| self.fmt_ty(t))
                .collect();

            if !missing.is_empty() {
                return Some(TypeError::NonExhaustiveMatch { missing, guarded, span });
            }
            return None;
        }

        // A scrutinee whose values can't be listed — an integer, a float, a
        // string, a char — needs a wildcard, because no set of arms covers it.
        // Nothing checked that, and the two backends did different things with
        // what fell through: native produced no value at all and carried on,
        // the interpreter panicked with "no matching arm" (#1090).
        //
        //     func pick(x: i32) -> string {
        //         return match x { 1 => "one", 2 => "two" }
        //     }
        //     pick(9)   native: prints nothing, exit 0
        //               interp: panic, exit 101
        if Self::match_needs_wildcard(&resolved) || matches!(resolved, Type::Var(_)) {
            let mut has_wildcard = false;
            for pattern in patterns {
                self.collect_open_pattern(pattern, &mut has_wildcard);
            }
            if has_wildcard {
                return None;
            }
            // An unsuffixed literal scrutinee — `let x = 5` — has no type until
            // defaults land, and that is the case this check is for. Ask again
            // after solving rather than guessing now.
            if matches!(resolved, Type::Var(_)) {
                self.pending_match_wildcards.push((resolved, guarded, span));
                return None;
            }
            return Some(TypeError::MatchNeedsWildcard {
                ty: self.fmt_ty(&resolved),
                guarded,
                span,
            });
        }

        // A tuple, a struct, an enum and a bool are taken apart: each arm is
        // a row of patterns, one per part, and the gap is a value no row
        // matches. A part's own parts are columns too, so `Point(x: 0, y)`
        // tests `x` and doesn't cover every `Point`.
        let rows: Vec<Vec<&Pattern>> = patterns.iter().map(|p| vec![*p]).collect();
        let resolved = self.resolve_named(&resolved);
        let missing: Vec<String> = match self.columns_of(&resolved) {
            Columns::Opaque => return None,
            // Every variant left out, not only the first.
            Columns::Enum(variants) => variants
                .iter()
                .filter_map(|(v, payload)| self.variant_gap(&rows, &resolved, v, payload, &[]))
                .map(|mut witness| witness.remove(0))
                .collect(),
            _ => self
                .rows_gap(&rows, std::slice::from_ref(&resolved))
                .map(|mut witness| vec![witness.remove(0)])
                .unwrap_or_default(),
        };
        if missing.is_empty() {
            return None;
        }
        Some(TypeError::NonExhaustiveMatch { missing, guarded, span })
    }

    /// `b.(comptime { … })` blocks, once their value has a type.
    pub(super) fn validate_pending_comptime_field_names(&mut self) {
        for (ty, span) in std::mem::take(&mut self.pending_comptime_field_names) {
            let ty = self.ctx.apply(&ty);
            // `Error` has already been reported as something else, and `Unit`
            // is a block that ends in a statement — CT53's own "has to be
            // knowable" error covers that shape.
            if matches!(ty, Type::String | Type::Error | Type::Unit | Type::Var(_)) {
                continue;
            }
            self.errors.push(TypeError::ComptimeFieldNameNotString {
                ty: self.fmt_ty(&ty),
                span,
            });
        }
    }

    /// The deferred half: matches whose scrutinee settled into a number, a
    /// string or a char after the body was walked.
    pub(super) fn validate_pending_match_wildcards(&mut self) {
        for (ty, guarded, span) in std::mem::take(&mut self.pending_match_wildcards) {
            let ty = self.ctx.apply(&ty);
            if Self::match_needs_wildcard(&ty) {
                self.errors.push(TypeError::MatchNeedsWildcard {
                    ty: self.fmt_ty(&ty),
                    guarded,
                    span,
                });
            }
        }
    }

    /// Is this a type whose values no list of arms can exhaust?
    ///
    /// Deliberately a list of the ones that are, not "anything that isn't an
    /// enum". A type variable still being solved, a generic parameter, a struct
    /// with no arms that could match it — all answer "no" and leave the check
    /// to whatever else has something to say, because a wrong "yes" here is a
    /// compile error on code that is fine.
    ///
    /// `bool` is absent on purpose: `true` and `false` are two arms that do
    /// cover it, and the pattern side has no notion of a literal covering a
    /// type, so asking for a wildcard there would reject an exhaustive match.
    fn match_needs_wildcard(ty: &Type) -> bool {
        matches!(
            ty,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                | Type::F32 | Type::F64
                | Type::String | Type::Bytes | Type::Char
        )
    }

    /// A bare name the pattern check found to be a module constant.
    fn is_constant_pattern(&self, p: &Pattern) -> bool {
        matches!(self.pattern_targets.get(&p.id), Some(rask_types::PatternTarget::Constant { .. }))
    }

    /// Does this pattern match anything the arms above it didn't?
    ///
    /// A wildcard does. So does a bare name, which binds rather than tests —
    /// `match n { 1 => …, other => … }` has no gap even though nothing wrote
    /// `_`. A literal, a range and a constructor all test, so none of them
    /// closes the match on their own, and neither does a constant, which
    /// tests one value (type.enums/PM9).
    fn collect_open_pattern(&self, pattern: &Pattern, has_wildcard: &mut bool) {
        match &pattern.kind {
            PatternKind::Ident(_) if self.is_constant_pattern(pattern) => {}
            PatternKind::Wildcard | PatternKind::Ident(_) => *has_wildcard = true,
            PatternKind::Or(alts) => {
                for alt in alts {
                    self.collect_open_pattern(alt, has_wildcard);
                }
            }
            _ => {}
        }
    }

    /// `ty` as far as it's known, with a number literal's variable read as
    /// the number it has to become. Such a variable can only ever settle on
    /// a numeric type, so `?`, `!`, `catch` and `try` on it are already
    /// wrong: `let x = 5; if x? { … }` passed as "not known yet" and native
    /// segfaulted reading a tag the `5` doesn't have.
    pub(super) fn settle_number(&self, ty: &Type) -> Type {
        let resolved = self.ctx.apply(ty);
        if let Type::Var(id) = resolved {
            if let Some(kind) = self.ctx.literal_vars.get(&id).copied() {
                return self.ctx.literal_default(id, kind);
            }
        }
        resolved
    }

    /// An `is` test that can't fail: `_`, or a bare name that isn't a variant
    /// and so binds. `c is Blue` on a `Color` with no `Blue` was always true.
    fn reject_irrefutable_test(
        &mut self,
        pattern: &Pattern,
        bindings: &[(String, Type)],
        value_ty: &Type,
        span: Span,
    ) {
        let name = match &pattern.kind {
            PatternKind::Wildcard => "_".to_string(),
            PatternKind::Ident(n) if bindings.iter().any(|(b, _)| b == n) => n.clone(),
            _ => return,
        };
        let ty = self.ctx.apply(value_ty);
        if matches!(ty, Type::Var(_) | Type::Error) {
            return;
        }
        let variants = match &ty {
            Type::Named(id) | Type::Generic { base: id, .. } => match self.types.get(*id) {
                Some(TypeDef::Enum { variants, .. }) => variants.iter().map(|(v, _)| v.clone()).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        self.errors.push(TypeError::PatternVariantMismatch {
            pattern: name,
            scrutinee: ty,
            variants,
            namesake: None,
            span,
        });
    }

    /// `!(x is none)` on a plain `T?`, which `x?` spells. On a flat
    /// `T? or E` it says "a value or an error", which `x?` doesn't.
    fn reject_negated_absence_test(&mut self, operand: &Expr, span: Span) {
        let ExprKind::IsPattern { expr: tested, pattern } = &operand.kind else { return };
        if !matches!(pattern.kind, PatternKind::TypePat { ty: TypeExpr::NoneType, .. }) {
            return;
        }
        let Some(ty) = self.node_types.get(&tested.id).cloned() else { return };
        if !self.ctx.apply(&ty).is_option() {
            return;
        }
        let shown = match &tested.kind {
            ExprKind::Ident(n) => n.clone(),
            _ => "x".to_string(),
        };
        self.errors.push(TypeError::NegatedAbsenceTest { shown, span });
    }

    /// `x is T as v` and bare `x is T` on a plain `T?` are `x? as v` and
    /// `x?` spelled a second way. On a result the type test is the only
    /// spelling, and so it is in a match arm, which has no `?` to reach for.
    fn reject_type_test_on_optional(&mut self, value: &Expr, pattern: &Pattern, value_ty: &Type) {
        let (named, binding) = match &pattern.kind {
            PatternKind::TypePat { ty: TypeExpr::NoneType, .. } => return,
            PatternKind::TypePat { ty, binding } => {
                let Ok(named) = resolve_type_expr(ty, &self.types) else { return };
                (named, binding.clone())
            }
            PatternKind::Ident(name) if !name.contains('.') => {
                let Some(named) = self.pattern_type_name(name) else { return };
                (named, None)
            }
            _ => return,
        };
        let Type::Result { ok, err } = self.ctx.apply(value_ty) else { return };
        if !matches!(*err, Type::None) {
            return;
        }
        let payload = self.ctx.apply(&ok);
        if super::check_pattern::normalize_type(&named, &self.types)
            != super::check_pattern::normalize_type(&payload, &self.types)
        {
            return;
        }
        let shown = match &value.kind {
            ExprKind::Ident(n) => n.clone(),
            _ => "x".to_string(),
        };
        self.errors.push(TypeError::TypeTestOnOptional { shown, binding, span: pattern.span });
    }

    /// Reject `arm` when the arms before it already take every value it
    /// could match (type.enums/PM7). Only two shapes are judged: a
    /// catch-all, and a payload-free test of a variant an earlier unguarded
    /// arm tested the same way. Anything that refines a payload is left alone.
    fn note_arm_reach(&mut self, reach: &mut ArmReach, arm: &MatchArm, bindings: &[(String, Type)]) {
        let span = arm.body.span;
        if let Some(earlier) = &reach.closed_by {
            self.errors.push(TypeError::UnreachableArm { earlier: earlier.clone(), span });
            return;
        }
        if arm.guard.is_some() {
            return;
        }
        match &arm.pattern.kind {
            PatternKind::Wildcard => reach.closed_by = Some("_".to_string()),
            PatternKind::Ident(n) if bindings.iter().any(|(b, _)| b == n) => {
                reach.closed_by = Some(n.clone());
            }
            _ if self.note_value_arm(reach, &arm.pattern, span) => {}
            PatternKind::Ident(n) => {
                // On an `A or B` scrutinee the checker has said which enum the
                // arm names, and `A.X` and `B.X` are different values (#2757).
                let variant = n.rsplit('.').next().unwrap_or(n).to_string();
                let enum_id = match self.pattern_targets.get(&arm.pattern.id) {
                    Some(rask_types::PatternTarget::Variant { enum_id, .. }) => Some(*enum_id),
                    _ => None,
                };
                if !reach.tags.insert((enum_id, variant)) {
                    self.errors.push(TypeError::UnreachableArm { earlier: n.clone(), span });
                }
            }
            _ => {}
        }
    }

    /// An arm whose every alternative is one value, a literal or a constant
    /// (type.enums/PM9). It's dead when each of those values was tested by an
    /// arm above: equal known values, or the same constant by name when its
    /// value isn't known here. False when the arm isn't that shape.
    fn note_value_arm(&mut self, reach: &mut ArmReach, pattern: &Pattern, span: Span) -> bool {
        let alts: Vec<&Pattern> = match &pattern.kind {
            PatternKind::Or(alts) => alts.iter().collect(),
            _ => vec![pattern],
        };
        let mut keys = Vec::with_capacity(alts.len());
        for alt in alts {
            let shown = match &alt.kind {
                PatternKind::Literal(e) => match e.as_literal() {
                    Some(lit) => shown_literal(&lit),
                    None => return false,
                },
                PatternKind::Ident(n) if self.is_constant_pattern(alt) => n.clone(),
                _ => return false,
            };
            keys.push((self.pattern_value(alt), shown));
        }
        let same = |a: &(Option<rask_ast::expr::Literal>, String), b: &(Option<rask_ast::expr::Literal>, String)| {
            (a.0.is_some() && a.0 == b.0) || a.1 == b.1
        };
        let earlier: Vec<&String> = keys
            .iter()
            .filter_map(|k| reach.values.iter().find(|v| same(k, v)).map(|v| &v.1))
            .collect();
        if earlier.len() == keys.len() {
            let shown = earlier.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" | ");
            self.errors.push(TypeError::UnreachableArm { earlier: shown, span });
        }
        reach.values.extend(keys);
        true
    }

    /// The one value a literal or constant pattern matches, when it's known
    /// here.
    fn pattern_value(&self, p: &Pattern) -> Option<rask_ast::expr::Literal> {
        match &p.kind {
            PatternKind::Literal(e) => e.as_literal(),
            PatternKind::Ident(name) if self.is_constant_pattern(p) => {
                if let Some(v) = self.const_value_at(p.id) {
                    return Some(v.clone());
                }
                let (ty, field) = name.split_once('.')?;
                self.types.target().numeric_constant(ty, field)
            }
            _ => None,
        }
    }

    /// E0991: a lowercase name in a `match` arm or an `is` pattern that
    /// names a module constant. It binds and hides the constant, where the
    /// writer meant to compare (type.enums/PM9).
    fn reject_pattern_hiding_constant(&mut self, pattern: &Pattern) {
        match &pattern.kind {
            PatternKind::Ident(n) => {
                if rask_ast::expr::pattern_name_binds(n) && self.hides_constant(pattern) {
                    self.errors.push(TypeError::PatternHidesConstant { name: n.clone(), span: pattern.span });
                }
            }
            PatternKind::Constructor { fields, .. } => {
                for f in fields {
                    self.reject_pattern_hiding_constant(f);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for (_, _, f) in fields {
                    self.reject_pattern_hiding_constant(f);
                }
            }
            PatternKind::Tuple(ps) | PatternKind::Or(ps) => {
                for p in ps {
                    self.reject_pattern_hiding_constant(p);
                }
            }
            PatternKind::TypePat { binding: Some(n), .. } => {
                if self.hides_constant(pattern) {
                    self.errors.push(TypeError::PatternHidesConstant { name: n.clone(), span: pattern.span });
                }
            }
            _ => {}
        }
    }

    /// Does this pattern's name bind over a module constant its own package
    /// declared? The resolver answers, because its scopes know which names
    /// each package sees.
    fn hides_constant(&self, pattern: &Pattern) -> bool {
        self.resolved.patterns_hiding_constants.contains(&pattern.id)
    }

    /// E0992: `x is 3` and `x is MAX` test one value, which `==` spells.
    /// Inside a larger pattern a literal or constant is fine.
    fn reject_value_test(&mut self, value: &Expr, pattern: &Pattern) {
        let shown_value = match &pattern.kind {
            PatternKind::Literal(e) => match e.as_literal() {
                Some(lit) => shown_literal(&lit),
                None => return,
            },
            PatternKind::Ident(n) if self.is_constant_pattern(pattern) => n.clone(),
            _ => return,
        };
        let shown = match &value.kind {
            ExprKind::Ident(n) => n.clone(),
            _ => "x".to_string(),
        };
        self.errors.push(TypeError::ValueTestWithIs { shown, value: shown_value, span: pattern.span });
    }

    /// A value no row matches, one entry per column, or `None` when the rows
    /// cover every value. A tuple or struct column is split into a column per
    /// part, an enum column into one matrix per variant with its payload as
    /// columns, a bool column into `true` and `false`. Anything else (an
    /// integer, a string, an optional) can't be listed, so only a row that
    /// doesn't test that column counts there.
    fn rows_gap<'p>(&self, rows: &[Vec<&'p Pattern>], cols: &[Type]) -> Option<Vec<String>> {
        let Some((first, rest)) = cols.split_first() else {
            return if rows.is_empty() { Some(Vec::new()) } else { None };
        };
        let rows = Self::expand_or(rows);
        if rows.is_empty() {
            return Some(vec!["_".to_string(); cols.len()]);
        }
        let first = self.resolve_named(&self.ctx.apply(first));
        let wild = |p: &Pattern| self.is_wild(p, &first);
        let tails = |keep: &dyn Fn(&Pattern) -> bool| -> Vec<Vec<&'p Pattern>> {
            rows.iter().filter(|r| keep(r[0])).map(|r| r[1..].to_vec()).collect()
        };
        // Nothing tests this column, so splitting it can't find a gap. Also
        // what stops a recursive type from being split forever.
        if rows.iter().all(|r| wild(r[0])) {
            let mut gap = self.rows_gap(&tails(&|_| true), rest)?;
            gap.insert(0, "_".to_string());
            return Some(gap);
        }
        // Each row with its head replaced by `n` patterns, one per part;
        // `None` drops a row whose head can't match.
        let split = |n: usize, parts: &dyn Fn(&'p Pattern) -> Option<Vec<&'p Pattern>>| -> Vec<Vec<&'p Pattern>> {
            rows.iter()
                .filter_map(|r| {
                    let head = if wild(r[0]) { vec![&WILDCARD; n] } else { parts(r[0])? };
                    Some(head.into_iter().chain(r[1..].iter().copied()).collect())
                })
                .collect()
        };
        let then = |parts: Vec<Type>| -> Vec<Type> { parts.into_iter().chain(rest.iter().cloned()).collect() };
        match self.columns_of(&first) {
            Columns::Tuple(parts) => {
                let n = parts.len();
                let rows = split(n, &|p| match &p.kind {
                    PatternKind::Tuple(ps) if ps.len() == n => Some(ps.iter().collect()),
                    _ => None,
                });
                let gap = self.rows_gap(&rows, &then(parts))?;
                let (head, tail) = gap.split_at(n);
                Some(std::iter::once(format!("({})", head.join(", "))).chain(tail.iter().cloned()).collect())
            }
            Columns::Struct(name, fields) => {
                let n = fields.len();
                let rows = split(n, &|p| match &p.kind {
                    // `Point(x, y)` and `Point(x as px)` only bind.
                    PatternKind::Constructor { .. } => Some(vec![&WILDCARD; n]),
                    PatternKind::Struct { fields: given, .. } => Some(
                        fields
                            .iter()
                            .map(|(f, _)| given.iter().find(|(g, _, _)| g == f).map_or(&WILDCARD, |(_, _, p)| p))
                            .collect(),
                    ),
                    _ => None,
                });
                let gap = self.rows_gap(&rows, &then(fields.iter().map(|(_, t)| t.clone()).collect()))?;
                let (head, tail) = gap.split_at(n);
                let shown: Vec<String> = fields.iter().zip(head).map(|((f, _), w)| format!("{f}: {w}")).collect();
                Some(std::iter::once(format!("{name}({})", shown.join(", "))).chain(tail.iter().cloned()).collect())
            }
            Columns::Enum(variants) => {
                variants.iter().find_map(|(v, payload)| self.variant_gap(&rows, &first, v, payload, rest))
            }
            Columns::Bool => ["true", "false"].into_iter().find_map(|value| {
                // A bool constant with a known value covers it like the literal.
                let tests = |p: &Pattern| matches!(self.pattern_value(p),
                    Some(rask_ast::expr::Literal::Bool(b)) if b.to_string() == value);
                let mut gap = self.rows_gap(&tails(&|p| wild(p) || tests(p)), rest)?;
                gap.insert(0, value.to_string());
                Some(gap)
            }),
            Columns::Leaves(leaves) => leaves.iter().enumerate().find_map(|(i, leaf)| {
                let rows: Vec<Vec<&'p Pattern>> = rows
                    .iter()
                    .filter_map(|r| {
                        let head: &'p Pattern = match self.leaf_test(r[0], &leaves, i) {
                            LeafTest::Whole => &WILDCARD,
                            LeafTest::Inside => r[0],
                            LeafTest::Elsewhere => return None,
                        };
                        Some(std::iter::once(head).chain(r[1..].iter().copied()).collect())
                    })
                    .collect();
                let mut gap = self.rows_gap(&rows, &then(vec![leaf.clone()]))?;
                gap[0] = if gap[0] == "_" {
                    self.fmt_ty(leaf)
                } else if matches!(self.columns_of(leaf), Columns::Enum(_)) {
                    // A branch's variant is written with its enum (PM8).
                    format!("{}.{}", self.fmt_ty(leaf), gap[0])
                } else {
                    gap[0].clone()
                };
                Some(gap)
            }),
            Columns::Opaque => {
                let mut gap = self.rows_gap(&tails(&wild), rest)?;
                gap.insert(0, "_".to_string());
                Some(gap)
            }
        }
    }

    /// How a pattern against a `T or E` column bears on branch `i`: it takes
    /// the whole branch (a binding, `_`, or a type test naming it), tests
    /// inside it (a variant of an enum branch, a literal), or is about another
    /// branch.
    fn leaf_test(&self, p: &Pattern, leaves: &[Type], i: usize) -> LeafTest {
        let inside_enum = |name: &str| {
            let variant = name.rsplit('.').next().unwrap_or(name);
            let same_enum = match (name.rsplit_once('.'), &leaves[i]) {
                (Some((prefix, _)), Type::Named(id) | Type::Generic { base: id, .. }) => {
                    self.types.get_type_id(prefix) == Some(*id)
                }
                (Some(_), _) => false,
                (None, _) => true,
            };
            same_enum && self.names_variant_of(&leaves[i], variant)
        };
        let picks = |found: Option<usize>| match found {
            Some(j) if j == i => LeafTest::Whole,
            _ => LeafTest::Elsewhere,
        };
        match &p.kind {
            PatternKind::Wildcard => LeafTest::Whole,
            PatternKind::Ident(name) if name.contains('.') => {
                if inside_enum(name) { LeafTest::Inside } else { LeafTest::Elsewhere }
            }
            PatternKind::Ident(name) => match self.branch_named(&TypeExpr::named(name.as_str()), leaves) {
                Some(j) => picks(Some(j)),
                None if inside_enum(name) => LeafTest::Inside,
                None if leaves.iter().any(|l| self.names_variant_of(l, name)) => LeafTest::Elsewhere,
                None => LeafTest::Whole,
            },
            PatternKind::TypePat { ty, .. } => picks(self.branch_named(ty, leaves)),
            PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. } => {
                if inside_enum(name) { LeafTest::Inside } else { LeafTest::Elsewhere }
            }
            _ => LeafTest::Inside,
        }
    }

    /// The rows that can match `variant` of `enum_ty`, its payload as columns
    /// ahead of `rest`, and a value of that variant none of them matches. A
    /// bare variant name matches any payload. The variant is written bare when
    /// no row names it, with the payload that gets through when some do.
    fn variant_gap<'p>(
        &self,
        rows: &[Vec<&'p Pattern>],
        enum_ty: &Type,
        variant: &str,
        payload: &[Type],
        rest: &[Type],
    ) -> Option<Vec<String>> {
        let n = payload.len();
        let names = |name: &str| name.rsplit('.').next() == Some(variant);
        let sub: Vec<Vec<&'p Pattern>> = Self::expand_or(rows)
            .into_iter()
            .filter_map(|r| {
                let head: &'p Pattern = r[0];
                let parts: Vec<&'p Pattern> = match &head.kind {
                    _ if self.is_wild(head, enum_ty) => vec![&WILDCARD; n],
                    PatternKind::Ident(name) if names(name) => vec![&WILDCARD; n],
                    PatternKind::Constructor { name, fields, .. } if names(name) && fields.len() == n => {
                        fields.iter().collect()
                    }
                    // A wrong count is reported where the pattern is checked.
                    PatternKind::Constructor { name, .. } if names(name) => vec![&WILDCARD; n],
                    PatternKind::Struct { name, fields: given, .. } if names(name) => {
                        let declared = match enum_ty {
                            Type::Named(id) | Type::Generic { base: id, .. } => {
                                self.types.variant_field_names(*id, variant).map(<[String]>::to_vec)
                            }
                            _ => None,
                        };
                        match declared {
                            Some(declared) if declared.len() == n => declared
                                .iter()
                                .map(|f| given.iter().find(|(g, _, _)| g == f).map_or(&WILDCARD, |(_, _, p)| p))
                                .collect(),
                            _ => vec![&WILDCARD; n],
                        }
                    }
                    _ => return None,
                };
                Some(parts.into_iter().chain(r[1..].iter().copied()).collect())
            })
            .collect();
        let named = !sub.is_empty();
        let cols: Vec<Type> = payload.iter().cloned().chain(rest.iter().cloned()).collect();
        let gap = self.rows_gap(&sub, &cols)?;
        let (head, tail) = gap.split_at(n);
        let shown = if n == 0 || !named { variant.to_string() } else { format!("{variant}({})", head.join(", ")) };
        Some(std::iter::once(shown).chain(tail.iter().cloned()).collect())
    }

    /// Matches any value of `col` without testing it: `_` or a plain name.
    /// A branch's type name tests a `T or E` column (`result: IoError`).
    fn is_wild(&self, p: &Pattern, col: &Type) -> bool {
        match &p.kind {
            PatternKind::Wildcard => true,
            PatternKind::Ident(n) if n.contains('.') || self.is_constant_pattern(p) => false,
            PatternKind::Ident(n) => match self.columns_of(col) {
                Columns::Leaves(leaves) => {
                    self.branch_named(&TypeExpr::named(n.as_str()), &leaves).is_none()
                        && !leaves.iter().any(|l| self.names_variant_of(l, n))
                }
                _ => !self.names_variant_of(col, n),
            },
            _ => false,
        }
    }

    /// Rows whose head is `a | b` become a row per alternative.
    fn expand_or<'p>(rows: &[Vec<&'p Pattern>]) -> Vec<Vec<&'p Pattern>> {
        let mut out = Vec::new();
        for r in rows {
            let head: &'p Pattern = r[0];
            match &head.kind {
                PatternKind::Or(alts) => {
                    let split: Vec<Vec<&'p Pattern>> =
                        alts.iter().map(|a| std::iter::once(a).chain(r[1..].iter().copied()).collect()).collect();
                    out.extend(Self::expand_or(&split));
                }
                _ => out.push(r.clone()),
            }
        }
        out
    }

    /// What a value of `ty` is matched apart into, a generic type's arguments
    /// put in.
    fn columns_of(&self, ty: &Type) -> Columns {
        let ty = self.resolve_named(&self.ctx.apply(ty));
        let (id, args) = match &ty {
            Type::Result { .. } => {
                return Columns::Leaves(super::check_pattern::two_branch_leaves(&self.ctx, &self.types, &ty));
            }
            Type::Tuple(parts) => {
                return Columns::Tuple(parts.iter().map(|t| self.resolve_named(&self.ctx.apply(t))).collect());
            }
            Type::Bool => return Columns::Bool,
            Type::Named(id) => (*id, Vec::new()),
            Type::Generic { base, args } => {
                (*base, args.iter().map(|GenericArg::Type(t)| (**t).clone()).collect::<Vec<_>>())
            }
            _ => return Columns::Opaque,
        };
        let put_in = |params: &[String], t: &Type| -> Type {
            if params.is_empty() || params.len() != args.len() {
                return t.clone();
            }
            let subst: std::collections::HashMap<&str, Type> =
                params.iter().map(String::as_str).zip(args.iter().cloned()).collect();
            Self::substitute_type_params(t, &subst)
        };
        match self.types.get(id) {
            Some(TypeDef::Struct { name, type_params, fields, .. }) => Columns::Struct(
                name.clone(),
                fields.iter().map(|(f, t)| (f.clone(), put_in(type_params, t))).collect(),
            ),
            Some(TypeDef::Enum { type_params, variants, .. }) => Columns::Enum(
                variants
                    .iter()
                    .map(|(v, payload)| (v.clone(), payload.iter().map(|t| put_in(type_params, t)).collect()))
                    .collect(),
            ),
            _ => Columns::Opaque,
        }
    }

    /// Whether `name` is a variant of `ty`'s enum, so a bare name tests
    /// rather than binds.
    fn names_variant_of(&self, ty: &Type, name: &str) -> bool {
        match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => matches!(
                self.types.get(*id),
                Some(TypeDef::Enum { variants, .. }) if variants.iter().any(|(v, _)| v == name)
            ),
            _ => false,
        }
    }

    fn collect_result_covered(
        &self,
        pattern: &Pattern,
        leaves: &[Type],
        covered: &mut [bool],
        variants_hit: &mut std::collections::HashMap<rask_types::TypeId, std::collections::HashSet<String>>,
        has_wildcard: &mut bool,
    ) {
        let mut hit = |qualified: &str| {
            if let Some((enum_name, variant)) = qualified.rsplit_once('.') {
                if let Some(id) = self.types.get_type_id(enum_name) {
                    variants_hit.entry(id).or_default().insert(variant.to_string());
                }
            }
        };
        match &pattern.kind {
            PatternKind::Wildcard => *has_wildcard = true,
            PatternKind::Ident(name) => {
                if name.contains('.') {
                    // `Fault.Timeout`: a fieldless variant, not a binding. It
                    // used to read as a catch-all, so one such arm made any
                    // match look exhaustive.
                    hit(name);
                } else if let Some(i) = self.branch_named(&TypeExpr::named(name.as_str()), leaves) {
                    covered[i] = true;
                } else {
                    // A bare name that isn't a branch type binds everything.
                    *has_wildcard = true;
                }
            }
            PatternKind::TypePat { ty, .. } => {
                if let Some(i) = self.branch_named(ty, leaves) {
                    covered[i] = true;
                }
            }
            PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. } => hit(name),
            PatternKind::Or(alts) => {
                for alt in alts {
                    self.collect_result_covered(alt, leaves, covered, variants_hit, has_wildcard);
                }
            }
            _ => {}
        }
    }

    /// ER22: what an `else as e` binds after `if r is T`, with or without
    /// `as v`: the scrutinee with the named leaf taken out, as the type the
    /// leftover leaves make.
    /// On a two-branch `T or E` that's the other branch. On a flat `T? or E`
    /// it keeps the layering: testing `T` leaves `E?`, `none` leaves `T or E`,
    /// `E` leaves `T?`. A union with `none` in it would have no layout and
    /// nothing could test it (#1454).
    ///
    /// `None` when the scrutinee isn't two-branch, or the pattern didn't name
    /// a leaf of it.
    fn complement_branch(
        &mut self,
        pattern: &Pattern,
        scrutinee_ty: &Type,
    ) -> Option<Type> {
        let resolved = self.ctx.apply(scrutinee_ty);
        if !matches!(resolved, Type::Result { .. }) {
            return None;
        }
        let ty = self.tested_type(pattern, scrutinee_ty)?;
        let named = super::check_pattern::normalize_type(
            &resolve_type_expr(&ty, &self.types).ok()?,
            &self.types,
        );
        let rest = self.without_leaf(&resolved, &named)?;
        let unchanged = super::check_pattern::normalize_type(&rest, &self.types)
            == super::check_pattern::normalize_type(&resolved, &self.types);
        (!unchanged).then_some(rest)
    }

    /// `ty` with the leaf `named` removed, layers kept. `None` when nothing is
    /// left. A pattern can also name a whole layer (`string?` on a flat
    /// `string? or E`), which goes with everything in it. An optional whose
    /// payload went is plain `none`, and `none or E` is spelled `E?`.
    fn without_leaf(&mut self, ty: &Type, named: &Type) -> Option<Type> {
        let resolved = self.ctx.apply(ty);
        if super::check_pattern::normalize_type(&resolved, &self.types) == *named {
            return None;
        }
        match &resolved {
            Type::Result { ok, err } => {
                let ok = self.without_leaf(ok, named);
                let err = self.without_leaf(err, named);
                match (ok, err) {
                    (None, rest) | (rest, None) => rest,
                    (Some(Type::None), Some(err)) => Some(Type::option(err)),
                    (Some(ok), Some(err)) => Some(Type::Result { ok: Box::new(ok), err: Box::new(err) }),
                }
            }
            Type::Union(members) => {
                let rest: Vec<Type> = members
                    .iter()
                    .filter(|m| super::check_pattern::normalize_type(m, &self.types) != *named)
                    .cloned()
                    .collect();
                match rest.len() {
                    0 => None,
                    1 => rest.into_iter().next(),
                    _ => Some(Type::Union(rest)),
                }
            }
            other => Some(other.clone()),
        }
    }

    /// The payload `x? as v` binds: `T` for a `T?`. An unsolved scrutinee
    /// (a `Map.get` whose value type is fixed by later inserts) is tied to a
    /// two-branch shape now so the payload has a variable to stand on; whether
    /// it's an optional is settled with the rest of the constraints.
    fn presence_payload(&mut self, scrutinee: &Type, span: Span) -> Type {
        let resolved = self.ctx.apply(scrutinee);
        let resolved = if let Type::Var(_) = resolved {
            let target = Type::Result {
                ok: Box::new(self.ctx.fresh_var()),
                err: Box::new(self.ctx.fresh_var()),
            };
            let _ = self.unify(&resolved, &target, span);
            self.ctx.apply(&resolved)
        } else {
            resolved
        };
        match resolved {
            Type::Result { ok, .. } => *ok,
            _ => Type::Error,
        }
    }

    /// `&&` and `||`: both sides are bools, and so is the result.
    fn logical_operands(&mut self, left: Type, right: Type, span: Span) -> Type {
        self.ctx.add_constraint(TypeConstraint::Equal(Type::Bool, left, span));
        self.ctx.add_constraint(TypeConstraint::Equal(Type::Bool, right, span));
        Type::Bool
    }

    /// ER47: bare `try` on an optional needs a return with an absent branch.
    fn check_absence_can_leave(&mut self, span: rask_ast::Span) {
        // No return type is a `test` or `benchmark` body, which takes either
        // shape: a `none` ends the test the way an error does (ER47,
        // `std.testing/T20`) — or a constant's initializer, which has nowhere
        // to send it.
        let Some(return_ty) = &self.current_return_type else {
            if !self.in_test_body {
                self.errors.push(TypeError::TryOutsideFunction { span });
            }
            return;
        };
        let resolved = self.ctx.apply(return_ty);
        match &resolved {
            _ if resolved.is_option() => {}
            // Not pinned yet — `try` says the return has an absent branch.
            Type::Var(_) => {
                let ok = self.ctx.fresh_var();
                let _ = self.unify(&resolved, &Type::option(ok), span);
            }
            Type::Error => {}
            Type::Result { .. } => {
                self.errors.push(TypeError::TryAbsenceIntoResult {
                    return_ty: resolved.clone(),
                    span,
                });
            }
            _ => {
                self.errors.push(TypeError::TryInNonPropagatingContext {
                    return_ty: resolved.clone(),
                    span,
                });
            }
        }
    }

    /// The receiver of a static call on a generic type, carrying the
    /// instantiation: `Bag<string>.new()` takes the written arguments, bare
    /// `Bag.new()` gives each declared parameter a fresh variable for the
    /// signature's `-> Bag<T>` to bind. `None` when the type has no parameters.
    ///
    /// The dispatch record has to say which instantiation the call is for —
    /// mono reads it there to name `Bag_new$string`. Left bare, `Box.new` sat
    /// on the shared placeholder layout while `Box<string>.get()` got its own
    /// (#820); `Set.new()` built a map hashing a string key as an 8-byte
    /// pointer; and `Bag<string>.new()` dropped what it wrote and did the same
    /// (#1510). Program and stdlib types, written and inferred, all come here.
    fn static_receiver(
        &mut self,
        id: rask_types::TypeId,
        written: &[TypeExpr],
        span: Span,
    ) -> Option<Type> {
        let params = self.declared_type_params(id);
        if params.is_empty() {
            return None;
        }
        if written.is_empty() {
            let args = params
                .iter()
                .map(|_| GenericArg::Type(Box::new(self.ctx.fresh_var())))
                .collect();
            return Some(Type::Generic { base: id, args });
        }
        Some(
            self.resolve_written(
                &TypeExpr::Declared { id: id.0, name: self.types.type_name(id), args: written.to_vec() },
                span,
            )
                .unwrap_or(Type::Error),
        )
    }

    /// A static call's receiver spelled through a transparent alias, as the
    /// call on what it stands for (IM3): `Sack<string>.new()` is
    /// `Bag<string>.new()`, `IntBag.new()` is `Bag<i64>.new()`, and
    /// `Sack.new<string>()` is `Sack<string>.new()`. A bare generic alias
    /// that renames its target outright (`Sack<T> = Bag<T>`) leaves the
    /// arguments to inference, as `Bag.new()` does; one that fixes some of
    /// them has nothing to infer the rest into, so it has to be written out.
    fn alias_receiver(
        &mut self,
        call_id: NodeId,
        spelled: &str,
        written: &[TypeExpr],
        method: &str,
        after: Option<&[TypeExpr]>,
        span: Span,
    ) -> Option<AliasReceiver> {
        let params = self.types.alias(spelled)?.params.clone();
        let head = self.types.alias_head(spelled)?;
        let head_id = self.types.get_type_id(&head);
        let after = after.filter(|_| {
            written.is_empty()
                && !params.is_empty()
                && head_id.is_none_or(|id| self.method_takes_no_type_params(id, method))
        });
        if after.is_some() {
            self.written_method_type_args.remove(&call_id);
        }
        let written = after.unwrap_or(written);
        let bare = || AliasReceiver { base: head.clone(), declared: None, args: Vec::new() };
        if written.is_empty() && !params.is_empty() {
            if !self.types.alias_renames(spelled) {
                self.errors.push(TypeError::TypeArgCount {
                    name: spelled.to_string(),
                    params: params.clone(),
                    expected: params.len(),
                    found: 0,
                    site: TypeArgSite::Type,
                    span,
                });
            }
            return Some(bare());
        }
        let Some(applied) = self.types.alias_applied(spelled, written) else {
            self.errors.push(TypeError::TypeArgCount {
                name: spelled.to_string(),
                params: params.clone(),
                expected: params.len(),
                found: written.len(),
                site: TypeArgSite::Type,
                span,
            });
            return Some(bare());
        };
        let declared = match &applied {
            TypeExpr::Declared { id, .. } => Some(rask_types::TypeId(*id)),
            _ => None,
        };
        Some(AliasReceiver { base: head, declared, args: applied.args().to_vec() })
    }

    /// The stdlib types whose static methods `resolve_method` matches by their
    /// bare name (`Type::UnresolvedNamed("Vec")`).
    fn resolved_by_name(name: &str) -> bool {
        matches!(name, "Vec" | "Map" | "Rack" | "Random" | "Thread" | "ThreadPool" | "Channel" | "Atomic" | "Heap")
    }

    /// A stdlib static method's parameter types, one per parameter, `None`
    /// where the declared type mentions a type parameter — that needs the
    /// instantiation, which isn't bound yet. The stub lists its type
    /// parameters, explicit and single-letter (PC1).
    fn stub_static_param_types(&mut self, type_name: &str, method: &str) -> Vec<Option<Type>> {
        let Some(stub) = rask_stdlib::StubRegistry::load().lookup_method(type_name, method) else {
            return Vec::new();
        };
        if stub.takes_self {
            return Vec::new();
        }
        let mentions_type_param =
            |ty: &TypeExpr| ty.mentions(&|w| stub.type_params.iter().any(|p| p == w));
        stub.params
            .iter()
            .map(|(_, ty)| (!mentions_type_param(ty)).then(|| self.resolve_type_name(ty)))
            .collect()
    }

    /// The declared parameter types of `recv.method(…)`, for pushing into
    /// array-literal arguments (std.collections/C9). `object` names either a
    /// type (a static method) or a value whose type is already known (an
    /// instance method). Only for a non-generic method on a non-generic type:
    /// a parameter mentioning a type parameter needs the instantiation, which
    /// isn't bound yet.
    fn declared_method_params(
        &mut self,
        object: &rask_ast::expr::Expr,
        obj_ty: &Type,
        method: &str,
    ) -> Option<Vec<Type>> {
        let names_type = matches!(&object.kind, ExprKind::Ident(name) if self.lookup_local(name).is_none());
        let applied = self.ctx.apply(obj_ty);
        let (id, type_args): (_, &[GenericArg]) = match &applied {
            // type.simd/A2: a lane-wise operator's operand is the vector
            // itself, so `v + [1.0, 2.0, 3.0, 4.0]` is a lane literal.
            Type::SimdVector { .. } if matches!(method, "add" | "sub" | "mul" | "div" | "rem" | "eq" | "ne" | "lt" | "le" | "gt" | "ge" | "bit_and" | "bit_or" | "bit_xor") => return Some(vec![applied]),
            // A method the stdlib declares on `Lanes<T, N>`: its parameters
            // at this vector, so `else: [0.0, 0.0, 0.0, 0.0]` in `.where()` is
            // a lane literal too.
            Type::SimdVector { elem, lanes } => {
                let (sig, bound) = self.lanes_method(elem, lanes, method)?;
                let mut subst: std::collections::HashMap<&str, Type> =
                    bound.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                for (name, _) in &sig.type_params {
                    subst.insert(name.as_str(), self.ctx.fresh_var());
                }
                return Some(sig.params.iter().map(|(t, _)| Self::substitute_type_params(t, &subst)).collect());
            }
            Type::Named(id) => (*id, &[]),
            Type::Generic { base, args } => (*base, args.as_slice()),
            _ => return None,
        };
        let (methods, type_params) = match self.types.get(id) {
            Some(TypeDef::Struct { methods, type_params, .. })
            | Some(TypeDef::Enum { methods, type_params, .. }) => (methods, type_params),
            _ => return None,
        };
        if type_params.len() != type_args.len() {
            return None;
        }
        let sig = methods
            .iter()
            .find(|m| m.name == method && names_type == matches!(m.self_param, rask_types::SelfParam::None))?
            .clone();
        // The receiver's arguments stand in for the type's parameters, and an
        // `extend` header's names for their parts: the same substitution the
        // deferred resolution makes, so the slot read here is the one the
        // argument is later checked against.
        let mut subst = Self::build_type_param_subst(type_params, type_args);
        let header: Vec<(String, Type)> =
            self.build_owner_pattern_subst(&sig.owner_patterns, &sig.header_params, type_args).into_iter().collect();
        for (name, bound) in &header {
            subst.insert(name.as_str(), bound.clone());
        }
        // The method's own type parameters are open at this call: each gets a
        // variable, which the deferred resolution later meets with its own.
        // `consume<E>`'s closure slot is `func(take T) -> void or ?`, so the
        // closure knows its return is a `T or E` while its body is checked.
        for (name, _) in &sig.type_params {
            subst.insert(name.as_str(), self.ctx.fresh_var());
        }
        Some(sig.params.iter().map(|(t, _)| Self::substitute_type_params(t, &subst)).collect())
    }

    /// ER47: bare `try` on a result needs a return with an error branch. False
    /// when it reported, so the caller stops rather than piling on.
    fn error_can_leave(&mut self, span: rask_ast::Span) -> bool {
        // No return type at all is a `test` (or `benchmark`) block, which has no
        // caller to propagate to: the error ends the test instead, which is what
        // the interpreter has always done and what native does since #932. Or
        // it is a constant's initializer, where nothing can take the error.
        let Some(return_ty) = &self.current_return_type else {
            if !self.in_test_body {
                self.errors.push(TypeError::TryOutsideFunction { span });
                return false;
            }
            return true;
        };
        let resolved = self.ctx.apply(return_ty);
        if resolved.is_option() {
            self.errors.push(TypeError::TryErrorIntoOptional {
                return_ty: resolved,
                span,
            });
            return false;
        }
        // Nowhere to send the error. This used to name `void` alone, so
        // `func doubled(t: string) -> i64 { let p = try port_of(t) … }`
        // type-checked and then native printed the result word as if it were
        // the payload (#1251). `void` was never the property that mattered —
        // having an error branch is, and `i64` has one no more than `void`
        // does.
        //
        // Not pinned yet, or already broken, stays quiet: a type variable gets
        // its error branch from the unification below, and piling on after an
        // earlier error just buries it.
        if !matches!(resolved, Type::Result { .. } | Type::Var(_) | Type::Error)
            && !matches!(
                resolved,
                Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. }
            )
        {
            self.errors.push(TypeError::TryInNonPropagatingContext {
                return_ty: resolved,
                span,
            });
            return false;
        }
        true
    }

    /// The variable a place expression is rooted at — `conn.pending` → `conn`.
    fn place_root_name(place: &Expr) -> Option<String> {
        match &place.kind {
            ExprKind::Ident(n) => Some(n.clone()),
            ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => {
                Self::place_root_name(object)
            }
            _ => None,
        }
    }

    /// W9: warn when a `with` block over a sync box assigns two or more fields
    /// of the locked binding without `staged()`.
    ///
    /// Exclusive access only — a read lock can't be written through (R1), and
    /// `staged()` is already the fix. `Local` is excluded: nothing else can
    /// observe a torn update there and `staged()` is refused (ST3a), so a
    /// warning would point at a compile error.
    ///
    /// Field assignments only. A mutating method call (`q.push(a)` twice) leaves
    /// the same invariant torn, but a method body is opaque and flagging every
    /// pair of calls would drown the real signal — the spec draws that line, not
    /// this code (tool.warnings, W9 scope).
    fn check_torn_lock_update(
        &mut self,
        binding: &rask_ast::expr::WithBinding,
        body: &[rask_ast::stmt::Stmt],
    ) {
        use rask_ast::stmt::StmtKind;

        if self.allowed_warnings.iter().any(|a| a == "torn_lock_update") {
            return;
        }
        let ExprKind::MethodCall { object, method, args, .. } = &binding.source.kind else {
            return;
        };
        if !args.is_empty() || method != "write" {
            return;
        }
        let Some(recv_ty) = self
            .node_types
            .get(&object.id)
            .map(|t| self.resolve_named(&self.ctx.apply(t)))
        else {
            return;
        };
        if !Self::type_is_shared(&recv_ty, &self.types)
            || self.shared_strategy_name(&recv_ty) == "Local"
        {
            return;
        }

        // Distinct fields of the binding, in the order they are first written.
        let mut written: Vec<(String, rask_ast::Span)> = Vec::new();
        for stmt in body {
            let StmtKind::Assign { target, .. } = &stmt.kind else { continue };
            let ExprKind::Field { object: base, field, .. } = &target.kind else { continue };
            if !matches!(&base.kind, ExprKind::Ident(n) if *n == binding.name) {
                continue;
            }
            if written.iter().any(|(f, _)| f == field) {
                continue;
            }
            written.push((field.clone(), target.span));
            if written.len() == 2 {
                break;
            }
        }
        if written.len() < 2 {
            return;
        }
        self.errors.push(TypeError::TornLockUpdate {
            binding: binding.name.clone(),
            source_name: Self::source_text_for(object).unwrap_or_else(|| "shared".to_string()),
            first_field: written[0].0.clone(),
            second_field: written[1].0.clone(),
            first_span: written[0].1,
            second_span: written[1].1,
        });
    }

    /// The strategy argument's name, or `"Readers"` when there isn't one.
    ///
    /// SH3: bare `Shared<T>` is `Shared<T, Readers>` in every position — a
    /// `let`, a parameter, a field, a return type. This said `Local` and cited
    /// SH3 for it, which is the opposite of what SH3 says; `rask-mir`'s
    /// `shared_strategy` had it right ("a lock you didn't need costs time, and
    /// one you did need and skipped costs correctness", SH8). Both callers here
    /// test for `Local` specifically, so the wrong default only ever made a bare
    /// `Shared<T>` look like the one strategy it can't be.
    ///
    /// Callers guard on `type_is_shared` first; anything unreadable lands on the
    /// default, which is the safe side of both rules that read this.
    pub(super) fn shared_strategy_name(&self, ty: &Type) -> String {
        let args = match ty {
            Type::UnresolvedGeneric { args, .. } | Type::Generic { args, .. } => args.as_slice(),
            _ => return "Readers".to_string(),
        };
        let resolved: Vec<GenericArg> = args
            .iter()
            .map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(Box::new(self.resolve_named(t))),
            })
            .collect();
        self.types.shared_strategy_name(&resolved)
    }

    fn type_is_shared(ty: &Type, types: &crate::TypeTable) -> bool {
        types.shared_args(ty).is_some()
    }

    /// How to spell a `with` source back to the author. A name for a plain
    /// binding, a field path for a field; `None` for anything longer, where the
    /// suggestion is better off generic than wrong.
    fn source_text_for(e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            ExprKind::Field { object, field, .. } => {
                Some(format!("{}.{}", Self::source_text_for(object)?, field))
            }
            _ => None,
        }
    }

    /// Is this expression's inferred type `Shared<...>`? (Receiver must have
    /// been inferred already — with-binding sources are.)
    fn expr_is_shared(&self, e: &Expr) -> bool {
        self.node_types.get(&e.id).is_some_and(|t| self.is_shared_box(&self.ctx.apply(t)))
    }

    /// Check every void-bodied `catch` whose scrutinee's success type was
    /// still open when it ran, now that solving and literal defaulting have
    /// had a chance to pin that type down some other way (another catch on
    /// the same value, a `try`, an annotation). If nothing ever did, void is
    /// a safe default — there was no other evidence to contradict it.
    pub(super) fn validate_pending_catch_void_checks(&mut self) {
        let pending = std::mem::take(&mut self.pending_catch_void_checks);
        for (ok_ty, span) in pending {
            match self.ctx.apply(&ok_ty) {
                Type::Var(id) => self.ctx.bind_var(id, Type::Unit),
                Type::Unit | Type::Error => {}
                other => {
                    self.errors.push(TypeError::Mismatch {
                        expected: other,
                        found: Type::Unit,
                        span,
                        convert: Default::default(),
                    });
                }
            }
        }
    }

    /// conc.sync/SH9: `take` empties the box, so it's only for a payload that
    /// makes the box single-handle. Asked after defaulting: at the call,
    /// `Shared.new(5)` still holds an open literal.
    /// AT6: an order written at a call to an operation declared `@acquires`
    /// (a load) or `@releases` (a store), naming a half it can't apply. One
    /// passed in a variable is checked where the operation runs.
    pub(super) fn validate_pending_atomic_orders(&mut self) {
        for (call, arg, variant, span) in std::mem::take(&mut self.pending_atomic_orders) {
            let Some((method, effect, order_ty)) = self.order_calls.get(&call).cloned() else { continue };
            let arg_ty = self.node_types.get(&arg).map(|t| self.ctx.apply(t));
            if arg_ty.as_ref() != Some(&self.ctx.apply(&order_ty)) {
                continue;
            }
            let needs_acquire = matches!(variant.as_str(), "Acquire" | "AcqRel");
            let needs_release = matches!(variant.as_str(), "Release" | "AcqRel");
            if (effect.acquires && needs_release) || (effect.releases && needs_acquire) {
                self.errors.push(TypeError::AtomicOrderDoesNotFit {
                    reads: effect.acquires,
                    method,
                    order: variant,
                    span,
                });
            }
        }
    }

    pub(super) fn validate_pending_shared_takes(&mut self) {
        let pending = std::mem::take(&mut self.pending_shared_takes);
        for (payload, node, span, params) in pending {
            let payload = self.ctx.apply(&payload);
            if matches!(payload, Type::Var(_) | Type::Error) || self.types.is_linear_value(&payload) {
                continue;
            }
            // A type parameter is asked per instance: the body can't know,
            // each caller's `T` can.
            if let Type::UnresolvedNamed(n) = &payload {
                if params.contains(n) {
                    if let Some(node) = node {
                        self.generic_shared_takes.insert(node, n.clone());
                    }
                    continue;
                }
            }
            self.errors.push(TypeError::TakeFromSharedBox {
                payload: self.types.display_type(&payload),
                span,
            });
        }
    }

    /// L9: the type a literal of `kind` builds when it lands in `ty`, and
    /// whether through `FromLiteral<f64>`. An integer literal takes
    /// `FromLiteral<i64>` first and `FromLiteral<f64>` otherwise, the way it
    /// fills an `f64` slot; a float literal only `FromLiteral<f64>`.
    pub(super) fn literal_builder(&self, kind: LiteralKind, ty: &Type) -> Option<(rask_types::TypeId, bool)> {
        // A generic type's instance takes what its declaration does:
        // `Quantity<Meters>` through `Quantity<U> implements FromLiteral<f64>`.
        let (Type::Named(id) | Type::Generic { base: id, .. }) = ty else { return None };
        if kind == LiteralKind::Integer && self.types.builds_from_literal(ty, *id, false) {
            return Some((*id, false));
        }
        self.types.builds_from_literal(ty, *id, true).then_some((*id, true))
    }

    /// L9: every unsuffixed literal that settled on a type building itself
    /// from literals is that type's conversion. Recorded for the fold and the
    /// interpreter; an integer going through `FromLiteral<i64>` has to fit its
    /// `i64` parameter.
    pub(super) fn validate_pending_literals(&mut self) {
        use super::type_defs::{LiteralConversion, LiteralValue};
        for (node, literal, span) in std::mem::take(&mut self.pending_literals) {
            let Some(ty) = self.node_types.get(&node).map(|t| self.ctx.apply(t)) else { continue };
            let kind = match literal {
                PendingLiteral::Int(..) => LiteralKind::Integer,
                PendingLiteral::Float(_) => LiteralKind::Float,
            };
            let Some((id, float)) = self.literal_builder(kind, &ty) else { continue };
            // A pattern switches on the literal's own bits, which aren't the
            // built value's. A guard compares built values.
            if self.pattern_literals.contains(&node) {
                self.errors.push(TypeError::LiteralPatternOnBuiltType {
                    ty: self.types.shown_name(id),
                    span,
                });
                continue;
            }
            let value = match literal {
                PendingLiteral::Float(x) => LiteralValue::Float(x),
                PendingLiteral::Int(v, _) if float => LiteralValue::Float(v as f64),
                PendingLiteral::Int(v, bits) => match i64::try_from(v) {
                    Ok(n) if !bits => LiteralValue::Int(n),
                    _ => {
                        let literal = if bits { (v as u128).to_string() } else { v.to_string() };
                        self.errors.push(TypeError::IntLiteralOutOfRange {
                            literal,
                            ty: Type::I64,
                            min: i64::MIN.to_string(),
                            max: i64::MAX.to_string(),
                            span,
                        });
                        continue;
                    }
                },
            };
            let Some(method) = self.types.literal_conversion_for(id, float) else { continue };
            self.literal_conversions.insert(node, LiteralConversion { ty: id, value, method, span });
        }
    }

    /// Check every integer literal against the type it ended up with. Deferred
    /// to here because at the literal itself the type is usually still a var.
    ///
    /// Without this `const b: u8 = 300` type-checked, and the backends then
    /// disagreed about what it meant — the interpreter kept 300, codegen kept
    /// the low byte.
    pub(super) fn validate_pending_int_literals(&mut self) {
        let pending = std::mem::take(&mut self.pending_int_literals);
        for (value, bit_pattern, ty, span) in pending {
            let ty = self.ctx.apply(&ty);
            let Some((min, max)) = int_range(&ty, self.types.target()) else { continue };
            // Compare as sign plus magnitude: a `u128` above `i128::MAX` is the
            // one literal that doesn't fit an `i128`, and it arrives as a bit
            // pattern rather than a number.
            let (negative, magnitude) = if bit_pattern {
                (false, value as u128)
            } else if value < 0 {
                (true, value.unsigned_abs())
            } else {
                (false, value as u128)
            };
            let fits = if negative {
                min < 0 && magnitude <= min.unsigned_abs()
            } else {
                magnitude <= max
            };
            if fits {
                continue;
            }
            let literal = if negative {
                format!("-{}", magnitude)
            } else {
                magnitude.to_string()
            };
            self.errors.push(TypeError::IntLiteralOutOfRange {
                literal,
                ty,
                min: min.to_string(),
                max: max.to_string(),
                span,
            });
        }
    }

    /// mem.unsafe: a `transmute` takes its target from where the value goes —
    /// a binding's annotation, a parameter, a return type. One with nowhere to
    /// go has no target, and reinterpreting as "whatever inference defaults
    /// to" would pick a type nobody wrote.
    ///
    /// Both sides have to be the same size, by the layout codegen lays the
    /// value out with, so padding counts. A side naming a type parameter has
    /// no size until it's instantiated; MIR lowering judges that one.
    pub(super) fn settle_transmutes(&mut self) {
        for (from, to, span, params) in std::mem::take(&mut self.pending_transmutes) {
            let is_param = |n: &str| params.iter().any(|p| p == n);
            let from = self.ctx.apply(&from);
            let to = self.ctx.apply(&to);
            if matches!(from, Type::Error) || matches!(to, Type::Error) {
                continue;
            }
            if matches!(to, Type::Var(_)) {
                self.errors.push(TypeError::TransmuteNeedsTarget { from, span });
                continue;
            }
            let (Some((from_size, _)), Some((to_size, _))) = (self.types.size_align(&from, &is_param), self.types.size_align(&to, &is_param)) else {
                continue;
            };
            if from_size != to_size {
                self.errors.push(TypeError::TransmuteSizeMismatch { from, to, from_size, to_size, span });
            }
        }
    }

    /// CV1–CV10: validate deferred cast/convert sites. Source types are now
    /// concrete (literal defaults applied), so `1 as bool` sees `i64`.
    /// A range counts: its bounds are numbers or chars. `"a".."z"` was a
    /// `Range<string>` that native walked as nothing and the interpreter
    /// refused at run time.
    /// VS12: a value over the 64 KiB a value can take. Sized here rather than
    /// where it's checked: an element is usually a literal whose type the
    /// defaults only just settled (`[0; N]`). Each type is reported once, at
    /// its declaration when it has one.
    pub(super) fn validate_pending_value_sizes(&mut self) {
        let mut seen = std::collections::HashSet::new();
        // A value filling a slot whose written type was refused (for its
        // size, or as an array of resources) is the same mistake.
        let inside = |a: &Span, b: &Span| a.file_id == b.file_id && b.start <= a.start && a.end <= b.end;
        let refused = self.refused_slots.clone();
        for (ty, span, params) in std::mem::take(&mut self.pending_value_sizes) {
            if refused.iter().any(|r| inside(&span, r)) {
                continue;
            }
            let ty = self.ctx.apply(&ty);
            if !seen.insert((ty.clone(), params.clone())) {
                continue;
            }
            let mark = self.types.push_implied_type_params(params);
            let too_large = self.types.too_large(&ty);
            self.types.pop_type_params(mark);
            if let Some(bytes) = too_large {
                self.errors.push(TypeError::ValueTooLarge { ty, bytes, span });
            }
        }
    }

    /// A `let`/`mut` initializer under a written type: the declared type
    /// when the checker accepts it, `None` when it refused it.
    pub(super) fn infer_initializer_of_written(&mut self, ty: &rask_ast::ty::TypeExpr, span: Span, init: &Expr) -> (Type, Option<Type>) {
        match self.resolve_written_shape(ty, span) {
            Ok(declared) => {
                // ER3/ER4: validate `T or E` in the annotation.
                self.validate_result_types_in(&declared, span);
                self.note_type_bounds(&declared, span);
                let init_ty = self.infer_expr_expecting(init, &declared);
                (init_ty, Some(declared))
            }
            Err(shape) => {
                if let Some(shape) = &shape {
                    // Its error types are wrong or right whatever the
                    // container: `[Conn or string; 2]` still owes ER3.
                    self.validate_result_types_in(shape, span);
                }
                (self.infer_into_refused(init, shape), None)
            }
        }
    }

    /// `init` fills a slot whose written type was refused and reported
    /// (#2500). It is still read against the shape the type had, so `none`
    /// widens the elements as it would in a type that was allowed, and it
    /// gets no second error for the same mistake: no mismatch against the
    /// refused type, and no RC6 or VS12 for the value that fills it.
    pub(super) fn infer_into_refused(&mut self, init: &Expr, shape: Option<Type>) -> Type {
        self.refused_slot(init);
        match shape {
            Some(shape) => self.infer_expr_expecting(init, &shape),
            None => self.infer_expr(init),
        }
    }

    /// `expr` fills a slot whose written type was refused and reported.
    /// A fixed array of resources made there is the same mistake.
    pub(super) fn refused_slot(&mut self, expr: &Expr) {
        self.refused_slots.push(expr.span);
    }

    /// RC6: values that came out a fixed array of things that must be
    /// consumed. Read after inference, since the slot a literal lands in can
    /// make it a `Vec`. One mistake is one error: a value inside another
    /// that is reported (an `if` arm, a struct literal's field), inside a
    /// refused slot or under a refused written type isn't reported again.
    pub(super) fn validate_pending_array_values(&mut self) {
        let mut found: Vec<(Span, Type)> = Vec::new();
        for (id, span) in std::mem::take(&mut self.pending_array_values) {
            let Some(ty) = self.node_types.get(&id) else { continue };
            let ty = self.ctx.apply(ty);
            if self.types.resource_array(&ty).is_some() {
                found.push((span, ty));
            }
        }
        let inside = |a: &Span, b: &Span| a.file_id == b.file_id && b.start <= a.start && a.end <= b.end;
        let refused = std::mem::take(&mut self.refused_slots);
        // A type written inside the value, already reported:
        // `Channel<[Conn; 1]>.buffered(1)`.
        let written: Vec<Span> = self.errors.iter().filter_map(|e| match e {
            TypeError::ResourceArray { span, .. } => Some(*span),
            _ => None,
        }).collect();
        let mut reported = std::collections::HashSet::new();
        for (span, ty) in &found {
            let nested = found.iter().any(|(outer, _)| outer != span && inside(span, outer));
            if nested
                || refused.iter().any(|r| inside(span, r))
                || written.iter().any(|w| inside(w, span))
                || !reported.insert(*span)
            {
                continue;
            }
            let Some(array) = self.types.resource_array(ty) else { continue };
            let within = (array != *ty).then(|| ty.clone());
            self.errors.push(TypeError::ResourceArray { array, within, span: *span });
        }
    }

    pub(super) fn validate_pending_fn_modes(&mut self) {
        for (ty, expected, found, index, span, params) in std::mem::take(&mut self.pending_fn_modes) {
            let ty = self.ctx.apply(&ty);
            let mark = self.types.push_implied_type_params(params);
            let copies = !matches!(ty, Type::Var(_)) && self.types.is_copy_in_scope(&ty);
            self.types.pop_type_params(mark);
            if !copies {
                let expected = self.ctx.apply(&expected);
                let found = self.ctx.apply(&found);
                self.errors.push(TypeError::FnParamModeMismatch { expected, found, index, span });
            }
        }
    }

    pub(super) fn validate_pending_range_bounds(&mut self) {
        for (elem, span) in std::mem::take(&mut self.pending_range_bounds) {
            let ty = self.resolve_named(&self.ctx.apply(&elem));
            let countable = matches!(
                ty,
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                    | Type::F32 | Type::F64 | Type::Char
                    // Still open, already reported, or a type parameter
                    // whose bound speaks for it.
                    | Type::Var(_) | Type::Error | Type::Never | Type::UnresolvedNamed(_)
            );
            // A nominal number (`type Meters = i64`) counts as what it wraps
            // only if it says so; leave those to their conformances.
            let nominal = matches!(&ty, Type::Named(id) if self.types.get_nominal_name(*id).is_some());
            if !countable && !nominal {
                self.errors.push(TypeError::RangeNotCountable { ty, span });
            }
        }
        // A float range is a value, but it has no next element: native lowered
        // `for i in 0..n` with `n: f64` into a loop Cranelift refused, and the
        // interpreter stopped at run time (#2105).
        let range = self.types.lang(rask_types::LangItem::Range);
        for (iter_ty, span) in std::mem::take(&mut self.pending_loop_ranges) {
            let Type::Generic { base, args } = self.ctx.apply(&iter_ty) else { continue };
            if Some(base) != range {
                continue;
            }
            if let [GenericArg::Type(elem)] = args.as_slice() {
                let elem = self.resolve_named(&self.ctx.apply(elem));
                if matches!(elem, Type::F32 | Type::F64) {
                    self.errors.push(TypeError::RangeNotCountable { ty: elem, span });
                }
            }
        }
    }

    /// A boxing into `any I` to check once inference is done, with the
    /// bounds of every type parameter in scope here: the value may turn out
    /// to be one of them only later (`|take a| a as any Show` inside `func
    /// f<T: Show>`, where `a` becomes `T` after the cast is read).
    pub(super) fn pending_boxing(
        &self,
        source: Type,
        interface_name: String,
        decl: Option<rask_types::TypeId>,
        args: Vec<Type>,
        span: Span,
    ) -> PendingBoxing {
        // The bounds are read after every body is checked, from no package's
        // scope, so each name in them is pinned now to the declaration this
        // code means: `T: libpkg.Writer` read later found no `libpkg.Writer`
        // and refused to box `T` into the very interface it is bounded by.
        let params: Vec<String> = self.current_type_param_bounds.keys().cloned().collect();
        let scope_bounds = self
            .current_type_param_bounds
            .iter()
            .map(|(p, bounds)| (p.clone(), bounds.iter().map(|b| self.types.pin_declared(b, &params)).collect()))
            .collect();
        PendingBoxing { source, interface_name, decl, args, scope_bounds, span }
    }

    pub(super) fn validate_pending_casts(&mut self) {
        let pending = std::mem::take(&mut self.pending_casts);
        for pc in pending {
            let src = self.ctx.apply(&pc.source);
            // Skip unresolved/cascading — don't pile errors on an earlier failure.
            if matches!(src, Type::Var(_) | Type::Error) || matches!(pc.target, Type::Error) {
                continue;
            }
            match pc.convert {
                None => self.check_as_cast(&src, &pc),
                Some(kind) => self.check_convert(&src, kind, &pc),
            }
        }
    }

    /// CV1–CV4, CH5, BL3: reject any `as` cast that isn't lossless widening.
    fn check_as_cast(&mut self, src: &Type, pc: &PendingCast) {
        let t_prim = prim_of(&pc.target);
        let (Some(s), Some(t)) = (prim_of(src), t_prim) else {
            // Not two numbers. What's left that `as` does: a fieldless
            // enum's discriminant (type.enums/E18), and a raw pointer's
            // address. Anything else reinterprets bits, which only `unsafe`
            // may do. Unchecked, `"5" as i64` printed the string's pointer
            // natively and 5 on the interpreter, and `opt as i64` read the
            // optional's tag.
            let to_int = matches!(prim_of(&pc.target), Some(Prim::Int { .. }));
            let fieldless_enum = match src {
                Type::Named(id) => matches!(
                    self.types.get(*id),
                    Some(TypeDef::Enum { variants, .. }) if variants.iter().all(|(_, f)| f.is_empty())
                ),
                _ => false,
            };
            let pointer = matches!(src, Type::RawPtr(_)) || matches!(pc.target, Type::RawPtr(_));
            if let (Type::UnresolvedNamed(param), Some(_), false) = (src, t_prim, pc.in_unsafe) {
                self.check_type_param_cast(param, pc);
                return;
            }
            if *src == pc.target
                || pc.in_unsafe
                || pointer
                || (to_int && fieldless_enum)
                || matches!(src, Type::InterfaceObject { .. } | Type::Never)
            {
                return;
            }
            self.errors.push(TypeError::AsCastNotConvertible {
                src_ty: src.clone(),
                target_name: pc.target_name.clone(),
                span: pc.span,
            });
            return;
        };
        if as_cast_is_lossless(src, &pc.target, s, t) {
            return;
        }
        self.errors.push(TypeError::InvalidCast {
            src_ty: src.clone(),
            dst_ty: pc.target.clone(),
            target_name: pc.target_name.clone(),
            class: classify_invalid_cast(s, t),
            span: pc.span,
        });
    }

    /// `x as i64` on `x: T`. No instantiation is checked on its own, so the
    /// cast has to be lossless for every type the bound admits: `T: Float`
    /// into `f64` is, `T: Integer` into anything isn't (`u128` fits nowhere
    /// else, `i8` fits no unsigned type). A bound that doesn't make `T` a
    /// number leaves nothing for `as` to convert.
    fn check_type_param_cast(&mut self, param: &str, pc: &PendingCast) {
        let bounds = pc.param_bounds.as_deref().unwrap_or(&[]);
        let bound = |name: &str| bounds.iter().any(|b| b.is_name(name));
        let mut members: Vec<Type> = Vec::new();
        if bound("Integer") {
            members.extend([
                Type::I8, Type::I16, Type::I32, Type::I64, Type::I128, Type::Isize,
                Type::U8, Type::U16, Type::U32, Type::U64, Type::U128, Type::Usize,
            ]);
        }
        if bound("Float") {
            members.extend([Type::F32, Type::F64]);
        }
        let could_be = if members.is_empty() {
            None
        } else {
            let t = prim_of(&pc.target).expect("checked by the caller");
            match members.into_iter().find(|m| !as_cast_is_lossless(m, &pc.target, prim_of(m).expect("a number"), t)) {
                Some(m) => Some(m),
                None => return,
            }
        };
        self.errors.push(TypeError::TypeParamCast {
            param: param.to_string(),
            could_be,
            target_name: pc.target_name.clone(),
            span: pc.span,
        });
    }

    /// The bounds of `ty` when it is a type parameter of the function being
    /// checked.
    fn param_bounds_of(&self, ty: &Type) -> Option<Vec<TypeExpr>> {
        match self.ctx.apply(ty) {
            Type::UnresolvedNamed(p) => self.current_type_param_bounds.get(&p).cloned(),
            _ => None,
        }
    }

    /// The `ConvertError` type conversions fail with (CV11). Declared in
    /// `stdlib/builtins.rk`, which is always in scope — a conversion is core
    /// language, so its error can't need an import.
    pub(super) fn convert_error_type(&self) -> Type {
        match self.types.stdlib_type("ConvertError") {
            Some(id) => Type::Named(id),
            None => Type::UnresolvedNamed("ConvertError".to_string()),
        }
    }

    /// The element type of a select arm's channel end. An end whose type isn't
    /// known yet is pinned to `end<T>` for a fresh `T`: a bare fresh variable
    /// was tied to nothing, so an arm's value stayed unsolved and native had no
    /// type for the select.
    fn channel_end_element(&mut self, chan_ty: &Type, end: rask_types::LangItem, span: Span) -> Type {
        if let Some(elem) = self.channel_element_type(chan_ty) {
            return elem;
        }
        let elem = self.ctx.fresh_var();
        if matches!(self.ctx.apply(chan_ty), Type::Var(_)) {
            let end_ty = self.channel_end(end, vec![GenericArg::Type(Box::new(elem.clone()))]);
            let _ = self.unify(chan_ty, &end_ty, span);
        }
        elem
    }

    /// The `SelectError` a waiting `select` ends with (conc.select/CL1).
    /// In `stdlib/builtins.rk` beside `ConvertError`, for the same reason:
    /// `select` is syntax, so its error can't depend on an import.
    fn select_error_type(&self) -> Type {
        match self.types.stdlib_type("SelectError") {
            Some(id) => Type::Named(id),
            None => Type::UnresolvedNamed("SelectError".to_string()),
        }
    }

    /// Each method is defined only where its policy means something, so
    /// anywhere else is a compile error rather than a no-op. A method that
    /// reads as if it did something always did.
    fn check_convert_method(&mut self, src: &Type, kind: ConvertKind, pc: &PendingCast) {
        // A type parameter is a number by its bound.
        let bound = |name: &str| pc.param_bounds.iter().flatten().any(|b| b.is_name(name));
        let src_is_int = matches!(prim_of(src), Some(Prim::Int { .. })) || bound("Integer");
        let src_is_float = matches!(prim_of(src), Some(Prim::Float { .. })) || bound("Float");
        let target_is_int = matches!(prim_of(&pc.target), Some(Prim::Int { .. }));
        let target_is_float = matches!(prim_of(&pc.target), Some(Prim::Float { .. }));
        if !(src_is_int || src_is_float) {
            self.errors.push(TypeError::InvalidConvert {
                message: format!(
                    "`{}` converts a number, but `{}` is not a numeric type",
                    kind.surface(), src
                ),
                span: pc.span,
            });
            return;
        }
        let message = match kind {
            // CV11: any numeric to any numeric.
            ConvertKind::To if target_is_int || target_is_float => None,
            ConvertKind::To => Some(format!(
                "`to` produces a number, but the target `{}` is not a numeric type",
                pc.target_name
            )),
            // CV14: never int→int — there is nothing to round.
            ConvertKind::Round if src_is_int && target_is_int => Some(format!(
                "`round` has nothing to round going from `{}` to `{}` — use `to`, `wrap` or `clamp`",
                src, pc.target_name
            )),
            ConvertKind::Round if target_is_int || target_is_float => None,
            ConvertKind::Round => Some(format!(
                "`round` produces a number, but the target `{}` is not a numeric type",
                pc.target_name
            )),
            // CV12/CV13: integers only. "What would a float wrap?" has no
            // answer, and `clamp` would have to pick a fraction policy silently
            // to stay total — the one thing its name can't say.
            ConvertKind::Wrap | ConvertKind::Clamp if !src_is_int => Some(format!(
                "`{}` works between integer types, but `{}` is a float — a float conversion names its fraction policy: `to`, `round`, `floor` or `ceil`",
                kind.surface(), src
            )),
            ConvertKind::Wrap | ConvertKind::Clamp if !target_is_int => Some(format!(
                "`{}` produces an integer, but the target `{}` is not an integer type",
                kind.surface(), pc.target_name
            )),
            // CV15/CV16: float source, integer target.
            ConvertKind::Floor | ConvertKind::Ceil if !src_is_float => Some(format!(
                "`{}` rounds a float to an integer, but `{}` is not a float — for integer-to-integer use `to`, `wrap` or `clamp`",
                kind.surface(), src
            )),
            ConvertKind::Floor | ConvertKind::Ceil if !target_is_int => Some(format!(
                "`{}` produces an integer, but the target `{}` is not an integer type",
                kind.surface(), pc.target_name
            )),
            _ => None,
        };
        if let Some(message) = message {
            self.errors.push(TypeError::InvalidConvert { message, span: pc.span });
        }
    }

    /// CV11–CV16: reject a conversion method applied where its policy means
    /// nothing. `CheckedOption` has no surface form to reject.
    fn check_convert(&mut self, src: &Type, kind: ConvertKind, pc: &PendingCast) {
        if matches!(kind, ConvertKind::CheckedOption) {
            return;
        }
        self.check_convert_method(src, kind, pc)
    }

    /// V8: an index or count argument accepts any integer type. Used by the
    /// `vec.get(i)` method family so it matches `vec[i]`, which has always
    /// taken any integer. Pinning these to `i64` made the most ordinary loop
    /// in the language — `for i in 0..v.len() { v.get(i) }` — a type error,
    /// because `len()` answers `usize` (V9) and `usize` → `i64` is the one
    /// int→int pair CV1a refuses.
    ///
    /// Deferred like the bracket form so an unsuffixed literal is still a
    /// literal var when it's checked, and the runtime takes the index in an
    /// `int64_t` either way.
    pub(super) fn check_integer_arg(&mut self, container: &Type, index: &Type, span: Span) {
        self.pending_index.push(PendingIndex {
            container: container.clone(),
            index: index.clone(),
            kind: PendingIndexKind::Integer,
            span,
        });
    }

    /// #310: classify a container at an index site. Every index is deferred
    /// to `validate_pending_index` so a literal index can adapt to the
    /// key/element type after constraint solving.
    /// Returns true when the index itself is rejected, so the caller stops
    /// asking what its result type would be.
    pub(super) fn check_index_types(&mut self, container: &Type, index: &Type, span: Span) -> bool {
        match self.classify_index_container(container) {
            Some(IndexContainer::Sequence) => {
                self.pending_index.push(PendingIndex {
                    container: container.clone(),
                    index: index.clone(),
                    kind: PendingIndexKind::Integer,
                    span,
                });
            }
            Some(IndexContainer::Map(key)) => {
                self.pending_index.push(PendingIndex {
                    container: container.clone(),
                    index: index.clone(),
                    kind: PendingIndexKind::MapKey(key),
                    span,
                });
            }
            Some(IndexContainer::Rack) => {
                self.errors.push(TypeError::IndexTypeMismatch {
                    container: self.nameable(&self.ctx.apply(container)),
                    found: index.clone(),
                    kind: IndexErrorKind::NotIndexed,
                    span,
                });
                return true;
            }
            // Unknown / unresolved container — leave it.
            None => {
                if self.is_sequence_type(container) {
                    self.errors.push(TypeError::IndexTypeMismatch {
                        container: self.nameable(&self.ctx.apply(container)),
                        found: index.clone(),
                        kind: IndexErrorKind::NotPositioned,
                        span,
                    });
                } else if let Some(underlying) = self.never_indexed(container) {
                    self.errors.push(TypeError::IndexTypeMismatch {
                        container: self.nameable(&self.ctx.apply(container)),
                        found: index.clone(),
                        kind: IndexErrorKind::NoIndex { underlying },
                        span,
                    });
                    return true;
                }
            }
        }
        false
    }

    /// A settled type that has no `[…]`: `Some` with the underlying type
    /// when it's a nominal type (whose fix is `.value[i]`), `Some(None)` for
    /// anything else that can't be indexed, `None` while the type is still
    /// open or might be indexable. Before this, `p[0]` on a struct reached
    /// MIR lowering with no element type and stopped there.
    fn never_indexed(&self, ty: &Type) -> Option<Option<Type>> {
        let ty = self.ctx.apply(ty);
        let nominal = |id: rask_types::TypeId| self.types.get_nominal_underlying(id).cloned();
        match &ty {
            Type::Unit
            | Type::Bool
            | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64
            | Type::Char
            | Type::Tuple(_)
            | Type::Fn { .. }
            | Type::Result { .. }
            | Type::Union(_)
            | Type::None => Some(None),
            Type::Named(id) => match self.types.get(*id) {
                Some(TypeDef::Struct { .. } | TypeDef::Enum { .. }) => Some(None),
                Some(TypeDef::NominalAlias { .. }) => Some(nominal(*id)),
                _ => None,
            },
            Type::Generic { base, .. } => match self.types.get(*base) {
                Some(TypeDef::NominalAlias { .. }) => Some(nominal(*base)),
                Some(TypeDef::Struct { .. } | TypeDef::Enum { .. })
                    if self.classify_index_container(&ty).is_none() && !self.is_sequence_type(&ty) =>
                {
                    Some(None)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// A `Sequence<T>` is the one unindexable thing worth naming. SEQ41 made
    /// a collection's adapters lazy, so `v.filter(p)[0]` is an ordinary
    /// mistake to make — and it used to reach codegen as "Function not found:
    /// Sequence_index", which tells the reader nothing about what to do.
    fn is_sequence_type(&self, ty: &Type) -> bool {
        match &self.ctx.apply(ty) {
            Type::UnresolvedGeneric { name, .. } => name == "Sequence" || name == "SequenceMut",
            Type::Generic { base, .. } => self.types.type_name(*base).starts_with("Sequence"),
            _ => false,
        }
    }

    /// The element type of something a range index cuts a `[T]` from
    /// (type.arrays/AR1): a `Vec<T>`, a `[T; N]` or a `[T]`.
    pub(super) fn array_run_elem(&self, ty: &Type) -> Option<Type> {
        match ty {
            Type::Array { elem, .. } | Type::ArrayView(elem) => Some((**elem).clone()),
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. }
                if self.generic_base_name(ty) == Some("Vec") =>
            {
                match args.first() {
                    Some(GenericArg::Type(t)) => Some((**t).clone()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Why a container with no `Slice` conformance has no range index, when
    /// there's more to say than the operator's own error (type.operators/IX4):
    /// a SIMD vector or raw pointer isn't a run to cut, a map has no positions,
    /// and a sequence holds no elements. `None` for anything else.
    pub(super) fn range_index_rejection(&self, container: &Type) -> Option<IndexErrorKind> {
        match self.classify_index_container(&self.ctx.apply(container)) {
            Some(IndexContainer::Sequence) => Some(IndexErrorKind::NotCuttable),
            Some(IndexContainer::Map(_)) => Some(IndexErrorKind::NotSliceable),
            Some(IndexContainer::Rack) => Some(IndexErrorKind::NotIndexed),
            None if self.is_sequence_type(container) => Some(IndexErrorKind::NotPositioned),
            None => None,
        }
    }

    /// Recognize the indexable stdlib containers. Returns `None` for anything
    /// whose index type we don't police (user generics, type vars, `Handle`).
    fn classify_index_container(&self, ty: &Type) -> Option<IndexContainer> {
        let ty = ty.peel_heap();
        match ty {
            Type::Array { .. }
            | Type::ArrayView(_)
            | Type::SimdVector { .. }
            | Type::String
            | Type::Bytes
            | Type::RawPtr(_) => {
                Some(IndexContainer::Sequence)
            }
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
                match self.generic_base_name(ty)? {
                    "Vec" => Some(IndexContainer::Sequence),
                    "Rack" => Some(IndexContainer::Rack),
                    "Map" => match args.first() {
                        Some(GenericArg::Type(k)) => Some(IndexContainer::Map((**k).clone())),
                        _ => None,
                    },
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Name of a builtin generic container, matching by TypeId (resolved) or by
    /// spelling (unresolved).
    /// The element type a `for` loop takes out of `ty`.
    ///
    /// Every container the language can walk is named here. Anything else that
    /// has *resolved to a concrete type* is a program that says `for x in 3` —
    /// leaving that alone reported it as "couldn't work out the type of x",
    /// which blames the binding for the container's problem.
    pub(super) fn container_elem_type(&self, ty: &Type) -> ContainerElem {
        let arg = |n: usize| -> Option<Type> {
            let args = match ty {
                Type::UnresolvedGeneric { args, .. } | Type::Generic { args, .. } => args,
                _ => return None,
            };
            match args.get(n) {
                Some(GenericArg::Type(t)) => Some((**t).clone()),
                _ => None,
            }
        };
        match ty {
            Type::Array { elem, .. } | Type::ArrayView(elem) => {
                ContainerElem::Known((**elem).clone())
            }
            // Still open, a generic parameter, or already errored — the body
            // pins these, and an error here would land on working code.
            Type::Var(_) | Type::Error | Type::Never => ContainerElem::Deferred,
            // A type parameter has nothing to walk whatever it stands for: no
            // bound can make it iterable (there is no iterator interface), and
            // nothing checks the loop again per instance. Left open, `walk(Bag)`
            // crashed lowering and `walk(Heap(v))` ran zero times (#3002).
            Type::UnresolvedNamed(name) if self.types.is_type_param_in_scope(name) => ContainerElem::NotIterable,
            // A name with no arguments carries no element type; the body pins it.
            Type::UnresolvedNamed(_) => ContainerElem::Deferred,
            // A `Heap<C>` is walked through its payload, written `*hp`. The
            // loop took it for a user generic and ran zero times over a
            // `Heap<Vec<i64>>`, or crashed lowering over a `Heap<Rack<N>>`
            // (#2892). Method calls don't see through a box either.
            _ if ty.heap_payload().is_some() => ContainerElem::NotIterable,
            Type::Generic { .. } | Type::UnresolvedGeneric { .. } => {
                // Each of these yields its first argument, and each arrives in
                // either spelling: written (`UnresolvedGeneric`) or resolved to
                // the stdlib declaration's id (`Generic`). Matching the written
                // one only is how `for i in (0..n).step(2)` left `i` open — a
                // range literal is spelled out, but what `step` and `rev`
                // return, or a range held in a variable, is the declared
                // `Range<T>` (#1026).
                //
                // `Iterator<T>` is what every `.iter().map(…)` chain resolves
                // to. A range's bounds share the loop variable's type
                // (ctrl.ranges), and without it `mut v = Vec.new()` filled by
                // `v.push(i)` had no element type all the way down to `v[0]`
                // (#620). A `Sequence<T>` yields `T`, which MIR has known since
                // #1046.
                if self.types.is_lang(ty, rask_types::LangItem::Range)
                    || matches!(self.types.builtin_generic_name(ty).as_deref(), Some("Sequence" | "SequenceMut"))
                {
                    return arg(0).map_or(ContainerElem::Deferred, ContainerElem::Known);
                }
                match self.generic_base_name(ty) {
                    Some("Vec") => arg(0).map_or(ContainerElem::Deferred, ContainerElem::Known),
                    // stdlib.collections: a map iterates its (key, value) entries.
                    Some("Map") => match (arg(0), arg(1)) {
                        (Some(k), Some(v)) => ContainerElem::Known(Type::Tuple(vec![k, v])),
                        _ => ContainerElem::Deferred,
                    },
                    // A rack iterates its links.
                    Some("Rack") => match arg(0) {
                        Some(node) => ContainerElem::Known(self.stdlib_ty("Link", vec![node])),
                        None => ContainerElem::Deferred,
                    },
                    // A channel end isn't a sequence. There's no cursor to
                    // advance and no end to reach — you ask it for the next
                    // value and it tells you when the channel closed. `for v in
                    // rx` type-checked on the deferred branch below and then
                    // died in lowering with a type error about the element
                    // (#1067).
                    _ if self.channel_element_type(ty).is_some() => ContainerElem::NotIterable,
                    // A program's own generic type has nothing to walk: there
                    // is no iterator interface to implement (type.sequence),
                    // only methods that return a `Sequence<T>`. Left to the
                    // body, `for x in bag` passed the checker and crashed
                    // lowering (#2893).
                    _ if matches!(ty, Type::Generic { base, .. } if !self.types.declared_by_stdlib(*base)) => {
                        ContainerElem::NotIterable
                    }
                    _ => ContainerElem::Deferred,
                }
            }
            _ => ContainerElem::NotIterable,
        }
    }

    pub(super) fn generic_base_name(&self, ty: &Type) -> Option<&'static str> {
        const NAMES: [&str; 4] = ["Vec", "Map", "Rack", "Link"];
        let name = self.types.builtin_generic_name(ty)?;
        NAMES.iter().copied().find(|n| *n == name)
    }

    /// #310: validate deferred index sites. Runs after constraint solving but
    /// before literal defaults, so an unsuffixed literal index is still a
    /// literal var — it can adapt to an integer Map key instead of forcing i32.
    /// Judge every field/index write against its root binding, now that the
    /// root's type is resolved.
    ///
    /// Writing through a reference is not mutating the binding that holds it: a
    /// `Link<T>` write lands in the node, not in the name holding the link, so a
    /// read-only binding is fine. Any other root gets the read-only-binding
    /// error.
    ///
    /// This runs after constraint solving because the answer depends on the
    /// root's type, and during the statement walk that type is often still a
    /// variable — a link bound by `if e.target? as t` comes from a deferred
    /// `HasField`.
    /// Re-ask "does this method mutate its receiver?" now that the receiver has
    /// a type. A method whose name happens to match some stdlib type's `mutate
    /// self` method is not one — `Handle.close(take self)` is a consume, and
    /// consuming a `let` binding is fine (SYNTAX.md, mem.parameters/PM2).
    fn validate_pending_self_mutations(&mut self) {
        let pending = std::mem::take(&mut self.pending_self_mutations);
        for pm in pending {
            let ty = self.resolve_named(&self.ctx.apply(&pm.ty));
            // Still open after solving: the receiver has its own diagnostic,
            // and guessing here would stack a wronger one on top.
            if matches!(ty, Type::Var(_) | Type::Error) {
                continue;
            }
            if !self.method_mutates_self_ty_under(&ty, &pm.method, &pm.bounds) {
                continue;
            }
            // PS2: a module-level `const` holding a sync box is package state
            // done right — the lock is what makes the write safe — so only a
            // bare one is an error.
            if matches!(pm.kind, super::BindingKind::ModuleConst) && self.is_sync_box(&ty) {
                continue;
            }
            let name = pm.root;
            let span = pm.span;
            match pm.kind {
                super::BindingKind::Let => {
                    self.errors.push(TypeError::MutateConst { name, span })
                }
                super::BindingKind::ModuleConst => {
                    let ty = self.render_type(&ty);
                    self.errors.push(TypeError::MutatePackageState { name, ty, span })
                }
                super::BindingKind::WithRead => {
                    self.errors.push(TypeError::MutateWithBinding { name, span })
                }
                super::BindingKind::Param => self.refuse_param_write(name, span, &pm.ty),
                super::BindingKind::Bound(from) => {
                    self.refuse_bound_write(name, from, span, Some(&pm.method))
                }
                _ => {}
            }
        }
    }

    /// PS2's sanctioned wrappers: the ones that carry their own synchronization,
    /// so a module-level `const` holding one is package state done right rather
    /// than package state got at. `Shared` covers `Shared.mutex` too — the
    /// strategy is a type argument, not a different type (mem.shared-rack-heap/BX2).
    fn is_sync_box(&self, ty: &Type) -> bool {
        if self.types.is_channel_end(ty) {
            return true;
        }
        if self.is_shared_box(ty) {
            return true;
        }
        let name = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => self.types.type_name(*id),
            Type::UnresolvedNamed(n) => n.clone(),
            Type::UnresolvedGeneric { name, .. } => name.clone(),
            _ => return false,
        };
        name.starts_with("Atomic") || name == "Channel"
    }

    pub(super) fn validate_pending_mutations(&mut self) {
        self.validate_pending_self_mutations();
        let pending = std::mem::take(&mut self.pending_mutations);
        for pm in pending {
            // type.arrays/AR6: a `[T]` on the way reads only, whatever the
            // root binding allows, so this comes before the `mut` exemption:
            // `mut vs = v[..]; vs[0].clear()` emptied an element of `v`. Steps
            // run from the write outward, and a pointer or link met before the
            // view means the write lands in what that points at.
            let through_view = self.steps_through_view(pm.steps.iter().copied());
            if through_view && pm.call.as_ref().is_none_or(|call| self.call_mutates_receiver(call)) {
                self.errors.push(TypeError::ArrayViewWrite { how: super::errors::ArrayViewWriteKind::Assign, span: pm.span });
                continue;
            }
            if matches!(pm.kind, super::BindingKind::Mut | super::BindingKind::MutateParam | super::BindingKind::WithView) {
                continue;
            }
            let ty = self.resolve_named(&self.ctx.apply(&pm.ty));
            if self.link_node_type(&ty).is_some() {
                continue;
            }
            // `p.x = v` and `s.buf[i] = v` past a raw pointer write what it
            // points at; the binding holding the pointer is unchanged.
            let through_pointer = pm.steps.iter().any(|id| {
                self.node_types
                    .get(id)
                    .is_some_and(|t| matches!(self.ctx.apply(t), Type::RawPtr(_)))
            });
            if through_pointer {
                continue;
            }
            // A method call writes only if the method does, and a link on the
            // way means it writes the node, not this binding.
            if let Some(call) = &pm.call {
                if !self.call_mutates_receiver(call) {
                    continue;
                }
                let recv = self.resolve_named(&self.ctx.apply(&call.recv));
                let through_link = pm.steps.iter().any(|id| {
                    self.node_types
                        .get(id)
                        .is_some_and(|t| self.link_node_type(&self.resolve_named(&self.ctx.apply(t))).is_some())
                });
                if through_link || (matches!(pm.kind, super::BindingKind::ModuleConst) && self.is_sync_box(&recv)) {
                    continue;
                }
            }
            // Still unknown after solving — stay quiet rather than guess. An
            // unresolved root has its own diagnostic; guessing here would stack
            // a second, wronger one on top.
            if matches!(ty, Type::Var(_) | Type::Error) {
                continue;
            }
            if matches!(pm.kind, super::BindingKind::ModuleConst) && self.is_sync_box(&ty) {
                continue;
            }
            let name = pm.root;
            let span = pm.span;
            match pm.kind {
                super::BindingKind::Let => {
                    self.errors.push(TypeError::MutateConst { name, span })
                }
                super::BindingKind::ModuleConst => {
                    let ty = self.render_type(&ty);
                    self.errors.push(TypeError::MutatePackageState { name, ty, span })
                }
                super::BindingKind::WithRead => {
                    self.errors.push(TypeError::MutateWithBinding { name, span })
                }
                super::BindingKind::Param => self.refuse_param_write(name, span, &pm.ty),
                super::BindingKind::Bound(from) => {
                    self.errors.push(TypeError::MutateBoundName { name, from, span })
                }
                super::BindingKind::Mut | super::BindingKind::MutateParam | super::BindingKind::WithView => {}
            }
        }
    }

    /// Whether a place reaches its root through a `[T]`, with no pointer or
    /// link in between to take the write elsewhere.
    fn place_through_view(&self, place: &Expr) -> bool {
        let steps = std::iter::successors(Self::place_object(place), |e| Self::place_object(e)).map(|e| e.id);
        self.steps_through_view(steps)
    }

    /// The same, over a place's steps from the write outward.
    fn steps_through_view(&self, steps: impl Iterator<Item = NodeId>) -> bool {
        for id in steps {
            let Some(t) = self.node_types.get(&id) else { continue };
            let t = self.resolve_named(&self.ctx.apply(t));
            match t {
                Type::ArrayView(_) => return !self.writable_views.contains(&id),
                Type::RawPtr(_) => return false,
                _ if self.link_node_type(&t).is_some() => return false,
                _ => {}
            }
        }
        false
    }

    /// Whether a deferred method call writes its receiver. A link receiver
    /// writes the node it names, not the place holding the link.
    fn call_mutates_receiver(&mut self, call: &super::PendingCall) -> bool {
        let recv = self.resolve_named(&self.ctx.apply(&call.recv));
        !matches!(recv, Type::Var(_) | Type::Error)
            && self.method_mutates_self_ty_under(&recv, &call.method, &call.bounds)
            && self.link_node_type(&recv).is_none()
    }

    /// A write to a name bound out of another value. The receiver of a
    /// `x?.m(…)` chain is one the user never named, so its error is about the
    /// call.
    fn refuse_bound_write(&mut self, name: String, from: super::BoundFrom, span: Span, method: Option<&str>) {
        match (from, method) {
            (super::BoundFrom::Chain, Some(method)) => {
                let receiver = self.chain_receivers.get(&name).cloned().flatten();
                self.errors.push(TypeError::MutateThroughChain { receiver, method: method.to_string(), span });
            }
            _ => self.errors.push(TypeError::MutateBoundName { name, from, span }),
        }
    }

    pub(super) fn validate_pending_index(&mut self) {
        let pending = std::mem::take(&mut self.pending_index);
        for pi in pending {
            let container = self.ctx.apply(&pi.container);
            let index = self.ctx.apply(&pi.index);
            // Don't pile errors on an already-failed index type.
            if matches!(index, Type::Error) {
                continue;
            }
            match pi.kind {
                PendingIndexKind::Integer => {
                    match self.index_integerness(&index) {
                        Integerness::Yes | Integerness::Unknown => {}
                        Integerness::No => self.errors.push(TypeError::IndexTypeMismatch {
                            container,
                            found: index,
                            kind: IndexErrorKind::ExpectedInteger,
                            span: pi.span,
                        }),
                    }
                }
                PendingIndexKind::MapKey(key) => {
                    let key = self.ctx.apply(&key);
                    if !self.index_matches_key(&index, &key) {
                        self.errors.push(TypeError::IndexTypeMismatch {
                            container,
                            found: index,
                            kind: IndexErrorKind::ExpectedKey(key),
                            span: pi.span,
                        });
                    }
                }
            }
        }
    }

    /// type.simd/LA1: a lane index known at compile time is in range.
    /// An index's value when it is known at compile time: a literal, a
    /// module const, or arithmetic on those (`v[I]`, `v[2 + 2]`).
    fn constant_index(&self, index: &Expr) -> Option<i128> {
        use rask_ast::comptime_if::{self, Fact};
        let mut fact = |e: &Expr| match &e.kind {
            ExprKind::Ident(name) if !self.is_length_param(name) && self.names_module_const(name) => {
                self.module_const_decl(e.id).and_then(|d| self.types.const_int_of(d)).map(Fact::int)
            }
            _ => None,
        };
        match comptime_if::value(index, &mut fact)? {
            Fact::Int(n, _) => Some(n),
            _ => None,
        }
    }

    pub(super) fn validate_lane_indices(&mut self) {
        // A compound assignment (`v[4] += 1.0`) walks its index twice.
        let mut seen = std::collections::HashSet::new();
        for PendingLaneIndex { container, index, span } in std::mem::take(&mut self.pending_lane_index) {
            if !seen.insert(span) {
                continue;
            }
            // `hv[7]` on a `Heap<f32x4>` indexes the vector in the block.
            match self.ctx.apply(&container).peel_heap().clone() {
                ty @ Type::SimdVector { lanes: ArrayLen::Known(lanes), .. } => {
                    if usize::try_from(index).map_or(true, |i| i >= lanes) {
                        self.errors.push(TypeError::LaneIndexOutOfRange { ty, index, lanes, span });
                    }
                }
                _ => {}
            }
        }
    }

    /// Classify an index type as integer / not / can't-tell. A still-unresolved
    /// literal-integer var counts as integer (it defaults to i64); a plain
    /// unresolved var is unknown (don't reject).
    fn index_integerness(&self, index: &Type) -> Integerness {
        match index {
            Type::Var(id) => {
                if self.ctx.is_integer_literal_var(*id) {
                    Integerness::Yes
                } else if self.ctx.is_float_literal_var(*id) {
                    Integerness::No
                } else {
                    Integerness::Unknown
                }
            }
            _ if Self::is_integer_type(index) => Integerness::Yes,
            _ => Integerness::No,
        }
    }

    /// True if `index` can serve as a `Map<K, V>` key.
    ///
    /// The match runs both ways. A literal-integer index adapts to an integer K
    /// (bound, so codegen sees K rather than the default); and an open K takes
    /// the index's type, because `mut m = Map.new()` has no other source for it
    /// — the key comes from the first `m["a"] = 1` and nothing else says what it
    /// is (#1026). Without that, K stayed a variable and every use of `m`
    /// inherited it.
    fn index_matches_key(&mut self, index: &Type, key: &Type) -> bool {
        if let Type::Var(id) = index {
            let id = *id;
            // A literal index adapts to a compatible scalar key, binding the var
            // so the key type flows to codegen instead of defaulting.
            if self.ctx.is_integer_literal_var(id) {
                if Self::is_integer_type(key) {
                    self.ctx.bind_var(id, key.clone());
                    return true;
                }
                // Both open: make them one variable so the literal default
                // settles the key too.
                if let Type::Var(k) = key {
                    if *k != id {
                        self.ctx.bind_var(*k, index.clone());
                    }
                    return true;
                }
                return false;
            }
            if self.ctx.is_float_literal_var(id) {
                if Self::is_float_type(key) {
                    self.ctx.bind_var(id, key.clone());
                    return true;
                }
                if let Type::Var(k) = key {
                    if *k != id {
                        self.ctx.bind_var(*k, index.clone());
                    }
                    return true;
                }
                return false;
            }
            return true; // genuinely unresolved index — don't guess
        }
        if matches!(index, Type::Error) {
            return true;
        }
        if let Type::Var(k) = key {
            if !self.ctx.occurs_in(*k, index) {
                self.ctx.bind_var(*k, index.clone());
            }
            return true;
        }
        if matches!(key, Type::Error) {
            return true;
        }
        // A tuple key element by element, so the literal vars inside `m[(1, 2)]`
        // adapt to the key's widths the same way a bare `m[1]` does. Comparing
        // the two whole types instead rejected the index against its own key
        // type — the error said `cannot index Map<(i32, i32), string> with
        // (i32, i32)`, which reads like a compiler bug because it is one.
        if let (Type::Tuple(ix), Type::Tuple(ky)) = (index, key) {
            return ix.len() == ky.len()
                && ix.iter().zip(ky.iter()).all(|(i, k)| {
                    let (i, k) = (self.ctx.apply(i), self.ctx.apply(k));
                    self.index_matches_key(&i, &k)
                });
        }
        self.types.resolve_type_names(index) == self.types.resolve_type_names(key)
    }

}

/// What `container_elem_type` could work out about a `for` loop's source.
pub(super) enum ContainerElem {
    /// The element type, read off the container.
    Known(Type),
    /// A container whose element type isn't readable here but which the body
    /// legitimately pins — a bare `Range` or a type variable.
    Deferred,
    /// Resolved to something no `for` loop can walk.
    NotIterable,
}

/// Indexable container class at an index site (#310).
enum IndexContainer {
    /// Vec, array, slice, string — position-indexed by an integer.
    Sequence,
    /// `Map<K, V>` — indexed by `K` (carried).
    Map(Type),
    /// `Rack<T>` — not indexed at all: a node is reached through its link.
    Rack,
}

/// A vector index known at compile time, checked against the lane count
/// once the container is solved (type.simd/LA1).
pub(super) struct PendingLaneIndex {
    pub(super) container: Type,
    pub(super) index: i128,
    pub(super) span: rask_ast::Span,
}

/// An index site validated after inference finalizes (mod.rs).
pub(super) struct PendingIndex {
    pub container: Type,
    pub index: Type,
    pub kind: PendingIndexKind,
    pub span: Span,
}

pub(super) enum PendingIndexKind {
    /// Sequence index — must be an integer type.
    Integer,
    /// Map index — must match the carried key type `K`.
    MapKey(Type),
}

/// Whether an index type is an integer (#310).
enum Integerness {
    Yes,
    No,
    /// Unresolved — can't tell, don't reject.
    Unknown,
}

/// A value boxed into `any I` (an `as any I` cast, or a value whose type
/// was still open where it met an `any I`), checked to conform once its type
/// is solved.
pub(super) struct PendingBoxing {
    pub source: Type,
    pub interface_name: String,
    pub decl: Option<rask_types::TypeId>,
    pub args: Vec<Type>,
    /// The bounds of the type parameters in scope where it was boxed.
    pub scope_bounds: std::collections::HashMap<String, Vec<TypeExpr>>,
    pub span: Span,
}

/// A cast/convert site validated after inference finalizes (mod.rs).
pub(super) struct PendingCast {
    pub source: Type,
    pub target: Type,
    /// Original target spelling (`usize`, `i8`, …) for the suggested fix.
    pub target_name: String,
    /// `None` = `as` cast; `Some` = explicit conversion form.
    pub convert: Option<ConvertKind>,
    /// Written inside `unsafe`, where `as` may reinterpret bits.
    pub in_unsafe: bool,
    /// The source's bounds when it is a type parameter: the cast has to hold
    /// for every type they admit.
    pub param_bounds: Option<Vec<TypeExpr>>,
    pub span: Span,
}

/// Primitive scalar classification for conversion rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prim {
    /// `lo` and `hi`: the narrowest and widest it is on any target. They
    /// differ only for `usize` and `isize` (32 and 64).
    Int { lo: u32, hi: u32, signed: bool },
    Float { bits: u32 },
    Bool,
    Char,
}

fn prim_of(ty: &Type) -> Option<Prim> {
    Some(match ty {
        Type::I8 => Prim::Int { lo: 8, hi: 8, signed: true },
        Type::I16 => Prim::Int { lo: 16, hi: 16, signed: true },
        Type::I32 => Prim::Int { lo: 32, hi: 32, signed: true },
        Type::I64 => Prim::Int { lo: 64, hi: 64, signed: true },
        Type::I128 => Prim::Int { lo: 128, hi: 128, signed: true },
        Type::U8 => Prim::Int { lo: 8, hi: 8, signed: false },
        Type::U16 => Prim::Int { lo: 16, hi: 16, signed: false },
        Type::U32 => Prim::Int { lo: 32, hi: 32, signed: false },
        Type::U64 => Prim::Int { lo: 64, hi: 64, signed: false },
        Type::U128 => Prim::Int { lo: 128, hi: 128, signed: false },
        Type::Isize => Prim::Int { lo: 32, hi: 64, signed: true },
        Type::Usize => Prim::Int { lo: 32, hi: 64, signed: false },
        Type::F32 => Prim::Float { bits: 32 },
        Type::F64 => Prim::Float { bits: 64 },
        Type::Bool => Prim::Bool,
        Type::Char => Prim::Char,
        _ => return None,
    })
}

/// Inclusive range of an integer type. `None` for anything that isn't one —
/// a float target takes any literal, and an unresolved type has nothing to say.
/// i128/u128 are checked as i128, which can't represent all of u128; the top of
/// that range needs 128-bit literals to reach anyway.
/// The inclusive range of an integer type. The top is a `u128` because
/// `u128::MAX` is the one bound no signed type can hold.
///
/// A literal is a value, so it's checked against the target being built, the
/// way any constant overflow is: `5_000_000_000` fits a 64-bit `usize` and not
/// a 32-bit one. Conversions are about types and stay target-independent
/// (`is_integer_widening`). The one place the checker asks the target.
pub(super) fn int_range(ty: &Type, target: rask_ast::Target) -> Option<(i128, u128)> {
    Some(match prim_of(&ty.at_target(target))? {
        Prim::Int { lo: 128, signed: false, .. } => (0, u128::MAX),
        Prim::Int { lo: 128, signed: true, .. } => (i128::MIN, i128::MAX as u128),
        Prim::Int { lo, signed: true, .. } => (-(1i128 << (lo - 1)), (1u128 << (lo - 1)) - 1),
        Prim::Int { lo, signed: false, .. } => (0, (1u128 << lo) - 1),
        _ => return None,
    })
}

/// The primitive scalars `as`/conversion forms operate on.
fn is_scalar_ty(ty: &Type) -> bool {
    prim_of(ty).is_some()
}

/// CV1: is this `as` cast lossless widening?
///
/// - int→int: value-preserving widening (wider, and same-signed or unsigned source).
/// - int→float: allowed (spec's own examples use `as`; only float→int is blocked).
/// - float→float: widening only (f32→f64).
/// - char→int: lossless when the target holds a full Unicode scalar (≥32 bits) [CH4].
fn as_cast_is_lossless(src_ty: &Type, tgt_ty: &Type, s: Prim, t: Prim) -> bool {
    if src_ty == tgt_ty {
        return true;
    }
    match (s, t) {
        // On every target: the source at its widest into the target at its
        // narrowest. Two distinct types of one width and sign only meet here as
        // `usize` and `u64` (or `isize` and `i64`), which fit one way.
        (Prim::Int { hi: sb, signed: ss, .. }, Prim::Int { lo: tb, signed: ts, .. }) => match (ss, ts) {
            (true, true) | (false, false) => tb >= sb,
            (false, true) => tb > sb,
            (true, false) => false,
        },
        (Prim::Int { hi, signed, .. }, Prim::Float { bits: fb }) => {
            int_fits_float_exactly(hi, signed, fb)
        }
        (Prim::Float { bits: sb }, Prim::Float { bits: tb }) => tb >= sb,
        (Prim::Char, Prim::Int { lo, .. }) => lo >= 32,
        _ => false,
    }
}

/// CV1: can every value of this integer type land on a float exactly?
///
/// A float holds every integer up to 2^mantissa exactly and nothing past it —
/// `f32` stops at 2^24, `f64` at 2^53. So an `i32` survives an `f64` (2^31 is
/// well under 2^53) and an `i64` doesn't, which is the whole rule. Signed types
/// get one bit of slack because their magnitude is 2^(bits-1); unsigned ones
/// reach 2^bits - 1 and need the full width.
///
/// This is the difference between `as` and `.round<f64>()`. Past the mantissa a
/// float lands on multiples of 2, then 4, then 128 — so `1_000_000_001 as f32`
/// would come back as 1000000000. `as` promises nothing was lost, so it can't
/// be the operator that does that quietly.
fn int_fits_float_exactly(int_bits: u32, signed: bool, float_bits: u32) -> bool {
    let mantissa = match float_bits {
        32 => 24,
        64 => 53,
        _ => return false,
    };
    if signed { int_bits <= mantissa + 1 } else { int_bits <= mantissa }
}

fn classify_invalid_cast(s: Prim, t: Prim) -> InvalidCastClass {
    match (s, t) {
        (Prim::Bool, _) | (_, Prim::Bool) => InvalidCastClass::Bool,
        (Prim::Int { .. }, Prim::Float { .. }) => InvalidCastClass::IntToFloat,
        (Prim::Int { .. }, Prim::Char) => InvalidCastClass::IntToChar,
        (Prim::Float { .. }, Prim::Int { .. }) => InvalidCastClass::FloatToInt,
        (Prim::Float { .. }, Prim::Float { .. }) => InvalidCastClass::FloatNarrowing,
        (Prim::Int { signed: ss, .. }, Prim::Int { signed: ts, .. }) => {
            if ss && !ts {
                InvalidCastClass::SignReinterpret
            } else {
                InvalidCastClass::Narrowing
            }
        }
        _ => InvalidCastClass::Other,
    }
}

/// Does this closure body hand a value out through a `return`?
///
/// A body's type is `Never` both when it panics and when it ends in `return x`
/// — control doesn't fall off the end either way. Only the first means no value
/// ever comes out, and that's the one whose return type nothing constrains.
/// Nested closures don't count: their `return` returns from them.
fn body_returns_a_value(body: &Expr) -> bool {
    fn in_stmts(stmts: &[Stmt]) -> bool {
        stmts.iter().any(in_stmt)
    }
    fn in_stmt(stmt: &Stmt) -> bool {
        match &stmt.kind {
            StmtKind::Return(Some(_)) => true,
            StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => in_expr(e),
            StmtKind::Let { init, .. } => in_expr(init),
            StmtKind::While { body, .. }
            | StmtKind::WhileLet { body, .. }
            | StmtKind::Loop { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::Comptime(body) => in_stmts(body),
            StmtKind::Ensure { body, catch_handler } => {
                in_stmts(body)
                    || catch_handler.as_ref().map_or(false, |(_, h)| in_stmts(h))
            }
            _ => false,
        }
    }
    fn in_expr(expr: &Expr) -> bool {
        match &expr.kind {
            // A nested closure's `return` is its own.
            ExprKind::Closure { .. } | ExprKind::Spawn { .. } => false,
            ExprKind::Block(body) | ExprKind::Loop { body, .. } => {
                in_stmts(body)
            }
            ExprKind::If { then_branch, else_branch, .. } => {
                in_expr(then_branch)
                    || else_branch.as_ref().map_or(false, |e| in_expr(e))
            }
            ExprKind::Match { arms, .. } => arms.iter().any(|a| in_expr(&a.body)),
            _ => false,
        }
    }
    in_expr(body)
}

/// Two access paths reach the same storage when one is a prefix of the other.
/// `p` contains `p.health`; `p.health` and `p.score` are disjoint (F2).
/// An access path as it's written: `v[0].x`, not `v.[0].x`.
pub(super) fn path_text(path: &[String]) -> String {
    let mut out = String::new();
    for (i, step) in path.iter().enumerate() {
        if i > 0 && !step.starts_with('[') {
            out.push('.');
        }
        out.push_str(&step.replace('?', "…"));
    }
    out
}

/// The step `access_path` gives a cut `v[a..b]`: `[a..b]` with each bound
/// a constant, empty for an open end, or `?` when only known at run time.
fn cut_step(start: &Expr, end: &Expr, through: &Expr) -> String {
    let lo = match &start.kind {
        ExprKind::Int(n, _) => n.to_string(),
        _ => "?".to_string(),
    };
    let hi = match (&end.kind, &through.kind) {
        (ExprKind::None, _) => String::new(),
        (ExprKind::Int(n, _), ExprKind::Bool(true)) => (n + 1).to_string(),
        (ExprKind::Int(n, _), _) => n.to_string(),
        _ => "?".to_string(),
    };
    format!("[{lo}..{hi}]")
}

pub(super) fn is_cut(step: &str) -> bool {
    step.starts_with('[') && step.contains("..")
}

/// The elements a step covers as a half-open range, when the source pins
/// them down: `[3]` is 3..4, `[1..]` is 1..end.
fn step_range(step: &str) -> Option<(u64, Option<u64>)> {
    let inner = step.strip_prefix('[')?.strip_suffix(']')?;
    match inner.split_once("..") {
        Some((lo, hi)) => Some((lo.parse().ok()?, if hi.is_empty() { None } else { Some(hi.parse().ok()?) })),
        None => {
            let k: u64 = inner.parse().ok()?;
            Some((k, Some(k + 1)))
        }
    }
}

/// Two index or cut steps whose constant ranges show they share no element.
fn disjoint_steps(x: &str, y: &str) -> bool {
    let (Some((a0, a1)), Some((b0, b1))) = (step_range(x), step_range(y)) else { return false };
    // An empty range overlaps nothing.
    let empty = |lo: u64, hi: Option<u64>| hi.is_some_and(|h| h <= lo);
    empty(a0, a1) || empty(b0, b1) || a1.is_some_and(|e| e <= b0) || b1.is_some_and(|e| e <= a0)
}

/// A cut may hold any element, so it meets every index step its bounds don't
/// rule out.
pub(super) fn paths_overlap(a: &[String], b: &[String]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| {
        x == y || ((is_cut(x) && y.starts_with('[')) || (is_cut(y) && x.starts_with('['))) && !disjoint_steps(x, y)
    })
}

/// `paths_overlap` where any two index steps may name the same element
/// unless their constants differ: `vv[i]` and `vv[j]` meet.
fn cut_paths_overlap(a: &[String], b: &[String]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| x == y || (x.starts_with('[') && y.starts_with('[') && !disjoint_steps(x, y)))
}

/// Does this type hold a projection anywhere inside it?
fn contains_assoc(ty: &Type) -> bool {
    match ty {
        Type::Assoc { .. } => true,
        Type::Result { ok, err } => contains_assoc(ok) || contains_assoc(err),
        Type::Array { elem, .. } | Type::RawPtr(elem) | Type::Heap(elem) | Type::ArrayView(elem) => contains_assoc(elem),
        Type::Tuple(elems) | Type::Union(elems) => elems.iter().any(contains_assoc),
        Type::Fn { params, ret } => params.iter().any(|p| contains_assoc(&p.ty)) || contains_assoc(ret),
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
            args.iter().any(|a| matches!(a, GenericArg::Type(t) if contains_assoc(t)))
        }
        _ => false,
    }
}

/// What a call's argument check needs to know about one parameter.
#[derive(Clone)]
pub(super) struct CallParam {
    /// The parameter's name, or its type when it has none (a function value).
    pub(super) name: String,
    pub(super) is_take: bool,
    pub(super) is_mutate: bool,
    pub(super) is_deleting: bool,
    /// A `Link<T>` parameter: `mutate` writes the node, not the link.
    pub(super) is_link: bool,
}

/// A method call's arguments as written, with what each names, read in the
/// caller's scope. Which ones the method writes is known only once it
/// resolves.
pub(super) struct PendingMethodArgs {
    pub(super) call: NodeId,
    pub(super) callee: String,
    pub(super) receiver: Expr,
    pub(super) args: Vec<CallArg>,
    /// What a write through each argument would land in, `None` for an
    /// argument that names no binding.
    pub(super) targets: Vec<Option<super::PendingMutation>>,
    /// The types of the locals the receiver and arguments are rooted in,
    /// read where the call was written: the check runs after their scope
    /// has closed.
    pub(super) roots: std::collections::HashMap<String, Type>,
}

impl TypeChecker {
    /// PP4: type a call of a C function-like macro. Each argument's Rask type
    /// is the C type it stands for, an unsuffixed literal is C's `int` or
    /// `double` as it would be in C, and the body is typed from those by C's
    /// rules. The call is the Rask number that result type is.
    fn check_c_macro_call(
        &mut self,
        call_id: rask_ast::NodeId,
        def: &super::type_defs::CMacroDef,
        args: &[CallArg],
        span: Span,
    ) -> Type {
        use rask_c_parse::{cexpr, CType};
        let arg_types: Vec<Type> = args.iter().map(|a| self.infer_expr(&a.expr)).collect();
        let fail = |this: &mut Self, problem: String| {
            this.errors.push(TypeError::CMacroCall { name: def.c_name.clone(), problem, span });
            Type::Error
        };
        let (text, body) = match &def.body {
            Ok(b) => b.clone(),
            Err(why) => return fail(self, format!("its body has {}", why)),
        };
        if args.len() != def.params.len() {
            return fail(self, format!("it takes {} arguments and this passes {}", def.params.len(), args.len()));
        }
        let mut c_args = Vec::with_capacity(args.len());
        for (i, ty) in arg_types.iter().enumerate() {
            let mut ty = self.ctx.apply(ty);
            if let Type::Var(id) = ty {
                let pinned = match self.ctx.literal_vars.get(&id) {
                    Some(super::inference::LiteralKind::Integer) => Type::I32,
                    Some(super::inference::LiteralKind::Float) => Type::F64,
                    None => return fail(self, format!("the type of argument {} isn't known yet; give it one", i + 1)),
                };
                let _ = self.unify(&ty, &pinned, span);
                ty = pinned;
            }
            match self.c_type_of(&ty) {
                Some(c) => c_args.push(c),
                None => {
                    let shown = self.render_type(&self.resolve_named(&ty));
                    return fail(self, format!("argument {} is a `{}`, and a C macro takes numbers and pointers", i + 1, shown));
                }
            }
        }
        let reads_memory = cexpr::touches_memory(&body);
        if reads_memory && def.header.is_none() {
            return fail(
                self,
                "its body reads memory or calls C, which only works for a macro from an imported header; add `header:` to its `@c_macro`".to_string(),
            );
        }
        let header = CHeader { checker: self };
        let result = match cexpr::type_of_in(&body, &c_args, &header) {
            Ok(t) => t,
            Err(why) => return fail(self, format!("its body has {}", why)),
        };
        let Some(rask) = self.rask_type_of_c(&result) else {
            return fail(self, "it answers something that isn't a number or a pointer".to_string());
        };
        // Arithmetic is safe; reading memory or calling into C is what
        // `unsafe` is for, as for any C call.
        let takes_pointer = c_args.iter().any(|t| matches!(t, CType::Pointer(_)));
        // A record's C name means something only after its header.
        let names_record = c_args.iter().chain(std::iter::once(&result)).any(points_at_record);
        if names_record && def.header.is_none() {
            return fail(
                self,
                "it's handed a pointer to a struct, which only a macro from an imported header can name; add `header:` to its `@c_macro`".to_string(),
            );
        }
        if reads_memory || takes_pointer {
            self.unsafe_ops.push((span, super::UnsafeCategory::ExternCall));
            if !self.in_unsafe {
                self.errors.push(TypeError::UnsafeRequired {
                    operation: "a C macro that reads memory or calls C".to_string(),
                    span,
                });
            }
        }
        let mut record_headers = Vec::new();
        let spelled: Result<Vec<String>, String> =
            c_args.iter().map(|t| self.c_spelling(t, &mut record_headers)).collect();
        let (arg_c, result_c) = match (spelled, self.c_spelling(&result, &mut record_headers)) {
            (Ok(a), Ok(r)) => (a, r),
            (Err(why), _) | (_, Err(why)) => return fail(self, why),
        };
        self.c_macro_calls.insert(
            call_id,
            cexpr::MacroCall {
                name: def.c_name.clone(),
                symbol: def.name.clone(),
                body: text,
                params: def.params.clone(),
                args: c_args,
                result,
                header: if reads_memory || takes_pointer { def.header.clone() } else { None },
                record_headers,
                arg_c,
                result_c,
            },
        );
        rask
    }

    /// The C type a Rask type stands for in a macro call: a number, or a
    /// pointer to one, to a struct, or to bytes (C's `char *`).
    fn c_type_of(&self, ty: &Type) -> Option<rask_c_parse::CType> {
        use rask_c_parse::CType;
        let ty = self.resolve_named(&self.ctx.apply(ty));
        if let Some(inner) = ty.as_option() {
            return match self.resolve_named(inner) {
                p @ Type::RawPtr(_) => self.c_type_of(&p),
                _ => None,
            };
        }
        match &ty {
            Type::RawPtr(inner) => {
                let pointee = match self.resolve_named(inner) {
                    Type::U8 | Type::I8 => CType::Char,
                    Type::Unit => CType::Void,
                    Type::Named(id) => CType::Named(self.types.type_name(id)),
                    other => self.c_type_of(&other)?,
                };
                Some(CType::Pointer(Box::new(pointee)))
            }
            other => scalar_name(other).and_then(rask_c_parse::cexpr::from_rask_scalar),
        }
    }

    /// The Rask type a C type is, for a macro's result: a number, or a
    /// pointer that may be absent, as every C pointer is (mem.unsafe/PT6).
    fn rask_type_of_c(&self, ty: &rask_c_parse::CType) -> Option<Type> {
        use rask_c_parse::CType;
        if let Some(name) = rask_c_parse::cexpr::rask_scalar(ty, self.types.target()) {
            return Some(scalar_type(name));
        }
        let CType::Pointer(inner) = rask_c_parse::cexpr::canonical(ty) else { return None };
        let pointee = match &*inner {
            CType::Char | CType::SignedChar | CType::UnsignedChar => Type::U8,
            CType::Void => Type::Unit,
            CType::Named(n) => Type::Named(self.types.by_def_name(n)?),
            other => scalar_type(rask_c_parse::cexpr::rask_scalar(other, self.types.target())?),
        };
        Some(Type::option(Type::RawPtr(Box::new(pointee))))
    }

    /// How C spells a type, for the C function a macro call goes to, and
    /// the headers that declare the records it names.
    fn c_spelling(&self, ty: &rask_c_parse::CType, headers: &mut Vec<String>) -> Result<String, String> {
        use rask_ast::attr::CName;
        use rask_c_parse::CType;
        Ok(match ty {
            CType::Pointer(inner) => format!("{} *", self.c_spelling(inner, headers)?),
            CType::Void => "void".to_string(),
            CType::Char => "char".to_string(),
            CType::Named(n) => {
                let id = self.types.by_def_name(n);
                let short = id.map_or_else(|| n.clone(), |id| self.types.shown_name(id));
                match id.and_then(|id| self.c_names.get(&id)) {
                    Some((CName::Spelled(c), header)) => {
                        if let Some(h) = header {
                            if !headers.contains(h) {
                                headers.push(h.clone());
                            }
                        }
                        c.clone()
                    }
                    Some((CName::Nameless, _)) => {
                        return Err(format!("`{}` is a C record declared inside another with neither a tag nor a member name, so C has no way to write its type", short))
                    }
                    None => {
                        return Err(format!(
                            "`{}` is declared in Rask, so C has no name for it; if it mirrors a C type, say which with `@c_name(\"struct name\")`",
                            short
                        ))
                    }
                }
            }
            other => rask_c_parse::cexpr::spell(other).to_string(),
        })
    }
}

/// A pointer, at any depth, to a struct or union.
fn points_at_record(ty: &rask_c_parse::CType) -> bool {
    match ty {
        rask_c_parse::CType::Pointer(inner) => points_at_record(inner),
        rask_c_parse::CType::Named(_) => true,
        _ => false,
    }
}

/// What typing a macro that reads memory asks of the header: its structs'
/// fields and its functions, as the translation declared them.
struct CHeader<'a> {
    checker: &'a TypeChecker,
}

impl rask_c_parse::cexpr::Header for CHeader<'_> {
    fn field(&self, record: &rask_c_parse::CType, field: &str) -> Option<rask_c_parse::CType> {
        let rask_c_parse::CType::Named(name) = record else { return None };
        let id = self.checker.types.by_def_name(name)?;
        let fields = match self.checker.types.get(id)? {
            rask_types::TypeDef::Struct { fields, .. } | rask_types::TypeDef::Union { fields, .. } => fields,
            _ => return None,
        };
        // A C field named like a Rask keyword was renamed with a `_`.
        let (_, ty) = fields
            .iter()
            .find(|(n, _)| n == field)
            .or_else(|| fields.iter().find(|(n, _)| *n == format!("{}_", field)))?;
        // As C reads a member: a struct stays one, an array becomes a pointer
        // to its first element.
        match self.checker.resolve_named(ty) {
            Type::Named(id) => Some(rask_c_parse::CType::Named(self.checker.types.type_name(id))),
            Type::Array { elem, .. } => {
                let elem = match self.checker.resolve_named(&elem) {
                    Type::U8 | Type::I8 => rask_c_parse::CType::Char,
                    Type::Named(id) => rask_c_parse::CType::Named(self.checker.types.type_name(id)),
                    other => self.checker.c_type_of(&other)?,
                };
                Some(rask_c_parse::CType::Pointer(Box::new(elem)))
            }
            other => self.checker.c_type_of(&other),
        }
    }

    fn function(&self, name: &str) -> Option<(Vec<rask_c_parse::CType>, rask_c_parse::CType, bool)> {
        let (params, ret, variadic) = self.checker.c_functions.get(name)?;
        let ps = params
            .iter()
            .map(|p| resolve_type_expr(p, &self.checker.types).ok().and_then(|t| self.checker.c_type_of(&t)))
            .collect::<Option<Vec<_>>>()?;
        let ret = match ret {
            None => rask_c_parse::CType::Void,
            Some(r) => self.checker.c_type_of(&resolve_type_expr(r, &self.checker.types).ok()?)?,
        };
        Some((ps, ret, *variadic))
    }
}

/// The Rask spelling of a scalar type, as `cexpr` maps C types to and from.
fn scalar_name(ty: &Type) -> Option<&'static str> {
    Some(match ty {
        Type::Bool => "bool",
        Type::I8 => "i8",
        Type::U8 => "u8",
        Type::I16 => "i16",
        Type::U16 => "u16",
        Type::I32 => "i32",
        Type::U32 => "u32",
        Type::I64 => "i64",
        Type::U64 => "u64",
        Type::F32 => "f32",
        Type::F64 => "f64",
        _ => return None,
    })
}

fn scalar_type(name: &str) -> Type {
    match name {
        "bool" => Type::Bool,
        "i8" => Type::I8,
        "u8" => Type::U8,
        "i16" => Type::I16,
        "u16" => Type::U16,
        "i32" => Type::I32,
        "u32" => Type::U32,
        "i64" => Type::I64,
        "u64" => Type::U64,
        "f32" => Type::F32,
        _ => Type::F64,
    }
}

/// A variable, or a field or element of one: storage `&` can point at.
fn is_place(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(_) => true,
        ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => is_place(object),
        _ => false,
    }
}

impl TypeChecker {
    /// The type of an `if` or `match` from its arms' types. The arms agree,
    /// except that when one is a `T?` and another a bare `T`, the whole is the
    /// `T?` and the bare arm gains the layer, as it would at an assignment
    /// (type.optionals/OPT6): `if c { none } else { 5 }` is an `i64?`.
    ///
    /// Each arm used to be made equal to the others before anything knew the
    /// target, so `none` and `5` never met in the middle (#1692).
    /// An integer slot the arms of an `if` or `match` fill.
    fn integer_slot(&self, slot: Option<&Type>) -> Option<Type> {
        slot.map(|t| self.ctx.apply(t)).filter(Self::is_integer_type)
    }

    /// `join_arms`, but into the typed slot the whole expression fills when
    /// that slot is an integer: each arm widens into it on its own (CV1a).
    /// Joined with each other first, `let z: i64 = if c { a } else { 0 }`
    /// with `a: i32` made the `0` an `i32` too and then refused the `i32`
    /// against the `i64`.
    pub(super) fn join_arms_in(&mut self, arms: Vec<(Type, rask_ast::NodeId)>, slot: Option<&Type>, span: Span) -> Type {
        let Some(want) = self.integer_slot(slot) else {
            return self.join_arms(arms, span);
        };
        for (ty, node) in arms {
            self.coerce_into(CoercionSite::Branch, ty, want.clone(), Some(node), span);
        }
        want
    }

    pub(super) fn join_arms(&mut self, arms: Vec<(Type, rask_ast::NodeId)>, span: Span) -> Type {
        if arms.is_empty() {
            return self.ctx.fresh_var();
        }
        // The arm with the most optional layers is what the others widen
        // into: `if c { y } else { inner }` with `y: i64??` and `inner: i64?`
        // is an `i64??`, and `inner` is its present branch (OPT31). Taking the
        // first optional arm made `inner` the target and `y` a mismatch.
        let depths: Vec<usize> = arms.iter().map(|(ty, _)| self.option_depth(ty)).collect();
        let deepest = depths.iter().copied().max().unwrap_or(0);
        let optional_arm = (deepest > 0).then(|| depths.iter().position(|d| *d == deepest)).flatten();
        let Some(target_at) = optional_arm else {
            // An arm that already is an `any Interface` is what the others
            // join into, and each of them is boxed once its type settles.
            // `if c { h.label } else { Tag(…) }` took the first arm's type
            // and boxed neither, so the `else` value was a bare struct where
            // the box goes, and the first call through it read a vtable out
            // of the struct.
            let target_at = arms
                .iter()
                .position(|(ty, _)| matches!(self.ctx.apply(ty), Type::InterfaceObject { .. }))
                .unwrap_or(0);
            let target = arms[target_at].0.clone();
            for (i, (ty, node)) in arms.into_iter().enumerate() {
                if i == target_at {
                    continue;
                }
                self.pending_interface_coercions.push((node, target.clone(), ty.clone(), self.boxing_package(span)));
                // Into an `any I` arm the others are boxed, which only a
                // coercion does; equal they'd have to be the interface.
                if matches!(self.ctx.apply(&target), Type::InterfaceObject { .. }) {
                    self.coerce_into(CoercionSite::Branch, ty, target.clone(), Some(node), span);
                } else {
                    self.ctx.add_constraint(TypeConstraint::Equal(target.clone(), ty, span));
                }
            }
            return target;
        };
        let target = arms[target_at].0.clone();
        for (i, (ty, node)) in arms.into_iter().enumerate() {
            if i == target_at {
                continue;
            }
            // A bare `none` has an open payload and is the target's own
            // absent branch; any other arm with as many layers is the same type.
            let shallower = depths[i] < deepest && !matches!(
                self.ctx.apply(&ty).as_option().map(|inner| self.ctx.apply(inner)),
                Some(Type::Var(_))
            );
            if depths[i] > 0 && !shallower {
                self.ctx.add_constraint(TypeConstraint::Equal(target.clone(), ty, span));
            } else {
                self.coerce_into(
                    rask_ast::coercion::CoercionSite::Branch,
                    ty,
                    target.clone(),
                    Some(node),
                    span,
                );
            }
        }
        target
    }

    /// How many optional layers a type has as far as it is known: 2 for `i64??`.
    fn option_depth(&self, ty: &Type) -> usize {
        let mut depth = 0;
        let mut at = self.ctx.apply(ty);
        while let Some(inner) = at.as_option() {
            depth += 1;
            at = self.ctx.apply(inner);
        }
        depth
    }
}

/// What the arms of one `match` so far are known to take.
#[derive(Default)]
struct ArmReach {
    /// The catch-all that closed the match, as written.
    closed_by: Option<String>,
    /// Variants tested by a bare, unguarded arm, with their enum when the
    /// scrutinee is a `T or E` and the arm could name either side's.
    tags: std::collections::HashSet<(Option<rask_types::TypeId>, String)>,
    /// Literals and constants tested by an unguarded arm: the value when it's
    /// known, and the pattern as written.
    values: Vec<(Option<rask_ast::expr::Literal>, String)>,
}

/// A literal as it's written in a pattern, for diagnostics.
fn shown_literal(lit: &rask_ast::expr::Literal) -> String {
    use rask_ast::expr::Literal;
    match lit {
        Literal::Int(n) => n.to_string(),
        Literal::Float(f) => format!("{f:?}"),
        Literal::Bool(b) => b.to_string(),
        Literal::Str(s) => format!("{s:?}"),
        Literal::Char(c) => format!("{c:?}"),
    }
}

/// An unsuffixed literal, kept until its type is known (type.primitives/L9).
#[derive(Debug, Clone, Copy)]
pub(crate) enum PendingLiteral {
    /// The token's value, and whether it's a bit pattern above `i128::MAX`.
    Int(i128, bool),
    Float(f64),
}

impl TypeChecker {
    /// The body of a closure with no written return type has a settled value
    /// that isn't a `T or E`, while its return type has become one.
    fn tail_fills_error_slot(&self, body_ty: &Type, ret: &Type) -> bool {
        let ret = self.ctx.apply(ret);
        if !matches!(&ret, Type::Result { err, .. } if !matches!(**err, Type::None)) {
            return false;
        }
        !matches!(
            self.ctx.apply(body_ty),
            Type::Result { .. } | Type::Var(_) | Type::Never | Type::Error
        )
    }
}

/// What a stdlib module has, sorted: its types and its public functions.
pub(super) fn module_members(module: &str) -> Vec<String> {
    let reg = rask_stdlib::StubRegistry::load();
    let exports = rask_stdlib::modules::exports(module);
    let mut available: Vec<String> = exports
        .types
        .iter()
        .cloned()
        .chain(exports.enums.iter().map(|(n, _)| n.clone()))
        .chain(exports.functions.iter().cloned())
        .chain(reg.methods(module).iter().filter(|m| m.is_pub && !m.unimplemented).map(|m| m.name.clone()))
        .collect();
    available.sort();
    available.dedup();
    available
}


/// A static call's receiver written through a transparent alias, as the
/// declaration it names (`base`, pinned to `declared` when the alias was) and
/// the arguments it stands for there.
pub(super) struct AliasReceiver {
    base: String,
    declared: Option<rask_types::TypeId>,
    args: Vec<TypeExpr>,
}
