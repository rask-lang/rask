// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Function-level checking, return analysis, and @no_alloc enforcement.

use rask_ast::decl::FnDecl;
use rask_ast::expr::{Expr, ExprKind, Pattern, PatternKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::Span;

use super::declarations::for_each_unresolved_name;
use super::errors::TypeError;
use rask_ast::ty::TypeExpr;
use super::TypeChecker;
use super::parse_type::resolve_type_expr;

use rask_types::{GenericArg, Type};

impl TypeChecker {
    /// The process entry point, as the resolver picked it. A method named
    /// `main` is an ordinary method, and so is a dependency's `main`: both
    /// have callers.
    pub(super) fn is_entry_point(&self, f: &FnDecl) -> bool {
        self.resolved.entry == Some(f.id)
    }

    /// The enclosing type's `comptime` parameters, by the names the method
    /// sees: the declaration's own inside the type body, the header's in an
    /// `extend Buf<M>` block.
    fn self_type_lengths(&self) -> Vec<String> {
        let Some(Type::Generic { base, args }) = &self.current_self_type else { return Vec::new() };
        args.iter()
            .enumerate()
            .filter(|(i, _)| self.types.arg_is_length(*base, *i))
            .filter_map(|(_, GenericArg::Type(ty))| match ty.as_ref() {
                Type::UnresolvedNamed(name) => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Is `name` a `comptime` length of the body being checked?
    pub(super) fn is_length_param(&self, name: &str) -> bool {
        self.current_comptime_params.as_ref().is_some_and(|l| l.iter().any(|n| n == name))
    }

    /// struct.targets: what an entry point may look like. No parameters, and
    /// nothing back or `void or E`. Anything else has no caller to supply it:
    /// `func main(x: i64)` ran with garbage in `x` natively and failed on the
    /// interpreter. The command line is `os.args()`.
    fn check_entry_signature(&mut self, f: &FnDecl) {
        if f.params.iter().any(|p| p.name != "self") {
            self.errors.push(TypeError::EntrySignature {
                name: f.name.clone(),
                problem: "takes parameters nothing supplies",
                span: f.span,
            });
        }
        let ret_ok = match &f.ret_ty {
            None | Some(TypeExpr::Unit) => true,
            Some(TypeExpr::Result { ok, .. }) => matches!(**ok, TypeExpr::Unit),
            Some(_) => false,
        };
        if !ret_ok {
            self.errors.push(TypeError::EntrySignature {
                name: f.name.clone(),
                problem: "returns a value nothing receives",
                span: f.span,
            });
        }
    }

    /// PM6c: a written type that is Copy at every instantiation.
    ///
    /// Only the spelling is asked, and only for the types whose Copy-ness is
    /// not a layout question: the primitives and `string`. A struct's is —
    /// sixteen bytes and all-Copy fields, both of which move when a field is
    /// added — so `take p: Point` stays legal and says something true the day
    /// `Point` grows. A type parameter is not asked either: `take item: T` is
    /// the declaration `Vec.push` is written from, and its instantiation at
    /// `T = i64` is not a written `take`.
    fn always_copy_spelling(written: &Option<TypeExpr>) -> Option<String> {
        let t = written.as_ref()?.bare_name()?;
        let copy = matches!(
            t,
            "i8" | "i16" | "i32" | "i64" | "isize"
                | "u8" | "u16" | "u32" | "u64" | "usize"
                | "f32" | "f64"
                | "bool" | "char" | "string" | "bytes"
        );
        return copy.then(|| t.to_string());
    }

    /// Check a function with its own type parameters in scope, on top of its
    /// owner's.
    ///
    /// A declared parameter has to win over a type of the same name for as long
    /// as this signature and body are being checked — `func first<Output>(xs:
    /// Vec<Output>)` meant the stdlib's `os.Output` otherwise, and every use of
    /// the parameter mismatched against a type nobody wrote (#915). Wrapping
    /// rather than pushing inline because the scope has to come back off on
    /// every path out.
    pub(super) fn check_fn(&mut self, f: &FnDecl) {
        // The type parameters of the type a method is for, already in scope.
        let owner = self.types.type_params_in_scope();
        // A stdlib interface's default copied into a program type is the
        // stdlib's code, written against the stdlib's names (#1624).
        self.with_fn_type_params(f, |this| this.in_code_at(f.span, |this| this.check_fn_scoped(f, &owner)));
    }

    /// Run `body` with `f`'s own type parameters in scope, the ones its
    /// `<…>` declares and the single letters its signature implies, on top
    /// of whatever encloses it.
    pub(super) fn with_fn_type_params<R>(&mut self, f: &FnDecl, body: impl FnOnce(&mut Self) -> R) -> R {
        let declared: Vec<String> = f.type_params.iter().map(|tp| tp.name.clone()).collect();
        // A letter an enclosing scope already names is that scope's: `x: T`
        // in a method of `Holder<T>`, or a copy checked at its receiver's
        // types, where `T` is bound to `string`. Implied afresh, it hid that
        // meaning, so `return x` handed the caller a bare `T` and `v: T`
        // stayed `T` while `self.items` was `Vec<i64>` (#3024, #2970).
        let implied: Vec<String> = rask_ast::type_params::signature_type_param_names(f)
            .into_iter()
            .filter(|n| !declared.contains(n) && !self.types.names_type_param(n))
            .collect();
        let outer = self.types.push_type_params(declared);
        let _ = self.types.push_implied_type_params(implied);
        let out = body(self);
        self.types.pop_type_params(outer);
        out
    }

    fn check_fn_scoped(&mut self, f: &FnDecl, owner: &[String]) {
        let written = f.params.iter().filter_map(|p| p.ty.as_ref()).chain(f.ret_ty.as_ref());
        self.check_param_kinds(&f.type_params, written, f.span);
        // CI2: an opaque C struct only behind a pointer. Resolved quietly:
        // a name that resolves to nothing is reported below.
        let signature = f.params.iter().filter_map(|p| Some((p.ty.as_ref()?, p.name_span))).chain(f.ret_ty.as_ref().map(|t| (t, f.span)));
        let signature: Vec<_> = signature.filter_map(|(t, sp)| Some((resolve_type_expr(t, &self.types).ok()?, sp))).collect();
        // A function the compiler wrote (`derived#eq#0` for a tuple field)
        // has no source span; the field it was written for is reported.
        for (ty, span) in signature.into_iter().filter(|_| f.span.start != f.span.end) {
            self.refuse_opaque_by_value(&ty, span);
        }
        // GC5: public functions must have full type annotations
        let unannotated_params: Vec<String> = f.params.iter()
            .filter(|p| p.name != "self" && p.ty.is_none())
            .map(|p| p.name.clone())
            .collect();
        let missing_return = f.ret_ty.is_none()
            && f.is_pub
            && self.has_explicit_return(&f.body);
        if f.is_pub && (!unannotated_params.is_empty() || missing_return) {
            self.errors.push(TypeError::PublicMissingAnnotation {
                function_name: f.name.clone(),
                params: unannotated_params.clone(),
                missing_return,
                span: f.span,
            });
        }

        // ER21: public functions must not use `or _` (inferred error types)
        let inferred_error_ok = match &f.ret_ty {
            Some(TypeExpr::Result { ok, err }) if err.is_name("_") => Some(ok.as_ref()),
            _ => None,
        };
        let has_inferred_error = inferred_error_ok.is_some();
        if f.is_pub && has_inferred_error {
            self.errors.push(TypeError::PublicInferredError {
                function_name: f.name.clone(),
                span: f.span,
            });
        }

        // GC1/GC2: Reuse pre-registered type vars for inferred params/return
        let inferred = self.inferred_fn_types.get(&f.id).cloned();

        let mut refused_shape = None;
        let ret_ty = if let Some(ok) = inferred_error_ok {
            // Resolved here either way: the pre-registration doesn't report.
            let ok_ty = self.resolve_written(ok, f.span).unwrap_or(Type::Error);
            // `or _` — reuse the pre-registered Result with fresh error var
            if let Some((_, ref ret_var)) = inferred {
                ret_var.clone()
            } else {
                // Fallback: the written ok type with a fresh error var
                Type::Result {
                    ok: Box::new(ok_ty),
                    err: Box::new(self.ctx.fresh_var()),
                }
            }
        } else if let Some(t) = &f.ret_ty {
            match self.resolve_written_shape(t, f.span) {
                Ok(ty) => ty,
                Err(shape) => {
                    refused_shape = shape;
                    Type::Error
                }
            }
        } else if self.is_entry_point(f) {
            // An entry point returns nothing or `void or E` (struct.targets);
            // with nothing written it's the first, not whatever the body
            // returns.
            Type::Unit
        } else if let Some((_, ref ret_var)) = inferred {
            ret_var.clone()
        } else {
            Type::Unit
        };
        if self.is_entry_point(f) {
            self.check_entry_signature(f);
        }
        // GC2: with no `->`, the body says what the function returns. A call
        // checked before the body may already have shaped the return: a copy
        // checked per call always is, after its call (`only_err(k) catch`
        // makes it `_ or _`, `first(v) ?? d` makes it `string or _`). Read
        // as the body's own, that shape said the success side was settled:
        // falling off the end didn't make it `void`, and a `return none`
        // was refused as a `try` into a `T or E` (#3098, #3099). The body
        // gets a return of its own, and meets the call's once it settles.
        // Not a shape the body itself already fixed: a body that propagates
        // was shaped `_ or _` up front from its own `try` (#2886), and a
        // recursive `try f(..)` must keep meeting that same return; a return
        // with nothing open left (`void` from an interface it implements)
        // has nothing for the body to settle.
        let mut ret_ty = ret_ty;
        let call_shaped_return = (f.ret_ty.is_none()
            && inferred.is_some()
            && !self.is_entry_point(f)
            && !Self::body_propagates(&f.body)
            && {
                let now = self.ctx.apply(&ret_ty);
                matches!(now, Type::Result { .. }) && now.has_unsolved_var()
            })
        .then(|| std::mem::replace(&mut ret_ty, self.ctx.fresh_var()));
        // #314: record interface bounds so the body can call interface methods on a
        // bounded type param (`func f(g: T) where T: Greeter { g.greet() }`).
        // `where` bounds already folded into `type_params` by the parser.
        let saved_type_param_bounds = std::mem::take(&mut self.current_type_param_bounds);
        // Seed from the enclosing `extend Foo<T> where T: Interface { }` block's
        // own bounds, if any — a bound declared there covers every method in
        // the block, not just one with its own `where` clause (#838).
        self.current_type_param_bounds = self.current_impl_type_param_bounds.clone();
        // A method also sees its type's lengths: `self.v[N - 1]` inside
        // `Buf<comptime N: usize>` reads the `N` that instance was built with.
        let mut comptime_params = self.self_type_lengths();
        comptime_params.extend(f.type_params.iter().filter(|tp| tp.is_comptime).map(|tp| tp.name.clone()));
        let saved_comptime_params = self.current_comptime_params.replace(comptime_params);
        for tp in &f.type_params {
            if !tp.bounds.is_empty() {
                self.current_type_param_bounds
                    .entry(tp.name.clone())
                    .or_default()
                    .extend(tp.bound_types());
            }
        }

        // ER3/ER4: validate every `T or E` that appears in the return type.
        // Not for the adapter desugar writes beside a `decode`: it answers
        // `Self or string` on purpose, the one fixed shape both runtimes read
        // a rejection's message out of (std.encoding/E12b).
        if f.name != rask_ast::decl::field_attrs::DECODE_ADAPTER {
            self.validate_result_types_in(&ret_ty, f.span);
        }
        self.current_return_type = Some(ret_ty);
        self.refused_return_shape = refused_shape;
        // `@allow(name)` on the function suppresses that warning inside it.
        let old_allowed = std::mem::replace(
            &mut self.allowed_warnings,
            super::declarations::allowed_from(&f.attrs),
        );

        // ER20 and GC7: with the return open, errors are collected and
        // returns held back until the body is checked.
        let resolved_for_accum = self.ctx.apply(self.current_return_type.as_ref().unwrap());
        let (open_return, success_pinned) = self.open_return(&resolved_for_accum);

        // UF1: unsafe func body is implicitly unsafe
        let was_unsafe = self.in_unsafe;
        if f.is_unsafe {
            self.in_unsafe = true;
        }

        // GC9: Infer self mode for private methods with unmodified self
        // Giving `self` away makes it `take self`, which
        // `infer_self_mode_from_places` decided and recorded with the
        // signatures; else writing through it makes it `mutate self`.
        let self_param = f.params.iter().find(|p| p.name == "self");
        let inferring = self_param.is_some_and(|sp| !sp.is_mutate && !sp.is_take && !f.is_pub);
        let inferred_self_take = inferring && self.take_self_fns.contains(&f.id);
        let inferred_self_mutate = if let Some(sp) = self_param {
            if inferring {
                !inferred_self_take
                    && (Self::body_assigns_self(&f.body)
                        || self.current_self_type.clone().is_some_and(|t| self.body_mutates_self_place(&f.body, &t)))
            } else {
                sp.is_mutate || sp.is_take
            }
        } else {
            false
        };

        // Record it for lowering. A receiver reached through a field has to be
        // passed as that field's address for these, and MIR has no other way to
        // know the mode was inferred rather than written (#702). An inferred
        // `take self` owns its receiver, so lowering drops it there (#2737).
        if inferred_self_mutate {
            self.mutate_self_fns.insert(f.id);
        }

        // GC10: Public methods must declare self mode explicitly
        if let Some(sp) = self_param {
            if f.is_pub && !sp.is_mutate && !sp.is_take && Self::body_assigns_self(&f.body) {
                // Public method writes to self but doesn't declare mutate
                self.errors.push(TypeError::MutateReadOnlyParam {
                    name: "self".to_string(),
                    span: f.span,
                });
            }
        }

        self.push_scope();
        let mut sig_params: Vec<(String, Type)> = Vec::with_capacity(f.params.len());
        for param in &f.params {
            if param.name == "self" {
                if let Some(self_ty) = self.current_self_type.clone() {
                    sig_params.push(("self".to_string(), self_ty.clone()));
                    if inferred_self_mutate || inferred_self_take || param.is_mutate || param.is_take {
                        self.define_local("self".to_string(), self_ty.clone());
                    } else {
                        self.define_local_param("self".to_string(), self_ty.clone());
                    }
                    self.span_types.insert((param.name_span.start, param.name_span.end, param.name_span.file_id), self_ty);
                }
                continue;
            }
            // GC1: Look up pre-created type var for inferred params
            // Read as a signature, not as body code: `check_param_kinds`
            // already judged which of its names are lengths.
            let lengths = self.current_comptime_params.take();
            let resolved = param.ty.as_ref().map(|t| self.resolve_written(t, param.name_span));
            self.current_comptime_params = lengths;
            let ty = match resolved {
                None => {
                    if let Some((ref pvars, _)) = inferred {
                        pvars.iter()
                            .find(|(name, _)| name == &param.name)
                            .map(|(_, ty)| ty.clone())
                            .unwrap_or_else(|| self.ctx.fresh_var())
                    } else {
                        self.ctx.fresh_var()
                    }
                }
                Some(Some(ty)) => ty,
                // Reported. Still bound, so its uses don't read as undefined.
                Some(None) => Type::Error,
            };
            // ER3/ER4: validate nested `T or E` in parameter types.
            self.validate_result_types_in(&ty, param.name_span);
            // PM6c: `take` on a Copy type takes nothing. Not for the adapter
            // desugar writes beside a `decode` (std.encoding/E12b): it can't
            // know whether the wire type is Copy, and `take` is what makes the
            // function drop whatever the decoder built, a wire struct holding a
            // `Vec` of custom types included. For a Copy wire there's nothing to drop.
            if param.is_take && param.name != "self" && f.name != rask_ast::decl::field_attrs::DECODE_ADAPTER {
                if let Some(spelled) = Self::always_copy_spelling(&param.ty) {
                    self.errors.push(TypeError::TakeOnCopyType {
                        param: param.name.clone(),
                        ty: spelled,
                        span: param.name_span,
                    });
                }
            }
            if param.is_take && matches!(self.resolve_named(&ty), Type::ArrayView(_)) {
                self.errors.push(TypeError::ArrayViewWrite {
                    how: super::errors::ArrayViewWriteKind::TakeParam,
                    span: param.name_span,
                });
            }
            if param.is_mutate && !param.is_take {
                self.define_mutate_param(param.name.clone(), ty.clone());
            } else if param.is_take {
                self.define_local(param.name.clone(), ty.clone());
            } else {
                self.define_local_param(param.name.clone(), ty.clone());
            }
            self.span_types.insert((param.name_span.start, param.name_span.end, param.name_span.file_id), ty.clone());
            sig_params.push((param.name.clone(), ty.clone()));
            // RC1/RC3: a `Vec`/`Map` parameter can't hold linear elements.
            self.note_container_site(param.name_span, ty.clone());
            // The parameter's type meets the bounds its type declares, read
            // against this function's own: `func f<K>(m: Map<K, i64>)` needs
            // `K: Hashable`.
            self.note_type_bounds(&ty, param.name_span);
        }
        // A written `Self` is still the bare name here; the signature says
        // which type it is.
        let mut ret = self.current_return_type.clone().expect("set above");
        if let Some(self_ty) = self.current_self_type.clone() {
            // A method declared inside a generic type's own block has the bare
            // type as its receiver while checking; its signature names the
            // parameters, so an instance's arguments have somewhere to go.
            let self_ty = match self_ty {
                Type::Named(id) => match self.types.get(id).map(|def| def.type_params()) {
                    Some(params) if !params.is_empty() => Type::Generic {
                        base: id,
                        args: params
                            .iter()
                            .map(|p| rask_types::GenericArg::Type(Box::new(Type::UnresolvedNamed(p.clone()))))
                            .collect(),
                    },
                    _ => Type::Named(id),
                },
                other => other,
            };
            if let Some((_, ty)) = sig_params.iter_mut().find(|(n, _)| n == "self") {
                *ty = self_ty.clone();
            }
            let map = std::collections::HashMap::from([("Self".to_string(), self_ty)]);
            for (_, ty) in &mut sig_params {
                *ty = crate::substitute_type(ty, &map);
            }
            ret = crate::substitute_type(&ret, &map);
        }
        self.fn_sigs.insert(f.id, rask_types::FnSignature { params: sig_params, ret });

        // A generic body that asks what a type's own codec is isn't checked as
        // written: `T.decode(wire)` and `reflect.DecodeWire<T>` mean something
        // only once `T` is a type. It is written out for each instance the
        // program reaches and checked there (`rask-template`).
        let instance_checked = rask_ast::comptime_if::is_instance_checked(f, owner);
        if !instance_checked {
            for stmt in &f.body {
                self.check_stmt(stmt);
                // Solve as we go so a later statement sees method-call return
                // types that are already pinned, instead of a bare var.
                self.solve_constraints();
            }
        }

        let falls_off = !self.has_explicit_return(&f.body);
        self.settle_open_return(success_pinned, falls_off, f.span);

        let ret_ty = self.current_return_type.clone().unwrap();
        let resolved_ret_ty = self.ctx.apply(&ret_ty);

        // RC1/RC3: a `Vec`/`Map` return type can't hold linear elements.
        self.note_container_site(f.span, resolved_ret_ty.clone());
        self.note_type_bounds(&resolved_ret_ty, f.span);

        // Empty body with non-Unit return type is a missing return (unless it's
        // an interface method declaration with no body — those are handled separately).
        // Stdlib stubs are never passed through check_fn.

        match &resolved_ret_ty {
            _ if instance_checked => {}
            Type::Unit => {
                // No return needed
            }
            // `@noreturn`: every path has to end in something that doesn't come
            // back (a `@noreturn` call, a loop with no exit). A `return` is
            // reported where it is written.
            //
            // Judged once the program is solved: a call's type often isn't known
            // yet here (`os.exit(1)` resolves through a deferred constraint).
            Type::Never => {
                if !f.body_lives_elsewhere() {
                    let end_span = Span::with_file(f.span.end.saturating_sub(1), f.span.end, f.span.file_id);
                    self.pending_noreturn_bodies.push((f.name.clone(), f.body.clone(), end_span));
                }
            }
            Type::Result { ok, err: _ } => {
                let resolved_ok = self.ctx.apply(ok);
                if matches!(resolved_ok, Type::Unit) {
                    // Function is () or E - implicit Ok(()) is valid
                } else {
                    // Function is T or E where T != () - require explicit return
                    if !self.has_explicit_return(&f.body) {
                        let end_span = Span::with_file(f.span.end.saturating_sub(1), f.span.end, f.span.file_id);
                        self.errors.push(TypeError::MissingReturn {
                            function_name: Some(f.name.clone()),
                            expected_type: ret_ty.clone(),
                            span: end_span,
                        });
                    }
                }
            }
            _ => {
                // Non-Result, non-Unit - require explicit return
                if !self.has_explicit_return(&f.body) {
                    let end_span = Span::with_file(f.span.end.saturating_sub(1), f.span.end, f.span.file_id);
                    self.errors.push(TypeError::MissingReturn {
                        function_name: Some(f.name.clone()),
                        expected_type: ret_ty.clone(),
                        span: end_span,
                    });
                }
            }
        }

        if let Some(shaped) = call_shaped_return {
            if let Err(e) = self.unify(&ret_ty, &shaped, f.span) {
                self.errors.push(e);
            }
        }

        self.pop_scope();
        self.current_return_type = None;
        self.refused_return_shape = None;
        self.allowed_warnings = old_allowed;
        self.current_type_param_bounds = saved_type_param_bounds;
        self.current_comptime_params = saved_comptime_params;
        self.in_unsafe = was_unsafe;

        self.close_return(open_return);

        // @no_alloc enforcement: scan body for heap allocations
        if f.attrs.iter().any(|a| a.is("no_alloc")) {
            self.check_no_alloc(&f.name, &f.body);
        }
    }

    /// A declaration's parameters each stay on their side: a `comptime N:
    /// usize` is a length and a plain `T` is a type. `func f<T>(a: [i64; T])`
    /// otherwise type-checked and bound `T` to whatever length a call passed.
    /// A `T` used as a vector's lane type also needs a numeric bound.
    pub(super) fn check_param_kinds<'t>(
        &mut self,
        params: &[rask_ast::decl::TypeParam],
        written: impl IntoIterator<Item = &'t TypeExpr>,
        span: Span,
    ) {
        if params.is_empty() {
            return;
        }
        let mut wrong: Vec<String> = Vec::new();
        for ty in written {
            // Read off the resolved type, which knows which positions are
            // lengths: `N` in `[T; N]`, in `Lanes<T, N>` and in `Buf<N>`.
            // One that doesn't resolve is reported where it's resolved for
            // real.
            let Ok(ty) = super::parse_type::resolve_type_expr(ty, &self.types) else { continue };
            // A comptime length standing as a type, or a type parameter
            // standing as a length, is the other side's name.
            super::declarations::for_each_bare_name(&ty, &self.types, &mut |name, is_length| {
                let Some(p) = params.iter().find(|p| p.name == name) else { return };
                if is_length && !p.is_comptime {
                    wrong.push(format!(
                        "`{name}` is a type parameter, so it can't be a length; declare it `comptime {name}: usize`"
                    ));
                } else if !is_length && p.is_comptime {
                    wrong.push(format!("`{name}` is a `comptime` length, not a type"));
                }
            });
            // type.simd/T2: a lane is a number or a bool. A type parameter
            // standing as one needs a bound that says it's a number.
            let numeric = |b: &rask_ast::decl::Bound| ["Numeric", "Integer", "Float"].iter().any(|n| b.ty.is_name(n));
            let lane_elems = std::cell::RefCell::new(Vec::new());
            ty.contains(&|t| {
                if let Type::SimdVector { elem, .. } = t {
                    if let Type::UnresolvedNamed(name) = &**elem {
                        lane_elems.borrow_mut().push(name.clone());
                    }
                }
                false
            });
            for name in lane_elems.into_inner() {
                if params.iter().any(|p| p.name == name && !p.is_comptime && !p.bounds.iter().any(numeric)) {
                    wrong.push(format!(
                        "`{name}` is a vector's lane type, so it has to be a number: declare it `{name}: Numeric`"
                    ));
                }
            }
        }
        // A parameter written in several places is one mistake.
        let mut seen = std::collections::HashSet::new();
        for msg in wrong {
            if seen.insert(msg.clone()) {
                self.errors.push(TypeError::GenericError(msg, span));
            }
        }
    }

    /// PC2: the names in a written type that name nothing. Every name has to
    /// resolve to a declared type, a stdlib type, or a type parameter in
    /// scope; a typo'd type name must error, not silently become a generic
    /// parameter.
    pub(super) fn unknown_type_names(&self, ty: &Type) -> Vec<String> {
        let mut unknown: Vec<String> = Vec::new();
        {
            let types = &self.types;
            for_each_unresolved_name(ty, &mut |name: &str| {
                if types.is_type_param_in_scope(name) {
                    return;
                }
                // Placeholders and specials that legitimately stay unresolved.
                // `Iterator` is special-cased in resolve.rs. Reader,
                // Writer, and ParseError are now real registered names (#320)
                // and no longer need whitelisting. Bare `Error` stays: several
                // flagship examples write `-> void or Error` expecting the
                // `any Error` catch-all, but `any Error`/ER32 auto-boxing isn't
                // implemented yet (`Error` isn't a registered interface either) —
                // rejecting the bare form now would break those examples ahead
                // of that landing. Tracked in #708.
                // `Heap` is compiler-provided and has no declaration to find:
                // there is nothing to call on one, `Heap(…)` makes it and `*`
                // and `drop` are the whole vocabulary. It stayed off this list
                // while the parser unwrapped `Heap<T>` to `T` and the name
                // never reached here (#1256). `Atomic<T>` is compiler-provided
                // the same way: its methods live in the checker, not a stub.
                // Only signatures were asked while nobody wrote one there; a
                // `const` annotation is where it turned up (#1484).
                if name == "Self"
                    || name.starts_with('_')
                    || matches!(name, "Error" | "Heap" | "Atomic")
                {
                    return;
                }
                // Plain identifiers only — a path (`time.Instant`,
                // `libpkg.Dog`) is the resolver's to check.
                //
                // Case is deliberately not part of the test (PC2, #966). It
                // used to require a leading capital, which reads sensible
                // against the generics rule — case is what separates `T` from a
                // type there — but a lowercase name that names nothing isn't a
                // generics question, it was just unchecked. `func f(x: uszie)`
                // type-checked and failed at the use site instead, on a type
                // that was never real. Length is the test, not case: one
                // uppercase letter is a type parameter (PC1), longer must
                // resolve. The real primitives are lowercase and land in the
                // `builtins` check below.
                if !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    return;
                }
                if types.get_type_id(name).is_some()
                    || types.builtins.contains_key(name)
                    || types.alias(name).is_some()
                    || types.is_cyclic_alias(name)
                    || rask_stdlib::mir_metadata::stdlib_type_names().contains(name)
                {
                    return;
                }
                if !unknown.iter().any(|u| u == name) {
                    unknown.push(name.to_string());
                }
            });
        }
        unknown
    }

    /// Report a name `unknown_type_names` found, with a "did you mean".
    pub(super) fn report_unknown_type_name(&mut self, name: String, span: Span) {
        // A `c_` name is meant as a C scalar, and the list of the real ones
        // is a better answer than a guess at a nearby declared type.
        if name.starts_with("c_") {
            let spelled = rask_ast::target::c_primitive_spelling(&name);
            self.errors.push(TypeError::UnknownCScalar { name, spelled, span });
            return;
        }
        let suggestion = self.closest_type_name(&name);
        self.errors.push(TypeError::UnknownTypeName { name, suggestion, span });
    }

    /// Closest declared type name by edit distance, for "did you mean" hints.
    fn closest_type_name(&self, name: &str) -> Option<String> {
        // Another language's name for a primitive is nowhere near Rask's by
        // edit distance — `int` is three edits from `i64`.
        let foreign = match name {
            "int" | "long" => Some("i64"),
            "uint" | "ulong" => Some("u64"),
            "float" | "double" => Some("f64"),
            "boolean" => Some("bool"),
            "String" => Some("string"),
            _ => None,
        };
        if let Some(rask) = foreign {
            return Some(rask.to_string());
        }
        let max_dist = (name.len() / 3).max(1);
        self.types
            .type_names
            .keys()
            .chain(self.types.builtins.keys())
            .chain(self.types.alias_names())
            .chain(rask_stdlib::mir_metadata::stdlib_type_names().iter())
            // A module isn't a type, so it's never the fix for a type position.
            // `str` used to suggest `std`, and `st` still would.
            .filter(|cand| {
                !rask_stdlib::modules::is_module(cand) || rask_ast::primitives::is_builtin_value_type(cand)
            })
            // A candidate the written name is a prefix of ranks ahead of a
            // closer one that isn't. Pure edit distance answered `str` with
            // `std` — one character away, and a module, so not a type you could
            // write there at all — while `string`, the answer, was three away.
            // An abbreviation is the common way to get this name wrong.
            .map(|cand| {
                let extends = !cand.eq_ignore_ascii_case(name)
                    && cand.to_ascii_lowercase().starts_with(&name.to_ascii_lowercase());
                (!extends, edit_distance(name, cand), cand)
            })
            .filter(|(not_prefix, d, _)| *d > 0 && (!*not_prefix || *d <= max_dist))
            .min_by_key(|(not_prefix, d, _)| (*not_prefix, *d))
            .map(|(_, _, cand)| cand.clone())
    }

    /// Check that a @no_alloc function body has no heap allocations.
    pub(super) fn check_no_alloc(&mut self, fn_name: &str, body: &[Stmt]) {
        for stmt in body {
            self.check_no_alloc_stmt(fn_name, stmt);
        }
    }

    pub(super) fn check_no_alloc_stmt(&mut self, fn_name: &str, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr(e) => self.check_no_alloc_expr(fn_name, e),
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
                self.check_no_alloc_expr(fn_name, init);
            }
            StmtKind::Assign { value, .. } => self.check_no_alloc_expr(fn_name, value),
            StmtKind::Return(Some(e)) => self.check_no_alloc_expr(fn_name, e),
            StmtKind::While { cond, body, .. } => {
                self.check_no_alloc_expr(fn_name, cond);
                self.check_no_alloc(fn_name, body);
            }
            StmtKind::For { iter, body, .. } => {
                self.check_no_alloc_expr(fn_name, iter);
                self.check_no_alloc(fn_name, body);
            }
            _ => {}
        }
    }

    pub(super) fn check_no_alloc_expr(&mut self, fn_name: &str, expr: &Expr) {
        match &expr.kind {
            // Vec.new(), Map.new(), string.new() — heap allocation
            ExprKind::MethodCall { object, method, args, .. } => {
                if let Some(name) = object.name() {
                    if matches!(name, "Vec" | "Map" | "string")
                        && method == "new"
                    {
                        self.errors.push(TypeError::NoAllocViolation {
                            reason: format!("{}.new() allocates on the heap", name),
                            function_name: fn_name.to_string(),
                            span: expr.span,
                        });
                    }
                }
                self.check_no_alloc_expr(fn_name, object);
                for a in args { self.check_no_alloc_expr(fn_name, &a.expr); }
            }
            // format() — allocates a string
            ExprKind::Call { func, args } => {
                if let Some(name) = func.name() {
                    if name == "format" {
                        self.errors.push(TypeError::NoAllocViolation {
                            reason: "format() allocates a new string".to_string(),
                            function_name: fn_name.to_string(),
                            span: expr.span,
                        });
                    }
                }
                self.check_no_alloc_expr(fn_name, func);
                for a in args { self.check_no_alloc_expr(fn_name, &a.expr); }
            }
            // Recurse into subexpressions
            ExprKind::Binary { left, right, .. } => {
                self.check_no_alloc_expr(fn_name, left);
                self.check_no_alloc_expr(fn_name, right);
            }
            ExprKind::Unary { operand, .. } => {
                self.check_no_alloc_expr(fn_name, operand);
            }
            ExprKind::Field { object, .. } => {
                self.check_no_alloc_expr(fn_name, object);
            }
            ExprKind::Index { object, index } => {
                self.check_no_alloc_expr(fn_name, object);
                self.check_no_alloc_expr(fn_name, index);
            }
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                self.check_no_alloc_expr(fn_name, cond);
                self.check_no_alloc_expr(fn_name, then_branch);
                if let Some(e) = else_branch { self.check_no_alloc_expr(fn_name, e); }
            }
            ExprKind::Block(stmts) => self.check_no_alloc(fn_name, stmts),
            ExprKind::Match { scrutinee, arms } => {
                self.check_no_alloc_expr(fn_name, scrutinee);
                for arm in arms { self.check_no_alloc_expr(fn_name, &arm.body); }
            }
            _ => {}
        }
    }

    /// Is this function's return type left to inference? A private function
    /// with no `->` whose body says what it returns: a `return <value>`
    /// (GC2), or a `try`, which gives it an error branch (GC7). Not an entry
    /// point: with nothing written, `main` returns nothing.
    pub(super) fn return_is_inferred(&self, f: &FnDecl) -> bool {
        f.ret_ty.is_none()
            && !f.is_pub
            && !self.is_entry_point(f)
            && (Self::body_returns_a_value(&f.body) || Self::body_propagates(&f.body))
    }

    /// Can an error leave this body through a `try`? Not one inside a closure
    /// or `spawn` block, which leaves their own frame, nor one inside
    /// `try { … } catch`, which goes to the handler (ER18). The handler's own
    /// body can still propagate.
    pub(super) fn body_propagates(body: &[Stmt]) -> bool {
        struct Finder(bool);
        impl<'a> rask_ast::visit::Visit<'a> for Finder {
            fn expr(&mut self, e: &'a Expr) -> bool {
                match &e.kind {
                    ExprKind::Closure { .. } | ExprKind::Spawn { .. } => false,
                    // The handled block in either nesting the parser gives:
                    // `Catch(Try(Block))` here, `Try(Catch(Block))` below.
                    ExprKind::Catch { value, clause } if matches!(
                        &value.kind,
                        ExprKind::Try { expr } if matches!(expr.kind, ExprKind::Block(_))
                    ) => {
                        rask_ast::visit::visit_expr(&clause.body, self);
                        false
                    }
                    ExprKind::Try { expr: inner } => {
                        match &inner.kind {
                            ExprKind::Catch { value, clause } if matches!(value.kind, ExprKind::Block(_)) => {
                                rask_ast::visit::visit_expr(&clause.body, self);
                            }
                            _ => self.0 = true,
                        }
                        false
                    }
                    _ => !self.0,
                }
            }
        }
        let mut finder = Finder(false);
        rask_ast::visit::visit_body(body, &mut finder);
        finder.0
    }

    /// Does this body contain a `return <value>` anywhere?
    ///
    /// Different question from `has_explicit_return`, which asks whether
    /// control definitely leaves. A `todo()` body definitely leaves and says
    /// nothing about what the function returns — so treating it as an inferred
    /// return handed the signature a fresh variable that nothing ever solved,
    /// and every call to a `func record(…) { todo() }` came out untyped
    /// (#1026). A function with no `->` and no value return is `void`.
    ///
    /// A closure or `spawn` body has its own return, so the walk stops there.
    pub(super) fn body_returns_a_value(body: &[Stmt]) -> bool {
        body.iter().any(Self::stmt_returns_a_value)
    }

    fn stmt_returns_a_value(stmt: &Stmt) -> bool {
        use rask_ast::stmt::StmtKind as SK;
        match &stmt.kind {
            SK::Return(Some(_)) => true,
            SK::Return(None) | SK::Continue(_) | SK::Discard { .. } => false,
            SK::Expr(e)
            | SK::ComptimeIf(e)
            | SK::Let { init: e, .. }
            | SK::Mut { init: e, .. }
            | SK::LetTuple { init: e, .. }
            | SK::MutTuple { init: e, .. }
            | SK::Assign { value: e, .. } => Self::expr_returns_a_value(e),
            SK::LetPattern { init, else_branch, .. } => {
                Self::expr_returns_a_value(init) || else_branch.as_deref().is_some_and(Self::expr_returns_a_value)
            }
            SK::Break { value, .. } => value.as_ref().is_some_and(Self::expr_returns_a_value),
            SK::While { cond, body, .. } => {
                Self::expr_returns_a_value(cond) || Self::body_returns_a_value(body)
            }
            SK::For { iter, body, .. } => {
                Self::expr_returns_a_value(iter) || Self::body_returns_a_value(body)
            }
            SK::Loop { body, .. } | SK::Comptime(body) => Self::body_returns_a_value(body),
            SK::WhileLet { expr, body, .. } => {
                Self::expr_returns_a_value(expr) || Self::body_returns_a_value(body)
            }
            SK::ComptimeFor { iter, body, .. } => {
                Self::expr_returns_a_value(iter) || Self::body_returns_a_value(body)
            }
            SK::Ensure { body, .. } => Self::body_returns_a_value(body),
            SK::NamedArg { value, .. } => Self::expr_returns_a_value(value),
        }
    }

    fn expr_returns_a_value(expr: &rask_ast::expr::Expr) -> bool {
        use rask_ast::expr::ExprKind as EK;
        match &expr.kind {
            // Its own frame, its own return.
            EK::Closure { .. } | EK::Spawn { .. } => false,
            EK::Block(body)
            | EK::Unsafe { body }
            | EK::Comptime { body }
            | EK::UsingBlock { body, .. }
            | EK::WithAs { body, .. }
            | EK::Loop { body, .. } => Self::body_returns_a_value(body),
            EK::If { cond, then_branch, else_branch, .. } => {
                Self::expr_returns_a_value(cond)
                    || Self::expr_returns_a_value(then_branch)
                    || else_branch.as_ref().is_some_and(|e| Self::expr_returns_a_value(e))
            }
            EK::IfLet { expr: scrut, then_branch, else_branch, .. } => {
                Self::expr_returns_a_value(scrut)
                    || Self::expr_returns_a_value(then_branch)
                    || else_branch.as_ref().is_some_and(|e| Self::expr_returns_a_value(e))
            }
            EK::Match { scrutinee, arms } => {
                Self::expr_returns_a_value(scrutinee)
                    || arms.iter().any(|a| Self::expr_returns_a_value(&a.body))
            }
            EK::Catch { value, clause } => {
                Self::expr_returns_a_value(value) || Self::expr_returns_a_value(&clause.body)
            }
            EK::NullCoalesce { value, default } => {
                Self::expr_returns_a_value(value) || Self::expr_returns_a_value(default)
            }
            _ => false,
        }
    }

    /// Does this call never come back? Its declaration says, through `@noreturn`:
    /// the callee's recorded result is `noreturn`. Read off the declaration
    /// rather than the call's own type, which unification leaves open (a
    /// `noreturn` fits any slot, so it binds nothing).
    pub(super) fn call_never_returns(&self, call: rask_ast::NodeId) -> bool {
        let never = |t: &Type| matches!(self.ctx.apply(t), Type::Never);
        if self.node_types.get(&call).is_some_and(|t| never(t)) {
            return true;
        }
        match self.call_targets.get(&call) {
            Some(super::Callee::Free(sym)) => matches!(
                self.symbol_types.get(sym),
                Some(Type::Fn { ret, .. }) if never(ret)
            ),
            Some(callee @ super::Callee::Method { method, .. }) => {
                callee
                    .recv_type_id()
                    .and_then(|id| self.types.get(id))
                    .and_then(|def| match def {
                        rask_types::TypeDef::Struct { methods, .. }
                        | rask_types::TypeDef::Enum { methods, .. } => {
                            methods.iter().find(|m| m.name == *method).map(|m| never(&m.ret))
                        }
                        _ => None,
                    })
                    .unwrap_or(false)
            }
            None => false,
        }
    }

    pub(super) fn has_explicit_return(&self, body: &[Stmt]) -> bool {
        // Any statement in the body that always returns means the function returns
        body.iter().any(|stmt| self.stmt_always_returns(stmt))
    }

    pub(super) fn stmt_always_returns(&self, stmt: &Stmt) -> bool {
        use rask_ast::stmt::StmtKind;

        match &stmt.kind {
            StmtKind::Return(_) => true,
            StmtKind::Expr(expr) => self.expr_always_returns(expr),
            // A `loop` no `break` leaves either returns or runs forever, so
            // control never reaches past it. One a `break` leaves falls
            // through, and a function ending there has no value to give.
            StmtKind::Loop { label, body } => !Self::loop_can_break(label.as_deref(), body),
            StmtKind::ComptimeIf(_) => self.blanked_branches.contains(&stmt.id),
            _ => false,
        }
    }

    pub(super) fn expr_always_returns(&self, expr: &rask_ast::expr::Expr) -> bool {
        use rask_ast::expr::ExprKind;

        match &expr.kind {
            ExprKind::Block(stmts) | ExprKind::Unsafe { body: stmts } => {
                stmts.iter().any(|s| self.stmt_always_returns(s))
            }
            ExprKind::UsingBlock { body, .. } | ExprKind::WithAs { body, .. } => {
                body.iter().any(|s| self.stmt_always_returns(s))
            }
            ExprKind::Match { arms, .. } => {
                !arms.is_empty() && arms.iter().all(|arm| self.expr_always_returns(&arm.body))
            }
            ExprKind::If { then_branch, else_branch, .. } => {
                else_branch.as_ref().map_or(false, |else_br| {
                    self.expr_always_returns(then_branch) && self.expr_always_returns(else_br)
                })
            }
            ExprKind::IfLet { then_branch, else_branch, .. } => {
                else_branch.as_ref().map_or(false, |else_br| {
                    self.expr_always_returns(then_branch) && self.expr_always_returns(else_br)
                })
            }
            // A call that never comes back: `@noreturn` on the callee, which
            // is what `panic`, `exit` and the rest declare.
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => self.call_never_returns(expr.id),
            _ => false,
        }
    }

    /// GC9 for a write the syntactic scan can't see: a mutating method on a
    /// field or element of `self`, `self.lines.push(t)`, or one handed on as
    /// `mutate self.lines`. Whether `push` writes depends on the field's
    /// type, and the declarations are registered by now, so it's read off
    /// them. Missing it left the method read-only while the body grew the
    /// caller's vector, through a `let`.
    pub(super) fn body_mutates_self_place(&self, body: &[Stmt], self_ty: &Type) -> bool {
        struct Scan<'c> {
            checker: &'c TypeChecker,
            self_ty: &'c Type,
            found: bool,
        }
        impl<'a> rask_ast::visit::Visit<'a> for Scan<'_> {
            fn expr(&mut self, e: &'a Expr) -> bool {
                let place = |x: &Expr| self.checker.self_place_type(x, self.self_ty);
                match &e.kind {
                    // `self.helper()` and `self.items.push(n)` alike: the
                    // method's own signature says whether it writes. Guessing
                    // "any call on `self` writes" made a private reader that
                    // called another reader `mutate`, and every read-only
                    // caller of it an error.
                    ExprKind::MethodCall { object, method, .. }
                        if place(object).is_some_and(|ty| {
                            if matches!(object.kind, ExprKind::Ident(_)) {
                                self.checker.method_writes_self_ty(&ty, method)
                            } else {
                                self.checker.method_mutates_self_ty(&ty, method)
                            }
                        }) =>
                    {
                        self.found = true;
                    }
                    ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. }
                        if args.iter().any(|a| {
                            matches!(a.mode, rask_ast::expr::ArgMode::Mutate)
                                && TypeChecker::expr_targets_self(&a.expr)
                                && place(&a.expr).is_some()
                        }) =>
                    {
                        self.found = true;
                    }
                    _ => {}
                }
                !self.found
            }
            fn stmt(&mut self, st: &'a Stmt) -> bool {
                // `for mutate x in self.items` writes the items.
                if let StmtKind::For { mutate: true, iter, .. } = &st.kind {
                    if TypeChecker::expr_targets_self(iter)
                        && self.checker.self_place_type(iter, self.self_ty).is_some()
                    {
                        self.found = true;
                    }
                }
                !self.found
            }
        }
        let mut scan = Scan { checker: self, self_ty, found: false };
        rask_ast::visit::visit_body(body, &mut scan);
        scan.found
    }

    /// GC9's `take self`: does the body give the receiver away? Read off the
    /// declarations, for a place that is `self` or a field chain off it and
    /// isn't Copy — or a local bound to one (`let n = self.tags`), which is a
    /// view of the same storage:
    ///
    /// - `return self.items`, `return n`, or either as a branch of a returned
    ///   `if` or `match`. Under a borrowed `self` that's the caller's value
    ///   handed out under a second name (E0872).
    /// - `Stats(tags: self.tags)`, `(self.tags, 1)`, `[self.tags]`,
    ///   `Wrap.One(self.tags)`: the new value would share the field with the
    ///   caller's (E0909).
    /// - `self.done()` or `self.inner.finish()` where the method is
    ///   `take self`, written or inferred: the call moves the place.
    ///
    /// Anything subtler (a `take` argument to a function) isn't inferred; the
    /// ownership check still refuses it and its fix says to write
    /// `take self`.
    pub(super) fn body_gives_away_self(&self, body: &[Stmt], self_ty: &Type) -> bool {
        struct Scan<'c> {
            checker: &'c TypeChecker,
            self_ty: &'c Type,
            /// Locals bound to a self place, by symbol: an inner block's
            /// `let n = self.tags` is not the `n` read after the block.
            views: std::collections::HashSet<rask_resolve::SymbolId>,
            /// The first walk only finds the views, so a `let` inside a
            /// returned `if` is known when the second walk reaches the
            /// `return`.
            collecting: bool,
            found: bool,
            /// Tuples matched on: `match (self, other)` looks at both in
            /// place, like `match self` does, so the tuple gives nothing
            /// away. A name an arm binds out of a self element is a view,
            /// and gives self away if it escapes.
            scrutinees: std::collections::HashSet<rask_ast::NodeId>,
        }
        impl Scan<'_> {
            /// `self` or a field chain off it, not Copy.
            fn moves_self_place(&self, e: &Expr) -> bool {
                let mut at = e;
                while let ExprKind::Field { object, .. } = &at.kind {
                    at = object;
                }
                matches!(&at.kind, ExprKind::Ident(n) if n == "self")
                    && self
                        .checker
                        .self_place_type(e, self.self_ty)
                        .is_some_and(|ty| !self.copies(&ty))
            }

            /// A self place, or a local that views one.
            fn self_storage(&self, e: &Expr) -> bool {
                // `self` is an identifier too, and no view: unguarded, this
                // arm made `return self` a borrow (#3074).
                let view = matches!(&e.kind, ExprKind::Ident(_))
                    && self.checker.resolved.resolutions.get(&e.id).is_some_and(|s| self.views.contains(s));
                view || self.moves_self_place(e)
            }

            /// Does returning `e` hand out self storage? Looks through the
            /// branches of an `if` or `match` to the value each ends in.
            fn yields_self_storage(&self, e: &Expr) -> bool {
                match &e.kind {
                    ExprKind::If { then_branch, else_branch, .. } => {
                        self.yields_self_storage(then_branch)
                            || else_branch.as_ref().is_some_and(|b| self.yields_self_storage(b))
                    }
                    ExprKind::IfLet { then_branch, else_branch, .. } => {
                        self.yields_self_storage(then_branch)
                            || else_branch.as_ref().is_some_and(|b| self.yields_self_storage(b))
                    }
                    ExprKind::Match { arms, .. } => arms.iter().any(|a| self.yields_self_storage(&a.body)),
                    ExprKind::Block(stmts) => match stmts.last().map(|s| &s.kind) {
                        Some(StmtKind::Expr(tail)) => self.yields_self_storage(tail),
                        _ => false,
                    },
                    _ => self.self_storage(e),
                }
            }

            /// The declared type of self storage `e`: `None` for a view,
            /// whose type the declarations don't give.
            fn storage_type(&self, e: &Expr) -> Option<Type> {
                if self.moves_self_place(e) { self.checker.self_place_type(e, self.self_ty) } else { None }
            }

            /// Make views of the names an arm binds out of the self storage
            /// it matches: all of `match self`, or the self elements of
            /// `match (self, other)`.
            fn arm_views(&mut self, scrutinee: &Expr, pat: &Pattern, bound: &std::ops::Range<u32>) {
                match (&scrutinee.kind, &pat.kind) {
                    (_, PatternKind::Or(alts)) => {
                        for a in alts {
                            self.arm_views(scrutinee, a, bound);
                        }
                    }
                    (ExprKind::Tuple(parts), PatternKind::Tuple(pats)) if parts.len() == pats.len() => {
                        for (part, p) in parts.iter().zip(pats) {
                            if self.self_storage(part) {
                                let ty = self.storage_type(part);
                                self.bind_views(p, ty, bound);
                            }
                        }
                    }
                    // `pair => return pair` holds the whole tuple.
                    (ExprKind::Tuple(parts), PatternKind::Ident(_)) => {
                        if parts.iter().any(|p| self.self_storage(p)) {
                            self.bind_views(pat, None, bound);
                        }
                    }
                    (ExprKind::Tuple(_), _) => {}
                    _ if self.self_storage(scrutinee) => {
                        let ty = self.storage_type(scrutinee);
                        self.bind_views(pat, ty, bound);
                    }
                    _ => {}
                }
            }

            /// The names `pat` binds out of a value of type `ty` that aren't
            /// Copy. A name whose type the declarations don't say counts,
            /// as a `let` of a self place would.
            fn bind_views(&mut self, pat: &Pattern, ty: Option<Type>, bound: &std::ops::Range<u32>) {
                let def = |ty: &Option<Type>| match ty.as_ref().map(|t| self.checker.resolve_named(t)) {
                    Some(Type::Named(id) | Type::Generic { base: id, .. }) => self.checker.types.get(id).cloned(),
                    _ => None,
                };
                match &pat.kind {
                    PatternKind::Ident(name) if rask_ast::expr::pattern_name_binds(name) => {
                        if !ty.is_some_and(|t| self.copies(&t)) {
                            self.view_named(name, bound);
                        }
                    }
                    PatternKind::TypePat { binding: Some(name), .. } => self.view_named(name, bound),
                    PatternKind::Constructor { name, fields, .. } => {
                        let variant = name.rsplit('.').next().unwrap_or(name);
                        let payload = match def(&ty) {
                            Some(rask_types::TypeDef::Enum { variants, .. }) => {
                                variants.into_iter().find(|v| v.0 == variant).map(|v| v.1)
                            }
                            _ => None,
                        };
                        for (i, f) in fields.iter().enumerate() {
                            self.bind_views(f, payload.as_ref().and_then(|p| p.get(i).cloned()), bound);
                        }
                    }
                    PatternKind::Struct { fields, .. } => {
                        let declared = match def(&ty) {
                            Some(rask_types::TypeDef::Struct { fields, .. }) => Some(fields),
                            _ => None,
                        };
                        for (fname, _, p) in fields {
                            let ft = declared.as_ref().and_then(|d| d.iter().find(|f| &f.0 == fname)).map(|f| f.1.clone());
                            self.bind_views(p, ft, bound);
                        }
                    }
                    PatternKind::Tuple(pats) => {
                        let elems = match ty.as_ref().map(|t| self.checker.resolve_named(t)) {
                            Some(Type::Tuple(elems)) if elems.len() == pats.len() => Some(elems),
                            _ => None,
                        };
                        for (i, p) in pats.iter().enumerate() {
                            self.bind_views(p, elems.as_ref().map(|e| e[i].clone()), bound);
                        }
                    }
                    PatternKind::Or(alts) => {
                        for a in alts {
                            self.bind_views(a, ty.clone(), bound);
                        }
                    }
                    _ => {}
                }
            }

            /// The symbol among an arm's bindings named `name` becomes a view.
            fn view_named(&mut self, name: &str, bound: &std::ops::Range<u32>) {
                let symbols = &self.checker.resolved.symbols;
                if let Some(sym) = bound
                    .clone()
                    .map(rask_resolve::SymbolId)
                    .find(|&s| symbols.get(s).is_some_and(|x| x.name == name))
                {
                    self.views.insert(sym);
                }
            }

            /// `Name.Variant(…)`, which parses as a method call on `Name`,
            /// where `Name` is an enum with that variant.
            fn is_variant_ctor(&self, object: &Expr, field: &str) -> bool {
                let ExprKind::Ident(name) = &object.kind else { return false };
                let Some(id) = self.checker.types.get_type_id(name) else { return false };
                matches!(
                    self.checker.types.get(id),
                    Some(rask_types::TypeDef::Enum { variants, .. }) if variants.iter().any(|v| v.0 == field)
                )
            }

            /// Copy, with the bounds the method and its block put on their
            /// parameters: `T` moves, `T: Copy` doesn't.
            fn copies(&self, ty: &Type) -> bool {
                let bounds = &self.checker.current_type_param_bounds;
                self.checker.types.is_copy_with(ty, &|n| bounds.contains_key(n), &|n| {
                    bounds.get(n).is_some_and(|bs| {
                        bs.iter().any(|b| crate::interfaces::bound_implies_copy(&self.checker.types.interface_name(b)))
                    })
                })
            }
        }
        impl<'a> rask_ast::visit::Visit<'a> for Scan<'_> {
            fn expr(&mut self, e: &'a Expr) -> bool {
                if self.collecting {
                    if let ExprKind::Match { scrutinee, arms, .. } = &e.kind {
                        for arm in arms {
                            if let Some(bound) = self.checker.resolved.pattern_bindings.get(&arm.pattern.id).cloned() {
                                self.arm_views(scrutinee, &arm.pattern, &bound);
                            }
                        }
                    }
                    return true;
                }
                match &e.kind {
                    // A closure's `return` is the closure's.
                    ExprKind::Closure { .. } => return false,
                    ExprKind::Match { scrutinee, .. } if matches!(scrutinee.kind, ExprKind::Tuple(_)) => {
                        self.scrutinees.insert(scrutinee.id);
                    }
                    ExprKind::StructLit { fields, .. } if fields.iter().any(|f| self.self_storage(&f.value)) => {
                        self.found = true;
                    }
                    ExprKind::Tuple(parts) | ExprKind::Array(parts)
                        if !self.scrutinees.contains(&e.id) && parts.iter().any(|p| self.self_storage(p)) =>
                    {
                        self.found = true;
                    }
                    ExprKind::MethodCall { object, method, args, .. }
                        if self.is_variant_ctor(object, method) && args.iter().any(|a| self.self_storage(&a.expr)) =>
                    {
                        self.found = true;
                    }
                    ExprKind::MethodCall { object, method, .. }
                        if (matches!(&object.kind, ExprKind::Ident(n) if n == "self") || self.moves_self_place(object))
                            && self
                                .checker
                                .self_place_type(object, self.self_ty)
                                .is_some_and(|ty| self.checker.method_takes_self_ty(&ty, method)) =>
                    {
                        self.found = true;
                    }
                    _ => {}
                }
                !self.found
            }
            fn stmt(&mut self, st: &'a Stmt) -> bool {
                match &st.kind {
                    StmtKind::Let { init, .. } | StmtKind::Mut { init, .. } if self.collecting => {
                        if self.self_storage(init) {
                            if let Some(&sym) = self.checker.resolved.statement_symbols.get(&st.id) {
                                self.views.insert(sym);
                            }
                        }
                    }
                    StmtKind::Return(Some(e)) if !self.collecting && self.yields_self_storage(e) => {
                        self.found = true
                    }
                    _ => {}
                }
                !self.found
            }
        }
        let mut scan = Scan { checker: self, self_ty, views: Default::default(), collecting: true, found: false, scrutinees: Default::default() };
        rask_ast::visit::visit_body(body, &mut scan);
        scan.collecting = false;
        rask_ast::visit::visit_body(body, &mut scan);
        scan.found
    }

    /// The declared type of a place reached from `self` by fields and
    /// indexes. `None` past a link or pointer — writing there writes the
    /// node, not `self` — or where the declarations don't say.
    fn self_place_type(&self, e: &Expr, self_ty: &Type) -> Option<Type> {
        let ty = match &e.kind {
            ExprKind::Ident(n) if n == "self" => return Some(self_ty.clone()),
            ExprKind::Field { object, field, .. } => {
                let base = self.self_place_type(object, self_ty)?;
                let id = match base {
                    Type::Named(id) | Type::Generic { base: id, .. } => id,
                    _ => return None,
                };
                match self.types.get(id)? {
                    rask_types::TypeDef::Struct { fields, .. } => {
                        fields.iter().find(|(n, _)| n == field)?.1.clone()
                    }
                    _ => return None,
                }
            }
            ExprKind::Index { object, .. } => match self.resolve_named(&self.self_place_type(object, self_ty)?) {
                Type::Array { elem, .. } => *elem,
                Type::Generic { base, args } => {
                    let pick = match self.types.type_name(base).as_str() {
                        "Vec" => 0,
                        "Map" => 1,
                        _ => return None,
                    };
                    match args.get(pick)? {
                        rask_types::GenericArg::Type(t) => (**t).clone(),
                    }
                }
                _ => return None,
            },
            _ => return None,
        };
        let ty = self.resolve_named(&ty);
        if self.link_node_type(&ty).is_some() || matches!(ty, Type::RawPtr(_)) {
            return None;
        }
        Some(ty)
    }

    /// An assignment into `self`, read off the syntax alone. A write through
    /// a call needs the callee's signature; `body_mutates_self_place` asks it.
    pub(super) fn body_assigns_self(body: &[Stmt]) -> bool {
        body.iter().any(|stmt| Self::stmt_writes_self(stmt))
    }

    fn stmt_writes_self(stmt: &Stmt) -> bool {
        match &stmt.kind {
            StmtKind::Assign { target, value, .. } => {
                Self::expr_targets_self(target) || Self::expr_writes_self(value)
            }
            StmtKind::Expr(e) => Self::expr_writes_self(e),
            StmtKind::Let { init, .. } | StmtKind::Mut { init, .. } => {
                Self::expr_writes_self(init)
            }
            StmtKind::LetTuple { init, .. } | StmtKind::MutTuple { init, .. } => {
                Self::expr_writes_self(init)
            }
            StmtKind::LetPattern { init, else_branch, .. } => {
                Self::expr_writes_self(init)
                    || else_branch.as_ref().is_some_and(|e| Self::expr_writes_self(e))
            }
            StmtKind::Return(Some(e)) => Self::expr_writes_self(e),
            StmtKind::Break { value: Some(v), .. } => Self::expr_writes_self(v),
            StmtKind::While { body, .. } | StmtKind::For { body, .. }
            | StmtKind::Loop { body, .. } | StmtKind::WhileLet { body, .. } => {
                body.iter().any(|s| Self::stmt_writes_self(s))
            }
            _ => false,
        }
    }

    /// Check if an expression is an assignment target involving self.
    fn expr_targets_self(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(name) if name == "self" => true,
            ExprKind::Field { object, .. } => Self::expr_targets_self(object),
            ExprKind::Index { object, .. } => Self::expr_targets_self(object),
            _ => false,
        }
    }

    /// Check if an expression contains self-mutating method calls.
    fn expr_writes_self(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Block(stmts) => stmts.iter().any(|s| Self::stmt_writes_self(s)),
            ExprKind::If { then_branch, else_branch, .. }
            | ExprKind::IfLet { then_branch, else_branch, .. } => {
                Self::expr_writes_self(then_branch)
                    || else_branch.as_ref().map_or(false, |e| Self::expr_writes_self(e))
            }
            ExprKind::Match { arms, .. } => {
                arms.iter().any(|arm| Self::expr_writes_self(&arm.body))
            }
            ExprKind::Try { expr, .. } => Self::expr_writes_self(expr),
            ExprKind::Unwrap { expr, message, .. } => {
                Self::expr_writes_self(expr) || message.as_ref().is_some_and(|m| Self::expr_writes_self(m))
            }
            ExprKind::IsPresent { expr, .. } => Self::expr_writes_self(expr),
            ExprKind::Unsafe { body } | ExprKind::Comptime { body } => {
                body.iter().any(|s| Self::stmt_writes_self(s))
            }
            ExprKind::Loop { body, .. } => {
                body.iter().any(|s| Self::stmt_writes_self(s))
            }
            _ => false,
        }
    }

    /// Start checking a body whose return type is `ret`, as far as solved.
    /// With the whole return open (no `->` written), the body's returns are
    /// held back (GC7) and its errors collected rather than unified (ER20);
    /// with only the error side open (`-> T or _`), errors are collected.
    /// Gives back the enclosing body's state, for [`close_return`], and
    /// whether the success side is already fixed.
    pub(super) fn open_return(&mut self, ret: &Type) -> (OpenReturn, bool) {
        let saved = OpenReturn {
            accumulate: self.accumulate_errors,
            inferred_errors: std::mem::take(&mut self.inferred_errors),
            whole_error_returns: std::mem::take(&mut self.whole_error_returns),
            held_returns: self.held_returns.take(),
        };
        // The success side is already fixed (`-> T or _`, or a body that only
        // propagates): the error union can't take a `none` (ER47, in
        // `settle_open_return`).
        let success_pinned = matches!(ret, Type::Result { ok, .. } if !matches!(self.ctx.apply(ok), Type::Var(_)));
        self.accumulate_errors = match ret {
            Type::Var(_) => true,
            Type::Result { err, .. } => matches!(self.ctx.apply(err), Type::Var(_)),
            _ => false,
        };
        self.held_returns = matches!(ret, Type::Var(_)).then(Vec::new);
        (saved, success_pinned)
    }

    /// Put back the enclosing body's state that [`open_return`] saved.
    pub(super) fn close_return(&mut self, saved: OpenReturn) {
        self.accumulate_errors = saved.accumulate;
        self.inferred_errors = saved.inferred_errors;
        self.whole_error_returns = saved.whole_error_returns;
        self.held_returns = saved.held_returns;
    }

    /// Settle a body's open return once the body is checked: the shape the
    /// held returns make, then the error union the body collected.
    /// `falls_off` says the end of the body is reachable, a success of
    /// `void`. `span` is the function's or closure's, for errors.
    pub(super) fn settle_open_return(&mut self, success_pinned: bool, falls_off: bool, span: Span) {
        // GC7: with the whole return open, the returns were held back. An
        // error-typed one (`return Bad(n: n)`) beside a success makes the
        // function `T or E`: the success side from the other returns, the
        // error side collected like a `try`'s. Then each return is coerced
        // as it would have been, in order (#2912).
        //
        // A success is a return of anything else, a bare `return`, or the
        // end of the body (`void or E`). `none` is neither: it makes a `T?`
        // below. A recursive `return f(n - 1)` is the function's own open
        // type and says nothing. With no success at all the function returns
        // the error type bare: every enum has `message()` (ER6), so
        // `return Color.Red` is error-typed, and `func not_found(k) { return
        // NotFound(key: k) }` builds an error for its callers to use. Made a
        // union, their success side was never filled and every caller broke.
        let mut error_return_spans = Vec::new();
        if let Some(held) = self.held_returns.take() {
            let ret = self.current_return_type.clone().expect("set above");
            let own = self.ctx.apply(&ret);
            let mut returns_an_error = false;
            let mut returns_a_success = false;
            for (ty, _, span) in &held {
                let ty = self.ctx.apply(ty);
                if ty == own || ty == Type::None {
                    continue;
                }
                if self.is_error_typed(&self.resolve_named(&ty)) {
                    returns_an_error = true;
                    error_return_spans.push(*span);
                } else {
                    returns_a_success = true;
                }
            }
            // A `try` that can fail with an error counts as an error return
            // here: it only collected its error, and the shape is made once,
            // from everything (#3100). A `try` on an optional collects
            // `none`: the return is a `T?`, shaped here too, before the
            // returns are coerced. Left open, `return x * 2` after `try
            // v.get(0)` made it a bare `i64`, the `none` was dropped, and
            // the closure handed back garbage when `get` found nothing.
            let propagates = self.inferred_errors.iter().any(|(t, _)| self.ctx.apply(t) != Type::None);
            let propagates_none = self.inferred_errors.iter().any(|(t, _)| self.ctx.apply(t) == Type::None);
            if (returns_an_error || propagates) && (returns_a_success || falls_off) && matches!(own, Type::Var(_)) {
                let ok = if returns_a_success { self.ctx.fresh_var() } else { Type::Unit };
                let shape = Type::Result { ok: Box::new(ok), err: Box::new(self.ctx.fresh_var()) };
                let _ = self.unify(&shape, &ret, span);
            } else if propagates_none && matches!(own, Type::Var(_)) {
                let shape = Type::option(self.ctx.fresh_var());
                let _ = self.unify(&shape, &ret, span);
            }
            for (ty, node, span) in held {
                self.coerce_into(rask_ast::coercion::CoercionSite::Return, ty, ret.clone(), node, span);
            }
            self.solve_constraints();
        }

        // ER20: Finalize error union from accumulated error types
        if self.accumulate_errors && !self.inferred_errors.is_empty() {
            let ret = self.current_return_type.as_ref().unwrap().clone();
            let resolved_ret = self.ctx.apply(&ret);
            // ER47: once the success side is pinned (`-> T or _`, or a body
            // that only propagates, which is `void or _`), the return is an
            // error union, and a `try` on an optional has no error to add:
            // it leaves with a `none`. Collected anyway, a `-> void or _`
            // whose body tried a `v.get(0)` came out `void?`, a type nobody
            // can write, and both backends ran it wrong. With the whole
            // return open, `none` alone makes it a `T?` (`return x` after
            // `try v.get(0)`).
            //
            // A recursive call propagates the function's own error, still
            // open: it adds nothing. Left in, the union held the variable it
            // was being unified with, the unify failed without a word, and the
            // error side came out `<error>`, which E0419 then let callers drop.
            let own_err = match &resolved_ret {
                Type::Result { err, .. } => match self.ctx.apply(err) {
                    v @ Type::Var(_) => Some(v),
                    _ => None,
                },
                _ => None,
            };
            let mut errors = Vec::new();
            let mut absence_refused = false;
            for (ty, span) in std::mem::take(&mut self.inferred_errors) {
                if own_err.as_ref().is_some_and(|v| self.ctx.apply(&ty) == *v) {
                    continue;
                }
                if success_pinned && self.ctx.apply(&ty) == Type::None {
                    absence_refused = true;
                    self.errors.push(TypeError::TryAbsenceIntoResult {
                        return_ty: resolved_ret.clone(),
                        span,
                    });
                } else {
                    errors.push((ty, span));
                }
            }
            let whole_returns = std::mem::take(&mut self.whole_error_returns);
            let whole_return_at = |span: rask_ast::Span| whole_returns.iter().any(|(_, s)| *s == span);
            // With the whole return open, a `none` makes it a `T?`, and a
            // `T?` has no error side (ER47). A `try` on a `T or E` beside it,
            // or a returned `T or E`, is refused as it is under a written
            // `-> T?`. Collected into one union instead, the `none` swallowed
            // the error: lint said `i64?` and a failing `try` came back as
            // `none` without a word.
            if !success_pinned && errors.iter().any(|(t, _)| self.ctx.apply(t) == Type::None) {
                let failures: Vec<_> =
                    errors.iter().filter(|(t, _)| self.ctx.apply(t) != Type::None).cloned().collect();
                if !failures.is_empty() {
                    absence_refused = true;
                    errors.retain(|(t, _)| self.ctx.apply(t) == Type::None);
                    let ok = match &resolved_ret {
                        Type::Result { ok, .. } => self.ctx.apply(ok),
                        _ => Type::Error,
                    };
                    let return_ty = Type::option(ok.clone());
                    for (ty, span) in failures {
                        // `return Bad(n: n)` beside a `none`: no `try` to
                        // blame, just a value the `T?` can't hold.
                        if error_return_spans.contains(&span) {
                            self.errors.push(TypeError::Mismatch {
                                expected: return_ty.clone(),
                                found: self.ctx.apply(&ty),
                                span,
                                convert: Default::default(),
                            });
                        } else if whole_return_at(span) {
                            self.errors.push(TypeError::Mismatch {
                                expected: return_ty.clone(),
                                found: Type::Result { ok: Box::new(ok.clone()), err: Box::new(self.ctx.apply(&ty)) },
                                span,
                                convert: Default::default(),
                            });
                        } else {
                            self.errors.push(TypeError::TryErrorIntoOptional { return_ty: return_ty.clone(), span });
                        }
                    }
                }
            }
            let errors: Vec<Type> = errors.into_iter().map(|(t, _)| t).collect();
            // Only recursive calls propagated: no error of its own to name,
            // so the error side is left for whatever else pins it.
            let error_union = if errors.is_empty() && own_err.is_some() && !absence_refused {
                own_err.clone().expect("checked")
            } else if errors.is_empty() {
                Type::Error
            } else {
                Type::union_named(errors, |id| Some(self.types.type_name(id)))
            };
            match &resolved_ret {
                Type::Result { err, .. } => {
                    let resolved_err = self.ctx.apply(err);
                    if matches!(resolved_err, Type::Var(_)) {
                        let _ = self.unify(&error_union, &resolved_err, span);
                    }
                }
                Type::Var(_) => {
                    let ret_ok = self.ctx.fresh_var();
                    let ret_result = Type::Result {
                        ok: Box::new(ret_ok),
                        err: Box::new(error_union),
                    };
                    let _ = self.unify(&resolved_ret, &ret_result, span);
                }
                _ => {}
            }
            // A returned `T or E` has to carry the function's whole error
            // side, as under a written signature: `return positive(n)` is a
            // `Bad`, and a function that can also fail with `Other` wants
            // `return try positive(n)`.
            if let Type::Result { err, .. } = self.ctx.apply(&ret) {
                let final_err = self.resolve_named(&self.ctx.apply(&err));
                for (ty, span) in whole_returns {
                    let ty = self.resolve_named(&self.ctx.apply(&ty));
                    if ty != Type::None && ty != final_err && !matches!(final_err, Type::None | Type::Error | Type::Var(_)) {
                        self.errors.push(TypeError::Mismatch {
                            expected: final_err.clone(),
                            found: ty,
                            span,
                            convert: Default::default(),
                        });
                    }
                }
            }
        }
    }

}

fn is_runtime_context(ty: &str) -> bool {
    matches!(ty, "Multitasking" | "ThreadPool")
}

/// Levenshtein distance, for type-name suggestions.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// What [`TypeChecker::open_return`] saved of the enclosing body.
pub(super) struct OpenReturn {
    accumulate: bool,
    inferred_errors: Vec<(Type, Span)>,
    whole_error_returns: Vec<(Type, Span)>,
    held_returns: Option<Vec<(Type, Option<rask_ast::NodeId>, Span)>>,
}
