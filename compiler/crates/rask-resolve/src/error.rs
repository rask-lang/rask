// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Resolution error types.

use rask_ast::Span;
use thiserror::Error;

/// One import offering a name, for a clash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOffer {
    /// The import as written, without `import `: `liba.*`, `libb.who as w`.
    pub written: String,
    /// The module the offered item is reached through, or None when the
    /// import binds a module itself.
    pub module: Option<String>,
    pub span: Span,
}

/// A name resolution error.
#[derive(Debug, Clone, Error)]
#[error("{kind}")]
pub struct ResolveError {
    pub kind: ResolveErrorKind,
    pub span: Span,
}

impl ResolveError {
    pub fn undefined(name: String, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::UndefinedSymbol { name, similar: None },
            span,
        }
    }

    /// A stdlib module used without importing it (structure.modules/IM1).
    /// IM1. `source` is the module the name would come from, so the message can
    /// name the import to add rather than the name that's missing one.
    pub fn module_not_imported(name: String, module: Option<String>, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::ModuleNotImported { name, module },
            span,
        }
    }

    pub fn duplicate(name: String, span: Span, previous: Span) -> Self {
        Self {
            kind: ResolveErrorKind::DuplicateDefinition { name, previous },
            span,
        }
    }

    pub fn self_misplaced(problem: &'static str, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::SelfMisplaced { problem },
            span,
        }
    }

    pub fn repeated_binding(name: String, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::RepeatedBinding { name },
            span,
        }
    }

    pub fn duplicate_test(kind: &'static str, name: String, span: Span, previous: Span) -> Self {
        Self {
            kind: ResolveErrorKind::DuplicateTest { kind, name, previous },
            span,
        }
    }

    pub fn unknown_break_target(name: String, labels: Vec<String>, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::UnknownBreakTarget { name, labels },
            span,
        }
    }

    pub fn invalid_break(label: Option<String>, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::InvalidBreak { label },
            span,
        }
    }

    pub fn break_value_from_comptime_for(span: Span) -> Self {
        Self { kind: ResolveErrorKind::BreakValueFromComptimeFor, span }
    }

    pub fn invalid_continue(label: Option<String>, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::InvalidContinue { label },
            span,
        }
    }

    pub fn invalid_return(span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::InvalidReturn,
            span,
        }
    }

    /// An import the build can't satisfy. When the manifest declares it under
    /// a `scope` this build doesn't link, say that instead — "unknown
    /// package" would send the reader looking for a typo in a name their own
    /// manifest carries (`struct.build/D4`).
    pub fn unknown_package_in_scope(path: Vec<String>, scope: Option<String>, span: Span) -> Self {
        match scope {
            Some(scope) => Self {
                kind: ResolveErrorKind::ScopedDependencyUse {
                    name: path.first().cloned().unwrap_or_default(),
                    scope,
                },
                span,
            },
            None => Self::unknown_package(path, span),
        }
    }

    pub fn undeclared_dependency(importer: String, name: String, span: Span) -> Self {
        Self { kind: ResolveErrorKind::UndeclaredDependency { importer, name }, span }
    }

    pub fn unknown_package(path: Vec<String>, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::UnknownPackage { path },
            span,
        }
    }

    /// IM8. `module` is the stdlib module the name came from when one owns it,
    /// so the message can say which import to alias instead of leaving the
    /// reader to search their import list.
    pub fn shadows_import(name: String, module: Option<String>, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::ShadowsImport { name, module },
            span,
        }
    }

    pub fn import_clash(name: String, offers: Vec<ImportOffer>, span: Span) -> Self {
        Self { kind: ResolveErrorKind::ImportClash { name, offers }, span }
    }

    pub fn no_such_stdlib_export(
        module: String,
        symbol: String,
        suggestion: Option<String>,
        span: Span,
    ) -> Self {
        Self {
            kind: ResolveErrorKind::NoSuchStdlibExport { module, symbol, suggestion },
            span,
        }
    }

    pub fn no_such_package_member(
        package: String,
        member: String,
        suggestion: Option<String>,
        span: Span,
    ) -> Self {
        Self {
            kind: ResolveErrorKind::NoSuchPackageMember { package, member, suggestion },
            span,
        }
    }

    pub fn not_in_c_header(alias: String, member: String, skipped: Option<String>, span: Span) -> Self {
        Self { kind: ResolveErrorKind::NotInCHeader { alias, member, skipped }, span }
    }

    pub fn shadows_module(name: String, module: String, imported_at: Span, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::ShadowsModule { name, module, imported_at },
            span,
        }
    }

    pub fn shadows_builtin(name: String, span: Span) -> Self {
        Self {
            kind: ResolveErrorKind::ShadowsBuiltin { name },
            span,
        }
    }

    pub fn conflicting_extern(
        name: String,
        previous: String,
        current: String,
        previous_span: Span,
        span: Span,
    ) -> Self {
        Self {
            kind: ResolveErrorKind::ConflictingExtern {
                name,
                previous,
                current,
                previous_span,
            },
            span,
        }
    }
}

/// The kind of resolution error.
#[derive(Debug, Clone, Error)]
pub enum ResolveErrorKind {
    #[error("undefined symbol: {name}")]
    UndefinedSymbol {
        name: String,
        /// A name in scope one typo away, for "did you mean".
        similar: Option<String>,
    },

    /// A stdlib module or type name used with no `import` for it (IM1).
    #[error("`{name}` is used but never imported")]
    ModuleNotImported { name: String, module: Option<String> },

    #[error("duplicate definition: {name} (previously defined at {previous:?})")]
    DuplicateDefinition { name: String, previous: Span },

    /// `self` somewhere a receiver can't be: a free function's parameter, or
    /// a method's parameter other than the first.
    #[error("`self` {problem}")]
    SelfMisplaced { problem: &'static str },

    /// One pattern or parameter list binding a name twice: `let (a, a)`.
    #[error("`{name}` is bound twice")]
    RepeatedBinding { name: String },

    /// The `else` of an `if` reads a name its condition bound. The else runs
    /// when the test failed, so the name has no value there.
    #[error("`{name}` is only bound where the test held")]
    ReadInElse { name: String },

    /// In a file without main(), a const a declaration reads stays at module
    /// level and has its value before any statement runs, so it can't read
    /// a variable a statement binds (struct.modules/PS4).
    #[error("const `{konst}` reads `{name}`, which the script sets")]
    ConstReadsScriptVariable { name: String, konst: String, reader: rask_ast::decl::ConstReader },

    /// In a file without main(), a statement binds the name of a const a
    /// declaration reads. The const isn't in the script's source order, so
    /// the script would read its own variable after it (struct.modules/PS4).
    #[error("the script binds `{konst}`, the name of a module-level const")]
    ScriptRebindsKeptConst { konst: String, reader: rask_ast::decl::ConstReader },

    /// A branch reads a name its condition bound inside an expression-form
    /// `unsafe`: `if unsafe p.q? as q { use(q) }`. `unsafe e` means
    /// `unsafe { e }`, so the `unsafe` takes the whole test and the name ends
    /// with it.
    #[error("`{name}` is bound inside the `unsafe`, so it ends there")]
    BoundInsideUnsafe { name: String, unsafe_span: Span, test: UnsafeTest },

    /// Two tests (or two benchmarks) in one file with one name. The name is
    /// how a test is picked: `-f`, the runner's report, sim's replay line.
    #[error("two {kind}s named \"{name}\"")]
    DuplicateTest { kind: &'static str, name: String, previous: Span },

    /// Two `extern "C"` declarations of one C symbol that disagree. There's a
    /// single `strlen` in the linked program, so two signatures for it can't
    /// both be right.
    #[error("`{name}` is already declared with a different signature: `{previous}` vs `{current}`")]
    ConflictingExtern {
        name: String,
        previous: String,
        current: String,
        previous_span: Span,
    },

    /// A second entry point: `main` next to an `@entry` function, or two
    /// `@entry` functions. A program starts in one place.
    #[error("two entry points: `{first}` and `{second}`")]
    TwoEntryPoints { first: String, first_span: Span, second: String },

    #[error("break outside of loop{}", label.as_ref().map(|l| format!(" (label: {})", l)).unwrap_or_default())]
    InvalidBreak { label: Option<String> },

    /// `break value` whose loop is a `comptime for`, which has no value.
    #[error("break with a value out of a comptime for")]
    BreakValueFromComptimeFor,

    #[error("`{name}` is neither a variable to break with nor a label to break to")]
    UnknownBreakTarget { name: String, labels: Vec<String> },

    #[error("continue outside of loop{}", label.as_ref().map(|l| format!(" (label: {})", l)).unwrap_or_default())]
    InvalidContinue { label: Option<String> },

    #[error("return outside of function")]
    InvalidReturn,

    /// `spawn(|| …)`, `spawn_with(v, |take x| …)` or their `Thread` /
    /// `ThreadPool` forms: a task starts with a block now (conc.async/S1–S3).
    /// `form` is how the start of the call was written — `spawn`,
    /// `Thread.spawn_with` — `receiver` the `Thread`/`ThreadPool` prefix, and
    /// `handed` the name a `spawn_with` passed in, when it was a name.
    #[error("`{form}` takes a block, not a closure")]
    SpawnTakesABlock { form: String, receiver: Option<String>, handed: Option<String> },

    #[error("unknown package: `{}`", if path.is_empty() { "<empty>".to_string() } else { path.join(".") })]
    UnknownPackage { path: Vec<String> },

    /// Dependency `importer` imports dependency `name`, which its own
    /// manifest doesn't declare (struct.build/D3b).
    #[error("`{importer}` imports `{name}`, which its rask.toml doesn't declare")]
    UndeclaredDependency { importer: String, name: String },

    #[error("`{name}` is a `scope \"{scope}\"` dependency and this build doesn't link it")]
    ScopedDependencyUse { name: String, scope: String },

    #[error("cannot define `{name}` because it shadows an imported name; consider using a different name or aliasing the import")]
    ShadowsImport { name: String, module: Option<String> },

    /// IM6/IM8: a use of a name two imports offer with different items.
    #[error("`{name}` could be any of several imports' items")]
    ImportClash { name: String, offers: Vec<ImportOffer> },

    #[error("cannot define `{name}` because it shadows a built-in; built-in types and functions cannot be redefined")]
    ShadowsBuiltin { name: String },

    /// IM8: a declaration or local named like a module the program imported.
    #[error("`{name}` already names the imported module `{module}`")]
    ShadowsModule { name: String, module: String, imported_at: Span },

    #[error("`{module}` has no `{symbol}` to import{}", suggestion.as_ref().map(|s| format!(" — did you mean `{}`?", s)).unwrap_or_default())]
    NoSuchStdlibExport {
        module: String,
        symbol: String,
        suggestion: Option<String>,
    },

    /// `pkg.member` where the package exports nothing by that name.
    #[error("package `{package}` has no public `{member}`")]
    NoSuchPackageMember {
        package: String,
        member: String,
        suggestion: Option<String>,
    },

    /// `c.member` where the imported C header's translation has no such name,
    /// and why it was skipped, when it was.
    #[error("`{alias}.{member}` isn't in the imported header")]
    NotInCHeader {
        alias: String,
        member: String,
        skipped: Option<String>,
    },
}

/// The kind of test whose binding an expression-form `unsafe` swallowed,
/// which decides the fix: `(unsafe …)? as x` or `(unsafe …) is P(x)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsafeTest {
    /// `e? as x`
    Present,
    /// `e is P(x)`
    Pattern,
}
