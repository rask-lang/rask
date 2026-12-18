// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Reserves the playground's stack.
//!
//! The interpreter recurses once per Rask call, on two stacks: the engine's
//! own call stack, which wasm can't see or measure, and this shadow stack in
//! linear memory, which the Rask stack check guards. Chromium's engine stack
//! runs out after about 1650 Rask calls; the shadow stack takes about 2 KiB
//! per call. So the shadow stack is sized for about 1200 calls plus the
//! guard's reserve: deep recursion then stops with Rask's own stack-overflow
//! panic, with ensures run and output kept, instead of an engine trap.
//! Spawned tasks get the same size from the runtime (`runtime/wasm/fiber.c`).

const STACK_BYTES: usize = (2560 + 256) * 1024;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm64") {
        println!("cargo:rustc-link-arg=-zstack-size={STACK_BYTES}");
    }
}
