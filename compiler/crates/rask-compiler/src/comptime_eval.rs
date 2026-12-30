// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The compile-time fold — the single source of truth for comptime values.
//!
//! Every `comptime` block, every call to a `comptime func`, and every
//! `const … = comptime …` is computed here, while compiling, and recorded
//! under its node (ctrl.comptime/CT2, CT56). Lowering reads the value and
//! never sees the code. Something the evaluator can't compute, or a value
//! nothing static can hold, is a compile error at the `comptime` that asked
//! for it: there is no run-time fallback (#1552).
//!
//! Runs once in the compile pipeline (`finalize_compile`), and on the check
//! path for its errors, so both backends report the same ones.

use std::collections::HashSet;

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::Span;
use rask_diagnostics::Diagnostic;
use rask_mir::Folded;
use rask_mono::MonoProgram;
use rask_check::TypedProgram;

use crate::{comptime_fn_decls, is_comptime_init};

/// CT35: backwards branches allowed per fold unless `@comptime_quota` says more.
pub(crate) const DEFAULT_BRANCH_QUOTA: usize = 1_000;

/// Fold every compile-time value in the program and, with `run_tests`, run
/// its `comptime test`s (std.testing/T11). Returns the values and the errors;
/// a program with any error doesn't compile.
///
/// `decls` is the whole program, stdlib included; `mono` lays it out.
#[allow(clippy::too_many_arguments)]
pub fn fold_comptime(
    decls: &[Decl],
    typed: &TypedProgram,
    mono: &MonoProgram,
    package_modules: &HashSet<String>,
    sources: &rask_ast::SourceMap,
    run_tests: bool,
) -> (Folded, Vec<Diagnostic>) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::comptime_miri::fold(decls, typed, mono, package_modules, sources, run_tests)
    }
    // No libffi on wasm, so no `rask-miri`: the playground folds on the AST
    // interpreter.
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (package_modules, sources);
        let (folded, mut diags) = crate::comptime_ast::fold_on_ast(decls, typed, mono);
        if run_tests {
            diags.extend(crate::comptime_ast::evaluate_comptime_tests(decls, typed));
        }
        (folded, diags)
    }
}

/// A default is a block at every use; its errors are one error, at the
/// default.
pub(crate) fn dedup(mut diags: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    diags.retain(|d| seen.insert((d.message.clone(), d.labels.first().map(|l| (l.span.start, l.span.end)))));
    diags
}

/// `@comptime_quota(N)` on a const, else the default.
pub(crate) fn quota_of(c: &rask_ast::decl::ConstDecl, span: Span, diags: &mut Vec<Diagnostic>) -> usize {
    let Some(arg) = c.comptime_quota_arg() else { return DEFAULT_BRANCH_QUOTA };
    match arg.literal() {
        Some(rask_ast::expr::Literal::Int(n)) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
        _ => {
            diags.push(
                Diagnostic::error(format!("`@comptime_quota` wants a positive number of branches, found `{arg}`"))
                    .with_code("E0383")
                    .with_primary(span, "on this const")
                    .with_why("the quota is a branch count (ctrl.comptime/CT35); the default is 1,000"),
            );
            DEFAULT_BRANCH_QUOTA
        }
    }
}

/// A value with nothing static that can hold it: `what` says what's in it.
pub(crate) fn no_constant_form(what: &str, span: Span) -> Diagnostic {
    Diagnostic::error(format!("this can't be a compile-time value: it holds {what}"))
        .with_code("E0383")
        .with_primary(span, "computed here")
        .with_why(
            "a `comptime` value goes into the program as constant data of its \
             type, so nothing in it may point at memory the running program \
             would own (ctrl.comptime/CT58, CT69). Build this one at run time, \
             without `comptime`",
        )
}

/// Does the program have anything to fold?
pub(crate) fn has_comptime(decls: &[Decl], typed: &TypedProgram) -> bool {
    let comptime_fns = comptime_fn_decls(decls);
    !typed.literal_conversions.is_empty()
        || decls.iter().any(|d| matches!(&d.kind, DeclKind::Const(c) if is_comptime_init(&c.init, &comptime_fns, typed)))
        || !targets(decls, &comptime_fns, typed).is_empty()
}

/// A compile-time position: a value, or a `comptime` statement.
pub(crate) enum Target<'a> {
    Value(&'a Expr),
    /// A `comptime if` or a `comptime { … }` block.
    Stmt(&'a rask_ast::stmt::Stmt),
}

/// Every compile-time position outside a module const's initializer: a
/// `comptime` block, a call to a `comptime func`, a `comptime` statement. Not
/// what's inside one — that's part of computing it — and not the body of a
/// `comptime func` or a `comptime test`, which only ever run at compile time
/// as a whole.
///
/// Nor inside a `comptime for`: its body is unrolled per field during
/// lowering, and what it decides can depend on which field it's on. Lowering
/// settles those, and one it can't settle is an error there.
pub(crate) fn targets<'a>(
    decls: &'a [Decl],
    comptime_fns: &std::collections::HashSet<rask_ast::NodeId>,
    typed: &TypedProgram,
) -> Vec<Target<'a>> {
    struct Collect<'a, 'd> {
        comptime_fns: &'d std::collections::HashSet<rask_ast::NodeId>,
        typed: &'d TypedProgram,
        found: Vec<Target<'a>>,
    }
    impl<'a> rask_ast::visit::Visit<'a> for Collect<'a, '_> {
        fn expr(&mut self, e: &'a Expr) -> bool {
            if matches!(e.kind, ExprKind::Comptime { .. }) || is_comptime_init(e, self.comptime_fns, self.typed) {
                self.found.push(Target::Value(e));
                return false;
            }
            true
        }
        fn stmt(&mut self, s: &'a rask_ast::stmt::Stmt) -> bool {
            match &s.kind {
                rask_ast::stmt::StmtKind::Comptime(_) | rask_ast::stmt::StmtKind::ComptimeIf(_) => {
                    self.found.push(Target::Stmt(s));
                    false
                }
                rask_ast::stmt::StmtKind::ComptimeFor { .. } => false,
                _ => true,
            }
        }
    }
    use rask_ast::comptime_if::is_instance_checked as instance_checked;
    use rask_ast::type_params::{enum_type_param_names, owner_type_param_names, struct_type_param_names};
    // A type's methods whose bodies run as written: not a `comptime func`,
    // and not one decided per instance of the type.
    let run_time = |methods: &'a [rask_ast::decl::FnDecl], owner: &[String]| -> Vec<&'a [rask_ast::stmt::Stmt]> {
        methods.iter().filter(|m| !m.is_comptime && !instance_checked(m, owner)).map(|m| m.body.as_slice()).collect()
    };
    let mut c = Collect { comptime_fns, typed, found: Vec::new() };
    for decl in decls {
        let bodies: Vec<&[rask_ast::stmt::Stmt]> = match &decl.kind {
            // A generic body that asks about codecs is answered per instance,
            // when its types are known (`rask-template`).
            DeclKind::Fn(f) if !f.is_comptime && !instance_checked(f, &[]) => vec![&f.body],
            DeclKind::Struct(s) => run_time(&s.methods, &struct_type_param_names(s)),
            DeclKind::Enum(e) => run_time(&e.methods, &enum_type_param_names(e)),
            DeclKind::Impl(i) => run_time(&i.methods, &owner_type_param_names(&i.target_ty)),
            DeclKind::Test(t) if !t.is_comptime => vec![&t.body],
            DeclKind::Benchmark(b) => vec![&b.body],
            _ => Vec::new(),
        };
        for body in bodies {
            rask_ast::visit::visit_body(body, &mut c);
        }
    }
    c.found
}

/// Write `text` as a sixteen-byte string header at `at` in `bytes`.
///
/// Up to fifteen characters sit inline with `15 - len` in the last byte.
/// Longer text gets a header address and the length with the heap bit set;
/// the address is only known at link time, so it stays zero and `relocs`
/// records it for codegen to fill in.
pub(crate) fn put_string(bytes: &mut Vec<u8>, relocs: &mut Vec<(usize, String)>, at: usize, text: &str) {
    const SSO_MAX: usize = 15;
    const HEAP_FLAG: u64 = 1 << 63;
    if bytes.len() < at + 16 {
        bytes.resize(at + 16, 0);
    }
    let slot = &mut bytes[at..at + 16];
    if text.len() <= SSO_MAX {
        slot[..text.len()].copy_from_slice(text.as_bytes());
        slot[15] = (SSO_MAX - text.len()) as u8;
    } else {
        slot[..8].copy_from_slice(&0u64.to_le_bytes());
        slot[8..].copy_from_slice(&(text.len() as u64 | HEAP_FLAG).to_le_bytes());
        relocs.push((at, text.to_string()));
    }
}
