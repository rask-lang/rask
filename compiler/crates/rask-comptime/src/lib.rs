// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Compile-time execution for Rask.
//!
//! Evaluates `comptime` blocks and functions at compile time.
//! Subject to restrictions: no I/O, no pools, no concurrency.

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{BinOp, Expr, ExprKind, Pattern, PatternKind, UnaryOp};
use rask_ast::stmt::{ForBinding, Stmt, StmtKind};
use std::collections::HashMap;
use thiserror::Error;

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
    pub features: Vec<String>,
}

impl CfgConfig {
    /// Detect from the current host platform.
    pub fn from_host(profile: &str, features: Vec<String>) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            env: detect_env(),
            profile: profile.to_string(),
            features,
        }
    }

    /// For a cross target, from facts already worked out from its name.
    ///
    /// The name itself isn't read here: splitting `aarch64-apple-darwin` on '-'
    /// gave `cfg.os == "apple"` (#1315). The table that knows what a target name
    /// means is `rask_codegen::targets`, which this crate can't depend on, so
    /// the caller reads it and hands over the answer. The spellings match
    /// `from_host`'s: `"macos"`, `"linux"`, `"x86_64"`, `"gnu"`.
    pub fn for_target(arch: &str, os: &str, env: &str, profile: &str, features: Vec<String>) -> Self {
        Self {
            arch: arch.to_string(),
            os: os.to_string(),
            env: env.to_string(),
            profile: profile.to_string(),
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

    /// Convert to a `ComptimeValue::Struct` for injection into the comptime environment.
    pub fn to_comptime_value(&self) -> ComptimeValue {
        let mut fields = HashMap::new();
        fields.insert("os".to_string(), ComptimeValue::String(self.os.clone()));
        fields.insert("arch".to_string(), ComptimeValue::String(self.arch.clone()));
        fields.insert("env".to_string(), ComptimeValue::String(self.env.clone()));
        fields.insert("profile".to_string(), ComptimeValue::String(self.profile.clone()));
        fields.insert("debug".to_string(), ComptimeValue::Bool(self.profile == "debug"));
        fields.insert(
            "features".to_string(),
            ComptimeValue::Array(
                self.features.iter().map(|f| ComptimeValue::String(f.clone())).collect(),
            ),
        );
        ComptimeValue::Struct {
            name: "Cfg".to_string(),
            fields,
        }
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
    fn fold(&mut self, body: &mut Vec<Stmt>, span: rask_ast::Span) -> Option<Vec<Stmt>> {
        fold_cfg(body, self.cfg);
        let (taken, mut dropped) = taken_branch(body)?;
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
            if let StmtKind::Comptime(body) = &mut stmts[i].kind {
                if let Some(taken) = self.fold(body, span) {
                    // The taken branch is ordinary code in the enclosing
                    // scope; the walk continues into it from here.
                    stmts.splice(i..=i, taken);
                    continue;
                }
            }
            i += 1;
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        let span = expr.span;
        if let ExprKind::Comptime { body } = &mut expr.kind {
            if let Some(taken) = self.fold(body, span) {
                expr.kind = ExprKind::Block(taken);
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

/// Replace every `cfg` read in a `comptime` body with its literal.
fn fold_cfg(body: &mut Vec<Stmt>, cfg: &CfgConfig) {
    struct Fold<'a>(&'a CfgConfig);
    impl rask_ast::rewrite::Rewrite for Fold<'_> {
        fn expr(&mut self, e: &mut Expr) {
            if let Some(lit) = cfg_literal(e, self.0) {
                e.kind = lit;
            }
        }
    }
    rask_ast::rewrite::rewrite_body(body, &mut Fold(cfg));
}

/// The literal a `cfg` read stands for, if this expression is one.
fn cfg_literal(expr: &Expr, cfg: &CfgConfig) -> Option<ExprKind> {
    match &expr.kind {
        ExprKind::Field { object, field } if is_cfg(object) => match field.as_str() {
            "os" => Some(ExprKind::String(cfg.os.clone())),
            "arch" => Some(ExprKind::String(cfg.arch.clone())),
            "env" => Some(ExprKind::String(cfg.env.clone())),
            "profile" => Some(ExprKind::String(cfg.profile.clone())),
            "debug" => Some(ExprKind::Bool(cfg.profile == "debug")),
            _ => None,
        },
        // CT16: `cfg.features` is a set, and asking it about one name is the
        // only thing a program does with it.
        ExprKind::MethodCall { object, method, args, .. } if method == "contains" => {
            let ExprKind::Field { object: base, field } = &object.kind else { return None };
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
fn taken_branch(stmts: &[Stmt]) -> Option<(Vec<Stmt>, Option<Expr>)> {
    let [stmt] = stmts else { return None };
    let StmtKind::Expr(inner) = &stmt.kind else { return None };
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

// ============================================================================
// Comptime Values
// ============================================================================

/// What a folded const becomes in the binary: its bytes, plus the addresses
/// that only the linker can fill in.
///
/// A string element inside an array is the case that needs the second half. It
/// occupies sixteen bytes like any other, and when the characters don't fit in
/// them the slot holds a pointer to a static header instead. `string_relocs`
/// says "at this byte offset goes the address of the header for this text";
/// codegen emits the header and writes the relocation.
#[derive(Debug, Clone, Default)]
pub struct SerializedConst {
    pub bytes: Vec<u8>,
    pub string_relocs: Vec<(usize, String)>,
}

/// Whether two comptime values are the same map key.
///
/// A key is a scalar or a string — the things a map can hash — so this is
/// equality on those and "no" for anything else. Integer widths compare by
/// value, which is what `m[1]` finding a key pushed as `1i64` needs.
fn ct_key_eq(a: &ComptimeValue, b: &ComptimeValue) -> bool {
    use ComptimeValue::*;
    match (a, b) {
        (String(x), String(y)) => x == y,
        (Bool(x), Bool(y)) => x == y,
        (Char(x), Char(y)) => x == y,
        (F32(_) | F64(_), _) | (_, F32(_) | F64(_)) => false,
        _ => match (a.as_i64(), b.as_i64()) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

/// A value that exists at compile time.
#[derive(Debug, Clone)]
pub enum ComptimeValue {
    Unit,
    Bool(bool),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    F32(f32),
    F64(f64),
    Char(char),
    String(String),
    Bytes(Vec<u8>),
    Array(Vec<ComptimeValue>),
    /// Entries in insertion order, not a hash table.
    ///
    /// The runtime's map seeds its bucket layout per process, so there is no
    /// order for a fold to reproduce and no static table to emit. A list of
    /// pairs is what the constant actually is: the entries, and lowering
    /// inserts them (#1075).
    Map(Vec<(ComptimeValue, ComptimeValue)>),
    Tuple(Vec<ComptimeValue>),
    Struct {
        name: String,
        fields: HashMap<String, ComptimeValue>,
    },
    Enum {
        name: String,
        variant: String,
        data: Option<Box<ComptimeValue>>,
    },
    Closure {
        params: Vec<String>,
        body: Box<Expr>,
        /// Captured environment at time of closure creation.
        captures: Vec<HashMap<String, ComptimeValue>>,
    },
    /// A named function used as a value (`const PICK = answer`): the
    /// declaration the resolver bound the name to, and its name for messages.
    Function { name: String, decl: rask_ast::NodeId },
}

impl PartialEq for ComptimeValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ComptimeValue::Unit, ComptimeValue::Unit) => true,
            (ComptimeValue::Bool(a), ComptimeValue::Bool(b)) => a == b,
            (ComptimeValue::I8(a), ComptimeValue::I8(b)) => a == b,
            (ComptimeValue::I16(a), ComptimeValue::I16(b)) => a == b,
            (ComptimeValue::I32(a), ComptimeValue::I32(b)) => a == b,
            (ComptimeValue::I64(a), ComptimeValue::I64(b)) => a == b,
            (ComptimeValue::I128(a), ComptimeValue::I128(b)) => a == b,
            (ComptimeValue::U8(a), ComptimeValue::U8(b)) => a == b,
            (ComptimeValue::U16(a), ComptimeValue::U16(b)) => a == b,
            (ComptimeValue::U32(a), ComptimeValue::U32(b)) => a == b,
            (ComptimeValue::U64(a), ComptimeValue::U64(b)) => a == b,
            (ComptimeValue::U128(a), ComptimeValue::U128(b)) => a == b,
            (ComptimeValue::F32(a), ComptimeValue::F32(b)) => a == b,
            (ComptimeValue::F64(a), ComptimeValue::F64(b)) => a == b,
            (ComptimeValue::Char(a), ComptimeValue::Char(b)) => a == b,
            (ComptimeValue::String(a), ComptimeValue::String(b)) => a == b,
            (ComptimeValue::Array(a), ComptimeValue::Array(b)) => a == b,
            (ComptimeValue::Tuple(a), ComptimeValue::Tuple(b)) => a == b,
            (
                ComptimeValue::Struct { name: n1, fields: f1 },
                ComptimeValue::Struct { name: n2, fields: f2 },
            ) => n1 == n2 && f1 == f2,
            (
                ComptimeValue::Enum { name: n1, variant: v1, data: d1 },
                ComptimeValue::Enum { name: n2, variant: v2, data: d2 },
            ) => n1 == n2 && v1 == v2 && d1 == d2,
            // Closures are never equal (identity semantics)
            (ComptimeValue::Closure { .. }, ComptimeValue::Closure { .. }) => false,
            (ComptimeValue::Function { decl: a, .. }, ComptimeValue::Function { decl: b, .. }) => a == b,
            _ => false,
        }
    }
}

/// Comparison methods desugaring produces. `ne` never appears — `a != b`
/// becomes `!a.eq(b)`.
fn is_comparison_method(method: &str) -> bool {
    matches!(method, "eq" | "lt" | "gt" | "le" | "ge")
}

/// Render a value for an assert label. Strings and chars are quoted so an
/// empty string or a stray space is visible; everything else prints plainly.
fn show(v: &ComptimeValue) -> String {
    match v {
        ComptimeValue::Unit => "()".to_string(),
        ComptimeValue::Bool(b) => b.to_string(),
        ComptimeValue::I8(n) => n.to_string(),
        ComptimeValue::I16(n) => n.to_string(),
        ComptimeValue::I32(n) => n.to_string(),
        ComptimeValue::I64(n) => n.to_string(),
        ComptimeValue::I128(n) => n.to_string(),
        ComptimeValue::U8(n) => n.to_string(),
        ComptimeValue::U16(n) => n.to_string(),
        ComptimeValue::U32(n) => n.to_string(),
        ComptimeValue::U64(n) => n.to_string(),
        ComptimeValue::U128(n) => n.to_string(),
        ComptimeValue::F32(n) => n.to_string(),
        ComptimeValue::F64(n) => n.to_string(),
        ComptimeValue::Char(c) => format!("'{c}'"),
        ComptimeValue::String(t) => format!("\"{t}\""),
        ComptimeValue::Bytes(b) => rask_ast::token::bytes_literal(b),
        ComptimeValue::Array(items) | ComptimeValue::Tuple(items) => {
            let inner: Vec<String> = items.iter().map(show).collect();
            match v {
                ComptimeValue::Tuple(_) => format!("({})", inner.join(", ")),
                _ => format!("[{}]", inner.join(", ")),
            }
        }
        ComptimeValue::Map(entries) => {
            let inner: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{}: {}", show(k), show(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
        ComptimeValue::Struct { name, .. } => format!("{name} {{ … }}"),
        ComptimeValue::Enum { name, variant, .. } => format!("{name}.{variant}"),
        ComptimeValue::Closure { .. } => "<closure>".to_string(),
        ComptimeValue::Function { name, .. } => name.clone(),
    }
}

impl ComptimeValue {
    /// Get the type name for error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            ComptimeValue::Unit => "()",
            ComptimeValue::Bool(_) => "bool",
            ComptimeValue::I8(_) => "i8",
            ComptimeValue::I16(_) => "i16",
            ComptimeValue::I32(_) => "i32",
            ComptimeValue::I64(_) => "i64",
            ComptimeValue::I128(_) => "i128",
            ComptimeValue::U8(_) => "u8",
            ComptimeValue::U16(_) => "u16",
            ComptimeValue::U32(_) => "u32",
            ComptimeValue::U64(_) => "u64",
            ComptimeValue::U128(_) => "u128",
            ComptimeValue::F32(_) => "f32",
            ComptimeValue::F64(_) => "f64",
            ComptimeValue::Char(_) => "char",
            ComptimeValue::String(_) => "String",
            ComptimeValue::Bytes(_) => "bytes",
            ComptimeValue::Array(_) => "Array",
            ComptimeValue::Map(_) => "Map",
            ComptimeValue::Tuple(_) => "Tuple",
            ComptimeValue::Struct { .. } => "Struct",
            ComptimeValue::Enum { .. } => "Enum",
            ComptimeValue::Closure { .. } => "Closure",
            ComptimeValue::Function { .. } => "Function",
        }
    }

    /// What `to_string` and an interpolation render this as — the same text
    /// the runtime would print.
    pub fn to_display_string(&self) -> String {
        match self {
            ComptimeValue::Unit => "()".to_string(),
            ComptimeValue::Bool(b) => b.to_string(),
            ComptimeValue::I8(v) => v.to_string(),
            ComptimeValue::I16(v) => v.to_string(),
            ComptimeValue::I32(v) => v.to_string(),
            ComptimeValue::I64(v) => v.to_string(),
            ComptimeValue::I128(v) => v.to_string(),
            ComptimeValue::U8(v) => v.to_string(),
            ComptimeValue::U16(v) => v.to_string(),
            ComptimeValue::U32(v) => v.to_string(),
            ComptimeValue::U64(v) => v.to_string(),
            ComptimeValue::U128(v) => v.to_string(),
            ComptimeValue::F32(v) => v.to_string(),
            ComptimeValue::F64(v) => v.to_string(),
            ComptimeValue::Char(c) => c.to_string(),
            ComptimeValue::String(s) => s.clone(),
            other => other.type_name().to_string(),
        }
    }

    /// Type prefix for method dispatch when embedded as a comptime global — the
    /// Rask type name, which is what a method call is prefixed with
    /// (`i64_to_string`, `string_to_uppercase`, `Vec_get`).
    ///
    /// `type_name` spells a string `String`, for error messages; the dispatch
    /// prefix is `string`. Keep this in step with `MiriValue::type_prefix`,
    /// which writes the same field (#824).
    pub fn type_prefix(&self) -> &'static str {
        match self {
            ComptimeValue::Array(_) => "Vec",
            ComptimeValue::Map(_) => "Map",
            ComptimeValue::String(_) => "string",
            _ => self.type_name(),
        }
    }

    /// Element count for Array/Vec values.
    pub fn elem_count(&self) -> usize {
        match self {
            ComptimeValue::Array(elems) => elems.len(),
            ComptimeValue::Map(entries) => entries.len(),
            _ => 0,
        }
    }

    /// Convert to bool if possible.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ComptimeValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Convert to i64 (widening conversion for integers).
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            ComptimeValue::I8(v) => Some(*v as i64),
            ComptimeValue::I16(v) => Some(*v as i64),
            ComptimeValue::I32(v) => Some(*v as i64),
            ComptimeValue::I64(v) => Some(*v),
            ComptimeValue::U8(v) => Some(*v as i64),
            ComptimeValue::U16(v) => Some(*v as i64),
            ComptimeValue::U32(v) => Some(*v as i64),
            ComptimeValue::U64(v) => Some(*v as i64), // May overflow
            ComptimeValue::I128(v) => Some(*v as i64),  // May overflow
            ComptimeValue::U128(v) => Some(*v as i64),  // May overflow
            _ => None,
        }
    }

    /// The logical value and width kind of an integer variant.
    fn as_int(&self) -> Option<(CtNum, CtInt)> {
        Some(match self {
            ComptimeValue::I8(v) => (CtNum::Signed(*v as i128), CtInt::I8),
            ComptimeValue::I16(v) => (CtNum::Signed(*v as i128), CtInt::I16),
            ComptimeValue::I32(v) => (CtNum::Signed(*v as i128), CtInt::I32),
            ComptimeValue::I64(v) => (CtNum::Signed(*v as i128), CtInt::I64),
            ComptimeValue::U8(v) => (CtNum::Signed(*v as i128), CtInt::U8),
            ComptimeValue::U16(v) => (CtNum::Signed(*v as i128), CtInt::U16),
            ComptimeValue::U32(v) => (CtNum::Signed(*v as i128), CtInt::U32),
            ComptimeValue::U64(v) => (CtNum::Signed(*v as i128), CtInt::U64),
            ComptimeValue::I128(v) => (CtNum::Signed(*v), CtInt::I128),
            ComptimeValue::U128(v) => (CtNum::Big(*v), CtInt::U128),
            _ => return None,
        })
    }

    /// Convert to f64 (widening conversion for floats).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            ComptimeValue::F32(v) => Some(*v as f64),
            ComptimeValue::F64(v) => Some(*v),
            _ => None,
        }
    }

    /// Append one array element to `out`.
    ///
    /// A string element is a full sixteen-byte `RaskStr`: up to fifteen
    /// characters inline with `15 - len` in the last byte, or — when it doesn't
    /// fit — a header address and the length with the heap bit set. The address
    /// isn't known until link time, so it's left zero and recorded as a
    /// relocation for codegen to fill in.
    pub fn write_element(&self, out: &mut SerializedConst) -> Option<()> {
        const SSO_MAX: usize = 15;
        const HEAP_FLAG: u64 = 1 << 63;
        match self {
            ComptimeValue::String(s) if s.len() <= SSO_MAX => {
                let mut slot = [0u8; 16];
                slot[..s.len()].copy_from_slice(s.as_bytes());
                slot[15] = (SSO_MAX - s.len()) as u8;
                out.bytes.extend_from_slice(&slot);
            }
            ComptimeValue::String(s) => {
                out.string_relocs.push((out.bytes.len(), s.clone()));
                out.bytes.extend_from_slice(&0u64.to_le_bytes());
                out.bytes.extend_from_slice(&(s.len() as u64 | HEAP_FLAG).to_le_bytes());
            }
            _ => out.bytes.extend(self.serialize_element()?),
        }
        Some(())
    }

    /// Serialize a single element to its native byte representation.
    fn serialize_element(&self) -> Option<Vec<u8>> {
        Some(match self {
            ComptimeValue::Bool(b) => vec![*b as u8],
            ComptimeValue::I8(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::I16(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::I32(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::I64(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::U8(v) => vec![*v],
            ComptimeValue::U16(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::U32(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::U64(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::I128(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::U128(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::F32(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::F64(v) => v.to_le_bytes().to_vec(),
            ComptimeValue::Char(c) => (*c as u32).to_le_bytes().to_vec(),
            _ => return None,
        })
    }
}

// ============================================================================
// Comptime Errors
// ============================================================================

/// Errors that can occur during comptime evaluation.
#[derive(Debug, Error)]
pub enum ComptimeError {
    #[error("comptime exceeded backwards branch quota ({0}); raise it with @comptime_quota(N) on the const")]
    BranchQuotaExceeded(usize),

    #[error("comptime exceeded time limit; simplify the expression or increase the limit")]
    TimeoutExceeded,

    #[error("comptime exceeded memory limit; reduce allocations in comptime block")]
    MemoryLimitExceeded,

    #[error("undefined variable `{0}` in comptime context")]
    UndefinedVariable(String),

    #[error("undefined function `{0}` in comptime context")]
    UndefinedFunction(String),

    #[error("type mismatch: expected `{expected}`, found `{found}`")]
    TypeMismatch { expected: String, found: String },

    #[error("division by zero in comptime evaluation")]
    DivisionByZero,

    #[error("integer overflow in comptime evaluation: {0}")]
    IntegerOverflow(String),

    #[error("index {index} out of bounds (length is {len})")]
    IndexOutOfBounds { index: usize, len: usize },

    #[error("cannot call runtime function `{0}` at comptime; mark it `comptime func` or restructure")]
    RuntimeFunctionCall(String),

    #[error("I/O not allowed at comptime; use runtime code for file/network operations")]
    IoNotAllowed,

    #[error("a rack is not allowed at comptime; use a Vec or an array instead")]
    RacksNotAllowed,

    #[error("concurrency not allowed at comptime; spawn/channels require runtime")]
    ConcurrencyNotAllowed,

    #[error("unsafe blocks not allowed at comptime; raw pointers require runtime")]
    UnsafeNotAllowed,

    #[error("comptime panic: {0}")]
    Panic(String),

    /// `todo()` reached at comptime. Separate from `Panic` because `todo()`
    /// means "not written yet" — a program full of them still has to compile,
    /// which is the whole point of the placeholder. The value falls back to
    /// runtime, where the same `todo()` panics.
    ///
    /// Says where: the `todo()` itself, the function it sits in, and the call
    /// each function on the way up was reached through, innermost first. The
    /// block that asked for the value is the caller's to name.
    #[error("`todo()` reached at comptime")]
    Unimplemented {
        /// The argument, when `todo("write the table")` gave one.
        message: Option<String>,
        at: rask_ast::Span,
        /// The function holding the `todo()`; `None` in the `comptime` block itself.
        function: Option<String>,
        calls: Vec<ComptimeCall>,
    },

    #[error("no field `{field}` on type `{ty}`")]
    NoSuchField { ty: String, field: String },

    #[error("`{0}` is not a struct")]
    NotAStruct(String),

    #[error("break outside of loop")]
    BreakOutsideLoop,

    #[error("continue outside of loop")]
    ContinueOutsideLoop,

    #[error("return outside of function")]
    ReturnOutsideFunction,

    #[error("non-exhaustive match at comptime; no arm matched the scrutinee value")]
    NonExhaustiveMatch,

    #[error("not supported at comptime: {0}")]
    NotSupported(String),

    #[error("comptime stack overflow (depth {0}); reduce recursion or increase limit")]
    StackOverflow(usize),

    /// A `comptime test`'s `assert`/`check` was false. `span` points at the
    /// assert; `label` is what the caret says under it ("left: 2, right: 3"),
    /// empty when the condition isn't a comparison and there's nothing to show.
    #[error("{kind} failed")]
    AssertionFailed { kind: &'static str, label: String, span: rask_ast::Span },
}

/// A call a `todo()` was reached through: the function called, and the call.
#[derive(Debug, Clone)]
pub struct ComptimeCall {
    pub function: String,
    pub span: rask_ast::Span,
}

impl ComptimeError {
    /// Hard errors are genuine compile errors — the evaluator ran the code and
    /// the code, or what it asked for, is the problem. There is no answer to
    /// fall back to: `const X = comptime { … }` promises a value computed at
    /// compile time (CT2), and running the block again at runtime would only
    /// reach the same panic or the same limit.
    ///
    /// The spec's own error table says as much: quota (CT35), panic and
    /// out-of-bounds (CT46), I/O (CT7), pools (CT31), concurrency (CT33),
    /// memory (CT37) are all listed as compile errors.
    ///
    /// Everything else is the evaluator's own gap — a construct it can't model
    /// yet — and that's soft: the const runs at runtime and the caller warns.
    pub fn is_hard(&self) -> bool {
        use ComptimeError::*;
        matches!(
            self,
            IntegerOverflow(_)
                | DivisionByZero
                | AssertionFailed { .. }
                | BranchQuotaExceeded(_)
                | TimeoutExceeded
                | MemoryLimitExceeded
                | StackOverflow(_)
                | IndexOutOfBounds { .. }
                | NonExhaustiveMatch
                | Panic(_)
                | IoNotAllowed
                | RacksNotAllowed
                | ConcurrencyNotAllowed
                | UnsafeNotAllowed
        )
    }
}

/// Result type for comptime operations.
pub type ComptimeResult<T> = Result<T, ComptimeError>;

/// Check if a name is a known type for static method dispatch at comptime.
fn is_comptime_type(name: &str) -> bool {
    matches!(name, "Vec" | "Map" | "string")
}

// ============================================================================
// Comptime Environment
// ============================================================================

/// The comptime execution environment.
#[derive(Debug, Default)]
pub struct ComptimeEnv {
    /// Variable bindings in scope stack.
    scopes: Vec<HashMap<String, ComptimeValue>>,
    /// Free functions, by declaration. A call reaches one through the
    /// resolver's binding, never its spelling: a program `func max` and the
    /// prelude's `max` share a name, and the name map kept whichever came last.
    fns: HashMap<rask_ast::NodeId, FnDecl>,
    /// A type's functions without `self`, as `Type.name`.
    type_functions: HashMap<String, FnDecl>,
    /// Backwards branch counter (loops + recursion).
    branch_count: usize,
    /// Maximum allowed backwards branches (CT35: default 1,000).
    branch_quota: usize,
    /// Current call stack depth (CT29).
    call_depth: usize,
    /// Maximum allowed call depth (CT29).
    max_call_depth: usize,
}

impl ComptimeEnv {
    pub fn new() -> Self {
        Self {
            scopes: vec![HashMap::new()],
            fns: HashMap::new(),
            type_functions: HashMap::new(),
            branch_count: 0,
            branch_quota: 1_000, // CT35: default 1,000
            call_depth: 0,
            max_call_depth: 256, // CT29: stack depth limit
        }
    }

    pub fn with_quota(quota: usize) -> Self {
        Self {
            scopes: vec![HashMap::new()],
            fns: HashMap::new(),
            type_functions: HashMap::new(),
            branch_count: 0,
            branch_quota: quota,
            call_depth: 0,
            max_call_depth: 256,
        }
    }

    /// Reset branch counter between independent comptime evaluations.
    pub fn reset_branch_count(&mut self) {
        self.branch_count = 0;
    }

    /// CT35: raise or lower the quota for the next evaluation (`@comptime_quota`).
    pub fn set_quota(&mut self, quota: usize) {
        self.branch_quota = quota;
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn define(&mut self, name: String, value: ComptimeValue) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, value);
        }
    }

    fn get(&self, name: &str) -> Option<&ComptimeValue> {
        for scope in self.scopes.iter().rev() {
            if let Some(value) = scope.get(name) {
                return Some(value);
            }
        }
        None
    }

    fn assign(&mut self, name: &str, value: ComptimeValue) -> bool {
        for scope in self.scopes.iter_mut().rev() {
            if scope.contains_key(name) {
                scope.insert(name.to_string(), value);
                return true;
            }
        }
        false
    }

    fn register_type_function(&mut self, name: String, func: FnDecl) {
        self.type_functions.insert(name, func);
    }

    fn get_type_function(&self, name: &str) -> Option<&FnDecl> {
        self.type_functions.get(name)
    }

    fn count_branch(&mut self) -> ComptimeResult<()> {
        self.branch_count += 1;
        if self.branch_count > self.branch_quota {
            Err(ComptimeError::BranchQuotaExceeded(self.branch_quota))
        } else {
            Ok(())
        }
    }

    /// CT29: track call depth to prevent stack overflow.
    fn push_call(&mut self) -> ComptimeResult<()> {
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            Err(ComptimeError::StackOverflow(self.max_call_depth))
        } else {
            Ok(())
        }
    }

    fn pop_call(&mut self) {
        self.call_depth = self.call_depth.saturating_sub(1);
    }
}

// ============================================================================
// Control Flow
// ============================================================================

/// Control flow signals during evaluation.
#[derive(Debug)]
enum ControlFlow {
    /// Normal execution continues.
    Normal(ComptimeValue),
    /// Break statement encountered: the loop it names, if any, and its value.
    Break(Option<String>, Option<ComptimeValue>),
    /// Continue statement encountered, with the loop it names.
    Continue(Option<String>),
    /// Return statement encountered.
    Return(ComptimeValue),
}

impl ControlFlow {
    fn value(self) -> ComptimeValue {
        match self {
            ControlFlow::Normal(v) | ControlFlow::Break(_, Some(v)) | ControlFlow::Return(v) => v,
            ControlFlow::Break(_, None) | ControlFlow::Continue(_) => ComptimeValue::Unit,
        }
    }

    /// What a loop labelled `own` does with what its body ended with.
    fn in_loop(self, own: Option<&String>) -> LoopStep {
        let mine = |label: &Option<String>| label.is_none() || label.as_ref() == own;
        match self {
            ControlFlow::Normal(_) => LoopStep::Next,
            ControlFlow::Continue(label) if mine(&label) => LoopStep::Next,
            ControlFlow::Break(label, value) if mine(&label) => LoopStep::Exit(value.unwrap_or(ComptimeValue::Unit)),
            other => LoopStep::Leave(other),
        }
    }
}

/// One iteration's outcome for the loop running it.
enum LoopStep {
    Next,
    /// Out of this loop, with its value.
    Exit(ComptimeValue),
    /// Out past this loop: a `return`, or a jump to a loop around it.
    Leave(ControlFlow),
}

impl ControlFlow {

}

// ============================================================================
// Comptime Interpreter
// ============================================================================

/// The compile-time interpreter.
/// Integer width of a comptime value, for width-aware overflow checks (CT1).
/// I64 doubles as the unsuffixed-literal default.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CtInt { I8, I16, I32, I64, I128, U8, U16, U32, U64, U128 }

#[derive(Clone, Copy)]
pub(crate) enum CtOp { Add, Sub, Mul, Div, Rem, Shl, Shr, BitAnd, BitOr, BitXor }

/// `wrapping_*` and `saturating_*` at `kind`'s width. `method` is one of
/// those; the caller has checked.
fn ct_hatch(method: &str, kind: CtInt, a: CtNum, b: CtNum) -> ComptimeValue {
    let bits = kind.bits();
    let mask: u128 = if bits == 128 { u128::MAX } else { (1u128 << bits) - 1 };
    let pattern = |n: CtNum| -> u128 {
        match n {
            CtNum::Signed(v) => v as u128,
            CtNum::Big(v) => v,
        }
    };
    // A bit pattern of `bits` bits as the value of `kind`.
    let from_bits = |p: u128| -> ComptimeValue {
        let p = p & mask;
        if kind.signed() && bits < 128 && p >> (bits - 1) & 1 == 1 {
            kind.make((p | !mask) as i128)
        } else if kind.signed() {
            kind.make(p as i128)
        } else {
            kind.make_u128(p)
        }
    };
    let (pa, pb) = (pattern(a), pattern(b));
    match method {
        "wrapping_add" => from_bits(pa.wrapping_add(pb)),
        "wrapping_sub" => from_bits(pa.wrapping_sub(pb)),
        "wrapping_mul" => from_bits(pa.wrapping_mul(pb)),
        "wrapping_shl" => from_bits(pa << (pb % bits as u128) as u32),
        "wrapping_shr" => {
            let n = (pb % bits as u128) as u32;
            if kind.signed() {
                // Sign-extend to the full word first, so the shift brings in
                // copies of the sign bit.
                let wide = if bits < 128 && pa >> (bits - 1) & 1 == 1 { pa | !mask } else { pa & mask };
                from_bits(((wide as i128) >> n) as u128)
            } else {
                from_bits((pa & mask) >> n)
            }
        }
        _ => {
            // Saturating: the exact answer, pinned to the type's range.
            let exact = |x: CtNum| -> Option<i128> {
                match x {
                    CtNum::Signed(v) => Some(v),
                    CtNum::Big(v) => i128::try_from(v).ok(),
                }
            };
            let (Some(x), Some(y)) = (exact(a), exact(b)) else {
                // Only a `u128` past `i128::MAX` lands here.
                let (ua, ub) = (pa, pb);
                return kind.make_u128(match method {
                    "saturating_add" => ua.saturating_add(ub),
                    "saturating_sub" => ua.saturating_sub(ub),
                    _ => ua.saturating_mul(ub),
                });
            };
            let r = match method {
                "saturating_add" => x.checked_add(y),
                "saturating_sub" => x.checked_sub(y),
                _ => x.checked_mul(y),
            };
            let high = match method {
                "saturating_add" => y > 0,
                "saturating_sub" => y < 0,
                _ => (x < 0) == (y < 0),
            };
            match r {
                Some(v) if v > kind.max() => kind.make(kind.max()),
                Some(v) if v < kind.min() => kind.make(kind.min()),
                Some(v) => kind.make(v),
                None if kind == CtInt::U128 && high => kind.make_u128(u128::MAX),
                None if high => kind.make(kind.max()),
                None => kind.make(kind.min()),
            }
        }
    }
}

/// A comptime integer operand.
///
/// An `i128` carries every width exactly except the top half of `u128`. That half
/// used to have nowhere to go: `as_int` refused it, so a fold involving a large
/// `u128` silently didn't happen and the const was computed at run time instead —
/// no diagnostic, just no constant folding (#802). Two variants rather than one
/// wider carrier, because a signed 256-bit type would only exist to hold values no
/// Rask type has.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CtNum {
    Signed(i128),
    Big(u128),
}

impl CtNum {
    /// `None` when the value is a `u128` past `i128::MAX` — the caller is on the
    /// signed path and has to report a range error rather than truncate.
    fn to_i128(self) -> Option<i128> {
        match self {
            CtNum::Signed(v) => Some(v),
            CtNum::Big(v) => i128::try_from(v).ok(),
        }
    }

    /// `None` for a negative value: nothing negative is a `u128`.
    fn to_u128(self) -> Option<u128> {
        match self {
            CtNum::Signed(v) => u128::try_from(v).ok(),
            CtNum::Big(v) => Some(v),
        }
    }

    /// Ordering across the two carriers. A negative is below every `Big`, and a
    /// non-negative signed value compares as the unsigned number it is.
    fn cmp(self, other: CtNum) -> std::cmp::Ordering {
        match (self.to_u128(), other.to_u128()) {
            (Some(a), Some(b)) => a.cmp(&b),
            // Only a negative fails the conversion, and a negative is smaller.
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => {
                let a = if let CtNum::Signed(v) = self { v } else { 0 };
                let b = if let CtNum::Signed(v) = other { v } else { 0 };
                a.cmp(&b)
            }
        }
    }
}

impl std::fmt::Display for CtNum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CtNum::Signed(v) => write!(f, "{}", v),
            CtNum::Big(v) => write!(f, "{}", v),
        }
    }
}

impl CtInt {
    fn signed(self) -> bool { matches!(self, CtInt::I8 | CtInt::I16 | CtInt::I32 | CtInt::I64 | CtInt::I128) }
    fn bits(self) -> u32 {
        match self {
            CtInt::I8 | CtInt::U8 => 8,
            CtInt::I16 | CtInt::U16 => 16,
            CtInt::I32 | CtInt::U32 => 32,
            CtInt::I64 | CtInt::U64 => 64,
            CtInt::I128 | CtInt::U128 => 128,
        }
    }
    /// The kind a type annotation names, or `None` if it isn't an integer width.
    fn from_name(name: &str, target: rask_ast::Target) -> Option<CtInt> {
        Some(match name.trim() {
            "i8" => CtInt::I8, "i16" => CtInt::I16, "i32" => CtInt::I32,
            "i64" => CtInt::I64, "i128" => CtInt::I128,
            "u8" => CtInt::U8, "u16" => CtInt::U16, "u32" => CtInt::U32,
            "u64" => CtInt::U64, "u128" => CtInt::U128,
            // P2: pointer-sized, decided in one place.
            "isize" => if target.pointer_bits() == 32 { CtInt::I32 } else { CtInt::I64 },
            "usize" => if target.pointer_bits() == 32 { CtInt::U32 } else { CtInt::U64 },
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            CtInt::I8 => "i8", CtInt::I16 => "i16", CtInt::I32 => "i32", CtInt::I64 => "i64",
            CtInt::I128 => "i128",
            CtInt::U8 => "u8", CtInt::U16 => "u16", CtInt::U32 => "u32", CtInt::U64 => "u64",
            CtInt::U128 => "u128",
        }
    }
    fn min(self) -> i128 {
        match self {
            CtInt::I128 => i128::MIN,
            _ if self.signed() => -(1i128 << (self.bits() - 1)),
            _ => 0,
        }
    }
    /// The type's own maximum. `u128`'s doesn't fit an `i128`, so it answers on
    /// the unsigned path instead — see `max_u128` (#802).
    fn max(self) -> i128 {
        match self {
            CtInt::I128 | CtInt::U128 => i128::MAX,
            _ if self.signed() => (1i128 << (self.bits() - 1)) - 1,
            _ => (1i128 << self.bits()) - 1,
        }
    }
    /// The maximum as an unsigned number, for the widths that reach past
    /// `i128::MAX`. Only meaningful for unsigned kinds.
    fn max_u128(self) -> u128 {
        match self {
            CtInt::U128 => u128::MAX,
            _ => self.max() as u128,
        }
    }
    /// The range, spelled for a diagnostic. `u128` can't say its own top end in
    /// an `i128`, so the two paths print it differently.
    fn range_text(self) -> String {
        if self == CtInt::U128 {
            format!("[0, {}]", u128::MAX)
        } else {
            format!("[{}, {}]", self.min(), self.max())
        }
    }
    /// Pick the more specific kind. I64 is the untyped default and yields.
    fn unify(self, other: CtInt) -> CtInt {
        match (self, other) {
            (CtInt::I64, k) | (k, CtInt::I64) => k,
            (a, _) => a,
        }
    }
    fn make(self, v: i128) -> ComptimeValue {
        match self {
            CtInt::I8 => ComptimeValue::I8(v as i8),
            CtInt::I16 => ComptimeValue::I16(v as i16),
            CtInt::I32 => ComptimeValue::I32(v as i32),
            CtInt::I64 => ComptimeValue::I64(v as i64),
            CtInt::I128 => ComptimeValue::I128(v),
            CtInt::U8 => ComptimeValue::U8(v as u8),
            CtInt::U16 => ComptimeValue::U16(v as u16),
            CtInt::U32 => ComptimeValue::U32(v as u32),
            CtInt::U64 => ComptimeValue::U64(v as u64),
            CtInt::U128 => ComptimeValue::U128(v as u128),
        }
    }
    /// Build from an unsigned value. The signed `make` can't carry the top half of
    /// a `u128`, and casting through `i128` there would flip the sign bit.
    fn make_u128(self, v: u128) -> ComptimeValue {
        match self {
            CtInt::U128 => ComptimeValue::U128(v),
            _ => self.make(v as i128),
        }
    }
    fn wrap(self, v: i128) -> i128 {
        let bits = self.bits();
        if bits >= 128 { return v; }
        let mask = (1i128 << bits) - 1;
        let masked = v & mask;
        if self.signed() && (masked & (1i128 << (bits - 1))) != 0 { masked - (1i128 << bits) } else { masked }
    }
}

fn ct_op_symbol(op: CtOp) -> &'static str {
    match op {
        CtOp::Add => "+", CtOp::Sub => "-", CtOp::Mul => "*",
        CtOp::Div => "/", CtOp::Rem => "%", CtOp::Shl => "<<", CtOp::Shr => ">>",
        CtOp::BitAnd => "&", CtOp::BitOr => "|", CtOp::BitXor => "^",
    }
}

fn ct_overflow_of(kind: CtInt, op: CtOp, a: impl std::fmt::Display, b: impl std::fmt::Display) -> ComptimeError {
    ComptimeError::IntegerOverflow(format!(
        "{} {} {} exceeds {} range {}", a, ct_op_symbol(op), b, kind.name(), kind.range_text()
    ))
}

fn ct_overflow(kind: CtInt, op: CtOp, a: i128, b: i128) -> ComptimeError {
    ct_overflow_of(kind, op, a, b)
}

/// Width-aware checked comptime integer arithmetic (CT1).
///
/// Splits on whether the result width is `u128`: that one is computed in a `u128`,
/// because half its range has no `i128` to be computed in. Every other width fits
/// the signed carrier exactly (#802).
pub(crate) fn ct_checked_binop(kind: CtInt, op: CtOp, a: CtNum, b: CtNum) -> ComptimeResult<ComptimeValue> {
    if kind == CtInt::U128 {
        return ct_checked_binop_u128(op, a, b);
    }
    let range = |v: CtNum| ComptimeError::IntegerOverflow(format!(
        "{} is outside {} range {}", v, kind.name(), kind.range_text()
    ));
    let a = a.to_i128().ok_or_else(|| range(a))?;
    let b = b.to_i128().ok_or_else(|| range(b))?;
    ct_checked_binop_i128(kind, op, a, b)
}

/// The `u128` half. Checked `u128` arithmetic throughout, so the top of the range
/// is reachable and an underflow past zero is an overflow error rather than a
/// wrapped answer.
fn ct_checked_binop_u128(op: CtOp, a: CtNum, b: CtNum) -> ComptimeResult<ComptimeValue> {
    let kind = CtInt::U128;
    let range = |v: CtNum| ComptimeError::IntegerOverflow(format!(
        "{} is outside u128 range {}", v, kind.range_text()
    ));
    let au = a.to_u128().ok_or_else(|| range(a))?;
    // A shift amount is a count, not a `u128` value, so it comes off the operand
    // as written rather than through the unsigned conversion.
    if matches!(op, CtOp::Shl | CtOp::Shr) {
        let amount = match b {
            CtNum::Signed(v) if (0..128).contains(&v) => v as u32,
            CtNum::Big(v) if v < 128 => v as u32,
            _ => return Err(ComptimeError::IntegerOverflow(format!(
                "shift amount {} exceeds u128 bit width (128)", b
            ))),
        };
        let shifted = match op {
            CtOp::Shl => au << amount,
            _ => au >> amount,
        };
        return Ok(ComptimeValue::U128(shifted));
    }
    let bu = b.to_u128().ok_or_else(|| range(b))?;
    match op {
        CtOp::BitAnd => return Ok(ComptimeValue::U128(au & bu)),
        CtOp::BitOr => return Ok(ComptimeValue::U128(au | bu)),
        CtOp::BitXor => return Ok(ComptimeValue::U128(au ^ bu)),
        CtOp::Div | CtOp::Rem if bu == 0 => return Err(ComptimeError::DivisionByZero),
        _ => {}
    }
    let result = match op {
        CtOp::Add => au.checked_add(bu),
        CtOp::Sub => au.checked_sub(bu),
        CtOp::Mul => au.checked_mul(bu),
        CtOp::Div => Some(au / bu),
        CtOp::Rem => Some(au % bu),
        _ => unreachable!(),
    };
    result
        .map(ComptimeValue::U128)
        .ok_or_else(|| ct_overflow_of(kind, op, au, bu))
}

fn ct_checked_binop_i128(kind: CtInt, op: CtOp, a: i128, b: i128) -> ComptimeResult<ComptimeValue> {
    match op {
        CtOp::BitAnd => return Ok(kind.make(a & b)),
        CtOp::BitOr => return Ok(kind.make(a | b)),
        CtOp::BitXor => return Ok(kind.make(a ^ b)),
        CtOp::Shl | CtOp::Shr => {
            if b < 0 || b >= kind.bits() as i128 {
                return Err(ComptimeError::IntegerOverflow(format!(
                    "shift amount {} exceeds {} bit width ({})", b, kind.name(), kind.bits()
                )));
            }
            let shifted = match op {
                CtOp::Shl => a << (b as u32),
                CtOp::Shr if kind.signed() => a >> (b as u32),
                CtOp::Shr => ((a as u128) >> (b as u32)) as i128,
                _ => unreachable!(),
            };
            return Ok(kind.make(kind.wrap(shifted)));
        }
        _ => {}
    }
    if matches!(op, CtOp::Div | CtOp::Rem) {
        if b == 0 { return Err(ComptimeError::DivisionByZero); }
        if kind.signed() && a == kind.min() && b == -1 {
            return Err(ct_overflow(kind, op, a, b));
        }
    }
    let result = match op {
        CtOp::Add => a.checked_add(b),
        CtOp::Sub => a.checked_sub(b),
        CtOp::Mul => a.checked_mul(b),
        CtOp::Div => Some(a / b),
        CtOp::Rem => Some(a % b),
        _ => unreachable!(),
    };
    match result {
        Some(r) if r >= kind.min() && r <= kind.max() => Ok(kind.make(r)),
        _ => Err(ct_overflow(kind, op, a, b)),
    }
}

/// The enum the checker typed an expression as: `Level` for `Level.Low`.
#[derive(Debug, Clone)]
pub struct EnumRef {
    pub name: String,
    /// The variants that carry no fields, so `Level.Low` is a value.
    pub units: Vec<String>,
}

/// A literal its type builds (type.primitives/L9): `Fixed.from_literal(0.5)`.
#[derive(Debug, Clone)]
pub struct LiteralCall {
    /// The type, by the name its functions are registered under.
    pub owner: String,
    pub method: String,
    /// The literal, as the conversion's parameter takes it.
    pub arg: ComptimeValue,
}

pub struct ComptimeInterpreter {
    env: ComptimeEnv,
    /// Each expression the checker typed as an enum, by its node. Nothing in
    /// the AST says `Level` names a type, and matching on the spelling picked
    /// the wrong enum when two shared a name.
    enums: HashMap<rask_ast::NodeId, EnumRef>,
    literals: HashMap<rask_ast::NodeId, LiteralCall>,
    /// Nominal types (`type Cents = i64`). One is its underlying value, so
    /// building one hands the value back and `.value` reads it.
    nominals: std::collections::HashSet<String>,
    /// Each call the checker typed as a C function-like macro (PP4).
    c_macros: HashMap<rask_ast::NodeId, rask_c_parse::cexpr::MacroCall>,
    /// Each name bound to a function, with the function's declaration.
    fn_refs: HashMap<rask_ast::NodeId, rask_ast::NodeId>,
    /// What `usize` is wide as, and the C scalars.
    target: rask_ast::Target,
}

impl ComptimeInterpreter {
    pub fn new(target: rask_ast::Target) -> Self {
        Self {
            env: ComptimeEnv::new(),
            enums: HashMap::new(),
            literals: HashMap::new(),
            nominals: std::collections::HashSet::new(),
            c_macros: HashMap::new(),
            fn_refs: HashMap::new(),
            target,
        }
    }

    /// Reset branch counter between independent comptime evaluations.
    pub fn reset_branch_count(&mut self) {
        self.env.reset_branch_count();
    }

    /// CT35: set the backwards-branch quota for the next evaluation.
    pub fn set_quota(&mut self, quota: usize) {
        self.env.set_quota(quota);
    }

    /// Bind a name every evaluation can see: a module const.
    pub fn define_global(&mut self, name: String, value: ComptimeValue) {
        if let Some(globals) = self.env.scopes.first_mut() {
            globals.insert(name, value);
        }
    }

    /// Inject the `cfg` build configuration into the comptime environment.
    pub fn inject_cfg(&mut self, cfg: &CfgConfig) {
        self.env.define("cfg".to_string(), cfg.to_comptime_value());
    }

    /// Register comptime functions from declarations.
    /// Every function with a body, not only the `comptime func`s.
    ///
    /// CT6 is explicit that a call in comptime position is legal iff the
    /// callee evaluates within CT7/CT8 — "No `comptime` marking required on
    /// the callee". Registering only the marked ones meant an ordinary `func`
    /// came back "undefined function in comptime context", the const fell out
    /// of folding, and the block ran at runtime instead (#1072). The compiler's
    /// own `ctrl.comptime/CT6 — unmarked func called only at comptime` test
    /// passed the whole time, because the runtime answer is the same number.
    ///
    /// Registering one doesn't promise it evaluates. A body that does I/O or
    /// touches something the evaluator has no answer for fails the same way it
    /// would have; this only stops the lookup failing first.
    pub fn register_functions(&mut self, decls: &[Decl]) {
        for decl in decls {
            if let DeclKind::Fn(f) = &decl.kind {
                if f.is_comptime || !f.body.is_empty() {
                    self.env.fns.insert(f.id, f.clone());
                }
            }
            if let DeclKind::TypeAlias(a) = &decl.kind {
                if !a.is_transparent {
                    self.nominals.insert(a.name.clone());
                }
            }
            // A type's functions with no `self`, as `Type.name`: what
            // `Fixed.from_literal(0.5)` and the calls inside it reach.
            let (owner, methods) = match &decl.kind {
                DeclKind::Struct(st) => (Some(st.name.as_str()), st.methods.as_slice()),
                DeclKind::Enum(e) => (Some(e.name.as_str()), e.methods.as_slice()),
                DeclKind::Impl(i) => (i.target_ty.last_segment(), i.methods.as_slice()),
                _ => (None, &[][..]),
            };
            let Some(owner) = owner else { continue };
            for m in methods {
                let takes_self = m.params.first().is_some_and(|p| p.name == "self");
                if !takes_self && (m.is_comptime || !m.body.is_empty()) {
                    self.env.register_type_function(format!("{owner}.{}", m.name), m.clone());
                }
            }
        }
    }

    /// The stdlib's builtins that have a body in Rask (`max`, `clamp`), so a
    /// comptime call reaches them as runtime code does. Keyed by declaration
    /// like every function, so a program `func max` is a different entry.
    pub fn register_builtin_bodies(&mut self, fns: impl IntoIterator<Item = FnDecl>) {
        for f in fns {
            if !f.body.is_empty() {
                self.env.fns.insert(f.id, f);
            }
        }
    }

    /// Call `Type.name(args)`, a function `register_functions` registered.
    pub fn call_type_function(
        &mut self,
        owner: &str,
        name: &str,
        args: Vec<ComptimeValue>,
    ) -> ComptimeResult<ComptimeValue> {
        let qualified = format!("{owner}.{name}");
        let func = self
            .env
            .get_type_function(&qualified)
            .cloned()
            .ok_or(ComptimeError::UndefinedFunction(qualified))?;
        self.call_function(&func, args)
    }

    /// The literals the checker found their type builds. Evaluating one
    /// calls the conversion, wherever it sits: a default, a `comptime` block,
    /// another conversion's body.
    pub fn know_literals(&mut self, literals: HashMap<rask_ast::NodeId, LiteralCall>) {
        self.literals = literals;
    }

    /// Build the literal `node` names, if its type builds itself from literals.
    pub fn eval_literal_call(&mut self, node: rask_ast::NodeId) -> Option<ComptimeResult<ComptimeValue>> {
        let call = self.literals.get(&node)?.clone();
        Some(self.call_type_function(&call.owner, &call.method, vec![call.arg]))
    }

    /// The expressions the checker typed as enums.
    pub fn know_enums(&mut self, enums: HashMap<rask_ast::NodeId, EnumRef>) {
        self.enums = enums;
    }

    /// The calls the checker typed as C macros.
    /// Each name the resolver bound to a function, with that function's
    /// declaration.
    pub fn know_fn_refs(&mut self, refs: HashMap<rask_ast::NodeId, rask_ast::NodeId>) {
        self.fn_refs = refs;
    }

    /// The function declaration the name at `node` was bound to, when the
    /// evaluator holds its body.
    fn fn_named_at(&self, node: rask_ast::NodeId) -> Option<rask_ast::NodeId> {
        self.fn_refs.get(&node).copied().filter(|d| self.env.fns.contains_key(d))
    }

    pub fn know_c_macros(&mut self, calls: HashMap<rask_ast::NodeId, rask_c_parse::cexpr::MacroCall>) {
        self.c_macros = calls;
    }

    /// A C macro called with values: its body computed the way C would.
    fn eval_c_macro(&mut self, call: &rask_c_parse::cexpr::MacroCall, args: &[&Expr]) -> ComptimeResult<ComptimeValue> {
        use rask_c_parse::cexpr::CVal;
        if call.header.is_some() {
            return Err(ComptimeError::NotSupported(format!(
                "`{}` is a C macro that takes a pointer, reads memory or calls C, which only the compiled program can run",
                call.name
            )));
        }
        let mut vals = Vec::with_capacity(args.len());
        for (arg, ty) in args.iter().zip(&call.args) {
            let v = self.eval_expr(arg)?;
            vals.push(match v {
                ComptimeValue::Bool(b) => CVal::Int(b as i128, ty.clone()),
                ComptimeValue::F32(f) => CVal::Float(f as f64, ty.clone()),
                ComptimeValue::F64(f) => CVal::Float(f, ty.clone()),
                other => match other.as_int() {
                    Some((CtNum::Signed(i), _)) => CVal::Int(i, ty.clone()),
                    Some((CtNum::Big(u), _)) => CVal::Int(u as i128, ty.clone()),
                    None => return Err(ComptimeError::NotSupported(format!(
                        "`{}` is a C macro, and got a `{}`",
                        call.name,
                        other.type_name()
                    ))),
                },
            });
        }
        let result = call.compute(&vals).ok_or_else(|| ComptimeError::Panic(format!(
            "`{}` did what C leaves undefined: a division by zero or a shift past the width",
            call.name
        )))?;
        let scalar = rask_c_parse::cexpr::rask_scalar(&call.result, self.target);
        Ok(match (scalar, result) {
            (Some("bool"), CVal::Int(v, _)) => ComptimeValue::Bool(v != 0),
            (Some("i8"), CVal::Int(v, _)) => ComptimeValue::I8(v as i8),
            (Some("u8"), CVal::Int(v, _)) => ComptimeValue::U8(v as u8),
            (Some("i16"), CVal::Int(v, _)) => ComptimeValue::I16(v as i16),
            (Some("u16"), CVal::Int(v, _)) => ComptimeValue::U16(v as u16),
            (Some("i32"), CVal::Int(v, _)) => ComptimeValue::I32(v as i32),
            (Some("u32"), CVal::Int(v, _)) => ComptimeValue::U32(v as u32),
            (Some("u64"), CVal::Int(v, _)) => ComptimeValue::U64(v as u64),
            (_, CVal::Int(v, _)) => ComptimeValue::I64(v as i64),
            (Some("f32"), CVal::Float(f, _)) => ComptimeValue::F32(f as f32),
            (_, CVal::Float(f, _)) => ComptimeValue::F64(f),
            (_, CVal::Str(_)) => return Err(ComptimeError::NotSupported(format!(
                "`{}` is a C macro that doesn't answer a number",
                call.name
            ))),
        })
    }

    /// Evaluate a comptime expression.
    pub fn eval_expr(&mut self, expr: &Expr) -> ComptimeResult<ComptimeValue> {
        match self.eval_expr_cf(expr)? {
            ControlFlow::Normal(v) => Ok(v),
            ControlFlow::Return(v) => Ok(v),
            ControlFlow::Break(..) => Err(ComptimeError::BreakOutsideLoop),
            ControlFlow::Continue(_) => Err(ComptimeError::ContinueOutsideLoop),
        }
    }

    fn eval_expr_cf(&mut self, expr: &Expr) -> ComptimeResult<ControlFlow> {
        if matches!(expr.kind, ExprKind::Int(..) | ExprKind::Float(..)) {
            if let Some(built) = self.eval_literal_call(expr.id) {
                return Ok(ControlFlow::Normal(built?));
            }
        }
        let value = match &expr.kind {
            // Literals. An explicit width suffix picks the variant so arithmetic
            // is checked at that width (type.overflow); unsuffixed defaults to
            // i64 (checked at the i64 boundary).
            ExprKind::Int(v, suffix) => {
                use rask_ast::token::IntSuffix;
                match suffix {
                    Some(IntSuffix::I8) => ComptimeValue::I8(*v as i8),
                    Some(IntSuffix::I16) => ComptimeValue::I16(*v as i16),
                    Some(IntSuffix::I32) => ComptimeValue::I32(*v as i32),
                    Some(IntSuffix::I64) => ComptimeValue::I64(*v as i64),
                    Some(IntSuffix::Isize) => if self.target.pointer_bits() == 32 {
                        ComptimeValue::I32(*v as i32)
                    } else {
                        ComptimeValue::I64(*v as i64)
                    },
                    Some(IntSuffix::U8) => ComptimeValue::U8(*v as u8),
                    Some(IntSuffix::U16) => ComptimeValue::U16(*v as u16),
                    Some(IntSuffix::U32) => ComptimeValue::U32(*v as u32),
                    Some(IntSuffix::U64) | Some(IntSuffix::U64ByMagnitude) => {
                        ComptimeValue::U64(*v as u64)
                    }
                    Some(IntSuffix::Usize) => if self.target.pointer_bits() == 32 {
                        ComptimeValue::U32(*v as u32)
                    } else {
                        ComptimeValue::U64(*v as u64)
                    },
                    Some(IntSuffix::I128) | Some(IntSuffix::I128ByMagnitude) => {
                        ComptimeValue::I128(*v)
                    }
                    // Above `i128::MAX` the token carries a bit pattern, so
                    // read it back as the unsigned value it stands for.
                    Some(IntSuffix::U128) | Some(IntSuffix::U128ByMagnitude) => {
                        ComptimeValue::U128(*v as u128)
                    }
                    None => ComptimeValue::I64(*v as i64),
                }
            }
            ExprKind::Float(v, _) => ComptimeValue::F64(*v),
            ExprKind::String(s) => ComptimeValue::String(s.clone()),
            ExprKind::Bytes(b) => ComptimeValue::Bytes(b.clone()),
            ExprKind::Char(c) => ComptimeValue::Char(*c),
            ExprKind::Bool(b) => ComptimeValue::Bool(*b),

            // `none`. The evaluator's optional is the shape `eval_presence_if`
            // already reads — an `Option` enum, `Some` with a payload or `None`
            // without. Nothing produced one before, so a `comptime func`
            // returning `T?` fell out of folding and its const ran at runtime
            // (#1072).
            ExprKind::None => Self::ct_none(),

            // Identifier
            ExprKind::Ident(name) => match self.env.get(name) {
                Some(v) => v.clone(),
                None => match self.fn_named_at(expr.id) {
                    Some(decl) => ComptimeValue::Function { name: name.clone(), decl },
                    None => return Err(ComptimeError::UndefinedVariable(name.clone())),
                },
            },

            // Binary operation (after desugaring, most become method calls)
            // But logical operators remain as binary
            ExprKind::Binary { op, left, right } => {
                self.eval_binary(*op, left, right)?
            }

            // Unary operation
            ExprKind::Unary { op, operand } => {
                self.eval_unary(*op, operand)?
            }

            // Function call
            ExprKind::Call { func, args } => {
                let arg_exprs: Vec<_> = args.iter().map(|a| &a.expr).collect();
                match self.c_macros.get(&expr.id).cloned() {
                    Some(call) => self.eval_c_macro(&call, &arg_exprs)?,
                    None => self.eval_call(func, &arg_exprs, expr.span)?,
                }
            }

            // Method call (from desugared operators)
            ExprKind::MethodCall { object, method, args, .. } => {
                let arg_exprs: Vec<_> = args.iter().map(|a| &a.expr).collect();
                self.eval_method_call(object, method, &arg_exprs)?
            }

            // Field access
            ExprKind::Field { object, field } => {
                // `Level.Low`: the checker typed the access as `Level`, and the
                // left side names no value in scope.
                let names_value = matches!(&object.kind, ExprKind::Ident(n) if self.env.get(n).is_some());
                if let Some(e) = self.enums.get(&expr.id).filter(|_| !names_value) {
                    if e.units.contains(field) {
                        return Ok(ControlFlow::Normal(ComptimeValue::Enum {
                            name: e.name.clone(),
                            variant: field.clone(),
                            data: None,
                        }));
                    }
                }
                let obj = self.eval_expr(object)?;
                match obj {
                    // A nominal type's `.value` is the value itself
                    // (`register_functions`); a struct field named `value`
                    // is the arm below.
                    ref scalar if field == "value" && !self.nominals.is_empty()
                        && !matches!(scalar, ComptimeValue::Struct { .. }) => scalar.clone(),
                    ComptimeValue::Struct { name, fields } => {
                        fields.get(field).cloned().ok_or_else(|| {
                            ComptimeError::NoSuchField {
                                ty: name,
                                field: field.clone(),
                            }
                        })?
                    }
                    other => return Err(ComptimeError::NotAStruct(other.type_name().to_string())),
                }
            }

            // Index access
            ExprKind::Index { object, index } => {
                let obj = self.eval_expr(object)?;
                let idx = self.eval_expr(index)?;
                // A map is keyed by whatever it's keyed by, so it reads the
                // index as a key rather than as a position.
                if let ComptimeValue::Map(entries) = &obj {
                    return match entries.iter().find(|(k, _)| ct_key_eq(k, &idx)) {
                        Some((_, v)) => Ok(ControlFlow::Normal(v.clone())),
                        None => Err(ComptimeError::Panic(format!(
                            "no entry for `{}` in the map",
                            idx.to_display_string()
                        ))),
                    };
                }
                let idx_val = idx.as_i64().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "integer".to_string(),
                    found: idx.type_name().to_string(),
                })? as usize;

                match obj {
                    ComptimeValue::Array(arr) => {
                        if idx_val >= arr.len() {
                            return Err(ComptimeError::IndexOutOfBounds {
                                index: idx_val,
                                len: arr.len(),
                            });
                        }
                        arr[idx_val].clone()
                    }
                    ComptimeValue::String(s) => {
                        let chars: Vec<char> = s.chars().collect();
                        if idx_val >= chars.len() {
                            return Err(ComptimeError::IndexOutOfBounds {
                                index: idx_val,
                                len: chars.len(),
                            });
                        }
                        ComptimeValue::Char(chars[idx_val])
                    }
                    _ => return Err(ComptimeError::TypeMismatch {
                        expected: "Array or String".to_string(),
                        found: obj.type_name().to_string(),
                    }),
                }
            }

            // Block expression
            ExprKind::Block(stmts) => {
                self.env.push_scope();
                let result = self.eval_block(stmts);
                self.env.pop_scope();
                return result;
            }

            // If expression
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                // OPT19: `if x? as v { … }` evaluates the scrutinee once and
                // binds its payload in the then branch.
                if let Some(flow) = self.eval_presence_if(cond, then_branch, else_branch.as_deref())? {
                    return Ok(flow);
                }

                let cond_val = self.eval_expr(cond)?;
                let cond_bool = cond_val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: cond_val.type_name().to_string(),
                })?;

                if cond_bool {
                    return self.eval_expr_cf(then_branch);
                } else if let Some(else_br) = else_branch {
                    return self.eval_expr_cf(else_br);
                } else {
                    ComptimeValue::Unit
                }
            }

            // Match expression
            ExprKind::Match { scrutinee, arms } => {
                // A `T or E` is matched by what it holds: `v: T` or an error
                // variant, never by an `Ok`/`Err` wrapper the source can't name.
                let value = match self.eval_expr(scrutinee)? {
                    ComptimeValue::Enum { name, data: Some(d), .. } if name == "Result" => *d,
                    v => v,
                };
                for arm in arms {
                    if self.pattern_matches(&arm.pattern, &value)? {
                        self.env.push_scope();
                        self.bind_pattern(&arm.pattern, &value)?;

                        // Check guard if present
                        if let Some(guard) = &arm.guard {
                            let guard_val = self.eval_expr(guard)?;
                            if !guard_val.as_bool().unwrap_or(false) {
                                self.env.pop_scope();
                                continue;
                            }
                        }

                        let result = self.eval_expr_cf(&arm.body);
                        self.env.pop_scope();
                        return result;
                    }
                }
                return Err(ComptimeError::NonExhaustiveMatch);
            }

            // Array literal
            ExprKind::Array(elems) => {
                let values: ComptimeResult<Vec<_>> = elems.iter().map(|e| self.eval_expr(e)).collect();
                ComptimeValue::Array(values?)
            }

            // Tuple literal
            ExprKind::Tuple(elems) => {
                let values: ComptimeResult<Vec<_>> = elems.iter().map(|e| self.eval_expr(e)).collect();
                ComptimeValue::Tuple(values?)
            }

            // Struct literal
            ExprKind::StructLit { name, fields, .. } => {
                let mut field_values = HashMap::new();
                for field in fields {
                    let value = self.eval_expr(&field.value)?;
                    field_values.insert(field.name.clone(), value);
                }
                ComptimeValue::Struct {
                    name: name.clone(),
                    fields: field_values,
                }
            }

            // Range expression
            ExprKind::Range { start, end, inclusive } => {
                // For now, just create an array of the range
                let start_val = if let Some(s) = start {
                    self.eval_expr(s)?.as_i64().unwrap_or(0)
                } else {
                    0
                };
                let end_val = if let Some(e) = end {
                    self.eval_expr(e)?.as_i64().unwrap_or(0)
                } else {
                    return Err(ComptimeError::NotSupported("unbounded range".to_string()));
                };

                let values: Vec<ComptimeValue> = if *inclusive {
                    (start_val..=end_val).map(ComptimeValue::I64).collect()
                } else {
                    (start_val..end_val).map(ComptimeValue::I64).collect()
                };
                ComptimeValue::Array(values)
            }

            // Nested comptime — already in comptime context, just evaluate the body
            ExprKind::Comptime { body } => {
                return self.eval_block(body);
            }

            // Closure — capture current environment and store for later call
            ExprKind::Closure { params, body, .. } => {
                let param_names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
                let captures = self.env.scopes.clone();
                ComptimeValue::Closure {
                    params: param_names,
                    body: body.clone(),
                    captures,
                }
            }

            // `assert` / `check` in a `comptime test` (std.testing/T11). Outside
            // one they can't be reached: nothing else asks this evaluator to run
            // a statement whose only effect is to fail.
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                let kind = match &expr.kind {
                    ExprKind::Assert { .. } => "assert",
                    _ => "check",
                };
                if self.eval_expr(condition)?.as_bool() == Some(true) {
                    ComptimeValue::Unit
                } else {
                    let mut label = self.describe_failed_condition(condition);
                    if let Some(m) = message {
                        if let Ok(ComptimeValue::String(text)) = self.eval_expr(m) {
                            label = if label.is_empty() { text } else { format!("{label} — {text}") };
                        }
                    }
                    return Err(ComptimeError::AssertionFailed { kind, label, span: expr.span });
                }
            }

            // A task needs a runtime, which compile time doesn't have (CT7).
            ExprKind::Spawn { .. } => {
                return Err(ComptimeError::ConcurrencyNotAllowed);
            }

            // Unsafe - not allowed
            ExprKind::Unsafe { .. } => {
                return Err(ComptimeError::UnsafeNotAllowed);
            }

            // If-let pattern match: if expr is Pattern { then } else { else }
            ExprKind::IfLet { expr, pattern, then_branch, else_branch, else_binding } => {
                let value = self.eval_expr(expr)?;
                if self.pattern_matches(pattern, &value)? {
                    self.env.push_scope();
                    self.bind_pattern(pattern, &value)?;
                    let result = self.eval_expr_cf(then_branch);
                    self.env.pop_scope();
                    return result;
                } else if let Some(else_br) = else_branch {
                    // ER22: `else as e` binds the branch the test ruled out.
                    // Comptime ignored the binding, so a body that used it failed
                    // with "undefined variable" — the same field the formatter
                    // was dropping (#805), one pass over. Same payload rule as
                    // the interpreter's.
                    self.env.push_scope();
                    if let Some(name) = else_binding {
                        let payload = match &value {
                            ComptimeValue::Enum { data: Some(inner), .. } => (**inner).clone(),
                            ComptimeValue::Enum { data: None, .. } => ComptimeValue::Unit,
                            other => other.clone(),
                        };
                        self.env.define(name.clone(), payload);
                    }
                    let result = self.eval_expr_cf(else_br);
                    self.env.pop_scope();
                    return result;
                } else {
                    ComptimeValue::Unit
                }
            }

            // Type cast: expr as Type
            ExprKind::Cast { expr, ty } => {
                let val = self.eval_expr(expr)?;
                match (&val, ty.bare_name().unwrap_or("")) {
                    // int → int
                    (ComptimeValue::I64(n), "i8") => ComptimeValue::I8(*n as i8),
                    (ComptimeValue::I64(n), "i16") => ComptimeValue::I16(*n as i16),
                    (ComptimeValue::I64(n), "i32") => ComptimeValue::I32(*n as i32),
                    (ComptimeValue::I64(n), "i64") => ComptimeValue::I64(*n),
                    (ComptimeValue::I64(n), "u8") => ComptimeValue::U8(*n as u8),
                    (ComptimeValue::I64(n), "u16") => ComptimeValue::U16(*n as u16),
                    (ComptimeValue::I64(n), "u32") => ComptimeValue::U32(*n as u32),
                    (ComptimeValue::I64(n), "u64") => ComptimeValue::U64(*n as u64),
                    (ComptimeValue::I64(n), "f64") => ComptimeValue::F64(*n as f64),
                    (ComptimeValue::I64(n), "f32") => ComptimeValue::F32(*n as f32),
                    // char → int
                    (ComptimeValue::Char(c), "i64" | "usize") => ComptimeValue::I64(*c as i64),
                    (ComptimeValue::Char(c), "u32") => ComptimeValue::U32(*c as u32),
                    (ComptimeValue::Char(c), "u8") => ComptimeValue::U8(*c as u8),
                    // int → char
                    (ComptimeValue::I64(n), "char") => {
                        char::from_u32(*n as u32)
                            .map(ComptimeValue::Char)
                            .unwrap_or(ComptimeValue::Char('\0'))
                    }
                    (ComptimeValue::U32(n), "char") => {
                        char::from_u32(*n)
                            .map(ComptimeValue::Char)
                            .unwrap_or(ComptimeValue::Char('\0'))
                    }
                    // float → int
                    (ComptimeValue::F64(f), "i64") => ComptimeValue::I64(*f as i64),
                    (ComptimeValue::F64(f), "i32") => ComptimeValue::I32(*f as i32),
                    (ComptimeValue::F64(f), "i16") => ComptimeValue::I16(*f as i16),
                    // int → int (small widths)
                    (ComptimeValue::I32(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::I16(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::I8(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::U8(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::U16(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::U32(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::U64(n), "i64") => ComptimeValue::I64(*n as i64),
                    (ComptimeValue::U8(n), "u32") => ComptimeValue::U32(*n as u32),
                    (ComptimeValue::I32(n), "i16") => ComptimeValue::I16(*n as i16),
                    // Already the type asked for.
                    _ if val.type_name() == ty.bare_name().unwrap_or("") => val,
                    // Any integer to any integer width, `usize` included. The
                    // checker lets `as` only widen (type.primitives/CV3), so the
                    // value carries over whole. Listed pair by pair, `3u32 as
                    // u64` wasn't a pair and came back still a `u32`.
                    (_, target) if val.as_int().is_some() && CtInt::from_name(target, self.target).is_some() => {
                        let kind = CtInt::from_name(target, self.target).expect("checked above");
                        match val.as_int().expect("checked above").0 {
                            CtNum::Signed(n) => kind.make(n),
                            CtNum::Big(n) => kind.make_u128(n),
                        }
                    }
                    (ComptimeValue::F32(f), "f64") => ComptimeValue::F64(*f as f64),
                    (ComptimeValue::F64(f), "f32") => ComptimeValue::F32(*f as f32),
                    // Anything else is a conversion this evaluator doesn't
                    // model, and the value can't stand in for its result:
                    // handed back unchanged, `Marker(v: 0) as any Opaque`
                    // came out a `Marker`, and its bytes went where an
                    // interface value belongs.
                    _ => {
                        let from = match &val {
                            ComptimeValue::Struct { name, .. } | ComptimeValue::Enum { name, .. } => name.as_str(),
                            other => other.type_name(),
                        };
                        return Err(ComptimeError::NotSupported(format!(
                            "converting a `{from}` with `as {}`",
                            ty.source()
                        )));
                    }
                }
            }

            // `x.to<T>()`, `wrap`, `clamp`, `round`, `floor`, `ceil`
            // (CV11–CV16): pure functions of a known value, with the same
            // answers the interpreter gives at run time.
            ExprKind::Convert { expr, target, kind } => {
                let val = self.eval_expr(expr)?;
                self.convert(val, target, *kind)?
            }

            // `r!` — the payload, or a compile-time panic naming what was there.
            ExprKind::Unwrap { expr, message, .. } => {
                let v = self.eval_expr(expr)?;
                match &v {
                    ComptimeValue::Enum { variant, data, .. } if variant == "Some" || variant == "Ok" => {
                        data.as_ref().map(|d| (**d).clone()).unwrap_or(ComptimeValue::Unit)
                    }
                    ComptimeValue::Enum { variant, data, .. } if variant == "None" || variant == "Err" => {
                        let what = match (variant.as_str(), data) {
                            ("Err", Some(e)) => format!("unwrapped an error: {}", show(e)),
                            _ => "unwrapped none".to_string(),
                        };
                        let text = match message {
                            Some(m) => format!("{m}: {what}"),
                            None => what,
                        };
                        return Err(ComptimeError::Panic(text));
                    }
                    other => other.clone(),
                }
            }

            // `try r` — the payload, or the error or `none` leaves the
            // function it's in, wrapped as it came.
            ExprKind::Try { expr } => {
                let v = self.eval_expr(expr)?;
                match &v {
                    ComptimeValue::Enum { variant, .. } if variant == "None" || variant == "Err" => {
                        return Ok(ControlFlow::Return(v));
                    }
                    ComptimeValue::Enum { variant, data, .. } if variant == "Some" || variant == "Ok" => {
                        data.as_ref().map(|d| (**d).clone()).unwrap_or(ComptimeValue::Unit)
                    }
                    other => other.clone(),
                }
            }

            // `a ?? b` — the payload when there is one, `b` when there isn't.
            ExprKind::NullCoalesce { value, default } => {
                let v = self.eval_expr(value)?;
                match Self::ct_payload(&v) {
                    Some(payload) => payload,
                    None => self.eval_expr(default)?,
                }
            }

            // Other expressions not yet supported. Naming the form matters —
            // this used to report `Discriminant(23)`, which tells a reader
            // nothing about which line to change. `expr_kind_name` is
            // exhaustive on purpose, so a new variant can't go unnamed.
            _ => {
                let kind_name = format!("`{}`", rask_ast::expr::expr_kind_name(&expr.kind));
                return Err(ComptimeError::NotSupported(kind_name));
            }
        };

        Ok(ControlFlow::Normal(value))
    }

    /// What the caret under a failed `assert` says: `left: 2, right: 3`. The
    /// diagnostic already prints the source line, so the operator and operands
    /// aren't repeated — unlike the runtime message, which has no source to
    /// show. Desugaring has turned `a == b` into `a.eq(b)` and `a != b` into
    /// `!a.eq(b)`, so both operands are still there to re-evaluate. Anything
    /// that isn't a comparison gets no label.
    fn describe_failed_condition(&mut self, condition: &Expr) -> String {
        let operands = match &condition.kind {
            ExprKind::MethodCall { object, method, args, .. }
                if args.len() == 1 && is_comparison_method(method) =>
            {
                Some((object.as_ref(), &args[0].expr))
            }
            ExprKind::Unary { op: UnaryOp::Not, operand } => match &operand.kind {
                ExprKind::MethodCall { object, method, args, .. }
                    if method == "eq" && args.len() == 1 =>
                {
                    Some((object.as_ref(), &args[0].expr))
                }
                _ => None,
            },
            _ => None,
        };
        let Some((left, right)) = operands else {
            return String::new();
        };
        match (self.eval_expr(left), self.eval_expr(right)) {
            (Ok(l), Ok(r)) => format!("left: {}, right: {}", show(&l), show(&r)),
            _ => String::new(),
        }
    }

    /// Run a `comptime test` body (std.testing/T11) in its own scope. The value
    /// is thrown away — a test either falls off the end or fails.
    pub fn eval_test_block(&mut self, stmts: &[Stmt]) -> ComptimeResult<()> {
        self.env.push_scope();
        let result = self.eval_block(stmts);
        self.env.pop_scope();
        result.map(|_| ())
    }

    /// Evaluate a block of statements and return the final value.
    pub fn eval_block_to_value(&mut self, stmts: &[Stmt]) -> ComptimeResult<ComptimeValue> {
        match self.eval_block(stmts)? {
            ControlFlow::Normal(v) | ControlFlow::Return(v) => Ok(v),
            ControlFlow::Break(..) => Err(ComptimeError::BreakOutsideLoop),
            ControlFlow::Continue(_) => Err(ComptimeError::ContinueOutsideLoop),
        }
    }

    pub(crate) fn eval_block(&mut self, stmts: &[Stmt]) -> ComptimeResult<ControlFlow> {
        let mut last_value = ComptimeValue::Unit;

        for stmt in stmts {
            match self.eval_stmt(stmt)? {
                ControlFlow::Normal(v) => last_value = v,
                cf @ ControlFlow::Return(_) => return Ok(cf),
                cf @ (ControlFlow::Break(..) | ControlFlow::Continue(_)) => return Ok(cf),
            }
        }

        Ok(ControlFlow::Normal(last_value))
    }

    /// Retype an integer value to a declared width, refusing rather than
    /// truncating if it doesn't fit (CT1).
    ///
    /// A non-integer value passes through: an annotation this doesn't recognise
    /// isn't an integer width, and nothing else here needs re-widening.
    fn coerce_int_width(value: ComptimeValue, kind: CtInt) -> ComptimeResult<ComptimeValue> {
        let Some((num, _)) = value.as_int() else { return Ok(value) };
        if kind == CtInt::U128 {
            return num
                .to_u128()
                .map(ComptimeValue::U128)
                .ok_or_else(|| ComptimeError::IntegerOverflow(format!(
                    "{} is outside u128 range {}", num, kind.range_text()
                )));
        }
        let n = num.to_i128().ok_or_else(|| ComptimeError::IntegerOverflow(format!(
            "{} is outside {} range {}", num, kind.name(), kind.range_text()
        )))?;
        if n < kind.min() || n > kind.max() {
            return Err(ComptimeError::IntegerOverflow(format!(
                "{} is outside {} range {}", n, kind.name(), kind.range_text()
            )));
        }
        Ok(kind.make(n))
    }

    /// `if x? as v { … }`.
    ///
    /// `Ok(None)` when the condition isn't a presence test with a name, so the
    /// caller evaluates it as an ordinary bool. Otherwise the scrutinee is
    /// evaluated once, not the condition, which would evaluate it twice.
    fn eval_presence_if(
        &mut self,
        cond: &Expr,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
    ) -> ComptimeResult<Option<ControlFlow>> {
        let ExprKind::IsPresent { expr: inner, binding: Some(name) } = &cond.kind else {
            return Ok(None);
        };
        let value = self.eval_expr(inner)?;
        let (variant, payload) = match &value {
            ComptimeValue::Enum { variant, data, .. } => {
                (variant.clone(), data.as_ref().map(|d| (**d).clone()))
            }
            _ => return Ok(None),
        };
        if matches!(variant.as_str(), "Some" | "Ok") {
            self.env.push_scope();
            self.env.define(name.clone(), payload.unwrap_or(ComptimeValue::Unit));
            let result = self.eval_expr_cf(then_branch);
            self.env.pop_scope();
            return result.map(Some);
        }
        match else_branch {
            Some(else_br) => self.eval_expr_cf(else_br).map(Some),
            None => Ok(Some(ControlFlow::Normal(ComptimeValue::Unit))),
        }
    }

    fn eval_stmt(&mut self, stmt: &Stmt) -> ComptimeResult<ControlFlow> {
        match &stmt.kind {
            StmtKind::Expr(e) => self.eval_expr_cf(e),

            StmtKind::Mut { name, ty, init, .. } | StmtKind::Let { name, ty, init, .. } => {
                let value = self.eval_expr(init)?;
                // The annotation decides the width. Without this the value kept
                // whatever width its literal evaluated to, so `let a: u128 = <fits
                // in u64>` bound a `u64` — and a fold of it came out `u64`-wide,
                // which printed the same digits and compared unequal against a
                // `u128` (#826).
                let value = match ty.as_ref().and_then(|t| t.bare_name()).and_then(|n| CtInt::from_name(n, self.target)) {
                    Some(kind) => Self::coerce_int_width(value, kind)?,
                    None => value,
                };
                self.env.define(name.clone(), value);
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            StmtKind::MutTuple { patterns, init } | StmtKind::LetTuple { patterns, init } => {
                let value = self.eval_expr(init)?;
                if let ComptimeValue::Tuple(values) = value {
                    let names: Vec<&str> = rask_ast::stmt::tuple_pats_flat_names(patterns);
                    if values.len() != names.len() {
                        return Err(ComptimeError::TypeMismatch {
                            expected: format!("tuple of {} elements", names.len()),
                            found: format!("tuple of {} elements", values.len()),
                        });
                    }
                    for (name, val) in names.iter().zip(values) {
                        self.env.define(name.to_string(), val);
                    }
                } else {
                    return Err(ComptimeError::TypeMismatch {
                        expected: "tuple".to_string(),
                        found: value.type_name().to_string(),
                    });
                }
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            // `let Circle(r) = s else { … }`: the else runs on a miss and
            // diverges; on a match the pattern's names are bound here.
            StmtKind::LetPattern { pattern, init, else_branch: Some(else_branch), .. } => {
                let value = self.eval_expr(init)?;
                if !self.pattern_matches(pattern, &value)? {
                    return self.eval_expr_cf(else_branch);
                }
                self.bind_pattern(pattern, &value)?;
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            // `let Point(x, ..) = p` — bind the fields the pattern names.
            StmtKind::LetPattern { pattern, init, else_branch: None, .. } => {
                let value = self.eval_expr(init)?;
                let PatternKind::Struct { fields: pat_fields, .. } = &pattern.kind else {
                    return Err(ComptimeError::NotSupported(
                        "destructuring binding on a non-struct pattern".to_string(),
                    ));
                };
                let ComptimeValue::Struct { fields, .. } = value else {
                    return Err(ComptimeError::TypeMismatch {
                        expected: "struct".to_string(),
                        found: value.type_name().to_string(),
                    });
                };
                for (field_name, pat) in pat_fields {
                    let Some(val) = fields.get(field_name) else {
                        return Err(ComptimeError::NotSupported(format!(
                            "no field `{}` to bind", field_name
                        )));
                    };
                    let PatternKind::Ident(binding) = &pat.kind else {
                        return Err(ComptimeError::NotSupported(
                            "only a name can bind a field at comptime".to_string(),
                        ));
                    };
                    self.env.define(binding.clone(), val.clone());
                }
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            StmtKind::Assign { target, value, .. } => {
                let val = self.eval_expr(value)?;
                if let ExprKind::Ident(name) = &target.kind {
                    if !self.env.assign(name, val) {
                        return Err(ComptimeError::UndefinedVariable(name.clone()));
                    }
                } else {
                    return Err(ComptimeError::NotSupported("complex assignment target".to_string()));
                }
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            StmtKind::Return(expr) => {
                let value = if let Some(e) = expr {
                    self.eval_expr(e)?
                } else {
                    ComptimeValue::Unit
                };
                Ok(ControlFlow::Return(value))
            }

            StmtKind::Break { label, value } => {
                let val = if let Some(v) = value {
                    Some(self.eval_expr(v)?)
                } else {
                    None
                };
                Ok(ControlFlow::Break(label.clone(), val))
            }

            StmtKind::Continue(label) => Ok(ControlFlow::Continue(label.clone())),

            StmtKind::While { label, cond, body } => {
                loop {
                    self.env.count_branch()?;

                    let cond_val = self.eval_expr(cond)?;
                    let cond_bool = cond_val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                        expected: "bool".to_string(),
                        found: cond_val.type_name().to_string(),
                    })?;

                    if !cond_bool {
                        break;
                    }

                    self.env.push_scope();
                    match self.eval_block(body)?.in_loop(label.as_ref()) {
                        LoopStep::Next => {}
                        LoopStep::Exit(v) => {
                            self.env.pop_scope();
                            return Ok(ControlFlow::Normal(v));
                        }
                        LoopStep::Leave(cf) => {
                            self.env.pop_scope();
                            return Ok(cf);
                        }
                    }
                    self.env.pop_scope();
                }
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            StmtKind::Loop { label, body } => {
                loop {
                    self.env.count_branch()?;

                    self.env.push_scope();
                    match self.eval_block(body)?.in_loop(label.as_ref()) {
                        LoopStep::Next => {}
                        LoopStep::Exit(v) => {
                            self.env.pop_scope();
                            return Ok(ControlFlow::Normal(v));
                        }
                        LoopStep::Leave(cf) => {
                            self.env.pop_scope();
                            return Ok(cf);
                        }
                    }
                    self.env.pop_scope();
                }
            }

            StmtKind::For { label, binding, iter, body, .. } => {
                let iter_val = self.eval_expr(iter)?;
                let items = match iter_val {
                    ComptimeValue::Array(arr) => arr,
                    ComptimeValue::String(s) => s.chars().map(ComptimeValue::Char).collect(),
                    _ => return Err(ComptimeError::TypeMismatch {
                        expected: "iterable".to_string(),
                        found: iter_val.type_name().to_string(),
                    }),
                };

                for item in items {
                    self.env.count_branch()?;

                    self.env.push_scope();
                    match binding {
                        ForBinding::Single(name) => self.env.define(name.clone(), item),
                        ForBinding::Tuple(names) => {
                            if let ComptimeValue::Array(fields) = item {
                                for (i, name) in names.iter().enumerate() {
                                    let val = fields.get(i).cloned().unwrap_or(ComptimeValue::Unit);
                                    self.env.define(name.clone(), val);
                                }
                            }
                        }
                    }

                    match self.eval_block(body)?.in_loop(label.as_ref()) {
                        LoopStep::Next => {}
                        LoopStep::Exit(v) => {
                            self.env.pop_scope();
                            return Ok(ControlFlow::Normal(v));
                        }
                        LoopStep::Leave(cf) => {
                            self.env.pop_scope();
                            return Ok(cf);
                        }
                    }
                    self.env.pop_scope();
                }
                Ok(ControlFlow::Normal(ComptimeValue::Unit))
            }

            StmtKind::Comptime(body) => {
                // Already at comptime, just evaluate the block
                self.eval_block(body)
            }

            StmtKind::ComptimeFor { binding, iter, body } => {
                // CT48: Evaluate the iterable and unroll
                let iter_val = self.eval_expr(iter)?;
                match iter_val {
                    ComptimeValue::Array(items) => {
                        for item in items {
                            self.env.push_scope();
                            match binding {
                                rask_ast::stmt::ForBinding::Single(name) => {
                                    self.env.define(name.clone(), item);
                                }
                                rask_ast::stmt::ForBinding::Tuple(names) => {
                                    if let ComptimeValue::Array(elems) = item {
                                        for (i, name) in names.iter().enumerate() {
                                            let v = elems.get(i).cloned()
                                                .unwrap_or(ComptimeValue::Unit);
                                            self.env.define(name.clone(), v);
                                        }
                                    }
                                }
                            }
                            // `break` and `continue` act on this loop (CT70).
                            match self.eval_block(body)?.in_loop(None) {
                                LoopStep::Next => {}
                                LoopStep::Exit(_) => {
                                    self.env.pop_scope();
                                    return Ok(ControlFlow::Normal(ComptimeValue::Unit));
                                }
                                LoopStep::Leave(cf) => {
                                    self.env.pop_scope();
                                    return Ok(cf);
                                }
                            }
                            self.env.pop_scope();
                        }
                        Ok(ControlFlow::Normal(ComptimeValue::Unit))
                    }
                    _ => Err(ComptimeError::NotSupported(
                        "comptime for requires a comptime-known iterable".to_string()
                    )),
                }
            }

            StmtKind::Ensure { .. } => {
                // Ensure blocks are runtime-only
                Err(ComptimeError::NotSupported("ensure blocks at comptime".to_string()))
            }

            StmtKind::WhileLet { .. } => {
                Err(ComptimeError::NotSupported("while-let at comptime".to_string()))
            }

            StmtKind::Discard { .. } => Ok(ControlFlow::Normal(ComptimeValue::Unit)),
        }
    }

    fn eval_binary(&mut self, op: BinOp, left: &Expr, right: &Expr) -> ComptimeResult<ComptimeValue> {
        // Only logical operators should reach here (And, Or)
        // Other operators are desugared to method calls
        match op {
            BinOp::And => {
                let left_val = self.eval_expr(left)?;
                let left_bool = left_val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: left_val.type_name().to_string(),
                })?;
                if !left_bool {
                    return Ok(ComptimeValue::Bool(false));
                }
                let right_val = self.eval_expr(right)?;
                let right_bool = right_val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: right_val.type_name().to_string(),
                })?;
                Ok(ComptimeValue::Bool(right_bool))
            }
            BinOp::Or => {
                let left_val = self.eval_expr(left)?;
                let left_bool = left_val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: left_val.type_name().to_string(),
                })?;
                if left_bool {
                    return Ok(ComptimeValue::Bool(true));
                }
                let right_val = self.eval_expr(right)?;
                let right_bool = right_val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: right_val.type_name().to_string(),
                })?;
                Ok(ComptimeValue::Bool(right_bool))
            }
            // Other operators should be desugared to method calls
            _ => Err(ComptimeError::NotSupported(format!("binary operator {:?} (should be desugared)", op))),
        }
    }

    fn eval_unary(&mut self, op: UnaryOp, operand: &Expr) -> ComptimeResult<ComptimeValue> {
        let val = self.eval_expr(operand)?;
        match op {
            UnaryOp::Not => {
                let b = val.as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: val.type_name().to_string(),
                })?;
                Ok(ComptimeValue::Bool(!b))
            }
            UnaryOp::Neg => {
                // Should be desugared to .neg() but handle directly for primitives
                match val {
                    ComptimeValue::I8(v) => Ok(ComptimeValue::I8(-v)),
                    ComptimeValue::I16(v) => Ok(ComptimeValue::I16(-v)),
                    ComptimeValue::I32(v) => Ok(ComptimeValue::I32(-v)),
                    ComptimeValue::I64(v) => Ok(ComptimeValue::I64(-v)),
                    ComptimeValue::F32(v) => Ok(ComptimeValue::F32(-v)),
                    ComptimeValue::F64(v) => Ok(ComptimeValue::F64(-v)),
                    _ => Err(ComptimeError::TypeMismatch {
                        expected: "numeric".to_string(),
                        found: val.type_name().to_string(),
                    }),
                }
            }
            UnaryOp::BitNot => {
                match val {
                    ComptimeValue::I8(v) => Ok(ComptimeValue::I8(!v)),
                    ComptimeValue::I16(v) => Ok(ComptimeValue::I16(!v)),
                    ComptimeValue::I32(v) => Ok(ComptimeValue::I32(!v)),
                    ComptimeValue::I64(v) => Ok(ComptimeValue::I64(!v)),
                    ComptimeValue::U8(v) => Ok(ComptimeValue::U8(!v)),
                    ComptimeValue::U16(v) => Ok(ComptimeValue::U16(!v)),
                    ComptimeValue::U32(v) => Ok(ComptimeValue::U32(!v)),
                    ComptimeValue::U64(v) => Ok(ComptimeValue::U64(!v)),
                    _ => Err(ComptimeError::TypeMismatch {
                        expected: "integer".to_string(),
                        found: val.type_name().to_string(),
                    }),
                }
            }
            UnaryOp::Ref => {
                Err(ComptimeError::NotSupported("references at comptime".to_string()))
            }
            UnaryOp::Deref => {
                Err(ComptimeError::NotSupported("pointer dereference at comptime".to_string()))
            }
            // No heap at comptime — `own` is transparent, same as OW5 at runtime,
            // so the operand's value *is* the answer.
            UnaryOp::Heap => Ok(val),
        }
    }

    fn eval_call(&mut self, func: &Expr, args: &[&Expr], span: rask_ast::Span) -> ComptimeResult<ComptimeValue> {
        // Evaluate arguments first
        let arg_values: ComptimeResult<Vec<_>> = args.iter().map(|a| self.eval_expr(a)).collect();
        let arg_values = arg_values?;

        // A variable shadows a function of the same name; a variable can hold
        // a closure or a function value (`const PICK = answer`).
        if let Some(name) = func.name() {
            match self.env.get(name).cloned() {
                Some(callee @ (ComptimeValue::Closure { .. } | ComptimeValue::Function { .. })) => {
                    return self.call_value(callee, arg_values);
                }
                Some(_) => {}
                None => {
                    if let Some(func_decl) = self.fn_named_at(func.id).and_then(|d| self.env.fns.get(&d)).cloned() {
                        self.env.count_branch()?;
                        return self.call_function(&func_decl, arg_values).map_err(|e| match e {
                            ComptimeError::Unimplemented { message, at, function, mut calls } => {
                                calls.push(ComptimeCall { function: name.to_string(), span });
                                ComptimeError::Unimplemented { message, at, function, calls }
                            }
                            other => other,
                        });
                    }
                }
            }

            // `Cents(250)`: a nominal type is its one value.
            if self.nominals.contains(name) && self.env.get(name).is_none() {
                if let [value] = arg_values.as_slice() {
                    return Ok(value.clone());
                }
            }

            // Check for builtin functions
            return self.call_builtin(name, arg_values, span);
        }

        // Static method call: Type.method(args) — e.g. Vec.new()
        if let ExprKind::Field { object, field } = &func.kind {
            if let Some(type_name) = object.name() {
                return self.call_static_method(type_name, field, arg_values);
            }
        }

        let callee = self.eval_expr(func)?;
        self.call_value(callee, arg_values)
    }

    /// Call a closure or a function value.
    fn call_value(&mut self, callee: ComptimeValue, args: Vec<ComptimeValue>) -> ComptimeResult<ComptimeValue> {
        self.env.count_branch()?;
        match callee {
            ComptimeValue::Closure { params, body, captures } => self.call_closure(&params, &body, &captures, args),
            ComptimeValue::Function { name, decl } => match self.env.fns.get(&decl).cloned() {
                Some(decl) => self.call_function(&decl, args),
                None => Err(ComptimeError::UndefinedFunction(name)),
            },
            other => Err(ComptimeError::NotSupported(format!("calling a `{}`", other.type_name()))),
        }
    }

    fn eval_method_call(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[&Expr],
    ) -> ComptimeResult<ComptimeValue> {
        // Static method call on a type: Vec.new(), Map.new()
        if let Some(name) = object.name() {
            if !self.env.get(name).is_some() && is_comptime_type(name) {
                let arg_values: ComptimeResult<Vec<_>> = args.iter().map(|a| self.eval_expr(a)).collect();
                let arg_values = arg_values?;
                return self.call_static_method(name, method, arg_values);
            }
            // A program type's own function: `Fixed.from_int(3)`.
            if self.env.get(name).is_none() && self.env.get_type_function(&format!("{name}.{method}")).is_some() {
                let arg_values: ComptimeResult<Vec<_>> = args.iter().map(|a| self.eval_expr(a)).collect();
                return self.call_type_function(name, method, arg_values?);
            }
        }

        // Mutating Vec methods: push, pop — need to update the variable in-place
        if matches!(method, "push" | "pop" | "insert" | "remove" | "clear") {
            if let Some(var_name) = object.name() {
                let arg_values: ComptimeResult<Vec<_>> = args.iter().map(|a| self.eval_expr(a)).collect();
                let arg_values = arg_values?;
                return self.call_mutating_vec_method(var_name, method, &arg_values);
            }
        }

        let obj = self.eval_expr(object)?;
        let arg_values: ComptimeResult<Vec<_>> = args.iter().map(|a| self.eval_expr(a)).collect();
        let arg_values = arg_values?;

        // Handle primitive methods (from desugared operators) + Vec read methods
        self.call_primitive_method(&obj, method, &arg_values)
    }

    fn call_function(
        &mut self,
        func: &FnDecl,
        args: Vec<ComptimeValue>,
    ) -> ComptimeResult<ComptimeValue> {
        if func.params.len() != args.len() {
            return Err(ComptimeError::TypeMismatch {
                expected: format!("{} arguments", func.params.len()),
                found: format!("{} arguments", args.len()),
            });
        }

        self.env.push_call()?; // CT29: stack depth check
        self.env.push_scope();

        // Bind parameters at their declared widths, same rule as a `let`
        // annotation (#826): the value keeps whatever width the argument
        // expression evaluated to otherwise, which is a different type from the
        // one the signature promises.
        for (param, value) in func.params.iter().zip(args) {
            let value = match param.ty.as_ref().and_then(|t| t.bare_name()).and_then(|n| CtInt::from_name(n, self.target)) {
                Some(kind) => Self::coerce_int_width(value, kind)?,
                None => value,
            };
            self.env.define(param.name.clone(), value);
        }

        // Execute body
        let result = self.eval_block(&func.body);
        self.env.pop_scope();
        self.env.pop_call();

        // The innermost function a `todo()` unwinds out of is the one holding it.
        let result = result.map_err(|e| match e {
            ComptimeError::Unimplemented { message, at, function: None, calls } => {
                ComptimeError::Unimplemented { message, at, function: Some(func.name.clone()), calls }
            }
            other => other,
        });
        let value = result?.value();
        // The declared return type decides the width too. Without it
        // `comptime func big() -> i32 { return 2147483647 }` handed back an
        // `i64`, so `big() + 1` was i64 arithmetic — no overflow — and the
        // out-of-range 2147483648 went into an `i32` const with no diagnostic,
        // where CT1 says comptime overflow is a compile error (#325).
        // A `-> T?` hands back an optional, so a bare `T` is wrapped here
        // rather than at every `return` in the body. Already-optional values
        // (a `none`, or a result passed straight through) go as they are.
        let ret = func.ret_ty.as_ref();
        if matches!(ret, Some(rask_ast::ty::TypeExpr::Optional(_))) {
            return Ok(Self::ct_some(value));
        }
        match ret.and_then(|t| t.bare_name()).and_then(|n| CtInt::from_name(n, self.target)) {
            Some(kind) => Self::coerce_int_width(value, kind),
            None => Ok(value),
        }
    }

    fn ct_ok(value: ComptimeValue) -> ComptimeValue {
        ComptimeValue::Enum {
            name: "Result".to_string(),
            variant: "Ok".to_string(),
            data: Some(Box::new(value)),
        }
    }

    /// A failed conversion: `ConvertError.<variant>` on the error side.
    fn ct_convert_err(variant: &str) -> ComptimeValue {
        ComptimeValue::Enum {
            name: "Result".to_string(),
            variant: "Err".to_string(),
            data: Some(Box::new(ComptimeValue::Enum {
                name: "ConvertError".to_string(),
                variant: variant.to_string(),
                data: None,
            })),
        }
    }

    /// One conversion form applied to a known value (type.primitives/CV11–CV16).
    /// Total forms answer the value; fallible ones answer `T or ConvertError`,
    /// and the internal checked form answers `T?`.
    fn convert(
        &self,
        val: ComptimeValue,
        target: &rask_ast::ty::TypeExpr,
        kind: rask_ast::expr::ConvertKind,
    ) -> ComptimeResult<ComptimeValue> {
        use rask_ast::expr::ConvertKind as K;
        let name = target.bare_name().unwrap_or("");
        let unsupported = |val: &ComptimeValue| {
            ComptimeError::NotSupported(format!(
                "converting a `{}` to `{}`",
                val.type_name(),
                target.source()
            ))
        };

        if matches!(name, "f32" | "f64") {
            let narrow = |f: f64| if name == "f32" { ComptimeValue::F32(f as f32) } else { ComptimeValue::F64(f) };
            let (wide, exact) = match (val.as_int(), val.as_f64()) {
                (Some((CtNum::Signed(n), _)), _) => (n as f64, (n as f64) as i128 == n),
                (Some((CtNum::Big(n), _)), _) => (n as f64, (n as f64) as u128 == n),
                (None, Some(f)) => (f, true),
                (None, None) => return Err(unsupported(&val)),
            };
            return match kind {
                // Rounds to the nearest representable value; ±infinity past
                // the f32 range is IEEE's answer, not an error.
                K::Round => Ok(narrow(wide)),
                K::To => {
                    let narrowed = if name == "f32" { wide as f32 as f64 } else { wide };
                    if !exact || (!wide.is_nan() && narrowed != wide) {
                        Ok(Self::ct_convert_err("NotExact"))
                    } else {
                        Ok(Self::ct_ok(narrow(wide)))
                    }
                }
                _ => Err(unsupported(&val)),
            };
        }

        let Some(t) = CtInt::from_name(name, self.target) else {
            return Err(unsupported(&val));
        };
        // The source as a signed or unsigned 128-bit number.
        let fits = |n: CtNum| match n {
            CtNum::Signed(v) => {
                if t == CtInt::U128 { v >= 0 } else { v >= t.min() && v <= t.max() }
            }
            CtNum::Big(v) => v <= t.max_u128(),
        };
        let store = |n: CtNum| match n {
            CtNum::Signed(v) => t.make(v),
            CtNum::Big(v) => t.make_u128(v),
        };

        if let Some((n, _)) = val.as_int() {
            return match kind {
                // The low bits, read at the target's width and signedness.
                K::Wrap => Ok(match (t, n) {
                    (CtInt::U128, CtNum::Signed(v)) => ComptimeValue::U128(v as u128),
                    (CtInt::U128, CtNum::Big(v)) => ComptimeValue::U128(v),
                    (_, CtNum::Signed(v)) => t.make(t.wrap(v)),
                    (_, CtNum::Big(v)) => t.make(t.wrap(v as i128)),
                }),
                K::Clamp => Ok(if fits(n) {
                    store(n)
                } else {
                    match n {
                        CtNum::Signed(v) if v < 0 => t.make(t.min()),
                        _ => t.make_u128(t.max_u128()),
                    }
                }),
                K::To => Ok(if fits(n) { Self::ct_ok(store(n)) } else { Self::ct_convert_err("OutOfRange") }),
                K::CheckedOption => Ok(if fits(n) { Self::ct_some(store(n)) } else { Self::ct_none() }),
                // round, floor and ceil to an integer take a float.
                K::Round | K::Floor | K::Ceil => Err(unsupported(&val)),
            };
        }

        let Some(f) = val.as_f64() else {
            return Err(unsupported(&val));
        };
        let rounded = match kind {
            K::To => f,
            K::Round => f.round_ties_even(),
            K::Floor => f.floor(),
            K::Ceil => f.ceil(),
            K::Wrap | K::Clamp | K::CheckedOption => return Err(unsupported(&val)),
        };
        if f.is_nan() || f.is_infinite() {
            return Ok(Self::ct_convert_err("NotFinite"));
        }
        if kind == K::To && f.fract() != 0.0 {
            return Ok(Self::ct_convert_err("NotExact"));
        }
        // u128's ceiling doesn't fit an i128, so it's checked as a float.
        let above = if t == CtInt::U128 {
            rounded >= 340282366920938463463374607431768211456.0
        } else {
            rounded > t.max() as f64
        };
        if rounded < t.min() as f64 || above {
            return Ok(Self::ct_convert_err("OutOfRange"));
        }
        Ok(Self::ct_ok(if rounded < 0.0 {
            t.make(rounded as i128)
        } else {
            t.make_u128(rounded as u128)
        }))
    }

    /// The absent optional.
    fn ct_none() -> ComptimeValue {
        ComptimeValue::Enum {
            name: "Option".to_string(),
            variant: "None".to_string(),
            data: None,
        }
    }

    /// `value` as a present optional, unless it already is one.
    fn ct_some(value: ComptimeValue) -> ComptimeValue {
        if let ComptimeValue::Enum { name, .. } = &value {
            if name == "Option" {
                return value;
            }
        }
        ComptimeValue::Enum {
            name: "Option".to_string(),
            variant: "Some".to_string(),
            data: Some(Box::new(value)),
        }
    }

    /// What's inside a present optional or result, or `None` for an absent
    /// one. A value that isn't a wrapper at all is its own payload — that's
    /// what makes `x ?? y` work on something already unwrapped.
    fn ct_payload(value: &ComptimeValue) -> Option<ComptimeValue> {
        match value {
            ComptimeValue::Enum { variant, data, .. } if variant == "None" => {
                let _ = data;
                None
            }
            ComptimeValue::Enum { variant, data, .. } if variant == "Some" || variant == "Ok" => {
                Some(data.as_ref().map(|d| (**d).clone()).unwrap_or(ComptimeValue::Unit))
            }
            other => Some(other.clone()),
        }
    }

    fn call_closure(
        &mut self,
        params: &[String],
        body: &Expr,
        captures: &[HashMap<String, ComptimeValue>],
        args: Vec<ComptimeValue>,
    ) -> ComptimeResult<ComptimeValue> {
        if params.len() != args.len() {
            return Err(ComptimeError::TypeMismatch {
                expected: format!("{} arguments", params.len()),
                found: format!("{} arguments", args.len()),
            });
        }

        self.env.push_call()?; // CT29: stack depth check

        // Swap in the captured environment, preserving current env
        let saved_scopes = std::mem::replace(&mut self.env.scopes, captures.to_vec());

        // New scope for parameters
        self.env.push_scope();
        for (name, value) in params.iter().zip(args) {
            self.env.define(name.clone(), value);
        }

        let result = self.eval_expr_cf(body);

        // Restore original environment
        self.env.scopes = saved_scopes;
        self.env.pop_call();

        Ok(result?.value())
    }

    fn call_builtin(&mut self, name: &str, args: Vec<ComptimeValue>, span: rask_ast::Span) -> ComptimeResult<ComptimeValue> {
        match name {
            "panic" => {
                let msg = if args.is_empty() {
                    "explicit panic".to_string()
                } else if let Some(ComptimeValue::String(s)) = args.first() {
                    s.clone()
                } else {
                    format!("{:?}", args.first())
                };
                Err(ComptimeError::Panic(msg))
            }
            "todo" => {
                let message = match args.first() {
                    Some(ComptimeValue::String(s)) => Some(s.clone()),
                    _ => None,
                };
                Err(ComptimeError::Unimplemented { message, at: span, function: None, calls: Vec::new() })
            }
            "unreachable" => {
                let msg = if let Some(ComptimeValue::String(s)) = args.first() {
                    format!("entered unreachable code: {}", s)
                } else {
                    "entered unreachable code".to_string()
                };
                Err(ComptimeError::Panic(msg))
            }
            "println" | "print" => {
                // At comptime, these are no-ops (or could be @comptime_print)
                Ok(ComptimeValue::Unit)
            }
            "assert" => {
                if args.is_empty() {
                    return Err(ComptimeError::TypeMismatch {
                        expected: "1 argument".to_string(),
                        found: "0 arguments".to_string(),
                    });
                }
                let cond = args[0].as_bool().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "bool".to_string(),
                    found: args[0].type_name().to_string(),
                })?;
                if !cond {
                    Err(ComptimeError::Panic("assertion failed".to_string()))
                } else {
                    Ok(ComptimeValue::Unit)
                }
            }
            _ => Err(ComptimeError::UndefinedFunction(name.to_string())),
        }
    }

    /// Handle static method calls on types: Vec.new(), Map.new(), etc.
    fn call_static_method(
        &mut self,
        type_name: &str,
        method: &str,
        args: Vec<ComptimeValue>,
    ) -> ComptimeResult<ComptimeValue> {
        match (type_name, method) {
            ("Vec", "new") => Ok(ComptimeValue::Array(Vec::new())),
            ("Map", "new") | ("Map", "new_string_keys") => Ok(ComptimeValue::Map(Vec::new())),
            ("Vec", "from") if args.len() == 1 => {
                // Vec.from(array) — clone the array
                match &args[0] {
                    ComptimeValue::Array(arr) => Ok(ComptimeValue::Array(arr.clone())),
                    _ => Err(ComptimeError::TypeMismatch {
                        expected: "Array".to_string(),
                        found: args[0].type_name().to_string(),
                    }),
                }
            }
            _ => Err(ComptimeError::NotSupported(
                format!("static method {}.{}", type_name, method),
            )),
        }
    }

    /// Handle mutating Vec methods that update the variable in the environment.
    fn call_mutating_vec_method(
        &mut self,
        var_name: &str,
        method: &str,
        args: &[ComptimeValue],
    ) -> ComptimeResult<ComptimeValue> {
        let val = self.env.get(var_name)
            .ok_or_else(|| ComptimeError::UndefinedVariable(var_name.to_string()))?
            .clone();

        if let ComptimeValue::Map(entries) = val {
            return self.call_mutating_map_method(var_name, entries, method, args);
        }
        let mut arr = match val {
            ComptimeValue::Array(arr) => arr,
            _ => return Err(ComptimeError::TypeMismatch {
                expected: "Vec/Array".to_string(),
                found: val.type_name().to_string(),
            }),
        };

        let result = match method {
            "push" => {
                if args.len() != 1 {
                    return Err(ComptimeError::TypeMismatch {
                        expected: "1 argument".to_string(),
                        found: format!("{} arguments", args.len()),
                    });
                }
                arr.push(args[0].clone());
                ComptimeValue::Unit
            }
            "pop" => {
                arr.pop()
                    .map(|v| v)
                    .unwrap_or(ComptimeValue::Unit)
            }
            "insert" => {
                if args.len() != 2 {
                    return Err(ComptimeError::TypeMismatch {
                        expected: "2 arguments".to_string(),
                        found: format!("{} arguments", args.len()),
                    });
                }
                let idx = args[0].as_i64().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "integer index".to_string(),
                    found: args[0].type_name().to_string(),
                })? as usize;
                if idx > arr.len() {
                    return Err(ComptimeError::IndexOutOfBounds { index: idx, len: arr.len() });
                }
                arr.insert(idx, args[1].clone());
                ComptimeValue::Unit
            }
            "remove" => {
                if args.len() != 1 {
                    return Err(ComptimeError::TypeMismatch {
                        expected: "1 argument".to_string(),
                        found: format!("{} arguments", args.len()),
                    });
                }
                let idx = args[0].as_i64().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "integer index".to_string(),
                    found: args[0].type_name().to_string(),
                })? as usize;
                if idx >= arr.len() {
                    return Err(ComptimeError::IndexOutOfBounds { index: idx, len: arr.len() });
                }
                arr.remove(idx);
                ComptimeValue::Unit
            }
            "clear" => {
                arr.clear();
                ComptimeValue::Unit
            }
            _ => return Err(ComptimeError::NotSupported(
                format!("mutating method .{}", method),
            )),
        };

        // Write back the modified array
        if !self.env.assign(var_name, ComptimeValue::Array(arr)) {
            return Err(ComptimeError::UndefinedVariable(var_name.to_string()));
        }
        Ok(result)
    }

    /// `insert`, `remove` and `clear` on a comptime map.
    ///
    /// Entries stay in insertion order and a repeated key overwrites in place,
    /// so the constant reads the way the block wrote it.
    fn call_mutating_map_method(
        &mut self,
        var_name: &str,
        mut entries: Vec<(ComptimeValue, ComptimeValue)>,
        method: &str,
        args: &[ComptimeValue],
    ) -> ComptimeResult<ComptimeValue> {
        let result = match method {
            "insert" if args.len() == 2 => {
                match entries.iter_mut().find(|(k, _)| ct_key_eq(k, &args[0])) {
                    Some(slot) => {
                        let old = std::mem::replace(&mut slot.1, args[1].clone());
                        Self::ct_some(old)
                    }
                    None => {
                        entries.push((args[0].clone(), args[1].clone()));
                        Self::ct_none()
                    }
                }
            }
            "remove" if args.len() == 1 => {
                match entries.iter().position(|(k, _)| ct_key_eq(k, &args[0])) {
                    Some(i) => Self::ct_some(entries.remove(i).1),
                    None => Self::ct_none(),
                }
            }
            "clear" => {
                entries.clear();
                ComptimeValue::Unit
            }
            _ => {
                return Err(ComptimeError::NotSupported(format!(
                    "map method .{} with {} arguments",
                    method,
                    args.len()
                )))
            }
        };
        if !self.env.assign(var_name, ComptimeValue::Map(entries)) {
            return Err(ComptimeError::UndefinedVariable(var_name.to_string()));
        }
        Ok(result)
    }

    fn call_primitive_method(
        &self,
        obj: &ComptimeValue,
        method: &str,
        args: &[ComptimeValue],
    ) -> ComptimeResult<ComptimeValue> {
        // Vec/Array read methods
        if let ComptimeValue::Array(arr) = obj {
            match method {
                "get" => {
                    let idx = args.first()
                        .and_then(|a| a.as_i64())
                        .ok_or_else(|| ComptimeError::TypeMismatch {
                            expected: "integer index".to_string(),
                            found: args.first().map(|a| a.type_name()).unwrap_or("nothing").to_string(),
                        })? as usize;
                    return arr.get(idx).cloned().ok_or(ComptimeError::IndexOutOfBounds {
                        index: idx,
                        len: arr.len(),
                    });
                }
                "is_empty" => return Ok(ComptimeValue::Bool(arr.is_empty())),
                "contains" => {
                    let needle = args.first().ok_or_else(|| ComptimeError::TypeMismatch {
                        expected: "1 argument".to_string(),
                        found: "0 arguments".to_string(),
                    })?;
                    return Ok(ComptimeValue::Bool(arr.contains(needle)));
                }
                _ => {} // fall through to numeric/string methods
            }
        }

        // A float's exact methods: every one has a single right answer, so
        // the value computed here is the one the program would compute. The
        // transcendental ones (`sin`, `exp`) aren't here: the runtime's are
        // correctly rounded and Rust's aren't, and a constant that differs from
        // the run-time answer in the last bit is worse than an error.
        if let Some(x) = match obj {
            ComptimeValue::F64(x) => Some(*x),
            ComptimeValue::F32(x) => Some(f64::from(*x)),
            _ => None,
        } {
            let same_width = |v: f64| match obj {
                ComptimeValue::F32(_) => ComptimeValue::F32(v as f32),
                _ => ComptimeValue::F64(v),
            };
            match method {
                // Toward zero. A value with no `i64` is an error, not the
                // saturated or wrapped one a run-time conversion gives.
                "to_int" => {
                    let t = x.trunc();
                    return if t.is_finite() && t >= -9_223_372_036_854_775_808.0 && t < 9_223_372_036_854_775_808.0 {
                        Ok(ComptimeValue::I64(t as i64))
                    } else {
                        Err(ComptimeError::IntegerOverflow(format!("{x:?} has no `i64` value")))
                    };
                }
                "floor" => return Ok(same_width(x.floor())),
                "ceil" => return Ok(same_width(x.ceil())),
                "round" => return Ok(same_width(x.round())),
                "trunc" => return Ok(same_width(x.trunc())),
                "abs" => return Ok(same_width(x.abs())),
                "sqrt" => return Ok(same_width(x.sqrt())),
                "is_nan" => return Ok(ComptimeValue::Bool(x.is_nan())),
                "is_finite" => return Ok(ComptimeValue::Bool(x.is_finite())),
                "is_inf" => return Ok(ComptimeValue::Bool(x.is_infinite())),
                _ => {}
            }
        }

        // Handle numeric operations. CT1: overflow at comptime is a compile
        // error (CT1), never a silent wrap. Width-aware: the operand variants
        // carry the type, so `200u8 + 100u8` overflows at u8, not just i64.
        match method {
            "add" => self.ct_arith(obj, args, CtOp::Add, |a, b| a + b, "+"),
            "sub" => self.ct_arith(obj, args, CtOp::Sub, |a, b| a - b, "-"),
            "mul" => self.ct_arith(obj, args, CtOp::Mul, |a, b| a * b, "*"),
            "div" => {
                if args.first().and_then(|a| a.as_f64()) == Some(0.0) && obj.as_int().is_none() {
                    return Err(ComptimeError::DivisionByZero);
                }
                self.ct_arith(obj, args, CtOp::Div, |a, b| a / b, "/")
            }
            "rem" => self.ct_arith(obj, args, CtOp::Rem, |a, b| a % b, "%"),
            "neg" => match obj.as_int() {
                Some((v, kind)) => {
                    // Nothing unsigned has a negation but zero, and the `u128`
                    // half of the range has no signed carrier to negate in — so
                    // the check is on the value, not on a computed result (#802).
                    let out_of_range = ComptimeError::IntegerOverflow(format!(
                        "negating {} exceeds {} range {}", v, kind.name(), kind.range_text()
                    ));
                    match v.to_i128().map(|n| -n) {
                        Some(r) if r >= kind.min() && r <= kind.max() => Ok(kind.make(r)),
                        _ => Err(out_of_range),
                    }
                }
                None => match obj {
                    ComptimeValue::F64(v) => Ok(ComptimeValue::F64(-v)),
                    ComptimeValue::F32(v) => Ok(ComptimeValue::F32(-v)),
                    _ => Err(ComptimeError::TypeMismatch {
                        expected: "numeric".to_string(),
                        found: obj.type_name().to_string(),
                    }),
                },
            },
            // Two enum values, `ord == Ordering.Less`: same variant, same data.
            "eq" if matches!((obj, args.first()), (ComptimeValue::Enum { .. }, Some(ComptimeValue::Enum { .. }))) => {
                Ok(ComptimeValue::Bool(obj == &args[0]))
            }
            "eq" => self.comparison_op(obj, args, |a, b| a == b, |a, b| a == b),
            "lt" => self.comparison_op(obj, args, |a, b| a < b, |a, b| a < b),
            "gt" => self.comparison_op(obj, args, |a, b| a > b, |a, b| a > b),
            "le" => self.comparison_op(obj, args, |a, b| a <= b, |a, b| a <= b),
            "ge" => self.comparison_op(obj, args, |a, b| a >= b, |a, b| a >= b),
            "bit_and" => self.ct_int_only(obj, args, CtOp::BitAnd),
            "bit_or" => self.ct_int_only(obj, args, CtOp::BitOr),
            "bit_xor" => self.ct_int_only(obj, args, CtOp::BitXor),
            "shl" => self.ct_int_only(obj, args, CtOp::Shl),
            "shr" => self.ct_int_only(obj, args, CtOp::Shr),
            "bit_not" => match obj.as_int() {
                Some((v, kind)) if kind == CtInt::U128 => {
                    let u = v.to_u128().ok_or_else(|| ComptimeError::IntegerOverflow(format!(
                        "{} is outside u128 range {}", v, kind.range_text()
                    )))?;
                    Ok(ComptimeValue::U128(!u))
                }
                Some((v, kind)) => {
                    let n = v.to_i128().ok_or_else(|| ComptimeError::IntegerOverflow(format!(
                        "{} is outside {} range {}", v, kind.name(), kind.range_text()
                    )))?;
                    Ok(kind.make(kind.wrap(!n)))
                }
                None => Err(ComptimeError::TypeMismatch {
                    expected: "integer".to_string(),
                    found: obj.type_name().to_string(),
                }),
            },
            // String methods
            // The total order `min`/`max` read (type.operators/ORD3): floats
            // by `total_cmp`, so a fold and a run agree on NaN and `-0.0`.
            "compare" if args.len() == 1 => {
                let ord = match (obj, &args[0]) {
                    (ComptimeValue::Char(a), ComptimeValue::Char(b)) => a.cmp(b),
                    (ComptimeValue::Bool(a), ComptimeValue::Bool(b)) => a.cmp(b),
                    (ComptimeValue::String(a), ComptimeValue::String(b)) => a.cmp(b),
                    (a, b) => match (a.as_int(), b.as_int()) {
                        (Some((x, _)), Some((y, _))) => x.cmp(y),
                        _ => match (a.as_f64(), b.as_f64()) {
                            (Some(x), Some(y)) => x.total_cmp(&y),
                            _ => {
                                return Err(ComptimeError::TypeMismatch {
                                    expected: "two values of one comparable type".to_string(),
                                    found: format!("{} and {}", a.type_name(), b.type_name()),
                                })
                            }
                        },
                    },
                };
                let variant = match ord {
                    std::cmp::Ordering::Less => "Less",
                    std::cmp::Ordering::Equal => "Equal",
                    std::cmp::Ordering::Greater => "Greater",
                };
                Ok(ComptimeValue::Enum { name: "Ordering".to_string(), variant: variant.to_string(), data: None })
            }
            // A string's own `to_string` is the identity. Without it a
            // `const GREETING = comptime { … "{name}".to_string() }` fell out
            // of folding and ran at runtime (#1072).
            "to_string" if matches!(obj, ComptimeValue::String(_)) => Ok(obj.clone()),
            // Every other scalar renders the way `Display` does, which is what
            // an interpolation asks for. Without it a comptime string with a
            // number in it — `"banner {n}"` — fell out of folding on the
            // rendering rather than on anything it was doing.
            "to_string" if args.is_empty() => Ok(ComptimeValue::String(obj.to_display_string())),
            // The string methods that are a pure function of their input, so a
            // fold and a run give the same answer. Each one is the same Rust
            // std call the interpreter makes — the interpreter is the
            // reference, and native's Unicode case tables are generated from
            // Rust's for exactly that reason (`runtime/unicode_case.c`).
            //
            // Without them an ordinary `const NAME = comptime { … }` fell out
            // of folding on the rendering rather than on anything it computed:
            // `shout("rask")` warned "not supported at comptime: method
            // to_uppercase on String" and ran at startup.
            "to_uppercase" | "to_lowercase" | "trim" | "trim_start" | "trim_end"
            | "repeat" | "replace" | "is_empty" | "is_ascii" | "starts_with"
            | "ends_with" | "contains"
                if matches!(obj, ComptimeValue::String(_)) =>
            {
                let ComptimeValue::String(text) = obj else { unreachable!() };
                let str_arg = |i: usize| match args.get(i) {
                    Some(ComptimeValue::String(s)) => Ok(s.as_str()),
                    _ => Err(ComptimeError::TypeMismatch {
                        expected: "string".to_string(),
                        found: args.get(i).map_or("nothing", |v| v.type_name()).to_string(),
                    }),
                };
                Ok(match method {
                    "to_uppercase" => ComptimeValue::String(text.to_uppercase()),
                    "to_lowercase" => ComptimeValue::String(text.to_lowercase()),
                    "trim" => ComptimeValue::String(text.trim().to_string()),
                    "trim_start" => ComptimeValue::String(text.trim_start().to_string()),
                    "trim_end" => ComptimeValue::String(text.trim_end().to_string()),
                    "is_empty" => ComptimeValue::Bool(text.is_empty()),
                    "is_ascii" => ComptimeValue::Bool(text.is_ascii()),
                    "starts_with" => ComptimeValue::Bool(text.starts_with(str_arg(0)?)),
                    "ends_with" => ComptimeValue::Bool(text.ends_with(str_arg(0)?)),
                    "contains" => ComptimeValue::Bool(text.contains(str_arg(0)?)),
                    "repeat" => {
                        let n = args.first().and_then(|v| v.as_i64()).unwrap_or(0);
                        // A count that would blow past the memory limit is a
                        // comptime error, not a compiler that stops responding.
                        let total = text.len().saturating_mul(n.max(0) as usize);
                        if total > 1 << 24 {
                            return Err(ComptimeError::MemoryLimitExceeded);
                        }
                        ComptimeValue::String(text.repeat(n.max(0) as usize))
                    }
                    _ => ComptimeValue::String(text.replace(str_arg(0)?, str_arg(1)?)),
                })
            }
            // What string interpolation desugars to — there is no public
            // `concat`, so this is the one way two strings join (std.strings).
            "__concat" => match (obj, args.first()) {
                (ComptimeValue::String(a), Some(ComptimeValue::String(b))) => {
                    Ok(ComptimeValue::String(format!("{a}{b}")))
                }
                _ => Err(ComptimeError::TypeMismatch {
                    expected: "two strings".to_string(),
                    found: obj.type_name().to_string(),
                }),
            },
            // The checked hatches (type.overflow). They answer `T?`, which the
            // evaluator can represent now, so overflow is the absent case
            // rather than a comptime error — the whole point of reaching for
            // one of these instead of `+`.
            "checked_add" | "checked_sub" | "checked_mul" => {
                let (a, ka) = obj.as_int().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "integer".to_string(),
                    found: obj.type_name().to_string(),
                })?;
                let (b, _) = args
                    .first()
                    .and_then(|v| v.as_int())
                    .ok_or_else(|| ComptimeError::TypeMismatch {
                        expected: "integer".to_string(),
                        found: "non-integer argument".to_string(),
                    })?;
                let op = match method {
                    "checked_add" => CtOp::Add,
                    "checked_sub" => CtOp::Sub,
                    _ => CtOp::Mul,
                };
                Ok(match ct_checked_binop(ka, op, a, b) {
                    Ok(v) => Self::ct_some(v),
                    Err(_) => Self::ct_none(),
                })
            }
            // The wrapping and saturating hatches (type.overflow): the same
            // answers the run time gives, at the receiver's own width.
            "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "wrapping_shl" | "wrapping_shr"
            | "saturating_add" | "saturating_sub" | "saturating_mul" => {
                let (a, kind) = obj.as_int().ok_or_else(|| ComptimeError::TypeMismatch {
                    expected: "integer".to_string(),
                    found: obj.type_name().to_string(),
                })?;
                let (b, _) = args
                    .first()
                    .and_then(|v| v.as_int())
                    .ok_or_else(|| ComptimeError::TypeMismatch {
                        expected: "integer".to_string(),
                        found: "non-integer argument".to_string(),
                    })?;
                Ok(ct_hatch(method, kind, a, b))
            }
            "len" => {
                match obj {
                    ComptimeValue::String(s) => Ok(ComptimeValue::I64(s.len() as i64)),
                    ComptimeValue::Array(arr) => Ok(ComptimeValue::I64(arr.len() as i64)),
                    ComptimeValue::Map(entries) => Ok(ComptimeValue::I64(entries.len() as i64)),
                    _ => Err(ComptimeError::TypeMismatch {
                        expected: "String, Array or Map".to_string(),
                        found: obj.type_name().to_string(),
                    }),
                }
            }
            // The read side of a comptime map. `is_empty` and `contains_key`
            // are here rather than with the mutators because they don't write
            // the binding back.
            "get" | "contains_key" | "is_empty" if matches!(obj, ComptimeValue::Map(_)) => {
                let ComptimeValue::Map(entries) = obj else { unreachable!() };
                Ok(match method {
                    "is_empty" => ComptimeValue::Bool(entries.is_empty()),
                    _ => {
                        let key = args.first().ok_or_else(|| ComptimeError::TypeMismatch {
                            expected: "a key".to_string(),
                            found: "no argument".to_string(),
                        })?;
                        let hit = entries.iter().find(|(k, _)| ct_key_eq(k, key));
                        match method {
                            "contains_key" => ComptimeValue::Bool(hit.is_some()),
                            _ => match hit {
                                Some((_, v)) => Self::ct_some(v.clone()),
                                None => Self::ct_none(),
                            },
                        }
                    }
                })
            }
            _ => Err(ComptimeError::NotSupported(format!("method {} on {}", method, obj.type_name()))),
        }
    }

    /// Width-aware checked integer arithmetic on comptime values (CT1). Reads
    /// the width from the operand variants (i64 is the unsuffixed default and
    /// is checked at the i64 boundary), so overflow at any width is a compile
    /// error. Falls back to `checked_numeric_binop` for float operands.
    fn ct_int_binop(
        &self,
        obj: &ComptimeValue,
        arg: &ComptimeValue,
        op: CtOp,
    ) -> Option<ComptimeResult<ComptimeValue>> {
        let (a, ka) = obj.as_int()?;
        let (b, kb) = arg.as_int()?;
        let k = ka.unify(kb);
        Some(ct_checked_binop(k, op, a, b))
    }

    /// Like `numeric_binop` but the integer op is checked (CT1). A `None`
    /// result is an overflow and becomes a compile error.
    /// Arithmetic that may be integer or float. Integers go through the
    /// width-aware checked path; floats use the supplied op.
    fn ct_arith<Ff>(
        &self,
        obj: &ComptimeValue,
        args: &[ComptimeValue],
        op: CtOp,
        float_op: Ff,
        _sym: &str,
    ) -> ComptimeResult<ComptimeValue>
    where
        Ff: Fn(f64, f64) -> f64,
    {
        let arg = args.first().ok_or_else(|| ComptimeError::TypeMismatch {
            expected: "1 argument".to_string(),
            found: "0 arguments".to_string(),
        })?;
        if let Some(res) = self.ct_int_binop(obj, arg, op) {
            return res;
        }
        if let (Some(a), Some(b)) = (obj.as_f64(), arg.as_f64()) {
            Ok(ComptimeValue::F64(float_op(a, b)))
        } else {
            Err(ComptimeError::TypeMismatch {
                expected: "matching numeric types".to_string(),
                found: format!("{} and {}", obj.type_name(), arg.type_name()),
            })
        }
    }

    /// Integer-only operations (bitwise, shifts), width-aware.
    fn ct_int_only(
        &self,
        obj: &ComptimeValue,
        args: &[ComptimeValue],
        op: CtOp,
    ) -> ComptimeResult<ComptimeValue> {
        let arg = args.first().ok_or_else(|| ComptimeError::TypeMismatch {
            expected: "1 argument".to_string(),
            found: "0 arguments".to_string(),
        })?;
        self.ct_int_binop(obj, arg, op).unwrap_or_else(|| Err(ComptimeError::TypeMismatch {
            expected: "integer".to_string(),
            found: format!("{} and {}", obj.type_name(), arg.type_name()),
        }))
    }

    fn comparison_op<Fi, Ff>(
        &self,
        obj: &ComptimeValue,
        args: &[ComptimeValue],
        int_op: Fi,
        float_op: Ff,
    ) -> ComptimeResult<ComptimeValue>
    where
        Fi: Fn(i64, i64) -> bool,
        Ff: Fn(f64, f64) -> bool,
    {
        let arg = args.first().ok_or_else(|| ComptimeError::TypeMismatch {
            expected: "1 argument".to_string(),
            found: "0 arguments".to_string(),
        })?;

        match (obj, arg) {
            (ComptimeValue::Bool(a), ComptimeValue::Bool(b)) => Ok(ComptimeValue::Bool(a == b)),
            (ComptimeValue::Char(a), ComptimeValue::Char(b)) => Ok(ComptimeValue::Bool(a == b)),
            (ComptimeValue::String(a), ComptimeValue::String(b)) => Ok(ComptimeValue::Bool(a == b)),
            (obj, arg) => {
                // Wide integers first: `as_i64` can't see past `i64::MAX`, so two
                // large `u128` values fell through to the float path and then to a
                // type error (#802). The comparison itself is exact — an ordering
                // needs no arithmetic and no carrier wide enough to hold both.
                if let (Some((a, _)), Some((b, _))) = (obj.as_int(), arg.as_int()) {
                    let ord = a.cmp(b);
                    // The caller's predicate is written on i64s; reuse it by
                    // feeding it the ordering as -1/0/1, which every comparison
                    // operator reads the same way.
                    let (l, r) = match ord {
                        std::cmp::Ordering::Less => (-1i64, 0i64),
                        std::cmp::Ordering::Equal => (0, 0),
                        std::cmp::Ordering::Greater => (1, 0),
                    };
                    Ok(ComptimeValue::Bool(int_op(l, r)))
                } else if let (Some(a), Some(b)) = (obj.as_f64(), arg.as_f64()) {
                    Ok(ComptimeValue::Bool(float_op(a, b)))
                } else {
                    Err(ComptimeError::TypeMismatch {
                        expected: "comparable types".to_string(),
                        found: format!("{} and {}", obj.type_name(), arg.type_name()),
                    })
                }
            }
        }
    }

    fn pattern_matches(&mut self, pattern: &Pattern, value: &ComptimeValue) -> ComptimeResult<bool> {
        match &pattern.kind {
            PatternKind::Wildcard => Ok(true),
            // `Level.Low` parses as a name. It was taken as a binding, so the
            // first such arm matched every value. The checker has already
            // held the pattern to the scrutinee's enum; the variant decides.
            PatternKind::Ident(name) if name.contains('.') => Ok(matches!(
                value,
                ComptimeValue::Enum { variant, data: None, .. }
                    if name.rsplit('.').next() == Some(variant.as_str())
            )),
            PatternKind::Ident(_) => Ok(true), // Binds anything
            PatternKind::Literal(lit) => {
                let lit_val = self.eval_expr(lit)?;
                Ok(lit_val == *value)
            }
            PatternKind::Constructor { name, fields, .. } => {
                if let ComptimeValue::Enum { variant, data, .. } = value {
                    if variant != name {
                        return Ok(false);
                    }
                    // Check fields match
                    match (fields.len(), data) {
                        (0, None) => Ok(true),
                        (1, Some(d)) => self.pattern_matches(&fields[0], d),
                        (n, Some(d)) if n > 1 => {
                            if let ComptimeValue::Tuple(vals) = d.as_ref() {
                                if vals.len() != n {
                                    return Ok(false);
                                }
                                for (p, v) in fields.iter().zip(vals.iter()) {
                                    if !self.pattern_matches(p, v)? {
                                        return Ok(false);
                                    }
                                }
                                Ok(true)
                            } else {
                                Ok(false)
                            }
                        }
                        _ => Ok(false),
                    }
                } else {
                    Ok(false)
                }
            }
            PatternKind::Tuple(patterns) => {
                if let ComptimeValue::Tuple(values) = value {
                    if patterns.len() != values.len() {
                        return Ok(false);
                    }
                    for (p, v) in patterns.iter().zip(values.iter()) {
                        if !self.pattern_matches(p, v)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            PatternKind::Struct { name, fields, rest } => {
                if let ComptimeValue::Struct { name: sname, fields: sfields } = value {
                    if name != sname {
                        return Ok(false);
                    }
                    for (fname, fpat) in fields {
                        if let Some(fval) = sfields.get(fname) {
                            if !self.pattern_matches(fpat, fval)? {
                                return Ok(false);
                            }
                        } else if !*rest {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            PatternKind::Or(patterns) => {
                for p in patterns {
                    if self.pattern_matches(p, value)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            PatternKind::Range { start, end } => {
                let start_val = self.eval_expr(start)?;
                let end_val = self.eval_expr(end)?;
                Ok(match (value, &start_val, &end_val) {
                    (ComptimeValue::Char(c), ComptimeValue::Char(s), ComptimeValue::Char(e)) => {
                        c >= s && c <= e
                    }
                    (ComptimeValue::I64(n), ComptimeValue::I64(s), ComptimeValue::I64(e)) => {
                        n >= s && n <= e
                    }
                    (ComptimeValue::I32(n), ComptimeValue::I32(s), ComptimeValue::I32(e)) => {
                        n >= s && n <= e
                    }
                    _ => false,
                })
            }
            PatternKind::TypePat { ty, .. } => {
                // Match when the value is of the named type, or (for a union of
                // enum variants) carries that tag.
                let want = ty.name();
                Ok(match value {
                    ComptimeValue::Enum { name, variant, .. } => {
                        want.as_deref() == Some(name.as_str()) || want.as_deref() == Some(variant.as_str())
                    }
                    ComptimeValue::Struct { name, .. } => want.as_deref() == Some(name.as_str()),
                    other => want.as_deref() == Some(other.type_name()),
                })
            }
        }
    }

    fn bind_pattern(&mut self, pattern: &Pattern, value: &ComptimeValue) -> ComptimeResult<()> {
        match &pattern.kind {
            PatternKind::Wildcard => Ok(()),
            PatternKind::Ident(name) if name.contains('.') => Ok(()),
            PatternKind::Ident(name) => {
                self.env.define(name.clone(), value.clone());
                Ok(())
            }
            PatternKind::Literal(_) => Ok(()),
            PatternKind::Constructor { fields, .. } => {
                if let ComptimeValue::Enum { data, .. } = value {
                    match (fields.len(), data) {
                        (0, _) => Ok(()),
                        (1, Some(d)) => self.bind_pattern(&fields[0], d),
                        (n, Some(d)) if n > 1 => {
                            if let ComptimeValue::Tuple(vals) = d.as_ref() {
                                for (p, v) in fields.iter().zip(vals.iter()) {
                                    self.bind_pattern(p, v)?;
                                }
                            }
                            Ok(())
                        }
                        _ => Ok(()),
                    }
                } else {
                    Ok(())
                }
            }
            PatternKind::Tuple(patterns) => {
                if let ComptimeValue::Tuple(values) = value {
                    for (p, v) in patterns.iter().zip(values.iter()) {
                        self.bind_pattern(p, v)?;
                    }
                }
                Ok(())
            }
            PatternKind::Struct { fields, .. } => {
                if let ComptimeValue::Struct { fields: sfields, .. } = value {
                    for (fname, fpat) in fields {
                        if let Some(fval) = sfields.get(fname) {
                            self.bind_pattern(fpat, fval)?;
                        }
                    }
                }
                Ok(())
            }
            PatternKind::Or(patterns) => {
                // Bind from first matching pattern
                for p in patterns {
                    if self.pattern_matches(p, value)? {
                        return self.bind_pattern(p, value);
                    }
                }
                Ok(())
            }
            PatternKind::Range { .. } => Ok(()),
            PatternKind::TypePat { binding, .. } => {
                if let Some(name) = binding {
                    self.env.define(name.clone(), value.clone());
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arithmetic() {
        let mut interp = ComptimeInterpreter::new(rask_ast::Target::LP64);

        // We'd need to construct AST nodes for proper testing
        // For now, just verify the interpreter can be created
        assert_eq!(interp.env.branch_quota, 1_000); // CT35: default 1,000
    }
}
