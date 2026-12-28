// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! struct.c-interop/CB6: a closure handed to C as a function pointer
//! captures nothing. C calls the code with only its own arguments, so there's
//! nowhere for a capture to come from.
//!
//! A capture is a name in the body that resolves to a variable or parameter
//! declared outside the closure.
//!
//! CB1: what fills a `*func` slot is a function's name or a closure literal.
//! Anything else picks a function value when it runs, and a function value
//! is a closure, which C can't call.

use rask_ast::decl::Decl;
use rask_ast::expr::ExprKind;
use rask_resolve::SymbolKind;

use crate::{TypeError, TypedProgram};

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        for stmt in body.stmts {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                if !typed.c_fn_pointers.contains(&e.id) {
                    return;
                }
                let body = match &e.kind {
                    ExprKind::Closure { body, .. } => body,
                    // Which function a name is, `check_c_fn_pointers` decides.
                    ExprKind::Ident(_) => return,
                    _ => {
                        found.push(TypeError::NotCCallable { name: None, span: e.span });
                        return;
                    }
                };
                let mut captured = None;
                rask_ast::visit::walk_expr(body, &mut |x| {
                    let ExprKind::Ident(_) = &x.kind else { return };
                    let Some(sym) = typed.resolutions.get(&x.id).and_then(|s| typed.symbols.get(*s)) else {
                        return;
                    };
                    let local = matches!(sym.kind, SymbolKind::Variable { .. } | SymbolKind::Parameter { .. });
                    let inside = e.span.start <= sym.span.start && sym.span.end <= e.span.end;
                    if local && !inside && captured.is_none() {
                        captured = Some(sym.name.clone());
                    }
                });
                if let Some(captured) = captured {
                    found.push(TypeError::CCallbackCaptures { captured, span: e.span });
                }
            });
        }
    }
    found
}
