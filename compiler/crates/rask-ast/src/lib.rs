// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Abstract Syntax Tree types for the Rask language.
//!
//! This crate defines the AST nodes shared between the lexer, parser,
//! type checker, and interpreter.

pub mod span;
pub mod source_map;
pub mod call;
pub mod token;
pub mod tasks;
pub mod expr;
pub mod stmt;
pub mod decl;
pub mod attr;
pub mod binary;
pub mod coercion;
pub mod interfaces;
pub mod operators;
pub mod fmt_spec;
pub mod primitives;
pub mod target;
pub mod ty;
pub mod rewrite;
pub mod qualify;
pub mod visit;
pub mod comptime_if;
pub mod allow_names;
pub mod type_params;
pub mod package;
pub mod profile;

pub use span::{LineMap, Span, WrittenAt};
pub use source_map::{SourceFile, SourceMap};
pub use target::Target;
pub use profile::{OptLevel, Profile};

/// Unique identifier for AST nodes.
///
/// Used by semantic analysis passes to track resolution results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const DUMMY: NodeId = NodeId(u32::MAX);
}
