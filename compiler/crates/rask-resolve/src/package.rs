// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Package discovery and management.
//!
//! A package in Rask is a directory containing `.rk` source files.
//! All files in a directory form one package. Nested directories
//! are separate packages (e.g., `pkg/sub/` is package `pkg.sub`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::fs;

use rask_ast::decl::{Decl, DeclKind, DepDecl, PackageDecl};

pub use rask_ast::package::PackageId;

/// A discovered package.
#[derive(Debug)]
pub struct Package {
    /// Unique identifier for this package.
    pub id: PackageId,
    /// Package name (from rask.toml or directory name).
    pub name: String,
    /// Full package path (e.g., ["pkg", "sub"] for `pkg.sub`).
    pub path: Vec<String>,
    /// Root directory of the package.
    pub root_dir: PathBuf,
    /// Source files in this package.
    pub files: Vec<SourceFile>,
    /// Packages this package imports (populated during resolution).
    pub imports: Vec<PackageId>,
    /// Package metadata from rask.toml (if present).
    pub manifest: Option<PackageDecl>,
    /// Declarations from build.rk (for running func build()).
    pub build_decls: Vec<Decl>,
    /// Whether this is an external dependency (vs local sub-package).
    pub is_external: bool,
    /// Registry source URL (set for packages fetched from a remote registry).
    /// e.g., "https://packages.rask-lang.dev"
    pub registry_source: Option<String>,
}

/// A source file within a package.
#[derive(Debug)]
pub struct SourceFile {
    /// Path to the source file.
    pub path: PathBuf,
    /// Parsed declarations from this file.
    pub decls: Vec<Decl>,
    /// Original source text (for diagnostics).
    pub source: String,
    /// Which slot this file's spans point at. Unique across every package in
    /// the registry, so a diagnostic from a dependency renders against the
    /// dependency's source rather than whatever file the root happened to put
    /// in that slot.
    pub file_id: u16,
}

/// Registry of all discovered packages.
#[derive(Debug, Default)]
pub struct PackageRegistry {
    /// All packages, indexed by PackageId.
    packages: Vec<Package>,
    /// Map from package path to ID.
    path_to_id: HashMap<Vec<String>, PackageId>,
    /// Map from simple package name to ID (for single-segment imports).
    name_to_id: HashMap<String, PackageId>,
    /// Dependencies currently being discovered (cycle detection).
    discovering: HashSet<PathBuf>,
    /// Next unused node id, shared by every package.
    ///
    /// This used to restart at 0 for each package, and the consumer's
    /// declarations are merged with its dependencies' into one program — so
    /// two unrelated expressions carried the same id and the checker's record
    /// of one was read as the other's. `let v = libpkg.ones(3)` came out of
    /// MIR typed `i64` because a node in the library held that id first, and
    /// `v.len()` was emitted as `i64_len` (#1125).
    next_node_id: u32,
    /// Next unused file id, likewise shared.
    next_file_id: u16,
    /// Scopes this build links beyond the unscoped deps (`struct.build/D4`).
    /// Empty is a release build: unscoped deps only.
    ///
    /// Only the root's scoped deps are honoured. A dependency's own dev deps
    /// are its test runner's business — pulling them in would link half the
    /// ecosystem to run one test.
    root_scopes: Vec<String>,
    /// Root deps this build skipped, and the scope that would have linked
    /// them. An import of one gets to say *why* the package isn't here.
    unlinked_scopes: HashMap<String, String>,
    /// Translated C headers (`import c`, struct.c-interop/CI1), each a
    /// package of its own, by what was translated: the headers and what's
    /// hidden. Two imports of the same headers share one package, so its
    /// types are one set of types.
    c_headers: HashMap<CHeaderKey, PackageId>,
    /// What each package's `import c` alias names.
    c_imports: HashMap<(PackageId, String), PackageId>,
    /// Per header package, the C functions it leaves to another declaration
    /// of the same C symbol (CI4): the name the header gave it, and the symbol.
    c_overrides: HashMap<PackageId, HashMap<String, String>>,
    /// Per header package, what the translator skipped, and why.
    c_skipped: HashMap<PackageId, HashMap<String, String>>,
    /// Text to use in place of a file's contents on disk, by canonical path:
    /// a candidate edit checked without writing it (`rask lint --fix`).
    sources: HashMap<PathBuf, String>,
}

/// What one translated C header package holds: the headers, canonical, and
/// the names `hiding` leaves out.
pub type CHeaderKey = (Vec<PathBuf>, Vec<String>);

/// Error that can occur during package discovery.
#[derive(Debug)]
pub enum PackageError {
    /// I/O error while reading files or directories.
    Io(std::io::Error, PathBuf),
    /// Parse error in a source file.
    Parse {
        file: PathBuf,
        source: String,
        errors: Vec<rask_parser::ParseError>,
    },
    /// Lex error in a source file.
    Lex {
        file: PathBuf,
        source: String,
        errors: Vec<rask_lexer::LexError>,
    },
    /// Circular dependency between packages.
    CircularDependency(Vec<String>),
    /// Package not found.
    NotFound(Vec<String>),
    /// No .rk files found in directory.
    EmptyPackage(PathBuf),
    /// More source files than the `file_id` space can name. Past this every
    /// diagnostic would be attributed to the wrong file.
    TooManyFiles { limit: u16 },
    /// `rask.toml` didn't load: every problem the manifest loader found,
    /// one per line.
    Manifest { file: PathBuf, message: String },
    /// A dependency entry named differently from the package it points at.
    /// `import` uses the package's own name, so the entry's would bind
    /// nothing (struct.build/D3).
    EntryName { entry: String, name: String, dir: PathBuf },
    /// Multiple errors across files.
    Multiple(Vec<PackageError>),
}

impl std::fmt::Display for PackageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackageError::Io(err, path) => {
                write!(f, "I/O error at {}: {}", path.display(), err)
            }
            PackageError::Parse { file, errors, .. } => {
                let msgs: Vec<_> = errors.iter().map(|e| e.to_string()).collect();
                write!(f, "Parse errors in {}:\n{}", file.display(), msgs.join("\n"))
            }
            PackageError::Lex { file, errors, .. } => {
                let msgs: Vec<_> = errors.iter().map(|e| e.to_string()).collect();
                write!(f, "Lex errors in {}:\n{}", file.display(), msgs.join("\n"))
            }
            PackageError::CircularDependency(path) => {
                write!(f, "Circular dependency: {}", path.join(" -> "))
            }
            PackageError::NotFound(path) => {
                write!(f, "Package not found: {}", path.join("."))
            }
            PackageError::EmptyPackage(path) => {
                write!(f, "No .rk files found in {}", path.display())
            }
            PackageError::TooManyFiles { limit } => {
                write!(
                    f,
                    "package has more than {} source files — past that a file \
                     can't be named in a diagnostic without colliding with the \
                     stdlib's own sources. Split it into several packages.",
                    limit
                )
            }
            PackageError::Manifest { file, message } => {
                write!(f, "{}:\n{}", file.display(), message)
            }
            PackageError::EntryName { entry, name, dir } => {
                write!(
                    f,
                    "dependency `{entry}` points at {}, whose rask.toml names it `{name}`: \
                     name the entry `{name}`, the name `import` uses",
                    dir.display()
                )
            }
            PackageError::Multiple(errors) => {
                for (i, e) in errors.iter().enumerate() {
                    if i > 0 { writeln!(f)?; }
                    write!(f, "{}", e)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for PackageError {}

// =========================================================================
// Shared helpers (no &self — pure functions on paths)
// =========================================================================

/// A package's own claims (type.claims/W1). Never one of its sources: the
/// build compiles it as a package of its own that imports this one.
pub const CLAIMS_FILE: &str = "claims.rk";

/// Collect .rk source file paths from a directory (excluding build.rk and
/// claims.rk). Also includes any .rk files from the .rk-gen/ subdirectory.
/// The source files of the package in `dir`, the same ones the registry
/// reads; its subpackages' aren't among them.
pub fn package_source_files(dir: &Path) -> Vec<PathBuf> {
    collect_rk_files(dir).map(|(files, _)| files).unwrap_or_default()
}

fn collect_rk_files(dir: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>), PackageError> {
    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    let entries = fs::read_dir(dir)
        .map_err(|e| PackageError::Io(e, dir.to_path_buf()))?;

    for entry in entries {
        let entry = entry.map_err(|e| PackageError::Io(e, dir.to_path_buf()))?;
        let path = entry.path();

        if path.is_file() {
            if let Some(ext) = path.extension() {
                let name = path.file_name().and_then(|n| n.to_str());
                if ext == "rk" && name != Some("build.rk") && name != Some(CLAIMS_FILE) {
                    files.push(path);
                }
            }
        } else if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // A directory with its own manifest is a package of its own,
            // reached as a dependency, not a subpackage (struct.modules/PO3).
            if !name.starts_with('.') && !name.starts_with('_') && name != "build" && !path.join(MANIFEST_FILE).is_file() {
                subdirs.push(path);
            }
        }
    }

    // Include .rk-gen/ files (generated by build scripts)
    let gen_dir = dir.join(".rk-gen");
    if gen_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&gen_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().map(|e| e == "rk").unwrap_or(false) {
                    files.push(path);
                }
            }
        }
    }

    files.sort();
    subdirs.sort();

    Ok((files, subdirs))
}

/// Lex and parse a list of .rk file paths into SourceFiles.
///
/// Node ids and file ids come from the registry's own counters, so they stay
/// unique across every file of every package.
fn parse_rk_files(
    next_id: &mut u32,
    next_file_id: &mut u16,
    paths: Vec<PathBuf>,
    in_hand: &HashMap<PathBuf, String>,
) -> Result<Vec<SourceFile>, PackageError> {
    let mut sources = Vec::new();
    let mut read_errors = Vec::new();
    for file_path in paths {
        if !in_hand.is_empty() {
            if let Some(text) = file_path.canonicalize().ok().and_then(|c| in_hand.get(&c)) {
                sources.push((file_path, text.clone()));
                continue;
            }
        }
        match fs::read_to_string(&file_path) {
            Ok(s) => sources.push((file_path, s)),
            Err(e) => read_errors.push(PackageError::Io(e, file_path)),
        }
    }
    let parsed = parse_rk_sources(next_id, next_file_id, sources);
    match (parsed, read_errors.len()) {
        (Ok(files), 0) => Ok(files),
        (Ok(_), 1) => Err(read_errors.pop().unwrap()),
        (Ok(_), _) => Err(PackageError::Multiple(read_errors)),
        (Err(e), 0) => Err(e),
        (Err(e), _) => {
            read_errors.push(e);
            Err(PackageError::Multiple(read_errors))
        }
    }
}

/// Lex and parse sources already in hand, each with the path it reports as.
fn parse_rk_sources(
    next_id: &mut u32,
    next_file_id: &mut u16,
    sources: Vec<(PathBuf, String)>,
) -> Result<Vec<SourceFile>, PackageError> {
    let mut source_files = Vec::new();
    let mut file_errors = Vec::new();
    for (file_path, source) in sources {

        // Same id the parser is about to use — token spans have to agree with
        // the composite spans the parser builds, or half the diagnostics in this
        // file point somewhere else.
        // The stdlib's sources hold the top of the `file_id` range. Running
        // into it would make a package file and a stdlib file share an id, and
        // every diagnostic from one would be rendered against the other — so
        // say so instead of wrapping into it silently.
        if *next_file_id >= rask_stdlib::stubs::STDLIB_FILE_ID_BASE {
            file_errors.push(PackageError::TooManyFiles {
                limit: rask_stdlib::stubs::STDLIB_FILE_ID_BASE,
            });
            break;
        }

        let file_id = *next_file_id;
        let mut lexer = rask_lexer::Lexer::new_with_file_id(&source, file_id);
        let lex_result = lexer.tokenize();
        // Parse past a lex error, so one file's mistakes come out together:
        // a bad number literal used to hide every parse error after it.
        let lexed = lex_result.is_ok();
        if !lexed {
            file_errors.push(PackageError::Lex {
                file: file_path.clone(),
                source: source.clone(),
                errors: lex_result.errors,
            });
        }

        let mut parser =
            rask_parser::Parser::new_with_file_id(lex_result.tokens, *next_id, file_id);
        let parse_result = parser.parse();
        *next_id = parser.next_node_id();
        if !parse_result.is_ok() {
            file_errors.push(PackageError::Parse {
                file: file_path,
                source,
                errors: parse_result.errors,
            });
            continue;
        }
        if !lexed {
            continue;
        }

        source_files.push(SourceFile {
            path: file_path,
            source,
            decls: parse_result.decls,
            file_id,
        });
        *next_file_id += 1;
    }

    if !file_errors.is_empty() {
        if file_errors.len() == 1 {
            return Err(file_errors.into_iter().next().unwrap());
        }
        return Err(PackageError::Multiple(file_errors));
    }
    Ok(source_files)
}

/// The manifest file a package declares itself in (struct.manifest).
pub const MANIFEST_FILE: &str = "rask.toml";

/// Is `dir` the root of a package? A manifest makes it one, and so does a
/// build script on its own (struct.build/PK4: no manifest needed when there
/// are no dependencies).
pub fn is_package_root(dir: &Path) -> bool {
    dir.join(MANIFEST_FILE).is_file() || dir.join("build.rk").is_file()
}

/// Reads `rask.toml`. The loader is Rask code the toolchain runs on its
/// interpreter (rask-manifest), which sits above this crate, so the binary
/// hands it in at startup with `set_manifest_loader`.
pub type ManifestLoader = fn(&Path) -> Result<PackageDecl, String>;

static MANIFEST_LOADER: std::sync::OnceLock<ManifestLoader> = std::sync::OnceLock::new();

/// Install the function that reads `rask.toml`. The first call wins.
pub fn set_manifest_loader(loader: ManifestLoader) {
    let _ = MANIFEST_LOADER.set(loader);
}

fn load_manifest(path: &Path) -> Result<PackageDecl, PackageError> {
    let Some(loader) = MANIFEST_LOADER.get() else {
        return Err(PackageError::Manifest {
            file: path.to_path_buf(),
            message: "this tool was built without the manifest loader, so it can't read rask.toml \
                      (a binary installs it with rask_manifest::install())"
                .to_string(),
        });
    };
    loader(path).map_err(|message| PackageError::Manifest { file: path.to_path_buf(), message })
}

/// The `[profiles]` of the manifest in `dir`, the root of a build: only the
/// root's are used (`struct.build/PR4`). No manifest declares none.
pub fn root_profiles(dir: &Path) -> Result<Vec<rask_ast::decl::ProfileDecl>, PackageError> {
    let manifest_path = dir.join(MANIFEST_FILE);
    if !manifest_path.is_file() {
        return Ok(Vec::new());
    }
    Ok(load_manifest(&manifest_path)?.profiles)
}

/// Read what a package directory declares: the manifest from `rask.toml`,
/// and the declarations of `build.rk` for running `func build()`. Either
/// file may be missing (PK4).
fn read_package_dir(dir: &Path) -> Result<(Option<PackageDecl>, Vec<Decl>), PackageError> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let manifest = if manifest_path.is_file() {
        Some(load_manifest(&manifest_path)?)
    } else {
        None
    };
    let build_rk = dir.join("build.rk");
    let build_decls = if build_rk.is_file() { parse_build_rk(&build_rk)? } else { Vec::new() };
    Ok((manifest, build_decls))
}

/// Parse build.rk, the build script.
fn parse_build_rk(path: &Path) -> Result<Vec<Decl>, PackageError> {
    let source = fs::read_to_string(path)
        .map_err(|e| PackageError::Io(e, path.to_path_buf()))?;

    let mut lexer = rask_lexer::Lexer::new(&source);
    let lex_result = lexer.tokenize();
    if !lex_result.is_ok() {
        return Err(PackageError::Lex {
            file: path.to_path_buf(),
            source,
            errors: lex_result.errors,
        });
    }

    let mut parser = rask_parser::Parser::new(lex_result.tokens);
    let parse_result = parser.parse();
    if !parse_result.is_ok() {
        return Err(PackageError::Parse {
            file: path.to_path_buf(),
            source,
            errors: parse_result.errors,
        });
    }
    Ok(parse_result.decls)
}

/// Path dependencies a build with these scopes active links.
///
/// A dep with no scope is linked by everything. A `[dev-dependencies]` dep is linked
/// only when `"dev"` is active, and likewise `"build"` — which is the whole
/// point of writing one (`struct.build/D4`).
fn path_deps(
    manifest: &Option<PackageDecl>,
    scopes: &[String],
    skipped: &mut HashMap<String, String>,
) -> Vec<DepDecl> {
    let Some(m) = manifest.as_ref() else { return Vec::new() };
    let mut kept = Vec::new();
    for dep in m.deps.iter().filter(|d| d.path.is_some()) {
        match &dep.scope {
            Some(scope) if !scopes.iter().any(|active| active == scope) => {
                skipped.insert(dep.name.clone(), scope.clone());
            }
            _ => kept.push(dep.clone()),
        }
    }
    kept
}

// =========================================================================
// PackageRegistry
// =========================================================================

impl PackageRegistry {
    /// Create a new empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read these files' text from here instead of from disk, each keyed by
    /// its canonical path.
    pub fn use_sources(&mut self, sources: HashMap<PathBuf, String>) {
        self.sources = sources;
    }

    /// Drop every `test` and `benchmark` block from every package
    /// (`std.testing/T1`: stripped in release builds).
    ///
    /// Done here rather than at each consumer so nothing can see a program
    /// the build is not actually compiling — and because it's what makes
    /// `[dev-dependencies]` enforceable: with the test blocks gone, a release build
    /// has no honest reason to reach a dev dependency, so refusing to link
    /// one can't break working code.
    pub fn strip_test_blocks(&mut self) {
        // An import of an unlinked scoped dep goes with them. Its only honest
        // user was a test block, and leaving it behind would fail the build
        // on a line that is now dead. A *use* that survives the strip is a
        // different matter and still fails — as an undefined symbol that
        // names the scope.
        let unlinked: Vec<String> = self.unlinked_scopes.keys().cloned().collect();
        for pkg in &mut self.packages {
            for file in &mut pkg.files {
                file.decls.retain(|d| match &d.kind {
                    DeclKind::Test(_) | DeclKind::Benchmark(_) => false,
                    DeclKind::Import(i) => {
                        !i.path.first().is_some_and(|seg| unlinked.contains(seg))
                    }
                    _ => true,
                });
            }
        }
    }

    /// The package a translation of `key` already made.
    pub fn c_header(&self, key: &CHeaderKey) -> Option<PackageId> {
        self.c_headers.get(key).copied()
    }

    /// Register a translated C header as a package named `name`, each
    /// header's Rask text one file of it.
    pub fn add_c_header(&mut self, key: CHeaderKey, name: &str, files: Vec<SourceFile>) -> PackageId {
        let root_dir = key.0.first().and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or_default();
        let id = PackageId(self.packages.len() as u32);
        self.packages.push(Package {
            id,
            name: name.to_string(),
            path: Vec::new(),
            root_dir,
            files,
            imports: Vec::new(),
            manifest: None,
            build_decls: Vec::new(),
            is_external: false,
            registry_source: None,
        });
        self.c_headers.insert(key, id);
        id
    }

    /// Whether package `id` is a translated C header.
    pub fn is_c_header(&self, id: PackageId) -> bool {
        self.c_headers.values().any(|h| *h == id)
    }

    /// `importer`'s `import c … as alias` names header package `header`.
    pub fn bind_c_import(&mut self, importer: PackageId, alias: String, header: PackageId) {
        self.c_imports.insert((importer, alias), header);
        if let Some(pkg) = self.get_mut(importer) {
            if !pkg.imports.contains(&header) {
                pkg.imports.push(header);
            }
        }
    }

    /// The header package `importer`'s alias names.
    pub fn c_import(&self, importer: PackageId, alias: &str) -> Option<PackageId> {
        self.c_imports.get(&(importer, alias.to_string())).copied()
    }

    /// Header package `header` leaves its `name` to another declaration of
    /// C symbol `symbol` (CI4).
    pub fn override_c_function(&mut self, header: PackageId, name: String, symbol: String) {
        self.c_overrides.entry(header).or_default().insert(name, symbol);
    }

    /// Every header package's C functions declared elsewhere (CI4).
    pub fn c_overrides(&self) -> &HashMap<PackageId, HashMap<String, String>> {
        &self.c_overrides
    }

    /// What the translator skipped in header package `header`, and why.
    pub fn record_c_skipped(&mut self, header: PackageId, skipped: HashMap<String, String>) {
        self.c_skipped.entry(header).or_default().extend(skipped);
    }

    /// Per header package, what its translation skipped, and why.
    pub fn c_skipped(&self) -> &HashMap<PackageId, HashMap<String, String>> {
        &self.c_skipped
    }

    /// Claim the next file id, for a file no discovery read.
    pub fn take_file_id(&mut self) -> u16 {
        let id = self.next_file_id;
        self.next_file_id += 1;
        id
    }

    /// Root deps this build didn't link, and the scope that would have.
    pub fn unlinked_scopes(&self) -> &HashMap<String, String> {
        &self.unlinked_scopes
    }

    /// Also link the root's deps in this scope — `"dev"` wherever `test`
    /// blocks are compiled, `"build"` for the build script
    /// (`struct.build/D4`).
    pub fn include_scope(&mut self, scope: &str) -> &mut Self {
        if !self.root_scopes.iter().any(|s| s == scope) {
            self.root_scopes.push(scope.to_string());
        }
        self
    }

    /// Discover a package from a directory path.
    ///
    /// Recursively discovers nested sub-packages and path dependencies.
    pub fn discover(&mut self, root: &Path) -> Result<PackageId, PackageError> {
        self.discover_with_path(root, vec![], false)
    }

    /// Discover a workspace root, returning IDs for all member packages (WS1-WS3).
    ///
    /// If the root rask.toml has `members = [...]`, discovers each member as a
    /// separate root package. Otherwise falls back to regular `discover()`.
    /// All members share a single lock file (WS2) and can reference each
    /// other via path dependencies (WS3).
    pub fn discover_workspace(&mut self, root: &Path) -> Result<Vec<PackageId>, PackageError> {
        let manifest_path = root.join(MANIFEST_FILE);
        if !manifest_path.is_file() {
            let id = self.discover(root)?;
            return Ok(vec![id]);
        }

        let manifest = Some(load_manifest(&manifest_path)?);
        let members = manifest.as_ref()
            .and_then(|m| m.members())
            .cloned()
            .unwrap_or_default();

        if members.is_empty() {
            let id = self.discover(root)?;
            return Ok(vec![id]);
        }

        let mut ids = Vec::new();
        for member in &members {
            let member_dir = root.join(member);
            if !member_dir.is_dir() {
                return Err(PackageError::Io(
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("workspace member '{}' not found", member),
                    ),
                    member_dir,
                ));
            }
            let id = self.discover(&member_dir)?;
            ids.push(id);
        }

        Ok(ids)
    }

    /// Register a package and return its ID. Handles name_to_id dedup.
    fn register_package(&mut self, mut package: Package, pkg_path: Vec<String>) -> PackageId {
        let id = PackageId(self.packages.len() as u32);
        package.id = id;
        let name = package.name.clone();
        // A dependency's sub-package is reached through the dependency, never
        // by its own name: liba's `inner` is no answer to a dependency `inner`.
        let by_name = !(package.is_external && pkg_path.len() > 1);
        self.packages.push(package);
        self.path_to_id.insert(pkg_path, id);
        if by_name && !self.name_to_id.contains_key(&name) {
            self.name_to_id.insert(name, id);
        }
        id
    }

    /// Resolve path dependencies for a package and record them as imports.
    fn resolve_path_deps(
        &mut self,
        pkg_id: PackageId,
        deps: Vec<DepDecl>,
        base_dir: &Path,
    ) -> Result<(), PackageError> {
        for dep in deps {
            if let Some(ref dep_path) = dep.path {
                let dep_dir = base_dir.join(dep_path);
                if dep_dir.is_dir() {
                    let dep_id = self.discover_dep(&dep_dir, &dep.name)?;
                    if let Some(pkg) = self.packages.get_mut(pkg_id.0 as usize) {
                        pkg.imports.push(dep_id);
                    }
                }
            }
        }
        Ok(())
    }

    /// Discover a local package with a given package path prefix.
    /// `external` for a sub-package of a dependency, which is part of that
    /// dependency.
    fn discover_with_path(
        &mut self,
        dir: &Path,
        path_prefix: Vec<String>,
        external: bool,
    ) -> Result<PackageId, PackageError> {
        let dir_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("main")
            .to_string();

        let mut pkg_path = path_prefix.clone();
        if !pkg_path.is_empty() || dir_name != "." {
            pkg_path.push(dir_name.clone());
        }

        if let Some(&id) = self.path_to_id.get(&pkg_path) {
            return Ok(id);
        }

        // The manifest and the build script, either of which may be missing
        let (manifest, build_decls) = read_package_dir(dir)?;

        // Name from rask.toml or directory (display name only — path stays as directory)
        let pkg_name = manifest.as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| pkg_path.last().cloned().unwrap_or_else(|| "main".to_string()));

        let (files, subdirs) = collect_rk_files(dir)?;
        let source_files =
            parse_rk_files(&mut self.next_node_id, &mut self.next_file_id, files, &self.sources)?;
        let mut skipped = HashMap::new();
        let scopes = if external { Vec::new() } else { self.root_scopes.clone() };
        let deps = path_deps(&manifest, &scopes, &mut skipped);
        self.unlinked_scopes.extend(skipped);

        let package = Package {
            id: PackageId(0), // placeholder, set by register_package
            name: pkg_name,
            path: pkg_path.clone(),
            root_dir: dir.to_path_buf(),
            files: source_files,
            imports: Vec::new(),
            manifest,
            build_decls,
            is_external: external,
            registry_source: None,
        };

        let id = self.register_package(package, pkg_path.clone());

        for subdir in subdirs {
            self.discover_with_path(&subdir, pkg_path.clone(), external)?;
        }

        // Discover path dependencies (struct.build/D2)
        self.resolve_path_deps(id, deps, dir)?;

        Ok(id)
    }

    /// Discover an external dependency from a path.
    fn discover_dep(
        &mut self,
        dir: &Path,
        dep_name: &str,
    ) -> Result<PackageId, PackageError> {
        let canonical = dir.canonicalize()
            .unwrap_or_else(|_| dir.to_path_buf());

        // Already discovered under this name. Another entry may point the same
        // name at a different directory; that one's manifest must still agree,
        // whichever entry was read first.
        if let Some(&id) = self.name_to_id.get(dep_name) {
            if self.packages[id.0 as usize].root_dir != canonical {
                let (manifest, _) = read_package_dir(&canonical)?;
                if let Some(name) = manifest.map(|m| m.name).filter(|n| n != dep_name) {
                    return Err(PackageError::EntryName { entry: dep_name.to_string(), name, dir: canonical });
                }
            }
            return Ok(id);
        }

        // Cycle detection
        if !self.discovering.insert(canonical.clone()) {
            return Err(PackageError::CircularDependency(
                self.discovering.iter().map(|p| p.display().to_string()).collect()
            ));
        }

        // The manifest and the build script, either of which may be missing
        let (manifest, build_decls) = read_package_dir(&canonical)?;

        let pkg_name = manifest.as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| dep_name.to_string());
        if pkg_name != dep_name {
            self.discovering.remove(&canonical);
            return Err(PackageError::EntryName { entry: dep_name.to_string(), name: pkg_name, dir: canonical });
        }

        let (files, subdirs) = collect_rk_files(&canonical)?;
        let source_files =
            parse_rk_files(&mut self.next_node_id, &mut self.next_file_id, files, &self.sources)?;
        let deps = path_deps(&manifest, &[], &mut HashMap::new());
        let pkg_path = vec![pkg_name.clone()];

        let package = Package {
            id: PackageId(0),
            name: pkg_name,
            path: pkg_path.clone(),
            root_dir: canonical.clone(),
            files: source_files,
            imports: Vec::new(),
            manifest,
            build_decls,
            is_external: true,
            registry_source: None,
        };

        let id = self.register_package(package, pkg_path.clone());
        // Its sub-packages, `liba.inner`, which liba imports as `inner`
        // (struct.modules/PO3).
        for subdir in subdirs {
            self.discover_with_path(&subdir, pkg_path.clone(), true)?;
        }
        self.resolve_path_deps(id, deps, &canonical)?;
        self.discovering.remove(&canonical);

        Ok(id)
    }

    /// Get a package by ID.
    /// The next unused node id, for declarations made outside any package's
    /// files: a C header's translation (struct.c-interop/CI1).
    /// Swap the text of one of package `id`'s files and parse it again,
    /// under the file id it had. For a tool that compiles an edited copy of
    /// a package without writing it to disk (`rask claims --mutate`).
    pub fn replace_source(&mut self, id: PackageId, path: &Path, source: String) -> Result<(), PackageError> {
        let next_id = &mut self.next_node_id;
        let Some(pkg) = self.packages.get_mut(id.0 as usize) else {
            return Ok(());
        };
        let Some(slot) = pkg.files.iter().position(|f| f.path == path) else {
            return Ok(());
        };
        let mut file_id = pkg.files[slot].file_id;
        let mut parsed = parse_rk_sources(next_id, &mut file_id, vec![(path.to_path_buf(), source)])?;
        if let Some(file) = parsed.pop() {
            pkg.files[slot] = file;
        }
        Ok(())
    }

    pub fn next_node_id_mut(&mut self) -> &mut u32 {
        &mut self.next_node_id
    }

    pub fn get(&self, id: PackageId) -> Option<&Package> {
        self.packages.get(id.0 as usize)
    }

    /// Get a mutable package by ID.
    pub fn get_mut(&mut self, id: PackageId) -> Option<&mut Package> {
        self.packages.get_mut(id.0 as usize)
    }

    /// The dependency package `id` is part of, by the name its manifest
    /// gives it: its own for a dependency, the enclosing one's for a
    /// dependency's sub-package. `None` for the project's own packages. What
    /// imports, the manifest's `allow` and the lock know it by. The name, not
    /// the directory: a root that `--claims` opens up as a dependency keeps
    /// the path of the directory it sits in.
    pub fn dependency(&self, id: PackageId) -> Option<&str> {
        self.dependency_root(id).and_then(|top| self.get(top)).map(|top| top.name.as_str())
    }

    /// The top-level package of the dependency package `id` is part of:
    /// itself for a dependency, the enclosing one for a sub-package.
    pub fn dependency_root(&self, id: PackageId) -> Option<PackageId> {
        let pkg = self.get(id)?;
        if !pkg.is_external {
            return None;
        }
        Some(pkg.path.first().and_then(|first| self.lookup_path(std::slice::from_ref(first))).unwrap_or(id))
    }

    /// Look up package by full path (e.g., ["http", "client"]).
    pub fn lookup_path(&self, path: &[String]) -> Option<PackageId> {
        self.path_to_id.get(path).copied()
    }

    /// Look up package by simple name (e.g., "http").
    pub fn lookup_name(&self, name: &str) -> Option<PackageId> {
        self.name_to_id.get(name).copied()
    }

    /// Get all packages.
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// Get the number of packages.
    pub fn len(&self) -> usize {
        self.packages.len()
    }

    /// Check if empty.
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// Register a package from the local cache (downloaded from a registry).
    ///
    /// Parses .rk files from `cache_dir`, creates a Package with
    /// `is_external: true` and the given `registry_url` as source.
    pub fn register_cached(
        &mut self,
        name: &str,
        version: &str,
        cache_dir: &Path,
        registry_url: &str,
    ) -> Result<PackageId, PackageError> {
        // Already registered?
        if let Some(&id) = self.name_to_id.get(name) {
            return Ok(id);
        }

        // The manifest and the build script, either of which may be missing
        let (manifest, build_decls) = read_package_dir(cache_dir)?;

        let pkg_name = manifest.as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| name.to_string());
        if pkg_name != name {
            return Err(PackageError::EntryName { entry: name.to_string(), name: pkg_name, dir: cache_dir.to_path_buf() });
        }

        let (files, _subdirs) = collect_rk_files(cache_dir)?;
        let source_files =
            parse_rk_files(&mut self.next_node_id, &mut self.next_file_id, files, &self.sources)?;
        let pkg_path = vec![pkg_name.clone()];

        // Build a manifest with the correct version if the package has none
        let manifest = manifest.or_else(|| {
            Some(rask_ast::decl::PackageDecl {
                name: pkg_name.clone(),
                version: version.to_string(),
                deps: Vec::new(),
                features: Vec::new(),
                metadata: Vec::new(),
                list_metadata: Vec::new(),
                profiles: Vec::new(),
                claims: Vec::new(),
            })
        });

        let package = Package {
            id: PackageId(0),
            name: pkg_name,
            path: pkg_path.clone(),
            root_dir: cache_dir.to_path_buf(),
            files: source_files,
            imports: Vec::new(),
            manifest,
            build_decls,
            is_external: true,
            registry_source: Some(registry_url.to_string()),
        };

        Ok(self.register_package(package, pkg_path))
    }

    /// Register a package whose sources the caller holds in memory, importing
    /// `imports` (packages already registered), with `root_dir` as its folder.
    /// How the toolchain checks Rask it ships inside its own binary, like the
    /// manifest loader and the schema library under it, and how loose files
    /// are compiled. An external package is checked as a fetched dependency is.
    pub fn add_source_package(
        &mut self,
        name: &str,
        root_dir: PathBuf,
        sources: Vec<(PathBuf, String)>,
        imports: Vec<PackageId>,
        is_external: bool,
    ) -> Result<PackageId, PackageError> {
        let files = parse_rk_sources(&mut self.next_node_id, &mut self.next_file_id, sources)?;
        let package = Package {
            id: PackageId(0),
            name: name.to_string(),
            path: vec![name.to_string()],
            root_dir,
            files,
            imports,
            manifest: None,
            build_decls: Vec::new(),
            is_external,
            registry_source: None,
        };
        Ok(self.register_package(package, vec![name.to_string()]))
    }

    #[cfg(test)]
    pub fn add_package(&mut self, name: String, path: Vec<String>, root_dir: std::path::PathBuf) -> PackageId {
        let package = Package {
            id: PackageId(0),
            name: name.clone(),
            path: path.clone(),
            root_dir,
            files: Vec::new(),
            imports: Vec::new(),
            manifest: None,
            build_decls: Vec::new(),
            is_external: false,
            registry_source: None,
        };
        self.register_package(package, path)
    }

    #[cfg(test)]
    pub fn add_package_with_decls(
        &mut self,
        name: String,
        path: Vec<String>,
        root_dir: std::path::PathBuf,
        decls: Vec<Decl>,
    ) -> PackageId {
        let package = Package {
            id: PackageId(0),
            name: name.clone(),
            path: path.clone(),
            root_dir: root_dir.clone(),
            files: vec![SourceFile {
                path: root_dir.join("lib.rk"),
                source: String::new(),
                decls,
                file_id: {
                    let id = self.next_file_id;
                    self.next_file_id += 1;
                    id
                },
            }],
            imports: Vec::new(),
            manifest: None,
            build_decls: Vec::new(),
            is_external: false,
            registry_source: None,
        };
        self.register_package(package, path)
    }

    /// Get all declarations from a package (flattened from all files).
    pub fn all_decls(&self, id: PackageId) -> Vec<&Decl> {
        self.get(id)
            .map(|pkg| pkg.files.iter().flat_map(|f| &f.decls).collect())
            .unwrap_or_default()
    }
}

impl Package {
    /// Get all declarations in this package (from all files).
    pub fn all_decls(&self) -> impl Iterator<Item = &Decl> {
        self.files.iter().flat_map(|f| &f.decls)
    }

    /// Get the full package path as a dot-separated string.
    pub fn path_string(&self) -> String {
        self.path.join(".")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use tempfile::TempDir;

    fn create_test_package(dir: &Path, files: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        for (name, content) in files {
            let path = dir.join(name);
            let mut file = File::create(path).unwrap();
            file.write_all(content.as_bytes()).unwrap();
        }
    }

    #[test]
    fn test_discover_single_package() {
        let tmp = TempDir::new().unwrap();
        let pkg_dir = tmp.path().join("mypackage");

        create_test_package(&pkg_dir, &[
            ("main.rk", "func main() { }"),
            ("util.rk", "func helper() { }"),
        ]);

        let mut registry = PackageRegistry::new();
        let id = registry.discover(&pkg_dir).unwrap();

        let pkg = registry.get(id).unwrap();
        assert_eq!(pkg.name, "mypackage");
        assert_eq!(pkg.files.len(), 2);
    }

    #[test]
    fn test_discover_nested_packages() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("project");
        let sub = root.join("sub");

        create_test_package(&root, &[
            ("main.rk", "func main() { }"),
        ]);
        create_test_package(&sub, &[
            ("helper.rk", "func help() { }"),
        ]);

        let mut registry = PackageRegistry::new();
        registry.discover(&root).unwrap();

        assert_eq!(registry.len(), 2);

        // Check root package
        let root_id = registry.lookup_name("project").unwrap();
        let root_pkg = registry.get(root_id).unwrap();
        assert_eq!(root_pkg.path, vec!["project"]);

        // Check sub package
        let sub_id = registry.lookup_path(&["project".to_string(), "sub".to_string()]).unwrap();
        let sub_pkg = registry.get(sub_id).unwrap();
        assert_eq!(sub_pkg.path, vec!["project", "sub"]);
    }

    /// Reading rask.toml takes the loader the binary installs
    /// (rask_manifest::install). Without it the error says so instead of
    /// treating the package as having no manifest. Discovery through the
    /// real loader is tested in rask-manifest.
    #[test]
    fn a_manifest_without_the_loader_is_an_error() {
        let tmp = TempDir::new().unwrap();
        let pkg_dir = tmp.path().join("mydir");
        create_test_package(&pkg_dir, &[
            ("rask.toml", "schema = \"rask-package@1\"\n"),
            ("main.rk", "func main() { }"),
        ]);
        let err = PackageRegistry::new().discover(&pkg_dir).unwrap_err();
        assert!(err.to_string().contains("manifest loader"), "{err}");
    }

    #[test]
    fn test_build_dir_skipped() {
        let tmp = TempDir::new().unwrap();
        let pkg_dir = tmp.path().join("mypackage");

        create_test_package(&pkg_dir, &[
            ("main.rk", "func main() { }"),
        ]);
        // Create build output directory — should be skipped
        fs::create_dir_all(pkg_dir.join("build").join("debug")).unwrap();

        let mut registry = PackageRegistry::new();
        registry.discover(&pkg_dir).unwrap();

        // Only the root package, no build/ sub-packages
        assert_eq!(registry.len(), 1);
    }
}

/// What an `import` path names, from a given package (modules/IM1–IM3,
/// PO1–PO3). One answer for the resolver and for the rewrite that qualifies
/// package references, so the two can't disagree.
///
/// A package inside the root's directory is named by its path from the root
/// (`pa.sub`); any other, a dependency, by its name. An import may write that
/// key as is, with the root package's name in front (`import myapp.pa`), or
/// relative to the importing package (`import sub` inside `pa`).
///
/// Inside a dependency, a path names the dependency's own sub-packages
/// first, then other dependencies, and never the program's packages: liba's
/// `import inner` is liba's `inner`, whatever the program has by that name.
#[derive(Debug, Clone, Default)]
pub struct ImportIndex {
    by_key: HashMap<String, PackageId>,
    key_of: HashMap<PackageId, String>,
    /// The dependency each dependency package belongs to, by name.
    dependency_of: HashMap<PackageId, String>,
    /// The dependencies each dependency's manifest declares, by name: all
    /// it may import besides itself (struct.build/D3b).
    declared: HashMap<String, HashSet<String>>,
    root: Option<PackageId>,
    root_name: String,
}

impl ImportIndex {
    pub fn new(registry: &PackageRegistry, root: PackageId) -> Self {
        let mut index = ImportIndex { root: Some(root), ..Default::default() };
        let root_path = registry.get(root).map(|p| p.path.clone()).unwrap_or_default();
        index.root_name = registry.get(root).map(|p| p.name.clone()).unwrap_or_default();
        for pkg in registry.packages() {
            if pkg.id == root {
                continue;
            }
            // A header package is reached through its `import c` alias only,
            // never by a path; its key names it in messages and link symbols.
            if registry.is_c_header(pkg.id) {
                index.key_of.insert(pkg.id, pkg.name.clone());
                continue;
            }
            // A dependency by its name, a sub-package under it: `liba`, `liba.inner`.
            let key = if !pkg.is_external && pkg.path.len() > root_path.len() && pkg.path.starts_with(&root_path) {
                pkg.path[root_path.len()..].join(".")
            } else if let Some(dep) = registry.dependency(pkg.id) {
                std::iter::once(dep).chain(pkg.path.iter().skip(1).map(String::as_str)).collect::<Vec<_>>().join(".")
            } else {
                pkg.name.clone()
            };
            if let Some(dep) = registry.dependency(pkg.id) {
                index.dependency_of.insert(pkg.id, dep.to_string());
                if registry.dependency_root(pkg.id) == Some(pkg.id) {
                    // A dependency links no scoped dependencies of its own.
                    let declared = pkg.manifest.iter().flat_map(|m| &m.deps).filter(|d| d.scope.is_none());
                    index.declared.insert(dep.to_string(), declared.map(|d| d.name.clone()).collect());
                }
            }
            index.by_key.insert(key.clone(), pkg.id);
            index.key_of.insert(pkg.id, key);
        }
        index
    }

    /// A package's key: its path from the root, or a dependency's name.
    /// `None` for the root itself.
    pub fn key(&self, id: PackageId) -> Option<&str> {
        self.key_of.get(&id).map(String::as_str)
    }

    /// The package `path` names from `importer`, and how many of its segments
    /// that takes: the longest prefix that names one. `import pa.sub.f` is
    /// `pa.sub` and two segments, then the member `f`.
    pub fn package(&self, path: &[String], importer: Option<PackageId>) -> Option<(PackageId, usize)> {
        let importer_key = importer.filter(|i| Some(*i) != self.root).and_then(|i| self.key(i));
        let importer_dep = importer.and_then(|i| self.dependency_of.get(&i));
        (1..=path.len()).rev().find_map(|n| {
            let segments = &path[..n];
            let written = segments.join(".");
            if let Some(dep) = importer_dep {
                return self.dependency_candidates(dep, importer_key, written)
                    .find(|id| self.reaches(dep, *id))
                    .map(|id| (id, n));
            }
            let mut candidates = vec![written.clone()];
            if n > 1 && segments[0] == self.root_name {
                candidates.push(segments[1..].join("."));
            }
            if let Some(k) = importer_key {
                candidates.push(format!("{}.{}", k, written));
            }
            candidates.into_iter().find_map(|k| self.by_key.get(&k).map(|id| (*id, n)))
        })
    }

    /// The dependency `path` names from inside a dependency whose manifest
    /// doesn't declare it, when `package` finds nothing for that reason:
    /// liba's `import libb`, where only the app lists libb.
    pub fn undeclared(&self, path: &[String], importer: Option<PackageId>) -> Option<&str> {
        let importer_key = importer.filter(|i| Some(*i) != self.root).and_then(|i| self.key(i));
        let dep = importer.and_then(|i| self.dependency_of.get(&i))?;
        (1..=path.len()).rev().find_map(|n| {
            self.dependency_candidates(dep, importer_key, path[..n].join("."))
                .find(|id| self.dependency_of.contains_key(id) && !self.reaches(dep, *id))
                .and_then(|id| self.dependency_of.get(&id))
                .map(String::as_str)
        })
    }

    /// What a path written inside dependency `dep` may name, in order: its
    /// own sub-packages, then another dependency.
    fn dependency_candidates<'a>(
        &'a self,
        dep: &str,
        importer_key: Option<&str>,
        written: String,
    ) -> impl Iterator<Item = PackageId> + 'a {
        [format!("{dep}.{written}"), format!("{}.{written}", importer_key.unwrap_or(dep)), written]
            .into_iter()
            .filter_map(|k| self.by_key.get(&k).copied())
    }

    /// Whether code in dependency `from` may import package `id`: one of its
    /// own, or part of a dependency its manifest declares.
    fn reaches(&self, from: &str, id: PackageId) -> bool {
        self.dependency_of.get(&id).is_some_and(|d| {
            d == from || self.declared.get(from).is_some_and(|names| names.contains(d))
        })
    }
}

/// The names a package's declarations make public: what `import pa.Name`
/// and `import pa.*` can bind. A public enum's variants count, so
/// `import pa.Circle` works.
fn public_names<'a>(decls: impl IntoIterator<Item = &'a Decl>) -> HashSet<String> {
    let mut names = HashSet::new();
    for d in decls {
        let public = match &d.kind {
            DeclKind::Fn(f) => f.is_pub,
            DeclKind::Extern(_) => true,
            DeclKind::Struct(s) => s.is_pub,
            DeclKind::Enum(e) => {
                if e.is_pub {
                    names.extend(e.variants.iter().map(|v| v.name.clone()));
                }
                e.is_pub
            }
            DeclKind::Interface(i) => i.is_pub,
            DeclKind::Const(c) => c.is_pub,
            DeclKind::Annotation(a) => a.is_pub,
            DeclKind::TypeAlias(a) => a.is_pub,
            DeclKind::Union(u) => u.is_pub,
            _ => false,
        };
        if let (true, Some(name)) = (public, d.name()) {
            names.insert(name.to_string());
        }
    }
    names
}

impl PackageRegistry {
    /// Each file's package, and what each package's `import` lines bind:
    /// `import pa` binds the package `pa`, `import pa.Cat as C` the name `C`
    /// for `pa`'s `Cat`, `import pa.*` every public name of `pa`. A stdlib
    /// module, or a name the package doesn't make public, binds nothing here.
    /// Desugar, the resolver and the checker all read this one table.
    pub fn scopes(&self, index: &ImportIndex) -> rask_ast::package::Packages {
        let file_package: HashMap<u16, PackageId> =
            self.packages().iter().flat_map(|p| p.files.iter().map(|f| (f.file_id, p.id))).collect();
        let public: HashMap<PackageId, HashSet<String>> = self
            .packages()
            .iter()
            .map(|p| (p.id, public_names(p.all_decls())))
            .collect();
        let mut imports: HashMap<PackageId, rask_ast::package::PackageImports> = HashMap::new();
        for p in self.packages() {
            // Imports offering different items under one name are the
            // resolver's error at a use (modules/IM6), so which one this table
            // keeps never decides a program that compiles. Named imports go in
            // first and globs fill the gaps, so a re-export of one item through
            // both means the same either way.
            let mut globbed: Vec<(String, (PackageId, String))> = Vec::new();
            for decl in p.all_decls() {
                if let DeclKind::CImport(c) = &decl.kind {
                    if let Some(header) = self.c_import(p.id, &c.alias) {
                        imports.entry(p.id).or_default().packages.insert(c.alias.clone(), header);
                    }
                    continue;
                }
                let DeclKind::Import(import) = &decl.kind else { continue };
                let path = &import.path;
                let Some((pkg, len)) = index.package(path, Some(p.id)) else { continue };
                let entry = imports.entry(p.id).or_default();
                let names = public.get(&pkg);
                if len == path.len() {
                    if import.is_glob {
                        for name in names.into_iter().flatten() {
                            globbed.push((name.clone(), (pkg, name.clone())));
                        }
                    } else {
                        let binding = import.alias.clone().unwrap_or_else(|| path[len - 1].clone());
                        entry.packages.insert(binding, pkg);
                    }
                } else if len == path.len() - 1 {
                    let name = &path[len];
                    if names.is_some_and(|n| n.contains(name)) {
                        let binding = import.alias.clone().unwrap_or_else(|| name.clone());
                        entry.names.insert(binding, (pkg, name.clone()));
                    }
                }
            }
            if !globbed.is_empty() {
                let entry = imports.entry(p.id).or_default();
                for (name, item) in globbed {
                    entry.names.entry(name).or_insert(item);
                }
            }
        }
        rask_ast::package::Packages { file_package, imports }
    }
}
