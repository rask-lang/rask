// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Expression AST nodes.

use crate::token::{FloatSuffix, IntSuffix};
use crate::{NodeId, Span};

/// An expression in the AST.
#[derive(Debug, Clone)]
pub struct Expr {
    pub id: NodeId,
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    /// The name a bare or generic name expression names: `Vec` for both `Vec`
    /// and `Vec<i64>`.
    pub fn name(&self) -> Option<&str> {
        match &self.kind {
            ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => Some(name),
            _ => None,
        }
    }

    /// The type arguments written on a name expression; empty for anything else.
    pub fn written_type_args(&self) -> &[crate::ty::TypeExpr] {
        match &self.kind {
            ExprKind::GenericName { type_args, .. } | ExprKind::Field { type_args, .. } => type_args,
            _ => &[],
        }
    }
}

/// The kind of expression.
#[derive(Debug, Clone)]
pub enum ExprKind {
    /// Integer literal
    Int(i128, Option<IntSuffix>),
    /// Float literal
    Float(f64, Option<FloatSuffix>),
    /// String literal
    String(String),
    /// Bytes literal `x"…"`, decoded
    Bytes(Vec<u8>),
    /// `@embed_file("path")` (ctrl.comptime/CT40–CT44). `path` is the literal
    /// as written, relative to the package root. The driver, which knows where
    /// each file lives, reads it before anything checks it: `contents` is the
    /// bytes, or why they couldn't be had. `None` means nothing read it. The
    /// checker picks `string` or `Vec<u8>` from the expected type.
    EmbedFile { path: String, contents: Option<Result<Vec<u8>, String>> },
    /// String with interpolation: "hello {name}, age {age}"
    /// Segments alternate between literal strings and expressions.
    StringInterp(Vec<StringSegment>),
    /// Character literal
    Char(char),
    /// Boolean literal
    Bool(bool),
    /// OPT3: absent sentinel for `T?`. Dedicated literal — not tied to the
    /// `None` enum variant. Context infers the inner type `T`.
    None,
    /// Identifier
    Ident(String),
    /// A name with its type arguments written out: the callee of
    /// `make<i32>(x)`, the receiver of `Vec<i64>.new()`.
    GenericName { name: String, name_span: Span, type_args: Vec<crate::ty::TypeExpr> },
    /// A type named by its declaration rather than by spelling: what a
    /// template copy writes for a type parameter used as an expression, the
    /// receiver of `T.zero()`. Always a `TypeExpr::Declared`, so a program
    /// type and a stdlib type of the same name stay apart.
    Type(crate::ty::TypeExpr),
    /// Binary operation
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// Unary operation
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    /// Function call
    Call {
        func: Box<Expr>,
        args: Vec<CallArg>,
    },
    /// Method call (syntactic sugar for field access + call)
    MethodCall {
        object: Box<Expr>,
        method: String,
        method_span: Span,
        type_args: Option<Vec<crate::ty::TypeExpr>>,
        args: Vec<CallArg>,
    },
    /// Field access
    Field {
        object: Box<Expr>,
        field: String,
        field_span: Span,
        /// Written out from comptime field access (`v.(f.name)`), which reads
        /// any non-private field, even another package's (encoding.md).
        reflected: bool,
        /// Type arguments written on a type reached through its module:
        /// the `<f64>` of `collections.Vec<f64>.new()`. Empty otherwise.
        type_args: Vec<crate::ty::TypeExpr>,
    },
    /// Dynamic field access: value.(expr) — comptime field name
    DynamicField {
        object: Box<Expr>,
        field_expr: Box<Expr>,
    },
    /// Optional chaining field access (a?.b)
    OptionalField {
        object: Box<Expr>,
        field: String,
        field_span: Span,
    },
    /// Index access
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
    },
    /// Block expression
    Block(Vec<super::stmt::Stmt>),
    /// If expression. `if x is P` parses to `IfLet` instead.
    If {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Option<Box<Expr>>,
    },
    /// If-is pattern matching expression (if expr is Pattern { })
    IfLet {
        expr: Box<Expr>,
        pattern: Pattern,
        then_branch: Box<Expr>,
        else_branch: Option<Box<Expr>>,
        /// ER22: `else as e` binds the complement branch. A binding, not a
        /// narrow — the scrutinee keeps its own type throughout.
        else_binding: Option<String>,
    },
    /// Pattern test expression (expr is Pattern) — evaluates to bool
    IsPattern {
        expr: Box<Expr>,
        pattern: Pattern,
    },
    /// Match expression
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    /// Propagation (prefix `try expr`) — extracts the success payload, or the
    /// other branch leaves to the caller. Works on both wrapper shapes: the
    /// error of a `T or E`, the `none` of a `T?` (type.errors/ER16).
    /// It has no clause; substituting a value is `??` or `catch` instead.
    Try {
        expr: Box<Expr>,
    },
    /// Failure fallback (`r catch e => body` / `r catch _ => body`, ER14).
    /// Results only — absence uses `??`. The binder is never optional.
    Catch {
        value: Box<Expr>,
        clause: CatchClause,
    },
    /// `take <place>` — move the payload out of a mutable `T?` slot and leave
    /// `none` behind (type.optionals/OPT32). Yields `T?`.
    Take {
        place: Box<Expr>,
    },
    /// Presence predicate (postfix `expr?`) — a plain bool, `true` when the
    /// optional is present. It narrows nothing; reaching the payload is the
    /// `as v` bind in `binding` (OPT19), which introduces `v: T` in the
    /// then-branch.
    IsPresent {
        expr: Box<Expr>,
        binding: Option<String>,
        /// Written as `x?.m(…)` and desugared into this test (OPT10): the
        /// binding is the chain's receiver, which the user never named.
        chain: bool,
    },
    /// Unwrap expression (postfix !) - panics if None/Err
    Unwrap {
        expr: Box<Expr>,
        /// `x! "msg {v}"`: a string expression, built only when it panics.
        message: Option<Box<Expr>>,
        /// The `!` itself: where a panic from it is reported (ctrl.panic/S6).
        /// The node's span starts at the operand, which on a multi-line call
        /// is several lines up, and on `a()!.b()!` is the same for both.
        bang: Span,
    },
    /// Null coalescing (a ?? b)
    NullCoalesce {
        value: Box<Expr>,
        default: Box<Expr>,
    },
    /// Range expression (a..b or a..=b)
    Range {
        start: Option<Box<Expr>>,
        end: Option<Box<Expr>>,
        inclusive: bool,
    },
    /// Struct literal `Point(x: 1, y: 2)`
    StructLit {
        name: String,
        /// Where the last segment of `name` is written: `Circle` in
        /// `Shape.Circle(r: 1)`.
        name_span: Span,
        /// `Ring<i64> { … }` writes them; empty otherwise.
        type_args: Vec<crate::ty::TypeExpr>,
        fields: Vec<FieldInit>,
        spread: Option<Box<Expr>>,
        /// `comptime for` loops whose bodies write more fields, one
        /// `(f.name): value` entry each (std.encoding/E26). Template
        /// expansion unrolls them into `fields`; nothing after it sees one.
        comptime_fields: Vec<super::stmt::Stmt>,
        /// The declaration a template copy's `T(…)` builds, by type-table
        /// id; `name` is then only for messages. `None` when the name says.
        declared: Option<u32>,
        /// The fields in `fields` that template expansion wrote out of
        /// `comptime_fields`, or filled with their defaults beside them.
        /// They follow std.encoding/E26 rather than the visibility a
        /// hand-written field has: the loop may write only fields the wire
        /// form covers, from any package, and a `private` field takes its
        /// default. Empty until expansion.
        reflected: Vec<String>,
    },
    /// Array/list literal ([1, 2, 3])
    Array(Vec<Expr>),
    /// Array repeat expression ([value; count])
    ArrayRepeat {
        value: Box<Expr>,
        count: Box<Expr>,
    },
    /// Tuple literal ((a, b, c))
    Tuple(Vec<Expr>),
    /// Using block expression (using name { body } or using name(args) { body })
    UsingBlock {
        name: String,
        args: Vec<CallArg>,
        body: Vec<super::stmt::Stmt>,
    },
    /// With-as element binding (with expr as [const] name, ... { body })
    WithAs {
        bindings: Vec<WithBinding>,
        body: Vec<super::stmt::Stmt>,
    },
    /// Closure (`|x, y| x + y`)
    ///
    /// How it captures isn't written here: a closure that outlives the frame
    /// that built it carries its captures, one that stays points at them, and
    /// which it is has exactly one legal answer per literal. The ownership pass
    /// works it out (`mem.closures/CM1`).
    Closure {
        params: Vec<ClosureParam>,
        ret_ty: Option<crate::ty::TypeExpr>,
        body: Box<Expr>,
    },
    /// Task block: `spawn { … }`, `Thread.spawn { … }`, `ThreadPool.spawn { … }`
    /// (conc.async/S1–S3). Evaluates to the task's `Handle<T>`.
    ///
    /// The block runs once, so it may consume what it captures (S6). `body` is
    /// a parameterless `Closure` the parser builds around the block, so capture
    /// analysis and lowering are the closure machinery's; nothing in the
    /// surface language can name or call it.
    Spawn {
        target: SpawnTarget,
        /// `Thread` / `ThreadPool` as written, so the name resolves like any
        /// other use of the type. `None` for a green task.
        receiver: Option<Box<Expr>>,
        /// Written between the name and the block:
        /// `ThreadPool.spawn(requires_pool: false) { … }`.
        args: Vec<CallArg>,
        body: Box<Expr>,
    },
    /// Type cast (x as i32) — lossless widening only (type.primitives CV1).
    Cast {
        expr: Box<Expr>,
        ty: crate::ty::TypeExpr,
    },
    /// Explicit lossy numeric conversion (type.primitives CV5–CV10):
    /// `x truncate to T`, `x saturate to T`, `try x convert to T`,
    /// `x float to int T`, `x float to int T (saturating)`, `try x float to int T`.
    Convert {
        expr: Box<Expr>,
        /// Target primitive type (e.g. `i8`, `u32`, `f64`).
        target: crate::ty::TypeExpr,
        kind: ConvertKind,
    },
    /// Unsafe block expression
    Unsafe {
        body: Vec<super::stmt::Stmt>,
    },
    /// Comptime expression (computed at compile time)
    Comptime {
        body: Vec<super::stmt::Stmt>,
    },
    /// Select expression (channel multiplexing)
    Select {
        arms: Vec<SelectArm>,
        is_priority: bool,
    },
    /// Loop expression (loop { ... } with break value)
    Loop {
        label: Option<String>,
        body: Vec<super::stmt::Stmt>,
    },
    /// Assert expression (assert condition, "message")
    Assert {
        condition: Box<Expr>,
        message: Option<Box<Expr>>,
    },
    /// Check expression (check condition, "message") - continues on failure
    Check {
        condition: Box<Expr>,
        message: Option<Box<Expr>>,
    },
}

/// What runs a task block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnTarget {
    /// `spawn { … }` — a green task on the `using Multitasking` scheduler.
    Green,
    /// `Thread.spawn { … }` — a raw OS thread.
    Thread,
    /// `ThreadPool.spawn { … }` — a job on the `using ThreadPool` pool.
    Pool,
}

impl SpawnTarget {
    /// How the construct is written, for messages and the formatter.
    pub fn spelling(self) -> &'static str {
        match self {
            SpawnTarget::Green => "spawn",
            SpawnTarget::Thread => "Thread.spawn",
            SpawnTarget::Pool => "ThreadPool.spawn",
        }
    }
}

/// A segment of an interpolated string.
#[derive(Debug, Clone)]
pub enum StringSegment {
    /// Literal text between interpolation braces.
    Literal(String),
    /// An expression inside `{...}`, with the `:spec` that followed it.
    Expr(Box<Expr>, Option<crate::fmt_spec::FormatSpec>),
    /// A `format` placeholder: `{}` (`index: None`) takes the next argument,
    /// `{1}` the one at that index. Only a `format` template holds these, and
    /// the desugar replaces them with the arguments they name.
    Placeholder {
        index: Option<usize>,
        spec: Option<crate::fmt_spec::FormatSpec>,
        span: crate::Span,
    },
}

/// How an argument is passed at a call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgMode {
    /// Default (borrow / read-only)
    Default,
    /// `mutate expr` — mutable borrow (matches `mutate` param)
    Mutate,
    /// `deleting expr` — may have nodes deleted from it (matches `deleting`
    /// param). PM5: the marker follows the signature, and a `deleting` parameter
    /// is a `mutate` parameter that may also delete, so the call site says the
    /// more specific word (analysis.fourth-option).
    Deleting,
    /// `..base` — the rest of the fields come from `base`. Only building a
    /// value takes one: `Point(x: 1, ..p)` (type.structs).
    Spread,
    /// `comptime for f in reflect.fields<T>() { (f.name): value }`: fields,
    /// one per iteration (std.encoding/E26). The argument's expression is a
    /// block holding the `comptime for`. Only building a value takes one, and
    /// desugaring moves it to the struct literal's `comptime_fields`.
    ComptimeFor,
}

/// A function call argument with optional name label and mode annotation.
#[derive(Debug, Clone)]
pub struct CallArg {
    /// Named argument label (e.g., `timeout:` in `connect(timeout: 60)`).
    pub name: Option<String>,
    pub name_span: Span,
    pub mode: ArgMode,
    pub expr: Expr,
}

/// A field initializer in a struct literal.
#[derive(Debug, Clone)]
pub struct FieldInit {
    pub name: String,
    pub name_span: Span,
    pub value: Expr,
}

/// The handler of `r catch <binder> => <body>`. `binder` is `_` for a visible
/// discard; the body is a value or a divergence.
#[derive(Debug, Clone)]
pub struct CatchClause {
    pub binder: String,
    pub body: Box<Expr>,
}

impl CatchClause {
    /// `catch _ =>` drops the error without naming it.
    pub fn is_discard(&self) -> bool {
        self.binder == "_"
    }
}

/// What a `with` panics with when two of its bindings name the same element
/// (`with v[i] as a, v[j] as b` with `i == j`). Both backends use it.
pub const WITH_ALIAS_PANIC: &str = "with...as: duplicate key in same collection (aliasing)";

/// A `with...as` binding: source expression and binding name.
/// Bindings are mutable — `with` exists for multi-statement mutation; reads
/// use inline access, `.read()` locks, or frozen pools. The checker rejects
/// mutation when the source is a shared read lock (conc.sync/R1).
#[derive(Debug, Clone)]
pub struct WithBinding {
    pub source: Expr,
    pub name: String,
}

/// A closure parameter.
#[derive(Debug, Clone)]
pub struct ClosureParam {
    pub name: String,
    /// Where the name is written, for diagnostics that point at the declaration.
    pub name_span: Span,
    pub ty: Option<crate::ty::TypeExpr>,
    pub is_mutate: bool,
    pub is_take: bool,
}

/// Numeric conversions that can lose something (type.primitives CV11–CV16).
/// Unlike `as` (lossless widening only), each names its data-loss behavior.
///
/// These replaced the phrase-verb family — `truncate to T`, `saturate to T`,
/// `try convert to T` and the three `float to int` forms. Not a rename: one
/// form became three, and `to` answers a result where `try convert to`
/// answered an optional, so an old diagnostic citing CV5 must not resolve to
/// `to` (#790).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertKind {
    /// CV11: `x.to<T>()` — exact, or `ConvertError`.
    To,
    /// CV12: `x.wrap<T>()` — keeps the low bits. Integers only.
    Wrap,
    /// CV13: `x.clamp<T>()` — pins to the target's range. Integers only.
    Clamp,
    /// CV14: `x.round<T>()` — nearest representable, ties to even. Total to a
    /// float target, fallible to an integer one.
    Round,
    /// CV15: `x.floor<T>()` — toward negative infinity. Float source, integer
    /// target.
    Floor,
    /// CV16: `x.ceil<T>()` — toward positive infinity. Float source, integer
    /// target.
    Ceil,
    /// Compiler-internal: a checked conversion that answers `T?`.
    ///
    /// No surface syntax reaches this — `char.from_u32(n)` lowers to it,
    /// because "is this a valid Unicode scalar" is the same shape as "does this
    /// fit the target" and the codegen path is already written (CH3).
    CheckedOption,
}

impl ConvertKind {
    /// Result is `T?` (optional) rather than `T`.
    pub fn is_optional(self) -> bool {
        matches!(self, ConvertKind::CheckedOption)
    }

    /// CV11/CV14–CV16: does this form yield `T or ConvertError` rather than a
    /// bare `T`? `round` is the one that depends on the target — rounding to a
    /// float can't fail, rounding to an integer can (CV14).
    pub fn yields_result(self, target_is_int: bool) -> bool {
        match self {
            ConvertKind::To | ConvertKind::Floor | ConvertKind::Ceil => true,
            ConvertKind::Round => target_is_int,
            _ => false,
        }
    }

    /// Surface form for diagnostics.
    pub fn surface(self) -> &'static str {
        match self {
            ConvertKind::CheckedOption => "char.from_u32",
            ConvertKind::To => "to",
            ConvertKind::Wrap => "wrap",
            ConvertKind::Clamp => "clamp",
            ConvertKind::Round => "round",
            ConvertKind::Floor => "floor",
            ConvertKind::Ceil => "ceil",
        }
    }
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    // Arithmetic
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    // Comparison
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    // Logical
    And,
    Or,
    // Bitwise
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
}

impl BinOp {
    pub const ALL: [BinOp; 18] = [
        BinOp::Add, BinOp::Sub, BinOp::Mul, BinOp::Div, BinOp::Mod,
        BinOp::Eq, BinOp::Ne, BinOp::Lt, BinOp::Gt, BinOp::Le, BinOp::Ge,
        BinOp::And, BinOp::Or,
        BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor, BinOp::Shl, BinOp::Shr,
    ];

    /// How the operator is written.
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "%",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Gt => ">",
            BinOp::Le => "<=",
            BinOp::Ge => ">=",
            BinOp::And => "&&",
            BinOp::Or => "||",
            BinOp::BitAnd => "&",
            BinOp::BitOr => "|",
            BinOp::BitXor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
        }
    }

    /// How tightly it binds: higher binds tighter. Every binary operator is
    /// left-associative, so its right operand is read at one more. The parser
    /// reads expressions with this and the formatter puts parentheses back
    /// with it. Each kept its own table once, the two disagreed about `&`
    /// against `<`, and `rask fmt` turned `(a < b) & (c < d)` into code that
    /// didn't compile (#1559).
    pub fn binding_power(self) -> u8 {
        match self {
            BinOp::Or => 1,
            BinOp::And => 3,
            BinOp::Eq | BinOp::Ne => 5,
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => 7,
            BinOp::BitOr => 11,
            BinOp::BitXor => 13,
            BinOp::BitAnd => 15,
            BinOp::Shl | BinOp::Shr => 17,
            BinOp::Add | BinOp::Sub => 19,
            BinOp::Mul | BinOp::Div | BinOp::Mod => 21,
        }
    }

    /// `&` `|` `^` `<<` `>>`.
    pub fn is_bitwise(self) -> bool {
        matches!(self, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr)
    }

    /// Whether `self` with `other` as a direct operand needs parentheses
    /// written (type.operators/P5): a bitwise operator beside an arithmetic
    /// one, or beside a different bitwise one. `1 << n - 1` and `a | b & m`
    /// are errors; `a | b | c` and `a + b * c` aren't.
    pub fn mixes_with(self, other: BinOp) -> bool {
        let arith = |o: BinOp| matches!(o, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod);
        let numeric = |o: BinOp| arith(o) || o.is_bitwise();
        numeric(self) && numeric(other) && self != other && (self.is_bitwise() || other.is_bitwise())
    }

    /// Comparisons don't chain: `a < b < c` is an error, so one nested in
    /// another always keeps its parentheses.
    pub fn is_comparison(self) -> bool {
        matches!(self, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge)
    }
}

/// Binding powers of the operators that aren't a `BinOp`, on the same scale
/// as `BinOp::binding_power`.
pub mod binding {
    /// `..` and `..=`, level with `&&`.
    pub const RANGE: u8 = 3;
    /// `x is Pattern`, level with `==`.
    pub const IS: u8 = 5;
    /// `??` and `catch`: looser than every arithmetic and bitwise operator,
    /// tighter than comparison. A `catch` body reads greedily to the end.
    pub const COALESCE: u8 = 9;
    /// `as` and the conversion suffixes (`truncate`, `saturate`, `float`):
    /// tighter than every binary operator, looser than prefix and postfix
    /// (type.operators/P4).
    pub const CAST: u8 = 22;
    /// A prefix `-`, `!`, `~`.
    pub const PREFIX: u8 = 23;
    /// A postfix `?` or `!`.
    pub const POSTFIX: u8 = 24;
    /// A call, an index, a `.` or `?.`.
    pub const MEMBER: u8 = 25;
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// Negation (-)
    Neg,
    /// Logical not (!)
    Not,
    /// Bitwise not (~)
    BitNot,
    /// Reference (&)
    Ref,
    /// Dereference (*)
    Deref,
    /// Heap-allocate (`Heap(expr)`) — `mem.heap/HP3`. The operand is evaluated
    /// and its value moved to the heap; the result is the pointer, which is also
    /// the value's representation from here on (HP5).
    Heap,
}

/// A select arm for channel multiplexing.
#[derive(Debug, Clone)]
pub struct SelectArm {
    pub kind: SelectArmKind,
    pub body: Box<Expr>,
}

/// The kind of select arm.
#[derive(Debug, Clone)]
pub enum SelectArmKind {
    /// Receive: `rx -> v`
    Recv { channel: Expr, binding: String },
    /// Send: `tx <- val`
    Send { channel: Expr, value: Expr },
    /// Default: `_`
    Default,
}

/// A match arm.
#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Box<Expr>>,
    pub body: Box<Expr>,
}

/// A pattern for matching. The id is what the checker files its answer
/// under: which variant a `Name(…)` pattern names, whether a bare name is a
/// variant or a binding, which side of a `T or E` a pattern takes.
#[derive(Debug, Clone)]
pub struct Pattern {
    pub id: NodeId,
    pub kind: PatternKind,
    /// The source the pattern was written in. A pattern a pass builds has
    /// the span of what it stands in for, or `Span::new(0, 0)` when nothing
    /// was written.
    pub span: Span,
}

impl Pattern {
    pub fn new(id: NodeId, kind: PatternKind, span: Span) -> Self {
        Self { id, kind, span }
    }
}

/// What a pattern matches.
#[derive(Debug, Clone)]
pub enum PatternKind {
    /// Wildcard `_`
    Wildcard,
    /// Binding `name`
    Ident(String),
    /// Literal
    Literal(Box<Expr>),
    /// Constructor `Name(patterns...)`
    Constructor {
        name: String,
        name_span: Span,
        fields: Vec<Pattern>,
        /// A package's rename gave a struct this spelling a new name, and an
        /// enum in the package has a variant of this one. The pattern means
        /// the struct when the matched value is one, and the variant
        /// otherwise, which only the checker can tell; `name` stays as
        /// written so the variant is found, and this is the struct's name.
        as_type: Option<String>,
    },
    /// Struct or named-variant pattern `Name(field: pattern, ..)`
    Struct {
        name: String,
        name_span: Span,
        /// Each field's name, where it is written, and its pattern.
        fields: Vec<(String, Span, Pattern)>,
        rest: bool,
    },
    /// Tuple pattern `(a, b, c)`
    Tuple(Vec<Pattern>),
    /// Or pattern `a | b`
    Or(Vec<Pattern>),
    /// Inclusive range pattern `start..=end`. Both bounds must be literal chars or ints.
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
    },
    /// ER23: type pattern `Type as name` — narrows the scrutinee to `Type`
    /// and binds the value as `name`. Currently supported for `T or E` Result
    /// errors in `if r is E as e { ... }`.
    TypePat {
        ty: crate::ty::TypeExpr,
        binding: Option<String>,
    },
}

impl Pattern {
    /// `x as px` inside `Point(…)`: field `x`, where it is written, bound as
    /// `px`, where that is written. The binding is the pattern's last token,
    /// so its span is the pattern's tail.
    ///
    /// It parses as a type pattern because in a positional variant
    /// `Value(string as s)` is one. Whoever knows the variant takes its fields
    /// by name reads it as a field rename instead.
    pub fn as_field_rename(&self) -> Option<(&str, Span, &str, Span)> {
        match &self.kind {
            PatternKind::TypePat {
                ty: crate::ty::TypeExpr::Named { path, args, at },
                binding: Some(binding),
            } if path.len() == 1 && args.is_empty() => {
                let start = self.span.end.saturating_sub(binding.len()).max(self.span.start);
                Some((path[0].as_str(), at.0, binding.as_str(), Span { start, ..self.span }))
            }
            _ => None,
        }
    }

    /// Every name this pattern binds, in the order they appear.
    ///
    /// A `_` binds nothing, and so does a literal or a range; a `Type as name`
    /// binds only when the `as` is written.
    pub fn bound_names(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.collect_bound_names(&mut out);
        out
    }

    fn collect_bound_names<'a>(&'a self, out: &mut Vec<&'a str>) {
        match &self.kind {
            PatternKind::Ident(name) if pattern_name_binds(name) => out.push(name.as_str()),
            PatternKind::Ident(_) => {}
            PatternKind::Constructor { fields, .. } => {
                for f in fields {
                    f.collect_bound_names(out);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for (_, _, pat) in fields {
                    pat.collect_bound_names(out);
                }
            }
            PatternKind::Tuple(pats) | PatternKind::Or(pats) => {
                for p in pats {
                    p.collect_bound_names(out);
                }
            }
            PatternKind::TypePat { binding, .. } => {
                if let Some(name) = binding {
                    out.push(name.as_str());
                }
            }
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Range { .. } => {}
        }
    }
}

/// Whether a bare name in a pattern binds. A capitalised name tests a variant
/// or a type and never binds (type.enums/PM8), and neither does a path,
/// `Status.Active`.
pub fn pattern_name_binds(name: &str) -> bool {
    !name.contains('.') && !name.starts_with(|c: char| c.is_ascii_uppercase())
}

/// The name of an expression's form, for diagnostics and instrumentation that
/// need to say *what kind* of expression something was without carrying the
/// tree around.
///
/// The method a binary operator desugars to, or `None` for the two that stay
/// operators (`&&` and `||` short-circuit).
///
/// Lives here rather than in the desugar pass because the checker has to
/// recognise the result: after desugaring, `a + b` and `a.field` are both
/// method calls, and only one of them is chaining (`conc.sync/R5`).
pub fn binary_op_method(op: BinOp) -> Option<&'static str> {
    match op {
        BinOp::Add => Some("add"),
        BinOp::Sub => Some("sub"),
        BinOp::Mul => Some("mul"),
        BinOp::Div => Some("div"),
        BinOp::Mod => Some("rem"),
        BinOp::Eq => Some("eq"),
        // `!=` becomes `!a.eq(b)`, so it shares `eq`.
        BinOp::Ne => Some("eq"),
        BinOp::Lt => Some("lt"),
        BinOp::Gt => Some("gt"),
        BinOp::Le => Some("le"),
        BinOp::Ge => Some("ge"),
        BinOp::BitAnd => Some("bit_and"),
        BinOp::BitOr => Some("bit_or"),
        BinOp::BitXor => Some("bit_xor"),
        BinOp::Shl => Some("shl"),
        BinOp::Shr => Some("shr"),
        BinOp::And | BinOp::Or => None,
    }
}

/// The method a unary operator desugars to, or `None` for the ones that stay
/// operators.
pub fn unary_op_method(op: UnaryOp) -> Option<&'static str> {
    match op {
        UnaryOp::Neg => Some("neg"),
        UnaryOp::BitNot => Some("bit_not"),
        UnaryOp::Not | UnaryOp::Ref | UnaryOp::Deref | UnaryOp::Heap => None,
    }
}

/// Is this method name one an operator desugars to? Derived from the two maps
/// above, so a new operator can't be forgotten here.
pub fn is_operator_method(name: &str) -> bool {
    binary_op_of_method(name).is_some() || unary_op_of_method(name).is_some()
}

/// The binary operator a desugared method name came from: `add` → `+`. `eq`
/// answers `==`; `!=` desugars to it too, negated.
pub fn binary_op_of_method(name: &str) -> Option<BinOp> {
    BinOp::ALL.into_iter().find(|op| binary_op_method(*op) == Some(name))
}

/// The unary operator a desugared method name came from: `neg` → `-`.
pub fn unary_op_of_method(name: &str) -> Option<UnaryOp> {
    const UNOPS: &[UnaryOp] = &[
        UnaryOp::Neg, UnaryOp::BitNot, UnaryOp::Not,
        UnaryOp::Ref, UnaryOp::Deref, UnaryOp::Heap,
    ];
    UNOPS.iter().copied().find(|op| unary_op_method(*op) == Some(name))
}

/// Exhaustive on purpose: a new `ExprKind` variant won't compile until it's
/// named here, so the reports built on this can't quietly stop covering a form.
pub fn expr_kind_name(kind: &ExprKind) -> &'static str {
    match kind {
        ExprKind::Int { .. } => "Int",
        ExprKind::Float { .. } => "Float",
        ExprKind::String { .. } => "String",
        ExprKind::Bytes { .. } => "Bytes",
        ExprKind::EmbedFile { .. } => "EmbedFile",
        ExprKind::StringInterp { .. } => "StringInterp",
        ExprKind::Char { .. } => "Char",
        ExprKind::Bool { .. } => "Bool",
        ExprKind::None { .. } => "None",
        ExprKind::Ident { .. } => "Ident",
        ExprKind::GenericName { .. } => "GenericName",
        ExprKind::Type(_) => "Type",
        ExprKind::Binary { .. } => "Binary",
        ExprKind::Unary { .. } => "Unary",
        ExprKind::Call { .. } => "Call",
        ExprKind::MethodCall { .. } => "MethodCall",
        ExprKind::Field { .. } => "Field",
        ExprKind::DynamicField { .. } => "DynamicField",
        ExprKind::OptionalField { .. } => "OptionalField",
        ExprKind::Index { .. } => "Index",
        ExprKind::Block { .. } => "Block",
        ExprKind::If { .. } => "If",
        ExprKind::IfLet { .. } => "IfLet",
        ExprKind::IsPattern { .. } => "IsPattern",
        ExprKind::Match { .. } => "Match",
        ExprKind::Try { .. } => "Try",
        ExprKind::Catch { .. } => "Catch",
        ExprKind::Take { .. } => "Take",
        ExprKind::IsPresent { .. } => "IsPresent",
        ExprKind::Unwrap { .. } => "Unwrap",
        ExprKind::NullCoalesce { .. } => "NullCoalesce",
        ExprKind::Range { .. } => "Range",
        ExprKind::StructLit { .. } => "StructLit",
        ExprKind::Array { .. } => "Array",
        ExprKind::ArrayRepeat { .. } => "ArrayRepeat",
        ExprKind::Tuple { .. } => "Tuple",
        ExprKind::UsingBlock { .. } => "UsingBlock",
        ExprKind::WithAs { .. } => "WithAs",
        ExprKind::Closure { .. } => "Closure",
        ExprKind::Spawn { .. } => "Spawn",
        ExprKind::Cast { .. } => "Cast",
        ExprKind::Convert { .. } => "Convert",
        ExprKind::Unsafe { .. } => "Unsafe",
        ExprKind::Comptime { .. } => "Comptime",
        ExprKind::Select { .. } => "Select",
        ExprKind::Loop { .. } => "Loop",
        ExprKind::Assert { .. } => "Assert",
        ExprKind::Check { .. } => "Check",
    }
}

/// A constant written as a literal: what an attribute's value or a field's
/// declared default reduces to for the readers that splice it.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Int(i128),
    Float(f64),
    Bool(bool),
    Str(String),
    Char(char),
}

impl Expr {
    /// The two sides of an `assert`/`check` condition that compares, and the
    /// operator as written, for a failure message that shows both values. By
    /// here `a == b` is `a.eq(b)` and `a != b` is `!a.eq(b)`. `None` for any
    /// other condition.
    pub fn assert_comparison(&self) -> Option<(&Expr, &Expr, &'static str)> {
        match &self.kind {
            // Desugared comparison: a.eq(b), a.lt(b), etc.
            ExprKind::MethodCall { object, method, args, .. } if args.len() == 1 => {
                let op_str = match method.as_str() {
                    "eq" => "==",
                    "lt" => "<",
                    "gt" => ">",
                    "le" => "<=",
                    "ge" => ">=",
                    _ => return None,
                };
                Some((object.as_ref(), &args[0].expr, op_str))
            }
            // Desugared !=: !(a.eq(b))
            ExprKind::Unary { op: UnaryOp::Not, operand } => {
                if let ExprKind::MethodCall { object, method, args, .. } = &operand.kind {
                    if method == "eq" && args.len() == 1 {
                        return Some((object.as_ref(), &args[0].expr, "!="));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// `Heap(x)` or `memory.Heap(x)`, a one-argument call the caller knows
    /// names `memory.Heap`, made the allocation it stands for (mem.heap/HP3).
    /// Whether the callee is that type is the caller's to know: a program can
    /// name its own function or struct `Heap` (#2274). False, and unchanged,
    /// for a call of any other arity.
    pub fn make_heap_allocation(&mut self) -> bool {
        let (ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. }) = &mut self.kind else { return false };
        if args.len() != 1 {
            return false;
        }
        let operand = args.pop().expect("one argument").expr;
        self.kind = ExprKind::Unary { op: UnaryOp::Heap, operand: Box::new(operand) };
        true
    }

    /// This expression as a literal, with a leading `-` folded into a number.
    pub fn as_literal(&self) -> Option<Literal> {
        Some(match &self.kind {
            ExprKind::Int(n, _) => Literal::Int(*n),
            ExprKind::Float(f, _) => Literal::Float(*f),
            ExprKind::Bool(b) => Literal::Bool(*b),
            ExprKind::String(s) => Literal::Str(s.clone()),
            // `"\{x\}"` arrives as segments, all of them text.
            ExprKind::StringInterp(segments) => {
                let mut text = String::new();
                for seg in segments {
                    match seg {
                        StringSegment::Literal(t) => text.push_str(t),
                        StringSegment::Expr(..) | StringSegment::Placeholder { .. } => return None,
                    }
                }
                Literal::Str(text)
            }
            ExprKind::Char(c) => Literal::Char(*c),
            ExprKind::Unary { op: UnaryOp::Neg, operand } => match operand.as_literal()? {
                Literal::Int(n) => Literal::Int(-n),
                Literal::Float(f) => Literal::Float(-f),
                _ => return None,
            },
            _ => return None,
        })
    }
}
