// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Field and method resolution, including builtin type methods.

use std::collections::HashMap;

use rask_ast::{NodeId, Span};
use rask_ast::ty::TypeExpr;

use super::type_defs::Callee;

use rask_types::{MethodOrigin, MethodSig, SelfParam, TypeDef};
use super::type_table::{Fit, TypeOwner};
use super::generics::bind_header_patterns;
use super::errors::TypeError;
use super::inference::TypeConstraint;
use super::TypeChecker;

use rask_types::{ArrayLen, GenericArg, Type, TypeId, TypeVarId};

/// Which parameters of a stdlib sequence method are positions or counts
/// (`std.collections/V8`, `V9`): every integer parameter its declaration has.
/// Those take **any** integer type. The value is range-checked at the access,
/// so a negative or oversized index panics or answers `none` rather than
/// wrapping, and the declared width is what the runtime receives, not a
/// constraint on the caller.
///
/// Without this the signatures pinned an index to one integer type while
/// `len()` answers `usize`, so `for i in 0..v.len() { v.get(i) }`, the most
/// ordinary loop there is, didn't compile.
///
/// Read off the declaration, for sequences only: a `u64` parameter elsewhere
/// in the stdlib (`Duration.from_millis`) still means that type. This used to
/// be a list of method names, which `char_at` and `byte_at` were missing
/// from, so `s.char_at(i)` with an `i64` became an error the day string
/// arguments started being checked (#1561).
fn position_params(recv: &str, method: &str) -> Vec<usize> {
    if !matches!(recv, "Vec" | "string" | "Sequence" | "Array") {
        return Vec::new();
    }
    let Some(stub) = rask_stdlib::lookup_method(recv, method) else {
        return Vec::new();
    };
    stub.params
        .iter()
        .enumerate()
        .filter(|(_, (_, ty))| ty.bare_name().is_some_and(|n| rask_ast::primitives::is_integer(n)))
        .map(|(i, _)| i)
        .collect()
}

impl TypeChecker {
    /// The element type `T` a channel end carries — `Receiver<T>`, `Sender<T>`
    /// or `Channel<T>`. `None` for anything else.
    pub(super) fn channel_element_type(&self, ty: &Type) -> Option<Type> {
        let applied = self.ctx.apply(ty);
        let args = match &applied {
            Type::Generic { args, .. } if self.types.is_channel_end(&applied) => args,
            // `Channel` has no declaration: the checker can only spell it.
            Type::UnresolvedGeneric { name, args } if name == "Channel" => args,
            _ => return None,
        };
        match args.first() {
            Some(GenericArg::Type(t)) => Some(self.resolve_named(t)),
            _ => None,
        }
    }

    /// Desugared operators that take their argument at the receiver's own type
    /// and hand back that same type.
    ///
    /// Shifts are absent on purpose — the shift amount is its own type — and so
    /// are `pow`, `to_float` and the single-operand forms.
    fn is_homogeneous_arithmetic(method: &str) -> bool {
        matches!(
            method,
            "add" | "sub" | "mul" | "div" | "rem"
            | "bit_and" | "bit_or" | "bit_xor"
        )
    }

    /// Desugared comparisons: argument at the receiver's type, result `bool`.
    fn is_homogeneous_comparison(method: &str) -> bool {
        matches!(method, "eq" | "ne" | "lt" | "gt" | "le" | "ge")
    }

    fn is_homogeneous_operator(method: &str) -> bool {
        Self::is_homogeneous_arithmetic(method) || Self::is_homogeneous_comparison(method)
    }

    /// Zero-argument operators whose result has the receiver's type.
    fn is_result_preserving_unary(method: &str) -> bool {
        matches!(method, "neg" | "abs" | "bit_not")
    }

    /// The shifts. `x << n` keeps `x`'s type and takes `n` at its own, which is
    /// why they're not homogeneous — but the *result* half still holds, and
    /// that's what lets an annotation settle a literal receiver.
    ///
    /// Without it `let a: i64 = 2 << 40` left `2` unconstrained: nothing tied it
    /// to the argument (correctly) and nothing tied it to the result either, so
    /// it defaulted to `i32` before the annotation was consulted and the program
    /// panicked at runtime with "shift amount exceeds i32 bit width" for an
    /// expression whose only written type is `i64` (#833).
    fn is_shift(method: &str) -> bool {
        matches!(method, "shl" | "shr")
    }

    /// A concrete number. Deliberately excludes nominal types with operator
    /// impls: `5 + meters` should still be rejected, not quietly given the
    /// newtype's type.
    fn is_numeric_primitive(ty: &Type) -> bool {
        matches!(
            ty,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64
        )
    }

    /// An unsuffixed literal on the far side of an operator whose *other* side
    /// only settled after the body was walked.
    ///
    /// `func double(x) { x * 2 }` called once, with an `f64`: the call pins `x`,
    /// but the call comes after the body, so by then the `2` had been left to
    /// default and came out `i32`. The body then reported `*` between `f64` and
    /// `i32` for a program with no `i32` anywhere in it (#904) — and the spec
    /// uses that exact function as its worked example of an inferred signature.
    ///
    /// Asked before literal defaulting and only where the settled side is a
    /// numeric primitive, so a receiver that turns out to be a struct with its
    /// own `mul` keeps whatever argument type that overload declares.
    pub(super) fn settle_operator_literals(&mut self) {
        let pending: Vec<TypeConstraint> = self.deferred_methods.clone();
        for constraint in pending {
            let TypeConstraint::HasMethod { ty, method, args, span, call_node, .. } = constraint else {
                continue;
            };
            if !Self::is_homogeneous_operator(&method) {
                continue;
            }
            let [arg] = args.as_slice() else { continue };
            let recv = self.ctx.apply(&ty);
            let arg_ty = self.ctx.apply(arg);
            let bare_literal = |t: &Type, this: &Self| {
                matches!(t, Type::Var(id) if this.ctx.literal_vars.contains_key(id))
            };
            // A type parameter settles it too: `0 - s` with `s: T` is a `T`
            // minus a `T`, and `T`'s bounds then say whether it has `sub`.
            let settled_here = |t: &Type, this: &mut Self| {
                Self::is_numeric_primitive(t)
                    || matches!(t, Type::UnresolvedNamed(n)
                        if this.in_written_scope(call_node, |this| this.types.is_type_param_in_scope(n)))
            };
            let (open, settled) = if bare_literal(&arg_ty, self) && settled_here(&recv, self) {
                (arg_ty.clone(), recv.clone())
            } else if bare_literal(&recv, self) && settled_here(&arg_ty, self) {
                (recv.clone(), arg_ty.clone())
            } else {
                continue;
            };
            let _ = self.unify(&open, &settled, span);
        }
    }

    /// The first type argument of `container<...>`, or `None` if `ty` is some
    /// other type. A receiver arrives either already registered (`Generic`) or
    /// still in the shape the source wrote (`UnresolvedGeneric`), so both spell
    /// the same container.
    pub(super) fn first_type_arg(&self, ty: &Type, container: &str) -> Option<Type> {
        let args = match ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args.as_slice(),
            _ => return None,
        };
        if self.types.builtin_generic_name(ty).as_deref() != Some(container) {
            return None;
        }
        match args.first() {
            Some(GenericArg::Type(t)) => Some(self.resolve_named(t)),
            _ => None,
        }
    }

    /// The node type `T` of a `Link<T>`, or `None` for anything else.
    pub(super) fn link_node_type(&self, ty: &Type) -> Option<Type> {
        self.first_type_arg(ty, "Link")
    }

    /// The node type `T` of a `Rack<T>`, or `None` for anything else.
    pub(super) fn rack_node_type(&self, ty: &Type) -> Option<Type> {
        self.first_type_arg(ty, "Rack")
    }

    pub(super) fn resolve_field(
        &mut self,
        ty: Type,
        field: String,
        expected: Type,
        span: Span,
        self_type: Option<Type>,
    ) -> Result<bool, TypeError> {
        let ty = self.resolve_named(&self.ctx.apply(&ty));

        // `l.health` on a `Link<Entity>` is the node's field. No lookup and no
        // liveness check: a link that exists points at a live node.
        if let Some(node) = self.link_node_type(&ty) {
            return self.resolve_field(node, field, expected, span, self_type);
        }

        // `p.x` on a raw pointer is the field of what it points at: C's `p->x`.
        // Reading or writing it goes through the pointer, so it needs `unsafe`
        // as `*p` does. The walk recorded whether the site sat inside one.
        if let Type::RawPtr(inner) = &ty {
            if !self.ptr_method_sites.get(&span).copied().unwrap_or(true) {
                return Err(TypeError::UnsafeRequired {
                    operation: "field access through a pointer".to_string(),
                    span,
                });
            }
            let inner = (**inner).clone();
            return self.resolve_field(inner, field, expected, span, self_type);
        }

        match &ty {
            // Source error already reported. The field is an error too, so
            // nothing downstream reports it again (#1485).
            Type::Error => Ok(self.poison(&expected)),
            // AT6: a projection whose base is still open. The conformance to
            // read `Out` off isn't known until the base settles, so put the
            // access back and come round again — same as an open variable.
            Type::Assoc { ref base, .. } if matches!(**base, Type::Var(_)) => {
                self.ctx.add_constraint(TypeConstraint::HasField {
                    ty,
                    field,
                    expected,
                    span,
                    self_type,
                    through_chain: false,
                });
                Ok(false)
            }
            Type::Var(_) => {
                self.ctx.add_constraint(TypeConstraint::HasField {
                    ty,
                    field,
                    expected,
                    span,
                    self_type,
                    through_chain: false,
                });
                Ok(false)
            }
            Type::Named(type_id) => {
                let inside = self.self_type_id(self_type.as_ref());
                if let Some(e) = self.field_not_visible(*type_id, &field, inside, span) {
                    return Err(e);
                }

                // A generic enum written without type arguments —
                // `GrowError.Full(item)` — gets a fresh variable per declared
                // parameter, so the payload can bind them. Handing back a bare
                // `GrowError` instead dropped the arguments, and the value then
                // never matched a declared `void or GrowError<Item>`: the error
                // branch of every generic error type was unwritable (#666).
                let enum_params = self.enum_type_params(*type_id);
                let enum_subst: Vec<Type> = enum_params
                    .iter()
                    .map(|_| self.ctx.fresh_var())
                    .collect();
                let enum_self = if enum_params.is_empty() {
                    ty.clone()
                } else {
                    Type::Generic {
                        base: *type_id,
                        args: enum_subst
                            .iter()
                            .cloned()
                            .map(|t| rask_types::GenericArg::Type(Box::new(t)))
                            .collect(),
                    }
                };
                let param_map: std::collections::HashMap<&str, Type> = enum_params
                    .iter()
                    .map(|p| p.as_str())
                    .zip(enum_subst.iter().cloned())
                    .collect();

                let result = self.types.get(*type_id).and_then(|def| {
                    match def {
                        TypeDef::Struct { fields, .. } | TypeDef::Union { fields, .. } => {
                            fields.iter().find(|(n, _)| n == &field).map(|(_, t)| t.clone())
                        }
                        TypeDef::Enum { variants, .. } => {
                            variants.iter().find(|(n, _)| n == &field).map(|(_, fields)| {
                                if fields.is_empty() {
                                    enum_self.clone()
                                } else {
                                    Type::fn_taking(
                                        fields
                                            .iter()
                                            .map(|t| Self::substitute_type_params(t, &param_map))
                                            .collect(),
                                        enum_self.clone(),
                                    )
                                }
                            })
                        }
                        TypeDef::NominalAlias { underlying, .. } => {
                            if field == "value" {
                                Some(underlying.clone())
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                });

                if let Some(field_ty) = result {
                    // A variant of a generic enum: whatever its arguments
                    // settle on has to meet the enum's bounds.
                    if !enum_params.is_empty() {
                        self.note_type_bounds(&enum_self, span);
                    }
                    self.unify(&expected, &field_ty, span)
                } else {
                    Err(TypeError::NoSuchField {
                        ty,
                        field,
                        span,
                    })
                }
            }
            Type::Tuple(elems) => {
                if let Ok(idx) = field.parse::<usize>() {
                    if idx < elems.len() {
                        self.unify(&expected, &elems[idx], span)
                    } else {
                        Err(TypeError::NoSuchField {
                            ty,
                            field,
                            span,
                        })
                    }
                } else {
                    Err(TypeError::NoSuchField {
                        ty,
                        field,
                        span,
                    })
                }
            }
            Type::Generic { base, args } => {
                let inside = self.self_type_id(self_type.as_ref());
                if let Some(e) = self.field_not_visible(*base, &field, inside, span) {
                    return Err(e);
                }
                let result = self.types.get(*base).and_then(|def| {
                    match def {
                        TypeDef::Struct { type_params, fields, .. } => {
                            let subst = Self::build_type_param_subst(type_params, args);
                            fields.iter().find(|(n, _)| n == &field).map(|(_, t)| {
                                Self::substitute_type_params(t, &subst)
                            })
                        }
                        TypeDef::Enum { type_params, variants, .. } => {
                            let subst = Self::build_type_param_subst(type_params, args);
                            variants.iter().find(|(n, _)| n == &field).map(|(_, fields)| {
                                if fields.is_empty() {
                                    ty.clone()
                                } else {
                                    Type::fn_taking(
                                        fields.iter()
                                            .map(|t| Self::substitute_type_params(t, &subst))
                                            .collect(),
                                        ty.clone(),
                                    )
                                }
                            })
                        }
                        TypeDef::NominalAlias { type_params, underlying, .. } if field == "value" => {
                            let subst = Self::build_type_param_subst(type_params, args);
                            Some(Self::substitute_type_params(underlying, &subst))
                        }
                        _ => None,
                    }
                });

                if let Some(field_ty) = result {
                    self.unify(&expected, &field_ty, span)
                } else {
                    Err(TypeError::NoSuchField {
                        ty,
                        field,
                        span,
                    })
                }
            }
            // UnresolvedGeneric: resolve element field access through first
            // type arg. Handles vec[i].field where vec type wasn't fully
            // resolved during inference.
            // A block's field is its payload's (mem.shared-rack-heap/HP5).
            Type::Heap(inner) => self.resolve_field((**inner).clone(), field, expected, span, self_type),
            Type::UnresolvedGeneric { args, .. } => {
                if let Some(GenericArg::Type(elem)) = args.first() {
                    let elem_ty = self.resolve_named(elem);
                    self.resolve_field(elem_ty, field, expected, span, self_type)
                } else {
                    Err(TypeError::NoSuchField { ty, field, span })
                }
            }
            // Module namespace and builtin struct field resolution
            Type::UnresolvedNamed(name) => {
                // Module namespace: __module_X.Field → look up Field in type table
                if name.starts_with("__module_") {
                    if let Some(type_id) = self.types.get_type_id(&field) {
                        return self.unify(&expected, &Type::Named(type_id), span);
                    }
                    // Fallback: treat as unresolved named type
                    let resolved_ty = Type::UnresolvedNamed(field.to_string());
                    return self.unify(&expected, &resolved_ty, span);
                }

                // Builtin struct fields for runtime/stdlib types
                let field_ty = match (name.as_str(), field.as_str()) {
                    ("Response", "status") => Some(Type::U16),
                    ("Response", "headers") => Some(Type::UnresolvedNamed("Headers".to_string())),
                    ("Response", "body") => Some(Type::String),
                    ("Request", "method") => Some(Type::UnresolvedNamed("Method".to_string())),
                    ("Request", "url") => Some(Type::String),
                    ("Request", "body") => Some(Type::String),
                    ("Request", "headers") => Some(Type::UnresolvedNamed("Headers".to_string())),
                    _ => None,
                };
                if let Some(ft) = field_ty {
                    self.unify(&expected, &ft, span)
                } else {
                    Err(TypeError::NoSuchField { ty, field, span })
                }
            }
            // `x.field` on a `T?` is an error, not a look through the
            // wrapper: nothing narrows `x`, so the payload may not be there.
            // Looking through used to type-check it, and then native read the
            // field out of an absent value while the interpreter failed.
            ty if ty.is_option() => Err(TypeError::WrapperFieldCut { field, receiver: ty.clone(), chained: false, span }),
            _ => Err(TypeError::NoSuchField {
                ty,
                field,
                span,
            }),
        }
    }

    /// Record a generic method's own type arguments against the call site, so
    /// monomorphization instantiates one body per set of them.
    ///
    /// Only the method's parameters — the receiver's are already fixed by the
    /// receiver's type, and mangling on them too would mint a separate copy per
    /// receiver instantiation for no reason.
    /// AT8: a method's own `T.Out`, read through `T`'s bound — the same as a
    /// generic function's (`project_through_bounds`).
    fn project_method_type(
        &mut self,
        method_sig: &MethodSig,
        ty: &Type,
        subst: &std::collections::HashMap<&str, Type>,
        span: Span,
    ) -> Type {
        if method_sig.type_params.iter().all(|(_, b)| b.is_empty()) {
            return ty.clone();
        }
        let bounds: std::collections::HashMap<String, Vec<rask_ast::ty::TypeExpr>> =
            method_sig.type_params.iter().cloned().collect();
        let pairs: Vec<(String, Type)> = subst.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        self.project_through_bounds(ty, &bounds, &pairs, span)
    }

    /// Check a call against a method's declared signature: argument count,
    /// each argument against its parameter, the result against the return.
    ///
    /// `subst` binds the receiver's type parameters; the method's own get a
    /// fresh variable per call here. One body for every receiver whose methods
    /// are declared: a program's struct or enum, a generic one, and the
    /// primitives the stdlib extends (`string`, `char`, `f32`, `f64`). The
    /// primitives used to get a weaker copy that checked only the count and
    /// the return, so `"hello".contains(5)` type-checked (#1561).
    #[allow(clippy::too_many_arguments)]
    fn apply_method_sig<'s>(
        &mut self,
        ty: &Type,
        method: &str,
        method_sig: &'s MethodSig,
        mut subst: std::collections::HashMap<&'s str, Type>,
        args: Vec<Type>,
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let args = self.place_method_args(call_node, method_sig, args);
        // The signature applied is the declaration the call runs, unless the
        // calling package's own block supplies the method (XC5): two
        // packages' `label`s on one type have the same signature.
        if let Some(Callee::Method { body, package, .. }) = call_node.and_then(|n| self.call_targets.get_mut(&n)) {
            *body = package
                .as_deref()
                .and_then(|pkg| self.types.method_body(ty, &method_sig.name, Some(pkg)))
                .or(method_sig.decl);
        }
        if method_sig.effect.acquires || method_sig.effect.releases {
            if let (Some(call), Some((order_ty, _))) = (call_node, method_sig.params.last()) {
                self.order_calls.insert(call, (method.to_string(), method_sig.effect, order_ty.clone()));
            }
        }
        if method_sig.params.len() != args.len() {
            return Err(TypeError::ArityMismatch {
                expected: method_sig.params.len(),
                found: args.len(),
                span,
            });
        }
        // A private method with an untyped parameter is checked per call
        // (type.gradual/GC1): the call takes a copy, not this signature.
        if let Some(checked) = self.gradual_method_call(method_sig.decl, ty, &subst, &args, ret, call_node, span) {
            return checked;
        }

        // The method's own parameters differ from the receiver's in when
        // they're chosen — once per call rather than once per receiver. A type
        // argument written at the call binds one (`json.decode<Profile>(…)`,
        // `s.parse<i32>()`); the rest get a fresh variable each.
        let written = call_node
            .and_then(|n| self.written_method_type_args.get(&n).cloned())
            .unwrap_or_default();
        let open: Vec<&String> = method_sig
            .type_params
            .iter()
            .map(|(n, _)| n)
            .filter(|n| !subst.contains_key(n.as_str()))
            .collect();
        if let Some(err) = self.too_many_method_type_args(method_sig, &open, written.len(), span) {
            self.errors.push(err);
        }
        let mut written = written.into_iter();
        for (name, _) in &method_sig.type_params {
            if subst.contains_key(name.as_str()) {
                continue;
            }
            let bound = match written.next() {
                Some(arg) => match self.method_arg_kind(method_sig, name, &arg, span) {
                    Some(err) => {
                        self.errors.push(err);
                        Type::Error
                    }
                    None => arg,
                },
                None => self.ctx.fresh_var(),
            };
            subst.insert(name.as_str(), bound);
        }
        self.note_method_type_args(call_node, method_sig, span, &subst);

        // ER3a: a `T or E` in the method's signature is a disjointness
        // obligation on the receiver's type args.
        self.note_disjointness_obligations(method, &method_sig.ret, &subst, span);
        for (param_ty, _mode) in &method_sig.params {
            self.note_disjointness_obligations(method, param_ty, &subst, span);
        }

        // PC3: names the *method* declares, not the type — the `U` of
        // `Vec<T>.map(f: func(T) -> U) -> Vec<U>`. One fresh var per name,
        // shared across params and return so they line up.
        let mut method_params: HashMap<String, Type> = HashMap::new();

        let index_params = match self.ctx.apply(ty) {
            Type::Named(id) | Type::Generic { base: id, .. }
                if self.types.declared_by(id) != TypeOwner::Stdlib => Vec::new(),
            receiver => super::receiver_name(&receiver, &self.types)
                .map(|n| position_params(&n, method))
                .unwrap_or_default(),
        };

        let mut progress = false;
        for (i, ((param_ty, _mode), arg)) in method_sig.params.iter().zip(args.iter()).enumerate() {
            // V8: a position or count takes any integer type. The declared
            // width is what the runtime receives, not a constraint on the
            // caller.
            if index_params.contains(&i) {
                self.check_integer_arg(ty, arg, span);
                continue;
            }
            let param_ty = self.project_method_type(method_sig, param_ty, &subst, span);
            let substituted = Self::substitute_type_params(&param_ty, &subst);
            let substituted = self.freshen_free_type_params(&substituted, &mut method_params);
            // CV1a/CV2 (#649) and the wrapper coercion (#701) are the same
            // question — which side is the slot — so one call answers both:
            // `coerce_arg` runs `check_fits` before deciding whether layers
            // are needed.
            let node = self.method_arg(call_node, i);
            if self.coerce_arg(&substituted, arg, node, span)? {
                progress = true;
            }
        }

        // A return the checker infers sits behind a variable, and
        // substitution matches names: applied first, as for a free function.
        // Still open, the call waits for the body to settle it (#3027).
        let declared_ret = self.ctx.apply(&method_sig.ret);
        let ret_substituted = if matches!(declared_ret, Type::Var(_)) && !subst.is_empty() {
            self.open_generic_return(declared_ret, &subst, span)
        } else {
            let ret_ty = self.project_method_type(method_sig, &declared_ret, &subst, span);
            let ret_substituted = Self::substitute_type_params(&ret_ty, &subst);
            self.freshen_free_type_params(&ret_substituted, &mut method_params)
        };
        if self.settle_call_value(&ret_substituted, ret, call_node, span)? {
            progress = true;
        }
        Ok(progress)
    }

    /// The call's value, once its method is known, meets what its result was
    /// already pinned to. A deferred call (a method on an unsuffixed literal)
    /// can find `ret` settled by the slot it went into: `let n: u32 =
    /// (1.5).to_bits()` pinned it to `u32` before `to_bits` was looked up. An
    /// integer then goes into that slot by the slot rule (CV1a): it widens at
    /// the call, or it doesn't fit.
    fn settle_call_value(
        &mut self,
        actual: &Type,
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let pinned = self.ctx.apply(ret);
        let value = self.ctx.apply(actual);
        if let Some(node) = call_node {
            if value != pinned && Self::int_shape(&value).is_some() && Self::int_shape(&pinned).is_some() {
                if Self::is_integer_widening(&value, &pinned) {
                    self.arm_widenings.entry(node).or_insert_with(|| pinned.clone());
                    return Ok(false);
                }
                return Err(TypeError::NarrowingNeedsPolicy { from: value, to: pinned, span });
            }
        }
        self.unify(actual, ret, span)
    }

    /// A number written for a method's type parameter, `p.mk<4>()`, or a
    /// type for its `comptime` length, `p.len<i64>()`. Bound as written,
    /// lowering met a length where a value's type goes, or a type with no
    /// length, and crashed (#3021).
    fn method_arg_kind(&self, method_sig: &MethodSig, param: &str, arg: &Type, span: Span) -> Option<TypeError> {
        let is_length = match arg {
            Type::Len(_) => true,
            Type::UnresolvedNamed(n) => self.is_length_param(n),
            Type::Var(_) | Type::Error => return None,
            _ => false,
        };
        let wants_length = method_sig.lengths.iter().any(|l| l == param);
        (is_length != wants_length).then(|| TypeError::TypeArgKind {
            name: method_sig.name.clone(),
            param: param.to_string(),
            wants_length,
            found: self.fmt_ty(arg),
            span,
        })
    }

    /// More type arguments written on a method call than the method has
    /// parameters left to bind: `p.sz<3, 4>()`. The extra ones were dropped
    /// without a word.
    fn too_many_method_type_args(&self, sig: &MethodSig, open: &[&String], written: usize, span: Span) -> Option<TypeError> {
        (written > open.len()).then(|| TypeError::TypeArgCount {
            name: sig.name.clone(),
            params: open.iter().map(|n| n.to_string()).collect(),
            expected: open.len(),
            found: written,
            site: super::errors::TypeArgSite::Type,
            span,
        })
    }

    fn note_method_type_args(
        &mut self,
        call_node: Option<NodeId>,
        method_sig: &MethodSig,
        span: Span,
        subst: &std::collections::HashMap<&str, Type>,
    ) {
        if method_sig.type_params.is_empty() {
            return;
        }
        // #314: whatever the argument settles on has to satisfy the bound.
        let pairs: Vec<(String, Type)> = subst.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        self.note_bound_obligations(&pairs, method_sig.type_params.iter().map(|(n, b)| (n, b)), span);
        let Some(node) = call_node else { return };
        let args: Vec<(String, Type)> = method_sig
            .type_params
            .iter()
            .filter_map(|(name, _)| {
                subst.get(name.as_str()).cloned().map(|ty| (name.clone(), ty))
            })
            .collect();
        if args.len() == method_sig.type_params.len() {
            self.pending_call_type_args.push((node, args));
        }
    }

    /// A no-argument method answering `string or E` — how a type whose text
    /// can fail to come back (`cstring.decode`) offers it instead of rendering.
    fn fallible_text_method(&self, ty: &Type) -> Option<String> {
        let (Type::Named(id) | Type::Generic { base: id, .. }) = ty else {
            return None;
        };
        let methods = match self.types.get(*id) {
            Some(TypeDef::Struct { methods, .. })
            | Some(TypeDef::Enum { methods, .. })
            | Some(TypeDef::NominalAlias { methods, .. }) => methods,
            _ => return None,
        };
        methods
            .iter()
            .find(|m| {
                m.params.is_empty()
                    && !matches!(m.self_param, SelfParam::None)
                    && matches!(&m.ret, Type::Result { ok, err } if **ok == Type::String && **err != Type::None)
            })
            .map(|m| m.name.clone())
    }

    /// The newtype a clone of `ty` would reach without one to run: `ty`
    /// itself, or a part that `ty`'s clone copies part by part. A newtype
    /// has `clone` only from its `extend` blocks or its `implements` list
    /// (type.aliases/T10).
    ///
    /// The parts are an optional's, tuple's, array's or result's, a `Vec`'s
    /// elements, a `Map`'s keys and values, and the fields or payloads of a
    /// struct or enum that writes no `clone` of its own. A struct holding a
    /// `Names` derived no clone, and `h.clone()` then copied it in place,
    /// leaving both copies owning the one vector (#2668).
    /// The `where` clause of the written `clone` a generic receiver runs,
    /// noted as obligations on the receiver's arguments.
    fn note_written_clone_bounds(&mut self, settled: &Type, span: rask_ast::Span) {
        let Type::Generic { base, args } = settled else { return };
        let (methods, type_params) = match self.types.get(*base) {
            Some(TypeDef::Struct { methods, type_params, .. })
            | Some(TypeDef::Enum { methods, type_params, .. })
            | Some(TypeDef::NominalAlias { methods, type_params, .. }) => (methods, type_params),
            _ => return,
        };
        let Some(sig) = methods
            .iter()
            .find(|m| m.name == "clone" && m.origin == MethodOrigin::Declared && !m.owner_bounds.is_empty())
        else {
            return;
        };
        let bounds = sig.owner_bounds.clone();
        let mut pairs: Vec<(String, Type)> = Self::build_type_param_subst(type_params, args)
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let header: Vec<(String, Type)> =
            self.build_owner_pattern_subst(&sig.owner_patterns, &sig.header_params, args).into_iter().collect();
        pairs.extend(header);
        self.note_bound_obligations(&pairs, bounds.iter().map(|(n, b)| (n, b)), span);
    }

    fn uncloneable_newtype_part(&self, ty: &Type) -> Option<Type> {
        self.uncloneable_newtype_part_in(ty, &mut std::collections::HashSet::new())
    }

    /// What a struct or enum's arguments come to for `uncloneable_newtype_part`:
    /// the types left once the wrappers it looks through are taken away
    /// (`Err`), and each generic struct or enum as its declaration (`Ok`)
    /// plus its arguments' own. Keyed on
    /// the whole type, `Grow<T> { next: Vec<Grow<(T, T)>> }` met a new one at
    /// every level, and the walk ran until memory gave out.
    fn clone_walk_key(&self, ty: &Type, out: &mut Vec<Result<rask_types::TypeId, Type>>) {
        if let Some(inner) = ty.as_option() {
            return self.clone_walk_key(inner, out);
        }
        match ty {
            Type::Tuple(parts) => parts.iter().for_each(|t| self.clone_walk_key(t, out)),
            Type::Array { elem, .. } | Type::Heap(elem) => self.clone_walk_key(elem, out),
            Type::Result { ok, err } => {
                self.clone_walk_key(ok, out);
                self.clone_walk_key(err, out);
            }
            Type::Generic { base, args } => {
                if !out.contains(&Ok(*base)) {
                    out.push(Ok(*base));
                }
                args.iter().for_each(|rask_types::GenericArg::Type(t)| self.clone_walk_key(t, out));
            }
            _ if !out.contains(&Err(ty.clone())) => out.push(Err(ty.clone())),
            _ => {}
        }
    }

    fn uncloneable_newtype_part_in(
        &self,
        ty: &Type,
        seen: &mut std::collections::HashSet<(rask_types::TypeId, Vec<Result<rask_types::TypeId, Type>>)>,
    ) -> Option<Type> {
        if let Some(inner) = ty.as_option() {
            return self.uncloneable_newtype_part_in(inner, seen);
        }
        match ty {
            Type::Tuple(parts) => parts.iter().find_map(|t| self.uncloneable_newtype_part_in(t, seen)),
            Type::Array { elem, .. } | Type::Heap(elem) => self.uncloneable_newtype_part_in(elem, seen),
            Type::Result { ok, err } => {
                self.uncloneable_newtype_part_in(ok, seen).or_else(|| self.uncloneable_newtype_part_in(err, seen))
            }
            // A newtype that writes its own `clone`, for every instance
            // (`extend Ws<T>`) or one (`extend Ws<i64>`), answers for itself:
            // the method lookup picks or refuses it.
            Type::Named(id) | Type::Generic { base: id, .. }
                if matches!(self.types.get(*id), Some(TypeDef::NominalAlias { methods, .. })
                        if !methods.iter().any(|m| m.name == "clone"))
                    && !self.type_has_method_in(ty, "clone", &self.types.type_params_in_scope()) =>
            {
                Some(ty.clone())
            }
            Type::Generic { base, args }
                if self.types.declared_by_stdlib(*base)
                    && matches!(self.types.type_name(*base).as_str(), "Vec" | "Map") =>
            {
                args.iter().find_map(|rask_types::GenericArg::Type(t)| self.uncloneable_newtype_part_in(t, seen))
            }
            Type::Named(id) | Type::Generic { base: id, .. } => {
                let args: &[rask_types::GenericArg] = match ty {
                    Type::Generic { args, .. } => args,
                    _ => &[],
                };
                let (parts, type_params, methods) = match self.types.get(*id)? {
                    TypeDef::Struct { fields, type_params, methods, .. } => {
                        (fields.iter().map(|(_, t)| t).collect::<Vec<_>>(), type_params, methods)
                    }
                    TypeDef::Enum { variants, type_params, methods, .. } => {
                        (variants.iter().flat_map(|(_, f)| f).collect(), type_params, methods)
                    }
                    _ => return None,
                };
                // A derived clone clones each field with the field's own
                // `clone`, so it asks the fields at these arguments:
                // `Box2<Names>` holds a `Names` however `Box2<T>` derived.
                let written = methods.iter().any(|m| m.name == "clone" && m.origin == rask_types::MethodOrigin::Declared)
                    || self.types.filed_methods.contains_key(&(*id, "clone".to_string()));
                let mut key = Vec::new();
                args.iter().for_each(|rask_types::GenericArg::Type(t)| self.clone_walk_key(t, &mut key));
                if written || !seen.insert((*id, key)) {
                    return None;
                }
                let subst = super::TypeTable::generic_field_subst(type_params, args);
                parts.into_iter().find_map(|t| {
                    let t = super::TypeTable::substitute_generic_field(t, &subst);
                    self.uncloneable_newtype_part_in(&t, seen)
                })
            }
            _ => None,
        }
    }

    /// std.fmt/D2–D5: can `{}` render this on its own?
    ///
    /// Primitives can (D2). Structs and enums opt in with `to_string`, or get
    /// it for free from `message()` (D3, D5). An optional or a result can't —
    /// there may be nothing to show, and the caller has to say what happens
    /// then. Anything else keeps rendering the way it does today.
    fn is_displayable(&self, ty: &Type) -> bool {
        match ty {
            Type::Result { .. } => false,
            Type::Named(id) | Type::Generic { base: id, .. } => {
                // A nominal newtype inherits nothing it didn't ask for
                // (type.aliases/T10), so its `implements` list is the answer —
                // and an `extend` block that writes `to_string` counts too.
                if let Some(TypeDef::NominalAlias { with_interfaces, methods, .. }) = self.types.get(*id) {
                    return with_interfaces.iter().any(|t| t.is_name("Displayable"))
                        || methods.iter().any(|m| m.name == "to_string" || m.name == "message");
                }
                let has = |name: &str| {
                    crate::interfaces::implements_interface(&self.types, ty, name)
                };
                // `show<T>(p: Pair<T>)` rendering `{p}`, with `to_string` in
                // `extend Pair<i64>` and `extend Pair<string>`: neither block
                // holds for `Pair<T>`, and each instantiation picks the one
                // its argument fits (#1777). The conformance check refuses a
                // type parameter a concrete header, so rendering asks only
                // whether some block writes `to_string`.
                let generic_body = matches!(ty, Type::Generic { args, .. } if args.iter().any(|GenericArg::Type(t)| {
                    t.contains(&|t| matches!(t, Type::UnresolvedNamed(_)))
                }));
                if generic_body && self.types.declares_method_in_any_block(*id, "to_string") {
                    return true;
                }
                has("Displayable") || has("Error")
            }
            // std.fmt/D3: a container has no `to_string`. `{v}` on one used to
            // pass this gate and then print the buffer's address natively —
            // the interpreter refused at run time with "no method to_string on
            // type Vec", so the two backends disagreed about a program that
            // shouldn't compile. `{v:debug}` renders it and needs nothing.
            Type::Tuple(_) | Type::Array { .. } | Type::SimdVector { .. } => false,
            // Bytes aren't text (std.bytes/BY6).
            Type::Bytes => false,
            Type::Heap(inner) => self.is_displayable(inner),
            Type::UnresolvedGeneric { name, .. } => !matches!(
                name.as_str(),
                "Vec" | "Map" | "Set" | "Rack"
            ),
            // A generic body is checked with `T`'s bounds (GC23), so `{x}`
            // needs one that renders: `T: Displayable`, or `T: Error`, whose
            // `message` stands in for `to_string` (std.fmt/D5). Saying yes to
            // every parameter let `"{x}"` through for any `T`, and the instance
            // then printed a `Vec`'s buffer address or asked codegen for a
            // `to_string` the struct never wrote (#2635).
            Type::UnresolvedNamed(p) if self.types.is_type_param_in_scope(p) => {
                let checker = crate::interfaces::InterfaceChecker::new(&self.types);
                self.current_type_param_bounds.get(p).is_some_and(|bounds| {
                    bounds.iter().any(|b| {
                        checker.interface_methods_written(b).iter().any(|m| {
                            // The renderer's call is `x.to_string()` read
                            // through `self`, and its result is spliced in as
                            // text: a static, a consuming one, or one that
                            // returns anything but `string` doesn't render.
                            (m.name == "to_string" || m.name == "message")
                                && m.params.is_empty()
                                && m.self_param == SelfParam::Value
                                && m.ret == Type::String
                        })
                    })
                })
            }
            _ => true,
        }
    }

    /// The signature `method` gets on a nominal newtype from one of the interfaces
    /// its `implements` clause lists (type.aliases/T11).
    ///
    /// Binding the interface's written `Self` to the newtype is the whole of
    /// T12's delegation: `Id`'s `eq` takes an `Id`, and its `clone` gives one
    /// back. Left unbound, `Self` meant whatever type the *calling* method
    /// extends, so `a.compare(b)` inside `extend Store` wanted a `Store`.
    /// Positions the interface spells out concretely — `hash`'s `u64`,
    /// `compare`'s `Ordering` — stay as written.
    fn inherited_interface_method(
        &self,
        ty: &Type,
        with_interfaces: &[TypeExpr],
        method: &str,
    ) -> Option<MethodSig> {
        let checker = crate::interfaces::InterfaceChecker::new(&self.types);
        let this = HashMap::from([("Self".to_string(), ty.clone())]);
        with_interfaces.iter().find_map(|interface_name| {
            checker
                .interface_methods_written(interface_name)
                .into_iter()
                .find(|m| m.name == method)
                .map(|sig| crate::interfaces::substitute_signature(&sig, &this))
        })
    }

    /// A type as the user wrote it. `Type`'s own Display can't name a
    /// registered type — it prints `<type#7>`.
    pub(super) fn render_type(&self, ty: &Type) -> String {
        match ty {
            Type::Result { ok, err } if **err == Type::None => {
                format!("{}?", self.render_type(ok))
            }
            Type::Result { ok, err } => {
                format!("{} or {}", self.render_type(ok), self.render_type(err))
            }
            Type::Named(id) | Type::Generic { base: id, .. } if self.types.get(*id).is_some() => {
                self.types.shown_name(*id)
            }
            _ => format!("{}", ty),
        }
    }

    /// Does `ty`'s own method `method` consume its receiver?
    fn takes_self(&self, ty: &Type, method: &str) -> bool {
        let id = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => *id,
            _ => return false,
        };
        let methods = match self.types.get(id) {
            Some(TypeDef::Struct { methods, .. }) | Some(TypeDef::Enum { methods, .. }) => methods,
            _ => return false,
        };
        methods
            .iter()
            .any(|m| m.name == method && m.self_param == rask_types::SelfParam::Take)
    }

    /// Put a method call off until its receiver settles, remembering the
    /// generic scope it was written in.
    pub(super) fn defer_method(&mut self, constraint: TypeConstraint) {
        if let TypeConstraint::HasMethod { call_node: Some(node), .. } = &constraint {
            self.remember_scope(*node);
        }
        self.deferred_methods.push(constraint);
    }

    /// Record the generic scope `node` was written in, for a retry that runs
    /// after the checker has left it (`deferred_scopes`).
    pub(super) fn remember_scope(&mut self, node: NodeId) {
        if !self.types.type_param_scope.is_empty() && !self.deferred_scopes.contains_key(&node) {
            let scope = GenericScope {
                params: self.types.type_param_scope.clone(),
                bounds: self.current_type_param_bounds.clone(),
            };
            self.deferred_scopes.insert(node, std::rc::Rc::new(scope));
        }
    }

    /// Resolve a method call in the generic scope it was written in: a
    /// retried call can run after the checker has left that function.
    pub(super) fn resolve_method(
        &mut self,
        ty: Type,
        method: String,
        args: Vec<Type>,
        ret: Type,
        span: Span,
        call_node: Option<NodeId>,
    ) -> Result<bool, TypeError> {
        self.in_written_scope(call_node, |this| this.resolve_method_here(ty, method, args, ret, span, call_node))
    }

    /// Run `f` with the type parameters and bounds in scope where the call
    /// was written, if it was put off and the checker has left that scope.
    pub(super) fn in_written_scope<R>(&mut self, call_node: Option<NodeId>, f: impl FnOnce(&mut Self) -> R) -> R {
        let Some(scope) = call_node.and_then(|n| self.deferred_scopes.get(&n)).cloned() else {
            return f(self);
        };
        let params = std::mem::replace(&mut self.types.type_param_scope, scope.params.clone());
        let bounds = std::mem::replace(&mut self.current_type_param_bounds, scope.bounds.clone());
        let out = f(self);
        self.types.type_param_scope = params;
        self.current_type_param_bounds = bounds;
        out
    }

    fn resolve_method_here(
        &mut self,
        ty: Type,
        method: String,
        args: Vec<Type>,
        ret: Type,
        span: Span,
        call_node: Option<NodeId>,
    ) -> Result<bool, TypeError> {
        let ty = self.resolve_named(&self.ctx.apply(&ty));

        // Source error already reported. The call answers an error too, so
        // nothing downstream reports it again (#1485).
        if matches!(ty, Type::Error) {
            return Ok(self.poison(&ret));
        }

        // type.reads-as: a compared operand is its field (RA6), and a method
        // the type doesn't declare is its field's.
        let args = self.read_compared_operands(&method, &args, call_node);
        if let Some(read) = self.read_through_field(&ty, &method, &args, &ret, span, call_node) {
            return read;
        }

        // mem.linear/L8: a value consumed exactly once has no copy. `clone`
        // answers on every type, so a `@resource` struct cloned into two
        // obligations for one file, and a `Shared` holding one handed out a
        // second owner (conc.sync/SH9). A `Heap`'s clone is a block of its
        // own, a new obligation rather than a second one for the same block.
        let refusing = if method == "clone" && args.is_empty() { self.types.clone_refusing_part(&ty) } else { None };
        if let Some(part) = refusing {
            self.errors.push(TypeError::CloneLinear {
                ty: self.types.display_type(&ty),
                part: (part != ty).then(|| self.types.display_type(&part)),
                payload: self
                    .types
                    .shared_payload(&ty)
                    .map(|p| self.types.display_type(p)),
                span,
            });
            let _ = self.unify(&ty, &ret, span);
            return Ok(true);
        }

        // `v == opt`: the bare value made present, the way `opt == v` makes
        // its right side present, and compared with the optional's `eq`.
        // Equality doesn't care which side was written first.
        // `settle_derived_wrappers` sends the call through that `eq`, whose
        // parameter widens the receiver.
        if method == "eq" && args.len() == 1 && call_node.is_some_and(|n| self.operator_calls.contains(&n)) {
            let arg = self.ctx.apply(&args[0]);
            if let Some(inner) = arg.as_option() {
                if !ty.is_option() && !matches!(ty, Type::Var(_)) && !matches!(inner, Type::Var(_)) {
                    let inner = inner.clone();
                    // Two numbers of one family compare across widths, as
                    // `opt == v` lets them: `f32 == f64?` meets at `f64?`
                    // when lowered. Unifying the payload with the bare side
                    // only let integers through, by widening (#2387).
                    let numbers = |t: &Type| Self::integer_is_signed(t).is_some() || matches!(t, Type::F32 | Type::F64);
                    if numbers(&ty) && numbers(&inner) && inner != ty {
                        self.reject_incomparable_operand(&method, &inner, &ty, span)?;
                        return self.resolve_method(arg.clone(), method, args, ret, span, call_node);
                    }
                    self.unify(&inner, &ty, span)?;
                    return self.resolve_method(Type::option(ty), method, args, ret, span, call_node);
                }
            }
        }

        // Type arguments the call wrote, if any. They bind the method's own type
        // parameters where a stub signature has them (#1029).
        let written: Vec<Type> = call_node
            .and_then(|n| self.written_method_type_args.get(&n).cloned())
            .unwrap_or_default();

        // CALL6: record the resolved receiver before any arm runs. Every path
        // below dispatches on this exact type, so recording once here covers
        // user types, stdlib types and the builtin methods alike — and it's the
        // applied type, which is what downstream can't reconstruct.
        //
        // `Var` is skipped: it re-enters through the deferred HasMethod
        // constraint once inference settles, and records then.
        if let Some(node) = call_node {
            if !matches!(ty, Type::Var(_) | Type::Error) {
                self.call_targets.insert(
                    node,
                    Callee::Method {
                        recv: self.types.dispatch_receiver(&ty, &method),
                        method: method.clone(),
                        package: self.conformance_package_for_call(&ty, &method, span),
                        body: None,
                    },
                );
            }
        }

        if self.types.is_obligation_container(&ty) {
            self.pending_element_uses.push((span, ty.clone(), method.clone()));
        }

        // XC3: a call to a method two visible conformances both supply picks a
        // body just as silently as a bound does, so the call is a use site too.
        if !matches!(ty, Type::Var(_) | Type::Error) {
            self.check_method_conformance_ambiguity(&ty, &method, span);
        }

        // A stdlib signature with nothing behind it. Caught here, where every
        // receiver passes, so the user sees it at their call rather than as
        // `Function not found: Vec_reserve` out of codegen or a runtime error
        // part-way through a run.
        let is_param = matches!(&ty, Type::UnresolvedNamed(n) if self.types.is_type_param_in_scope(n));
        if !is_param && !matches!(ty, Type::Var(_) | Type::Error) {
            if let Some(prefix) = super::receiver_name(&ty, &self.types) {
                if rask_stdlib::mir_metadata::is_unimplemented(&prefix, &method) {
                    return Err(TypeError::UnimplementedStdlibMethod {
                        ty: prefix,
                        method,
                        span,
                    });
                }
            }
        }

        // mem.atomics: the payload rules (GA2, GA3) come before the declared
        // signature, whichever spelling of `Atomic<T>` the receiver arrived as.
        // A typed one is a declared struct and would otherwise take the
        // general path below, which knows nothing about payloads.
        if let Some(payload) = self.atomic_payload(&ty) {
            return self.resolve_atomic_method(payload, &method, &args, &ret, call_node, span);
        }

        // RK11. Without this the name falls through to the node type's own
        // derived `lt`, and MIR lowers that as a machine compare on the link
        // word — address order, which moves with whatever the program
        // allocated before the rack existed (#1266). It sits here rather than
        // in the `Link` and `Vec` arms below because `sort` is a declared stub
        // and resolves through the registered method table instead.
        if let Some(err) = self.reject_link_ordering(&ty, &method, &args, &ret, span) {
            return Err(err);
        }
        if let Some(err) = self.reject_collection_ordering(&ty, &method, &args, &ret, span) {
            return Err(err);
        }

        // A link reads like its node (`mem.racks/RK2`): `a.has_tag(t)` on a
        // `Link<Task>` is `Task`'s method, the same way `a.tags` is `Task`'s
        // field. Only identity — `eq`, `ne`, `hash` — is the link's own. Both
        // spellings of `Link<T>` land here; the arm further down only ever saw
        // the unresolved one, and a link from `Rack.insert` is resolved (#1285).
        //
        // What the link's own interfaces declare (`shape_of`): `clone` too, since
        // a link is a word that copies (RK2) and `l.clone()` is another link to
        // the same node.
        if let Some(node) = self.link_node_type(&ty) {
            let own = self
                .provided_signature(&ty, &method)
                .is_some_and(|(params, _)| params.len() == args.len());
            if !own {
                if self.takes_self(&node, &method) {
                    // Typed anyway, so the call's result doesn't add an error
                    // of its own downstream.
                    let _ = self.resolve_method(node.clone(), method.clone(), args, ret, span, None);
                    return Err(TypeError::TakeSelfThroughLink {
                        method,
                        node: self.types.display_type(&node),
                        span,
                    });
                }
                return self.resolve_method(node, method, args, ret, span, call_node);
            }
        }

        // A box whose interface declares `clone` runs that one, through the
        // vtable, so the interface's signature decides; one returning `Self`
        // is refused there (TR2).
        let boxed_clone = method == "clone" && args.is_empty() && self.types.boxed_clone(&self.ctx.apply(&ty)).is_some();
        if method == "clone" && args.is_empty() && !boxed_clone {
            // type.generics: a body has only what its bounds give it. An
            // unbounded `T` answered `clone` like every other type, so
            // `dup(conn)` copied a `@resource` and closed it twice (#2552).
            // A derived `clone` on `Holder<T>` is exempt: it exists only for
            // the instances whose argument clones (`derive_bounds`).
            if let Type::UnresolvedNamed(param) = &self.ctx.apply(&ty) {
                if !self.in_derived_body
                    && self.types.is_type_param_in_scope(param)
                    && !self.type_param_bound_declares(param, &method)
                {
                    return Err(self.unbounded_type_param_method(param.clone(), method, span));
                }
            }
            let progress = self.unify(&ty, &ret, span)?;
            let settled = self.ctx.apply(&ty);
            // The same inside a tuple, optional, array, collection or struct:
            // `(K, V)` clones only when `K` and `V` do, `Wr<T>`'s derived
            // `clone` only when `T` does. Let through, the body lowered for
            // an unbounded `V` and the closure check refused what the checker
            // had passed. Held as a bound on the receiver, the check `==`
            // on a `Wr<T>` gets.
            let names_param = settled.contains(&|t| matches!(t, Type::UnresolvedNamed(n) if self.types.is_type_param_in_scope(n)));
            if !self.in_derived_body && names_param {
                let receiver = "Self".to_string();
                let cloneable = vec![TypeExpr::named("Cloneable")];
                self.note_bound_obligations(&[(receiver.clone(), settled.clone())], [(&receiver, &cloneable)], span);
            }
            let handle = self.types.clone_call_handle(&settled);
            if let Some(handle) = handle {
                let inherited = self.types.inherited_clone(&settled);
                // An inherited `clone -> Self` is refused for the reason a
                // declared one is: the box has erased `Self` (TR2).
                if let Some(found) = inherited.as_ref().filter(|i| i.returns_self) {
                    self.errors.push(TypeError::InterfaceObjectSelfMethod {
                        interface_name: found.own.clone(),
                        method,
                        returns: true,
                        operator: false,
                        span,
                    });
                    return Ok(progress);
                }
                self.errors.push(TypeError::CloneHandle {
                    ty: self.types.display_type(&settled),
                    method,
                    handle: self.types.display_type(&handle),
                    boxed: matches!(handle, Type::InterfaceObject { .. }),
                    inherited,
                    span,
                });
                return Ok(progress);
            }
            // A newtype clones only when it says so (type.aliases/T10): with
            // `type Cb = func() -> i64` and no `implements Cloneable`,
            // `c.clone()` and `(c, 1).clone()` have no clone to run. Let
            // through, they reached lowering with nothing to dispatch to.
            if let Some(part) = self.uncloneable_newtype_part(&settled) {
                if part == settled {
                    self.errors.push(TypeError::NoSuchMethod { ty: part, method, span });
                } else {
                    let can_write_clone = matches!(&settled, Type::Named(id) | Type::Generic { base: id, .. }
                        if matches!(self.types.get(*id), Some(TypeDef::Struct { .. } | TypeDef::Enum { .. }))
                            && !self.types.declared_by_stdlib(*id));
                    self.errors.push(TypeError::CloneNewtypePart {
                        ty: self.types.display_type(&settled),
                        part: self.types.display_type(&part),
                        can_write_clone,
                        span,
                    });
                }
                return Ok(progress);
            }
            // A struct or enum clones by the `clone` it derived or wrote. One
            // with neither was copied in place, and the copy shared the
            // original's heap blocks (#2616).
            if let Some(field) = self.missing_clone(&settled) {
                self.errors.push(TypeError::CloneMissing {
                    ty: self.types.display_type(&settled),
                    field,
                    span,
                });
                return Ok(progress);
            }
            // A written `clone` in a `where` block runs only for receivers that
            // meet the clause (CC3), the check every other method call gets.
            // `Set<T>.clone` sits under `where T: Cloneable`; skipped here,
            // `Set<Tag>.clone()` with a newtype `Tag` that never said
            // `Cloneable` lowered to a copy that shared its buffers.
            if !self.in_derived_body {
                self.note_written_clone_bounds(&settled, span);
            }
            // A clone's result is its receiver's type, so unifying settles both.
            // But this arm answers before the `Var` handling further down, which
            // is what normally files a deferred constraint and records the
            // dispatch target once inference settles — so an unresolved receiver
            // got no target and nothing came back to give it one. That's why
            // `.map(|r| r.view.clone())` in a fused iterator chain type-checked
            // and then left MIR with nothing to dispatch on: the closure's
            // parameter type isn't known until the chain's element type is
            // (#425). Record it here when unifying settled the type, hand it to
            // the post-defaulting retry when it didn't.
            if matches!(ty, Type::Var(_)) {
                let settled = self.ctx.apply(&ty);
                if matches!(settled, Type::Var(_) | Type::Error) {
                    self.defer_method(TypeConstraint::HasMethod {
                        ty,
                        method,
                        args,
                        ret,
                        span,
                        call_node,
                    });
                } else if let Some(node) = call_node {
                    self.call_targets.insert(
                        node,
                        Callee::Method {
                            recv: self.types.dispatch_receiver(&settled, &method),
                            method: method.clone(),
                            package: self.conformance_package_for_call(&settled, &method, span),
                            body: None,
                        },
                    );
                }
            }
            return Ok(progress);
        }

        // std.fmt/D1–D5: `to_string()` comes from Displayable. Primitives have
        // it, aggregates opt in. `{x}` desugars to this call, so both forms are
        // checked in one place.
        let renders_here = (method == "to_string" && args.is_empty())
            || (method == "__fmt" && args.len() == 5);
        if renders_here {
            // The answer is a string either way, so pin that now — deferring it
            // as well would leave the interpolation's own type open and produce
            // a second, unrelated error about it.
            let progress = self.unify(&ret, &Type::String, span)?;

            // "Does this have to_string" has no answer until the receiver's type
            // is settled, and `is_displayable` says yes to anything unresolved.
            // An unsuffixed literal (`let n = 3`) stays a variable until literal
            // defaulting runs at the very end, so its `Ordering` arrived after
            // this check had already waved it through: `println("{n.compare(m)}")`
            // compiled and printed the raw enum tag natively, `0` for Less
            // (#729). Come back for it once defaults have landed.
            //
            // The same holds for `{Pair(a: 3)}` when only `extend Pair<string>`
            // writes `to_string`: the instance is `Pair<_>` until the literal
            // defaults, an open argument fits every header, and the string
            // block's body was recorded and ran on an integer. `{x:debug}`
            // looks up `debug` the same way.
            let open_instance = match &ty {
                Type::Generic { base, args } => {
                    args.iter().any(|GenericArg::Type(t)| t.has_unsolved_var())
                        && (self.types.declares_method_per_instance(*base, "to_string")
                            || self.types.declares_method_per_instance(*base, "debug"))
                }
                _ => false,
            };
            if matches!(ty, Type::Var(_)) || open_instance {
                self.defer_method(TypeConstraint::HasMethod {
                    ty, method, args, ret, span, call_node,
                });
                return Ok(progress);
            }
            // `{:debug}` is the free half of the D3 split: developer-facing
            // output for every type, no opt-in. Only `{}` and a bare
            // `to_string()` need Displayable.
            let spec = call_node.and_then(|n| self.fmt_spec_calls.get(&n)).copied();
            let is_debug = spec == Some(rask_ast::fmt_spec::SpecType::Debug);
            // `{s:x}` printed the string: a digit form needs a number to
            // write in it (std.fmt/CM3, #1726).
            if let Some(spec) = spec {
                use rask_ast::fmt_spec::SpecType;
                let resolved = self.resolve_named(&ty);
                // A type parameter counts by its bound: `T: Integer` is some
                // integer at every instance.
                let bound = |name: &str| match &resolved {
                    Type::UnresolvedNamed(p) => self
                        .current_type_param_bounds
                        .get(p)
                        .is_some_and(|bs| bs.iter().any(|b| b.is_name(name))),
                    _ => false,
                };
                let integer = Self::integer_is_signed(&resolved).is_some() || bound("Integer");
                let float = matches!(resolved, Type::F32 | Type::F64) || bound("Float");
                let wants = match spec {
                    SpecType::Hex { .. } | SpecType::Binary | SpecType::Octal if !integer => Some("an integer"),
                    SpecType::Exp if !integer && !float => Some("a number"),
                    _ => None,
                };
                if let Some(wants) = wants {
                    return Err(TypeError::FormatSpecNeedsNumber {
                        spec: match spec {
                            SpecType::Hex { upper: false } => "x",
                            SpecType::Hex { upper: true } => "X",
                            SpecType::Binary => "b",
                            SpecType::Octal => "o",
                            _ => "e",
                        }
                        .to_string(),
                        wants,
                        ty: self.render_type(&ty),
                        span,
                    });
                }
            }
            // `{x:debug}` runs the type's own `debug` when it writes one
            // (std.fmt/G3, G4), and the derived rendering otherwise; `{x}`
            // runs `to_string`. The call is recorded as `debug`, so an
            // instance and reachability look up the same body.
            if let Some(Callee::Method { method: recorded, body, package, .. }) =
                call_node.and_then(|n| self.call_targets.get_mut(&n))
            {
                if is_debug {
                    *recorded = "debug".to_string();
                }
                *body = self.types.method_body(&ty, recorded, package.as_deref());
            }
            if !is_debug && !self.is_displayable(&ty) {
                let debug_only = match &ty {
                    Type::Tuple(_) | Type::Array { .. } | Type::SimdVector { .. } | Type::Bytes => true,
                    _ => matches!(
                        self.types.builtin_generic_name(&ty).as_deref(),
                        Some("Vec" | "Map" | "Set" | "Rack")
                    ),
                };
                return Err(TypeError::NotDisplayable {
                    ty: self.render_type(&ty),
                    debug_only,
                    is_wrapper: matches!(ty, Type::Result { .. }) || ty.is_option(),
                    interpolated: method == "__fmt",
                    fallible_text: self.fallible_text_method(&ty),
                    type_param: matches!(&ty, Type::UnresolvedNamed(p) if self.types.is_type_param_in_scope(p)),
                    span,
                });
            }
            return Ok(progress);
        }

        // `__concat` is what interpolation desugars to (std.strings has no
        // public `concat`). string in, string out — the receiver is already
        // known to be a string wherever the desugarer emits it.
        if method == "__concat" && args.len() == 1 {
            let progress = self.unify(&ret, &Type::String, span)?;
            let _ = self.unify(&args[0], &Type::String, span)?;
            return Ok(progress);
        }

        // `.origin()` on a result or an error enum is the string `try`
        // recorded at first propagation, "<no origin>" if unset. Only there:
        // asked of every type, it took over any method of that name, and the
        // spec's own `Point.origin()` (SYNTAX.md) came back a `string`.
        if method == "origin" && args.is_empty() {
            let declares_its_own = match &ty {
                Type::Named(id) | Type::Generic { base: id, .. } => match self.types.get(*id) {
                    Some(TypeDef::Struct { methods, .. })
                    | Some(TypeDef::Enum { methods, .. })
                    | Some(TypeDef::NominalAlias { methods, .. }) => methods.iter().any(|m| m.name == "origin"),
                    _ => false,
                },
                _ => false,
            };
            let carries_origin = match &ty {
                Type::Result { .. } => true,
                Type::Named(id) | Type::Generic { base: id, .. } => {
                    matches!(self.types.get(*id), Some(TypeDef::Enum { .. }))
                }
                _ => false,
            };
            if carries_origin && !declares_its_own {
                return self.unify(&ret, &Type::String, span);
            }
        }

        // `Vec.new<string>()` — a turbofish on a container constructor. The
        // static resolvers below mint one fresh variable per parameter and never
        // look at what the call wrote, so the binding stayed open and every
        // later use widened it instead of being checked against it: `v.push(7)`
        // on that line was accepted, and `{v:debug}` had no element type to
        // render (#1084). Written arguments spell the container out, the same as
        // an annotation would.
        //
        // The container is the stdlib's by identity. Asked by name, a program's
        // own `struct Rack` took this path and came back as the stdlib `Rack`;
        // and the spelled type went on to MIR as a bare name, where every later
        // pass had to recognise `Vec` by its text (#2283).
        if !written.is_empty() && method == "new" && args.is_empty() {
            const CONTAINERS: [&str; 4] = ["Vec", "Map", "Set", "Rack"];
            let container = match &ty {
                Type::UnresolvedNamed(name) => CONTAINERS.into_iter().find(|c| c == name),
                Type::Named(id) => CONTAINERS.into_iter().find(|c| self.types.stdlib_type(c) == Some(*id)),
                _ => None,
            };
            if let Some(name) = container {
                let spelled = self.stdlib_ty(name, written.to_vec());
                return self.unify(&ret, &spelled, span);
            }
        }

        // OR1: the ordered pair gets first refusal. A conformance registered
        // for `(receiver, argument)` decides what runs and what the result type
        // is; anything else falls through to the primitive and stdlib paths
        // below, which is where `i64 + i64` is answered.
        if let Some(resolved) =
            self.resolve_operator_pair(&ty, &method, &args, &ret, span, call_node)
        {
            return resolved;
        }

        match &ty {
            // Source error already reported — suppress cascading method errors
            Type::Error => Ok(false),
            // A type parameter is the parameter even when it shares a stdlib
            // type's name. The name-keyed arms below would answer for
            // `time.Duration` on a `Wrap<Duration>`'s field (#1487). What a
            // parameter can do comes from its bounds, and an unbounded one
            // waits for monomorphization like the fallback arm at the end.
            Type::UnresolvedNamed(name) if self.types.is_type_param_in_scope(name) => {
                if self.current_type_param_bounds.contains_key(name) {
                    return self.resolve_bounded_type_param_method(
                        name.clone(), method, args, ret, span, call_node,
                    );
                }
                self.ctx.add_constraint(TypeConstraint::HasMethod {
                    ty: ty.clone(),
                    method,
                    args,
                    ret,
                    span,
                    call_node,
                });
                Ok(false)
            }
            // `Shared<T, S>`, and bare `Shared` for `Shared.new(…)`: its
            // declaration, with the checks a signature can't state.
            Type::Named(id) | Type::Generic { base: id, .. } if self.types.is_shared_id(*id) => {
                let type_args = match &ty {
                    Type::Generic { args, .. } => args.clone(),
                    _ => Vec::new(),
                };
                let mut arg = |i: usize| match type_args.get(i) {
                    Some(GenericArg::Type(t)) => (**t).clone(),
                    _ => self.ctx.fresh_var(),
                };
                let (inner, strategy) = (arg(0), arg(1));
                self.resolve_shared_method(inner, strategy, &method, &args, &ret, call_node, span)
            }
            Type::Var(id) => {
                // A primitive arithmetic operator takes both operands at the
                // same type, but desugaring rewrote `1000 / n` into
                // `1000.div(n)` and that fact went with the operator. With an
                // unresolved literal on the left there is nothing left tying it
                // to `n`, so the result type stayed open forever and the binding
                // it fed got reported as un-inferrable. Take the type from the
                // argument — that's where the operand's type actually is (#630).
                // A result-preserving operator with no argument — `-1.0` is
                // `(1.0).neg()` after desugaring. There's no argument to take a
                // type from, but the result has the receiver's type by
                // definition, so tying them together lets the *call site* settle
                // both: `let x: f32 = -2.5` makes the literal f32. Without this
                // the literal defaulted to f64 before the annotation was
                // consulted, and every negative float literal in an f32 position
                // was a type error while the positive one was fine.
                if self.ctx.literal_vars.contains_key(id)
                    && args.is_empty()
                    && Self::is_result_preserving_unary(&method)
                {
                    let progress = self.unify(&ret, &ty, span)?;
                    // Tying the two together settles the *type*, but the
                    // receiver is still a literal variable, so there's no
                    // concrete type to record a dispatch target against. Hand it
                    // to the post-defaulting retry, which has one — otherwise
                    // `n.abs()` type-checks and MIR still has to guess its
                    // receiver (#425).
                    self.defer_method(TypeConstraint::HasMethod {
                        ty, method, args, ret, span, call_node,
                    });
                    return Ok(progress);
                }
                // A shift's result has the receiver's type, whatever the shift
                // amount is. Same shape as the unary case above: tie the two
                // together so the call site settles both, and hand the dispatch
                // record to the post-defaulting retry.
                if self.ctx.literal_vars.contains_key(id) && Self::is_shift(&method) {
                    let progress = self.unify(&ret, &ty, span)?;
                    // A shift amount written as a bare literal has no type of
                    // its own to defend, and ORD4 puts the shifts with
                    // arithmetic — a `u64` receiver and an `i32` amount is a
                    // mixed-signedness error. Defaulting the literal to `i32`
                    // made `let u: u64 = 1 << 63` that error, for a line with no
                    // `i32` in it. A *typed* amount is left alone: `u64 << u8`
                    // is legal and this must not narrow it.
                    if let [arg] = args.as_slice() {
                        if matches!(self.ctx.apply(arg),
                            Type::Var(arg_id) if self.ctx.literal_vars.contains_key(&arg_id))
                        {
                            self.unify(arg, &ty, span)?;
                        }
                    }
                    self.defer_method(TypeConstraint::HasMethod {
                        ty, method, args, ret, span, call_node,
                    });
                    return Ok(progress);
                }
                // The mirror of the optional's own `eq` rule: `5 == a` with an
                // optional on the right leaves the literal free, and it
                // defaults to `i32` against an `i64?`. The bare side is meant
                // as the payload wherever it's written (#834).
                if self.ctx.literal_vars.contains_key(id)
                    && Self::is_homogeneous_comparison(&method)
                {
                    if let [arg] = args.as_slice() {
                        if let Some(inner) = self.ctx.apply(arg).as_option().cloned() {
                            self.unify(&ty, &inner, span)?;
                            return self.unify(&ret, &Type::Bool, span);
                        }
                    }
                }
                // OR1: `3 * duration` — an unsuffixed literal on the left of
                // an operator whose right operand isn't a number. Nothing else
                // ties the literal to anything, so it would default to `i32`
                // and miss the `i64` conformance the pair was written for.
                if self.ctx.literal_vars.contains_key(id) {
                    match self.literal_receiver_pair(&ty, &method, &args) {
                        Ok(Some(settled)) => {
                            self.unify(&ty, &settled, span)?;
                            return self.resolve_method(
                                settled, method, args, ret, span, call_node,
                            );
                        }
                        Ok(None) => {}
                        Err(candidates) => {
                            let right = self.render_type(
                                &self.resolve_named(&self.ctx.apply(&args[0])),
                            );
                            return Err(TypeError::AmbiguousLiteralOperand {
                                right,
                                op: Self::operator_spelling(&method).to_string(),
                                candidates,
                                span,
                            });
                        }
                    }
                }
                if self.ctx.literal_vars.contains_key(id)
                    && Self::is_homogeneous_operator(&method)
                {
                    if let [arg] = args.as_slice() {
                        let arg_ty = self.ctx.apply(arg);
                        // `2.0 * v`: the literal is a lane's value (type.simd/A3).
                        if let Type::SimdVector { elem, .. } = &arg_ty {
                            if Self::is_homogeneous_operator(&method) {
                                let elem = self.ctx.apply(elem);
                                self.unify(&ty, &elem, span)?;
                                return self.resolve_method(elem, method, args, ret, span, call_node);
                            }
                        }
                        if Self::is_numeric_primitive(&arg_ty) {
                            // `1.5 + n` on an `i64` is the int/float mix: say
                            // that, not that the float should be an `i64`
                            // (#1573).
                            if Self::is_homogeneous_arithmetic(&method)
                                && matches!(self.ctx.literal_vars.get(id), Some(super::inference::LiteralKind::Float))
                                && Self::integer_is_signed(&arg_ty).is_some()
                            {
                                return Err(TypeError::IntFloatArithmetic {
                                    op: Self::operator_spelling(&method),
                                    left: Type::F64,
                                    right: arg_ty,
                                    span,
                                });
                            }
                            self.unify(&ty, &arg_ty, span)?;
                            // Settling the receiver isn't enough on its own —
                            // resolve the call now that it has a concrete type,
                            // or the result type is still nothing.
                            return self.resolve_method(
                                arg_ty, method, args, ret, span, call_node,
                            );
                        }
                        // `0 - s` with `s: T`: the literal is a `T`, so the
                        // line is a `T` minus a `T` and `T`'s bounds say
                        // whether it has `sub` and takes a literal. Left open,
                        // the `0` defaulted to `i64` after the body was
                        // walked, the retried `i64 - T` was never judged, and
                        // an unbounded `T` subtracted (#2681). `s - 0` was
                        // already refused, as `T` has no `sub`.
                        if matches!(&arg_ty, Type::UnresolvedNamed(n) if self.types.is_type_param_in_scope(n)) {
                            if self.unify(&ty, &arg_ty, span).is_err() {
                                let kind = self.ctx.literal_vars[id];
                                let left = self.ctx.literal_default(*id, kind);
                                self.poison(&ty);
                                self.poison(&ret);
                                return Err(TypeError::IncomparableOperands {
                                    left,
                                    right: arg_ty,
                                    op: Self::operator_spelling(&method).to_string(),
                                    span,
                                });
                            }
                            return self.resolve_method(arg_ty, method, args, ret, span, call_node);
                        }
                        // Both sides are still bare literals (`let r = 100`
                        // then `1000 / r`). Tie them together and give the
                        // result its type from the operator, so literal
                        // defaulting settles all of it at once — deferring
                        // again would strand it, since the leftover pass runs
                        // before defaulting and never revisits.
                        if matches!(arg_ty, Type::Var(arg_id) if self.ctx.literal_vars.contains_key(&arg_id))
                        {
                            self.unify(&ty, &arg_ty, span)?;
                            let progress = if Self::is_homogeneous_comparison(&method) {
                                self.unify(&ret, &Type::Bool, span)
                            } else {
                                self.unify(&ret, &ty, span)
                            }?;
                            // The dispatch record, as for the unary and shift
                            // cases: with no target, reachability reached every
                            // `eq` in the program for `1 == 2`, and a program
                            // importing SDL generated 161 struct comparisons
                            // nobody made.
                            self.defer_method(TypeConstraint::HasMethod {
                                ty, method, args, ret, span, call_node,
                            });
                            return Ok(progress);
                        }
                    }
                }
                self.ctx.add_constraint(TypeConstraint::HasMethod {
                    ty,
                    method,
                    args,
                    ret,
                    span,
                    call_node,
                });
                Ok(false)
            }
            Type::Named(type_id) => {
                let (methods, type_params) = match self.types.get(*type_id) {
                    Some(TypeDef::Struct { methods, type_params, .. })
                    | Some(TypeDef::Enum { methods, type_params, .. }) => {
                        (self.methods_answering(*type_id, methods, &method), type_params.clone())
                    }
                    Some(TypeDef::NominalAlias { methods, with_interfaces, underlying, .. }) => {
                        // T11/T12: a nominal newtype inherits the interfaces its
                        // `implements` clause lists, and they delegate to the
                        // value underneath. The list was recorded and never
                        // read, so `type Id = u64 implements Equal` gave `Id` no
                        // `eq` at all and `a == b` didn't compile (#551).
                        let own = methods.iter().any(|m| m.name == method);
                        // The call runs the underlying type's body, not the
                        // interface's declaration: `Money.zero()` is
                        // `i64.zero()`. With the interface's, nothing was
                        // emitted under the symbol the call named (#2004).
                        let inherited = (!own)
                            .then(|| self.inherited_interface_method(&ty, with_interfaces, &method))
                            .flatten()
                            .map(|mut sig| {
                                sig.decl = self.types.method_body(underlying, &method, None);
                                sig
                            });
                        match inherited {
                            Some(sig) => (vec![sig], Vec::new()),
                            None => (self.methods_answering(*type_id, methods, &method), Vec::new()),
                        }
                    }
                    _ => {
                        return Err(TypeError::NoSuchMethod {
                            ty,
                            method,
                            span,
                        })
                    }
                };

                // GT7: conformances to a generic interface, picked by the
                // call's arguments.
                let picked = match self.pick_conformance_method(*type_id, &methods, &method, &args, &HashMap::new()) {
                    ConformancePick::NotFiled => None,
                    ConformancePick::Found(sig) => Some(sig),
                    ConformancePick::Wait(candidates) => {
                        self.waiting_conformance_calls.insert(
                            (span.file_id, span.start, span.end),
                            (self.render_type(&ty), method.clone(), candidates, span),
                        );
                        self.defer_method(TypeConstraint::HasMethod {
                            ty: ty.clone(),
                            method,
                            args,
                            ret,
                            span,
                            call_node,
                        });
                        return Ok(false);
                    }
                    ConformancePick::NoneFits(candidates) => {
                        self.waiting_conformance_calls.remove(&(span.file_id, span.start, span.end));
                        return Err(self.no_conformance_takes(&ty, &method, &args, candidates, span));
                    }
                    ConformancePick::Ambiguous(candidates) => {
                        self.waiting_conformance_calls.remove(&(span.file_id, span.start, span.end));
                        return Err(TypeError::AmbiguousConformanceCall {
                            ty: self.render_type(&ty),
                            method,
                            candidates,
                            span,
                        });
                    }
                };
                if let Some(sig) = &picked {
                    self.waiting_conformance_calls.remove(&(span.file_id, span.start, span.end));
                    self.record_filed_call(call_node, &sig.name);
                }
                if let Some(method_sig) = picked.as_ref().or_else(|| methods.iter().find(|m| m.name == method)) {
                    // Instantiate generic type params with fresh vars so a
                    // bare `Vec.new()` produces a Vec carrying a fresh element
                    // var instead of the literal "T" placeholder. Without this
                    // the placeholder leaks into node_types and downstream
                    // unifications (push, get, ...) silently no-op.
                    let subst: std::collections::HashMap<&str, Type> = type_params
                        .iter()
                        .map(|p| (p.as_str(), self.ctx.fresh_var()))
                        .collect();
                    self.apply_method_sig(&ty, &method, method_sig, subst, args.clone(), &ret, call_node, span)
                } else {
                    let variant = self.types.get(*type_id).and_then(|def| {
                        if let TypeDef::Enum { variants, .. } = def {
                            variants.iter().find(|(n, _)| n == &method).map(|(_, fields)| fields.clone())
                        } else {
                            None
                        }
                    });

                    if let Some(mut fields) = variant {
                        // The type args come from the payload: `GrowError.Full(item)`
                        // names no arguments, so the variant's declared `T` gets a
                        // fresh variable that the payload then binds. Without this
                        // the constructed value is bare `GrowError`, which never
                        // matches the declared `void or GrowError<Item>` — so the
                        // error branch of every generic error type was unwritable
                        // (#666).
                        let mut constructed = ty.clone();
                        if Some(*type_id) == self.types.get_result_type_id()
                            || Some(*type_id) == self.types.get_option_type_id()
                        {
                            fields = self.instantiate_builtin_enum_variant(*type_id, &method, &fields);
                        } else if !type_params.is_empty() && matches!(ty, Type::Named(_)) {
                            let fresh: Vec<Type> =
                                type_params.iter().map(|_| self.ctx.fresh_var()).collect();
                            let subst: std::collections::HashMap<&str, Type> = type_params
                                .iter()
                                .map(|p| p.as_str())
                                .zip(fresh.iter().cloned())
                                .collect();
                            fields = fields
                                .iter()
                                .map(|f| Self::substitute_type_params(f, &subst))
                                .collect();
                            constructed = Type::Generic {
                                base: *type_id,
                                args: fresh
                                    .into_iter()
                                    .map(|t| rask_types::GenericArg::Type(Box::new(t)))
                                    .collect(),
                            };
                            self.note_type_bounds(&constructed, span);
                        } else {
                            // User-defined enum: instantiate any TypeVars with fresh vars
                            fields = self.instantiate_type_vars(&fields);
                        }

                        if fields.len() != args.len() {
                            return Err(TypeError::ArityMismatch {
                                expected: fields.len(),
                                found: args.len(),
                                span,
                            });
                        }
                        let mut progress = false;
                        for (field_ty, arg) in fields.iter().zip(args.iter()) {
                            if self.unify(field_ty, arg, span)? {
                                progress = true;
                            }
                        }
                        if self.unify(&constructed, &ret, span)? {
                            progress = true;
                        }
                        Ok(progress)
                    } else if method == "variants" && args.is_empty() {
                        // .variants() on fieldless enums returns Vec of all variant values (E7-E8)
                        let is_fieldless = self.types.get(*type_id).map(|def| {
                            if let TypeDef::Enum { variants, .. } = def {
                                variants.iter().all(|(_, fields)| fields.is_empty())
                            } else {
                                false
                            }
                        }).unwrap_or(false);
                        if is_fieldless {
                            let vec_ty = self.stdlib_ty("Vec", vec![ty]);
                            self.unify(&vec_ty, &ret, span)
                        } else {
                            Err(TypeError::NoSuchMethod {
                                ty,
                                method: "variants (requires fieldless enum)".to_string(),
                                span,
                            })
                        }
                    } else if method == "discriminant" && args.is_empty() {
                        // E9: .discriminant() returns u16 variant index
                        self.unify(&Type::U16, &ret, span)
                    } else if method == "from_value" && args.len() == 1 {
                        // E18: from_value(n) on fieldless enums returns Option<Enum>
                        let is_fieldless = self.types.get(*type_id).map(|def| {
                            if let TypeDef::Enum { variants, .. } = def {
                                variants.iter().all(|(_, fields)| fields.is_empty())
                            } else {
                                false
                            }
                        }).unwrap_or(false);
                        if is_fieldless {
                            // Accept any integer type for the discriminant value.
                            if let Some(arg_ty) = args.first() {
                                let resolved_arg = self.ctx.apply(arg_ty);
                                let is_int = matches!(
                                    resolved_arg,
                                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                                );
                                if !is_int {
                                    self.unify(arg_ty, &Type::I64, span)?;
                                }
                            }
                            let opt_ty = Type::option(ty);
                            self.unify(&opt_ty, &ret, span)
                        } else {
                            Err(TypeError::NoSuchMethod {
                                ty,
                                method: "from_value (requires fieldless enum)".to_string(),
                                span,
                            })
                        }
                    } else {
                        // Method not in registered extend blocks. Check if this
                        // Named type corresponds to a builtin with hardcoded
                        // method resolution (Vec, Map, Shared, etc.).
                        let type_name = self.types.type_name(*type_id);
                        self.resolve_builtin_method_by_name(&type_name, &[], &method, &args, &ret, call_node, span)
                            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty, method, span }))
                    }
                }
            }
            Type::String | Type::Bytes | Type::Char => {
                let primitive = ty.to_string();
                self.resolve_declared_primitive_method(&primitive, &ty, &method, &args, &ret, call_node, span)
                    .or_else(|| self.resolve_provided_method(&ty, &method, &args, &ret, span))
                    .unwrap_or_else(|| {
                        let removed = (ty == Type::String).then(|| Self::removed_string_method(&method, &args, span));
                        Err(removed.flatten().unwrap_or(TypeError::NoSuchMethod { ty, method, span }))
                    })
            }
            // `string` used as a type namespace — `string.from_utf8(bytes)`,
            // and the `string.new()` people reach for out of Rust habit. The
            // receiver is the type name, not a value, so it arrives unresolved
            // and used to miss the resolver above entirely.
            Type::UnresolvedNamed(ref name) if name == "string" => self
                .resolve_declared_primitive_method("string", &ty, &method, &args, &ret, call_node, span)
                .unwrap_or_else(|| {
                    Err(Self::removed_string_method(&method, &args, span)
                        .unwrap_or(TypeError::NoSuchMethod { ty: Type::String, method, span }))
                }),
            Type::SimdVector { .. } => self.resolve_simd_method(&ty, &method, &args, &ret, call_node, span),
            Type::Array { .. } => {
                self.resolve_array_method(&ty, &method, &args, &ret, span, call_node)
            }
            // AR11: a `[T]` knows its length. Everything else it answers is
            // declared on `[T]` in Rask (AR12).
            Type::ArrayView(_) => match (method.as_str(), args.len()) {
                ("len", 0) => self.unify(&Type::Usize, &ret, span),
                ("is_empty", 0) => self.unify(&Type::Bool, &ret, span),
                _ => Err(TypeError::NoSuchMethod { ty, method, span }),
            },
            Type::UnresolvedNamed(name) if name == "File" => {
                self.resolve_file_method(&method, &args, &ret, call_node, span)
            }
            // Rack<T>
            Type::UnresolvedGeneric { name, args: type_args } if name == "Rack" => {
                self.resolve_rack_method(type_args, &method, &args, &ret, call_node, span)
            }
            // Link<T> — a reference. Its identity interfaces are its own
            // (`shape_of`); anything else went to the node's own methods above.
            Type::UnresolvedGeneric { name, .. } if name == "Link" => self
                .resolve_provided_method(&ty, &method, &args, &ret, span)
                .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty, method, span })),
            // Rack (bare, for Rack.new())
            Type::UnresolvedNamed(name) if name == "Rack" => {
                self.resolve_rack_method(&[], &method, &args, &ret, call_node, span)
            }
            // Vec<T>
            Type::UnresolvedGeneric { name, args: type_args } if name == "Vec" => {
                self.resolve_vec_method(type_args, &method, &args, &ret, call_node, span)
            }
            // Vec (bare, for static constructors like Vec.new())
            Type::UnresolvedNamed(name) if name == "Vec" => {
                self.resolve_vec_method(&[], &method, &args, &ret, call_node, span)
            }
            // Map<K, V>
            Type::UnresolvedGeneric { name, args: type_args } if name == "Map" => {
                self.resolve_map_method(type_args, &method, &args, &ret, call_node, span)
            }
            // Map (bare, for static constructors like Map.new())
            Type::UnresolvedNamed(name) if name == "Map" => {
                self.resolve_map_method(&[], &method, &args, &ret, call_node, span)
            }
            // Random (no type params — static and instance methods)
            Type::UnresolvedNamed(name) if name == "Random" => {
                self.resolve_rng_method(&method, &args, &ret, call_node, span)
            }
            // `Channel<T>`. The channel ends are declared, so they resolve as
            // any declared generic does.
            Type::UnresolvedGeneric { name, args: type_args } if name == "Channel" => {
                self.resolve_concurrency_generic_method(name, &type_args, &method, &args, &ret, call_node, span)
            }
            // `Channel.buffered(n)` / `.unbuffered()` with no explicit `<T>`.
            // `Channel` is declared in async.rk, so the stub-registry arm below
            // claimed it and routed it to resolve_runtime_method, which has no
            // constructor for it — the call got no return type at all.
            // `mut (tx, rx) = Channel.buffered(4)` therefore left both bindings
            // as free type variables (`let probe: i64 = tx` type-checked), and
            // every `send`/`receive`/`clone` on them had to be resolved by MIR
            // guessing from the method name (#425). The concurrency resolver
            // mints a fresh inner type when it gets no args, which is what's
            // wanted: the element type is pinned by the first `send`.
            Type::UnresolvedNamed(name) if name == "Channel" => {
                self.resolve_concurrency_generic_method("Channel", &[], &method, &args, &ret, call_node, span)
            }
            // Builtin runtime types: Instant, Duration, TcpListener, TcpConnection
            Type::UnresolvedNamed(name) if matches!(name.as_str(), "Instant" | "Duration" | "TcpListener" | "TcpConnection" | "Response" | "Request" | "Mutex" | "Readers" | "Local")
                || rask_stdlib::StubRegistry::load().get_type(name).is_some()
            => {
                self.resolve_runtime_method(name, &method, &args, &ret, call_node, span)
            }
            Type::Generic { base, args: generic_args } => {
                let (methods, type_params) = match self.types.get(*base) {
                    Some(TypeDef::Struct { methods, type_params, .. })
                    | Some(TypeDef::Enum { methods, type_params, .. })
                    | Some(TypeDef::NominalAlias { methods, type_params, .. }) => {
                        (self.methods_answering(*base, methods, &method), type_params.clone())
                    }
                    _ => {
                        return Err(TypeError::NoSuchMethod {
                            ty,
                            method,
                            span,
                        });
                    }
                };

                // GT7: conformances to a generic interface, picked by the
                // call's arguments.
                let receiver_subst: HashMap<&str, Type> = type_params
                    .iter()
                    .map(String::as_str)
                    .zip(generic_args.iter().filter_map(|a| match a {
                        GenericArg::Type(t) => Some((**t).clone()),
                    }))
                    .collect();
                let conformance_pick = match self.pick_conformance_method(*base, &methods, &method, &args, &receiver_subst) {
                    ConformancePick::NotFiled => None,
                    ConformancePick::Found(sig) => Some(sig),
                    ConformancePick::Wait(candidates) => {
                        self.waiting_conformance_calls.insert(
                            (span.file_id, span.start, span.end),
                            (self.render_type(&ty), method.clone(), candidates, span),
                        );
                        self.defer_method(TypeConstraint::HasMethod {
                            ty: ty.clone(),
                            method,
                            args,
                            ret,
                            span,
                            call_node,
                        });
                        return Ok(false);
                    }
                    ConformancePick::NoneFits(candidates) => {
                        self.waiting_conformance_calls.remove(&(span.file_id, span.start, span.end));
                        return Err(self.no_conformance_takes(&ty, &method, &args, candidates, span));
                    }
                    ConformancePick::Ambiguous(candidates) => {
                        self.waiting_conformance_calls.remove(&(span.file_id, span.start, span.end));
                        return Err(TypeError::AmbiguousConformanceCall {
                            ty: self.render_type(&ty),
                            method,
                            candidates,
                            span,
                        });
                    }
                };

                // The block whose header this receiver fits, where two blocks
                // declare the method (`TypeTable::filed_methods`).
                let filed = self.types.filed_methods.get(&(*base, method.clone())).cloned().unwrap_or_default();
                let candidates: Vec<&MethodSig> =
                    methods.iter().filter(|m| m.name == method || filed.contains(&m.name)).collect();
                if conformance_pick.is_some() {
                    self.waiting_conformance_calls.remove(&(span.file_id, span.start, span.end));
                }
                let found = if conformance_pick.is_some() {
                    conformance_pick.as_ref()
                } else if candidates.len() > 1 || candidates.iter().any(|m| Self::header_has_shape(m)) {
                    // A header with a shape (`extend Sequence<Sequence<U>>`)
                    // only fits some receivers even when it is the only block:
                    // a `Sequence<Vec<i64>>` has no `flatten`, and taking it
                    // anyway left `U` unbound and the items read as sequences
                    // they weren't (#2045).
                    let fits: Vec<(&MethodSig, Fit)> = candidates
                        .iter()
                        .map(|m| (*m, self.header_fit(m, *base, generic_args)))
                        .filter(|(_, fit)| *fit != Fit::No)
                        .collect();
                    if fits.is_empty() {
                        // The stdlib's runtime table knows the name without
                        // the header, so falling through would accept it.
                        let base_name = self.types.type_name(*base);
                        let headers = candidates
                            .iter()
                            .map(|m| {
                                let pats: Vec<String> = m.owner_patterns.iter().map(|p| p.to_string()).collect();
                                format!("{}<{}>", base_name, pats.join(", "))
                            })
                            .collect();
                        return Err(TypeError::MethodNotForReceiver {
                            ty: self.types.display_type(&self.ctx.apply(&ty)),
                            method,
                            headers,
                            span,
                        });
                    }
                    // Which block a `Sequence<?U>` fits can wait on what `?U`
                    // turns out to be, often a closure's return type, which is
                    // settled after the main solve. The retry queue runs then.
                    // What's known already can decide it: `Two<string, ?>`
                    // fits `extend Two<string, B>` whatever `?` becomes.
                    if fits.iter().any(|(_, fit)| *fit == Fit::Open) {
                        self.defer_method(TypeConstraint::HasMethod {
                            ty: ty.clone(),
                            method,
                            args,
                            ret,
                            span,
                            call_node,
                        });
                        return Ok(false);
                    }
                    // Two blocks may share a header shape when a `where`
                    // clause keeps them apart (`extend Opt<T> where T: Show`
                    // and `extend Opt<string>`): the one whose clause the
                    // receiver's arguments fail isn't this receiver's.
                    let clause_holds = |m: &MethodSig| {
                        let names = self.types.header_names(&m.owner_patterns, &m.header_params, *base, generic_args);
                        m.owner_bounds.iter().all(|(p, bounds)| {
                            let Some(t) = names.get(p) else { return true };
                            let t = self.resolve_named(&self.ctx.apply(t));
                            let known = !t.contains(&|x| matches!(x, Type::Var(_) | Type::UnresolvedNamed(_)));
                            !known || bounds.iter().all(|b| self.meets_bound(&t, b, &[]))
                        })
                    };
                    let kept: Vec<&MethodSig> = fits.iter().map(|(m, _)| *m).filter(|m| clause_holds(m)).collect();
                    kept.first().copied().or_else(|| fits.first().map(|(m, _)| *m))
                } else {
                    candidates.first().copied()
                };
                if let (Some(sig), Some(node)) = (found, call_node) {
                    if sig.name != method {
                        self.filed_methods.calls.insert(node, sig.name.clone());
                        if let Some(Callee::Method { method: called, .. }) = self.call_targets.get_mut(&node) {
                            *called = sig.name.clone();
                        }
                    }
                }

                // What the block's header binds, on top of what the type
                // declares. `extend Sequence<(K, V)>` on a `Sequence<(i64, i64)>`
                // binds `T` to the pair *and* `K` and `V` to its halves — the
                // header's names are the receiver's, not the method's, and
                // nothing else in the signature can settle them. Held in an
                // owned list because the names come out of the pattern, not out
                // of the declaration `subst` borrows from.
                let header_bound: Vec<(String, Type)> = found
                    .map(|m| {
                        self.build_owner_pattern_subst(&m.owner_patterns, &m.header_params, generic_args)
                            .into_iter()
                            .collect()
                    })
                    .unwrap_or_default();

                let mut subst = Self::build_type_param_subst(&type_params, generic_args);
                for (name, bound) in &header_bound {
                    subst.insert(name.as_str(), bound.clone());
                }

                if let Some(method_sig) = found {
                    // CC3: the block's `where` clause, against what the
                    // receiver's arguments turn out to be.
                    let pairs: Vec<(String, Type)> =
                        subst.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
                    self.note_bound_obligations(
                        &pairs,
                        method_sig.owner_bounds.iter().map(|(n, b)| (n, b)),
                        span,
                    );
                    self.apply_method_sig(&ty, &method, method_sig, subst, args.clone(), &ret, call_node, span)
                } else {
                    // Check enum variants as constructors
                    let variant = self.types.get(*base).and_then(|def| {
                        if let TypeDef::Enum { type_params: tp, variants, .. } = def {
                            variants.iter().find(|(n, _)| n == &method).map(|(_, fields)| {
                                let subst = Self::build_type_param_subst(tp, generic_args);
                                fields.iter()
                                    .map(|t| Self::substitute_type_params(t, &subst))
                                    .collect::<Vec<_>>()
                            })
                        } else {
                            None
                        }
                    });

                    if let Some(fields) = variant {
                        if fields.len() != args.len() {
                            return Err(TypeError::ArityMismatch {
                                expected: fields.len(),
                                found: args.len(),
                                span,
                            });
                        }
                        self.note_type_bounds(&ty, span);
                        let mut progress = false;
                        for (field_ty, arg) in fields.iter().zip(args.iter()) {
                            if self.unify(field_ty, arg, span)? {
                                progress = true;
                            }
                        }
                        if self.unify(&ty, &ret, span)? {
                            progress = true;
                        }
                        Ok(progress)
                    } else {
                        let type_name = self.types.type_name(*base);
                        self.resolve_builtin_method_by_name(&type_name, generic_args, &method, &args, &ret, call_node, span)
                            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty, method, span }))
                    }
                }
            }
            // Interface object: look up method in interface definition
            Type::InterfaceObject { ref interface_name, decl, args: ref interface_args } => {
                let interface_name = interface_name.clone();
                // `any Render<Html>`: the interface's `F` is `Html` in every
                // signature the object offers (#1759).
                let interface_params: HashMap<String, Type> =
                    decl.map(|id| self.types.interface_arg_map(id, &interface_args)).unwrap_or_default();
                let checker = crate::interfaces::InterfaceChecker::new(&self.types);
                // TR3: reject generic methods — they can't be monomorphized
                // into a single vtable slot, so they have no dynamic entry.
                // Checked before method lookup: interface method names carry their
                // type params (`convert<T>`) while the call site does not, so
                // an exact-name lookup would miss and report "no such method".
                let is_generic = decl
                    .and_then(|id| self.types.get(id))
                    .map_or(false, |def| def.is_generic_interface_method(&method));
                if is_generic {
                    return Err(TypeError::InterfaceObjectGenericMethod {
                        interface_name,
                        method,
                        span,
                    });
                }

                let interface_methods = checker.interface_object_methods(&interface_name, *decl);

                if let Some(method_sig) = interface_methods.iter().find(|m| m.name == method) {
                    if let (Some(id), Some(node)) = (decl, call_node) {
                        self.interface_calls.insert(node, *id);
                    }
                    let mut method_sig = method_sig.clone();
                    for (param, _) in &mut method_sig.params {
                        *param = crate::interfaces::substitute_type(param, &interface_params);
                    }
                    method_sig.ret = crate::interfaces::substitute_type(&method_sig.ret, &interface_params);
                    let method_sig = &method_sig;
                    // TR2: `Self` anywhere in the signature has no type
                    // behind a box: not for a result, and not to check an
                    // argument against (`x == y` on two `any Equal` could
                    // hold a `Pt` and a `string`).
                    if method_sig.mentions_self() {
                        let returns = method_sig.ret.contains(&|t: &Type| matches!(t, Type::UnresolvedNamed(n) if n == "Self"));
                        let operator = call_node.is_some_and(|n| self.operator_calls.contains(&n));
                        return Err(TypeError::InterfaceObjectSelfMethod {
                            interface_name,
                            method,
                            returns,
                            operator,
                            span,
                        });
                    }

                    // The interface's own default: the call dispatches through
                    // the vtable, so the declaration is all there is to go by.
                    let args = self.place_method_args(call_node, method_sig, args.clone());
                    if method_sig.params.len() != args.len() {
                        return Err(TypeError::ArityMismatch {
                            expected: method_sig.params.len(),
                            found: args.len(),
                            span,
                        });
                    }

                    let mut progress = false;
                    for (i, ((param_ty, _mode), arg)) in method_sig.params.iter().zip(args.iter()).enumerate() {
                        let node = self.method_arg(call_node, i);
                        if self.coerce_arg(param_ty, arg, node, span)? {
                            progress = true;
                        }
                    }
                    if self.unify(&method_sig.ret, &ret, span)? {
                        progress = true;
                    }
                    Ok(progress)
                } else {
                    Err(TypeError::NoSuchMethod {
                        ty,
                        method,
                        span,
                    })
                }
            }
            // Primitive integer types — resolve operator methods directly
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize => {
                self.resolve_integer_method(&ty, &method, &args, &ret, call_node, span)
            }
            // Primitive float types
            Type::F32 | Type::F64 => {
                let width = if matches!(ty, Type::F32) { "f32" } else { "f64" };
                self.resolve_declared_primitive_method(width, &ty, &method, &args, &ret, call_node, span)
                    .unwrap_or_else(|| self.resolve_float_method(&ty, &method, &args, &ret, span))
            }
            // `bool` is Equal and Comparable with `false < true`
            // (type.operators, support table), Hashable and Displayable.
            Type::Bool => self
                .resolve_declared_primitive_method("bool", &ty, &method, &args, &ret, call_node, span)
                .or_else(|| self.resolve_scalar_left_of_vector(&ty, &method, &args, &ret, span))
                .or_else(|| self.resolve_provided_method(&ty, &method, &args, &ret, span))
                .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty, method, span })),
            // Raw pointers. The eager path in check_expr catches these when the
            // receiver's type is already known; it isn't when the pointer came
            // out of another call, and without this arm those fell through to
            // "no method `offset` found for type `*u8`" (#696).
            Type::RawPtr(ref inner) => {
                let inner = (**inner).clone();
                self.resolve_raw_ptr_method(&inner, &ty, &method, &args, &ret, span)
            }
            // type.tuples/TU9 — `==` on tuples, element by element. The
            // elements have to be comparable themselves, which unifying the
            // two tuple types checks. Like the optional, a tuple answers the
            // operators: its hash is the compiler's own (`derive`'s wrapper
            // functions), not a method a program calls.
            Type::Tuple(_) if rask_ast::expr::is_operator_method(&method) => self
                .resolve_provided_method(&ty, &method, &args, &ret, span)
                .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty, method, span })),
            Type::Tuple(_) => Err(TypeError::NoSuchMethod { ty, method, span }),
            ty if ty.is_option() => {
                let inner = ty.as_option().unwrap().clone();
                self.resolve_option_method(&inner, &method, &args, &ret, span)
            }
            Type::Result { ok, err } => {
                let ok = *ok.clone();
                let err = *err.clone();
                self.resolve_result_method(&ok, &err, &method, &args, &ret, span)
            }
            // ER4: A method on a union (`A | B`) dispatches when every variant
            // implements a compatible method. The result type is the unified
            // return — repeated unification of `ret` against each variant's
            // return type enforces compatibility.
            Type::Union(variants) => {
                let variants = variants.clone();
                let any_unresolved = variants.iter().any(|v| {
                    matches!(self.resolve_named(&self.ctx.apply(v)), Type::Var(_))
                });
                if any_unresolved {
                    self.ctx.add_constraint(TypeConstraint::HasMethod {
                        ty: Type::Union(variants),
                        method,
                        args,
                        ret,
                        span,
                        call_node,
                    });
                    return Ok(false);
                }

                let mut missing: Vec<Type> = Vec::new();
                let mut progress = false;
                for variant in &variants {
                    // No single target for a union receiver — don't record.
                    match self.resolve_method(
                        variant.clone(),
                        method.clone(),
                        args.clone(),
                        ret.clone(),
                        span,
                        None,
                    ) {
                        Ok(p) => {
                            if p {
                                progress = true;
                            }
                        }
                        Err(TypeError::NoSuchMethod { .. }) => {
                            missing.push(variant.clone());
                        }
                        Err(e) => return Err(e),
                    }
                }

                if !missing.is_empty() {
                    return Err(TypeError::NoSuchMethod {
                        ty: Type::Union(variants),
                        method,
                        span,
                    });
                }

                Ok(progress)
            }
            // #314: a bounded type param `T where T: Greeter` carries the
            // interface's method set. Resolve statically against the bound; mono
            // later substitutes T with the concrete type and re-resolves.
            Type::UnresolvedNamed(ref name)
                if self.current_type_param_bounds.contains_key(name) =>
            {
                self.resolve_bounded_type_param_method(
                    name.clone(), method, args, ret, span, call_node,
                )
            }
            _ => {
                self.ctx.add_constraint(TypeConstraint::HasMethod {
                    ty,
                    method,
                    args,
                    ret,
                    span,
                    call_node,
                });
                Ok(false)
            }
        }
    }

    /// Does one of `param`'s bounds, or a parent of one, declare `method`?
    fn type_param_bound_declares(&self, param: &str, method: &str) -> bool {
        let checker = crate::interfaces::InterfaceChecker::new(&self.types);
        self.current_type_param_bounds.get(param).is_some_and(|bounds| {
            bounds.iter().any(|b| checker.methods_bound_gives(b).iter().any(|m| m.name == method))
        })
    }

    /// E0301 for `param.method()`, naming the core interface that declares
    /// `method` when one does, so the fix reads `T: Cloneable`.
    fn unbounded_type_param_method(&self, param: String, method: String, span: Span) -> TypeError {
        let checker = crate::interfaces::InterfaceChecker::new(&self.types);
        let suggest = ["Cloneable", "Equal", "Hashable", "Comparable"]
            .into_iter()
            .find(|i| checker.stdlib_interface_methods(i).iter().any(|m| m.name == method))
            .map(str::to_string);
        let bounds = self
            .current_type_param_bounds
            .get(&param)
            .map(|bs| bs.iter().map(TypeExpr::to_string).collect())
            .unwrap_or_default();
        TypeError::UnboundedTypeParamMethod { param, method, bounds, suggest, span }
    }

    /// Resolve a method call on a type parameter through its interface bounds (#314).
    /// The bound brings the interface's methods into scope on the parameter; the
    /// `Self` position in each signature is the parameter itself.
    fn resolve_bounded_type_param_method(
        &mut self,
        param: String,
        method: String,
        args: Vec<Type>,
        ret: Type,
        span: Span,
        call_node: Option<NodeId>,
    ) -> Result<bool, TypeError> {
        let bounds = self
            .current_type_param_bounds
            .get(&param)
            .cloned()
            .unwrap_or_default();

        // Find a bound interface that declares `method`, pulling out its signature.
        // GT7: two bounds of one generic interface (`T: Render<Html> +
        // Render<Json>`) both declare it, and the arguments pick which.
        let receiver = Type::UnresolvedNamed(param.clone());
        let declaring: Vec<(MethodSig, TypeExpr)> = {
            let checker = crate::interfaces::InterfaceChecker::new(&self.types);
            bounds
                .iter()
                .filter_map(|tr| {
                    checker
                        .interface_methods_written(tr)
                        .into_iter()
                        .find(|m| m.name == method)
                        .map(|m| (m, tr.clone()))
                })
                .collect()
        };
        // The interface's own parameters, as the bound applies them: through
        // `T: Render<Html>`, `render` takes an `Html`, and through `T: Add`,
        // `add` takes the default `Rhs = Self`, a `T`. Left unsubstituted, a
        // later step read `Rhs` as whatever the program declared by that name.
        //
        // Kept apart from the signature until the method's own parameters are
        // bound too, and then substituted in one pass: the method's `T` and
        // the caller's `T` are different names that read alike, and two
        // passes replaced the caller's with the method's (#3127).
        let declaring: Vec<(MethodSig, Vec<(String, Type)>, TypeExpr)> = declaring
            .into_iter()
            .map(|(m, tr)| {
                let meanings = crate::interfaces::InterfaceChecker::new(&self.types)
                    .conformance_substitution(&receiver, &tr)
                    .into_iter()
                    .filter(|(n, _)| !n.starts_with("Self."))
                    .collect();
                (m, meanings, tr)
            })
            .collect();
        let chosen = if declaring.len() > 1 {
            let fitting: Vec<&(MethodSig, Vec<(String, Type)>, TypeExpr)> = declaring
                .iter()
                .filter(|(m, meanings, _)| {
                    let subst: HashMap<&str, Type> = meanings.iter().map(|(n, t)| (n.as_str(), t.clone())).collect();
                    m.params.len() == args.len()
                        && all_fit(m.params.iter().zip(&args).map(|((p, _), a)| {
                            let p = Self::substitute_type_params(p, &subst);
                            self.arg_fits(&p, a, &own_params(m), LiteralTier::OwnKind)
                        })) != Some(false)
                })
                .collect();
            match fitting.as_slice() {
                [only] => Some((*only).clone()),
                _ => declaring.first().cloned(),
            }
        } else {
            declaring.first().cloned()
        };
        let (sig, meanings, bound) = match chosen {
            Some((sig, meanings, bound)) => (Some(sig), meanings, Some(bound)),
            None => (None, Vec::new(), None),
        };
        if let (Some(b), Some(node)) = (&bound, call_node) {
            if let Some(id) = self.types.interface_decl(b) {
                self.interface_calls.insert(node, id);
            }
        }

        // GT7: the bound names the conformance, and which body that is depends
        // on the type `T` turns out to be. Monomorphization and the
        // interpreter look it up per instantiation
        // (`TypeTable::conformance_method_for`).
        if let (Some(b), Some(node)) = (&bound, call_node) {
            if let Some(written) = self.types.generic_conformance_args(b, &param) {
                let args = written.iter().map(|a| super::resolve_type_expr(a, &self.types).unwrap_or(Type::Error)).collect();
                self.conformance_calls.insert(node, super::type_defs::ConformanceCall { method: method.clone(), args });
            }
        }

        // OR1/OR4: an operator reached through a bound resolves to the pair the
        // *bound* names — `T: Mul<f64>` is `Mul<f64>`, whichever type `T` turns
        // out to be. The conformance's method is filed under that argument, so
        // record it here; monomorphization substitutes the receiver on the way
        // into each instantiation and the symbol comes out right.
        if let Some(node) = call_node {
            if let Some(applied) = bounds
                .iter()
                .find(|b| {
                    rask_stdlib::operators::operator_interface_method(&self.types.interface_name(b))
                        == Some(method.as_str())
                })
                .cloned()
            {
                let applied_base = self.types.interface_name(&applied);
                let written_rhs = applied.args().first().and_then(|a| self.types.written_arg_name(a));
                let rhs = rask_stdlib::operators::filed_rhs(&param, &applied_base, written_rhs.as_deref());
                if let Some(filed) =
                    rask_stdlib::operators::filed_operator_method(&param, &applied_base, written_rhs.as_deref(), &method)
                {
                    // CALL6: dispatch keys on this, and mono carries it into
                    // each instantiation with `T` replaced — which is what
                    // makes `Meters_mul$f64` reachable from a generic body.
                    self.call_targets.insert(
                        node,
                        Callee::Method {
                            recv: receiver.clone(),
                            method: filed.clone(),
                            package: self.conformance_package_for_call(&receiver, "", span),
                            body: None,
                        },
                    );
                    self.operator_targets.insert(
                        node,
                        super::operators::OperatorTarget {
                            recv: receiver.clone(),
                            method: filed,
                            operator: method.clone(),
                            rhs,
                            applied,
                            // A bound names the interface, not the conformance, so
                            // whether it is `@builtin` is each instance's
                            // answer (`Instance::operator_target`).
                            builtin: false,
                        },
                    );
                }
            }
        }

        let Some(sig) = sig else {
            // Bounded, but no bound provides this method.
            return Err(self.unbounded_type_param_method(param, method, span));
        };

        // GF7: through the type, `T.zero()`, only a function without `self`;
        // through a value, only a method with one.
        let on_type = call_node.is_some_and(|n| self.type_param_static_calls.contains(&n));
        let is_static = matches!(sig.self_param, rask_types::SelfParam::None);
        if on_type && !is_static {
            return Err(TypeError::InstanceCallOnType { ty: param, method, span });
        }
        if !on_type && is_static {
            return Err(TypeError::StaticCallOnValue { ty: param, method, span });
        }

        // The bound is only in scope while this body is checked, so the
        // labels' names are taken from it now.
        if let Some(node) = call_node {
            if sig.param_names.len() == sig.params.len() {
                self.note_param_names(node, sig.param_names.clone());
            }
        }

        // The bound's default: which type `T` turns out to be isn't known in
        // this body, and the bound's declaration is what the call was written
        // against.
        let args = self.place_method_args(call_node, &sig, args);
        if sig.params.len() != args.len() {
            return Err(TypeError::ArityMismatch {
                expected: sig.params.len(),
                found: args.len(),
                span,
            });
        }

        // The method's own parameters are chosen per call, through a bound as
        // on a concrete receiver: `x.sz<3>()` binds `M` to 3. Left out, the
        // instance for each `T` never had `M` bound (#3127).
        let written = call_node
            .and_then(|n| self.written_method_type_args.get(&n).cloned())
            .unwrap_or_default();
        let open: Vec<&String> = sig.type_params.iter().map(|(n, _)| n).collect();
        if let Some(err) = self.too_many_method_type_args(&sig, &open, written.len(), span) {
            self.errors.push(err);
        }
        let mut written = written.into_iter();
        let mut own: HashMap<&str, Type> = meanings.iter().map(|(n, t)| (n.as_str(), t.clone())).collect();
        for (name, _) in &sig.type_params {
            let bound = match written.next() {
                Some(arg) => match self.method_arg_kind(&sig, name, &arg, span) {
                    Some(err) => {
                        self.errors.push(err);
                        Type::Error
                    }
                    None => arg,
                },
                None => self.ctx.fresh_var(),
            };
            own.insert(name.as_str(), bound);
        }
        self.note_method_type_args(call_node, &sig, span, &own);

        let mut progress = false;
        for (i, ((param_ty, _mode), arg)) in sig.params.iter().zip(args.iter()).enumerate() {
            let substituted = Self::substitute_type_params(param_ty, &own);
            let substituted = Self::substitute_self_placeholder(&substituted, &receiver);
            // Same direction as above, same one call (#649, #701).
            let node = self.method_arg(call_node, i);
            if self.coerce_arg(&substituted, arg, node, span)? {
                progress = true;
            }
        }
        let substituted_ret = Self::substitute_type_params(&sig.ret, &own);
        let substituted_ret = Self::substitute_self_placeholder(&substituted_ret, &receiver);
        if self.unify(&substituted_ret, &ret, span)? {
            progress = true;
        }
        Ok(progress)
    }

    /// Replace the `Self` placeholder in an interface-method signature with the
    /// receiver type, written `Self` or held as the `Var(0)` placeholder.
    fn substitute_self_placeholder(ty: &Type, receiver: &Type) -> Type {
        match ty {
            Type::UnresolvedNamed(n) if n == "Self" => receiver.clone(),
            Type::Var(rask_types::TypeVarId(0)) => receiver.clone(),
            // AT3: `Self.Out` on an interface method called through a bound becomes
            // `T.Out` — the same projection the caller's signature writes, so
            // the two match without either being resolved yet.
            Type::Assoc { base, name } => Type::Assoc {
                base: Box::new(Self::substitute_self_placeholder(base, receiver)),
                name: name.clone(),
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(Self::substitute_self_placeholder(ok, receiver)),
                err: Box::new(Self::substitute_self_placeholder(err, receiver)),
            },
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(Self::substitute_self_placeholder(elem, receiver)),
                len: len.map(|t| Self::substitute_self_placeholder(t, receiver)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(Self::substitute_self_placeholder(elem, receiver)),
                lanes: len.map(|t| Self::substitute_self_placeholder(t, receiver)),
            },
            Type::RawPtr(elem) => Type::RawPtr(Box::new(Self::substitute_self_placeholder(elem, receiver))),
            Type::ArrayView(elem) => Type::ArrayView(Box::new(Self::substitute_self_placeholder(elem, receiver))),
            t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| Self::substitute_self_placeholder(a, receiver)),
            Type::Tuple(elems) => Type::Tuple(
                elems.iter().map(|e| Self::substitute_self_placeholder(e, receiver)).collect(),
            ),
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| p.map(|t| Self::substitute_self_placeholder(t, receiver))).collect(),
                ret: Box::new(Self::substitute_self_placeholder(ret, receiver)),
            },
            _ => ty.clone(),
        }
    }

    pub(super) fn instantiate_builtin_enum_variant(
        &self,
        type_id: TypeId,
        _variant_name: &str,
        variant_fields: &[Type],
    ) -> Vec<Type> {
        let substitution = if Some(type_id) == self.types.get_result_type_id() {
            if let Some(Type::Result { ok, err }) = &self.current_return_type {
                let mut subst = HashMap::new();
                subst.insert(TypeVarId(0), *ok.clone());
                subst.insert(TypeVarId(1), *err.clone());
                subst
            } else {
                HashMap::new()
            }
        } else if Some(type_id) == self.types.get_option_type_id() {
            if let Some(ret_ty) = &self.current_return_type {
                if let Some(inner) = ret_ty.as_option() {
                    let mut subst = HashMap::new();
                    subst.insert(TypeVarId(0), inner.clone());
                    subst
                } else {
                    HashMap::new()
                }
            } else {
                HashMap::new()
            }
        } else {
            HashMap::new()
        };

        variant_fields
            .iter()
            .map(|ty| self.apply_type_var_substitution(ty, &substitution))
            .collect()
    }

    /// A method `extend string`, `char`, `f32` or `f64` declares in the
    /// stdlib, checked like any declared method (`apply_method_sig`): each
    /// argument against its parameter, at the receiver's own width (`to_bits`
    /// is `u32` on an `f32`). `None` when neither the type's `extend` blocks
    /// nor a conformance block declares such a method. The operators (`add`, `eq`, …) come from
    /// conformances and keep the caller's arms, which say what's wrong with a
    /// mixed `f64 + i64` instead of "expected `i64`".
    #[allow(clippy::too_many_arguments)]
    fn resolve_declared_primitive_method(
        &mut self,
        primitive: &str,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        // A program's own `f64 implements Named` is declared here too, so
        // `x.name()` is found like a struct's would be (#2285). The operators
        // stay with the caller's arms unless an `extend` block declares them.
        if rask_ast::expr::is_operator_method(method) {
            rask_stdlib::lookup_method(primitive, method)?;
        }
        let id = self.types.primitive_id(primitive)?;
        let sig = match self.types.get(id)? {
            TypeDef::Primitive { methods, .. } => methods.iter().find(|m| m.name == method)?.clone(),
            _ => return None,
        };
        Some(self.apply_method_sig(ty, method, &sig, Default::default(), args.to_vec(), ret, call_node, span))
    }

    /// The interfaces the compiler gives `ty` without an `extend` block: a
    /// primitive's (`primitive_conformances`), or what a tuple, an optional or
    /// a link has from its shape (`shape_of`).
    pub(super) fn provided_conformances(&self, ty: &Type) -> &'static [&'static str] {
        match crate::interfaces::shape_of(&self.types, ty) {
            Some(shape) => shape.conformances,
            None => crate::interfaces::primitive_conformances(ty),
        }
    }

    /// The signature of a method a type answers through a conformance
    /// the compiler provides for it (`provided_conformances`), not a
    /// declaration in `stdlib/*.rk`: its operators, comparisons and hash. The
    /// interface it comes from says the shape; `Self` reads as the receiver.
    /// An operator interface from `stdlib/ops.rk` takes one `Self` when it has
    /// an `Rhs` and nothing when it's unary, and answers `Self`.
    pub(super) fn provided_signature(&self, ty: &Type, method: &str) -> Option<(Vec<Type>, Type)> {
        let conformances = self.provided_conformances(ty);
        if let Some(op) = conformances
            .iter()
            .find(|i| rask_stdlib::operators::operator_interface_method(i) == Some(method))
        {
            let params = if rask_stdlib::operators::is_unary_operator_interface(op) { vec![] } else { vec![ty.clone()] };
            return Some((params, ty.clone()));
        }
        let interfaces = crate::interfaces::InterfaceChecker::new(&self.types);
        let sig = conformances
            .iter()
            .flat_map(|i| interfaces.stdlib_interface_methods(i))
            .find(|m| m.name == method)?;
        let resolve = |t: &Type| match t {
            t if crate::interfaces::is_self_placeholder(t) => ty.clone(),
            Type::UnresolvedNamed(n) if n == "Ordering" => self.ordering_type(),
            t => t.clone(),
        };
        Some((sig.params.iter().map(|(p, _)| resolve(p)).collect(), resolve(&sig.ret)))
    }

    /// A provided method (`provided_signature`) on a primitive whose operand
    /// has to be exactly the receiver's type: `string`, `char`, `bytes`.
    fn resolve_provided_method(
        &mut self,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        let (params, want_ret) = self.provided_signature(ty, method).filter(|(p, _)| p.len() == args.len())?;
        for (param, arg) in params.iter().zip(args) {
            if let Err(e) = self.unify(arg, param, span) {
                // Pin the answer first, so one error doesn't become two with
                // the second blaming a binding that's fine.
                let _ = self.unify(ret, &want_ret, span);
                return Some(Err(e));
            }
        }
        Some(self.unify(ret, &want_ret, span))
    }

    /// type.simd/A3: `k * v` fills every lane with the scalar on the left,
    /// as `v * k` does on the right. The answer is the vector, or for a
    /// comparison its mask (CMP2). A number takes arithmetic and comparison;
    /// a `bool` takes `==` and `!=` against a mask, as `m == true` does.
    /// None when the operand isn't a vector, so the scalar rules apply.
    fn resolve_scalar_left_of_vector(
        &mut self,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        let [operand] = args else { return None };
        let allowed = match ty {
            Type::Bool => matches!(method, "eq" | "ne"),
            _ => matches!(method, "add" | "sub" | "mul" | "div" | "rem" | "eq" | "ne" | "lt" | "le" | "gt" | "ge")
                || Self::integer_is_signed(ty).is_some() && matches!(method, "bit_and" | "bit_or" | "bit_xor"),
        };
        if !allowed {
            return None;
        }
        let Type::SimdVector { elem, lanes } = self.ctx.apply(operand) else { return None };
        let elem = self.ctx.apply(&elem);
        let answer = if Self::is_homogeneous_comparison(method) {
            Type::SimdVector { elem: Box::new(Type::Bool), lanes }
        } else {
            self.ctx.apply(operand)
        };
        if let Err(e) = self
            .reject_int_float_mix(method, ty, &elem, span)
            .and_then(|()| self.unify(&elem, ty, span).map(drop))
        {
            let _ = self.unify(ret, &answer, span);
            return Some(Err(e));
        }
        Some(self.unify(ret, &answer, span))
    }

    /// A provided method on an integer or a float. The operand isn't held to
    /// the receiver's exact type: comparison crosses widths and signedness
    /// (type.operators/ORD4), so the unify below only pins a literal and its
    /// failure is dropped. What is wrong with an operand is judged first, by
    /// checks that know how to say it: mixed signedness and int/float mixing
    /// for arithmetic, a different kind of value for anything binary.
    fn resolve_numeric_provided(
        &mut self,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        let (params, want_ret) = self.provided_signature(ty, method).filter(|(p, _)| p.len() == args.len())?;
        if let Some(answer) = self.resolve_scalar_left_of_vector(ty, method, args, ret, span) {
            return Some(answer);
        }
        if let [operand] = args {
            let arithmetic = rask_stdlib::operators::operator_interface(method).is_some();
            let judged = if arithmetic {
                // A shift's amount keeps its own type and never widens the
                // result, but it still can't cross signedness.
                let widened = if Self::is_shift(method) {
                    self.reject_mixed_signedness(method, ty, operand, span).map(|()| None)
                } else {
                    self.widened_integer_result(method, ty, operand, span)
                };
                widened.and_then(|wider| {
                    self.reject_int_float_mix(method, ty, operand, span)?;
                    self.reject_incomparable_operand(method, ty, operand, span)?;
                    Ok(wider)
                })
            } else {
                self.reject_incomparable_operand(method, ty, operand, span).map(|()| None)
            };
            let wider = match judged {
                Ok(wider) => wider,
                Err(bad) => {
                    // The answer's type doesn't depend on what's wrong with the
                    // operand, so pin it before reporting. Leaving it open turned
                    // one error into two, the second blaming a `let` that's fine.
                    let _ = self.unify(ret, &want_ret, span);
                    return Some(Err(bad));
                }
            };
            let _ = self.unify(operand, &params[0], span);
            // The narrower side widens: the answer is the type that holds both.
            if let Some(wider) = wider.filter(|_| want_ret == *ty) {
                return Some(self.unify(ret, &wider, span));
            }
        }
        Some(self.unify(ret, &want_ret, span))
    }

    /// A method `string` doesn't have that people reach for anyway, with the
    /// message that says why, or `None` for an ordinary unknown name.
    fn removed_string_method(method: &str, args: &[Type], span: Span) -> Option<TypeError> {
        match method {
            "add" => Some(TypeError::StringAddForbidden { span }),
            // std.strings/S7: `string` has no mutation methods. These were
            // accepted once, and they couldn't be made sound: `string` is an
            // immutable 16-byte value that shares its buffer with every copy,
            // so the backends disagreed about whether a push was visible
            // through the other copies (#693). StringBuilder is the mutable
            // one.
            "push" | "push_str" | "push_char" | "push_byte" | "insert" | "clear" | "truncate" => {
                Some(TypeError::StringIsImmutable { method: method.to_string(), span })
            }
            // Almost always the opening line of the same mistake, so it gets
            // its own message rather than a bare "no method `new`".
            "new" if args.is_empty() => Some(TypeError::StringNewRemoved { span }),
            _ => None,
        }
    }

    /// Whether `Vec`'s `method` changes how many elements it holds, or moves
    /// them: what its declaration says (`@grows`, `@shrinks`).
    ///
    /// A `Vec` has these; a fixed array has none of them, because its length
    /// is written in its type. Sharing the `Vec` method table below is what let
    /// `[i32; 3].push(4)` type-check (#901), so the array receiver is filtered
    /// through this before the shared lookup runs.
    fn changes_length(&self, method: &str) -> bool {
        let Some(id) = self.types.stdlib_type("Vec") else {
            return false;
        };
        match self.types.get(id) {
            Some(TypeDef::Struct { methods, .. }) => {
                methods.iter().any(|m| m.name == method && m.effect.changes_size())
            }
            _ => false,
        }
    }

    pub(super) fn resolve_array_method(
        &mut self,
        array_ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
        call_node: Option<NodeId>,
    ) -> Result<bool, TypeError> {
        // Neither a fixed array nor a slice has a growth surface: one has a
        // length in its type, the other is a view into somebody else's storage.
        if matches!(array_ty, Type::Array { .. })
            && self.changes_length(method)
        {
            return Err(TypeError::FixedArrayGrowth {
                method: method.to_string(),
                array: array_ty.clone(),
                span,
            });
        }

        // An array reads like a `Vec` of its element type, so hand the whole
        // question to the `Vec` resolver with that element as the type
        // argument.
        //
        // It used to take the declared return type straight out of the stub
        // instead, and a stub says `Iterator<T>` — with `T` the parameter name,
        // nothing substituted. So `[1, 2, 3].iter()` produced an iterator whose
        // element type was that dangling `T`, the closure parameter in the
        // `.filter(|x| …)` after it had no type, and MIR gave up: "method `rem`
        // on receiver of unresolved type". The same call on a `Vec<i64>` was
        // always fine (#1026).
        let elem = match array_ty {
            Type::Array { elem, .. } => (**elem).clone(),
            _ => self.ctx.fresh_var(),
        };
        let type_args = vec![GenericArg::Type(Box::new(elem))];
        // Through the whole `Vec` resolution, not just its builtin arms.
        // Calling `resolve_vec_method` straight left the array with the
        // hardcoded half: `[1, 2, 3].take(2)` worked and `.take_while(p)` said
        // "no method", because the second one is a declared method on `Vec` and
        // only the registered path reads those. `resolve_named` turns the shape
        // into the registered type when there is one, and `resolve_method`
        // comes back here for anything that isn't declared.
        //
        // The call node goes along, so the call is recorded as the `Vec`
        // method it is. Recorded as a call on the array, it named no type, mono
        // couldn't tell which `Vec` instance to make, and queued the generic
        // body: `[1, 2].hash()` reached MIR as `Vec_hash` over an unbound `T`
        // (#1413).
        let vec_ty = self.resolve_named(&Type::UnresolvedGeneric {
            name: "Vec".to_string(),
            args: type_args.clone(),
        });
        // A parameter `Vec` declares as its own type is the receiver's type
        // here: `[1, 2] == [1, 2]` hands `Vec.eq` an array for `other`, the
        // same way it hands it one for `self`. The argument has to be this
        // array type, length included; the method then sees it as the `Vec`
        // it reads like. MIR gives it a `Vec` view the way it does the
        // receiver (#1413).
        let mut args = args.to_vec();
        if matches!(array_ty, Type::Array { .. }) {
            if let Some(stub) = rask_stdlib::StubRegistry::load().lookup_method("Vec", method) {
                for (arg, own) in args.iter_mut().zip(&stub.own_type_params) {
                    if *own && matches!(self.ctx.apply(arg), Type::Array { .. }) {
                        self.unify(array_ty, arg, span)?;
                        *arg = vec_ty.clone();
                    }
                }
            }
        }
        if matches!(vec_ty, Type::Generic { .. }) {
            return self.resolve_method(
                vec_ty,
                method.to_string(),
                args,
                ret.clone(),
                span,
                call_node,
            );
        }
        self.resolve_vec_method(&type_args, method, &args, ret, call_node, span)
    }

    /// A method on an open `File`: what stdlib/io.rk declares. It had a
    /// table of its own once, with `write` returning a count the declaration
    /// doesn't and a `lines` nothing declares (#1561).
    pub(super) fn resolve_file_method(
        &mut self,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        self.resolve_declared_by_name("File", method, args, ret, call_node, span)
    }

    /// A method on a stdlib type the checker reaches by name (`Instant`,
    /// `Duration`, `TcpListener`, …): what its declaration in `stdlib/*.rk`
    /// says, checked like any declared method.
    ///
    /// This held a table of its own once, and the table answered methods no
    /// file declares: `Duration.from_millis(5)` type-checked and native
    /// codegen then found no such function (#1561).
    pub(super) fn resolve_runtime_method(
        &mut self,
        type_name: &str,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let declared = match self.stdlib_ty(type_name, Vec::new()) {
            Type::Named(id) => match self.types.get(id) {
                Some(TypeDef::Struct { methods, type_params, .. } | TypeDef::Enum { methods, type_params, .. }) => {
                    methods.iter().find(|m| m.name == method).map(|m| (m.clone(), type_params.clone()))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some((sig, type_params)) = declared {
            let vars: Vec<Type> = type_params.iter().map(|_| self.ctx.fresh_var()).collect();
            let ty = self.stdlib_ty(type_name, vars.clone());
            let subst: std::collections::HashMap<&str, Type> =
                type_params.iter().map(String::as_str).zip(vars).collect();
            return self.apply_method_sig(&ty, method, &sig, subst, args.to_vec(), ret, call_node, span);
        }
        match (type_name, method) {
            // A strategy holds nothing; `Shared` holds the value and the
            // strategy says how it locks. `Mutex.new(1)` is the old spelling
            // from when `Mutex` was a container (analysis.storage-consolidation).
            ("Mutex" | "Readers" | "Local", _) => {
                let constructor = match type_name {
                    "Mutex" => "Shared.mutex",
                    "Local" => "Shared.local",
                    _ => "Shared.new",
                };
                Err(TypeError::StrategyAsContainer { name: type_name.to_string(), constructor, span })
            }
            _ => Err(TypeError::NoSuchMethod {
                ty: Type::UnresolvedNamed(type_name.to_string()),
                method: method.to_string(),
                span,
            }),
        }
    }

    /// `(Sender<T>, Receiver<T>)`, what a channel constructor hands back.
    fn channel_ends(&self, inner_args: &[GenericArg]) -> Type {
        let end = |item| self.channel_end(item, inner_args.to_vec());
        Type::Tuple(vec![end(rask_types::LangItem::Sender), end(rask_types::LangItem::Receiver)])
    }

    /// `Sender<T>` or `Receiver<T>` as stdlib/async.rk declares it, whether or
    /// not the program imported the name. `Channel` is declared beside them,
    /// so naming it pulled them in; `Type::Error` would mean it didn't.
    pub(super) fn channel_end(&self, item: rask_types::LangItem, args: Vec<GenericArg>) -> Type {
        match self.types.lang(item) {
            Some(base) => Type::Generic { base, args },
            None => Type::Error,
        }
    }

    pub(super) fn resolve_concurrency_generic_method(
        &mut self,
        type_name: &str,
        type_args: &[GenericArg],
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let mut arg = |i: usize| match type_args.get(i) {
            Some(GenericArg::Type(t)) => (**t).clone(),
            _ => self.ctx.fresh_var(),
        };
        let inner_type = arg(0);

        // What to hand back on a constructed `Sender<T>`/`Receiver<T>`.
        // Written-out arguments pass through; when there are none this is the
        // fresh variable from just above, so every piece of one channel shares a
        // type instead of each call inventing its own and dropping it (#717).
        let inner_args = if type_args.is_empty() {
            vec![GenericArg::Type(Box::new(inner_type))]
        } else {
            type_args.to_vec()
        };
        // `Channel` is only where a channel's two ends come from, and a program
        // that never imports it still reaches its constructors, so they are
        // answered here from the ends' lang items. Declared as a struct, native
        // lowering stopped seeing the constructor and sent on a null handle.
        match (type_name, method) {
            ("Channel", "buffered") if args.len() == 1 => {
                let capacity = self.method_arg(call_node, 0);
                self.coerce_arg(&Type::U64, &args[0], capacity, span)?;
                let ends = self.channel_ends(&inner_args);
                self.unify(ret, &ends, span)
            }
            ("Channel", "unbuffered") if args.is_empty() => {
                let ends = self.channel_ends(&inner_args);
                self.unify(ret, &ends, span)
            }
            _ => Err(TypeError::NoSuchMethod {
                ty: Type::UnresolvedGeneric { name: type_name.to_string(), args: type_args.to_vec() },
                method: method.to_string(),
                span,
            }),
        }
    }

    /// A method on `Shared<T, S>`: what stdlib/sync.rk declares, with the two
    /// checks a signature can't state.
    ///
    /// This was a table of its own once (#1561). It dropped the failure when
    /// `set` or `replace` got a value of the wrong type, and answered a
    /// `clone` the file didn't declare.
    #[allow(clippy::too_many_arguments)]
    fn resolve_shared_method(
        &mut self,
        inner_type: Type,
        strategy: Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        match method {
            // Blocking access is `with s.read() as v { … }` or `s.read().field`;
            // a closure is the non-blocking `try_read`/`try_write` shape only
            // (conc.sync, "Non-blocking variants"). The closure form of the
            // blocking pair was accepted once, and native compiled it to a read
            // of a slot nobody wrote (#1311).
            "read" | "write" if !args.is_empty() => {
                self.errors.push(TypeError::SharedAccessClosure { method: method.to_string(), span });
                return Ok(true);
            }
            // conc.sync/SH9: `take` is how a value consumed exactly once gets
            // out of its box, and only such a box has it. Whether `T` is one
            // is known once inference settles.
            "take" if args.is_empty() => {
                self.pending_shared_takes.push((inner_type.clone(), call_node, span, self.types.type_params_in_scope()));
            }
            _ => {}
        }
        let self_ty = self.stdlib_ty("Shared", vec![inner_type.clone(), strategy.clone()]);
        let declared = match self.types.stdlib_type("Shared").and_then(|id| self.types.get(id)) {
            Some(TypeDef::Struct { methods, type_params, .. }) => {
                methods.iter().find(|m| m.name == method).map(|m| (m.clone(), type_params.clone()))
            }
            _ => None,
        };
        let Some((sig, params)) = declared else {
            return Err(TypeError::NoSuchMethod { ty: self_ty, method: method.to_string(), span });
        };
        let subst: std::collections::HashMap<&str, Type> =
            params.iter().map(String::as_str).zip([inner_type, strategy]).collect();
        self.apply_method_sig(&self_ty, method, &sig, subst, args.to_vec(), ret, call_node, span)
    }

    /// `Rack<T>` methods: what stdlib/memory.rk declares. A table of its own
    /// used to answer these, and it had drifted: `len` was `u64` where the
    /// file says `usize`, it accepted a `links()` nobody declares, and it
    /// never checked what was passed to `delete` or `contains`.
    pub(super) fn resolve_rack_method(
        &mut self,
        type_args: &[GenericArg],
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let node_type = match type_args.first() {
            Some(GenericArg::Type(t)) => (**t).clone(),
            _ => self.ctx.fresh_var(),
        };
        let self_ty = self.stdlib_ty("Rack", vec![node_type.clone()]);
        self.resolve_declared_stdlib_method("Rack", &self_ty, &[node_type], method, args, ret, call_node, span)
            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty: self_ty, method: method.to_string(), span }))
    }

    /// A method a stdlib generic type declares, checked against its
    /// declaration with the receiver's type arguments bound positionally.
    /// `None` when the type declares no such method.
    #[allow(clippy::too_many_arguments)]
    fn resolve_declared_stdlib_method(
        &mut self,
        type_name: &str,
        self_ty: &Type,
        type_args: &[Type],
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        let (Type::Named(id) | Type::Generic { base: id, .. }) = self.stdlib_ty(type_name, Vec::new()) else {
            return None;
        };
        let (sig, type_params) = match self.types.get(id)? {
            TypeDef::Struct { methods, type_params, .. } | TypeDef::Enum { methods, type_params, .. } => {
                (methods.iter().find(|m| m.name == method)?.clone(), type_params.clone())
            }
            _ => return None,
        };
        let subst: std::collections::HashMap<&str, Type> = type_params
            .iter()
            .zip(type_args.iter())
            .map(|(p, t)| (p.as_str(), t.clone()))
            .collect();
        Some(self.apply_method_sig(self_ty, method, &sig, subst, args.to_vec(), ret, call_node, span))
    }

    /// The stdlib's type `name` at `args`: its declaration, never a program
    /// type of the same name. The method resolvers below are reached for the
    /// stdlib's `Atomic`, and naming it by its spelling found the program's
    /// own `Atomic` instead (#2502). Without the stdlib loaded, the spelling.
    pub(super) fn stdlib_ty(&self, name: &str, args: Vec<Type>) -> Type {
        let args: Vec<GenericArg> = args.into_iter().map(|t| GenericArg::Type(Box::new(t))).collect();
        match self.types.stdlib_type(name) {
            Some(id) if args.is_empty() => Type::Named(id),
            Some(base) => Type::Generic { base, args },
            None if args.is_empty() => Type::UnresolvedNamed(name.to_string()),
            None => Type::UnresolvedGeneric { name: name.to_string(), args },
        }
    }

    /// A method on a `Vec<T>` the checker reaches by name: what `Vec`
    /// declares in stdlib/collections.rk, or, for an adapter or terminal, what
    /// `Sequence` declares — a collection is its own chain head
    /// (type.sequence/SEQ48), so `v.map(f)` is typed as the `map` of `v`'s
    /// sequence.
    ///
    /// This was a table of its own once, with signatures that had drifted
    /// from the declarations: `capacity` said `u64` where the declaration says
    /// `usize?`, `position` said `i64?`, `enumerate` counted in `i64`, and
    /// `filter` never looked at its predicate (#1561).
    pub(super) fn resolve_vec_method(
        &mut self,
        type_args: &[GenericArg],
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let inner_type = if let Some(GenericArg::Type(t)) = type_args.first() {
            *t.clone()
        } else {
            self.ctx.fresh_var()
        };
        let self_ty = self.stdlib_ty("Vec", vec![inner_type.clone()]);
        if let Some(answer) =
            self.resolve_declared_stdlib_method("Vec", &self_ty, &[inner_type.clone()], method, args, ret, call_node, span)
        {
            return answer;
        }
        if rask_stdlib::lookup_method("Sequence", method).is_some() {
            let sequence = self.stdlib_ty("Sequence", vec![inner_type]);
            return self.resolve_method(sequence, method.to_string(), args.to_vec(), ret.clone(), span, None);
        }
        Err(TypeError::NoSuchMethod { ty: self_ty, method: method.to_string(), span })
    }

    /// Check one argument against the type the receiver's type arguments say it
    /// must be, and *report* a mismatch.
    ///
    /// The Map methods used to write `let _ = self.unify(&args[0], &key_type, …)`,
    /// so a wrong key was unified and the failure dropped. On a `Map<TaskId, string>`
    /// that let `m.insert(1, "a")` through — a raw `i32` into a nominal slot, which
    /// T9 exists to forbid — and on a struct key it let anything through (#812).
    fn check_arg_against(&mut self, arg: &Type, expected: &Type, span: Span) {
        if let Err(e) = self.unify(arg, expected, span) {
            self.errors.push(e);
        }
    }

    /// A method on a `Map<K, V>` the checker reaches by name: what `Map`
    /// declares in stdlib/collections.rk. It had a table of its own once
    /// (#1561).
    pub(super) fn resolve_map_method(
        &mut self,
        type_args: &[GenericArg],
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let mut arg = |i: usize| match type_args.get(i) {
            Some(GenericArg::Type(t)) => (**t).clone(),
            _ => self.ctx.fresh_var(),
        };
        let (key, value) = (arg(0), arg(1));
        let self_ty = self.stdlib_ty("Map", vec![key.clone(), value.clone()]);
        self.resolve_declared_stdlib_method("Map", &self_ty, &[key, value], method, args, ret, call_node, span)
            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty: self_ty, method: method.to_string(), span }))
    }

    /// Resolve methods on Rng (both static and instance — no type params).
    /// Try to resolve a method call via the hardcoded builtin handlers
    /// using the type's name. Returns None if the name isn't a known builtin,
    /// meaning the caller should produce its own error.
    fn resolve_builtin_method_by_name(
        &mut self,
        type_name: &str,
        type_args: &[GenericArg],
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        // Strip generic params from name: "Vec<T>" → "Vec"
        let base_name = type_name;
        match base_name {
            "Vec" => {
                Some(self.resolve_vec_method(type_args, method, args, ret, call_node, span))
            }
            "Map" => {
                Some(self.resolve_map_method(type_args, method, args, ret, call_node, span))
            }
            "Random" => Some(self.resolve_rng_method(method, args, ret, call_node, span)),
            "Atomic" => {
                let payload = match type_args.first() {
                    Some(GenericArg::Type(t)) => (**t).clone(),
                    _ => self
                        .atomic_payload(&Type::UnresolvedNamed(type_name.to_string()))
                        .unwrap_or_else(|| self.ctx.fresh_var()),
                };
                Some(self.resolve_atomic_method(payload, method, args, ret, call_node, span))
            }
            "Channel" if !type_args.is_empty() => {
                Some(self.resolve_concurrency_generic_method(type_name, type_args, method, args, ret, call_node, span))
            }
            name if matches!(name, "Instant" | "Duration" | "TcpListener" | "TcpConnection" | "Response" | "Request")
                || rask_stdlib::StubRegistry::load().get_type(name).is_some() => {
                Some(self.resolve_runtime_method(name, method, args, ret, None, span))
            }
            _ => None,
        }
    }

    /// A method on `Random`: what stdlib/random.rk declares (#1561).
    pub(super) fn resolve_rng_method(
        &mut self,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        self.resolve_declared_by_name("Random", method, args, ret, call_node, span)
    }

    /// A method a non-generic stdlib type declares, or "no such method".
    fn resolve_declared_by_name(
        &mut self,
        type_name: &str,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let ty = self.stdlib_ty(type_name, Vec::new());
        self.resolve_declared_stdlib_method(type_name, &ty, &[], method, args, ret, call_node, span)
            .unwrap_or_else(|| {
                Err(TypeError::NoSuchMethod { ty, method: method.to_string(), span })
            })
    }

    /// The payload written in `Atomic<T>`, if this is one.
    ///
    /// mem.atomics/GA1: `Atomic<T>` is the only spelling. The eleven
    /// `AtomicU64`-style names the registry used to carry are gone — the rule
    /// exists so a reader never has to wonder whether a named form and the
    /// generic form differ.
    pub(super) fn atomic_payload(&mut self, ty: &Type) -> Option<Type> {
        let (name, args): (String, &[GenericArg]) = match ty {
            Type::UnresolvedGeneric { name, args } => (name.clone(), args),
            Type::Generic { base, args } => (self.types.type_name(*base), args),
            Type::UnresolvedNamed(name) => (name.clone(), &[]),
            Type::Named(id) => (self.types.type_name(*id), &[]),
            _ => return None,
        };
        if name != "Atomic" {
            return None;
        }
        // `Atomic.new(0)` with no written argument: the value settles it.
        Some(match args.first() {
            Some(GenericArg::Type(t)) => (**t).clone(),
            _ => self.ctx.fresh_var(),
        })
    }

    /// GA2: why this payload can't go in an atomic, or `None` when it can.
    ///
    /// "One machine word" is the whole rule, so what matters is how wide the
    /// payload actually is. That used to be a field count times eight, because
    /// every struct field was a word whatever it was written as — so
    /// `Atomic<Slot>` over `{ index: i32, generation: i32 }` was rejected as two
    /// words, and that struct is the example mem.atomics' own text uses. Fields
    /// hold their declared widths now (#1083), so the rule reads the width.
    /// `ty` with every newtype layer taken off: the type its bytes are.
    fn under_newtypes(&self, ty: &Type) -> Type {
        let ty = self.resolve_named(ty);
        if let Type::Named(id) = ty {
            if let Some(TypeDef::NominalAlias { underlying, .. }) = self.types.get(id) {
                let underlying = underlying.clone();
                return self.under_newtypes(&underlying);
            }
        }
        ty
    }

    /// A newtype has its underlying value's bytes, so it is a payload exactly
    /// when that is.
    fn atomic_payload_problem(&self, ty: &Type) -> Option<String> {
        match self.under_newtypes(ty) {
            // Still open — the value that settles it decides, and rejecting on
            // "don't know" would refuse code the checker later accepts.
            Type::Var(_) | Type::Error | Type::UnresolvedNamed(_) => None,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::Usize
            | Type::F32 | Type::F64 | Type::Bool | Type::Char => None,
            Type::I128 | Type::U128 => Some(
                "a 128-bit payload needs `target.has_atomic128`, which isn't wired up yet (AT7)"
                    .to_string(),
            ),
            Type::Named(id) => match self.types.get(id) {
                Some(TypeDef::Struct { fields, .. }) => {
                    let fields: Vec<Type> = fields.iter().map(|(_, t)| t.clone()).collect();
                    for f in &fields {
                        if let Some(why) = self.atomic_payload_problem(f) {
                            return Some(format!("one of its fields can't either — {why}"));
                        }
                    }
                    let widths: Option<Vec<u32>> = fields
                        .iter()
                        .map(|f| self.under_newtypes(f).scalar_bytes())
                        .collect();
                    let Some(widths) = widths else {
                        return Some(
                            "only a struct of scalars can be a payload (GA2)".to_string(),
                        );
                    };
                    let laid_out = Self::packed_scalar_bytes(&widths);
                    let data: u32 = widths.iter().sum();
                    if laid_out > 8 {
                        return Some(format!(
                            "it is {laid_out} bytes; an atomic is one machine word (GA2)"
                        ));
                    }
                    if laid_out != data {
                        // GA4: compare_exchange compares raw bytes, so two
                        // logically equal values with different padding would
                        // fail CAS for no reason the author can see.
                        return Some(format!(
                            "its fields are {data} bytes in a {laid_out}-byte layout, so it has \
                             padding — and CAS compares raw bytes (GA2, GA4)"
                        ));
                    }
                    None
                }
                _ => Some("only a struct of word-sized data can be a payload (GA2)".to_string()),
            },
            other => Some(format!(
                "`{}` isn't something the hardware can read or write in one instruction (GA2)",
                self.render_type(&other)
            )),
        }
    }

    /// How many bytes a struct of scalars of these widths takes, laid out the
    /// way `rask_mono` lays one out: largest alignment first, each field at its
    /// own alignment, padded to the struct's (type.structs/S1, S3, S4).
    fn packed_scalar_bytes(widths: &[u32]) -> u32 {
        let mut widths = widths.to_vec();
        widths.sort_by(|a, b| b.cmp(a));
        let max_align = widths.first().copied().unwrap_or(1);
        let mut offset = 0u32;
        for w in widths {
            offset = offset.div_ceil(w) * w;
            offset += w;
        }
        offset.div_ceil(max_align) * max_align
    }

    /// GA3: the fetch family exists where the payload can do arithmetic.
    fn is_countable_payload(ty: &Type) -> bool {
        matches!(
            ty,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                | Type::F32 | Type::F64
                | Type::Var(_)
        )
    }

    /// A payload the and/or/xor/nand fetches keep valid: an integer, whose
    /// every bit pattern is a value, or a bool, which the runtime combines
    /// logically.
    fn is_bitwise_payload(ty: &Type) -> bool {
        matches!(
            ty,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
                | Type::Bool
                | Type::Var(_)
        )
    }

    /// Methods on `Atomic<T>`: what stdlib/sync.rk declares, after the two
    /// rules that are about the payload rather than the signature. GA2 says
    /// what may be a payload, and is reported once at the type. GA3 says the
    /// fetches need a payload they can apply to.
    pub(super) fn resolve_atomic_method(
        &mut self,
        val_ty: Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let self_ty = self.stdlib_ty("Atomic", vec![val_ty.clone()]);
        if let Some(reason) = self.atomic_payload_problem(&val_ty) {
            return Err(TypeError::AtomicPayload { ty: val_ty, reason, span });
        }
        // GA3: adding two structs, or two bools, means nothing, and the
        // bitwise fetches on a struct, float or char leave bit patterns that
        // aren't a value of it (`~` of a struct of bools holds 0xFE bytes).
        // Reported as what it is rather than as a mismatched argument: the
        // name is right there in the source and the count is fine, so either
        // of those messages sends the reader looking for the wrong thing.
        let payload = self.ctx.apply(&val_ty);
        let arithmetic = matches!(method, "fetch_add" | "fetch_sub" | "fetch_max" | "fetch_min");
        let bitwise = matches!(method, "fetch_and" | "fetch_or" | "fetch_xor" | "fetch_nand");
        if (arithmetic && !Self::is_countable_payload(&payload)) || (bitwise && !Self::is_bitwise_payload(&payload)) {
            return Err(TypeError::AtomicFetchOnPayload { ty: val_ty, method: method.to_string(), bitwise, span });
        }
        self.resolve_declared_stdlib_method("Atomic", &self_ty, &[val_ty.clone()], method, args, ret, call_node, span)
            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty: self_ty, method: method.to_string(), span }))
    }

    /// Resolve methods on Option<T> (i.e., T?)
    fn resolve_option_method(
        &mut self,
        inner: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        let self_ty = Type::option(inner.clone());
        // The wrapper shapes have no methods (std.api/SD4): what they answer is
        // the operators, which their Equal conformance (`shape_of`) provides.
        let operator = rask_ast::expr::is_operator_method(method);
        let Some((_, want_ret)) = self
            .provided_signature(&self_ty, method)
            .filter(|(params, _)| operator && params.len() == args.len())
        else {
            return Err(Self::wrapper_method_cut(self_ty, method, span));
        };
        // `x == none` desugars to `x.eq(none)`. Equality on a zero-field type
        // is ordinary; `tool.lint/I5` steers it toward `x is none`.
        //
        // The other side is an optional of the same type, or a bare value that
        // is made present first (specs/types/optionals.md, equality). A bare *literal* is
        // meant as the payload, and nothing else constrains it — `let a: i64 =
        // 5` then `a == 5` left the `5` free, so it defaulted to `i32` and the
        // comparison was between an `i64?` and an `i32`. Lowering then had a
        // mismatch it couldn't wrap, and codegen read the scalar as an address
        // (#834).
        if let [operand] = args {
            match self.ctx.apply(operand) {
                // Not known yet: leave it for what settles it.
                Type::Var(id) if !self.ctx.literal_vars.contains_key(&id) => {}
                // A literal: the payload.
                Type::Var(_) => {
                    if self.unify(operand, inner, span).is_err() {
                        return Err(self.incomparable_with_optional(&self_ty, method, operand, span));
                    }
                }
                // `none` has no payload type of its own, so unless it's tied to
                // the receiver here it stays `?` forever: the node came out of
                // the checker still holding a variable, and MIR had to guess a
                // width for it. Comparing two optionals means comparing the
                // same optional, so say so.
                t if t.is_option() => {
                    let _ = self.unify(operand, &self_ty, span);
                }
                // A typed bare value keeps its own type: lowering makes it
                // present, and integers compare across widths
                // (type.operators/ORD4). Anything else has to be the payload's
                // type: `g() == "one"` on an `i32?` type-checked and both
                // backends answered `false` (#1726).
                bare => {
                    let payload = self.resolve_named(&self.ctx.apply(inner));
                    let numeric = Self::integer_is_signed(&payload).is_some()
                        || matches!(payload, Type::F32 | Type::F64);
                    let fits = if matches!(payload, Type::Var(_)) {
                        true
                    } else if numeric {
                        self.reject_incomparable_operand(method, &payload, &bare, span).is_ok()
                    } else {
                        self.unify(operand, inner, span).is_ok()
                    };
                    if !fits {
                        return Err(self.incomparable_with_optional(&self_ty, method, operand, span));
                    }
                }
            }
        }
        self.unify(ret, &want_ret, span)
    }

    fn incomparable_with_optional(&self, optional: &Type, method: &str, operand: &Type, span: Span) -> TypeError {
        TypeError::IncomparableOperands {
            left: optional.clone(),
            right: self.ctx.apply(operand),
            op: Self::operator_spelling(method).to_string(),
            span,
        }
    }

    /// std.api/SD4: neither wrapper has methods — the operators are the whole
    /// API. Name the operator that does this job, so the migration is one
    /// reading rather than a search.
    fn wrapper_method_cut(receiver: Type, method: &str, span: Span) -> TypeError {
        let optional = receiver.is_option();
        let fix = match (method, optional) {
            ("unwrap_or", true) => "write `x ?? <value>` — the right side is lazy by construction",
            ("unwrap_or", false) => "write `r catch _ => <value>`, which says an error is being dropped",
            ("unwrap_or_else", true) => "write `x ?? <expr>`",
            ("unwrap_or_else", false) => "write `r catch e => <expr using e>`",
            ("unwrap", _) | ("expect", _) => "write `x!`, or `x! \"message\"` to say why it can't be absent",
            ("map_err", _) => "write `r catch e => return <wrapped>` — transform and leave in one line",
            ("ok", _) | ("to_option", _) => "write `r catch _ => none` — the discard is acknowledged",
            ("ok_or", _) | ("ok_or_else", _) => "write `x ?? return <error>`",
            ("is_some", _) | ("is_ok", _) => "write `x?`",
            ("is_none", _) => "write `x is none`",
            ("is_err", _) => "write `r is <ErrorType>`",
            ("map", _) | ("and_then", _) | ("filter", _) => {
                "extract first — `try x`, `x ?? <value>` or `r catch e => …` — then work with the value"
            }
            _ if optional => "reach the value with `try`, `??`, `!` or an `if x? as v` bind",
            _ => "reach the value with `try`, `catch`, `!` or a `match`",
        };
        TypeError::WrapperMethodCut {
            method: method.to_string(),
            receiver,
            fix: fix.to_string(),
            span,
        }
    }

    /// Resolve methods on Result<T, E> (i.e., T or E)
    fn resolve_result_method(
        &mut self,
        ok: &Type,
        err: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        let self_ty = Type::Result {
            ok: Box::new(ok.clone()),
            err: Box::new(err.clone()),
        };
        let _ = (args, ret);
        Err(Self::wrapper_method_cut(self_ty, method, span))
    }

    /// The type integer arithmetic between `recv` and `arg` produces, when the
    /// two differ: the one that holds every value of the other, with the
    /// narrower side widened to it (type.primitives/CV1a, the same test an
    /// assignment uses). `u32 + u64` is a `u64`, and `x += y` then has to fit
    /// `x` like any assignment, so `u64 += u32` is fine and `u32 += u64` isn't.
    ///
    /// The result used to be the receiver's type whatever the operand was, so
    /// `u32 + u64` was a `u32`: native truncated it silently and the
    /// interpreter panicked with an overflow.
    ///
    /// When neither type holds the other there's no result to pick, and
    /// widening one side would be choosing a winner silently. That's the
    /// conversion C makes, and it's why `-1 < 1u` is true there. `u32 + i64`
    /// has one (`i64`); `u64 + i64` and `i32 + u32` don't.
    ///
    /// Comparison crosses signedness and width by value (ORD4), so its arm
    /// doesn't call this.
    ///
    /// Fires only when both sides are settled integer primitives. An untyped
    /// literal is a variable at this point, and the unify below is what pins it
    /// to the receiver, so `a + 1` on a `u64` still works.
    fn widened_integer_result(
        &mut self,
        method: &str,
        recv: &Type,
        arg: &Type,
        span: Span,
    ) -> Result<Option<Type>, TypeError> {
        let arg = self.ctx.apply(arg);
        if Self::integer_is_signed(recv).is_none() || Self::integer_is_signed(&arg).is_none() || *recv == arg {
            return Ok(None);
        }
        if Self::is_integer_widening(&arg, recv) {
            return Ok(None);
        }
        if Self::is_integer_widening(recv, &arg) {
            return Ok(Some(arg));
        }
        Err(TypeError::MixedSignednessArithmetic {
            op: Self::operator_spelling(method),
            left: recv.clone(),
            right: arg,
            span,
        })
    }

    /// A shift's operands can't cross signedness either (ORD4), though the
    /// amount's width is its own.
    fn reject_mixed_signedness(
        &mut self,
        method: &str,
        recv: &Type,
        arg: &Type,
        span: Span,
    ) -> Result<(), TypeError> {
        let arg = self.ctx.apply(arg);
        let (Some(recv_signed), Some(arg_signed)) =
            (Self::integer_is_signed(recv), Self::integer_is_signed(&arg))
        else {
            return Ok(());
        };
        if recv_signed == arg_signed {
            return Ok(());
        }
        Err(TypeError::MixedSignednessArithmetic {
            op: Self::operator_spelling(method),
            left: recv.clone(),
            right: arg,
            span,
        })
    }

    /// CV1a: int→float is never implicit, so an integer and a float can't meet
    /// under an arithmetic operator either. `i64 + f64` type-checked and native
    /// answered with an integer — the float operand was dropped, silently, while
    /// the interpreter refused the same program at runtime (#816).
    ///
    /// Both sides have to be settled primitives. An unsuffixed literal is still a
    /// variable here, which is what lets `x + 1` on an `f64` take the slot's type
    /// and become `x + 1.0`.
    fn reject_int_float_mix(
        &mut self,
        method: &str,
        recv: &Type,
        arg: &Type,
        span: Span,
    ) -> Result<(), TypeError> {
        let arg = self.ctx.apply(arg);
        // A float literal can only become a float, so `x + 2.5` on an `i64`
        // is the same mix: native truncated it (`x += 1.5` added 1) and the
        // interpreter added 1.5. An integer literal still fits a float
        // receiver, which is why only this kind is settled here.
        let float_literal = matches!(&arg, Type::Var(id)
            if matches!(self.ctx.literal_vars.get(id), Some(super::inference::LiteralKind::Float)));
        let recv_int = Self::integer_is_signed(recv).is_some();
        let arg_int = Self::integer_is_signed(&arg).is_some();
        let recv_float = matches!(recv, Type::F32 | Type::F64);
        let arg_float = matches!(arg, Type::F32 | Type::F64) || float_literal;
        if (recv_int && arg_float) || (recv_float && arg_int) {
            return Err(TypeError::IntFloatArithmetic {
                op: Self::operator_spelling(method),
                left: recv.clone(),
                right: if float_literal { Type::F64 } else { arg },
                span,
            });
        }
        Ok(())
    }

    /// Reject an operand that isn't the same *kind* of thing as the receiver.
    ///
    /// The comparison arms unify the operand with the receiver and throw the
    /// result away, deliberately — mixed signedness is allowed (ORD4) and would
    /// fail that unification. Discarding it also discarded every real mismatch,
    /// so `some_u8 == 'h'` type-checked and native compared the char as its
    /// underlying scalar: `true`, because 104 is both a byte and `'h'` (#1034).
    /// The interpreter refused the same program at runtime.
    ///
    /// Only concrete primitives are judged. Anything still settling is left to
    /// the rest of inference.
    fn reject_incomparable_operand(
        &mut self,
        method: &str,
        recv: &Type,
        arg: &Type,
        span: Span,
    ) -> Result<(), TypeError> {
        let arg = self.resolve_named(&self.ctx.apply(arg));
        let same_kind = match (&recv, &arg) {
            _ if Self::integer_is_signed(recv).is_some()
                && Self::integer_is_signed(&arg).is_some() => true,
            (Type::F32 | Type::F64, Type::F32 | Type::F64) => true,
            _ => *recv == arg,
        };
        if same_kind {
            return Ok(());
        }
        // A *resolved* operand is judged whether it's a primitive or not.
        // `f64 * Meters` type-checked and natively multiplied the struct's
        // address — `2.0 * Meters { v: 3.0 }` printed 281465035398656 — because
        // the unify that would have caught it was discarded (#978). A struct, an
        // enum and a string are all as wrong here as a `char` is.
        //
        // `Named` is a resolved nominal type: a struct, an enum, an alias that
        // has already been followed. `Generic` is one too, with arguments:
        // whatever they turn out to be, `Vec<f32>` is no number, and `k + v`
        // printed a different garbage number on each backend.
        // Any other `UnresolvedNamed` may still turn into something that
        // fits, so it, and every inference variable, is left to the rest of
        // inference.
        //
        // A `T or E` and a `T?` are resolved too, and they were the ones that
        // survived the first pass: `total + rx.receive()` type-checked and
        // added the *wrapper*, so a channel sum came out as `1422162048`. There
        // is no reading of an operator where the wrapper is the operand —
        // ER16's `try`, `!` or a `match` extracts first — so both are as wrong
        // here as a struct is.
        //
        // A fixed array, a function, `()`, a pointer and a boxed interface
        // value have their shape whatever their parts turn out to be: `k *
        // arr` with `arr: [f32; 2]` reached the numeric method and printed
        // garbage (#2495).
        // A type parameter in scope is settled too: it stands for one type
        // the body knows nothing about, so it never turns into a number.
        // `z - s` with `z: i64` and `s: T` went through, and so did `z == s`
        // (#2681).
        let param = matches!(&arg, Type::UnresolvedNamed(n) if self.types.is_type_param_in_scope(n));
        let arg_is_resolved = param || matches!(
            arg,
            Type::Bool | Type::Char | Type::String | Type::Bytes
            | Type::F32 | Type::F64
            | Type::Named(_) | Type::Generic { .. } | Type::Tuple(_)
            | Type::Result { .. } | Type::Union(_)
            | Type::SimdVector { .. }
            | Type::Array { .. } | Type::Fn { .. } | Type::Unit
            | Type::RawPtr(_) | Type::InterfaceObject { .. }
        ) || Self::integer_is_signed(&arg).is_some();
        if !arg_is_resolved {
            return Ok(());
        }
        Err(TypeError::IncomparableOperands {
            left: recv.clone(),
            right: arg,
            op: Self::operator_spelling(method).to_string(),
            span,
        })
    }

    /// Signedness of an integer primitive, `None` for anything else.
    fn integer_is_signed(ty: &Type) -> Option<bool> {
        match ty {
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize => Some(true),
            Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize => Some(false),
            _ => None,
        }
    }

    /// The operator a desugared method name came from, so the message quotes
    /// what was written rather than `add`.
    pub(super) fn operator_spelling(method: &str) -> &'static str {
        if method == rask_ast::operators::SLICE_METHOD {
            return "[a..b]";
        }
        rask_ast::expr::binary_op_of_method(method).map_or("this operator", rask_ast::expr::BinOp::symbol)
    }

    /// Anything that would put two links in an order (RK11): the comparison
    /// operators and `compare` on a link itself, and the `Vec` methods that
    /// pick or arrange by order when the elements are links.
    ///
    /// The result type is pinned before answering, for the same reason the
    /// integer path does it: leaving `ret` open turns one error into two, the
    /// second being "couldn't work out the type of x" pointing at a binding
    /// that is fine.
    /// What a `Comparable` method answers, or `None` if `method` isn't one:
    /// `bool` for `lt` and its siblings, `Ordering` for `compare`. Read from
    /// the interface, so a name it doesn't require is never mistaken for one.
    fn comparable_answer(&self, method: &str) -> Option<Type> {
        // Its own methods only: `eq` comes from `Equal` and isn't an order.
        let id = self.types.stdlib_interface("Comparable")?;
        let Some(rask_types::TypeDef::Interface { methods, .. }) = self.types.get(id) else { return None };
        let sig = methods.iter().find(|m| m.name == method)?;
        Some(match &sig.ret {
            Type::UnresolvedNamed(n) if n == "Ordering" => self.ordering_type(),
            other => other.clone(),
        })
    }

    /// `<` or `compare` on two vectors, fixed arrays, maps or sets.
    ///
    /// None of them is `Comparable` (`Collection::contract`, type.generics/CO1).
    /// Nothing stopped the call, though — it fell through the `Vec` arms,
    /// type-checked, and then the interpreter failed at run time while native
    /// compared the two handles or failed to link `Vec_compare` (#1491). A
    /// `Map` did the same (#1495). An array borrows `Vec`'s methods and shares
    /// its answer.
    fn reject_collection_ordering(
        &mut self,
        recv: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Option<TypeError> {
        if args.len() != 1 {
            return None;
        }
        let answer = self.comparable_answer(method)?;
        let collection = crate::interfaces::Collection::of(&self.types, recv)?;
        let _ = self.unify(ret, &answer, span);
        let op = if rask_ast::expr::binary_op_of_method(method).is_some() {
            Self::operator_spelling(method)
        } else {
            method
        };
        Some(TypeError::CollectionNotOrderable {
            op: op.to_string(),
            recv: self.types.display_type(&self.ctx.apply(recv)),
            noun: collection.kind.noun().to_string(),
            span,
        })
    }

    fn reject_link_ordering(
        &mut self,
        recv: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Option<TypeError> {
        if self.link_node_type(recv).is_some() && args.len() == 1 {
            if let Some(answer) = self.comparable_answer(method) {
                let _ = self.unify(ret, &answer, span);
                let op = if rask_ast::expr::binary_op_of_method(method).is_some() {
                    Self::operator_spelling(method)
                } else {
                    method
                };
                return Some(TypeError::LinkNotOrderable { op: op.to_string(), recv: "Link<T>".to_string(), span });
            }
        }

        // One level out: a sort of links uses the same address compare, and
        // nothing in `sort()` itself said so — the vec came back in allocation
        // order and looked sorted.
        if args.is_empty() && matches!(method, "sort" | "min" | "max") {
            let elem = self
                .first_type_arg(recv, "Vec")
                .map(|t| self.ctx.apply(&t));
            if elem.is_some_and(|t| self.link_node_type(&t).is_some()) {
                return Some(TypeError::LinkNotOrderable {
                    op: format!("{}()", method),
                    recv: "Vec<Link<T>>".to_string(),
                    span,
                });
            }
        }
        None
    }

    /// Resolve methods on primitive integer types (i8..i128, u8..u128).
    ///
    /// The operators (add, bit_and, compare, …) and `hash` are the widths'
    /// conformances (`primitive_conformances`). Every named method is declared
    /// in stdlib/int.rk and typed from that declaration.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_integer_method(
        &mut self,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        if let Some(answer) = self.resolve_numeric_provided(ty, method, args, ret, span) {
            return answer;
        }
        let width = ty.to_string();
        // UN1: `unchecked_add` and its siblings are declared `unsafe` — no
        // overflow check at all, UB if it actually overflows — so the call has
        // to be written inside `unsafe`. Recorded whether or not it is: `rask
        // unsafe`'s report audits the unsafe surface a file has, and this op
        // belongs on it either way.
        if rask_stdlib::lookup_method(&width, method).is_some_and(|m| m.is_unsafe) {
            self.unsafe_ops.push((span, super::UnsafeCategory::UncheckedArith));
            if !self.in_unsafe {
                self.errors.push(TypeError::UnsafeRequired {
                    operation: format!(".{}() — UB on overflow (type.overflow/UN1)", method),
                    span,
                });
            }
        }
        self.resolve_declared_primitive_method(&width, ty, method, args, ret, call_node, span)
            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty: ty.clone(), method: method.to_string(), span }))
    }

    /// The float operators (`add`, `eq`, `compare`, …): the widths'
    /// conformances, which the compiler provides. Every named float method is
    /// declared in stdlib/float.rk, and the caller tries that declaration first.
    /// Lane-wise operators on a `Lanes<T, N>` (type.simd/A1–A3). The other
    /// operand is the same vector type or a scalar `T`, which fills every
    /// lane; the result is the vector type. An unsettled operand is a literal,
    /// so it is the scalar. A named method is the stdlib's (stdlib/math.rk).
    pub(super) fn resolve_simd_method(
        &mut self,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let Type::SimdVector { elem, lanes } = ty else { unreachable!("dispatched on this variant") };
        let no_such = || TypeError::NoSuchMethod { ty: ty.clone(), method: method.to_string(), span };
        if !rask_ast::expr::is_operator_method(method) {
            return self.resolve_declared_simd_method(ty, elem, lanes, method, args, ret, call_node, span)
                .unwrap_or_else(|| Err(no_such()));
        }
        // A type-parameter element (`Lanes<T, N>` with `T: Numeric`) has the
        // lane-wise operators its bounds give `T` itself; a mask's lanes have
        // only `==` and `!=`.
        let elem_param_has = |name: &str| match self.ctx.apply(elem) {
            Type::UnresolvedNamed(p) => {
                let checker = crate::interfaces::InterfaceChecker::new(&self.types);
                self.current_type_param_bounds.get(&p).is_some_and(|bounds| {
                    bounds.iter().any(|b| checker.interface_methods_written(b).iter().any(|m| m.name == name))
                })
            }
            _ => false,
        };
        let integer = Self::integer_is_signed(elem).is_some();
        let concrete = matches!(**elem, Type::F32 | Type::F64) || integer;
        // type.simd/K2: a mask takes `==`, `!=`, `&` and `|` (and `!`, which
        // isn't a method).
        let mask = matches!(**elem, Type::Bool);
        let mask_op = mask && matches!(method, "eq" | "ne" | "bit_and" | "bit_or");
        // type.simd/BW1, BW2: the bit operators are for integer lanes only.
        let bit_op = matches!(method, "bit_and" | "bit_or" | "bit_xor" | "bit_not" | "shl" | "shr");
        if !mask_op && (bit_op && !integer || !concrete && !elem_param_has(method)) {
            return Err(no_such());
        }
        match (method, args) {
            ("neg", []) if !matches!(Self::integer_is_signed(elem), Some(false)) => self.unify(ret, ty, span),
            ("bit_not", []) => self.unify(ret, ty, span),
            // Two masks meet lane by lane; a lone `bool` isn't broadcast, as
            // `m & true` is `m`.
            ("bit_and" | "bit_or", [arg]) if mask => {
                let progress = self.unify(ty, arg, span)?;
                Ok(self.unify(ret, ty, span)? || progress)
            }
            ("add" | "sub" | "mul" | "div" | "rem" | "bit_and" | "bit_or" | "bit_xor", [arg]) => {
                let progress = self.unify_lane_operand(ty, elem, arg, span)?;
                Ok(self.unify(ret, ty, span)? || progress)
            }
            // BW2: every lane shifts by the same amount, a scalar of the lane
            // type, as `.wrapping_shl(n)` takes.
            ("shl" | "shr", [arg]) => {
                let arg = self.resolve_named(&self.ctx.apply(arg));
                if let Type::SimdVector { .. } = arg {
                    let _ = self.unify(ret, ty, span);
                    return Err(TypeError::Mismatch { expected: (**elem).clone(), found: arg, span, convert: Default::default() });
                }
                let progress = self.unify(elem, &arg, span)?;
                Ok(self.unify(ret, ty, span)? || progress)
            }
            // type.simd/CMP1, CMP2: lane by lane, into a mask.
            ("eq" | "ne" | "lt" | "le" | "gt" | "ge", [arg]) => {
                let progress = self.unify_lane_operand(ty, elem, arg, span)?;
                let mask = Type::SimdVector { elem: Box::new(Type::Bool), lanes: lanes.clone() };
                Ok(self.unify(ret, &mask, span)? || progress)
            }
            _ => Err(no_such()),
        }
    }

    /// The stdlib's declaration of `method` for a `Lanes<elem, lanes>`, with
    /// what its block's header binds. A header can name the lane type:
    /// `.any()` is declared in `extend Lanes<bool, N>`, so an `f32x4`
    /// doesn't have it (type.simd/K2).
    pub(super) fn lanes_method(&self, elem: &Type, lanes: &ArrayLen, method: &str) -> Option<(MethodSig, HashMap<String, Type>)> {
        let count = match lanes {
            ArrayLen::Known(n) => Type::Len(*n),
            ArrayLen::Of(t) => (**t).clone(),
        };
        let receiver = [GenericArg::Type(Box::new(self.ctx.apply(elem))), GenericArg::Type(Box::new(count))];
        self.types.lanes_methods().iter().filter(|m| m.name == method).find_map(|m| {
            bind_header_patterns(&self.types, &m.owner_patterns, &m.header_params, &receiver).map(|b| (m.clone(), b))
        })
    }

    /// A method the stdlib declares in an `extend Lanes<T, N>` block, with
    /// the block's `T` as the lane type and `N` as the lane count, and its
    /// `where` clause checked against them (`sum` needs `T: Numeric`).
    #[allow(clippy::too_many_arguments)]
    fn resolve_declared_simd_method(
        &mut self,
        ty: &Type,
        elem: &Type,
        lanes: &ArrayLen,
        method: &str,
        args: &[Type],
        ret: &Type,
        call_node: Option<NodeId>,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        let (sig, bound) = self.lanes_method(elem, lanes, method)?;
        let pairs: Vec<(String, Type)> = bound.into_iter().collect();
        self.note_bound_obligations(&pairs, sig.owner_bounds.iter().map(|(n, b)| (n, b)), span);
        let subst: HashMap<&str, Type> = pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        // type.simd/A3: a parameter the stdlib marks `@broadcast` (`where`'s
        // `else:`) takes a scalar as well as the vector, and the scalar fills
        // every lane: `.where(b != 0, else: 0)`. An argument not settled yet
        // is the scalar, as an operator's operand is.
        let mut args = args.to_vec();
        for &i in &sig.broadcast {
            let Some(arg) = args.get(i).cloned() else { continue };
            match self.resolve_named(&self.ctx.apply(&arg)) {
                Type::SimdVector { .. } | Type::Error => {}
                _ => {
                    if let Err(e) = self.unify(elem, &arg, span) {
                        return Some(Err(e));
                    }
                    args[i] = ty.clone();
                }
            }
        }
        Some(self.apply_method_sig(ty, method, &sig, subst, args, ret, call_node, span))
    }

    /// The right operand of a lane-wise operator: another vector of the same
    /// type, or a scalar every lane meets (type.simd/A2).
    fn unify_lane_operand(&mut self, ty: &Type, elem: &Type, arg: &Type, span: Span) -> Result<bool, TypeError> {
        let arg = self.resolve_named(&self.ctx.apply(arg));
        match arg {
            Type::SimdVector { .. } => self.unify(ty, &arg, span),
            // A scalar broadcast to every lane has the lane type itself
            // (type.simd/A2).
            _ => self.unify(elem, &arg, span),
        }
    }

    pub(super) fn resolve_float_method(
        &mut self,
        ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        self.resolve_numeric_provided(ty, method, args, ret, span)
            .unwrap_or_else(|| Err(TypeError::NoSuchMethod { ty: ty.clone(), method: method.to_string(), span }))
    }

    /// Resolve methods on raw pointer types (`*T`) once the receiver is known.
    ///
    /// The same table the eager path in check_expr uses, so the two can't
    /// disagree about what a pointer answers to.
    pub(super) fn resolve_raw_ptr_method(
        &mut self,
        inner: &Type,
        ptr_ty: &Type,
        method: &str,
        args: &[Type],
        ret: &Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        use rask_stdlib::PtrSig;

        let no_such = || TypeError::NoSuchMethod {
            ty: ptr_ty.clone(),
            method: method.to_string(),
            span,
        };
        let entry = rask_stdlib::ptr_methods::lookup(method).ok_or_else(no_such)?;

        let wants_arg = matches!(
            entry.sig,
            PtrSig::Init | PtrSig::Replace | PtrSig::Arith | PtrSig::PredicateInt | PtrSig::Comparison | PtrSig::ToInt
        );
        if wants_arg != (args.len() == 1) {
            return Err(no_such());
        }

        // The walk recorded whether this site sat inside `unsafe`. Without the
        // check here a pointer method on a late-resolved receiver skipped the
        // rule entirely — `ptr.read()` outside `unsafe` was accepted.
        if entry.needs_unsafe && !self.ptr_method_sites.get(&span).copied().unwrap_or(true) {
            return Err(TypeError::UnsafeRequired {
                operation: format!("pointer method .{}()", method),
                span,
            });
        }

        match entry.sig {
            PtrSig::Read => self.unify(ret, inner, span),
            PtrSig::Init => {
                let _ = self.unify(&args[0], inner, span);
                self.unify(ret, &Type::Unit, span)
            }
            PtrSig::Replace => {
                let _ = self.unify(&args[0], inner, span);
                self.unify(ret, inner, span)
            }
            // The step count is left open — a `usize` index and an `i32` loop
            // variable are both fine here.
            PtrSig::Arith => self.unify(ret, ptr_ty, span),
            PtrSig::Predicate => self.unify(ret, &Type::Bool, span),
            PtrSig::PredicateInt => self.unify(ret, &Type::Bool, span),
            PtrSig::Comparison => {
                // `null` is typed `*_`, so this ties its pointee to ours.
                let _ = self.unify(&args[0], ptr_ty, span);
                self.unify(ret, &Type::Bool, span)
            }
            PtrSig::ToInt => self.unify(ret, &Type::I64, span),
            // Same answer the eager path gives: the written `<U>` when the call
            // had one, a fresh variable when it didn't (#986). The two paths
            // disagreeing about a pointer method is how #696 got its "no method
            // `offset` found for type `*u8`".
            PtrSig::Cast => {
                let target = match self.ptr_cast_targets.get(&span).cloned() {
                    Some(t) => t,
                    None => self.ctx.fresh_var(),
                };
                self.unify(ret, &Type::RawPtr(Box::new(target)), span)
            }
        }
    }

    /// Reports `unsettled_instance` if it applies, remembering the open
    /// variables so a binding reported for them takes its place. Whether it
    /// reported.
    pub(super) fn report_unsettled_instance(&mut self, ty: &Type, names: &[String], used_as: String, span: Span) -> bool {
        let Some(err) = self.unsettled_instance(ty, names, used_as, span) else { return false };
        self.errors.push(err);
        self.unsettled_instance_vars.push((span, open_vars(&self.ctx.apply(ty))));
        true
    }

    /// The error for a value whose open type argument still decides which
    /// block supplies one of `names`: `Opt.Nothing.greet()` with `extend
    /// Opt<string> { greet }`. Asked once inference is over, so an open
    /// argument now is an error rather than a pick (#2568). `None` when
    /// what's known decides it. `used_as` starts the sentence: "`greet` has
    /// a body".
    pub(super) fn unsettled_instance(&self, ty: &Type, names: &[String], used_as: String, span: Span) -> Option<TypeError> {
        let ty = self.resolve_named(&self.ctx.apply(ty));
        let Type::Generic { base, args } = &ty else { return None };
        if !ty.has_unsolved_var() || ty.contains(&|t| matches!(t, Type::Error)) {
            return None;
        }
        let (methods, type_params) = match self.types.get(*base) {
            Some(TypeDef::Struct { methods, type_params, .. })
            | Some(TypeDef::Enum { methods, type_params, .. })
            | Some(TypeDef::NominalAlias { methods, type_params, .. }) => (methods, type_params),
            _ => return None,
        };
        let base_name = self.types.type_name(*base).trim().to_string();
        let mut headers: Vec<(String, bool)> = Vec::new();
        for name in names {
            let filed = self.types.filed_methods.get(&(*base, name.clone()));
            let fits: Vec<(&MethodSig, Fit)> = methods
                .iter()
                .filter(|m| m.name == *name || filed.is_some_and(|f| f.contains(&m.name)))
                .map(|m| (m, self.header_fit(m, *base, args)))
                .filter(|(_, fit)| *fit != Fit::No)
                .collect();
            if !fits.iter().any(|(_, fit)| *fit == Fit::Open) {
                continue;
            }
            for (m, _) in fits {
                let (pats, concrete) = if m.owner_patterns.is_empty() {
                    (type_params.clone(), type_params.is_empty())
                } else {
                    let is_param = |n: &str| m.header_params.iter().any(|p| p == n) || type_params.iter().any(|p| p == n);
                    let concrete = !m.owner_patterns.iter().any(|p| p.mentions(&is_param));
                    (m.owner_patterns.iter().map(|p| p.to_string()).collect(), concrete)
                };
                headers.push((format!("{base_name}<{}>", pats.join(", ")), concrete));
            }
        }
        if headers.is_empty() {
            return None;
        }
        headers.sort();
        headers.dedup();
        Some(TypeError::UnsettledInstance {
            ty: base_name,
            used_as,
            example: headers.iter().find(|(_, concrete)| *concrete).map(|(h, _)| h.clone()),
            headers: headers.into_iter().map(|(h, _)| h).collect(),
            span,
        })
    }

    /// Does the block's header say more than "any argument" anywhere: a
    /// tuple, a generic, or a concrete type in place of a parameter?
    pub(super) fn header_has_shape(sig: &MethodSig) -> bool {
        sig.owner_patterns.iter().any(|p| crate::TypeTable::narrows(sig, p))
    }

    /// Does this receiver's type arguments fit the header of the block that
    /// declared `sig`? A concrete leaf has to be the argument; a parameter
    /// binds anything.
    fn header_fit(&self, sig: &MethodSig, base: crate::TypeId, args: &[GenericArg]) -> Fit {
        let applied: Vec<GenericArg> = args
            .iter()
            .map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(Box::new(self.resolve_named(&self.ctx.apply(t)))),
            })
            .collect();
        self.types.header_fit(sig, base, &applied)
    }
}

/// What GT7's pick between a type's conformances to one generic interface
/// came to.
pub(super) enum ConformancePick {
    /// The method isn't a conformance method filed under its arguments.
    NotFiled,
    /// The arguments pick this one.
    Found(MethodSig),
    /// An argument hasn't settled enough to say; the conformances still in
    /// the running.
    Wait(Vec<String>),
    /// Every argument is known and more than one conformance takes them.
    Ambiguous(Vec<String>),
    /// No conformance takes these arguments; the candidates' signatures.
    NoneFits(Vec<String>),
}

impl TypeChecker {
    /// The methods of `id` a call to `method` can land on: those of that
    /// name, and those filed under it by a conformance (`eq` for two
    /// `Equal` blocks, filed as two names). Copied so the caller can go on
    /// to change the checker; copying every method of the type per call was
    /// a tenth of `rask check` on a three-line file (#2828).
    fn methods_answering(&self, id: crate::TypeId, methods: &[MethodSig], method: &str) -> Vec<MethodSig> {
        let key = (id, method.to_string());
        let by_conformance = self.types.conformance_methods.get(&key).into_iter().flatten().filter_map(|e| e.filed.as_deref());
        let by_filing = self.types.filed_methods.get(&key).into_iter().flatten().map(String::as_str);
        let filed: Vec<&str> = by_conformance.chain(by_filing).collect();
        methods
            .iter()
            .filter(|m| m.name == method || filed.contains(&m.name.as_str()))
            .cloned()
            .collect()
    }

    /// type.generics/GT7: a type conforming to one generic interface more
    /// than once has one filed method per conformance (`render$0`,
    /// `render$1`), and the call's argument types pick one, the way an
    /// operator's right operand picks its pair (OR1). An argument fits the
    /// way it would be passed: an integer literal into a float, a value into
    /// its optional. An unsuffixed literal takes a primitive parameter before
    /// a type built from literals. `subst` binds the receiver's own type
    /// parameters.
    pub(super) fn pick_conformance_method(
        &self,
        type_id: crate::TypeId,
        methods: &[MethodSig],
        method: &str,
        args: &[Type],
        subst: &HashMap<&str, Type>,
    ) -> ConformancePick {
        let Some(entries) = self.types.conformance_methods.get(&(type_id, method.to_string())) else {
            return ConformancePick::NotFiled;
        };
        let candidates: Vec<&MethodSig> = entries
            .iter()
            .filter_map(|e| e.filed.as_ref())
            .filter_map(|f| methods.iter().find(|m| &m.name == f))
            .collect();
        if candidates.is_empty() {
            return ConformancePick::NotFiled;
        }
        for tier in [LiteralTier::OwnKind, LiteralTier::Float, LiteralTier::Built] {
            let mut fits = Vec::new();
            let mut unsure = false;
            for sig in candidates.iter().filter(|s| s.params.len() == args.len()) {
                let verdict = all_fit(sig.params.iter().zip(args).map(|((p, _), a)| {
                    self.arg_fits(&Self::substitute_type_params(p, subst), a, &own_params(sig), tier)
                }));
                match verdict {
                    Some(false) => continue,
                    None => unsure = true,
                    Some(true) => {}
                }
                fits.push(*sig);
            }
            let named = |fits: &[&MethodSig]| fits.iter().map(|s| self.render_signature(method, s)).collect();
            // A tie between primitives an unsuffixed literal could be breaks
            // toward the type the literal would have on its own (L1, L4, L6):
            // `m.scale(2)` against `Scale<i32>` and `Scale<i64>` is the `i32`.
            if fits.len() > 1 && !unsure {
                let defaulted: Vec<&MethodSig> = fits
                    .iter()
                    .copied()
                    .filter(|sig| {
                        sig.params.iter().zip(args).all(|((p, _), a)| match self.ctx.apply(a) {
                            Type::Var(id) => match self.ctx.literal_vars.get(&id) {
                                // An integer that reached the floats is a
                                // float the way `1` fills an `f64` slot.
                                Some(_) if tier == LiteralTier::Float => self.resolve_named(p) == Type::F64,
                                Some(kind) => self.resolve_named(p) == self.ctx.literal_default(id, *kind),
                                None => true,
                            },
                            _ => true,
                        })
                    })
                    .collect();
                if let [only] = defaulted.as_slice() {
                    return ConformancePick::Found((*only).clone());
                }
            }
            match (fits.as_slice(), unsure) {
                ([only], false) => return ConformancePick::Found((*only).clone()),
                ([], _) => continue,
                (_, true) => return ConformancePick::Wait(named(&fits)),
                (_, false) => return ConformancePick::Ambiguous(named(&fits)),
            }
        }
        ConformancePick::NoneFits(candidates.iter().map(|s| self.render_signature(method, s)).collect())
    }

    /// Could `arg` be passed where `param` is? `None` while that depends on
    /// a variable still open. `tier` is how far an unsuffixed literal may
    /// reach; `own` is the signature's own type parameters.
    fn arg_fits(&self, param: &Type, arg: &Type, own: &[String], tier: LiteralTier) -> Option<bool> {
        let param = self.resolve_named(param);
        let arg = self.resolve_named(&self.ctx.apply(arg));
        if let Some(inner) = param.as_option() {
            if arg.as_option().is_none() && !matches!(arg, Type::None) {
                return self.arg_fits(inner, &arg, own, tier);
            }
        }
        if matches!(param, Type::Var(_)) {
            return None;
        }
        if let Type::Var(id) = arg {
            let Some(kind) = self.ctx.literal_vars.get(&id).copied() else { return None };
            let float = matches!(param, Type::F32 | Type::F64);
            let int = matches!(
                param,
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            );
            let integer = kind == super::inference::LiteralKind::Integer;
            // An integer has to fit: `300` isn't a `u8`.
            let holds = || match (self.ctx.literal_int_values.get(&id), super::check_expr::int_range(&param, self.types.target())) {
                (Some(&v), Some((lo, hi))) => v >= lo && (v < 0 || (v as u128) <= hi),
                _ => true,
            };
            return Some(match tier {
                LiteralTier::OwnKind => if integer { int && holds() } else { float },
                LiteralTier::Float => integer && float,
                LiteralTier::Built => self.literal_builder(kind, &param).is_some(),
            });
        }
        self.shape_fits(&param, &arg, own)
    }

    /// Could two conformance signatures' parameters be one type for some
    /// choice of the receiver's type parameters? Unlike `shape_fits`, a
    /// parameter named on both sides is the same unknown, bound once, and
    /// can't contain itself: `T` and `Vec<T>` never meet. `params` are the
    /// names declared as parameters, asked before a name is looked up as a
    /// type: a parameter called `Duration` is still a parameter.
    pub(super) fn could_coincide(&self, a: &Type, b: &Type, params: &[String], bound: &mut HashMap<String, Type>) -> bool {
        let param = |t: &Type| match t {
            Type::UnresolvedNamed(n) if params.contains(n) => Some(n.clone()),
            _ => None,
        };
        if let Some(n) = param(a) {
            return self.bind_param(n, b, params, bound);
        }
        if let Some(n) = param(b) {
            return self.bind_param(n, a, params, bound);
        }
        let a = self.resolve_named(a);
        let b = self.resolve_named(b);
        let generic_args = |x: &[GenericArg], y: &[GenericArg], bound: &mut HashMap<String, Type>| {
            x.len() == y.len()
                && x.iter().zip(y).all(|(x, y)| match (x, y) {
                    (GenericArg::Type(x), GenericArg::Type(y)) => self.could_coincide(x, y, params, bound),
                    (x, y) => x == y,
                })
        };
        match (&a, &b) {
            (Type::Generic { base: b1, args: x }, Type::Generic { base: b2, args: y }) => b1 == b2 && generic_args(x, y, bound),
            (Type::Heap(x), Type::Heap(y)) => self.could_coincide(x, y, params, bound),
            (Type::UnresolvedGeneric { name: n1, args: x }, Type::UnresolvedGeneric { name: n2, args: y }) => {
                n1 == n2 && generic_args(x, y, bound)
            }
            (Type::Tuple(x), Type::Tuple(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(x, y)| self.could_coincide(x, y, params, bound))
            }
            (Type::Result { ok: o1, err: e1 }, Type::Result { ok: o2, err: e2 }) => {
                self.could_coincide(o1, o2, params, bound) && self.could_coincide(e1, e2, params, bound)
            }
            (Type::Array { elem: e1, len: l1 }, Type::Array { elem: e2, len: l2 }) => l1 == l2 && self.could_coincide(e1, e2, params, bound),
            (Type::Fn { params: p1, ret: r1 }, Type::Fn { params: p2, ret: r2 }) => {
                p1.len() == p2.len()
                    && p1.iter().zip(p2).all(|(x, y)| x.mode == y.mode && self.could_coincide(&x.ty, &y.ty, params, bound))
                    && self.could_coincide(r1, r2, params, bound)
            }
            _ => a == b,
        }
    }

    /// Whether `ty`, with the parameters bound so far filled in, contains
    /// `name`. `T` against `Vec<U>` while `U` is bound to `Vec<T>` does.
    fn reaches_param(ty: &Type, name: &str, bound: &HashMap<String, Type>) -> bool {
        ty.contains(&|t| match t {
            Type::UnresolvedNamed(n) if n == name => true,
            Type::UnresolvedNamed(n) => bound.get(n).is_some_and(|b| Self::reaches_param(b, name, bound)),
            _ => false,
        })
    }

    fn bind_param(&self, name: String, other: &Type, params: &[String], bound: &mut HashMap<String, Type>) -> bool {
        if matches!(other, Type::UnresolvedNamed(n) if *n == name) {
            return true;
        }
        if let Some(prev) = bound.get(&name).cloned() {
            return self.could_coincide(&prev, other, params, bound);
        }
        if Self::reaches_param(other, &name, bound) {
            return false;
        }
        bound.insert(name, other.clone());
        true
    }

    /// Structural match, an open variable or an unbound type parameter on
    /// either side matching anything. A parameter is one the signature
    /// declares (`own`) or one in scope, asked before the name is looked up
    /// as a type.
    pub(super) fn shape_fits(&self, p: &Type, a: &Type, own: &[String]) -> Option<bool> {
        let (p, a) = (self.ctx.apply(p), self.ctx.apply(a));
        let is_param = |t: &Type| {
            matches!(t, Type::UnresolvedNamed(n) if own.contains(n) || self.types.is_type_param_in_scope(n))
        };
        if is_param(&p) || is_param(&a) {
            return None;
        }
        let p = self.resolve_named(&p);
        let a = self.resolve_named(&a);
        let generic_args = |x: &[GenericArg], y: &[GenericArg]| -> Option<bool> {
            if x.len() != y.len() {
                return Some(false);
            }
            all_fit(x.iter().zip(y).map(|(x, y)| match (x, y) {
                (GenericArg::Type(x), GenericArg::Type(y)) => self.shape_fits(x, y, own),
                (x, y) => Some(x == y),
            }))
        };
        match (&p, &a) {
            (Type::Var(_), _) | (_, Type::Var(_)) => None,
            (Type::Generic { base: b1, args: x }, Type::Generic { base: b2, args: y }) => {
                if b1 != b2 { Some(false) } else { generic_args(x, y) }
            }
            (Type::Heap(x), Type::Heap(y)) => self.shape_fits(x, y, own),
            (Type::UnresolvedGeneric { name: n1, args: x }, Type::UnresolvedGeneric { name: n2, args: y }) => {
                if n1 != n2 { Some(false) } else { generic_args(x, y) }
            }
            (Type::Tuple(x), Type::Tuple(y)) => {
                if x.len() != y.len() { Some(false) } else { all_fit(x.iter().zip(y).map(|(x, y)| self.shape_fits(x, y, own))) }
            }
            (Type::Result { ok: o1, err: e1 }, Type::Result { ok: o2, err: e2 }) => {
                all_fit([self.shape_fits(o1, o2, own), self.shape_fits(e1, e2, own)].into_iter())
            }
            (Type::Array { elem: e1, len: l1 }, Type::Array { elem: e2, len: l2 }) => {
                if l1 != l2 { Some(false) } else { self.shape_fits(e1, e2, own) }
            }
            _ if p.has_unsolved_var() || a.has_unsolved_var() => None,
            _ => Some(p == a),
        }
    }

    /// An argument's type for a message. An unsuffixed literal has none yet,
    /// so it's named by its kind.
    fn render_argument(&self, arg: &Type) -> String {
        let arg = self.ctx.apply(arg);
        match &arg {
            Type::Var(id) => match self.ctx.literal_vars.get(id) {
                Some(super::inference::LiteralKind::Integer) => "an integer literal".to_string(),
                Some(super::inference::LiteralKind::Float) => "a float literal".to_string(),
                None => self.render_type(&arg),
            },
            _ => self.render_type(&arg),
        }
    }

    /// `render(self, f: Html) -> string`, for naming a candidate.
    fn render_signature(&self, method: &str, sig: &MethodSig) -> String {
        let params: Vec<String> = sig.params.iter().map(|(t, _)| self.render_type(t)).collect();
        format!("{}({}) -> {}", method, params.join(", "), self.render_type(&sig.ret))
    }

    /// A call reaches a filed method: the backends see that name
    /// (`FiledMethods`), and dispatch keys on it (CALL6).
    pub(super) fn record_filed_call(&mut self, call_node: Option<NodeId>, filed: &str) {
        let Some(node) = call_node else { return };
        self.filed_methods.calls.insert(node, filed.to_string());
        if let Some(Callee::Method { method: called, .. }) = self.call_targets.get_mut(&node) {
            *called = filed.to_string();
        }
    }

    pub(super) fn no_conformance_takes(
        &self,
        ty: &Type,
        method: &str,
        args: &[Type],
        candidates: Vec<String>,
        span: Span,
    ) -> TypeError {
        TypeError::NoConformanceTakes {
            ty: self.render_type(ty),
            method: method.to_string(),
            args: args.iter().map(|a| self.render_argument(a)).collect(),
            candidates,
            span,
        }
    }
}

/// How far an unsuffixed literal argument reaches when GT7 picks a
/// conformance, tried in order: a primitive of its own kind, then (for an
/// integer) a float, then a type built from literals (L9).
#[derive(Clone, Copy, PartialEq)]
enum LiteralTier {
    OwnKind,
    Float,
    Built,
}

/// Every verdict true is true, any false is false, otherwise not yet known.
fn all_fit(verdicts: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut known = true;
    for v in verdicts {
        match v {
            Some(false) => return Some(false),
            None => known = false,
            Some(true) => {}
        }
    }
    known.then_some(true)
}

/// Does `ty` name the type parameter `name` anywhere inside it?
pub(super) fn mentions_param(ty: &Type, name: &str) -> bool {
    ty.contains(&|t| matches!(t, Type::UnresolvedNamed(n) if n == name))
}

/// The type parameters a method signature declares for itself.
fn own_params(sig: &MethodSig) -> Vec<String> {
    sig.type_params.iter().map(|(n, _)| n.clone()).collect()
}

/// The inference variables left in `ty`.
pub(super) fn open_vars(ty: &Type) -> Vec<TypeVarId> {
    let found = std::cell::RefCell::new(Vec::new());
    ty.contains(&|t| {
        if let Type::Var(v) = t {
            found.borrow_mut().push(*v);
        }
        false
    });
    found.into_inner()
}

/// The type parameters and their bounds in scope at one point of a generic
/// body.
#[derive(Debug)]
pub(super) struct GenericScope {
    params: Vec<super::type_table::ScopedTypeParam>,
    bounds: HashMap<String, Vec<rask_ast::ty::TypeExpr>>,
}
