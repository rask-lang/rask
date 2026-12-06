// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! mem.value/VS11: `[x; n]` gives every slot a copy of the one `x`, so `x`
//! has to be Copy. A `Vec` repeated three times was one buffer with three
//! owners, freed three times (#2050).
//!
//! A generic body is judged once, for every type it could be called with: a
//! type parameter without a `Copy` bound moves (type.generics/G1a).

use rask_ast::decl::Decl;
use rask_ast::expr::ExprKind;

use crate::{CopyVerdict, TypeError, TypedProgram};

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        let is_param = |n: &str| body.is_param(n);
        let is_copy_param = |n: &str| body.is_copy_param(n);
        for stmt in body.stmts {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                let ExprKind::ArrayRepeat { value, .. } = &e.kind else { return };
                let Some(ty) = typed.node_types.get(&value.id) else { return };
                if typed.types.copy_verdict_params_move(ty, &is_param, &is_copy_param) != CopyVerdict::Move {
                    return;
                }
                found.push(TypeError::RepeatNotCopy {
                    ty: typed.types.resolve_type_names(ty).to_string(),
                    cause: typed.types.move_cause(ty, &is_param, &is_copy_param),
                    span: value.span,
                });
            });
        }
    }
    found
}
