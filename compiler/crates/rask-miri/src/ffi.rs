// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Crossing into C and back.
//!
//! Interpreted code calls C (the runtime, libc) and C calls interpreted code
//! through a trampoline: a real function at a real address, handed out once
//! per function the first time its address is taken. How a call is made is
//! the backend's: libffi natively (`via_libffi`), and in the playground build,
//! where there is no libffi, a direct call through a function pointer of the
//! right wasm type (`direct`).
//!
//! Every call into C runs under `rask_panic_catch_passing`, so a Rask panic raised in
//! C comes back here as a value instead of `longjmp`ing over interpreter
//! frames that hold heap memory.

use std::ffi::{c_char, c_int, c_void};

use cranelift_codegen::ir::{self, types, ArgumentExtension, ArgumentPurpose};

use std::cell::{Cell, RefCell};

use crate::c::free;
use crate::{ct, exec, Program, Trap};

#[cfg(not(target_arch = "wasm64"))]
mod via_libffi;
#[cfg(not(target_arch = "wasm64"))]
use via_libffi as backend;
#[cfg(target_arch = "wasm64")]
mod direct;
#[cfg(target_arch = "wasm64")]
use direct as backend;

pub(crate) use backend::open_libraries;

thread_local! {
    /// C calls in progress on this thread that catch panics.
    static CATCHING: Cell<usize> = const { Cell::new(0) };
    /// A non-panic trap riding a panic out to the nearest of them.
    static SMUGGLED: RefCell<Option<Trap>> = const { RefCell::new(None) };
}

pub(crate) fn under_catch() -> bool {
    CATCHING.with(Cell::get) > 0
}

/// This thread's crossing state, taken out for a fiber switch
/// (`crate::fibers`).
#[cfg(target_arch = "wasm64")]
pub(crate) fn take_state() -> (usize, Option<Trap>) {
    (CATCHING.with(|c| c.replace(0)), SMUGGLED.with(|s| s.borrow_mut().take()))
}

#[cfg(target_arch = "wasm64")]
pub(crate) fn put_state((catching, smuggled): (usize, Option<Trap>)) {
    CATCHING.with(|c| c.set(catching));
    SMUGGLED.with(|s| *s.borrow_mut() = smuggled);
}

/// Carry `trap` out through the C frames between here and the interpreter's
/// nearest C call, as a panic that call turns back into `trap`.
///
/// # Safety
/// `under_catch()`, and nothing on the caller's Rust frame needs dropping.
pub(crate) unsafe fn smuggle(trap: Trap) -> ! {
    SMUGGLED.with(|s| {
        s.borrow_mut().get_or_insert(trap);
    });
    let msg = crate::c::strdup(c"interpreter stopped".as_ptr());
    rask_panic_rethrow(msg, 0)
}

#[repr(C)]
struct CaughtPanic {
    message: *mut c_char,
    located: c_int,
}

extern "C" {
    fn rask_panic_catch_passing(
        f: unsafe extern "C" fn(*mut c_void, *mut c_void),
        a: *mut c_void,
        b: *mut c_void,
    ) -> *mut CaughtPanic;
    pub(crate) fn rask_unwind_head() -> *mut c_void;
    pub(crate) fn rask_stack_limit_restore();
    pub(crate) fn rask_unwind_run_to(head: *mut c_void);
    pub(crate) fn rask_stack_program_sp() -> *mut c_char;
    pub(crate) fn rask_stack_program_sp_swap(sp: *mut c_char) -> *mut c_char;
    fn rask_panic_release_held();
    pub(crate) fn rask_panic_rethrow(msg: *mut c_char, located: c_int) -> !;
}

/// How one value crosses: its width and, for a small integer, whether C
/// sign-extends it.
#[derive(Clone, Copy)]
enum Kind {
    Int { bytes: u8, signed: bool },
    F32,
    F64,
    /// `__int128`. Through libffi it is a 16-byte-aligned struct of two
    /// eightbytes, padded to an even register on aarch64.
    I128,
}

impl Kind {
    fn of(p: &ir::AbiParam) -> Result<Kind, String> {
        let signed = p.extension == ArgumentExtension::Sext;
        Ok(match p.value_type {
            types::I8 => Kind::Int { bytes: 1, signed },
            types::I16 => Kind::Int { bytes: 2, signed },
            types::I32 => Kind::Int { bytes: 4, signed },
            types::I64 => Kind::Int { bytes: 8, signed: false },
            types::I128 => Kind::I128,
            types::F32 => Kind::F32,
            types::F64 => Kind::F64,
            t => return Err(format!("a value of type {t} crossing to C")),
        })
    }

    fn bytes(self) -> usize {
        match self {
            Kind::Int { bytes, .. } => bytes as usize,
            Kind::F32 => 4,
            Kind::F64 => 8,
            Kind::I128 => 16,
        }
    }

    /// Read a value C wrote as a return: small integers may fill a whole
    /// register, so only the low bytes count.
    fn read_ret(self, p: *const u8) -> u128 {
        // SAFETY: `p` holds at least `bytes()` bytes (a return buffer).
        unsafe { exec::read(p as usize, width_type(self.bytes())) }
    }
}

fn width_type(bytes: usize) -> ir::Type {
    match bytes {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        8 => types::I64,
        _ => types::I128,
    }
}

enum Ret {
    Void,
    One(Kind),
    /// Two eightbytes returned in registers, as a struct.
    Pair(Kind, Kind),
    /// Returned through the pointer in parameter `param`; Cranelift may also
    /// hand the pointer back.
    Sret { param: usize, returns_ptr: bool },
}

/// A C signature: how each value crosses, and how the backend calls it.
pub(crate) struct NativeSig {
    args: Vec<Kind>,
    ret: Ret,
    how: backend::How,
}

impl NativeSig {
    pub(crate) fn new(sig: &ir::Signature) -> Result<NativeSig, String> {
        let args = sig.params.iter().map(Kind::of).collect::<Result<Vec<_>, _>>()?;
        let sret = sig.params.iter().position(|p| p.purpose == ArgumentPurpose::StructReturn);
        let ret = match (sret, sig.returns.as_slice()) {
            (Some(param), r) => Ret::Sret { param, returns_ptr: !r.is_empty() },
            (None, []) => Ret::Void,
            (None, [r]) => Ret::One(Kind::of(r)?),
            (None, [a, b]) => {
                let (a, b) = (Kind::of(a)?, Kind::of(b)?);
                if a.bytes() != 8 || b.bytes() != 8 {
                    return Err("a C function returning two values narrower than 8 bytes".to_string());
                }
                Ret::Pair(a, b)
            }
            _ => return Err("a C function returning more than two values".to_string()),
        };
        let how = backend::How::new(&args, &ret)?;
        Ok(NativeSig { args, ret, how })
    }

    fn sret(&self) -> Option<usize> {
        match self.ret {
            Ret::Sret { param, .. } => Some(param),
            _ => None,
        }
    }

    /// Call the C function at `addr` with `args`.
    pub(crate) fn call(&self, addr: usize, args: &[u128]) -> Result<Vec<u128>, Trap> {
        if args.len() != self.args.len() {
            return Err(Trap::Fatal(format!(
                "a C call with {} arguments to a function taking {}",
                args.len(),
                self.args.len()
            )));
        }
        let mut rbuf = [0u128; 2];
        let mut packet = backend::Packet::new(self, addr, args, rbuf.as_mut_ptr() as *mut u8).map_err(Trap::Fatal)?;
        // SAFETY: `packet` names a function with this signature, and every
        // pointer in it outlives the call.
        CATCHING.with(|c| c.set(c.get() + 1));
        let caught = unsafe { rask_panic_catch_passing(call_thunk, &mut packet as *mut backend::Packet as *mut c_void, std::ptr::null_mut()) };
        CATCHING.with(|c| c.set(c.get() - 1));
        if !caught.is_null() {
            if let Some(trap) = SMUGGLED.with(|s| s.borrow_mut().take()) {
                // SAFETY: the runtime handed over a malloc'd record.
                unsafe {
                    free((*caught).message as *mut c_void);
                    free(caught as *mut c_void);
                    rask_panic_release_held();
                }
                return Err(trap);
            }
            // SAFETY: the runtime handed over a malloc'd record.
            let (msg, located) = unsafe {
                let c = &*caught;
                let r = (c.message, c.located);
                free(caught as *mut c_void);
                // Native code releases print and access locks before running
                // ensures; the interpreted frames' unwind records run as the
                // trap travels up.
                rask_panic_release_held();
                r
            };
            return Err(Trap::Panic { msg, located });
        }
        let base = rbuf.as_ptr() as *const u8;
        Ok(match self.ret {
            Ret::Void => vec![],
            Ret::One(k) => vec![k.read_ret(base)],
            // SAFETY: the pair is two eightbytes in `rbuf`.
            Ret::Pair(a, b) => vec![a.read_ret(base), b.read_ret(unsafe { base.add(8) })],
            Ret::Sret { param, returns_ptr } => {
                if returns_ptr {
                    vec![args[param]]
                } else {
                    vec![]
                }
            }
        })
    }
}

unsafe extern "C" fn call_thunk(a: *mut c_void, _: *mut c_void) {
    backend::invoke(&mut *(a as *mut backend::Packet));
}

/// A C function the program imports, resolved.
pub(crate) struct NativeFn {
    sig: NativeSig,
    addr: usize,
}

fn native(p: &'static Program, idx: usize) -> Result<&'static NativeFn, String> {
    let f = &p.funcs[idx];
    f.native
        .get_or_init(|| {
            let addr = backend::resolve(p, &f.name).ok_or_else(|| {
                format!("`{}` isn't a function the interpreter can find ({})", f.name, backend::WHERE)
            })?;
            Ok(NativeFn { sig: NativeSig::new(&f.sig).map_err(|e| format!("calling `{}`: {e}", f.name))?, addr })
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// Call imported function `idx`.
pub(crate) fn call_import(p: &'static Program, idx: usize, args: &[u128]) -> Result<Vec<u128>, Trap> {
    if ct::active() {
        let f = &p.funcs[idx];
        match ct::allowed(&f.name) {
            ct::Allowed::Call => {}
            ct::Allowed::Skip => return Ok(f.sig.returns.iter().map(|_| 0).collect()),
            ct::Allowed::Deny => return Err(Trap::Stop(ct::Stop::Forbidden(f.name.clone()))),
        }
    }
    let n = native(p, idx).map_err(Trap::Fatal)?;
    n.sig.call(n.addr, args)
}

/// The address C sees for function `idx`: the C function itself, or a
/// trampoline into the interpreter.
pub(crate) fn func_addr(p: &'static Program, idx: usize) -> Result<usize, String> {
    let f = &p.funcs[idx];
    if f.body.is_none() {
        return native(p, idx).map(|n| n.addr);
    }
    f.trampoline
        .get_or_init(|| {
            let sig = NativeSig::new(&f.sig).map_err(|e| format!("taking the address of `{}`: {e}", f.name))?;
            let addr = backend::make_trampoline(p, idx, sig).map_err(|e| format!("taking the address of `{}`: {e}", f.name))?;
            p.trampolines.write().unwrap().insert(addr, idx);
            Ok(addr)
        })
        .clone()
}

/// Interpret function `idx` for C. `arg(i, kind)` reads the `i`th argument
/// C passed, not counting the hidden return pointer, which is `ret`; a
/// register return is written to `ret`, small integers widened to 8 bytes.
///
/// # Safety
/// `ret` has room for the return. A panic `longjmp`s out of here, so
/// everything owned lives inside `enter_inner`.
unsafe fn enter(p: &'static Program, idx: usize, sig: &NativeSig, arg: &mut dyn FnMut(usize, Kind) -> u128, ret: *mut u8) {
    if let Err(trap) = enter_inner(p, idx, sig, arg, ret) {
        crate::raise(trap);
    }
}

unsafe fn enter_inner(p: &'static Program, idx: usize, sig: &NativeSig, arg: &mut dyn FnMut(usize, Kind) -> u128, ret: *mut u8) -> Result<(), Trap> {
    let sret = sig.sret();
    let mut vals = Vec::with_capacity(sig.args.len());
    let mut next = 0usize;
    for (i, &k) in sig.args.iter().enumerate() {
        if Some(i) == sret {
            vals.push(ret as usize as u128);
            continue;
        }
        vals.push(arg(next, k));
        next += 1;
    }
    let rets = exec::call(p, idx, &vals)?;
    let put = |k: Kind, at: usize, v: u128| match k {
        Kind::Int { bytes, signed } if bytes < 8 => {
            let bits = bytes as u32 * 8;
            let wide = if signed { (((v as u64) << (64 - bits)) as i64 >> (64 - bits)) as u64 } else { v as u64 };
            exec::write(at, types::I64, wide as u128);
        }
        _ => exec::write(at, width_type(k.bytes()), v),
    };
    match sig.ret {
        Ret::Void | Ret::Sret { .. } => {}
        Ret::One(k) => put(k, ret as usize, rets[0]),
        Ret::Pair(a, b) => {
            put(a, ret as usize, rets[0]);
            put(b, ret as usize + 8, rets[1]);
        }
    }
    Ok(())
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use cranelift_codegen::ir::AbiParam;
    use cranelift_codegen::isa::CallConv;

    const BIG: i128 = (0x0123_4567_89ab_cdef_i128 << 64) | 0x0fed_cba9_8765_4321;

    // Each returns 1 when every argument arrived intact.
    extern "C" fn after_one(a: i64, x: i128) -> i64 {
        (a == 1 && x == BIG) as i64
    }
    extern "C" fn after_seven(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, g: i64, x: i128, h: i64) -> i64 {
        ([a, b, c, d, e, f, g] == [1, 2, 3, 4, 5, 6, 7] && x == BIG && h == 8) as i64
    }
    extern "C" fn after_nine(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, g: i64, h: i64, i: i64, x: i128) -> i64 {
        ([a, b, c, d, e, f, g, h, i] == [1, 2, 3, 4, 5, 6, 7, 8, 9] && x == -BIG) as i64
    }
    extern "C" fn floats_between(a: i64, f: f64, x: i128, b: i64) -> i64 {
        (a == 1 && f == 2.5 && x == BIG && b == 3) as i64
    }

    fn sig(params: &[ir::Type]) -> NativeSig {
        let mut s = ir::Signature::new(CallConv::SystemV);
        s.params = params.iter().map(|&t| AbiParam::new(t)).collect();
        s.returns = vec![AbiParam::new(types::I64)];
        NativeSig::new(&s).unwrap()
    }

    fn call(params: &[ir::Type], f: usize, args: &[u128]) -> u128 {
        sig(params).call(f, args).unwrap_or_else(|_| panic!("the call trapped"))[0]
    }

    /// An `i128` reaches C intact wherever the arguments before it leave it:
    /// after an odd count of integer registers, half in registers, on the
    /// stack after another stack argument, and after a float.
    #[test]
    fn an_i128_reaches_c_intact() {
        use types::{F64, I128, I64};
        assert_eq!(call(&[I64, I128], after_one as *const () as usize, &[1, BIG as u128]), 1);

        let mut seven: Vec<u128> = (1..=7).collect();
        seven.extend([BIG as u128, 8]);
        let mut p = vec![I64; 7];
        p.extend([I128, I64]);
        assert_eq!(call(&p, after_seven as *const () as usize, &seven), 1);

        let mut nine: Vec<u128> = (1..=9).collect();
        nine.push((-BIG) as u128);
        let mut p = vec![I64; 9];
        p.push(I128);
        assert_eq!(call(&p, after_nine as *const () as usize, &nine), 1);

        assert_eq!(call(&[I64, F64, I128, I64], floats_between as *const () as usize, &[1, 2.5f64.to_bits() as u128, BIG as u128, 3]), 1);
    }
}
