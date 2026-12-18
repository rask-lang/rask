# The runtime in the browser

The playground runs `rask-miri` with this directory's C runtime, compiled to
WebAssembly. Three things are different from a native build, and this
directory holds them.

**wasm64, not wasm32.** Codegen lays out memory for a 64-bit target, and
`rask-miri` runs that layout over real memory. On wasm32 every pointer-sized
field would be the wrong size. Memory64 needs a recent Chrome or Firefox;
Safari doesn't have it yet.

**Its own libc.** No C library is built for wasm64: wasi-libc is wasm32 only,
and emscripten's needs its JS glue and runtime. What the runtime calls is
mostly string, memory, math and formatting, so `libc.c` and `include/` are
that subset, written for one thread with no
filesystem, sockets or processes. Calls for those fail with `errno` set, the
way they would on a machine without them. `sjlj.c` is `setjmp`/`longjmp` over
wasm exception handling, which panics need.

**Fibers instead of threads.** `fiber.c` implements the pthreads the runtime
uses as cooperative fibers on the browser's one thread. A task runs until it
blocks or yields, then the next runnable one runs. Each fiber has its own wasm
stack, and only the host can switch stacks, through JSPI (the page's side is
`docs/playground/rask.js`). Time is virtual: when nothing can run until a
deadline, the clock jumps to it. A `try_send`/`try_receive` that finds
nothing yields, so a loop polling a channel lets the sender run.

Building needs clang 19 or newer; older ones emit 32-bit table indices for
wasm64. `docs/playground/build-wasm.sh` uses zig's clang from the
`ziglang` Python package when `RASK_WASM_CC` isn't set.
