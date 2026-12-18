// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The C library calls the interpreter makes for itself. Natively they are
//! libc's; in the playground build (wasm64) they are the runtime's own
//! (`runtime/wasm/libc.c`), where stderr goes to the page and `exit` ends
//! the run, not the process. Rust's `eprintln!` and `process::exit` do
//! neither there, so the interpreter's own messages go through here.

use std::ffi::{c_char, c_int, c_void};

extern "C" {
    pub(crate) fn malloc(size: usize) -> *mut c_void;
    pub(crate) fn realloc(p: *mut c_void, size: usize) -> *mut c_void;
    pub(crate) fn posix_memalign(out: *mut *mut c_void, align: usize, size: usize) -> c_int;
    pub(crate) fn free(p: *mut c_void);
    pub(crate) fn strdup(s: *const c_char) -> *mut c_char;
    /// `FILE *` is opaque here; only `fflush(NULL)` is used.
    pub(crate) fn fflush(f: *mut c_void) -> c_int;
    pub(crate) fn raise(sig: c_int) -> c_int;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn exit(code: c_int) -> !;
    fn abort() -> !;
}

#[cfg(not(target_arch = "wasm64"))]
pub(crate) use libc::{SIGFPE, SIGILL, SIGSEGV};
// runtime/wasm/include/signal.h
#[cfg(target_arch = "wasm64")]
pub(crate) const SIGILL: c_int = 4;
#[cfg(target_arch = "wasm64")]
pub(crate) const SIGFPE: c_int = 8;
#[cfg(target_arch = "wasm64")]
pub(crate) const SIGSEGV: c_int = 11;

/// Write `text` to C's stderr, after flushing C's stdout so what the program
/// printed stays ahead of it.
pub(crate) fn eprint(text: &str) {
    // SAFETY: plain writes of a live buffer.
    unsafe {
        fflush(std::ptr::null_mut());
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            let n = write(2, rest.as_ptr() as *const c_void, rest.len());
            if n <= 0 {
                break;
            }
            rest = &rest[n as usize..];
        }
    }
}

/// End the program with `code`, running C's exit hooks.
pub(crate) fn exit_with(code: i32) -> ! {
    // SAFETY: C's exit.
    unsafe { exit(code) }
}

pub(crate) fn abort_now() -> ! {
    // SAFETY: C's abort.
    unsafe { abort() }
}
