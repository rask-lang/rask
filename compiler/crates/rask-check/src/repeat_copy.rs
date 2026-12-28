// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! mem.value/VS11: `[x; n]` gives every slot a copy of the one `x`, so `x`
//! has to be plain data (VS5d). A `Vec` repeated three times was one buffer
//! with three owners, freed three times (#2050).
//!
//! A generic body is judged once, for every type it could be called with: a
//! type parameter without a `Copy` bound moves (type.generics/G1a).

use rask_ast::decl::Decl;
use rask_ast::expr::ExprKind;

use crate::{CopyVerdict, Type, TypeError, TypedProgram};

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for body in crate::bodies::bodies(decls, typed) {
        let is_param = |n: &str| body.is_param(n);
        let is_copy_param = |n: &str| body.is_copy_param(n);
        for stmt in body.stmts {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                let ExprKind::ArrayRepeat { value, .. } = &e.kind else { return };
                // What each slot holds: the array's element, which the value
                // was coerced to. `[one; 2]` into `[*func(); 2]` copies a
                // code address, not the `func()` closure `one` is on its own.
                let ty = match typed.node_types.get(&e.id) {
                    Some(Type::Array { elem, .. }) => &**elem,
                    _ => match typed.node_types.get(&value.id) {
                        Some(ty) => ty,
                        None => return,
                    },
                };
                let plain = |t: &Type| typed.types.plain_verdict_params_move(t, &is_param, &is_copy_param);
                if plain(ty) != CopyVerdict::Move {
                    return;
                }
                // Blame the part that isn't plain data: a tuple of plain
                // parts is plain, so "a tuple always moves" isn't the reason.
                let mut culprit = ty;
                loop {
                    let next = match culprit {
                        Type::Tuple(parts) => parts.iter().find(|p| plain(p) == CopyVerdict::Move),
                        Type::Array { elem, .. } => Some(&**elem),
                        t if t.is_option() => t.as_option(),
                        _ => None,
                    };
                    match next {
                        Some(t) => culprit = t,
                        None => break,
                    }
                }
                found.push(TypeError::RepeatNotCopy {
                    ty: typed.types.display_type(culprit),
                    cause: typed.types.move_cause(culprit, &is_param, &is_copy_param),
                    span: value.span,
                });
            });
        }
    }
    found
}
