// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The C runtime's prototypes, read from `rask_runtime.h`.
//!
//! A runtime function's register signature is written once, in the header the
//! C compiler checks the definition against. Native codegen reads it from
//! there rather than keeping a second copy: a copy is what let
//! `rask_net_is_invalid` return an `int8_t` while its row took an `i64` back,
//! upper bytes and all.

use cranelift::prelude::types;
use cranelift::prelude::Type;
use rask_stdlib::runtime_header::Register;

/// One prototype, as registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CPrototype {
    pub params: Vec<Type>,
    /// `None` for `void`.
    pub ret: Option<Type>,
    /// Marked `RASK_PANICS`: the caller records its location first.
    pub panics: bool,
}

/// The registers `symbol` takes and returns, when the header declares it in
/// a form this can read.
pub fn prototype(symbol: &str) -> Option<CPrototype> {
    let w = rask_stdlib::runtime_header::prototype(symbol)?;
    let r = w.registers()?;
    Some(CPrototype { params: r.params.into_iter().map(cranelift_type).collect(), ret: r.ret.map(cranelift_type), panics: w.panics })
}

fn cranelift_type(r: Register) -> Type {
    match r {
        Register::I8 => types::I8,
        Register::I16 => types::I16,
        Register::I32 => types::I32,
        Register::I64 => types::I64,
        Register::I128 => types::I128,
        Register::F32 => types::F32,
        Register::F64 => types::F64,
    }
}
