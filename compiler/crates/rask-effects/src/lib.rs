// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Effect tracking for Rask (comp.effects).
//!
//! Infers what each function does beyond computing its result, via
//! transitive call graph analysis. Effects are metadata — visible through IDE
//! ghost text and linter warnings, not enforced in the type system.
//!
//! Categories (FX1):
//! - Blocks: the thread can park until something outside it happens — a
//!   syscall, `sleep`, a channel op, a `join`
//! - External: reads or changes state outside the program without blocking —
//!   the clock, the environment, the process
//! - Async: spawns a task
//! - Mutation: changes a collection's size (Grow/Shrink)
//!
//! The stdlib's bodies are inferred like the program's, so only the natives at
//! the bottom say anything themselves (`@blocks`, `@ambient`), and an
//! `extern` C function is assumed to do both unless it says `@ambient`
//! (outside state, never waits) or `@memory_only` (neither).
//!
//! Run after type checking. No AST modifications — annotation only.

pub mod comptime_purity;
pub mod infer;
pub mod sources;
pub mod warnings;

use std::collections::HashMap;

use rask_ast::{NodeId, Span};
use rask_ast::decl::Decl;
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::ty::TypeExpr;

/// Effect mask per function (FX1, EF1).
///
/// `grow` and `shrink` replace the old single `mutation` flag (EF1 split).
/// `mutation()` is a convenience that returns true if either is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Effects {
    /// Can park the thread until something outside it happens.
    pub blocks: bool,
    /// Writes to stdout or stderr. Blocks only when the reader stops reading.
    pub prints: bool,
    /// Reads or changes state nobody passed in: the clock, the environment,
    /// the process. Doesn't wait.
    pub ambient: bool,
    /// Spawns a task.
    pub async_: bool,
    /// Grow effect: pool.insert, pool.alloc (EF1).
    pub grow: bool,
    /// Shrink effect: remove, clear, drain (EF1).
    pub shrink: bool,
    /// CC2: the runtimes this function needs open at the call site. Set when
    /// the function, or something it calls outside a block of its own,
    /// reaches `spawn` or `ThreadPool.spawn`. Propagated along unguarded-call
    /// edges only, not the regular call graph.
    pub needs_runtime: Runtimes,
    /// Runs C code: an extern, or a C macro that reads memory or calls C.
    /// Only the compiled program can, so it's outside comptime (CT7). Not
    /// an effect in PU1's sense: `strlen` is pure and still C.
    pub c_code: bool,
}

impl Effects {
    /// PU1: A function is pure if it has no effects.
    pub fn is_pure(&self) -> bool {
        !self.can_block() && !self.ambient && !self.async_ && !self.grow && !self.shrink
    }

    /// Can park the thread, terminal output included.
    pub fn can_block(&self) -> bool {
        self.blocks || self.prints
    }

    /// Whether this function performs structural pool mutations.
    pub fn mutation(&self) -> bool {
        self.grow || self.shrink
    }

    /// Merge another effect set into this one.
    pub fn union(&mut self, other: Effects) {
        self.blocks |= other.blocks;
        self.prints |= other.prints;
        self.ambient |= other.ambient;
        self.async_ |= other.async_;
        self.grow |= other.grow;
        self.shrink |= other.shrink;
        self.c_code |= other.c_code;
    }

    /// Ghost text label for IDE display (IDE1): `[pure]`, or the effects
    /// present, in a fixed order.
    pub fn label(&self) -> String {
        let parts: Vec<&str> = [
            (self.can_block(), "blocks"),
            (self.ambient, "ambient"),
            (self.async_, "async"),
            (self.mutation(), "mutation"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        if parts.is_empty() {
            "[pure]".to_string()
        } else {
            format!("[{}]", parts.join(", "))
        }
    }
}

/// The two runtimes a block installs: `using Multitasking` for `spawn`,
/// `using ThreadPool` for `ThreadPool.spawn` (conc.async/S1, S2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Runtimes {
    pub multitasking: bool,
    pub pool: bool,
}

impl Runtimes {
    pub const NONE: Runtimes = Runtimes { multitasking: false, pool: false };
    pub const MULTITASKING: Runtimes = Runtimes { multitasking: true, pool: false };
    pub const POOL: Runtimes = Runtimes { multitasking: false, pool: true };

    pub fn any(self) -> bool {
        self.multitasking || self.pool
    }

    /// What `self` needs that `held` doesn't install.
    pub fn missing_from(self, held: Runtimes) -> Runtimes {
        Runtimes { multitasking: self.multitasking && !held.multitasking, pool: self.pool && !held.pool }
    }

    /// The runtime a `using` block of this name installs.
    pub fn of_block(name: &str) -> Runtimes {
        match name {
            "Multitasking" => Runtimes::MULTITASKING,
            "ThreadPool" => Runtimes::POOL,
            _ => Runtimes::NONE,
        }
    }
}

impl std::ops::BitOr for Runtimes {
    type Output = Runtimes;
    fn bitor(self, o: Runtimes) -> Runtimes {
        Runtimes { multitasking: self.multitasking || o.multitasking, pool: self.pool || o.pool }
    }
}

impl std::ops::BitOrAssign for Runtimes {
    fn bitor_assign(&mut self, o: Runtimes) {
        *self = *self | o;
    }
}

/// Per-function effect results keyed by qualified function name.
pub type EffectMap = HashMap<String, Effects>;

/// The functions each function calls directly, by the same names as
/// `EffectMap`. What says which callee an effect came through.
pub type CallGraph = HashMap<String, std::collections::HashSet<String>>;

/// Effect inference's answer for a program.
#[derive(Debug, Clone, Default)]
pub struct EffectReport {
    pub effects: EffectMap,
    pub warnings: Vec<EffectWarning>,
    pub calls: CallGraph,
    /// The calls that can park the thread: the function each reaches, or a
    /// function handed to it by name, can block (`Effects::can_block`). Only
    /// functions known by name count, so a call through a closure value is
    /// never in it.
    pub pausing_calls: std::collections::HashSet<rask_ast::NodeId>,
}

/// CC2 through a type parameter (comp.effects/INF1). Per generic function, the
/// methods it calls on a type parameter, each with the runtimes no block
/// installs around that call. Whether the body spawns depends on the type a
/// call picks, so the answer is worked out per call, not per function.
pub type ParamNeeds = HashMap<String, HashMap<(String, String), Runtimes>>;

/// A warning or error from effect analysis (CW1, CW2, CC1, CC2).
#[derive(Debug, Clone)]
pub struct EffectWarning {
    /// Spec rule: "comp.effects/CW1", "comp.effects/CW2", "conc.async/CC2".
    pub code: &'static str,
    pub message: String,
    /// Location of the problematic call site.
    pub span: Span,
    /// Name of the function that introduces the effect.
    pub callee_name: String,
    /// True if this should be reported as an error (CC1, CC2), false for
    /// warnings (CW1, CW2).
    pub is_error: bool,
    /// What the caret under `span` says.
    pub label: String,
    /// The fix, as code where there is one to show.
    pub fix: Option<String>,
    /// Why the rule exists — not a restatement of the message.
    pub why: Option<String>,
}

pub use rask_ast::decl::CallTargets;

/// The checker's reading of each C macro's body, by the extern's `Decl` id.
pub type CMacros = HashMap<rask_ast::NodeId, rask_ast::decl::CMacroBody>;

/// Run effect inference on a program and the stdlib it was checked with.
///
/// The stdlib's bodies are inferred too, so a call into it carries what the
/// body does; warnings (CW1/CW2) are only about the program's own code.
/// Returns the per-function effect map, the call graph and those warnings. Call after type
/// checking, with what it resolved — no AST modifications. `warn` is the opt-in
/// warnings the command line turned on.
pub fn infer_effects(
    program: &[Decl],
    stdlib: &[Decl],
    targets: &CallTargets,
    c_macros: &CMacros,
    warn: &[String],
) -> EffectReport {
    let inferred = infer::infer_with_reach(program, stdlib, targets, c_macros);
    let warn_prints = warn.iter().any(|w| w == "blocking_print");
    let warnings = warnings::detect(
        program,
        &inferred.effects,
        &inferred.runtime_only,
        &inferred.param_needs,
        targets,
        warn_prints,
    );
    EffectReport { effects: inferred.effects, warnings, calls: inferred.calls, pausing_calls: inferred.pausing_calls }
}

/// The effect-map key of every function the declarations hold, the way
/// inference files them.
pub(crate) fn decl_keys(decls: &[Decl]) -> Vec<String> {
    use rask_ast::decl::DeclKind;
    let mut keys = Vec::new();
    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => keys.push(f.name.clone()),
            DeclKind::Struct(s) => keys.extend(s.methods.iter().map(|m| format!("{}.{}", s.name, m.name))),
            DeclKind::Enum(e) => keys.extend(e.methods.iter().map(|m| format!("{}.{}", e.name, m.name))),
            DeclKind::Impl(i) => keys.extend(i.methods.iter().map(|m| method_key(&i.target_ty, &m.name))),
            DeclKind::Interface(t) => keys.extend(t.methods.iter().map(|m| format!("{}.{}", t.name, m.name))),
            DeclKind::Test(t) => keys.push(format!("test {:?}", t.name)),
            DeclKind::Benchmark(b) => keys.push(format!("benchmark {:?}", b.name)),
            _ => {}
        }
    }
    keys
}

/// The `h.join()` calls that join a pooled task borrowing its frame
/// (conc.async/B1). The join runs the task itself if no worker has started it
/// (B6), so what the join does is what the task does, and the task's body is
/// already counted where it is spawned. A green task's or a thread's join
/// still waits.
pub(crate) fn borrowing_joins(decls: &[Decl]) -> std::collections::HashSet<rask_ast::NodeId> {
    use rask_ast::decl::DeclKind;
    let mut out = std::collections::HashSet::new();
    let mut add = |body: &[rask_ast::stmt::Stmt]| {
        out.extend(
            rask_ast::tasks::all_windows(body)
                .iter()
                .filter(|w| matches!(w.spawn.kind, rask_ast::expr::ExprKind::Spawn { target: rask_ast::expr::SpawnTarget::Pool, .. }))
                .flat_map(|w| std::iter::once(w.join_call.id).chain(w.cancels.iter().map(|c| c.id))),
        );
    };
    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => add(&f.body),
            DeclKind::Struct(s) => s.methods.iter().for_each(|m| add(&m.body)),
            DeclKind::Enum(e) => e.methods.iter().for_each(|m| add(&m.body)),
            DeclKind::Impl(i) => i.methods.iter().for_each(|m| add(&m.body)),
            DeclKind::Interface(t) => t.methods.iter().for_each(|m| add(&m.body)),
            DeclKind::Test(t) => add(&t.body),
            DeclKind::Benchmark(b) => add(&b.body),
            _ => {}
        }
    }
    out
}

/// The effect-map key for a method declared in `extend Target`.
pub(crate) fn method_key(target: &TypeExpr, method: &str) -> String {
    let ty = target.name().unwrap_or_else(|| target.to_string());
    format!("{ty}.{method}")
}

/// The names a method call counts as calling.
///
/// The checker's `Type.method` when it resolved the call. A call it didn't
/// resolve falls back to how it's spelled: `recv.method` plus the bare
/// method name. Spelling alone classed `t.join()` by the variable `t`, so a
/// call through any variable missed every `Type.method` source (#1418). The
/// spelled form goes through the imports, so `f.exists` under `import fs as f`
/// is `fs.exists`.
pub(crate) fn method_callees(
    call: NodeId,
    object: &Expr,
    method: &str,
    targets: &CallTargets,
    imports: &sources::ImportedNames,
) -> Vec<String> {
    if let Some(name) = resolved_method(call, targets) {
        return vec![name];
    }
    let mut names = Vec::new();
    if let Some(recv) = object.name() {
        names.push(imports.qualify(&format!("{recv}.{method}")));
    }
    names.push(method.to_string());
    names
}

/// The method a call reaches, when the checker resolved it.
pub(crate) fn resolved_method(call: NodeId, targets: &CallTargets) -> Option<String> {
    targets.methods.get(&call).map(|t| t.name.clone())
}

/// The function a call `func(args)` counts as calling: its name or dotted
/// path, read through the imports (`exists` is `fs.exists` only where the file
/// imported it). A call through a local binding calls whatever value it holds,
/// so it names no function even when a function shares the binding's name.
pub(crate) fn free_callee(
    call: NodeId,
    func: &Expr,
    targets: &CallTargets,
    imports: &sources::ImportedNames,
) -> Option<String> {
    if targets.value_calls.contains(&call) {
        return None;
    }
    Some(imports.qualify(&spelled(func)?))
}

/// The function an expression names, called or not.
///
/// A function handed on as a value runs wherever its receiver calls it, and
/// nothing here follows it there, so naming it counts as reaching it at that
/// point: `apply(work)` needs what `work` needs.
pub(crate) fn function_ref(
    expr: &Expr,
    targets: &CallTargets,
    imports: &sources::ImportedNames,
) -> Option<String> {
    if !targets.function_refs.contains(&expr.id) {
        return None;
    }
    Some(imports.qualify(&spelled(expr)?))
}

fn spelled(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(n) | ExprKind::GenericName { name: n, .. } => Some(n.clone()),
        ExprKind::Field { object, field, .. } => Some(format!("{}.{}", spelled(object)?, field)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_union() {
        let mut a = Effects { blocks: true, ..Default::default() };
        let b = Effects { ambient: true, async_: true, grow: true, shrink: true, ..Default::default() };
        a.union(b);
        assert!(a.blocks);
        assert!(a.ambient);
        assert!(a.async_);
        assert!(a.grow);
        assert!(a.shrink);
    }

    #[test]
    fn pure_detection() {
        assert!(Effects::default().is_pure());
        assert!(!Effects { blocks: true, ..Default::default() }.is_pure());
        assert!(!Effects { ambient: true, ..Default::default() }.is_pure());
        assert!(!Effects { grow: true, ..Default::default() }.is_pure());
    }

    #[test]
    fn mutation_convenience() {
        assert!(!Effects::default().mutation());
        assert!(Effects { grow: true, ..Default::default() }.mutation());
        assert!(Effects { shrink: true, ..Default::default() }.mutation());
    }

    #[test]
    fn label_format() {
        assert_eq!(Effects::default().label(), "[pure]");
        assert_eq!(Effects { blocks: true, ..Default::default() }.label(), "[blocks]");
        assert_eq!(Effects { blocks: true, async_: true, ..Default::default() }.label(), "[blocks, async]");
        assert_eq!(Effects { grow: true, ..Default::default() }.label(), "[mutation]");
        assert_eq!(Effects { ambient: true, shrink: true, ..Default::default() }.label(), "[ambient, mutation]");
    }
}
