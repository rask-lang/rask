// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The name resolver implementation.

use rask_ast::ty::TypeExpr;
use std::collections::{HashMap, HashSet};
use rask_ast::decl::{Decl, DeclKind, ScriptConst, FnDecl, StructDecl, EnumDecl, InterfaceDecl, ImplDecl, ImportDecl, ExportDecl, TypeParam, UnionDecl};
use rask_ast::stmt::{ForBinding, Stmt, StmtKind};
use rask_ast::expr::{BinOp, Expr, ExprKind, Pattern, PatternKind, UnaryOp};
use rask_ast::{NodeId, Span};

use crate::error::{ImportOffer, ResolveError, ResolveErrorKind, UnsafeTest};
use crate::scope::{ScopeId, ScopeTree, ScopeKind};
use crate::symbol::{BuiltinModuleKind, SymbolTable, SymbolId, SymbolKind};
use crate::package::PackageId;
use crate::ResolvedProgram;

/// `main`, or a function marked `@entry`.
fn is_entry(f: &FnDecl) -> bool {
    f.name == "main" || f.attrs.iter().any(|a| a.is("entry"))
}

/// Levenshtein distance, for "did you mean" on a misspelled import.
fn edit_distance(a: &str, b: &str) -> usize {
    let b_len = b.chars().count();
    if a.is_empty() {
        return b_len;
    }
    if b.is_empty() {
        return a.chars().count();
    }
    let mut prev: Vec<usize> = (0..=b_len).collect();
    let mut curr = vec![0; b_len + 1];
    for (i, a_ch) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, b_ch) in b.chars().enumerate() {
            let cost = if a_ch == b_ch { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_len]
}

/// The candidate a misspelled `symbol` most likely meant, if any is close.
fn nearest_name<'a>(symbol: &str, candidates: impl Iterator<Item = &'a str>) -> Option<String> {
    let lower = symbol.to_lowercase();
    let mut best: Option<(usize, &str)> = None;
    for cand in candidates.filter(|c| *c != symbol) {
        // A renamed symbol often keeps its start (`Rng` → `Random`), which
        // edit distance alone scores badly on short names.
        let shares_start = {
            let c = cand.to_lowercase();
            lower.len() >= 2 && (c.starts_with(&lower) || lower.starts_with(&c))
        };
        let d = if shares_start { 0 } else { edit_distance(symbol, cand) };
        if best.map_or(true, |(bd, _)| d < bd) {
            best = Some((d, cand));
        }
    }
    best.filter(|(d, _)| *d <= symbol.chars().count() / 2 + 1)
        .map(|(_, name)| name.to_string())
}

/// One item an import offers under a name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ImportItem {
    /// A dependency's public declaration.
    Package(SymbolId),
    /// A stdlib module's member: module, member.
    Stdlib(String, String),
    /// A dependency or one of its modules, bound whole.
    PackageModule(PackageId),
    /// A stdlib module, bound whole.
    StdlibModule(String),
}

mod script_consts;
pub use script_consts::place_script_consts;

/// Why a name that reads as bound isn't visible where it's read.
#[derive(Debug, Clone, Copy)]
enum Hidden {
    /// Bound by the condition of the `if` whose `else` this is.
    ReadInElse,
    /// Bound inside an expression-form `unsafe` in the condition.
    InsideUnsafe { unsafe_span: Span, test: UnsafeTest },
    /// Bound by a statement of a script, read by a const the script keeps
    /// at module level (`Resolver::kept_const`).
    SetByScript,
}


/// What an imported name binds to in one package.
#[derive(Debug, Clone)]
enum ImportPick {
    Bind(ImportItem),
    Clash(Vec<ImportOffer>),
}

pub struct Resolver {
    symbols: SymbolTable,
    decl_symbols: HashMap<NodeId, SymbolId>,
    body_locals: HashMap<NodeId, std::ops::Range<u32>>,
    pattern_bindings: HashMap<NodeId, std::ops::Range<u32>>,
    statement_symbols: HashMap<NodeId, SymbolId>,
    scopes: ScopeTree,
    resolutions: HashMap<NodeId, SymbolId>,
    errors: Vec<ResolveError>,
    /// Names `field: Type` patterns declared in case the learner meant a
    /// rename. See `ResolvedProgram::field_type_pattern_names`.
    field_type_pattern_names: HashMap<SymbolId, crate::FieldTypePattern>,
    /// See `ResolvedProgram::patterns_hiding_constants`.
    patterns_hiding_constants: HashSet<NodeId>,
    current_package: Option<PackageId>,
    /// The package whose code is being resolved (`None` outside one); unset
    /// in a template's copy, which belongs to whoever reached it.
    code_package: Option<Option<PackageId>>,
    /// `ResolveInput::copies`.
    instances: HashSet<NodeId>,
    /// Each extern's C symbol, against the first declaration of it. Two
    /// packages' externs have names of their own and still link one symbol,
    /// so they have to agree on its signature.
    extern_symbols: HashMap<String, SymbolId>,
    /// What an import path names, and from which package each file imports.
    import_index: crate::ImportIndex,
    file_package_ids: HashMap<u16, PackageId>,
    /// Per C header package, the names it leaves to another declaration of
    /// their C symbol, and that symbol (struct.c-interop/CI4).
    c_overrides: HashMap<PackageId, HashMap<String, String>>,
    /// Per C header package, what its translation skipped, and why.
    c_skipped: HashMap<PackageId, HashMap<String, String>>,
    /// Each dependency's top-level scope, where its functions, externs and
    /// imports are bound. Two packages may each declare `helper`.
    package_scopes: HashMap<PackageId, ScopeId>,
    /// What a dependency's link symbols start with: its import key, made
    /// unique.
    symbol_prefixes: HashMap<PackageId, String>,
    /// Packages from outside the project, whose `main` is never the entry.
    external_packages: HashSet<PackageId>,
    /// The root package declares the entry point itself.
    root_has_entry: bool,
    /// See `ResolvedProgram::link_symbols`.
    link_symbols: HashMap<NodeId, String>,
    /// See `ResolvedProgram::comptime_params`.
    comptime_params: HashSet<SymbolId>,
    /// See `ResolvedProgram::entry`; with its name and span, to point at
    /// it when a second entry turns up.
    entry: Option<(NodeId, String, Span)>,
    /// What each package's imports bound, by the package's top-level scope.
    /// One package's imports are nothing to another's code (#2451).
    imported_symbols: HashMap<ScopeId, HashSet<String>>,
    /// Packages the manifest declares under a `scope` this build doesn't
    /// link, name -> scope. Read when an import fails, so the error says why
    /// the package isn't here instead of "not found" (`struct.build/D4`).
    unlinked_scopes: HashMap<String, String>,
    /// Names an import would have bound had it found its package. The import
    /// already reported the mistake, so a use of the name isn't a second one.
    failed_imports: HashSet<String>,
    /// The subset of `imported_symbols` an import brought in as a *type* — a
    /// module name, a companion type, an enum's own name, a selective type
    /// import.
    ///
    /// IM8 asks this rather than `imported_symbols`, which also holds enum
    /// variant names. A variant's name is `JsonError.ParseError`; a program
    /// declaring its own `ParseError` isn't shadowing anything a reader could
    /// confuse it with, and two suite files exist to assert exactly that a match
    /// resolves against the scrutinee's own enum. Both failed IM8 otherwise, and
    /// the message named the wrong module for it — `string` also has a
    /// `ParseError`, and that's the one the owner lookup found.
    imported_type_names: HashMap<ScopeId, HashSet<String>>,
    /// What each imported name in a package's scope binds to, decided once
    /// the package's declarations and imports are all known (modules/IM6,
    /// IM8). A name the package declares has no entry: that wins over globs.
    import_picks: HashMap<(ScopeId, String), ImportPick>,
    /// Names whose clash has been reported, so each is reported at its first
    /// use only.
    reported_import_clashes: HashSet<(ScopeId, String)>,
    /// Type-parameter names in scope, innermost frame last.
    ///
    /// IM1's annotation check reads type strings by name, and a type parameter
    /// is spelled exactly like a type — so `func convert<Input, Output>(…)` had
    /// its `Output` reported as needing `import os.Output`, which is the very
    /// collision #915 exists to make the parameter win. Only *comptime* type
    /// params get scope symbols, so `self.scopes` can't answer this.
    type_param_scopes: Vec<HashSet<String>>,
    /// Names already reported as needing an import (IM1).
    ///
    /// One missing import is one fact about one name, and a program using
    /// `Duration` forty times without importing it doesn't need forty errors —
    /// the first one carries the whole answer, and the other thirty-nine bury it.
    reported_missing_imports: HashSet<String>,
    lazy_imports: HashMap<String, Vec<String>>,
    /// Maps struct/enum base names to their type params (for extend blocks)
    /// Each struct's and enum's type parameters, by its symbol, for the
    /// `extend` blocks written on it.
    type_param_map: HashMap<SymbolId, Vec<TypeParam>>,
    /// Each `extend` block's type parameters, by the block's declaration id
    /// (`header_params`).
    extend_header_params: HashMap<NodeId, Vec<String>>,
    /// Public symbols exported by each external package.
    package_exports: HashMap<PackageId, HashMap<String, SymbolId>>,
    /// What each package's imports bind (`ResolvedProgram::package_imports`).
    package_imports: HashMap<PackageId, crate::PackageImports>,
    dependency_paths: HashMap<PackageId, String>,
    /// When true, declarations can shadow builtin names without E0209.
    stdlib_mode: bool,
    /// The stdlib's top-level declarations not marked `public`. Program code
    /// can't see them; the stdlib's own bodies and its template copies can.
    /// Each stdlib file's own scope, keyed by file id: its private
    /// declarations and its imports. Public stdlib declarations go in the
    /// global scope, which this one's parent is, so two files can each keep
    /// a private `Target` without either meaning the other's (#2944).
    stdlib_file_scopes: HashMap<u16, ScopeId>,
    /// Symbols defined during stdlib_mode — imports may override these.
    stdlib_symbols: HashSet<SymbolId>,
    /// What a program's `import <stdlib module>.<Type>` bound. Such a symbol
    /// is a struct or enum like the program's own, so its kind can't say whose
    /// type the name is (`import thread.Thread`).
    stdlib_imports: HashSet<SymbolId>,
    /// The stdlib's own structs and enums by name, so `io.IoError` names the
    /// stdlib's even when the program declares an `IoError` of its own.
    stdlib_types: HashMap<String, SymbolId>,
    /// A module symbol per stdlib module a stdlib body names through its
    /// namespace struct (`os.Command`), made on first use.
    stdlib_module_symbols: HashMap<String, SymbolId>,
    /// `memory.Heap`, `sync.Shared`: one symbol per compiler-provided type a
    /// module brings, for the qualified spelling to resolve to. Not in any
    /// scope; `import sync.Shared` binds its own.
    module_builtin_types: HashMap<(&'static str, &'static str), SymbolId>,
    /// Public stdlib functions registered from the stubs, by declaration. When the stdlib's
    /// own body for one is declared it takes this symbol rather than a second
    /// one: calls resolve to the stub's, and two symbols for one function left
    /// its type parameters filed under the one nobody calls.
    stub_functions: HashMap<NodeId, SymbolId>,
    /// Enums (and their variants) the compiler puts in scope itself: the
    /// prelude's, and the ones a module import carries. Span (0,0) used to
    /// stand in for this, which was wrong the moment anything else synthesised
    /// a symbol — a dependency's `public enum Colour` is recorded as an export
    /// with no span, so declaring it was reported as shadowing a built-in
    /// type that doesn't exist (#1126).
    builtin_enums: HashSet<SymbolId>,
    /// The program's `let`/`mut` bindings, for the unused-variable warning
    /// (tool.warnings/W3). The stdlib's aren't recorded.
    local_bindings: Vec<SymbolId>,
    /// Plain-name assignment targets (`x = 2`): a resolution that writes
    /// the binding without reading it.
    write_only: HashSet<NodeId>,
    /// Bindings a `discard` names: giving a value up is using it.
    discarded: HashSet<SymbolId>,
    /// The function being resolved says `@allow(unused_variable)`.
    allow_unused_variable: bool,
    /// The program's imports, for the unused-import warning
    /// (tool.warnings/W1).
    program_imports: Vec<crate::ProgramImport>,
    glob_imports: Vec<crate::GlobImport>,
    /// Each name the program's code refers to, with the package the
    /// reference is in. An import counts as used when its package names it.
    /// Package-wide rather than per file, because that's how far an import
    /// reaches in the resolver: a warning that says "remove this" must never
    /// be wrong about the build still compiling afterwards.
    used_names: HashSet<(Option<crate::PackageId>, String)>,
    /// Names that read as bound but aren't visible, one frame per enclosing
    /// branch, innermost last. A frame holds the names an enclosing `if`
    /// condition bound while its `else` branch is resolved, or the names a
    /// condition bound inside an expression-form `unsafe` while the branch
    /// it guards is resolved. Reading one gets an error that says why
    /// rather than "undefined symbol"; the innermost frame naming it wins.
    hidden_names: Vec<Vec<(String, Hidden)>>,
    /// The script's module-level const being resolved, and what keeps it
    /// there, for `Hidden::SetByScript`.
    kept_const: Option<(String, rask_ast::decl::ConstReader)>,
    /// Consts named as array lengths (`[i64; N]`), which aren't expressions
    /// and so get no entry in `resolutions`. Read by `place_script_consts`.
    pub(crate) length_reads: HashSet<SymbolId>,
}

impl Resolver {
    pub fn new() -> Self {
        let mut resolver = Self {
            symbols: SymbolTable::new(),
            decl_symbols: HashMap::new(),
            body_locals: HashMap::new(),
            pattern_bindings: HashMap::new(),
            statement_symbols: HashMap::new(),
            patterns_hiding_constants: HashSet::new(),
            scopes: ScopeTree::new(),
            resolutions: HashMap::new(),
            errors: Vec::new(),
            field_type_pattern_names: HashMap::new(),
            current_package: None,
            code_package: None,
            instances: HashSet::new(),
            import_index: crate::ImportIndex::default(),
            extern_symbols: HashMap::new(),
            file_package_ids: HashMap::new(),
            c_overrides: HashMap::new(),
            c_skipped: HashMap::new(),
            package_scopes: HashMap::new(),
            symbol_prefixes: HashMap::new(),
            external_packages: HashSet::new(),
            root_has_entry: false,
            link_symbols: HashMap::new(),
            comptime_params: HashSet::new(),
            entry: None,
            imported_symbols: HashMap::new(),
            unlinked_scopes: HashMap::new(),
            failed_imports: HashSet::new(),
            imported_type_names: HashMap::new(),
            import_picks: HashMap::new(),
            reported_import_clashes: HashSet::new(),
            type_param_scopes: Vec::new(),
            reported_missing_imports: HashSet::new(),
            lazy_imports: HashMap::new(),
            type_param_map: HashMap::new(),
            extend_header_params: HashMap::new(),
            package_exports: HashMap::new(),
            package_imports: HashMap::new(),
            dependency_paths: HashMap::new(),
            stdlib_mode: false,
            stdlib_file_scopes: HashMap::new(),
            stdlib_symbols: HashSet::new(),
            stdlib_imports: HashSet::new(),
            stdlib_types: HashMap::new(),
            stdlib_module_symbols: HashMap::new(),
            module_builtin_types: HashMap::new(),
            stub_functions: HashMap::new(),
            builtin_enums: HashSet::new(),
            local_bindings: Vec::new(),
            write_only: HashSet::new(),
            discarded: HashSet::new(),
            allow_unused_variable: false,
            program_imports: Vec::new(),
            glob_imports: Vec::new(),
            used_names: HashSet::new(),
            hidden_names: Vec::new(),
            kept_const: None,
            length_reads: HashSet::new(),
        };

        resolver.register_builtins();
        resolver
    }

    fn register_builtins(&mut self) {
        use crate::symbol::BuiltinTypeKind;

        for entry in crate::symbol::BUILTIN_FUNCTIONS {
            let sym_id = self.symbols.insert(
                entry.name.to_string(),
                SymbolKind::BuiltinFunction { builtin: entry.kind, decl: None },
                None,
                Span::new(0, 0),
                true,
            );
            let _ = self.scopes.define(entry.name.to_string(), sym_id, Span::new(0, 0));
        }

        // BI1's set only. A builtin type that belongs to a module is reached
        // through it (`memory.Rack`) or named in the import (`import sync.Mutex`).
        for entry in crate::symbol::BUILTIN_TYPES.iter().filter(|t| t.module.is_none()) {
            let sym_id = self.symbols.insert(
                entry.name.to_string(),
                SymbolKind::BuiltinType { builtin: entry.kind },
                None,
                Span::new(0, 0),
                true,
            );
            let _ = self.scopes.define(entry.name.to_string(), sym_id, Span::new(0, 0));
        }

        for entry in crate::symbol::BUILTIN_TYPES {
            let Some(module) = entry.module else { continue };
            let sym_id = self.symbols.insert(
                entry.name.to_string(),
                SymbolKind::BuiltinType { builtin: entry.kind },
                None,
                Span::new(0, 0),
                true,
            );
            self.module_builtin_types.insert((module, entry.name), sym_id);
        }

        // Primitive types — always in scope so stdlib stubs and user code
        // can reference them in casts (`as u16`) and type annotations.
        let primitives = [
            "u8", "u16", "u32", "u64", "u128", "usize",
            "i8", "i16", "i32", "i64", "i128", "isize",
            "f32", "f64", "bool", "char",
        ];
        for name in primitives {
            let sym_id = self.symbols.insert(
                name.to_string(),
                SymbolKind::BuiltinType { builtin: BuiltinTypeKind::Primitive },
                None,
                Span::new(0, 0),
                true,
            );
            let _ = self.scopes.define(name.to_string(), sym_id, Span::new(0, 0));
        }

        // `StringBuilder` used to be registered here too, on the grounds that
        // it's the recommended idiom for building strings in loops
        // (canonical-patterns) and so "can't hide behind an import". No spec
        // says that, and IM1 doesn't make an exception for it — BI1's set is
        // closed. It needs `import string.StringBuilder` like any other stdlib
        // type, which is what `strings.Builder` costs in Go.

        self.register_builtin_enum("Option", &["Some", "None"]);
        self.register_builtin_enum("Result", &["Ok", "Err"]);
        // Comparison results and atomic memory orderings share one enum.
        self.register_builtin_enum("Ordering", rask_stdlib::ORDERING_VARIANTS);
        // Domain-specific enums (Method, JsonValue, JsonError, HttpError)
        // are registered when their module is imported — see resolve_import().

        // Stdlib modules, domain types, and domain enums are NOT registered
        // in the global scope — they require explicit `import` statements.
        // See resolve_import() for how they enter scope.

        // Top-level stdlib stub functions (e.g. async.rk's `cancelled`) are
        // auto-registered.
        // The pipeline sometimes runs the resolver without stdlib_decls
        // (single-file `rask check`), and these names are spec-required to
        // be in scope.
        // Skip names already claimed by hardcoded builtins above so println,
        // print, format, etc. keep their BuiltinFunction symbol kind.
        let stub_reg = rask_stdlib::StubRegistry::load();
        // Only the public ones: a private helper is its own file's, declared
        // in that file's scope with the stdlib's bodies. Two files may keep a
        // helper of one name, and pre-binding the name here handed both files
        // the first one's symbol (#2944).
        for f in stub_reg.functions().iter().filter(|f| f.is_pub) {
            if let Some(bound) = self.scopes.lookup(&f.name) {
                // A builtin the stdlib declares with a body: the symbol the
                // name already has is that declaration's.
                if let Some(SymbolKind::BuiltinFunction { decl, .. }) =
                    self.symbols.get_mut(bound).map(|s| &mut s.kind)
                {
                    *decl = Some(f.fn_id);
                }
                continue;
            }
            let ret_ty = if f.ret_ty == TypeExpr::Unit { None } else { Some(f.ret_ty.clone()) };
            // A symbol per declared parameter, so the signature has an arity and
            // the parameter types the checker unifies arguments against.
            //
            // This was `vec![]`, which made every stdlib function look nullary.
            // Nothing could bind a signature's type parameter from an argument:
            // `spawn(f: func() -> T) -> Handle<T>` came out as
            // `Fn { params: [], ret: Handle<T> }`, so the closure had nothing
            // to unify with, `T` stayed an inference variable through to MIR, and
            // the join's payload was whatever a fallback invented — i64, always,
            // whatever the task returned (#963).
            //
            // Inserted into the symbol table but deliberately not defined in any
            // scope: they exist to be read through the function's own symbol, not
            // to be named.
            //
            // Giving them modes also switches on `check_call_annotations` for
            // stdlib calls, which was a no-op while the list was empty. No
            // existing call site changes — `drop` is the only `public func` stub
            // with a mode and the checker handles it before that point — but a
            // stub added later with a `mutate` parameter will start enforcing.
            let param_syms: Vec<SymbolId> = f
                .params
                .iter()
                .zip(f.param_modes.iter().copied().chain(std::iter::repeat(
                    rask_stdlib::StubParamMode::default(),
                )))
                .map(|((pname, pty), mode)| {
                    self.symbols.insert(
                        pname.clone(),
                        SymbolKind::Parameter {
                            is_take: mode.is_take,
                            is_mutate: mode.is_mutate,
                            is_deleting: mode.is_deleting,
                        },
                        Some(pty.clone()),
                        Span::new(0, 0),
                        false,
                    )
                })
                .collect();
            let sym_id = self.symbols.insert(
                f.name.clone(),
                SymbolKind::Function {
                    params: param_syms,
                    ret_ty,
                    is_unsafe: false,
                    decl: f.fn_id,
                },
                None,
                Span::new(0, 0),
                true,
            );
            let _ = self.scopes.define(f.name.clone(), sym_id, Span::new(0, 0));
            self.stub_functions.insert(f.fn_id, sym_id);
            self.decl_symbols.insert(f.decl_id, sym_id);
            // These come from the stubs, so a stdlib file importing one of them
            // (`import async.cancelled`) is replacing its own symbol, not
            // shadowing a user import. Without this, `rask test` — the one entry
            // point that resolves stdlib bodies — reported such a name shadowing
            // an import that doesn't exist (#507).
            self.stdlib_symbols.insert(sym_id);
        }

    }

    /// `name` is a struct or enum the program declares, not the stdlib's
    /// type of that name. A program's own `Thread<T>` with a static `spawn`
    /// was told "`Thread.spawn` takes a block" (#2936). `import thread.Thread`
    /// binds a struct symbol too, so the stdlib's imports are ruled out by id.
    fn names_program_type(&self, name: &str) -> bool {
        self.scopes
            .lookup(name)
            .filter(|id| !self.stdlib_symbols.contains(id) && !self.stdlib_imports.contains(id))
            .and_then(|id| self.symbols.get(id))
            .is_some_and(|sym| matches!(sym.kind, SymbolKind::Struct { .. } | SymbolKind::Enum { .. }))
    }

    /// The name `spawn_with(name, …)` handed its task, for E0915's fix.
    fn handed_to_spawn_with(form: &str, args: &[rask_ast::expr::CallArg]) -> Option<String> {
        if form != "spawn_with" {
            return None;
        }
        args.first().and_then(|a| a.expr.name()).map(str::to_string)
    }

    fn register_builtin_enum(&mut self, name: &str, variants: &[&str]) {
        let enum_sym_id = self.symbols.insert(
            name.to_string(),
            SymbolKind::Enum { variants: vec![] },
            None,
            Span::new(0, 0),
            true,
        );
        let _ = self.scopes.define(name.to_string(), enum_sym_id, Span::new(0, 0));
        self.builtin_enums.insert(enum_sym_id);

        let mut variant_syms = Vec::new();
        for variant_name in variants {
            let variant_sym_id = self.symbols.insert(
                variant_name.to_string(),
                SymbolKind::EnumVariant { enum_id: enum_sym_id },
                None,
                Span::new(0, 0),
                true,
            );
            let _ = self.scopes.define(variant_name.to_string(), variant_sym_id, Span::new(0, 0));
            self.builtin_enums.insert(variant_sym_id);
            variant_syms.push((variant_name.to_string(), variant_sym_id));
        }

        if let Some(sym) = self.symbols.get_mut(enum_sym_id) {
            sym.kind = SymbolKind::Enum { variants: variant_syms };
        }
    }

    /// `import async` and `import core` carry two built-in functions with them.
    ///
    /// A module import binds the module and nothing else — `import time` gives
    /// `time.Duration`, not a bare `Duration` (struct.modules/IM1). This used to
    /// register every type and enum the module exports directly into scope,
    /// which made the two import forms mean the same thing: `import time` and
    /// `import time.Duration` both ended with a bare `Duration`, so naming the
    /// type bought nothing. It also meant `import http` quietly reserved all
    /// nine of `Method`…`HttpClient`, so a program with its own `Response` got
    /// "already in scope from `http`" for a name it never asked for — and adding
    /// a type to a stdlib module broke every program that had one by that name.
    /// The module symbol a stdlib body's `os.Type` resolves its head to.
    fn stdlib_module_symbol(&mut self, module: BuiltinModuleKind, span: Span) -> SymbolId {
        if let Some(&id) = self.stdlib_module_symbols.get(module.name()) {
            return id;
        }
        let id = self.symbols.insert(module.name().to_string(), SymbolKind::BuiltinModule { module }, None, span, false);
        self.stdlib_symbols.insert(id);
        self.stdlib_module_symbols.insert(module.name().to_string(), id);
        id
    }

    fn register_module_functions(&mut self, module: BuiltinModuleKind, span: Span) {
        use crate::symbol::BuiltinFunctionKind;

        // `transmute` is an always-available built-in (struct.modules/BF1), so
        // this only settles which symbol kind the name carries — it is not what
        // makes it resolve.
        let functions: &[(&str, BuiltinFunctionKind)] = match module {
            BuiltinModuleKind::CORE => &[("transmute", BuiltinFunctionKind::Transmute)],
            _ => &[],
        };

        for (name, builtin) in functions {
            if self.scopes.lookup(name).is_some() {
                continue;
            }
            let sym_id = self.symbols.insert(
                name.to_string(),
                SymbolKind::BuiltinFunction { builtin: *builtin, decl: None },
                None,
                span,
                false,
            );
            let _ = self.scopes.define(name.to_string(), sym_id, span);
        }
    }

    /// The function `module.name` means when the module exports `name` as a
    /// free function rather than as a member of its namespace —
    /// `async.cancelled`.
    ///
    /// Looked up in the global scope, not the current one: a local
    /// `cancelled` in the caller is not what `async.cancelled` names.
    fn module_free_function(&self, module: &str, name: &str) -> Option<SymbolId> {
        if !rask_stdlib::modules::exports(module).functions.iter().any(|f| f == name) {
            return None;
        }
        let sym = *self.scopes.get(ScopeId::GLOBAL)?.bindings.get(name)?;
        match self.symbols.get(sym)?.kind {
            SymbolKind::BuiltinFunction { .. } | SymbolKind::Function { .. } => Some(sym),
            _ => None,
        }
    }

    /// The type stdlib module `module` exports as `name`: the stdlib's own
    /// declaration, never a program type of the same name. A type the
    /// compiler provides with no declaration (`sync.Shared`) is its builtin
    /// symbol, the same table `import sync.Shared` reads (#2497).
    fn module_type(&self, module: &str, name: &str) -> Option<SymbolId> {
        let declared = rask_stdlib::modules::exports(module)
            .exports_type(name)
            .then(|| self.stdlib_types.get(name).copied())
            .flatten();
        declared.or_else(|| self.module_builtin_types.get(&(module, name)).copied())
    }

    /// Everything a stdlib module offers under a selective import — its types,
    /// its enums, and any function that comes into scope with it. Module
    /// functions (`fs.read_text`) are added separately from the stdlib registry.
    ///
    /// Read off the module's own `.rk` file by `rask_stdlib::modules`.
    fn stdlib_module_exports(module: &str) -> Vec<&'static str> {
        rask_stdlib::modules::exports(module).names().collect()
    }

    /// Closest export by name, for the "did you mean" on a bad import. Only
    /// offers a suggestion when the names are actually close — a wrong guess
    /// is worse than none.
    fn nearest_export(module: &str, symbol: &str) -> Option<String> {
        let stub_fns: Vec<&str> = rask_stdlib::StubRegistry::load()
            .methods(module)
            .iter()
            .filter(|m| m.is_pub && m.name != symbol)
            .map(|m| m.name.as_str())
            .collect();
        let exports = Self::stdlib_module_exports(module);
        nearest_name(symbol, exports.iter().copied().chain(stub_fns.iter().copied()))
    }

    /// `pkg.member`: the package's export, or E0227 when it has none by
    /// that name. Left unreported, the name fell through to method lookup
    /// on the package's internal namespace, and the error that surfaced was
    /// "couldn't work out the type" or named `__module_pkg` (#1745).
    fn package_member(&mut self, pkg_id: PackageId, written: &str, member: &str, span: Span) -> Option<SymbolId> {
        let exports = self.package_exports.get(&pkg_id)?;
        if let Some(&sym) = exports.get(member) {
            return Some(sym);
        }
        // A C function the header leaves to the declaration that stands (CI4).
        if let Some(symbol) = self.c_overrides.get(&pkg_id).and_then(|o| o.get(member)) {
            if let Some(&sym) = self.extern_symbols.get(symbol) {
                return Some(sym);
            }
        }
        if let Some(skipped) = self.c_skipped.get(&pkg_id) {
            let why = skipped.get(member).cloned();
            self.errors.push(ResolveError::not_in_c_header(written.to_string(), member.to_string(), why, span));
            return None;
        }
        let suggestion = nearest_name(member, exports.keys().map(String::as_str));
        self.errors.push(ResolveError::no_such_package_member(
            written.to_string(),
            member.to_string(),
            suggestion,
            span,
        ));
        None
    }

    /// Returns enum variants if the symbol is a known stdlib enum.
    fn stdlib_enum_variants(module: &str, symbol: &str) -> Option<&'static [&'static str]> {
        match (module, symbol) {
            ("http", "Method") => Some(&["Get", "Head", "Post", "Put", "Delete", "Patch", "Options"]),
            ("http", "HttpError") => Some(&[
                "ConnectionFailed", "Timeout", "InvalidUrl", "InvalidResponse",
                "TooManyRedirects", "Io",
            ]),
            ("json", "JsonValue") => Some(&["Null", "Bool", "Number", "String", "Array", "Object"]),
            ("json", "JsonError") => Some(&["ParseError", "TypeError", "MissingField", "Refused"]),
            _ => None,
        }
    }

    /// Look up the correct SymbolKind for a selective stdlib import
    /// like `import http.HttpServer` or `import async.spawn`.
    fn resolve_stdlib_symbol(&self, module: &str, symbol: &str) -> SymbolKind {
        use crate::symbol::BuiltinFunctionKind;

        // Builtin functions
        match (module, symbol) {
            ("core", "transmute") => return SymbolKind::BuiltinFunction { builtin: BuiltinFunctionKind::Transmute, decl: None },
            _ => {}
        }

        if let Some(kind) = crate::symbol::module_builtin_type(module, symbol) {
            return SymbolKind::BuiltinType { builtin: kind };
        }

        // Is it a type at all? This was a hardcoded list of five modules —
        // net, http, path, fs, cli — and a type in any of the other twenty-odd
        // fell through to the variable binding below. `import time.Duration as
        // Span` bound `Span` as a *variable*, which is why the alias had no
        // methods and still passed in a type position (#923). The module's own
        // `.rk` file answers it.
        if rask_stdlib::modules::exports_type(module, symbol) {
            return SymbolKind::Struct { fields: vec![] };
        }

        // A function in the module's `extend m { }` block — `time.sleep`. Bound
        // as a variable, the name had no type: `sleep(d)` type-checked against
        // nothing at all, and neither backend could call it (#1359).
        if rask_stdlib::StubRegistry::load().has_method(module, symbol) {
            return SymbolKind::ModuleFunction {
                module: module.to_string(),
                function: symbol.to_string(),
            };
        }

        // Fallback — treat as a variable binding
        SymbolKind::Variable { mutable: false }
    }

    /// The spec's primitive set — no `string`, no `int`/`uint` aliases.
    fn is_primitive_type(name: &str) -> bool {
        rask_ast::primitives::is_scalar(name)
    }

    /// BI3/BF3: is `name` reserved, so a program's own declaration of it is an
    /// error?
    ///
    /// `is_reserved_name` answers by name — BI1's types, BF1's functions, the
    /// prelude enums — instead of asking what the scope currently holds. That's
    /// the fix for BI3 leaking on exactly the names the stdlib also declares:
    /// the stdlib's own `public struct Vec<T> { }` replaced the builtin binding,
    /// and the `stdlib_symbols` bail-out below then said `Vec` wasn't a builtin.
    /// So `struct Vec { … }` compiled while `struct Set { … }` was refused, the
    /// difference being only which names collections.rk happens to declare
    /// (#977). Same for `Map`, `Pool`, `Handle`, `Rack`, `Link`, `Mutex`,
    /// `Option` and `Result`.
    ///
    /// The scope lookup that follows covers the one kind of name that isn't in a
    /// table: an imported module.
    ///
    /// This used to be two functions, `is_builtin_name` for a struct and
    /// `is_builtin_type_name` for a function, differing in whether a builtin
    /// *function*'s name was reserved. BF1's `reserved` flag is that distinction
    /// now, and it's the accurate version: a program may declare `max`, which
    /// isn't in BF1, and may not declare `println`, which is — whether the
    /// declaration is a struct or a function.
    fn reserved_name_error(&self, name: &str, span: Span) -> Option<ResolveError> {
        if self.stdlib_mode {
            return None;
        }
        if crate::symbol::is_always_in_scope(name) {
            return Some(ResolveError::shadows_builtin(name.to_string(), span));
        }
        let sym_id = self.scopes.lookup(name)?;
        // A module the *stdlib* imported for its own use isn't reserved for
        // the program. `stdlib/http.rk` imports `net`, and that binding
        // lands in the shared scope — so without this, `let net = …` was
        // rejected while `let fs = …` was fine, for no reason a reader
        // could see (#780). A name needs its own import here, which is
        // IM1's rule and what E0210 reports.
        if self.stdlib_symbols.contains(&sym_id) {
            return None;
        }
        let sym = self.symbols.get(sym_id)?;
        match &sym.kind {
            // The program's own import: IM8, and the message names it. It
            // used to say "`b` is a built-in type" for `import bits as b`
            // followed by `let b = 5` (#1475).
            SymbolKind::BuiltinModule { module } => Some(ResolveError::shadows_module(
                name.to_string(),
                module.name().to_string(),
                sym.span,
                span,
            )),
            SymbolKind::Enum { .. } if self.builtin_enums.contains(&sym_id) => {
                Some(ResolveError::shadows_builtin(name.to_string(), span))
            }
            _ => None,
        }
    }

    /// Resolve every name in a program. See [`crate::ResolveInput`].
    pub fn resolve(input: crate::ResolveInput) -> Result<ResolvedProgram, Vec<ResolveError>> {
        let crate::ResolveInput { decls, stdlib, package, copies } = input;
        let mut resolver = Resolver::new();
        resolver.instances = copies.clone();
        let (package_names, package_deps) = match package {
            Some(build) => resolver.load_packages(build.registry, build.id),
            None => Default::default(),
        };

        // The stdlib goes in under `stdlib_mode`: it *defines* `Result`,
        // `Option` and `spawn`, so the builtin-shadowing check (E0209) would
        // reject the definitions of the very builtins it's protecting.
        // Declarations of both are collected before any body resolves, so
        // either can name the other.
        resolver.stdlib_mode = true;
        resolver.collect_declarations(stdlib);
        resolver.check_annotations(stdlib);
        resolver.stdlib_mode = false;
        resolver.root_has_entry = decls.iter().any(|d| {
            matches!(&d.kind, DeclKind::Fn(f) if is_entry(f)) && !resolver.in_dependency(d)
        });
        resolver.collect_declarations(decls);
        resolver.check_annotations(decls);

        resolver.stdlib_mode = true;
        resolver.resolve_bodies(stdlib);
        resolver.stdlib_mode = false;
        resolver.resolve_bodies(decls);
        // An attachment desugar resolved is a use of the import that brought
        // its annotation in: `@validate` reads `import liba.validate`, and
        // `@liba.validate` reads `import liba`.
        let mut attached: Vec<(String, Span)> = Vec::new();
        for decl in decls {
            rask_ast::attr::each_attr(decl, &mut |a| {
                if a.declared.is_some() {
                    attached.push((a.path[0].clone(), a.span));
                }
            });
        }
        for (name, span) in attached {
            resolver.note_use(&name, span);
        }

        if resolver.errors.is_empty() {
            let unused_locals = resolver.unused_locals();
            let unused_imports = resolver.unused_imports();
            Ok(ResolvedProgram {
                symbols: resolver.symbols,
                resolutions: resolver.resolutions,
                decl_symbols: resolver.decl_symbols,
                body_locals: resolver.body_locals,
                pattern_bindings: resolver.pattern_bindings,
                statement_symbols: resolver.statement_symbols,
                file_packages: resolver.file_package_ids,
                package_names,
                dependency_paths: resolver.dependency_paths,
                package_deps,
                package_imports: resolver.package_imports,
                link_symbols: resolver.link_symbols,
                comptime_params: resolver.comptime_params,
                entry: resolver.entry.map(|(id, _, _)| id),
                field_type_pattern_names: resolver.field_type_pattern_names,
                patterns_hiding_constants: resolver.patterns_hiding_constants,
                unused_locals,
                unused_imports,
                glob_imports: resolver.glob_imports,
                extend_header_params: resolver.extend_header_params,
            })
        } else {
            resolver.drop_failed_import_uses();
            resolver.name_unlinked_scopes();
            Err(resolver.errors)
        }
    }

    /// Take in the other packages of a package build: their exports, which
    /// package owns each file, and what each package can see. Returns the
    /// each package's name and the visibility graph, for `ResolvedProgram`.
    #[allow(clippy::type_complexity)]
    fn load_packages(
        &mut self,
        registry: &crate::PackageRegistry,
        current_package: crate::PackageId,
    ) -> (
        HashMap<crate::PackageId, String>,
        HashMap<String, std::collections::HashSet<String>>,
    ) {
        for (name, scope) in registry.unlinked_scopes() {
            self.unlinked_scopes.insert(name.clone(), scope.clone());
        }
        self.current_package = Some(current_package);

        self.import_index = crate::ImportIndex::new(registry, current_package);
        self.package_imports = registry.scopes(&self.import_index).imports;
        self.c_overrides = registry.c_overrides().clone();
        self.c_skipped = registry.c_skipped().clone();
        let mut prefixes_taken = HashSet::new();
        for pkg in registry.packages() {
            for file in &pkg.files {
                self.file_package_ids.insert(file.file_id, pkg.id);
            }
            if pkg.is_external {
                self.external_packages.insert(pkg.id);
            }
            if let Some(key) = self.import_index.key(pkg.id) {
                let mut prefix = key.to_string();
                let mut n = 1;
                while !prefixes_taken.insert(prefix.clone()) {
                    n += 1;
                    prefix = format!("{key}#{n}");
                }
                self.symbol_prefixes.insert(pkg.id, prefix);
            }
        }

        // Each package's name, for the checks that say who declared something
        // (type.generics/XC1). The registry is the only place that knows, and
        // it isn't around after the merge.
        let package_names: HashMap<crate::PackageId, String> =
            registry.packages().iter().map(|p| (p.id, p.name.clone())).collect();
        self.dependency_paths = registry
            .packages()
            .iter()
            .filter(|p| p.id != current_package)
            .map(|p| (p.id, self.import_index.key(p.id).unwrap_or(&p.name).to_string()))
            .collect();

        // XC4: what each package can see. `imports` is the direct edges; the
        // closure is what the rule asks for, since a dependency's dependency is
        // still in the graph. Small graphs, so repeat-until-stable is plenty.
        let mut package_deps: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
        {
            let mut by_id: HashMap<crate::PackageId, String> = HashMap::new();
            for pkg in registry.packages() {
                by_id.insert(pkg.id, pkg.name.clone());
            }
            for pkg in registry.packages() {
                let seen = package_deps.entry(pkg.name.clone()).or_default();
                seen.insert(pkg.name.clone());
                for dep in &pkg.imports {
                    if let Some(name) = by_id.get(dep) {
                        seen.insert(name.clone());
                    }
                }
            }
            loop {
                let mut grew = false;
                let names: Vec<String> = package_deps.keys().cloned().collect();
                for name in names {
                    let reachable: Vec<String> = package_deps[&name].iter().cloned().collect();
                    let mut added = Vec::new();
                    for step in &reachable {
                        if let Some(theirs) = package_deps.get(step) {
                            for t in theirs {
                                if !package_deps[&name].contains(t) {
                                    added.push(t.clone());
                                }
                            }
                        }
                    }
                    if !added.is_empty() {
                        grew = true;
                        package_deps.get_mut(&name).unwrap().extend(added);
                    }
                }
                if !grew {
                    break;
                }
            }
        }

        for pkg in registry.packages() {
            if pkg.id != current_package {
                self.collect_package_exports(pkg);
            }
        }

        (package_names, package_deps)
    }

    fn drop_failed_import_uses(&mut self) {
        if self.failed_imports.is_empty() {
            return;
        }
        let failed = &self.failed_imports;
        self.errors.retain(|err| {
            let crate::error::ResolveErrorKind::UndefinedSymbol { name, .. } = &err.kind else { return true };
            !failed.contains(name.split('.').next().unwrap_or(name))
        });
    }

    /// Re-label undefined names that are really unlinked scoped deps.
    ///
    /// A release build strips a dev dep's import with the test blocks that
    /// used it, so a use surviving in ordinary code arrives here as a plain
    /// undefined symbol. "We've never heard of `testkit`" is wrong and sends
    /// the reader hunting for a typo — the manifest declares it, one scope
    /// over (`struct.build/D4`).
    fn name_unlinked_scopes(&mut self) {
        if self.unlinked_scopes.is_empty() {
            return;
        }
        for err in &mut self.errors {
            let crate::error::ResolveErrorKind::UndefinedSymbol { name, .. } = &err.kind else { continue };
            let head = name.split('.').next().unwrap_or(name);
            if let Some(scope) = self.unlinked_scopes.get(head) {
                err.kind = crate::error::ResolveErrorKind::ScopedDependencyUse {
                    name: head.to_string(),
                    scope: scope.clone(),
                };
            }
        }
    }

    // =========================================================================
    // Cross-Package Export Collection
    // =========================================================================

    /// Collect public symbols from an external package into `package_exports`.
    fn collect_package_exports(&mut self, pkg: &crate::Package) {
        let mut exports = HashMap::new();

        for decl in pkg.all_decls() {
            match &decl.kind {
                DeclKind::Fn(f) if f.is_pub => {
                    let base = f.name.clone();
                    // The parameters too, not just the return type. An export
                    // with an empty list reads as taking none, so the first
                    // consumer to pass an argument was told "expected 0
                    // arguments, found 1" — for a function it can see the
                    // declaration of (#1112).
                    let params: Vec<crate::SymbolId> = f
                        .params
                        .iter()
                        .map(|p| {
                            self.symbols.insert(
                                p.name.clone(),
                                SymbolKind::Parameter {
                                    is_take: p.is_take,
                                    is_mutate: p.is_mutate,
                                    is_deleting: p.is_deleting,
                                },
                                p.ty.clone(),
                                p.name_span,
                                false,
                            )
                        })
                        .collect();
                    let sym_id = self.symbols.insert(
                        base.clone(),
                        SymbolKind::Function {
                            params,
                            ret_ty: f.ret_ty.clone(),
                            is_unsafe: f.is_unsafe,
                            decl: f.id,
                        },
                        None,
                        Span::new(0, 0),
                        true,
                    );
                    exports.insert(base, sym_id);
                }
                DeclKind::Struct(s) if s.is_pub => {
                    let base = s.name.clone();
                    let sym_id = self.symbols.insert(
                        base.clone(),
                        SymbolKind::Struct { fields: vec![] },
                        None,
                        Span::new(0, 0),
                        true,
                    );
                    let mut field_syms = Vec::new();
                    for field in &s.fields {
                        let field_sym = self.symbols.insert(
                            field.name.clone(),
                            SymbolKind::Field { parent: sym_id },
                            Some(field.ty.clone()),
                            Span::new(0, 0),
                            field.visibility.is_pub(),
                        );
                        field_syms.push((field.name.clone(), field_sym));
                    }
                    if let Some(sym) = self.symbols.get_mut(sym_id) {
                        sym.kind = SymbolKind::Struct { fields: field_syms };
                    }
                    exports.insert(base, sym_id);
                }
                DeclKind::Enum(e) if e.is_pub => {
                    let base = e.name.clone();
                    let sym_id = self.symbols.insert(
                        base.clone(),
                        SymbolKind::Enum { variants: vec![] },
                        None,
                        Span::new(0, 0),
                        true,
                    );
                    let mut variant_syms = Vec::new();
                    for variant in &e.variants {
                        let v_sym = self.symbols.insert(
                            variant.name.clone(),
                            SymbolKind::EnumVariant { enum_id: sym_id },
                            None,
                            Span::new(0, 0),
                            true,
                        );
                        variant_syms.push((variant.name.clone(), v_sym));
                        exports.insert(variant.name.clone(), v_sym);
                    }
                    if let Some(sym) = self.symbols.get_mut(sym_id) {
                        sym.kind = SymbolKind::Enum { variants: variant_syms };
                    }
                    exports.insert(base, sym_id);
                }
                DeclKind::Interface(t) if t.is_pub => {
                    let sym_id = self.symbols.insert(
                        t.name.clone(),
                        SymbolKind::Interface {
                            methods: vec![],
                            super_interfaces: t.super_interfaces.clone(),
                        },
                        None,
                        Span::new(0, 0),
                        true,
                    );
                    exports.insert(t.name.clone(), sym_id);
                }
                DeclKind::Const(c) if c.is_pub => {
                    let sym_id = self.symbols.insert(
                        c.name.clone(),
                        SymbolKind::Constant { decl: None },
                        c.ty.clone(),
                        Span::new(0, 0),
                        true,
                    );
                    exports.insert(c.name.clone(), sym_id);
                }
                // `import pa.labs`: a C function or macro the package declares.
                DeclKind::Extern(e) => {
                    let sym_id = self.symbols.insert(
                        e.name.clone(),
                        SymbolKind::ExternFunction {
                            abi: e.abi.clone(),
                            params: e.params.iter().filter_map(|p| p.ty.clone()).collect(),
                            ret_ty: e.ret_ty.clone(),
                            decl: decl.id,
                        },
                        None,
                        Span::new(0, 0),
                        true,
                    );
                    exports.insert(e.name.clone(), sym_id);
                }
                // `import pa.validate`, then `@validate` (type.annotations/AN5).
                // The same struct symbol the package's own scope gives it.
                DeclKind::Annotation(a) if a.is_pub => {
                    let sym_id = self.symbols.insert(
                        a.name.clone(),
                        SymbolKind::Struct { fields: vec![] },
                        None,
                        Span::new(0, 0),
                        true,
                    );
                    exports.insert(a.name.clone(), sym_id);
                }
                _ => {}
            }
        }

        self.package_exports.insert(pkg.id, exports);
    }

    // =========================================================================
    // Pass 1: Declaration Collection
    // =========================================================================

    fn collect_declarations(&mut self, decls: &[Decl]) {
        self.reject_duplicate_declarations(decls);
        // A dependency's functions come first, so what an `import` of one
        // binds is the declaration itself, whatever order the packages'
        // files were merged in. The export `collect_package_exports` made
        // from the registry stands in only where the program doesn't carry
        // the package's declarations (the editor and `rask phase`, which
        // resolve the root package's files alone).
        let exported = |r: &Self, d: &Decl| {
            let public = match &d.kind {
                DeclKind::Fn(f) => f.is_pub,
                DeclKind::Extern(_) => true,
                DeclKind::Struct(s) => s.is_pub,
                DeclKind::Enum(e) => e.is_pub,
                DeclKind::Interface(i) => i.is_pub,
                DeclKind::TypeAlias(a) => a.is_pub,
                DeclKind::Union(u) => u.is_pub,
                DeclKind::Const(c) => c.is_pub,
                _ => false,
            };
            public && r.in_dependency(d)
        };
        let (first, rest): (Vec<&Decl>, Vec<&Decl>) = decls.iter().partition(|d| exported(self, d));
        for decl in first {
            if let Some(sym) = self.collect_declaration(decl) {
                self.decl_symbols.entry(decl.id).or_insert(sym);
                let pkg = self.package_of(decl.span).expect("a dependency's declaration has a package");
                let name = match &decl.kind {
                    DeclKind::Extern(e) => e.name.clone(),
                    _ => decl.name().expect("an exported declaration has a name").to_string(),
                };
                self.package_exports.entry(pkg).or_default().insert(name, sym);
            }
        }
        if !self.stdlib_mode {
            self.pick_import_names(&rest);
        }
        for decl in rest {
            if let Some(sym) = self.collect_declaration(decl) {
                self.decl_symbols.entry(decl.id).or_insert(sym);
            }
        }
        self.scopes.enter(ScopeId::GLOBAL);
    }

    /// Decide, per package, what each imported name binds to (modules/IM6,
    /// IM8): nothing from a glob, when the package declares the name; the
    /// item, when every import offering the name offers the same one; a clash
    /// reported at the name's first use, when they differ, whether each import
    /// is a glob or names the item.
    ///
    /// Decided before any import binds, so the answer doesn't depend on the
    /// order files or import lines come in.
    fn pick_import_names(&mut self, decls: &[&Decl]) {
        let mut taken: HashSet<(ScopeId, String)> = HashSet::new();
        let mut offers: Vec<((ScopeId, String), ImportItem, ImportOffer)> = Vec::new();
        for &decl in decls {
            let scope = self.top_level_scope(decl);
            let DeclKind::Import(import) = &decl.kind else {
                let name = match &decl.kind {
                    DeclKind::Extern(e) => Some(e.name.clone()),
                    _ => decl.name().map(str::to_string),
                };
                if let Some(name) = name {
                    taken.insert((scope, name));
                }
                continue;
            };
            let path = &import.path;
            if import.from_glob {
                let (Some(module), Some(name)) = (path.first(), path.get(1)) else { continue };
                let offer = ImportOffer { written: format!("{module}.*"), module: Some(module.clone()), span: decl.span };
                offers.push(((scope, name.clone()), ImportItem::Stdlib(module.clone(), name.clone()), offer));
                continue;
            }
            if !import.is_glob {
                if let Some(item) = self.named_import_item(path, decl.span) {
                    let name = import.alias.clone().unwrap_or_else(|| path[path.len() - 1].clone());
                    let module = match item {
                        ImportItem::PackageModule(_) | ImportItem::StdlibModule(_) => None,
                        _ => Some(path[..path.len() - 1].join(".")),
                    };
                    let mut written = path.join(".");
                    if let Some(alias) = &import.alias {
                        written = format!("{written} as {alias}");
                    }
                    offers.push(((scope, name), item, ImportOffer { written, module, span: decl.span }));
                }
                continue;
            }
            let importer = self.file_package_ids.get(&decl.span.file_id).copied();
            let Some((pkg, _)) = self.import_index.package(path, importer).filter(|(_, n)| *n == path.len()) else {
                continue;
            };
            let module = path.join(".");
            let offer = ImportOffer { written: format!("{module}.*"), module: Some(module), span: decl.span };
            for (name, &sym) in self.package_exports.get(&pkg).into_iter().flatten() {
                offers.push(((scope, name.clone()), ImportItem::Package(sym), offer.clone()));
            }
        }
        let mut by_name: HashMap<(ScopeId, String), Vec<(ImportItem, ImportOffer)>> = HashMap::new();
        for (key, item, offer) in offers {
            if taken.contains(&key) {
                continue;
            }
            let seen = by_name.entry(key).or_default();
            if !seen.iter().any(|(i, _)| *i == item) {
                seen.push((item, offer));
            }
        }
        for (key, mut items) in by_name {
            let pick = if items.len() == 1 {
                ImportPick::Bind(items.pop().expect("one item").0)
            } else {
                items.sort_by_key(|(_, o)| (o.span.file_id, o.span.start));
                ImportPick::Clash(items.into_iter().map(|(_, offer)| offer).collect())
            };
            self.import_picks.insert(key, pick);
        }
    }

    /// What a non-glob import binds: a dependency's public declaration, a
    /// stdlib module's member, or a module whole. None for a path that names
    /// nothing; that's reported where the import is declared.
    fn named_import_item(&self, path: &[String], span: Span) -> Option<ImportItem> {
        let importer = self.file_package_ids.get(&span.file_id).copied();
        match self.import_index.package(path, importer) {
            Some((pkg, n)) if n == path.len() => Some(ImportItem::PackageModule(pkg)),
            None if path.len() == 1 => {
                BuiltinModuleKind::from_name(&path[0]).map(|_| ImportItem::StdlibModule(path[0].clone()))
            }
            Some((pkg, n)) if n == path.len() - 1 => {
                self.package_exports.get(&pkg)?.get(&path[n]).map(|&sym| ImportItem::Package(sym))
            }
            Some(_) => None,
            None if path.len() == 2 && crate::is_builtin_module(&path[0]) => {
                Some(ImportItem::Stdlib(path[0].clone(), path[1].clone()))
            }
            None => None,
        }
    }

    /// Whether an import offering `item` binds `name` in the current package.
    fn import_binds(&self, name: &str, item: &ImportItem) -> bool {
        matches!(
            self.import_picks.get(&(self.scopes.top_level(), name.to_string())),
            Some(ImportPick::Bind(bound)) if bound == item
        )
    }

    /// Whether imports offer different items under `name` in the current package.
    fn import_clashes(&self, name: &str) -> bool {
        matches!(self.import_picks.get(&(self.scopes.top_level(), name.to_string())), Some(ImportPick::Clash(_)))
    }

    /// Whether `name` is bound by something other than the global builtins and
    /// stdlib, which every package sees and an import clash outranks: the
    /// builtin module `math` is there whether or not it was imported.
    fn bound_by_program(&self, name: &str) -> bool {
        self.scopes.lookup(name).is_some_and(|id| {
            !self.stdlib_symbols.contains(&id)
                && !self.symbols.get(id).is_some_and(|sym| {
                    matches!(
                        sym.kind,
                        SymbolKind::BuiltinFunction { .. } | SymbolKind::BuiltinType { .. } | SymbolKind::BuiltinModule { .. }
                    )
                })
        })
    }

    /// Report a use of a name two imports offer with different items, once per
    /// name. Whether it was such a use.
    fn report_import_clash(&mut self, name: &str, span: Span) -> bool {
        let key = (self.scopes.top_level(), name.to_string());
        let Some(ImportPick::Clash(offers)) = self.import_picks.get(&key) else { return false };
        let offers = offers.clone();
        if self.reported_import_clashes.insert(key) {
            self.errors.push(ResolveError::import_clash(name.to_string(), offers, span));
        }
        true
    }

    /// Declare one top-level declaration. Returns the symbol of a function,
    /// extern or type.
    fn collect_declaration(&mut self, decl: &Decl) -> Option<SymbolId> {
        // A dependency's declarations and imports are its own.
        let own_scope = matches!(
            decl.kind,
            DeclKind::Fn(_)
                | DeclKind::Annotation(_)
                | DeclKind::Extern(_)
                | DeclKind::Import(_)
                | DeclKind::CImport(_)
                | DeclKind::Struct(_)
                | DeclKind::Enum(_)
                | DeclKind::Interface(_)
                | DeclKind::TypeAlias(_)
                | DeclKind::Union(_)
                | DeclKind::Const(_)
        );
        // A stdlib declaration program code may name goes in the global
        // scope; a private one and an import stay in their file's.
        let scope = if self.stdlib_mode && stdlib_global(decl) {
            ScopeId::GLOBAL
        } else if own_scope || !self.in_dependency(decl) {
            self.top_level_scope(decl)
        } else {
            ScopeId::GLOBAL
        };
        self.scopes.enter(scope);
        {
            match &decl.kind {
                DeclKind::Fn(fn_decl) => {
                    let sym = self.declare_function(fn_decl, decl.span, fn_decl.is_pub);
                    self.decl_symbols.insert(decl.id, sym);
                    if is_entry(fn_decl)
                        && !self.stdlib_mode
                        && (!self.in_dependency(decl) || fn_decl.abi.is_none() && self.links_by_name(decl, fn_decl))
                    {
                        if let Some((_, first, first_span)) = &self.entry {
                            self.errors.push(ResolveError {
                                kind: ResolveErrorKind::TwoEntryPoints {
                                    first: first.clone(),
                                    first_span: *first_span,
                                    second: fn_decl.name.clone(),
                                },
                                span: decl.span,
                            });
                        } else {
                            self.entry = Some((fn_decl.id, fn_decl.name.clone(), decl.span));
                        }
                    }
                    if !self.links_by_name(decl, fn_decl) {
                        if let Some(symbol) = self.dependency_symbol(decl, &fn_decl.name) {
                            self.link_symbols.insert(decl.id, symbol);
                        } else if self.stdlib_mode && !fn_decl.is_pub && !self.instances.contains(&decl.id) {
                            // A private helper's name is free for anything
                            // else: url.rk's `url_decode` is also the symbol
                            // of the module function `url.decode`, and
                            // another file may keep a private helper of the
                            // name. Like a private const, it gets one nothing
                            // else can spell.
                            self.link_symbols.insert(decl.id, private_stdlib_symbol(&fn_decl.name, decl.span));
                        }
                    }
                    return Some(sym);
                }
                DeclKind::Struct(struct_decl) => {
                    return Some(self.declare_struct(struct_decl, decl.span));
                }
                DeclKind::Enum(enum_decl) => {
                    return Some(self.declare_enum(enum_decl, decl.span));
                }
                DeclKind::Interface(interface_decl) => {
                    return Some(self.declare_interface(interface_decl, decl.span));
                }
                DeclKind::Impl(_) => {}
                DeclKind::Import(import_decl) => {
                    self.resolve_import(import_decl, decl.id, decl.span);
                    self.record_program_import(import_decl, decl.span);
                }
                DeclKind::Export(export_decl) => {
                    self.resolve_export(export_decl, decl.span);
                }
                DeclKind::Const(const_decl) => {
                    self.check_shadows_import(&const_decl.name, decl.span);
                    let sym_id = self.symbols.insert(
                        const_decl.name.clone(),
                        SymbolKind::Constant { decl: Some(decl.id) },
                        const_decl.ty.clone(),
                        decl.span,
                        const_decl.is_pub,
                    );
                    if let Err(e) = self.scopes.define(const_decl.name.clone(), sym_id, decl.span) {
                        self.errors.push(e);
                    }
                    if let Some(symbol) = self.dependency_symbol(decl, &const_decl.name) {
                        self.link_symbols.insert(decl.id, symbol);
                    } else if self.stdlib_mode && !const_decl.is_pub {
                        // A program const may share the name; below the
                        // checker consts are held by symbol, so the stdlib's
                        // gets one no program can declare.
                        self.link_symbols
                            .insert(decl.id, private_stdlib_symbol(&const_decl.name, decl.span));
                    }
                    return Some(sym_id);
                }
                DeclKind::TypeAlias(alias) => {
                    self.check_shadows_import(&alias.name, decl.span);
                    let sym_id = self.symbols.insert(
                        alias.name.clone(),
                        SymbolKind::TypeAlias {
                            target: alias.target.clone(),
                            from_import: false,
                        },
                        None,
                        decl.span,
                        alias.is_pub,
                    );
                    if let Err(e) = self.scopes.define(alias.name.clone(), sym_id, decl.span) {
                        self.errors.push(e);
                    }
                    // Like a stdlib struct or enum: a program's `import` of it
                    // replaces this binding, it doesn't clash with it.
                    if self.stdlib_mode {
                        self.stdlib_symbols.insert(sym_id);
                    }
                    return Some(sym_id);
                }
                DeclKind::Test(_) | DeclKind::Benchmark(_) => {}
                // Annotations register as struct symbols so the name resolves
                // — `has<A>()` names it as a type argument, and a runtime
                // construction attempt reaches the checker's tailored
                // rejection instead of dying here as "undefined symbol".
                // Attachment validation (AN2-AN5) reads the AST directly.
                DeclKind::Annotation(ann) => {
                    let sym_id = self.symbols.insert(
                        ann.name.clone(),
                        SymbolKind::Struct { fields: vec![] },
                        None,
                        decl.span,
                        ann.is_pub,
                    );
                    if let Err(e) = self.scopes.define(ann.name.clone(), sym_id, decl.span) {
                        self.errors.push(e);
                    }
                }
                // The alias names the header package the registry made of
                // the headers (struct.c-interop/CI1).
                DeclKind::CImport(c) => {
                    let importer = self.package_of(decl.span);
                    let header = importer
                        .and_then(|p| self.package_imports.get(&p))
                        .and_then(|i| i.packages.get(&c.alias))
                        .copied();
                    // Several `import c` lines with one alias are one import.
                    let bound = self.scopes.lookup(&c.alias).and_then(|id| self.symbols.get(id)).is_some_and(
                        |sym| matches!(sym.kind, SymbolKind::ExternalPackage { package_id } if Some(package_id) == header),
                    );
                    if let (Some(package_id), false) = (header, bound) {
                        let sym_id = self.symbols.insert(
                            c.alias.clone(),
                            SymbolKind::ExternalPackage { package_id },
                            None,
                            decl.span,
                            false,
                        );
                        if let Err(e) = self.scopes.define(c.alias.clone(), sym_id, decl.span) {
                            self.errors.push(e);
                        }
                    }
                }
                DeclKind::Union(union_decl) => {
                    return Some(self.declare_union(union_decl, decl.span));
                }
                DeclKind::Extern(extern_decl) => {
                    // The parser rejects an extern parameter without a type.
                    let param_types: Vec<TypeExpr> = extern_decl.params.iter()
                        .filter_map(|p| p.ty.clone())
                        .collect();

                    // One C symbol, one signature. Ordinary bindings shadow, so
                    // a second `extern "C" func strlen` just replaced the first
                    // — and when the first was the stdlib's, std.fs's own calls
                    // started type-checking against the user's return type. The
                    // errors surfaced with fs.rk's offsets against the user's
                    // file, pointing at a line and column that didn't exist
                    // there. Agreeing redeclarations stay legal: a program
                    // shouldn't have to know std.fs already declared `strlen`.
                    // Another package's extern of the name is its own binding;
                    // only the C symbol they share has to agree, below. The
                    // stdlib counts as another package to a program: its
                    // externs are private to it, so sharing its binding would
                    // hide the program's own declaration along with it.
                    let same_package = |r: &Self, id: SymbolId| {
                        r.symbols.get(id).is_some_and(|p| {
                            rask_stdlib::stubs::is_stdlib_span(p.span) == r.stdlib_mode
                                && r.package_of(p.span) == r.package_of(decl.span)
                        })
                    };
                    if let Some(prev_id) = self.scopes.lookup(&extern_decl.name).filter(|id| same_package(self, *id)) {
                        if let Some(prev) = self.symbols.get(prev_id) {
                            if let SymbolKind::ExternFunction { abi, params, ret_ty, .. } = &prev.kind {
                                let same = *abi == extern_decl.abi
                                    && *params == param_types
                                    && *ret_ty == extern_decl.ret_ty;
                                if !same {
                                    self.errors.push(ResolveError::conflicting_extern(
                                        extern_decl.name.clone(),
                                        render_extern_sig(abi, params, ret_ty),
                                        render_extern_sig(
                                            &extern_decl.abi,
                                            &param_types,
                                            &extern_decl.ret_ty,
                                        ),
                                        prev.span,
                                        decl.span,
                                    ));
                                }
                                // Either way the existing binding stands, so the
                                // declaration that's already in use keeps working.
                                return Some(prev_id);
                            }
                        }
                    }

                    // The same C function under another package's name.
                    let symbol = extern_decl.c_symbol();
                    let is_macro = rask_ast::attr::c_macro(&extern_decl.attrs).is_some();
                    if let Some(prev) = self.extern_symbols.get(&symbol).and_then(|id| self.symbols.get(*id)).filter(|_| !is_macro) {
                        if let SymbolKind::ExternFunction { abi, params, ret_ty, .. } = &prev.kind {
                            let same = *abi == extern_decl.abi
                                && *params == param_types
                                && *ret_ty == extern_decl.ret_ty;
                            if !same {
                                self.errors.push(ResolveError::conflicting_extern(
                                    symbol.clone(),
                                    render_extern_sig(abi, params, ret_ty),
                                    render_extern_sig(&extern_decl.abi, &param_types, &extern_decl.ret_ty),
                                    prev.span,
                                    decl.span,
                                ));
                            }
                        }
                    }
                    let sym_id = self.symbols.insert(
                        extern_decl.name.clone(),
                        SymbolKind::ExternFunction {
                            abi: extern_decl.abi.clone(),
                            params: param_types,
                            ret_ty: extern_decl.ret_ty.clone(),
                            decl: decl.id,
                        },
                        None,
                        decl.span,
                        false,
                    );
                    if !is_macro {
                        self.extern_symbols.entry(symbol).or_insert(sym_id);
                    } else if let Some(symbol) = self.dependency_symbol(decl, &extern_decl.name) {
                        // Two headers' `F` are different macros: the C
                        // function a call goes to is named after this.
                        self.link_symbols.insert(decl.id, symbol);
                    }
                    if let Err(e) = self.scopes.define(extern_decl.name.clone(), sym_id, decl.span) {
                        self.errors.push(e);
                    }
                    return Some(sym_id);
                }
            }
        }
        None
    }

    /// Two top-level declarations with one name. `define` lets a binding
    /// replace the one before it, which is what shadowing a local needs, and
    /// at the top level it meant the second `func f` silently won. Functions,
    /// types and constants share the namespace: `Point(…)` may be either a
    /// call or a construction. An `extern` may repeat an agreeing signature,
    /// and is checked where it binds; a C macro's extern may not.
    fn reject_duplicate_declarations(&mut self, decls: &[Decl]) {
        if self.stdlib_mode {
            return;
        }
        let mut seen: HashMap<(Option<PackageId>, &str), Span> = HashMap::new();
        for decl in decls {
            let name = match &decl.kind {
                DeclKind::Fn(f) => f.name.as_str(),
                DeclKind::Struct(s) => s.name.as_str(),
                DeclKind::Enum(e) => e.name.as_str(),
                DeclKind::Interface(i) => i.name.as_str(),
                DeclKind::Const(c) => c.name.as_str(),
                DeclKind::TypeAlias(a) => a.name.as_str(),
                DeclKind::Union(u) => u.name.as_str(),
                DeclKind::Annotation(a) => a.name.as_str(),
                // A C macro is no link symbol, so nothing about it repeats
                // the way an extern's declaration may: a second one, or a
                // function of its name, is a second thing called that.
                DeclKind::Extern(e) if rask_ast::attr::c_macro(&e.attrs).is_some() => e.name.as_str(),
                _ => continue,
            };
            let package = if self.instances.contains(&decl.id) { self.current_package } else { self.package_of(decl.span) };
            match seen.get(&(package, name)) {
                Some(&previous) => self.errors.push(ResolveError::duplicate(
                    name.to_string(),
                    decl.span,
                    previous,
                )),
                None => {
                    seen.insert((package, name), decl.span);
                }
            }
        }
        for decl in decls {
            self.reject_duplicate_members(decl);
            self.reject_misplaced_self(decl);
        }
    }

    /// The same name twice inside one declaration: two fields, two
    /// variants, two fields of a variant, two parameters or type parameters
    /// of a function, two methods of an interface. Each used to keep the
    /// last and carry on.
    /// `self` is a method's first parameter and nothing else. `func f(a,
    /// self)` compiled and natively read `a`'s slot as the receiver; a free
    /// `func f(self)` was an ordinary parameter named `self`.
    fn reject_misplaced_self(&mut self, decl: &Decl) {
        let check_method = |f: &FnDecl, errors: &mut Vec<ResolveError>| {
            for (i, p) in f.params.iter().enumerate() {
                if p.name == "self" && i > 0 {
                    errors.push(ResolveError::self_misplaced("has to be the first parameter", p.name_span));
                }
            }
        };
        match &decl.kind {
            DeclKind::Fn(f) => {
                if let Some(p) = f.params.iter().find(|p| p.name == "self") {
                    self.errors.push(ResolveError::self_misplaced(
                        "is a method's receiver, and this is a free function",
                        p.name_span,
                    ));
                }
            }
            DeclKind::Struct(st) => st.methods.iter().for_each(|m| check_method(m, &mut self.errors)),
            DeclKind::Enum(e) => e.methods.iter().for_each(|m| check_method(m, &mut self.errors)),
            DeclKind::Interface(i) => i.methods.iter().for_each(|m| check_method(m, &mut self.errors)),
            DeclKind::Impl(i) => i.methods.iter().for_each(|m| check_method(m, &mut self.errors)),
            _ => {}
        }
    }

    fn reject_duplicate_members(&mut self, decl: &Decl) {
        use rask_ast::decl::{Field, TypeParam};
        fn fields(fs: &[Field]) -> Vec<(&str, Span)> {
            fs.iter().map(|f| (f.name.as_str(), f.name_span)).collect()
        }
        fn type_params(tps: &[TypeParam], span: Span) -> Vec<(&str, Span)> {
            tps.iter().map(|t| (t.name.as_str(), span)).collect()
        }
        fn func(f: &FnDecl) -> Vec<Vec<(&str, Span)>> {
            vec![
                f.params.iter().map(|p| (p.name.as_str(), p.name_span)).collect(),
                type_params(&f.type_params, f.span),
            ]
        }
        fn methods(ms: &[FnDecl]) -> Vec<Vec<(&str, Span)>> {
            ms.iter().flat_map(func).collect()
        }
        let groups: Vec<Vec<(&str, Span)>> = match &decl.kind {
            DeclKind::Fn(f) => func(f),
            DeclKind::Struct(st) => {
                let mut g = vec![
                    fields(&st.fields),
                    type_params(&st.type_params, decl.span),
                    st.methods.iter().map(|m| (m.name.as_str(), m.span)).collect(),
                ];
                g.extend(methods(&st.methods));
                g
            }
            DeclKind::Enum(e) => {
                let mut g = vec![
                    e.variants.iter().map(|v| (v.name.as_str(), v.name_span)).collect(),
                    type_params(&e.type_params, decl.span),
                ];
                g.extend(e.variants.iter().map(|v| fields(&v.fields)));
                g.extend(methods(&e.methods));
                g
            }
            DeclKind::Union(u) => vec![fields(&u.fields)],
            DeclKind::Interface(i) => {
                let mut g = vec![
                    type_params(&i.type_params, decl.span),
                    i.methods.iter().map(|m| (m.name.as_str(), m.span)).collect(),
                ];
                g.extend(methods(&i.methods));
                g
            }
            DeclKind::Impl(i) => methods(&i.methods),
            _ => Vec::new(),
        };
        for group in groups {
            let mut seen: HashMap<&str, Span> = HashMap::new();
            for (name, span) in group {
                if name == "_" {
                    continue;
                }
                if let Some(&prev) = seen.get(name) {
                    self.errors.push(ResolveError::duplicate(name.to_string(), span, prev));
                } else {
                    seen.insert(name, span);
                }
            }
        }
    }

    /// One name bound twice by a single pattern or parameter list:
    /// `let (a, a) = t`, `|x, x| …`. Shadowing replaced the first silently,
    /// so the last value won.
    fn reject_repeated_bindings<'n>(&mut self, names: impl IntoIterator<Item = &'n str>, span: Span) {
        // A synthesized node (a variant's generated constructor) repeats
        // whatever its declaration did, and that is reported there.
        if span.start == span.end {
            return;
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for name in names {
            if name != "_" && !seen.insert(name) {
                self.errors.push(ResolveError::repeated_binding(name.to_string(), span));
            }
        }
    }

    /// IM8: a declaration may not take a name an import already bound.
    ///
    /// Only the import-then-declaration order reaches here. The other order —
    /// declaration first, import after — is caught where the import binds its
    /// name, which has reported it for years; this is the half that was missing,
    /// and it's the half that mattered, because it's the order people write.
    ///
    /// `imported_symbols` holds what the *program* imported, so the stdlib's own
    /// `import net` inside http.rk doesn't reserve `net` against a program
    /// (#780).
    /// Whether an import of the package resolving now bound `name`.
    fn imported_here(&self, by_scope: &HashMap<ScopeId, HashSet<String>>, name: &str) -> bool {
        by_scope.get(&self.scopes.top_level()).is_some_and(|names| names.contains(name))
    }

    fn check_shadows_import(&mut self, name: &str, span: Span) {
        if self.stdlib_mode || !self.imported_here(&self.imported_type_names, name) {
            return;
        }
        self.errors.push(ResolveError::shadows_import(
            name.to_string(),
            Self::owning_module(name),
            span,
        ));
    }

    /// The stdlib module that exports `name`, for the message. `None` when the
    /// name came from a package rather than the stdlib.
    fn owning_module(name: &str) -> Option<String> {
        owning_module(name)
    }

    fn declare_function(&mut self, fn_decl: &FnDecl, span: Span, is_pub: bool) -> SymbolId {
        let base = fn_decl.name.clone();
        if self.stdlib_mode {
            if let Some(&sym_id) = self.stub_functions.get(&fn_decl.id) {
                let _ = self.scopes.define(base, sym_id, span);
                return sym_id;
            }
        }
        if let Some(e) = self.reserved_name_error(&base, span) {
            self.errors.push(e);
        }
        self.check_shadows_import(&base, span);

        let sym_id = self.symbols.insert(
            base.clone(),
            SymbolKind::Function { params: vec![], ret_ty: fn_decl.ret_ty.clone(), is_unsafe: fn_decl.is_unsafe, decl: fn_decl.id },
            None,
            span,
            is_pub,
        );
        if let Err(e) = self.scopes.define(base, sym_id, span) {
            self.errors.push(e);
        }
        if self.stdlib_mode {
            self.stdlib_symbols.insert(sym_id);
        }
        sym_id
    }

    fn declare_struct(&mut self, struct_decl: &StructDecl, span: Span) -> SymbolId {
        let base = struct_decl.name.clone();
        if let Some(e) = self.reserved_name_error(&base, span) {
            self.errors.push(e);
        }
        self.check_shadows_import(&base, span);

        let sym_id = self.symbols.insert(
            base.clone(),
            SymbolKind::Struct { fields: vec![] },
            None,
            span,
            struct_decl.is_pub,
        );
        if let Err(e) = self.scopes.define(base.clone(), sym_id, span) {
            self.errors.push(e);
        }
        if self.stdlib_mode {
            self.stdlib_symbols.insert(sym_id);
            if self.scopes.current() == ScopeId::GLOBAL {
                self.stdlib_types.entry(base.clone()).or_insert(sym_id);
            }
        }

        // Store type params for extend block resolution, implied ones
        // included: `extend Box2` on `struct Box2 { items: Vec<T> }` is
        // written for `T` as much as `extend Box2<T>` is.
        let params = with_implied(&struct_decl.type_params, rask_ast::type_params::struct_type_param_names(struct_decl));
        if !params.is_empty() {
            self.type_param_map.insert(sym_id, params);
        }

        let mut field_syms = Vec::new();
        for field in &struct_decl.fields {
            let field_sym = self.symbols.insert(
                field.name.clone(),
                SymbolKind::Field { parent: sym_id },
                Some(field.ty.clone()),
                span,
                field.visibility.is_pub(),
            );
            field_syms.push((field.name.clone(), field_sym));
        }

        if let Some(sym) = self.symbols.get_mut(sym_id) {
            sym.kind = SymbolKind::Struct { fields: field_syms };
        }
        sym_id
    }

    fn declare_union(&mut self, union_decl: &UnionDecl, span: Span) -> SymbolId {
        let union_base = union_decl.name.clone();
        if let Some(e) = self.reserved_name_error(&union_base, span) {
            self.errors.push(e);
        }
        self.check_shadows_import(&union_base, span);

        let sym_id = self.symbols.insert(
            union_decl.name.clone(),
            SymbolKind::Struct { fields: vec![] },
            None,
            span,
            union_decl.is_pub,
        );
        if let Err(e) = self.scopes.define(union_decl.name.clone(), sym_id, span) {
            self.errors.push(e);
        }

        let mut field_syms = Vec::new();
        for field in &union_decl.fields {
            let field_sym = self.symbols.insert(
                field.name.clone(),
                SymbolKind::Field { parent: sym_id },
                Some(field.ty.clone()),
                span,
                field.visibility.is_pub(),
            );
            field_syms.push((field.name.clone(), field_sym));
        }

        if let Some(sym) = self.symbols.get_mut(sym_id) {
            sym.kind = SymbolKind::Struct { fields: field_syms };
        }
        sym_id
    }

    fn declare_enum(&mut self, enum_decl: &EnumDecl, span: Span) -> SymbolId {
        let base = enum_decl.name.clone();
        if let Some(e) = self.reserved_name_error(&base, span) {
            self.errors.push(e);
        }
        self.check_shadows_import(&base, span);

        let sym_id = self.symbols.insert(
            base.clone(),
            SymbolKind::Enum { variants: vec![] },
            None,
            span,
            enum_decl.is_pub,
        );
        if let Err(e) = self.scopes.define(base.clone(), sym_id, span) {
            self.errors.push(e);
        }
        if self.stdlib_mode {
            self.stdlib_symbols.insert(sym_id);
            if self.scopes.current() == ScopeId::GLOBAL {
                self.stdlib_types.entry(base.clone()).or_insert(sym_id);
            }
        }

        // Store type params for extend block resolution, implied ones
        // included: `extend Box2` on `struct Box2 { items: Vec<T> }` is
        // written for `T` as much as `extend Box2<T>` is.
        let params = with_implied(&enum_decl.type_params, rask_ast::type_params::enum_type_param_names(enum_decl));
        if !params.is_empty() {
            self.type_param_map.insert(sym_id, params);
        }

        let mut variant_syms = Vec::new();
        for variant in &enum_decl.variants {
            let variant_sym = self.symbols.insert(
                variant.name.clone(),
                SymbolKind::EnumVariant { enum_id: sym_id },
                None,
                span,
                enum_decl.is_pub,
            );
            // Don't register user-defined variants in the enclosing scope.
            // Access via qualified syntax: Enum.Variant. Only builtin
            // variants (Ok, Err, Some, None) are registered at top level
            // by register_builtin_enum.
            variant_syms.push((variant.name.clone(), variant_sym));
        }

        if let Some(sym) = self.symbols.get_mut(sym_id) {
            sym.kind = SymbolKind::Enum { variants: variant_syms };
        }
        sym_id
    }

    fn declare_interface(&mut self, interface_decl: &InterfaceDecl, span: Span) -> SymbolId {
        if let Some(e) = self.reserved_name_error(&interface_decl.name, span) {
            self.errors.push(e);
        }
        let interface_base = interface_decl.name.clone();
        self.check_shadows_import(&interface_base, span);

        let sym_id = self.symbols.insert(
            interface_decl.name.clone(),
            SymbolKind::Interface {
                methods: vec![],
                super_interfaces: interface_decl.super_interfaces.clone(),
            },
            None,
            span,
            interface_decl.is_pub,
        );
        if let Err(e) = self.scopes.define(interface_decl.name.clone(), sym_id, span) {
            self.errors.push(e);
        }
        // Like a stdlib struct or enum: `import fmt.Debug` meets this symbol
        // and has to know it is the stdlib's own, not the program's, or the
        // import collides with the very interface it names (#2243).
        if self.stdlib_mode {
            self.stdlib_symbols.insert(sym_id);
        }
        sym_id
    }

    // =========================================================================
    // Import Resolution
    // =========================================================================

    /// An import path that names no package this importer can reach. Inside
    /// a dependency, a dependency its manifest doesn't declare says so; one
    /// declared under a scope this build doesn't link says that; anything
    /// else is unknown.
    fn unknown_import(&self, path: &[String], importer: Option<PackageId>, span: Span) -> ResolveError {
        if let Some(name) = self.import_index.undeclared(path, importer) {
            let importer = importer
                .and_then(|i| self.import_index.key(i))
                .and_then(|k| k.split('.').next())
                .unwrap_or_default();
            return ResolveError::undeclared_dependency(importer.to_string(), name.to_string(), span);
        }
        let scope = path.first().and_then(|n| self.unlinked_scopes.get(n)).cloned();
        ResolveError::unknown_package_in_scope(path.to_vec(), scope, span)
    }

    fn resolve_import(&mut self, import_decl: &ImportDecl, decl_id: NodeId, span: Span) {
        let path = &import_decl.path;

        if path.is_empty() {
            self.errors.push(ResolveError::unknown_package(vec![], span));
            return;
        }

        self.record_glob_import(import_decl, span);

        // The package the path names, from the package this file is in:
        // `import pa.sub` binds `sub` (IM2), and so does `import sub` inside
        // `pa`.
        let importer = self.file_package_ids.get(&span.file_id).copied();
        let found = self.import_index.package(path, importer);
        let names_package = found.filter(|(_, n)| *n == path.len()).map(|(id, _)| id);

        if path.len() == 1 || names_package.is_some() {
            let pkg_name = path.last().unwrap();
            let binding_name = import_decl.alias.as_ref().unwrap_or(pkg_name).clone();
            if !import_decl.is_glob && !self.stdlib_mode && self.import_clashes(&binding_name) {
                return;
            }

            // A dependency the program declared outranks a stdlib module of
            // its name: `import json` with `json` in rask.toml means that
            // package. The stdlib's own imports mean the stdlib's modules.
            let stdlib_module = if path.len() == 1 && (self.stdlib_mode || names_package.is_none()) {
                BuiltinModuleKind::from_name(pkg_name.as_str())
            } else {
                None
            };

            if let Some(module_kind) = stdlib_module {
                let sym_id = self.symbols.insert(
                    binding_name.clone(),
                    SymbolKind::BuiltinModule { module: module_kind },
                    None,
                    span,
                    false,
                );
                // Stdlib decls share one scope with user code, so an import
                // *inside* the stdlib landed in the user's scope too — and
                // `stdlib/http.rk` imports `net` and `json`. That's why those
                // two, alone among the modules, worked with no import and were
                // reserved words a program couldn't name a local after (#780).
                // Marking the binding stdlib-owned puts them back under IM1:
                // `stdlib_module_needs_import` reports the missing import, and
                // `is_builtin_name` lets a user bind the name.
                if self.stdlib_mode {
                    self.stdlib_symbols.insert(sym_id);
                }
                if let Err(e) = self.scopes.define(binding_name.clone(), sym_id, span) {
                    self.errors.push(e);
                }
                // Stdlib modules always register companion types/enums into scope.
                // Module functions are accessed qualified (os.env), but types
                // (Command, File, Signal) are used unqualified per convention.
                self.register_module_functions(module_kind, span);
            } else if let Some(pkg_id) = names_package {
                // Another package — register it as a namespace
                if import_decl.is_glob {
                    // Glob import: bring all public symbols directly into scope
                    if let Some(exports) = self.package_exports.get(&pkg_id).cloned() {
                        for (name, sym_id) in &exports {
                            if !self.import_binds(name, &ImportItem::Package(*sym_id)) {
                                continue;
                            }
                            if let Err(e) = self.scopes.define(name.clone(), *sym_id, span) {
                                self.errors.push(e);
                            }
                            self.imported_symbols.entry(self.scopes.top_level()).or_default().insert(name.clone());
                        }
                    }
                    return;
                }
                let sym_id = self.symbols.insert(
                    binding_name.clone(),
                    SymbolKind::ExternalPackage { package_id: pkg_id },
                    None,
                    span,
                    false,
                );
                if let Err(e) = self.scopes.define(binding_name.clone(), sym_id, span) {
                    self.errors.push(e);
                }
            } else {
                self.errors.push(self.unknown_import(path, importer, span));
                self.failed_imports.insert(binding_name);
                return;
            }

            // Not in stdlib_mode: `imported_symbols` records what the *program*
            // imported, and `stdlib/http.rk`'s own `import net` is not that.
            // Recording it satisfied the import requirement for every user
            // program, so `net.tcp_listen(…)` compiled with no import while
            // every other module needed one (#780).
            if !self.stdlib_mode {
                self.imported_symbols.entry(self.scopes.top_level()).or_default().insert(binding_name.clone());
                self.imported_type_names.entry(self.scopes.top_level()).or_default().insert(binding_name.clone());
            }

            if import_decl.is_lazy {
                self.lazy_imports.insert(binding_name, path.clone());
            }
        } else {
            // Multi-segment import: import pkg.Name or import stdlib.Name
            let pkg_name = &path[0];
            let symbol_name = path.last().unwrap();
            let binding_name = import_decl.alias.as_ref().unwrap_or(symbol_name).clone();

            // Two imports offering different items under one name bind
            // neither; a use of the name is the error (`report_import_clash`).
            if import_decl.from_glob && !self.import_binds(&binding_name, &ImportItem::Stdlib(pkg_name.clone(), symbol_name.clone())) {
                return;
            }
            if !self.stdlib_mode && self.import_clashes(&binding_name) {
                return;
            }

            if let Some(existing_id) = self.scopes.lookup(&binding_name) {
                // Allow imports to replace builtins and stdlib-defined symbols
                let is_builtin = self.symbols.get(existing_id).map_or(false, |sym| {
                    matches!(
                        sym.kind,
                        SymbolKind::BuiltinFunction { .. }
                            | SymbolKind::BuiltinType { .. }
                            | SymbolKind::BuiltinModule { .. }
                    )
                });
                let is_stdlib = self.stdlib_symbols.contains(&existing_id);
                let is_imported = self.imported_here(&self.imported_symbols, &binding_name);
                // The stdlib's files are collected into one flat scope, so
                // `import async.spawn` in http.rk meets async.rk's own `spawn`
                // as if they were the same file. That's an artifact of the
                // flattening, not the ambiguity this error is about — and the
                // order depends on which file happens to be listed first.
                if !is_builtin && !is_stdlib && !is_imported && !self.stdlib_mode {
                    self.errors.push(ResolveError::shadows_import(
                        binding_name.clone(),
                        Self::owning_module(&binding_name),
                        span,
                    ));
                    return;
                }
            }

            // A member of another package: `import pa.f`, `import pa.sub.f`.
            if let Some((pkg_id, _)) = found.filter(|(_, n)| *n == path.len() - 1) {
                if let Some(exports) = self.package_exports.get(&pkg_id) {
                    if let Some(&exported_sym) = exports.get(symbol_name) {
                        // The decl resolves to what it imports, so tools can
                        // find the name the import writes.
                        self.resolutions.insert(decl_id, exported_sym);
                        // Bind the actual exported symbol into scope
                        if let Err(e) = self.scopes.define(binding_name.clone(), exported_sym, span) {
                            self.errors.push(e);
                        }
                        self.imported_symbols.entry(self.scopes.top_level()).or_default().insert(binding_name.clone());
                        if import_decl.is_lazy {
                            self.lazy_imports.insert(binding_name, path.clone());
                        }
                        return;
                    }
                }
            }

            // Check if the package is a known stdlib module — if so, the imported
            // symbol is a stdlib function/type being selectively imported.
            // Same question as the bare `import pkg` above, so the same answer.
            // This used to be its own `matches!` over module names, and the two
            // disagreed: `num` was here but not in the enum, `memory` and `sync`
            // in neither — so `import sync.Shared` fell through to the
            // unknown-package branch and bound `Shared` as a plain variable
            // (#977).
            if crate::is_builtin_module(pkg_name) {
                // A name the module doesn't have used to sail through and fail
                // much later — `import random.Rng` (renamed to `Random`) got a
                // plain variable binding, type-checked clean, and only broke at
                // codegen with "Function not found: Rng_from_seed" (#395).
                // The function set comes from the stub sources themselves, not
                // from a hand-maintained list — `io.stdin` is declared in
                // stdlib/io.rk but missing from the registry's IO_METHODS, and
                // a check stricter than the actual API is worse than no check.
                // A namespace member without `public` is the module's own, so
                // `import json.parse` names nothing a program can have (#1410).
                // `import std.reflect` names a submodule, not a symbol. Only
                // `std` has submodules: `import random.range` is the function,
                // though a `range` module exists too, and reading it as the
                // module left `range(1, 5)` with no type (#1604).
                let submodule = if pkg_name == "std" {
                    BuiltinModuleKind::from_name(symbol_name.as_str())
                } else {
                    None
                };
                let private_member = rask_stdlib::StubRegistry::load()
                    .lookup_method(pkg_name, symbol_name)
                    .is_some_and(|m| !m.is_pub);
                let known = Self::stdlib_module_exports(pkg_name).contains(&symbol_name.as_str())
                    || (rask_stdlib::mir_metadata::type_has_method(pkg_name, symbol_name) && !private_member)
                    || Self::stdlib_enum_variants(pkg_name, symbol_name).is_some()
                    // IM4 holds for an interface too: `import io.Reader`.
                    || rask_stdlib::modules::exports_interface(pkg_name, symbol_name)
                    || submodule.is_some();
                if !known && !self.stdlib_mode {
                    self.errors.push(ResolveError::no_such_stdlib_export(
                        pkg_name.clone(),
                        symbol_name.clone(),
                        Self::nearest_export(pkg_name, symbol_name),
                        span,
                    ));
                    return;
                }
                // IM2: `import std.io` names a module, not a symbol inside one, so
                // it has to bind the namespace exactly like a bare `import io`.
                // Without this the name kept whatever the stdlib had already put
                // in scope and the module's companion types never registered — the
                // program then compiled natively and died on the interpreter.
                if let Some(module_kind) = submodule {
                    let sym_id = self.symbols.insert(
                        binding_name.clone(),
                        SymbolKind::BuiltinModule { module: module_kind },
                        None,
                        span,
                        false,
                    );
                    if self.stdlib_mode {
                        self.stdlib_symbols.insert(sym_id);
                    }
                    if let Err(e) = self.scopes.define(binding_name.clone(), sym_id, span) {
                        self.errors.push(e);
                    }
                    self.register_module_functions(module_kind, span);
                // An *aliased* import takes the name it asks for even when
                // something already holds it. The gate was "only if nothing holds
                // it", and every type the stdlib declares is in the shared scope
                // — so `import time.Duration as Span` met `stdlib/builtins.rk`'s
                // own `Span`, registered nothing at all, and the alias had
                // nothing behind it (#923). The shadowing check above has
                // already rejected the case where the holder is the program's
                // own declaration, so reaching here means replacing is allowed.
                //
                // Un-aliased stays a no-op when the name is taken, because there
                // the holder is the stdlib's own declaration of the very thing
                // being imported, and re-deriving it can only lose information:
                // `num` declares both a `struct Wrapping` and a same-named
                // constructor function (type.overflow/W1 wants `Wrapping(5u32)`
                // to read as a call), and `import num.Wrapping` replaced the
                // function binding with the struct, so `Wrapping(33)` became
                // "`Wrapping<T: Integer>` is a struct, so calling it doesn't
                // construct one".
                } else if import_decl.alias.is_some()
                    || self.scopes.lookup(&binding_name).is_none()
                {
                    // Enums need special handling (register variants too)
                    if let Some(variants) = Self::stdlib_enum_variants(pkg_name, symbol_name) {
                        self.register_builtin_enum(symbol_name, variants);
                    } else {
                        let mut kind = self.resolve_stdlib_symbol(pkg_name, symbol_name);
                        // IM3: `import time.Duration as Span` means `Span` *is*
                        // `Duration`, not a new type that happens to sit where
                        // one goes. Bound as a plain struct, the name passed in a
                        // type position and had none of Duration's methods, so
                        // `Span.from_millis(1)` was "no method `from_millis`
                        // found for type `Span`" (#923). The checker turns this
                        // into a transparent alias, which is the same identity
                        // `import time.Duration` gets.
                        //
                        // A compiler-provided type is named through its module:
                        // `memory.Heap` is the built-in box even beside a
                        // program's own `enum Heap`, where bare `Heap` is the
                        // enum (#3089).
                        if binding_name != *symbol_name {
                            let target = match kind {
                                SymbolKind::Struct { .. } => Some(TypeExpr::named(symbol_name.clone())),
                                SymbolKind::BuiltinType { .. } => Some(TypeExpr::Named {
                                    path: vec![pkg_name.to_string(), symbol_name.clone()],
                                    args: Vec::new(),
                                    at: rask_ast::WrittenAt::NONE,
                                }),
                                _ => None,
                            };
                            if let Some(target) = target {
                                kind = SymbolKind::TypeAlias { target, from_import: true };
                            }
                        }
                        let sym_id = self.symbols.insert(
                            binding_name.clone(),
                            kind,
                            None,
                            span,
                            false,
                        );
                        // A binding the *stdlib* made for its own use is
                        // stdlib-owned, and IM1 only asks about those. Without
                        // this, io.rk's `import sync.Shared` left a plain symbol
                        // in the shared scope that looked like a program
                        // declaration, so `Shared` needed no import in any
                        // program — the same leak as #780, one layer down.
                        if self.stdlib_mode {
                            self.stdlib_symbols.insert(sym_id);
                        } else {
                            self.stdlib_imports.insert(sym_id);
                        }
                        if let Err(e) = self.scopes.define(binding_name.clone(), sym_id, span) {
                            self.errors.push(e);
                        }
                    }
                }
            } else if found.is_some() {
                // A package that has no public member of that name. Named
                // bare, so a private one is reported as private (E0877).
                self.errors.push(ResolveError::undefined(symbol_name.clone(), span));
                return;
            } else {
                self.errors.push(self.unknown_import(path, importer, span));
                self.failed_imports.insert(binding_name);
                return;
            }

            // Not in stdlib_mode: `imported_symbols` records what the *program*
            // imported, and `stdlib/http.rk`'s own `import net` is not that.
            // Recording it satisfied the import requirement for every user
            // program, so `net.tcp_listen(…)` compiled with no import while
            // every other module needed one (#780).
            if !self.stdlib_mode {
                self.imported_symbols.entry(self.scopes.top_level()).or_default().insert(binding_name.clone());
                // A type, an interface or a module namespace is a name IM8
                // protects. A function (`import async.spawn`) or an enum
                // variant is not.
                let is_type = rask_stdlib::modules::exports_type(pkg_name, symbol_name)
                    || rask_stdlib::modules::exports_interface(pkg_name, symbol_name)
                    || crate::symbol::module_builtin_type(pkg_name, symbol_name).is_some()
                    || crate::is_builtin_module(symbol_name);
                if is_type {
                    self.imported_type_names.entry(self.scopes.top_level()).or_default().insert(binding_name.clone());
                }
            }

            if import_decl.is_lazy {
                self.lazy_imports.insert(binding_name, path.clone());
            }
        }
    }

    fn resolve_export(&mut self, export_decl: &ExportDecl, span: Span) {
        for item in &export_decl.items {
            let path = &item.path;

            if path.is_empty() {
                self.errors.push(ResolveError::unknown_package(vec![], span));
                continue;
            }

            let export_name = item.alias.as_ref()
                .unwrap_or_else(|| path.last().unwrap());
            let _ = export_name;
        }
    }

    // =========================================================================
    // Pass 2: Body Resolution
    // =========================================================================

    /// Test and benchmark names are unique per file (std.testing/T1a).
    fn check_test_names(&mut self, decls: &[Decl]) {
        let mut seen: HashMap<(&'static str, u16, &str), Span> = HashMap::new();
        for decl in decls {
            let (kind, name) = match &decl.kind {
                DeclKind::Test(t) => ("test", t.name.as_str()),
                DeclKind::Benchmark(b) => ("benchmark", b.name.as_str()),
                _ => continue,
            };
            match seen.entry((kind, decl.span.file_id, name)) {
                std::collections::hash_map::Entry::Occupied(first) => {
                    self.errors.push(ResolveError::duplicate_test(
                        kind, name.to_string(), decl.span, *first.get(),
                    ));
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(decl.span);
                }
            }
        }
    }

    fn resolve_bodies(&mut self, decls: &[Decl]) {
        self.check_test_names(decls);
        for decl in decls {
            self.see_from(decl);
            match &decl.kind {
                DeclKind::Fn(fn_decl) => {
                    self.resolve_function(fn_decl);
                }
                // A method sees its owner's type parameters as well as its
                // own, so they go on the stack around every method.
                DeclKind::Struct(struct_decl) => {
                    self.push_type_params(Self::declared_type_params(&struct_decl.type_params));
                    for method in &struct_decl.methods {
                        self.resolve_method(method, &struct_decl.type_params);
                    }
                    self.pop_type_params();
                }
                DeclKind::Enum(enum_decl) => {
                    self.push_type_params(Self::declared_type_params(&enum_decl.type_params));
                    for method in &enum_decl.methods {
                        self.resolve_method(method, &enum_decl.type_params);
                    }
                    self.pop_type_params();
                }
                // A method with no default body still has a signature to check.
                DeclKind::Interface(interface_decl) => {
                    self.push_type_params(Self::declared_type_params(&interface_decl.type_params));
                    for method in &interface_decl.methods {
                        self.resolve_method(method, &[]);
                    }
                    self.pop_type_params();
                }
                DeclKind::Impl(impl_decl) => {
                    self.resolve_impl(decl.id, impl_decl);
                }
                DeclKind::Const(const_decl) => {
                    let Some(ScriptConst::Kept { reader }) = &const_decl.script else {
                        self.resolve_expr(&const_decl.init);
                        continue;
                    };
                    let script_vars: Vec<(String, Hidden)> = decls
                        .iter()
                        .find_map(|d| match &d.kind {
                            DeclKind::Fn(f) if is_entry(f) && d.span.file_id == decl.span.file_id => Some(&f.body),
                            _ => None,
                        })
                        .into_iter()
                        .flatten()
                        .flat_map(|s| s.bound_names())
                        .map(|n| (n, Hidden::SetByScript))
                        .collect();
                    if script_vars.iter().any(|(n, _)| *n == const_decl.name) {
                        self.errors.push(ResolveError {
                            kind: ResolveErrorKind::ScriptRebindsKeptConst {
                                konst: const_decl.name.clone(),
                                reader: reader.clone(),
                            },
                            span: const_decl.name_span,
                        });
                    }
                    self.kept_const = Some((const_decl.name.clone(), reader.clone()));
                    self.hidden_names.push(script_vars);
                    self.resolve_expr(&const_decl.init);
                    self.hidden_names.pop();
                    self.kept_const = None;
                }
                DeclKind::Test(test_decl) => {
                    // Test blocks are function-like: allow return for early exit
                    self.scopes.push(ScopeKind::Function(SymbolId(u32::MAX)));
                    for stmt in &test_decl.body {
                        self.resolve_stmt(stmt);
                    }
                    self.scopes.pop();
                }
                DeclKind::Benchmark(bench_decl) => {
                    self.scopes.push(ScopeKind::Function(SymbolId(u32::MAX)));
                    for stmt in &bench_decl.body {
                        self.resolve_stmt(stmt);
                    }
                    self.scopes.pop();
                }
                DeclKind::Import(_) => {}
                DeclKind::Export(_) => {}
                DeclKind::Extern(_) => {}
                DeclKind::CImport(_) => {}
                DeclKind::Union(_) => {}
                DeclKind::TypeAlias(_) => {}
                DeclKind::Annotation(ann) => {
                    // Field defaults are expressions; resolve so they can name consts.
                    for field in &ann.fields {
                        if let Some(default) = &field.default {
                            self.resolve_expr(default);
                        }
                    }
                }
            }
        }
    }

    fn resolve_function(&mut self, fn_decl: &FnDecl) {
        let fn_sym = self.scopes.lookup(&fn_decl.name);
        self.resolve_function_body(fn_decl, &[], fn_sym);
    }

    /// A method owns no name in module scope — its name belongs to its type. So
    /// it gets no symbol: looking one up by name would find a same-named free
    /// function and overwrite that function's parameters with this method's.
    fn resolve_method(&mut self, fn_decl: &FnDecl, outer_type_params: &[TypeParam]) {
        self.resolve_function_body(fn_decl, outer_type_params, None);
    }

    fn resolve_function_body(
        &mut self,
        fn_decl: &FnDecl,
        outer_type_params: &[TypeParam],
        fn_sym: Option<SymbolId>,
    ) {
        // A stdlib interface's default, copied into another type's `extend`
        // block (`Bytes implements io.Reader` inherits `read_text`, and so
        // does a type in another stdlib file). Its body says `IoError` and
        // calls io.rk's private helpers, so it resolves in io.rk's own scope,
        // the way io.rk's bodies do (#2944).
        let file_scope = rask_stdlib::stubs::is_stdlib_span(fn_decl.span)
            .then(|| self.stdlib_file_scope(fn_decl.span))
            .filter(|&scope| scope != self.scopes.top_level());
        if let Some(file_scope) = file_scope {
            let outer_scope = self.scopes.current();
            let outer_mode = self.stdlib_mode;
            self.scopes.enter(file_scope);
            let outer_see_root = self.scopes.set_see_root(true);
            self.stdlib_mode = true;
            self.resolve_function_body(fn_decl, outer_type_params, fn_sym);
            self.stdlib_mode = outer_mode;
            self.scopes.set_see_root(outer_see_root);
            self.scopes.enter(outer_scope);
            return;
        }
        let scope_kind = if let Some(sym_id) = fn_sym {
            ScopeKind::Function(sym_id)
        } else {
            ScopeKind::Function(SymbolId(u32::MAX))
        };
        self.scopes.push(scope_kind);
        let outer_allow = std::mem::replace(
            &mut self.allow_unused_variable,
            fn_decl.attrs.iter().filter_map(rask_ast::allow_names::allowed_name).any(|a| a == "unused_variable"),
        );

        // IM1 for the signature and for every `let`/`mut` annotation in the
        // body, with the function's type parameters in scope — a local
        // `let x: Output = …` inside `func f<Output>()` is the parameter, not
        // `os.Output`. The owner's are already on the stack (`resolve_bodies`).
        // Every function and method passes through here wherever it's
        // written, so no signature can miss the check.
        self.push_type_params(Self::declared_type_params(&fn_decl.type_params));
        for p in &fn_decl.params {
            if let Some(ty) = &p.ty {
                self.check_type_annotation(ty, p.name_span);
            }
        }
        if let Some(ret) = &fn_decl.ret_ty {
            self.check_type_annotation(ret, fn_decl.span);
        }

        // Register comptime type params from outer context (struct/enum extend)
        for tp in outer_type_params {
            if tp.is_comptime {
                let sym_id = self.symbols.insert(
                    tp.name.clone(),
                    SymbolKind::Variable { mutable: false },
                    tp.comptime_type.clone(),
                    Span::new(0, 0),
                    false,
                );
                self.comptime_params.insert(sym_id);
                let _ = self.scopes.define(tp.name.clone(), sym_id, Span::new(0, 0));
            }
        }

        // Register comptime type params from function's own generics
        for tp in &fn_decl.type_params {
            if tp.is_comptime {
                let sym_id = self.symbols.insert(
                    tp.name.clone(),
                    SymbolKind::Variable { mutable: false },
                    tp.comptime_type.clone(),
                    Span::new(0, 0),
                    false,
                );
                self.comptime_params.insert(sym_id);
                let _ = self.scopes.define(tp.name.clone(), sym_id, Span::new(0, 0));
            }
        }

        let mut param_syms = Vec::new();
        for param in &fn_decl.params {
            let param_sym = self.symbols.insert(
                param.name.clone(),
                SymbolKind::Parameter {
                    is_take: param.is_take,
                    is_mutate: param.is_mutate,
                    is_deleting: param.is_deleting,
                },
                param.ty.clone(),
                // Where it's declared: a later pass tells a parameter from a
                // local of the same name by it.
                param.name_span,
                false,
            );
            if let Err(e) = self.scopes.define(param.name.clone(), param_sym, Span::new(0, 0)) {
                self.errors.push(e);
            }
            param_syms.push(param_sym);

            if let Some(default) = &param.default {
                self.resolve_expr(default);
            }
        }

        if let Some(sym_id) = fn_sym {
            if let Some(sym) = self.symbols.get_mut(sym_id) {
                if let SymbolKind::Function { params, .. } = &mut sym.kind {
                    *params = param_syms;
                }
            }
        }

        for stmt in &fn_decl.body {
            self.resolve_stmt(stmt);
        }

        self.allow_unused_variable = outer_allow;
        self.pop_type_params();
        self.scopes.pop();
    }

    /// Keep a binding for the unused-variable warning when it's the program's
    /// own: not the stdlib's, and in a package build not a dependency's.
    fn record_local_binding(&mut self, sym_id: SymbolId, span: Span) {
        let other_package = self.current_package.is_some()
            && self.file_package_ids.get(&span.file_id) != self.current_package.as_ref();
        if !self.stdlib_mode && !self.allow_unused_variable && !other_package {
            self.local_bindings.push(sym_id);
        }
    }

    /// Resolve the declaration with what its package can see: its own
    /// scope, then builtins and the stdlib.
    fn see_from(&mut self, decl: &Decl) {
        let copy = self.instances.contains(&decl.id);
        // A copy of a dependency's template is declared in the program, which
        // reached it, but its body was written in the dependency and names
        // that package's private helpers. It reads them from the dependency's
        // scope, and falls back to the program's for what the copy added: the
        // program's types it was written out for, and other copies.
        let home = self
            .package_of(decl.span)
            .filter(|p| copy && !self.stdlib_mode && Some(*p) != self.current_package);
        self.code_package = match home {
            Some(pkg) => Some(Some(pkg)),
            None if copy => None,
            None => Some(self.package_of(decl.span)),
        };
        self.scopes.set_see_root((self.stdlib_mode && copy) || home.is_some());
        let scope = match home {
            Some(pkg) => *self.package_scopes.entry(pkg).or_insert_with(|| self.scopes.package_scope()),
            None => self.top_level_scope(decl),
        };
        self.scopes.enter(scope);
    }

    /// Resolve `expr` with the names of the package that wrote it. Desugar
    /// copies a field's default out of its struct declaration into each
    /// literal that leaves the field out, so `libpkg.Cfg()` in the program
    /// holds `Mode.Slow` written in libpkg; read with the program's names it
    /// meant the program's `Mode`, or the program's `seed()`.
    fn resolve_as_written(&mut self, expr: &Expr) {
        let written = self.package_of(expr.span);
        let foreign = !self.stdlib_mode
            && written.is_some()
            && self.code_package.is_some_and(|code| code != written);
        if !foreign {
            return self.resolve_expr(expr);
        }
        let outer_scope = self.scopes.current();
        let outer_code = self.code_package;
        let scope = match written.filter(|w| Some(*w) != self.current_package) {
            Some(pkg) => *self.package_scopes.entry(pkg).or_insert_with(|| self.scopes.package_scope()),
            None => ScopeId::ROOT,
        };
        self.scopes.enter(scope);
        self.code_package = Some(written);
        self.resolve_expr(expr);
        self.code_package = outer_code;
        self.scopes.enter(outer_scope);
    }

    /// Whether `decl` belongs to a package other than the one being built.
    /// A template's copy belongs to the program that reached it.
    fn in_dependency(&self, decl: &Decl) -> bool {
        !self.stdlib_mode
            && !self.instances.contains(&decl.id)
            && self.package_of(decl.span).is_some_and(|p| Some(p) != self.current_package)
    }

    /// Whether a dependency's function links under its own name: one C
    /// calls, and the entry point of a `src/` layout, where the root
    /// declares none.
    fn links_by_name(&self, decl: &Decl, f: &FnDecl) -> bool {
        f.abi.is_some()
            || (is_entry(f)
                && !self.root_has_entry
                && self.package_of(decl.span).is_some_and(|p| !self.external_packages.contains(&p)))
    }

    /// The link symbol of a dependency's function, const or C macro: `libpkg.helper`,
    /// which no identifier can spell, so it meets neither the program's
    /// `helper` nor another package's.
    fn dependency_symbol(&self, decl: &Decl, name: &str) -> Option<String> {
        if !self.in_dependency(decl) {
            return None;
        }
        let pkg = self.package_of(decl.span)?;
        Some(format!("{}.{}", self.symbol_prefixes.get(&pkg)?, name))
    }

    /// The top-level scope `decl` is declared in: the global one for the
    /// stdlib, else its package's own. A template's
    /// copy belongs to the program that reached it.
    fn top_level_scope(&mut self, decl: &Decl) -> ScopeId {
        if self.stdlib_mode {
            return self.stdlib_file_scope(decl.span);
        }
        if self.instances.contains(&decl.id) {
            return ScopeId::ROOT;
        }
        match self.package_of(decl.span).filter(|p| Some(*p) != self.current_package) {
            Some(pkg) => *self.package_scopes.entry(pkg).or_insert_with(|| self.scopes.package_scope()),
            None => ScopeId::ROOT,
        }
    }

    /// The scope of the stdlib file `span` is in.
    fn stdlib_file_scope(&mut self, span: Span) -> ScopeId {
        *self.stdlib_file_scopes.entry(span.file_id).or_insert_with(|| self.scopes.package_scope())
    }

    /// The package a span's file belongs to; `None` outside a package build.
    fn package_of(&self, span: Span) -> Option<crate::PackageId> {
        self.file_package_ids.get(&span.file_id).copied()
    }

    /// The code at `span` refers to `name`, which may be what an import
    /// brought in. A dotted name (`Shape.Circle`, `pkg.Struct`) counts as
    /// its first segment, the part an import binds.
    fn note_use(&mut self, name: &str, span: Span) {
        if self.stdlib_mode {
            return;
        }
        let root = name.split('.').next().unwrap_or(name);
        // A local with the import's name hides it: in `func f(time: i64)`,
        // reading `time` reads the parameter.
        // Another package's constant is what `import pkg.{LIMIT}` bound, so
        // reading it is a use of that import.
        let pkg = self.package_of(span);
        let local = self.scopes.lookup(root).and_then(|id| self.symbols.get(id)).is_some_and(|sym| match sym.kind {
            SymbolKind::Variable { .. } | SymbolKind::Parameter { .. } => true,
            SymbolKind::Constant { .. } => self.package_of(sym.span) == pkg,
            _ => false,
        });
        if local {
            return;
        }
        if !self.bound_by_program(root) {
            self.report_import_clash(root, span);
        }
        self.used_names.insert((pkg, root.to_string()));
    }

    /// The interfaces a declaration names outside any type annotation: bounds
    /// on its type parameters, the interface an `implements` block is for, a
    /// `type X = Y implements …` list, an interface's super-interfaces. An import used only there is still used,
    /// and a stdlib one named with no import is an error.
    fn note_interface_uses(&mut self, decl: &Decl) {
        if self.stdlib_mode {
            return;
        }
        let mut tys: Vec<&TypeExpr> = Vec::new();
        fn bounds(params: &[TypeParam]) -> impl Iterator<Item = &TypeExpr> {
            params.iter().flat_map(|p| p.bounds.iter().map(|b| &b.ty))
        }
        match &decl.kind {
            DeclKind::Fn(f) => tys.extend(bounds(&f.type_params)),
            DeclKind::Struct(s) => tys.extend(bounds(&s.type_params)),
            DeclKind::Enum(e) => tys.extend(bounds(&e.type_params)),
            DeclKind::TypeAlias(a) => {
                tys.extend(bounds(&a.type_params));
                tys.extend(a.with_interfaces.iter());
            }
            DeclKind::Interface(t) => {
                tys.extend(bounds(&t.type_params));
                tys.extend(t.super_interfaces.iter());
                for m in &t.methods {
                    tys.extend(bounds(&m.type_params));
                }
            }
            DeclKind::Impl(i) => {
                tys.extend(bounds(&i.where_bounds));
                tys.extend(i.interface.iter());
                for m in &i.methods {
                    tys.extend(bounds(&m.type_params));
                }
            }
            _ => {}
        }
        let mut roots: Vec<(String, bool)> = Vec::new();
        for ty in tys {
            ty.walk_paths(&mut |path| roots.push((path[0].clone(), path.len() > 1)));
        }
        // IM1 holds here too: `W: Writer` needs `import io` like `w: Writer`
        // does (#2379). Reporting also notes the use.
        for (root, head) in roots {
            self.report_unimported(&root, decl.span, head);
        }
    }

    /// The names a declaration's annotations use: a user annotation's own
    /// name (`@validate`, `@liba.validate`) and anything named in its
    /// arguments (`@default(Color.Red)`).
    fn note_annotation_uses(&mut self, decl: &Decl) {
        if self.stdlib_mode {
            return;
        }
        let mut uses: Vec<(String, Span)> = Vec::new();
        rask_ast::attr::each_attr(decl, &mut |attr| {
            uses.push((attr.path[0].clone(), attr.span));
            for arg in attr.args.iter().flatten() {
                if let rask_ast::attr::AttrValue::Expr(e) = &arg.value {
                    rask_ast::visit::walk_expr(e, &mut |e| {
                        if let ExprKind::Ident(name) = &e.kind {
                            uses.push((name.clone(), e.span));
                        }
                    });
                }
            }
        });
        for (name, span) in uses {
            self.note_use(&name, span);
        }
    }

    /// Keep a glob import for its warning (modules/IM6). A dependency's own
    /// globs are its author's to hear about, and the stdlib's never reach the
    /// program.
    fn record_glob_import(&mut self, import_decl: &ImportDecl, span: Span) {
        let other_package = self.current_package.is_some()
            && self.package_of(span) != self.current_package;
        if import_decl.is_glob && !self.stdlib_mode && !other_package {
            self.glob_imports.push(crate::GlobImport { path: import_decl.path.clone(), span });
        }
    }

    /// Keep an import for the unused-import warning when it's the program's
    /// own. A glob import binds names the program never wrote, so there's no
    /// one name to look for; IM6 already warns about it. One the compiler
    /// supplied was never the program's to remove.
    fn record_program_import(&mut self, import_decl: &ImportDecl, span: Span) {
        let other_package = self.current_package.is_some()
            && self.package_of(span) != self.current_package;
        if self.stdlib_mode || other_package || import_decl.is_glob || import_decl.implicit {
            return;
        }
        let Some(last) = import_decl.path.last() else { return };
        let binding = import_decl.alias.clone().unwrap_or_else(|| last.clone());
        self.program_imports.push(crate::ProgramImport {
            binding,
            span,
            member_span: import_decl.member_span,
            package: self.package_of(span),
        });
    }

    /// Whether anything in its package refers to `import` by its binding.
    fn import_used(&self, import: &crate::ProgramImport) -> bool {
        self.used_names.contains(&(import.package, import.binding.clone()))
    }

    /// Imports nothing in their package refers to (tool.warnings/W1).
    fn unused_imports(&self) -> Vec<crate::UnusedImport> {
        let mut unused: Vec<crate::UnusedImport> = self
            .program_imports
            .iter()
            .filter_map(|i| {
                (!self.import_used(i)).then(|| crate::UnusedImport {
                    name: i.binding.clone(),
                    span: i.span,
                    member_span: i.member_span,
                })
            })
            .collect();
        unused.sort_by_key(|u| (u.span.file_id, u.span.start));
        unused
    }

    /// `let`/`mut` bindings nothing reads (tool.warnings/W3). `_` in front
    /// of the name says it's meant. Assigning a binding isn't reading it, so
    /// `mut total = 0` followed only by `total = 5` is still unused.
    fn unused_locals(&self) -> Vec<crate::UnusedLocal> {
        let read: HashSet<SymbolId> = self
            .resolutions
            .iter()
            .filter(|(node, _)| !self.write_only.contains(node))
            .map(|(_, sym)| *sym)
            .chain(self.discarded.iter().copied())
            .collect();
        let mut unused: Vec<crate::UnusedLocal> = self
            .local_bindings
            .iter()
            .filter(|sym| !read.contains(sym))
            .filter_map(|sym| self.symbols.get(*sym))
            .filter(|sym| !sym.name.starts_with('_'))
            .map(|sym| crate::UnusedLocal { name: sym.name.clone(), span: sym.span })
            .collect();
        unused.sort_by_key(|u| (u.span.file_id, u.span.start));
        unused.dedup_by_key(|u| (u.span.file_id, u.span.start));
        unused
    }

    fn resolve_impl(&mut self, id: NodeId, impl_decl: &ImplDecl) {
        // Look up type params from the target type's declaration
        // The declaration's parameters under the names the header gives them:
        // in `extend Buf<M>`, `Buf<comptime N: usize>`'s length is `M`, and
        // `extend Buf<3>` names none.
        let args = impl_decl.target_ty.args();
        let outer_params: Vec<_> = self
            .extended_type_params(impl_decl)
            .into_iter()
            .enumerate()
            .filter_map(|(pos, mut tp)| {
                if !args.is_empty() {
                    tp.name = args.get(pos)?.bare_name()?.to_string();
                }
                Some(tp)
            })
            .collect();
        let params = self.extend_header_params.get(&id).cloned().unwrap_or_else(|| self.header_params(impl_decl));
        self.push_type_params(params.into_iter().collect());
        for method in &impl_decl.methods {
            self.resolve_method(method, &outer_params);
        }
        self.pop_type_params();
    }

    // =========================================================================
    // Statement Resolution
    // =========================================================================

    fn resolve_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr(expr) | StmtKind::ComptimeIf(expr) => {
                self.resolve_expr(expr);
            }
            StmtKind::Mut { name, name_span, ty, init } => {
                self.resolve_expr(init);
                if let Some(e) = self.reserved_name_error(name, *name_span) {
                    self.errors.push(e);
                }
                // IM1 on a local's annotation. `check_annotations` walks
                // declarations, so it never looked inside a body — and
                // `let d: Duration = …` with no import was the most ordinary way
                // to write the thing this rule exists to reject.
                if let Some(ty) = ty {
                    self.check_type_annotation(ty, *name_span);
                }
                let sym_id = self.symbols.insert(
                    name.clone(),
                    SymbolKind::Variable { mutable: true },
                    ty.clone(),
                    *name_span,
                    false,
                );
                if let Err(e) = self.scopes.define(name.clone(), sym_id, stmt.span) {
                    self.errors.push(e);
                }
                self.statement_symbols.insert(stmt.id, sym_id);
                self.record_local_binding(sym_id, *name_span);
            }
            StmtKind::Let { name, name_span, ty, init } => {
                self.resolve_expr(init);
                if let Some(e) = self.reserved_name_error(name, *name_span) {
                    self.errors.push(e);
                }
                if let Some(ty) = ty {
                    self.check_type_annotation(ty, *name_span);
                }
                let sym_id = self.symbols.insert(
                    name.clone(),
                    SymbolKind::Variable { mutable: false },
                    ty.clone(),
                    *name_span,
                    false,
                );
                if let Err(e) = self.scopes.define(name.clone(), sym_id, stmt.span) {
                    self.errors.push(e);
                }
                self.statement_symbols.insert(stmt.id, sym_id);
                self.record_local_binding(sym_id, *name_span);
            }
            StmtKind::MutTuple { patterns, init } => {
                self.resolve_expr(init);
                self.reject_repeated_bindings(rask_ast::stmt::tuple_pats_flat_names(patterns), stmt.span);
                for name in rask_ast::stmt::tuple_pats_flat_names(patterns) {
                    let sym_id = self.symbols.insert(
                        name.to_string(),
                        SymbolKind::Variable { mutable: true },
                        None,
                        stmt.span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(name.to_string(), sym_id, stmt.span) {
                        self.errors.push(e);
                    }
                }
            }
            StmtKind::LetTuple { patterns, init } => {
                self.resolve_expr(init);
                self.reject_repeated_bindings(rask_ast::stmt::tuple_pats_flat_names(patterns), stmt.span);
                for name in rask_ast::stmt::tuple_pats_flat_names(patterns) {
                    let sym_id = self.symbols.insert(
                        name.to_string(),
                        SymbolKind::Variable { mutable: false },
                        None,
                        stmt.span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(name.to_string(), sym_id, stmt.span) {
                        self.errors.push(e);
                    }
                }
            }
            StmtKind::LetPattern { pattern, init, is_mut, else_branch } => {
                self.resolve_expr(init);
                // The else runs when the pattern didn't match: its names
                // aren't bound there.
                if let Some(e) = else_branch {
                    self.resolve_expr(e);
                }
                self.resolve_pattern(pattern, *is_mut);
            }
            StmtKind::Assign { target, value, op } => {
                self.resolve_expr(target);
                // `x += 1` reads `x`; only a plain `x = …` doesn't.
                if op.is_none() && matches!(target.kind, ExprKind::Ident(_)) {
                    self.write_only.insert(target.id);
                }
                self.resolve_expr(value);
            }
            StmtKind::Return(value) => {
                if !self.scopes.in_function() {
                    self.errors.push(ResolveError::invalid_return(stmt.span));
                }
                if let Some(v) = value {
                    self.resolve_expr(v);
                }
            }
            StmtKind::Break { label, value } => {
                if let Some(lbl) = label {
                    if !self.scopes.label_in_scope(lbl) {
                        self.errors.push(ResolveError::invalid_break(Some(lbl.clone()), stmt.span));
                    }
                } else if !self.scopes.in_loop() {
                    self.errors.push(ResolveError::invalid_break(None, stmt.span));
                } else if value.is_some() && self.scopes.innermost_loop_is_comptime() {
                    self.errors.push(ResolveError::break_value_from_comptime_for(stmt.span));
                }
                match value {
                    // `break x` reads either way, and the parser picks the value
                    // reading when no enclosing loop is labelled `x`. If `x`
                    // isn't a variable either, say which two things it failed to
                    // be — "undefined symbol, add an import" sends a misspelled
                    // label off in the wrong direction entirely.
                    Some(v) => match &v.kind {
                        ExprKind::Ident(name) if self.scopes.lookup(name).is_none() => {
                            self.errors.push(ResolveError::unknown_break_target(
                                name.clone(),
                                self.scopes.labels_in_scope(),
                                v.span,
                            ));
                        }
                        _ => self.resolve_expr(v),
                    },
                    None => {}
                }
            }
            StmtKind::Continue(label) => {
                if let Some(lbl) = label {
                    if !self.scopes.label_in_scope(lbl) {
                        self.errors.push(ResolveError::invalid_continue(Some(lbl.clone()), stmt.span));
                    }
                } else if !self.scopes.in_loop() {
                    self.errors.push(ResolveError::invalid_continue(None, stmt.span));
                }
            }
            StmtKind::While { label, cond, body } => {
                // The condition's bindings reach the body and nothing after
                // the loop; each iteration binds them afresh.
                self.scopes.push(ScopeKind::Block);
                self.resolve_cond(cond, true);
                self.hidden_names.push(self.names_bound_inside_unsafe(cond));
                self.scopes.push(ScopeKind::Loop { label: label.clone() });
                for s in body {
                    self.resolve_stmt(s);
                }
                self.scopes.pop();
                self.hidden_names.pop();
                self.scopes.pop();
            }
            StmtKind::WhileLet { label, pattern, expr, body } => {
                self.resolve_expr(expr);
                self.scopes.push(ScopeKind::Loop { label: label.clone() });
                self.resolve_pattern(pattern, false);
                for s in body {
                    self.resolve_stmt(s);
                }
                self.scopes.pop();
            }
            StmtKind::Loop { label, body } => {
                self.scopes.push(ScopeKind::Loop { label: label.clone() });
                for s in body {
                    self.resolve_stmt(s);
                }
                self.scopes.pop();
            }
            StmtKind::For { label, binding, mutate, iter, body } => {
                self.resolve_expr(iter);
                self.scopes.push(ScopeKind::Loop { label: label.clone() });
                let names = match binding {
                    ForBinding::Single(name) => vec![name.clone()],
                    ForBinding::Tuple(names) => names.clone(),
                };
                self.reject_repeated_bindings(names.iter().map(String::as_str), stmt.span);
                for name in &names {
                    let sym_id = self.symbols.insert(
                        name.clone(),
                        SymbolKind::Variable { mutable: *mutate },
                        None,
                        stmt.span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(name.clone(), sym_id, stmt.span) {
                        self.errors.push(e);
                    }
                }
                for s in body {
                    self.resolve_stmt(s);
                }
                self.scopes.pop();
            }
            StmtKind::Ensure { body, catch_handler } => {
                self.scopes.push(ScopeKind::Block);
                let first = self.symbols.len() as u32;
                for s in body {
                    self.resolve_stmt(s);
                }
                self.body_locals.insert(stmt.id, first..self.symbols.len() as u32);
                self.scopes.pop();
                if let Some((name, handler)) = catch_handler {
                    self.scopes.push(ScopeKind::Block);
                    let sym_id = self.symbols.insert(
                        name.clone(),
                        SymbolKind::Variable { mutable: false },
                        None,
                        stmt.span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(name.clone(), sym_id, stmt.span) {
                        self.errors.push(e);
                    }
                    for s in handler {
                        self.resolve_stmt(s);
                    }
                    self.scopes.pop();
                }
            }
            StmtKind::Comptime(body) => {
                self.scopes.push(ScopeKind::Block);
                for s in body {
                    self.resolve_stmt(s);
                }
                self.scopes.pop();
            }
            StmtKind::ComptimeFor { binding, iter, body } => {
                self.resolve_expr(iter);
                // A loop for `break` and `continue`: they act on the
                // comptime loop (ctrl.comptime/CT70).
                self.scopes.push(ScopeKind::ComptimeLoop);
                let names = match binding {
                    ForBinding::Single(name) => vec![name.clone()],
                    ForBinding::Tuple(names) => names.clone(),
                };
                for name in &names {
                    let sym_id = self.symbols.insert(
                        name.clone(),
                        SymbolKind::Variable { mutable: false },
                        None,
                        stmt.span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(name.clone(), sym_id, stmt.span) {
                        self.errors.push(e);
                    }
                }
                for s in body {
                    self.resolve_stmt(s);
                }
                self.scopes.pop();
            }
            StmtKind::NamedArg { name, value } => {
                self.resolve_expr(name);
                self.resolve_expr(value);
            }
            // An unknown name is the checker's to report.
            StmtKind::Discard { name, .. } => {
                if let Some(sym_id) = self.scopes.lookup(name) {
                    self.statement_symbols.insert(stmt.id, sym_id);
                    self.discarded.insert(sym_id);
                }
            }
        }
    }

    // =========================================================================
    // Expression Resolution
    // =========================================================================

    /// IM1: the module `name` would have to be imported from, or `None` when the
    /// program may use it as it stands.
    ///
    /// A stdlib name is in scope where the program asked for it and nowhere
    /// else. The stdlib's own source is resolved alongside the program into one
    /// scope, so every module (`struct math { }`) and every type it declares
    /// landed in the program's namespace whether it imported them or not:
    /// `math.sin(x)` compiled and ran natively while the interpreter, which
    /// binds a module only when it sees the import, rejected the same program at
    /// runtime (#723). This started as the module half of that. The types were
    /// left out on purpose — "only module names, so `Vec` and the others that are
    /// genuinely always in scope are untouched" — which let all 65 of the
    /// stdlib's public types resolve bare, `Duration.seconds(1)` with no import
    /// anywhere (#977).
    ///
    /// Three sources of owned names, because no one of them has all of them:
    ///
    /// - module names, from the stub sources;
    /// - types the stdlib declares in a `.rk` file, from the stub registry;
    /// - types the compiler provides on a module's behalf with no declaration
    ///   anywhere — `Heap`, the atomics, the SIMD vectors. Those aren't in the
    ///   registry's type names, so asking the stubs alone reported them as an
    ///   undeclared type instead of a missing import.
    ///
    /// A name the program declares itself is its own, imported or not, and
    /// `is_always_in_scope` is the exception BI1 names.
    ///
    /// `head` says `name` qualifies another (`async.cancelled()`). Every module
    /// counts there, not only those `import_for` knows by a namespace type:
    /// `async` keeps its functions at file level. A bare `int` in a type is a
    /// foreign primitive's name, not a module missing its import.
    fn needs_import_from(&self, name: &str, head: bool) -> Option<String> {
        if self.stdlib_mode
            || self.imported_here(&self.imported_symbols, name)
            || crate::symbol::is_always_in_scope(name)
        {
            return None;
        }
        // Bound to something the program declared → not the stdlib's name here.
        if let Some(sym_id) = self.scopes.lookup(name) {
            if !self.stdlib_symbols.contains(&sym_id) {
                return None;
            }
        }
        import_for(name).or_else(|| (head && rask_stdlib::modules::qualifier_needs_import(name)).then(|| name.to_string()))
    }

    /// Report `name` as needing an import, once. True when it did.
    fn report_missing_import(&mut self, name: &str, span: Span) -> bool {
        self.report_unimported(name, span, false)
    }

    /// The same for a module that qualifies a name: `json` in
    /// `json.JsonError.ParseError("x")`.
    fn report_missing_module(&mut self, name: &str, span: Span) -> bool {
        self.report_unimported(name, span, true)
    }

    fn report_unimported(&mut self, name: &str, span: Span, head: bool) -> bool {
        self.note_use(name, span);
        if !self.stdlib_mode && !self.bound_by_program(name) && self.report_import_clash(name, span) {
            return true;
        }
        let Some(module) = self.needs_import_from(name, head) else { return false };
        if !self.reported_missing_imports.insert(name.to_string()) {
            // Already said. Still "yes, this name needs an import" for callers
            // deciding whether to fall through to a worse message.
            return true;
        }
        self.errors.push(ResolveError::module_not_imported(
            name.to_string(),
            Some(module),
            span,
        ));
        true
    }

    /// The type-parameter names a declaration introduces.
    fn declared_type_params(params: &[TypeParam]) -> HashSet<String> {
        params.iter().map(|p| p.name.clone()).collect()
    }

    /// The type parameters an `extend` block puts in scope for its header and
    /// methods, in order.
    ///
    /// The header names the declaration's parameters by position and may
    /// rename them (GF6), and may introduce more than it has (`extend
    /// Sequence<(K, V)>`). So a word in the header is a parameter unless it
    /// names a type in scope here: `extend Holder<i64>` is about `i64`, and
    /// `extend Holder<Duration>` is about the stdlib's `Duration` only where
    /// `time` is imported; elsewhere `Duration` is a new name for `Holder`'s
    /// parameter. A word that repeats the declaration's own name at that
    /// position is that parameter, whatever else it could name. A header with
    /// no arguments (`extend Wrapper`) keeps the declaration's names. Each
    /// `where` bound names one too.
    /// The type parameters of the declaration an `extend` block's header
    /// names, found the way the header's name is read where it is written.
    /// By name, a program's `struct Shared` with no parameters read the
    /// stdlib `Shared<T, S>`'s, and its `extend Shared { func clone }` was
    /// filed for a `Shared<T, S>` the struct isn't.
    fn extended_type_params(&self, i: &ImplDecl) -> Vec<TypeParam> {
        let sym = match &i.target_ty {
            TypeExpr::Named { path, .. } => match path.as_slice() {
                [name] => self.scopes.lookup(name),
                [module, name] => self.module_type(module, name),
                _ => None,
            },
            _ => None,
        };
        sym.and_then(|s| self.type_param_map.get(&s)).cloned().unwrap_or_default()
    }

    fn header_params(&self, i: &ImplDecl) -> Vec<String> {
        let declared: Vec<String> = self.extended_type_params(i).into_iter().map(|p| p.name).collect();
        let args = i.target_ty.args();
        let mut out: Vec<String> = if args.is_empty() { declared.clone() } else { Vec::new() };
        let mut add = |name: &str| {
            if !out.iter().any(|o| o == name) {
                out.push(name.to_string());
            }
        };
        for (pos, arg) in args.iter().enumerate() {
            if let Some(word) = arg.bare_name() {
                if declared.get(pos).is_some_and(|d| d == word) {
                    add(word);
                    continue;
                }
            }
            let mut words = Vec::new();
            arg.walk_paths(&mut |path| {
                if let [word] = path {
                    words.push(word.clone());
                }
            });
            for word in words {
                if !self.names_type_in_scope(&word) {
                    add(&word);
                }
            }
        }
        for tp in &i.where_bounds {
            add(&tp.name);
        }
        out
    }

    /// Does `name`, written bare in a type, name a type in scope here: one the
    /// language always has, one the program declares, or a stdlib type it
    /// imported? A stdlib type nobody imported isn't in scope (IM1).
    fn names_type_in_scope(&self, name: &str) -> bool {
        if crate::symbol::is_builtin_type(name) || crate::symbol::PRELUDE_ENUMS.contains(&name) {
            return true;
        }
        if self.needs_import_from(name, false).is_some() {
            return false;
        }
        if self.imported_here(&self.imported_symbols, name) {
            return true;
        }
        self.scopes.lookup(name).and_then(|id| self.symbols.get(id)).is_some_and(|sym| {
            matches!(
                sym.kind,
                SymbolKind::Struct { .. }
                    | SymbolKind::Enum { .. }
                    | SymbolKind::Interface { .. }
                    | SymbolKind::BuiltinType { .. }
                    | SymbolKind::TypeAlias { .. }
            )
        })
    }

    fn push_type_params(&mut self, names: HashSet<String>) {
        self.type_param_scopes.push(names);
    }

    fn pop_type_params(&mut self) {
        self.type_param_scopes.pop();
    }

    /// Is `name` a type parameter of some enclosing declaration?
    fn is_type_param(&self, name: &str) -> bool {
        self.type_param_scopes.iter().any(|f| f.contains(name))
    }

    /// IM1 for a type annotation: every stdlib type it names needs its import.
    /// A dotted path is rooted at its first segment: `time.Duration` needs
    /// `time` in scope and says nothing about a bare `Duration`. A path
    /// through a package (`libpkg.Dog`, `c.Rect`) must name one of its
    /// members.
    fn check_type_annotation(&mut self, ty: &TypeExpr, span: Span) {
        if self.stdlib_mode {
            return;
        }
        // A first segment with more after it is a module: `collections` in
        // `collections.Vec<i64>` needs its import even though `collections`
        // has no namespace type.
        let mut lengths: Vec<String> = Vec::new();
        ty.walk_array_lengths(&mut |len| lengths.push(len.to_string()));
        for len in lengths {
            if self.is_type_param(&len) {
                continue;
            }
            if let Some(id) = self.scopes.lookup(&len) {
                self.length_reads.insert(id);
            }
        }
        let mut paths: Vec<Vec<String>> = Vec::new();
        ty.walk_paths(&mut |path| paths.push(path.to_vec()));
        paths.retain(|p| !self.is_type_param(&p[0]));
        for path in paths {
            self.report_unimported(&path[0], span, path.len() > 1);
            let [pkg, member] = path.as_slice() else { continue };
            let Some(sym) = self.scopes.lookup(pkg).and_then(|id| self.symbols.get(id)) else { continue };
            if let SymbolKind::ExternalPackage { package_id } = sym.kind {
                self.package_member(package_id, pkg, member, span);
            }
        }
    }

    /// IM1 over the type annotations outside any function: fields, payloads,
    /// consts, aliases, extend headers. Signatures and bodies get theirs in
    /// `resolve_function_body`.
    ///
    /// A pass of its own, run once `collect_declarations` has seen all the
    /// imports. Checking a field where it's declared would make the answer depend
    /// on whether the `import` line happened to come first in the file.
    fn check_annotations(&mut self, decls: &[Decl]) {
        for decl in decls {
            self.see_from(decl);
            self.note_interface_uses(decl);
            self.note_annotation_uses(decl);
            match &decl.kind {
                DeclKind::Struct(s) => {
                    self.push_type_params(Self::declared_type_params(&s.type_params));
                    for f in &s.fields {
                        self.check_type_annotation(&f.ty, f.ty_span);
                    }
                    self.pop_type_params();
                }
                DeclKind::Union(u) => {
                    for f in &u.fields {
                        self.check_type_annotation(&f.ty, f.ty_span);
                    }
                }
                DeclKind::Enum(e) => {
                    self.push_type_params(Self::declared_type_params(&e.type_params));
                    for v in &e.variants {
                        for f in &v.fields {
                            self.check_type_annotation(&f.ty, f.ty_span);
                        }
                    }
                    self.pop_type_params();
                }
                // Function and method signatures are checked along with their
                // bodies, in `resolve_function_body`.
                // Decided here, once every import is in: what a header word
                // names depends on them.
                DeclKind::Impl(i) => {
                    let params = self.header_params(i);
                    self.extend_header_params.insert(decl.id, params.clone());
                    self.push_type_params(params.into_iter().collect());
                    self.check_type_annotation(&i.target_ty, decl.span);
                    self.pop_type_params();
                }
                DeclKind::Const(c) => {
                    if let Some(ty) = &c.ty {
                        self.check_type_annotation(ty, decl.span);
                    }
                }
                DeclKind::TypeAlias(a) => self.check_type_annotation(&a.target, decl.span),
                _ => {}
            }
        }
    }

    /// The left of a `.`. A bare word bound to nothing that names a module
    /// is that module's missing import: `async.cancelled()` without `import
    /// async`, where `async` has no namespace type to stand in for it.
    fn resolve_qualifier(&mut self, object: &Expr) {
        if let ExprKind::Ident(name) = &object.kind {
            if self.scopes.lookup(name).is_none() && self.report_missing_module(name, object.span) {
                return;
            }
        }
        self.resolve_expr(object);
    }

        fn resolve_name(&mut self, expr: &Expr, name: &str) {
        if let Some(sym_id) = self.scopes.lookup(name) {
            self.report_missing_import(name, expr.span);
            self.resolutions.insert(expr.id, sym_id);
            return;
        }
        // A name a module owns is a missing import, not a missing declaration.
        // `Heap` and the atomics have no declaration anywhere, so once they
        // stopped being always-in-scope they read as "unknown type `Heap`"
        // with a fix suggesting the program declare one.
        if self.report_missing_import(name, expr.span) {
            return;
        }
        let hidden = self.hidden_names.iter().rev().flatten().find(|(n, _)| n == name);
        if let Some((_, why)) = hidden {
            let kind = match *why {
                Hidden::ReadInElse => ResolveErrorKind::ReadInElse { name: name.to_string() },
                Hidden::InsideUnsafe { unsafe_span, test } => {
                    ResolveErrorKind::BoundInsideUnsafe { name: name.to_string(), unsafe_span, test }
                }
                Hidden::SetByScript => {
                    let (konst, reader) = self.kept_const.clone().expect("a script variable is hidden only from a kept const");
                    ResolveErrorKind::ConstReadsScriptVariable { name: name.to_string(), konst, reader }
                }
            };
            self.errors.push(ResolveError { kind, span: expr.span });
            return;
        }
        let similar = rask_diagnostics::suggestions::closest(name, self.scopes.visible_names());
        self.errors.push(ResolveError {
            kind: ResolveErrorKind::UndefinedSymbol { name: name.to_string(), similar },
            span: expr.span,
        });
    }

    fn resolve_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Int(_, _) | ExprKind::Float(_, _) | ExprKind::String(_) |
            ExprKind::StringInterp(_) | ExprKind::Bytes(_) | ExprKind::EmbedFile { .. } | ExprKind::Char(_) | ExprKind::Bool(_) | ExprKind::None => {}
            ExprKind::Ident(name) => self.resolve_name(expr, name),
            ExprKind::GenericName { name, type_args, .. } => {
                self.resolve_name(expr, name);
                for arg in type_args {
                    self.check_type_annotation(arg, expr.span);
                }
            }
            // Named by declaration: nothing to look up.
            ExprKind::Type(_) => {}
            ExprKind::Binary { op: BinOp::And | BinOp::Or, .. }
            | ExprKind::Unary { op: UnaryOp::Not, .. }
            | ExprKind::IsPattern { .. }
            | ExprKind::IsPresent { .. } => {
                self.resolve_cond(expr, false);
            }
            ExprKind::Binary { left, right, .. } => {
                self.resolve_expr(left);
                self.resolve_expr(right);
            }
            ExprKind::Unary { operand, .. } => {
                self.resolve_expr(operand);
            }
            ExprKind::Call { func, args } => {
                // `spawn(|| …)` and `spawn_with(…)` were functions once. A task
                // is a block now, and "undefined symbol" would send the reader
                // looking for an import.
                let old_spawn = matches!(&func.kind, ExprKind::Ident(n)
                    if (n == "spawn" || n == "spawn_with") && self.scopes.lookup(n).is_none());
                if let (true, ExprKind::Ident(n)) = (old_spawn, &func.kind) {
                    self.errors.push(ResolveError {
                        kind: crate::error::ResolveErrorKind::SpawnTakesABlock {
                            form: n.clone(),
                            receiver: None,
                            handed: Self::handed_to_spawn_with(n, args),
                        },
                        span: expr.span,
                    });
                } else {
                    self.resolve_expr(func);
                }
                for arg in args {
                    self.resolve_expr(&arg.expr);
                }
            }
            ExprKind::MethodCall { object, method, args, .. }
                if (method == "spawn" || method == "spawn_with")
                    && matches!(&object.kind, ExprKind::Ident(n)
                        if (n == "Thread" || n == "ThreadPool") && !self.names_program_type(n)) =>
            {
                let receiver = object.name().map(str::to_string);
                self.errors.push(ResolveError {
                    kind: crate::error::ResolveErrorKind::SpawnTakesABlock {
                        form: format!("{}.{}", receiver.as_deref().unwrap_or(""), method),
                        receiver,
                        handed: Self::handed_to_spawn_with(method, args),
                    },
                    span: expr.span,
                });
                self.resolve_expr(object);
                for arg in args {
                    self.resolve_expr(&arg.expr);
                }
            }
            ExprKind::MethodCall { object, method, type_args, args, .. } => {
                for arg in type_args.iter().flatten() {
                    self.check_type_annotation(arg, expr.span);
                }
                // Check for calls on external packages: lib.greet()
                if let Some(name) = object.name() {
                    self.note_use(name, object.span);
                    if let Some(sym_id) = self.scopes.lookup(name) {
                        if let Some(sym) = self.symbols.get(sym_id) {
                            if let SymbolKind::ExternalPackage { package_id } = &sym.kind {
                                let pkg_id = *package_id;
                                self.resolutions.insert(object.id, sym_id);
                                if let Some(method_sym) = self.package_member(pkg_id, name, method, expr.span) {
                                    self.resolutions.insert(expr.id, method_sym);
                                }
                                for arg in args {
                                    self.resolve_expr(&arg.expr);
                                }
                                return;
                            }
                            // `async.cancelled()` — a free function the module
                            // exports, reached through it (IM1). It's the same
                            // function bare `cancelled()` names, so the call node
                            // points at that symbol and the checker turns the
                            // call into the bare one (#1349).
                            if let SymbolKind::BuiltinModule { module } = &sym.kind {
                                if let Some(fn_sym) = self.module_free_function(module.name(), method) {
                                    self.report_missing_module(name, object.span);
                                    self.resolutions.insert(object.id, sym_id);
                                    self.resolutions.insert(expr.id, fn_sym);
                                    for arg in args {
                                        self.resolve_expr(&arg.expr);
                                    }
                                    return;
                                }
                            }
                        }
                    }
                }
                // `T.zero()`: a function the bounds on `T` require, called on
                // the type parameter itself (`type.generics/GF7`). The name is
                // a type here, so it has no value to resolve.
                let names_type_param = matches!(&object.kind, ExprKind::Ident(n)
                    if self.is_type_param(n) && self.scopes.lookup(n).is_none());
                if !names_type_param {
                    self.resolve_qualifier(object);
                }
                for arg in args {
                    self.resolve_expr(&arg.expr);
                }
            }
            ExprKind::Field { object, field, type_args, .. } => {
                for arg in type_args {
                    self.check_type_annotation(arg, expr.span);
                }
                if let Some(name) = object.name() {
                    self.note_use(name, object.span);
                    // Check for qualified access on external packages
                    if let Some(sym_id) = self.scopes.lookup(name) {
                        if let Some(sym) = self.symbols.get(sym_id) {
                            if let SymbolKind::ExternalPackage { package_id } = &sym.kind {
                                let pkg_id = *package_id;
                                self.resolutions.insert(object.id, sym_id);
                                if let Some(field_sym) = self.package_member(pkg_id, name, field, expr.span) {
                                    self.resolutions.insert(expr.id, field_sym);
                                }
                                return;
                            }
                            // `io.IoError`, `time.Instant`: a type the module
                            // exports, named through it. The node points at the
                            // type, so lowering reads which type it is instead
                            // of matching the spelling against every layout.
                            if let SymbolKind::BuiltinModule { module } = sym.kind {
                                if let Some(ty) = self.module_type(module.name(), field) {
                                    self.report_missing_module(name, object.span);
                                    self.resolutions.insert(object.id, sym_id);
                                    self.resolutions.insert(expr.id, ty);
                                    return;
                                }
                            }
                            // The same inside a stdlib body, where the head
                            // is the module's namespace `struct os { }`: the
                            // stdlib shares one scope, so that struct hides
                            // the module binding an `import os` makes. Left
                            // bound to the struct, `os.Command` named nothing
                            // and lowering read `os` as a variable (#2347).
                            if self.stdlib_mode && matches!(sym.kind, SymbolKind::Struct { .. }) {
                                if let Some(module) = BuiltinModuleKind::from_name(name) {
                                    if let Some(ty) = self.module_type(module.name(), field) {
                                        let module_sym = self.stdlib_module_symbol(module, object.span);
                                        self.resolutions.insert(object.id, module_sym);
                                        self.resolutions.insert(expr.id, ty);
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    if self.imported_here(&self.imported_symbols, name) {
                        // Resolve the imported identifier so the type checker
                        // has a proper NodeId → SymbolId mapping.
                        if let Some(sym_id) = self.scopes.lookup(name) {
                            self.resolutions.insert(object.id, sym_id);
                        }
                        return;
                    }
                    // Skip resolution for primitive type constants (u64.MAX, etc.)
                    if Self::is_primitive_type(name) {
                        return;
                    }
                }
                self.resolve_qualifier(object);
            }
            ExprKind::OptionalField { object, .. } => {
                self.resolve_expr(object);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.resolve_expr(object);
                self.resolve_expr(field_expr);
            }
            ExprKind::Index { object, index } => {
                self.resolve_expr(object);
                self.resolve_expr(index);
            }
            ExprKind::Block(stmts) => {
                self.scopes.push(ScopeKind::Block);
                for stmt in stmts {
                    self.resolve_stmt(stmt);
                }
                self.scopes.pop();
            }
            ExprKind::If { cond, then_branch, else_branch } => {
                // The condition's bindings reach the then-branch only. The
                // else runs when a test failed, so they have no value there.
                self.scopes.push(ScopeKind::Block);
                self.resolve_cond(cond, true);
                self.hidden_names.push(self.names_bound_inside_unsafe(cond));
                self.resolve_expr(then_branch);
                self.hidden_names.pop();
                self.scopes.pop();
                if let Some(else_br) = else_branch {
                    // Names bound inside an `unsafe` aren't visible in the
                    // then-branch either, but in the else the plain reason
                    // is the one that holds: the test failed.
                    let mut hidden: Vec<(String, Hidden)> =
                        self.cond_binding_names(cond).into_iter().map(|n| (n, Hidden::ReadInElse)).collect();
                    hidden.extend(self.names_bound_inside_unsafe(cond).into_iter().map(|(n, _)| (n, Hidden::ReadInElse)));
                    self.hidden_names.push(hidden);
                    self.resolve_expr(else_br);
                    self.hidden_names.pop();
                }
            }
            ExprKind::IfLet { expr, pattern, then_branch, else_branch, else_binding } => {
                self.resolve_expr(expr);
                self.scopes.push(ScopeKind::Block);
                self.resolve_pattern(pattern, false);
                self.resolve_expr(then_branch);
                self.scopes.pop();
                if let Some(else_br) = else_branch {
                    let hidden = rask_ast::stmt::pattern_binding_names(pattern)
                        .into_iter()
                        .filter(|n| !self.pattern_name_is_not_a_binding(n))
                        .map(|n| (n, Hidden::ReadInElse))
                        .collect();
                    self.hidden_names.push(hidden);
                    // ER22: `else as e` scopes its binding to the else branch.
                    self.scopes.push(ScopeKind::Block);
                    if let Some(name) = else_binding {
                        self.define_pattern_binding(name, false, Span::new(0, 0));
                    }
                    self.resolve_expr(else_br);
                    self.scopes.pop();
                    self.hidden_names.pop();
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.resolve_expr(scrutinee);
                for arm in arms {
                    self.scopes.push(ScopeKind::Block);
                    self.resolve_pattern(&arm.pattern, false);
                    let mut hidden = Vec::new();
                    if let Some(guard) = &arm.guard {
                        self.resolve_cond(guard, true);
                        hidden = self.names_bound_inside_unsafe(guard);
                    }
                    self.hidden_names.push(hidden);
                    self.resolve_expr(&arm.body);
                    self.hidden_names.pop();
                    self.scopes.pop();
                }
            }
            ExprKind::Try { expr: inner } | ExprKind::Take { place: inner } => {
                self.resolve_expr(inner);
            }
            ExprKind::Catch { value, ref clause } => {
                self.resolve_expr(value);
                // The binder scopes to the handler body only. `_` binds nothing.
                self.scopes.push(ScopeKind::Block);
                if !clause.is_discard() {
                    let sym_id = self.symbols.insert(
                        clause.binder.clone(),
                        SymbolKind::Variable { mutable: false },
                        None,
                        Span::new(0, 0),
                        false,
                    );
                    if let Err(e) = self.scopes.define(clause.binder.clone(), sym_id, Span::new(0, 0)) {
                        self.errors.push(e);
                    }
                }
                self.resolve_expr(&clause.body);
                self.scopes.pop();
            }
            ExprKind::Unwrap { expr: inner, message, .. } => {
                self.resolve_expr(inner);
                if let Some(m) = message {
                    self.resolve_expr(m);
                }
            }
            ExprKind::NullCoalesce { value, default } => {
                self.resolve_expr(value);
                self.resolve_expr(default);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.resolve_expr(s);
                }
                if let Some(e) = end {
                    self.resolve_expr(e);
                }
            }
            ExprKind::StructLit { name, type_args, fields, spread, comptime_fields, declared, .. } => {
                if declared.is_none() {
                    self.note_qualified_name(name, expr.span);
                }
                for arg in type_args {
                    self.check_type_annotation(arg, expr.span);
                }
                for s in comptime_fields {
                    self.resolve_stmt(s);
                }
                if declared.is_some() {
                    // A template copy's `T(…)`: named by declaration.
                } else if !comptime_fields.is_empty() && self.is_type_param(name) {
                    // `T(comptime for …)` in a generic: the type is named
                    // once template expansion substitutes it.
                } else if let Some(sym_id) = self.scopes.lookup(name) {
                    self.resolutions.insert(expr.id, sym_id);
                } else if name.contains('.') {
                    // Qualified name: Enum.Variant or pkg.Struct
                    let parts: Vec<&str> = name.splitn(2, '.').collect();
                    if let Some(sym_id) = self.scopes.lookup(parts[0]) {
                        // Check if this is a package-qualified struct literal
                        if let Some(sym) = self.symbols.get(sym_id) {
                            if let SymbolKind::ExternalPackage { package_id } = &sym.kind {
                                let pkg_id = *package_id;
                                // `pkg.Shape.Circle(r: 2)` is the package's
                                // `Shape`, as `Shape.Circle(r: 2)` is the
                                // program's own.
                                let member = parts[1].split('.').next().unwrap_or(parts[1]);
                                if let Some(struct_sym) = self.package_member(pkg_id, parts[0], member, expr.span) {
                                    self.resolutions.insert(expr.id, struct_sym);
                                }
                            } else {
                                self.resolutions.insert(expr.id, sym_id);
                            }
                        } else {
                            self.resolutions.insert(expr.id, sym_id);
                        }
                    } else if !self.report_missing_module(parts[0], expr.span) {
                        // An unimported module's `csv.CsvError.MissingColumn(…)`
                        // is "`csv` is not in scope" and nothing more.
                        self.errors.push(ResolveError::undefined(name.clone(), expr.span));
                    }
                } else {
                    self.errors.push(ResolveError::undefined(name.clone(), expr.span));
                }
                for field in fields {
                    self.resolve_as_written(&field.value);
                }
                if let Some(s) = spread {
                    self.resolve_expr(s);
                }
            }
            ExprKind::Array(elements) => {
                for elem in elements {
                    self.resolve_expr(elem);
                }
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.resolve_expr(value);
                self.resolve_expr(count);
            }
            ExprKind::Tuple(elements) => {
                for elem in elements {
                    self.resolve_expr(elem);
                }
            }
            ExprKind::UsingBlock { args, body, .. } => {
                for arg in args {
                    self.resolve_expr(&arg.expr);
                }
                self.scopes.push(ScopeKind::Block);
                for stmt in body {
                    self.resolve_stmt(stmt);
                }
                self.scopes.pop();
            }
            ExprKind::WithAs { bindings, body } => {
                for binding in bindings.iter() {
                    self.resolve_expr(&binding.source);
                }
                self.scopes.push(ScopeKind::Block);
                for binding in bindings {
                    let sym_id = self.symbols.insert(
                        binding.name.clone(),
                        SymbolKind::Variable { mutable: true },
                        None,
                        expr.span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(binding.name.clone(), sym_id, expr.span) {
                        self.errors.push(e);
                    }
                }
                for stmt in body {
                    self.resolve_stmt(stmt);
                }
                self.scopes.pop();
            }
            ExprKind::Closure { params, ret_ty, body } => {
                self.reject_repeated_bindings(params.iter().map(|p| p.name.as_str()), expr.span);
                self.scopes.push(ScopeKind::Closure);
                for ty in params.iter().filter_map(|p| p.ty.as_ref()).chain(ret_ty) {
                    self.check_type_annotation(ty, expr.span);
                }
                let first = self.symbols.len() as u32;
                for param in params {
                    let sym_id = self.symbols.insert(
                        param.name.clone(),
                        SymbolKind::Parameter {
                            is_take: param.is_take,
                            is_mutate: param.is_mutate,
                            is_deleting: false,
                        },
                        param.ty.clone(),
                        param.name_span,
                        false,
                    );
                    if let Err(e) = self.scopes.define(param.name.clone(), sym_id, expr.span) {
                        self.errors.push(e);
                    }
                }
                self.resolve_expr(body);
                self.body_locals.insert(expr.id, first..self.symbols.len() as u32);
                self.scopes.pop();
            }
            ExprKind::Spawn { receiver, args, body, .. } => {
                if let Some(r) = receiver {
                    self.resolve_expr(r);
                }
                for a in args {
                    self.resolve_expr(&a.expr);
                }
                self.resolve_expr(body);
            }
            ExprKind::Cast { expr: inner, .. } | ExprKind::Convert { expr: inner, .. } => {
                self.resolve_expr(inner);
            }
            ExprKind::Loop { label, body } => {
                self.scopes.push(ScopeKind::Loop { label: label.clone() });
                for stmt in body {
                    self.resolve_stmt(stmt);
                }
                self.scopes.pop();
            }
            ExprKind::Unsafe { body } => {
                self.scopes.push(ScopeKind::Block);
                for stmt in body {
                    self.resolve_stmt(stmt);
                }
                self.scopes.pop();
            }
            ExprKind::Comptime { body } => {
                self.scopes.push(ScopeKind::Block);
                for stmt in body {
                    self.resolve_stmt(stmt);
                }
                self.scopes.pop();
            }
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                self.resolve_expr(condition);
                if let Some(msg) = message {
                    self.resolve_expr(msg);
                }
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    match &arm.kind {
                        rask_ast::expr::SelectArmKind::Recv { channel, binding } => {
                            self.resolve_expr(channel);
                            // The binding is a new variable in the arm body scope
                            let sym_id = self.symbols.insert(
                                binding.clone(),
                                SymbolKind::Variable { mutable: false },
                                None,
                                arm.body.span,
                                false,
                            );
                            self.scopes.push(ScopeKind::Block);
                            if let Err(e) = self.scopes.define(binding.clone(), sym_id, arm.body.span) {
                                self.errors.push(e);
                            }
                            self.resolve_expr(&arm.body);
                            self.scopes.pop();
                        }
                        rask_ast::expr::SelectArmKind::Send { channel, value } => {
                            self.resolve_expr(channel);
                            self.resolve_expr(value);
                            self.resolve_expr(&arm.body);
                        }
                        rask_ast::expr::SelectArmKind::Default => {
                            self.resolve_expr(&arm.body);
                        }
                    }
                }
            }
        }
    }

    // =========================================================================
    // Pattern Resolution
    // =========================================================================

    /// Does `name` mean a type here: a struct, enum, interface or builtin
    /// (primitives included)? A stdlib module's name doesn't count. Each
    /// module is declared as a field-less struct named after itself
    /// (`struct time {}`), so it looks like a type, and it is never one a
    /// pattern tests for.
    fn names_a_type(&self, name: &str) -> bool {
        let Some(sym) = self.scopes.lookup(name).and_then(|id| self.symbols.get(id)) else {
            return false;
        };
        matches!(
            sym.kind,
            SymbolKind::Struct { .. }
                | SymbolKind::Enum { .. }
                | SymbolKind::Interface { .. }
                | SymbolKind::BuiltinType { .. }
        ) && !rask_stdlib::modules::is_module(name)
    }

    /// A bare name in a pattern that already means a variant or a type.
    fn pattern_name_is_not_a_binding(&self, name: &str) -> bool {
        self.names_a_type(name)
            || self
                .scopes
                .lookup(name)
                .and_then(|id| self.symbols.get(id))
                .is_some_and(|sym| match sym.kind {
                    SymbolKind::EnumVariant { .. } => true,
                    // `MAX_RETRIES => …` compares against the constant
                    // (type.enums/PM9). Capitals never bind, so only a
                    // capitalised name can mean one.
                    SymbolKind::Variable { mutable: false } | SymbolKind::Constant { .. } => {
                        !rask_ast::expr::pattern_name_binds(name)
                    }
                    _ => false,
                })
    }

    /// Resolve a condition, defining its `is` and `? as` bindings in the
    /// current scope. `&&` carries a binding to its right operand and, when
    /// `onward`, to whatever the caller resolves next in this scope: the
    /// then-branch, the loop body, the match arm. `||` and `!` carry nothing,
    /// since the side that ran may not be the one that bound.
    ///
    /// A binding that reaches nothing is still defined, so a read of it isn't
    /// also "undefined symbol"; the checker reports it, since only the checker
    /// knows that `Null` in `self is Null` is a variant and binds nothing.
    fn resolve_cond(&mut self, cond: &Expr, onward: bool) {
        match &cond.kind {
            ExprKind::Binary { op: BinOp::And, left, right } => {
                if !onward {
                    self.scopes.push(ScopeKind::Block);
                }
                self.resolve_cond(left, true);
                self.resolve_cond(right, onward);
                if !onward {
                    self.scopes.pop();
                }
            }
            ExprKind::Binary { op: BinOp::Or, left, right } => {
                self.resolve_cond(left, false);
                self.resolve_cond(right, false);
            }
            ExprKind::Unary { op: UnaryOp::Not, operand } => self.resolve_cond(operand, false),
            ExprKind::IsPattern { expr, pattern } => {
                self.resolve_expr(expr);
                self.resolve_pattern(pattern, false);
            }
            ExprKind::IsPresent { expr, binding, .. } => {
                self.resolve_expr(expr);
                if let Some(name) = binding {
                    let first = self.symbols.len() as u32;
                    self.define_pattern_binding(name, false, Span::new(0, 0));
                    self.pattern_bindings.insert(cond.id, first..first + 1);
                }
            }
            _ => self.resolve_expr(cond),
        }
    }

    /// The names a condition binds for the branch it guards: those of the
    /// tests along its top-level `&&` chain.
    fn cond_binding_names(&self, cond: &Expr) -> Vec<String> {
        match &cond.kind {
            ExprKind::Binary { op: BinOp::And, left, right } => {
                let mut names = self.cond_binding_names(left);
                names.extend(self.cond_binding_names(right));
                names
            }
            ExprKind::IsPattern { pattern, .. } => rask_ast::stmt::pattern_binding_names(pattern)
                .into_iter()
                .filter(|n| !self.pattern_name_is_not_a_binding(n))
                .collect(),
            ExprKind::IsPresent { binding: Some(name), .. } => vec![name.clone()],
            _ => Vec::new(),
        }
    }

    /// The names bound by tests that `cond`'s `&&` chain wraps whole in
    /// `unsafe`, each with that `unsafe`'s span. `unsafe e` means
    /// `unsafe { e }` (mem.unsafe, expression form), so in
    /// `if unsafe p.q? as q` the `unsafe` takes the whole `p.q? as q` and
    /// `q` ends with it. The `unsafe` takes the rest of the chain too, so
    /// `unsafe a? as x && unsafe b? as y` nests the second inside the first.
    fn names_bound_inside_unsafe(&self, cond: &Expr) -> Vec<(String, Hidden)> {
        match &cond.kind {
            ExprKind::Binary { op: BinOp::And, left, right } => {
                let mut names = self.names_bound_inside_unsafe(left);
                names.extend(self.names_bound_inside_unsafe(right));
                names
            }
            ExprKind::Unsafe { body } => {
                let mut names = Vec::new();
                for s in body {
                    let rask_ast::stmt::StmtKind::Expr(e) = &s.kind else { continue };
                    self.collect_tests(e, cond.span, &mut names);
                    names.extend(self.names_bound_inside_unsafe(e));
                }
                names
            }
            _ => Vec::new(),
        }
    }

    /// The bindings of the tests along `cond`'s `&&` chain, each marked as
    /// swallowed by the `unsafe` at `unsafe_span`.
    fn collect_tests(&self, cond: &Expr, unsafe_span: Span, out: &mut Vec<(String, Hidden)>) {
        match &cond.kind {
            ExprKind::Binary { op: BinOp::And, left, right } => {
                self.collect_tests(left, unsafe_span, out);
                self.collect_tests(right, unsafe_span, out);
            }
            ExprKind::IsPattern { .. } => out.extend(
                self.cond_binding_names(cond)
                    .into_iter()
                    .map(|n| (n, Hidden::InsideUnsafe { unsafe_span, test: UnsafeTest::Pattern })),
            ),
            ExprKind::IsPresent { binding: Some(name), .. } => out.push((
                name.clone(),
                Hidden::InsideUnsafe { unsafe_span, test: UnsafeTest::Present },
            )),
            _ => {}
        }
    }

    /// Note `pattern` if the name it binds would hide a module constant its
    /// own package declared. Asked here rather than in the checker because
    /// only the resolver's scopes know which package's names a body sees: a
    /// library's `limit => …` binds freely beside the program's
    /// `const limit` (#2118).
    fn note_constant_hidden(&mut self, name: &str, pattern: &Pattern) {
        let Some(id) = self.scopes.lookup(name) else { return };
        let Some(sym) = self.symbols.get(id) else { return };
        if matches!(sym.kind, SymbolKind::Constant { .. }) && self.package_of(sym.span) == self.package_of(pattern.span) {
            self.patterns_hiding_constants.insert(pattern.id);
        }
    }

    /// `at` is where the name is written: the binding pattern's span, or
    /// `Span::new(0, 0)` for a name with no node of its own (`else as e`,
    /// `is present as v`).
    fn define_pattern_binding(&mut self, name: &str, mutable: bool, at: Span) {
        let sym_id = self.symbols.insert(name.to_string(), SymbolKind::Variable { mutable }, None, at, false);
        if let Err(e) = self.scopes.define(name.to_string(), sym_id, at) {
            self.errors.push(e);
        }
    }

    /// Resolve the names a pattern tests for and declare the ones it binds;
    /// `mutable` is set by `mut Circle(r) = s else { … }`.
    fn resolve_pattern(&mut self, pattern: &Pattern, mutable: bool) {
        let first = self.symbols.len() as u32;
        self.resolve_pattern_names(pattern, mutable);
        let end = self.symbols.len() as u32;
        if end > first {
            self.pattern_bindings.insert(pattern.id, first..end);
        }
    }

    /// A variant or type a pattern or a struct-style literal names. A module
    /// at its head needs an import like it does anywhere else:
    /// `io.IoError.NotFound(p)` with no `import io` names nothing. In a
    /// pattern the checker could only say it can't match, not why (#2298); a
    /// literal `json.JsonError.ParseError("x")` compiled (#2856). A type at
    /// its head doesn't: `JoinError.Panicked(m)` names a variant of the
    /// matched value's type, which the checker finds from the value.
    fn note_qualified_name(&mut self, name: &str, span: Span) {
        match name.split_once('.') {
            Some((head, _)) if rask_stdlib::modules::is_module(head) => {
                self.report_missing_module(head, span);
            }
            _ => self.note_use(name, span),
        }
    }

    fn resolve_pattern_names(&mut self, pattern: &Pattern, mutable: bool) {
        match &pattern.kind {
            PatternKind::Wildcard => {}
            PatternKind::Ident(name) => {
                // A bare name that already means a variant or a type isn't a
                // new binding. `r is Fault` tests the branch (type.errors/ER27)
                // and binds nothing, which is how the checker reads it, but
                // the name was declared as a variable here anyway. It then
                // shadowed the type for the rest of the scope, so a later
                // `Fault.Mine` resolved to a variable nobody had typed and
                // failed with "couldn't work out the type" (#1026).
                //
                // Except a stdlib module's name. Each module is declared as a
                // field-less struct named after itself (`struct time {}`), so
                // it looks like a type here, and it is never one a pattern
                // tests for. `EngineStart(time) => …` binds `time`.
                // A dotted name (`ReceiveError.Cancelled`, `j.JsonError`)
                // names a variant or a type; a binding is one identifier.
                if name.contains('.') || self.pattern_name_is_not_a_binding(name) {
                    self.note_qualified_name(name, pattern.span);
                    // A constant read here is a use like any other, also one
                    // reached through its package: `libpkg.LIMIT => …`.
                    let through_package = name.split_once('.').and_then(|(head, member)| {
                        let sym = self.symbols.get(self.scopes.lookup(head)?)?;
                        let SymbolKind::ExternalPackage { package_id } = sym.kind else { return None };
                        self.package_exports.get(&package_id)?.get(member).copied()
                    });
                    if let Some(id) = through_package.or_else(|| self.scopes.lookup(name)) {
                        if matches!(self.symbols.get(id).map(|s| &s.kind), Some(SymbolKind::Variable { .. } | SymbolKind::Constant { .. })) {
                            self.resolutions.insert(pattern.id, id);
                        }
                    }
                    return;
                }
                self.note_constant_hidden(name, pattern);
                self.define_pattern_binding(name, mutable, pattern.span);
            }
            PatternKind::Literal(expr) => {
                self.resolve_expr(expr);
            }
            PatternKind::Constructor { name, fields, .. } => {
                self.note_qualified_name(name, pattern.span);
                for field_pattern in fields {
                    self.resolve_pattern(field_pattern, mutable);
                }
            }
            PatternKind::Struct { name, fields, .. } => {
                self.note_qualified_name(name, pattern.span);
                for (field, _, field_pattern) in fields {
                    // `Cash(amount: i32)`: after the colon goes a pattern, and a
                    // bare type name there tests the field's type (ER27); it
                    // binds nothing. Whether the test means anything depends on
                    // the field's type, which only the checker has: on a union
                    // or optional field it is a real test, and on a field of
                    // exactly that type it is the learner's rename, E0423.
                    //
                    // Either way an arm body that uses `amount` must reach the
                    // checker instead of dying here as "undefined symbol".
                    // `amount` is declared tentatively, and the checker only
                    // lets a use through when it bound the name itself. An
                    // outer `amount` is left alone: a tentative one would
                    // shadow it.
                    if let PatternKind::Ident(ty) = &field_pattern.kind {
                        if ty != field && self.names_a_type(ty) && self.scopes.lookup(field).is_none() {
                            let sym_id = self.symbols.insert(
                                field.clone(),
                                SymbolKind::Variable { mutable: false },
                                None,
                                Span::new(0, 0),
                                false,
                            );
                            if self.scopes.define(field.clone(), sym_id, Span::new(0, 0)).is_ok() {
                                self.field_type_pattern_names.insert(
                                    sym_id,
                                    crate::FieldTypePattern {
                                        pattern: name.clone(),
                                        field: field.clone(),
                                        ty: ty.clone(),
                                    },
                                );
                            }
                        }
                    }
                    self.resolve_pattern(field_pattern, mutable);
                }
            }
            PatternKind::Tuple(patterns) => {
                for p in patterns {
                    self.resolve_pattern(p, mutable);
                }
            }
            PatternKind::Or(patterns) => {
                for p in patterns {
                    self.resolve_pattern(p, mutable);
                }
            }
            PatternKind::Range { .. } => {}
            PatternKind::TypePat { ty, binding } => {
                self.check_type_annotation(ty, pattern.span);
                if let Some(name) = binding {
                    self.note_constant_hidden(name, pattern);
                    let sym_id = self.symbols.insert(
                        name.clone(),
                        SymbolKind::Variable { mutable: false },
                        None,
                        Span::new(0, 0),
                        false,
                    );
                    if let Err(e) = self.scopes.define(name.clone(), sym_id, Span::new(0, 0)) {
                        self.errors.push(e);
                    }
                }
            }
        }
    }
}

/// An extern signature as the user wrote it, for the conflict message.
fn render_extern_sig(abi: &str, params: &[TypeExpr], ret_ty: &Option<TypeExpr>) -> String {
    let params: Vec<String> = params.iter().map(TypeExpr::source).collect();
    let params = params.join(", ");
    match ret_ty.as_ref().filter(|r| **r != TypeExpr::Unit) {
        Some(ret) => format!("extern \"{}\" func({}) -> {}", abi, params, ret.source()),
        None => format!("extern \"{}\" func({})", abi, params),
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ResolveErrorKind;
    use crate::ResolveInput;
    use rask_ast::decl::{Decl, DeclKind, ImportDecl};

    fn make_import_decl(path: Vec<&str>, alias: Option<&str>, is_glob: bool, is_lazy: bool) -> Decl {
        Decl {
            id: NodeId(0),
            kind: DeclKind::Import(ImportDecl {
                path: path.into_iter().map(String::from).collect(),
                alias: alias.map(String::from),
                is_glob,
                is_lazy,
                implicit: false,
                from_glob: false,
                member_span: None,
                name_span: None,
            }),
            span: Span::new(0, 10),
        }
    }

    /// Parse `source` as if it were the stdlib file with `file_id`, its node
    /// ids starting at `first_id`.
    fn parse_as_stdlib_file(source: &str, file_id: u16, first_id: u32) -> Vec<Decl> {
        let lexed = rask_lexer::Lexer::new_with_file_id(source, file_id).tokenize();
        assert!(lexed.is_ok());
        rask_parser::Parser::new_with_file_id(lexed.tokens, first_id, file_id).parse().decls
    }

    /// Two stdlib files each keep a private `Target` and `is_secure` of their
    /// own. Each file's code reaches its own: they used to share one table,
    /// so the second file's call reached the first file's function (#2944).
    #[test]
    fn stdlib_files_keep_their_private_names_apart() {
        let source = |field: &str| {
            format!(
                "struct Target {{ {field}: bool }}\n\
                 func is_secure(t: Target) -> bool {{ return t.{field} }}\n\
                 public func probe_{field}() -> bool {{ return is_secure(Target({field}: true)) }}\n"
            )
        };
        let base = rask_stdlib::stubs::STDLIB_FILE_ID_BASE;
        let mut stdlib = parse_as_stdlib_file(&source("a"), base, 10_000_000);
        stdlib.extend(parse_as_stdlib_file(&source("b"), base + 1, 20_000_000));
        let resolved = crate::resolve(ResolveInput { decls: &[], stdlib: &stdlib, package: None, copies: &Default::default() })
            .unwrap_or_else(|errs| panic!("two files' private names clash: {errs:?}"));

        let mut reached = 0;
        for (node, sym) in &resolved.resolutions {
            let sym = resolved.symbols.get(*sym).unwrap();
            if sym.name != "is_secure" && sym.name != "Target" {
                continue;
            }
            let used_in = if node.0 < 20_000_000 { base } else { base + 1 };
            assert_eq!(sym.span.file_id, used_in, "`{}` at {node:?} reached another file's", sym.name);
            reached += 1;
        }
        assert!(reached >= 4, "expected uses of both names in both files, found {reached}");
    }

    #[test]
    fn test_stdlib_import() {
        let decls = vec![make_import_decl(vec!["io"], None, false, false)];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_ok(), "Stdlib import should succeed");
    }

    #[test]
    fn test_symbol_import() {
        let decls = vec![make_import_decl(vec!["io", "stdin"], None, false, false)];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_ok(), "Symbol import should succeed");
    }

    #[test]
    fn test_aliased_import() {
        let decls = vec![make_import_decl(vec!["io"], Some("h"), false, false)];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_ok(), "Aliased import should succeed");
    }

    #[test]
    fn test_glob_import() {
        let decls = vec![make_import_decl(vec!["io"], None, true, false)];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_ok(), "Glob import should succeed (with warning)");
    }

    #[test]
    fn test_lazy_import() {
        let decls = vec![make_import_decl(vec!["fs"], None, false, true)];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_ok(), "Lazy import should succeed");
    }

    #[test]
    fn test_unknown_package_import_fails() {
        let decls = vec![make_import_decl(vec!["nonexistent"], None, false, false)];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_err(), "Unknown package import should fail");
    }

    fn make_fn_decl(name: &str) -> Decl {
        Decl {
            id: NodeId(0),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: name.to_string(),
                type_params: vec![],
                params: vec![],
                ret_ty: None,
                body: vec![],
                is_pub: false,
                is_private: false,
                is_comptime: false,
                is_unsafe: false,
                abi: None,
                attrs: vec![],
                doc: None,
                span: Span::new(0, 10),
                decl_start: 0, header: None,
            }),
            span: Span::new(0, 10),
        }
    }

    /// A method's name belongs to its type, not to the module. It used to be
    /// looked up in module scope anyway, so `extend Job { func spawn(self) }`
    /// found the free `spawn` and handed it `[self]` as its parameter list —
    /// after which every call to the free `spawn` was checked against one
    /// parameter of type `Self`. One user struct with an unlucky method name
    /// broke the stdlib's own `spawn` calls.
    #[test]
    fn test_a_method_does_not_take_over_a_free_functions_parameters() {
        use rask_ast::decl::{ImplDecl, Param};

        let param = |name: &str, ty: &str| Param {
            name: name.to_string(),
            name_span: Span::new(0, 1),
            ty: Some(TypeExpr::named(ty)),
            is_take: false,
            is_mutate: false,
            is_deleting: false,
            default: None,
        };

        let mut free = make_fn_decl("work");
        if let DeclKind::Fn(f) = &mut free.kind {
            f.params = vec![param("a", "i32"), param("b", "i32")];
        }

        let mut method = make_fn_decl("work");
        if let DeclKind::Fn(f) = &mut method.kind {
            f.params = vec![param("self", "Job")];
        }
        let DeclKind::Fn(method) = method.kind else { unreachable!() };

        let decls = vec![
            free,
            make_struct_decl("Job"),
            Decl {
                id: NodeId(0),
                kind: DeclKind::Impl(ImplDecl {
                    interface: None,
                    target_ty: TypeExpr::named("Job"),
                    methods: vec![method],
                    is_unsafe: false,
                    is_pub: false,
                    where_bounds: vec![],
                    doc: None,
                    assoc_bindings: Vec::new(),
                    header_params: None,
                }),
                span: Span::new(0, 10),
            },
        ];

        let resolved = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() }).expect("should resolve");
        let sym = resolved
            .symbols
            .iter()
            .find(|s| s.name == "work" && matches!(s.kind, SymbolKind::Function { .. }))
            .expect("the free `work` should have a symbol");
        let SymbolKind::Function { params, .. } = &sym.kind else { unreachable!() };
        assert_eq!(
            params.len(),
            2,
            "the free `work` takes two parameters, not the method's `self`"
        );
    }

    #[test]
    fn test_builtin_function_shadowing_allowed() {
        // BF1 names eight compiler-known functions and BF3 reserves those. The
        // rest of what `register_builtins` puts in scope — `min`, `max`,
        // `clamp`, the test builtins — are ordinary generic functions, and a
        // program declaring its own has always been allowed.
        for name in ["min", "max", "clamp", "drop"] {
            let decls = vec![make_fn_decl(name)];
            assert!(
                crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() }).is_ok(),
                "`{}` is not in BF1, so a program may declare its own",
                name
            );
        }
    }

    #[test]
    fn test_bf1_function_shadowing_error() {
        // BF3. These used to be accepted: `declare_function` asked
        // `is_builtin_type_name`, which by design said nothing about builtin
        // *functions*, so `func println(x: i64)` compiled and was then never
        // called — the compiler generates code for `println` per call site
        // (BF2), so the declaration had nothing to hook onto (#977).
        for name in [
            "println", "print", "format", "panic",
            "todo", "unreachable", "spawn", "transmute",
        ] {
            let decls = vec![make_fn_decl(name)];
            let err = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() })
                .expect_err(&format!("`{}` is in BF1 and must be rejected", name));
            assert!(
                err.iter().any(|e| matches!(
                    &e.kind,
                    ResolveErrorKind::ShadowsBuiltin { name: n } if n == name
                )),
                "`{}` should report shadowing a builtin, got {:?}",
                name,
                err
            );
        }
    }

    #[test]
    fn test_builtin_type_shadowing_error() {
        use rask_ast::decl::StructDecl;
        let decls = vec![Decl {
            id: NodeId(0),
            kind: DeclKind::Struct(StructDecl {
                name: "Vec".to_string(),
                type_params: vec![],
                fields: vec![],
                methods: vec![],
                is_pub: false,
                attrs: vec![],
                doc: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_err(), "Shadowing built-in type should fail");
    }

    #[test]
    fn test_prelude_enum_shadowing_error() {
        use rask_ast::decl::EnumDecl;
        let decls = vec![Decl {
            id: NodeId(0),
            kind: DeclKind::Enum(EnumDecl {
                name: "Option".to_string(),
                type_params: vec![],
                variants: vec![],
                methods: vec![],
                is_pub: false,
                attrs: vec![],
                doc: None,
                backing_type: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_err(), "Shadowing prelude enum should fail");
    }

    fn make_struct_decl(name: &str) -> Decl {
        use rask_ast::decl::StructDecl;
        Decl {
            id: NodeId(0),
            kind: DeclKind::Struct(StructDecl {
                name: name.to_string(),
                type_params: vec![],
                fields: vec![],
                methods: vec![],
                is_pub: false,
                attrs: vec![],
                doc: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }
    }

    /// BI3 over the whole builtin set, not just the names the stdlib happens not
    /// to declare.
    ///
    /// `Vec`, `Map`, `Pool`, `Handle`, `Rack`, `Link`, `Mutex`, `Option` and
    /// `Result` were all accepted before: the stdlib declares each of them in a
    /// `.rk` file of its own, that binding replaced the builtin one in the shared
    /// scope, and the check asked the scope rather than the builtin table. So
    /// `struct Set` was refused and `struct Vec` was not, for no reason a reader
    /// could see (#977).
    #[test]
    fn test_bi1_type_shadowing_error_covers_names_the_stdlib_also_declares() {
        for name in [
            "Vec", "Map", "Set", "string", "Error", "Channel",
            "Option", "Result", "Ordering", "i32", "f64",
        ] {
            let decls = vec![make_struct_decl(name)];
            assert!(
                crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() }).is_err(),
                "`{}` is always in scope, so a program may not declare it",
                name
            );
        }
    }

    /// The other side of the same rule: a stdlib type that isn't in BI1's set is
    /// an ordinary name, and a program may have it. `Link` and `Rack` were
    /// refused here until the box family moved out of the always-in-scope table
    /// and into `memory` — being a closed compiler type (mem.shared-rack-heap/BX1–BX4) is
    /// about who may define one, not about who can see the name unasked.
    #[test]
    fn test_a_stdlib_type_name_outside_bi1_is_declarable() {
        for name in [
            "Duration", "Timer", "Instant", "StringBuilder", "Budget9",
            "Rack", "Link", "Mutex", "Shared", "Heap",
        ] {
            let decls = vec![make_struct_decl(name)];
            assert!(
                crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() }).is_ok(),
                "`{}` is not in BI1's set, so a program that hasn't imported it \
                 may declare its own",
                name
            );
        }
    }

    /// IM8, in the order people write: the import first, the declaration after.
    /// Only the reverse order was checked, where the import meets a name that's
    /// already bound.
    #[test]
    fn test_declaration_after_import_shadows_it() {
        let decls = vec![
            make_import_decl(vec!["time", "Duration"], None, false, false),
            make_struct_decl("Duration"),
        ];
        let err = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() }).expect_err("IM8: the second `Duration` is an error");
        assert!(
            err.iter().any(|e| matches!(
                &e.kind,
                ResolveErrorKind::ShadowsImport { name, module }
                    if name == "Duration" && module.as_deref() == Some("time")
            )),
            "should report shadowing `time`'s Duration, got {:?}",
            err
        );
    }

    /// An import records the name it bound, so IM1 can tell "the program asked
    /// for this" from "it was in scope anyway". `import time` binds `time` — the
    /// module and nothing inside it (#999).
    ///
    /// This used to record `Duration`, `Instant` and `Timer` as well, because
    /// importing a module registered every type it exports directly into scope.
    /// That made the two import forms mean the same thing, and it reserved the
    /// names against a program that wanted one: with the record in place, IM8
    /// read a program's own `struct Timer` as shadowing an import it never wrote.
    #[test]
    fn test_a_module_import_records_only_the_module() {
        let decls = vec![make_import_decl(vec!["time"], None, false, false)];
        let mut resolver = Resolver::new();
        resolver.collect_declarations(&decls);
        assert!(
            resolver.imported_symbols[&ScopeId::ROOT].contains("time"),
            "`import time` should record the module: {:?}",
            resolver.imported_symbols
        );
        for name in ["Duration", "Instant", "Timer"] {
            assert!(
                !resolver.imported_symbols[&ScopeId::ROOT].contains(name),
                "`import time` should not record `{}` — it is reached as `time.{}`: {:?}",
                name,
                name,
                resolver.imported_symbols
            );
        }
    }

    /// The selective form is what binds the bare name, and it still does.
    #[test]
    fn test_a_selective_import_records_the_type_it_names() {
        let decls = vec![make_import_decl(vec!["time", "Duration"], None, false, false)];
        let mut resolver = Resolver::new();
        resolver.collect_declarations(&decls);
        assert!(
            resolver.imported_symbols[&ScopeId::ROOT].contains("Duration"),
            "`import time.Duration` should record `Duration`: {:?}",
            resolver.imported_symbols
        );
        assert!(
            !resolver.imported_symbols[&ScopeId::ROOT].contains("Instant"),
            "and only that one: {:?}",
            resolver.imported_symbols
        );
    }

    #[test]
    fn test_resolve_package_with_registry() {
        use crate::PackageRegistry;
        use std::path::PathBuf;

        let mut registry = PackageRegistry::new();

        let pkg_id = registry.add_package(
            "test_pkg".to_string(),
            vec!["test_pkg".to_string()],
            PathBuf::from("/test"),
        );

        let decls = vec![make_fn_decl("main")];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: pkg_id }), copies: &HashSet::new() });
        assert!(result.is_ok(), "Package resolution should succeed");
    }

    #[test]
    fn test_resolve_package_bindings() {
        use crate::PackageRegistry;
        use std::path::PathBuf;

        let mut registry = PackageRegistry::new();
        let _http_pkg = registry.add_package(
            "http".to_string(),
            vec!["http".to_string()],
            PathBuf::from("/http"),
        );
        let main_pkg = registry.add_package(
            "main".to_string(),
            vec!["main".to_string()],
            PathBuf::from("/main"),
        );

        let decls = vec![
            make_import_decl(vec!["http"], None, false, false),
            make_fn_decl("main"),
        ];

        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: main_pkg }), copies: &HashSet::new() });
        assert!(result.is_ok(), "Package with import should resolve");
    }

    fn make_pub_fn_decl(name: &str) -> Decl {
        Decl {
            id: NodeId(100),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: name.to_string(),
                type_params: vec![],
                params: vec![],
                ret_ty: Some(TypeExpr::named("string")),
                body: vec![],
                is_pub: true,
                is_private: false,
                is_comptime: false,
                is_unsafe: false,
                abi: None,
                attrs: vec![],
                doc: None,
                span: Span::new(0, 10),
                decl_start: 0, header: None,
            }),
            span: Span::new(0, 10),
        }
    }

    fn make_pub_struct_decl(name: &str) -> Decl {
        use rask_ast::decl::{Field, FieldVisibility, StructDecl};
        Decl {
            id: NodeId(200),
            kind: DeclKind::Struct(StructDecl {
                name: name.to_string(),
                type_params: vec![],
                fields: vec![
                    Field { name: "x".to_string(), name_span: Span::new(0, 0), ty: TypeExpr::named("i32"), ty_span: Span::new(0, 0), visibility: FieldVisibility::Public, attrs: vec![], default: None, doc: None },
                    Field { name: "y".to_string(), name_span: Span::new(0, 0), ty: TypeExpr::named("i32"), ty_span: Span::new(0, 0), visibility: FieldVisibility::Public, attrs: vec![], default: None, doc: None },
                ],
                methods: vec![],
                is_pub: true,
                attrs: vec![],
                doc: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }
    }

    #[test]
    fn test_cross_package_public_fn() {
        use crate::PackageRegistry;
        use std::path::PathBuf;

        let mut registry = PackageRegistry::new();

        // Library package with a public function
        let _lib_pkg = registry.add_package_with_decls(
            "lib".to_string(),
            vec!["lib".to_string()],
            PathBuf::from("/lib"),
            vec![make_pub_fn_decl("greet")],
        );

        // App package imports the lib
        let app_pkg = registry.add_package(
            "app".to_string(),
            vec!["app".to_string()],
            PathBuf::from("/app"),
        );

        let decls = vec![
            make_import_decl(vec!["lib"], None, false, false),
            make_fn_decl("main"),
        ];

        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: app_pkg }), copies: &HashSet::new() });
        assert!(result.is_ok(), "Cross-package import should resolve: {:?}", result.err());

        // Verify the import created an ExternalPackage symbol
        let resolved = result.unwrap();
        let lib_sym = resolved.symbols.iter()
            .find(|s| s.name == "lib")
            .expect("lib symbol should exist");
        assert!(
            matches!(lib_sym.kind, SymbolKind::ExternalPackage { .. }),
            "lib should be ExternalPackage, got {:?}",
            lib_sym.kind
        );
    }

    #[test]
    fn test_cross_package_private_not_visible() {
        use crate::PackageRegistry;
        use std::path::PathBuf;

        let mut registry = PackageRegistry::new();

        // Library with a private function (make_fn_decl creates non-public)
        let _lib_pkg = registry.add_package_with_decls(
            "lib".to_string(),
            vec!["lib".to_string()],
            PathBuf::from("/lib"),
            vec![make_fn_decl("internal_helper")],
        );

        let app_pkg = registry.add_package(
            "app".to_string(),
            vec!["app".to_string()],
            PathBuf::from("/app"),
        );

        let decls = vec![
            // Try to import a specific private symbol
            make_import_decl(vec!["lib", "internal_helper"], None, false, false),
            make_fn_decl("main"),
        ];

        // A member the package doesn't export names nothing here.
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: app_pkg }), copies: &HashSet::new() });
        let errors = result.expect_err("a private member isn't importable");
        assert!(
            errors.iter().any(|e| matches!(&e.kind, crate::ResolveErrorKind::UndefinedSymbol { name, .. } if name == "internal_helper")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_cross_package_unqualified_import() {
        use crate::PackageRegistry;
        use std::path::PathBuf;

        let mut registry = PackageRegistry::new();

        let _lib_pkg = registry.add_package_with_decls(
            "lib".to_string(),
            vec!["lib".to_string()],
            PathBuf::from("/lib"),
            vec![make_pub_fn_decl("greet")],
        );

        let app_pkg = registry.add_package(
            "app".to_string(),
            vec!["app".to_string()],
            PathBuf::from("/app"),
        );

        let decls = vec![
            // import lib.greet — should put "greet" directly in scope
            make_import_decl(vec!["lib", "greet"], None, false, false),
            make_fn_decl("main"),
        ];

        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: app_pkg }), copies: &HashSet::new() });
        assert!(result.is_ok(), "Unqualified import should resolve: {:?}", result.err());

        // Verify greet is in scope as a Function symbol (not a dummy Variable)
        let resolved = result.unwrap();
        let greet_sym = resolved.symbols.iter()
            .find(|s| s.name == "greet")
            .expect("greet symbol should exist in scope");
        assert!(
            matches!(greet_sym.kind, SymbolKind::Function { .. }),
            "greet should be Function, got {:?}",
            greet_sym.kind
        );
    }

    #[test]
    fn test_cross_package_struct() {
        use crate::PackageRegistry;
        use std::path::PathBuf;

        let mut registry = PackageRegistry::new();

        let _lib_pkg = registry.add_package_with_decls(
            "lib".to_string(),
            vec!["lib".to_string()],
            PathBuf::from("/lib"),
            vec![make_pub_struct_decl("Point")],
        );

        let app_pkg = registry.add_package(
            "app".to_string(),
            vec!["app".to_string()],
            PathBuf::from("/app"),
        );

        let decls = vec![
            make_import_decl(vec!["lib", "Point"], None, false, false),
            make_fn_decl("main"),
        ];

        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: app_pkg }), copies: &HashSet::new() });
        assert!(result.is_ok(), "Struct import should resolve: {:?}", result.err());

        let resolved = result.unwrap();
        let point_sym = resolved.symbols.iter()
            .find(|s| s.name == "Point")
            .expect("Point symbol should exist");
        assert!(
            matches!(point_sym.kind, SymbolKind::Struct { .. }),
            "Point should be Struct, got {:?}",
            point_sym.kind
        );
    }

    #[test]
    fn test_single_file_resolve_unchanged() {
        // Verify that resolve() (not resolve_package) still works identically
        let decls = vec![
            make_import_decl(vec!["io"], None, false, false),
            make_fn_decl("main"),
        ];
        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: None, copies: &Default::default() });
        assert!(result.is_ok(), "Single-file resolve should still work");
    }

    #[test]
    fn stdlib_may_define_builtin_function() {
        let decls = vec![make_fn_decl("println")];
        let result = crate::resolve(ResolveInput { decls: &[], stdlib: &decls, package: None, copies: &Default::default() });
        assert!(result.is_ok(), "the stdlib may define redefining builtin functions");
    }

    #[test]
    fn stdlib_may_define_builtin_type() {
        use rask_ast::decl::StructDecl;
        let decls = vec![Decl {
            id: NodeId(0),
            kind: DeclKind::Struct(StructDecl {
                name: "Vec".to_string(),
                type_params: vec![],
                fields: vec![],
                methods: vec![],
                is_pub: false,
                attrs: vec![],
                doc: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }];
        let result = crate::resolve(ResolveInput { decls: &[], stdlib: &decls, package: None, copies: &Default::default() });
        assert!(result.is_ok(), "the stdlib may define redefining builtin types");
    }

    #[test]
    fn stdlib_may_define_builtin_enum() {
        use rask_ast::decl::EnumDecl;
        let decls = vec![Decl {
            id: NodeId(0),
            kind: DeclKind::Enum(EnumDecl {
                name: "Option".to_string(),
                type_params: vec![],
                variants: vec![],
                methods: vec![],
                is_pub: false,
                attrs: vec![],
                doc: None,
                backing_type: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }];
        let result = crate::resolve(ResolveInput { decls: &[], stdlib: &decls, package: None, copies: &Default::default() });
        assert!(result.is_ok(), "the stdlib may define redefining builtin enums");
    }

    fn make_pub_enum_decl(name: &str, variants: &[&str]) -> Decl {
        use rask_ast::decl::{EnumDecl, Variant};
        Decl {
            id: NodeId(300),
            kind: DeclKind::Enum(EnumDecl {
                name: name.to_string(),
                type_params: vec![],
                variants: variants.iter().map(|v| Variant {
                    name: v.to_string(),
                    name_span: Span::new(0, 0),
                    fields: vec![],
                    attrs: vec![],
                    discriminant: None,
                }).collect(),
                methods: vec![],
                is_pub: true,
                attrs: vec![],
                doc: None,
                backing_type: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: Span::new(0, 10),
        }
    }

    #[test]
    fn test_imported_symbol_field_access_resolved() {
        // Regression: field access on an imported type (e.g., DbError.NotFound)
        // must insert a resolution for the object ident, even though it's in
        // imported_symbols. Without this, stale resolutions from other passes
        // (stdlib) can leak through.
        use crate::PackageRegistry;
        use std::path::PathBuf;
        use rask_ast::expr::{Expr, ExprKind};
        use rask_ast::stmt::{Stmt, StmtKind};

        let mut registry = PackageRegistry::new();

        let _lib_pkg = registry.add_package_with_decls(
            "lib".to_string(),
            vec!["lib".to_string()],
            PathBuf::from("/lib"),
            vec![make_pub_enum_decl("DbError", &["NotFound", "Corruption"])],
        );

        let app_pkg = registry.add_package(
            "app".to_string(),
            vec!["app".to_string()],
            PathBuf::from("/app"),
        );

        // Build: import lib; import lib.DbError; func main() { DbError.NotFound }
        let field_expr = Expr {
            id: NodeId(10),
            kind: ExprKind::Field {
                object: Box::new(Expr {
                    id: NodeId(11),
                    kind: ExprKind::Ident("DbError".to_string()),
                    span: Span::new(0, 7),
                }),
                field: "NotFound".to_string(),
                reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0)
            },
            span: Span::new(0, 16),
        };

        let main_decl = Decl {
            id: NodeId(12),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: "main".to_string(),
                type_params: vec![],
                params: vec![],
                ret_ty: None,
                body: vec![Stmt {
                    id: NodeId(13),
                    kind: StmtKind::Expr(field_expr),
                    span: Span::new(0, 16),
                }],
                is_pub: false,
                is_private: false,
                is_comptime: false,
                is_unsafe: false,
                abi: None,
                attrs: vec![],
                doc: None,
                span: Span::new(0, 20),
                decl_start: 0, header: None,
            }),
            span: Span::new(0, 20),
        };

        let decls = vec![
            make_import_decl(vec!["lib"], None, false, false),
            make_import_decl(vec!["lib", "DbError"], None, false, false),
            main_decl,
        ];

        let result = crate::resolve(ResolveInput { decls: &decls, stdlib: &[], package: Some(crate::PackageBuild { registry: &registry, id: app_pkg }), copies: &HashSet::new() });
        assert!(result.is_ok(), "Should resolve: {:?}", result.err());

        let resolved = result.unwrap();

        // The DbError ident (NodeId 11) must have a resolution pointing to the
        // exported Enum symbol, not be left unresolved.
        assert!(
            resolved.resolutions.contains_key(&NodeId(11)),
            "DbError ident in field access must be resolved"
        );

        let sym_id = resolved.resolutions[&NodeId(11)];
        let sym = resolved.symbols.get(sym_id).expect("symbol should exist");
        assert!(
            matches!(sym.kind, SymbolKind::Enum { .. }),
            "DbError should resolve to Enum, got {:?}",
            sym.kind
        );
    }
}

/// The link symbol of a private stdlib function or const: `helper~std.http`
/// for http.rk's `helper`, which neither a program nor another stdlib file
/// can spell.
fn private_stdlib_symbol(name: &str, span: Span) -> String {
    let file = rask_stdlib::stubs::stdlib_file_stem(span).unwrap_or("");
    rask_types::conformance_symbol(name, &format!("std.{file}"))
}

/// Whether a stdlib declaration binds in the global scope, where program
/// code and every other stdlib file see it: one marked `public`, and a
/// module's lowercase namespace struct (`struct fs { }`), because
/// `fs.read_text` names the module through it. A private declaration, an
/// extern and an import belong to their file.
fn stdlib_global(decl: &Decl) -> bool {
    match &decl.kind {
        DeclKind::Fn(f) => f.is_pub,
        DeclKind::Struct(s) => s.is_pub || s.name.starts_with(|c: char| c.is_ascii_lowercase()),
        DeclKind::Enum(e) => e.is_pub,
        DeclKind::Const(c) => c.is_pub,
        DeclKind::TypeAlias(a) => a.is_pub,
        DeclKind::Union(u) => u.is_pub,
        DeclKind::Interface(i) => i.is_pub,
        DeclKind::Annotation(_) => true,
        _ => false,
    }
}

fn owning_module(name: &str) -> Option<String> {
    rask_stdlib::modules::module_names()
        .iter()
        .find(|m| {
            rask_stdlib::modules::exports(m).exports(name)
                || rask_stdlib::modules::exports_interface(m, name)
        })
        .map(|m| m.to_string())
}

/// What a file imports to name the stdlib's `name`: the module for a module,
/// the exporting module for a type or interface. `None` for a name in scope
/// with no import (BI1, the language's own interfaces) and for names the
/// stdlib doesn't own. Says nothing about what a program declares itself.
pub fn import_for(name: &str) -> Option<String> {
    if crate::symbol::is_always_in_scope(name) {
        return None;
    }
    let owned = rask_stdlib::mir_metadata::stdlib_module_names().contains(name)
        || rask_stdlib::mir_metadata::stdlib_type_names().contains(name)
        // A stdlib interface needs its module like a struct does: `Reader`
        // resolved bare because the type list above holds only structs and
        // enums (#2379). The language's own interfaces are the exception.
        || rask_stdlib::modules::interface_needs_import(name)
        || crate::symbol::BUILTIN_TYPES
            .iter()
            .any(|t| t.name == name && t.module.is_some())
        || crate::symbol::module_builtin_type("math", name).is_some();
    if !owned {
        return None;
    }
    // A module imports as itself; a type imports out of the module that
    // exports it.
    Some(owning_module(name).unwrap_or_else(|| name.to_string()))
}

/// A declaration's written type parameters, then the ones its member types
/// imply by naming a single letter (PC1), as plain parameters.
fn with_implied(written: &[TypeParam], names: Vec<String>) -> Vec<TypeParam> {
    let mut out = written.to_vec();
    for name in names {
        if !out.iter().any(|p| p.name == name) {
            out.push(TypeParam { name, is_comptime: false, comptime_type: None, bounds: Vec::new(), default: None });
        }
    }
    out
}
