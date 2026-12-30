// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Statement AST nodes.

use crate::{NodeId, Span};
use crate::expr::{Expr, Pattern, PatternKind};

/// A statement in the AST.
#[derive(Debug, Clone)]
pub struct Stmt {
    pub id: NodeId,
    pub kind: StmtKind,
    pub span: Span,
}

/// Binding pattern in a for-in loop.
#[derive(Debug, Clone)]
pub enum ForBinding {
    /// Single variable: `for x in ...`
    Single(String),
    /// Tuple destructuring: `for (h, v) in ...`
    Tuple(Vec<String>),
}

/// Pattern element in tuple destructuring: `const (a, (b, c), _) = ...`
#[derive(Debug, Clone)]
pub enum TuplePat {
    /// Named binding
    Name(String),
    /// Wildcard `_`
    Wildcard,
    /// Nested tuple: `(b, c)`
    Nested(Vec<TuplePat>),
}

impl ForBinding {
    /// Whether the binding is mutable (`for mutate x in ...`).
    /// Stored separately in StmtKind::For.
    pub fn names(&self) -> Vec<&str> {
        match self {
            ForBinding::Single(n) => vec![n.as_str()],
            ForBinding::Tuple(ns) => ns.iter().map(|n| n.as_str()).collect(),
        }
    }
}

impl TuplePat {
    /// Collect all named bindings (flattened), skipping wildcards.
    pub fn flat_names(&self) -> Vec<&str> {
        match self {
            TuplePat::Name(n) => vec![n.as_str()],
            TuplePat::Wildcard => vec![],
            TuplePat::Nested(pats) => pats.iter().flat_map(|p| p.flat_names()).collect(),
        }
    }
}

/// Collect all named bindings from a list of TuplePat elements.
pub fn tuple_pats_flat_names(pats: &[TuplePat]) -> Vec<&str> {
    pats.iter().flat_map(|p| p.flat_names()).collect()
}

/// Every name a pattern binds, in source order.
///
/// Shared so the resolver, the checker and the two backends agree about what a
/// destructuring binding introduces.
pub fn pattern_binding_names(pattern: &Pattern) -> Vec<String> {
    let mut out = Vec::new();
    collect_pattern_binding_names(pattern, &mut out);
    out
}

fn collect_pattern_binding_names(pattern: &Pattern, out: &mut Vec<String>) {
    match &pattern.kind {
        PatternKind::Ident(name) => out.push(name.clone()),
        PatternKind::Struct { fields, .. } => {
            for (_, _, p) in fields {
                collect_pattern_binding_names(p, out);
            }
        }
        PatternKind::Constructor { fields, .. } => {
            for p in fields {
                collect_pattern_binding_names(p, out);
            }
        }
        PatternKind::Tuple(patterns) | PatternKind::Or(patterns) => {
            for p in patterns {
                collect_pattern_binding_names(p, out);
            }
        }
        PatternKind::TypePat { binding, .. } => {
            if let Some(name) = binding {
                out.push(name.clone());
            }
        }
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Range { .. } => {}
    }
}

impl Stmt {
    /// The names this statement binds in the block around it.
    pub fn bound_names(&self) -> Vec<String> {
        match &self.kind {
            StmtKind::Let { name, .. } | StmtKind::Mut { name, .. } => vec![name.clone()],
            StmtKind::LetTuple { patterns, .. } | StmtKind::MutTuple { patterns, .. } => {
                tuple_pats_flat_names(patterns).into_iter().map(str::to_string).collect()
            }
            StmtKind::LetPattern { pattern, .. } => pattern_binding_names(pattern),
            _ => Vec::new(),
        }
    }
}

/// The kind of statement.
#[derive(Debug, Clone)]
pub enum StmtKind {
    /// Expression statement
    Expr(Expr),
    /// Mut binding (rebindable)
    Mut {
        name: String,
        name_span: Span,
        ty: Option<crate::ty::TypeExpr>,
        init: Expr,
    },
    /// Mut tuple destructuring
    MutTuple {
        patterns: Vec<TuplePat>,
        init: Expr,
    },
    /// Let binding (immutable)
    Let {
        name: String,
        name_span: Span,
        ty: Option<crate::ty::TypeExpr>,
        init: Expr,
    },
    /// Let tuple destructuring
    LetTuple {
        patterns: Vec<TuplePat>,
        init: Expr,
    },
    /// Binding through a pattern: `let Point(x, y) = p`, `mut Point(x, ..) = p`,
    /// and the guard `let Circle(r) = s else { return }`.
    ///
    /// A pattern that can fail to match needs `else_branch`, which must diverge;
    /// the pattern's names are bound in the enclosing block after it. One variant
    /// with `is_mut`, where the tuple form has a `Let`/`Mut` pair: the two
    /// spellings differ only in whether the bindings can be reassigned.
    LetPattern {
        pattern: Pattern,
        init: Expr,
        is_mut: bool,
        else_branch: Option<Box<Expr>>,
    },
    /// Assignment.
    ///
    /// `op` records the compound form the source used — `i += 1` is stored with
    /// `value` already expanded to `i + 1` and `op: Some(BinOp::Add)`. Everything
    /// downstream reads `value` and ignores `op`; it exists so the formatter can
    /// write back what was written instead of expanding every `+=` in the tree.
    Assign {
        target: Expr,
        value: Expr,
        op: Option<crate::expr::BinOp>,
    },
    /// Return statement
    Return(Option<Expr>),
    /// Break statement (optional label, optional value for loop-with-value)
    Break {
        label: Option<String>,
        value: Option<Expr>,
    },
    /// Continue statement
    Continue(Option<String>),
    /// While loop
    While {
        label: Option<String>,
        cond: Expr,
        body: Vec<Stmt>,
    },
    /// While-let pattern matching loop
    WhileLet {
        label: Option<String>,
        pattern: crate::expr::Pattern,
        expr: Expr,
        body: Vec<Stmt>,
    },
    /// Loop (infinite)
    Loop {
        label: Option<String>,
        body: Vec<Stmt>,
    },
    /// For-in loop
    For {
        label: Option<String>,
        binding: ForBinding,
        mutate: bool,
        iter: Expr,
        body: Vec<Stmt>,
    },
    /// Ensure block (deferred cleanup)
    Ensure {
        body: Vec<Stmt>,
        /// `catch e => handler`: the binder and the handler's statements (ctrl.ensure/ER2)
        catch_handler: Option<(String, Vec<Stmt>)>,
    },
    /// Comptime block (compile-time evaluated)
    Comptime(Vec<Stmt>),
    /// `comptime if c { … } else { … }`: the `if` expression. The condition
    /// is decided while compiling; the chosen branch is ordinary runtime code
    /// (control.comptime/CT56–CT57). Its own node, since `comptime { if … }`
    /// is a block that runs the whole `if` while compiling.
    ComptimeIf(Expr),
    /// Comptime for loop — unrolled at compile/monomorphization time (CT48–CT54)
    ComptimeFor {
        binding: ForBinding,
        iter: Expr,
        body: Vec<Stmt>,
    },
    /// `(f.name): value` in the body of a `comptime for` written in an
    /// argument list: one named argument per iteration (std.encoding/E26).
    /// Unrolling turns each into an ordinary named argument.
    NamedArg {
        name: Expr,
        value: Expr,
    },
    /// Discard statement — explicitly drop a value and invalidate its binding (D1–D3)
    Discard {
        name: String,
        name_span: Span,
    },
}
