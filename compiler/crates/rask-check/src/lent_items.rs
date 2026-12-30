// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! type.sequence/SEQ34, SEQ47, SEQ50: who a chain's items belong to, and
//! the terminals that keep items a chain only lends.
//!
//! `to_vec`, `to_map` and `reduce` keep every item they're handed; `find`,
//! `max_by_key` and the other pickers keep the one they answer with. A
//! terminal may keep a Copy item, and one the chain owns, which is what a
//! `map` closure made. Anything else is lent: over a vector held in a place
//! a picked item is the element where it sits, but over a sequence that
//! makes its items nothing holds the item once the walk moves on. The
//! terminal won't deep-clone on the program's behalf; a `map` in front is
//! where the copy is written.
//!
//! The answer is read off the chain's shape and the checker's types, so it
//! runs once types are settled. Lowering asks the same question of a pick
//! (`Chains::picks_lent_item`): its answer is a view of the collection.

use std::collections::HashMap;

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::NodeId;
use rask_types::{GenericArg, Type};

use crate::bodies::Body;
use crate::{CopyVerdict, TypeError, TypedProgram};

/// What a sequence terminal keeps of the items it's handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    /// Every one (`to_vec`, `reduce`).
    KeepsAll,
    /// The one it answers with (`find`, `max_by_key`).
    Picks,
}

/// Who a chain's items belong to (`Chains::chain_head`).
#[derive(Debug)]
pub enum ChainHead {
    /// A `map` made them: the chain's own to give.
    Owns,
    /// Handed on from `head`. A collection still holds each item, so one
    /// can be read where it sits; anything else lends each item for one
    /// call.
    Lends { head: String, collection: bool },
    /// Nothing can be judged.
    Unknown,
}

/// The terminals the declarations mark `@keeps_items` or `@picks_item`,
/// by receiver type name and method.
pub fn item_terminals(decls: &[&[Decl]]) -> HashMap<(String, String), Terminal> {
    let mut out = HashMap::new();
    for decl in decls.iter().copied().flatten() {
        let DeclKind::Impl(i) = &decl.kind else { continue };
        let ty = i.target_ty.name().unwrap_or_default();
        for m in &i.methods {
            let terminal = if rask_ast::attr::has(&m.attrs, "picks_item") {
                Terminal::Picks
            } else if rask_ast::attr::has(&m.attrs, "keeps_items") {
                Terminal::KeepsAll
            } else {
                continue;
            };
            out.insert((ty.clone(), m.name.clone()), terminal);
        }
    }
    out
}

/// Adapters that hand on what they were given. `enumerate` hands on each
/// item too, paired with its index; `as_sequence` is the collection's own
/// chain head (SEQ49).
const LENDS: &[&str] = &["filter", "take", "skip", "take_while", "skip_while", "enumerate", "as_sequence"];

/// Questions about method chains, against one body's types.
pub struct Chains<'a> {
    pub typed: &'a TypedProgram,
    /// The type of a node: the program's, or an instance's when a generic
    /// body is read at one set of type arguments.
    pub node_ty: &'a dyn Fn(&NodeId) -> Option<&'a Type>,
}

impl<'a> Chains<'a> {
    fn ty(&self, e: &Expr) -> Option<&'a Type> {
        (self.node_ty)(&e.id)
    }

    fn type_name_of(&self, ty: &Type) -> Option<String> {
        match ty {
            Type::UnresolvedGeneric { name, .. } => Some(name.to_string()),
            Type::Generic { base: id, .. } | Type::Named(id) => Some(self.typed.types.type_name(*id).as_str().to_string()),
            _ => None,
        }
    }

    fn is_named(&self, e: &Expr, name: &str) -> bool {
        self.ty(e).and_then(|t| self.type_name_of(t)).as_deref() == Some(name)
    }

    /// What `object.method(…)` does with the items it's handed, if it's a
    /// terminal that keeps any. An array walks as a sequence.
    pub fn item_terminal(&self, object: &Expr, method: &str) -> Option<Terminal> {
        let host = match self.ty(object)? {
            Type::Array { .. } => "Sequence".to_string(),
            other => self.type_name_of(other)?,
        };
        self.typed.item_terminals.get(&(host, method.to_string())).copied()
    }

    /// A terminal that answers with one of the items a collection lent it:
    /// `find`, `min`, `max` and their `_by` and `_by_key` forms over a
    /// vector held in a place, or over a chain of adapters that only hand
    /// on what they were given. The answer is the item where it sits, the
    /// same as `get`'s (SEQ34). Answers with the collection that holds it.
    ///
    /// A `map` between the terminal and the source gives the chain items of
    /// its own, which the terminal may hand on (SEQ47). Over anything else
    /// that lends, nothing holds the item once the walk moves on, and
    /// `check` rejects the pick outright.
    pub fn picks_lent_item<'e>(&self, object: &'e Expr, method: &str) -> Option<&'e Expr> {
        if self.item_terminal(object, method) != Some(Terminal::Picks) {
            return None;
        }
        match self.chain_head(object) {
            ChainHead::Lends { collection: true, .. } => Some(self.chain_source(object)),
            _ => None,
        }
    }

    /// Who the items of a chain belong to, read off its shape (SEQ34): walk
    /// back through the adapters that hand on what they were given, and see
    /// what's left.
    pub fn chain_head(&self, expr: &Expr) -> ChainHead {
        let cur = self.chain_source(expr);
        let lends_from = |cur: &Expr| ChainHead::Lends {
            head: call_text(cur).unwrap_or_else(|| "the sequence".to_string()),
            collection: false,
        };
        if let ExprKind::MethodCall { object, method, args, .. } = &cur.kind {
            // A `map` makes values for the chain, which are its own to give.
            if matches!(method.as_str(), "map" | "filter_map") {
                return ChainHead::Owns;
            }
            // `flat_map(f)` is `map(f).flatten()`: it yields what each
            // sequence `f` makes yields, so it owns its items only when every
            // one of those does. Classed as owning,
            // `h.as_sequence().flat_map(|r| r.as_sequence()).find(p)` kept a
            // row `h` still held and natively freed it twice.
            if method == "flat_map" {
                if args.first().is_some_and(|f| self.closure_makes_owners(&f.expr)) {
                    return ChainHead::Owns;
                }
                return lends_from(cur);
            }
            // `chain` yields each half's items as that half hands them over:
            // owned only when both halves own theirs. A lent item stays lent
            // through the second yield, and nothing holds it where a pick
            // could read it in place, so it isn't a collection's any more.
            // Classed as unknowable, `a.as_sequence().chain(b.as_sequence())
            // .find(p)` over vectors of vectors kept a lent row as the
            // answer and natively freed it twice.
            if method == "chain" {
                let other = args.first().map(|a| self.chain_head(&a.expr));
                return match (self.chain_head(object), other) {
                    (ChainHead::Owns, Some(ChainHead::Owns)) => ChainHead::Owns,
                    (ChainHead::Lends { head, .. }, _) | (_, Some(ChainHead::Lends { head, .. })) => {
                        ChainHead::Lends { head, collection: false }
                    }
                    _ => ChainHead::Unknown,
                };
            }
            if method == "flatten" {
                // `Vec<Vec<T>>.flatten` yields `self[i][j]`: an element of a
                // vector it walks, lent for one call (SEQ34).
                if self.is_named(object, "Vec") {
                    return lends_from(cur);
                }
                // `Sequence<Sequence<U>>.flatten` yields what each inner
                // sequence yields. Out of a `map(f)` (through any adapters
                // that hand its sequences on) every inner sequence is one `f`
                // made, so `f`'s results say who owns the items; any other
                // inner sequence was handed to the chain and lends its items
                // like every sequence does (SEQ34). Classed as unknowable,
                // `g.map(|r| r.as_sequence()).flatten().find(p)` kept a row
                // `g` still held and natively freed it twice.
                if let ExprKind::MethodCall { method: m, args: margs, .. } = &self.chain_source(object).kind {
                    if m == "map" && margs.first().is_some_and(|f| self.closure_makes_owners(&f.expr)) {
                        return ChainHead::Owns;
                    }
                }
                return lends_from(cur);
            }
        }
        let Some(ty) = self.ty(cur) else { return ChainHead::Unknown };
        let is_vec = self.type_name_of(ty).as_deref() == Some("Vec");
        let is_array = matches!(ty, Type::Array { .. });
        // A vector or array made for the chain (`load().find(p)`,
        // `v.take_all()`, `[a, b]`) is nobody else's, so its elements are the
        // chain's to give: a call's result is its caller's (mem.borrowing/S3),
        // a literal is a temporary that owns what was put in it, and a lookup
        // that lends answers an option, never a bare `Vec`. An `enumerate`
        // pair is built around the element, and nothing moves it out first.
        if (is_vec || is_array)
            && matches!(cur.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. } | ExprKind::Array(_))
            && !chain_has_before(expr, cur, "enumerate")
        {
            return ChainHead::Owns;
        }
        let head = render_place(cur).or_else(|| call_text(cur)).unwrap_or_else(|| "the sequence".to_string());
        // A vector or an array held in a place holds its elements where a
        // pick can answer with one (mem.borrowing/B1). A map's pairs are made
        // by the walk, so they lend like any sequence's items.
        if is_vec || is_array {
            return ChainHead::Lends { head, collection: is_place(cur) };
        }
        if matches!(self.type_name_of(ty).as_deref(), Some("Map" | "Set" | "Sequence")) {
            return ChainHead::Lends { head, collection: false };
        }
        ChainHead::Unknown
    }

    /// Whether every value the closure `f` can answer, its tail and each
    /// `return`, owns the items it yields.
    fn closure_makes_owners(&self, f: &Expr) -> bool {
        let ExprKind::Closure { body, .. } = &f.kind else { return false };
        let mut results = Vec::new();
        tail_values(body, &mut results);
        rask_ast::visit::walk_expr_pruned(body, &mut |e| {
            if matches!(e.kind, ExprKind::Closure { .. }) {
                return false;
            }
            for st in own_stmts(e) {
                if let StmtKind::Return(Some(v)) = &st.kind {
                    results.push(v);
                }
            }
            true
        });
        !results.is_empty() && results.iter().all(|e| self.result_owns_items(e))
    }

    /// Whether the items of `e`, a value a closure answers, are its
    /// receiver's. A collection answered is handed over whole, with what it
    /// holds (mem.borrowing/S3); a sequence owns its items when its head does.
    fn result_owns_items(&self, e: &Expr) -> bool {
        match self.ty(e) {
            Some(Type::Array { .. }) => true,
            Some(t) if self.type_name_of(t).as_deref() == Some("Vec") => true,
            _ => matches!(self.chain_head(e), ChainHead::Owns),
        }
    }

    /// What a chain walks: `expr` with the adapters that hand on what they
    /// were given peeled off.
    pub fn chain_source<'e>(&self, expr: &'e Expr) -> &'e Expr {
        let mut cur = expr;
        while let ExprKind::MethodCall { object, method, .. } = &cur.kind {
            let lends = LENDS.contains(&method.as_str())
                // A map's keys and values sit in the map.
                || (matches!(method.as_str(), "keys" | "values") && self.is_named(object, "Map"));
            if !lends {
                break;
            }
            cur = object;
        }
        cur
    }
}

/// `self`, or a place inside it (`self.entries`).
pub fn rooted_at_self(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Ident(n) => n == "self",
        ExprKind::Field { object, .. } | ExprKind::Index { object, .. } | ExprKind::MethodCall { object, .. } => {
            rooted_at_self(object)
        }
        _ => false,
    }
}

/// Whether the function is a terminal itself: its own items are its to keep.
fn keeps_own_items(body: &Body) -> bool {
    body.func.is_some_and(|f| ["keeps_items", "picks_item"].iter().any(|a| rask_ast::attr::has(&f.attrs, a)))
}

/// Every terminal in the program's bodies that keeps items its chain only
/// lends, and every `Vec.zip` over elements a copy can't make.
pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let node_ty = |id: &NodeId| typed.node_types.get(id);
    let chains = Chains { typed, node_ty: &node_ty };
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        for stmt in body.stmts {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                let ExprKind::MethodCall { object, method, args, .. } = &e.kind else { return };
                if let Some(err) = keeps_lent(&chains, &body, e, object, method) {
                    found.push(err);
                }
                if method == "zip" && args.len() == 1 {
                    if let Some(err) = zip_of_lent(typed, &body, e) {
                        found.push(err);
                    }
                }
            });
        }
    }
    found
}

/// SEQ47, SEQ50: `object.method(…)` keeps items `object` only lends.
fn keeps_lent(chains: &Chains, body: &Body, expr: &Expr, object: &Expr, method: &str) -> Option<TypeError> {
    let typed = chains.typed;
    let terminal = chains.item_terminal(object, method)?;
    if keeps_own_items(body) && rooted_at_self(chains.chain_source(object)) {
        return None;
    }
    let ChainHead::Lends { head, collection } = chains.chain_head(object) else { return None };
    if terminal == Terminal::Picks && collection {
        return None;
    }
    let result = chains.ty(expr)?;
    // The item as the terminal sees it: a `T?` for the pickers and
    // `reduce`, a `Vec<T>` for `to_vec`, and for `to_map` the key and the
    // value, either of which may be the lent one.
    let mut items: Vec<Type> = match chains.type_name_of(result).as_deref() {
        Some("Vec") => vec_elem(result).into_iter().collect(),
        Some("Map") => match result {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
                args.iter().map(|GenericArg::Type(t)| (**t).clone()).collect()
            }
            _ => Vec::new(),
        },
        _ => result.as_option().cloned().into_iter().collect(),
    };
    // `enumerate` builds its pair, so the pair is the chain's own; only the
    // half it was lent has to copy. `v.enumerate().to_vec()` over strings is
    // a `(u64, string)`: 24 bytes, not Copy, and nothing in it that isn't.
    if chain_has(object, "enumerate") {
        items = items
            .into_iter()
            .map(|t| match &t {
                Type::Tuple(parts) if parts.len() == 2 => parts[1].clone(),
                _ => t,
            })
            .collect();
    }
    let elem = items.into_iter().find(|t| {
        // Not settled: nothing to judge, and the checker reports it. An
        // unbounded `T` moves (G1a).
        typed.types.copy_verdict_params_move(t, &|n| body.is_param(n), &|n| body.is_copy_param(n)) == CopyVerdict::Move
    })?;
    Some(TypeError::KeepsLentItems {
        terminal: method.to_string(),
        elem: typed.types.display_type(&elem),
        lender: head,
        collection,
        cloneable: typed.types.clone_call_handle(&elem).is_none(),
        span: expr.span,
    })
}

/// SEQ47 for `Vec.zip`: it borrows both vectors and builds pairs that own
/// what they hold, so each side has to be something a copy can produce. For
/// a vector of vectors nothing could: the pairs and the source both held the
/// same inner vectors and freed them twice (#1652).
fn zip_of_lent(typed: &TypedProgram, body: &Body, expr: &Expr) -> Option<TypeError> {
    let is_vec_zip = matches!(
        typed.call_targets.get(&expr.id),
        Some(crate::Callee::Method { recv, method, .. })
            if method == "zip" && crate::receiver_name(recv, &typed.types).as_deref() == Some("Vec")
    );
    if !is_vec_zip {
        return None;
    }
    let Some(Type::Tuple(parts)) = typed.node_types.get(&expr.id).and_then(vec_elem) else { return None };
    // An element holding a handle with no `clone` (an `any I` box among them)
    // is already refused by the checker, which says why (E0965).
    let elem = parts.iter().find(|elem| {
        !matches!(elem, Type::Var(_))
            && typed.types.uncloneable_handle(elem).is_none()
            && typed.types.copy_verdict_with(elem, &|n| body.is_param(n), &|n| body.is_copy_param(n)) != CopyVerdict::Copy
    })?;
    Some(TypeError::ZipOfLentItems { elem: typed.types.display_type(elem), span: expr.span })
}

/// `T` out of a `Vec<T>`.
fn vec_elem(ty: &Type) -> Option<Type> {
    let (Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. }) = ty else { return None };
    match args.first()? {
        GenericArg::Type(t) => Some((**t).clone()),
    }
}

/// `rows`, `self.rows` or `grid[i]`: storage that outlives the statement.
fn is_place(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Ident(_) => true,
        ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => is_place(object),
        _ => false,
    }
}

/// Whether the adapters between `expr` and its source `cur` include
/// `adapter`.
fn chain_has_before(expr: &Expr, cur: &Expr, adapter: &str) -> bool {
    let mut at = expr;
    while !std::ptr::eq(at, cur) {
        let ExprKind::MethodCall { object, method, .. } = &at.kind else { return false };
        if method == adapter {
            return true;
        }
        at = object;
    }
    false
}

/// Whether a chain passes through `adapter`.
fn chain_has(expr: &Expr, adapter: &str) -> bool {
    let mut cur = expr;
    while let ExprKind::MethodCall { object, method, .. } = &cur.kind {
        if method == adapter {
            return true;
        }
        cur = object;
    }
    false
}

/// The values `e` can finish with, through blocks and the arms of an `if`
/// or `match`. A block ending in a statement adds nothing: its exits are its
/// `return`s.
fn tail_values<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match &e.kind {
        ExprKind::Block(stmts) => {
            if let Some(Stmt { kind: StmtKind::Expr(v) | StmtKind::ComptimeIf(v), .. }) = stmts.last() {
                tail_values(v, out);
            }
        }
        ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => {
            tail_values(then_branch, out);
            if let Some(e) = else_branch {
                tail_values(e, out);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                tail_values(&arm.body, out);
            }
        }
        _ => out.push(e),
    }
}

/// The statements an expression holds directly, loop bodies flattened in.
fn own_stmts(e: &Expr) -> Vec<&Stmt> {
    let mut out = Vec::new();
    if let ExprKind::Block(body)
    | ExprKind::Loop { body, .. }
    | ExprKind::UsingBlock { body, .. }
    | ExprKind::WithAs { body, .. }
    | ExprKind::Unsafe { body }
    | ExprKind::Comptime { body } = &e.kind
    {
        flatten_stmts(body, &mut out);
    }
    out
}

fn flatten_stmts<'s>(body: &'s [Stmt], out: &mut Vec<&'s Stmt>) {
    for stmt in body {
        out.push(stmt);
        match &stmt.kind {
            StmtKind::While { body, .. }
            | StmtKind::WhileLet { body, .. }
            | StmtKind::Loop { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::ComptimeFor { body, .. }
            | StmtKind::Comptime(body) => flatten_stmts(body, out),
            StmtKind::Ensure { body, catch_handler } => {
                flatten_stmts(body, out);
                if let Some((_, handler)) = catch_handler {
                    flatten_stmts(handler, out);
                }
            }
            _ => {}
        }
    }
}

/// `items`, `self.items` or `grid[…]`, for a message; `None` for anything
/// that isn't a place.
fn render_place(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(n) => Some(n.clone()),
        ExprKind::Field { object, field, .. } => Some(format!("{}.{}", render_place(object)?, field)),
        ExprKind::Index { object, .. } => Some(format!("{}[…]", render_place(object)?)),
        _ => None,
    }
}

/// `items` or `self.items`, for a message.
pub(crate) fn place_text(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(name.clone()),
        ExprKind::Field { object, field, .. } => Some(format!("{}.{}", place_text(object)?, field)),
        _ => None,
    }
}

/// `sites()`, `try f()` or `items.clone()`, for a message.
fn call_text(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Try { expr } => Some(format!("try {}", place_text(expr).or_else(|| call_text(expr))?)),
        ExprKind::Unwrap { expr, .. } => Some(format!("{}!", place_text(expr).or_else(|| call_text(expr))?)),
        ExprKind::Call { func, .. } => Some(format!("{}()", place_text(func)?)),
        ExprKind::MethodCall { object, method, .. } => {
            let recv = place_text(object).or_else(|| call_text(object))?;
            Some(format!("{}.{}()", recv, method))
        }
        _ => None,
    }
}
