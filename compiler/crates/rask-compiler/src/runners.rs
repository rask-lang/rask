// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The declaration rewrites behind `emit::Entry::Tests` and `Entry::Benches`.
//!
//! Each `test`/`benchmark` block becomes a plain function marked as a runner
//! entry, which monomorphization takes as a root (`Roots::Runner`). Codegen
//! builds the runner that calls them; it is the program's entry point, and
//! the program's own `main` is an ordinary function. Both run between the
//! check and monomorphization, through `compile_file_with`'s hook.

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::stmt::Stmt;

/// Turn `test` blocks into `test#N` functions, named so no program
/// function can be spelled the same. Returns `(display name,
/// function name)` for each test that matches `filter`.
pub fn extract_tests(decls: &mut Vec<Decl>, filter: Option<&str>) -> Vec<(String, String)> {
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
    decls.extend(test_fns);
    tests
}

/// The program with every `test` and `benchmark` block added as a function
/// the runner would call, and `main` kept: what any entry reaches, for an
/// analysis that isn't building one runner.
pub fn with_every_entry(decls: &[Decl]) -> Vec<Decl> {
    let mut out = decls.to_vec();
    extract_tests(&mut out, None);
    extract_benchmarks(&mut out, None);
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
pub fn extract_benchmarks(decls: &mut Vec<Decl>, filter: Option<&str>) -> Vec<(String, String)> {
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
    decls.extend(bench_fns);
    benchmarks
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
            decl_start: span.start, header: None,
        }),
        span,
    }
}

/// An `expect_text` call in a runtime test (std.testing/T21–T25), as the
/// runner needs it to report and rewrite the call.
#[derive(Debug, Clone)]
pub struct ExpectTextSite {
    /// The site the call reports (`rask_mir::expect_text_site`).
    pub id: i64,
    /// The test's display name.
    pub test: String,
    /// The call, `expect_text(` through `)`.
    pub call: rask_ast::Span,
    /// The first argument, the text checked. An unwritten call's literal goes
    /// right after it.
    pub actual: rask_ast::Span,
    /// The written literal: its source span, quotes included, and the text
    /// it holds. `None` when unwritten.
    pub expected: Option<(rask_ast::Span, String)>,
}

/// Every `expect_text` call in the runtime tests `filter` selects. Read
/// before `extract_tests` turns the blocks into functions. A program's own
/// function named `expect_text` shadows the builtin.
pub fn expect_text_sites(
    decls: &[Decl],
    typed: &rask_check::TypedProgram,
    filter: Option<&str>,
) -> Vec<ExpectTextSite> {
    use rask_ast::expr::ExprKind;
    let mut sites = Vec::new();
    for decl in decls {
        let DeclKind::Test(t) = &decl.kind else { continue };
        if t.is_comptime || filter.is_some_and(|pat| !t.name.contains(pat)) {
            continue;
        }
        rask_ast::visit::walk_body(&t.body, &mut |e| {
            let ExprKind::Call { func, args } = &e.kind else { return };
            let ExprKind::Ident(name) = &func.kind else { return };
            if name != "expect_text" {
                return;
            }
            let builtin = typed.resolutions.get(&func.id).is_none_or(|sym| {
                matches!(
                    typed.symbols.get(*sym).map(|s| &s.kind),
                    Some(rask_resolve::SymbolKind::BuiltinFunction {
                        builtin: rask_resolve::BuiltinFunctionKind::ExpectText,
                        ..
                    })
                )
            });
            if !builtin {
                return;
            }
            let Some(actual) = args.first() else { return };
            sites.push(ExpectTextSite {
                id: rask_mir::expect_text_site(e.span),
                test: t.name.clone(),
                call: e.span,
                actual: actual.expr.span,
                // The checker refuses anything but a plain literal (T24).
                expected: args.get(1).and_then(|a| match &a.expr.kind {
                    ExprKind::String(text) => Some((a.expr.span, text.clone())),
                    _ => None,
                }),
            });
        });
    }
    sites
}
