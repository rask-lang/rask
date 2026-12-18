// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The C runtime, compiled into the compiler (build.rs).
//!
//! A program run in-process calls the same runtime functions a native one
//! links. This crate supplies what a compiled program would otherwise
//! define for the runtime: `rask_main`, `rask_const_free` and the table of
//! origin files. The first two call back into whoever runs the program
//! (`set_entry`).

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/symbols.rs"));

#[cfg(any(target_arch = "wasm64", test))]
mod float_text;
#[cfg(target_arch = "wasm64")]
mod wasm;
#[cfg(target_arch = "wasm64")]
pub use wasm::{set_switch_hook, take_output, Written};

/// The address of runtime function `name`, when `rask_runtime.h` declares it.
pub fn symbol(name: &str) -> Option<*const c_void> {
    static TABLE: OnceLock<HashMap<&'static str, usize>> = OnceLock::new();
    TABLE
        .get_or_init(|| FUNCTIONS.iter().map(|(n, f)| (*n, *f as usize)).collect())
        .get(name)
        .map(|&a| a as *const c_void)
}

extern "C" {
    fn rask_sys_stack_limit_addr() -> *mut *mut c_char;
    fn rask_sys_preempt_addr() -> *mut i32;
}

/// The address of runtime data `name` that compiled code reads directly.
/// `rask_stack_limit` is thread-local, so its address is the calling
/// thread's: ask again on every access.
pub fn data_symbol(name: &str) -> Option<*mut c_void> {
    // SAFETY: both return the address of a variable the runtime defines.
    unsafe {
        match name {
            "rask_stack_limit" => Some(rask_sys_stack_limit_addr() as *mut c_void),
            "rask_preempt_requested" => Some(rask_sys_preempt_addr() as *mut c_void),
            _ => None,
        }
    }
}

/// What the runtime's `main` calls into: the program's body and the free of
/// its module constants, each handed `ctx`.
#[derive(Clone, Copy)]
pub struct Entry {
    pub main: extern "C" fn(*mut c_void),
    pub const_free: extern "C" fn(*mut c_void),
    pub ctx: *mut c_void,
}

static ENTRY_MAIN: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ENTRY_CONST_FREE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ENTRY_CTX: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Point `rask_main` and `rask_const_free` at `entry`.
pub fn set_entry(entry: Entry) {
    ENTRY_MAIN.store(entry.main as *mut c_void, Ordering::SeqCst);
    ENTRY_CONST_FREE.store(entry.const_free as *mut c_void, Ordering::SeqCst);
    ENTRY_CTX.store(entry.ctx, Ordering::SeqCst);
}

fn call_entry(slot: &AtomicPtr<c_void>) {
    let f = slot.load(Ordering::SeqCst);
    if f.is_null() {
        return;
    }
    // SAFETY: only `set_entry` stores here, from an `extern "C" fn(*mut c_void)`.
    let f: extern "C" fn(*mut c_void) = unsafe { std::mem::transmute(f) };
    f(ENTRY_CTX.load(Ordering::SeqCst));
}

#[no_mangle]
pub extern "C" fn rask_main() {
    call_entry(&ENTRY_MAIN);
}

#[no_mangle]
pub extern "C" fn rask_const_free() {
    call_entry(&ENTRY_CONST_FREE);
}

/// The origin files a panic location names by id (`runtime.c`), set by
/// `set_origin_files`.
#[no_mangle]
pub static mut rask_origin_files_ptr: *const *const c_char = std::ptr::null();
#[no_mangle]
pub static mut rask_origin_file_count: u64 = 0;

/// Name the origin files: `count` file-name pointers at `table`.
///
/// # Safety
/// The table must outlive every program run after this, and no program may be
/// running.
pub unsafe fn set_origin_files(table: *const *const c_char, count: u64) {
    rask_origin_files_ptr = table;
    rask_origin_file_count = count;
}

#[cfg(not(target_arch = "wasm64"))]
extern "C" {
    fn rask_runtime_main(argc: c_int, argv: *const *const c_char) -> c_int;
}
#[cfg(target_arch = "wasm64")]
use wasm::run_main as rask_runtime_main;

/// Run the runtime's `main` with `argv`: it sets the process up, calls
/// `rask_main`, waits for detached tasks, frees the module constants and
/// returns the exit status. A panic or `exit` ends the process; in the
/// playground build it ends only the run, and this returns its status.
///
/// # Safety
/// Once per process, with `set_entry` called first.
pub unsafe fn run_main(argv: &[*const c_char]) -> c_int {
    let mut v = argv.to_vec();
    v.push(std::ptr::null());
    rask_runtime_main(argv.len() as c_int, v.as_ptr())
}

/// Give every stack the runtime starts for Rask code — threads and task
/// fibers — `k` times its usual size.
///
/// # Safety
/// Before the runtime starts any thread or task.
pub unsafe fn set_stack_scale(k: usize) {
    let set = symbol("rask_stack_scale_set").expect("rask_runtime.h declares rask_stack_scale_set");
    let set: unsafe extern "C" fn(usize) = std::mem::transmute(set);
    set(k);
}

/// The runtime's allocator (`RaskAllocator` in `rask_runtime.h`): every
/// `rask_alloc`, `rask_realloc` and `rask_free` goes through it.
#[repr(C)]
pub struct Allocator {
    pub alloc: extern "C" fn(size: i64, ctx: *mut c_void) -> *mut c_void,
    pub realloc: extern "C" fn(ptr: *mut c_void, old_size: i64, new_size: i64, ctx: *mut c_void) -> *mut c_void,
    pub free: extern "C" fn(ptr: *mut c_void, ctx: *mut c_void),
    pub alloc_aligned: extern "C" fn(size: i64, align: i64, ctx: *mut c_void) -> *mut c_void,
    pub live_blocks: extern "C" fn(bytes: *mut i64, ctx: *mut c_void) -> i64,
    pub report_leaks: extern "C" fn(ctx: *mut c_void),
    pub ctx: *mut c_void,
}

/// Route the runtime's allocations through `a` from here on.
///
/// # Safety
/// Before any other thread runs runtime code. A block allocated before this
/// reaches `a.free` and `a.realloc` too, which must hand it to libc.
pub unsafe fn set_allocator(a: &Allocator) {
    // `symbols.rs` declares every runtime function without its parameters.
    let set = symbol("rask_allocator_set").expect("rask_runtime.h declares rask_allocator_set");
    let set: unsafe extern "C" fn(*const Allocator) = std::mem::transmute(set);
    set(a);
}
