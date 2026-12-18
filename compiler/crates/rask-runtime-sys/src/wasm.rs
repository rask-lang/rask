// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! What `runtime/wasm/libc.c` leaves to Rust in the playground build: the
//! allocator, where output goes, and float text in both directions. Rust's
//! core already does exact float formatting and parsing, so the C side keeps
//! none of its own.

use std::alloc::{self, Layout};
use std::ffi::{c_char, c_int, c_void};
use std::sync::Mutex;

use crate::float_text::{float_prefix, fmt_float};

// ─── Allocator ─────────────────────────────────────────────

// Each block is preceded by a header holding its size and alignment, which
// `free` and `realloc` need to rebuild the Layout. The header is as wide as
// the alignment so the block stays aligned.
const HEADER: usize = 16;

fn header(align: usize) -> usize {
    align.max(HEADER)
}

unsafe fn allocate(size: usize, align: usize, zeroed: bool) -> *mut c_void {
    let align = align.max(HEADER);
    let h = header(align);
    let Some(total) = size.checked_add(h) else { return std::ptr::null_mut() };
    let Ok(layout) = Layout::from_size_align(total, align) else { return std::ptr::null_mut() };
    let base = if zeroed { alloc::alloc_zeroed(layout) } else { alloc::alloc(layout) };
    if base.is_null() {
        return std::ptr::null_mut();
    }
    let p = base.add(h);
    (p.sub(16) as *mut usize).write(size);
    (p.sub(8) as *mut usize).write(align);
    p as *mut c_void
}

unsafe fn block(p: *mut c_void) -> (*mut u8, Layout, usize) {
    let p = p as *mut u8;
    let size = (p.sub(16) as *const usize).read();
    let align = (p.sub(8) as *const usize).read();
    let h = header(align);
    (p.sub(h), Layout::from_size_align_unchecked(size + h, align), size)
}

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    allocate(size, HEADER, false)
}

#[no_mangle]
pub unsafe extern "C" fn calloc(n: usize, size: usize) -> *mut c_void {
    match n.checked_mul(size) {
        Some(total) => allocate(total, HEADER, true),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    let (base, layout, _) = block(p);
    alloc::dealloc(base, layout);
}

#[no_mangle]
pub unsafe extern "C" fn realloc(p: *mut c_void, size: usize) -> *mut c_void {
    if p.is_null() {
        return malloc(size);
    }
    let (base, layout, old) = block(p);
    let h = layout.size() - old;
    let Some(total) = size.checked_add(h) else { return std::ptr::null_mut() };
    let nb = alloc::realloc(base, layout, total);
    if nb.is_null() {
        return std::ptr::null_mut();
    }
    let np = nb.add(h);
    (np.sub(16) as *mut usize).write(size);
    np as *mut c_void
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(out: *mut *mut c_void, align: usize, size: usize) -> c_int {
    const EINVAL: c_int = 22;
    const ENOMEM: c_int = 12;
    if !align.is_power_of_two() || align % std::mem::size_of::<usize>() != 0 {
        return EINVAL;
    }
    let p = allocate(size, align, false);
    if p.is_null() {
        return ENOMEM;
    }
    *out = p;
    0
}

// ─── Output ────────────────────────────────────────────────

// stdout and stderr land in one stream, in the order written, as a terminal
// would show them. Each run of writes remembers which of the two it went to,
// so the page can set stderr apart.
static OUTPUT: Mutex<Vec<Written>> = Mutex::new(Vec::new());

/// Consecutive writes to one stream.
pub struct Written {
    pub stderr: bool,
    pub bytes: Vec<u8>,
}

#[no_mangle]
pub unsafe extern "C" fn rask_wasm_write(fd: c_int, p: *const c_char, n: usize) {
    if n == 0 {
        return;
    }
    let bytes = std::slice::from_raw_parts(p as *const u8, n);
    let stderr = fd == 2;
    let mut output = OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    match output.last_mut() {
        Some(last) if last.stderr == stderr => last.bytes.extend_from_slice(bytes),
        _ => output.push(Written { stderr, bytes: bytes.to_vec() }),
    }
}

/// Everything the runtime wrote since the last call.
pub fn take_output() -> Vec<Written> {
    std::mem::take(&mut *OUTPUT.lock().unwrap_or_else(|e| e.into_inner()))
}

// ─── Exit and fibers (fiber.c) ─────────────────────────────

extern "C" {
    fn rask_wasm_run_main(argc: c_int, argv: *const *const c_char) -> c_int;
    fn rask_wasm_set_switch_hook(hook: extern "C" fn(from: i64, to: i64));
}

pub(crate) unsafe fn run_main(argc: c_int, argv: *const *const c_char) -> c_int {
    rask_wasm_run_main(argc, argv)
}

/// Call `hook(from, to)` each time the runtime moves from one task fiber to
/// another, before the switch. Ids are the runtime's task ids; the main fiber
/// is 0. Anything Rust keeps per thread is shared by every fiber here, so
/// whoever keeps such state saves and restores it in the hook.
pub fn set_switch_hook(hook: extern "C" fn(from: i64, to: i64)) {
    // SAFETY: fiber.c only stores the pointer.
    unsafe { rask_wasm_set_switch_hook(hook) }
}

// ─── Float text ────────────────────────────────────────────

/// printf's `%e %f %g %a` (and capitals) of a finite, non-negative `v`.
/// `prec` < 0 means none was written. Writes at most `cap` bytes to `out` and
/// returns how many.
#[no_mangle]
pub unsafe extern "C" fn rask_wasm_fmt_float(out: *mut c_char, cap: usize, v: f64, conv: c_int, prec: c_int, alt: c_int) -> usize {
    let conv = conv as u8;
    let prec = if prec < 0 { None } else { Some(prec as usize) };
    let mut text = fmt_float(v, conv.to_ascii_lowercase(), prec, alt != 0);
    if conv.is_ascii_uppercase() {
        text.make_ascii_uppercase();
    }
    let n = text.len().min(cap);
    std::ptr::copy_nonoverlapping(text.as_ptr(), out as *mut u8, n);
    n
}

/// `strtod`: the longest prefix of `s` (after white space) that is a decimal
/// float, `inf`, `infinity` or `nan`. `*end` is set past it, or to `s` when
/// there is none. Out of range sets `ERANGE`, as C does.
#[no_mangle]
pub unsafe extern "C" fn rask_wasm_strtod(s: *const c_char, end: *mut *mut c_char) -> f64 {
    parse_prefix::<f64>(s, end)
}

#[no_mangle]
pub unsafe extern "C" fn rask_wasm_strtof(s: *const c_char, end: *mut *mut c_char) -> f32 {
    parse_prefix::<f32>(s, end)
}

trait Float: std::str::FromStr + Copy {
    const ZERO: Self;
    fn is_infinite(self) -> bool;
    fn is_zero(self) -> bool;
}

impl Float for f64 {
    const ZERO: f64 = 0.0;
    fn is_infinite(self) -> bool {
        f64::is_infinite(self)
    }
    fn is_zero(self) -> bool {
        self == 0.0
    }
}

impl Float for f32 {
    const ZERO: f32 = 0.0;
    fn is_infinite(self) -> bool {
        f32::is_infinite(self)
    }
    fn is_zero(self) -> bool {
        self == 0.0
    }
}

extern "C" {
    fn __errno_location() -> *mut c_int;
}

unsafe fn parse_prefix<F: Float>(s: *const c_char, end: *mut *mut c_char) -> F {
    let text = std::ffi::CStr::from_ptr(s).to_bytes();
    let (start, len, nonzero) = float_prefix(text);
    if !end.is_null() {
        *end = s.add(if len == 0 { 0 } else { start + len }) as *mut c_char;
    }
    if len == 0 {
        return F::ZERO;
    }
    let word = std::str::from_utf8_unchecked(&text[start..start + len]);
    let Ok(v) = word.parse::<F>() else { return F::ZERO };
    let finite_text = word.bytes().any(|b| b.is_ascii_digit());
    if (finite_text && v.is_infinite()) || (nonzero && v.is_zero()) {
        const ERANGE: c_int = 34;
        *__errno_location() = ERANGE;
    }
    v
}
