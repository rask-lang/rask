// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! struct.c-interop/CB6: a closure handed to C as a function pointer
//! captures nothing. C calls the code with only its own arguments, so there's
//! nowhere for a capture to come from.
//!
//! A capture is a name in the body that resolves to a variable or parameter
//! declared outside the closure.

use rask_ast::decl::Decl;
use rask_ast::expr::ExprKind;
use rask_resolve::SymbolKind;

use crate::{TypeError, TypedProgram};

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        for stmt in body.stmts {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                let ExprKind::Closure { body, .. } = &e.kind else { return };
                if !typed.c_fn_pointers.contains(&e.id) {
                    return;
                }
                let mut captured = None;
                rask_ast::visit::walk_expr(body, &mut |x| {
                    let ExprKind::Ident(_) = &x.kind else { return };
                    let Some(sym) = typed.resolutions.get(&x.id).and_then(|s| typed.symbols.get(*s)) else {
                        return;
                    };
                    // A module const counts too: MIR lowering gives a closure
                    // its own copy of a const it reads, which is a capture.
                    // Workaround until a closure body can load a const itself
                    // (#2177).
                    let local = matches!(
                        sym.kind,
                        SymbolKind::Variable { .. } | SymbolKind::Constant | SymbolKind::Parameter { .. }
                    );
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
