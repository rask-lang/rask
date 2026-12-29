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

/// Who declares a type: the stdlib, or a package of the program (`None`
/// outside a package build, where the program is one package).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    Stdlib,
    Program(Option<PackageId>),
}

/// A type: who declares it, and its name there.
pub(crate) type Key = (Owner, String);

pub(crate) struct Scope<'a> {
    pub packages: &'a Packages,
    /// Every name the program declares at module level. Any of them owns
    /// its name in its package and hides the stdlib's: `func time(x)` called
    /// as `time(1)` was built as the stdlib's `time` namespace struct (#1581),
    /// and `type Duration = f64` built as the stdlib's `Duration` struct
    /// (#2469).
    declared: HashSet<Key>,
}

impl<'a> Scope<'a> {
    pub fn new(decls: &[Decl], packages: &'a Packages) -> Scope<'a> {
        let mut declared = HashSet::new();
        for decl in decls {
            let name = match &decl.kind {
                DeclKind::Extern(e) => &e.name,
                _ => match decl.name() {
                    Some(name) => name,
                    None => continue,
                },
            };
            declared.insert((Owner::Program(packages.at(decl.span)), name.to_string()));
        }
        Scope { packages, declared }
    }

    /// The key a declaration of the program (`stdlib` false) or the stdlib
    /// files `name` under.
    pub fn key(&self, decl: &Decl, stdlib: bool, name: &str) -> Key {
        let owner = if stdlib { Owner::Stdlib } else { Owner::Program(self.packages.at(decl.span)) };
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
