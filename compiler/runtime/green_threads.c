// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// The green scheduler's entry points, backed by OS threads.
//
// `green.c` needs an I/O engine and the only two are epoll and io_uring, so
// there is no green scheduler off Linux. Codegen emitted calls into it anyway,
// so `spawn(|| { … })` on macOS failed at link with a wall of runtime
// internals — "Undefined symbols: _rask_green_spawn, referenced from
// _rask_main" — for a program that wrote no C (#1180).
//
// One OS thread per task is what Phase A concurrency is (conc.strategy/A1), and
// `thread.c` already builds everywhere, so the green names are given bodies in
// terms of it. A task runs on its own thread, and every wait blocks it. The
// observable difference from Linux is that tasks don't multiplex onto a
// worker pool: one spawn is one thread.
//
// This whole file is empty on a build that has the real scheduler.

#include "rask_runtime.h"
#include "sim.h"

#if !RASK_HAS_GREEN

#include <sched.h>
#include <errno.h>
#include <poll.h>
#include <sys/socket.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

// ─── Scheduler lifecycle ───────────────────────────────────
//
// `using Multitasking(n)` brackets its block with these. There is no scheduler
// to start and no workers to size — a task is a thread that lives as long as it
// runs — so init has nothing to do.
//
// Shutdown does: the block waits for its tasks before it exits
// (conc.async/C4), which is what makes a task that hangs or panics fail the
// test that spawned it. A no-op here left `task x done` printing after the test
// had finished, which is the failure the rule exists to prevent.
// `rask_await_detached_tasks` is the same wait `main` does at process exit
// (ctrl.panic/O4) and is safe to run again.

void rask_runtime_init(int64_t worker_count) {
    // There is no scheduler to start, but the worker count still means
    // something: how many tasks may run at once (#1111). `thread.c` holds the
    // count, because every task body funnels through it.
    rask_scope_enter();
    rask_task_slots_install(worker_count);
}

void rask_runtime_shutdown(void) {
    rask_await_detached_tasks();
    rask_task_slots_clear();
    rask_scope_leave();
}

// ─── Spawning ──────────────────────────────────────────────

// A closure runs once, and that is exactly what `rask_closure_spawn` does — including freeing the
// closure allocation and carrying `result_owned`, which is how a task's boxed
// return value survives the join.
RaskTask *rask_green_closure_spawn(void *closure_ptr, RaskTaskFn entry, int64_t result_owned) {
    return rask_closure_spawn(closure_ptr, entry, result_owned);
}

// ─── Fiber waits ────────────────────────────────────────────
//
// sim.h asks these whether a wait is on a green fiber. Here no task is: each
// one owns a thread, and every wait is the pthread one.

int rask_fiber_active(void) { return 0; }
void rask_fiber_notify(const void *key, int all) { (void)key; (void)all; }
void rask_fiber_cond_wait(pthread_cond_t *c, pthread_mutex_t *m, const char *what) {
    (void)what;
    pthread_cond_wait(c, m);
}
void rask_fiber_mutex_lock(pthread_mutex_t *m, const char *what) {
    (void)what;
    pthread_mutex_lock(m);
}
void rask_fiber_rwlock_rdlock(pthread_rwlock_t *l, const char *what) {
    (void)what;
    pthread_rwlock_rdlock(l);
}
void rask_fiber_rwlock_wrlock(pthread_rwlock_t *l, const char *what) {
    (void)what;
    pthread_rwlock_wrlock(l);
}
int rask_fiber_sleep_ns(int64_t ns) { return rask_sleep_ns(ns) != 0; }
// Only called on a fiber, and nothing here is one.
void rask_fiber_park(const void *key, const char *what) {
    (void)key;
    (void)what;
    abort();
}

// No scheduler, so no per-thread state of its own for sim to carry.
size_t rask_green_thread_tls_size(void) { return 0; }
void rask_green_thread_tls_swap(void *blob) { (void)blob; }

#ifdef RASK_SIM
size_t rask_green_describe_waits(char *buf, size_t cap) {
    (void)buf;
    (void)cap;
    return 0;
}
#endif

// No fibers to park, so waiting on a socket blocks the thread.
int rask_io_wait(int64_t fd, int64_t want_write) {
    return rask_thread_io_wait(fd, want_write);
}

// No green scheduler, so no fiber to take off the CPU: a task is an OS thread
// holding a worker slot, and preempting it means handing the slot over
// (thread.c). A task waiting for a slot raises the flag.
//
// Holding a lock is no reason to wait: a task that then blocks on the lock
// gives its slot back while it waits, so the owner gets one to finish in.
int32_t rask_preempt_requested;
#ifdef __wasm__
// In the browser every task is a fiber on one thread (runtime/wasm/fiber.c),
// so a task that never blocks keeps the others off the CPU: a loop polling
// an Atomic another task sets would spin forever. Yield after a fixed number
// of safe points; counting them rather than reading the clock keeps the
// interleaving the same from run to run.
#define WASM_YIELD_EVERY 4096
static int64_t wasm_points;
#endif
void rask_preempt_point(void) {
    if (rask_preempt_unsafe()) return;
    rask_task_slot_preempt();
#ifdef __wasm__
    if (++wasm_points % WASM_YIELD_EVERY == 0) sched_yield();
#endif
}

#endif // !RASK_HAS_GREEN
