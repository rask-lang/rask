// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Capability inference from import graph — PM1-PM8.
//!
//! Scans a package's AST for imports, extern declarations,
//! and unsafe blocks to infer required capabilities.
//!
//! Capabilities:
//!   net   — io.net, http.*
//!   read  — io.fs (read operations)
//!   write — io.fs (write operations)
//!   exec  — os.exec, os.process
//!   ffi   — unsafe blocks, extern declarations

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::Span;
use std::collections::BTreeMap;

use crate::{PackageId, PackageRegistry};

/// Known import prefixes and their required capabilities.
const CAPABILITY_MAP: &[(&str, &str)] = &[
    ("io.net", "net"),
    ("http", "net"),
    ("io.fs", "read"),
    ("os.exec", "exec"),
    ("os.process", "exec"),
];

/// Infer capabilities from a list of declarations (one package's AST).
pub fn infer_capabilities(decls: &[Decl]) -> Vec<String> {
    capability_uses(decls).into_keys().collect()
}

/// What each dependency uses, its sub-packages included, keyed by the
/// dependency's name as the manifest and the lock know it. `roots` are the
/// project's own packages, left out.
pub fn by_dependency(registry: &PackageRegistry, roots: &[PackageId]) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pkg in registry.packages().iter().filter(|p| !roots.contains(&p.id)) {
        let Some(dep) = registry.dependency(pkg.id) else { continue };
        let decls: Vec<Decl> = pkg.all_decls().cloned().collect();
        let caps = out.entry(dep.to_string()).or_default();
        caps.extend(infer_capabilities(&decls));
        caps.sort();
        caps.dedup();
    }
    out
}

/// Each capability the declarations use, against the first declaration
/// that uses it.
pub fn capability_uses(decls: &[Decl]) -> BTreeMap<String, Span> {
    let mut caps = BTreeMap::new();

    for decl in decls {
        let mut use_cap = |cap: &str| {
            caps.entry(cap.to_string()).or_insert(decl.span);
        };
        match &decl.kind {
            DeclKind::Import(import) => {
                let path = import.path.join(".");
                for &(prefix, cap) in CAPABILITY_MAP {
                    if path.starts_with(prefix) {
                        use_cap(cap);
                    }
                }
                if path.starts_with("io.fs") {
                    use_cap("write");
                }
            }
            DeclKind::Extern(_) => use_cap("ffi"),
            DeclKind::Fn(f) => {
                if f.is_unsafe || has_unsafe_in_stmts(&f.body) {
                    use_cap("ffi");
                }
            }
            DeclKind::Impl(impl_decl) => {
                if impl_decl.methods.iter().any(|m| m.is_unsafe || has_unsafe_in_stmts(&m.body)) {
                    use_cap("ffi");
                }
            }
            _ => {}
        }
    }

    caps
}

/// A capability an external dependency uses that the root's entry for it
/// doesn't allow (PM3).
pub struct Unallowed {
    pub package: String,
    pub capability: String,
    /// The first declaration in the dependency that uses it.
    pub span: Span,
}

/// What the build's external dependencies use without the `allow` of
/// `project`, the package whose manifest is the project's. It and its
/// sub-packages are never restricted, even where `--claims` opens it up as a
/// dependency. A property of the package graph, so every backend refuses the
/// same build.
pub fn unallowed(registry: &PackageRegistry, project: PackageId) -> Vec<Unallowed> {
    let allows: BTreeMap<&str, &[String]> = registry
        .get(project)
        .and_then(|p| p.manifest.as_ref())
        .map(|m| m.deps.iter().map(|d| (d.name.as_str(), d.allow.as_slice())).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for pkg in registry.packages() {
        if pkg.id == project || registry.dependency_root(pkg.id) == Some(project) {
            continue;
        }
        let Some(dep) = registry.dependency(pkg.id) else { continue };
        let allowed = allows.get(dep).copied().unwrap_or_default();
        let decls: Vec<Decl> = pkg.all_decls().cloned().collect();
        for (capability, span) in capability_uses(&decls) {
            if !allowed.contains(&capability) {
                out.push(Unallowed { package: dep.to_string(), capability, span });
            }
        }
    }
    out
}

/// Check if any statement contains an unsafe block.
fn has_unsafe_in_stmts(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|stmt| has_unsafe_in_stmt(stmt))
}

fn has_unsafe_in_stmt(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Expr(expr) | StmtKind::ComptimeIf(expr) => has_unsafe_in_expr(expr),
        StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
            has_unsafe_in_expr(init)
        }
        StmtKind::Assign { target, value, .. } => {
            has_unsafe_in_expr(target) || has_unsafe_in_expr(value)
        }
        StmtKind::Return(Some(expr)) => has_unsafe_in_expr(expr),
        StmtKind::While { cond, body, .. } => {
            has_unsafe_in_expr(cond) || has_unsafe_in_stmts(body)
        }
        StmtKind::For { iter, body, .. } => {
            has_unsafe_in_expr(iter) || has_unsafe_in_stmts(body)
        }
        StmtKind::Loop { body, .. } => has_unsafe_in_stmts(body),
        StmtKind::Ensure { body, .. } => has_unsafe_in_stmts(body),
        StmtKind::Comptime(stmts) => has_unsafe_in_stmts(stmts),
        _ => false,
    }
}

fn has_unsafe_in_expr(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Unsafe { .. } => true,
        ExprKind::Block(stmts) => has_unsafe_in_stmts(stmts),
        ExprKind::Call { func, args } => {
            has_unsafe_in_expr(func) || args.iter().any(|a| has_unsafe_in_expr(&a.expr))
        }
        ExprKind::MethodCall { object, args, .. } => {
            has_unsafe_in_expr(object) || args.iter().any(|a| has_unsafe_in_expr(&a.expr))
        }
        ExprKind::Binary { left, right, .. } => {
            has_unsafe_in_expr(left) || has_unsafe_in_expr(right)
        }
        ExprKind::Unary { operand, .. } => has_unsafe_in_expr(operand),
        ExprKind::If { cond, then_branch, else_branch, .. } => {
            has_unsafe_in_expr(cond)
                || has_unsafe_in_expr(then_branch)
                || else_branch.as_ref().map_or(false, |e| has_unsafe_in_expr(e))
        }
        ExprKind::Match { scrutinee, arms } => {
            has_unsafe_in_expr(scrutinee)
                || arms.iter().any(|arm| {
                    arm.guard.as_ref().map_or(false, |g| has_unsafe_in_expr(g))
                        || has_unsafe_in_expr(&arm.body)
                })
        }
        ExprKind::Field { object, .. } => has_unsafe_in_expr(object),
        ExprKind::Index { object, index } => {
            has_unsafe_in_expr(object) || has_unsafe_in_expr(index)
        }
        ExprKind::Closure { body, .. } | ExprKind::Spawn { body, .. } => has_unsafe_in_expr(body),
        ExprKind::Tuple(exprs) | ExprKind::Array(exprs) => {
            exprs.iter().any(|e| has_unsafe_in_expr(e))
        }
        ExprKind::StructLit { fields, .. } => {
            fields.iter().any(|f| has_unsafe_in_expr(&f.value))
        }
        _ => false,
    }
}

/// Check that a package's inferred capabilities are covered by allowed caps.
pub fn check_capabilities(
    inferred: &[String],
    allowed: &[String],
) -> Vec<String> {
    inferred.iter()
        .filter(|cap| !allowed.contains(cap))
        .cloned()
        .collect()
}

/// Human-readable description of a capability for error messages.
pub fn capability_description(cap: &str) -> &'static str {
    match cap {
        "net" => "network access (io.net, http)",
        "read" => "file system read (io.fs)",
        "write" => "file system write (io.fs)",
        "exec" => "process execution (os.exec)",
        "ffi" => "foreign function interface (unsafe/extern)",
        _ => "unknown capability",
    }
}

/// Severity tier for a capability — determines prompt behavior.
pub fn capability_tier(cap: &str) -> u8 {
    match cap {
        "ffi" => 3,
        "write" | "exec" => 2,
        "net" | "read" => 2,
        _ => 1,
    }
}
