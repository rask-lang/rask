// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! What the compiler knows about a program that its source doesn't say, as
//! labels on spans (tool.annotate).
//!
//! One layer for every surface that shows these: `rask annotate` prints them
//! beside the source, the LSP shows them as inlay hints, and `rask lint` reads
//! the inferred signatures to flag and write them out (AN3). Nothing here
//! decides anything: each label is a fact an earlier pass recorded.

pub mod harden;

use std::collections::{BTreeMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::Stmt;
use rask_ast::ty::ParamMode;
use rask_ast::{NodeId, Span};
use rask_check::TypedProgram;
use rask_resolve::SymbolKind;
use rask_effects::EffectMap;
use rask_types::{FnSignature, Type};

/// What a label is about. The order is the order labels on one line are
/// joined in (AN4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A value moved into a `take` parameter at a call.
    ParamMode,
    /// What a closure that outlives its frame carries in.
    Captures,
    /// The types an untyped function's copies have.
    InferredSignature,
    /// What a function does beyond computing its result.
    Effects,
}

impl Kind {
    /// The name the JSON output uses (JS2).
    pub fn name(self) -> &'static str {
        match self {
            Kind::ParamMode => "param_mode",
            Kind::Captures => "captures",
            Kind::InferredSignature => "inferred_signature",
            Kind::Effects => "effects",
        }
    }
}

/// Who a label is for (TR1, TR2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    /// A wrong guess here changes what the code does to data or when it runs.
    Review,
    /// Reading aids.
    Full,
}

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Tier::Review => "review",
            Tier::Full => "full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub span: Span,
    pub kind: Kind,
    pub text: String,
    pub tier: Tier,
    /// The function the label sits in, by its effect-map name
    /// (`load_defaults`, `Parser.next`).
    pub function: String,
}

/// A function whose signature leaves something out, with what each copy of
/// it was checked as (type.gradual/IS3).
#[derive(Debug, Clone)]
pub struct InferredSignature {
    /// As written after `func`: `damage`.
    pub name: String,
    /// The effect-map name, which names a method with its type:
    /// `Player.damage`.
    pub key: String,
    /// The `func` declaration's span, as written.
    pub span: Span,
    /// One per copy. A function with written parameter types has exactly
    /// one. Empty when nothing calls it (type.gradual/GC17).
    pub copies: Vec<Copy>,
    /// A parameter has no written type.
    pub untyped: bool,
    /// `self` is written without a mode and the checker gave it one
    /// (type.gradual/GC9): `"mutate"` when the body writes through it,
    /// `"take"` when it gives it away. Nothing at the call says so
    /// (mem.parameters/PM4 marks arguments, not receivers).
    pub self_mode: Option<&'static str>,
    /// The error type is written `or _` (type.errors/ER39).
    pub infers_errors: bool,
}

/// One copy of a function: its declaration and what it was checked as.
#[derive(Debug, Clone)]
pub struct Copy {
    pub decl: NodeId,
    pub sig: FnSignature,
}

/// Every label for the program's functions, sorted by file, position and
/// kind. `effects` is effect inference's map for the same program.
pub fn annotate(decls: &[Decl], typed: &TypedProgram, effects: &EffectMap) -> Vec<Annotation> {
    let mut out = Vec::new();
    for sig in inferred_signatures(decls, typed) {
        out.push(Annotation {
            span: sig.span,
            kind: Kind::InferredSignature,
            text: render_signature(&sig, typed),
            tier: Tier::Review,
            function: sig.key.clone(),
        });
    }
    for (key, f) in functions(decls) {
        if !has_source(f) {
            continue;
        }
        if let Some(e) = effects.get(&key) {
            out.push(Annotation {
                span: f.span,
                kind: Kind::Effects,
                text: e.label(),
                // `[pure]` on every function is noise in review; that a
                // function stopped being pure shows as a change (DF2).
                tier: if e.is_pure() { Tier::Full } else { Tier::Review },
                function: key.clone(),
            });
        }
        body_labels(&f.body, &key, typed, &mut out);
    }
    for decl in decls {
        if let DeclKind::Test(t) = &decl.kind {
            if decl.span.end > decl.span.start {
                body_labels(&t.body, &format!("test {:?}", t.name), typed, &mut out);
            }
        }
    }
    out.sort_by(|a, b| {
        (a.span.file_id, a.span.start, a.kind, &a.text).cmp(&(b.span.file_id, b.span.start, b.kind, &b.text))
    });
    // Copies of one untyped function share their body's spans.
    out.dedup_by(|a, b| a.span == b.span && a.kind == b.kind && a.text == b.text);
    out
}

/// Every non-public function or method that leaves a parameter type, its
/// return type or its receiver's mode out, once each, with the signatures
/// its copies were checked at.
pub fn inferred_signatures(decls: &[Decl], typed: &TypedProgram) -> Vec<InferredSignature> {
    // Copies keep their original's span, so they group under it. A method
    // copy after the first is filed under a name of its own; the group
    // takes its name from the original, or else from its first copy.
    let mut first_copy: HashSet<NodeId> = HashSet::new();
    let mut copied: HashSet<NodeId> = HashSet::new();
    for (copy, original) in &typed.gradual.copy_of {
        if copied.insert(*original) {
            first_copy.insert(*copy);
        }
    }
    let is_copy: HashSet<NodeId> = typed.gradual.copy_of.iter().map(|(c, _)| *c).collect();
    // A conformance method takes the interface's types (type.gradual/GC24):
    // not a sketch.
    let conforming: HashSet<NodeId> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Impl(i) if i.interface.is_some() => Some(i.methods.iter().map(|m| m.id)),
            _ => None,
        })
        .flatten()
        .collect();
    let mut by_original: BTreeMap<(u16, usize), InferredSignature> = BTreeMap::new();
    for (key, f) in functions(decls) {
        if f.is_pub || !has_source(f) || conforming.contains(&f.id) {
            continue;
        }
        let self_mode = inferred_self_mode(f, typed);
        if !leaves_types_out(f) && self_mode.is_none() {
            continue;
        }
        let untyped = f.params.iter().any(|p| p.name != "self" && p.ty.is_none());
        let entry = by_original.entry((f.span.file_id, f.span.start)).or_insert_with(|| InferredSignature {
            name: f.name.clone(),
            key: key.clone(),
            span: f.span,
            copies: Vec::new(),
            untyped,
            self_mode: None,
            infers_errors: infers_errors(f),
        });
        entry.self_mode = entry.self_mode.or(self_mode);
        if !is_copy.contains(&f.id) || first_copy.contains(&f.id) {
            entry.name = f.name.clone();
            entry.key = key;
        }
        // An untyped function nothing calls is kept as written, with
        // nothing settled: it has no copies.
        if untyped && !is_copy.contains(&f.id) {
            continue;
        }
        if let Some(sig) = typed.fn_sigs.get(&f.id) {
            entry.copies.push(Copy { decl: f.id, sig: sig.clone() });
        }
    }
    // `func main() { … }` returning nothing is how a unit function is
    // written, not a sketch: only a value it returns is inferred.
    by_original
        .into_values()
        .filter(|s| {
            s.untyped || s.self_mode.is_some() || s.infers_errors || s.copies.iter().any(|c| !matches!(c.sig.ret, Type::Unit))
        })
        .collect()
}

/// `self` written bare, and the checker found the body writes through it
/// (`mutate`) or gives it away (`take`).
fn inferred_self_mode(m: &FnDecl, typed: &TypedProgram) -> Option<&'static str> {
    if !m.params.iter().any(|p| p.name == "self" && !p.is_mutate && !p.is_take) {
        return None;
    }
    if typed.take_self_fns.contains(&m.id) {
        Some("take")
    } else if typed.mutate_self_fns.contains(&m.id) {
        Some("mutate")
    } else {
        None
    }
}

/// `name: (string) -> usize, (Vec<i32>) -> usize` (IS3), the copies in
/// text order so the label doesn't move when calls are reordered.
/// `name: no callers` when nothing calls it.
pub fn render_signature(sig: &InferredSignature, typed: &TypedProgram) -> String {
    let mut copies: Vec<String> = sig.copies.iter().map(|c| render_copy(&c.sig, sig.self_mode, typed)).collect();
    copies.sort();
    copies.dedup();
    if copies.is_empty() {
        return format!("{}: no callers", sig.name);
    }
    format!("{}: {}", sig.name, copies.join(", "))
}

/// One copy: `(Vec<i32>) -> usize`, or `(mutate self, i32)` for a method
/// whose receiver mode was inferred.
pub fn render_copy(sig: &FnSignature, self_mode: Option<&str>, typed: &TypedProgram) -> String {
    let mut params: Vec<String> = Vec::new();
    if let Some(mode) = self_mode {
        params.push(format!("{mode} self"));
    }
    params.extend(sig.params.iter().filter(|(n, _)| n != "self").map(|(_, t)| show(t, typed)));
    let ret = if matches!(sig.ret, Type::Unit) { String::new() } else { format!(" -> {}", show(&sig.ret, typed)) };
    format!("({}){}", params.join(", "), ret)
}

pub(crate) fn show(ty: &Type, typed: &TypedProgram) -> String {
    typed.types.display_type_names(ty).to_string()
}

/// Declarations the compiler made up (prelude, desugaring) have no text
/// to label.
fn has_source(f: &FnDecl) -> bool {
    f.span.end > f.span.start
}

fn leaves_types_out(f: &FnDecl) -> bool {
    f.params.iter().any(|p| p.name != "self" && p.ty.is_none()) || f.ret_ty.is_none() && !f.body.is_empty() || infers_errors(f)
}

/// `-> T or _`: the success type written, the errors left to the body.
fn infers_errors(f: &FnDecl) -> bool {
    use rask_ast::ty::TypeExpr;
    matches!(&f.ret_ty, Some(TypeExpr::Result { err, .. }) if matches!(err.as_ref(), TypeExpr::Named { path, args, .. } if args.is_empty() && path.len() == 1 && path[0] == "_"))
}

/// The program's functions and methods, by effect-map name.
pub(crate) fn functions(decls: &[Decl]) -> Vec<(String, &FnDecl)> {
    let mut out = Vec::new();
    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => out.push((f.name.clone(), f)),
            DeclKind::Struct(s) => out.extend(s.methods.iter().map(|m| (format!("{}.{}", s.name, m.name), m))),
            DeclKind::Enum(e) => out.extend(e.methods.iter().map(|m| (format!("{}.{}", e.name, m.name), m))),
            DeclKind::Impl(i) => {
                let ty = i.target_ty.name().unwrap_or_else(|| i.target_ty.to_string());
                out.extend(i.methods.iter().map(|m| (format!("{ty}.{}", m.name), m)));
            }
            _ => {}
        }
    }
    out
}

/// Moves at `take` call sites and what carrying closures take in.
fn body_labels(body: &[Stmt], key: &str, typed: &TypedProgram, out: &mut Vec<Annotation>) {
    let mut push = |span: Span, kind: Kind, text: String| {
        out.push(Annotation { span, kind, text, tier: Tier::Review, function: key.to_string() });
    };
    rask_ast::visit::walk_body(body, &mut |e: &Expr| match &e.kind {
        ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
            let Some(modes) = typed.call_modes.get(&e.id) else { return };
            if let ExprKind::MethodCall { object, .. } = &e.kind {
                if modes.takes_self {
                    if let Some(name) = moved_place(object, typed) {
                        push(e.span, Kind::ParamMode, format!("moves {name}"));
                    }
                }
            }
            for (arg, mode) in args.iter().zip(&modes.params) {
                if *mode == ParamMode::Take {
                    if let Some(name) = moved_place(&arg.expr, typed) {
                        push(arg.expr.span, Kind::ParamMode, format!("moves {name}"));
                    }
                }
            }
        }
        ExprKind::Closure { .. } if typed.escaping_closures.contains(&e.id) => {
            let moved: Vec<&str> =
                typed.moved_captures.get(&e.id).map(|m| m.iter().map(|(n, _)| n.as_str()).collect()).unwrap_or_default();
            let lent = typed.lent_captures.get(&e.id);
            let mut parts = Vec::new();
            for (name, first) in typed.closure_captures.get(&e.id).into_iter().flatten() {
                let Some(ty) = typed.node_types.get(first).cloned() else { continue };
                // A lent parameter stays borrowed (CM3); one of a copy
                // type is indistinguishable from a copy, so it reads as one.
                if lent.is_some_and(|l| l.contains(name)) && !typed.types.is_copy(&ty) {
                    continue;
                }
                let verb = if moved.contains(&name.as_str()) { "moves" } else { "copies" };
                parts.push(format!("[{verb}: {name} ({})]", show(&ty, typed)));
            }
            if !parts.is_empty() {
                push(e.span, Kind::Captures, parts.join(" "));
            }
        }
        _ => {}
    });
}

/// The place a `take` argument names, when passing it moves the value: a
/// copied value stays where it was.
fn moved_place(e: &Expr, typed: &TypedProgram) -> Option<String> {
    let name = spelled(e, typed)?;
    let ty = typed.node_types.get(&e.id)?;
    if typed.types.is_copy(ty) {
        return None;
    }
    Some(name)
}

/// `x` or `x.field…`, rooted in a local binding: `Shape.Dot` names a
/// variant, not a place.
fn spelled(e: &Expr, typed: &TypedProgram) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(n) => {
            let sym = typed.symbols.get(*typed.resolutions.get(&e.id)?)?;
            matches!(sym.kind, SymbolKind::Variable { .. } | SymbolKind::Parameter { .. }).then(|| n.clone())
        }
        ExprKind::Field { object, field, .. } => Some(format!("{}.{field}", spelled(object, typed)?)),
        _ => None,
    }
}

