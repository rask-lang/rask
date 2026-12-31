// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The type checker: inference and checking on the AST. What it produces is
//! the data in `rask-types`.

mod checker;
mod interfaces;
mod copy_rule;
pub mod reflect;
mod diagnostic;
mod unused_results;
mod copies_decls;
mod bodies;
pub mod lent_items;
pub mod closures;
pub mod ensure_cancels;
pub mod quiet_loops;
pub mod field_reuses;
mod writes;
pub mod moving_reads;
mod repeat_copy;
mod pointer_stores;
mod opaque_values;
mod c_callbacks;
mod const_branches;
pub use const_branches::CallConditions;

// The data this crate produces and reads, by the names the checker's modules
// have always used for it.
use rask_types::{GenericArg, Type, TypeId};
pub use copy_rule::{CopyVerdict, MoveCause};
pub use checker::{typecheck, CContext, ConformanceCall, LiteralConversion, LiteralValue, TypeChecker, TypedProgram, WrittenType, WrapperFns, WrapperMethod, TypeTable, CustomDecode, CustomEncode, WireHook, ArgProblem, TypeError, TypeArgSite, KeyFix, InvalidCastClass, IndexErrorKind, InterfaceBoundContext, KeptBy, InferenceContext, TypeConstraint, Callee, ErasedError, BoxedAs, receiver_name, BoundFrom, OperatorTarget, operator_interface, primitive_spelling, TaskBound, CallModes, header_type_params, block_type_param_bounds, bind_header_patterns, header_pattern_names, UnsafeCategory, resolve_type_expr};
/// What `TypeTable::copy_size` and its kin take for "no type parameters in scope".
pub use rask_layout::no_params;
pub use interfaces::{
    InterfaceBound, InterfaceChecker, InterfaceError,
    verify_instantiation, implements_interface, bound_implies_copy, substitute_type,
    interface_requires, object_compatible_methods, interface_vtable_methods, interface_take_self_methods,
};
