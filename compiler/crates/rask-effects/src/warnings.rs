// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Effect-based compiler warnings (comp.effects/CW1, CW2).
//!
//! CW1: IO function called inside ThreadPool.spawn — blocks pool thread
//! CW2: IO function called in a loop without `using Multitasking` context

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{Expr, ExprKind, SpawnTarget};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::Span;

use std::collections::HashSet;

use crate::{EffectMap, EffectWarning, CallTargets, ParamNeeds, Runtimes};

/// Detect CW1 and CW2 warnings from declarations.
///
/// CW2 ("IO in loop blocks thread") is only relevant when the program actually
/// uses concurrency. In a single-threaded program there is no other thread to
/// starve, so the warning is noise. We check the effect map: if any of the
/// program's own functions has the `async_` effect, the program is concurrent
/// and CW2 applies. The stdlib's functions are in the map too, and some of them
/// spawn, so asking all of them would call every program concurrent.
pub fn detect(
    decls: &[Decl],
    effects: &EffectMap,
    runtime_only: &HashSet<String>,
    param_needs: &ParamNeeds,
    targets: &CallTargets,
    warn_prints: bool,
) -> Vec<EffectWarning> {
    let mut warnings = Vec::new();
    let program_is_concurrent = crate::decl_keys(decls)
        .iter()
        .any(|k| effects.get(k).is_some_and(|e| e.async_));
    let imports = crate::sources::ImportedNames::from_decls(decls);
    let borrowing_joins = crate::borrowing_joins(decls);
    let mut ctx = WarnContext {
        borrowing_joins: &borrowing_joins,
        effects,
        param_needs,
        targets,
        imports: &imports,
        runtime_only,
        program_is_concurrent,
        in_thread_pool: false,
        in_loop: false,
        held: Runtimes::NONE,
        in_root: false,
        under_runtime: false,
        warn_prints,
        allow_blocking_loop: false,
    };

    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => ctx.check_fn(&f.name, f, is_root_fn(f), &mut warnings),
            DeclKind::Struct(s) => {
                for m in &s.methods { ctx.check_fn(&format!("{}.{}", s.name, m.name), m, false, &mut warnings); }
            }
            DeclKind::Enum(e) => {
                for m in &e.methods { ctx.check_fn(&format!("{}.{}", e.name, m.name), m, false, &mut warnings); }
            }
            DeclKind::Impl(i) => {
                for m in &i.methods { ctx.check_fn(&crate::method_key(&i.target_ty, &m.name), m, false, &mut warnings); }
            }
            DeclKind::Interface(t) => {
                for m in &t.methods { ctx.check_fn(&format!("{}.{}", t.name, m.name), m, false, &mut warnings); }
            }
            // A `test` block is a root like `main` is: nothing calls it, so
            // there is no caller for CC2 to blame, and the block it needs has to
            // be written inside it (std.testing/T17). Until these were walked,
            // no test body was checked at all.
            DeclKind::Test(t) => {
                ctx.in_thread_pool = false;
                ctx.in_loop = false;
                ctx.held = Runtimes::NONE;
                ctx.in_root = true;
                ctx.under_runtime = false;
                ctx.allow_blocking_loop = allows_blocking_loop(&t.attrs);
                ctx.check_stmts(&t.body, &mut warnings);
            }
            DeclKind::Benchmark(b) => {
                ctx.in_thread_pool = false;
                ctx.in_loop = false;
                ctx.held = Runtimes::NONE;
                ctx.in_root = true;
                ctx.under_runtime = false;
                ctx.allow_blocking_loop = allows_blocking_loop(&b.attrs);
                ctx.check_stmts(&b.body, &mut warnings);
            }
            // A constant holds no runtime, so a function stored in one that
            // needs a runtime is reported where it's named, like any other
            // function handed on as a value.
            DeclKind::Const(c) => {
                ctx.in_thread_pool = false;
                ctx.in_loop = false;
                ctx.held = Runtimes::NONE;
                ctx.in_root = true;
                ctx.under_runtime = false;
                ctx.allow_blocking_loop = false;
                ctx.check_expr(&c.init, &mut warnings);
            }
            _ => {}
        }
    }

    warnings
}

/// A function nothing else calls, so there is no call site for CC2 to point at:
/// the entry point and `@test` functions. Everything else that reaches `spawn`
/// is reported at its callers instead — that is what lets a library function
/// like `http.serve` spawn per connection and leave the block to whoever calls
/// it.
fn is_root_fn(f: &FnDecl) -> bool {
    f.name == "main" || f.attrs.iter().any(|a| a.is("test"))
}

struct WarnContext<'a> {
    /// Joins of tasks that borrow their frame: they wait for the task beside
    /// them, whose body is checked where it is spawned.
    borrowing_joins: &'a HashSet<rask_ast::NodeId>,
    effects: &'a EffectMap,
    /// What each generic function's calls on a type parameter need.
    param_needs: &'a ParamNeeds,
    /// The checker's name for each method call it resolved.
    targets: &'a CallTargets,
    /// The program's imports, for what a name at a call site means.
    imports: &'a crate::sources::ImportedNames,
    /// Functions every path to which installs a runtime first — see
    /// `infer::infer_with_reach`. CW2 stays quiet inside one.
    runtime_only: &'a HashSet<String>,
    /// True when any function in the program has async effects (spawn, channels, etc.).
    /// CW2 is suppressed entirely when false — no concurrency means no thread-blocking concern.
    program_is_concurrent: bool,
    in_thread_pool: bool,
    in_loop: bool,
    /// The runtimes installed here: by a `using` block, or by being inside the
    /// block of a task that runs on one.
    held: Runtimes,
    /// Walking a function nothing calls — see `is_root_fn`. CC1 only fires here.
    in_root: bool,
    /// True while walking a function that can only run under a runtime.
    under_runtime: bool,
    /// `--warn blocking_print`: CW2 counts terminal output too.
    warn_prints: bool,
    /// `@allow(blocking_loop)` on the function being walked: no CW2 in it.
    allow_blocking_loop: bool,
}

impl<'a> WarnContext<'a> {
    fn check_fn(&mut self, qname: &str, f: &FnDecl, is_root: bool, warnings: &mut Vec<EffectWarning>) {
        // Reset context per function
        self.in_thread_pool = false;
        self.in_loop = false;
        self.held = Runtimes::NONE;
        self.in_root = is_root;
        self.under_runtime = self.runtime_only.contains(qname) || spawns_in_callers_runtime(&f.body);
        self.allow_blocking_loop = allows_blocking_loop(&f.attrs);
        self.check_stmts(&f.body, warnings);
    }

    /// CC2: a call reaching a task block whose runtime no block here installs.
    fn check_runtime_needs(&self, call: rask_ast::NodeId, callee: &str, span: Span, warnings: &mut Vec<EffectWarning>) {
        let Some(callee_effects) = self.effects.get(callee) else { return };
        let needs = callee_effects.needs_runtime | self.instance_needs(call, callee);
        let missing = needs.missing_from(self.held);
        for rt in [Runtime::Multitasking, Runtime::Pool] {
            if rt.is_in(missing) {
                warnings.push(cc2_error(rt, callee, span));
            }
        }
    }

    /// What the instance this call picks needs beyond the generic body itself:
    /// the methods it calls on a type parameter, on the type bound here. A
    /// parameter bound to the caller's own parameter is the caller's callers'
    /// question, and inference carried it there.
    fn instance_needs(&self, call: rask_ast::NodeId, callee: &str) -> Runtimes {
        let (Some(reached), Some(bindings)) = (self.param_needs.get(callee), self.targets.type_args.get(&call)) else {
            return Runtimes::NONE;
        };
        let mut needs = Runtimes::NONE;
        for ((param, method), open) in reached {
            let Some((_, rask_ast::decl::TypeArgTarget::Named(ty))) = bindings.iter().find(|(p, _)| p == param) else {
                continue;
            };
            if let Some(e) = self.effects.get(&format!("{ty}.{method}")) {
                needs |= Runtimes {
                    multitasking: e.needs_runtime.multitasking && open.multitasking,
                    pool: e.needs_runtime.pool && open.pool,
                };
            }
        }
        needs
    }

    fn check_stmts(&mut self, stmts: &[Stmt], warnings: &mut Vec<EffectWarning>) {
        for stmt in stmts {
            self.check_stmt(stmt, warnings);
        }
    }

    fn check_stmt(&mut self, stmt: &Stmt, warnings: &mut Vec<EffectWarning>) {
        match &stmt.kind {
            StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => self.check_expr(e, warnings),
            StmtKind::NamedArg { name, value } => {
                self.check_expr(name, warnings);
                self.check_expr(value, warnings);
            }
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
                self.check_expr(init, warnings);
            }
            StmtKind::MutTuple { init, .. }
            | StmtKind::LetTuple { init, .. } => {
                self.check_expr(init, warnings);
            }
            StmtKind::LetPattern { init, else_branch, .. } => {
                self.check_expr(init, warnings);
                if let Some(e) = else_branch {
                    self.check_expr(e, warnings);
                }
            }
            StmtKind::Assign { target, value, .. } => {
                self.check_expr(target, warnings);
                self.check_expr(value, warnings);
            }
            StmtKind::Return(Some(e)) => self.check_expr(e, warnings),
            StmtKind::Return(None) => {}
            StmtKind::Break { value: Some(v), .. } => self.check_expr(v, warnings),
            StmtKind::Break { value: None, .. } | StmtKind::Continue(_) => {}

            // CW2: Track loop context
            StmtKind::While { cond, body, .. } => {
                self.check_expr(cond, warnings);
                let was_in_loop = self.in_loop;
                self.in_loop = true;
                self.check_stmts(body, warnings);
                self.in_loop = was_in_loop;
            }
            StmtKind::WhileLet { expr, body, .. } => {
                self.check_expr(expr, warnings);
                let was_in_loop = self.in_loop;
                self.in_loop = true;
                self.check_stmts(body, warnings);
                self.in_loop = was_in_loop;
            }
            StmtKind::Loop { body, .. } => {
                let was_in_loop = self.in_loop;
                self.in_loop = true;
                self.check_stmts(body, warnings);
                self.in_loop = was_in_loop;
            }
            StmtKind::For { iter, body, .. } => {
                self.check_expr(iter, warnings);
                let was_in_loop = self.in_loop;
                self.in_loop = true;
                self.check_stmts(body, warnings);
                self.in_loop = was_in_loop;
            }

            StmtKind::Ensure { body, catch_handler } => {
                self.check_stmts(body, warnings);
                if let Some((_, handler)) = catch_handler {
                    self.check_stmts(handler, warnings);
                }
            }
            StmtKind::Comptime(body) => self.check_stmts(body, warnings),
            StmtKind::ComptimeFor { body, .. } => self.check_stmts(body, warnings),
            StmtKind::Discard { .. } => {}
        }
    }

    fn check_expr(&mut self, expr: &Expr, warnings: &mut Vec<EffectWarning>) {
        match &expr.kind {
            ExprKind::Call { func, args } => {
                let callee_name = crate::free_callee(expr.id, func, self.targets, self.imports);
                if let Some(ref name) = callee_name {
                    self.maybe_warn_blocking_call(name, expr.span, warnings);
                    self.check_runtime_needs(expr.id, name, expr.span, warnings);
                }
                // The callee's name was handled as the call above.
                if !self.targets.function_refs.contains(&func.id) {
                    self.check_expr(func, warnings);
                }
                for arg in args {
                    self.check_expr(&arg.expr, warnings);
                }
            }

            // CC2 for a function handed on as a value: whatever receives it
            // calls it, and nothing follows it there, so it's checked where
            // it's named.
            ExprKind::Ident(_) | ExprKind::GenericName { .. } | ExprKind::Field { .. }
                if self.targets.function_refs.contains(&expr.id) =>
            {
                let Some(name) = crate::function_ref(expr, self.targets, self.imports) else { return };
                // A generic function named as a value is an instance of its
                // own: the checker records the types it picks under the name,
                // as it does under a call (`apply(run, g)` picks `run<Green>`).
                let own = self.effects.get(name.as_str()).map(|e| e.needs_runtime).unwrap_or_default();
                let missing = (own | self.instance_needs(expr.id, &name)).missing_from(self.held);
                for rt in [Runtime::Multitasking, Runtime::Pool] {
                    if rt.is_in(missing) {
                        warnings.push(cc2_value_error(rt, &name, expr.span));
                    }
                }
            }

            ExprKind::Spawn { target, args, body, .. } => {
                // CC1: a `spawn` in a function nothing calls. Everywhere else
                // the error belongs at the call site instead (CC2), which is
                // what lets `http.serve` spawn per connection and leave the
                // block to its caller — reporting the definition would make
                // that function unwritable.
                let needs = match target {
                    SpawnTarget::Green => Some(Runtime::Multitasking),
                    SpawnTarget::Pool if !crate::infer::says_no_pool(args) => Some(Runtime::Pool),
                    SpawnTarget::Pool | SpawnTarget::Thread => None,
                };
                if let Some(rt) = needs {
                    if self.in_root && !rt.is_in(self.held) {
                        warnings.push(cc1_error(rt, expr.span));
                    }
                }
                // CW1 only covers code that actually runs on a pool worker:
                // the block of `ThreadPool.spawn { … }`, not whatever else
                // happens to be lexically inside a `using ThreadPool { }`
                // block (#590) — most of that block still runs on the
                // caller's thread.
                //
                // A task only exists once a runtime has accepted it, so its
                // block is under that runtime wherever the spawn is written.
                // Without this, a function that recursed through a spawned
                // task (divide-and-conquer) was rejected at its own recursive
                // call, a call that can never be missing a runtime.
                //
                // A `requires_pool: false` job runs on the spot when no pool
                // is open, so its block holds only what the spawn site holds.
                let (was_tp, was_held) = (self.in_thread_pool, self.held);
                if let Some(rt) = needs {
                    self.held |= rt.held();
                }
                if *target == SpawnTarget::Pool {
                    self.in_thread_pool = true;
                }
                self.check_expr(body, warnings);
                (self.in_thread_pool, self.held) = (was_tp, was_held);
            }

            ExprKind::MethodCall { object, method, args, .. } => {
                let names = if self.borrowing_joins.contains(&expr.id) {
                    Vec::new()
                } else {
                    crate::method_callees(expr.id, object, method, self.targets, self.imports)
                };
                for name in &names {
                    self.maybe_warn_blocking_call(name, expr.span, warnings);
                }
                // CC2, as for a plain call, when the checker resolved the method.
                if !self.borrowing_joins.contains(&expr.id) {
                    if let Some(name) = crate::resolved_method(expr.id, self.targets) {
                        self.check_runtime_needs(expr.id, &name, expr.span, warnings);
                    }
                }
                self.check_expr(object, warnings);
                for arg in args {
                    self.check_expr(&arg.expr, warnings);
                }
            }

            // A `using` block installs its runtime for the body. Multitasking
            // also suppresses CW2.
            ExprKind::UsingBlock { name, args, body } => {
                for arg in args {
                    self.check_expr(&arg.expr, warnings);
                }
                let was_held = self.held;
                self.held |= Runtimes::of_block(name);
                self.check_stmts(body, warnings);
                self.held = was_held;
            }

            // Recurse into other expressions
            ExprKind::Binary { left, right, .. } => {
                self.check_expr(left, warnings);
                self.check_expr(right, warnings);
            }
            ExprKind::Unary { operand, .. } => self.check_expr(operand, warnings),
            ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => {
                self.check_expr(object, warnings);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.check_expr(object, warnings);
                self.check_expr(field_expr, warnings);
            }
            ExprKind::Index { object, index } => {
                self.check_expr(object, warnings);
                self.check_expr(index, warnings);
            }
            ExprKind::Block(stmts) => self.check_stmts(stmts, warnings),
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                self.check_expr(cond, warnings);
                self.check_expr(then_branch, warnings);
                if let Some(e) = else_branch { self.check_expr(e, warnings); }
            }
            ExprKind::IfLet { expr, then_branch, else_branch, .. } => {
                self.check_expr(expr, warnings);
                self.check_expr(then_branch, warnings);
                if let Some(e) = else_branch { self.check_expr(e, warnings); }
            }
            ExprKind::IsPattern { expr, .. } => self.check_expr(expr, warnings),
            ExprKind::Match { scrutinee, arms } => {
                self.check_expr(scrutinee, warnings);
                for arm in arms {
                    if let Some(g) = &arm.guard { self.check_expr(g, warnings); }
                    self.check_expr(&arm.body, warnings);
                }
            }
            ExprKind::Try { expr: e } | ExprKind::Take { place: e } => {
                self.check_expr(e, warnings);
            }
            ExprKind::Catch { value, clause } => {
                self.check_expr(value, warnings);
                self.check_expr(&clause.body, warnings);
            }
            ExprKind::IsPresent { expr: e, .. } => {
                self.check_expr(e, warnings);
            }
            ExprKind::Unwrap { expr: e, message, .. } => {
                self.check_expr(e, warnings);
                if let Some(m) = message {
                    self.check_expr(m, warnings);
                }
            }
            ExprKind::Cast { expr: e, .. } | ExprKind::Convert { expr: e, .. } => {
                self.check_expr(e, warnings);
            }
            ExprKind::NullCoalesce { value, default } => {
                self.check_expr(value, warnings);
                self.check_expr(default, warnings);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start { self.check_expr(s, warnings); }
                if let Some(e) = end { self.check_expr(e, warnings); }
            }
            ExprKind::StructLit { fields, spread, .. } => {
                for f in fields { self.check_expr(&f.value, warnings); }
                if let Some(s) = spread { self.check_expr(s, warnings); }
            }
            ExprKind::Array(elems) | ExprKind::Tuple(elems) => {
                for e in elems { self.check_expr(e, warnings); }
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.check_expr(value, warnings);
                self.check_expr(count, warnings);
            }
            ExprKind::WithAs { bindings, body } => {
                for b in bindings { self.check_expr(&b.source, warnings); }
                self.check_stmts(body, warnings);
            }
            ExprKind::Closure { body, .. } => self.check_expr(body, warnings),
            ExprKind::Unsafe { body } | ExprKind::Comptime { body }
            | ExprKind::Loop { body, .. } => {
                self.check_stmts(body, warnings);
            }
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                self.check_expr(condition, warnings);
                if let Some(m) = message { self.check_expr(m, warnings); }
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    match &arm.kind {
                        rask_ast::expr::SelectArmKind::Recv { channel, .. } => {
                            self.check_expr(channel, warnings);
                        }
                        rask_ast::expr::SelectArmKind::Send { channel, value } => {
                            self.check_expr(channel, warnings);
                            self.check_expr(value, warnings);
                        }
                        rask_ast::expr::SelectArmKind::Default => {}
                    }
                    self.check_expr(&arm.body, warnings);
                }
            }
            // Leaves
            ExprKind::Int(_, _) | ExprKind::Float(_, _) | ExprKind::String(_)
            | ExprKind::StringInterp(_) | ExprKind::Bytes(_) | ExprKind::EmbedFile { .. }
            | ExprKind::Char(_) | ExprKind::Bool(_) | ExprKind::None
            | ExprKind::Ident(_) | ExprKind::GenericName { .. } | ExprKind::Type(_) => {}
        }
    }

    /// Warn about a call that can block, where blocking costs other work.
    fn maybe_warn_blocking_call(
        &self,
        callee: &str,
        span: rask_ast::Span,
        warnings: &mut Vec<EffectWarning>,
    ) {
        let Some(effects) = self.effects.get(callee) else { return };
        if !effects.can_block() {
            return;
        }

        // CW1: blocking on a pool thread, terminal output included
        if self.in_thread_pool {
            warnings.push(EffectWarning {
                code: "comp.effects/CW1",
                message: format!(
                    "`{}` can block, and this runs on a thread pool — it holds the pool thread while it waits",
                    callee,
                ),
                span,
                callee_name: callee.to_string(),
                is_error: false,
                label: format!("`{}` can block", callee),
                fix: Some("hand the blocking work to `using Multitasking { }` and keep pool threads for CPU work".to_string()),
                why: Some(
                    "a pool thread that blocks is unavailable to every other \
                     task queued behind it — the pool's whole point is that its \
                     threads keep moving [comp.effects/CW1]".to_string(),
                ),
            });
        }

        // CW2: blocking in a loop without Multitasking (only in concurrent
        // programs). A call that only prints counts under `--warn blocking_print`:
        // a terminal that stops reading is rare, and the warning on every
        // `println` in a loop buried the ones that matter.
        let counts = effects.blocks || self.warn_prints;
        if counts && self.in_loop && !self.held.multitasking && !self.under_runtime && self.program_is_concurrent && !self.allow_blocking_loop {
            warnings.push(EffectWarning {
                code: "comp.effects/CW2",
                message: format!(
                    "`{}` can block, in a loop with no `using Multitasking` — each iteration holds the thread while it waits",
                    callee,
                ),
                span,
                callee_name: callee.to_string(),
                is_error: false,
                label: format!("`{}` can block", callee),
                fix: Some("wrap the loop in `using Multitasking { }` so each wait pauses the task instead of the thread".to_string()),
                why: Some(
                    "outside a runtime, a call that blocks holds the calling thread (conc.async/IO2), \
                     so a loop of them costs the whole program one wait after another. \
                     When the waits can't overlap anyway, `@allow(blocking_loop)` on the \
                     function says so [comp.effects/CW2]".to_string(),
                ),
            });
        }
    }
}

/// conc.async/C6: a function that spawns outside a `using Multitasking` of
/// its own spawns into its caller's runtime, so the whole body runs with one
/// installed. Its loops are where CW2 would have a blocking call hold the
/// thread, and the fix CW2 offers, a second runtime, is one C1 forbids.
fn spawns_in_callers_runtime(body: &[Stmt]) -> bool {
    let mut found = false;
    for stmt in body {
        rask_ast::visit::walk_stmt_pruned(stmt, &mut |e| match &e.kind {
            ExprKind::Spawn { target: SpawnTarget::Green, .. } => {
                found = true;
                false
            }
            // A runtime this body installs is its own, not the caller's; and a
            // closure's body runs whenever it's called, not here.
            ExprKind::UsingBlock { name, .. } if Runtimes::of_block(name).multitasking => false,
            ExprKind::Closure { .. } => false,
            _ => !found,
        });
    }
    found
}

/// `@allow(blocking_loop)` (tool.warnings/W13).
fn allows_blocking_loop(attrs: &[rask_ast::attr::Attr]) -> bool {
    attrs
        .iter()
        .filter_map(rask_ast::allow_names::allowed_name)
        .any(|name| name == "blocking_loop")
}

/// One of the two runtimes, for the messages that name it.
#[derive(Clone, Copy)]
enum Runtime {
    Multitasking,
    Pool,
}

impl Runtime {
    fn held(self) -> Runtimes {
        match self {
            Runtime::Multitasking => Runtimes::MULTITASKING,
            Runtime::Pool => Runtimes::POOL,
        }
    }

    fn is_in(self, r: Runtimes) -> bool {
        match self {
            Runtime::Multitasking => r.multitasking,
            Runtime::Pool => r.pool,
        }
    }

    fn block(self) -> &'static str {
        match self {
            Runtime::Multitasking => "Multitasking",
            Runtime::Pool => "ThreadPool",
        }
    }

    fn spawn(self) -> &'static str {
        match self {
            Runtime::Multitasking => "spawn",
            Runtime::Pool => "ThreadPool.spawn",
        }
    }
}

/// CC1: a task block in a function nothing calls, with no block installing
/// its runtime. Everywhere else the error belongs at the call site (CC2),
/// which is what lets `http.serve` spawn per connection and leave the block
/// to its caller.
fn cc1_error(rt: Runtime, span: Span) -> EffectWarning {
    let (block, spawn) = (rt.block(), rt.spawn());
    EffectWarning {
        code: "E0352",
        message: format!("`{spawn}` needs a `using {block} {{ }}` scope"),
        span,
        callee_name: spawn.to_string(),
        is_error: true,
        label: "no block installs a runtime for this task".to_string(),
        fix: Some(format!(
            "wrap the spawn and whatever joins it:\n    \
             using {block} {{ let h = {spawn} {{ … }}  h.join() }}"
        )),
        why: Some(format!(
            "`{spawn}` submits the task to the runtime the block installs, \
             and nothing here installs one. Nested calls are reported at \
             the call site instead, so a library function is free to spawn \
             and leave the block to whoever calls it [conc.async/CC1]"
        )),
    }
}

/// CC2: a call that reaches a task block whose runtime nothing here installs.
fn cc2_error(rt: Runtime, name: &str, span: Span) -> EffectWarning {
    let (block, spawn) = (rt.block(), rt.spawn());
    EffectWarning {
        code: "E0353",
        message: format!("calling `{name}` needs a `using {block} {{ }}` scope"),
        span,
        callee_name: name.to_string(),
        is_error: true,
        label: format!("`{name}` reaches `{spawn}`"),
        fix: Some(format!("wrap the call:\n    using {block} {{ {name}(…) }}")),
        why: Some(format!(
            "`{spawn}` submits the task to the runtime the block \
             installs. Without one there is nowhere to submit it, \
             and the call panics on the first task [conc.async/CC2]"
        )),
    }
}

/// CC2 for a function named as a value rather than called.
fn cc2_value_error(rt: Runtime, name: &str, span: Span) -> EffectWarning {
    let (block, spawn) = (rt.block(), rt.spawn());
    EffectWarning {
        code: "E0353",
        message: format!("passing `{name}` on needs a `using {block} {{ }}` scope"),
        span,
        callee_name: name.to_string(),
        is_error: true,
        label: format!("`{name}` reaches `{spawn}`, and whatever receives it can call it here"),
        fix: Some(format!("open the block around the code that passes it on:\n    using {block} {{ … }}")),
        why: Some(format!(
            "a function passed as a value runs wherever its receiver calls \
             it, so it needs the runtime where it's handed over. `{spawn}` \
             submits the task to the runtime the block installs, and \
             without one the call panics on the first task [conc.async/CC2]"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rask_ast::decl::{Decl, DeclKind, FnDecl};
    use rask_ast::expr::{Expr, ExprKind, SpawnTarget};
    use rask_ast::stmt::{Stmt, StmtKind, ForBinding};
    use rask_ast::{NodeId, Span};
    use std::collections::HashMap;

    fn sp() -> Span { Span::new(0, 0) }

    fn ident(name: &str) -> Expr {
        Expr { id: NodeId(0), kind: ExprKind::Ident(name.into()), span: sp() }
    }

    fn call(func_name: &str) -> Expr {
        Expr {
            id: NodeId(0),
            kind: ExprKind::Call {
                func: Box::new(ident(func_name)),
                args: vec![],
            },
            span: sp(),
        }
    }

    fn field_call(obj: &str, field: &str) -> Expr {
        Expr {
            id: NodeId(0),
            kind: ExprKind::Call {
                func: Box::new(Expr {
                    id: NodeId(0),
                    kind: ExprKind::Field {
                        object: Box::new(ident(obj)),
                        field: field.into(),
                        reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0)
                    },
                    span: sp(),
                }),
                args: vec![],
            },
            span: sp(),
        }
    }

    fn expr_stmt(e: Expr) -> Stmt {
        Stmt { id: NodeId(0), kind: StmtKind::Expr(e), span: sp() }
    }

    /// A task block, built the way the parser builds one.
    fn spawn_on(target: SpawnTarget, inner: Vec<Stmt>) -> Expr {
        let body = Expr {
            id: NodeId(0),
            kind: ExprKind::Closure {
                params: vec![],
                ret_ty: None,
                body: Box::new(Expr { id: NodeId(0), kind: ExprKind::Block(inner), span: sp() }),
            },
            span: sp(),
        };
        Expr {
            id: NodeId(0),
            kind: ExprKind::Spawn { target, receiver: None, args: Vec::new(), body: Box::new(body) },
            span: sp(),
        }
    }

    /// `ThreadPool.spawn { <inner> }` — the only place CW1 should fire.
    fn pool_spawn(inner: Vec<Stmt>) -> Expr {
        spawn_on(SpawnTarget::Pool, inner)
    }

    /// `spawn { <inner> }`.
    fn task_spawn(inner: Vec<Stmt>) -> Expr {
        spawn_on(SpawnTarget::Green, inner)
    }

    fn make_fn(name: &str, body: Vec<Stmt>) -> Decl {
        Decl {
            id: NodeId(0),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: name.into(),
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
                span: sp(),
                decl_start: sp().start, header: None,
            }),
            span: sp(),
        }
    }

    fn effects_with_io(name: &str) -> EffectMap {
        let mut m = HashMap::new();
        m.insert(name.into(), crate::Effects { blocks: true, ..Default::default() });
        m
    }

    /// Effect map that marks a function as blocking, and the program's
    /// `caller` as one that spawns, which makes the program concurrent.
    fn effects_with_io_concurrent(name: &str, caller: &str) -> EffectMap {
        let mut m = HashMap::new();
        m.insert(name.into(), crate::Effects { blocks: true, ..Default::default() });
        m.insert(caller.into(), crate::Effects { async_: true, ..Default::default() });
        m
    }

    #[test]
    fn cw1_io_in_pool_spawn_closure() {
        // using ThreadPool { ThreadPool.spawn { println() } }
        let body = vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "ThreadPool".into(),
                args: vec![],
                body: vec![expr_stmt(pool_spawn(vec![expr_stmt(call("println"))]))],
            },
            span: sp(),
        })];
        let decls = vec![make_fn("worker", body)];
        let effects = effects_with_io("println");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "comp.effects/CW1");
        assert!(warnings[0].message.contains("println"));
    }

    #[test]
    fn no_cw1_for_io_directly_in_using_threadpool_block() {
        // using ThreadPool { println() } — runs on the main thread, not a
        // pool worker, since it's never handed to ThreadPool.spawn (#590).
        let body = vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "ThreadPool".into(),
                args: vec![],
                body: vec![expr_stmt(call("println"))],
            },
            span: sp(),
        })];
        let decls = vec![make_fn("worker", body)];
        let effects = effects_with_io("println");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert!(warnings.is_empty(), "CW1 should not fire for IO outside a spawn closure");
    }

    #[test]
    fn cw2_io_in_loop_without_multitasking() {
        // for x in items { println() } — in a concurrent program
        let body = vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::For {
                label: None,
                binding: ForBinding::Single("x".into()),
                mutate: false,
                iter: ident("items"),
                body: vec![expr_stmt(call("println"))],
            },
            span: sp(),
        }];
        let decls = vec![make_fn("process", body)];
        let effects = effects_with_io_concurrent("println", "process");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "comp.effects/CW2");
    }

    /// #1892. A function that spawns runs inside its caller's runtime
    /// (conc.async/C6), so a loop in it isn't blocking a bare thread, and the
    /// runtime CW2 would add is a nested one C1 forbids.
    #[test]
    fn cw2_silent_in_a_function_that_spawns() {
        // func accept_all() { spawn { work() }; for x in items { println() } }
        let mut body = vec![expr_stmt(task_spawn(vec![expr_stmt(call("work"))]))];
        body.extend(loop_calling("println"));
        let decls = vec![make_fn("accept_all", body)];
        let effects = effects_with_io_concurrent("println", "accept_all");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert!(warnings.is_empty(), "no CW2 in a function that spawns: {:?}", warnings.iter().map(|w| &w.code).collect::<Vec<_>>());
    }

    /// tool.warnings/W13: `@allow(blocking_loop)` on the function silences CW2
    /// in it, and only in it.
    #[test]
    fn cw2_allowed_on_the_function() {
        let allow = rask_ast::attr::Attr {
            path: vec!["allow".into()],
            args: Some(vec![rask_ast::attr::AttrArg {
                label: None,
                value: rask_ast::attr::AttrValue::RuleName("blocking_loop".into()),
            }]),
            span: sp(),
            declared: None,
        };
        let mut quiet = make_fn("read_lines", loop_calling("println"));
        if let DeclKind::Fn(f) = &mut quiet.kind {
            f.attrs.push(allow);
        }
        let loud = make_fn("process", loop_calling("println"));
        let decls = vec![quiet, loud];
        let mut effects = effects_with_io_concurrent("println", "process");
        effects.insert("read_lines".into(), crate::Effects { async_: true, ..Default::default() });
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert_eq!(warnings.len(), 1, "only the function without the attribute warns");
    }

    /// The runtime a body installs for itself doesn't cover a loop outside it.
    #[test]
    fn cw2_still_fires_beside_a_runtime_the_body_installs() {
        // func f() { using Multitasking { spawn { work() } }; for x in items { println() } }
        let mut body = vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "Multitasking".into(),
                args: vec![],
                body: vec![expr_stmt(task_spawn(vec![expr_stmt(call("work"))]))],
            },
            span: sp(),
        })];
        body.extend(loop_calling("println"));
        let decls = vec![make_fn("f", body)];
        let effects = effects_with_io_concurrent("println", "f");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "comp.effects/CW2");
    }

    fn loop_calling(callee: &str) -> Vec<Stmt> {
        vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::For {
                label: None,
                binding: ForBinding::Single("x".into()),
                mutate: false,
                iter: ident("items"),
                body: vec![expr_stmt(call(callee))],
            },
            span: sp(),
        }]
    }

    fn effects_printing_concurrent(name: &str, caller: &str) -> EffectMap {
        let mut m = HashMap::new();
        m.insert(name.into(), crate::Effects { prints: true, ..Default::default() });
        m.insert(caller.into(), crate::Effects { async_: true, ..Default::default() });
        m
    }

    #[test]
    fn cw2_leaves_printing_out_by_default() {
        // A spawning program's `for x in items { println() }` warned on every
        // print, and package_manager carried eight of them on every run.
        let decls = vec![make_fn("process", loop_calling("println"))];
        let effects = effects_printing_concurrent("println", "process");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert!(warnings.is_empty(), "{:?}", warnings);
    }

    #[test]
    fn warn_blocking_print_counts_printing_for_cw2() {
        let decls = vec![make_fn("process", loop_calling("println"))];
        let effects = effects_printing_concurrent("println", "process");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), true);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "comp.effects/CW2");
    }

    #[test]
    fn cw1_still_counts_printing() {
        let body = vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "ThreadPool".into(),
                args: vec![],
                body: vec![expr_stmt(pool_spawn(vec![expr_stmt(call("println"))]))],
            },
            span: sp(),
        })];
        let mut effects = HashMap::new();
        effects.insert("println".into(), crate::Effects { prints: true, ..Default::default() });
        let warnings = detect(&[make_fn("worker", body)], &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "comp.effects/CW1");
    }

    #[test]
    fn no_cw2_in_single_threaded_program() {
        // for x in items { println() } — no concurrency in the program
        let body = vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::For {
                label: None,
                binding: ForBinding::Single("x".into()),
                mutate: false,
                iter: ident("items"),
                body: vec![expr_stmt(call("println"))],
            },
            span: sp(),
        }];
        let decls = vec![make_fn("process", body)];
        let effects = effects_with_io("println"); // no async_ effect anywhere
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert!(warnings.is_empty(), "CW2 should not fire in single-threaded programs");
    }

    #[test]
    fn no_cw2_with_multitasking_context() {
        // using Multitasking { for x in items { println() } } — concurrent program
        let loop_body = vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::For {
                label: None,
                binding: ForBinding::Single("x".into()),
                mutate: false,
                iter: ident("items"),
                body: vec![expr_stmt(call("println"))],
            },
            span: sp(),
        }];
        let body = vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "Multitasking".into(),
                args: vec![],
                body: loop_body,
            },
            span: sp(),
        })];
        let decls = vec![make_fn("process", body)];
        let effects = effects_with_io_concurrent("println", "process");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert!(warnings.is_empty(), "No CW2 inside Multitasking context");
    }

    #[test]
    fn no_warning_for_pure_call_in_loop() {
        let body = vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::For {
                label: None,
                binding: ForBinding::Single("x".into()),
                mutate: false,
                iter: ident("items"),
                body: vec![expr_stmt(call("add"))],
            },
            span: sp(),
        }];
        let decls = vec![make_fn("process", body)];
        let effects = HashMap::new(); // add has no effects
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert!(warnings.is_empty());
    }

    #[test]
    fn cw1_with_file_read() {
        let body = vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "ThreadPool".into(),
                args: vec![],
                body: vec![expr_stmt(pool_spawn(vec![expr_stmt(field_call("fs", "read_text"))]))],
            },
            span: sp(),
        })];
        let decls = vec![make_fn("bad", body)];
        let effects = effects_with_io("fs.read_text");
        let warnings = detect(&decls, &effects, &HashSet::new(), &Default::default(), &Default::default(), false);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "comp.effects/CW1");
    }
    /// rask-lang/rask#1263. `serve_client` loops on I/O and nothing but a
    /// `spawn` closure calls it, so the runtime is already installed when that
    /// loop runs. CW2 told its author to install a second one, which segfaults
    /// (#524). Uses the real pipeline, because the answer comes from the call
    /// graph rather than from anything visible in `serve_client` itself.
    #[test]
    fn cw2_silent_in_a_function_only_a_spawn_reaches() {
        // func serve_client() { loop { File.read() } }
        // func main() { using Multitasking { spawn { serve_client() } } }
        let handler = make_fn("serve_client", vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::Loop { label: None, body: vec![expr_stmt(field_call("fs", "read_text"))] },
            span: sp(),
        }]);
        let main = make_fn("main", vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "Multitasking".into(),
                args: vec![],
                body: vec![expr_stmt(task_spawn(vec![expr_stmt(call("serve_client"))]))],
            },
            span: sp(),
        })]);

        let warnings = crate::infer_effects(&[handler, main], &rask_stdlib::StubRegistry::typecheck_decls(&rask_stdlib::Reach::everything()), &Default::default(), &Default::default(), &[]).warnings;
        assert!(
            warnings.iter().all(|w| w.code != "comp.effects/CW2"),
            "CW2 fired inside a spawn-only function: {:?}",
            warnings.iter().map(|w| &w.message).collect::<Vec<_>>(),
        );
    }

    /// The other half of #1263: the same loop, reached the ordinary way, still
    /// warns. Without this the fix could be "delete CW2" and pass.
    #[test]
    fn cw2_still_fires_when_a_plain_call_reaches_the_loop() {
        let handler = make_fn("serve_client", vec![Stmt {
            id: NodeId(0),
            kind: StmtKind::Loop { label: None, body: vec![expr_stmt(field_call("fs", "read_text"))] },
            span: sp(),
        }]);
        let main = make_fn("main", vec![
            expr_stmt(call("serve_client")),
            expr_stmt(task_spawn(vec![])),
        ]);

        let warnings = crate::infer_effects(&[handler, main], &rask_stdlib::StubRegistry::typecheck_decls(&rask_stdlib::Reach::everything()), &Default::default(), &Default::default(), &[]).warnings;
        assert!(
            warnings.iter().any(|w| w.code == "comp.effects/CW2"),
            "CW2 should still fire when the loop is reachable without a runtime",
        );
    }

    /// Divide-and-conquer: `func tree() { spawn { tree() } }`. The
    /// recursive call runs inside a task, which only exists under a runtime,
    /// so it can't be missing one. It used to be E0353.
    #[test]
    fn no_cc2_for_a_call_inside_a_spawned_closure() {
        let tree = make_fn("tree", vec![expr_stmt(task_spawn(vec![expr_stmt(call("tree"))]))]);
        let main = make_fn("main", vec![expr_stmt(Expr {
            id: NodeId(0),
            kind: ExprKind::UsingBlock {
                name: "Multitasking".into(),
                args: vec![],
                body: vec![expr_stmt(call("tree"))],
            },
            span: sp(),
        })]);
        let warnings = crate::infer_effects(&[tree, main], &rask_stdlib::StubRegistry::typecheck_decls(&rask_stdlib::Reach::everything()), &Default::default(), &Default::default(), &[]).warnings;
        assert!(
            warnings.iter().all(|w| w.code != "E0353"),
            "E0353 fired inside a spawned closure: {:?}",
            warnings.iter().map(|w| &w.message).collect::<Vec<_>>(),
        );
    }

    /// The same function called outside any scope is still E0353 — the spawned
    /// closure doesn't lend its runtime to the call that starts it.
    #[test]
    fn cc2_still_fires_for_the_call_that_starts_the_tree() {
        let tree = make_fn("tree", vec![expr_stmt(task_spawn(vec![expr_stmt(call("tree"))]))]);
        let main = make_fn("main", vec![expr_stmt(call("tree"))]);
        let warnings = crate::infer_effects(&[tree, main], &rask_stdlib::StubRegistry::typecheck_decls(&rask_stdlib::Reach::everything()), &Default::default(), &Default::default(), &[]).warnings;
        assert_eq!(warnings.iter().filter(|w| w.code == "E0353").count(), 1);
    }
}
