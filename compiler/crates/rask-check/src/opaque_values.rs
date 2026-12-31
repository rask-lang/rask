// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! struct.c-interop/CI2: an opaque C struct (`extern "C" struct Name`) only
//! behind a pointer. Signatures and fields are checked where they're
//! declared; this pass finds a value of one made inside a body: `p.read()`
//! or `*p` through a `*Name`, a local, a container of them. Rask knows no
//! size for one, so it was laid out as nothing and the copy wrote past it.

use rask_ast::expr::{Expr, ExprKind, UnaryOp};
use rask_ast::visit::{self, Visit};
use rask_ast::decl::Decl;

use crate::{TypeError, TypedProgram};

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        // A function the compiler wrote (a derived `eq` or `clone`) has no
        // source span. It only touches the fields it was written for, which
        // are reported where they're declared.
        if body.func.is_some_and(|f| f.span.start == f.span.end) {
            continue;
        }
        let mut walk = Values { typed, found: None };
        visit::visit_body(body.stmts, &mut walk);
        // One per body: every use of the value would repeat it.
        found.extend(walk.found);
    }
    found
}

struct Values<'b> {
    typed: &'b TypedProgram,
    found: Option<TypeError>,
}

impl<'a> Visit<'a> for Values<'_> {
    fn expr(&mut self, expr: &'a Expr) -> bool {
        if self.found.is_some() {
            return false;
        }
        // `&*p` names the place `p` points at, and makes no value.
        if let ExprKind::Unary { op: UnaryOp::Ref, operand } = &expr.kind {
            if matches!(operand.kind, ExprKind::Unary { op: UnaryOp::Deref, .. }) {
                return false;
            }
        }
        // A name refers to a value made elsewhere: a parameter, reported at
        // the signature, or a local, reported where it was made.
        if matches!(expr.kind, ExprKind::Ident(_)) {
            return true;
        }
        let Some(ty) = self.typed.node_types.get(&expr.id) else { return true };
        if let Some(name) = self.typed.types.opaque_by_value(ty) {
            self.found = Some(TypeError::OpaqueByValue { name, span: expr.span });
            return false;
        }
        true
    }
}
