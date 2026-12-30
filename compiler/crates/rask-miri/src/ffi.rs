// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Crossing into C and back, through libffi.
//!
//! Interpreted code calls C (the runtime, libc) with `ffi_call`. C calls
//! interpreted code through a closure trampoline: real code at a real
//! address, made once per function the first time its address is taken.
//!
//! Every call into C runs under `rask_panic_catch`, so a Rask panic raised in
//! C comes back here as a value instead of `longjmp`ing over interpreter
//! frames that hold heap memory.

use std::ffi::{c_char, c_int, c_void, CString};

use cranelift_codegen::ir::{self, types, ArgumentExtension, ArgumentPurpose};
use libffi::middle::{Cif, Type};
use libffi::raw;

use std::cell::{Cell, RefCell};

use crate::{ct, exec, memory, Program, Trap};

thread_local! {
    /// C calls in progress on this thread that catch panics.
    static CATCHING: Cell<usize> = const { Cell::new(0) };
    /// A non-panic trap riding a panic out to the nearest of them.
    static SMUGGLED: RefCell<Option<Trap>> = const { RefCell::new(None) };
}

pub(crate) fn under_catch() -> bool {
    CATCHING.with(Cell::get) > 0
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
    let msg = libc::strdup(c"interpreter stopped".as_ptr());
    rask_panic_rethrow(msg, 0)
}

#[repr(C)]
struct CaughtPanic {
    message: *mut c_char,
    located: c_int,
}

extern "C" {
    fn rask_panic_catch(
        f: unsafe extern "C" fn(*mut c_void, *mut c_void),
        a: *mut c_void,
        b: *mut c_void,
    ) -> *mut CaughtPanic;
    pub(crate) fn rask_unwind_head() -> *mut c_void;
    pub(crate) fn rask_unwind_run_to(head: *mut c_void);
    pub(crate) fn rask_panic_unwinding() -> c_int;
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
    /// Two eightbytes, as a struct.
    ///
    /// Workaround: libffi has no 128-bit integer, and this struct is only
    /// 8-aligned where `__int128` is 16. A user extern's signature makes up
    /// for it with pad arguments (`rask_mir::c_call::arrange`): one for the
    /// odd register AAPCS64 skips, one for an odd stack word. Still off: any
    /// call whose signature `arrange` didn't build, such as a runtime
    /// function (#2303).
    I128,
    /// A struct C takes by value on the stack (System V's MEMORY class).
    /// Rask holds the address of its copy; libffi copies `size` bytes from
    /// there into the argument area, as Cranelift's `StructArgument` does.
    Memory { size: u32 },
}

impl Kind {
    fn of(p: &ir::AbiParam) -> Result<Kind, String> {
        if let ArgumentPurpose::StructArgument(size) = p.purpose {
            return Ok(Kind::Memory { size });
        }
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

    fn ffi_type(self) -> Type {
        match self {
            Kind::Int { bytes: 1, signed: true } => Type::i8(),
            Kind::Int { bytes: 1, .. } => Type::u8(),
            Kind::Int { bytes: 2, signed: true } => Type::i16(),
            Kind::Int { bytes: 2, .. } => Type::u16(),
            Kind::Int { bytes: 4, signed: true } => Type::i32(),
            Kind::Int { bytes: 4, .. } => Type::u32(),
            Kind::Int { .. } => Type::u64(),
            Kind::F32 => Type::f32(),
            Kind::F64 => Type::f64(),
            Kind::I128 => Type::structure([Type::u64(), Type::u64()]),
            // Eightbytes, as Cranelift lays the copy out: 8-aligned, the size
            // rounded up to a whole stack slot.
            Kind::Memory { size } => Type::structure((0..size.div_ceil(8)).map(|_| Type::u64())),
        }
    }

    fn bytes(self) -> usize {
        match self {
            Kind::Int { bytes, .. } => bytes as usize,
            Kind::F32 => 4,
            Kind::F64 => 8,
            Kind::I128 => 16,
            Kind::Memory { .. } => 8,
        }
    }

    /// Read a value C wrote as a return: small integers fill a whole
    /// register-sized `ffi_arg`, so only the low bytes count.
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

/// A signature in libffi's terms.
pub(crate) struct NativeSig {
    cif: Cif,
    args: Vec<Kind>,
    ret: Ret,
}

// SAFETY: the cif is read-only once built; libffi only reads it.
unsafe impl Send for NativeSig {}
unsafe impl Sync for NativeSig {}

impl NativeSig {
    pub(crate) fn new(sig: &ir::Signature) -> Result<NativeSig, String> {
        let args = sig.params.iter().map(Kind::of).collect::<Result<Vec<_>, _>>()?;
        let sret = sig.params.iter().position(|p| p.purpose == ArgumentPurpose::StructReturn);
        let (ret, ret_ty) = match (sret, sig.returns.as_slice()) {
            // A struct too big for registers: any such return type makes libffi
            // pass the hidden pointer; the C side writes its real size there.
            (Some(param), r) => (
                Ret::Sret { param, returns_ptr: !r.is_empty() },
                Type::structure([Type::u64(), Type::u64(), Type::u64()]),
            ),
            (None, []) => (Ret::Void, Type::void()),
            (None, [r]) => {
                let k = Kind::of(r)?;
                (Ret::One(k), k.ffi_type())
            }
            (None, [a, b]) => {
                let (a, b) = (Kind::of(a)?, Kind::of(b)?);
                if a.bytes() != 8 || b.bytes() != 8 {
                    return Err("a C function returning two values narrower than 8 bytes".to_string());
                }
                (Ret::Pair(a, b), Type::structure([a.ffi_type(), b.ffi_type()]))
            }
            _ => return Err("a C function returning more than two values".to_string()),
        };
        let fixed: Vec<Type> = args
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != sret)
            .map(|(_, k)| k.ffi_type())
            .collect();
        Ok(NativeSig { cif: Cif::new(fixed, ret_ty), args, ret })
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
        let mut slots: Vec<u128> = args.to_vec();
        let sret = match self.ret {
            Ret::Sret { param, .. } => Some(param),
            _ => None,
        };
        let mut avalue: Vec<*mut c_void> = slots
            .iter_mut()
            .zip(&self.args)
            .enumerate()
            .filter(|(i, _)| Some(*i) != sret)
            .map(|(_, (s, k))| match k {
                // libffi reads the struct itself from the pointer it's given.
                Kind::Memory { .. } => *s as usize as *mut c_void,
                _ => s as *mut u128 as *mut c_void,
            })
            .collect();
        let mut rbuf = [0u128; 2];
        let rvalue = match sret {
            Some(param) => args[param] as usize as *mut c_void,
            None => rbuf.as_mut_ptr() as *mut c_void,
        };
        let mut packet = Packet {
            cif: self.cif.as_raw_ptr(),
            func: addr,
            rvalue,
            avalue: avalue.as_mut_ptr(),
        };
        // SAFETY: `packet` names a function with this signature, and every
        // pointer in it outlives the call.
        CATCHING.with(|c| c.set(c.get() + 1));
        let caught = unsafe { rask_panic_catch(call_thunk, &mut packet as *mut Packet as *mut c_void, std::ptr::null_mut()) };
        CATCHING.with(|c| c.set(c.get() - 1));
        if !caught.is_null() {
            if let Some(trap) = SMUGGLED.with(|s| s.borrow_mut().take()) {
                // SAFETY: the runtime handed over a malloc'd record.
                unsafe {
                    libc::free((*caught).message as *mut c_void);
                    libc::free(caught as *mut c_void);
                    rask_panic_release_held();
                }
                return Err(trap);
            }
            // SAFETY: the runtime handed over a malloc'd record.
            let (msg, located) = unsafe {
                let c = &*caught;
                let r = (c.message, c.located);
                libc::free(caught as *mut c_void);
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

#[repr(C)]
struct Packet {
    cif: *mut raw::ffi_cif,
    func: usize,
    rvalue: *mut c_void,
    avalue: *mut *mut c_void,
}

unsafe extern "C" fn call_thunk(a: *mut c_void, _: *mut c_void) {
    let p = &*(a as *const Packet);
    let f: unsafe extern "C" fn() = std::mem::transmute(p.func);
    raw::ffi_call(p.cif, Some(f), p.rvalue, p.avalue);
}

/// A C function the program imports, resolved.
pub(crate) struct NativeFn {
    sig: NativeSig,
    addr: usize,
}

fn resolve(p: &Program, name: &str) -> Option<usize> {
    if let Some(a) = rask_runtime_sys::symbol(name) {
        return Some(a as usize);
    }
    let c = CString::new(name).ok()?;
    p.libraries
        .iter()
        .map(|&h| h as *mut c_void)
        .chain([libc::RTLD_DEFAULT])
        // SAFETY: lookups in libraries loaded into this process.
        .map(|h| unsafe { libc::dlsym(h, c.as_ptr()) })
        .find(|a| !a.is_null())
        .map(|a| a as usize)
}

fn native(p: &'static Program, idx: usize) -> Result<&'static NativeFn, String> {
    let f = &p.funcs[idx];
    f.native
        .get_or_init(|| {
            let addr = resolve(p, &f.name).ok_or_else(|| {
                format!("`{}` isn't a function the interpreter can find (not in the runtime or this process)", f.name)
            })?;
            Ok(NativeFn { sig: NativeSig::new(&f.sig).map_err(|e| format!("calling `{}`: {e}", f.name))?, addr })
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// `!` on an error or on `none` panics through one of these runtime calls.
/// Comptime notes what it found from the call's arguments, so the compile
/// error can say a value was an error without reading the panic text back
/// (ctrl.comptime/CT47). The `_at` forms take file, line and column first.
/// A panic raised while an earlier one unwinds (an `ensure` running) is
/// contained by the runtime; the earlier one stops the run, so this one says
/// nothing about it.
fn note_forced(name: &str, args: &[u128]) {
    // SAFETY: reads the runtime's thread-local unwind depth.
    if unsafe { rask_panic_unwinding() } != 0 {
        return;
    }
    let last = || args.last().copied();
    let what = match name {
        "rask_panic_forced_error" | "rask_panic_forced_error_at" => {
            // SAFETY: the runtime is about to read this `RaskStr` too.
            let text = last()
                .filter(|&h| h != 0)
                .map(|h| String::from_utf8_lossy(unsafe { memory::string_bytes(h as usize) }).into_owned());
            ct::Forced::Error(text.filter(|t| !t.is_empty()))
        }
        "rask_panic_unwrap" | "rask_panic_unwrap_at" => match last().map(|w| w as u32) {
            Some(0) => ct::Forced::Absent,
            _ => ct::Forced::Error(None),
        },
        _ => return,
    };
    ct::note_forced(what);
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
        note_forced(&f.name, args);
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
    f.trampoline.get_or_init(|| make_trampoline(p, idx)).clone()
}

struct ClosureData {
    program: &'static Program,
    idx: usize,
    sig: NativeSig,
}

fn make_trampoline(p: &'static Program, idx: usize) -> Result<usize, String> {
    let f = &p.funcs[idx];
    let sig = NativeSig::new(&f.sig).map_err(|e| format!("taking the address of `{}`: {e}", f.name))?;
    // Leaked: C may hold the address for the rest of the process.
    let data: &'static ClosureData = Box::leak(Box::new(ClosureData { program: p, idx, sig }));
    let mut code: *mut c_void = std::ptr::null_mut();
    // SAFETY: libffi allocates a closure and its code address; it is
    // prepared below with a cif that lives as long as `data`.
    unsafe {
        let closure = raw::ffi_closure_alloc(std::mem::size_of::<raw::ffi_closure>(), &mut code);
        if closure.is_null() {
            return Err("out of memory for a trampoline".to_string());
        }
        let status = raw::ffi_prep_closure_loc(
            closure as *mut raw::ffi_closure,
            data.sig.cif.as_raw_ptr(),
            Some(closure_entry),
            data as *const ClosureData as *mut c_void,
            code,
        );
        if status != raw::ffi_status_FFI_OK {
            return Err(format!("libffi can't make a trampoline for `{}`", f.name));
        }
    }
    p.trampolines.write().unwrap().insert(code as usize, idx);
    Ok(code as usize)
}

/// Where C enters an interpreted function through its trampoline.
unsafe extern "C" fn closure_entry(_cif: *mut raw::ffi_cif, ret: *mut c_void, args: *mut *mut c_void, ud: *mut c_void) {
    let data = &*(ud as *const ClosureData);
    // Everything owned lives inside `enter`, so nothing is left to drop
    // when a panic `longjmp`s out of `raise`.
    if let Err(trap) = enter(data, ret, args) {
        crate::raise(trap);
    }
}

unsafe fn enter(data: &ClosureData, ret: *mut c_void, args: *mut *mut c_void) -> Result<(), Trap> {
    let sret = match data.sig.ret {
        Ret::Sret { param, .. } => Some(param),
        _ => None,
    };
    let mut vals = Vec::with_capacity(data.sig.args.len());
    let mut next = 0usize;
    for (i, k) in data.sig.args.iter().enumerate() {
        if Some(i) == sret {
            vals.push(ret as usize as u128);
            continue;
        }
        let p = *args.add(next) as usize;
        next += 1;
        vals.push(match k {
            // The interpreted function takes the address of the struct's copy.
            Kind::Memory { .. } => p as u128,
            _ => exec::read(p, width_type(k.bytes())),
        });
    }
    let rets = exec::call(data.program, data.idx, &vals)?;
    let put = |k: Kind, at: usize, v: u128| match k {
        // libffi wants a whole register for a small integer return.
        Kind::Int { bytes, signed } if bytes < 8 => {
            let bits = bytes as u32 * 8;
            let wide = if signed { (((v as u64) << (64 - bits)) as i64 >> (64 - bits)) as u64 } else { v as u64 };
            exec::write(at, types::I64, wide as u128);
        }
        _ => exec::write(at, width_type(k.bytes()), v),
    };
    match data.sig.ret {
        Ret::Void | Ret::Sret { .. } => {}
        Ret::One(k) => put(k, ret as usize, rets[0]),
        Ret::Pair(a, b) => {
            put(a, ret as usize, rets[0]);
            put(b, ret as usize + 8, rets[1]);
        }
    }
    Ok(())
}
