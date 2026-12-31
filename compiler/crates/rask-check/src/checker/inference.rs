// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Type inference context and constraint tracking.

use std::collections::HashMap;

use rask_ast::{coercion::CoercionSite, NodeId, Span};

use rask_types::{GenericArg, Type, TypeVarId};

/// A constraint generated during type inference.
#[derive(Debug, Clone)]
pub enum TypeConstraint {
    /// Two types must be equal.
    Equal(Type, Type, Span),
    /// Type must have a field with given name and type.
    HasField {
        ty: Type,
        field: String,
        expected: Type,
        span: Span,
        /// V5: Self type at constraint creation site (for private field checks)
        self_type: Option<Type>,
        /// The receiver is the object of an `a?.b`: once its type is known,
        /// peel exactly one optional layer, or reject a non-optional. A plain
        /// `.b` never looks through an optional (it may be absent).
        through_chain: bool,
    },
    /// AT6/AT8: `result` is `base.assoc` read through the applied interface
    /// `bound` — the bound a generic callee put on the parameter `base` stands
    /// for. Deferred until `base` is concrete. `args` fills the callee's other
    /// parameters if the bound names them (`T: Mul<U>`).
    Projection {
        base: Type,
        bound: rask_ast::ty::TypeExpr,
        args: Vec<(String, Type)>,
        assoc: String,
        result: Type,
        span: Span,
    },
    /// type.simd/MM1: a call to a `@lanewise` function. Its arguments met
    /// `arg` rather than the type parameter `param`; once `arg` settles, a
    /// vector makes `param` its lane type and the call runs per lane, and
    /// anything else is `param` itself. Deferred, because an argument's type
    /// often settles only after the call is walked.
    Lanewise {
        param: Type,
        arg: Type,
        call: NodeId,
        span: Span,
    },
    /// A call to a generic function whose return type the checker infers,
    /// made before that return settled. `ret` is the callee's own return
    /// type, still spelled with its parameters' names once it settles;
    /// `args` are this call's type arguments and `result` the call's type.
    /// Once `ret` is more than a variable, `result` is `ret` with `args`
    /// filled in. Substituting the open variable at the call matched no name,
    /// so the caller got the callee's bare `T` (#2876).
    GenericReturn {
        ret: Type,
        args: Vec<(String, Type)>,
        result: Type,
        span: Span,
    },
    /// Type must have a method with given signature.
    HasMethod {
        ty: Type,
        method: String,
        args: Vec<Type>,
        ret: Type,
        span: Span,
        /// CALL6: the MethodCall expression's NodeId, so the resolved target
        /// can be recorded once dispatch settles. `None` for synthetic
        /// constraints with no originating call node (e.g. union sub-checks).
        call_node: Option<NodeId>,
    },
    /// A value is being put somewhere with a declared type, and may need to
    /// gain `T?` / `T or E` layers on the way in. Deferred, because whether it
    /// needs any depends on the target resolving first.
    ///
    /// `site` says which position this is. It comes from the list MIR lowering
    /// wraps at, so "can a bare `E` go to the error branch here" is one match
    /// on one enum instead of one rule per position (#701).
    Coerce {
        value: Type,
        target: Type,
        site: CoercionSite,
        /// The expression being coerced, when there is one node to point at.
        ///
        /// Only needed where the decision this constraint makes has to reach a
        /// backend: ER32's error branch erases a concrete error into
        /// `any Interface`, and MIR boxes at the *value*, keyed by its node. `None`
        /// for positions that never erase.
        value_node: Option<NodeId>,
        span: Span,
    },
    /// ER27: scrutinee is a `T or E`, and `narrow_ty` must match either `T`
    /// or a component of `E`. Deferred so method-call return types can
    /// resolve before the pattern side is decided.
    TypePatternMatches {
        scrutinee: Type,
        narrow_ty: Type,
        /// The `as` binding's type, settled to the branch the test picks. A
        /// generic written bare (`r is TrySendError as e`) binds the branch
        /// with its arguments, `TrySendError<i64>`, not the bare name.
        bound: Option<Type>,
        ty_name: String,
        span: Span,
    },
    /// ER14a: `value ?? default`. Which of the three cases applies depends on
    /// the right side's shape, which often isn't known until a method-call
    /// return type resolves — so the whole decision waits here.
    /// ctrl.ensure/ER2: `ensure expr catch e => { … }` — `e` is the error branch of
    /// whatever the body's last expression turns out to produce. That is almost
    /// never known at the `ensure`: the body is a method call, and its return
    /// type is still a variable when the handler is checked. Same shape as
    /// `Unwrap` below, and the same reason — carry the question until the
    /// operand settles, or the binding stays a free variable forever and
    /// `e.message()` has no receiver type to dispatch on.
    ErrorBranch {
        value: Type,
        result: Type,
        span: Span,
    },
    /// `*operand` — what the `*` reads depends on what the operand is: a
    /// `Heap<T>` lends its `T`, a raw pointer yields its pointee and needs
    /// `unsafe`. `*hs.pop()?` doesn't know which until the method's return
    /// type resolves, so the question waits here (#1700).
    Deref {
        operand: Type,
        result: Type,
        span: Span,
        /// Was the `*` inside `unsafe {}`? The solver runs after the walk
        /// has left the block.
        in_unsafe: bool,
        /// `*p = v`: the assignment reports the write itself.
        assign_target: bool,
    },
    /// `!operand` — a `bool` negates to a `bool`, a mask lane by lane to a
    /// mask (type.simd/K2). `a != b` is `!a.eq(b)`, and the `eq`'s result is
    /// often still open at the `!`, so the question waits here.
    Not {
        operand: Type,
        result: Type,
        span: Span,
    },
    /// `x!` — the payload of whatever `value` turns out to wrap.
    ///
    /// The shape usually isn't known at the `!`: `v.get(0)!` has to wait for the
    /// method's return type to resolve. Returning a fresh variable and moving on
    /// left the result permanently disconnected from the operand, so it stayed
    /// open forever even once the operand settled.
    Unwrap {
        value: Type,
        result: Type,
        span: Span,
    },
    /// `object[index]` — the element type of whatever `object` turns out to be.
    ///
    /// The container's shape often isn't known at the index: `state.entities[h]`
    /// has to wait for the field's type to resolve. Handing back a fresh
    /// variable left the result disconnected from the container forever, so it
    /// stayed open however the field later settled.
    Index {
        object: Type,
        /// Carried so #310's index-type check can run again once the container
        /// is known — at the index site it had nothing to classify against.
        index: Type,
        result: Type,
        span: Span,
    },
    /// `a?.b` — the chain's result, once `b`'s own type is known.
    ///
    /// A chain unwraps: `a.inner?.v` where `v: string?` is a `string?`, not a
    /// `string??`. Both absences mean the same thing to the caller, so there is
    /// nothing to keep apart (`type.optionals/OPT10`). Deciding that at the
    /// access doesn't work — the field's type comes from a `HasField` that
    /// hasn't been solved yet, so "is it already an option?" was asked of a
    /// bare variable and always answered no. The result then said `T??` while
    /// both runtimes handed back a `T?`, and every position that names the
    /// type — `chain ?? "default"` — refused to compile (#938). Same shape as
    /// `Index` above, and the same fix: carry the question until the input
    /// settles.
    OptionalChain {
        field: Type,
        result: Type,
        span: Span,
    },
    Coalesce {
        /// The `??` expression itself, so the settled case can be recorded
        /// for the backends — a still-wrapped `??` yields the left operand
        /// as-is, a collapsing one yields the payload.
        node: NodeId,
        /// The fallback, which an integer widening into the payload is
        /// recorded against.
        default_node: NodeId,
        value: Type,
        default: Type,
        result: Type,
        /// The two operands' own spans. `??` applied to something that can't
        /// be missing has to underline which half is the problem, and the
        /// whole-expression span can't say "this side always has a value,
        /// so that side is dead" (#662).
        value_span: Span,
        default_span: Span,
        span: Span,
    },
    /// OPT32: `take <place>` — the place has to be a `T?`, and the expression
    /// yields that same `T?`.
    ///
    /// Deferred because the place is usually a field, whose type arrives from
    /// its own constraint: `take conn.pending` meets an unresolved place. The
    /// walk used to settle it by unifying the place with a fresh `T?`, which
    /// answered the question instead of asking it — a non-optional place then
    /// failed inside the field's constraint with a message about `_?`.
    TakePlace {
        place: Type,
        result: Type,
        span: Span,
    },
    /// The element type of a container being iterated.
    ///
    /// A field's type arrives as a deferred `HasField`, so `for t in self.tables`
    /// meets an unresolved container at the loop. Handing back a fresh variable
    /// with nothing tying it to the container left the element open however the
    /// field later resolved; this comes back for it once the container settles.
    ElementOf {
        container: Type,
        elem: Type,
        /// The loop's source expression.
        node: rask_ast::NodeId,
        span: Span,
    },
    /// A `[...]` literal whose slot wasn't known when it was walked.
    ///
    /// The slot picks the literal's shape (std.collections/C9), and a method
    /// argument's slot is the parameter, which isn't known until the receiver
    /// is: `Bytes.new().add([7, 8])`. `literal` is the literal's type, a
    /// variable until the call resolves; then the elements are put into
    /// whatever collection it turned out to be. A literal nothing ever pins
    /// becomes a fixed array of its elements, as it would have on its own.
    CollectionLiteral {
        literal: Type,
        elems: Vec<LiteralElem>,
        span: Span,
    },
}

/// One member of a deferred collection literal.
#[derive(Debug, Clone)]
pub struct LiteralElem {
    pub ty: Type,
    pub span: Span,
    /// The member is a `[...]` literal deferred the same way, so it takes the
    /// element slot's shape rather than coercing into it.
    pub nested: bool,
}

/// Kind of unsuffixed literal (for deferred defaulting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiteralKind {
    Integer,
    Float,
}

/// State for type inference and unification.
#[derive(Debug, Default)]
pub struct InferenceContext {
    /// Counter for fresh type variables.
    pub(super) next_var: u32,
    /// Substitutions: TypeVarId -> Type.
    pub(super) substitutions: HashMap<TypeVarId, Type>,
    /// Constraints collected during inference.
    pub(super) constraints: Vec<TypeConstraint>,
    /// Type vars created for unsuffixed literals. Defaults applied after solving.
    pub(super) literal_vars: HashMap<TypeVarId, LiteralKind>,
    /// What each unsuffixed integer literal said, so the default can widen when
    /// i32 is too narrow to hold it.
    pub(super) literal_int_values: HashMap<TypeVarId, i128>,
    /// Variables with an answer of last resort: used only if nothing else
    /// constrains them. See `default_var_to`.
    pub(super) var_defaults: HashMap<TypeVarId, Type>,
}

impl InferenceContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a fresh type variable.
    pub fn fresh_var(&mut self) -> Type {
        let id = TypeVarId(self.next_var);
        self.next_var += 1;
        Type::Var(id)
    }

    /// Create a fresh type variable for an unsuffixed literal.
    /// After constraint solving, unresolved literal vars default to i64/f64.
    pub fn fresh_literal_var(&mut self, kind: LiteralKind) -> Type {
        let id = TypeVarId(self.next_var);
        self.next_var += 1;
        self.literal_vars.insert(id, kind);
        Type::Var(id)
    }

    /// True if `id` is an unsuffixed integer-literal var not yet resolved to a
    /// concrete type. Used by index checking to let a literal index adapt.
    pub fn is_integer_literal_var(&self, id: TypeVarId) -> bool {
        !self.substitutions.contains_key(&id)
            && matches!(self.literal_vars.get(&id), Some(LiteralKind::Integer))
    }

    /// True if `id` is an unsuffixed float-literal var not yet resolved.
    pub fn is_float_literal_var(&self, id: TypeVarId) -> bool {
        !self.substitutions.contains_key(&id)
            && matches!(self.literal_vars.get(&id), Some(LiteralKind::Float))
    }

    /// Bind a type variable to a concrete type. Only for callers that have
    /// already ensured `id` is unresolved (e.g. a fresh literal var).
    pub fn bind_var(&mut self, id: TypeVarId, ty: Type) {
        self.substitutions.insert(id, ty);
    }

    /// Remember what an unsuffixed integer literal actually said, so defaulting
    /// can tell `3` from `3000000000`.
    pub fn record_literal_int(&mut self, id: TypeVarId, value: i128) {
        self.literal_int_values.insert(id, value);
    }

    /// The type an unsuffixed literal takes when nothing else decides it.
    ///
    /// i64 is the default (type.primitives/L1), but only where the value fits:
    /// past `i64::MAX` the narrowest type that holds it wins, which is how
    /// `18446744073709551615` on its own comes out a `u64` rather than an
    /// `i128`. i32 used to be the default, and counters and totals overflowed
    /// far from the literal that picked the width (#1935).
    ///
    /// The one answer for every place that needs it: defaulting, an early bind
    /// that can't wait for defaulting, and an error naming the literal's type.
    /// The error used to say `i64` while the literal became an `i32` (#1523).
    /// Later passes read the type this settles on from the node-type table;
    /// none of them picks a default of its own.
    pub fn literal_default(&self, id: TypeVarId, kind: LiteralKind) -> Type {
        match kind {
            LiteralKind::Integer => match self.literal_int_values.get(&id) {
                Some(&v) if i64::try_from(v).is_ok() => Type::I64,
                Some(&v) if u64::try_from(v).is_ok() => Type::U64,
                Some(_) => Type::I128,
                None => Type::I64,
            },
            LiteralKind::Float => Type::F64,
        }
    }

    /// Apply defaults for unresolved literal type vars.
    ///
    /// A literal var can be bound to another *variable* rather than a type —
    /// `echo(7)` unifies the literal with the fresh variable standing for the
    /// method's `E`, and which of the two ends up pointing at the other depends
    /// on unification order. Defaulting only the literal var itself then leaves
    /// the other one free forever, and a type argument that stays a variable
    /// mangles to `_`. So follow the chain: whatever a literal ultimately
    /// resolves to, if it's still an unbound variable, that's what needs the
    /// default.
    pub fn apply_literal_defaults(&mut self) {
        self.apply_literal_defaults_where(|_| true);
    }

    /// `apply_literal_defaults` for the literal vars `wanted` picks. A method
    /// call on a literal receiver (`3.75.powi(2)`) can't be resolved until the
    /// receiver has a type, but its argument literals must stay open until it
    /// is, or they default on their own and then fail the method's signature.
    pub fn apply_literal_defaults_where(&mut self, wanted: impl Fn(TypeVarId) -> bool) {
        let pending: Vec<(TypeVarId, LiteralKind)> = self
            .literal_vars
            .iter()
            .filter(|(&id, _)| wanted(id))
            .map(|(&id, &kind)| (id, kind))
            .collect();
        let mut defaults: HashMap<TypeVarId, Type> = HashMap::new();
        for (var_id, kind) in pending {
            let default = self.literal_default(var_id, kind);
            // Follow the chain. An unresolved literal var applies to itself, so
            // this covers the plain case too; a literal already bound to a
            // concrete type isn't a variable and needs nothing.
            let Type::Var(tail) = self.apply(&Type::Var(var_id)) else { continue };
            // Two literals can land on the same variable — a wide one and a
            // narrow one. Take the wider, so nothing gets truncated. A float
            // outranks every integer: `let a = 3` times `let b = 2.5` is
            // `3.0 * 2.5` (type.primitives/CV1a). Ranked equal, the answer was
            // whichever literal the hash map visited first, and native printed
            // `7` or `7.5` from one run to the next.
            let rank = |t: &Type| match t {
                Type::I64 => 0,
                Type::U64 => 1,
                Type::I128 => 2,
                Type::F64 => 3,
                _ => 0,
            };
            match defaults.get(&tail) {
                Some(existing) if rank(existing) >= rank(&default) => {}
                _ => { defaults.insert(tail, default); }
            }
        }
        self.substitutions.extend(defaults);
    }

    /// Give a variable an answer of last resort.
    ///
    /// A closure whose body diverges is the case this exists for.
    /// `spawn { panic("boom") }` never returns, so no constraint ever
    /// reaches the closure's return variable and inference finishes with it
    /// open — which used to leave every consumer inventing a width for a value
    /// that doesn't exist. `Never` is the honest answer and it already lowers
    /// to void.
    ///
    /// A default, not a binding, because a `return` in the same body is a real
    /// constraint and has to win. Return coercions are deferred, so at the
    /// point the closure is checked there is no way to know yet whether one
    /// exists.
    pub fn default_var_to(&mut self, id: TypeVarId, ty: Type) {
        self.var_defaults.insert(id, ty);
    }

    /// Apply the answers of last resort, for variables nothing else solved.
    pub fn apply_var_defaults(&mut self) {
        let pending: Vec<(TypeVarId, Type)> = self
            .var_defaults
            .iter()
            .map(|(&id, ty)| (id, ty.clone()))
            .collect();
        for (id, ty) in pending {
            // Follow the chain, the same way literal defaults do: the variable
            // may have been unified with another that is itself still open.
            if let Type::Var(tail) = self.apply(&Type::Var(id)) {
                self.substitutions.insert(tail, ty);
            }
        }
    }

    /// Add a constraint.
    pub fn add_constraint(&mut self, constraint: TypeConstraint) {
        self.constraints.push(constraint);
    }

    /// Apply all known substitutions to a type.
    pub fn apply(&self, ty: &Type) -> Type {
        match ty {
            Type::Var(id) => {
                if let Some(resolved) = self.substitutions.get(id) {
                    self.apply(resolved)
                } else {
                    ty.clone()
                }
            }
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args.iter().map(|a| self.apply_generic_arg(a)).collect(),
            },
            Type::Heap(inner) => Type::Heap(Box::new(self.apply(inner))),
            Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
                name: name.clone(),
                args: args.iter().map(|a| self.apply_generic_arg(a)).collect(),
            },
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|t| t.map(|t| self.apply(t))).collect(),
                ret: Box::new(self.apply(ret)),
            },
            Type::Tuple(elems) => Type::Tuple(elems.iter().map(|t| self.apply(t)).collect()),
            // AT3: solving the base is all that happens here — reading `Out`
            // off the conformance needs the type table, so `resolve_named` does
            // it once the base is concrete.
            Type::Assoc { base, name } => Type::Assoc {
                base: Box::new(self.apply(base)),
                name: name.clone(),
            },
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(self.apply(elem)),
                len: len.map(|t| self.apply(t)),
            },
            // These three carry a type and used to fall through to the clone,
            // so a variable inside one stayed spelled as a variable even after
            // it was solved. `let b = unsafe v.as_ptr()` on an inferred `Vec`
            // came back "type is still open here" (#970) — the element had
            // settled, the `*T` around it just never heard.
            Type::RawPtr(inner) => Type::RawPtr(Box::new(self.apply(inner))),
            Type::ArrayView(inner) => Type::ArrayView(Box::new(self.apply(inner))),
            t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| self.apply(a)),
            // A solved variable can make two members one (`Mm | ?T` with
            // `?T = Mm`); the duplicate goes, and a union left with one
            // member is that member.
            Type::Union(members) => {
                let mut out: Vec<Type> = Vec::with_capacity(members.len());
                for m in members {
                    let m = self.apply(m);
                    if !out.contains(&m) {
                        out.push(m);
                    }
                }
                if out.len() == 1 { out.pop().unwrap() } else { Type::Union(out) }
            }
            Type::SimdVector { elem, lanes } => Type::SimdVector {
                elem: Box::new(self.apply(elem)),
                lanes: lanes.map(|t| self.apply(t)),
            },
            Type::Result { ok, err } if **err == Type::None => Type::option(self.apply(ok)),
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.apply(ok)),
                err: Box::new(self.apply(err)),
            },
            _ => ty.clone(),
        }
    }

    fn apply_generic_arg(&self, arg: &GenericArg) -> GenericArg {
        match arg {
            GenericArg::Type(ty) => GenericArg::Type(Box::new(self.apply(ty))),
        }
    }

    /// Check if a type variable occurs in a type (prevents infinite types).
    pub(super) fn occurs_in(&self, var: TypeVarId, ty: &Type) -> bool {
        match ty {
            Type::Var(id) => {
                if *id == var {
                    return true;
                }
                if let Some(subst) = self.substitutions.get(id) {
                    return self.occurs_in(var, subst);
                }
                false
            }
            Type::Heap(inner) => self.occurs_in(var, inner),
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
                args.iter().any(|a| self.occurs_in_generic_arg(var, a))
            }
            Type::Fn { params, ret } => {
                params.iter().any(|p| self.occurs_in(var, &p.ty)) || self.occurs_in(var, ret)
            }
            Type::Tuple(elems) => elems.iter().any(|e| self.occurs_in(var, e)),
            Type::Array { elem, .. } => self.occurs_in(var, elem),
            Type::RawPtr(inner) => self.occurs_in(var, inner),
            Type::ArrayView(inner) => self.occurs_in(var, inner),
            Type::InterfaceObject { args, .. } => args.iter().any(|a| self.occurs_in(var, a)),
            Type::Union(members) => members.iter().any(|t| self.occurs_in(var, t)),
            Type::SimdVector { elem, .. } => self.occurs_in(var, elem),
            Type::Result { ok, err } => self.occurs_in(var, ok) || self.occurs_in(var, err),
            _ => false,
        }
    }

    fn occurs_in_generic_arg(&self, var: TypeVarId, arg: &GenericArg) -> bool {
        match arg {
            GenericArg::Type(ty) => self.occurs_in(var, ty),
        }
    }
}
