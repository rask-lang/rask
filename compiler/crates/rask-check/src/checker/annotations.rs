// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! User annotation validation (type.annotations/AN3-AN5).
//!
//! An attachment arrives as an `Attr`: a name and labelled arguments, each
//! value a parsed expression. A dependency's annotation, and every
//! attachment naming it (`@validate` inside it, `@liba.validate` outside),
//! carry the name package scoping gave the declaration, so attachments are
//! matched to declarations by name alone.

use rask_ast::attr::ShowConst;
use rask_ast::comptime_if::{self, Fact};
use rask_ast::expr::Literal;
use rask_ast::decl::{AnnotationDecl, Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::{NodeId, Span};
use rask_ast::ty::TypeExpr;
use std::collections::{HashMap, HashSet};

use super::errors::TypeError;
use rask_ast::attr::Site;
// Reasons, one per rule. A diagnostic that explains the wrong rule is worse
// than one that explains none, so these travel with the error.

const CONSTRUCTION_WHY: &str =
    "an attachment checks like construction of the annotation's declared record, so readers can trust every value they get back [type.annotations/AN3]";
const DUPLICATE_WHY: &str =
    "two attachments of one annotation leave a reader no way to say which it meant — repetition belongs in an array field [type.annotations/AN4]";
const NAME_WHY: &str =
    "readers ask for an annotation by name, so two declarations sharing one name would answer each other's questions [type.annotations/AN5]";
const RESERVED_WHY: &str =
    "the compiler already acts on this name, so a user annotation would either be shadowed or silently change what the compiler does [type.annotations/AN5]";
const STDLIB_ONLY_WHY: &str =
    "these say how a stdlib declaration is implemented, or what it does that no body shows; on a program's function the compiler would either ignore one or believe it, and `@blocks` would make the function a blocking call whatever its body does [type.annotations/AN5]";
const EXTERN_ONLY_WHY: &str =
    "a C function has no body the compiler can read, so its declaration is the only place to say what it does. A Rask function's effects are read from its body, so the claim would either be redundant or wrong [comp.effects/INF5]";
const CONST_WHY: &str =
    "attached values are embedded as constants and read identically in every instantiation, which only works for the comptime-constant types [type.annotations/AN1, ctrl.comptime/CT58]";
const UNRESOLVED_WHY: &str =
    "a user annotation is an ordinary name: `@pkg.name` reaches one a dependency declares `public`, the same way `pkg.Type` reaches a type [type.annotations/AN5, structure.modules/IM1]";
const PLACEMENT_WHY: &str =
    "each compiler attribute is read off the declarations it is for; written anywhere else it would be parsed and ignored, and a program would believe it had asked for something it didn't get";
const TYPE_POSITION_WHY: &str =
    "an annotation value cannot be constructed, so a slot typed as one could never be filled — annotations are read at comptime, never held [type.annotations/AN8]";

use super::TypeChecker;

/// Field types an annotation may declare (AN1) — the const-representable set
/// (ctrl.comptime/CT58): primitives, `string`, fixed arrays, and (assumed) enums.
///
/// `string` belongs: an attached value is a literal, and a literal is already
/// a constant the backends splice — reading one back materializes it exactly
/// as a string literal in source does. What's excluded is anything whose value
/// can't be written as a literal at all.
fn const_representable(ty: &TypeExpr) -> bool {
    match ty {
        // fixed array; element type checked at attachment
        TypeExpr::Array { .. } | TypeExpr::FixedCount { .. } => true,
        // primitives, string, and names assumed to be enums
        TypeExpr::Named { args, .. } => args.is_empty(),
        // containers, generics, function types, optionals, unions
        _ => false,
    }
}

fn int_type(ty: &str) -> bool {
    matches!(ty, "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" | "usize" | "isize")
}

/// What kind of constant an argument value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lit {
    Int,
    Float,
    Str,
    Bool,
    Array,
    /// Bare identifier or dotted path — an enum variant like `Color.Red`.
    /// Accepted without deeper checking for now.
    Path,
    Other,
}

fn classify(expr: &Expr) -> Lit {
    if let Some(lit) = expr.as_literal() {
        return match lit {
            Literal::Int(_) => Lit::Int,
            Literal::Float(_) => Lit::Float,
            Literal::Str(_) => Lit::Str,
            Literal::Bool(_) => Lit::Bool,
            Literal::Char(_) => Lit::Other,
        };
    }
    match &expr.kind {
        ExprKind::Array(_) => Lit::Array,
        _ if is_path(expr) => Lit::Path,
        _ => Lit::Other,
    }
}

/// `Color` or `Color.Red`.
fn is_path(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Ident(_) => true,
        ExprKind::Field { object, .. } => is_path(object),
        _ => false,
    }
}

fn lit_matches(lit: Lit, written: &TypeExpr) -> bool {
    if lit == Lit::Array {
        return matches!(written, TypeExpr::Array { .. } | TypeExpr::FixedCount { .. });
    }
    let Some(ty) = written.bare_name() else { return lit == Lit::Path };
    match lit {
        Lit::Int => int_type(ty) || ty == "f32" || ty == "f64",
        Lit::Float => ty == "f32" || ty == "f64",
        Lit::Str => ty == "string",
        Lit::Bool => ty == "bool",
        Lit::Array => false,
        // Enum variants and consts: no type table lookup yet, accept.
        Lit::Path => !int_type(ty) && !matches!(ty, "f32" | "f64" | "bool" | "string"),
        Lit::Other => false,
    }
}

/// A module `const` an annotation argument can name: what it was declared as,
/// and the value the compile-time fold gives it.
#[derive(Debug, Clone)]
pub(super) struct ConstArg {
    /// The written type, if it has one.
    ty: Option<TypeExpr>,
    /// What it folds to. `None` for an initializer the fold can't reduce.
    fact: Option<Fact>,
}

impl ConstArg {
    /// Whether the constant can fill a field of type `field`. A typed one has to
    /// be that type, as a variable would; an untyped integer or float one reads
    /// like the literal it folds to.
    fn fits(&self, field: &TypeExpr) -> bool {
        match (&self.ty, &self.fact) {
            (Some(ty), _) => ty == field,
            (None, Some(Fact::Int(..))) => lit_matches(Lit::Int, field),
            (None, Some(Fact::Float(_))) => lit_matches(Lit::Float, field),
            (None, Some(Fact::Str(_))) => lit_matches(Lit::Str, field),
            (None, Some(Fact::Bool(_))) => lit_matches(Lit::Bool, field),
            (None, None | Some(Fact::Variant { .. })) => false,
        }
    }
}

impl TypeChecker {
    /// AN8 at a binding's declared type. Declaration syntax is swept in
    /// `check_user_annotations`, but a `let`/`mut` annotation lives in a
    /// statement, and the sweep never gets there.
    ///
    /// Not folded into `resolve_type_expr`: that's a free function over the
    /// type table with no span and no error channel, called from stdlib and
    /// stub paths where a user diagnostic has nowhere to go.
    pub(super) fn reject_annotation_binding_type(&mut self, ty: &TypeExpr, span: Span) {
        for name in type_name_parts(ty) {
            if self.types.annotation_named(&name, span).is_some() {
                self.errors.push(TypeError::BadAnnotation {
                    name: name.clone(),
                    problem: "an annotation is not a type, so a binding cannot be declared as one".to_string(),
                    fix: format!(
                        "drop the annotation from the type — a read gives you a field, not a record: `let w = field.get<{}>().<field>`",
                        name
                    ),
                    why: TYPE_POSITION_WHY,
                    span,
                });
                return;
            }
        }
    }

    /// AN3-AN5 over the whole program. Runs after type declarations are
    /// collected; attachment sites are struct/enum/func decls and struct
    /// fields (variants and params carry no attrs yet).
    pub(super) fn check_user_annotations(&mut self, decls: &[Decl]) {
        // The module constants an argument may name.
        let facts = comptime_if::const_facts(decls.iter().filter_map(|d| match &d.kind {
            DeclKind::Const(c) => Some((c.name.as_str(), &c.init, c.ty.as_ref().and_then(|t| t.bare_name()))),
            _ => None,
        }));
        self.annotation_consts = decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Const(c) => Some((
                    c.name.clone(),
                    ConstArg { ty: c.ty.clone(), fact: facts.get(&c.name).cloned() },
                )),
                _ => None,
            })
            .collect();
        // Collect declarations; duplicates and reserved names error here.
        // By declaration, which is what desugar resolved each attachment to;
        // names are told apart per package, as types are.
        let mut declared: HashMap<NodeId, &AnnotationDecl> = HashMap::new();
        let mut names: HashSet<(Option<rask_resolve::PackageId>, &str)> = HashSet::new();
        for decl in decls {
            let DeclKind::Annotation(ann) = &decl.kind else { continue };
            if rask_ast::attr::compiler_attr(&ann.name).is_some() {
                self.errors.push(TypeError::BadAnnotation {
                    name: ann.name.clone(),
                    problem: "this name is reserved for a compiler-known annotation".to_string(),
                    fix: "pick a different name".to_string(),
                    why: RESERVED_WHY,
                    span: ann.name_span,
                });
                continue;
            }
            for field in &ann.fields {
                // A default is checked here, once. Desugar copies it into
                // every attachment that leaves the field out, and those copies
                // are skipped at the attachment (`check_attachment_args`).
                if let Some(default) = &field.default {
                    if const_representable(&field.ty) && !lit_matches(classify(default), &field.ty) {
                        self.errors.push(TypeError::BadAnnotation {
                            name: ann.name.clone(),
                            problem: format!(
                                "default `{}` is not a `{}` for field `{}`",
                                ShowConst(default), field.ty, field.name
                            ),
                            fix: "annotation values are comptime constants matching the declared field type".to_string(),
                            why: CONST_WHY,
                            span: default.span,
                        });
                    }
                }
                if !const_representable(&field.ty) {
                    let fix = "annotation fields are limited to primitives, string, enums, and fixed arrays of these".to_string();
                    self.errors.push(TypeError::BadAnnotation {
                        name: ann.name.clone(),
                        problem: format!("field `{}: {}` is not const-representable", field.name, field.ty),
                        fix,
                        why: CONST_WHY,
                        span: field.name_span,
                    });
                }
            }
            declared.insert(decl.id, ann);
            let package = self.resolved.file_packages.get(&decl.span.file_id).copied();
            if !names.insert((package, ann.name.as_str())) {
                self.errors.push(TypeError::BadAnnotation {
                    name: ann.name.clone(),
                    problem: "an annotation with this name is already declared".to_string(),
                    fix: "rename one of them — readers look annotations up by name".to_string(),
                    why: NAME_WHY,
                    span: ann.name_span,
                });
            }
        }
        for decl in decls {
            match &decl.kind {
                DeclKind::Struct(s) => {
                    self.check_attachment_site(&s.attrs, Site::Struct, decl.span, &declared);
                    for field in &s.fields {
                        self.check_attachment_site(&field.attrs, Site::Field, field.name_span, &declared);
                        self.reject_annotation_type(&field.ty, "field type", field.ty_span);
                    }
                    for m in &s.methods {
                        self.check_attachment_site(&m.attrs, Site::Method, m.span, &declared);
                        self.check_signature_types(m);
                    }
                }
                DeclKind::Enum(e) => {
                    self.check_attachment_site(&e.attrs, Site::Enum, decl.span, &declared);
                    for variant in &e.variants {
                        self.check_attachment_site(&variant.attrs, Site::Variant, variant.name_span, &declared);
                        for field in &variant.fields {
                            self.reject_annotation_type(&field.ty, "variant field type", field.ty_span);
                        }
                    }
                    for m in &e.methods {
                        self.check_attachment_site(&m.attrs, Site::Method, m.span, &declared);
                        self.check_signature_types(m);
                    }
                }
                DeclKind::Fn(f) => {
                    self.check_attachment_site(&f.attrs, Site::Func, decl.span, &declared);
                    self.check_signature_types(f);
                }
                DeclKind::Extern(e) => {
                    self.check_attachment_site(&e.attrs, Site::Extern, decl.span, &declared);
                }
                DeclKind::Union(u) => {
                    self.check_attachment_site(&u.attrs, Site::Union, decl.span, &declared);
                    for field in &u.fields {
                        self.check_attachment_site(&field.attrs, Site::Field, field.name_span, &declared);
                    }
                }
                DeclKind::Interface(t) => {
                    self.check_attachment_site(&t.attrs, Site::Interface, decl.span, &declared);
                    for m in &t.methods {
                        self.check_attachment_site(&m.attrs, Site::Method, m.span, &declared);
                    }
                }
                DeclKind::Const(c) => self.check_attachment_site(&c.attrs, Site::Const, decl.span, &declared),
                DeclKind::Test(t) => self.check_attachment_site(&t.attrs, Site::Test, decl.span, &declared),
                DeclKind::Benchmark(b) => self.check_attachment_site(&b.attrs, Site::Benchmark, decl.span, &declared),
                DeclKind::Impl(i) => {
                    for m in &i.methods {
                        self.check_attachment_site(&m.attrs, Site::Method, m.span, &declared);
                        self.check_signature_types(m);
                    }
                }
                DeclKind::TypeAlias(a) => {
                    self.reject_annotation_type(&a.target, "type alias", decl.span);
                }
                _ => {}
            }
        }
    }

    /// `@allow(name)` or `@warn(name)` where nothing answers to `name`.
    ///
    /// The names come from two registries that can't see each other — compiler
    /// warnings here, lint rule ids in `rask-lint` — so a misspelled one used to
    /// match nothing and the warning fired as if the annotation weren't there
    /// (#1085). `rask_ast::allow_names` holds both lists, below both crates.
    pub(super) fn check_allow_names(&mut self, decls: &[Decl]) {
        for decl in decls {
            let (attrs, span): (&[rask_ast::attr::Attr], Span) = match &decl.kind {
                DeclKind::Fn(f) => (&f.attrs, f.span),
                DeclKind::Struct(s) => (&s.attrs, decl.span),
                DeclKind::Enum(e) => (&e.attrs, decl.span),
                DeclKind::Interface(t) => (&t.attrs, decl.span),
                DeclKind::Test(t) => (&t.attrs, decl.span),
                DeclKind::Benchmark(b) => (&b.attrs, decl.span),
                DeclKind::Const(c) => (&c.attrs, decl.span),
                DeclKind::Extern(e) => (&e.attrs, decl.span),
                _ => (&[], decl.span),
            };
            self.check_allow_attrs(attrs, span);
            match &decl.kind {
                DeclKind::Struct(s) => {
                    for m in &s.methods {
                        self.check_allow_attrs(&m.attrs, m.span);
                    }
                }
                DeclKind::Enum(e) => {
                    for m in &e.methods {
                        self.check_allow_attrs(&m.attrs, m.span);
                    }
                }
                DeclKind::Impl(i) => {
                    for m in &i.methods {
                        self.check_allow_attrs(&m.attrs, m.span);
                    }
                }
                _ => {}
            }
        }
    }

    fn check_allow_attrs(&mut self, attrs: &[rask_ast::attr::Attr], span: Span) {
        use rask_ast::allow_names as names;
        for attr in attrs {
            if let Some(name) = names::allowed_name(attr) {
                if !names::is_known(name) {
                    self.errors.push(TypeError::UnknownAllowName {
                        attr: "allow",
                        name: name.to_string(),
                        suggestion: names::nearest(name).map(str::to_string),
                        span,
                    });
                }
            } else if let Some(name) = names::warned_name(attr) {
                // No opt-in warning is turned on from an attribute yet, so
                // every name here would turn nothing on.
                self.errors.push(TypeError::UnknownAllowName {
                    attr: "warn",
                    name: name.to_string(),
                    suggestion: names::nearest_opt_in(name).map(str::to_string),
                    span,
                });
            }
        }
    }

    /// AN8: parameter and return types of one function.
    fn check_signature_types(&mut self, f: &rask_ast::decl::FnDecl) {
        for param in &f.params {
            if let Some(ty) = &param.ty {
                self.reject_annotation_type(ty, "parameter type", param.name_span);
            }
        }
        if let Some(ret) = &f.ret_ty {
            self.reject_annotation_type(ret, "return type", f.span);
        }
    }

    /// AN8: an annotation name in a type position. The checker registers
    /// annotations as nominal structs so `has<validate>()` can name one as a
    /// type argument, and that registration made `func peek(a: validate)`
    /// type-check — a parameter nothing can ever fill, since AN3 forbids
    /// constructing the value.
    ///
    /// Matches the name anywhere in the written type, so `Vec<validate>` and
    /// `validate?` are caught too. Type arguments of `has`/`get` never come
    /// through here — this walks declaration syntax, not expressions.
    fn reject_annotation_type(
        &mut self,
        ty: &TypeExpr,
        position: &str,
        span: Span,
    ) {
        for name in type_name_parts(ty) {
            if self.types.annotation_named(&name, span).is_some() {
                self.errors.push(TypeError::BadAnnotation {
                    name: name.clone(),
                    problem: format!("an annotation is not a type, so it cannot be a {}", position),
                    why: TYPE_POSITION_WHY,
                    fix: format!(
                        "annotations are read, not held: attach `@{}(...)` and ask `field.has<{}>()` or `field.get<{}>().<field>` at comptime",
                        name, name, name
                    ),
                    span,
                });
                return;
            }
        }
    }

    /// Where a user annotation sits is not constrained: an annotation is data,
    /// and where it is useful is the reader's business, not the compiler's
    /// (Principle 5). A compiler attribute is refused anywhere the compiler
    /// doesn't read it.
    fn check_attachment_site(
        &mut self,
        attrs: &[rask_ast::attr::Attr],
        site: Site,
        span: Span,
        declared: &HashMap<NodeId, &AnnotationDecl>,
    ) {
        // An attachment is the annotation it resolved to, else its name.
        let mut seen: Vec<(Option<NodeId>, &str)> = Vec::new();
        for attr in attrs {
            let ann = attr.declared.and_then(|d| declared.get(&d).copied());
            // A dotted name is always a user annotation reached through a
            // package; desugar resolved every one that names a public one.
            if attr.path.len() > 1 && ann.is_none() {
                self.errors.push(TypeError::BadAnnotation {
                    name: attr.name(),
                    problem: format!(
                        "`@{}` names no annotation — `{}` is not an imported package with a public annotation `{}`",
                        attr.name(),
                        attr.path[..attr.path.len() - 1].join("."),
                        attr.path[attr.path.len() - 1]
                    ),
                    fix: format!("import the package that declares it: `import {}`", attr.path[0]),
                    why: UNRESOLVED_WHY,
                    span: attr_span(attr, span),
                });
                continue;
            }
            let name = attr.path.last().map(String::as_str).unwrap_or_default();
            // A program may write a C function's effects on its `extern`, and
            // nowhere else. The stdlib may write `@ambient` on a method whose
            // body the compiler provides.
            if rask_ast::attr::extern_may_write(name) && site != Site::Extern && !self.types.stdlib_mode {
                self.errors.push(TypeError::BadAnnotation {
                    name: name.to_string(),
                    problem: format!("`@{}` goes on an `extern` declaration, not {}", name, site.a()),
                    fix: "remove it; this function's effects are inferred from its body".to_string(),
                    why: EXTERN_ONLY_WHY,
                    span: attr_span(attr, span),
                });
                continue;
            }
            if rask_ast::attr::stdlib_only(name) && !rask_ast::attr::extern_may_write(name) && !self.types.stdlib_mode {
                self.errors.push(TypeError::BadAnnotation {
                    name: name.to_string(),
                    problem: format!("`@{}` is only for the stdlib's own declarations", name),
                    fix: format!("remove `@{}` — a program's effects and bodies are read from its code", name),
                    why: STDLIB_ONLY_WHY,
                    span: attr_span(attr, span),
                });
                continue;
            }
            let known = ann.is_none() && rask_ast::attr::compiler_attr(name).is_some();
            // Neither the compiler's nor declared: an attribute nobody reads.
            // `@resouce` on a struct dropped the `@resource` it meant and the
            // type quietly stopped being linear.
            // `Attr::synthetic` ones (`extern "C" struct`'s opaque mark) are
            // the compiler's own notes, attached where nothing was written.
            let synthetic = attr.span.start == attr.span.end;
            if !known && ann.is_none() && !synthetic {
                if let Some(binding) = self.types.annotation_behind_binding(name, attr_span(attr, span)) {
                    self.errors.push(TypeError::UnimportedAnnotation {
                        name: name.to_string(),
                        binding,
                        span: attr_span(attr, span),
                    });
                    continue;
                }
                let candidates = rask_ast::attr::COMPILER_ATTRS
                    .iter()
                    .map(|(n, ..)| *n)
                    .chain(declared.values().map(|a| a.name.as_str()));
                let fix = match rask_diagnostics::suggestions::did_you_mean(name, candidates) {
                    Some(close) => close,
                    None => format!("declare it, `annotation @{} {{ }}`, or remove it", name),
                };
                self.errors.push(TypeError::BadAnnotation {
                    name: name.to_string(),
                    problem: format!("`@{}` names no annotation", name),
                    fix,
                    why: UNRESOLVED_WHY,
                    span: attr_span(attr, span),
                });
                continue;
            }

            // AN4: duplicates on one item are ambiguous for readers, and a
            // compiler-known one twice says nothing the first didn't.
            let key = (attr.declared.filter(|_| ann.is_some()), name);
            if seen.contains(&key) {
                self.errors.push(TypeError::BadAnnotation {
                    name: name.to_string(),
                    problem: format!("attached twice to the same {}", site.noun()),
                    fix: "one attachment per item — repetition wants an array field".to_string(),
                    why: DUPLICATE_WHY,
                    span: attr_span(attr, span),
                });
                continue;
            }
            seen.push(key);

            if let Some(goes_on) = rask_ast::attr::sites(name).filter(|_| ann.is_none()) {
                if !goes_on.contains(&site) && !synthetic {
                    self.errors.push(TypeError::BadAnnotation {
                        name: name.to_string(),
                        problem: format!("`@{}` goes on {}, not {}", name, list_sites(goes_on), site.a()),
                        fix: format!("remove `@{}`; nothing reads it on {}", name, site.a()),
                        why: PLACEMENT_WHY,
                        span: attr_span(attr, span),
                    });
                    continue;
                }
            }

            if let Some(ann) = ann {
                self.check_attachment_args(ann, attr, attr_span(attr, span));
            }
        }
    }

    /// AN3: `@name(args)` checks like the struct literal `name { args }` —
    /// named form, every non-defaulted field present, names and literal kinds
    /// checked against the declaration.
    fn check_attachment_args(&mut self, ann: &AnnotationDecl, attr: &rask_ast::attr::Attr, span: Span) {
        let mut given: Vec<&str> = Vec::new();
        for arg in attr.args.iter().flatten() {
            let value = &arg.value;
            let Some(arg_name) = arg.label.as_deref() else {
                self.errors.push(TypeError::BadAnnotation {
                    name: ann.name.clone(),
                    problem: format!("argument `{}` is not named", value),
                    why: CONSTRUCTION_WHY,
                    fix: format!("annotation arguments use field names, like a struct literal: @{}(field: value)", ann.name),
                    span,
                });
                continue;
            };
            let Some(field) = ann.fields.iter().find(|f| f.name == arg_name) else {
                self.errors.push(TypeError::BadAnnotation {
                    name: ann.name.clone(),
                    problem: format!("no field `{}` on this annotation", arg_name),
                    why: CONSTRUCTION_WHY,
                    fix: format!(
                        "fields: {}",
                        ann.fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                    span,
                });
                continue;
            };
            if given.contains(&field.name.as_str()) {
                self.errors.push(TypeError::BadAnnotation {
                    name: ann.name.clone(),
                    problem: format!("field `{}` given twice", arg_name),
                    fix: "remove one".to_string(),
                    why: CONSTRUCTION_WHY,
                    span,
                });
                continue;
            }
            given.push(&field.name);

            let Some(expr) = value.expr() else { continue };
            // The declared default, copied in by desugar: already judged at
            // the declaration.
            if field.default.as_ref().is_some_and(|d| d.id == expr.id) {
                continue;
            }
            // A module constant is a comptime constant (AN3): judged by its
            // own type, not by how it's spelled.
            if let ExprKind::Ident(name) = &expr.kind {
                if let Some(constant) = self.annotation_consts.get(name) {
                    if !constant.fits(&field.ty) {
                        let problem = match (&constant.ty, &constant.fact) {
                            (None, None) => format!(
                                "`{}` has no declared type and the compiler can't fold its value, so it can't fill `{}: {}`",
                                value, arg_name, field.ty
                            ),
                            _ => format!("`{}` is not a `{}` for field `{}`", value, field.ty, arg_name),
                        };
                        let fix = match (&constant.ty, &constant.fact) {
                            (None, None) => format!("write the type: `const {}: {} = ...`", name, field.ty),
                            _ => "annotation values are comptime constants matching the declared field type".to_string(),
                        };
                        self.errors.push(TypeError::BadAnnotation {
                            name: ann.name.clone(),
                            problem,
                            fix,
                            why: CONST_WHY,
                            span,
                        });
                    }
                    continue;
                }
            }
            if !lit_matches(classify(expr), &field.ty) {
                self.errors.push(TypeError::BadAnnotation {
                    name: ann.name.clone(),
                    problem: format!("`{}` is not a `{}` for field `{}`", value, field.ty, arg_name),
                    fix: "annotation values are comptime constants matching the declared field type".to_string(),
                    why: CONST_WHY,
                    span,
                });
            }
        }

        // Non-defaulted fields are required — same rule as construction.
        let missing: Vec<&str> = ann
            .fields
            .iter()
            .filter(|f| f.default.is_none() && !given.contains(&f.name.as_str()))
            .map(|f| f.name.as_str())
            .collect();
        if !missing.is_empty() {
            self.errors.push(TypeError::BadAnnotation {
                name: ann.name.clone(),
                problem: format!("missing field{}: {}", if missing.len() > 1 { "s" } else { "" }, missing.join(", ")),
                why: CONSTRUCTION_WHY,
                fix: format!("fields without defaults must be given: @{}({}: ...)", ann.name, missing[0]),
                span,
            });
        }
    }
}

/// Every name inside a written type: `Vec<Map<str, validate>>` yields
/// `Vec`, `Map`, `str`, `validate`.
fn type_name_parts(ty: &TypeExpr) -> Vec<String> {
    let mut out = Vec::new();
    ty.walk_paths(&mut |path| out.push(path.join(".")));
    out
}

/// Where an attachment is, for its diagnostics: its own span when the parser
/// gave it one, else the item it is on.
fn attr_span(attr: &rask_ast::attr::Attr, item: Span) -> Span {
    if attr.span.end > attr.span.start { attr.span } else { item }
}

/// "a struct or an enum", "a function or a method".
fn list_sites(sites: &[Site]) -> String {
    let nouns: Vec<String> = sites.iter().map(|s| s.a()).collect();
    match nouns.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} or {}", rest.join(", "), last),
    }
}
