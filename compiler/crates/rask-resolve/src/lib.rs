// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Name resolution for the Rask language.
//!
//! This crate resolves all identifiers in the AST to their declarations,
//! producing a mapping from AST NodeIds to SymbolIds.

mod error;
mod scope;
mod symbol;
mod resolver;
pub mod package;
pub mod capabilities;
pub mod semver;
pub mod features;
#[cfg(not(target_arch = "wasm32"))]
pub mod lockfile;
#[cfg(not(target_arch = "wasm32"))]
pub mod registry;
#[cfg(not(target_arch = "wasm32"))]
pub mod cache;
#[cfg(not(target_arch = "wasm32"))]
pub mod tarball;
#[cfg(not(target_arch = "wasm32"))]
pub mod advisory;
#[cfg(not(target_arch = "wasm32"))]
pub mod signing;
mod diagnostic;

pub use error::{ResolveError, ResolveErrorKind};
pub use scope::{Scope, ScopeId, ScopeKind};
pub use symbol::{Symbol, SymbolId, SymbolKind, SymbolTable, BuiltinFunctionKind, BuiltinTypeKind};
pub use symbol::{is_builtin_type, is_reserved_builtin_fn, is_always_in_scope};
pub use resolver::Resolver;
pub use package::{ImportIndex, Package, PackageId, PackageRegistry, PackageError, SourceFile};
#[cfg(not(target_arch = "wasm32"))]
pub use lockfile::LockFile;

use rask_ast::decl::Decl;
use rask_ast::{NodeId, Span};
use std::collections::{HashMap, HashSet};

/// True when `name` names a builtin stdlib module.
///
/// Asks `BuiltinModuleKind` rather than consulting a second list of names — the
/// list this replaced had drifted, missing `env` and `thread`.
pub fn is_builtin_module(name: &str) -> bool {
    symbol::BuiltinModuleKind::from_name(name).is_some()
}

pub use rask_ast::package::PackageImports;

/// The result of name resolution.
#[derive(Debug, Default)]
pub struct ResolvedProgram {
    /// All symbols declared in the program.
    pub symbols: SymbolTable,
    /// Mapping from AST nodes (identifier usages) to their resolved symbols.
    pub resolutions: HashMap<NodeId, SymbolId>,
    /// The symbol each top-level function declaration got, by the
    /// declaration's id. Names aren't unique — the stdlib's stubs and bodies
    /// both declare `Wrapping` — so this is the only reliable way back.
    pub decl_symbols: HashMap<NodeId, SymbolId>,
    /// The symbols a body declares, by the `ensure` statement's or the
    /// closure's id: `x` in `ensure { let x = c; x.close() }`, a closure's
    /// parameters and locals. Symbol ids are handed out in order, so they
    /// are the ones made while resolving the body; a name the body reads
    /// that resolves outside the range comes from around it.
    pub body_locals: HashMap<NodeId, std::ops::Range<u32>>,
    /// The symbols a pattern binds, as a range like `body_locals`: `x` and
    /// `y` in `Pair(x, y)` by the pattern's id, `b` in `o? as b` by the
    /// test's.
    pub pattern_bindings: HashMap<NodeId, std::ops::Range<u32>>,
    /// The variable a `let` or `mut` statement declares, or a `discard`
    /// names, by the statement's id. Kept apart from `resolutions`, which
    /// holds reads.
    pub statement_symbols: HashMap<NodeId, SymbolId>,
    /// Which package each source file belongs to, by file id.
    ///
    /// A span carries its file id and every package owns a set of them, so this
    /// answers "which package wrote this?" for any declaration — which is what
    /// `type.generics/XC1` needs and what the merged decl list drops. Empty
    /// outside a package build.
    pub file_packages: HashMap<u16, PackageId>,
    /// Each package's name, for messages and the checks that compare
    /// packages by name. Empty outside a package build.
    pub package_names: HashMap<PackageId, String>,
    /// How the root package's imports spell each dependency (`libpkg`,
    /// `pa.sub`): the name a message puts in front of one of its types.
    /// The root itself is absent. Empty outside a package build.
    pub dependency_paths: HashMap<PackageId, String>,
    /// What each package's imports bring into scope: the packages it binds
    /// (`import libpkg`) and the single names it binds (`import libpkg.Cat`,
    /// globs expanded). The checker reads this to see a dependency's types by
    /// their written names. Empty outside a package build.
    pub package_imports: HashMap<PackageId, PackageImports>,
    /// XC4: every package each package can see, transitively, including itself.
    ///
    /// A conformance is visible to a package iff the package that declares it is
    /// in *that* package's dependency graph — not the build's. So `liba` keeps
    /// using its own `Labeled` for `Doc` even when the program linking it also
    /// pulls in `libb`'s. Empty outside a package build.
    pub package_deps: HashMap<String, HashSet<String>>,
    /// The symbol each dependency function and const links under, by its
    /// `Decl` id: `libpkg.helper` (see the resolver's `dependency_symbol`).
    /// Each package keeps its own spellings, so the name alone doesn't say
    /// which declaration it is.
    pub link_symbols: HashMap<NodeId, String>,
    /// The symbols a function's `comptime` parameters bind in its body: `N`
    /// in `get<comptime N: usize>`, or in an `extend Buf<comptime N>`
    /// method. A template instance writes the number in where a name
    /// resolves to one of these, and nowhere else: a local `N` is another
    /// symbol.
    pub comptime_params: HashSet<SymbolId>,
    /// The process entry point, by `FnDecl` id: the program's `main` (or
    /// `@entry` function), else a local sub-package's in a `src/` layout. A
    /// dependency's own `main` is an ordinary function.
    pub entry: Option<NodeId>,
    /// Names a `field: Type` pattern declared tentatively, by symbol.
    ///
    /// In `Cash(amount: i32)` the colon could mean a rename or a type test,
    /// and the resolver can't tell which: that depends on `amount`'s type.
    /// It declares `amount` so an arm body that uses it still resolves, and
    /// the checker, which does know, either binds `amount` itself or reports
    /// a use of a name nothing bound.
    pub field_type_pattern_names: HashMap<SymbolId, FieldTypePattern>,
    /// Patterns whose name binds over a module constant of the package that
    /// wrote them, by pattern id: `limit => …` with a `const limit` in
    /// scope. The checker reports one in a `match` arm or an `is` test
    /// (E0991), where the writer meant to compare.
    pub patterns_hiding_constants: HashSet<NodeId>,
    /// The program's `let`/`mut` bindings nothing reads, in source order
    /// (tool.warnings/W3). Warnings, so they ride on a successful resolve.
    pub unused_locals: Vec<UnusedLocal>,
    /// The program's imports nothing refers to (tool.warnings/W1).
    pub unused_imports: Vec<UnusedImport>,
    /// The program's glob imports, `import pkg.*` (modules/IM6).
    pub glob_imports: Vec<GlobImport>,
    /// Each `extend` block's type parameters, by the block's declaration id,
    /// for `ImplDecl::header_params`. Which header words are parameters
    /// depends on what's in scope where the block is written, which only the
    /// resolver knows.
    pub extend_header_params: HashMap<NodeId, Vec<String>>,
}

/// A `let`/`mut` binding nothing reads.
#[derive(Debug, Clone)]
pub struct UnusedLocal {
    pub name: String,
    /// The name where it's bound.
    pub span: Span,
}

/// One of the program's imports, for the unused-import warning.
#[derive(Debug, Clone)]
pub(crate) struct ProgramImport {
    /// The name it binds: the alias, or the path's last segment.
    pub binding: String,
    pub span: Span,
    /// The member's own span in `import pkg.{A, B}`.
    pub member_span: Option<Span>,
    /// The package the import is written in.
    pub package: Option<PackageId>,
}

/// An `import pkg.*` in the program's own files.
#[derive(Debug, Clone)]
pub struct GlobImport {
    /// The package or module the glob opens, `math` in `import math.*`.
    pub path: Vec<String>,
    pub span: Span,
}

/// An import whose name nothing in its package uses.
#[derive(Debug, Clone)]
pub struct UnusedImport {
    /// The name the import binds: the alias, or the path's last segment.
    pub name: String,
    /// The `import` line.
    pub span: Span,
    /// The member's own span when the import is one of a group,
    /// `import pkg.{A, B}`. Removing it means editing the braces.
    pub member_span: Option<Span>,
}

/// `field: ty` in the pattern `pattern(…)`, where `ty` names a type.
#[derive(Debug, Clone)]
pub struct FieldTypePattern {
    pub pattern: String,
    pub field: String,
    pub ty: String,
}

/// What [`resolve`] works on.
#[derive(Clone, Copy)]
pub struct ResolveInput<'a> {
    /// The program: one file, or every file of a package merged.
    pub decls: &'a [Decl],
    /// The stdlib's own bodies, resolved alongside the program. They're
    /// compiled into every program, so their names have to bind for anything
    /// downstream to know what a call inside them refers to (#425). Empty
    /// when only the program's own names matter. To resolve a stdlib file by
    /// itself, put it here and leave `decls` empty.
    pub stdlib: &'a [Decl],
    /// For a package build. Other packages' exports and types come from here.
    pub package: Option<PackageBuild<'a>>,
}

/// What a package build tells resolve beyond the merged declarations.
#[derive(Clone, Copy)]
pub struct PackageBuild<'a> {
    /// Every package in the build.
    pub registry: &'a PackageRegistry,
    /// The one `decls` is.
    pub id: PackageId,
    /// Per package, the import bindings a reference went through when the
    /// driver rewrote references to a dependency's merged names before
    /// resolve (`libpkg.greet` → `greet_libpkg` uses `libpkg`; an imported
    /// `Dog` → `Dog_libpkg` uses `Dog`). Those uses no longer show here.
    pub written_uses: &'a HashMap<PackageId, HashSet<String>>,
    /// Declarations template expansion wrote out for an instance. A
    /// dependency's template written out for the root's type names that
    /// type (`fill<Session>` builds a `Session`), so a copy sees the root's
    /// names. Its template was resolved as written, where it couldn't.
    pub instances: &'a HashSet<NodeId>,
}

/// Resolve every name in a program.
pub fn resolve(input: ResolveInput) -> Result<ResolvedProgram, Vec<ResolveError>> {
    Resolver::resolve(input)
}

