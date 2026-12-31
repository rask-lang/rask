// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! mem.unsafe/PT9: `*p = v`, `p.f = v` and `p[i] = v` are plain stores. They
//! overwrite what is there without dropping it, so they are only for a type
//! that holds nothing to release. A `Vec` stored that way leaked the one it
//! wrote over, and a `@resource` lost its old value unconsumed. `init` and
//! `replace` say which of the two the store means.
//!
//! `p.read()` is the same mistake from the other side: it copies the bytes
//! and leaves the value there, so a pointee that moves ends up with two
//! owners. A `*Vec` read and pushed freed the buffer twice.

use rask_ast::expr::{Expr, ExprKind, UnaryOp};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{self, Visit};
use rask_ast::decl::Decl;

use crate::{Type, TypeError, TypedProgram};

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        let mut walk = Stores {
            typed,
            is_param: &|n: &str| body.is_param(n),
            is_copy_param: &|n: &str| body.is_copy_param(n),
            found: &mut found,
        };
        visit::visit_body(body.stmts, &mut walk);
    }
    found
}

struct Stores<'b> {
    typed: &'b TypedProgram,
    is_param: rask_layout::IsParam<'b>,
    is_copy_param: &'b dyn Fn(&str) -> bool,
    found: &'b mut Vec<TypeError>,
}

impl Stores<'_> {
    /// Is `target` a place reached through a raw pointer: `*p`, or a field or
    /// element of one, or of `p` itself (`p.f`, `p[i]`)? An element of a
    /// container on the way (`p.names[0]`, `p.m["k"]`) isn't: that store goes
    /// through the container's own set, which drops the old element.
    fn through_pointer(&self, target: &Expr) -> bool {
        let ty = |e: &Expr| self.typed.node_types.get(&e.id);
        let is_ptr = |e: &Expr| matches!(ty(e), Some(Type::RawPtr(_)));
        let mut place = target;
        loop {
            match &place.kind {
                ExprKind::Unary { op: UnaryOp::Deref, operand } => return is_ptr(operand),
                ExprKind::Field { object, .. } => {
                    if is_ptr(object) {
                        return true;
                    }
                    place = object;
                }
                ExprKind::Index { object, .. } => {
                    if is_ptr(object) {
                        return true;
                    }
                    if !matches!(ty(object), Some(Type::Array { .. })) {
                        return false;
                    }
                    place = object;
                }
                // `(unsafe *p) = v`: the block is the one expression, and
                // names the place that expression does.
                ExprKind::Unsafe { body } => match body.as_slice() {
                    [Stmt { kind: StmtKind::Expr(e), .. }] => place = e,
                    _ => return false,
                },
                _ => return false,
            }
        }
    }
}

impl<'a> Visit<'a> for Stores<'_> {
    fn expr(&mut self, expr: &'a Expr) -> bool {
        let ExprKind::MethodCall { object, method, args, .. } = &expr.kind else { return true };
        if method != "read" || !args.is_empty() {
            return true;
        }
        let Some(Type::RawPtr(inner)) = self.typed.node_types.get(&object.id) else { return true };
        // An opaque C struct has no copy to make at all: E1041 says so.
        if self.typed.types.opaque_by_value(inner).is_some() {
            return true;
        }
        // A type parameter without a `Copy` bound moves: the body is written
        // for every `T`, and one of them is a `Vec`.
        let verdict = self.typed.types.copy_verdict_params_move(inner, self.is_param, self.is_copy_param);
        if verdict == crate::CopyVerdict::Move {
            self.found.push(TypeError::PointeeReadMoves {
                ty: self.typed.types.display_type(inner),
                span: expr.span,
            });
        }
        true
    }

    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        let StmtKind::Assign { target, value, .. } = &stmt.kind else { return true };
        if !self.through_pointer(target) {
            return true;
        }
        let types = &self.typed.node_types;
        let Some(ty) = types.get(&target.id).or_else(|| types.get(&value.id)) else { return true };
        if self.typed.types.holds_nothing(ty, self.is_param) == Some(false) {
            self.found.push(TypeError::OwningStoreThroughPointer {
                ty: self.typed.types.display_type(ty),
                span: stmt.span,
            });
        }
        true
    }
}
