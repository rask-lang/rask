// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Rask Standard Library
//!
//! This crate provides built-in functions, types, and methods for the Rask language.
//! It is embedded in the compiler and provides the prelude (always-available symbols).

mod builtins;
pub mod types;
pub mod handles;
pub mod ptr_methods;
pub mod registry;
pub mod forwarders;
pub mod stubs;
pub mod reach;
pub mod modules;
pub mod mir_metadata;
pub mod runtime_header;
pub mod operators;
pub mod interfaces;
pub mod ordering;
pub mod panic_messages;
pub mod wrappers;

pub use ordering::{
    ordering_tag, ORDERING_EQUAL, ORDERING_GREATER, ORDERING_LESS, ORDERING_VARIANTS,
};
pub use builtins::{Builtin, BuiltinKind};
pub use types::{MethodStub, any_builtin_method_mutates, has_method, lookup_method, methods_for};
pub use reach::Reach;
pub use stubs::{is_stdlib_span, CompilableStdlib, NativeDecl, NativeReturn, FactOf, RuntimeArg, StubParamMode, TypeFact, StubRegistry};
pub use modules::ModuleExports;
pub use registry::{
    type_method_names, module_method_names, has_type_method, has_module_method,
    StdlibLayer, type_layer, module_layer,
};
pub use handles::spelled_handle;
pub use ptr_methods::{PtrMethod, PtrSig, PTR_METHODS};

/// Information about a built-in function for the resolver
#[derive(Debug, Clone)]
pub struct BuiltinInfo {
    pub name: &'static str,
    pub kind: BuiltinKind,
    pub arity: Arity,
}

/// Function arity
#[derive(Debug, Clone, Copy)]
pub enum Arity {
    /// Fixed number of arguments
    Fixed(usize),
    /// Variable arguments (minimum count)
    Variadic(usize),
}

/// Returns all built-in functions that should be injected into the global scope
pub fn builtins() -> Vec<BuiltinInfo> {
    vec![
        BuiltinInfo {
            name: "print",
            kind: BuiltinKind::Print,
            arity: Arity::Variadic(0),
        },
        BuiltinInfo {
            name: "println",
            kind: BuiltinKind::Println,
            arity: Arity::Variadic(0),
        },
        BuiltinInfo {
            name: "panic",
            kind: BuiltinKind::Panic,
            arity: Arity::Fixed(1),
        },
        BuiltinInfo {
            name: "todo",
            kind: BuiltinKind::Todo,
            arity: Arity::Variadic(0),
        },
        BuiltinInfo {
            name: "unreachable",
            kind: BuiltinKind::Unreachable,
            arity: Arity::Variadic(0),
        },
    ]
}
