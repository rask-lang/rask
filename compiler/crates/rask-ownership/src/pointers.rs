// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Where raw pointers point (mem.unsafe/PT1–PT4).
//!
//! `unsafe` gives up one guarantee: that a dereference lands on live memory of
//! the right type. It doesn't give up the compiler knowing where a pointer came
//! from. A pointer is made by a call, and a call that answers a pointer answers
//! one into the arguments it borrows: `xs.as_ptr()` points into `xs`. So each
//! binding that holds a pointer carries the names of the values in this body
//! whose storage it points into, the same way a binding carries a closure's
//! frame limit. From that, the mistakes the compiler can see are errors:
//!
//! - PT2: the pointer leaves for somewhere that outlives what it points into
//!   (a return, a caller's field, a task).
//! - PT3: what it points into changes size, moves, is replaced or goes out of
//!   scope, and the pointer is used afterwards.
//! - PT4: a write through it lands on a place a `with` or `for mutate` holds.
//!
//! A pointer from `alloc`, a C function or an integer points into nothing here
//! and carries nothing. What's behind it is the `unsafe` block's to vouch for.


use rask_ast::expr::{Expr, ExprKind};

use crate::OwnershipChecker;

impl<'a> OwnershipChecker<'a> {









    /// A name lent out of a collection: a pointer into it is a pointer into
    /// the collection, which outlives the loop or `with` that lent it.
    pub(crate) fn record_pointer_lender(&mut self, name: &str, collection: &Expr) {
        let place = match &collection.kind {
            ExprKind::MethodCall { object, .. } => object.as_ref(),
            _ => collection,
        };
        let root = match &place.kind {
            ExprKind::Ident(n) => Some(n.as_str()),
            _ => Self::projection_root(place),
        };
        match root {
            Some(r) if r != name => {
                self.ptr_lenders.insert(name.to_string(), r.to_string());
            }
            _ => {
                self.ptr_lenders.remove(name);
            }
        }
    }








}

// ─── Where a function's returned pointer can point ─────────────────────────

impl<'a> OwnershipChecker<'a> {



}
