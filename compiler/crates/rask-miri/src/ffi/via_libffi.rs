// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Native calls through libffi: `ffi_call` into C, closures for trampolines.

use std::ffi::{c_void, CString};

use libffi::middle::{Cif, Type};
use libffi::raw;

use super::{enter, width_type, Kind, NativeSig, Ret};
use crate::{exec, Program};

pub(super) const WHERE: &str = "not in the runtime or this process";

/// The signature in libffi's terms.
pub(super) struct How {
    cif: Cif,
    /// For each argument but a struct-return pointer, in order: its position
    /// in the cif, which may hold padding (`pad_for_int128`).
    at: Vec<usize>,
}

// SAFETY: the cif is read-only once built; libffi only reads it.
unsafe impl Send for How {}
unsafe impl Sync for How {}

fn ffi_type(k: Kind) -> Type {
    match k {
        Kind::Int { bytes: 1, signed: true } => Type::i8(),
        Kind::Int { bytes: 1, .. } => Type::u8(),
        Kind::Int { bytes: 2, signed: true } => Type::i16(),
        Kind::Int { bytes: 2, .. } => Type::u16(),
        Kind::Int { bytes: 4, signed: true } => Type::i32(),
        Kind::Int { bytes: 4, .. } => Type::u32(),
        Kind::Int { .. } => Type::u64(),
        Kind::F32 => Type::f32(),
        Kind::F64 => Type::f64(),
        Kind::I128 => {
            // `__int128` is 16-byte aligned. Preset so `ffi_prep_cif` keeps
            // it rather than working out a struct's 8: libffi then places
            // one passed on the stack where C reads it.
            let t = Type::structure([Type::u64(), Type::u64()]);
            // SAFETY: `t` is a freshly made struct type nothing else holds.
            unsafe {
                (*t.as_raw_ptr()).size = 16;
                (*t.as_raw_ptr()).alignment = 16;
            }
            t
        }
    }
}

/// Whether an unused register goes before an `__int128` argument when
/// `taken` general registers are already in use.
///
/// On aarch64 `__int128` starts at an even register (AAPCS64 C.8), and
/// libffi doesn't round for a struct, so an odd count gets a dummy word
/// first. With all eight taken it goes on the stack either way. Elsewhere,
/// x86-64 included, the two-word struct already lands where C reads it.
fn pad_for_int128(taken: usize) -> bool {
    cfg!(target_arch = "aarch64") && taken % 2 == 1 && taken < 8
}

impl How {
    pub(super) fn new(args: &[Kind], ret: &Ret) -> Result<How, String> {
        let (sret, ret_ty) = match *ret {
            // A struct too big for registers: any such return type makes
            // libffi pass the hidden pointer; the C side writes its real size
            // there.
            Ret::Sret { param, .. } => (Some(param), Type::structure([Type::u64(), Type::u64(), Type::u64()])),
            Ret::Void => (None, Type::void()),
            Ret::One(k) => (None, ffi_type(k)),
            Ret::Pair(a, b) => (None, Type::structure([ffi_type(a), ffi_type(b)])),
        };
        let mut fixed: Vec<Type> = Vec::with_capacity(args.len());
        let mut at = Vec::with_capacity(args.len());
        // General registers in use so far, as AAPCS64 counts them; floats
        // take other registers.
        let mut taken = 0usize;
        for (_, &k) in args.iter().enumerate().filter(|(i, _)| Some(*i) != sret) {
            match k {
                Kind::Int { .. } => taken = (taken + 1).min(8),
                Kind::I128 => {
                    if pad_for_int128(taken) {
                        fixed.push(Type::u64());
                        taken += 1;
                    }
                    taken = if taken + 2 <= 8 { taken + 2 } else { 8 };
                }
                Kind::F32 | Kind::F64 => {}
            }
            at.push(fixed.len());
            fixed.push(ffi_type(k));
        }
        Ok(How { cif: Cif::new(fixed, ret_ty), at })
    }
}

/// One `ffi_call`, laid out before the call so nothing is allocated inside
/// `rask_panic_catch_passing`.
pub(super) struct Packet {
    cif: *mut raw::ffi_cif,
    func: usize,
    rvalue: *mut c_void,
    _slots: Vec<u128>,
    avalue: Vec<*mut c_void>,
}

impl Packet {
    pub(super) fn new(sig: &NativeSig, addr: usize, args: &[u128], rbuf: *mut u8) -> Result<Packet, String> {
        let sret = sig.sret();
        // The arguments, then a zero word every padding slot points at.
        let mut slots: Vec<u128> = args.to_vec();
        slots.push(0);
        let base = slots.as_mut_ptr();
        let at = &sig.how.at;
        let mut avalue: Vec<*mut c_void> = vec![base.wrapping_add(args.len()) as *mut c_void; at.last().map_or(0, |&l| l + 1)];
        for (n, i) in (0..args.len()).filter(|&i| Some(i) != sret).enumerate() {
            avalue[at[n]] = base.wrapping_add(i) as *mut c_void;
        }
        let rvalue = match sret {
            Some(param) => args[param] as usize as *mut c_void,
            None => rbuf as *mut c_void,
        };
        Ok(Packet { cif: sig.how.cif.as_raw_ptr(), func: addr, rvalue, _slots: slots, avalue })
    }
}

pub(super) unsafe fn invoke(p: &mut Packet) {
    let f: unsafe extern "C" fn() = std::mem::transmute(p.func);
    raw::ffi_call(p.cif, Some(f), p.rvalue, p.avalue.as_mut_ptr());
}

pub(super) fn resolve(p: &Program, name: &str) -> Option<usize> {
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

/// `dlopen` each library, kept open for the rest of the process like the
/// program.
pub(crate) fn open_libraries(libraries: &[&std::path::Path]) -> Result<Vec<usize>, String> {
    let mut handles = Vec::with_capacity(libraries.len());
    for lib in libraries {
        let path = CString::new(lib.as_os_str().as_encoded_bytes())
            .map_err(|_| format!("`{}` has a NUL in its path", lib.display()))?;
        // SAFETY: loading a library the caller built for this program.
        let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            // SAFETY: dlerror's message is valid until the next dl call.
            let why = unsafe { std::ffi::CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
            return Err(format!("loading `{}`: {why}", lib.display()));
        }
        handles.push(h as usize);
    }
    Ok(handles)
}

struct ClosureData {
    program: &'static Program,
    idx: usize,
    sig: NativeSig,
}

pub(super) fn make_trampoline(p: &'static Program, idx: usize, sig: NativeSig) -> Result<usize, String> {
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
            data.sig.how.cif.as_raw_ptr(),
            Some(closure_entry),
            data as *const ClosureData as *mut c_void,
            code,
        );
        if status != raw::ffi_status_FFI_OK {
            return Err("libffi can't make a trampoline".to_string());
        }
    }
    Ok(code as usize)
}

/// Where C enters an interpreted function through its trampoline. libffi
/// hands each argument over as a pointer to its value.
unsafe extern "C" fn closure_entry(_cif: *mut raw::ffi_cif, ret: *mut c_void, args: *mut *mut c_void, ud: *mut c_void) {
    let data = &*(ud as *const ClosureData);
    let at = &data.sig.how.at;
    let mut arg = |i: usize, k: Kind| exec::read(*args.add(at[i]) as usize, width_type(k.bytes()));
    enter(data.program, data.idx, &data.sig, &mut arg, ret as *mut u8);
}
