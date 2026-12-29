// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! How packages' names meet when every package is merged into one program.
//!
//! A package's declarations keep the names their author wrote: the resolver
//! gives each package a scope of its own, functions link under a symbol it
//! picks (`libpkg.helper`), the checker looks type names up in the package
//! the code was written in, and desugar resolves an annotation attachment to
//! its declaration. What is here checks what the merge has to: imports that
//! clash with a package's own names (IM8), type parameters named like a type
//! in scope (PC4), and stdlib globs.
//!
//! A translated C header is no package, so the resolver has no scope to keep
//! its names apart in: `c_import` renames what one declares (`Point_c`), and
//! [`qualify_references`] and [`unqualify_diagnostics`] point references at
//! those names and write them back in messages.

use std::collections::HashMap;

use rask_ast::ty::TypeExpr;
use rask_ast::{NodeId, Span};

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind, Pattern, PatternKind};
use rask_ast::rewrite::{self, Rewrite};

/// `Point` in the header imported as `c` → `Point_c`.
///
/// The origin goes on the end so the name keeps its own first letter: half
/// the compiler tells a type from a value by capitalization (type.gradual/PC3),
/// so `c_Point` would read as a value.
pub fn qualified(pkg: &str, name: &str) -> String {
    format!("{}_{}", name, pkg)
}

/// Point references to a translated header's names at what `c_import`
/// renamed them to.
///
/// `c.Point` in a type and `c.labs(x)` in an expression name the header's
/// alias first, so the rewrite is by pair, `(alias, name)`, rather than by
/// name. `exports` is each alias against the header's original-to-renamed map.
pub fn qualify_references(decls: &mut [Decl], exports: &HashMap<String, HashMap<String, String>>) {
    if exports.is_empty() {
        return;
    }
    rewrite::rewrite_decls(decls, &mut ReferenceQualifier { exports });
}

/// What an import path names, from one package: `ImportIndex`'s answer, the
/// resolver's too, as a key in `exports`.
pub struct ImportScope<'a> {
    pub exports: &'a HashMap<String, HashMap<String, String>>,
    pub index: &'a rask_resolve::ImportIndex,
    /// The importing package.
    pub importer: Option<rask_resolve::PackageId>,
    /// Per package, the names it keeps to itself, which `import pa.*`
    /// leaves out.
    pub private: &'a HashMap<String, std::collections::HashSet<String>>,
}

impl ImportScope<'_> {
    /// The package an import path names, as its key in `exports`, and how
    /// many of the path's segments that takes.
    pub fn package(&self, path: &[String]) -> Option<(String, usize)> {
        let (id, n) = self.index.package(path, self.importer)?;
        let key = self.index.key(id)?;
        self.exports.contains_key(key).then(|| (key.to_string(), n))
    }
}

/// A name an unqualified import brings in.
pub struct Imported {
    /// The name the importing package writes.
    pub local: String,
    /// The package's key in `exports`.
    pub package: String,
    /// What the package calls it.
    pub original: String,
}

/// Names brought in unqualified by `import pkg.Name` (modules/IM4, IM5).
///
/// The resolver binds them; these are for the checks the merge makes.
///
/// A program that declares the name itself is modules/IM8 — two things under
/// one name in one scope — and that is reported rather than resolved: letting
/// the import win is the #1129 failure through another door, with the
/// program's own `Cat` losing and errors about fields it never wrote. Those
/// names are left alone and named in `shadowed`, for the caller to report. A
/// glob's name the program declares is the program's, with nothing to report
/// (IM6).
pub fn unqualified_imports(
    decls: &[Decl],
    scope: &ImportScope,
) -> (Vec<Imported>, Vec<ShadowedImport>) {
    let exports = scope.exports;
    let mut out = Vec::new();
    let mut clashes = Vec::new();
    let declared: HashMap<String, rask_ast::Span> = decls
        .iter()
        .filter_map(|d| d.name().map(|n| (n.to_string(), d.span)))
        .collect();
    for decl in decls {
        let DeclKind::Import(import) = &decl.kind else { continue };
        let Some((pkg, len)) = scope.package(&import.path) else { continue };
        // `import pa` binds the package, not its names; `import pa.*` all of
        // them.
        if len == import.path.len() && !import.is_glob {
            continue;
        }
        let pkg = &pkg;
        let map = &exports[pkg];
        // `import pkg.*` brings in everything the package exports; the
        // grouped form `import pkg.{A, B}` parses into one declaration per
        // name, so the path's tail is the whole list either way.
        let wanted: Vec<String> = if import.is_glob {
            let private = scope.private.get(pkg);
            map.keys().filter(|n| !private.is_some_and(|p| p.contains(*n))).cloned().collect()
        } else {
            import.path[len..].to_vec()
        };
        for name in wanted {
            if !map.contains_key(&name) {
                continue;
            }
            let local = match (&import.alias, import.is_glob) {
                (Some(alias), false) => alias.clone(),
                _ => name.clone(),
            };
            if let Some(&at) = declared.get(&local) {
                // A glob offers; the package's own declaration wins (IM6).
                if import.is_glob {
                    continue;
                }
                clashes.push(ShadowedImport {
                    name: local,
                    original: name,
                    package: pkg.clone(),
                    import_at: decl.span,
                    declared_at: at,
                });
                continue;
            }
            out.push(Imported { local, package: pkg.clone(), original: name });
        }
    }
    (out, clashes)
}

/// `import math.*` written out as one selective import per name `math`
/// exports (modules/IM6), so the resolver, the checker and the interpreter all
/// see ordinary `import math.sin` lines and none of them needs glob logic of
/// its own. The glob stays in the list for the warning.
///
/// The written-out imports are marked `implicit`: nobody wrote them, so an
/// unused one is no one's to remove (W0201). They're also marked `from_glob`,
/// and the resolver decides per package which of them bind: one the package
/// declares or imports by name doesn't, and one two globs offer with
/// different items binds neither. A name the program declares itself is left
/// out here already, so `import math.*` next to your own `func abs` keeps
/// yours; so is one the same file already imports by name.
pub fn expand_stdlib_globs(decls: &mut Vec<Decl>) {
    if !decls.iter().any(|d| matches!(&d.kind, DeclKind::Import(i) if i.is_glob && is_stdlib_glob(&i.path))) {
        return;
    }
    let declared: std::collections::HashSet<String> =
        decls.iter().filter_map(|d| d.name().map(str::to_string)).collect();
    let bound: std::collections::HashSet<(u16, String)> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Import(i) if !i.is_glob => {
                let last = i.path.last()?;
                Some((d.span.file_id, i.alias.clone().unwrap_or_else(|| last.clone())))
            }
            _ => None,
        })
        .collect();
    let mut offered: std::collections::HashSet<(u16, String, String)> = std::collections::HashSet::new();
    let mut written = Vec::new();
    for d in decls.iter() {
        let DeclKind::Import(i) = &d.kind else { continue };
        if !i.is_glob || !is_stdlib_glob(&i.path) {
            continue;
        }
        let module = &i.path[0];
        for name in stdlib_members(module) {
            // A second glob's offer of the same name stays: the resolver needs
            // both to see the collision.
            if declared.contains(&name)
                || bound.contains(&(d.span.file_id, name.clone()))
                || !offered.insert((d.span.file_id, module.clone(), name.clone()))
            {
                continue;
            }
            written.push(Decl {
                id: NodeId(0),
                kind: DeclKind::Import(rask_ast::decl::ImportDecl {
                    path: vec![module.clone(), name],
                    alias: None,
                    is_glob: false,
                    is_lazy: false,
                    implicit: true,
                    from_glob: true,
                    member_span: None,
                }),
                span: d.span,
            });
        }
    }
    decls.extend(written);
}

/// What `import module.name` can name: the module's types, enums and
/// interfaces, its free functions, and the public functions in its namespace
/// (`math.sin`).
fn stdlib_members(module: &str) -> std::collections::BTreeSet<String> {
    let exports = rask_stdlib::modules::exports(module);
    let namespace = rask_stdlib::StubRegistry::load();
    exports
        .names()
        .map(str::to_string)
        .chain(namespace.methods(module).iter().filter(|m| m.is_pub).map(|m| m.name.clone()))
        .collect()
}

fn is_stdlib_glob(path: &[String]) -> bool {
    path.len() == 1 && rask_stdlib::modules::is_module(&path[0])
}

/// An unqualified import of a name the importing package declares itself.
pub struct ShadowedImport {
    /// The bare name both want.
    pub name: String,
    /// What the dependency calls it, which is `name` unless the import aliased.
    pub original: String,
    pub package: String,
    pub import_at: rask_ast::Span,
    pub declared_at: rask_ast::Span,
}

struct ReferenceQualifier<'a> {
    exports: &'a HashMap<String, HashMap<String, String>>,
}

impl<'a> ReferenceQualifier<'a> {
    /// The merged name `pkg.name` stands for. `None` for a name that kept
    /// its own: the resolver reaches that one through the package itself.
    fn resolve(&self, pkg: &str, name: &str) -> Option<&'a String> {
        self.exports.get(pkg)?.get(name).filter(|q| *q != name)
    }
}

impl Rewrite for ReferenceQualifier<'_> {
    fn ty(&mut self, t: &mut TypeExpr) {
        // `libpkg.Cat`, anywhere inside a written type.
        *t = t.substitute_paths(&|path| match path {
            [pkg, name] => self.resolve(pkg, name).map(|q| vec![q.clone()]),
            _ => None,
        });
    }

    fn expr(&mut self, e: &mut Expr) {
        // `libpkg.twice(3)` parses as a method call on the package name, and
        // `libpkg.LIMIT` as a field of it. Neither is a receiver: the package
        // is a namespace, so the whole thing is one name. Rewriting it here
        // rather than leaving it to resolve is what lets everything after —
        // dispatch prefixes, codegen symbols — see a plain call.
        //
        // The call keeps its node id and the callee takes the package name's:
        // sharing the call's id gave the callee the call's result type, so a
        // const holding a function (`libpkg.PICK()`) was an `i64` to call.
        let replacement = match &e.kind {
            ExprKind::MethodCall { object, method, type_args, args } => {
                match package_binding(object) {
                    Some(pkg) => self.resolve(pkg, method).map(|q| ExprKind::Call {
                        func: Box::new(callee_like(object.id, e.span, q, type_args.as_deref())),
                        args: args.clone(),
                    }),
                    None => None,
                }
            }
            ExprKind::Field { object, field, .. } => match package_binding(object) {
                Some(pkg) => self.resolve(pkg, field).map(|q| ExprKind::Ident(q.clone())),
                None => None,
            },
            _ => None,
        };
        if let Some(kind) = replacement {
            e.kind = kind;
        }
        // `libpkg.Cat { … }`.
        if let ExprKind::StructLit { name, .. } = &mut e.kind {
            if let Some((pkg, member)) = name.split_once('.') {
                if let Some(q) = self.resolve(pkg, member) {
                    *name = q.clone();
                }
            }
        }
    }

    fn pattern(&mut self, p: &mut Pattern) {
        let name = match &mut p.kind {
            PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. } => name,
            // A fieldless `libpkg.Colour.Red` parses as an identifier pattern.
            PatternKind::Ident(name) if name.contains('.') => name,
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Literal(_)
            | PatternKind::Tuple(_)
            | PatternKind::Or(_)
            | PatternKind::Range { .. }
            | PatternKind::TypePat { .. } => return,
        };
        // `libpkg.Colour.Red` is package, enum, variant; `libpkg.MAX` is a
        // constant (type.enums/PM9) and `libpkg.Cat` a type.
        let parts: Vec<&str> = name.split('.').collect();
        match parts.as_slice() {
            [pkg, member, variant] => {
                if let Some(q) = self.resolve(pkg, member) {
                    *name = format!("{}.{}", q, variant);
                }
            }
            [pkg, member] => {
                if let Some(q) = self.resolve(pkg, member) {
                    *name = q.clone();
                }
            }
            _ => {}
        }
    }
}

/// The package a qualified access names, when the receiver is just a name.
fn package_binding(object: &Expr) -> Option<&str> {
    match &object.kind {
        ExprKind::Ident(n) => Some(n.as_str()),
        _ => None,
    }
}

/// The callee of a rewritten call: the name, with the type arguments the
/// qualified call was written with (`helpers.plain<i64>(5)` is `plain<i64>(5)`),
/// spanning what was written so a diagnostic still points at it.
fn callee_like(id: NodeId, span: Span, name: &str, type_args: Option<&[TypeExpr]>) -> Expr {
    let kind = match type_args {
        Some(type_args) => ExprKind::GenericName { name: name.to_string(), type_args: type_args.to_vec() },
        None => ExprKind::Ident(name.to_string()),
    };
    Expr { id, span, kind }
}

/// Write a translated header's names back the way the program spells them,
/// in every diagnostic.
///
/// `Point_c` is the compiler's name for the type; `c.Point` is the program's.
/// A message naming the first names a type nobody wrote, so this runs over
/// every diagnostic rather than at the few places that build a message from a
/// type name.
pub fn unqualify_diagnostics(
    diags: &mut [rask_diagnostics::Diagnostic],
    exports: &HashMap<String, HashMap<String, String>>,
) {
    // Each entry is (compiler name, how the program spells it, the bare name).
    let mut back: Vec<(String, String, String)> = Vec::new();
    for (pkg, map) in exports {
        for (original, q) in map {
            // A C function keeps its name (a link symbol is global), so it
            // has nothing to write back, and `rename` in a message stays
            // the word.
            if original == q {
                continue;
            }
            back.push((q.clone(), format!("{}.{}", pkg, original), original.clone()));
        }
    }
    if back.is_empty() {
        return;
    }
    // Longest first: `Cat_libpkg` and a `Cat_libpkg_extra` in the same package
    // both start the same way, and replacing the shorter one first would leave
    // `libpkg.Cat_extra`.
    back.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let rewrite = |s: &mut String| {
        for (q, spelled, bare) in &back {
            if !s.contains(q.as_str()) {
                continue;
            }
            // Where the name sits inside a longer identifier, the compiler
            // built that identifier from it — a duplicate conformance suggests
            // `type MyDoc = …` and an opted-out encoding suggests
            // `struct DocWire { … }`, which are `MyDoc_interfacepkg` and
            // `Doc_interfacepkgWire` at this point. A dotted path can't go in the
            // middle of an identifier, so those get the bare name; anywhere
            // else gets the spelling the program uses.
            let ident_char = |c: char| c.is_alphanumeric() || c == '_';
            let mut out = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(at) = rest.find(q.as_str()) {
                let before = rest[..at].chars().next_back().is_some_and(ident_char);
                let after = rest[at + q.len()..].chars().next().is_some_and(ident_char);
                out.push_str(&rest[..at]);
                out.push_str(if before || after { bare } else { spelled });
                rest = &rest[at + q.len()..];
            }
            out.push_str(rest);
            *s = out;
        }
    };
    for d in diags {
        rewrite(&mut d.message);
        for label in &mut d.labels {
            if let Some(m) = &mut label.message {
                rewrite(m);
            }
        }
        for note in &mut d.notes {
            rewrite(note);
        }
        if let Some(h) = &mut d.help {
            rewrite(&mut h.message);
            if let Some(s) = &mut h.suggestion {
                rewrite(&mut s.replacement);
            }
        }
        if let Some(f) = &mut d.fix {
            rewrite(f);
        }
        if let Some(w) = &mut d.why {
            rewrite(w);
        }
    }
}

/// The types a package's own declarations name, as written.
pub fn declared_type_names(decls: &[Decl]) -> std::collections::HashSet<String> {
    decls
        .iter()
        .filter(|d| {
            matches!(
                d.kind,
                DeclKind::Struct(_) | DeclKind::Enum(_) | DeclKind::Interface(_) | DeclKind::TypeAlias(_) | DeclKind::Union(_)
            )
        })
        .filter_map(|d| d.name().map(str::to_string))
        .collect()
}

/// type.gradual/PC4: a type parameter written in `<…>` that reuses the name
/// of a type in scope where it's written — one of `types`, the package's own
/// or what it imports. Judged per package, before its names are qualified,
/// so a dependency answers to its own names and never to the app's (#1913).
/// A stdlib type isn't in `types`: the parameter wins over those (#915).
pub fn type_params_named_like_types(
    decls: &[Decl],
    types: &std::collections::HashSet<String>,
) -> Vec<rask_diagnostics::Diagnostic> {
    use rask_ast::decl::{FnDecl, TypeParam};
    let mut out = Vec::new();
    let mut check = |params: &[TypeParam], span: rask_ast::Span| {
        for tp in params.iter().filter(|tp| types.contains(&tp.name)) {
            out.push(
                rask_diagnostics::Diagnostic::error(format!("type parameter `{}` has the name of a type in scope", tp.name))
                    .with_code("E0968")
                    .with_primary(span, format!("`{}` here could mean the parameter or the type", tp.name))
                    .with_fix(format!("give the parameter a name of its own, like `{}Of` or a single letter", tp.name))
                    .with_why("a signature should mean the same thing whatever else is declared, and a parameter sharing a type's name doesn't [type.gradual/PC4]"),
            );
        }
    };
    let methods = |fns: &[FnDecl], check: &mut dyn FnMut(&[TypeParam], rask_ast::Span)| {
        for f in fns {
            check(&f.type_params, f.span);
        }
    };
    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => check(&f.type_params, f.span),
            DeclKind::Struct(s) => {
                check(&s.type_params, decl.span);
                methods(&s.methods, &mut check);
            }
            DeclKind::Enum(e) => {
                check(&e.type_params, decl.span);
                methods(&e.methods, &mut check);
            }
            DeclKind::Impl(i) => methods(&i.methods, &mut check),
            _ => {}
        }
    }
    out
}
