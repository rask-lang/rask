// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Reserves the playground's stack.
//!
//! This is the shadow stack in linear memory that the main fiber's C code
//! runs on, and that the Rask stack check guards. The interpreter keeps Rask
//! frames on the heap and charges each the stack a native frame would take,
//! so 8 MiB, a native main thread's usual stack, gives a recursion native
//! depth. Spawned tasks get a native task's 1 MiB (`runtime/wasm/fiber.c`).

const STACK_BYTES: usize = 8 << 20;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm64") {
        println!("cargo:rustc-link-arg=-zstack-size={STACK_BYTES}");
    }
}
