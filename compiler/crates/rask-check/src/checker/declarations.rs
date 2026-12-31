// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Pass 1: declaration collection and checking.

use rask_ast::type_params::{enum_type_param_names, is_type_param_name, signature_type_param_names, struct_type_param_names};
use rask_ast::decl::{Decl, DeclKind, EnumDecl, FnDecl, ImplDecl, StructDecl, InterfaceDecl, UnionDecl, TypeAliasDecl};
use rask_types::{TypeDef, MethodSig, SelfParam};
use rask_ast::ty::ParamMode;
use super::errors::{HoldsItself, TypeError};
use super::inference::TypeConstraint;
use super::parse_type::resolve_type_expr;
use rask_ast::ty::TypeExpr;
use super::TypeChecker;

use rask_types::Type;
use rask_ast::Span;

/// A struct or enum as deriving sees it (`TypeChecker::derive_shape`).
#[derive(Clone)]
struct DeriveShape {
    parts: Vec<Type>,
    type_params: Vec<String>,
    /// The ones of `type_params` declared `comptime`: lengths, not types.
    comptime_params: Vec<String>,
    methods: Vec<MethodSig>,
}

impl TypeChecker {
    // ------------------------------------------------------------------------
    // Pass 1: Declaration Collection
    // ------------------------------------------------------------------------

    /// IM3: register the aliases the resolver made out of `import m.T as A`.
    ///
    /// `SymbolKind::TypeAlias` existed and was only ever produced, never read —
    /// the checker learned aliases from `type alias` declarations and nothing
    /// else, so an aliased import bound a name with nothing behind it. Same
    /// registration as a written `type alias A = T`, so `A` resolves to the same
    /// TypeId as `T` and carries its `extend` blocks (#923).
    ///
    /// Runs before the declarations, so a program's own `type alias` of the same
    /// name overwrites this one rather than the other way round.
    pub(super) fn collect_import_aliases(&mut self) {
        let aliases: Vec<(String, TypeExpr, Span, rask_resolve::SymbolId)> = self
            .resolved
            .symbols
            .iter()
            .filter_map(|sym| match &sym.kind {
                rask_resolve::SymbolKind::TypeAlias { target, from_import: true } => {
                    Some((sym.name.clone(), target.clone(), sym.span, sym.id))
                }
                _ => None,
            })
            .collect();
        // Aliases are per package; the import's file says whose.
        let outer_pkg = self.types.package;
        for (name, target, span, symbol) in aliases {
            // The resolver makes these only for a stdlib import, so the target
            // is the stdlib's declaration. Left a name, it read as a program
            // type of that name: `import time.Duration as Span` beside a
            // program `struct Duration` made `Span.millis(1)` a call on the
            // program's struct (#2640).
            //
            // A compiler-provided type comes qualified, `sync.Shared`: the
            // stdlib declaration of its last name, where there is one. `Heap`
            // has none and stays `memory.Heap` (#3089).
            let leaf = match &target {
                TypeExpr::Named { path, args, .. } if args.is_empty() => path.last().map(String::as_str),
                _ => None,
            };
            let target = match leaf.and_then(|n| self.types.stdlib_type(n).map(|id| (n.to_string(), id))) {
                Some((n, id)) => TypeExpr::Declared { id: id.0, name: n, args: Vec::new() },
                None => target,
            };
            self.types.package = self.resolved.file_packages.get(&span.file_id).copied().or(outer_pkg);
            if self.types.check_alias_cycle(&name, &target).is_none() {
                self.types.register_alias(name, Vec::new(), target, symbol);
            }
        }
        self.types.package = outer_pkg;
        // `import time as tm`, so `tm.Duration` in a signature finds the
        // module the way `time.Duration` does, and every import, so a
        // qualified pattern can tell an imported module from one that isn't.
        let modules: Vec<(String, String)> = self
            .resolved
            .symbols
            .iter()
            .filter_map(|sym| match &sym.kind {
                rask_resolve::SymbolKind::BuiltinModule { module } => {
                    Some((sym.name.clone(), module.name().to_string()))
                }
                _ => None,
            })
            .collect();
        for (alias, module) in modules {
            self.types.register_module_import(alias, module);
        }
    }

    /// AT4 for the conformances a primitive has without an `extend` block
    /// (`primitive_conformances`): `f64` is `Mul` by the compiler's say-so,
    /// so its `Out` is `Mul`'s default, `Self`, which is `f64`. Nothing
    /// filed one, so `T.Out` at `T = f64` had no answer: the checker called
    /// it `f64.Out` and lowering made it a pointer, and `square(2.5)` came
    /// back 6 (#1762). A binding a written `extend` filed stays.
    pub(super) fn file_primitive_assoc_defaults(&mut self) {
        let mut filed = Vec::new();
        for name in super::type_table::PRIMITIVE_CONFORMANCE_TARGETS {
            let (Some(id), Ok(prim)) =
                (self.types.primitive_id(name), resolve_type_expr(&TypeExpr::named(*name), &self.types))
            else {
                continue;
            };
            for iface in crate::interfaces::primitive_conformances(&prim) {
                let interface = TypeExpr::named(*iface);
                let Some(TypeDef::Interface { assoc_types, .. }) =
                    self.types.interface_decl(&interface).and_then(|i| self.types.get(i))
                else {
                    continue;
                };
                for a in assoc_types {
                    let Some(default) = &a.default else { continue };
                    let ty = if default.is_name("Self") {
                        prim.clone()
                    } else {
                        match resolve_type_expr(default, &self.types) {
                            Ok(ty) => ty,
                            Err(_) => continue,
                        }
                    };
                    filed.push((id, interface.clone(), a.name.clone(), ty));
                }
            }
        }
        // Filed under the exact conformance (`Mul<i64>` for `i64`): `i64`'s
        // written `Mul<Duration>` answers a bare `Mul` lookup too, when it's
        // the only one filed, and is no reason to leave this one out.
        for (id, interface, assoc, ty) in filed {
            let key = self.types.applied_conformance_key(&interface, &self.types.type_name(id));
            let written = self.types.assoc_bindings.get(&(id, key)).is_some_and(|m| m.contains_key(&assoc));
            if !written {
                self.types.record_assoc_binding(id, &interface, &assoc, ty);
            }
        }
    }

    /// type.generics/GT7: a type with more than one conformance of a generic
    /// interface keeps one method per conformance, filed under a name of its
    /// own (`render$0`, `render$1`, in declaration order). The declarations
    /// and the calls are rewritten to that name (`FiledMethods`), so the
    /// backends see one name per body. A type with one conformance keeps the
    /// plain name. An operator conformance that left its method to an
    /// `extend` block gets that method filed under its name (`mul$V2`), as if
    /// written in the block. Runs once every block is registered, so the
    /// answer doesn't depend on which block came first.
    pub(super) fn file_conformance_methods(&mut self) {
        let resolved: Vec<((rask_types::TypeId, String), Vec<Vec<Type>>)> = self
            .types
            .conformance_methods
            .iter()
            .map(|(k, list)| {
                let args = list
                    .iter()
                    .map(|e| e.written.iter().map(|a| resolve_type_expr(a, &self.types).unwrap_or(Type::Error)).collect())
                    .collect();
                (k.clone(), args)
            })
            .collect();
        for (k, args) in resolved {
            if let Some(list) = self.types.conformance_methods.get_mut(&k) {
                for (e, a) in list.iter_mut().zip(args) {
                    e.args = a;
                }
            }
        }
        let mut keys: Vec<(rask_types::TypeId, String)> = self
            .types
            .conformance_methods
            .iter()
            .filter(|(_, list)| list.len() > 1)
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort_by(|a, b| (a.0 .0, &a.1).cmp(&(b.0 .0, &b.1)));
        for (type_id, plain) in keys {
            let entries = self.types.conformance_methods[&(type_id, plain.clone())].clone();
            let mut filed_all = Vec::new();
            for (i, entry) in entries.iter().enumerate() {
                let filed = format!("{plain}${i}");
                if let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } | TypeDef::NominalAlias { methods, .. }) =
                    self.types.get_mut(type_id)
                {
                    let params = |m: &MethodSig| m.params.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>();
                    if let Some(sig) = methods.iter_mut().find(|m| m.name == plain && params(m) == entry.params) {
                        sig.name = filed.clone();
                    }
                }
                self.filed_methods.decls.insert((entry.decl, plain.clone()), filed.clone());
                filed_all.push(filed.clone());
                if let Some(list) = self.types.conformance_methods.get_mut(&(type_id, plain.clone())) {
                    list[i].filed = Some(filed);
                }
            }
            self.types.filed_methods.entry((type_id, plain)).or_default().extend(filed_all);
        }
        for (type_id, op, filed) in std::mem::take(&mut self.operators_left_to_inherent) {
            let Some(&decl) = self.inherent_method_blocks.get(&(type_id, op.clone())) else { continue };
            let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } | TypeDef::NominalAlias { methods, .. }) =
                self.types.get_mut(type_id)
            else {
                continue;
            };
            let Some(sig) = methods.iter_mut().find(|m| m.name == op) else { continue };
            sig.name = filed.clone();
            self.filed_methods.decls.insert((decl, op.clone()), filed.clone());
            self.types.filed_methods.entry((type_id, op)).or_default().push(filed);
        }
    }

    /// type.primitives/L9: a literal is built while compiling, so the
    /// conversion a type builds literals with has to be a `comptime func`.
    /// The interface can't say so, and the method may sit in any block on the
    /// type, so every block is asked once every conformance is known.
    pub(super) fn check_literal_conversions(&mut self, decls: &[Decl]) {
        for decl in decls {
            let (owner, methods) = match &decl.kind {
                DeclKind::Struct(st) => (st.name.as_str(), st.methods.as_slice()),
                DeclKind::Enum(e) => (e.name.as_str(), e.methods.as_slice()),
                DeclKind::Impl(i) => match i.target_ty.last_segment() {
                    Some(n) => (n, i.methods.as_slice()),
                    None => continue,
                },
                _ => continue,
            };
            let Some(id) = self.types.get_type_id(owner) else { continue };
            for m in methods.iter().filter(|m| !m.is_comptime) {
                let builds = self.types.literal_conversion_method() == Some(m.name.as_str())
                    && [false, true].into_iter().any(|float| self.types.builds_from_literal(&Type::Named(id), id, float));
                if builds {
                    self.errors.push(TypeError::LiteralConversionNotComptime {
                        ty: owner.to_string(),
                        method: m.name.clone(),
                        span: m.span,
                    });
                }
            }
        }
    }

    /// The field symbols of a C struct named in a namespace, following the
    /// typedef if there is one.
    ///
    /// `typedef struct tag { … } Alias;` registers the struct under `tag` and
    /// `Alias` beside it pointing at it, so a program that writes `c.Alias`
    /// lands on the alias and has to hop.
    fn c_struct_fields(
        &self,
        id: rask_resolve::SymbolId,
    ) -> Option<Vec<(String, rask_resolve::SymbolId)>> {
        use rask_resolve::SymbolKind;
        let sym = self.resolved.symbols.get(id)?;
        match &sym.kind {
            SymbolKind::Struct { fields } => Some(fields.clone()),
            SymbolKind::TypeAlias { target, .. } => {
                let target = target.name()?;
                self.resolved
                    .symbols
                    .iter()
                    .find(|s| s.name == target && matches!(s.kind, SymbolKind::Struct { .. }))
                    .and_then(|s| match &s.kind {
                        SymbolKind::Struct { fields } => Some(fields.clone()),
                        _ => None,
                    })
            }
            _ => None,
        }
    }

    pub(super) fn collect_type_declarations(&mut self, decls: &[Decl]) {
        self.types.declarations_settled = false;
        // `const W = 4` then `[i32; W]`, and `const TWICE = W * 2`. The length
        // has to be known before any declared type is parsed, so the consts
        // are folded here rather than where each is checked (#906). The fold is
        // the one the backends use for `comptime if`.
        //
        // Folded per package: a name in an initializer is the declaring
        // package's const, and liba's `LIMIT` is not the program's. Stdlib
        // code folds per file, over its own consts and the stdlib's public
        // ones: hex.rk's private `BUF` is not base64.rk's (#2944).
        fn const_decl<'a>(d: &&'a Decl) -> Option<&'a rask_ast::decl::ConstDecl> {
            match &d.kind {
                DeclKind::Const(c) => Some(c),
                _ => None,
            }
        }
        let mut by_package: std::collections::HashMap<Option<rask_resolve::PackageId>, Vec<&Decl>> =
            std::collections::HashMap::new();
        let mut by_stdlib_file: std::collections::BTreeMap<u16, Vec<&Decl>> = std::collections::BTreeMap::new();
        for d in decls.iter().filter(|d| matches!(d.kind, DeclKind::Const(_))) {
            if rask_stdlib::is_stdlib_span(d.span) {
                by_stdlib_file.entry(d.span.file_id).or_default().push(d);
            } else {
                let package = self.resolved.file_packages.get(&d.span.file_id).copied();
                by_package.entry(package).or_default().push(d);
            }
        }
        let stdlib_public: Vec<&Decl> = by_stdlib_file
            .values()
            .flatten()
            .copied()
            .filter(|d| const_decl(d).is_some_and(|c| c.is_pub))
            .collect();
        let groups = by_package.into_iter().map(|(package, group)| (package, group.clone(), group)).chain(
            by_stdlib_file.into_iter().map(|(file, own)| {
                let seen: Vec<&Decl> = stdlib_public
                    .iter()
                    .copied()
                    .filter(|d| d.span.file_id != file)
                    .chain(own.iter().copied())
                    .collect();
                (None, seen, own)
            }),
        );
        for (package, seen, own) in groups {
            let consts = seen.iter().filter_map(const_decl).map(|c| (c.name.as_str(), &c.init, c.ty.as_ref().and_then(|t| t.bare_name())));
            let facts = rask_ast::comptime_if::const_facts(consts);
            for d in own {
                if let (DeclKind::Const(c), Some(rask_ast::comptime_if::Fact::Int(n, _))) = (&d.kind, facts.get(d.name().unwrap_or_default())) {
                    self.types.register_const_int(package, d.span.file_id, d.id, c.name.clone(), *n);
                }
            }
        }
        // Transparent aliases first: a struct field or another declaration's
        // signature may name one declared further down, and resolving it
        // before the alias is in the table gives a type nobody declared.
        for decl in decls {
            if let DeclKind::TypeAlias(a) = &decl.kind {
                if a.is_transparent {
                    self.in_code_at(decl.span, |this| this.register_transparent_alias(a, decl));
                }
            }
        }
        for decl in decls {
            self.in_code_at(decl.span, |this| {
                let params = owner_type_params(&decl.kind, &this.types);
                this.with_type_params(params, |this| this.collect_type_declaration(decl));
            });
        }
        self.types.settle_package_aliases();
        // A field may name a type declared further down. While the
        // declarations were being registered that name had no entry yet and
        // resolved to a bare name, which the Copy rule can neither size nor
        // classify: `struct Rect { origin: Point }` above `struct Point` was
        // move-only, below it Copy. Every name has an entry now.
        for decl in decls {
            self.in_code_at(decl.span, |this| {
                let params = owner_type_params(&decl.kind, &this.types);
                this.with_type_params(params, |this| {
                    this.resolve_forward_field_types(decl);
                    // Only now does every type have an entry: a `Buf<N>`
                    // field above `struct Buf<comptime N: usize>`, or in
                    // another file, or a `Tree<N>` inside `Tree`, reads its
                    // `N` as a length.
                    match &decl.kind {
                        DeclKind::Struct(s) => this.check_param_kinds(&s.type_params, s.fields.iter().map(|f| &f.ty), decl.span),
                        DeclKind::Enum(e) => this.check_param_kinds(
                            &e.type_params,
                            e.variants.iter().flat_map(|v| &v.fields).map(|f| &f.ty),
                            decl.span,
                        ),
                        _ => {}
                    }
                });
                this.record_fn_bounds(decl);
            });
        }
        // Before anything is measured: a size walked through a type that
        // holds itself never settles.
        for decl in decls {
            self.in_code_at(decl.span, |this| {
                let params = owner_type_params(&decl.kind, &this.types);
                this.with_type_params(params, |this| this.reject_recursive_decl(decl));
            });
        }
        self.types.declarations_settled = true;
        self.type_conformance_methods(decls);
        for decl in decls {
            if let DeclKind::Impl(i) = &decl.kind {
                self.in_code_at(decl.span, |this| {
                    let params = owner_type_params(&decl.kind, &this.types);
                    this.with_type_params(params, |this| this.register_impl_methods(i, decl.id, decl.span));
                });
            }
        }
        // A method that calls an inferred-`mutate` one on `self` is `mutate`
        // too, and the callee may sit in a later `extend` block, so every
        // block is asked again until none changes. Each block names its
        // type the way its own package does: a library's `Bag` is not the
        // program's `Bag`.
        loop {
            let mut changed = false;
            for decl in decls {
                changed |= self.in_code_at(decl.span, |this| this.infer_self_mode_from_places(decl));
            }
            if !changed {
                break;
            }
        }
        // ER3/ER4: validate `T or E` in declared field/payload/target types now
        // that all `extend` methods are registered — an error type's `message()`
        // may be defined in an `extend` block declared after the type that uses it.
        let pending = std::mem::take(&mut self.pending_result_validations);
        for (ty, span) in pending {
            self.validate_result_types_in(&ty, span);
        }
        // PC2 for interface method signatures, which nothing checked (#1164). A
        // interface may name a type declared below it, so this waits until every
        // type is registered.
        self.per_decl(decls, Self::validate_interface_signature_names);
        self.propagate_resource_linearity();
        self.auto_derive_interfaces();
        self.write_derived_methods();

        // GC1/GC2: Pre-register type vars for functions with inferred params/returns
        self.per_decl(decls, Self::pre_register_inferred_fns);
    }

    /// Re-resolve a struct's fields or an enum's payloads now that every
    /// type is registered. Only a type that resolves now replaces what was
    /// recorded.
    fn resolve_forward_field_types(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Struct(s) => {
                let params: Vec<String> = s.type_params.iter().map(|p| p.name.clone()).collect();
                self.reread_own_methods(&s.name, &s.methods, &params);
            }
            DeclKind::Enum(e) => {
                let params: Vec<String> = e.type_params.iter().map(|p| p.name.clone()).collect();
                self.reread_own_methods(&e.name, &e.methods, &params);
            }
            _ => {}
        }
        let resolve = |types: &crate::TypeTable, fields: &[rask_ast::decl::Field]| -> Vec<Option<Type>> {
            fields.iter().map(|f| resolve_type_expr(&f.ty, types).ok()).collect()
        };
        // Every field type was read before its own declaration was in the
        // table: a name declared further down was left a bare name, and one
        // the stdlib also declares found the stdlib's (`d: Duration` above
        // the program's `struct Duration`). Whatever reads differently now
        // takes the new reading.
        // A field that would store its own type inline stays a name: the type
        // has no size, `reject_recursive_type` says so when the declaration is
        // checked, and until then every walk over the table has to end.
        // Layout answers that type a placeholder instead of walking the name
        // (#1973).
        let mut seen = Vec::new();
        let mut chain = Vec::new();
        let mut sizeless = None;
        let mut cycles = |types: &Self, new: &Type, owner| {
            seen.clear();
            chain.clear();
            let hit = types.reaches_inline(new, owner, &mut seen, &mut chain);
            if hit {
                sizeless = Some(owner);
            }
            hit
        };
        match &decl.kind {
            // An interface's methods were read before the interface itself was
            // in the table, so `any Shape` in `Shape`'s own `func copy(self) ->
            // any Shape` named no declaration, and no implementation's
            // `-> any Shape` matched it. The same for an interface named
            // further down. Every interface is registered now: read them again.
            DeclKind::Interface(t) => {
                let Some(id) = self.types.get_type_id(&t.name) else { return };
                let fresh = self.interface_method_signatures(t);
                if let Some(TypeDef::Interface { methods, .. }) = self.types.get_mut(id) {
                    *methods = fresh;
                }
            }
            DeclKind::Struct(s) if !s.attrs.iter().any(|a| a.is("binary")) => {
                let Some(id) = self.types.get_type_id(&s.name) else { return };
                let Some(TypeDef::Struct { fields, .. }) = self.types.get(id) else { return };
                let fresh: Vec<Option<Type>> = resolve(&self.types, &s.fields)
                    .into_iter()
                    .zip(fields)
                    .map(|(new, (_, old))| new.filter(|n| n != old && !cycles(self, n, id)))
                    .collect();
                if let Some(TypeDef::Struct { fields, .. }) = self.types.get_mut(id) {
                    for ((_, ty), new) in fields.iter_mut().zip(fresh) {
                        if let Some(new) = new {
                            *ty = new;
                        }
                    }
                }
            }
            DeclKind::Enum(e) => {
                let Some(id) = self.types.get_type_id(&e.name) else { return };
                let Some(TypeDef::Enum { variants, .. }) = self.types.get(id) else { return };
                let fresh: Vec<Vec<Option<Type>>> = e
                    .variants
                    .iter()
                    .zip(variants)
                    .map(|(v, (_, old))| {
                        resolve(&self.types, &v.fields)
                            .into_iter()
                            .zip(old)
                            .map(|(new, old)| new.filter(|n| n != old && !cycles(self, n, id)))
                            .collect()
                    })
                    .collect();
                if let Some(TypeDef::Enum { variants, .. }) = self.types.get_mut(id) {
                    for ((_, payload), new) in variants.iter_mut().zip(fresh) {
                        for (ty, new) in payload.iter_mut().zip(new) {
                            if let Some(new) = new {
                                *ty = new;
                            }
                        }
                    }
                }
            }
            DeclKind::TypeAlias(a) if !a.is_transparent => {
                let Some(id) = self.types.get_type_id(&a.name) else { return };
                let Some(TypeDef::NominalAlias { underlying: old, .. }) = self.types.get(id) else { return };
                let fresh = resolve_type_expr(&a.target, &self.types)
                    .ok()
                    .filter(|n| n != old && !cycles(self, n, id));
                if let (Some(new), Some(TypeDef::NominalAlias { underlying, .. })) = (fresh, self.types.get_mut(id)) {
                    *underlying = new;
                }
            }
            _ => {}
        }
        if let Some(id) = sizeless {
            self.types.sizeless.insert(id);
        }
    }

    /// Read a struct's or enum's own methods again, now that every type is
    /// in the table. The first read came before the type itself was there:
    /// `Cat.named(…) -> Cat` kept the bare name `Cat`, and in a program's
    /// `struct Shared`, `func new(v: i64) -> Shared` found the stdlib's
    /// `Shared` instead of the one being declared.
    fn reread_own_methods(&mut self, name: &str, decls: &[FnDecl], params: &[String]) {
        let Some(id) = self.types.get_type_id(name) else { return };
        let fresh: Vec<MethodSig> = decls
            .iter()
            .map(|m| self.method_signature(m, params, &Self::named_all(params), params))
            .collect();
        let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) = self.types.get_mut(id) else { return };
        for (m, new) in methods.iter_mut().zip(fresh) {
            for ((ty, _), (n, _)) in m.params.iter_mut().zip(new.params) {
                *ty = n;
            }
            m.ret = new.ret;
        }
    }

    /// #314: a generic function's bounds, for its call sites to check each
    /// type argument against. Each interface is pinned to the declaration
    /// its own package means: a call from a package with an interface of
    /// the same name must not read `T: Show` as its own `Show`. Run once
    /// every type is registered, so a bound may name one declared below.
    fn record_fn_bounds(&mut self, decl: &Decl) {
        let DeclKind::Fn(f) = &decl.kind else { return };
        let Some(&sym_id) = self.resolved.decl_symbols.get(&decl.id) else { return };
        if f.attrs.iter().any(|a| a.is("lanewise")) {
            self.lanewise_fns.insert(sym_id);
        }
        let params = signature_type_param_names(f);
        let bounds: std::collections::HashMap<String, Vec<TypeExpr>> = f
            .type_params
            .iter()
            .filter(|tp| !tp.bounds.is_empty())
            .map(|tp| (tp.name.clone(), tp.bound_types().iter().map(|b| self.types.pin_declared(b, &params)).collect()))
            .collect();
        if !bounds.is_empty() {
            self.fn_type_param_bounds.insert(sym_id, bounds);
        }
    }

    /// Register one type declaration, with its own type parameters in scope.
    fn collect_type_declaration(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Struct(s) => {
                self.check_declared_type_name(&s.name, "struct", decl.span, s.fields.is_empty());
                let id = self.register_struct(s);
                if s.type_params.is_empty() {
                    self.pending_value_sizes.push((Type::Named(id), decl.span, self.types.type_params_in_scope()));
                }
                self.types.record_declared_type(decl.id, id);
                self.types.record_param_bounds(id, &s.type_params);
                self.types.record_method_decl(id, decl.id);
                self.types.record_declared_at(id, decl.span, self.type_owner(decl.span));
            }
            DeclKind::Enum(e) => {
                self.check_declared_type_name(&e.name, "enum", decl.span, false);
                let id = self.register_enum(e, decl.span);
                if e.type_params.is_empty() {
                    self.pending_value_sizes.push((Type::Named(id), decl.span, self.types.type_params_in_scope()));
                }
                self.types.record_declared_type(decl.id, id);
                self.types.record_param_bounds(id, &e.type_params);
                self.types.record_method_decl(id, decl.id);
                self.types.record_declared_at(id, decl.span, self.type_owner(decl.span));
            }
            DeclKind::Interface(t) => {
                self.check_declared_type_name(&t.name, "interface", decl.span, false);
                // DT1: shape-matching stops at the package boundary
                if t.is_pub && t.is_duck {
                    self.errors.push(TypeError::PublicDuckInterface {
                        name: t.name.clone(),
                        span: decl.span,
                    });
                }
                let id = self.register_interface(t);
                if rask_ast::attr::has(&t.attrs, "resource") {
                    self.pending_resource_interfaces.push((id, decl.span));
                }
                self.types.record_declared_type(decl.id, id);
            }
            DeclKind::Union(u) => {
                self.check_declared_type_name(&u.name, "union", decl.span, false);
                let id = self.register_union(u);
                self.pending_value_sizes.push((Type::Named(id), decl.span, self.types.type_params_in_scope()));
                self.types.record_declared_type(decl.id, id);
            }
            // AN6: annotations register as nominal struct types so
            // `field.has<validate>()` can name them as type arguments.
            // The restricted shape (AN1) is enforced in annotations.rs.
            DeclKind::Annotation(a) => {
                self.check_declared_type_name(&a.name, "annotation", decl.span, false);
                let s = rask_ast::decl::StructDecl {
                    name: a.name.clone(),
                    type_params: vec![],
                    fields: a.fields.clone(),
                    methods: vec![],
                    is_pub: a.is_pub,
                    attrs: vec![],
                    doc: a.doc.clone(), name_span: rask_ast::Span::new(0, 0)
                };
                let id = self.register_struct(&s);
                self.types.record_method_decl(id, decl.id);
                self.types.record_annotation(id, decl.id);
            }
            DeclKind::TypeAlias(a) => {
                self.check_declared_type_name(&a.name, "type alias", decl.span, false);
                self.register_type_alias(a, decl.span);
                // A nominal type (`type MyDoc = interfacepkg.Doc`) belongs to
                // whoever wrote it, which is what makes it XC1's way out.
                if let Some(id) = self.types.get_type_id(&a.name) {
                    self.types.record_declared_at(id, decl.span, self.type_owner(decl.span));
                    if !a.is_transparent {
                        self.types.record_declared_type(decl.id, id);
                        self.types.record_param_bounds(id, &a.type_params);
                    }
                }
            }
            DeclKind::Fn(f) => {
                if f.params.iter().any(|p| p.default.is_some()) {
                    if let Some(&sym_id) = self.resolved.decl_symbols.get(&decl.id) {
                        let defaults = f
                            .params
                            .iter()
                            .filter(|p| p.name != "self")
                            .map(|p| p.default.clone())
                            .collect();
                        self.fn_defaults.insert(sym_id, defaults);
                    }
                }
                // PC1: explicit <T> declarations plus implicit single-letter
                // type params from the signature.
                let type_param_names = signature_type_param_names(f);
                if !type_param_names.is_empty() {
                    if let Some(&sym_id) = self.resolved.decl_symbols.get(&decl.id) {
                        self.fn_type_params.insert(sym_id, type_param_names);
                        let comptime: Vec<String> =
                            f.type_params.iter().filter(|p| p.is_comptime).map(|p| p.name.clone()).collect();
                        if !comptime.is_empty() {
                            self.fn_comptime_params.insert(sym_id, comptime);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Create fresh type vars for functions with omitted parameter types or return types.
    /// Stores them in `symbol_types` (for callers) and `inferred_fn_types` (for check_fn).
    fn pre_register_inferred_fns(&mut self, decls: &[Decl]) {
        for decl in decls {
            // Methods have no symbol of their own; only a free function's
            // callers read `symbol_types`.
            let (fns, sym): (Vec<&FnDecl>, Option<rask_resolve::SymbolId>) = match &decl.kind {
                DeclKind::Fn(f) => (vec![f], self.resolved.decl_symbols.get(&decl.id).copied()),
                DeclKind::Struct(s) => (s.methods.iter().collect(), None),
                DeclKind::Enum(e) => (e.methods.iter().collect(), None),
                _ => continue,
            };
            for f in fns {
                if self.gradual.typed_by_conformance.contains(&f.id) {
                    continue;
                }
                let has_inferred_params = f.params.iter().any(|p| p.name != "self" && p.ty.is_none());
                let inferred_error_ok = match &f.ret_ty {
                    Some(TypeExpr::Result { ok, err }) if err.is_name("_") => Some(ok.as_ref()),
                    _ => None,
                };
                let has_inferred_error = inferred_error_ok.is_some();
                // A body has to *say* what it returns for there to be
                // anything to infer. `todo()` leaves the function for certain
                // and says nothing, so a `func record(…) { todo() }` got a
                // fresh variable for its return that nothing ever solved.
                let has_inferred_return = self.return_is_inferred(f) || has_inferred_error;
                if !has_inferred_params && !has_inferred_return {
                    continue;
                }

                let (param_vars, ret_ty) = self.inferred_fn_signature(f);
                let param_types = f
                    .params
                    .iter()
                    .filter(|p| p.name != "self")
                    .zip(&param_vars)
                    .map(|(p, (_, ty))| rask_types::FnParam { mode: ParamMode::from_flags(p.is_take, p.is_mutate), ty: ty.clone() })
                    .collect();

                // Register in symbol_types so callers see the right type.
                if let Some(sym_id) = sym {
                    self.symbol_types.insert(sym_id, Type::Fn {
                        params: param_types,
                        ret: Box::new(ret_ty.clone()),
                    });
                }

                // Store for check_fn to reuse
                self.inferred_fn_types.insert(f.id, (param_vars, ret_ty));
            }
        }
    }

    /// The signature of a function whose parameter or return types are
    /// left to inference: a fresh variable for each one not written.
    ///
    /// The written parts are read with the function's own type parameters
    /// in scope: `[i64; N]` under `comptime N` is an array of `N`, not an
    /// unknown length, and a call binds `N` from its argument.
    pub(super) fn inferred_fn_signature(&mut self, f: &FnDecl) -> (Vec<(String, Type)>, Type) {
        self.with_fn_type_params(f, |this| this.inferred_fn_signature_scoped(f))
    }

    fn inferred_fn_signature_scoped(&mut self, f: &FnDecl) -> (Vec<(String, Type)>, Type) {
        let inferred_error_ok = match &f.ret_ty {
            Some(TypeExpr::Result { ok, err }) if err.is_name("_") => Some(ok.as_ref()),
            _ => None,
        };
        let has_inferred_return = self.return_is_inferred(f);
        let mut param_vars = Vec::new();
        for p in &f.params {
            if p.name == "self" {
                continue;
            }
            let ty = match &p.ty {
                None => self.ctx.fresh_var(),
                Some(t) => resolve_type_expr(t, &self.types).unwrap_or(Type::Error),
            };
            param_vars.push((p.name.clone(), ty));
        }
        let ret_ty = if let Some(ok) = inferred_error_ok {
            // `Config or _` → Result { ok: Config, err: fresh_var }
            let ok_ty = resolve_type_expr(ok, &self.types).unwrap_or(Type::Error);
            Type::Result { ok: Box::new(ok_ty), err: Box::new(self.ctx.fresh_var()) }
        } else if has_inferred_return && !Self::body_returns_a_value(&f.body) {
            // GC7: only `try` says anything, so this is `void or _`: the
            // success side is `void`, the error union comes from the body.
            // A `try` on an optional then has nowhere to send its `none`,
            // as `void?` is no type.
            Type::Result { ok: Box::new(Type::Unit), err: Box::new(self.ctx.fresh_var()) }
        } else if has_inferred_return && Self::body_propagates(&f.body) {
            // GC7 with a returned value too: `T or E`, both sides open. Left
            // as one variable, the first `return n * 2` made it `i64`, the
            // collected errors had nowhere to go, and a failing `try` handed
            // the caller garbage (#2886).
            Type::Result { ok: Box::new(self.ctx.fresh_var()), err: Box::new(self.ctx.fresh_var()) }
        } else if has_inferred_return {
            self.ctx.fresh_var()
        } else if let Some(t) = &f.ret_ty {
            resolve_type_expr(t, &self.types).unwrap_or(Type::Error)
        } else {
            Type::Unit
        };
        (param_vars, ret_ty)
    }

    /// PC3: single uppercase letters are reserved for type parameters —
    /// declaring a concrete type with one would make signatures ambiguous.
    /// E19/E21: serialization annotations the compiler has to be able to act on.
    ///
    /// `@rename` takes a string literal and `@default` a comptime expression,
    /// both checked here rather than at the encode site — an annotation the
    /// compiler silently ignores is worse than one it rejects, because the wire
    /// format then differs from what the source says.
    ///
    /// `@skip` is the old spelling of `@no_serialize`. It's recognized only to
    /// say so: left alone it reads as "excluded" and serializes the field.
    fn check_field_annotations(&mut self, s: &rask_ast::decl::StructDecl) {
        use rask_ast::decl::field_attrs;
        for field in &s.fields {
            if field_attrs::uses_old_skip(&field.attrs) {
                self.errors.push(TypeError::BadFieldAnnotation {
                    attr: "skip".to_string(),
                    field: field.name.clone(),
                    problem: "skip from what? the name didn't say, so it was renamed"
                        .to_string(),
                    fix: "@no_serialize".to_string(),
                    span: field.name_span,
                });
            }
            for attr in field.attrs.iter().filter(|a| a.is("rename")) {
                let names_a_key = attr.positional().is_some_and(|v| v.string().is_some());
                if !names_a_key {
                    self.errors.push(TypeError::BadFieldAnnotation {
                        attr: "rename".to_string(),
                        field: field.name.clone(),
                        problem: "the serialized key has to be a string literal"
                            .to_string(),
                        fix: format!("@rename(\"{}\")", field.name),
                        span: field.name_span,
                    });
                }
            }
        }
    }

    /// G1: every bound and `implements` header names an interface that exists,
    /// checked once at the declaration. A typo in `func show<T: Printabel>`
    /// used to surface at each call, and with no caller, nowhere (#1483). The
    /// call-site check leaves these names alone.
    pub(super) fn check_bound_names(&mut self, decls: &[Decl]) {
        for decl in decls {
            match &decl.kind {
                DeclKind::Fn(f) => self.check_fn_bound_names(f),
                DeclKind::Struct(s) => {
                    self.check_param_bound_names(&s.type_params);
                    s.methods.iter().for_each(|m| self.check_fn_bound_names(m));
                }
                DeclKind::Enum(e) => {
                    self.check_param_bound_names(&e.type_params);
                    e.methods.iter().for_each(|m| self.check_fn_bound_names(m));
                }
                DeclKind::Impl(i) => {
                    if let Some(interface) = &i.interface {
                        self.check_interface_named(interface, decl.span);
                    }
                    self.check_param_bound_names(&i.where_bounds);
                    i.methods.iter().for_each(|m| self.check_fn_bound_names(m));
                }
                DeclKind::Interface(d) => {
                    self.check_param_bound_names(&d.type_params);
                    for parent in &d.super_interfaces {
                        self.check_interface_named(parent, decl.span);
                    }
                    for a in &d.assoc_types {
                        for b in &a.bounds {
                            self.check_interface_named(&b.ty, b.span);
                        }
                    }
                    d.methods.iter().for_each(|m| self.check_fn_bound_names(m));
                }
                // `type Id = i64 implements Bogus`: nothing else reads the
                // list's names, so an unknown one compiled silently (#2717).
                DeclKind::TypeAlias(a) => {
                    self.check_param_bound_names(&a.type_params);
                    for interface in &a.with_interfaces {
                        self.check_interface_named(interface, decl.span);
                    }
                }
                _ => {}
            }
        }
    }

    /// A type's name where a value goes: `let w = Point`. A type name is a
    /// receiver (`Point.new()`, `Color.Red`) or a constructor (`Point(x: 1)`),
    /// never a value of its own, and lowering had nothing to give it
    /// ("unresolved variable `Point`") (#1726). The same holds for one named
    /// through its module, `io.IoError`.
    pub(super) fn check_type_names_as_values(&mut self, decls: &[Decl]) {
        use rask_ast::expr::{Expr, ExprKind};
        use rask_resolve::SymbolKind;
        let mut exprs: Vec<&Expr> = Vec::new();
        rask_ast::visit::walk_decls(decls, &mut |e| exprs.push(e));
        let mut named_by_parent = std::collections::HashSet::new();
        for e in &exprs {
            match &e.kind {
                ExprKind::MethodCall { object, .. }
                | ExprKind::Field { object, .. }
                | ExprKind::OptionalField { object, .. }
                | ExprKind::DynamicField { object, .. } => {
                    named_by_parent.insert(object.id);
                }
                ExprKind::Call { func, .. } => {
                    named_by_parent.insert(func.id);
                }
                ExprKind::Spawn { receiver: Some(receiver), .. } => {
                    named_by_parent.insert(receiver.id);
                }
                _ => {}
            }
        }
        for e in exprs {
            if named_by_parent.contains(&e.id) {
                continue;
            }
            // `io.IoError` names the type through its module, and the resolver
            // points the whole node at the type.
            let name = match &e.kind {
                ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => name.clone(),
                ExprKind::Field { object, field, .. } => {
                    let through_module = self
                        .resolved
                        .resolutions
                        .get(&object.id)
                        .and_then(|id| self.resolved.symbols.get(*id))
                        .is_some_and(|sym| {
                            matches!(sym.kind, SymbolKind::BuiltinModule { .. } | SymbolKind::ExternalPackage { .. })
                        });
                    match object.name() {
                        Some(module) if through_module => format!("{module}.{field}"),
                        _ => continue,
                    }
                }
                _ => continue,
            };
            let Some(sym) = self.resolved.resolutions.get(&e.id).and_then(|id| self.resolved.symbols.get(*id)) else {
                continue;
            };
            if matches!(
                sym.kind,
                SymbolKind::Struct { .. }
                    | SymbolKind::Enum { .. }
                    | SymbolKind::Interface { .. }
                    | SymbolKind::TypeAlias { .. }
                    | SymbolKind::BuiltinType { .. }
            ) {
                self.errors.push(TypeError::TypeNameAsValue { name, span: e.span });
            }
        }
    }

    /// type.overflow/CT1: arithmetic made only of integer literals is worked
    /// out here, each step at the type the checker gave it, and a step that
    /// doesn't fit is an error rather than a run-time panic. One error per
    /// expression: the first step that overflows.
    pub(super) fn check_constant_overflow(&mut self, decls: &[Decl]) {
        use rask_ast::expr::{Expr, ExprKind};
        let mut calls: Vec<&Expr> = Vec::new();
        let mut inner = std::collections::HashSet::new();
        rask_ast::visit::walk_decls(decls, &mut |e| {
            if let ExprKind::MethodCall { object, args, .. } = &e.kind {
                if self.operator_calls.contains(&e.id) {
                    inner.insert(object.id);
                    inner.extend(args.iter().map(|a| a.expr.id));
                    calls.push(e);
                }
            }
        });
        for e in calls {
            if !inner.contains(&e.id) {
                let _ = self.fold_literal_arithmetic(e);
            }
        }
    }

    /// The value of literal-only integer arithmetic. `Ok(None)` when it isn't
    /// that, `Err` once a step overflowed (already reported). Operators reach
    /// here as the method calls desugaring made of them.
    fn fold_literal_arithmetic(&mut self, e: &rask_ast::expr::Expr) -> Result<Option<i128>, ()> {
        use rask_ast::expr::ExprKind;
        let v = match &e.kind {
            // A literal that doesn't fit already has its own error.
            ExprKind::Int(n, _) => {
                let fits = self.int_range_at(e.id).is_some_and(|(_, (min, max))| {
                    if *n < 0 { min <= *n } else { (*n as u128) <= max }
                });
                return Ok(fits.then_some(*n));
            }
            ExprKind::MethodCall { object, method, args, .. } if self.operator_calls.contains(&e.id) => {
                let Some(l) = self.fold_literal_arithmetic(object)? else { return Ok(None) };
                let r = match args.as_slice() {
                    [] => None,
                    [a] => match self.fold_literal_arithmetic(&a.expr)? {
                        Some(r) => Some(r),
                        None => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                let v = match (method.as_str(), r) {
                    ("neg", None) => l.checked_neg(),
                    ("add", Some(r)) => l.checked_add(r),
                    ("sub", Some(r)) => l.checked_sub(r),
                    ("mul", Some(r)) => l.checked_mul(r),
                    ("div", Some(r)) if r != 0 => l.checked_div(r),
                    ("rem", Some(r)) if r != 0 => l.checked_rem(r),
                    _ => return Ok(None),
                };
                match v {
                    Some(v) => v,
                    // Literals that fit their type and still overflow 128
                    // bits can only be at `i128` (u128 isn't worked out).
                    None => {
                        let Some((ty, (min, max))) = self.int_range_at(e.id) else { return Ok(None) };
                        self.errors.push(TypeError::ConstantOverflow {
                            value: None,
                            ty,
                            min: min.to_string(),
                            max: max.to_string(),
                            span: e.span,
                        });
                        return Err(());
                    }
                }
            }
            _ => return Ok(None),
        };
        let Some((ty, (min, max))) = self.int_range_at(e.id) else { return Ok(None) };
        let fits = if v < 0 { min <= v } else { (v as u128) <= max };
        if !fits {
            self.errors.push(TypeError::ConstantOverflow {
                value: Some(v.to_string()),
                ty,
                min: min.to_string(),
                max: max.to_string(),
                span: e.span,
            });
            return Err(());
        }
        Ok(Some(v))
    }

    /// The integer type the checker gave `node`, and its range. A u128
    /// literal past i128::MAX arrives as a bit pattern, so 128-bit unsigned
    /// isn't worked out at all.
    fn int_range_at(&self, node: rask_ast::NodeId) -> Option<(Type, (i128, u128))> {
        let ty = self.ctx.apply(self.node_types.get(&node)?);
        if matches!(ty, Type::U128) {
            return None;
        }
        let range = super::check_expr::int_range(&ty, self.types.target())?;
        Some((ty, range))
    }

    fn check_fn_bound_names(&mut self, f: &FnDecl) {
        self.check_param_bound_names(&f.type_params);
    }

    fn check_param_bound_names(&mut self, params: &[rask_ast::decl::TypeParam]) {
        for b in params.iter().flat_map(|p| &p.bounds) {
            self.check_interface_named(&b.ty, b.span);
        }
    }

    pub(super) fn check_interface_named(&mut self, interface: &TypeExpr, span: Span) {
        if !matches!(interface, TypeExpr::Named { .. }) {
            return;
        }
        if crate::interfaces::InterfaceChecker::new(&self.types).names_an_interface(interface) {
            return;
        }
        self.errors.push(TypeError::NoSuchInterface {
            interface_name: interface.name().unwrap_or_default(),
            known: self.declared_interface_names(),
            span,
        });
    }

    fn check_declared_type_name(&mut self, name: &str, kind: &str, span: Span, namespace: bool) {
        // A type starts with a capital, which is what makes `Name(…)` read as
        // building one and `name(…)` as a call. A struct with no fields is a
        // namespace (`struct net { }`), never built; a C struct keeps the
        // header's spelling; an annotation is `@name`, not a type anyone
        // builds.
        let compiler_provided = self.types.stdlib_mode || name.contains('.') || kind == "annotation";
        if !compiler_provided && !namespace && !name.starts_with(|c: char| c.is_ascii_uppercase()) {
            self.errors.push(TypeError::LowercaseTypeName {
                name: name.to_string(),
                kind: kind.to_string(),
                span,
            });
        }
        if is_type_param_name(name) {
            self.errors.push(TypeError::SingleLetterTypeName {
                name: name.to_string(),
                kind: kind.to_string(),
                span,
            });
        }
    }

    /// AT1: does this interface (by its written reference) declare `assoc`?
    fn interface_declares_assoc(&self, interface_ref: &TypeExpr, assoc: &str) -> bool {
        matches!(
            self.types.interface_decl(interface_ref).and_then(|id| self.types.get(id)),
            Some(TypeDef::Interface { assoc_types, .. }) if assoc_types.iter().any(|a| a.name == assoc)
        )
    }

    /// GT2/GT4: does a written interface reference give each parameter an argument
    /// (or leave one that has a default)? Reports and returns false if not.
    fn check_interface_arity(&mut self, interface_ref: &TypeExpr, span: rask_ast::Span) -> bool {
        let Some(TypeDef::Interface { type_params, .. }) =
            self.types.interface_decl(interface_ref).and_then(|id| self.types.get(id))
        else {
            return true;
        };
        if type_params.is_empty() {
            return true;
        }
        let params: Vec<String> = type_params.iter().map(|p| p.name.clone()).collect();
        let required = type_params.iter().filter(|p| p.default.is_none()).count();
        let found = interface_ref.args().len();
        if found >= required && found <= type_params.len() {
            return true;
        }
        self.errors.push(TypeError::TypeArgCount {
            name: interface_ref.name().unwrap_or_default(),
            expected: if found > type_params.len() { type_params.len() } else { required },
            params,
            found,
            site: super::errors::TypeArgSite::Interface,
            span,
        });
        false
    }

    /// MN1/MN3: two conformances of one generic interface to one type each ask for
    /// a method of the same name. When the signatures differ there is no one
    /// `m.render(x)` to resolve to — MIR picks the first by name and runs its
    /// body on the other's argument, which segfaults rather than failing to
    /// compile.
    ///
    /// The operator interfaces are the exception, and the reason this rule always
    /// named them: `type.operator-resolution/OR1` resolves `Mul<f64>` against
    /// `Mul<Meters>` from the argument's type, and each conformance's `mul` is
    /// filed under the applied argument so the two bodies keep separate
    /// symbols. Every other generic interface still has only the name to go on.
    /// OR6: the table entry an `extend` block's methods and conformances go
    /// under. A struct or enum answers with its own id, a primitive with its
    /// stand-in — `f64 implements Mul<Meters>` has to land somewhere.
    pub(super) fn impl_target_id(&self, target_ty: &TypeExpr) -> Option<rask_types::TypeId> {
        let base = target_ty.name()?;
        self.types
            .get_type_id(&base)
            .or_else(|| self.types.primitive_id(&base))
            .or_else(|| self.types.lanes_block_id(&base))
    }

    /// CD2: an `implements` block holds only what the interface declares. A
    /// method it never asked for is a plain method and belongs in `extend T { }`.
    /// An unknown interface is reported elsewhere, so nothing is said here.
    fn check_block_is_the_contract(&mut self, i: &ImplDecl) {
        let Some(interface) = &i.interface else { return };
        let interface_name = interface.name().unwrap_or_default();
        let allowed = {
            let checker = crate::interfaces::InterfaceChecker::new(&self.types);
            checker.declared_method_names(interface)
        };
        let Some(mut allowed) = allowed else { return };
        // E12b: `Decode` and `Encode` have nothing required, but a block may
        // hold the type's own `decode` or `encode`. The signature varies with
        // the type, which an interface can't say, so the checker validates it
        // (`check_custom_wire`).
        match interface_name.as_str() {
            "Decode" => {
                allowed.push("decode".to_string());
                allowed.push(rask_ast::decl::field_attrs::DECODE_ADAPTER.to_string());
            }
            "Encode" => {
                allowed.push("encode".to_string());
                allowed.push(rask_ast::decl::field_attrs::ENCODE_ADAPTER.to_string());
            }
            _ => {}
        }
        for m in &i.methods {
            if !allowed.iter().any(|a| a == &m.name) {
                self.errors.push(TypeError::MethodOutsideInterface {
                    ty: i.target_ty.to_string(),
                    interface_name: interface_name.clone(),
                    method: m.name.clone(),
                    span: m.span,
                });
            }
        }
    }

    /// Which of the two wire methods a conformance block may hold: `Decode`'s
    /// `decode`, `Encode`'s `encode` (std.encoding/E12b).
    fn wire_hook_of(&self, interface: &TypeExpr) -> Option<super::WireHook> {
        match self.types.interface_name(interface).as_str() {
            "Decode" => Some(super::WireHook::Decode),
            "Encode" => Some(super::WireHook::Encode),
            _ => None,
        }
    }

    /// E12b: is this `decode` something a decoder can call? A static function
    /// of one plain parameter returning `Self or E`. What it reads and what it
    /// rejects with are the parameter's type and the `E`; whether those are
    /// `Decode` and `Error` is the check pass's question, once every type is in.
    fn custom_decode_of(
        &self,
        type_id: rask_types::TypeId,
        decl: rask_ast::NodeId,
        sig: &rask_types::MethodSig,
    ) -> Result<super::CustomDecode, super::WireHookProblem> {
        use super::WireHookProblem as P;
        if sig.self_param != rask_types::SelfParam::None {
            return Err(P::TakesSelf);
        }
        let [(wire, mode)] = sig.params.as_slice() else {
            return Err(P::ParamCount(sig.params.len()));
        };
        if *mode != rask_ast::ty::ParamMode::Borrow {
            return Err(P::NotPlain { wire: Some(self.types.display_type(wire)) });
        }
        let Type::Result { ok, err } = &sig.ret else {
            return Err(P::Returns { found: self.types.display_type(&sig.ret) });
        };
        if matches!(**err, Type::None) || !self.types.names_type(ok, type_id) {
            return Err(P::Returns { found: self.types.display_type(&sig.ret) });
        }
        Ok(super::CustomDecode { wire: wire.clone(), err: (**err).clone(), decl })
    }

    /// E12b: the same for `encode`: a method with a plain `self` and nothing
    /// else, returning the type that is written in its place. It can't fail,
    /// since writing a value out can't make an invalid one, so a `T or E` is
    /// not a wire type.
    fn custom_encode_of(
        &self,
        decl: rask_ast::NodeId,
        sig: &rask_types::MethodSig,
    ) -> Result<super::CustomEncode, super::WireHookProblem> {
        use super::WireHookProblem as P;
        match sig.self_param {
            rask_types::SelfParam::None => return Err(P::NeedsSelf),
            rask_types::SelfParam::Value => {}
            _ => return Err(P::NotPlain { wire: None }),
        }
        if !sig.params.is_empty() {
            return Err(P::ParamCount(sig.params.len()));
        }
        let fails = matches!(&sig.ret, Type::Result { err, .. } if !matches!(**err, Type::None));
        if fails || matches!(sig.ret, Type::Unit | Type::Never) {
            return Err(P::Returns { found: self.types.display_type(&sig.ret) });
        }
        Ok(super::CustomEncode { wire: sig.ret.clone(), decl })
    }

    /// E12b: report a `decode` or `encode` that is the wrong shape, or goes
    /// through a type that can't be read or written, or goes round in a circle.
    /// One that isn't usable is taken back out of the table, and its adapter
    /// isn't checked: the adapter only repeats the problem, in code the author
    /// never wrote.
    ///
    /// A rejection type with no `message()` isn't reported here: the signature
    /// itself says so (E0344), once.
    ///
    /// Answers whether the block's adapter should be checked.
    fn check_custom_wire(&mut self, i: &ImplDecl) -> bool {
        let Some(interface) = &i.interface else { return true };
        let Some(hook) = self.wire_hook_of(interface) else { return true };
        let Some(m) = i.methods.iter().find(|m| m.name == hook.method()) else { return true };
        let Some(type_id) = self.impl_target_id(&i.target_ty) else { return true };
        let problem = self.custom_wire_problem(i, m, type_id, hook);
        let Some(problem) = problem else { return true };
        if let Some(problem) = problem {
            self.errors.push(TypeError::BadCustomWire { ty: i.target_ty.to_string(), hook, problem, span: m.span });
        }
        match hook {
            super::WireHook::Decode => _ = self.types.custom_decodes.remove(&type_id),
            super::WireHook::Encode => _ = self.types.custom_encodes.remove(&type_id),
        }
        false
    }

    /// `None` when the method is fine, `Some(None)` when it isn't and the
    /// error is reported elsewhere, `Some(Some(_))` when it isn't and this says why.
    fn custom_wire_problem(
        &self,
        i: &ImplDecl,
        m: &FnDecl,
        type_id: rask_types::TypeId,
        hook: super::WireHook,
    ) -> Option<Option<super::WireHookProblem>> {
        use super::WireHookProblem as P;
        let generic = !i.target_ty.args().is_empty()
            || self.types.get(type_id).is_some_and(|d| !d.type_params().is_empty());
        if generic {
            return Some(Some(P::GenericType));
        }
        // Read back off the table: the signature as registered, `Self` resolved.
        let sig = match self.types.get(type_id) {
            Some(TypeDef::Struct { methods, .. }) | Some(TypeDef::Enum { methods, .. }) => {
                methods.iter().find(|s| s.decl == Some(m.id)).cloned()
            }
            _ => None,
        }?;
        match hook {
            super::WireHook::Decode => {
                let custom = match self.custom_decode_of(type_id, m.id, &sig) {
                    Ok(custom) => custom,
                    Err(problem) => return Some(Some(problem)),
                };
                if self.types.decodes_through(&custom.wire, type_id) {
                    return Some(Some(P::ChainsBack));
                }
                let mut decode = crate::interfaces::InterfaceChecker::for_decode(&self.types);
                if decode.check_satisfies(&custom.wire, &TypeExpr::named("Decode"), m.span).is_err() {
                    let wire = self.types.display_type(&custom.wire);
                    return Some(Some(P::WireNotCodable { wire }));
                }
                // A union of errors is an error: its `message()` is the member's.
                let members = match &custom.err {
                    Type::Union(parts) => parts.clone(),
                    one => vec![one.clone()],
                };
                let mut plain = crate::interfaces::InterfaceChecker::new(&self.types);
                let all_errors = members
                    .iter()
                    .all(|e| plain.check_satisfies(e, &TypeExpr::named("Error"), m.span).is_ok());
                (!all_errors).then_some(None)
            }
            super::WireHook::Encode => {
                let custom = match self.custom_encode_of(m.id, &sig) {
                    Ok(custom) => custom,
                    Err(problem) => return Some(Some(problem)),
                };
                if self.types.encodes_through(&custom.wire, type_id) {
                    return Some(Some(P::ChainsBack));
                }
                let mut encode = crate::interfaces::InterfaceChecker::for_encode(&self.types);
                if encode.check_satisfies(&custom.wire, &TypeExpr::named("Encode"), m.span).is_err() {
                    let wire = self.types.display_type(&custom.wire);
                    return Some(Some(P::WireNotCodable { wire }));
                }
                None
            }
        }
    }

    fn check_overlapping_conformances(&mut self, i: &ImplDecl, span: rask_ast::Span) {
        // MN3: two conformances of one interface whose methods of one name
        // take the same arguments is an error: a call picks between them by
        // its arguments (GT7) and has nothing to go on. The way out is a
        // nominal type of its own.
        let Some(type_id) = self.impl_target_id(&i.target_ty) else {
            return;
        };
        let self_ty = match self.resolve_impl_self_type(&i.target_ty) {
            Some(t) => t,
            None => return,
        };
        let Some(interface) = &i.interface else { return };
        let base = self.types.interface_name(interface);
        let interface_ref = interface;
        if rask_stdlib::operators::operator_interface_method(&base).is_some() {
            return;
        }
        let siblings: Vec<TypeExpr> = self
            .types
            .applied_conformances(type_id, &self.types.written_interface_ident(interface))
            .into_iter()
            .filter(|k| !self.same_applied_interface(k, interface_ref, &i.target_ty))
            .collect();
        for other in siblings {
            // Report once, on whichever block comes later — the first one
            // was fine on its own, the second is what made the name
            // ambiguous.
            let mine = self.types.conformance_span(type_id, interface_ref);
            let theirs = self.types.conformance_span(type_id, &other);
            if let (Some(mine), Some(theirs)) = (mine, theirs) {
                if mine.start < theirs.start {
                    return;
                }
            }
            let mut clash = None;
            {
                let checker = crate::interfaces::InterfaceChecker::new(&self.types);
                let mine = checker.required_signatures(&self_ty, interface_ref);
                let theirs = checker.required_signatures(&self_ty, &other);
                for a in &mine {
                    if let Some(b) = theirs.iter().find(|b| b.name == a.name) {
                        // Could the two take the same arguments for some
                        // instantiation? A type parameter matches anything:
                        // `Render<T>` and `Render<Html>` on `Boxed<T>` meet at
                        // `Boxed<Html>`.
                        let mut bound = std::collections::HashMap::new();
                        let params: Vec<String> = header_type_params(i, &self.types)
                            .into_iter()
                            .chain(a.type_params.iter().chain(&b.type_params).map(|(n, _)| n.clone()))
                            .collect();
                        let same_args = a.params.len() == b.params.len()
                            && a.params.iter().zip(&b.params).all(|((x, _), (y, _))| self.could_coincide(x, y, &params, &mut bound));
                        if same_args {
                            clash = Some(a.name.clone());
                            break;
                        }
                    }
                }
            }
            if let Some(method) = clash {
                self.errors.push(TypeError::OverlappingInterfaceConformance {
                    ty: i.target_ty.to_string(),
                    first: other.to_string(),
                    second: interface_ref.to_string(),
                    method,
                    span,
                });
                return;
            }
        }
    }

    /// Do two written interface references name the same conformance of this type?
    fn same_applied_interface(&self, a: &TypeExpr, b: &TypeExpr, self_ty: &TypeExpr) -> bool {
        let base = self_ty.name().unwrap_or_default();
        self.types.applied_conformance_key(a, &base) == self.types.applied_conformance_key(b, &base)
    }

    /// AT2/AT5: the block answers every associated type its interfaces declare, the
    /// answers satisfy their bounds, and nothing in it answers a name no interface
    /// asked for.
    fn check_conformance_assoc_types(&mut self, i: &ImplDecl, span: rask_ast::Span) -> bool {
        let before = self.errors.len();
        let mut misspelled = false;
        for b in &i.assoc_bindings {
            if i.interface.iter().any(|t| self.interface_declares_assoc(t, &b.name)) {
                continue;
            }
            // Name the interface the author most likely meant: the first listed one
            // (or the block itself when it declares no conformance at all).
            let (interface_name, known) = match i.interface.as_ref() {
                Some(t) => {
                    let base = t.name().unwrap_or_default();
                    let known = match self.types.interface_decl(t).and_then(|id| self.types.get(id)) {
                        Some(TypeDef::Interface { assoc_types, .. }) => {
                            assoc_types.iter().map(|a| a.name.clone()).collect()
                        }
                        _ => Vec::new(),
                    };
                    (base, known)
                }
                None => (i.target_ty.to_string(), Vec::new()),
            };
            self.errors.push(TypeError::UnknownAssocType {
                assoc: b.name.clone(),
                interface_name,
                known,
                span: b.span,
            });
            misspelled = true;
        }
        // A misspelled binding is also, technically, a missing one. Saying both
        // makes the typo look like two problems; the did-you-mean above is the
        // whole fix.
        if misspelled {
            return false;
        }

        if let Some(interface) = &i.interface {
            let interface_ref = &interface.to_string();
            if let Some(TypeDef::Interface { assoc_types, .. }) =
                self.types.interface_decl(interface).and_then(|id| self.types.get(id))
            {
                let assoc_types = assoc_types.clone();
                for a in &assoc_types {
                    let written = i.assoc_bindings.iter().find(|b| b.name == a.name);
                    if written.is_none() && a.default.is_none() {
                        self.errors.push(TypeError::MissingAssocType {
                            ty: i.target_ty.to_string(),
                            interface_name: interface_ref.clone(),
                            assoc: a.name.clone(),
                            span,
                        });
                        continue;
                    }
                    // AT5: whatever it answers with has to satisfy the bounds the
                    // interface put on it. One check against a named type — no search.
                    if a.bounds.is_empty() {
                        continue;
                    }
                    let (bound, bound_span) = match written {
                        Some(b) => (b.ty.clone(), b.span),
                        None => match &a.default {
                            Some(d) => (d.clone(), span),
                            None => continue,
                        },
                    };
                    let resolved = if bound.is_name("Self") {
                        self.resolve_impl_self_type(&i.target_ty)
                    } else {
                        resolve_type_expr(&bound, &self.types).ok()
                    };
                    let Some(bound_ty) = resolved else { continue };
                    let mut failed = Vec::new();
                    {
                        let mut checker = crate::interfaces::InterfaceChecker::new(&self.types);
                        for want in &a.bounds {
                            if checker.check_satisfies(&bound_ty, want, bound_span).is_err() {
                                failed.push(want.clone());
                            }
                        }
                    }
                    for want in failed {
                        self.errors.push(TypeError::InterfaceNotSatisfied {
                            ty: bound.to_string(),
                            interface_name: want.to_string(),
                            context: super::InterfaceBoundContext::ConformanceHeader,
                            missing: None,
                            namesake: false,
                            undeclared: None,
                            span: bound_span,
                        });
                    }
                }
            }
        }
        // An unanswered `Self.Out` leaves every signature mentioning it
        // unmatchable, so checking them would report a pile of missing methods
        // on top of the one real problem.
        self.errors.len() == before
    }

    /// Which package wrote the file a span points into, if this is a package
    /// build. `None` for a single file, for the stdlib, and for anything the
    /// compiler generated — all cases where there is no package to compare.
    pub(super) fn package_of(&self, span: rask_ast::Span) -> Option<&str> {
        let pkg = self.resolved.file_packages.get(&span.file_id)?;
        self.resolved.package_names.get(pkg).map(String::as_str)
    }

    /// XC3/XC4: report a conformance the code at `span` can reach two
    /// declarations of.
    ///
    /// Visibility is the using package's, not the build's: `liba` keeps using
    /// its own `Labeled` for `Doc` even when the program linking it also pulls
    /// in `libb`'s, because `libb` isn't in `liba`'s dependency graph. So the
    /// same two declarations are a collision in the program and not in either
    /// library — and the two bodies stay apart all the way down, because XC5
    /// puts the declaring package in the symbol.
    ///
    /// Reported once per (type, interface, using package): the same pair turns up at
    /// every bound and every call that needs it, and one error is the news.
    pub(super) fn check_conformance_ambiguity(
        &mut self,
        type_id: rask_types::TypeId,
        interface_key: &super::type_table::ConformanceKey,
        span: rask_ast::Span,
    ) {
        let here = self.package_of(span).map(str::to_string);
        let visible: Vec<(String, rask_ast::Span)> = self
            .types
            .conformance_sites(type_id, interface_key)
            .iter()
            .filter(|s| !s.from_stdlib)
            .filter(|s| match (&here, &s.package) {
                (Some(here), Some(theirs)) => self
                    .resolved
                    .package_deps
                    .get(here)
                    .is_some_and(|seen| seen.contains(theirs)),
                // No package build, or a declaration the compiler generated:
                // nothing to filter by, so it counts.
                _ => true,
            })
            .map(|s| (s.package.clone().unwrap_or_default(), s.span))
            .collect();
        if visible.len() < 2 {
            return;
        }
        let once = (type_id, interface_key.applied.to_string(), here.unwrap_or_default());
        if !self.reported_ambiguous_conformances.insert(once) {
            return;
        }
        self.errors.push(TypeError::AmbiguousConformance {
            ty: self.types.shown_name(type_id),
            interface_name: match &interface_key.iface {
                super::type_table::InterfaceIdent::Declared(id) => self.types.shown_name(*id),
                _ => interface_key.applied.name().unwrap_or_default(),
            },
            sites: visible,
            span,
        });
    }

    /// XC3: the conformance this bound needs, when the code here can see two of
    /// them. Cheap to call — the set it reads is empty unless some conformance
    /// really was declared twice.
    pub(super) fn check_bound_conformance_ambiguity(
        &mut self,
        ty: &Type,
        bound: &TypeExpr,
        span: rask_ast::Span,
    ) {
        if self.types.ambiguous_conformances.is_empty() {
            return;
        }
        let Some(type_id) = self.named_type_id(ty) else { return };
        for key in self.types.ambiguous_conformance_keys(type_id) {
            if self.types.written_interface_ident(bound) == key.iface {
                self.check_conformance_ambiguity(type_id, &key, span);
            }
        }
    }

    /// XC3: the same, for a method call that a colliding conformance supplies.
    /// `d.label()` picks a body just as silently as a bound does.
    pub(super) fn check_method_conformance_ambiguity(
        &mut self,
        ty: &Type,
        method: &str,
        span: rask_ast::Span,
    ) {
        if self.types.ambiguous_conformances.is_empty() {
            return;
        }
        let Some(type_id) = self.named_type_id(ty) else { return };
        if !self.types.has_ambiguous_conformance(type_id) {
            return;
        }
        for key in self.types.ambiguous_conformance_keys(type_id) {
            let declared = match key.iface {
                super::type_table::InterfaceIdent::Declared(id) => self.types.get(id),
                super::type_table::InterfaceIdent::Builtin(_) => None,
            };
            let declares = matches!(
                declared,
                Some(TypeDef::Interface { methods, .. })
                    if methods.iter().any(|m| m.name == method)
            );
            if declares {
                self.check_conformance_ambiguity(type_id, &key, span);
            }
        }
    }

    /// The TypeId a named type stands for, if it is one.
    fn named_type_id(&self, ty: &Type) -> Option<rask_types::TypeId> {
        match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => Some(*id),
            Type::UnresolvedNamed(name) => self.types.get_type_id(name),
            Type::UnresolvedGeneric { name, .. } => self.types.get_type_id(name),
            _ => None,
        }
    }

    /// XC4/XC5: the package whose conformance a call at `span` should use.
    ///
    /// It is simply the package the call is written in. Visibility is the
    /// calling package's, not the build's (XC4), so `liba` asks for `liba`'s
    /// `label` and gets it whatever else the program linking it pulls in.
    ///
    /// Deliberately not "which block does this resolve to" — the receiver may
    /// be a type parameter, and then there is no answer here at all. A generic
    /// `func shown<T: Labeled>(x: T) { x.label() }` in `liba` is the case XC5
    /// names, and asking about `T` gave up and emitted the unsuffixed name, so
    /// `liba`'s and `libb`'s instantiations both ran whichever body was read
    /// last. The package the *source* is in is known either way, and whether a
    /// body exists under it is a question for where the bodies are: the name
    /// builders try `{Type}_{method}~{pkg}` and fall back to the plain one,
    /// which is what the interpreter was already doing.
    ///
    /// `None` outside a package build, and in any program with no foreign
    /// conformance in it at all.
    pub(super) fn conformance_package_for_call(
        &self,
        _ty: &Type,
        _method: &str,
        span: rask_ast::Span,
    ) -> Option<String> {
        if self.conformance_disambiguation.is_empty() {
            return None;
        }
        self.package_of(span).map(str::to_string)
    }

    /// XC1 for a type with no entry in the table — a primitive. It is the
    /// stdlib's like every other builtin, so any block outside the stdlib is
    /// foreign.
    fn check_builtin_core_conformance(&mut self, i: &ImplDecl, span: rask_ast::Span) {
        use super::type_table::TypeOwner;
        let here = self.type_owner(span);
        if here == TypeOwner::Stdlib {
            return;
        }
        let Some(interface) = &i.interface else { return };
        let interface_name = interface;
        let Some(encoding) = Self::core_interface(&self.types.interface_name(interface_name)) else { return };
        self.errors.push(TypeError::ForeignCoreConformance {
            ty: i.target_ty.to_string(),
            written: i.target_ty.to_string(),
            type_name: i.target_ty.last_segment().unwrap_or_default().to_string(),
            interface_name: interface_name.name().unwrap_or_default(),
            owner: None,
            here: match &here {
                TypeOwner::Package(p) => Some(p.clone()),
                _ => None,
            },
            encoding,
            span,
            declared_at: None,
        });
    }

    /// XC5: the package whose `extend` block this is, when the block is on a
    /// type that package doesn't own.
    ///
    /// `None` when the block is on its own package's type, on the stdlib's own
    /// types from inside the stdlib, or anywhere in a build with no packages —
    /// all cases where `{Type}_{method}` already names one body and nothing
    /// else can claim it.
    fn foreign_block_owner(
        &self,
        type_id: rask_types::TypeId,
        span: rask_ast::Span,
    ) -> Option<String> {
        use super::type_table::TypeOwner;
        let here = self.type_owner(span);
        let TypeOwner::Package(pkg) = &here else { return None };
        (self.types.declared_by(type_id) != here).then(|| pkg.clone())
    }

    /// XC1: who a declaration at `span` belongs to.
    ///
    /// The stdlib first, because its files are in no package and "no package"
    /// has to mean "the stdlib's" rather than "nobody's" — otherwise a program
    /// could hand `Vec` its own `Hashable` and the check would shrug.
    pub(super) fn type_owner(&self, span: rask_ast::Span) -> super::type_table::TypeOwner {
        use super::type_table::TypeOwner;
        if self.types.stdlib_mode {
            return TypeOwner::Stdlib;
        }
        match self.package_of(span) {
            Some(p) => TypeOwner::Package(p.to_string()),
            None => TypeOwner::Program,
        }
    }

    /// XC1: the interfaces a type's owner alone may declare, and whether this one
    /// is an encoding marker.
    ///
    /// Four of them are one answer per type — two hashes for one type doesn't
    /// conflict loudly, it makes a `Map` miss entries it holds. The other two
    /// have no methods at all (std.encoding/E11): declaring one doesn't change
    /// how the type serializes, it changes whether it does, which is the same
    /// thing `@no_encode` says no to.
    fn core_interface(name: &str) -> Option<bool> {
        match name {
            "Equal" | "Hashable" | "Comparable" | "Cloneable" => {
                Some(false)
            }
            "Encode" | "Decode" => Some(true),
            _ => None,
        }
    }

    /// A program's `extend` or `implements` block on `Lanes<T, N>` or a name
    /// like `f32x4`. The stdlib's methods file under a stand-in only its own
    /// blocks reach, and `f32x4` names no table entry at all, so a program's
    /// block registered nowhere and its methods didn't exist.
    fn is_program_block_on_lanes(&self, i: &ImplDecl) -> bool {
        let base = i.target_ty.name().unwrap_or_default();
        !self.types.stdlib_mode
            && (base == super::type_table::LANES || rask_ast::primitives::simd_alias(&base).is_some())
            && self.types.get_type_id(&base).is_none()
    }

    pub(super) fn register_impl_methods(&mut self, i: &ImplDecl, decl_id: rask_ast::NodeId, span: rask_ast::Span) {
        let base_name = &i.target_ty.name().unwrap_or_default();
        let interface_name = i.interface.clone();
        // OR6: a primitive's own methods are the compiler's. An `extend f64 {
        // … }` block used to register nowhere at all and the method simply
        // didn't exist — `(2.0).doubled()` came back "no method `doubled` on
        // `f64`", pointing at the call rather than at the block that never
        // took. The stdlib writes `extend char { … }` and `extend string { … }`
        // for real, so those keep working; a conformance on any primitive is
        // how a program adds to one.
        if !self.types.stdlib_mode
            && i.interface.is_none()
            && rask_ast::primitives::is_scalar(base_name)
        {
            for m in &i.methods {
                self.errors.push(TypeError::InherentMethodOnPrimitive {
                    ty: base_name.to_string(),
                    method: m.name.clone(),
                    span: m.span,
                });
            }
            return;
        }
        if self.is_program_block_on_lanes(i) {
            self.errors.push(TypeError::BlockOnLanes { ty: base_name.to_string(), span });
            return;
        }
        let type_id = match self.impl_target_id(&i.target_ty) {
            Some(id) => id,
            None => {
                // XC1 still applies to a primitive. `string` and the integer
                // types aren't `Named`, so they have no entry in the table and
                // the lookup above misses — the block registered unchecked, and
                // a program's `string implements Hashable` made `"abc".hash()`
                // answer 4242 while every `Map` went on using the real one. One
                // answer per type is exactly what that isn't.
                if rask_resolve::is_builtin_type(base_name) {
                    self.check_builtin_core_conformance(i, span);
                } else if !self.types.stdlib_mode && base_name.contains('.') {
                    // A dotted header reads as a module's type, so the
                    // header check let it pass, and a block for a type that
                    // doesn't exist registered nowhere: `extend Nope.Thing { … }`
                    // compiled, and so did `extend Shape.Circle`, a variant,
                    // whose methods then didn't exist on `Shape`.
                    self.report_unknown_type_name(base_name.to_string(), span);
                }
                return;
            }
        };
        self.types.record_method_decl(type_id, decl_id);
        if i.interface.is_none() {
            for m in &i.methods {
                self.note_method_access(type_id, m);
            }
        }
        // G1: record each declared conformance.
        let mut dup_pair = false;
        // CC1/CC2: a `where` clause makes every listed conformance conditional
        // (CD3: one condition per block).
        let condition: Vec<(String, Vec<TypeExpr>)> = i.where_bounds.iter()
            .map(|tp| (tp.name.clone(), tp.bound_types()))
            .collect();
        if let Some(interface_name) = &interface_name {
            self.types.record_conformance(type_id, interface_name);
            // `Pair<string> implements Marker` holds for that instance only,
            // and so does `Two<A, A>` for the instances whose two match. The
            // header is kept as written even when it is distinct bare
            // parameters: `Two<B, A> implements Conv<A>` names the second
            // argument `A`, and reading it by the declaration's order instead
            // gave `A` the first. A header that leaves the arguments out
            // (`extend Wrapper`) keeps the declaration's names.
            let decl_params = self.types.get(type_id).map(|d| d.type_params().to_vec()).unwrap_or_default();
            let header_args = i.target_ty.args();
            let header_params = header_type_params(i, &self.types);
            let patterns = if header_args.len() == decl_params.len() { header_args.to_vec() } else { Vec::new() };
            self.types.record_conformance_header(type_id, interface_name, patterns, header_params);
            // XC1: six interfaces belong to the package that declares the type.
            // Checked before the duplicate rule below, because a foreign block
            // claiming one of them is wrong whether or not the owner wrote one.
            if let Some(encoding) = Self::core_interface(&self.types.interface_name(interface_name)) {
                use super::type_table::TypeOwner;
                let here = self.type_owner(span);
                let owner = self.types.declared_by(type_id);
                if owner != here {
                    let name_of = |o: &TypeOwner| match o {
                        TypeOwner::Package(p) => Some(p.clone()),
                        _ => None,
                    };
                    let shown = match &i.target_ty {
                        TypeExpr::Named { args, .. } => TypeExpr::Named {
                            path: self.types.shown_name(type_id).split('.').map(str::to_string).collect(),
                            args: args.clone(), at: rask_ast::WrittenAt::NONE
                        }
                        .to_string(),
                        other => other.to_string(),
                    };
                    self.errors.push(TypeError::ForeignCoreConformance {
                        ty: shown,
                        written: i.target_ty.to_string(),
                        type_name: i.target_ty.last_segment().unwrap_or_default().to_string(),
                        interface_name: interface_name.name().unwrap_or_default(),
                        owner: name_of(&owner),
                        here: name_of(&here),
                        encoding,
                        span,
                        declared_at: self.types.declared_at(type_id),
                    });
                }
            }
            // XC3: two blocks in *one* package claiming the same pair, reported
            // here because one author owns both. Two packages is the other
            // half: both declarations are recorded and the clash is reported
            // where the conformance is needed, so a collision nobody uses
            // costs nothing.
            //
            // Keyed on the applied interface (GT/AT), so two different applied
            // forms are two conformances rather than one declared twice. They
            // can still collide on a method name — that's MN3's E0889, and
            // keying this way is what keeps it from being reported twice.
            let here = self.package_of(span).map(str::to_string);
            let first =
                self.types
                    .record_conformance_span(type_id, interface_name, decl_id, span, here);
            if let Some(first) = first {
                dup_pair = true;
                self.errors.push(TypeError::DuplicateConformance {
                    ty: base_name.to_string(),
                    interface_name: interface_name.name().unwrap_or_default(),
                    first,
                    span,
                });
            }
            if !condition.is_empty() {
                self.types.record_conformance_condition(type_id, interface_name, condition.clone());
            }
        }
        // AT10: a binding may name the block's type parameters. It's filed in
        // the declaration's spelling of them, so a lookup on `Cell1<i32>` can
        // substitute the instance's arguments by name whatever the header
        // called them (#1365).
        let to_declared = self.header_to_declared_params(type_id, i);
        let normalize = |ty: Type| -> Type {
            if to_declared.is_empty() {
                return ty;
            }
            let subst: std::collections::HashMap<&str, Type> =
                to_declared.iter().map(|(h, d)| (h.as_str(), d.clone())).collect();
            Self::substitute_type_params(&ty, &subst)
        };
        // AT2/AT8: file each `type Out = ...` under the conformance that asked
        // for it. A binding no listed interface declares is reported at the check
        // pass, where the block's span is available.
        for b in &i.assoc_bindings {
            let Ok(bound_ty) = resolve_type_expr(&b.ty, &self.types) else { continue };
            let bound_ty = normalize(bound_ty);
            if let (Some(interface), Some(interface_name)) = (&i.interface, &interface_name) {
                if self.interface_declares_assoc(interface, &b.name) {
                    self.types.record_assoc_binding(type_id, interface_name, &b.name, bound_ty.clone());
                }
            }
        }
        // AT4: a declared default is as much this conformance's answer as a
        // written binding, and everything reading one goes through the same
        // lookup — so fill it in here rather than making every reader know
        // about defaults. Without this `Meters implements Mul<f64>` under a
        // `type Out = Self` default had no `Out` at all, and `T.Out` in generic
        // code came back unresolved.
        let self_ty = self.resolve_impl_self_type(&i.target_ty);
        if let Some(interface_name) = &interface_name {
            if let Some(TypeDef::Interface { assoc_types, .. }) =
                self.types.interface_decl(interface_name).and_then(|id| self.types.get(id))
            {
                let defaults: Vec<(String, TypeExpr)> = assoc_types
                    .iter()
                    .filter(|a| !i.assoc_bindings.iter().any(|b| b.name == a.name))
                    .filter_map(|a| a.default.clone().map(|d| (a.name.clone(), d)))
                    .collect();
                for (name, default) in defaults {
                    let resolved = if default.is_name("Self") {
                        self_ty.clone()
                    } else {
                        resolve_type_expr(&default, &self.types).ok()
                    };
                    if let Some(ty) = resolved {
                        let ty = normalize(ty);
                        self.types.record_assoc_binding(type_id, interface_name, &name, ty);
                    }
                }
            }
        }
        // The receiver's parameters as its *declaration* spells them, not as the
        // extend block does. `extend Wrapper { func get(self) -> T }` on a
        // `struct Wrapper<T>` leaves them out of the block header entirely, and
        // reading only `Wrapper` would make `T` look like the method's own —
        // a second variable per call, shadowing the one the receiver bound.
        let decl_params = Some(self.types.declared_type_params(type_id))
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| header_type_params(i, &self.types));

        // What the block's header says each of those parameters is, as written.
        // `extend Sequence<(K, V)>` on a `Sequence<T>` gives `["(K, V)"]`: one
        // pattern for the type's one parameter, naming two of its own. A header
        // that just repeats the declaration's names — `extend Map<K, V>` — gives
        // those names back, which is the ordinary case.
        //
        // A header that omits them (`extend Wrapper` on a `Wrapper<T>`) or whose
        // arity doesn't line up keeps the declaration's own names, same as before.
        let header_args = i.target_ty.args();
        let header_params = header_type_params(i, &self.types);
        let owner_patterns: Vec<TypeExpr> = if header_args.len() == decl_params.len() {
            header_args.to_vec()
        } else {
            decl_params.iter().map(TypeExpr::named).collect()
        };
        // OR4: a type may carry `Mul<f64>` and `Mul<Meters>` at once, and both
        // blocks call their method `mul`. The applied argument goes into the
        // name it's filed under so the two don't overwrite each other here —
        // and so they don't emit one symbol between them downstream.
        let interface = i.interface.as_ref().map(|t| (t, self.types.interface_name(t)));
        if let Some((written, name)) = &interface {
            self.conformance_interfaces.insert(decl_id, name.clone());
               // The header's interface and its arguments are written type
            // names like any other, for the navigation tools.
            if let (TypeExpr::Named { at, .. }, Some(id)) = (written, self.types.interface_decl(written)) {
                self.types.note_written(*at, super::type_table::WrittenType::Decl(id));
            }
            for arg in written.args() {
                let _ = resolve_type_expr(arg, &self.types);
            }
        }
        let new_methods: Vec<_> = i
            .methods
            .iter()
            .map(|m| {
                let mut sig = self.method_signature(m, &decl_params, &owner_patterns, &header_params);
                // A written `Self` in the block is the type being extended.
                // Left as the bare name, every reader of the signature had to
                // know to replace it, and the ones that didn't (a `decode`
                // written `-> Self or E` going unseen by std.encoding/E12b) saw
                // a type called "Self" that doesn't exist.
                if let Some(self_ty) = &self_ty {
                    let this = std::collections::HashMap::from([("Self".to_string(), self_ty.clone())]);
                    for (ty, _) in &mut sig.params {
                        *ty = crate::interfaces::substitute_type(ty, &this);
                    }
                    sig.ret = crate::interfaces::substitute_type(&sig.ret, &this);
                }
                sig.owner_bounds = condition.clone();
                if interface.is_some() {
                    receiver_as_written(m, &mut sig);
                }
                if let Some(filed) = interface.as_ref().and_then(|(t, name)| {
                    rask_stdlib::operators::conformance_method_name(&i.target_ty, t, name, &m.name)
                }) {
                    sig.name = filed;
                } else if let Some(args) = interface.as_ref().and_then(|(t, _)| {
                    self.types.generic_conformance_args(t, &self.types.type_name(type_id))
                }) {
                    // GT7: noted here, filed once every block is in
                    // (`file_conformance_methods`).
                    self.types
                        .conformance_methods
                        .entry((type_id, m.name.clone()))
                        .or_default()
                        .push(super::type_table::ConformanceMethod { written: args, args: Vec::new(), params: sig.params.iter().map(|(t, _)| t.clone()).collect(), decl: decl_id, filed: None });
                }
                sig
            })
            .collect();
        // `Debug`'s own block has `debug` held to that shape by the
        // conformance check (E0888); a block for any other interface still
        // writes the type's `debug`, which `{x:debug}` calls. A `clone` is
        // `clone(self) -> Self` in every block: it is also what fills an
        // interface's `clone(self) -> any I` (type.interfaces/TR11).
        let block_for = interface.as_ref().map(|(_, name)| name.as_str());
        self.check_own_shapes(base_name, type_id, &i.methods, &new_methods, block_for);
        // Two `extend` blocks with different headers can declare one method
        // name: `join` on a `Sequence<string>` and on a `Sequence<StringSlice>`.
        // The later block's method is filed under a name of its own, so each
        // body has one symbol on every backend; a call picks the block whose
        // header its receiver fits (`resolve_method`).
        //
        // Only headers that can't fit one instance may do that. `Opt<T>` and
        // `Opt<string>` both fit an `Opt<string>`, so the two `greet`s are two
        // definitions of one method there: E0898, as for two blocks with one
        // header (MN2). A call used to take whichever block it found first and
        // the other body never ran (#2590).
        let mut new_methods = new_methods;
        if interface.is_none() && !header_args.is_empty() {
            let existing: Vec<MethodSig> = match self.types.get(type_id) {
                Some(TypeDef::Struct { methods, .. })
                | Some(TypeDef::Enum { methods, .. })
                | Some(TypeDef::NominalAlias { methods, .. }) => methods.clone(),
                _ => Vec::new(),
            };
            let here = self.package_of(span).map(str::to_string);
            for sig in &mut new_methods {
                let mut clashes = false;
                // Every earlier block with the method, the one that kept the
                // plain name and those filed under names of their own: with
                // `Pair<i64, i64>` and `Pair<string, U>` in, the second is
                // `m__string_U`, and `Pair<T, string>` meets it.
                let filed = self.types.filed_methods.get(&(type_id, sig.name.clone())).cloned().unwrap_or_default();
                for other in existing
                    .iter()
                    .filter(|m| (m.name == sig.name || filed.contains(&m.name)) && m.owner_patterns != sig.owner_patterns)
                {
                    clashes = true;
                    if self.types.stdlib_mode {
                        continue;
                    }
                    // The program's own blocks, in one package: a stdlib
                    // method or another package's block isn't recorded here,
                    // and its clash is XC2's.
                    let Some((first, pkg)) = self.declared_methods.get(&(type_id, other.name.clone())).cloned() else {
                        continue;
                    };
                    if pkg != here {
                        continue;
                    }
                    if let Some(at) = self.headers_meet(base_name, other, sig) {
                        self.errors.push(TypeError::DuplicateMethod {
                            ty: i.target_ty.to_string(),
                            method: sig.name.clone(),
                            first,
                            meets_at: Some(at),
                            span: i.methods.iter().find(|m| m.name == sig.name).map_or(span, |m| m.span),
                        });
                        break;
                    }
                }
                if clashes {
                    self.file_method(type_id, decl_id, sig);
                }
            }
        }
        // G1: an empty operator conformance answers with the type's own
        // method (`V2 implements Mul<V2> { }` beside `extend V2 { func mul(…)
        // }`). That method is filed under the conformance's name, the same as
        // one written in the block, once every block is in
        // (`file_conformance_methods`); left plain, a call through a bound
        // asked for `V2_mul$V2` and nothing generated it (#1946).
        if let Some((t, name)) = &interface {
            if let Some(op) = rask_stdlib::operators::operator_interface_method(name) {
                if !i.methods.iter().any(|m| m.name == op) {
                    if let Some(filed) = rask_stdlib::operators::conformance_method_name(&i.target_ty, t, name, op) {
                        self.operators_left_to_inherent.push((type_id, op.to_string(), filed));
                    }
                }
            }
        } else {
            for sig in &new_methods {
                self.inherent_method_blocks.entry((type_id, sig.name.clone())).or_insert(decl_id);
            }
        }
        // E12b: a `decode` in a `Decode` block is how the type decodes, an
        // `encode` in an `Encode` block how it is written. Filed once here, off
        // the signature, for every codec to read. One that isn't the right
        // shape is reported at the check pass and filed nowhere.
        if let Some(hook) = interface.as_ref().and_then(|(t, _)| self.wire_hook_of(t)) {
            let generic = !i.target_ty.args().is_empty()
                || self.types.get(type_id).is_some_and(|d| !d.type_params().is_empty());
            let found = i.methods.iter().zip(new_methods.iter()).find(|(m, _)| m.name == hook.method());
            if let (Some((m, sig)), false) = (found, generic) {
                match hook {
                    super::WireHook::Decode => {
                        if let Ok(custom) = self.custom_decode_of(type_id, m.id, sig) {
                            self.types.custom_decodes.insert(type_id, custom);
                        }
                    }
                    super::WireHook::Encode => {
                        if let Ok(custom) = self.custom_encode_of(m.id, sig) {
                            self.types.custom_encodes.insert(type_id, custom);
                        }
                    }
                }
            }
        }
        // OR12: `@builtin` says the pair's types are written here and the
        // arithmetic is the compiler's — `instant - instant` is a machine
        // subtraction on two nanosecond counts. The backends have to know
        // there's no body before they look for one.
        for (m, sig) in i.methods.iter().zip(new_methods.iter()) {
            if m.attrs.iter().any(|a| a.is("builtin")) {
                self.types.record_builtin_method(type_id, &sig.name);
            }
        }
        // M7: one name per member. A field and a method that share one make
        // `h.run` and `h.run(5)` reach different things, which is the reader
        // problem M6 exists to avoid — so the declaration is the error, and
        // neither spelling has to carry a precedence rule.
        if let Some(TypeDef::Struct { name, fields, .. }) = self.types.get(type_id) {
            let ty_name = name.clone();
            let clashes: Vec<(String, Span)> = i
                .methods
                .iter()
                .filter(|m| fields.iter().any(|(f, _)| *f == m.name))
                .map(|m| (m.name.clone(), m.span))
                .collect();
            for (name, span) in clashes {
                self.errors.push(TypeError::FieldMethodCollision {
                    ty: ty_name.clone(),
                    name,
                    span,
                });
            }
        }
        // MN2 across the stdlib boundary (#2313). The stdlib registers first
        // and remembers each method it gives a type. A program conformance
        // that then writes a method the type already has gave it a second
        // body under one name: a direct `e.sqrt()` ran the stdlib's, and
        // boxing or a bound found the stdlib's too, since both are looked up
        // by name. The stdlib is in every program, so this is the same clash
        // as two blocks of the program's own (E0898), reported at the block.
        // A block conforming to the interface the stdlib's block does is an
        // override that takes the slot (XC2), not a second meaning.
        let iface_ident = i.interface.as_ref().map(|t| self.types.written_interface_ident(t));
        if self.types.stdlib_mode {
            for sig in &new_methods {
                self.types
                    .stdlib_block_methods
                    .entry((type_id, sig.name.clone()))
                    .or_insert_with(|| iface_ident.clone());
            }
        } else if let (Some(ident), Some((_, iface))) = (&iface_ident, &interface) {
            for (m, sig) in i.methods.iter().zip(new_methods.iter()) {
                let builtin = match self.types.stdlib_block_methods.get(&(type_id, sig.name.clone())) {
                    Some(owner) => owner.as_ref() != Some(ident),
                    None => self_ty.as_ref().is_some_and(|ty| {
                        self.provided_signature(ty, &m.name).is_some()
                            && !self.provided_conformances(ty).contains(&iface.as_str())
                    }),
                };
                if builtin {
                    self.errors.push(TypeError::BuiltinMethodClash {
                        ty: i.target_ty.to_string(),
                        method: m.name.clone(),
                        interface: iface.clone(),
                        span: m.span,
                    });
                }
            }
        }
        // MN2: one definition per name. Keyed on the filed name so `Mul<f64>`
        // and `Mul<Meters>` keep their separate `mul`s (OR4). Only the
        // program's own blocks count; the stdlib registers first, in its own
        // mode, and a program block over a stdlib method is XC2's question.
        // A pair declared twice (E0407) or two applied forms of one interface
        // wanting one method (E0889) are each already reported with a message
        // that names the real problem, so they are not reported again here.
        let same_base_sibling = i.interface.as_ref().map_or(false, |iface| {
            self.types
                .applied_conformances(type_id, &self.types.written_interface_ident(iface))
                .iter()
                .any(|k| !self.same_applied_interface(k, iface, &i.target_ty))
        });
        // Copied default bodies never collide here: the desugar injects one
        // per name, and only when no block of the type defines it.
        // Within one package only: two packages conforming one foreign type
        // are each well-formed on their own, and their clash is XC3's, reported
        // where the conformance is needed (XC4), so a collision nobody uses
        // costs nothing.
        if !self.types.stdlib_mode && !dup_pair && !same_base_sibling {
            let here = self.package_of(span).map(str::to_string);
            for (m, sig) in i.methods.iter().zip(new_methods.iter()) {
                let key = (type_id, sig.name.clone());
                match self.declared_methods.get(&key) {
                    Some((first, _)) if self.binary_methods.contains(&key) => {
                        self.errors.push(TypeError::BinaryMethodClash {
                            ty: i.target_ty.to_string(),
                            method: m.name.clone(),
                            first: *first,
                            span: m.span,
                        });
                    }
                    Some((first, pkg)) if *pkg == here => {
                        let first = *first;
                        self.errors.push(TypeError::DuplicateMethod {
                            ty: i.target_ty.to_string(),
                            method: m.name.clone(),
                            first,
                            meets_at: None,
                            span: m.span,
                        });
                    }
                    Some(_) => {}
                    None => {
                        self.declared_methods.insert(key, (m.span, here.clone()));
                    }
                }
            }
        }
        // XC5: a block on someone else's type carries the package that wrote it,
        // in the symbol its methods get.
        //
        // Decided from this block alone — its owner against the type's — rather
        // than by asking whether anyone *else* also declared the method. Two
        // packages conforming one type then get two names without either
        // knowing about the other, and a package added or removed later never
        // renames a symbol that was already there. It is also the same question
        // XC1 asks about legality one screen up, so the two can't disagree
        // about what "foreign" means.
        if let Some(pkg) = self.foreign_block_owner(type_id, span) {
            self.conformance_disambiguation.insert(decl_id, pkg.clone());
            for m in &new_methods {
                if let Some(body) = m.decl {
                    self.types.record_impl_method_package(type_id, &m.name, &pkg, body);
                }
            }
        }
        if let Some(def) = self.types.get_mut(type_id) {
            match def {
                TypeDef::Struct { methods, .. }
                | TypeDef::Enum { methods, .. }
                | TypeDef::NominalAlias { methods, .. }
                | TypeDef::Primitive { methods, .. } => {
                    methods.extend(new_methods);
                }
                _ => {}
            }
        }
    }

    /// type.reads-as/RA1: the field `@reads_as(field)` names. A name the
    /// struct has no field for is reported and nothing reads as anything.
    fn declared_reads_as(&mut self, s: &StructDecl) -> Option<String> {
        let attr = s.attrs.iter().find(|a| a.is("reads_as"))?;
        let field = attr.positional().and_then(|v| v.ident()).map(str::to_string);
        match field {
            Some(f) if s.fields.iter().any(|x| x.name == f) => Some(f),
            _ => {
                self.errors.push(TypeError::ReadsAsNoField {
                    ty: s.name.clone(),
                    written: field,
                    fields: s.fields.iter().map(|f| f.name.clone()).collect(),
                    span: attr.span,
                });
                None
            }
        }
    }

    /// type.temporary/TM1: `@temporary`, with the methods `keep:` names as the
    /// ways to keep a value. The names are checked when a value is kept.
    fn temporary_keepers(s: &StructDecl) -> Option<Vec<String>> {
        let attr = s.attrs.iter().find(|a| a.is("temporary"))?;
        let keep = match attr.arg("keep").and_then(|v| v.expr()).map(|e| &e.kind) {
            Some(rask_ast::expr::ExprKind::Array(items)) => items
                .iter()
                .filter_map(|e| match &e.kind {
                    rask_ast::expr::ExprKind::Ident(n) => Some(n.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        Some(keep)
    }

    /// TM7: `@bits(n)` packs an integer field of a `@layout(C)` struct into n
    /// bits. Rask's own layout reorders fields, so C's packing rule needs C's
    /// order to mean anything.
    fn check_bitfields(&mut self, s: &StructDecl) {
        let c_layout = s.attrs.iter().any(|a| a.is("layout") && a.positional().and_then(|v| v.ident()) == Some("C"));
        for f in &s.fields {
            self.check_field_align(f, c_layout, &s.name);
            let Some(a) = f.attrs.iter().find(|a| a.is("bits")) else { continue };
            let width = rask_layout::bit_width(&f.attrs);
            let ty = resolve_type_expr(&f.ty, &self.types).unwrap_or(Type::Error);
            let type_bits = match ty {
                Type::I8 | Type::U8 => Some(8),
                Type::I16 | Type::U16 => Some(16),
                Type::I32 | Type::U32 => Some(32),
                Type::I64 | Type::U64 => Some(64),
                Type::Error => continue,
                _ => None,
            };
            let problem = if !c_layout {
                Some(format!("`@bits` packs fields the way C does, so `{}` needs `@layout(C)`", s.name))
            } else if type_bits.is_none() {
                Some(format!("`@bits` packs an integer, and `{}` is `{}`", f.name, ty))
            } else {
                match width {
                    None => Some("`@bits` takes the width in bits: `@bits(3)`".to_string()),
                    Some(0) => Some("a field can't be 0 bits wide".to_string()),
                    Some(w) if w > type_bits.unwrap_or(64) => Some(format!(
                        "`{}` is {} bits wide, so it can't hold a {}-bit field",
                        ty, type_bits.unwrap_or(64), w
                    )),
                    Some(_) => None,
                }
            };
            if let Some(problem) = problem {
                self.errors.push(TypeError::LayoutAttribute { problem, span: a.span });
            }
        }
    }

    /// A field's `@align(N)` is C's `aligned(N)` on a member (type.structs).
    /// A Rask-layout struct reorders its fields, so there's no fixed place
    /// for N to round; a bitfield shares its unit with its neighbours, so
    /// it has no start of its own.
    fn check_field_align(&mut self, f: &rask_ast::decl::Field, c_layout: bool, owner: &str) {
        let Some(a) = f.attrs.iter().find(|a| a.is("align")) else { return };
        let problem = match rask_ast::attr::field_align(&f.attrs) {
            Err((_, problem)) => Some(problem),
            Ok(_) if !c_layout => Some(format!(
                "a field's `@align` is C's `aligned(N)` on a member, so `{owner}` needs `@layout(C)`"
            )),
            Ok(_) if f.attrs.iter().any(|b| b.is("bits")) => {
                Some(format!("`{}` is a bitfield, which shares its storage and so can't be aligned on its own", f.name))
            }
            Ok(_) => None,
        };
        if let Some(problem) = problem {
            self.errors.push(TypeError::LayoutAttribute { problem, span: a.span });
        }
    }

    /// A field's `@align(N)` only ever raises its alignment, so outside
    /// `@packed` an N no bigger than the type's own alignment changes
    /// nothing, and was most likely meant to do something. Under `@packed`
    /// the field starts from 1, so any N counts. Runs once layouts are
    /// known; a field of a type parameter's type has none yet, and is let be.
    fn refuse_idle_field_align(&mut self, s: &StructDecl) {
        let c_layout = s.attrs.iter().any(|a| a.is("layout") && a.positional().and_then(|v| v.ident()) == Some("C"));
        if !c_layout || s.attrs.iter().any(|a| a.is("packed")) {
            return;
        }
        for f in &s.fields {
            let Some(a) = f.attrs.iter().find(|a| a.is("align")) else { continue };
            if f.attrs.iter().any(|b| b.is("bits")) {
                continue; // refused at registration
            }
            let Ok(Some(n)) = rask_ast::attr::field_align(&f.attrs) else { continue };
            let Some(ty) = resolve_type_expr(&f.ty, &self.types).ok() else { continue };
            let in_scope = |n: &str| self.types.is_type_param_in_scope(n);
            let Some((_, own)) = self.types.size_align(&ty, &in_scope) else { continue };
            if n <= own {
                self.errors.push(TypeError::LayoutAttribute {
                    problem: format!(
                        "`{}` is already aligned to {own} bytes, so `@align({n})` changes nothing; it only raises a field's alignment",
                        f.name
                    ),
                    span: a.span,
                });
            }
        }
    }

    /// `@packed` and `@align` lay out a struct's fields (type.structs). On
    /// anything else they'd be read by nothing.
    fn refuse_struct_only_layout(&mut self, attrs: &[rask_ast::attr::Attr], what: &str) {
        for a in attrs.iter().filter(|a| a.is("packed") || a.is("align")) {
            self.errors.push(TypeError::LayoutAttribute {
                problem: format!("`@{}` lays out a struct's fields, and this is {what}", a.name()),
                span: a.span,
            });
        }
    }

    pub(super) fn register_struct(&mut self, s: &StructDecl) -> rask_types::TypeId {
        if let Err((span, problem)) = rask_ast::attr::layout_request(&s.attrs) {
            self.errors.push(TypeError::LayoutAttribute { problem, span });
        }
        self.check_bitfields(s);
        // The declaration's own parameters are in scope (`owner_type_params`),
        // so a field written `Output` is the parameter, not `os.Output` (#915).
        let type_params = struct_type_param_names(s);
        let field_tys: Vec<(Span, Type)> = s
            .fields
            .iter()
            .map(|f| {
                let ty = resolve_type_expr(&f.ty, &self.types).unwrap_or(Type::Error);
                (f.name_span, ty)
            })
            .collect();
        // ER3/ER4: validate nested `T or E` in field types (deferred — see
        // pending_result_validations; extend-defined `message()` must be visible).
        for (f, (fspan, fty)) in s.fields.iter().zip(&field_tys) {
            self.pending_result_validations.push((fty.clone(), *fspan));
            // RC1/RC3: a `Vec`/`Map` field can't hold linear elements.
            self.note_container_site(*fspan, fty.clone());
            // SH10: a `Shared` field is checked for a box cycle once every
            // type is registered.
            if !self.types.direct_shared_payloads(fty).is_empty() {
                self.pending_shared_fields.push((s.name.clone(), f.name.clone(), fty.clone(), *fspan));
            }
        }
        let fields: Vec<_> = s
            .fields
            .iter()
            .zip(field_tys.into_iter())
            .map(|(f, (_, ty))| (f.name.clone(), ty))
            .collect();

        // V5: collect private field names for access checking
        let private_fields: Vec<String> = s
            .fields
            .iter()
            .filter(|f| f.visibility == rask_ast::decl::FieldVisibility::Private)
            .map(|f| f.name.clone())
            .collect();

        self.check_field_annotations(s);

        // E13a: a field the wire form leaves out still needs a value on decode.
        // Its declared default (`type.structs/FD1`, FD6) or an `@default(expr)`
        // override supplies one; with neither there's nothing to build the
        // field from, so the type isn't auto-`Decode`.
        let undecodable_fields: Vec<String> = s
            .fields
            .iter()
            .filter(|f| !f.serialized())
            .filter(|f| {
                f.default.is_none()
                    && rask_ast::decl::field_attrs::default_value(&f.attrs).is_none()
            })
            .map(|f| f.name.clone())
            .collect();

        let struct_params: Vec<String> = s.type_params.iter().map(|p| p.name.clone()).collect();
        let methods = s
            .methods
            .iter()
            .map(|m| self.method_signature(m, &struct_params, &Self::named_all(&struct_params), &struct_params))
            .collect::<Vec<_>>();
        let sigs = methods.clone();

        let is_resource = s.attrs.iter().any(|a| a.is("resource"));
        let copies = s.attrs.iter().any(|a| a.is("copies"));
        let is_binary = s.attrs.iter().any(|a| a.is("binary"));
        // E16: the owner's refusal, recorded on the type. The field-level
        // `@no_serialize` narrows the wire form; this says there isn't one.
        let no_encode = s.attrs.iter().any(|a| a.is("no_encode"));
        let no_decode = s.attrs.iter().any(|a| a.is("no_decode"));
        let reads_as = self.declared_reads_as(s);
        let temporary = Self::temporary_keepers(s);

        // For @binary structs, convert binary field specifiers to runtime types
        let fields = if is_binary {
            match parse_binary_struct_fields(&s.fields) {
                Ok(typed_fields) => typed_fields,
                Err(errors) => {
                    self.errors.extend(errors);
                    fields
                }
            }
        } else {
            fields
        };

        let type_id = self.types.register_type(TypeDef::Struct {
            name: s.name.clone(),
            type_params,
            comptime_params: s.type_params.iter().filter(|p| p.is_comptime).map(|p| p.name.clone()).collect(),
            fields,
            methods,
            is_resource,
            copies,
            is_binary,
            private_fields,
            undecodable_fields,
            // ER42/L1: refined by `propagate_resource_linearity` after all
            // declarations are collected. @resource is the seed; transitive
            // linearity propagates from there.
            is_transitive_resource: is_resource,
            no_encode,
            no_decode,
            reads_as,
            temporary,
            doc: s.doc.clone(),
            attrs: s.attrs.clone(),
            field_decls: s.fields.iter().map(rask_types::MemberDecl::of).collect(),
        });

        self.check_own_shapes(&s.name, type_id, &s.methods, &sigs, None);
        for m in &s.methods {
            self.note_method_access(type_id, m);
        }
        // The methods a struct carries itself (a `@binary` struct's generated
        // `build`, `build_into`, `parse`, `from_bytes`) count as declared, so
        // an `extend` block writing one again is E0898 at that block. Without
        // this both bodies went through and codegen found neither (#1539).
        if !self.types.stdlib_mode {
            for m in &s.methods {
                let here = self.package_of(m.span).map(str::to_string);
                self.declared_methods.entry((type_id, m.name.clone())).or_insert((m.span, here));
                if is_binary {
                    self.binary_methods.insert((type_id, m.name.clone()));
                }
            }
        }
        self.types.note_layout_type(type_id);
        type_id
    }

    /// V1, V2, V5: who may call `m`, unless it's public. Methods in a
    /// conformance block never come here: their visibility is the
    /// conformance's (TV1).
    fn note_method_access(&mut self, type_id: rask_types::TypeId, m: &FnDecl) {
        use super::visibility::MethodAccess;
        let access = if m.is_private {
            MethodAccess::Private
        } else if !m.is_pub {
            MethodAccess::Package(self.type_owner(m.span))
        } else {
            return;
        };
        self.types.record_method_access(type_id, &m.name, access);
    }

    pub(super) fn register_enum(&mut self, e: &EnumDecl, span: Span) -> rask_types::TypeId {
        self.refuse_struct_only_layout(&e.attrs, "an enum");
        // E16: If any variant has an explicit discriminant, all must
        let has_disc = e.variants.iter().any(|v| v.discriminant.is_some());
        let all_disc = e.variants.iter().all(|v| v.discriminant.is_some());
        if has_disc && !all_disc && !e.variants.is_empty() {
            self.errors.push(TypeError::MixedDiscriminants {
                enum_name: e.name.clone(),
                span,
            });
        }

        // E17: Explicit discriminants cannot have payload variants
        if has_disc {
            for v in &e.variants {
                if !v.fields.is_empty() {
                    self.errors.push(TypeError::DiscriminantWithPayload {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        span,
                    });
                }
            }
        }

        // E15: Discriminant values must be unique
        if has_disc {
            let mut seen = std::collections::HashMap::new();
            for v in &e.variants {
                if let Some(val) = v.discriminant.map(|d| d.value) {
                    if let Some(prev) = seen.insert(val, v.name.clone()) {
                        self.errors.push(TypeError::DuplicateDiscriminant {
                            enum_name: e.name.clone(),
                            value: val,
                            first: prev,
                            second: v.name.clone(),
                            span,
                        });
                    }
                }
            }
        }

        // E24: `@tag` is only meaningful if every payload can carry the tag
        // alongside its own fields. Both failures are decidable from the
        // declaration alone — no value has to reach json.encode for the
        // shape to be wrong — so they are rejected here rather than lowered
        // into a runtime panic (ctrl.panic/S7).
        if let Some(tag) = rask_ast::decl::field_attrs::tag_field(&e.attrs) {
            for v in &e.variants {
                // An unnamed payload has no field name to flatten into: the
                // object already holds the tag, and the payload would need an
                // invented key to sit beside it.
                if v.fields.len() == 1 && rask_ast::decl::is_positional_field_name(&v.fields[0].name) {
                    self.errors.push(TypeError::TagOnUnnamedPayload {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        tag: tag.clone(),
                        span: v.name_span,
                    });
                } else if v.fields.iter().any(|f| f.name == tag) {
                    // Writing both would mean a duplicate JSON key.
                    self.errors.push(TypeError::TagCollidesWithField {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        tag: tag.clone(),
                        span: v.name_span,
                    });
                }
            }
        }

        // Parse variant payload types first (immutable borrow of self.types),
        // then validate (mutable borrow of self for errors).
        let variants: Vec<(String, Vec<(Span, Type)>)> = e
            .variants
            .iter()
            .map(|v| {
                let field_types: Vec<(Span, Type)> = v
                    .fields
                    .iter()
                    .map(|f| {
                        let ty = resolve_type_expr(&f.ty, &self.types).unwrap_or(Type::Error);
                        (f.name_span, ty)
                    })
                    .collect();
                (v.name.clone(), field_types)
            })
            .collect();
        // ER3/ER4: validate nested `T or E` in variant payload types (deferred).
        for (vname, field_types) in &variants {
            for (fspan, fty) in field_types {
                self.pending_result_validations.push((fty.clone(), *fspan));
                // RC1/RC3: a `Vec`/`Map` payload can't hold linear elements.
                self.note_container_site(*fspan, fty.clone());
                // SH10: a `Shared` payload is checked for a box cycle once
                // every type is registered.
                if !self.types.direct_shared_payloads(fty).is_empty() {
                    self.pending_shared_fields.push((e.name.clone(), vname.clone(), fty.clone(), *fspan));
                }
            }
        }
        let variants: Vec<_> = variants
            .into_iter()
            .map(|(vname, fts)| (vname, fts.into_iter().map(|(_, t)| t).collect::<Vec<_>>()))
            .collect();

        let enum_params: Vec<String> = e.type_params.iter().map(|p| p.name.clone()).collect();
        let methods = e
            .methods
            .iter()
            .map(|m| self.method_signature(m, &enum_params, &Self::named_all(&enum_params), &enum_params))
            .collect::<Vec<_>>();
        let sigs = methods.clone();

        // PC1: explicit `<T>` plus single letters appearing in payload types.
        let type_params = enum_type_param_names(e);
        let enum_id = self.types.register_type(TypeDef::Enum {
            name: e.name.clone(),
            type_params,
            comptime_params: e.type_params.iter().filter(|p| p.is_comptime).map(|p| p.name.clone()).collect(),
            variants,
            methods,
            // ER42/L1: refined by `propagate_resource_linearity` once all
            // declarations are visible.
            is_transitive_resource: false,
            copies: e.attrs.iter().any(|a| a.is("copies")),
            // E16, as on a struct.
            no_encode: e.attrs.iter().any(|a| a.is("no_encode")),
            no_decode: e.attrs.iter().any(|a| a.is("no_decode")),
            attrs: e.attrs.clone(),
            backing: e.backing_type.as_ref().and_then(|t| resolve_type_expr(t, &self.types).ok()),
            variant_decls: e.variants.iter().map(rask_types::VariantDecl::of).collect(),
        });
        self.check_own_shapes(&e.name, enum_id, &e.methods, &sigs, None);
        for m in &e.methods {
            self.note_method_access(enum_id, m);
        }
        self.types.note_layout_type(enum_id);
        enum_id
    }

    /// `register_interface` parses a method's signature types but never looked at
    /// their names, so an invented one registered clean and only surfaced at
    /// the conformance — as "this type is missing methods the interface requires",
    /// pointing at a block that had them (#1164).
    fn validate_interface_signature_names(&mut self, decls: &[Decl]) {
        for decl in decls {
            let DeclKind::Interface(t) = &decl.kind else { continue };
            // AT1: `Self.Out` is only a type if the interface declares `Out`.
            let assoc_names: Vec<String> =
                t.assoc_types.iter().map(|a| a.name.clone()).collect();
            for m in &t.methods {
                let mut params = interface_type_param_names(t);
                params.extend(signature_type_param_names(m));
                self.validate_interface_projections(m, t, &assoc_names);
                self.with_type_params(params, |this| {
                    for p in &m.params {
                        let Some(pty) = &p.ty else { continue };
                        if p.name == "self" {
                            continue;
                        }
                        this.resolve_written(pty, p.name_span);
                    }
                    if let Some(rt) = &m.ret_ty {
                        this.resolve_written(rt, m.span);
                    }
                });
            }
            self.check_box_clone_names_own_box(t);
        }
    }

    /// TR11: a `clone` that returns this interface's box returns it at the
    /// interface's own parameters. `any Sub<i64>` in `interface Sub<U>` let a
    /// `Sub<string>` box's copy come back as a `Sub<i64>`, and reading it
    /// crashed (#2687).
    fn check_box_clone_names_own_box(&mut self, t: &InterfaceDecl) {
        let Some(id) = self.types.get_type_id(t.name.as_str()) else { return };
        let Some(TypeDef::Interface { methods, type_params, .. }) = self.types.get(id).cloned() else { return };
        for m in &methods {
            let Type::InterfaceObject { decl: Some(d), interface_name, .. } = &m.ret else { continue };
            if m.name != "clone" || *d != id || self.types.is_box_clone(m, id) {
                continue;
            }
            let Some(written) = t.methods.iter().find(|w| w.name == "clone") else { continue };
            let own = Type::InterfaceObject {
                interface_name: interface_name.clone(),
                decl: Some(id),
                args: type_params.iter().map(|p| Type::UnresolvedNamed(p.name.clone())).collect(),
            };
            self.errors.push(TypeError::InterfaceCloneOtherBox {
                interface: self.types.display_type(&own).trim_start_matches("any ").to_string(),
                found: self.types.display_type(&m.ret),
                own: self.types.display_type(&own),
                span: written.span,
            });
        }
    }

    /// AT1/AT3: every `Self.X` a signature writes has to be a member the interface
    /// declares. The name carries a dot, so the ordinary unresolved-name check
    /// reads it as a module path and lets it through.
    fn validate_interface_projections(
        &mut self,
        m: &rask_ast::decl::FnDecl,
        t: &InterfaceDecl,
        assoc_names: &[String],
    ) {
        let check = |written: &TypeExpr, span: rask_ast::Span, errors: &mut Vec<TypeError>| {
            for name in projection_names(written) {
                if assoc_names.iter().any(|a| a == &name) {
                    continue;
                }
                errors.push(TypeError::UnknownAssocType {
                    assoc: name,
                    interface_name: t.name.as_str().to_string(),
                    known: assoc_names.to_vec(),
                    span,
                });
            }
        };
        for p in &m.params {
            if let (false, Some(ty)) = (p.name == "self", &p.ty) {
                check(ty, p.name_span, &mut self.errors);
            }
        }
        if let Some(rt) = &m.ret_ty {
            check(rt, m.span, &mut self.errors);
        }
    }

    fn interface_method_signatures(&mut self, t: &InterfaceDecl) -> Vec<MethodSig> {
        // The interface's own parameters are in scope, so `rhs: Rhs` in `Add`
        // stays the parameter each conformance substitutes, even where the
        // program declares a type named `Rhs`.
        let header = self.types.push_type_params(
            t.type_params.iter().filter(|p| !p.is_comptime).map(|p| p.name.clone()),
        );
        let sigs = t
            .methods
            .iter()
            .map(|m| {
                let mut sig = self.method_signature(m, &[], &[], &[]);
                receiver_as_written(m, &mut sig);
                sig
            })
            .collect();
        self.types.pop_type_params(header);
        sigs
    }

    pub(super) fn register_interface(&mut self, t: &InterfaceDecl) -> rask_types::TypeId {
        let methods = self.interface_method_signatures(t);
        let generic_methods = t.methods.iter()
            .filter(|m| !m.type_params.is_empty())
            .map(|m| m.name.clone())
            .collect();

        let type_params = t.type_params.iter()
            .filter(|p| !p.is_comptime)
            .map(|p| rask_types::InterfaceTypeParam {
                name: p.name.clone(),
                bounds: p.bound_types(),
                default: p.default.clone(),
            })
            .collect();
        let assoc_types = t.assoc_types.iter()
            .map(|a| rask_types::InterfaceAssocType {
                name: a.name.clone(),
                bounds: a.bounds.iter().map(|b| b.ty.clone()).collect(),
                default: a.default.clone(),
            })
            .collect();

        let defaults: std::collections::HashSet<String> =
            t.methods.iter().filter(|m| !m.body.is_empty()).map(|m| m.name.clone()).collect();
        let id = self.types.register_type(TypeDef::Interface {
            name: t.name.clone(),
            type_params,
            super_interfaces: t.super_interfaces.clone(),
            methods,
            assoc_types,
            generic_methods,
            is_unsafe: t.is_unsafe,
            is_duck: t.is_duck,
            by_shape: rask_ast::attr::has(&t.attrs, "by_shape"),
            local: rask_ast::attr::has(&t.attrs, "local"),
            resource: rask_ast::attr::has(&t.attrs, "resource"),
        });
        if !defaults.is_empty() {
            self.types.interface_defaults.insert(id, defaults);
        }
        id
    }

    /// TR20: something has to be able to consume a `@resource` interface's
    /// box. Runs once every interface is registered, so inherited methods count.
    pub(super) fn check_resource_interfaces(&mut self) {
        for (id, span) in std::mem::take(&mut self.pending_resource_interfaces) {
            if crate::interfaces::box_consumers(&self.types, id).is_empty() {
                let name = self.types.type_name(id);
                self.errors.push(TypeError::ResourceInterfaceWithoutTake { name, span });
            }
        }
    }

    /// Put a transparent alias in the table. Runs before any other declaration
    /// is registered; `register_type_alias` checks its target later, once
    /// every type it may name is known.
    fn register_transparent_alias(&mut self, a: &TypeAliasDecl, decl: &Decl) {
        let span = decl.span;
        // T6: check for cycles before registering
        if let Some(path) = self.types.check_alias_cycle(&a.name, &a.target) {
            self.errors.push(TypeError::CyclicTypeAlias {
                cycle: path.join(" → "),
                span,
            });
            self.types.register_cyclic_alias(a.name.clone());
            return;
        }
        let params = a.type_params.iter().map(|p| p.name.clone()).collect();
        // The resolver defines a symbol for every alias declaration it sees,
        // and the checker only registers declarations the resolver saw.
        let symbol = *self.resolved.decl_symbols.get(&decl.id)
            .unwrap_or_else(|| panic!("alias `{}` reached the checker without a resolved symbol", a.name));
        self.types.register_alias(a.name.clone(), params, a.target.clone(), symbol);
    }

    pub(super) fn register_type_alias(&mut self, a: &TypeAliasDecl, span: rask_ast::Span) {
        if a.is_transparent {
            // RC1/RC3: `alias Files = Vec<File>` is itself a rejected type.
            if self.types.alias_target(&a.name).is_some() {
                if let Ok(target) = resolve_type_expr(&a.target, &self.types) {
                    // A Map key or a bounded argument: checked here when the
                    // alias names no parameters, at each use when it does.
                    if a.type_params.is_empty() {
                        self.note_type_bounds(&target, span);
                    }
                    self.note_container_site(span, target);
                }
            }
        } else {
            // `type X = Y` — nominal, gets its own TypeId
            let underlying = resolve_type_expr(&a.target, &self.types).unwrap_or(Type::Error);
            // ER3/ER4: validate nested `T or E` in the alias target (deferred).
            self.pending_result_validations.push((underlying.clone(), span));
            // RC1/RC3: a nominal alias to a `Vec`/`Map` of linear values.
            self.note_container_site(span, underlying.clone());
            if a.type_params.is_empty() {
                self.note_type_bounds(&underlying, span);
            }
            self.types.register_type(TypeDef::NominalAlias {
                name: a.name.clone(),
                type_params: a.type_params.iter().map(|p| p.name.clone()).collect(),
                underlying,
                with_interfaces: a.with_interfaces.clone(),
                methods: Vec::new(),
            });
        }
    }

    /// CB3: read every extern's `@context`, and work out the Rask view of its
    /// callback and the C signature a trampoline has to match.
    pub(super) fn collect_extern_contexts(&mut self, decls: &[rask_ast::decl::Decl]) {
        for decl in decls {
            let rask_ast::decl::DeclKind::Extern(e) = &decl.kind else { continue };
            let names: Vec<&str> = e.params.iter().map(|p| p.name.as_str()).collect();
            let spec = match rask_ast::attr::context_spec(&e.attrs, &names) {
                None => continue,
                Some(Ok(spec)) => spec,
                Some(Err((span, problem))) => {
                    self.errors.push(TypeError::BadAnnotation {
                        name: "context".to_string(),
                        problem,
                        fix: "name the function-pointer parameter, then its `*void` context: `@context(callback, userdata, at: 0)`".to_string(),
                        why: "the compiler passes a closure as the context and a trampoline as the callback, so it has to know which is which [struct.c-interop/CB3]",
                        span,
                    });
                    continue;
                }
            };
            // In the extern's own package: a header's callback type is a
            // typedef of that header.
            let fn_ty = self.in_code_at(decl.span, |this| {
                let cb_ty = e.params[spec.callback].ty.as_ref().map(|t| resolve_type_expr(t, &this.types).unwrap_or(Type::Error));
                match cb_ty.map(|t| this.resolve_named(&t)) {
                    Some(Type::RawPtr(inner)) => this.resolve_named(&inner),
                    _ => Type::Error,
                }
            });
            let Type::Fn { params, ret } = fn_ty else {
                self.errors.push(TypeError::BadAnnotation {
                    name: "context".to_string(),
                    problem: format!("`{}` isn't a C function pointer", e.params[spec.callback].name),
                    fix: "point `@context` at a `*func(…)` parameter".to_string(),
                    why: "the closure travels as the context pointer and a trampoline takes the callback's place [struct.c-interop/CB3]",
                    span: decl.span,
                });
                continue;
            };
            if spec.at >= params.len() {
                self.errors.push(TypeError::BadAnnotation {
                    name: "context".to_string(),
                    problem: format!("the callback takes {} arguments, so the context can't be argument {}", params.len(), spec.at),
                    fix: "`at:` counts the callback's arguments from 0".to_string(),
                    why: "the trampoline reads the closure out of that argument [struct.c-interop/CB3]",
                    span: decl.span,
                });
                continue;
            }
            self.c_contexts.insert(
                e.name.clone(),
                super::type_defs::CContext { spec, c_params: params.iter().map(|p| p.ty.clone()).collect(), ret: *ret },
            );
        }
    }

    /// PP4: every extern that stands for a C function-like macro, with its
    /// body parsed once, by its declaration: two headers may each have an `F`.
    pub(super) fn collect_c_macros(&mut self, decls: &[rask_ast::decl::Decl]) {
        for decl in decls {
            match &decl.kind {
                // How C spells a record, for a macro's C (PP4).
                rask_ast::decl::DeclKind::Struct(s) => {
                    if let Some(c) = rask_ast::attr::c_name(&s.attrs) {
                        if let Some(id) = self.types.declared_type(decl.id) {
                            self.c_names.insert(id, (c, rask_ast::attr::c_name_header(&s.attrs)));
                        }
                    }
                }
                rask_ast::decl::DeclKind::Union(u) => {
                    if let Some(c) = rask_ast::attr::c_name(&u.attrs) {
                        if let Some(id) = self.types.declared_type(decl.id) {
                            self.c_names.insert(id, (c, rask_ast::attr::c_name_header(&u.attrs)));
                        }
                    }
                }
                rask_ast::decl::DeclKind::Extern(e) => {
                    let Some(attr) = rask_ast::attr::c_macro(&e.attrs) else {
                        // A function a macro's body may call.
                        let params = e.params.iter().filter_map(|p| p.ty.clone()).collect();
                        // By its C name: a macro's body calls it as C does.
                        self.c_functions.insert(e.c_symbol(), (params, e.ret_ty.clone(), e.is_variadic));
                        continue;
                    };
                    let params: Vec<String> = e.params.iter().map(|p| p.name.clone()).collect();
                    let body = attr.body.and_then(|text| {
                        rask_c_parse::cexpr::parse_body(&text, &params).map(|expr| (text, expr))
                    });
                    self.c_macros.insert(
                        decl.id,
                        super::type_defs::CMacroDef {
                            name: self.resolved.link_symbols.get(&decl.id).cloned().unwrap_or_else(|| e.name.clone()),
                            c_name: match rask_ast::attr::c_name(&e.attrs) {
                                Some(rask_ast::attr::CName::Spelled(c)) => c,
                                _ => e.name.clone(),
                            },
                            params,
                            body,
                            header: attr.header,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    /// CB3: the signature a program calls a `@context` extern through: the
    /// context parameter gone, and the callback a closure without it. The
    /// closure is `take`: C keeps it, so it outlives this frame and carries
    /// what it captured.
    pub(super) fn context_view(&self, name: &str, params: Vec<Type>, ret: Type) -> Option<Type> {
        let cc = self.c_contexts.get(name)?;
        let mut view = Vec::new();
        for (i, p) in params.into_iter().enumerate() {
            if i == cc.spec.context {
                continue;
            }
            if i == cc.spec.callback {
                let cb_params: Vec<rask_types::FnParam> = cc
                    .c_params
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != cc.spec.at)
                    .map(|(_, t)| rask_types::FnParam::borrowed(t.clone()))
                    .collect();
                view.push(rask_types::FnParam {
                    mode: rask_ast::ty::ParamMode::Take,
                    ty: Type::Fn { params: cb_params, ret: Box::new(cc.ret.clone()) },
                });
                continue;
            }
            view.push(rask_types::FnParam::borrowed(p));
        }
        Some(Type::Fn { params: view, ret: Box::new(ret) })
    }

    /// An argument past a variadic extern's fixed parameters, checked once
    /// its type is known.
    pub(super) fn note_variadic_arg(&mut self, ty: Type, span: Span) {
        self.pending_variadic.push((ty, span));
    }

    /// What C's `...` can take: numbers, `bool`, `char` and raw pointers,
    /// passed with C's default promotions. Anything that owns memory or has a
    /// Rask layout C can't read isn't one.
    pub(super) fn check_variadic_args(&mut self) {
        for (ty, span) in std::mem::take(&mut self.pending_variadic) {
            let ty = self.resolve_named(&self.ctx.apply(&ty));
            let ok = matches!(
                ty,
                Type::Bool | Type::Char | Type::I8 | Type::I16 | Type::I32 | Type::I64
                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::Isize | Type::Usize
                    | Type::F32 | Type::F64 | Type::RawPtr(_) | Type::Var(_) | Type::Error
            ) || matches!(&ty, Type::UnresolvedNamed(n) if rask_ast::target::is_c_scalar(n));
            if !ok {
                self.errors.push(TypeError::VariadicArg { ty, span });
            }
        }
    }

    /// CB1: a named function handed to C as a function pointer is one C can
    /// call: an `extern "C"` function, with a body or from a header. A Rask
    /// function's panics would unwind through C's frames. A closure is
    /// `c_callbacks`' to judge.
    pub(super) fn check_c_fn_pointers(&mut self) {
        let nodes: Vec<(rask_ast::NodeId, Span)> = self.c_fn_pointers.iter().map(|(n, s)| (*n, *s)).collect();
        for (node, span) in nodes {
            let Some(&sym) = self.resolved.resolutions.get(&node) else { continue };
            let Some(symbol) = self.resolved.symbols.get(sym) else { continue };
            let ok = match &symbol.kind {
                rask_resolve::SymbolKind::ExternFunction { .. } => true,
                rask_resolve::SymbolKind::Function { .. } => self.extern_c_fns.contains(&sym),
                // A variable holding a function value is a closure, not code.
                _ => false,
            };
            if !ok {
                self.errors.push(TypeError::NotCCallable { name: Some(symbol.name.clone()), span });
            }
        }
    }

    /// TM8: every union member is plain data. Checked once every type is
    /// registered, since a member may name one declared later.
    pub(super) fn check_union_members(&mut self, decls: &[rask_ast::decl::Decl]) {
        for decl in decls {
            let rask_ast::decl::DeclKind::Union(u) = &decl.kind else { continue };
            for f in &u.fields {
                let Ok(ty) = resolve_type_expr(&f.ty, &self.types) else { continue };
                if !self.plain_data(&ty, 0) {
                    self.errors.push(TypeError::UnionOwningMember {
                        union_name: u.name.clone(),
                        member: f.name.clone(),
                        ty: self.types.resolve_type_names(&ty),
                        span: f.ty_span,
                    });
                }
            }
        }
    }

    /// Bytes and nothing behind them that needs releasing.
    fn plain_data(&self, ty: &Type, depth: u32) -> bool {
        if depth > 32 {
            return true;
        }
        match ty {
            Type::Bool | Type::Char | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize | Type::Isize | Type::F32 | Type::F64
            | Type::RawPtr(_) | Type::Unit => true,
            // Reported where it's resolved; one error is enough.
            Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. } | Type::Error | Type::Var(_) => true,
            Type::Array { elem, .. } => self.plain_data(elem, depth + 1),
            // `*T?` is one word with null for `none` (mem.unsafe/PT6): a C
            // pointer that may be absent, as plain as `*T`.
            t if matches!(t.as_option(), Some(Type::RawPtr(_))) => true,
            Type::Named(id) => match self.types.get(*id) {
                Some(TypeDef::Struct { fields, is_resource, .. }) => {
                    !is_resource && fields.iter().all(|(_, t)| self.plain_data(t, depth + 1))
                }
                Some(TypeDef::Union { .. }) | Some(TypeDef::Primitive { .. }) => true,
                Some(TypeDef::NominalAlias { underlying, .. }) => self.plain_data(underlying, depth + 1),
                _ => false,
            },
            _ => false,
        }
    }

    pub(super) fn register_union(&mut self, u: &UnionDecl) -> rask_types::TypeId {
        let field_tys: Vec<(String, Span, Type)> = u
            .fields
            .iter()
            .map(|f| {
                let ty = resolve_type_expr(&f.ty, &self.types).unwrap_or(Type::Error);
                (f.name.clone(), f.name_span, ty)
            })
            .collect();
        // ER3/ER4: validate nested `T or E` in union field types (deferred).
        for (_, fspan, fty) in &field_tys {
            self.pending_result_validations.push((fty.clone(), *fspan));
        }
        let fields: Vec<_> = field_tys.into_iter().map(|(n, _, t)| (n, t)).collect();

        let union_id = self.types.register_type(TypeDef::Union {
            name: u.name.clone(),
            fields,
            field_decls: u.fields.iter().map(rask_types::MemberDecl::of).collect(),
        });
        self.types.note_layout_type(union_id);
        union_id
    }

    fn named_all(names: &[String]) -> Vec<TypeExpr> {
        names.iter().map(TypeExpr::named).collect()
    }

    /// `owner_params` are the receiver type's own parameters — `T` in
    /// `extend Ring<T>`. They're excluded from the method's list: the receiver
    /// binds them once, and a method claiming them again takes a *second* fresh
    /// variable per call that shadows the first, so `self.value.width()` loses
    /// the type it was already given (#872).
    ///
    /// The signature is read with the method's own parameters in scope on top
    /// of the owner's, which the caller has already pushed.
    /// GC9 for the writes `method_signature`'s syntactic scan can't see:
    /// `self.items.push(n)` writes when the field's type says `push` does,
    /// `self.inner.bump()` when `bump` is `mutate self`, and `self.helper()`
    /// when `helper` is, written or inferred. That needs every field and
    /// every method registered, so it runs after both, and turns a private
    /// plain `self` into `mutate self` where the body writes through a place.
    /// Callers then refuse a `let` receiver. check_fn asks the same question
    /// (`body_mutates_self_place`) for the body.
    ///
    /// A body that gives `self` away (`body_gives_away_self`: `return
    /// self.items`, or a call to a `take self` method on it) makes it
    /// `take self` instead, whatever else it does: the call then moves the
    /// receiver (#2737). That is recorded in `take_self_fns` for check_fn
    /// and lowering. Says whether it upgraded any.
    ///
    /// Methods written in the type's own body (`struct Bag { … func add(self)
    /// … }`) are asked too: skipped, `add` stayed a borrow at the call while
    /// its body wrote through `self`, so a `let` binding was changed (#2949).
    fn infer_self_mode_from_places(&mut self, decl: &Decl) -> bool {
        match &decl.kind {
            DeclKind::Impl(i) => {
                let Some(type_id) = self.impl_target_id(&i.target_ty) else { return false };
                // A field of a parameter type answers through the parameter's
                // bounds, the header's and the block's `where` (#2159).
                let mut block_bounds = declared_header_bounds(i, &self.types);
                for tp in &i.where_bounds {
                    block_bounds.entry(tp.name.clone()).or_default().extend(tp.bound_types());
                }
                self.infer_self_modes(type_id, &i.methods, i.interface.is_some(), block_bounds, decl.id)
            }
            DeclKind::Struct(rask_ast::decl::StructDecl { name, methods, .. })
            | DeclKind::Enum(rask_ast::decl::EnumDecl { name, methods, .. }) => {
                let Some(type_id) = self.types.get_type_id(name) else { return false };
                let bounds = self.types.param_bounds(type_id).iter().cloned().collect();
                self.infer_self_modes(type_id, methods, false, bounds, decl.id)
            }
            _ => false,
        }
    }

    /// `infer_self_mode_from_places` for one block of methods on `type_id`.
    /// A block that fills in an interface (`conformance`) gets only `mutate`.
    fn infer_self_modes(
        &mut self,
        type_id: rask_types::TypeId,
        methods: &[FnDecl],
        conformance: bool,
        block_bounds: std::collections::HashMap<String, Vec<TypeExpr>>,
        decl_id: rask_ast::NodeId,
    ) -> bool {
        let self_ty = Type::Named(type_id);
        let saved_bounds = std::mem::take(&mut self.current_type_param_bounds);
        let mut upgrade: Vec<(String, SelfParam)> = Vec::new();
        for m in methods {
            let plain = m.params.iter().any(|p| p.name == "self" && !p.is_mutate && !p.is_take);
            if m.is_pub || !plain {
                continue;
            }
            self.current_type_param_bounds = block_bounds.clone();
            for tp in m.type_params.iter().filter(|tp| !tp.bounds.is_empty()) {
                self.current_type_param_bounds.entry(tp.name.clone()).or_default().extend(tp.bound_types());
            }
            // A method that fills in an interface's takes the receiver the
            // way the interface says, so only `mutate` is inferred there.
            let mode = if !conformance && self.body_gives_away_self(&m.body, &self_ty) {
                // check_fn and lowering read the decision from here.
                self.take_self_fns.insert(m.id);
                SelfParam::Take
            } else if !Self::body_assigns_self(&m.body) && self.body_mutates_self_place(&m.body, &self_ty) {
                SelfParam::Mutate
            } else {
                continue;
            };
            let filed = self
                .filed_methods
                .decls
                .get(&(decl_id, m.name.clone()))
                .cloned()
                .unwrap_or_else(|| m.name.clone());
            upgrade.push((filed, mode));
        }
        self.current_type_param_bounds = saved_bounds;
        let mut changed = false;
        if upgrade.is_empty() {
            return changed;
        }
        if let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } | TypeDef::NominalAlias { methods, .. }) =
            self.types.get_mut(type_id)
        {
            for sig in methods.iter_mut() {
                let Some((_, mode)) = upgrade.iter().find(|(n, _)| *n == sig.name) else { continue };
                // Only ever up: plain to `mutate` to `take`.
                let rank = |m: &SelfParam| match m {
                    SelfParam::None | SelfParam::Value => 0,
                    SelfParam::Mutate => 1,
                    SelfParam::Take => 2,
                };
                if rank(mode) > rank(&sig.self_param) {
                    sig.self_param = mode.clone();
                    changed = true;
                }
            }
        }
        changed
    }

    /// The interfaces whose methods the language calls on any type with a
    /// fixed shape: `{x:debug}` calls `func debug(self) -> string`
    /// (stdlib.fmt/G3), and `x.clone()`, a derived clone and a container's
    /// clone call `func clone(self) -> Self` (type.generics/CL2). A type's own
    /// method under one of their names replaces what every type derives, so
    /// it has to have the shape the interface declares: `debug(self, n: i64)`
    /// rendered with a garbage `n`, and one answering `i64` crashed (#2463).
    const CALLED_BY_THE_LANGUAGE: [&'static str; 2] = ["Debug", "Cloneable"];

    /// Refuses a type's own method with a language-called name and another
    /// shape. A block for that very interface (`block_for`) is skipped: its
    /// conformance check already holds the method to the declaration.
    fn check_own_shapes(&mut self, ty: &str, owner: rask_types::TypeId, decls: &[FnDecl], sigs: &[MethodSig], block_for: Option<&str>) {
        let checker = crate::interfaces::InterfaceChecker::new(&self.types);
        let mut wrong = Vec::new();
        for (m, sig) in decls.iter().zip(sigs) {
            for interface in Self::CALLED_BY_THE_LANGUAGE {
                if block_for == Some(interface) {
                    continue;
                }
                if checker.fits_declared(interface, &m.name, sig, owner) == Some(false) {
                    wrong.push((interface, checker.format_signature(sig), m.span));
                }
            }
        }
        for (interface, found, span) in wrong {
            self.errors.push(if interface == "Debug" {
                TypeError::DebugSignatureMismatch { ty: ty.to_string(), found, span }
            } else {
                TypeError::CloneSignatureMismatch { ty: ty.to_string(), found, span }
            });
        }
    }

    pub(super) fn method_signature(
        &mut self,
        m: &FnDecl,
        owner_params: &[String],
        owner_patterns: &[TypeExpr],
        header_params: &[String],
    ) -> MethodSig {
        self.method_spans.insert(m.id, m.span);
        let outer = self.types.push_type_params(signature_type_param_names(m));
        // A stdlib interface's default copied into a program type reads its
        // types the way the stdlib wrote them: `IoError` is io's (#1624).
        let sig = self.in_code_at(m.span, |this| {
            this.method_signature_scoped(m, owner_params, owner_patterns, header_params)
        });
        self.types.pop_type_params(outer);
        sig
    }

    fn method_signature_scoped(
        &self,
        m: &FnDecl,
        owner_params: &[String],
        owner_patterns: &[TypeExpr],
        header_params: &[String],
    ) -> MethodSig {
        let self_param_decl = m.params.iter().find(|p| p.name == "self");
        let self_param = match self_param_decl {
            Some(p) if p.is_take => SelfParam::Take,
            Some(p) if p.is_mutate => SelfParam::Mutate,
            Some(_) => {
                // GC9: a private method that assigns through `self`. Writes
                // through calls wait for every signature: see
                // `infer_self_mode_from_places`.
                if !m.is_pub && Self::body_assigns_self(&m.body) {
                    SelfParam::Mutate
                } else {
                    SelfParam::Value
                }
            }
            None => SelfParam::None,
        };

        // GC24: what a conformance leaves out is the interface's.
        let from_interface = self
            .gradual
            .typed_by_conformance
            .contains(&m.id)
            .then(|| self.inferred_fn_types.get(&m.id))
            .flatten();
        let params: Vec<_> = m
            .params
            .iter()
            .filter(|p| p.name != "self")
            .enumerate()
            .map(|(k, p)| {
                let unwritten = from_interface.map_or(Type::Error, |(params, _)| params[k].1.clone());
                let ty = p
                    .ty
                    .as_ref()
                    .map_or(Ok(unwritten), |t| resolve_type_expr(t, &self.types))
                    .unwrap_or(Type::Error);
                let mode = if p.is_take {
                    ParamMode::Take
                } else if p.is_mutate {
                    ParamMode::Mutate
                } else {
                    ParamMode::Borrow
                };
                (ty, mode)
            })
            .collect();

        let param_names: Vec<String> = m
            .params
            .iter()
            .filter(|p| p.name != "self")
            .map(|p| p.name.clone())
            .collect();

        let defaults = m
            .params
            .iter()
            .filter(|p| p.name != "self")
            .map(|p| p.default.clone())
            .collect();

        let ret = m
            .ret_ty
            .as_ref()
            .map(|t| resolve_type_expr(t, &self.types).unwrap_or(Type::Error))
            .unwrap_or_else(|| from_interface.map_or(Type::Unit, |(_, ret)| ret.clone()));

        let broadcast = m
            .attrs
            .iter()
            .filter(|a| a.is("broadcast"))
            .filter_map(|a| a.positional()?.string())
            .filter_map(|n| param_names.iter().position(|p| *p == n))
            .collect();
        MethodSig {
            param_names,
            broadcast,
            doc: m.doc.clone(),
            origin: rask_types::MethodOrigin::Declared,
            decl: (m.id != rask_ast::NodeId::DUMMY).then_some(m.id),
            effect: m.declared_effects(),
            is_public: m.is_pub,
            // The parser folds `<E>` into the declared name for display, so the
            // stored name is `tag<E>`. Method lookup compares against what the
            // call site writes — `tag` — so strip it back off and keep the
            // parameters where they can be instantiated.
            name: m.name.as_str().to_string(),
            self_param,
            params,
            ret,
            // PC1, the same rule a free function gets: the explicit `<T>` list
            // plus every single uppercase letter appearing in the signature.
            //
            // This used to read the explicit list only. A stdlib method almost
            // never has one — `Handles.add(take h: Handle<T>)`
            // declares `T` by using it — so nothing gave `T` a variable, the
            // argument had nothing to bind to, and the handle's payload stayed
            // unresolved all the way to MIR (#963).
            type_params: {
                let declared: std::collections::HashMap<&str, &rask_ast::decl::TypeParam> = m
                    .type_params
                    .iter()
                    .map(|tp| (tp.name.as_str(), tp))
                    .collect();
                // A name the header introduced belongs to the receiver too,
                // even though the declaration never mentions it: `K` and `V` in
                // `extend Sequence<(K, V)>` are the receiver's, bound from its
                // element type. Counted as the method's own they took a fresh
                // variable per call with nothing to bind it, and `to_map`'s
                // `Map<K, V>` return type stayed open (#1046).
                let from_header = |name: &String| {
                    owner_patterns
                        .iter()
                        .any(|p| super::generics::pattern_names(p, header_params).iter().any(|n| n == name))
                };
                signature_type_param_names(m)
                    .into_iter()
                    .filter(|name| !owner_params.iter().any(|o| o == name))
                    .filter(|name| !from_header(name))
                    .map(|name| {
                        let bounds = declared
                            .get(name.as_str())
                            .map(|tp| tp.bound_types())
                            .unwrap_or_default();
                        (name, bounds)
                    })
                    .collect()
            },
            lengths: m.type_params.iter().filter(|tp| tp.is_comptime).map(|tp| tp.name.clone()).collect(),
            owner_patterns: owner_patterns.to_vec(),
            header_params: header_params.to_vec(),
            owner_bounds: Vec::new(),
            defaults,
        }
    }

    // ------------------------------------------------------------------------
    // ER42/L1: Transitive linearity — a struct/enum that contains a linear
    // field (directly or via nested struct/enum/tuple/etc.) is itself linear.
    // Drives ownership-checker consumption obligations and the ER43 wildcard
    // ban during pattern matching.
    // ------------------------------------------------------------------------

    fn propagate_resource_linearity(&mut self) {
        use rask_types::TypeId;

        loop {
            let mut changed = false;
            let type_count = self.types.types.len();
            for idx in 0..type_count {
                let id = TypeId(idx as u32);
                let def = self.types.get(id).unwrap().clone();
                match &def {
                    TypeDef::Struct { fields, is_transitive_resource, .. } => {
                        if *is_transitive_resource { continue; }
                        let has_linear_field = fields.iter().any(|(_, ty)| {
                            self.types.type_is_transitive_resource(ty)
                        });
                        if has_linear_field {
                            if let Some(TypeDef::Struct { is_transitive_resource, .. }) = self.types.get_mut(id) {
                                *is_transitive_resource = true;
                                changed = true;
                            }
                        }
                    }
                    TypeDef::Enum { variants, is_transitive_resource, .. } => {
                        if *is_transitive_resource { continue; }
                        let has_linear_payload = variants.iter().any(|(_, fts)| {
                            fts.iter().any(|ty| self.types.type_is_transitive_resource(ty))
                        });
                        if has_linear_payload {
                            if let Some(TypeDef::Enum { is_transitive_resource, .. }) = self.types.get_mut(id) {
                                *is_transitive_resource = true;
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !changed { break; }
        }
    }

    // ------------------------------------------------------------------------
    // Auto-Derive: inject synthetic methods for Equal, Hashable, Default, Clone, Comparable, Debug
    // Runs after all types and impl methods are registered.
    // ------------------------------------------------------------------------

    /// The type as its own methods see it. A generic type's derived signatures
    /// have to name the parameters (`Pair<T>`, not `Pair`), or the substitution at
    /// the call site has nothing to replace and the argument is expected at the
    /// bare type constructor. `h == kept` on two `Handle<Entity>` values then
    /// reported "expected `Handle`, found `Handle<Entity>`" — the derived `eq`
    /// took its parameter as bare `Handle` (#661).
    pub(super) fn self_type_with_params(id: rask_types::TypeId, type_params: &[String]) -> Type {
        if type_params.is_empty() {
            return Type::Named(id);
        }
        Type::Generic {
            base: id,
            args: type_params
                .iter()
                .map(|p| rask_types::GenericArg::Type(Box::new(Type::UnresolvedNamed(p.clone()))))
                .collect(),
        }
    }

    /// Which types derive which of `eq`, `hash`, `clone` and `compare`,
    /// decided all at once.
    ///
    /// A type's derive can depend on its own — `Node(Vec<Tree>)`, a JSON value
    /// holding an array of JSON values — or on a type declared below it.
    /// Asked one type at a time in declaration order, both answered no: the
    /// type had no `clone` (#1428), and `==` on it was a type error (#1433).
    /// Start from every candidate and drop the ones a field rules out until
    /// nothing changes. `auto_derive_interfaces` then asks its per-field
    /// questions against this answer and gets the same answer back.
    fn derivable_methods(&mut self) -> std::collections::HashSet<(rask_types::TypeId, &'static str)> {
        use rask_types::TypeId;
        const DERIVABLE: [&str; 4] = ["eq", "hash", "clone", "compare"];
        let mut candidates: Vec<(TypeId, &'static str, DeriveShape)> = Vec::new();
        for idx in 0..self.types.types.len() {
            let id = TypeId(idx as u32);
            let Some(shape) = self.derive_shape(id) else { continue };
            for m in DERIVABLE {
                if shape.methods.iter().any(|s| s.name == m) {
                    continue;
                }
                if m != "clone" && self.no_structural_compare(id) {
                    continue;
                }
                if m == "clone" && self.frees_itself(id) {
                    continue;
                }
                if self.eq_cancels(id, &shape, m) {
                    continue;
                }
                candidates.push((id, m, shape.clone()));
            }
        }
        let mut set: std::collections::HashSet<(TypeId, &'static str)> =
            candidates.iter().map(|(id, m, _)| (*id, *m)).collect();
        loop {
            self.derive_assumed = set.clone();
            let keep: std::collections::HashSet<(TypeId, &'static str)> = candidates
                .iter()
                .filter(|(id, m, shape)| set.contains(&(*id, *m)) && self.parts_derive(shape, m))
                .map(|(id, m, _)| (*id, *m))
                .collect();
            if keep.len() == set.len() {
                return set;
            }
            set = keep;
        }
    }

    /// A handle that frees itself is a pointer to state it owns, with no
    /// fields to copy: a copied pointer would leave two owners to free one
    /// block. It clones only by declaring `clone`, and so does anything
    /// holding one.
    fn frees_itself(&self, id: rask_types::TypeId) -> bool {
        self.types.get(id).and_then(|d| d.runtime_handle()).is_some_and(|h| h.release.is_some())
    }

    /// Whether a type gets no structural `eq`, `hash` or `compare` of its own.
    ///
    /// type.reads-as/RA6: comparing a value is reading it, so a type that
    /// reads as a field compares and hashes as that field.
    ///
    /// A `Sequence` or `SequenceMut` is declared as an empty struct, but its
    /// value is a closure: there is nothing to compare, and deriving from the
    /// empty field list claimed `hash` and `compare` that codegen then
    /// couldn't find, for the sequence and for any struct holding one.
    fn no_structural_compare(&self, id: rask_types::TypeId) -> bool {
        let ty = Type::Named(id);
        matches!(self.types.get(id), Some(TypeDef::Struct { reads_as: Some(_), .. }))
            || self.types.is_lang(&ty, rask_types::LangItem::Sequence)
            || self.types.is_lang(&ty, rask_types::LangItem::SequenceMut)
    }

    /// What deriving reads off a struct or enum: its fields' (or payloads')
    /// types, its type parameters and the methods it already has. `None` for
    /// anything that derives nothing, a `@resource` struct among them.
    fn derive_shape(&self, id: rask_types::TypeId) -> Option<DeriveShape> {
        let (parts, methods, type_params, comptime_params) = match self.types.get(id)? {
            TypeDef::Struct { fields, methods, is_resource: false, type_params, comptime_params, .. } => {
                (fields.iter().map(|(_, ty)| ty.clone()).collect(), methods, type_params, comptime_params)
            }
            TypeDef::Enum { variants, methods, type_params, comptime_params, .. } => {
                (variants.iter().flat_map(|(_, f)| f.iter().cloned()).collect(), methods, type_params, comptime_params)
            }
            _ => return None,
        };
        Some(DeriveShape {
            parts,
            type_params: type_params.clone(),
            comptime_params: comptime_params.clone(),
            methods: methods.clone(),
        })
    }

    /// Whether a type of this shape derives `method`: each field has it, and
    /// `hash` also needs `eq` (HA1). A raw pointer field clones by copying the
    /// address: a struct that owns what its pointer points at is a
    /// `@resource`, which has no clone at all (mem.unsafe/UT4).
    fn parts_derive(&self, shape: &DeriveShape, method: &str) -> bool {
        let all = |m: &str| shape.parts.iter().all(|ty| self.type_has_method_in(ty, m, &shape.type_params));
        // A part whose `clone` is refused can't be copied field by field.
        let copies = || method != "clone" || !shape.parts.iter().any(|ty| self.types.clone_refused(ty));
        all(method) && (method != "hash" || all("eq")) && copies()
    }

    /// File `sig`, declared in block `block`, under a name of its own built
    /// from its block's header: `join` in `extend Sequence<string>` becomes
    /// `join__string`. A call reaches it through `TypeTable::filed_methods`,
    /// which `resolve_method` and the lookups by plain name all read.
    /// The instance two `extend` headers both fit, written out, or `None`
    /// when no instance fits both. Each block's own parameters stand for any
    /// type, and a `where` clause narrows them: `extend Opt<T> where T: Show`
    /// and `extend Opt<string>` meet only if `string` is a `Show`.
    fn headers_meet(&self, base: &str, a: &MethodSig, b: &MethodSig) -> Option<String> {
        if a.owner_patterns.len() != b.owner_patterns.len() {
            return None;
        }
        // The two blocks name their parameters independently, and both may
        // say `T`; the first block's are renamed apart.
        let rename = |p: &str| format!("{p}'0");
        let renamed: std::collections::HashMap<String, Type> =
            a.header_params.iter().map(|p| (p.clone(), Type::UnresolvedNamed(rename(p)))).collect();
        let resolve = |t: &TypeExpr| {
            super::parse_type::resolve_type_expr(t, &self.types).unwrap_or_else(|_| Type::UnresolvedNamed(t.to_string()))
        };
        let params: Vec<String> =
            a.header_params.iter().map(|p| rename(p)).chain(b.header_params.iter().cloned()).collect();
        let mut bound = std::collections::HashMap::new();
        let mut instance = Vec::new();
        for (x, y) in a.owner_patterns.iter().zip(&b.owner_patterns) {
            let x = crate::interfaces::substitute_type(&resolve(x), &renamed);
            let y = resolve(y);
            if !self.could_coincide(&x, &y, &params, &mut bound) {
                return None;
            }
            instance.push(y);
        }
        // A parameter bound to a type that is fully known has to meet the
        // block's `where` clause there.
        let settled = |p: &str| -> Option<Type> {
            let mut t = bound.get(p)?.clone();
            for _ in 0..params.len() {
                t = crate::interfaces::substitute_type(&t, &bound);
            }
            (!params.iter().any(|q| super::resolve::mentions_param(&t, q))).then_some(t)
        };
        let clauses = a
            .owner_bounds
            .iter()
            .map(|(p, bs)| (rename(p), bs))
            .chain(b.owner_bounds.iter().map(|(p, bs)| (p.clone(), bs)));
        for (p, bs) in clauses {
            if let Some(t) = settled(&p) {
                if !bs.iter().all(|iface| self.meets_bound(&t, iface, &[])) {
                    return None;
                }
            }
        }
        let shown: Vec<String> = instance
            .iter()
            .map(|t| {
                let mut t = t.clone();
                for _ in 0..params.len() {
                    t = crate::interfaces::substitute_type(&t, &bound);
                }
                self.types.display_type(&t)
            })
            .collect();
        Some(format!("{base}<{}>", shown.join(", ")))
    }

    fn file_method(&mut self, type_id: rask_types::TypeId, block: rask_ast::NodeId, sig: &mut MethodSig) {
        let suffix: String = sig
            .owner_patterns
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join("_")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let plain = sig.name.clone();
        let filed = format!("{plain}__{suffix}");
        let list = self.types.filed_methods.entry((type_id, plain.clone())).or_default();
        if !list.contains(&filed) {
            list.push(filed.clone());
        }
        self.filed_methods.decls.insert((block, plain), filed.clone());
        sig.name = filed;
    }

    /// Whether `name` is written for every instance of type `id`, so nothing
    /// is derived under it. A method declared only for some instances
    /// (`extend Bx<i64> { func debug }`) leaves the derived one to the rest:
    /// it moves to a name of its own (`debug__i64`), a call on a `Bx<i64>`
    /// still picks it by header, and every other `Bx` gets the derived
    /// `debug`. Taking the plain name for every instance ran the `i64` body
    /// on a `Bx<string>`, or refused `bs.debug()` outright (#2464).
    ///
    /// A narrowed method in a conformance block isn't moved: such a block
    /// isn't filed by name, so it keeps the name and the type derives
    /// nothing under it, as before.
    fn written_for_every_instance(&mut self, id: rask_types::TypeId, name: &str) -> bool {
        let filed = self.types.filed_methods.get(&(id, name.to_string())).cloned().unwrap_or_default();
        let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) = self.types.get(id) else {
            return false;
        };
        let written: Vec<&MethodSig> =
            methods.iter().filter(|m| m.name == name || filed.contains(&m.name)).collect();
        if written.is_empty() {
            return false;
        }
        if written.iter().any(|m| !Self::header_has_shape(m)) {
            return true;
        }
        if !written.iter().any(|m| m.name == name) {
            return false;
        }
        let Some(&block) = self.inherent_method_blocks.get(&(id, name.to_string())) else {
            return true;
        };
        let mut sig = methods.iter().find(|m| m.name == name).cloned().expect("checked above");
        self.file_method(id, block, &mut sig);
        if let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) = self.types.get_mut(id) {
            if let Some(m) = methods.iter_mut().find(|m| m.name == name) {
                *m = sig;
            }
        }
        false
    }

    /// OC1: the program's type writes its own `eq` and not `method`, so
    /// deriving `method` from the fields could break `a == b` ⇒
    /// `hash(a) == hash(b)` or `compare` agreeing with `==`.
    ///
    /// Not the stdlib's types: what a `Vec` or `Map` conforms to is the
    /// language's to say (type.generics/XC1, CO1), and those rules have
    /// messages of their own.
    fn eq_cancels(&self, id: rask_types::TypeId, shape: &DeriveShape, method: &str) -> bool {
        let written = |name: &str| shape.methods.iter().any(|m| m.name == name);
        matches!(method, "hash" | "compare")
            && written("eq")
            && !written(method)
            && !matches!(self.types.declared_by(id), super::type_table::TypeOwner::Stdlib)
    }

    fn auto_derive_interfaces(&mut self) {
        use rask_types::TypeId;

        self.derive_assumed = self.derivable_methods();
        for idx in 0..self.types.types.len() {
            let id = TypeId(idx as u32);
            let Some(shape) = self.derive_shape(id) else { continue };
            let (methods, type_params) = (&shape.methods, &shape.type_params);
            let self_ty = Self::self_type_with_params(id, type_params);
            let mut declared = std::collections::HashSet::new();
            for name in ["eq", "hash", "clone", "compare", "lt", "le", "gt", "ge", "debug"] {
                if self.written_for_every_instance(id, name) {
                    declared.insert(name);
                }
            }
            let declared = |name: &str| declared.contains(name);
            let sig = |name: &str, self_param: SelfParam, params: Vec<(Type, ParamMode)>, ret: Type| MethodSig {
                param_names: Vec::new(),
                broadcast: Vec::new(),
                origin: rask_types::MethodOrigin::Structural,
                decl: None,
                effect: Default::default(),
                is_public: true,
                owner_patterns: Vec::new(),
                header_params: Vec::new(),
                owner_bounds: Vec::new(),
                lengths: Vec::new(),
                type_params: Vec::new(),
                name: name.to_string(),
                self_param,
                params,
                ret,
                defaults: Vec::new(),
                doc: None,
            };
            let other = vec![(self_ty.clone(), ParamMode::Borrow)];

            // EQ1/EQ3, HA1, CL1/CL2, CO1/ORD2: each when every field or
            // payload has it (`parts_derive`). No `default`: there is no
            // Default interface (type.generics, "No Default Interface").
            let reads = self.no_structural_compare(id);
            let eq_ok = !reads && self.parts_derive(&shape, "eq");
            let hash_ok = !reads && self.parts_derive(&shape, "hash");
            let clone_ok = !self.frees_itself(id) && self.parts_derive(&shape, "clone");
            let cmp_ok = !reads && self.parts_derive(&shape, "compare");

            // OC1: a written `eq` takes away the derived `hash` and
            // `compare`, which would still read every field and so could
            // disagree with it. Remembered so a use can say why (OC2).
            let cancel_hash = hash_ok && self.eq_cancels(id, &shape, "hash");
            let cancel_cmp = cmp_ok && self.eq_cancels(id, &shape, "compare");
            if cancel_hash || cancel_cmp {
                let eq_at = methods
                    .iter()
                    .find(|m| m.name == "eq")
                    .and_then(|m| m.decl)
                    .and_then(|d| self.method_spans.get(&d).copied())
                    .or_else(|| self.types.declared_at(id))
                    .unwrap_or(rask_ast::Span::new(0, 0));
                let cancelled = [(cancel_hash, "Hashable", "hash"), (cancel_cmp, "Comparable", "compare")]
                    .into_iter()
                    .filter(|(cancelled, ..)| *cancelled)
                    .filter_map(|(_, iface, method)| Some((self.types.stdlib_interface(iface)?, method)))
                    .collect();
                self.types.eq_cancels.insert(id, super::type_table::EqCancels { eq_at, cancelled });
            }
            let hash_ok = hash_ok && !cancel_hash;
            let cmp_ok = cmp_ok && !cancel_cmp;

            // A derived `eq` reads each field's `eq`, so a field typed by a
            // parameter makes it conditional, like a written `extend Bx<T>
            // where T: Equal`. `clone` the same: an unconditional one let a
            // generic body clone a `Wr<T>` and so clone a `@resource` `T`.
            let held = |iface: &str, mut s: MethodSig| {
                s.owner_bounds = Self::derive_bounds(&shape, iface);
                s
            };
            let mut new_methods = Vec::new();
            if eq_ok && !declared("eq") {
                new_methods.push(held("Equal", sig("eq", SelfParam::Value, other.clone(), Type::Bool)));
            }
            if hash_ok && !declared("hash") {
                new_methods.push(held("Hashable", sig("hash", SelfParam::Value, vec![], Type::U64)));
            }
            if clone_ok && !declared("clone") {
                new_methods.push(held("Cloneable", sig("clone", SelfParam::Value, vec![], self_ty.clone())));
            }
            if cmp_ok && !declared("compare") {
                let ordering_ty = self.ordering_type();
                new_methods.push(held("Comparable", sig("compare", SelfParam::Value, other.clone(), ordering_ty)));
                // ORD1: lt/le/gt/ge derived from compare
                for op in ["lt", "le", "gt", "ge"] {
                    if !declared(op) {
                        new_methods.push(held("Comparable", sig(op, SelfParam::Value, other.clone(), Type::Bool)));
                    }
                }
            }
            // G2: auto-derive debug for all types
            if !declared("debug") {
                new_methods.push(sig("debug", SelfParam::Value, vec![], Type::String));
            }
            if let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) = self.types.get_mut(id) {
                methods.extend(new_methods);
            }

            // G1: mark auto-derived conformances so the nominal check
            // accepts eligible types without an explicit `T implements`.
            // A conformance whose methods carry a `where` carries it too, so a
            // `T: Equal` bound refuses `Bx<Sock>` as `==` on it does.
            //
            // A `clone` the type writes for every instance is its clone
            // whatever its fields are (CL2), so it is Cloneable without
            // deriving one. A `Fresh` holding an `any Grows` wrote one and was
            // refused as a `Vec<Fresh>` element, while a struct holding that
            // `Vec` derived a clone that called it.
            let own_clone = declared("clone") && !self.types.is_linear_value(&self_ty);
            for (ok, iface) in [(eq_ok, "Equal"), (hash_ok, "Hashable"), (cmp_ok, "Comparable"), (clone_ok, "Cloneable")] {
                let own = iface == "Cloneable" && own_clone;
                if !ok && !own {
                    continue;
                }
                self.types.record_derived_conformance(id, iface);
                if own {
                    continue;
                }
                let condition = Self::derive_bounds(&shape, iface);
                if !condition.is_empty() {
                    self.types.record_conformance_condition(id, &TypeExpr::named(iface), condition);
                }
            }
            self.types.record_derived_conformance(id, "Debug");
        }
        self.derive_assumed.clear();
    }

    /// The `where` clause a derived method carries: each type parameter a
    /// field or payload mentions has to meet `iface`. A parameter no field
    /// mentions (`Id<T> { n: i64 }`) asks nothing, and neither does a
    /// `comptime N`: it is a number, the length in `[i64; N]`, and `Buf<2>`
    /// binds it to 2, which has no `eq` to ask for (#2571).
    fn derive_bounds(shape: &DeriveShape, iface: &str) -> Vec<(String, Vec<TypeExpr>)> {
        shape
            .type_params
            .iter()
            .filter(|p| !shape.comptime_params.contains(p))
            .filter(|p| shape.parts.iter().any(|ty| ty.mentions_type_param(&|n| n == p.as_str())))
            .map(|p| (p.clone(), vec![TypeExpr::named(iface)]))
            .collect()
    }

    /// The Comparable family — `compare` and the four operators ORD1 derives
    /// from it.
    fn is_ordering_method(method: &str) -> bool {
        matches!(method, "compare" | "lt" | "le" | "gt" | "ge")
    }

    /// Check if a type has a given method (for auto-derive field checking).
    pub(super) fn type_has_method(&self, ty: &Type, method: &str) -> bool {
        self.type_has_method_in(ty, method, &[])
    }

    /// A struct or enum that has no `clone`, and the first field (or
    /// variant payload) that kept it from deriving one: its name and type.
    /// `None` when the type clones, or isn't a struct or enum.
    pub(super) fn missing_clone(&self, ty: &Type) -> Option<Option<(String, String)>> {
        let id = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => *id,
            _ => return None,
        };
        let (methods, params, parts): (_, _, Vec<(String, &Type)>) = match self.types.get(id)? {
            TypeDef::Struct { methods, type_params, fields, .. } => {
                (methods, type_params, fields.iter().map(|(n, t)| (n.clone(), t)).collect())
            }
            TypeDef::Enum { methods, type_params, variants, .. } => (
                methods,
                type_params,
                variants.iter().flat_map(|(n, ts)| ts.iter().map(move |t| (n.clone(), t))).collect(),
            ),
            _ => return None,
        };
        // `extend Gx<i64> { func clone }` is that instance's own.
        let instance_clone = crate::reflect::instance_method(&self.types, ty, "clone").is_some();
        if instance_clone || methods.iter().any(|m| m.name == "clone") || self.derive_assumed.contains(&(id, "clone")) {
            return None;
        }
        Some(
            parts
                .into_iter()
                .find(|(_, t)| !self.type_has_method_in(t, "clone", params))
                .map(|(n, t)| (n, self.types.display_type(t))),
        )
    }

    /// `type_has_method` inside a generic type's declaration, whose own
    /// parameters are `params`.
    ///
    /// A parameter clones: `.clone()` on a `T` is written once and means the
    /// instantiation's own clone, a copy for a scalar (#1210). It counts as
    /// having `eq`, `hash` and `compare` too, but only for deriving: what is
    /// derived from it is held back to the instances whose argument has them
    /// (`derive_bounds`), so `Bx<i64> == Bx<i64>` compares and `Bx<Sock>`
    /// has no `eq`.
    pub(super) fn type_has_method_in(&self, ty: &Type, method: &str, params: &[String]) -> bool {
        // A `Heap`'s clone is a new block holding a clone of its payload.
        if let Some(payload) = ty.heap_payload() {
            return method == "clone"
                && self.type_has_method_in(payload, method, params)
                && self.types.heap_payload_clones(payload);
        }
        // A `Shared` clones as one more handle on the same box, whatever it
        // holds and whatever its strategy (conc.sync). It has no declaration
        // to ask: the compiler provides it. Answered `false`, a struct
        // holding one derived no `clone`, and its `.clone()` copied the
        // handle in place without a reference; neither copy was released,
        // and the box leaked (#2490).
        if self.is_shared_box(ty) {
            return method == "clone";
        }
        match ty {
            // Primitives: what their conformances require (CO4 makes floats
            // Comparable, HA4 keeps them out of Hashable). A raw pointer is
            // an address and copies and compares as one (mem.unsafe/UT4).
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64 | Type::Bool | Type::Char | Type::Unit
            | Type::String | Type::Bytes | Type::RawPtr(_) => crate::interfaces::primitive_conformances(ty)
                .iter()
                .any(|i| crate::interfaces::interface_requires(i, method)),
            // A type that names itself in its own fields — `Node(Vec<Tree>)` —
            // is registered with that use still a name, because the type
            // didn't exist yet when its fields were read.
            Type::UnresolvedNamed(name) if params.contains(name) => {
                matches!(method, "clone" | "eq" | "hash") || Self::is_ordering_method(method)
            }
            Type::UnresolvedNamed(name) => match self.types.get_type_id(name) {
                Some(id) => self.type_has_method_in(&Type::Named(id), method, params),
                None => false,
            },
            // Named types: check registered methods
            Type::Named(id) => {
                if let Some(def) = self.types.get(*id) {
                    match def {
                        TypeDef::Struct { methods, .. } |
                        TypeDef::Enum { methods, .. } => {
                            // The four operators ORD1 derives answer with `compare`;
                            // every other derived method is its own entry.
                            let family = if Self::is_ordering_method(method) { "compare" } else { method };
                            // A written `clone` of another shape is no copy
                            // a holder can call (CL2).
                            methods.iter().any(|m| m.name == method && (method != "clone" || self.types.clone_shaped(m, *id)))
                                || self.derive_assumed.contains(&(*id, family))
                        }
                        // A newtype has what its `extend` blocks write, and
                        // what an interface in its `implements` clause
                        // declares when the wrapped type has it: that runs
                        // the wrapped type's body (T11, T12). Answering
                        // `false` here left `(Cb, i64)` and `Cb?` with no
                        // clone for a `type Cb = func() -> i64 implements
                        // Cloneable` (#2627). The newtype's own parameters
                        // clone inside its declaration; the `Generic` arm
                        // checks the arguments.
                        TypeDef::NominalAlias { methods, with_interfaces, underlying, type_params, .. } => {
                            if methods.iter().any(|m| m.name == method && (method != "clone" || self.types.clone_shaped(m, *id))) {
                                return true;
                            }
                            let family = if Self::is_ordering_method(method) { "compare" } else { method };
                            let checker = crate::interfaces::InterfaceChecker::new(&self.types);
                            let declared = with_interfaces
                                .iter()
                                .any(|i| checker.interface_methods_written(i).iter().any(|m| m.name == family));
                            if !declared {
                                return false;
                            }
                            let key = (*id, method.to_string());
                            if self.newtypes_asked.borrow().contains(&key) {
                                return true;
                            }
                            self.newtypes_asked.borrow_mut().push(key);
                            let mut inner: Vec<String> = params.to_vec();
                            inner.extend(type_params.iter().cloned());
                            let has = self.type_has_method_in(underlying, method, &inner);
                            self.newtypes_asked.borrow_mut().pop();
                            has
                        }
                        _ => false,
                    }
                } else {
                    false
                }
            }
            // Option/Result: delegate to the inner types, except for order.
            //
            // `T?` and `T or E` are operator-only — the wrapper shapes have no
            // methods (std.api/SD4) — but eq, hash and clone are
            // generated over the whole slot, so a struct with an optional field
            // still gets them. Ordering has no such implementation: claiming a
            // wrapper is Comparable made the checker derive a `compare` that
            // codegen then refused, "ordering comparison on a field of type
            // Result { ok: String, err: None } — there is no order defined for
            // it", when the derive was finally reached (#1249). So a wrapper is
            // not Comparable, and neither is a struct holding one.
            t if t.is_option() => {
                !Self::is_ordering_method(method)
                    && t.as_option()
                        .map(|inner| self.type_has_method_in(inner, method, params))
                        .unwrap_or(false)
            }
            Type::Result { ok, err } => {
                !Self::is_ordering_method(method)
                    && self.type_has_method_in(ok, method, params)
                    && self.type_has_method_in(err, method, params)
            }
            // Tuples: all elements must have the method
            Type::Tuple(elems) => elems.iter().all(|e| self.type_has_method_in(e, method, params)),
            // A link compares, hashes and copies as the word naming its node,
            // whatever the node holds (mem.racks/RK2). Its declaration has no
            // methods to find, so asked like any other generic it had none,
            // and a tuple or struct holding one derived no `eq` or `hash`: a
            // map keyed by `(string, Link<T>)` hashed the string's pointer
            // and missed equal keys (#3068).
            t if self.types.is_lang(t, rask_types::LangItem::Link) => self.has_by_shape(t, method, params),
            // `Vec<T>` is Equal and Hashable when `T` is (EQ1/HA1), compared
            // and hashed element by element. Not Comparable: no order is
            // defined on it. A fixed array borrows `Vec`'s methods, so it
            // answers the same: claiming an order for it derived a `compare`
            // that called a `lt` nothing declares (#1413).
            Type::Array { elem, .. } => {
                !Self::is_ordering_method(method)
                    && matches!(method, "eq" | "hash" | "clone" | "debug")
                    && self.type_has_method_in(elem, method, params)
            }
            Type::Generic { base, args }
                if self.types.type_name(*base) == "Vec" =>
            {
                !Self::is_ordering_method(method)
                    && matches!(method, "eq" | "hash" | "clone" | "debug")
                    && match args.first() {
                        Some(rask_types::GenericArg::Type(elem)) => {
                            self.type_has_method_in(elem, method, params)
                        }
                        _ => false,
                    }
            }
            // `Map<K, V>` clones entry by entry when both halves do. Missing,
            // a struct or enum holding a map never derived `clone`.
            Type::Generic { base, args }
                if self.types.type_name(*base) == "Map" && method == "clone" =>
            {
                args.iter().all(|a| match a {
                    rask_types::GenericArg::Type(t) => self.type_has_method_in(t, method, params),
                })
            }
            // Any other generic type clones when its own declaration does and
            // each argument does: `Vec<List<T>>` inside `List<T>`, or a
            // `Link<Leaf>?` edge. Limited to the program's own types, a struct
            // holding a link derived no `clone`, and native copied it in place:
            // the copy shared the source's vectors and read them after the
            // source was freed (#1972).
            // A `Shared` clones as another handle to the same value, so its
            // payload needn't clone and its state marker has nothing to clone.
            // A box holding something consumed exactly once has one owner
            // and no `clone` (conc.sync/SH9).
            t if method == "clone" && self.types.shared_payload(t).is_some() => {
                !self.types.is_linear_value(t)
            }
            Type::Generic { base, args } if method == "clone" =>
            {
                self.type_has_method_in(&Type::Named(*base), method, params)
                    && args.iter().all(|a| match a {
                        rask_types::GenericArg::Type(t) => self.type_has_method_in(t, method, params),
                    })
            }
            // Any other method of a generic type: what its declaration has for
            // this instance. `Set<T>`'s `eq` lives in `extend Set<T> where T:
            // Equal`, so a `Set<i64>` has one. Answering `false` for every
            // generic but `Vec` left a tuple or optional holding a `Set` or
            // `Map` comparing their handles' bytes, and a struct holding one
            // with no `eq` at all (#2453).
            Type::Generic { base, args } => self.generic_has_method(*base, args, method, params),
            Type::UnresolvedGeneric { name, args } => {
                match self.types.get_type_id(name) {
                    Some(base) => self.type_has_method_in(
                        &Type::Generic { base, args: args.clone() },
                        method,
                        params,
                    ),
                    None => false,
                }
            }
            // What a type made of other types has from its shape alone: a
            // closure's clone copies its environment (mem.closures/CV2), a
            // vector clones lane by lane, an error union clones the member it
            // holds. Each is asked here exactly as a bound asks it, through
            // `shape_of`. Answered only there, a struct holding a vector or an
            // error union derived no `clone` though the field met `T:
            // Cloneable`, and its `.clone()` copied the struct's other fields
            // in place, sharing their heap blocks (#2563, #2616).
            _ => self.has_by_shape(ty, method, params),
        }
    }

    /// Whether `ty` has `method` from its shape alone (`interfaces::shape_of`).
    fn has_by_shape(&self, ty: &Type, method: &str, params: &[String]) -> bool {
        crate::interfaces::shape_of(&self.types, ty).is_some_and(|shape| {
            shape.conformances.iter().any(|i| crate::interfaces::interface_requires(i, method))
                && shape.parts.iter().all(|p| self.type_has_method_in(p, method, params))
        })
    }

    /// Whether `base<args>` has `method`. A written one is there when the
    /// instance meets its block's `where` clause; a checker-supplied one
    /// (derived or structural) works through the fields, so each argument
    /// has to have it too.
    fn generic_has_method(
        &self,
        base: rask_types::TypeId,
        args: &[rask_types::GenericArg],
        method: &str,
        params: &[String],
    ) -> bool {
        let Some(
            def @ (TypeDef::Struct { methods, type_params, comptime_params, .. }
            | TypeDef::Enum { methods, type_params, comptime_params, .. }),
        ) = self.types.get(base)
        else {
            return false;
        };
        // A `comptime N` argument is a length (`Buf<3>` binds `N` to 3), which
        // has no methods to ask for, the same as in `derive_bounds` (#2571).
        let args_have = || {
            args.iter().zip(type_params).all(|(a, p)| {
                comptime_params.contains(p)
                    || match a {
                        rask_types::GenericArg::Type(t) => self.type_has_method_in(t, method, params),
                    }
            })
        };
        let family = if Self::is_ordering_method(method) { "compare" } else { method };
        let written: Vec<&rask_types::MethodSig> = methods
            .iter()
            .filter(|m| m.name == method && m.origin == rask_types::MethodOrigin::Declared)
            .collect();
        if written.is_empty() {
            // A runtime handle (`Map`, `Rack`) has no fields to derive from:
            // only what it writes, it has.
            if def.runtime_handle().is_some() {
                return false;
            }
            let supplied = methods.iter().any(|m| m.name == method) || self.derive_assumed.contains(&(base, family));
            return supplied && args_have();
        }
        let decl_subst: std::collections::HashMap<String, Type> = Self::build_type_param_subst(type_params, args)
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        written.iter().any(|sig| {
            let Some(subst) = crate::reflect::header_subst(&self.types, def, &decl_subst, args, sig) else {
                return false;
            };
            sig.owner_bounds.iter().all(|(param, bounds)| {
                subst
                    .get(param.as_str())
                    .is_none_or(|t| bounds.iter().all(|b| self.meets_bound(t, b, params)))
            })
        })
    }

    /// Whether `ty` meets the bound `iface` while derives are still being
    /// worked out. `Equal`, `Hashable` and `Comparable` are answered from the
    /// methods `ty` has or is assumed to derive, so a `Map<string, Pt>` field
    /// counts whether `Pt` is declared before the struct or after, and a
    /// `Tree` holding `Map<string, Tree>` counts too. The conformance table
    /// only has what is already recorded.
    pub(super) fn meets_bound(&self, ty: &Type, iface: &TypeExpr, params: &[String]) -> bool {
        let needs: &[&str] = match iface.bare_name() {
            Some("Equal") => &["eq"],
            Some("Hashable") => &["eq", "hash"],
            Some("Comparable") => &["eq", "compare"],
            _ => {
                return crate::InterfaceChecker::new(&self.types)
                    .check_satisfies(ty, iface, rask_ast::Span::new(0, 0))
                    .is_ok();
            }
        };
        needs.iter().all(|m| self.type_has_method_in(ty, m, params))
    }

    // ------------------------------------------------------------------------
    // Pass 2: Check Declarations
    // ------------------------------------------------------------------------

    /// A required edge — bare `Link<T>` rather than `Link<T>?` — is rejected in
    /// this prototype, because neither half of its lifecycle is implemented.
    ///
    /// It can't be *built*: a required cycle needs one side written before its
    /// target exists, which the design answers with batches (a staged region
    /// gives the cycle a legal transient state, constraints checked at apply).
    /// Batches aren't built here.
    ///
    /// It can't be *destroyed*: delete's whole job is to set incoming edges to
    /// `none`, and a required field has no `none` to be set to. The design's
    /// answer is a declared delete policy — cascade or restrict — and neither is
    /// built here.
    ///
    /// So this is a prototype limit, not a language rule. The adversarial pass
    /// did once kill required edges outright (A4), but batches reversed that;
    /// `Link<T>` and `Link<T>?` are both meant to exist.
    ///
    /// A bare link inside a container is a different thing and stays allowed:
    /// `Vec<Link<T>>` and `Map<K, Link<T>>` lose the *entry* at delete rather
    /// than nulling it, which is what a list of live things means.
    /// CI2: an opaque C struct only behind a pointer.
    pub(super) fn refuse_opaque_by_value(&mut self, ty: &Type, span: Span) {
        if let Some(name) = self.types.opaque_by_value(ty) {
            self.errors.push(TypeError::OpaqueByValue { name, span });
        }
    }

    fn reject_non_optional_link(&mut self, ty: &Type, span: Span) {
        if self.link_node_type(ty).is_some() {
            self.errors.push(TypeError::NonOptionalLink { span });
        }
    }

    /// E0890 for a struct or enum declaration that holds itself inline. Runs
    /// once every type is registered, so a field may name one declared below.
    /// Unknown names are left for `check_decl` to report.
    fn reject_recursive_decl(&mut self, decl: &Decl) {
        // `type Celsius = Celsius`: a nominal type is stored as what it wraps.
        if let DeclKind::TypeAlias(a) = &decl.kind {
            if a.is_transparent {
                return;
            }
            let Some(owner) = self.types.get_type_id(&a.name) else { return };
            if let Ok(ty) = resolve_type_expr(&a.target, &self.types) {
                self.reject_recursive_type(owner, &ty, HoldsItself::Wraps, decl.span);
            }
            return;
        }
        let (name, fields): (&str, Vec<_>) = match &decl.kind {
            // `@binary` fields are wire specifiers, never a declared type.
            DeclKind::Struct(s) if !s.attrs.iter().any(|a| a.is("binary")) => {
                (&s.name, s.fields.iter().map(|f| (&f.ty, f.name_span)).collect())
            }
            DeclKind::Enum(e) => {
                (&e.name, e.variants.iter().flat_map(|v| v.fields.iter()).map(|f| (&f.ty, f.name_span)).collect())
            }
            _ => return,
        };
        let Some(owner) = self.types.get_type_id(name) else { return };
        for (ty, span) in fields {
            if let Ok(ty) = resolve_type_expr(ty, &self.types) {
                self.reject_recursive_type(owner, &ty, HoldsItself::Field, span);
            }
        }
    }

    /// A struct or enum whose fields reach itself with nothing in between.
    ///
    /// Every field is stored inline, so room for a `Node` inside a `Node`
    /// means room for another one inside that. No size satisfies it. The
    /// checker used to accept these: layout then shrugged (`unknown type
    /// 'Node' in layout, defaulting to pointer size`) and what happened next
    /// was luck — `enum Tree { Node(Tree) }` ran with an 8-byte layout that
    /// any real payload would have written past, and `next: Node?` reached MIR
    /// and died there blaming itself for a compiler bug (#1280).
    ///
    /// Only inline carriers are walked: fields, variant payloads, `T?`, tuples
    /// and arrays. `Heap<T>`, `Link<T>`, `Vec` and the rest put the value
    /// somewhere else and hold an address, which is exactly what breaks the
    /// cycle — and what the message tells the author to reach for.
    fn reject_recursive_type(&mut self, owner: rask_types::TypeId, ty: &Type, site: HoldsItself, span: Span) {
        let mut chain: Vec<String> = Vec::new();
        let mut seen: Vec<rask_types::TypeId> = Vec::new();
        if !self.reaches_inline(ty, owner, &mut seen, &mut chain) {
            return;
        }
        let name = match self.types.get(owner) {
            Some(TypeDef::Struct { name, .. })
            | Some(TypeDef::Enum { name, .. })
            | Some(TypeDef::NominalAlias { name, .. }) => name.clone(),
            _ => return,
        };
        self.types.sizeless.insert(owner);
        let through = if chain.is_empty() {
            String::new()
        } else {
            format!("{} -> {}", chain.join(" -> "), name)
        };
        self.errors.push(TypeError::RecursiveTypeHasNoSize { name, through, site, span });
    }

    /// Does `ty` store an `owner` inline, directly or through other types?
    ///
    /// `chain` collects the type names the walk went through, so the message
    /// can spell `Node -> Edge -> Node` rather than pointing at a field whose
    /// own type looks innocent.
    fn reaches_inline(
        &self,
        ty: &Type,
        owner: rask_types::TypeId,
        seen: &mut Vec<rask_types::TypeId>,
        chain: &mut Vec<String>,
    ) -> bool {
        match ty {
            Type::Named(id) => self.reaches_inline_through(*id, &[], owner, seen, chain),
            // The owner at any arguments is the owner: `Grow<T>` holding
            // `Grow<(T, T)>` needs room for itself at every bigger instance,
            // so no size satisfies it. Another generic is walked with its
            // arguments written into its fields, so `Wrap<Node>` holds a
            // `Node` and `Wrap<Heap<Node>>` doesn't.
            Type::Generic { base, args } => {
                let args: Vec<Type> = args
                    .iter()
                    .filter_map(|a| match a {
                        rask_types::GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect();
                self.reaches_inline_through(*base, &args, owner, seen, chain)
            }
            // The same generic before its name is settled to an id.
            Type::UnresolvedGeneric { name, args } => {
                let Some(base) = self.types.get_type_id(name) else { return false };
                let args: Vec<Type> = args
                    .iter()
                    .filter_map(|a| match a {
                        rask_types::GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect();
                self.reaches_inline_through(base, &args, owner, seen, chain)
            }
            // `T?` and `T or E` are a tag beside the payload, not a pointer to
            // it, so both sides are inline.
            Type::Result { ok, err } => {
                self.reaches_inline(ok, owner, seen, chain)
                    || self.reaches_inline(err, owner, seen, chain)
            }
            Type::Tuple(elems) => {
                elems.iter().any(|e| self.reaches_inline(e, owner, seen, chain))
            }
            Type::Array { elem, .. } => self.reaches_inline(elem, owner, seen, chain),
            _ => false,
        }
    }

    /// `reaches_inline` for a declared type `id` held with `args`: its fields
    /// and payloads, with the arguments in place of its parameters.
    fn reaches_inline_through(
        &self,
        id: rask_types::TypeId,
        args: &[Type],
        owner: rask_types::TypeId,
        seen: &mut Vec<rask_types::TypeId>,
        chain: &mut Vec<String>,
    ) -> bool {
        if id == owner {
            return true;
        }
        if seen.contains(&id) {
            return false;
        }
        // A stdlib generic is a handle or has its own layout; what it holds
        // sits behind its pointer.
        if !args.is_empty() && matches!(self.types.declared_by(id), super::type_table::TypeOwner::Stdlib) {
            return false;
        }
        seen.push(id);
        let Some(def) = self.types.get(id) else { return false };
        let name = match def {
            TypeDef::Struct { name, .. }
            | TypeDef::Enum { name, .. }
            | TypeDef::Union { name, .. }
            // A nominal alias is the underlying type wearing a new
            // name, so it stores whatever that does.
            | TypeDef::NominalAlias { name, .. } => name.clone(),
            _ => return false,
        };
        let params = def.type_params();
        let subst: std::collections::HashMap<&str, &Type> =
            params.iter().map(String::as_str).zip(args.iter()).collect();
        let inner: Vec<Type> = def
            .held_types()
            .into_iter()
            .map(|t| rask_layout::substitute_inside(t, &subst))
            .collect();
        chain.push(name);
        for t in &inner {
            if self.reaches_inline(t, owner, seen, chain) {
                return true;
            }
        }
        chain.pop();
        false
    }

    /// Check a declaration with the type parameters it owns in scope for
    /// everything inside it: fields, payloads, and every method's signature
    /// and body. `check_fn` stacks a method's own on top.
    /// TM2: C passes a function as a bare code address, `*func(...)`. A
    /// `func(...)` is a Rask closure, a pointer to its code and captures, and
    /// C handed one jumps into the block as if it were code (#2408).
    fn refuse_closure_crossing_to_c(&mut self, ty: &Type, span: Span) {
        let mut seen = Vec::new();
        if let Some((closure, field)) = self.closure_in_c_type(ty, None, &mut seen) {
            let fix = format!("*{closure}");
            self.errors.push(TypeError::ClosureCrossesToC { ty: closure.to_string(), fix, field, span });
        }
    }

    /// The first closure type C would see in `ty`, and the struct field
    /// holding it. C sees through a function pointer's own parameters and
    /// result, a pointer's pointee, a newtype, and a struct or union's fields
    /// at the instance's type arguments.
    fn closure_in_c_type(&self, ty: &Type, field: Option<String>, seen: &mut Vec<Type>) -> Option<(Type, Option<String>)> {
        match ty {
            Type::Fn { .. } => Some((ty.clone(), field)),
            Type::RawPtr(inner) => match &**inner {
                Type::Fn { params, ret } => params
                    .iter()
                    .map(|p| &p.ty)
                    .chain(std::iter::once(&**ret))
                    .find_map(|t| self.closure_in_c_type(t, field.clone(), seen)),
                // C reads through a pointer to a struct too: an ops table
                // of callbacks is the usual shape.
                pointee => self.closure_in_c_type(pointee, field, seen),
            },
            Type::Array { elem, .. } => self.closure_in_c_type(elem, field, seen),
            Type::Tuple(items) => items.iter().find_map(|t| self.closure_in_c_type(t, field.clone(), seen)),
            Type::Result { ok, .. } => self.closure_in_c_type(ok, field, seen),
            Type::Named(id) | Type::Generic { base: id, .. } => {
                // Keyed on the whole type: `Hx<Hx<func(i64)>>` meets `Hx` twice
                // at different arguments.
                if seen.contains(ty) {
                    return None;
                }
                seen.push(ty.clone());
                let subst = crate::reflect::instance_subst(&self.types, ty);
                let (name, members) = match self.types.get(*id)? {
                    TypeDef::Struct { name, fields, .. } | TypeDef::Union { name, fields, .. } => {
                        (name.clone(), fields.clone())
                    }
                    // A newtype crosses as what it wraps.
                    TypeDef::NominalAlias { underlying, .. } => {
                        let underlying = crate::reflect::substituted(underlying, &subst);
                        return self.closure_in_c_type(&underlying, field, seen);
                    }
                    _ => return None,
                };
                members.iter().find_map(|(f, t)| {
                    let here = field.clone().unwrap_or_else(|| format!("{name}.{f}"));
                    self.closure_in_c_type(&crate::reflect::substituted(t, &subst), Some(here), seen)
                })
            }
            _ => None,
        }
    }

    /// TM9: a struct aligned past 16 bytes can't be an argument to or from
    /// C, since compilers disagree on where it goes on a 16-aligned stack.
    /// `ty` is a parameter's type; a callback type among them has its own
    /// parameters checked, since C hands those to Rask. A result is fine.
    fn refuse_over_aligned_c_argument(&mut self, ty: &Type, callback: Option<&Type>, span: Span) {
        if let Type::RawPtr(inner) = ty {
            if let Type::Fn { params, .. } = &**inner {
                for p in params {
                    self.refuse_over_aligned_c_argument(&p.ty, Some(ty), span);
                }
            }
            return;
        }
        if !matches!(ty, Type::Named(_) | Type::Generic { .. }) {
            return;
        }
        let in_scope = |n: &str| self.types.is_type_param_in_scope(n);
        let Some((_, align)) = self.types.size_align(ty, &in_scope) else { return };
        if align > 16 {
            self.errors.push(TypeError::OverAlignedCArgument {
                ty: self.types.display_type(ty),
                align,
                callback: callback.map(|t| self.types.display_type(t)),
                span,
            });
        }
    }

    /// The parameter and result types of a C signature, for the TM9 check:
    /// a result's callback type still has parameters C hands over.
    fn check_c_signature(&mut self, params: &[(Option<Type>, Span)], ret: Option<Type>, span: Span) {
        for (ty, pspan) in params {
            if let Some(ty) = ty {
                self.refuse_over_aligned_c_argument(ty, None, *pspan);
            }
        }
        if let Some(ret @ Type::RawPtr(_)) = ret {
            self.refuse_over_aligned_c_argument(&ret, None, span);
        }
    }

    pub(super) fn check_decl(&mut self, decl: &Decl) {
        let params = owner_type_params(&decl.kind, &self.types);
        self.with_type_params(params, |this| this.check_decl_scoped(decl));
    }

    fn check_decl_scoped(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Fn(f) => {
                if f.abi.is_some() {
                    for p in &f.params {
                        if let Some(ty) = p.ty.as_ref().and_then(|t| resolve_type_expr(t, &self.types).ok()) {
                            self.refuse_closure_crossing_to_c(&ty, p.name_span);
                        }
                    }
                    let ret = f.ret_ty.as_ref().and_then(|t| resolve_type_expr(t, &self.types).ok());
                    if let Some(ty) = &ret {
                        self.refuse_closure_crossing_to_c(ty, f.span);
                    }
                    let params: Vec<_> = f
                        .params
                        .iter()
                        .map(|p| (p.ty.as_ref().and_then(|t| resolve_type_expr(t, &self.types).ok()), p.name_span))
                        .collect();
                    self.check_c_signature(&params, ret, f.span);
                }
                self.check_fn(f)
            }
            DeclKind::Struct(s) => {
                self.refuse_idle_field_align(s);
                // PC2: field types must name declared types (single letters
                // stay auto-generic, matching function signatures).
                //
                // A `@binary` struct's fields are wire specifiers, not type
                // names — `u16be` says "16 bits, big-endian" (type.binary/F2)
                // and no such type is declared, nor should one be.
                // `parse_binary_struct_fields` validates them at registration
                // and turns them into the runtime types. Judging the raw
                // spelling here as well rejected every `@binary` struct there
                // is, with a message telling you to declare `u16be`.
                if !s.attrs.iter().any(|a| a.is("binary")) {
                    let fields: Vec<_> = s
                        .fields
                        .iter()
                        .filter_map(|f| Some((self.resolve_written(&f.ty, f.name_span)?, f.name_span)))
                        .collect();
                    let own = self.types.get_type_id(&s.name).map(|id| self.types.param_bounds(id).to_vec()).unwrap_or_default();
                    for (ty, span) in fields {
                        self.refuse_opaque_by_value(&ty, span);
                        self.reject_non_optional_link(&ty, span);
                        self.note_declared_type_bounds(&ty, span, &own);
                    }
                }
                self.current_self_type = self.types.get_type_id(&s.name).map(|id| self.own_self_type(id));
                // type.generics/GF6: a method written inside the struct body
                // sees the struct's bounds, the same as one in `extend`. They
                // were never put in scope, so `struct Holder<T: Named>` with
                // `func get(self) { self.v.name() }` failed (#2615).
                self.current_impl_type_param_bounds = self.own_declared_bounds(&s.name);
                for method in &s.methods {
                    if !self.is_gradual_method(method.id) {
                        self.check_fn(method);
                    }
                }
                self.current_impl_type_param_bounds = std::collections::HashMap::new();
                self.current_self_type = None;
            }
            DeclKind::Enum(e) => {
                // PC2: variant payload types must name declared types
                let payloads: Vec<_> = e
                    .variants
                    .iter()
                    .flat_map(|v| v.fields.iter())
                    .filter_map(|f| Some((self.resolve_written(&f.ty, f.name_span)?, f.name_span)))
                    .collect();
                let own = self.types.get_type_id(&e.name).map(|id| self.types.param_bounds(id).to_vec()).unwrap_or_default();
                for (ty, span) in payloads {
                    self.refuse_opaque_by_value(&ty, span);
                    self.reject_non_optional_link(&ty, span);
                    self.note_declared_type_bounds(&ty, span, &own);
                }
                self.current_self_type = self.types.get_type_id(&e.name).map(|id| self.own_self_type(id));
                self.current_impl_type_param_bounds = self.own_declared_bounds(&e.name);
                for method in &e.methods {
                    if !self.is_gradual_method(method.id) {
                        self.check_fn(method);
                    }
                }
                self.current_impl_type_param_bounds = std::collections::HashMap::new();
                self.current_self_type = None;
            }
            DeclKind::Impl(i) => {
                // UT1: conforming to an unsafe interface is written `unsafe`.
                // UT3: and `unsafe` is written nowhere else. `None` for an
                // interface that names nothing: that's reported where it's
                // resolved.
                let unsafe_interface = match &i.interface {
                    Some(interface) => self.types.interface_decl(interface).map(|type_id| {
                        matches!(self.types.get(type_id), Some(TypeDef::Interface { is_unsafe: true, .. }))
                    }),
                    None => Some(false),
                };
                match (unsafe_interface, i.is_unsafe) {
                    (Some(true), false) => {
                        let interface_name = i.interface.as_ref().map(|t| t.to_string()).unwrap_or_default();
                        self.errors.push(TypeError::UnsafeRequired {
                            operation: format!("implementing unsafe interface `{}`", interface_name),
                            span: decl.span,
                        });
                    }
                    (Some(false), true) => {
                        self.errors.push(TypeError::UnsafeWithoutContract {
                            interface: i.interface.as_ref().map(|t| t.to_string()),
                            span: decl.span,
                        });
                    }
                    _ => {}
                }
                // The receiver is written like any other type: `extend Box2<T, U>`
                // on a one-parameter `Box2` names nothing.
                self.resolve_written(&i.target_ty, decl.span);
                self.current_self_type = self.resolve_impl_self_type(&i.target_ty);

                // G1: verify the declared conformance at the extend site — the
                // type must have each interface method with a matching signature.
                // Generic targets (`Ring<T> implements ...`) are checked per
                // instantiation (CC1), so skip them here.
                // GT2/AT2/AT5: the header gives every interface parameter an
                // argument and the block answers every associated type. Both
                // run before the signature check — an unbound parameter or an
                // unanswered `Self.Out` makes every signature unmatchable, and
                // reporting that as "missing methods" is what #1164 was.
                let arity_ok = i
                    .interface
                    .iter()
                    .fold(true, |ok, t| self.check_interface_arity(t, decl.span) && ok);
                self.check_overlapping_conformances(i, decl.span);
                self.check_block_is_the_contract(i);
                let check_adapter = self.check_custom_wire(i);
                let assoc_ok = self.check_conformance_assoc_types(i, decl.span);

                // A block on `Lanes` is refused at registration; checking its
                // methods against the interface would only repeat that.
                if arity_ok
                    && assoc_ok
                    && i.interface.is_some()
                    && i.target_ty.args().is_empty()
                    && !self.is_program_block_on_lanes(i)
                {
                    if let Some(target_ty) = self.current_self_type.clone() {
                        let mut interface_errors = Vec::new();
                        {
                            let mut checker = crate::interfaces::InterfaceChecker::new(&self.types);
                            if let Some(interface_name) = &i.interface {
                                if let Err(e) = checker.check_satisfies(&target_ty, interface_name, decl.span) {
                                    interface_errors.push((interface_name.clone(), e));
                                }
                            }
                        }
                        for (interface_name, e) in interface_errors {
                            // A header naming an interface that doesn't exist is a
                            // name problem, not a missing method — the block
                            // may well define everything the author meant.
                            // `check_bound_names` reported a name that isn't
                            // an interface already.
                            if matches!(e, crate::interfaces::InterfaceError::UnknownInterface(_)) {
                                if !crate::interfaces::InterfaceChecker::new(&self.types)
                                    .names_an_interface(&interface_name)
                                {
                                    continue;
                                }
                                self.errors.push(TypeError::NoSuchInterface {
                                    interface_name: interface_name.to_string(),
                                    known: self.declared_interface_names(),
                                    span: decl.span,
                                });
                                continue;
                            }
                            // `Encode` or `Decode` declared on a type the derive
                            // refuses (an empty `Encode` block on a type that
                            // reads itself through `decode`) isn't missing a
                            // method: they have none. Say what it is, as a bound
                            // on that type would.
                            if matches!(interface_name.to_string().as_str(), "Encode" | "Decode")
                                && matches!(e, crate::interfaces::InterfaceError::NotSatisfied { .. })
                            {
                                let err = self.bound_error(
                                    &target_ty,
                                    i.target_ty.to_string(),
                                    interface_name.to_string(),
                                    decl.span,
                                );
                                self.errors.push(err);
                                continue;
                            }
                            // The method is there and its signature is wrong —
                            // say that, at the method. "Missing methods" on a
                            // block that has them is what #1164 reported.
                            if let crate::interfaces::InterfaceError::SignatureMismatch {
                                method, expected, found, ..
                            } = &e
                            {
                                let at = i
                                    .methods
                                    .iter()
                                    .find(|m| &m.name == method)
                                    .map(|m| m.span)
                                    .unwrap_or(decl.span);
                                self.errors.push(TypeError::ConformanceSignatureMismatch {
                                    ty: i.target_ty.to_string(),
                                    interface_name: self.types.shown_interface(&interface_name),
                                    method: method.clone(),
                                    expected: expected.clone(),
                                    found: found.clone(),
                                    span: at,
                                });
                                continue;
                            }
                            let missing = match &e {
                                crate::interfaces::InterfaceError::MissingMethod { method, signature, .. } => {
                                    Some((method.clone(), signature.clone()))
                                }
                                _ => None,
                            };
                            self.errors.push(TypeError::InterfaceNotSatisfied {
                                ty: i.target_ty.to_string(),
                                interface_name: self.types.shown_interface(&interface_name),
                                context: super::InterfaceBoundContext::ConformanceHeader,
                                missing,
                                namesake: false,
                                undeclared: None,
                                span: decl.span,
                            });
                        }
                    }
                }
                // CC2: `extend Foo<T> where T: Interface { }` bounds cover every
                // method in the block, so a call like `t.wrapping_add(u)`
                // inside one of these methods needs to see them the same way
                // a method's own `where` clause would (#838).
                self.current_impl_type_param_bounds = declared_header_bounds(i, &self.types);
                for tp in &i.where_bounds {
                    self.current_impl_type_param_bounds
                        .entry(tp.name.clone())
                        .or_default()
                        .extend(tp.bound_types());
                }
                for method in &i.methods {
                    let is_adapter = method.name == rask_ast::decl::field_attrs::DECODE_ADAPTER
                        || method.name == rask_ast::decl::field_attrs::ENCODE_ADAPTER;
                    if (!check_adapter && is_adapter) || self.is_gradual_method(method.id) {
                        continue;
                    }
                    self.check_fn(method);
                }
                self.current_impl_type_param_bounds = std::collections::HashMap::new();
                self.current_self_type = None;
            }
            DeclKind::Const(c) => {
                let (init_ty, declared_ty) = if let Some(ty) = &c.ty {
                    match self.resolve_written_shape(ty, decl.span) {
                        Ok(declared) => {
                            let init_ty = self.infer_expr_expecting(&c.init, &declared);
                            (init_ty, Some(declared))
                        }
                        Err(shape) => (self.infer_into_refused(&c.init, shape), None),
                    }
                } else {
                    (self.infer_expr(&c.init), None)
                };
                if let Some(declared) = declared_ty {
                    self.ctx.add_constraint(TypeConstraint::Equal(
                        declared.clone(),
                        init_ty,
                        decl.span,
                    ));
                    self.const_types.insert(decl.id, declared.clone());
                    self.define_local_module_const(c.name.clone(), declared);
                } else {
                    self.const_types.insert(decl.id, init_ty.clone());
                    self.define_local_module_const(c.name.clone(), init_ty);
                }
                if let Some(value) = self.constant_initializer_value(&c.init) {
                    self.const_values.insert(decl.id, value);
                }

            }
            DeclKind::Test(t) => {
                // `@allow(name)` on the block, same as on a function. A test
                // body is where a default-on warning most often fires on
                // purpose — writing the shape a warning is about is most of
                // what a suite file does (#1010).
                let old_allowed =
                    std::mem::replace(&mut self.allowed_warnings, allowed_from(&t.attrs));
                self.in_test_body = true;
                // A test body is a scope of its own, like a function's. Without
                // one its locals landed in module scope, and a `let area` in
                // one test hid `func area` from every declaration after it (#1464).
                self.push_scope();
                for stmt in &t.body {
                    self.check_stmt(stmt);
                    // Solve as we go, same as check_fn — a later statement
                    // (e.g. `m.insert(...)`) needs an earlier local's generic
                    // args (e.g. `Map.new()`'s value type) already resolved,
                    // or it stays an unbound type var forever (#390).
                    self.solve_constraints();
                }
                self.pop_scope();
                self.in_test_body = false;
                self.allowed_warnings = old_allowed;
            }
            DeclKind::Benchmark(b) => {
                let old_allowed =
                    std::mem::replace(&mut self.allowed_warnings, allowed_from(&b.attrs));
                self.in_test_body = true;
                self.push_scope();
                for stmt in &b.body {
                    self.check_stmt(stmt);
                    self.solve_constraints();
                }
                self.pop_scope();
                self.in_test_body = false;
                self.allowed_warnings = old_allowed;
            }
            DeclKind::Import(imp) => {
                // Register the module name as a local, so field access
                // (`time.Instant`) flows through resolve_field.
                if imp.path.len() == 1 {
                    let pkg_name = &imp.path[0];
                    let module_name = imp.alias.as_ref().unwrap_or(pkg_name).clone();

                    // A dependency's public types used to be registered here,
                    // from `external_decls`. They are merged into the program
                    // under their own names now (#1112), so registering them
                    // again minted a *second* TypeId for the same type: the
                    // methods attached to one and `Counter { n: 4 }` resolved
                    // to the other, so `c.bump()` came back "no method `bump`
                    // found for type `Counter`" (#1124).

                    // The marker names the module, not the alias, so `import
                    // time as tm` checks `tm.sleep` as `time.sleep`.
                    self.define_local(
                        module_name.clone(),
                        Type::UnresolvedNamed(format!("__module_{}", pkg_name)),
                    );
                }
            }
            // An interface's methods have no body of their own to be checked
            // through, default or not; their written types are checked here.
            DeclKind::Interface(t) => {
                for m in &t.methods {
                    let written = m.params.iter().filter_map(|p| Some((p.ty.as_ref()?, p.name_span)));
                    for (te, span) in written.chain(m.ret_ty.as_ref().map(|r| (r, m.span))) {
                        if let Ok(ty) = resolve_type_expr(te, &self.types) {
                            self.refuse_opaque_by_value(&ty, span);
                        }
                    }
                }
            }
            // Registration resolved these quietly, before every type they
            // may name was in the table. What's wrong with them is reported
            // here, once.
            DeclKind::Union(u) => {
                for field in &u.fields {
                    if let Some(ty) = self.resolve_written(&field.ty, field.name_span) {
                        self.refuse_opaque_by_value(&ty, field.name_span);
                    }
                }
            }
            // A name in an extern's signature that names nothing used to cross
            // the boundary as a word: `-> c_uchar` returned 4294967240 where C
            // returned 200.
            DeclKind::Extern(e) => {
                let mut params = Vec::with_capacity(e.params.len());
                let mut c_params = Vec::with_capacity(e.params.len());
                for p in &e.params {
                    let Some(ty) = &p.ty else { continue };
                    let ty = self.resolve_written(ty, p.name_span);
                    if let Some(ty) = &ty {
                        self.refuse_closure_crossing_to_c(ty, p.name_span);
                        self.refuse_opaque_by_value(ty, p.name_span);
                    }
                    c_params.push((ty.clone(), p.name_span));
                    params.push((p.name.clone(), ty.unwrap_or(Type::Error)));
                }
                let ret = match &e.ret_ty {
                    Some(ret) => {
                        let ty = self.resolve_written(ret, decl.span);
                        if let Some(ty) = &ty {
                            self.refuse_closure_crossing_to_c(ty, decl.span);
                            self.refuse_opaque_by_value(ty, decl.span);
                        }
                        ty.unwrap_or(Type::Error)
                    }
                    None => Type::Unit,
                };
                self.check_c_signature(&c_params, Some(ret.clone()), decl.span);
                self.extern_sigs.insert(decl.id, rask_types::FnSignature { params, ret });
            }
            DeclKind::TypeAlias(a) => {
                let params = a.type_params.iter().map(|p| p.name.clone()).collect();
                let target = self.with_type_params(params, |this| this.resolve_written(&a.target, decl.span));
                if let Some(target) = target.filter(|_| !a.is_transparent) {
                    self.note_inherited_interfaces(a, &target, decl.span);
                }
            }
            _ => {}
        }
    }

    /// A newtype's `implements` clause promises the wrapped type's methods
    /// (type.aliases/T11, T12), so the wrapped type has to have them, its
    /// parameters through their declared bounds. `type Wr<T> = T implements
    /// Cloneable` cloned whatever `T` was; it needs `T: Cloneable` (T4).
    /// An interface whose methods the newtype writes itself, in an `extend`,
    /// asks nothing of the wrapped type. Checked once here, as a struct's
    /// field types are; uses of the newtype still check their arguments.
    fn note_inherited_interfaces(&mut self, a: &rask_ast::decl::TypeAliasDecl, target: &Type, span: Span) {
        let Some(id) = self.types.get_type_id(&a.name) else { return };
        let Some(TypeDef::NominalAlias { methods, .. }) = self.types.get(id) else { return };
        let checker = crate::interfaces::InterfaceChecker::new(&self.types);
        let inherited: Vec<TypeExpr> = a
            .with_interfaces
            .iter()
            .filter(|i| checker.names_an_interface(i))
            .filter(|i| {
                !checker
                    .interface_methods_written(i)
                    .iter()
                    .all(|m| methods.iter().any(|own| own.name == m.name))
            })
            .cloned()
            .collect();
        if inherited.is_empty() {
            return;
        }
        let mut param_bounds: std::collections::HashMap<String, Vec<TypeExpr>> =
            self.types.param_bounds(id).iter().map(|(p, b)| (p.clone(), b.clone())).collect();
        for p in &a.type_params {
            param_bounds.entry(p.name.clone()).or_default();
        }
        self.pending_bound_checks.push(super::validate::BoundObligation {
            ty: target.clone(),
            bounds: inherited,
            args: Vec::new(),
            on_type: None,
            span,
            scope: Vec::new(),
            param_bounds,
            in_type_decl: true,
            within: None,
            inherited_by: Some(a.name.clone()),
        });
    }
}


/// B1–V4: check a `@binary` struct's fields and give each its runtime type.
fn parse_binary_struct_fields(
    fields: &[rask_ast::decl::Field],
) -> Result<Vec<(String, Type)>, Vec<TypeError>> {
    use rask_ast::binary::field_spec;
    let mut errors = Vec::new();
    let mut typed_fields = Vec::new();
    let mut bit_offset: u32 = 0;

    for field in fields {
        match field_spec(&field.ty) {
            Ok(spec) => {
                // F3: multi-byte endian types must be byte-aligned
                if spec.endian.is_some() && spec.bits > 8 && (bit_offset % 8) != 0 {
                    errors.push(TypeError::GenericError(
                        format!(
                            "[type.binary/F3] endian type '{}' not byte-aligned: starts at bit {}, not a byte boundary",
                            field.ty, bit_offset
                        ),
                        field.name_span,
                    ));
                }
                typed_fields.push((field.name.clone(), rask_layout::held_type(&spec)));
                bit_offset += spec.bits;
            }
            Err(msg) => {
                errors.push(TypeError::GenericError(msg, field.name_span));
                typed_fields.push((field.name.clone(), Type::Error));
            }
        }
    }

    // V3: total size limit (65535 bits = 8KB)
    if bit_offset > 65535 {
        errors.push(TypeError::GenericError(
            format!(
                "[type.binary/V3] total size {} bits exceeds 65535-bit limit (8KB)",
                bit_offset
            ),
            Span::new(0, 0),
        ));
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(typed_fields)
}

/// GT1: an interface's own parameters, in scope for every signature it declares.
pub(super) fn interface_type_param_names(t: &InterfaceDecl) -> Vec<String> {
    t.type_params.iter().map(|p| p.name.clone()).collect()
}

/// The type parameters a declaration puts in scope for everything inside it:
/// fields, payloads, and every method's signature and body. Registering and
/// checking a declaration both run under these, and a method stacks its own
/// on top, so a method sees its owner's parameters (#1487).
pub(super) fn owner_type_params(kind: &DeclKind, types: &crate::TypeTable) -> Vec<String> {
    match kind {
        DeclKind::Struct(s) => struct_type_param_names(s),
        DeclKind::Enum(e) => enum_type_param_names(e),
        DeclKind::Interface(t) => interface_type_param_names(t),
        DeclKind::Impl(i) => header_type_params(i, types),
        DeclKind::TypeAlias(a) if !a.is_transparent => a.type_params.iter().map(|p| p.name.clone()).collect(),
        _ => Vec::new(),
    }
}

/// Every bare name in a written type, with whether it stands as a length
/// or as a type. A length is an array's `N` in `[T; N]`, a vector's in
/// `Lanes<T, N>`, and a generic argument whose own parameter is `comptime`:
/// the `N` in `Buf<N>` for `struct Buf<comptime N: usize>`. Everything else
/// is a type.
pub(super) fn for_each_bare_name(ty: &Type, types: &crate::TypeTable, f: &mut dyn FnMut(&str, bool)) {
    use rask_types::{ArrayLen, GenericArg};
    let mut arg = |t: &Type, is_length: bool, f: &mut dyn FnMut(&str, bool)| match t {
        Type::UnresolvedNamed(name) if is_length => f(name, true),
        t => for_each_bare_name(t, types, f),
    };
    match ty {
        Type::UnresolvedNamed(name) => f(name, false),
        Type::Array { elem, len } | Type::SimdVector { elem, lanes: len } => {
            if let ArrayLen::Of(t) = len {
                arg(t, true, f);
            }
            for_each_bare_name(elem, types, f);
        }
        Type::Generic { base, args } => {
            for (i, GenericArg::Type(t)) in args.iter().enumerate() {
                arg(t, types.arg_is_length(*base, i), f);
            }
        }
        Type::UnresolvedGeneric { name, args } => {
            f(name, false);
            let base = types.get_type_id(name);
            for (i, GenericArg::Type(t)) in args.iter().enumerate() {
                arg(t, base.is_some_and(|b| types.arg_is_length(b, i)), f);
            }
        }
        Type::Result { ok, err } => {
            for_each_bare_name(ok, types, f);
            for_each_bare_name(err, types, f);
        }
        Type::Tuple(elems) | Type::Union(elems) => elems.iter().for_each(|t| for_each_bare_name(t, types, f)),
        Type::RawPtr(inner) | Type::Heap(inner) => for_each_bare_name(inner, types, f),
        Type::ArrayView(inner) => for_each_bare_name(inner, types, f),
        Type::Fn { params, ret } => {
            params.iter().for_each(|p| for_each_bare_name(&p.ty, types, f));
            for_each_bare_name(ret, types, f);
        }
        _ => {}
    }
}

/// Walk a parsed type tree, calling `f` on every unresolved base name.
pub(super) fn for_each_unresolved_name(ty: &Type, f: &mut impl FnMut(&str)) {
    use rask_types::GenericArg;
    match ty {
        Type::UnresolvedNamed(name) => f(name),
        Type::UnresolvedGeneric { name, args } => {
            f(name);
            for a in args {
                if let GenericArg::Type(t) = a {
                    for_each_unresolved_name(t, f);
                }
            }
        }
        Type::Generic { args, .. } => {
            for a in args {
                if let GenericArg::Type(t) = a {
                    for_each_unresolved_name(t, f);
                }
            }
        }
        Type::Result { ok, err } => {
            for_each_unresolved_name(ok, f);
            for_each_unresolved_name(err, f);
        }
        Type::Tuple(elems) | Type::Union(elems) => {
            for e in elems {
                for_each_unresolved_name(e, f);
            }
        }
        Type::Array { elem, .. }
        | Type::RawPtr(elem)
        | Type::Heap(elem)
        | Type::ArrayView(elem)
        | Type::SimdVector { elem, .. } => for_each_unresolved_name(elem, f),
        Type::Fn { params, ret } => {
            for p in params {
                for_each_unresolved_name(&p.ty, f);
            }
            for_each_unresolved_name(ret, f);
        }
        _ => {}
    }
}

/// The warning names an `@allow(...)` list suppresses.
pub(super) fn allowed_from(attrs: &[rask_ast::attr::Attr]) -> Vec<String> {
    attrs
        .iter()
        .filter_map(rask_ast::allow_names::allowed_name)
        .map(str::to_string)
        .collect()
}

/// Type parameter names an `extend` header binds: the arguments in
/// `extend Foo<T, U>` that don't name a real type.
///
/// `extend Sequence<(K, V)>` binds `K` and `V`, so the scan goes through the
/// punctuation rather than splitting on commas.
impl TypeChecker {
    /// Header parameter name → the declaration's parameter at that position:
    /// `Cell1<U> implements Unwrap` on a `struct Cell1<T>` gives `U → T`.
    /// Empty when the header names none.
    fn header_to_declared_params(&self, type_id: rask_types::TypeId, i: &ImplDecl) -> Vec<(String, Type)> {
        let declared = self.declared_type_params(type_id);
        let header = i.target_ty.args();
        let params = header_type_params(i, &self.types);
        if declared.len() != header.len() {
            return Vec::new();
        }
        header
            .iter()
            .zip(declared)
            .filter_map(|(arg, decl)| {
                let name = arg.bare_name().filter(|n| params.iter().any(|p| p == n))?;
                Some((name.to_string(), Type::UnresolvedNamed(decl)))
            })
            .collect()
    }

    /// The bounds a struct or enum declares on its own parameters, under its
    /// own names: what a method written inside its body may assume.
    fn own_declared_bounds(&self, name: &str) -> std::collections::HashMap<String, Vec<TypeExpr>> {
        let Some(id) = self.types.get_type_id(name) else { return Default::default() };
        self.types
            .param_bounds(id)
            .iter()
            .filter(|(_, b)| !b.is_empty())
            .map(|(p, b)| (p.clone(), b.clone()))
            .collect()
    }
}

/// The bounds the type's own declaration puts on the parameters an `extend`
/// header names. A `Holder<T>` can't exist unless `T: Named`, so every
/// method in `extend Holder<U>` may assume `U: Named` (#1364). Matched by
/// position, so the header may rename the parameter.
pub(crate) fn declared_header_bounds(
i: &ImplDecl,
types: &crate::TypeTable,
) -> std::collections::HashMap<String, Vec<TypeExpr>> {
    let mut out: std::collections::HashMap<String, Vec<TypeExpr>> = std::collections::HashMap::new();
    let Some(type_id) = i.target_ty.name().and_then(|n| types.get_type_id(&n)) else {
        return out;
    };
    let declared = types.param_bounds(type_id);
    let params = header_type_params(i, types);
    // `extend Labelled { }` names no arguments and means the declaration's
    // own (`header_type_params`), so its methods get the declared bounds
    // under the declared names.
    let written = i.target_ty.args();
    let header: Vec<TypeExpr> = if written.is_empty() {
        declared.iter().map(|(p, _)| TypeExpr::named(p.clone())).collect()
    } else {
        written.to_vec()
    };
    let header = header.as_slice();
    if declared.len() != header.len() {
        return out;
    }
    let rename = |name: &str| {
        declared
            .iter()
            .position(|(p, _)| p == name)
            .map(|i| header[i].clone())
    };
    for ((_, bounds), arg) in declared.iter().zip(header) {
        let Some(name) = arg.bare_name() else { continue };
        if bounds.is_empty() || !params.iter().any(|p| p == name) {
            continue;
        }
        out.entry(name.to_string())
            .or_default()
            .extend(bounds.iter().map(|b| b.substitute(&rename)));
    }
    out
}

/// Every bound a block's methods may assume on its parameters: the ones the
/// type's declaration puts on the parameters the header names, then the
/// block's `where` clause. `extend Vec3<T>` over `struct Vec3<T: Copy>` has
/// `T: Copy` in every method, so `r.x = x` copies `x` (#2649).
pub fn block_type_param_bounds(i: &ImplDecl, types: &crate::TypeTable) -> Vec<rask_ast::decl::TypeParam> {
    let declared = declared_header_bounds(i, types);
    // A bound read off the type's declaration points at that declaration.
    // Every type that declares bounds was registered with its span.
    let Some(at) = i.target_ty.name().and_then(|n| types.get_type_id(&n)).and_then(|id| types.declared_at(id)) else {
        return i.where_bounds.clone();
    };
    let mut names: Vec<&String> = declared.keys().collect();
    names.sort();
    let mut out: Vec<rask_ast::decl::TypeParam> = names
        .into_iter()
        .map(|n| rask_ast::decl::TypeParam {
            name: n.clone(),
            is_comptime: false,
            comptime_type: None,
            bounds: declared[n].iter().map(|b| rask_ast::decl::Bound { ty: b.clone(), span: at }).collect(),
            default: None,
        })
        .collect();
    out.extend(i.where_bounds.iter().cloned());
    out
}

/// The type parameters an `extend` or conformance block brings into scope for
/// its header and every method in it: what the resolver decided
/// (`ImplDecl::header_params`).
///
/// A block the resolver never saw has the declaration's names where the
/// header repeats them or leaves them off, and its `where` bounds.
pub fn header_type_params(i: &ImplDecl, types: &crate::TypeTable) -> Vec<String> {
    if let Some(params) = &i.header_params {
        return params.clone();
    }
    let declared: Vec<String> = i
        .target_ty
        .name()
        .and_then(|n| types.get_type_id(&n).or_else(|| types.lanes_block_id(&n)))
        .map(|id| types.declared_type_params(id))
        .unwrap_or_default();
    let args = i.target_ty.args();
    let mut out: Vec<String> = if args.is_empty() {
        declared
    } else {
        args.iter()
            .zip(&declared)
            .filter(|(arg, d)| arg.bare_name() == Some(d.as_str()))
            .map(|(_, d)| d.clone())
            .collect()
    };
    for tp in &i.where_bounds {
        if !out.contains(&tp.name) {
            out.push(tp.name.clone());
        }
    }
    out
}

/// The `X` of every `Self.X` written in a type.
///
/// A projection only ever has `Self` on the left inside an interface body — a bound
/// type parameter's projection (`T.Out`) is resolved where the parameter is,
/// not here.
pub(super) fn projection_names(written: &TypeExpr) -> Vec<String> {
    let mut out = Vec::new();
    written.walk_paths(&mut |path| {
        if let [head, name] = path {
            if head == "Self" {
                out.push(name.clone());
            }
        }
    });
    out
}

/// An interface member's receiver, and a conformance method's, is the one
/// written: the interface fixes it, and a call through `any I` goes by that.
/// GC9's inference is for private helpers, and every interface member is
/// private as written. Applied to them it read `Reader.read_text`'s default —
/// which calls `self.read_bytes()` — as `mutate self`, so `let b = Buffer.new()`
/// couldn't call `b.read_text()`, and no `Buffer` filled an `any Reader`.
fn receiver_as_written(m: &FnDecl, sig: &mut MethodSig) {
    let wrote_mutate = m.params.iter().any(|p| p.name == "self" && p.is_mutate);
    if sig.self_param == SelfParam::Mutate && !wrote_mutate {
        sig.self_param = SelfParam::Value;
    }
}
