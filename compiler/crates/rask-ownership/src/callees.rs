// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The function a callee expression names.

use rask_ast::expr::{Expr, ExprKind};

use crate::replaces::Key;
use crate::OwnershipChecker;

impl<'a> OwnershipChecker<'a> {
    /// The function a callee expression names: a declared function, or a
    /// local bound to one (`let b = both`).
    pub(crate) fn callee_key(&self, func: &Expr) -> Option<Key> {
        if let Some(k) = self.fn_key(func) {
            return Some(k);
        }
        match &func.kind {
            ExprKind::Ident(name) if self.bound_once(name) => self.named_fn_values.get(name).cloned(),
            _ => None,
        }
    }

    /// Whether `name` is bound once in the body being checked, so the one
    /// binding is what every use of it holds.
    fn bound_once(&self, name: &str) -> bool {
        self.fn_name_bindings.get(name).is_none_or(|n| *n <= 1)
    }
}
