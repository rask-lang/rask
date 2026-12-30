// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The build configuration (`cfg`) and the pass that puts it into the program
//! before name resolution.

use rask_ast::decl::Decl;
use rask_ast::expr::{BinOp, Expr, ExprKind, Pattern, PatternKind, UnaryOp};
use rask_ast::stmt::{Stmt, StmtKind};

// ============================================================================
// Build Configuration (CT11-CT16)
// ============================================================================

/// Build configuration for conditional compilation.
///
/// Provides `cfg.os`, `cfg.arch`, `cfg.env`, `cfg.profile`, `cfg.debug`,
/// and `cfg.features` for use in `comptime if` blocks.
#[derive(Debug, Clone)]
pub struct CfgConfig {
    pub os: String,
    pub arch: String,
    pub env: String,
    pub profile: String,
    /// The profile's chain ends at `debug` (`struct.build/PR3`).
    pub debug: bool,
    pub features: Vec<String>,
}

impl CfgConfig {
    /// Detect from the current host platform.
    pub fn from_host(profile: &rask_ast::Profile, features: Vec<String>) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            env: detect_env(),
            profile: profile.name.clone(),
            debug: !profile.release,
            features,
        }
    }

    /// For a cross target, from facts already worked out from its name.
    ///
    /// The name itself isn't read here: splitting `aarch64-apple-darwin` on '-'
    /// gave `cfg.os == "apple"` (#1315). The table that knows what a target name
    /// means is `rask_codegen::targets`; the caller reads it and hands over the
    /// answer. The spellings match `from_host`'s: `"macos"`, `"linux"`,
    /// `"x86_64"`, `"gnu"`.
    pub fn for_target(arch: &str, os: &str, env: &str, profile: &rask_ast::Profile, features: Vec<String>) -> Self {
        Self {
            arch: arch.to_string(),
            os: os.to_string(),
            env: env.to_string(),
            profile: profile.name.clone(),
            debug: !profile.release,
            features,
        }
    }

    /// The machine this configuration is for: how wide a pointer is, whether
    /// C's `char` is signed. Read from the same arch string `cfg.arch` shows a
    /// Rask program, so the width and the `cfg` values can't describe two
    /// machines.
    pub fn target(&self) -> rask_ast::Target {
        rask_ast::Target::for_arch(&self.arch)
    }
}

fn detect_env() -> String {
    if cfg!(target_env = "musl") {
        "musl".to_string()
    } else if cfg!(target_env = "msvc") {
        "msvc".to_string()
    } else if cfg!(target_os = "linux") {
        "gnu".to_string()
    } else {
        "unknown".to_string()
    }
}

// ============================================================================
// Conditional Compilation (CC1, CT11-CT16)
// ============================================================================

/// Put the build configuration into the program, before name resolution.
///
/// `cfg` exists only at compile time, so nothing after this pass sees it.
/// Inside a `comptime` block or expression, each `cfg` fact becomes the literal
/// it stands for: `cfg.os` a string, `cfg.debug` a bool, and
/// `cfg.features.contains("x")` a bool. A `comptime if` whose condition then
/// folds to a constant is replaced by the branch it takes, so the other
/// branch is never resolved or checked.
///
/// The warnings are about the source, which holds every target's branch, so
/// what was folded comes back for them to read.
pub fn apply_cfg(decls: &mut [Decl], cfg: &CfgConfig) -> CfgFolds {
    let mut apply = ApplyCfg { cfg, folds: CfgFolds::default() };
    rask_ast::rewrite::rewrite_decls(decls, &mut apply);
    apply.folds
}

/// What `apply_cfg` folded away.
#[derive(Debug, Clone, Default)]
pub struct CfgFolds {
    /// Each `comptime if` replaced by the branch it took. That branch leaving
    /// the function doesn't make the code after the `comptime if` dead: on
    /// another target the branch isn't there.
    pub taken: Vec<rask_ast::Span>,
    /// The names written in branches this target dropped, each a dotted name's
    /// first segment: what an import would bind. An import used only for
    /// another target is still used.
    pub dropped_names: Vec<(String, rask_ast::Span)>,
}

impl CfgFolds {
    /// Whether `inner` was folded in from a taken branch of the `comptime if`
    /// that `outer` isn't part of.
    pub fn taken_without(&self, inner: rask_ast::Span, outer: rask_ast::Span) -> bool {
        self.taken.iter().any(|t| within(inner, *t) && !within(outer, *t))
    }
}

fn within(inner: rask_ast::Span, outer: rask_ast::Span) -> bool {
    inner.file_id == outer.file_id && outer.start <= inner.start && inner.end <= outer.end
}

/// Finds the `comptime` blocks and expressions, wherever they are.
struct ApplyCfg<'a> {
    cfg: &'a CfgConfig,
    folds: CfgFolds,
}

impl ApplyCfg<'_> {
    /// The branch a folded `comptime` body takes, noting what it took and
    /// dropped.
    /// The taken branch of a `comptime if` whose condition is constant once
    /// `cfg` is folded in.
    fn fold(&mut self, if_expr: &mut Expr, span: rask_ast::Span) -> Option<Vec<Stmt>> {
        fold_cfg(if_expr, self.cfg);
        let (taken, mut dropped) = taken_branch(if_expr)?;
        self.folds.taken.push(span);
        if let Some(dropped) = &mut dropped {
            let at = dropped.span;
            rask_ast::rewrite::rewrite_expr(dropped, &mut Names { at, found: &mut self.folds.dropped_names });
        }
        Some(taken)
    }
}

impl rask_ast::rewrite::Rewrite for ApplyCfg<'_> {
    fn body(&mut self, stmts: &mut Vec<Stmt>) {
        let mut i = 0;
        while i < stmts.len() {
            let span = stmts[i].span;
            match &mut stmts[i].kind {
                StmtKind::ComptimeIf(if_expr) => {
                    if let Some(taken) = self.fold(if_expr, span) {
                        // The taken branch is ordinary code in the enclosing
                        // scope; the walk continues into it from here.
                        stmts.splice(i..=i, taken);
                        continue;
                    }
                }
                StmtKind::Comptime(body) => fold_cfg_body(body, self.cfg),
                _ => {}
            }
            i += 1;
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        let span = expr.span;
        if let ExprKind::Comptime { body } = &mut expr.kind {
            if let [Stmt { kind: StmtKind::ComptimeIf(if_expr), .. }] = body.as_mut_slice() {
                if let Some(taken) = self.fold(if_expr, span) {
                    expr.kind = ExprKind::Block(taken);
                }
            } else {
                fold_cfg_body(body, self.cfg);
            }
        }
    }
}

/// Collects the names code refers to, by their first segment, each at the
/// span of the branch it was written in.
struct Names<'a> {
    at: rask_ast::Span,
    found: &'a mut Vec<(String, rask_ast::Span)>,
}

impl Names<'_> {
    fn push(&mut self, name: &str) {
        let root = name.split('.').next().unwrap_or(name);
        self.found.push((root.to_string(), self.at));
    }
}

impl rask_ast::rewrite::Rewrite for Names<'_> {
    fn expr(&mut self, e: &mut Expr) {
        match &e.kind {
            ExprKind::Ident(name)
            | ExprKind::GenericName { name, .. }
            | ExprKind::StructLit { name, .. } => self.push(name),
            _ => {}
        }
    }
    fn pattern(&mut self, p: &mut Pattern) {
        match &p.kind {
            PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. } => self.push(name),
            _ => {}
        }
    }
    fn ty(&mut self, t: &mut rask_ast::ty::TypeExpr) {
        let mut roots = Vec::new();
        t.walk_paths(&mut |path| roots.push(path[0].clone()));
        for root in roots {
            self.push(&root);
        }
    }
}

/// Replace every `cfg` read in a `comptime` block with its literal.
fn fold_cfg_body(body: &mut Vec<Stmt>, cfg: &CfgConfig) {
    for stmt in body {
        rask_ast::rewrite::rewrite_stmt(stmt, &mut FoldCfg(cfg));
    }
}

/// Replace every `cfg` read in a `comptime if` with its literal.
fn fold_cfg(if_expr: &mut Expr, cfg: &CfgConfig) {
    rask_ast::rewrite::rewrite_expr(if_expr, &mut FoldCfg(cfg));
}

struct FoldCfg<'a>(&'a CfgConfig);

impl rask_ast::rewrite::Rewrite for FoldCfg<'_> {
    fn expr(&mut self, e: &mut Expr) {
        if let Some(lit) = cfg_literal(e, self.0) {
            e.kind = lit;
        }
    }
}

/// The literal a `cfg` read stands for, if this expression is one.
fn cfg_literal(expr: &Expr, cfg: &CfgConfig) -> Option<ExprKind> {
    match &expr.kind {
        ExprKind::Field { object, field, .. } if is_cfg(object) => match field.as_str() {
            "os" => Some(ExprKind::String(cfg.os.clone())),
            "arch" => Some(ExprKind::String(cfg.arch.clone())),
            "env" => Some(ExprKind::String(cfg.env.clone())),
            "profile" => Some(ExprKind::String(cfg.profile.clone())),
            "debug" => Some(ExprKind::Bool(cfg.debug)),
            _ => None,
        },
        // CT16: `cfg.features` is a set, and asking it about one name is the
        // only thing a program does with it.
        ExprKind::MethodCall { object, method, args, .. } if method == "contains" => {
            let ExprKind::Field { object: base, field, .. } = &object.kind else { return None };
            if field != "features" || !is_cfg(base) {
                return None;
            }
            let [arg] = args.as_slice() else { return None };
            let ExprKind::String(name) = &arg.expr.kind else { return None };
            Some(ExprKind::Bool(cfg.features.iter().any(|f| f == name)))
        }
        _ => None,
    }
}

fn is_cfg(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Ident(n) if n == "cfg")
}

/// The statements a `comptime if` takes, and the branch it drops, when its
/// condition is a constant once `cfg` has been folded in. `None` leaves it to
/// comptime evaluation.
fn taken_branch(inner: &Expr) -> Option<(Vec<Stmt>, Option<Expr>)> {
    let ExprKind::If { cond, then_branch, else_branch, .. } = &inner.kind else { return None };
    let then_branch = Some(then_branch.as_ref());
    let else_branch = else_branch.as_deref();
    let (branch, dropped) =
        if const_bool(cond)? { (then_branch, else_branch) } else { (else_branch, then_branch) };
    let taken = match branch.map(|b| &b.kind) {
        Some(ExprKind::Block(body)) => body.clone(),
        Some(_) => return None,
        None => Vec::new(),
    };
    Some((taken, dropped.cloned()))
}

/// A condition built from literals: `true`, `"linux" == "linux"`, `!`, `&&`,
/// `||`. Runs before desugaring, so `==` is still a binary operator.
fn const_bool(expr: &Expr) -> Option<bool> {
    match &expr.kind {
        ExprKind::Bool(b) => Some(*b),
        ExprKind::Unary { op: UnaryOp::Not, operand } => Some(!const_bool(operand)?),
        ExprKind::Binary { op, left, right } => match op {
            BinOp::And => Some(const_bool(left)? && const_bool(right)?),
            BinOp::Or => Some(const_bool(left)? || const_bool(right)?),
            BinOp::Eq | BinOp::Ne => {
                let same = match (&left.kind, &right.kind) {
                    (ExprKind::String(a), ExprKind::String(b)) => a == b,
                    _ => const_bool(left)? == const_bool(right)?,
                };
                Some(if *op == BinOp::Eq { same } else { !same })
            }
            _ => None,
        },
        _ => None,
    }
}
