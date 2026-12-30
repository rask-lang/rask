// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Output types for `rask lint`.

use serde::Serialize;

/// Complete lint report for a file.
#[derive(Debug, Serialize)]
pub struct LintReport {
    pub version: u32,
    pub file: String,
    pub success: bool,
    pub diagnostics: Vec<LintDiagnostic>,
    pub error_count: usize,
    pub warning_count: usize,
}

/// A single lint finding.
#[derive(Debug, Serialize)]
pub struct LintDiagnostic {
    pub rule: String,
    pub severity: Severity,
    pub message: String,
    pub location: LintLocation,
    pub fix: String,
}

/// What a check reports. The dispatcher adds the rule it came from, so a check
/// can't name the wrong one.
#[derive(Debug)]
pub struct Finding {
    pub severity: Severity,
    pub message: String,
    pub location: LintLocation,
    pub fix: String,
}

impl LintDiagnostic {
    /// A finding at byte `offset` of `source`.
    pub fn at(rule: rask_ast::allow_names::LintRule, severity: Severity, message: String, fix: String, source: &str, offset: usize) -> Self {
        let (line, column) = crate::util::line_col(source, offset);
        LintDiagnostic {
            rule: rule.id().to_string(),
            severity,
            message,
            location: LintLocation { line, column, source_line: crate::util::get_source_line(source, line) },
            fix,
        }
    }
}

/// Source location.
#[derive(Debug, Serialize)]
pub struct LintLocation {
    pub line: usize,
    pub column: usize,
    pub source_line: String,
}

/// Severity level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

/// Options for lint.
pub struct LintOpts {
    /// Include rules matching these patterns (e.g., "naming/*")
    pub rules: Vec<String>,
    /// Exclude rules matching these patterns
    pub excludes: Vec<String>,
}

impl Default for LintOpts {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            excludes: Vec::new(),
        }
    }
}
