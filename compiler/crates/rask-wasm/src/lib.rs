// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The browser playground: the compiler and `rask-miri` built for wasm64,
//! running programs against the same C runtime a native build links.
//!
//! The page talks to it through plain exports, not a bindings generator: it
//! writes the source into the buffer `rask_input` hands back, calls one of
//! `rask_run`, `rask_test`, `rask_bench`, `rask_check` or `rask_version`, and
//! reads the answer from `rask_result`/`rask_result_len`. Every call gets a
//! fresh instance (`docs/playground/rask.js`), so nothing one program left
//! behind (a module constant, a task, a trap halfway through a destructor) is
//! there for the next.
//!
//! Everything returned on the failure channel is HTML: diagnostics carry
//! `<span>`s for their colours, and the page inserts it with `innerHTML`.

mod text;

#[cfg(target_arch = "wasm64")]
mod exports;

pub use text::{ansi_to_html, bench_report, escape_html, test_report, TestReport};
