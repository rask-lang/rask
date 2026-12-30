// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Every body a program's declarations hold, with the type parameters in
//! scope in it: the checks that run once types are settled walk these.

use rask_ast::decl::{Decl, DeclKind, FnDecl, TypeParam};
use rask_ast::stmt::Stmt;

use crate::TypedProgram;

pub(crate) struct Body<'d> {
    pub stmts: &'d [Stmt],
    /// The function the body is, or `None` for a test or benchmark.
    pub func: Option<&'d FnDecl>,
    /// The names that are type parameters here: the owner's header, its
    /// `where` clause, and the function's declared and implied ones.
    pub params: Vec<String>,
    /// The type parameters bounded by `Copy`.
    pub copy_params: Vec<String>,
}

impl Body<'_> {
    pub fn is_param(&self, name: &str) -> bool {
        self.params.iter().any(|p| p == name)
    }

    pub fn is_copy_param(&self, name: &str) -> bool {
        self.copy_params.iter().any(|p| p == name)
    }
}

pub(crate) fn bodies<'d>(decls: &'d [Decl], typed: &TypedProgram) -> Vec<Body<'d>> {
    let method = |f: &'d FnDecl, mut params: Vec<String>, owner: &[TypeParam]| {
        params.extend(rask_ast::type_params::signature_type_param_names(f));
        let copy_params = owner
            .iter()
            .chain(&f.type_params)
            .filter(|p| p.bounds.iter().any(|b| b.ty.name().is_some_and(|n| crate::bound_implies_copy(&n))))
            .map(|p| p.name.clone())
            .collect();
        Body { stmts: &f.body, func: Some(f), params, copy_params }
    };
    let names = |ps: &[TypeParam]| ps.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    let mut out = Vec::new();
    for decl in decls {
        match &decl.kind {
            DeclKind::Fn(f) => out.push(method(f, Vec::new(), &[])),
            DeclKind::Struct(s) => out.extend(s.methods.iter().map(|m| method(m, names(&s.type_params), &s.type_params))),
            DeclKind::Enum(e) => out.extend(e.methods.iter().map(|m| method(m, names(&e.type_params), &e.type_params))),
            DeclKind::Impl(i) => {
                let mut owner = crate::header_type_params(i, &typed.types);
                owner.extend(names(&i.where_bounds));
                let bounds = crate::block_type_param_bounds(i, &typed.types);
                out.extend(i.methods.iter().map(|m| method(m, owner.clone(), &bounds)));
            }
            // A default method: the interface's parameters and `Self`.
            DeclKind::Interface(t) => {
                let mut owner = names(&t.type_params);
                owner.push("Self".to_string());
                out.extend(t.methods.iter().map(|m| method(m, owner.clone(), &t.type_params)));
            }
            DeclKind::Test(t) => out.push(Body { stmts: &t.body, func: None, params: Vec::new(), copy_params: Vec::new() }),
            DeclKind::Benchmark(b) => {
                out.push(Body { stmts: &b.body, func: None, params: Vec::new(), copy_params: Vec::new() })
            }
            _ => {}
        }
    }
    out
}
