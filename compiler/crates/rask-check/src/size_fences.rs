// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! mem.value/SM1–SM3: a `@small` struct promises to stay within the 16-byte
//! copy threshold.
//!
//! The annotation buys one thing: the error lands at the declaration rather
//! than at every use site. Adding a field that pushes a struct past 16 bytes
//! flips every assignment from copy to move, and those errors would surface
//! wherever the type is passed, with only a move note pointing back at a field
//! nobody was looking at. `@small` never raises the threshold and never makes a
//! type Copy that otherwise wouldn't be, so the check is a size comparison and
//! nothing more.
//!
//! A generic `@small` struct is a promise about every instantiation:
//! `@small struct Pair<T>` is 16 bytes at `Pair<i64>` and 32 at
//! `Pair<string>`. So every instantiation the program mentions is sized with
//! its type arguments in, and the error lands on the declaration, where the
//! promise was made and where either fix goes.
//!
//! Run once types are settled, since the instantiations come from the types
//! the checker gave each expression.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::ExprKind;
use rask_ast::stmt::Stmt;
use rask_ast::Span;
use rask_layout::no_params;
use rask_types::{GenericArg, Type, TypeDef, TypeId};

use crate::{TypeError, TypedProgram};

/// The limit `@small` promises to stay within.
const LIMIT: u32 = 16;

/// Every `@small` struct in `decls` that is, or is used at, more than 16 bytes.
pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = concrete(decls, typed);
    found.extend(instances(decls, typed));
    found
}

fn is_small(s: &rask_ast::decl::StructDecl) -> bool {
    s.attrs.iter().any(|a| a.is("small"))
}

/// SM1/SM2: a non-generic `@small` struct over the limit.
fn concrete(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for decl in decls {
        let DeclKind::Struct(s) = &decl.kind else { continue };
        if !s.type_params.is_empty() || !is_small(s) {
            continue;
        }
        let Some(id) = typed.types.get_type_id(&s.name) else { continue };
        let ty = Type::Named(id);
        // A declaration, outside any function: no parameters in scope.
        let size = typed.types.copy_size(&ty, &no_params);
        if size <= LIMIT as usize {
            continue;
        }
        // In memory order, the first field whose end crosses the limit is
        // the one a reader would delete or shrink.
        let field = typed.types.first_field_past(&ty, LIMIT, &no_params).map(|f| (f.name, f.size as usize));
        found.push(TypeError::SmallTypeTooBig { type_name: s.name.clone(), size, field, span: decl.span });
    }
    found
}

/// SM3: an instantiation of a generic `@small` struct over the limit, once
/// per instantiation.
fn instances(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let fenced: HashMap<&str, Span> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Struct(s) if !s.type_params.is_empty() && is_small(s) => Some((s.name.as_str(), d.span)),
            _ => None,
        })
        .collect();
    if fenced.is_empty() {
        return Vec::new();
    }

    // Every generic type the program mentions, nested ones too:
    // `Vec<Pair<string>>` instantiates `Pair<string>` as much as a bare
    // binding does. One that still names a type parameter of the body it's
    // in (`Duo<Big>` inside `func first<Big>`) is no instantiation yet (#1815).
    let mut seen: Vec<(TypeId, Vec<GenericArg>)> = Vec::new();
    for (bodies, params) in bodies_with_params(decls, typed) {
        // A called function's own type (`func(Duo<Big>) -> Big` for a
        // generic `first<Big>`) names the callee's parameters; the call's
        // arguments and result say what it was called with.
        let mut callees = HashSet::new();
        for stmt in bodies.iter().copied().flatten() {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                if let ExprKind::Call { func, .. } = &e.kind {
                    callees.insert(func.id);
                }
            });
        }
        let mut found = Vec::new();
        for stmt in bodies.into_iter().flatten() {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                if !callees.contains(&e.id) {
                    if let Some(ty) = typed.node_types.get(&e.id) {
                        generic_instances(ty, &mut found);
                    }
                }
            });
        }
        seen.extend(found.into_iter().filter(|(_, args)| {
            !args.iter().any(|a| matches!(a, GenericArg::Type(t) if mentions_param(t, &params)))
        }));
    }
    for decl in decls {
        if let DeclKind::Const(c) = &decl.kind {
            rask_ast::visit::walk_expr(&c.init, &mut |e| {
                if let Some(ty) = typed.node_types.get(&e.id) {
                    generic_instances(ty, &mut seen);
                }
            });
        }
    }

    let mut reported: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (base, args) in seen {
        let Some(TypeDef::Struct { name, type_params, .. }) = typed.types.get(base) else { continue };
        let Some(&span) = fenced.get(name.as_str()) else { continue };
        if type_params.len() != args.len() {
            continue;
        }
        let full = Type::Generic { base, args };
        let rendered = typed.types.resolve_type_names(&full).to_string();
        if !reported.insert(rendered.clone()) {
            continue;
        }
        let size = typed.types.copy_size(&full, &no_params);
        if size <= LIMIT as usize {
            continue;
        }
        let field = typed.types.first_field_past(&full, LIMIT, &no_params).map(|f| {
            let ty = typed.types.resolve_type_names(&f.ty).to_string();
            (f.name, f.size as usize, ty)
        });
        out.push(TypeError::SmallInstanceTooBig {
            type_name: rendered,
            base_name: name.to_string(),
            size,
            field,
            span,
        });
    }
    out
}

/// Each body the declarations hold, with the type parameters in scope in it.
fn bodies_with_params<'d>(decls: &'d [Decl], typed: &TypedProgram) -> Vec<(Vec<&'d [Stmt]>, Vec<String>)> {
    let method = |f: &'d FnDecl, owner: Vec<String>| {
        let mut params = owner;
        params.extend(rask_ast::type_params::signature_type_param_names(f));
        (vec![f.body.as_slice()], params)
    };
    let mut out = Vec::new();
    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => out.push(method(f, Vec::new())),
            DeclKind::Struct(s) => {
                let owner: Vec<String> = s.type_params.iter().map(|p| p.name.clone()).collect();
                out.extend(s.methods.iter().map(|m| method(m, owner.clone())));
            }
            DeclKind::Enum(e) => {
                let owner: Vec<String> = e.type_params.iter().map(|p| p.name.clone()).collect();
                out.extend(e.methods.iter().map(|m| method(m, owner.clone())));
            }
            DeclKind::Impl(i) => {
                let mut owner = crate::header_type_params(i, &typed.types);
                owner.extend(i.where_bounds.iter().map(|p| p.name.clone()));
                out.extend(i.methods.iter().map(|m| method(m, owner.clone())));
            }
            // A default method: the interface's parameters and `Self`.
            DeclKind::Interface(t) => {
                let mut owner: Vec<String> = t.type_params.iter().map(|p| p.name.clone()).collect();
                owner.push("Self".to_string());
                out.extend(t.methods.iter().map(|m| method(m, owner.clone())));
            }
            DeclKind::Test(t) => out.push((vec![t.body.as_slice()], Vec::new())),
            DeclKind::Benchmark(b) => out.push((vec![b.body.as_slice()], Vec::new())),
            _ => {}
        }
    }
    out
}

/// Whether `ty` names one of `params`, which reach here unresolved.
fn mentions_param(ty: &Type, params: &[String]) -> bool {
    let go = |t: &Type| mentions_param(t, params);
    let args = |args: &[GenericArg]| args.iter().any(|a| matches!(a, GenericArg::Type(t) if go(t)));
    match ty {
        Type::UnresolvedNamed(name) => params.iter().any(|p| p == name),
        Type::Generic { args: a, .. } | Type::UnresolvedGeneric { args: a, .. } => args(a),
        Type::Result { ok, err } => go(ok) || go(err),
        Type::Array { elem, .. } | Type::RawPtr(elem) | Type::SimdVector { elem, .. } => go(elem),
        Type::Tuple(elems) | Type::Union(elems) => elems.iter().any(go),
        Type::Fn { params: ps, ret } => ps.iter().any(|p| go(&p.ty)) || go(ret),
        _ => false,
    }
}

/// Every generic instantiation `ty` mentions, nested ones included.
fn generic_instances(ty: &Type, out: &mut Vec<(TypeId, Vec<GenericArg>)>) {
    let args_of = |args: &[GenericArg], out: &mut Vec<(TypeId, Vec<GenericArg>)>| {
        for GenericArg::Type(t) in args {
            generic_instances(t, out);
        }
    };
    match ty {
        Type::Generic { base, args } => {
            out.push((*base, args.clone()));
            args_of(args, out);
        }
        Type::UnresolvedGeneric { args, .. } => args_of(args, out),
        Type::Result { ok, err } => {
            generic_instances(ok, out);
            generic_instances(err, out);
        }
        Type::Array { elem, .. } | Type::RawPtr(elem) => generic_instances(elem, out),
        Type::Tuple(elems) | Type::Union(elems) => elems.iter().for_each(|e| generic_instances(e, out)),
        Type::Fn { params, ret } => {
            params.iter().for_each(|p| generic_instances(&p.ty, out));
            generic_instances(ret, out);
        }
        _ => {}
    }
}
