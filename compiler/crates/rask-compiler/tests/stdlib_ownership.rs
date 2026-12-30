// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The stdlib follows the ownership rules it is compiled under.
//!
//! A compile drops ownership findings that land in the stdlib, so nothing on
//! an ordinary compile checks the stdlib's own bodies. The first run of the
//! checker over them found eleven violations: borrowed parameters given away,
//! a loop's lent elements kept, a `Vec` element copied out by value. This is
//! the MIR verdict over every stdlib body, run where the stdlib is written.

use rask_compiler::{builtin_modules, check_source, ownership_diagnostics, CfgConfig, CompilerConfig};
use rask_diagnostics::Severity;

#[test]
fn stdlib_bodies_pass_the_ownership_checker() {
    let config = CompilerConfig::new(CfgConfig::from_host(&rask_ast::Profile::debug(), vec![]));
    let out = check_source("probe.rk", "func main() {}\n", &config);
    let checked = out.result.expect("an empty program checks");
    let modules = builtin_modules(&checked.decls);
    let found = ownership_diagnostics(&checked.decls, &checked.typed, modules, &[]);

    let sources: Vec<(&str, &str, u16)> = rask_stdlib::stubs::stub_sources().collect();
    let place = |span: rask_ast::Span| {
        sources
            .iter()
            .find(|(_, _, id)| *id == span.file_id)
            .map(|(name, src, _)| {
                let line = src[..span.start.min(src.len())].matches('\n').count() + 1;
                format!("stdlib/{}:{} `{}`", name, line, &src[span.start.min(src.len())..span.end.min(src.len())])
            })
            .unwrap_or_else(|| format!("file {} @{}", span.file_id, span.start))
    };
    let found: Vec<String> = found
        .iter()
        .filter(|d| matches!(d.severity, Severity::Error))
        .map(|d| {
            let at = d.labels.first().map_or_else(|| "?".to_string(), |l| place(l.span));
            format!("{at}: {}", d.message)
        })
        .collect();
    assert!(
        found.is_empty(),
        "the stdlib breaks the ownership rules in {} place(s):\n  {}",
        found.len(),
        found.join("\n  ")
    );
}
