// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The compile-time fold, run on `rask-miri`.
//!
//! Everything compile-time in the program becomes something an ordinary
//! program can run: a `comptime` value is a module const of its own, a
//! `comptime` statement a function, a literal its type builds a const holding
//! the conversion's result, a `comptime test` a test body. That program is
//! lowered with `comptime` blocks as plain code (`Entry::Comptime`), loaded
//! into the interpreter over real memory, and each piece is run on its own
//! under the branch quota and the depth limit. A value is read back out of
//! its const slot as constant data (`comptime_read`).
//!
//! The run happens at the host's width, on the host's C runtime. Only the
//! runtime's pure parts are reachable: strings, collections, formatting,
//! hashing, math. Printing does nothing. Anything else (files, clocks,
//! threads, the OS) stops the run (ctrl.comptime/CT7).

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{ConstDecl, Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::Stmt;
use rask_ast::{NodeId, SourceMap, Span};
use rask_check::TypedProgram;
use rask_diagnostics::Diagnostic;
use rask_mir::lower::{const_init_fn_name, const_key, const_slot_name, MirContext};
use rask_mir::{Folded, FoldedNode, FoldedStmt, MirType};
use rask_miri::{Allowed, Limits, Stop};
use rask_mono::MonoProgram;

use crate::comptime_eval::{
    no_constant_form, quota_of, targets, Target, DEFAULT_BRANCH_QUOTA,
};
use crate::comptime_read::{Side, Typed};
use crate::emit::{BackEnd, Entry};
use crate::{comptime_fn_decls, is_comptime_init};

/// Interpreted frames deep a comptime run may go (CT29).
const MAX_DEPTH: usize = 256;

/// One piece of compile-time work, in the order it runs.
enum Job<'a> {
    /// A module const. A `comptime` one is recorded and its failure is an
    /// error; any other runs only so compile-time code can read it, and a
    /// failure leaves it to run time (`const S = Shared.new(…)`).
    /// `key` is the name it goes by in MIR (`rask_mir::lower::const_key`).
    Const { key: String, decl: &'a ConstDecl, id: NodeId, span: Span, comptime: bool },
    /// A `comptime` value inside a body, as the const `name`.
    Value { name: String, expr: &'a Expr },
    /// A `comptime if`'s conditions, one per link of its `else if` chain,
    /// each as the const `name` with its index after it (`branch_const`).
    Branch { name: String, stmt: NodeId, conds: Vec<&'a Expr> },
    /// A `comptime` block of statements, as the function `name`.
    Block { name: String, stmt: &'a Stmt, body: &'a [Stmt] },
    /// A literal its type builds (type.primitives/L9), as the const `name`.
    Literal { name: String, node: NodeId, conv: &'a rask_check::LiteralConversion },
    /// A `comptime test`, as the function `name`.
    Test { name: String, test: &'a rask_ast::decl::TestDecl, id: NodeId, span: Span },
}

/// Fold every compile-time value in `decls` and, with `run_tests`, run every
/// `comptime test` (std.testing/T11). `mono` lays out the program the values
/// go into.
pub(crate) fn fold(
    decls: &[Decl],
    typed: &TypedProgram,
    mono: &MonoProgram,
    package_modules: &HashSet<String>,
    sources: &SourceMap,
    run_tests: bool,
) -> (Folded, Vec<Diagnostic>) {
    let mut diags = Vec::new();
    let jobs = jobs(decls, typed, run_tests);
    if jobs.iter().all(|j| matches!(j, Job::Const { comptime: false, .. })) {
        return (Folded::default(), diags);
    }

    let ct_decls = program(decls, typed, &jobs);
    let ct_mono = match rask_mono::monomorphize(typed, &ct_decls, package_modules.clone(), rask_mono::Roots::Comptime) {
        Ok(m) => m,
        Err(e) => {
            diags.push(crate::mono_error_diagnostic(&e, typed));
            return (Folded::default(), diags);
        }
    };
    let none = Folded::default();
    let input = BackEnd {
        mono: &ct_mono,
        typed,
        decls: &ct_decls,
        folded: &none,
        package_modules,
        sources,
    };
    let (interp, emitted) = crate::emit::emit_interp(&input, &Entry::Comptime, &rask_ast::Profile::debug());
    let failed = emitted.diagnostics.iter().any(|d| d.severity == rask_diagnostics::Severity::Error);
    diags.extend(emitted.diagnostics.into_iter().filter(|d| d.severity == rask_diagnostics::Severity::Error));
    let first = jobs.iter().find_map(|j| j.span()).unwrap_or(Span::new(0, 0));
    let interp = match interp {
        Some(i) if emitted.errors.is_empty() && !failed => i,
        _ => {
            if !emitted.errors.is_empty() {
                diags.push(cant_build(&emitted.errors.join("; "), first));
            }
            return (Folded::default(), diags);
        }
    };
    let slots = interp.const_slots;
    // A const runs after every const it reads (#2980): `const T = comptime
    // A * 2` with `A = B + 1` declared before `B` folded `T` to 2, not 22.
    let rank: HashMap<&str, usize> = interp.const_order.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
    let mut jobs = jobs;
    let consts = jobs.iter().take_while(|j| matches!(j, Job::Const { .. })).count();
    jobs[..consts].sort_by_key(|j| match j {
        Job::Const { key, .. } => rank.get(key.as_str()).copied().unwrap_or(usize::MAX),
        _ => usize::MAX,
    });
    let program = match rask_miri::load(interp.program, &[]) {
        Ok(p) => p,
        Err(e) => {
            diags.push(cant_build(&e.to_string(), first));
            return (Folded::default(), diags);
        }
    };

    let records = rask_mono::NodeRecords::from_typed(typed);
    let type_names = typed.types.type_name_map();
    let ctx = MirContext::new(typed, &mono.struct_layouts, &mono.enum_layouts, &records, &type_names);
    let ran_ctx = MirContext::new(typed, &ct_mono.struct_layouts, &ct_mono.enum_layouts, &records, &type_names)
        .running_comptime();

    let mut run = Run {
        typed,
        ran: Side { ctx: &ran_ctx, mono: &ct_mono },
        prog: Side { ctx: &ctx, mono },
        program,
        slots: &slots,
        folded: Folded::default(),
        diags,
    };
    for job in &jobs {
        run.job(job);
    }
    let Run { folded, diags, .. } = run;
    (folded, crate::comptime_eval::dedup(diags))
}

impl Job<'_> {
    fn span(&self) -> Option<Span> {
        match self {
            Job::Const { comptime: false, .. } => None,
            Job::Const { decl, .. } => Some(decl.init.span),
            Job::Value { expr, .. } => Some(expr.span),
            Job::Branch { conds, .. } => conds.first().map(|c| c.span),
            Job::Block { stmt, .. } => Some(stmt.span),
            Job::Literal { conv, .. } => Some(conv.span),
            Job::Test { span, .. } => Some(*span),
        }
    }
}

/// The work, in order: module consts as declared, so later ones can read
/// earlier ones; then the positions inside bodies; then literals in source
/// order, so their errors come out in the order they're written; then tests.
fn jobs<'a>(decls: &'a [Decl], typed: &'a TypedProgram, run_tests: bool) -> Vec<Job<'a>> {
    let mut jobs = Vec::new();
    let mut seen = HashSet::new();
    let comptime_fns = comptime_fn_decls(decls);
    for decl in decls {
        if let DeclKind::Const(c) = &decl.kind {
            let key = const_key(&typed.link_symbols, decl, c);
            if seen.insert(key.clone()) {
                jobs.push(Job::Const { key, decl: c, id: decl.id, span: decl.span, comptime: is_comptime_init(&c.init, &comptime_fns, typed) });
            }
        }
    }
    // A default is a block at every use, so the same node can turn up more
    // than once.
    let mut nodes = HashSet::new();
    for target in targets(decls, &comptime_fns, typed) {
        match target {
            Target::Value(expr) if nodes.insert(expr.id) => {
                jobs.push(Job::Value { name: format!("__rask_ct_{}", expr.id.0), expr });
            }
            Target::Stmt(stmt) if nodes.insert(stmt.id) => match (&stmt.kind, rask_ast::comptime_if::parts(stmt)) {
                (_, Some((cond, _, else_branch))) => jobs.push(Job::Branch {
                    name: format!("__rask_ct_if_{}", stmt.id.0),
                    stmt: stmt.id,
                    conds: rask_ast::comptime_if::chain_conditions(cond, else_branch),
                }),
                (rask_ast::stmt::StmtKind::Comptime(body), None) => {
                    jobs.push(Job::Block { name: format!("__rask_ct_stmt_{}", stmt.id.0), stmt, body })
                }
                _ => {}
            },
            _ => {}
        }
    }
    let mut literals: Vec<_> = typed.literal_conversions.iter().collect();
    literals.sort_by_key(|(_, c)| (c.span.file_id, c.span.start));
    for (&node, conv) in literals {
        jobs.push(Job::Literal { name: format!("__rask_ct_lit_{}", node.0), node, conv });
    }
    if run_tests {
        for decl in decls {
            if let DeclKind::Test(t) = &decl.kind {
                if t.is_comptime {
                    let name = format!("__rask_ct_test_{}", decl.id.0);
                    jobs.push(Job::Test { name, test: t, id: decl.id, span: decl.span });
                }
            }
        }
    }
    jobs
}

/// The program the jobs run in: the declarations without their tests,
/// benchmarks and runner entries, plus a const or function per job.
fn program(decls: &[Decl], typed: &TypedProgram, jobs: &[Job]) -> Vec<Decl> {
    let mut out: Vec<Decl> = decls
        .iter()
        .filter(|d| !matches!(d.kind, DeclKind::Test(_) | DeclKind::Benchmark(_)))
        .cloned()
        .collect();
    for d in &mut out {
        if let DeclKind::Fn(f) = &mut d.kind {
            f.attrs.retain(|a| !a.is(rask_mono::RUNNER_ENTRY));
        }
    }
    crate::write_back_inferred_params(&mut out, typed);
    let konst = |name: &str, init: Expr| Decl {
        id: init.id,
        span: init.span,
        kind: DeclKind::Const(ConstDecl {
            name: name.to_string(),
            ty: None,
            init,
            is_pub: false,
            attrs: Vec::new(),
            doc: None, name_span: rask_ast::Span::new(0, 0), script: None,
        }),
    };
    let entry = || vec![crate::runners::entry_marker()];
    for job in jobs {
        match job {
            Job::Const { .. } => {}
            // Code that reads a local or parameter isn't lifted: at module
            // level the name would find nothing, or a module item it shadows
            // (`const DEBUG` read for a parameter `DEBUG`). Without a const
            // or function to run, the job reports the read.
            Job::Value { expr, .. } if reads_run_time_value(typed, expr) => {}
            Job::Value { name, expr } => out.push(konst(name, (*expr).clone())),
            Job::Branch { name, conds, .. } => {
                for (i, cond) in conds.iter().enumerate() {
                    if !reads_run_time_value(typed, cond) {
                        out.push(konst(&branch_const(name, i), (*cond).clone()));
                    }
                }
            }
            Job::Block { stmt, body, .. } if block_runtime_read(typed, stmt, body).is_some() => {}
            Job::Block { name, stmt, body } => {
                out.push(crate::runners::body_fn(stmt.id, stmt.span, name.clone(), body.to_vec(), entry()));
            }
            Job::Literal { name, node, conv } => {
                let kind = match conv.value {
                    rask_check::LiteralValue::Int(n) => ExprKind::Int(n as i128, None),
                    rask_check::LiteralValue::Float(x) => ExprKind::Float(x, None),
                };
                out.push(konst(name, Expr { id: *node, kind, span: conv.span }));
            }
            Job::Test { name, test, id, span } => {
                out.push(crate::runners::test_body_fn(*id, *span, name.clone(), test.body.clone()));
            }
        }
    }
    out
}

/// The const that holds condition `i` of the `comptime if` chain `name`.
fn branch_const(name: &str, i: usize) -> String {
    format!("{name}_{i}")
}

struct Run<'a, 'c> {
    typed: &'a TypedProgram,
    /// The layouts the run used, on the compiler's machine.
    ran: Side<'a, 'c>,
    /// The layouts of the program the values go into.
    prog: Side<'a, 'c>,
    program: &'static rask_miri::Program,
    slots: &'a std::collections::HashMap<String, MirType>,
    folded: Folded,
    diags: Vec<Diagnostic>,
}

impl Run<'_, '_> {
    fn job(&mut self, job: &Job) {
        match job {
            Job::Const { key, comptime: false, .. } => {
                if self.slots.contains_key(key) {
                    let _ = call(self.program, &const_init_fn_name(key), DEFAULT_BRANCH_QUOTA);
                }
            }
            Job::Const { key, decl, id, span, comptime: true } => {
                let quota = quota_of(decl, *span, &mut self.diags);
                let declared = decl.ty.as_ref().and_then(|_| self.prog.ctx.const_type(*id));
                if self.value(key, &decl.init, quota, declared) {
                    self.folded.consts.insert(key.clone(), decl.init.id);
                }
            }
            Job::Value { name, expr } => {
                self.value(name, expr, DEFAULT_BRANCH_QUOTA, None);
            }
            Job::Branch { name, stmt, conds } => self.branch(name, *stmt, conds),
            Job::Block { stmt, body, .. } if let Some(read) = block_runtime_read(self.typed, stmt, body) => {
                self.diags.push(read.error());
            }
            Job::Block { name, stmt, .. } => match call(self.program, name, DEFAULT_BRANCH_QUOTA) {
                Ok(()) => {
                    self.folded.statements.insert(stmt.id, FoldedStmt::Ran);
                }
                Err(stop) => self.diags.push(eval_error(&stop, stmt.span)),
            },
            Job::Literal { name, node, conv } => self.literal(name, *node, conv),
            Job::Test { name, test, span, .. } => {
                if let Err(stop) = call(self.program, name, DEFAULT_BRANCH_QUOTA) {
                    self.diags.push(test_failed(&test.name, name, &stop, *span));
                }
            }
        }
    }

    /// Run the const `name` and record the value it left under `expr`'s node.
    /// Whether it was recorded.
    fn value(&mut self, name: &str, expr: &Expr, quota: usize, declared: Option<MirType>) -> bool {
        if !self.slots.contains_key(name) {
            self.diags.push(self.unbuildable(expr));
            return false;
        }
        match call(self.program, &const_init_fn_name(name), quota) {
            Ok(()) => self.record(name, expr.id, expr.span, declared),
            Err(stop) => {
                self.diags.push(eval_error(&stop, expr.span));
                false
            }
        }
    }

    /// Why compile-time code `expr` has nothing to run. Usually it reads a
    /// variable that only exists at run time (`make(x)` with `x` a
    /// parameter), so it can't be lifted out of its function.
    fn unbuildable(&self, expr: &Expr) -> Diagnostic {
        match runtime_read(self.typed, expr.span, |mut f| rask_ast::visit::walk_expr_pruned(expr, &mut f)) {
            Some(read) => read.error(),
            None => cant_build("its code can't be built to run on its own", expr.span),
        }
    }

    /// Settle a `comptime if`: ask each condition of its chain in turn, as
    /// at run time, and keep the arm of the first that holds, else the final
    /// `else` (`FoldedStmt::Branch`). A condition after one that holds is
    /// never run.
    fn branch(&mut self, name: &str, stmt: NodeId, conds: &[&Expr]) {
        let mut arm = conds.len();
        for (i, cond) in conds.iter().enumerate() {
            match self.condition(&branch_const(name, i), cond) {
                Some(true) => {
                    arm = i;
                    break;
                }
                Some(false) => {}
                None => return,
            }
        }
        self.folded.statements.insert(stmt, FoldedStmt::Branch(arm));
    }

    /// Run one `comptime if` condition, built as the const `name`. `None`
    /// when it isn't a `bool` or doesn't run, with the error said.
    fn condition(&mut self, name: &str, cond: &Expr) -> Option<bool> {
        let checked = self.typed.node_types.get(&cond.id);
        if !matches!(checked, Some(rask_types::Type::Bool)) {
            let shown = checked.map(|t| self.typed.types.display_type(t)).unwrap_or_else(|| "?".to_string());
            self.diags.push(
                Diagnostic::error(format!("a `comptime if` condition has to be a `bool`, and this one is a `{shown}`"))
                    .with_code("E0383")
                    .with_primary(cond.span, "computed here"),
            );
            return None;
        }
        if !self.slots.contains_key(name) {
            self.diags.push(self.unbuildable(cond));
            return None;
        }
        match call(self.program, &const_init_fn_name(name), DEFAULT_BRANCH_QUOTA) {
            Ok(()) => {
                let slot = rask_miri::data_addr(self.program, &const_slot_name(name))?;
                // SAFETY: the thunk just stored a `bool` there.
                Some(unsafe { *(slot as *const u8) } != 0)
            }
            Err(stop) => {
                self.diags.push(eval_error(&stop, cond.span));
                None
            }
        }
    }

    fn literal(&mut self, name: &str, node: NodeId, conv: &rask_check::LiteralConversion) {
        let Some(owner) = self.typed.types.get(conv.ty).map(|_| self.typed.types.type_name(conv.ty)) else { return };
        if !self.slots.contains_key(name) {
            self.diags.push(cant_build("the conversion can't be built to run on its own", conv.span));
            return;
        }
        match call(self.program, &const_init_fn_name(name), DEFAULT_BRANCH_QUOTA) {
            Ok(()) => {
                self.record(name, node, conv.span, None);
            }
            Err(stop) => {
                let shown = match conv.value {
                    rask_check::LiteralValue::Int(n) => n.to_string(),
                    rask_check::LiteralValue::Float(x) => format!("{x:?}"),
                };
                self.diags.push(
                    Diagnostic::error(format!("`{shown}` can't be a `{owner}`: {}", stop_text(&stop)))
                        .with_code("E0383")
                        .with_primary(
                            conv.span,
                            format!(
                                "built by `{owner}.{}` while compiling",
                                rask_stdlib::operators::method_display(&conv.method)
                            ),
                        )
                        .with_why(
                            "a literal in a slot of a type that builds itself from literals is \
                             that type's conversion, run while compiling (type.primitives/L9). \
                             A conversion that fails has no value to put in the program",
                        ),
                );
            }
        }
    }

    /// Read the value the const `name` holds as the type `node` has, and
    /// record it under `node`.
    fn record(&mut self, name: &str, node: NodeId, span: Span, declared: Option<MirType>) -> bool {
        let checked = self.typed.node_types.get(&node);
        let ty = declared.unwrap_or_else(|| match checked {
            Some(t) => self.prog.ctx.type_to_mir(t),
            None => MirType::I64,
        });
        let ran_as = &self.slots[name];
        let Some(slot) = rask_miri::data_addr(self.program, &const_slot_name(name)) else {
            self.diags.push(cant_build("its value has nowhere to go", span));
            return false;
        };
        if ran_as.passed_by_address() != ty.passed_by_address() {
            self.diags.push(cant_build(
                &format!("it ran as a `{ran_as}` and goes into the program as a `{ty}`"),
                span,
            ));
            return false;
        }
        let elem_types = |side: &Side| -> Vec<MirType> {
            match checked {
                Some(rask_types::Type::Generic { args, .. } | rask_types::Type::UnresolvedGeneric { args, .. }) => args
                    .iter()
                    .map(|a| match a {
                        rask_types::GenericArg::Type(t) => side.ctx.type_to_mir(t),
                    })
                    .collect(),
                _ => Vec::new(),
            }
        };
        let elems = (elem_types(&self.ran), elem_types(&self.prog));
        // SAFETY: the thunk for `name` just ran to completion and stored a
        // `ran_as` there; the reader refuses a `ty` of another shape.
        let read = unsafe {
            crate::comptime_read::read_slot(slot, Typed { ran: ran_as, out: &ty }, (&elems.0, &elems.1), self.ran, self.prog)
        };
        match read {
            Ok(meta) => {
                let symbol = rask_mir::folded_symbol(node);
                self.folded.data.insert(symbol.clone(), meta);
                self.folded.nodes.insert(node, FoldedNode { symbol, ty });
                true
            }
            Err(what) => {
                self.diags.push(no_constant_form(&what, span));
                false
            }
        }
    }
}

/// Run one function of the program under the comptime limits.
fn call(program: &'static rask_miri::Program, name: &str, quota: usize) -> Result<(), Stop> {
    let limits = Limits { quota, max_depth: MAX_DEPTH, allow: &allowed };
    rask_miri::call_comptime(program, &rask_codegen::program_fn_symbol(name), &limits)
}

/// What compile-time code may do with a C function (ctrl.comptime/CT7). The
/// runtime's pure parts run; printing does nothing; everything that needs the
/// running program's world (files, clocks, threads, the OS) stops the run.
pub(crate) fn allowed(symbol: &str) -> Allowed {
    const SKIP: &[&str] = &["rask_print", "rask_eprint"];
    const CALL: &[&str] = &[
        // Values and collections.
        "rask_string", "rask_vec", "rask_map", "rask_char", "rask_bytes", "rask_json", "rask_rack",
        "rask_cstring", "rask_f64", "rask_f32", "rask_i64", "rask_u64", "rask_i128", "rask_u128",
        "rask_bool", "rask_fmt", "rask_msg", "rask_case", "rask_scalar", "rask_grapheme", "rask_ccc",
        "rask_canonical", "rask_hash", "rask_int_hash", "rask_eq", "rask_link", "rask_elem",
        "rask_guarded", "rask_staged", "rask_cell", "rask_debug",
        // Memory and ownership.
        "rask_alloc", "rask_realloc", "rask_free", "rask_closure", "rask_box", "rask_owned",
        "rask_heap", "rask_clone", "rask_ptr", "rask_field", "rask_release", "rask_resource",
        "rask_safe", "rask_leak", "rask_handle_release",
        // Panics, checks and unwinding.
        "rask_panic", "rask_assert", "rask_check", "rask_set_panic_location", "rask_call_site", "rask_unwind",
        "rask_ensure", "rask_access", "rask_stack", "rask_preempt", "rask_result",
        // Math.
        "math_",
    ];
    const LIBC: &[&str] = &[
        "memcpy", "memmove", "memset", "memcmp", "strlen", "malloc", "calloc", "realloc", "free",
        "sqrt", "sqrtf", "floor", "floorf", "ceil", "ceilf", "round", "roundf", "trunc", "truncf",
        "fabs", "fabsf", "fmod", "fmodf", "pow", "powf", "exp", "log", "sin", "cos", "tan",
    ];
    if SKIP.iter().any(|p| symbol.starts_with(p)) {
        return Allowed::Skip;
    }
    if CALL.iter().any(|p| symbol.starts_with(p)) || LIBC.contains(&symbol) {
        return Allowed::Call;
    }
    Allowed::Deny
}

/// What stopped a run, for a message.
fn stop_text(stop: &Stop) -> String {
    match stop {
        Stop::Panic { message, .. } => message.clone(),
        Stop::Quota(q) => {
            format!("comptime exceeded backwards branch quota ({q}); raise it with @comptime_quota(N) on the const")
        }
        Stop::Depth(d) => format!("comptime stack overflow (depth {d}); reduce recursion or increase limit"),
        Stop::Forbidden(symbol) => format!(
            "it reaches `{symbol}` in the runtime, which needs the running program (files, clocks, threads or the OS)"
        ),
        Stop::Fault(what) => what.clone(),
    }
}

/// A run that didn't finish. The value doesn't exist, and nothing stands in
/// for it.
fn eval_error(stop: &Stop, span: Span) -> Diagnostic {
    if let Stop::Panic { message, trace, forced } = stop {
        if let Some(what) = forced {
            return forced_error(what, trace, span);
        }
        if let Some(rest) = message.strip_prefix(rask_mir::TODO_PANIC) {
            return reached_todo(rest.strip_prefix(": "), trace, span);
        }
    }
    let fault = match stop {
        Stop::Panic { message, .. } => rask_codegen::arithmetic_fault(message),
        _ => None,
    };
    let (code, why) = match fault {
        Some(rask_codegen::ArithmeticFault::DivisionByZero) => ("R0001", "division by zero is undefined"),
        Some(rask_codegen::ArithmeticFault::Overflow) => ("R0018", "comptime overflow is a compile error (type.overflow/CT1)"),
        None => (
            "E0383",
            "a `comptime` value is computed while compiling or not at all; there is no run-time fallback (ctrl.comptime/CT2)",
        ),
    };
    Diagnostic::error(format!("can't compute this at compile time: {}", stop_text(stop)))
        .with_code(code)
        .with_primary(span, "computed here")
        .with_why(why)
}

/// `!` met an error, or `none`, while computing a value: a parser handed a
/// bad literal, say. The build stops on the error's own message, the way run
/// time would have panicked with it (ctrl.comptime/CT47). The `!` may sit in
/// a function the block calls, so it gets its own label, with the calls that
/// led there.
fn forced_error(what: &rask_miri::Forced, trace: &[rask_miri::Frame], span: Span) -> Diagnostic {
    let (title, label, why) = match what {
        rask_miri::Forced::Error(Some(m)) => (
            format!("the value computed here is an error: {m}"),
            "`!` found an error here",
            "under `comptime`, `!` on an error stops the build with the error's message; \
             the program would have panicked with it at run time (ctrl.comptime/CT47)",
        ),
        rask_miri::Forced::Error(None) => (
            "the value computed here is an error".to_string(),
            "`!` found an error here",
            "under `comptime`, `!` on an error stops the build; \
             the program would have panicked at run time (ctrl.comptime/CT47)",
        ),
        rask_miri::Forced::Absent => (
            "the value computed here is `none`".to_string(),
            "`!` found `none` here",
            "under `comptime`, `!` on `none` stops the build; \
             the program would have panicked at run time (ctrl.comptime/CT47)",
        ),
    };
    let mut d = Diagnostic::error(title).with_code("E0383").with_primary(span, "computed here");
    if let Some(at) = trace.first().and_then(|f| f.at) {
        d = d.with_secondary(at, label);
    }
    with_calls(d, trace, span).with_why(why)
}

/// A `todo()` met while computing a value: name the function that holds it,
/// point at the `todo()`, and at each call that led there. The block asking
/// for the value is the primary label, since that is what failed to compute;
/// the `todo()` is what to go and write.
fn reached_todo(message: Option<&str>, trace: &[rask_miri::Frame], span: Span) -> Diagnostic {
    let todo = match message {
        Some(m) => format!("todo(\"{m}\")"),
        None => "todo()".to_string(),
    };
    let holder = trace.first().filter(|f| written(f)).map(|f| f.function.clone());
    let mut d = Diagnostic::error(format!(
        "can't compute this at compile time: {} reached `{todo}`",
        holder.as_ref().map_or("the `comptime` block".to_string(), |f| format!("`{f}`")),
    ))
    .with_code("E0383")
    .with_primary(span, "computed here");
    if let Some(at) = trace.first().filter(|f| written(f)).and_then(|f| f.at) {
        d = d.with_secondary(at, "`todo()` reached here");
    }
    with_calls(d, trace, span)
        .with_why("a `comptime` value is computed while compiling, so the code it reaches has to be written")
        .with_fix(match holder {
            Some(f) => format!("write `{f}`, or compute this value at run time instead of in `comptime`"),
            None => "write the value, or compute it at run time instead of in `comptime`".to_string(),
        })
}

/// Whether a frame is a function the program wrote. The run's own entry is
/// the `comptime` block.
fn written(f: &rask_miri::Frame) -> bool {
    !f.function.starts_with("__rask_ct_") && !f.function.starts_with("__rask_const_init__")
}

/// Labels the calls that led from the `comptime` block (`span`) down to
/// where the run stopped, innermost first. A few say how it got there; a deep
/// recursion needs no more. A call inside the block is the block's own.
fn with_calls(mut d: Diagnostic, trace: &[rask_miri::Frame], span: Span) -> Diagnostic {
    let inside = |s: Span| s.file_id == span.file_id && span.start <= s.start && s.end <= span.end;
    let calls = trace.windows(2).filter_map(|w| Some((w[0].function.clone(), w[1].at?))).filter(|(_, at)| !inside(*at));
    for (callee, at) in calls.take(4) {
        d = d.with_secondary(at, format!("`{callee}` is called here"));
    }
    d
}

/// Compile-time code that couldn't be made into something to run.
/// A name compile-time code reads that only has a value at run time: a
/// local or parameter declared outside that code.
struct RuntimeRead {
    ident: String,
    at: Span,
    declared: Span,
}

impl RuntimeRead {
    fn error(&self) -> Diagnostic {
        let ident = &self.ident;
        Diagnostic::error(format!("can't compute this at compile time: `{ident}` only has a value at run time"))
            .with_code("E0383")
            .with_primary(self.at, format!("`{ident}` is read here"))
            .with_secondary(self.declared, format!("`{ident}` is declared here"))
            .with_why(
                "a `comptime` value is computed while compiling, so everything it reads must be known then (ctrl.comptime/CT2)",
            )
            .with_fix("pass a value known while compiling (a literal or a module const), or compute this at run time")
    }
}

/// The first run-time value the compile-time code spanning `code` reads,
/// found by resolution, so a parameter named like a module const counts.
/// `walk` visits the code's expressions.
fn runtime_read<'a>(
    typed: &TypedProgram,
    code: Span,
    walk: impl FnOnce(&mut dyn FnMut(&'a Expr) -> bool),
) -> Option<RuntimeRead> {
    let mut found = None;
    walk(&mut |e: &'a Expr| {
        if found.is_some() {
            return false;
        }
        let ExprKind::Ident(ident) = &e.kind else { return true };
        let local = typed
            .resolutions
            .get(&e.id)
            .and_then(|sym| typed.symbols.get(*sym))
            .filter(|sym| matches!(sym.kind, rask_resolve::SymbolKind::Variable { .. } | rask_resolve::SymbolKind::Parameter { .. }))
            // A `let` inside the compile-time code itself is fine.
            .filter(|sym| sym.span.file_id != code.file_id || sym.span.start < code.start || sym.span.end > code.end);
        if let Some(sym) = local {
            found = Some(RuntimeRead { ident: ident.clone(), at: e.span, declared: sym.span });
        }
        true
    });
    found
}

fn reads_run_time_value(typed: &TypedProgram, expr: &Expr) -> bool {
    runtime_read(typed, expr.span, |mut f| rask_ast::visit::walk_expr_pruned(expr, &mut f)).is_some()
}

fn block_runtime_read(typed: &TypedProgram, stmt: &Stmt, body: &[Stmt]) -> Option<RuntimeRead> {
    runtime_read(typed, stmt.span, |mut f| rask_ast::visit::walk_body_pruned(body, &mut f))
}

fn cant_build(why: &str, span: Span) -> Diagnostic {
    Diagnostic::error(format!("can't compute this at compile time: {why}"))
        .with_code("E0383")
        .with_primary(span, "computed here")
        .with_why(
            "a `comptime` value is computed while compiling or not at all; there is no run-time fallback (ctrl.comptime/CT2)",
        )
}

/// A `comptime test` that didn't pass. A panic is a failure, pointed at the
/// call in the test's body it came out of; anything else means it can't run
/// while compiling.
fn test_failed(name: &str, body_fn: &str, stop: &Stop, test_span: Span) -> Diagnostic {
    if let Stop::Panic { message, trace, .. } = stop {
        let span = trace.iter().find(|f| f.function == body_fn).and_then(|f| f.at).unwrap_or(test_span);
        return Diagnostic::error(format!("comptime test \"{name}\" failed"))
            .with_code("E0848")
            .with_primary(span, message.clone())
            .with_why(
                "a `comptime test` runs during compilation, so a failure is a compile error \
                 rather than a red line in the test report [std.testing/T11]",
            );
    }
    Diagnostic::error(format!("comptime test \"{name}\" can't run at compile time"))
        .with_code("E0848")
        .with_primary(test_span, stop_text(stop))
        .with_why(
            "a `comptime test` is evaluated by the compiler, which has no files, \
             no sockets and no scheduler — only the comptime subset. Drop the \
             `comptime` and let it run as an ordinary test [std.testing/T11]",
        )
}
