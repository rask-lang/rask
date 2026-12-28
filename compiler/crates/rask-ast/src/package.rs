// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Which package a declaration is in, and what each package's imports bind.
//!
//! Two packages may each declare a `Cat`. Every pass that looks a type up by
//! name asks this which one the code at hand means, from the package it sits
//! in. The driver works it out once, before desugaring; desugar, the resolver
//! and the checker all read the same table.

use std::collections::HashMap;

use crate::Span;

/// Unique identifier for a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackageId(pub u32);

/// What one package's imports bring into scope.
#[derive(Debug, Default, Clone)]
pub struct PackageImports {
    /// Package bindings, by the name they bind: `import libpkg as lp` gives
    /// `lp`.
    pub packages: HashMap<String, PackageId>,
    /// Single names, by the name they bind, with the package that declares
    /// them and the name it declares them under.
    pub names: HashMap<String, (PackageId, String)>,
}

/// Every package's files and imports. Empty outside a package build, where
/// all code is one package.
#[derive(Debug, Default, Clone)]
pub struct Packages {
    /// Each source file's package, by file id.
    pub file_package: HashMap<u16, PackageId>,
    pub imports: HashMap<PackageId, PackageImports>,
}

impl Packages {
    /// The package the code at `span` is in.
    pub fn at(&self, span: Span) -> Option<PackageId> {
        self.file_package.get(&span.file_id).copied()
    }
}
