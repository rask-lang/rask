// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! How much machine stack the checker spends per level of a nested expression.
//!
//! `cargo test` in a debug build gives every local of a function its own stack
//! slot, so the size of a recursive function's frame is the sum of all its
//! arms. `infer_expr_kind` held 2,000 lines of them and its frame came to
//! 61 KB; the derived `hash` of a 15-field struct is a 30-deep chain of calls
//! and operators, and checking it ran a 2 MB test thread out of stack (#2090).
//!
//! A release build never shows it, which is why this runs on a smaller stack
//! than a test thread gets and only fails in a debug build, where
//! `cargo test -p rask-compiler` is the way to see it.

use rask_compiler::{check_source, CfgConfig, CompilerConfig};

#[test]
fn a_long_method_chain_checks_on_a_small_stack() {
    // 30 calls deep, as deep as the derived hash of the manifest loader: each is a level of `infer_expr_kind` and `check_method_call`.
    let chain = ".wrapping_mul(3)".repeat(30);
    let src = format!("func main() {{\n    let seed: u64 = 7\n    let h = seed{chain}\n    println(\"{{h}}\")\n}}\n");

    // 1 MB, half of what a test thread gets: the old frames (76 KB a level) would
    // overflow it after 14 levels.
    let outcome = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let config = CompilerConfig::new(CfgConfig::from_host("debug", vec![]));
            let out = check_source("chain.rk", &src, &config);
            (out.succeeded(), format!("{:?}", out.diagnostics))
        })
        .expect("spawn")
        .join()
        .expect("the checker overflowed its stack");
    assert!(outcome.0, "a method chain should check: {}", outcome.1);
}
