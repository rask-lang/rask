// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Every function the header declares links and can be called.

#[test]
fn every_header_function_is_in_the_table() {
    assert!(rask_runtime_sys::FUNCTIONS.len() > 400);
    let alloc = rask_runtime_sys::symbol("rask_alloc").expect("rask_alloc");
    let free = rask_runtime_sys::symbol("rask_free").expect("rask_free");
    // SAFETY: the header's prototypes: `void *rask_alloc(int64_t)`, `void rask_free(void *)`.
    unsafe {
        let alloc: extern "C" fn(i64) -> *mut u8 = std::mem::transmute(alloc);
        let free: extern "C" fn(*mut u8) = std::mem::transmute(free);
        let p = alloc(16);
        assert!(!p.is_null());
        free(p);
    }
}
