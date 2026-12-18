// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Calls into C in the playground build (wasm64), where there is no libffi.
//!
//! A wasm call through a function pointer must name the callee's exact
//! type, so each signature shape (the wasm types it lowers to) gets a caller
//! of its own, generated from the runtime header by `build.rs`. The set is
//! closed: every C function the interpreter can reach is in the runtime.
//! A user's `extern "C"` function outside it fails to resolve.
//!
//! A trampoline is a real function C can call: each shape C calls function
//! pointers in has a fixed pool of them, and a slot is handed to an
//! interpreted function the first time its address is taken.

use std::sync::RwLock;

use super::{enter, Kind, NativeSig, Ret};
use crate::Program;

mod shapes {
    include!(concat!(env!("OUT_DIR"), "/shapes.rs"));
}

pub(super) const WHERE: &str = "not in the runtime";

fn letter(k: Kind) -> char {
    match k {
        Kind::Int { bytes: 8, .. } => 'l',
        Kind::Int { .. } => 'i',
        Kind::I128 => 'q',
        Kind::F32 => 'f',
        Kind::F64 => 'd',
    }
}

/// The shape a signature lowers to. A struct return goes through the
/// pointer parameter, as the wasm C ABI passes it.
fn key(args: &[Kind], ret: &Ret) -> Result<String, String> {
    let mut s: String = args.iter().map(|&k| letter(k)).collect();
    s.push('_');
    match *ret {
        Ret::Void | Ret::Sret { .. } => s.push('v'),
        Ret::One(k) => s.push(letter(k)),
        Ret::Pair(..) => return Err("a C function returning two values, which the playground can't call".to_string()),
    }
    Ok(s)
}

pub(super) struct How {
    key: String,
    caller: Option<unsafe fn(usize, &[u128], *mut u8)>,
}

impl How {
    pub(super) fn new(args: &[Kind], ret: &Ret) -> Result<How, String> {
        let key = key(args, ret)?;
        let caller = shapes::caller(&key);
        Ok(How { key, caller })
    }
}

pub(super) struct Packet {
    caller: unsafe fn(usize, &[u128], *mut u8),
    addr: usize,
    args: Vec<u128>,
    rbuf: *mut u8,
}

impl Packet {
    pub(super) fn new(sig: &NativeSig, addr: usize, args: &[u128], rbuf: *mut u8) -> Result<Packet, String> {
        let caller = sig
            .how
            .caller
            .ok_or_else(|| format!("no C function the playground calls has the shape `{}`", sig.how.key))?;
        // C wants a small integer extended to 32 bits, as its type says.
        let args = args
            .iter()
            .zip(&sig.args)
            .map(|(&v, &k)| match k {
                Kind::Int { bytes, signed } if bytes < 4 => {
                    let bits = bytes as u32 * 8;
                    let w = if signed { ((v as u32) << (32 - bits)) as i32 >> (32 - bits) } else { (v as u32 & ((1 << bits) - 1)) as i32 };
                    w as u32 as u128
                }
                _ => v,
            })
            .collect();
        Ok(Packet { caller, addr, args, rbuf })
    }
}

pub(super) unsafe fn invoke(p: &mut Packet) {
    (p.caller)(p.addr, &p.args, p.rbuf);
}

pub(super) fn resolve(_: &Program, name: &str) -> Option<usize> {
    rask_runtime_sys::symbol(name).map(|a| a as usize)
}

pub(crate) fn open_libraries(libraries: &[&std::path::Path]) -> Result<Vec<usize>, String> {
    match libraries.first() {
        None => Ok(vec![]),
        Some(lib) => Err(format!("`{}`: the playground can't load C libraries", lib.display())),
    }
}

struct Slot {
    program: &'static Program,
    idx: usize,
    sig: NativeSig,
}

/// Which function each trampoline slot runs, by shape; filled in order.
static SLOTS: RwLock<Vec<Vec<&'static Slot>>> = RwLock::new(Vec::new());

/// Base of the addresses handed out when no slot is free: never a valid
/// table index, so only the interpreter can call one. C calling it traps.
const UNCALLABLE: usize = 1 << 40;
static UNCALLABLE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(UNCALLABLE);

pub(super) fn make_trampoline(p: &'static Program, idx: usize, sig: NativeSig) -> Result<usize, String> {
    let shape = shapes::SHAPES.iter().position(|s| *s == sig.how.key);
    let mut slots = SLOTS.write().unwrap();
    slots.resize_with(shapes::SHAPES.len(), Vec::new);
    match shape {
        Some(s) if slots[s].len() < shapes::SLOTS => {
            let n = slots[s].len();
            // Leaked: C may hold the address for the rest of the run.
            slots[s].push(Box::leak(Box::new(Slot { program: p, idx, sig })));
            Ok(shapes::slot_addr(s, n))
        }
        // A shape C never calls through a pointer, or a full pool: an address
        // for interpreted callers only.
        _ => Ok(UNCALLABLE_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
    }
}

/// Where C enters slot `slot` of shape `shape`, with its arguments' bits.
/// Returns the return's bits.
///
/// # Safety
/// Called by the slot's trampoline only.
unsafe fn enter_slot(shape: usize, slot: usize, args: &[u128]) -> u128 {
    let s: &'static Slot = SLOTS.read().unwrap()[shape][slot];
    let mut rbuf = [0u128; 2];
    let mut arg = |i: usize, k: Kind| {
        let v = args[i];
        if k.bytes() >= 16 { v } else { v & ((1u128 << (k.bytes() * 8)) - 1) }
    };
    enter(s.program, s.idx, &s.sig, &mut arg, rbuf.as_mut_ptr() as *mut u8);
    rbuf[0]
}
