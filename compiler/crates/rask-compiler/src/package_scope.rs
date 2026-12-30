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

use std::collections::{HashMap, HashSet};

use rask_ast::NodeId;
use rask_ast::decl::{Decl, DeclKind};

/// What an import path names, from one package: `ImportIndex`'s answer, the
/// resolver's too, as a key in `names`.
pub struct ImportScope<'a> {
    /// Per package, every name it declares.
    pub names: &'a HashMap<String, HashSet<String>>,
    pub index: &'a rask_resolve::ImportIndex,
    /// The importing package.
    pub importer: Option<rask_resolve::PackageId>,
    /// Per package, the names it keeps to itself, which `import pa.*`
    /// leaves out.
    pub private: &'a HashMap<String, HashSet<String>>,
}

impl ImportScope<'_> {
    /// The package an import path names, as its key in `names`, and how
    /// many of the path's segments that takes.
    pub fn package(&self, path: &[String]) -> Option<(String, usize)> {
        let (id, n) = self.index.package(path, self.importer)?;
        let key = self.index.key(id)?;
        self.names.contains_key(key).then(|| (key.to_string(), n))
    }
}

/// A name an unqualified import brings in.
pub struct Imported {
    /// The name the importing package writes.
    pub local: String,
    /// The package's key in `names`.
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
        let names = &scope.names[pkg];
        // `import pkg.*` brings in everything the package exports; the
        // grouped form `import pkg.{A, B}` parses into one declaration per
        // name, so the path's tail is the whole list either way.
        let wanted: Vec<String> = if import.is_glob {
            let private = scope.private.get(pkg);
            names.iter().filter(|n| !private.is_some_and(|p| p.contains(*n))).cloned().collect()
        } else {
            import.path[len..].to_vec()
        };
        for name in wanted {
            if !names.contains(&name) {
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
/// declares doesn't, and one another import offers with a different item
/// binds neither. A name the program declares itself is left out here
/// already, so `import math.*` next to your own `func abs` keeps yours.
pub fn expand_stdlib_globs(decls: &mut Vec<Decl>) {
    if !decls.iter().any(|d| matches!(&d.kind, DeclKind::Import(i) if i.is_glob && is_stdlib_glob(&i.path))) {
        return;
    }
    let declared: HashSet<String> =
        decls.iter().filter_map(|d| d.name().map(str::to_string)).collect();
    let mut offered: HashSet<(u16, String, String)> = HashSet::new();
    let mut written = Vec::new();
    for d in decls.iter() {
        let DeclKind::Import(i) = &d.kind else { continue };
        if !i.is_glob || !is_stdlib_glob(&i.path) {
            continue;
        }
        let module = &i.path[0];
        for name in stdlib_members(module) {
            // Another import's offer of the same name stays, glob or named:
            // the resolver needs both to see a collision.
            if declared.contains(&name) || !offered.insert((d.span.file_id, module.clone(), name.clone())) {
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
                name_span: None,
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


/// The types a package's own declarations name, as written.
pub fn declared_type_names(decls: &[Decl]) -> HashSet<String> {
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
    types: &HashSet<String>,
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
