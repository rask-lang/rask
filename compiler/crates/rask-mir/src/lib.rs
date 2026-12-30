// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR (Mid-level Intermediate Representation) — hybrid SSA control-flow graph.
//!
//! MIR is the bridge between high-level AST and backend code generation.
//! It uses basic blocks with statements and terminators. Lowering produces
//! non-SSA form; `transform::ssa::construct` converts to pruned SSA before
//! optimization; `transform::ssa::destruct` lowers back before codegen.

/// The panic message `todo()` lowers to; a message given to it follows
/// after `": "`. Comptime reads it back to say which function is unwritten.
pub const TODO_PANIC: &str = "not yet implemented";
/// The panic message `unreachable()` lowers to.
pub const UNREACHABLE_PANIC: &str = "entered unreachable code";
/// An optional's tag when it holds nothing (`none`); `0` is `Some`.
pub const OPTION_NONE_TAG: u64 = 1;

pub mod analysis;
pub mod assign_shapes;
pub mod c_call;
pub mod call_abi;
pub mod check;
mod diagnostic;
pub mod runtime_ops;
mod builder;
pub mod dispatch_trace;
pub mod elem_strs;
pub mod vtable_layout;
pub mod fallback;
mod closure_reach;
mod closure_targets;
mod closures;
mod display;
mod function;
mod operand;
mod program;
mod stmt;
pub mod transform;

/// The largest frame a function pushes before it checks the stack limit.
/// A bigger one is checked by a trampoline first (codegen's
/// `define_frame_trampoline`), and the inliner keeps a callee that big out of
/// its callers so the check stays at the callee's own entry. What a frame
/// pushes unchecked comes out of the room the limit keeps for the C runtime,
/// so this stays a small part of it.
pub const FRAME_CHECKED_IN_PLACE: u32 = 16 * 1024;
mod types;

pub mod layout_check;
pub mod bitfields;
pub mod link_holders;
pub mod lower;
mod const_free;
mod const_init;
mod callee_keeps;
pub mod frees;
pub mod own_names;
pub mod parse_runtime;

pub use builder::BlockBuilder;

/// What an `expect_text` call passes the runtime as its site, so the test
/// runner can map a reported text back to the call it rewrites: the call's
/// file id and start offset.
pub fn expect_text_site(call: rask_ast::Span) -> i64 {
    ((call.file_id as i64) << 32) | call.start as i64
}
pub use closures::optimize_all_closures;
pub use const_free::{add_const_free, CONST_FREE_FN};
pub use const_init::build_const_init_all;

/// The runtime call lowering makes to ask whether a resource was consumed on
/// the path just taken. The drop pass finds the flag by this symbol.
pub const RESOURCE_IS_CONSUMED: &str = "rask_resource_is_consumed";
pub use transform::clone_elision::elide_clones;
pub use transform::string_append::optimize_string_concat;
pub use transform::pass::{MirPass, PassManager, PipelineResult};
pub use function::{BlockId, SeqBody, BorrowedCapture, BorrowingTask, CarryingTask, ChainBinding, FieldDebt, OwedPayload, ElementLoss, LossHolder, FreedBy, HandleCopy, CopiedKind, InstanceOf, LentReplacement, PlainTake, DeclaredParam, DropPosition, DroppedPart, MixedJoin, FieldMove, HandDrop, InlinedParam, Hold, HoldForm, LentEntry, LinearWrite, Through, LoopItem, MirBlock, Part, View, ViewKind, WithValue, MirFunction, MirLocal, Locals, Position, Scope, StmtWindow, BoxRefused, RefusedBox, TaskBoundVar, Owed, WindowKind};

pub use transform::inline::{InlineRegion, InlineSites};
pub use operand::{BinOp, Callee, FieldAccess, FuncId, FunctionRef, LocalId, MirConst, MirOperand, MirRValue, NodesGone, UnaryOp};
pub use rask_ast::expr::ConvertKind;
pub use stmt::{lay_out_captures, BoxRelease, CaptureAccess, ClosureCapture, FieldSlot, LaneOp, LaneRight, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind, Span, UnwindRelease};
pub use lower::{ComptimeGlobalMeta, Folded, FoldedForm, FoldedNode, FoldedStmt, folded_symbol};
pub use program::MirProgram;
pub use types::{link_slots, required_links, required_links_by, holds_rack, rack_holding_structs, CopyLayouts, spawn_payload_is_boxed, ContainerKind, FieldTypes, LinkSlot, MirType, StructLayoutId, EnumLayoutId};

/// What `malloc` and a Cranelift stack slot guarantee without help. A type
/// aligned past this (`@align(64)`) needs an aligned allocation on the heap
/// and a realigned slot on the stack.
pub const MALLOC_ALIGN: u32 = 16;

/// The runtime entries a task block's closure is handed to (`lower_spawn`):
/// a green task, an OS thread, a pool job. Each keeps the closure and frees it
/// when the task ends.
pub const TASK_ENTRIES: &[&str] =
    &["rask_green_closure_spawn", "rask_thread_spawn", "rask_threadpool_spawn"];

/// A test's function id for `name`: the same name gives the same id, so a
/// hand-built call and the function it calls agree.
#[cfg(test)]
pub(crate) fn fid(name: &str) -> FuncId {
    // FNV-1a: stable across runs, and distinct for the handful of names a
    // test uses.
    FuncId(name.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193)))
}
