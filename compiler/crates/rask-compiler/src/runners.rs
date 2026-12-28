// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The declaration rewrites behind `emit::Entry::Tests` and `Entry::Benches`.
//!
//! Each `test`/`benchmark` block becomes a plain function, and a synthetic
//! `main` calls every one so monomorphization keeps them. Codegen's runner
//! replaces that `main` as the entry point. Both run between the check and
//! monomorphization, through `compile_file_with`'s hook.

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::stmt::Stmt;
use rask_ast::{NodeId, Span};

/// Turn `test` blocks into `test#N` functions, named so no program
/// function can be spelled the same. Returns `(display name,
/// function name)` for each test that matches `filter`.
pub fn extract_tests(decls: &mut Vec<Decl>, entry: Option<NodeId>, filter: Option<&str>) -> Vec<(String, String)> {
    let mut tests = Vec::new();
    let mut test_fns = Vec::new();

    for decl in decls.iter() {
        match &decl.kind {
            DeclKind::Test(t) => {
                // A `comptime test` already ran, during the pipeline's comptime
                // pass (std.testing/T11). Emitting it again would run it twice
                // and report the second run as the result.
                if t.is_comptime || filter.is_some_and(|pat| !t.name.contains(pat)) {
                    continue;
                }
                let fn_name = format!("test#{}", tests.len());
                tests.push((t.name.clone(), fn_name.clone()));
                // Marked so MIR can tell a test body from any other function
                // that happens to return nothing. `try` inside one has no
                // caller and ends the test (#932); inside an ordinary void
                // function it's a compile error, and the two must not be
                // told apart by the return type they share.
                test_fns.push(test_body_fn(decl.id, decl.span, fn_name, t.body.clone()));
            }
            // @test functions — include as tests, keep the original function too
            DeclKind::Fn(f) if f.attrs.iter().any(|a| a.is("test")) && f.params.is_empty() => {
                if filter.is_some_and(|pat| !f.name.contains(pat)) {
                    continue;
                }
                tests.push((f.name.clone(), f.name.clone()));
            }
            _ => {}
        }
    }

    decls.retain(|d| !matches!(&d.kind, DeclKind::Test(_)));
    // An `@test` function runs as it is, and is an entry like a block's.
    for decl in decls.iter_mut() {
        if let DeclKind::Fn(f) = &mut decl.kind {
            if f.attrs.iter().any(|a| a.is("test")) && tests.iter().any(|(_, name)| *name == f.name) {
                f.attrs.push(entry_marker());
            }
        }
    }
    install_runner(decls, entry, test_fns, &tests);
    tests
}

/// The program with every `test` and `benchmark` block added as a function
/// the runner would call, and `main` kept: what any entry reaches, for an
/// analysis that isn't building one runner.
pub fn with_every_entry(decls: &[Decl], entry: Option<NodeId>) -> Vec<Decl> {
    let mut runner = decls.to_vec();
    extract_tests(&mut runner, entry, None);
    extract_benchmarks(&mut runner, entry, None);
    let entries: Vec<Decl> = runner
        .into_iter()
        .filter(|d| matches!(&d.kind, DeclKind::Fn(f) if f.attrs.iter().any(|a| a.is(rask_mono::RUNNER_ENTRY))))
        .collect();
    // An `@test` function is in both, under its own id.
    let mut out: Vec<Decl> = decls.iter().filter(|d| !entries.iter().any(|e| e.id == d.id)).cloned().collect();
    out.extend(entries);
    out
}

/// Mark the functions in `names` as ones the runner calls, for a runner
/// written as source (the claims runner) rather than made from `test` blocks.
pub fn mark_entries(decls: &mut [Decl], names: &std::collections::HashSet<String>) {
    for d in decls {
        if let DeclKind::Fn(f) = &mut d.kind {
            if names.contains(&f.name) && !f.attrs.iter().any(|a| a.is(rask_mono::RUNNER_ENTRY)) {
                f.attrs.push(entry_marker());
            }
        }
    }
}

/// Marks a function the runner calls. Monomorphization takes each as a root
/// (`rask_mono::RUNNER_ENTRY`); nothing in the program calls them.
pub(crate) fn entry_marker() -> rask_ast::attr::Attr {
    rask_ast::attr::Attr::synthetic(rask_mono::RUNNER_ENTRY, None)
}

/// Turn `benchmark` blocks into `bench#N` functions, named as tests are. Returns `(display
/// name, function name)` for each benchmark that matches `filter`.
pub fn extract_benchmarks(decls: &mut Vec<Decl>, entry: Option<NodeId>, filter: Option<&str>) -> Vec<(String, String)> {
    let mut benchmarks = Vec::new();
    let mut bench_fns = Vec::new();

    for decl in decls.iter() {
        if let DeclKind::Benchmark(b) = &decl.kind {
            if filter.is_some_and(|pat| !b.name.contains(pat)) {
                continue;
            }
            let fn_name = format!("bench#{}", benchmarks.len());
            benchmarks.push((b.name.clone(), fn_name.clone()));
            bench_fns.push(body_fn(decl.id, decl.span, fn_name, b.body.clone(), vec![entry_marker()]));
        }
    }

    decls.retain(|d| !matches!(&d.kind, DeclKind::Benchmark(_)));
    install_runner(decls, entry, bench_fns, &benchmarks);
    benchmarks
}

/// Swap the program's `main` for one that calls every runner entry.
///
/// Only when there are entries. With none (or none matching the filter)
/// nothing replaces `main`, and dropping it would leave the program with no
/// entry point (#330). A file with neither, like one whose only tests are
/// comptime ones, gets an empty `main` so monomorphization has a root; the
/// runner sees nothing to run and never builds a binary from it. `entry` is
/// the resolver's pick: a dependency's own `main` is an ordinary function
/// and stays.
fn install_runner(decls: &mut Vec<Decl>, entry: Option<NodeId>, body_fns: Vec<Decl>, entries: &[(String, String)]) {
    let is_main = |d: &Decl| matches!(&d.kind, DeclKind::Fn(f) if Some(f.id) == entry);
    let has_main = decls.iter().any(is_main);
    if !entries.is_empty() {
        decls.retain(|d| !is_main(d));
    }
    decls.extend(body_fns);
    if !entries.is_empty() || !has_main {
        decls.push(empty_main());
    }
}

/// A test block's body as a function the runner calls.
///
/// Marked so MIR can tell a test body from any other function that happens to
/// return nothing. `try` inside one has no caller and ends the test (#932);
/// inside an ordinary void function it's a compile error, and the two must not
/// be told apart by the return type they share.
pub(crate) fn test_body_fn(id: rask_ast::NodeId, span: rask_ast::Span, name: String, body: Vec<Stmt>) -> Decl {
    let marker = rask_ast::attr::Attr::synthetic("test_body", None);
    body_fn(id, span, name, body, vec![marker, entry_marker()])
}

pub(crate) fn body_fn(
    id: rask_ast::NodeId,
    span: rask_ast::Span,
    name: String,
    body: Vec<Stmt>,
    attrs: Vec<rask_ast::attr::Attr>,
) -> Decl {
    Decl {
        id,
        kind: DeclKind::Fn(FnDecl {
            id,
            name,
            type_params: vec![],
            params: vec![],
            ret_ty: None,
            body,
            is_pub: false,
            is_private: false,
            is_comptime: false,
            is_unsafe: false,
            abi: None,
            attrs,
            doc: None,
            span,
            decl_start: span.start,
        }),
        span,
    }
}

/// An empty `main`: codegen generates the runner's real entry point, and
/// monomorphization reaches each entry as a root of its own.
fn empty_main() -> Decl {
    let span = Span::new(0, 0);
    let body = Vec::new();
    Decl {
        id: NodeId(0),
        kind: DeclKind::Fn(FnDecl {
            id: rask_ast::NodeId::DUMMY,
            name: "main".to_string(),
            type_params: vec![],
            params: vec![],
            ret_ty: None,
            body,
            is_pub: false,
            is_private: false,
            is_comptime: false,
            is_unsafe: false,
            abi: None,
            attrs: vec![],
            doc: None,
            span,
            decl_start: span.start,
        }),
        span,
    }
}
