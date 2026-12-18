// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Reading what a comptime run left in memory: the runtime's own accessors
//! for its strings and collections, so their layout stays the runtime's.
//!
//! Every function takes an address the caller read out of a loaded program's
//! data and vouches for: a live value of the named kind.

use std::ffi::c_void;

extern "C" {
    fn rask_string_len(s: *const c_void) -> i64;
    fn rask_string_ptr(s: *const c_void) -> *const u8;
    fn rask_vec_len(v: *const c_void) -> i64;
    fn rask_vec_as_ptr(v: *const c_void) -> i64;
    fn rask_vec_free(v: *mut c_void);
    fn rask_map_entries(m: *const c_void, voff: i64, stride: i64) -> *mut c_void;
    pub(crate) fn rask_string_from_bytes(out: *mut c_void, data: *const std::ffi::c_char, len: i64);
    pub(crate) fn rask_string_free(s: *const c_void);
}

/// The bytes of the string whose 16-byte header is at `header`.
///
/// # Safety
/// `header` is a live `RaskStr`, and the bytes are read before it changes.
pub unsafe fn string_bytes<'a>(header: usize) -> &'a [u8] {
    let len = rask_string_len(header as *const c_void) as usize;
    if len == 0 {
        return &[];
    }
    std::slice::from_raw_parts(rask_string_ptr(header as *const c_void), len)
}

/// The element buffer and length of the `RaskVec` at `vec`.
///
/// # Safety
/// `vec` is a live `RaskVec`.
pub unsafe fn vec_parts(vec: usize) -> (usize, usize) {
    let v = vec as *const c_void;
    (rask_vec_as_ptr(v) as usize, rask_vec_len(v) as usize)
}

/// Each entry of the `RaskMap` at `map` as a `(key, value)` tuple of
/// `stride` bytes with the value at `voff`, handed to `read` as one buffer
/// and entry count.
///
/// # Safety
/// `map` is a live `RaskMap` whose keys and values fit that tuple.
pub unsafe fn with_map_entries<R>(map: usize, voff: usize, stride: usize, read: impl FnOnce(usize, usize) -> R) -> R {
    let entries = rask_map_entries(map as *const c_void, voff as i64, stride as i64);
    let (ptr, len) = vec_parts(entries as usize);
    let out = read(ptr, len);
    rask_vec_free(entries);
    out
}
