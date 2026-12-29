// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `comptime if` inside an unrolled `comptime for`.
//!
//! Inside the loop, `item.has<A>()` decides which branch of a `comptime if`
//! exists at all. Native unrolls the loop and drops the other branch; the
//! interpreter walks it instead, so it asks the same question of the body
//! before running it. Both read the shape and the condition here, so they
//! can't disagree about which branch survives (type.annotations/AN6).

use crate::expr::{BinOp, Expr, ExprKind, UnaryOp};
use crate::stmt::{Stmt, StmtKind};

/// A `comptime if` statement's condition and both branches; `None` for any
/// other statement.
pub fn parts(stmt: &Stmt) -> Option<(&Expr, &Expr, Option<&Expr>)> {
    let StmtKind::ComptimeIf(e) = &stmt.kind else { return None };
    let ExprKind::If { cond, then_branch, else_branch, .. } = &e.kind else {
        return None;
    };
    Some((cond, then_branch, else_branch.as_deref()))
}

/// A `comptime` expression's `comptime if`: `let s = comptime if c { a } else { b }`
/// parses to a `comptime` expression whose one statement is the `comptime if`.
pub fn parts_in(body: &[Stmt]) -> Option<(&Expr, &Expr, Option<&Expr>)> {
    match body {
        [stmt] => parts(stmt),
        _ => None,
    }
}

/// Does the body ask what a type's own codec is: `reflect.has_decode<T>()`,
/// `reflect.has_encode<T>()` (or either imported and called bare), `reflect.DecodeWire<T>` or `reflect.EncodeWire<T>`
/// (std.reflect)? Those answers differ per instance, and the branch a
/// `comptime if` on them leaves holds code only that instance can check
/// (`T.decode(wire)`), so a generic body that asks is written out for each
/// instance like one with a `comptime for`, and checked there, not as written.
pub fn asks_about_codecs(body: &[Stmt]) -> bool {
    use crate::rewrite::{self, Rewrite};
    use crate::ty::TypeExpr;
    struct Find(bool);
    impl Rewrite for Find {
        fn expr(&mut self, e: &mut Expr) {
            // Read before checking, so by spelling: `fields` imported from
            // `reflect` is called bare. A function of the program's own by
            // that name only costs it a check per instance.
            let asks = match &e.kind {
                ExprKind::MethodCall { object, method, type_args: Some(_), .. } => {
                    matches!(&object.kind, ExprKind::Ident(n) if n == "reflect").then_some(method.as_str())
                }
                ExprKind::Call { func, .. } => match &func.kind {
                    ExprKind::GenericName { name, .. } => Some(name.as_str()),
                    _ => None,
                },
                _ => None,
            };
            if matches!(asks, Some("has_decode" | "has_encode")) {
                self.0 = true;
            }
        }
        fn ty(&mut self, t: &mut TypeExpr) {
            t.walk_paths(&mut |path| {
                if let [m, n] = path {
                    if m == "reflect" && matches!(n.as_str(), "DecodeWire" | "EncodeWire") {
                        self.0 = true;
                    }
                }
            });
        }
    }
    let mut find = Find(false);
    let mut copy = body.to_vec();
    for s in &mut copy {
        rewrite::rewrite_stmt(s, &mut find);
    }
    find.0
}

/// A generic function whose body asks about codecs, or decides a `comptime
/// if` on one of its own type parameters or on one of `owner` (the type
/// parameters of the type a method is for): checked, and its `comptime`
/// questions answered, for each instance and not as written.
pub fn is_instance_checked(f: &crate::decl::FnDecl, owner: &[String]) -> bool {
    (!crate::type_params::signature_type_param_names(f).is_empty() && asks_about_codecs(&f.body))
        || decides_per_instance(f, owner)
}

/// Does a `comptime if` in the body read one of the function's type
/// parameters, or one of `outer` (the type parameters of the type a method
/// is for)? A `comptime N` is read by name (`comptime if N >= 8`), a type
/// parameter as a type argument (`comptime if is_rec<T>()`). Either is
/// known per instance and not before (ctrl.comptime/CT4), and the branch
/// not taken can hold code only some instances can compile (`v[7]` on a
/// four-lane vector), so the body is written out per instance and decided
/// there (CT59). Decided once for the generic body, every instance got the
/// first one's answer (#2765). A parameter is matched by name: a local
/// shadowing it only costs a check per instance.
pub fn decides_per_instance(f: &crate::decl::FnDecl, outer: &[String]) -> bool {
    use crate::visit::{self, Visit};
    let mut params = crate::type_params::signature_type_param_names(f);
    params.extend(outer.iter().cloned());
    if params.is_empty() {
        return false;
    }
    struct Find<'p> {
        params: &'p [String],
        found: bool,
    }
    impl Find<'_> {
        fn names(&self, n: &str) -> bool {
            self.params.iter().any(|p| p == n)
        }
        fn reads(&mut self, cond: &Expr) {
            visit::walk_expr_pruned(cond, &mut |e| {
                let type_args: &[crate::ty::TypeExpr] = match &e.kind {
                    ExprKind::Ident(n) if self.names(n) => {
                        self.found = true;
                        &[]
                    }
                    ExprKind::MethodCall { type_args: Some(args), .. } => args,
                    _ => e.written_type_args(),
                };
                for t in type_args {
                    t.walk_paths(&mut |path| {
                        if let [n] = path {
                            if self.params.iter().any(|p| p == n) {
                                self.found = true;
                            }
                        }
                    });
                }
                !self.found
            });
        }
        /// Every condition of an `if` / `else if` chain.
        fn chain(&mut self, cond: &Expr, else_branch: Option<&Expr>) {
            for cond in chain_conditions(cond, else_branch) {
                self.reads(cond);
            }
        }
    }
    impl<'a> Visit<'a> for Find<'_> {
        fn expr(&mut self, e: &'a Expr) -> bool {
            if let ExprKind::Comptime { body } = &e.kind {
                if let Some((cond, _, else_branch)) = parts_in(body) {
                    self.chain(cond, else_branch);
                }
            }
            !self.found
        }
        fn stmt(&mut self, s: &'a Stmt) -> bool {
            if let Some((cond, _, else_branch)) = parts(s) {
                self.chain(cond, else_branch);
            }
            !self.found
        }
    }
    let mut find = Find { params: &params, found: false };
    visit::visit_body(&f.body, &mut find);
    find.found
}

/// The statements of whichever branch a decided condition selects. A branch
/// that isn't a block gives `None`, and a false condition with no `else`
/// gives an empty slice: the branch is gone.
pub fn branch<'a>(taken: bool, then_branch: &'a Expr, else_branch: Option<&'a Expr>) -> Option<&'a [Stmt]> {
    let chosen = if taken {
        then_branch
    } else {
        match else_branch {
            Some(e) => e,
            None => return Some(&[]),
        }
    };
    match &chosen.kind {
        ExprKind::Block(stmts) => Some(stmts),
        _ => None,
    }
}

/// The conditions of an `if` / `else if` chain, in the order they're asked.
pub fn chain_conditions<'a>(cond: &'a Expr, else_branch: Option<&'a Expr>) -> Vec<&'a Expr> {
    let mut out = vec![cond];
    let mut rest = else_branch;
    while let Some(ExprKind::If { cond, else_branch, .. }) = rest.map(|e| &e.kind) {
        out.push(cond);
        rest = else_branch.as_deref();
    }
    out
}

/// The statements of arm `index` of an `if` / `else if` chain: the branch
/// of its `index`th condition, or, one past the last condition, the final
/// `else` (an empty slice when there is none). `None` for an index past
/// that, or a branch that isn't a block.
pub fn arm<'a>(then_branch: &'a Expr, else_branch: Option<&'a Expr>, index: usize) -> Option<&'a [Stmt]> {
    if index == 0 {
        return branch(true, then_branch, else_branch);
    }
    match else_branch.map(|e| &e.kind) {
        Some(ExprKind::If { then_branch, else_branch, .. }) => arm(then_branch, else_branch.as_deref(), index - 1),
        _ if index == 1 => branch(false, then_branch, else_branch),
        _ => None,
    }
}

/// The statements of the branch a decided chain keeps: `then` when `cond`
/// holds, else the `else` block, else — for `else if` — the same question of
/// the next link. `None` when any condition on the way can't be decided.
pub fn choose<'a>(
    cond: &Expr,
    then_branch: &'a Expr,
    else_branch: Option<&'a Expr>,
    fact: &mut impl FnMut(&Expr) -> Option<Fact>,
) -> Option<&'a [Stmt]> {
    if decide(cond, fact)? {
        return branch(true, then_branch, else_branch);
    }
    match else_branch.map(|e| &e.kind) {
        Some(ExprKind::If { cond, then_branch, else_branch, .. }) => {
            choose(cond, then_branch, else_branch.as_deref(), fact)
        }
        _ => branch(false, then_branch, else_branch),
    }
}

/// What one fact about the loop iteration folds to.
#[derive(Debug, Clone, PartialEq)]
pub enum Fact {
    Bool(bool),
    /// An integer, and the range of its type (`const SMALL: u8 = 200`,
    /// `f.offset` is a `usize`). `None` is a literal or an untyped const,
    /// which is an `i64`. Arithmetic that leaves the range doesn't fold: the
    /// program overflows there, and an answer would be a different program.
    Int(i128, Option<(i128, i128)>),
    Float(f64),
    Str(String),
    /// A payload-less enum variant, by its enum's checked name:
    /// `f.wire_kind == WireKind.I64`. Only `==` compares two.
    Variant { ty: String, variant: String },
}

impl Fact {
    /// An integer of no particular declared type: a literal, a reflect fact.
    pub fn int(n: i128) -> Fact {
        Fact::Int(n, None)
    }
}

/// The range of an integer type by its name, for a const's declared type.
pub fn int_range(name: &str) -> Option<(i128, i128)> {
    Some(match name {
        "i8" => (i8::MIN as i128, i8::MAX as i128),
        "i16" => (i16::MIN as i128, i16::MAX as i128),
        "i32" => (i32::MIN as i128, i32::MAX as i128),
        "i64" | "isize" => (i64::MIN as i128, i64::MAX as i128),
        "u8" => (0, u8::MAX as i128),
        "u16" => (0, u16::MAX as i128),
        "u32" => (0, u32::MAX as i128),
        "u64" | "usize" => (0, u64::MAX as i128),
        _ => return None,
    })
}

/// A condition built from facts only the loop iteration can answer,
/// combined with `!`, `&&`, `||` and comparisons. `fact` answers one fact
/// about the item — a method call (`item.has<A>()`) or a property
/// (`item.serialized`, `item.type_name`) — or gives `None`.
///
/// A comparison reaches here desugared to a method call (`a.eq(b)`,
/// `a.lt(b)`, and `!a.eq(b)` for `!=`). It folds when both sides are facts
/// or literals of the same kind: `item.type_name == "f64"` does,
/// `item.type_name == other` doesn't. Integer `+`, `-`, `*`, `/`, `%` and unary `-`
/// fold too. Anything else a side names — a module const, a `reflect.*()`
/// call — goes to `fact` as well, which answers what its backend knows.
pub fn decide(cond: &Expr, fact: &mut impl FnMut(&Expr) -> Option<Fact>) -> Option<bool> {
    match value(cond, fact)? {
        Fact::Bool(b) => Some(b),
        _ => None,
    }
}

/// The value of each module const whose initializer folds from literals and
/// other consts — `const W = 16`, `const TWICE = W * 2`, `const F = "f64"`.
/// A const may name one declared after it, or one from a package that comes
/// later in the list, so the fold repeats until a round adds nothing. A
/// `comptime if` can compare against these; every backend builds the table
/// here so they fold the same names.
///
/// `declared` is the type the const was written with, if any: an integer
/// type holds the value and arithmetic on it to its range, and a float type
/// makes an integer literal a float (`const F: f64 = 7`).
pub fn const_facts<'a>(
    consts: impl IntoIterator<Item = (&'a str, &'a Expr, Option<&'a str>)>,
) -> std::collections::HashMap<String, Fact> {
    const_facts_keyed(consts, &|_| None, &|_| None)
}

/// `const_facts` with each const under a key of the caller's choosing. A
/// name in an initializer finds its const by `key_at`, falling back to the
/// name as written: MIR keys a dependency's consts by link symbol, and a
/// package's `LIMIT` is not the program's. `leaf` answers any other part the
/// caller knows, such as an enum variant (`const MODE = Mode.Fast`).
pub fn const_facts_keyed<'a, 'k>(
    consts: impl IntoIterator<Item = (&'a str, &'a Expr, Option<&'a str>)>,
    key_at: &dyn Fn(crate::NodeId) -> Option<&'k str>,
    leaf: &dyn Fn(&Expr) -> Option<Fact>,
) -> std::collections::HashMap<String, Fact> {
    let consts: Vec<_> = consts.into_iter().collect();
    let mut folded: Vec<Option<Fact>> = vec![None; consts.len()];
    let mut table = std::collections::HashMap::new();
    loop {
        let mut grew = false;
        for (i, (name, init, declared)) in consts.iter().enumerate() {
            if folded[i].is_some() {
                continue;
            }
            let fact = value(init, &mut |e| match &e.kind {
                ExprKind::Ident(n) => table.get(key_at(e.id).unwrap_or(n.as_str())).cloned(),
                _ => leaf(e),
            });
            let fact = match (fact, *declared) {
                (Some(Fact::Int(n, _)), Some("f32" | "f64")) => Some(Fact::Float(n as f64)),
                (Some(Fact::Int(n, _)), Some(ty)) => match int_range(ty) {
                    Some((lo, hi)) if n < lo || n > hi => None,
                    Some(r) => Some(Fact::Int(n, Some(r))),
                    // A type the fold doesn't know (`i128`, a nominal type):
                    // nothing to hold the value to, so it isn't folded.
                    None => None,
                },
                (other, _) => other,
            };
            if let Some(fact) = fact {
                table.insert(name.to_string(), fact.clone());
                folded[i] = Some(fact);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    // Two consts under one key (callers that key by name alone): the one
    // declared last wins, whichever round folded it.
    let mut table = std::collections::HashMap::new();
    for ((name, ..), fact) in consts.iter().zip(folded) {
        if let Some(fact) = fact {
            table.insert(name.to_string(), fact);
        }
    }
    table
}

/// The range a written suffix holds a literal to: `100u8` folds as a `u8`,
/// so `100u8 * 3` overflows rather than folding to 300. A suffix the
/// lexer chose for a literal too big for `i64`, or a 128-bit one, leaves it
/// untyped as before.
fn suffix_range(suffix: crate::token::IntSuffix) -> Option<(i128, i128)> {
    use crate::token::IntSuffix::*;
    int_range(match suffix {
        I8 => "i8",
        I16 => "i16",
        I32 => "i32",
        I64 => "i64",
        Isize => "isize",
        U8 => "u8",
        U16 => "u16",
        U32 => "u32",
        U64 => "u64",
        Usize => "usize",
        I128 | U128 | U64ByMagnitude | I128ByMagnitude | U128ByMagnitude => return None,
    })
}

/// A literal's value. A negative number is `-n` after desugaring, and is
/// one too.
pub fn literal(expr: &Expr) -> Option<Fact> {
    match &expr.kind {
        ExprKind::Bool(b) => Some(Fact::Bool(*b)),
        ExprKind::Int(n, suffix) => Some(Fact::Int(*n, suffix.and_then(suffix_range))),
        ExprKind::Float(x, _) => Some(Fact::Float(*x)),
        ExprKind::String(s) => Some(Fact::Str(s.clone())),
        ExprKind::MethodCall { object, method, args, .. } if method == "neg" && args.is_empty() => {
            match literal(object)? {
                Fact::Int(n, r) => Some(Fact::Int(-n, r)),
                Fact::Float(x) => Some(Fact::Float(-x)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// What `expr` folds to: literals, arithmetic, comparisons, and the names
/// `fact` knows. `None` when any part isn't known at compile time.
pub fn value(expr: &Expr, fact: &mut impl FnMut(&Expr) -> Option<Fact>) -> Option<Fact> {
    if let Some(lit) = literal(expr) {
        return Some(lit);
    }
    match &expr.kind {
        ExprKind::MethodCall { object, method, args, .. } if method == "neg" && args.is_empty() => {
            match value(object, fact)? {
                Fact::Int(n, range) => in_range(n.checked_neg()?, range),
                Fact::Float(x) => Some(Fact::Float(-x)),
                _ => None,
            }
        }
        ExprKind::MethodCall { object, method, args, .. }
            if args.len() == 1 && matches!(method.as_str(), "add" | "sub" | "mul" | "div" | "rem") =>
        {
            let (l, r) = (value(object, fact)?, value(&args[0].expr, fact)?);
            if let (Fact::Float(a), Fact::Float(b)) = (&l, &r) {
                return Some(Fact::Float(match method.as_str() {
                    "add" => a + b,
                    "sub" => a - b,
                    "mul" => a * b,
                    "div" => a / b,
                    _ => a % b,
                }));
            }
            let (Fact::Int(a, ra), Fact::Int(b, rb)) = (l, r) else {
                return None;
            };
            in_range(match method.as_str() {
                "add" => a.checked_add(b)?,
                "sub" => a.checked_sub(b)?,
                "mul" => a.checked_mul(b)?,
                // Truncating, as the language's integer `/` and `%` are; by
                // zero it doesn't fold, and the program says so where it runs.
                "div" => a.checked_div(b)?,
                _ => a.checked_rem(b)?,
            }, ra.or(rb))
        }
        // `!x` after desugaring.
        ExprKind::MethodCall { object, method, args, .. } if method == "not" && args.is_empty() => {
            Some(Fact::Bool(!decide(object, fact)?))
        }
        ExprKind::MethodCall { object, method, args, .. }
            if args.len() == 1 && matches!(method.as_str(), "eq" | "lt" | "le" | "gt" | "ge") =>
        {
            let (l, r) = (value(object, fact)?, value(&args[0].expr, fact)?);
            let ord = match (&l, &r) {
                (Fact::Int(a, _), Fact::Int(b, _)) => a.cmp(b),
                (Fact::Float(a), Fact::Float(b)) => a.partial_cmp(b)?,
                (Fact::Str(a), Fact::Str(b)) => a.cmp(b),
                (Fact::Bool(a), Fact::Bool(b)) if method == "eq" => a.cmp(b),
                (Fact::Variant { ty: ta, variant: a }, Fact::Variant { ty: tb, variant: b })
                    if method == "eq" && ta == tb =>
                {
                    a.cmp(b)
                }
                _ => return None,
            };
            Some(Fact::Bool(match method.as_str() {
                "eq" => ord.is_eq(),
                "lt" => ord.is_lt(),
                "le" => ord.is_le(),
                "gt" => ord.is_gt(),
                _ => ord.is_ge(),
            }))
        }
        ExprKind::MethodCall { .. } | ExprKind::Call { .. } | ExprKind::Field { .. } | ExprKind::Ident(_) => fact(expr),
        ExprKind::Unary { op: UnaryOp::Not, operand } => Some(Fact::Bool(!decide(operand, fact)?)),
        // Short-circuit, as at run time: the right side of `f.has<A>() &&
        // f.get<A>().x > 5` is only a question when the left side holds.
        ExprKind::Binary { op: BinOp::And, left, right } => {
            Some(Fact::Bool(decide(left, fact)? && decide(right, fact)?))
        }
        ExprKind::Binary { op: BinOp::Or, left, right } => {
            Some(Fact::Bool(decide(left, fact)? || decide(right, fact)?))
        }
        _ => None,
    }
}

/// `n` as an integer fact, when it fits the range of its type: the one it
/// carries, else `i64`'s.
fn in_range(n: i128, range: Option<(i128, i128)>) -> Option<Fact> {
    let (lo, hi) = range.unwrap_or((i64::MIN as i128, i64::MAX as i128));
    (lo..=hi).contains(&n).then_some(Fact::Int(n, range))
}
