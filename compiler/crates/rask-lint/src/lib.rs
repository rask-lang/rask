// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask lint` — convention enforcement.

pub mod idiom;
pub mod naming;
pub mod rules;
pub mod style;
pub mod types;
mod util;

pub use rules::{rule_enabled, SEMANTIC_RULES};
pub use types::{LintDiagnostic, LintOpts, LintReport, Severity};

/// Parse source and run lint rules.
pub fn lint(source: &str, file: &str, opts: LintOpts) -> LintReport {
    lint_with(source, file, opts, Vec::new())
}

/// `lint`, plus the findings of rules that need the checked program
/// (`SEMANTIC_RULES`), which the caller worked out. They go through the
/// same `--rule`/`--exclude` filter and `@allow` as the rest.
pub fn lint_with(source: &str, file: &str, opts: LintOpts, semantic: Vec<LintDiagnostic>) -> LintReport {
    let mut lexer = rask_lexer::Lexer::new(source);
    let lex_result = lexer.tokenize();
    let mut parser = rask_parser::Parser::new(lex_result.tokens);
    let parse_result = parser.parse();

    let diagnostics = rules::run_rules(&parse_result.decls, source, &opts, semantic);

    let error_count = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    let warning_count = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .count();

    LintReport {
        version: 1,
        file: file.to_string(),
        success: error_count == 0,
        diagnostics,
        error_count,
        warning_count,
    }
}

/// Whether `@allow(rule)` covers byte `offset` of `source`.
pub fn is_allowed(source: &str, rule: &str, offset: usize) -> bool {
    let mut lexer = rask_lexer::Lexer::new(source);
    let mut parser = rask_parser::Parser::new(lexer.tokenize().tokens);
    rules::is_allowed(&parser.parse().decls, source, rule, offset)
}

/// Serialize a lint report to JSON.
pub fn lint_json(report: &LintReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|e| format!("{{\"error\": \"{}\"}}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lint_default(source: &str) -> LintReport {
        lint(source, "test.rk", LintOpts::default())
    }

    fn has_rule(report: &LintReport, rule: &str) -> bool {
        report.diagnostics.iter().any(|d| d.rule == rule)
    }

    // ─── style/snake-case-func ──────────────────────────────

    #[test]
    fn snake_case_func_catches_camel_case() {
        let report = lint_default("func getData() -> i32 { return 1 }");
        assert!(has_rule(&report, "style/snake-case-func"),
            "should flag camelCase function name");
    }

    #[test]
    fn snake_case_func_allows_snake_case() {
        let report = lint_default("func get_data() -> i32 { return 1 }");
        assert!(!has_rule(&report, "style/snake-case-func"),
            "should not flag snake_case function name");
    }

    #[test]
    fn snake_case_method_catches_camel_case() {
        let report = lint_default(
            "struct Foo {}\nextend Foo {\n    func doThing(self) {}\n}"
        );
        assert!(has_rule(&report, "style/snake-case-func"),
            "should flag camelCase method name");
    }

    // ─── style/pascal-case-type ─────────────────────────────

    #[test]
    fn pascal_case_type_catches_snake_case_struct() {
        let report = lint_default("struct my_type { x: i32 }");
        assert!(has_rule(&report, "style/pascal-case-type"),
            "should flag snake_case struct name");
    }

    #[test]
    fn pascal_case_type_allows_pascal_case() {
        let report = lint_default("struct MyType { x: i32 }");
        assert!(!has_rule(&report, "style/pascal-case-type"),
            "should not flag PascalCase struct name");
    }

    #[test]
    fn pascal_case_type_catches_snake_case_enum() {
        let report = lint_default("enum my_color { Red, Blue }");
        assert!(has_rule(&report, "style/pascal-case-type"),
            "should flag snake_case enum name");
    }

    // ─── naming/as ──────────────────────────────────────────

    #[test]
    fn as_prefix_allows_a_raw_pointer() {
        // The old test asked whether the return type started with `&`. No Rask
        // type string ever does, so every `as_ptr` in the stdlib was reported
        // as possibly allocating (#993). A pointer cast is as cheap as it gets.
        let report = lint_default(
            "struct Buf { }\nextend Buf {\n    func as_ptr(self) -> *u8 { return 0 }\n}"
        );
        assert!(!has_rule(&report, "naming/as"), "a raw pointer is a cheap cast");
    }

    #[test]
    fn as_prefix_allows_an_optional_over_a_primitive() {
        let report = lint_default(
            "struct J { }\nextend J {\n    func as_bool(self) -> bool? { return none }\n}"
        );
        assert!(!has_rule(&report, "naming/as"), "the absence flag costs nothing");
    }

    #[test]
    fn as_prefix_allows_handing_back_a_field() {
        // The type is a container, but nothing is built — the value already
        // holds it. That's what a view is.
        let report = lint_default(
            "struct H { items: Vec<i64> }\nextend H {\n    func as_items(self) -> Vec<i64> { return self.items }\n}"
        );
        assert!(!has_rule(&report, "naming/as"), "returning a field builds nothing");
    }

    #[test]
    fn as_prefix_flags_a_clone() {
        let report = lint_default(
            "struct H { items: Vec<i64> }\nextend H {\n    func as_items(self) -> Vec<i64> { return self.items.clone() }\n}"
        );
        assert!(has_rule(&report, "naming/as"), "a clone allocates — that's `to_`");
    }

    // ─── naming/is prefix ───────────────────────────────────

    #[test]
    fn is_prefix_flags_non_bool_return() {
        let report = lint_default(
            "struct Foo {}\nextend Foo {\n    func is_valid(self) -> i32 { return 1 }\n}"
        );
        assert!(has_rule(&report, "naming/is"),
            "is_* method returning non-bool should be flagged");
    }

    #[test]
    fn is_prefix_allows_bool_return() {
        let report = lint_default(
            "struct Foo {}\nextend Foo {\n    func is_valid(self) -> bool { return true }\n}"
        );
        assert!(!has_rule(&report, "naming/is"),
            "is_* method returning bool should not be flagged");
    }

    // ─── Clean code passes without warnings ─────────────────

    #[test]
    fn clean_code_no_warnings() {
        let source = r#"
struct Player {
    name: string
    score: i32
}

extend Player {
    func new(name: string) -> Player {
        return Player(name: name, score: 0)
    }

    func get_score(self) -> i32 {
        return self.score
    }

    func is_active(self) -> bool {
        return self.score > 0
    }
}

func main() {}
"#;
        let report = lint_default(source);
        assert_eq!(report.warning_count, 0,
            "clean code should have no warnings, got: {:?}",
            report.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    }

    // ─── Report structure ───────────────────────────────────

    #[test]
    fn report_includes_fix_suggestion() {
        let report = lint_default("func getData() -> i32 { return 1 }");
        let diag = report.diagnostics.iter()
            .find(|d| d.rule == "style/snake-case-func")
            .expect("should have snake-case warning");
        assert!(diag.fix.contains("get_data"),
            "fix should suggest snake_case name, got: {}", diag.fix);
    }

    #[test]
    fn lint_json_roundtrips() {
        let report = lint_default("func getData() -> i32 { return 1 }");
        let json = lint_json(&report);
        assert!(json.contains("style/snake-case-func"));
        assert!(json.contains("getData"));
    }

    // ─── `@allow` ───────────────────────────────────────────

    /// The two lists are in different crates and can only be kept together by
    /// something that fails when they part. A rule with no name here can't be
    /// suppressed; a name with no rule suppresses nothing and would be accepted
    /// by the checker anyway — the exact silence #1085 is about.
    #[test]
    fn every_rule_id_is_an_allow_name() {
        let mut registry = crate::rules::rule_ids();
        registry.extend(crate::SEMANTIC_RULES);
        let mut names: Vec<&str> = rask_ast::allow_names::LINT_RULES.to_vec();
        registry.sort_unstable();
        names.sort_unstable();
        assert_eq!(registry, names, "rules.rs and rask_ast::allow_names disagree");
    }

    #[test]
    fn allow_suppresses_any_rule() {
        let report = lint_default("@allow(style/snake-case-func)\nfunc getData() -> i32 { return 1 }");
        assert!(report.diagnostics.is_empty(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn allow_only_suppresses_the_rule_it_names() {
        let report = lint_default("@allow(naming/as)\nfunc getData() -> i32 { return 1 }");
        assert!(
            report.diagnostics.iter().any(|d| d.rule == "style/snake-case-func"),
            "got {:?}",
            report.diagnostics
        );
    }

    // ─── the shared walk ────────────────────────────────────
    //
    // Each of these lints used to carry its own partial walk of the AST, so a
    // node the walk didn't list — a struct literal, an array, a field access —
    // hid whatever was inside it. `match-on-optional` and `equality-absent-check`
    // both missed the case below; `unwrap-production` happened to list struct
    // literals and didn't. They all go through `rask_ast::visit` now, which is
    // exhaustive by construction, so the next AST node can't reopen the gap.

    #[test]
    fn match_on_optional_is_found_inside_a_struct_literal() {
        let report = lint_default(
            "struct W { v: string }\n\
             func f(p: string?) -> W {\n\
                 return W(v: match p { none => \"x\", string as s => s })\n\
             }",
        );
        assert!(has_rule(&report, "idiom/match-on-optional"), "got {:?}", report.diagnostics);
    }

    #[test]
    fn unwrap_is_found_inside_a_struct_literal() {
        let report = lint_default(
            "struct H { n: i64 }\n\
             func f(r: i64 or string) -> H {\n\
                 return H(n: r.unwrap())\n\
             }",
        );
        assert!(has_rule(&report, "idiom/unwrap-production"), "got {:?}", report.diagnostics);
    }

    #[test]
    fn equality_absent_check_is_found_inside_a_struct_literal() {
        let report = lint_default(
            "struct W { flag: bool }\n\
             func f(p: string?) -> W {\n\
                 return W(flag: p == none)\n\
             }",
        );
        assert!(has_rule(&report, "idiom/equality-absent-check"), "got {:?}", report.diagnostics);
    }

    #[test]
    fn unwrap_in_a_test_block_is_the_test_asserting() {
        let report = lint_default("test \"t\" {\n    let x = load().unwrap()\n}");
        assert!(!has_rule(&report, "idiom/unwrap-production"), "got {:?}", report.diagnostics);
    }
}
