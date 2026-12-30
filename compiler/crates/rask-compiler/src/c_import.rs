// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `import c "header.h"`: the header's translation, compiled as a package.
//!
//! The translator writes Rask source, the same text `rask bindc` would write
//! (struct.c-interop/BI1). That text is parsed like any file and registered as
//! a package of its own, which the `import c` alias names the way `import pa`
//! names `pa`: `c.Point` is the header package's `Point`. From there a header's
//! declarations are ordinary declarations, with nothing downstream that knows
//! they came from C.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rask_ast::decl::{CImportDecl, Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::Span;
use rask_diagnostics::{Diagnostic, ToDiagnostic};
use rask_resolve::{CHeaderKey, PackageId, PackageRegistry, SourceFile};

/// Where the headers live and who reads them.
pub struct Context<'a> {
    /// The directory of each file, by file id.
    pub source_dirs: &'a HashMap<u16, PathBuf>,
    pub arch: &'a str,
    pub os: &'a str,
}

/// Translate every package's `import c` lines into header packages in the
/// registry, and bind each alias to its package.
///
/// One package per set of headers and what's hidden: two imports of the same
/// headers share it, since a second copy of its structs would be a second set
/// of types. Running this again on the same registry adds nothing.
pub fn translate_imports(registry: &mut PackageRegistry, cx: &Context) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let importers: Vec<(PackageId, Vec<(CImportDecl, Span)>)> = registry
        .packages()
        .iter()
        .filter(|p| !registry.is_c_header(p.id))
        .map(|p| {
            let imports = p
                .all_decls()
                .filter_map(|d| match &d.kind {
                    DeclKind::CImport(c) => Some((c.clone(), d.span)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (p.id, imports)
        })
        .filter(|(_, imports)| !imports.is_empty())
        .collect();
    if importers.is_empty() {
        return diagnostics;
    }

    // One declaration per C symbol: an extern a package declares itself
    // replaces the header's (CI4), and so does the stdlib's, which declares a
    // few C functions for its own use (`strlen`, `fread`), and so does the
    // first header package's. The header's name then reaches that one.
    // The stdlib's as this build carries it: a C function only an
    // unimported library declares has no other declaration to defer to, so
    // the header's is the one. (Taking every stdlib file's would drop the
    // header's `strlen` for fs.rk's, which a program without fs doesn't
    // have.) fs.rk declares `strlen -> usize` where the header says `c_size`,
    // so `c.strlen`'s type still follows whether fs is in the build: #2984.
    let reach = crate::stdlib_reach(
        registry.packages().iter().filter(|p| !registry.is_c_header(p.id)).flat_map(|p| p.all_decls()),
    );
    let stdlib = rask_stdlib::StubRegistry::compilable_decls(&reach);
    let mut externs: HashSet<String> = HashSet::new();
    for d in registry.packages().iter().flat_map(|p| p.all_decls()).chain(stdlib.iter()) {
        if let DeclKind::Extern(e) = &d.kind {
            if !is_macro(e) {
                externs.insert(e.c_symbol());
            }
        }
    }

    for (importer, imports) in importers {
        // Every `import c` line with one alias is one import: its headers
        // share the alias's namespace (CI1).
        let mut by_alias: Vec<(String, Span, Vec<(String, Span)>, Vec<String>)> = Vec::new();
        for (import, span) in imports {
            let at = match by_alias.iter().position(|(alias, ..)| *alias == import.alias) {
                Some(i) => i,
                None => {
                    by_alias.push((import.alias.clone(), span, Vec::new(), Vec::new()));
                    by_alias.len() - 1
                }
            };
            let entry = &mut by_alias[at];
            entry.2.extend(import.headers.iter().map(|h| (h.clone(), span)));
            entry.3.extend(import.hiding.iter().cloned());
        }
        for (alias, span, headers, mut hiding) in by_alias {
            if registry.c_import(importer, &alias).is_some() {
                continue;
            }
            let mut found: Vec<(String, PathBuf)> = Vec::new();
            let mut missing = false;
            for (header, at) in &headers {
                match locate(header, at.file_id, cx) {
                    Ok(p) => {
                        let p = canonical(&p);
                        if !found.iter().any(|(_, f)| *f == p) {
                            found.push((header.clone(), p));
                        }
                    }
                    Err(msg) => {
                        missing = true;
                        diagnostics.push(header_not_found(header, *at, "imported here", msg));
                    }
                }
            }
            if missing {
                continue;
            }
            hiding.sort();
            hiding.dedup();
            let mut paths: Vec<PathBuf> = found.iter().map(|(_, p)| p.clone()).collect();
            paths.sort();
            let key: CHeaderKey = (paths, hiding);
            let header_pkg = match registry.c_header(&key) {
                Some(id) => id,
                None => match translate_package(registry, key, &alias, span, &found, &mut externs, cx) {
                    Ok(id) => id,
                    Err(mut diags) => {
                        diagnostics.append(&mut diags);
                        continue;
                    }
                },
            };
            registry.bind_c_import(importer, alias, header_pkg);
        }
    }
    diagnostics
}

/// One alias's headers, translated into a package named after it.
fn translate_package(
    registry: &mut PackageRegistry,
    key: CHeaderKey,
    alias: &str,
    span: Span,
    headers: &[(String, PathBuf)],
    externs: &mut HashSet<String>,
    cx: &Context,
) -> Result<PackageId, Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let mut files: Vec<SourceFile> = Vec::new();
    let mut skipped: HashMap<String, String> = HashMap::new();
    let mut overrides: Vec<(String, String)> = Vec::new();
    // What each header declares is the package's once: two headers that
    // include a third both carry its declarations.
    let mut declared: HashSet<String> = HashSet::new();
    for (header, found) in headers {
        let text = match translate(&found.display().to_string(), found, &key.1, cx) {
            Ok(t) => t,
            Err(msg) => {
                diagnostics.push(
                    Diagnostic::error(format!("couldn't read C header `{}`", header))
                        .with_code("E0211")
                        .with_primary(span, "imported here")
                        .with_note(msg),
                );
                continue;
            }
        };
        skipped.extend(text.skipped);
        let file_id = registry.take_file_id();
        let mut lexer = rask_lexer::Lexer::new_with_file_id(&text.source, file_id);
        let lexed = lexer.tokenize();
        let next_id = registry.next_node_id_mut();
        let mut parser = rask_parser::Parser::new_with_file_id(lexed.tokens, *next_id, file_id);
        let parsed = parser.parse();
        *next_id = parser.next_node_id();
        if !lexed.errors.is_empty() || !parsed.errors.is_empty() {
            diagnostics.extend(lexed.errors.iter().map(|e| e.to_diagnostic()));
            diagnostics.extend(parsed.errors.iter().map(|e| e.to_diagnostic()));
            diagnostics.push(
                Diagnostic::error(format!("the Rask translation of `{}` doesn't parse", header))
                    .with_primary(span, "imported here")
                    .with_note("this is a bug in the C translator; `rask bindc` shows the text"),
            );
            continue;
        }
        let decls: Vec<Decl> = parsed
            .decls
            .into_iter()
            .filter(|d| match &d.kind {
                DeclKind::Extern(e) if !is_macro(e) => {
                    if !declared.insert(e.name.clone()) {
                        return false;
                    }
                    let symbol = e.c_symbol();
                    if externs.contains(&symbol) {
                        overrides.push((e.name.clone(), symbol));
                        return false;
                    }
                    true
                }
                _ => d.name().map_or(true, |n| declared.insert(n.to_string())),
            })
            .collect();
        for d in &decls {
            if let DeclKind::Extern(e) = &d.kind {
                if !is_macro(e) {
                    externs.insert(e.c_symbol());
                }
            }
        }
        files.push(SourceFile {
            path: PathBuf::from(format!("{} (as Rask)", found.display())),
            decls,
            source: text.source,
            file_id,
        });
    }
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    let id = registry.add_c_header(key, alias, files);
    for (name, symbol) in overrides {
        registry.override_c_function(id, name, symbol);
    }
    registry.record_c_skipped(id, skipped);
    Ok(id)
}

/// A written `header:` (`@c_macro(…, header: "a.h")`, `@c_name("struct pt",
/// header: "a.h")`) names its header the way `import c` does, beside the file
/// it's written in. Resolved here, once, to the path the C a macro call
/// compiles into includes; a header `import c` translated already names its
/// own path.
pub fn resolve_macro_headers(decls: &mut [Decl], cx: &Context) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    for d in decls.iter_mut() {
        // A macro's header is what its C is compiled with. A record's is
        // only needed by a macro handed one, and that compile says so if it
        // can't be found.
        let (attr, what) = match &mut d.kind {
            DeclKind::Extern(e) => {
                let what = format!("the header C macro `{}` is compiled with", e.name);
                (e.attrs.iter_mut().find(|a| a.is("c_macro")), Some(what))
            }
            DeclKind::Struct(s) => (s.attrs.iter_mut().find(|a| a.is("c_name")), None),
            DeclKind::Union(u) => (u.attrs.iter_mut().find(|a| a.is("c_name")), None),
            _ => continue,
        };
        let Some(args) = attr.and_then(|a| a.args.as_mut()) else { continue };
        let Some(arg) = args.iter_mut().find(|a| a.label.as_deref() == Some("header")) else { continue };
        let Some(header) = arg.value.string() else { continue };
        if Path::new(&header).is_absolute() {
            continue;
        }
        match locate(&header, d.span.file_id, cx) {
            Ok(path) => {
                let path = canonical(&path).display().to_string();
                arg.value = rask_ast::attr::AttrValue::Expr(Expr {
                    id: rask_ast::NodeId::DUMMY,
                    kind: ExprKind::String(path),
                    span: d.span,
                });
            }
            Err(msg) => {
                if let Some(what) = what {
                    diags.push(header_not_found(&header, d.span, &what, msg));
                }
            }
        }
    }
    diags
}

fn is_macro(e: &rask_ast::decl::ExternDecl) -> bool {
    rask_ast::attr::c_macro(&e.attrs).is_some()
}

fn header_not_found(header: &str, span: rask_ast::Span, label: &str, looked: String) -> Diagnostic {
    Diagnostic::error(format!("C header not found: `{}`", header))
        .with_code("E0214")
        .with_primary(span, label)
        .with_note(looked)
        .with_help("check the header's path, or install the library's development package")
}

/// Find a header as C does: beside the importing file, as written, then along
/// the target compiler's search list (struct.c-interop/CI1, XC2).
fn locate(header: &str, file_id: u16, cx: &Context) -> Result<PathBuf, String> {
    if let Some(dir) = cx.source_dirs.get(&file_id) {
        let p = dir.join(header);
        if p.is_file() {
            return Ok(p);
        }
    }
    if Path::new(header).is_file() {
        return Ok(PathBuf::from(header));
    }
    let search = rask_c_parse::toolchain::HeaderSearch::for_target(cx.arch, cx.os);
    for base in &search.dirs {
        let p = base.join(header);
        if p.is_file() {
            return Ok(p);
        }
    }
    let mut looked: Vec<String> = Vec::new();
    if let Some(dir) = cx.source_dirs.get(&file_id) {
        // A file named without a directory has an empty parent: the current one.
        looked.push(if dir.as_os_str().is_empty() { ".".to_string() } else { dir.display().to_string() });
    }
    looked.extend(search.dirs.iter().map(|d| d.display().to_string()));
    let mut msg = format!("looked in: {}", looked.join(", "));
    if let Some(why) = &search.no_system_headers {
        msg.push_str(&format!("\n{}", why));
    }
    Err(msg)
}

/// The header through the target's C preprocessor, translated.
///
/// The preprocessor follows `#include`s and settles `#if`s the way the C
/// compiler will, and `-dD` keeps the `#define`s. Without a compiler for the
/// target the header is parsed as written: its own declarations still
/// translate, and what it includes doesn't.
pub fn translate(
    header: &str,
    path: &Path,
    hiding: &[String],
    cx: &Context,
) -> Result<rask_c_parse::translate::Translation, String> {
    let (parsed, preprocessed) = parse(path, cx)?;
    let own_dir = canonical(&header_dir(path));
    // A header straight in a system include directory (`/usr/include/zlib.h`)
    // shares it with libc's; only the header itself is the library's there,
    // and what it uses from the others comes along as needed.
    let search = rask_c_parse::toolchain::HeaderSearch::for_target(cx.arch, cx.os);
    let in_system_root = search.dirs.iter().any(|d| canonical(d) == own_dir);
    let own_file = canonical(path);
    let mut cache: HashMap<String, bool> = HashMap::new();
    let cache = std::cell::RefCell::new(&mut cache);
    let own = |file: &str| -> bool {
        if !preprocessed || file.is_empty() {
            return true;
        }
        *cache
            .borrow_mut()
            .entry(file.to_string())
            .or_insert_with(|| {
                let f = canonical(Path::new(file));
                if in_system_root { f == own_file } else { f.starts_with(&own_dir) }
            })
    };
    Ok(rask_c_parse::translate::translate(
        &parsed,
        &rask_c_parse::translate::Options { header, hiding, own: &own },
    ))
}

/// A hash of every C header `decls` imports, as the program will see it.
///
/// The build cache keys on this, so editing a header, or anything it
/// includes, rebuilds (#1705). It hashes what the preprocessor produces, which
/// is every included file's text after `#if`s are settled: the input the
/// translation reads. A header that can't be found or preprocessed hashes its
/// error, and the build that follows reports it.
pub fn header_fingerprint(decls: &[Decl], cx: &Context) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for d in decls {
        let DeclKind::CImport(import) = &d.kind else { continue };
        for header in &import.headers {
            header.hash(&mut hasher);
            let text = locate(header, d.span.file_id, cx).and_then(|p| {
                let p = canonical(&p);
                match preprocess(&p, &header_dir(&p), cx) {
                    Some(r) => r,
                    None => std::fs::read_to_string(&p).map_err(|e| e.to_string()),
                }
            });
            match text {
                Ok(t) => t.hash(&mut hasher),
                Err(e) => e.hash(&mut hasher),
            }
        }
    }
    hasher.finish()
}

fn header_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The header parsed, and whether through the preprocessor.
fn parse(path: &Path, cx: &Context) -> Result<(rask_c_parse::CParseResult, bool), String> {
    let dir = header_dir(path);
    let (source, preprocessed) = match preprocess(path, &dir, cx) {
        Some(Ok(text)) => (text, true),
        Some(Err(msg)) => return Err(msg),
        None => (std::fs::read_to_string(path).map_err(|e| e.to_string())?, false),
    };
    let parsed = rask_c_parse::parse_c_header(&source).map_err(|e| e.to_string())?;
    Ok((parsed, preprocessed))
}

/// C source for the wrappers every `@inline_from` extern in `decls` links to
/// (struct.c-interop/IN2), or `None` when there are none.
///
/// A header is found as written, else beside the program's files, else along
/// the target compiler's search list, the way `import c` finds one.
pub fn inline_wrappers(decls: &[Decl], cx: &Context) -> Result<Option<String>, Vec<String>> {
    let mut by_header: Vec<(String, Vec<String>)> = Vec::new();
    for d in decls {
        let DeclKind::Extern(e) = &d.kind else { continue };
        let Some(header) = inline_header(e) else { continue };
        // By C name, once: two packages' externs can link the same one.
        let c = e.c_symbol();
        match by_header.iter_mut().find(|(h, _)| *h == header) {
            Some((_, names)) if names.contains(&c) => {}
            Some((_, names)) => names.push(c),
            None => by_header.push((header, vec![c])),
        }
    }
    if by_header.is_empty() {
        return Ok(None);
    }
    let mut out = String::new();
    let mut errors = Vec::new();
    for (header, names) in by_header {
        let path = match find_header(&header, cx) {
            Ok(p) => p,
            Err(msg) => {
                errors.push(format!("`@inline_from(\"{}\")`: header not found ({})", header, msg));
                continue;
            }
        };
        let (parsed, _) = match parse(&path, cx) {
            Ok(p) => p,
            Err(msg) => {
                errors.push(format!("`@inline_from(\"{}\")`: {}", header, msg));
                continue;
            }
        };
        let (src, missing) = rask_c_parse::shim::wrapper_source(&path.display().to_string(), &parsed.decls, &names);
        for m in missing {
            errors.push(format!("`{}` is marked `@inline_from(\"{}\")`, and that header has no inline function `{}`", m, header, m));
        }
        out.push_str(&src);
        out.push('\n');
    }
    if errors.is_empty() { Ok(Some(out)) } else { Err(errors) }
}

/// The header an extern's `@inline_from("…")` names.
/// A header a generated declaration names (`@inline_from`, `@c_macro`'s
/// `header:`), found as written, beside the program's files, or along the
/// target compiler's search list, the way `import c` finds one.
pub fn find_header(header: &str, cx: &Context) -> Result<PathBuf, String> {
    let path = if Path::new(header).is_file() {
        PathBuf::from(header)
    } else {
        let found = cx.source_dirs.values().map(|d| d.join(header)).find(|p| p.is_file());
        match found {
            Some(p) => p,
            None => locate(header, u16::MAX, cx)?,
        }
    };
    Ok(canonical(&path))
}

pub fn inline_header(e: &rask_ast::decl::ExternDecl) -> Option<String> {
    e.attrs.iter().find(|a| a.is("inline_from"))?.positional()?.string()
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Every file `path` includes, directly or not, as the target's C
/// preprocessor follows them. `None` when there's no C compiler to ask, or it
/// can't follow them.
pub fn included_files(path: &Path, cx: &Context) -> Option<HashSet<PathBuf>> {
    let cc = rask_c_parse::toolchain::c_compiler(cx.arch, cx.os).ok()?;
    let output = std::process::Command::new(&cc.program)
        .args(&cc.args)
        .args(["-M", "-x", "c"])
        .arg(format!("-I{}", header_dir(path).display()))
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // `x.o: a.h b.h \` and so on: make's rule, a space in a name escaped.
    let text = String::from_utf8_lossy(&output.stdout).replace("\\\n", " ");
    let (_, deps) = text.split_once(": ")?;
    let mut files = HashSet::new();
    let mut current = String::new();
    let mut chars = deps.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&' ') => current.push(chars.next().unwrap()),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    files.insert(canonical(Path::new(&std::mem::take(&mut current))));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        files.insert(canonical(Path::new(&current)));
    }
    files.remove(&canonical(path));
    Some(files)
}

/// `None` when there's no C compiler to ask.
fn preprocess(path: &Path, dir: &Path, cx: &Context) -> Option<Result<String, String>> {
    let cc = rask_c_parse::toolchain::c_compiler(cx.arch, cx.os).ok()?;
    let output = std::process::Command::new(&cc.program)
        .args(&cc.args)
        .args(["-E", "-dD", "-x", "c"])
        .arg(format!("-I{}", dir.display()))
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let first: Vec<&str> = err.lines().take(6).collect();
        return Some(Err(format!("the C preprocessor ({}) failed:\n{}", cc.program, first.join("\n"))));
    }
    Some(Ok(String::from_utf8_lossy(&output.stdout).into_owned()))
}
