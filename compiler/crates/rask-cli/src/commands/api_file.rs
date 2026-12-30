// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask.api`: the project's public API, kept in the repository
//! (tool.describe/AF1–AF7). `rask api --write` writes it, `rask check`
//! compares against it, `rask publish` requires it to be current.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use rask_check::TypeTable;
use rask_compiler::CheckResult;
use rask_describe::api_file::{self, PackageApi, FILE_NAME};
use rask_ast::decl::DeclKind;
use rask_diagnostics::Diagnostic;
use rask_types::{GenericArg, Type, TypeDef, TypeId};

use crate::{output, Format};

/// The derivable interfaces a fact line reports (type.generics/G1,
/// std.encoding/E17). Each can flip on a change to a private field.
const DERIVED: [&str; 7] = ["Equal", "Hashable", "Comparable", "Cloneable", "Debug", "Encode", "Decode"];

/// Where the file goes and what it should say, for a checked package.
/// `None` for loose files: a program nothing imports has no API to keep.
pub fn expected(result: &CheckResult) -> Option<(PathBuf, String)> {
    let root = result.local_packages.first()?;
    let types = &result.typed.types;
    let packages: Vec<PackageApi> = result
        .local_packages
        .iter()
        .map(|pkg| {
            let modules: Vec<_> = pkg
                .file_ids
                .iter()
                .filter_map(|&id| result.source_files.get(id as usize).map(|file| (id, file)))
                .map(|(id, (path, source))| {
                    let mut m = rask_describe::describe(source, &path.to_string_lossy(), rask_describe::DescribeOpts { show_all: false });
                    for c in m.constants.iter_mut().filter(|c| c.type_str.is_none()) {
                        c.type_str = const_type(result, id, c.init_span);
                    }
                    m
                })
                .collect();
            let mut facts = BTreeMap::new();
            for m in &modules {
                let named = m.types.iter().filter(|s| s.extended != Some(true)).map(|s| &s.name);
                let named = named.chain(m.enums.iter().map(|e| &e.name));
                let named = named.chain(m.aliases.iter().filter(|a| !a.transparent).map(|a| &a.name));
                for name in named {
                    let Some(id) = types.package_type(pkg.id, name) else { continue };
                    facts.insert(name.clone(), type_facts(types, id, name));
                }
                for u in &m.unions {
                    if let Some(id) = types.package_type(pkg.id, &u.name) {
                        facts.insert(u.name.clone(), type_facts(types, id, &u.name));
                    }
                }
            }
            PackageApi { path: pkg.path.join("."), modules, facts }
        })
        .collect();
    Some((root.root_dir.join(FILE_NAME), api_file::api_file(&packages)))
}

/// The checked type of an unannotated constant in file `file_id` whose value
/// sits at `init`: `const C = 1 + 1` is `const C: i64`, so a change to
/// `1.5 + 1.0` shows.
fn const_type(result: &CheckResult, file_id: u16, init: (usize, usize)) -> Option<String> {
    let c = result.decls.iter().find_map(|d| match &d.kind {
        DeclKind::Const(c) if c.init.span.file_id == file_id && (c.init.span.start, c.init.span.end) == init => Some(c),
        _ => None,
    })?;
    let ty = result.typed.node_types.get(&c.init.id)?;
    Some(result.typed.types.display_type(ty))
}

/// What the checker concluded about a type that its declaration doesn't say:
/// whether it copies, is linear, is held to its task, and which interfaces
/// it gets by derivation, as opposed to a conformance the source wrote. A
/// generic type is asked about at `i64` for each parameter, and the line
/// names that instance.
fn type_facts(types: &TypeTable, id: TypeId, name: &str) -> Vec<String> {
    let params = match types.get(id) {
        Some(TypeDef::Struct { type_params, comptime_params, .. } | TypeDef::Enum { type_params, comptime_params, .. }) => {
            // A length parameter has no stand-in that says anything general.
            if !comptime_params.is_empty() {
                return Vec::new();
            }
            type_params.len()
        }
        _ => 0,
    };
    let (ty, subject) = if params == 0 {
        (Type::Named(id), name.to_string())
    } else {
        let args = (0..params).map(|_| GenericArg::Type(Box::new(Type::I64))).collect();
        (Type::Generic { base: id, args }, format!("{name}<{}>", vec!["i64"; params].join(", ")))
    };
    let mut facts = Vec::new();
    if types.is_copy(&ty) {
        facts.push(format!("{subject} copies"));
    }
    if types.is_linear_value(&ty) {
        facts.push(format!("{subject} is linear"));
    }
    if types.task_bound(&ty).is_some() {
        facts.push(format!("{subject} is local"));
    }
    let written: Vec<_> = types.written_conformances(id).iter().map(|w| types.written_interface_ident(w)).collect();
    for iface in DERIVED {
        let derived = !written.contains(&types.stdlib_interface_ident(iface));
        if derived && rask_check::implements_interface(types, &ty, iface) {
            facts.push(format!("{subject} derives {iface}"));
        }
    }
    facts
}

/// `rask check`: compare the package with its `rask.api`, when it has one
/// (AF5). Returns whether they agree.
pub fn compare(result: &CheckResult, format: Format) -> bool {
    let Some((file, text)) = expected(result) else { return true };
    let Ok(kept) = fs::read_to_string(&file) else { return true };
    let changes = api_file::diff(&kept, &text);
    if changes.is_empty() {
        return true;
    }
    report_stale(&file, &changes, format);
    false
}

fn report_stale(file: &Path, changes: &[(char, String)], format: Format) {
    let lines: Vec<String> = changes.iter().map(|(sign, line)| format!("{sign} {line}")).collect();
    let d = Diagnostic::error(format!("the public API changed, and {} is out of date", file.display()))
        .with_note(lines.join("\n"))
        .with_fix("run `rask api --write` to accept the change, then commit rask.api with it");
    crate::show_diagnostics(&[d], "", &file.to_string_lossy(), "api", format);
}

/// `rask api --write [dir]` (AF7): check the package and write its file.
pub fn cmd_write(path: &str, format: Format) {
    let p = Path::new(path);
    if !p.is_dir() {
        eprintln!(
            "{}: `rask api --write` takes a package directory; a single file is a program nothing imports, with no API to keep",
            output::error_label()
        );
        process::exit(1);
    }
    let result = crate::run_check_or_exit(path, format);
    let Some((file, text)) = expected(&result) else {
        eprintln!("{}: {} isn't a package", output::error_label(), output::file_path(path));
        process::exit(1);
    };
    let unchanged = fs::read_to_string(&file).is_ok_and(|kept| kept == text);
    if !unchanged {
        if let Err(e) = fs::write(&file, &text) {
            eprintln!("{}: writing {}: {e}", output::error_label(), output::file_path(&file.to_string_lossy()));
            process::exit(1);
        }
    }
    if format == Format::Human {
        let verb = if unchanged { "unchanged" } else { "wrote" };
        println!("{} {verb} {}", output::status_pass(), output::file_path(&file.to_string_lossy()));
    }
}

/// `rask publish` (AF6): a published package has a current `rask.api`, so
/// the next version's API diff has something to start from. Returns the
/// number of errors reported.
pub fn require_current(path: &Path) -> usize {
    let Ok(result) = crate::run_check(&path.to_string_lossy(), Format::Human) else {
        return 1;
    };
    let Some((file, text)) = expected(&result) else { return 0 };
    match fs::read_to_string(&file) {
        Err(_) => {
            eprintln!(
                "{}: no {FILE_NAME} — a published package keeps its public API in one; run `rask api --write` and commit it (AF6)",
                output::error_label()
            );
            1
        }
        Ok(kept) => {
            let changes = api_file::diff(&kept, &text);
            if changes.is_empty() {
                0
            } else {
                report_stale(&file, &changes, Format::Human);
                1
            }
        }
    }
}
