// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Rule registry and dispatch.

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::Span;

use rask_ast::allow_names::LintRule;

use crate::types::{Finding, LintDiagnostic, LintOpts};
use crate::{naming, idiom, style, util};

/// The check behind each rule. Exhaustive, so a rule declared in
/// `rask_ast::allow_names` without a check here doesn't compile.
fn check_of(rule: LintRule) -> fn(&[Decl], &str) -> Vec<Finding> {
    match rule {
        LintRule::NamingFrom => naming::check_from,
        LintRule::NamingInto => naming::check_into,
        LintRule::NamingAs => naming::check_as,
        LintRule::NamingTo => naming::check_to,
        LintRule::NamingIs => naming::check_is,
        LintRule::NamingWith => naming::check_with,
        LintRule::NamingTry => naming::check_try,
        LintRule::NamingOrSuffix => naming::check_or_suffix,
        LintRule::IdiomUnwrapProduction => idiom::check_unwrap_production,
        LintRule::IdiomMissingEnsure => idiom::check_missing_ensure,
        LintRule::IdiomLargeUnsafeBlock => idiom::check_large_unsafe_blocks,
        LintRule::IdiomDuckInterface => idiom::check_duck_interface,
        LintRule::IdiomEqualityAbsentCheck => idiom::check_equality_absent_check,
        LintRule::IdiomMatchOnOptional => idiom::check_match_on_optional,
        LintRule::IdiomModForIndex => idiom::check_mod_for_index,
        LintRule::StyleSnakeCaseFunc => style::check_snake_case_func,
        LintRule::StylePascalCaseType => style::check_pascal_case_type,
        LintRule::StylePublicReturnType => style::check_public_return_type,
    }
}

/// Run selected rules against declarations.
pub fn run_rules(decls: &[Decl], source: &str, opts: &LintOpts) -> Vec<LintDiagnostic> {
    let mut results = Vec::new();

    for &rule in LintRule::ALL {
        if !should_run(rule.id(), opts) {
            continue;
        }
        results.extend(check_of(rule)(decls, source).into_iter().map(|f| LintDiagnostic {
            rule: rule.id().to_string(),
            severity: f.severity,
            message: f.message,
            location: f.location,
            fix: f.fix,
        }));
    }

    let scopes = allow_scopes(decls, source);
    results.retain(|d| !suppressed(d, &scopes));
    results
}

/// A declaration that carries `@allow(...)`, and the lines it covers.
struct AllowScope {
    first_line: usize,
    last_line: usize,
    allowed: Vec<String>,
}

/// `@allow` used to be honoured by each rule that remembered to ask, so eleven
/// of the twenty did and the rest ignored it in silence. One filter over the
/// results means a name that's accepted is a name that works.
fn allow_scopes(decls: &[Decl], source: &str) -> Vec<AllowScope> {
    let mut scopes = Vec::new();
    let mut add = |span: Span, attrs: &[rask_ast::attr::Attr]| {
        let allowed: Vec<String> = attrs
            .iter()
            .filter_map(|a| rask_ast::allow_names::allowed_name(a).map(str::to_string))
            .collect();
        if allowed.is_empty() {
            return;
        }
        scopes.push(AllowScope {
            first_line: util::line_col(source, span.start).0,
            last_line: util::line_col(source, span.end).0,
            allowed,
        });
    };
    for decl in decls {
        match &decl.kind {
            // The declaration's span, not the function's: it starts at the
            // first `@`, and a rule that underlines the attribute line itself
            // would otherwise fall outside its own scope.
            DeclKind::Fn(f) => add(decl.span, &f.attrs),
            DeclKind::Struct(s) => {
                add(decl.span, &s.attrs);
                for m in &s.methods {
                    add(m.span, &m.attrs);
                }
            }
            DeclKind::Enum(e) => {
                add(decl.span, &e.attrs);
                for m in &e.methods {
                    add(m.span, &m.attrs);
                }
            }
            DeclKind::Impl(i) => {
                for m in &i.methods {
                    add(m.span, &m.attrs);
                }
            }
            DeclKind::Interface(t) => add(decl.span, &t.attrs),
            DeclKind::Test(t) => add(decl.span, &t.attrs),
            DeclKind::Benchmark(b) => add(decl.span, &b.attrs),
            _ => {}
        }
    }
    scopes
}

fn suppressed(diag: &LintDiagnostic, scopes: &[AllowScope]) -> bool {
    scopes.iter().any(|s| {
        diag.location.line >= s.first_line
            && diag.location.line <= s.last_line
            && s.allowed.iter().any(|a| a == &diag.rule)
    })
}

/// Check if a rule should run based on include/exclude filters.
fn should_run(rule_id: &str, opts: &LintOpts) -> bool {
    // Exclude takes priority
    for pattern in &opts.excludes {
        if matches_rule(rule_id, pattern) {
            return false;
        }
    }

    // If no include filters, run all
    if opts.rules.is_empty() {
        return true;
    }

    // Must match at least one include filter
    for pattern in &opts.rules {
        if matches_rule(rule_id, pattern) {
            return true;
        }
    }

    false
}

/// Match a rule ID against a glob pattern.
/// Supports: exact match, "category/*" for all rules in a category.
fn matches_rule(rule_id: &str, pattern: &str) -> bool {
    if pattern == rule_id {
        return true;
    }

    // "naming/*" matches "naming/from", "naming/to", etc.
    if let Some(prefix) = pattern.strip_suffix("/*") {
        if let Some(rule_prefix) = rule_id.split('/').next() {
            return rule_prefix == prefix;
        }
    }

    false
}
