// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! In the playground build every Rask thread is a fiber on the one wasm
//! thread (`runtime/wasm/fiber.c`), so Rust's thread-locals are shared by all
//! of them. The interpreter keeps per-thread state in three (its C calls in
//! progress, its call stack, the comptime run); the runtime tells it each
//! time it switches fibers, and the state of the fiber leaving is put aside
//! until that fiber runs again.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::{ct, ffi, track, Trap};

struct Saved {
    ffi: (usize, Option<Trap>),
    calls: Vec<(u32, u32)>,
    ct: *const ct::State,
}

thread_local! {
    static PARKED: RefCell<HashMap<i64, Saved>> = RefCell::new(HashMap::new());
}

extern "C" fn switch(from: i64, to: i64) {
    let leaving = Saved { ffi: ffi::take_state(), calls: track::take_state(), ct: ct::take_state() };
    PARKED.with(|p| {
        let mut p = p.borrow_mut();
        p.insert(from, leaving);
        // A fiber running for the first time has nothing parked.
        if let Some(s) = p.remove(&to) {
            ffi::put_state(s.ffi);
            track::put_state(s.calls);
            ct::put_state(s.ct);
        }
    });
}

pub(crate) fn install() {
    PARKED.with(|p| p.borrow_mut().clear());
    rask_runtime_sys::set_switch_hook(switch);
}
