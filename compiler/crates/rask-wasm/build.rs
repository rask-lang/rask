// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Reserves the playground's stack.
//!
//! wasm-ld's default is 1 MiB. The interpreter spends about 1 KiB of its own
//! stack per Rask call, so the main fiber gets what a native main thread gets.
//! Spawned tasks get their own stacks from the runtime (`runtime/wasm/fiber.c`).

const STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm64") {
        println!("cargo:rustc-link-arg=-zstack-size={STACK_BYTES}");
    }
}
