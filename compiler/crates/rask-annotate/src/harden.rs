// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Writing an inferred signature into the source (tool.lint/FX2, FX3;
//! type.gradual "Make signature explicit").
//!
//! One copy gives its types. Several give a type parameter wherever their
//! types differ, bound by the one interface that covers what the body calls
//! on it (type.gradual/IS2). Anything else is left for a person, with the
//! reason. Whether the written signature still checks is the caller's
//! question: it has the package to check again (FX4).

use std::collections::{BTreeSet, HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::{NodeId, Span};
use rask_check::TypedProgram;
use rask_types::{FnParam, GenericArg, Type, TypeDef, TypeId};

use crate::{functions, inferred_signatures, show, InferredSignature};

/// Replace `old` at `start` in file `file_id` with `new`. An insertion has
/// an empty `old`; the caller refuses an edit whose `old` isn't there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub file_id: u16,
    pub start: usize,
    pub old: String,
    pub new: String,
}

/// One way to write the signature: the edits, the names the file must
/// import for it (`memory.Link`), and the `func` line it leaves.
#[derive(Debug, Clone)]
pub struct Written {
    pub edits: Vec<Edit>,
    pub imports: Vec<String>,
    pub header: String,
}

#[derive(Debug, Clone)]
pub enum Plan {
    /// Ways to write it, grouped by how much the bounds claim, least first.
    /// The caller keeps the first group in which exactly one way checks
    /// (FX3, FX4). A function with one copy has one group of one.
    Write { tiers: Vec<Vec<Written>>, generic: bool },
    /// Why a person has to write it.
    Decide(String),
}

#[derive(Debug, Clone)]
pub struct Hardening {
    pub sig: InferredSignature,
    pub plan: Plan,
}

/// Most bound combinations tried for one function.
const MAX_WAYS: usize = 32;

/// Every inferred signature with how to write it.
pub fn harden(decls: &[Decl], typed: &TypedProgram) -> Vec<Hardening> {
    let fns: HashMap<NodeId, &FnDecl> = functions(decls).into_iter().map(|(_, f)| (f.id, f)).collect();
    inferred_signatures(decls, typed)
        .into_iter()
        .map(|sig| {
            let plan = plan(&sig, &fns, decls, typed).unwrap_or_else(Plan::Decide);
            Hardening { sig, plan }
        })
        .collect()
}

fn plan(sig: &InferredSignature, fns: &HashMap<NodeId, &FnDecl>, decls: &[Decl], typed: &TypedProgram) -> Result<Plan, String> {
    if sig.copies.is_empty() {
        return Err("nothing calls it, so no copy says what its types are".to_string());
    }
    let copies: Vec<&FnDecl> = sig.copies.iter().map(|c| fns.get(&c.decl).copied()).collect::<Option<_>>()
        .ok_or_else(|| "a copy has no declaration (compiler bug)".to_string())?;
    let f = copies[0];
    let header = f.header.ok_or_else(|| "the declaration has no written header".to_string())?;

    // Names already in the copies' types are taken. One of them that isn't
    // this function's own is a caller's type parameter (a copy made inside a
    // generic, type.gradual/GC23): it becomes this function's too.
    let mut taken = HashSet::new();
    for c in &sig.copies {
        for (_, t) in &c.sig.params {
            names_in(t, &mut taken);
        }
        names_in(&c.sig.ret, &mut taken);
    }
    // A copy made inside a generic carries that generic's type parameters
    // with their bounds (GC23); the ones the header writes are its own.
    let written = header.type_params.min(f.type_params.len());
    let own: HashSet<String> = f.type_params[..written].iter().map(|tp| tp.name.clone()).collect();
    let callers: HashMap<String, Option<String>> = copies[0].type_params.iter()
        .filter(|tp| !own.contains(&tp.name))
        .map(|tp| {
            let bounds: Vec<String> = tp.bounds.iter().map(|b| b.ty.source()).collect();
            (tp.name.clone(), (!bounds.is_empty()).then(|| bounds.join(" + ")))
        })
        .collect();
    taken.extend(own.iter().cloned());
    let block = block_params(sig, f, decls);
    taken.extend(block.iter().map(|(n, _)| n.clone()));

    let cx = Context { sig, copies: &copies, header, taken: &taken, own: &own, callers: &callers, block: &block, decls, fns, typed };
    // A part every copy has at the receiver's type argument may be the
    // block's parameter or the type it happened to be. The copies can't
    // tell, so each pick is tried, fewest block parameters first.
    let mut optional = 0;
    let first = written_ways(&cx, &HashSet::new(), &mut optional);
    let mut results = vec![first];
    for mask in masks(optional).into_iter().skip(1) {
        results.push(written_ways(&cx, &mask, &mut 0));
    }
    let mut tiers = Vec::new();
    let mut generic = false;
    let mut why = None;
    for r in results {
        match r {
            Ok((t, g)) => {
                tiers.extend(t);
                generic |= g;
            }
            Err(e) => {
                why.get_or_insert(e);
            }
        }
    }
    match why {
        Some(why) if tiers.is_empty() => Err(why),
        _ => Ok(Plan::Write { tiers, generic }),
    }
}

/// The tiers for one pick of block parameters, and whether they declare
/// any type parameter. Separate parameters first; one shared where copies
/// agree only when separate ones can't be written or don't check.
fn written_ways(cx: &Context, substitute: &HashSet<usize>, optional: &mut usize) -> Result<(Vec<Vec<Written>>, bool), String> {
    let shared = ways(false, cx, substitute, optional)?;
    let split = ways(true, cx, substitute, &mut 0)
        .ok()
        .filter(|split| split.params > shared.params);
    let generic = shared.params > 0;
    let mut tiers = split.map(|s| s.tiers).unwrap_or_default();
    tiers.extend(shared.tiers);
    Ok((tiers, generic))
}

/// Every subset of `0..n`, smallest first. Past four, only none and all:
/// the checks multiply.
fn masks(n: usize) -> Vec<HashSet<usize>> {
    if n > 4 {
        return vec![HashSet::new(), (0..n).collect()];
    }
    let mut out: Vec<HashSet<usize>> = (0..1usize << n)
        .map(|bits| (0..n).filter(|i| bits & (1 << i) != 0).collect())
        .collect();
    out.sort_by_key(|m| {
        let mut v: Vec<usize> = m.iter().copied().collect();
        v.sort();
        (m.len(), v)
    });
    out
}

/// The type parameters of the struct, enum or `extend` block a method is
/// in, each with its type in every copy, read off the copy's `self`.
fn block_params(sig: &InferredSignature, f: &FnDecl, decls: &[Decl]) -> Vec<(String, Vec<Type>)> {
    let holds = |methods: &[FnDecl]| methods.iter().any(|m| m.span == f.span);
    let by_position = |tps: &[rask_ast::decl::TypeParam]| tps.iter().enumerate().map(|(i, tp)| (tp.name.clone(), i)).collect::<Vec<_>>();
    let positions: Vec<(String, usize)> = decls.iter().find_map(|d| match &d.kind {
        DeclKind::Struct(s) if holds(&s.methods) => Some(by_position(&s.type_params)),
        DeclKind::Enum(e) if holds(&e.methods) => Some(by_position(&e.type_params)),
        DeclKind::Impl(i) if holds(&i.methods) => {
            // `extend Pair<K, i64>`: K is the block's, at position 0.
            let names = i.header_params.as_deref().unwrap_or_default();
            let rask_ast::ty::TypeExpr::Named { args, .. } = &i.target_ty else { return Some(Vec::new()) };
            Some(args.iter().enumerate().filter_map(|(k, a)| match a {
                rask_ast::ty::TypeExpr::Named { path, args, .. } if args.is_empty() && path.len() == 1 && names.contains(&path[0]) => Some((path[0].clone(), k)),
                _ => None,
            }).collect())
        }
        _ => None,
    }).unwrap_or_default();
    positions.into_iter().filter_map(|(name, k)| {
        let bindings: Option<Vec<Type>> = sig.copies.iter().map(|c| {
            match c.sig.params.iter().find(|(n, _)| n == "self").map(|(_, t)| t) {
                Some(Type::Generic { args, .. }) => args.get(k).map(|GenericArg::Type(t)| (**t).clone()),
                _ => None,
            }
        }).collect();
        bindings.map(|b| (name, b))
    }).collect()
}

/// The ways of writing one function's signature, by tier.
struct Ways {
    tiers: Vec<Vec<Written>>,
    /// How many type parameters they declare.
    params: usize,
}

/// What every way of writing one function starts from.
struct Context<'a> {
    sig: &'a InferredSignature,
    copies: &'a [&'a FnDecl],
    header: rask_ast::decl::FnHeader,
    /// Names the copies' types already use.
    taken: &'a HashSet<String>,
    /// The type parameters the header writes.
    own: &'a HashSet<String>,
    /// A generic caller's type parameters the copies carry, with bounds.
    callers: &'a HashMap<String, Option<String>>,
    /// The enclosing block's type parameters, with each copy's binding.
    block: &'a [(String, Vec<Type>)],
    decls: &'a [Decl],
    fns: &'a HashMap<NodeId, &'a FnDecl>,
    typed: &'a TypedProgram,
}

/// `substitute` picks which optional block-parameter parts (in the order
/// they're met) are written as the block's parameter; `optional` gets how
/// many there were.
fn ways(split: bool, cx: &Context, substitute: &HashSet<usize>, optional: &mut usize) -> Result<Ways, String> {
    let Context { sig, copies, header, taken, own, callers, block, decls, fns, typed } = *cx;
    let f = copies[0];
    let written = header.type_params.min(f.type_params.len());
    let mut gen = Generalize {
        params: Vec::new(),
        split,
        taken: taken.clone(),
        own: own.clone(),
        block,
        substitute,
        optional: 0,
        frozen: false,
        failed: None,
    };

    // Each parameter, lined up across the copies by name.
    let mut param_types: Vec<Option<Type>> = Vec::new();
    for p in &f.params {
        if p.name == "self" {
            param_types.push(None);
            continue;
        }
        let tys: Vec<&Type> = sig.copies.iter()
            .map(|c| c.sig.params.iter().find(|(n, _)| *n == p.name).map(|(_, t)| t))
            .collect::<Option<_>>()
            .ok_or_else(|| format!("a copy has no parameter `{}` (compiler bug)", p.name))?;
        param_types.push(Some(gen.of(&tys)));
    }
    gen.frozen = true;
    let rets: Vec<&Type> = sig.copies.iter().map(|c| &c.sig.ret).collect();
    let ret = gen.of(&rets);
    *optional = gen.optional;
    if let Some(why) = gen.failed.take() {
        return Err(why);
    }

    // The bounds each new type parameter could take: every interface that
    // requires what the body calls on it, least demanding first.
    let mut choices: Vec<Vec<(Option<String>, usize)>> = Vec::new();
    let mut undecided = Vec::new();
    for (name, bindings) in &gen.params {
        if let (Some(bound), Some(Type::UnresolvedNamed(n))) = (callers.get(name), bindings.first()) {
            if n == name {
                choices.push(vec![(bound.clone(), 0)]);
                continue;
            }
        }
        let needs = needs(copies, bindings, fns, typed);
        if !needs.fields.is_empty() {
            let fields: Vec<String> = needs.fields.iter().map(|f| format!("`.{f}`")).collect();
            undecided.push(format!("`{name}` is {}, and the body reads {}; an interface can't require a field", list(bindings, typed), fields.join(", ")));
            continue;
        }
        let mut options: Vec<(Option<String>, usize)> = if needs.methods.is_empty() && needs.interfaces.is_empty() {
            vec![(None, 0)]
        } else {
            let candidates = covering(&needs, bindings, typed);
            if candidates.is_empty() {
                let mut wanted: Vec<String> = needs.methods.iter().map(|m| format!("`{m}`")).collect();
                wanted.extend(needs.interfaces.iter().map(|i| format!("`{i}`")));
                undecided.push(format!(
                    "`{name}` is {}, and no interface requires {} of all of them; declare one and `implements` it for each",
                    list(bindings, typed),
                    wanted.join(", ")
                ));
                continue;
            }
            candidates.into_iter().map(|(n, size)| (Some(n), size)).collect()
        };
        // Copies at types that copy checked a body that may lean on it
        // (returning a borrowed parameter, say). A generic `T` moves
        // (type.generics/G1a), so `Copy` is the next thing to claim.
        if bindings.iter().all(|b| !matches!(b, Type::UnresolvedNamed(_)) && typed.types.is_copy(b)) {
            let with_copy: Vec<(Option<String>, usize)> = options.iter()
                .map(|(b, size)| (Some(b.as_ref().map_or("Copy".to_string(), |b| format!("{b} + Copy"))), size + 1))
                .collect();
            options.extend(with_copy);
            options.sort_by_key(|(_, size)| *size);
        }
        choices.push(options);
    }
    if !undecided.is_empty() {
        return Err(undecided.join("; "));
    }
    if !gen.params.is_empty() && written > 0 {
        return Err("it already has type parameters; the new ones go beside them by hand".to_string());
    }

    // What doesn't depend on the bounds.
    let file_id = f.span.file_id;
    let mut edits = Vec::new();
    let mut shown_params = Vec::new();
    let mut named = BTreeSet::new();
    for (p, ty) in f.params.iter().zip(&param_types) {
        let mode = if p.is_take { "take " } else if p.is_mutate { "mutate " } else { "" };
        match ty {
            None => {
                let inferred = sig.self_mode.filter(|_| mode.is_empty()).map(|m| format!("{m} "));
                if let Some(written) = &inferred {
                    edits.push(Edit { file_id, start: p.name_span.start, old: String::new(), new: written.clone() });
                }
                shown_params.push(format!("{}self", inferred.as_deref().unwrap_or(mode)));
            }
            Some(ty) => {
                let text = show(ty, typed).to_string();
                if p.ty.is_none() {
                    type_names(ty, typed, &mut named);
                    edits.push(Edit { file_id, start: p.name_span.end, old: String::new(), new: format!(": {text}") });
                }
                shown_params.push(format!("{mode}{}: {text}", p.name));
            }
        }
    }
    let ret_text = if matches!(ret, Type::Unit) { String::new() } else { format!(" -> {}", show(&ret, typed)) };
    match (&f.ret_ty, header.ret) {
        (None, _) if !ret_text.is_empty() => {
            type_names(&ret, typed, &mut named);
            edits.push(Edit { file_id, start: header.params_end, old: String::new(), new: ret_text.clone() });
        }
        (Some(_), Some(at)) if sig.infers_errors => {
            let Type::Result { err, .. } = &ret else {
                return Err(format!("`or _` was inferred as `{}`, not an error union (compiler bug)", show(&ret, typed)));
            };
            type_names(err, typed, &mut named);
            edits.push(Edit { file_id, start: at.end - 1, old: "_".to_string(), new: show(err, typed).to_string() });
        }
        _ => {}
    }

    // A written return type stays as written, `-> T` in a generic block
    // included, though the copy's says `-> i64`. An `or _` shows the error
    // the edit above fills in for its `_`, which ends the written type.
    let shown_ret = match (&f.ret_ty, &ret) {
        (Some(written), Type::Result { err, .. }) if sig.infers_errors => match written.source().strip_suffix('_') {
            Some(head) => format!(" -> {head}{}", show(err, typed)),
            None => ret_text.clone(),
        },
        (Some(written), _) if !sig.infers_errors => format!(" -> {}", written.source()),
        _ => ret_text.clone(),
    };

    // One way per combination of bounds, grouped by what they claim in all.
    let mut ways: Vec<(usize, Written)> = Vec::new();
    for combo in combinations(&choices) {
        let mut edits = edits.clone();
        let mut named = named.clone();
        let generics = if gen.params.is_empty() {
            String::new()
        } else {
            let ps: Vec<String> = gen.params.iter().zip(&combo)
                .map(|((n, _), (b, _))| match b { Some(b) => format!("{n}: {b}"), None => n.clone() })
                .collect();
            named.extend(combo.iter().filter_map(|(b, _)| b.as_deref()).flat_map(|b| b.split(" + ")).map(str::to_string));
            let text = format!("<{}>", ps.join(", "));
            edits.insert(0, Edit { file_id, start: header.name.end, old: String::new(), new: text.clone() });
            text
        };
        let header = format!("func {}{generics}({}){shown_ret}", sig.name, shown_params.join(", "));
        let imports = imports_needed(&named, file_id, decls);
        let claims = combo.iter().map(|(_, size)| size).sum();
        ways.push((claims, Written { edits, imports, header }));
    }
    let mut tiers: Vec<Vec<Written>> = Vec::new();
    let mut last = None;
    for (claims, way) in ways {
        if last == Some(claims) {
            tiers.last_mut().expect("a tier was opened").push(way);
        } else {
            tiers.push(vec![way]);
            last = Some(claims);
        }
    }
    Ok(Ways { tiers, params: gen.params.len() })
}

/// Every pick of one choice per parameter, least claimed in total first,
/// at most `MAX_WAYS` of them.
fn combinations(choices: &[Vec<(Option<String>, usize)>]) -> Vec<Vec<(Option<String>, usize)>> {
    let mut out: Vec<Vec<(Option<String>, usize)>> = vec![Vec::new()];
    for options in choices {
        out = out.iter()
            .flat_map(|prefix| options.iter().map(move |o| {
                let mut v = prefix.clone();
                v.push(o.clone());
                v
            }))
            .collect();
        out.sort_by_key(|c| c.iter().map(|(_, s)| s).sum::<usize>());
        out.truncate(MAX_WAYS);
    }
    out
}

/// The `module.Name` imports a file needs before it can name `names`: a
/// stdlib type or interface outside BI1's set that the file doesn't already
/// import and the program doesn't declare itself.
fn imports_needed(names: &BTreeSet<String>, file_id: u16, decls: &[Decl]) -> Vec<String> {
    let declared: HashSet<&str> = decls.iter().filter_map(|d| match &d.kind {
        DeclKind::Struct(s) => Some(s.name.as_str()),
        DeclKind::Enum(e) => Some(e.name.as_str()),
        DeclKind::Interface(t) => Some(t.name.as_str()),
        DeclKind::Union(u) => Some(u.name.as_str()),
        _ => None,
    }).collect();
    let imported = |module: &str, name: &str| decls.iter().any(|d| {
        d.span.file_id == file_id && matches!(&d.kind, DeclKind::Import(i) if i.path.first().is_some_and(|m| m == module)
            && (i.is_glob || i.path.len() == 2 && i.path[1] == name && i.alias.as_deref().is_none_or(|a| a == name)))
    });
    names.iter()
        .filter(|n| !declared.contains(n.as_str()))
        .filter_map(|n| rask_resolve::import_for(n).filter(|m| m != n).map(|m| (m, n)))
        .filter(|(m, n)| !imported(m, n))
        .map(|(m, n)| format!("{m}.{n}"))
        .collect()
}

/// The edit that adds `imports` to a file: after its last import, or else
/// after the comment lines it starts with (the licence header, a `//!`
/// module doc), never between a `///` doc comment and its item.
pub fn import_edit(imports: &BTreeSet<String>, file_id: u16, decls: &[Decl], source: &str) -> Option<Edit> {
    if imports.is_empty() {
        return None;
    }
    let lines: String = imports.iter().map(|i| format!("import {i}\n")).collect();
    let last_import = decls.iter()
        .filter(|d| d.span.file_id == file_id && matches!(d.kind, DeclKind::Import(_)) && d.span.end > d.span.start)
        // A declaration's span runs on to the next declaration, over blank
        // lines and the next one's doc comment; the import itself ends
        // with its last line that is neither.
        .map(|d| {
            let (start, end) = (d.span.start.min(source.len()), d.span.end.min(source.len()));
            let mut end = start + source[start..end].trim_end().len();
            while let Some(nl) = source[start..end].rfind('\n') {
                let last = source[start + nl + 1..end].trim_start();
                if !last.is_empty() && !last.starts_with("//") {
                    break;
                }
                end = start + source[start..start + nl].trim_end().len();
            }
            end
        })
        .max();
    let line_end = |at: usize| source[at..].find('\n').map_or(source.len(), |i| at + i + 1);
    if let Some(end) = last_import {
        return Some(Edit { file_id, start: line_end(end), old: String::new(), new: lines });
    }
    let mut at = 0;
    while at < source.len() {
        let line = &source[at..line_end(at)];
        let t = line.trim_start();
        if t.starts_with("//") && !t.starts_with("///") || t.is_empty() && at == 0 {
            at = line_end(at);
        } else {
            break;
        }
    }
    let blank_follows = source[at..].starts_with('\n');
    let lines = if at > 0 && !source[..at].ends_with("\n\n") {
        format!("\n{lines}")
    } else {
        lines
    };
    let new = if blank_follows { lines } else { format!("{lines}\n") };
    Some(Edit { file_id, start: at, old: String::new(), new })
}

fn type_names(t: &Type, typed: &TypedProgram, out: &mut BTreeSet<String>) {
    visit_type(t, &mut |t| match t {
        Type::Named(id) | Type::Generic { base: id, .. } => {
            out.insert(typed.types.type_name(*id));
        }
        _ => {}
    });
}

/// Lines the copies' types up part by part. Where they agree the part is
/// kept; where they differ it becomes a type parameter, shared by every part
/// that differs the same way. Frozen, it only reuses parameters: the return
/// type may differ only where a parameter does (FX3).
struct Generalize<'a> {
    params: Vec<(String, Vec<Type>)>,
    /// Give every part that differs its own parameter, even where two
    /// differ the same way. Copies that happen to agree don't make a claim
    /// that the parameters must (type.gradual/IS2: claim least).
    split: bool,
    taken: HashSet<String>,
    /// The function's own type parameters; any other name is a caller's.
    own: HashSet<String>,
    /// The enclosing block's type parameters and each copy's binding. A
    /// part that differs exactly as one does is that parameter.
    block: &'a [(String, Vec<Type>)],
    /// Which of the parts every copy has at a block parameter's binding are
    /// written as the parameter, by the order they're met.
    substitute: &'a HashSet<usize>,
    optional: usize,
    frozen: bool,
    failed: Option<String>,
}

impl Generalize<'_> {
    fn of(&mut self, tys: &[&Type]) -> Type {
        let first = tys[0];
        let same = tys.iter().all(|t| *t == first);
        let block = self.block.iter()
            .find(|(_, b)| b.len() == tys.len() && b.iter().zip(tys).all(|(b, t)| b == *t))
            .map(|(n, _)| n.clone());
        if let Some(name) = block {
            if !same {
                return Type::UnresolvedNamed(name);
            }
            let i = self.optional;
            self.optional += 1;
            if self.substitute.contains(&i) {
                return Type::UnresolvedNamed(name);
            }
        }
        if same && contains_unsettled(first) {
            self.fail("a copy has a type that never settled (compiler bug)".to_string());
            return first.clone();
        }
        if same && !self.has_foreign(first) {
            return first.clone();
        }
        if let (true, Type::UnresolvedNamed(n)) = (same, first) {
            return self.adopt(n, tys.len());
        }
        let all = |f: &dyn Fn(&Type) -> bool| tys.iter().all(|t| f(t));
        match first {
            Type::Generic { base, args } if all(&|t| matches!(t, Type::Generic { base: b, args: a } if b == base && a.len() == args.len())) => {
                let args = (0..args.len())
                    .map(|i| {
                        let column: Vec<&Type> = tys.iter().map(|t| match t {
                            Type::Generic { args, .. } => match &args[i] { GenericArg::Type(t) => t.as_ref() },
                            _ => unreachable!(),
                        }).collect();
                        GenericArg::Type(Box::new(self.of(&column)))
                    })
                    .collect();
                Type::Generic { base: *base, args }
            }
            Type::Tuple(items) if all(&|t| matches!(t, Type::Tuple(i) if i.len() == items.len())) => {
                Type::Tuple((0..items.len()).map(|i| {
                    let column: Vec<&Type> = tys.iter().map(|t| match t { Type::Tuple(i2) => &i2[i], _ => unreachable!() }).collect();
                    self.of(&column)
                }).collect())
            }
            Type::Array { len, .. } if all(&|t| matches!(t, Type::Array { len: l, .. } if l == len)) => {
                let column: Vec<&Type> = tys.iter().map(|t| match t { Type::Array { elem, .. } => elem.as_ref(), _ => unreachable!() }).collect();
                Type::Array { elem: Box::new(self.of(&column)), len: len.clone() }
            }
            Type::Result { .. } if all(&|t| matches!(t, Type::Result { .. })) => {
                let oks: Vec<&Type> = tys.iter().map(|t| match t { Type::Result { ok, .. } => ok.as_ref(), _ => unreachable!() }).collect();
                let errs: Vec<&Type> = tys.iter().map(|t| match t { Type::Result { err, .. } => err.as_ref(), _ => unreachable!() }).collect();
                Type::Result { ok: Box::new(self.of(&oks)), err: Box::new(self.of(&errs)) }
            }
            Type::RawPtr(_) if all(&|t| matches!(t, Type::RawPtr(_))) => {
                let column: Vec<&Type> = tys.iter().map(|t| match t { Type::RawPtr(p) => p.as_ref(), _ => unreachable!() }).collect();
                Type::RawPtr(Box::new(self.of(&column)))
            }
            Type::Fn { params, .. } if all(&|t| matches!(t, Type::Fn { params: p, .. } if p.len() == params.len() && p.iter().zip(params).all(|(a, b)| a.mode == b.mode))) => {
                let params = (0..params.len()).map(|i| {
                    let column: Vec<&Type> = tys.iter().map(|t| match t { Type::Fn { params, .. } => &params[i].ty, _ => unreachable!() }).collect();
                    FnParam { mode: params[i].mode, ty: self.of(&column) }
                }).collect();
                let rets: Vec<&Type> = tys.iter().map(|t| match t { Type::Fn { ret, .. } => ret.as_ref(), _ => unreachable!() }).collect();
                Type::Fn { params, ret: Box::new(self.of(&rets)) }
            }
            _ => self.param_for(tys),
        }
    }

    fn has_foreign(&self, t: &Type) -> bool {
        let mut found = false;
        visit_type(t, &mut |t| found |= matches!(t, Type::UnresolvedNamed(n) if !self.own.contains(n)));
        found
    }

    /// A caller's type parameter every copy has here becomes this
    /// function's, under the same name.
    fn adopt(&mut self, name: &str, copies: usize) -> Type {
        let ty = Type::UnresolvedNamed(name.to_string());
        if self.own.contains(name) || self.params.iter().any(|(n, _)| n == name) {
            return ty;
        }
        if self.frozen {
            self.fail(format!("its return type names `{name}`, which no parameter does"));
            return Type::Error;
        }
        self.params.push((name.to_string(), vec![ty.clone(); copies]));
        ty
    }

    fn param_for(&mut self, tys: &[&Type]) -> Type {
        if tys.iter().any(|t| contains_unsettled(t)) {
            self.fail("a copy has a type that never settled (compiler bug)".to_string());
            return Type::Error;
        }
        let bindings: Vec<Type> = tys.iter().map(|t| (*t).clone()).collect();
        let mut alike = self.params.iter().filter(|(_, b)| *b == bindings).map(|(n, _)| n.clone());
        let first = alike.next();
        if self.frozen {
            return match (first, alike.next()) {
                (Some(name), None) => Type::UnresolvedNamed(name),
                (Some(_), Some(_)) => {
                    self.fail("its return type differs like more than one parameter, so they share one".to_string());
                    Type::Error
                }
                (None, _) => {
                    self.fail("its return type or error union differs between copies in a way no parameter does".to_string());
                    Type::Error
                }
            };
        }
        if let (Some(name), false) = (first, self.split) {
            return Type::UnresolvedNamed(name);
        }
        let name = fresh_name(&self.taken);
        self.taken.insert(name.clone());
        self.params.push((name.clone(), bindings));
        Type::UnresolvedNamed(name)
    }

    fn fail(&mut self, why: String) {
        self.failed.get_or_insert(why);
    }
}

fn fresh_name(taken: &HashSet<String>) -> String {
    const LETTERS: [&str; 7] = ["T", "U", "V", "W", "X", "Y", "Z"];
    LETTERS.iter().map(|s| s.to_string())
        .chain((1..).map(|i| format!("T{i}")))
        .find(|n| !taken.contains(n))
        .expect("an unbounded sequence has a free name")
}

fn contains_unsettled(t: &Type) -> bool {
    let mut found = false;
    visit_type(t, &mut |t| found |= matches!(t, Type::Var(_) | Type::Error));
    found
}

fn names_in(t: &Type, out: &mut HashSet<String>) {
    visit_type(t, &mut |t| {
        if let Type::UnresolvedNamed(n) = t {
            out.insert(n.clone());
        }
    });
}

fn visit_type(t: &Type, f: &mut impl FnMut(&Type)) {
    f(t);
    match t {
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
            for GenericArg::Type(a) in args {
                visit_type(a, f);
            }
        }
        Type::Fn { params, ret } => {
            for p in params {
                visit_type(&p.ty, f);
            }
            visit_type(ret, f);
        }
        Type::Tuple(items) | Type::Union(items) => items.iter().for_each(|i| visit_type(i, f)),
        Type::Array { elem, .. } | Type::SimdVector { elem, .. } | Type::Heap(elem) => visit_type(elem, f),
        Type::Result { ok, err } => {
            visit_type(ok, f);
            visit_type(err, f);
        }
        Type::RawPtr(p) => visit_type(p, f),
        Type::Assoc { base, .. } => visit_type(base, f),
        Type::InterfaceObject { args, .. } => args.iter().for_each(|a| visit_type(a, f)),
        _ => {}
    }
}

/// What the body calls or reads on a value of one new type parameter: an
/// expression counts when, in every copy, its receiver has exactly the type
/// that copy binds the parameter to. Copies share their body's spans, so the
/// same expression is found in each by where it's written.
///
/// A value handed to a generic function counts too: the bound the callee
/// puts on the parameter it lands in is required here as well, so a helper
/// that passes its parameters on can be written once its callee is.
struct Needs {
    methods: BTreeSet<String>,
    fields: BTreeSet<String>,
    /// Interfaces a generic callee requires of it.
    interfaces: BTreeSet<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Use {
    Method(String),
    Field(String),
    /// A callee's type parameter bound, by the bound's name.
    Bound(String),
}

fn needs(copies: &[&FnDecl], bindings: &[Type], fns: &HashMap<NodeId, &FnDecl>, typed: &TypedProgram) -> Needs {
    let mut per_copy: Vec<HashMap<(Span, Use), Type>> = Vec::new();
    for f in copies {
        let mut seen = HashMap::new();
        rask_ast::visit::walk_body(&f.body, &mut |e: &Expr| match &e.kind {
            ExprKind::MethodCall { object, method, .. } => {
                if let Some(t) = typed.node_types.get(&object.id) {
                    seen.insert((e.span, Use::Method(method.clone())), t.clone());
                }
            }
            ExprKind::Field { object, field, .. } => {
                if let Some(t) = typed.node_types.get(&object.id) {
                    seen.insert((e.span, Use::Field(field.clone())), t.clone());
                }
            }
            ExprKind::Call { .. } => {
                for (bound, ty) in callee_bounds(e, fns, typed) {
                    seen.insert((e.span, Use::Bound(bound)), ty);
                }
            }
            _ => {}
        });
        per_copy.push(seen);
    }
    let mut out = Needs { methods: BTreeSet::new(), fields: BTreeSet::new(), interfaces: BTreeSet::new() };
    for (key, _) in per_copy[0].iter() {
        let on_param = per_copy.iter().zip(bindings).all(|(seen, b)| seen.get(key).is_some_and(|t| t == b));
        if on_param {
            match &key.1 {
                Use::Method(m) => out.methods.insert(m.clone()),
                Use::Field(f) => out.fields.insert(f.clone()),
                Use::Bound(i) => out.interfaces.insert(i.clone()),
            };
        }
    }
    out
}

/// Each interface bound a generic free function puts on the type a call
/// binds its type parameter to, with that type. `Copy` is left out: it's
/// offered on its own when every copy's type copies.
fn callee_bounds(call: &Expr, fns: &HashMap<NodeId, &FnDecl>, typed: &TypedProgram) -> Vec<(String, Type)> {
    let Some(rask_check::Callee::Free(sym)) = typed.call_targets.get(&call.id) else { return Vec::new() };
    let Some(rask_resolve::SymbolKind::Function { decl, .. }) = typed.symbols.get(*sym).map(|s| &s.kind) else { return Vec::new() };
    let Some(callee) = fns.get(decl) else { return Vec::new() };
    let Some(args) = typed.call_type_args.get(&call.id) else { return Vec::new() };
    let mut out = Vec::new();
    for tp in &callee.type_params {
        let Some(arg) = args.iter().find(|a| a.param == tp.name) else { continue };
        for b in &tp.bounds {
            let name = b.ty.source();
            if name != "Copy" {
                out.push((name, arg.ty.clone()));
            }
        }
    }
    out
}

/// The interfaces that could bound a parameter (type.gradual/IS2): each
/// requires every method, counting what it extends, and every binding
/// conforms. A binding that is a caller's type parameter is left to the
/// re-check, which sees that caller's bound. Least demanding first, with
/// how many methods each requires. An interface whose type parameter has no
/// default can't be written bare, so it isn't a candidate.
fn covering(needs: &Needs, bindings: &[Type], typed: &TypedProgram) -> Vec<(String, usize)> {
    let types = &typed.types;
    let mut out: Vec<(String, usize)> = Vec::new();
    for (id, name) in types.interfaces() {
        let Some(TypeDef::Interface { type_params, .. }) = types.get(id) else { continue };
        if type_params.iter().any(|p| p.default.is_none()) {
            continue;
        }
        let required = required_methods(id, typed, &mut Vec::new());
        if !needs.methods.is_subset(&required) {
            continue;
        }
        if !needs.interfaces.iter().all(|i| extends(id, i, typed, &mut Vec::new())) {
            continue;
        }
        let conforms = |b: &Type| matches!(b, Type::UnresolvedNamed(_)) || rask_check::implements_interface(types, b, name);
        if !bindings.iter().all(conforms) {
            continue;
        }
        if out.iter().any(|(n, _)| n == name) {
            continue;
        }
        out.push((name.to_string(), required.len()));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn required_methods(id: TypeId, typed: &TypedProgram, seen: &mut Vec<TypeId>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if seen.contains(&id) {
        return out;
    }
    seen.push(id);
    let Some(TypeDef::Interface { methods, super_interfaces, .. }) = typed.types.get(id) else { return out };
    out.extend(methods.iter().map(|m| m.name.clone()));
    for parent in super_interfaces {
        if let Some(pid) = typed.types.parent_interface(id, parent) {
            out.extend(required_methods(pid, typed, seen));
        }
    }
    out
}

/// Whether interface `id` is `name` or extends it, however far up.
fn extends(id: TypeId, name: &str, typed: &TypedProgram, seen: &mut Vec<TypeId>) -> bool {
    if seen.contains(&id) {
        return false;
    }
    seen.push(id);
    if typed.types.type_name(id) == name {
        return true;
    }
    let Some(TypeDef::Interface { super_interfaces, .. }) = typed.types.get(id) else { return false };
    super_interfaces.iter().any(|parent| {
        typed.types.parent_interface(id, parent).is_some_and(|pid| extends(pid, name, typed, seen))
    })
}

fn list(bindings: &[Type], typed: &TypedProgram) -> String {
    let mut shown: Vec<String> = bindings.iter().map(|b| format!("`{}`", show(b, typed))).collect();
    shown.sort();
    shown.dedup();
    shown.join(" or ")
}
