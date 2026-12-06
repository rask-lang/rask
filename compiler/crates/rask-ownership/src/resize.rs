// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Which parameters a function can resize (comp.advanced/EF1, EF3).
//!
//! A `with v[i]` block and a `for mutate x in v` loop both hold a place inside
//! `v`'s buffer, so nothing may change `v`'s size or replace it until they end
//! (mem.borrowing/W2, ctrl.loops/LP14). A call can do either through a
//! `mutate` parameter, so a call site needs to know, per argument, whether the
//! callee can. That is inferred, never written: EF3 says a program's effects
//! come from its bodies.
//!
//! Per parameter, not per function. The function-level effect (`rask-effects`)
//! also counts a scratch `Vec` the function builds for itself, and a helper
//! that pushes onto one of those while only writing elements of its parameter
//! must stay callable inside a `with` over that parameter.




use crate::OwnershipChecker;

impl<'a> OwnershipChecker<'a> {





}
