// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Which declaration a type name means, before resolution has run.
//!
//! Two packages may each declare a `Cat`, and a package may import one under
//! another name (`import libpkg.Cat as LibCat`). The passes here that fill a
//! struct literal from its declaration look the type up through this, from
//! the package the code is in.

use std::collections::HashSet;

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::package::{PackageId, Packages};
use rask_ast::Span;

/// Who declares a type: the stdlib, or a package of the program (`None`
/// outside a package build, where the program is one package).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    Stdlib,
    Program(Option<PackageId>),
}

/// A type: who declares it, and its name there.
pub(crate) type Key = (Owner, String);

#[derive(Clone)]
pub(crate) struct Scope<'a> {
    pub packages: &'a Packages,
    /// Every name the program declares at module level. Any of them owns
    /// its name in its package and hides the stdlib's: `func time(x)` called
    /// as `time(1)` was built as the stdlib's `time` namespace struct (#1581),
    /// and `type Duration = f64` built as the stdlib's `Duration` struct
    /// (#2469).
    declared: HashSet<Key>,
    /// The files the stdlib's declarations come from: `stdlib`'s, or every
    /// file when the declarations at hand are the stdlib's own. A body copied
    /// out of one into the program (an interface default, a field default)
    /// keeps its spans, and still means the stdlib's names (#3152).
    stdlib_files: HashSet<u16>,
}

impl<'a> Scope<'a> {
    /// The scope of `decls`, a program's or, with `decls_are_stdlib`, the
    /// stdlib's own. The stdlib's declarations are filed as the stdlib's
    /// either way, so `hex.Pq` written in base64.rk finds hex's `Pq` while
    /// the stdlib is desugared (#3153).
    pub fn new(decls: &[Decl], stdlib: &[Decl], packages: &'a Packages, decls_are_stdlib: bool) -> Scope<'a> {
        let mut stdlib_files: HashSet<u16> = stdlib.iter().map(|d| d.span.file_id).collect();
        if decls_are_stdlib {
            stdlib_files.extend(decls.iter().map(|d| d.span.file_id));
        }
        let mut scope = Scope { packages, declared: HashSet::new(), stdlib_files };
        for decl in decls {
            let name = match &decl.kind {
                DeclKind::Extern(e) => &e.name,
                _ => match decl.name() {
                    Some(name) => name,
                    None => continue,
                },
            };
            let key = scope.key(decl, name);
            scope.declared.insert(key);
        }
        scope
    }

    /// Whose names the code at `span` means: the stdlib's when the code was
    /// copied out of it, else those of the package its file is in, or of
    /// `package` for a span in no package's file.
    pub fn owner_of(&self, span: Span, package: Option<PackageId>) -> Owner {
        if self.stdlib_files.contains(&span.file_id) {
            Owner::Stdlib
        } else {
            Owner::Program(self.packages.at(span).or(package))
        }
    }

    /// [`Scope::type_at`] for code `from` writes. Code copied out of the
    /// stdlib looks a name up in the stdlib alone: `Solo(v: 1)` in `hex.rk`
    /// builds hex's `Solo`, whatever the program declares.
    pub fn type_from(&self, from: Owner, path: &[String], ty: usize, has: impl Fn(&Key) -> bool) -> Option<Key> {
        match from {
            Owner::Program(at) => self.type_at(at, path, ty, has),
            Owner::Stdlib => Some((Owner::Stdlib, path[ty].clone())).filter(|k| has(k)),
        }
    }

    /// The key a declaration files `name` under: the stdlib's for one in a
    /// stdlib file, else its package's.
    pub fn key(&self, decl: &Decl, name: &str) -> Key {
        let owner = self.owner_of(decl.span, None);
        (owner, name.rsplit('.').next().unwrap_or(name).to_string())
    }

    /// The type `path[ty]` names from code in package `at`: through a package
    /// binding (`libpkg.Cat`), an imported name (`LibCat`), the package's own
    /// declaration, then the stdlib's. `has` says whether a type is declared.
    pub fn type_at(&self, at: Option<PackageId>, path: &[String], ty: usize, has: impl Fn(&Key) -> bool) -> Option<Key> {
        let imports = at.and_then(|p| self.packages.imports.get(&p));
        if ty == 1 {
            if let Some(&pkg) = imports.and_then(|i| i.packages.get(&path[0])) {
                return Some((Owner::Program(Some(pkg)), path[1].clone())).filter(|k| has(k));
            }
        }
        if ty == 0 {
            if let Some((pkg, name)) = imports.and_then(|i| i.names.get(&path[0])) {
                return Some((Owner::Program(Some(*pkg)), name.clone())).filter(|k| has(k));
            }
        }
        // A qualified name whose head binds no package is a stdlib module's
        // (`time.Duration`), whatever the package declares itself.
        if ty > 0 {
            return Some((Owner::Stdlib, path[ty].clone())).filter(|k| has(k));
        }
        let own = (Owner::Program(at), path[ty].clone());
        if has(&own) {
            return Some(own);
        }
        // A translated C header is in no package: its names are already
        // unique (`Pt_c_pa`), so any package's code reaches them.
        if at.is_some() {
            let headers = (Owner::Program(None), path[ty].clone());
            if has(&headers) {
                return Some(headers);
            }
        }
        if self.declared.contains(&own) {
            return None;
        }
        Some((Owner::Stdlib, path[ty].clone())).filter(|k| has(k))
    }
}
