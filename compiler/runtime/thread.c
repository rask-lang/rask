// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Phase A thread primitives (conc.strategy/A1).
//
// One OS thread per spawn. Panics in spawned tasks are caught via
// setjmp/longjmp and propagated as JoinError on join.
//
// Every spawn form — a green task, a thread, a pooled job — records how it
// ended in a `RaskTask`, and the `Handle<T>` user code holds is a reference to
// one (conc.async/H5). So join, detach and cancel are written once, here.
//
//   spawn → [running] → join/detach/cancel → [consumed]
//
// A task is refcounted: one ref for the handle, one for whatever runs the
// body. Last one to drop frees it.

#include "rask_runtime.h"
#include "sim.h"

#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <pthread.h>
#include <stdatomic.h>
#include <setjmp.h>
#include <unistd.h>
#include <poll.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>

// ─── Internal declarations from panic.c ────────────────────

extern jmp_buf *rask_panic_jmpbuf(void);
extern void     rask_panic_activate(void);
extern char    *rask_panic_take_message(void);
extern int64_t  rask_next_task_id(void);
extern int64_t  rask_panic_task_id(void);
extern void     rask_panic_set_task_id(int64_t id);

// ─── The task record ───────────────────────────────────────

#define RASK_TASK_RUNNING   0
#define RASK_TASK_OK        1
#define RASK_TASK_PANICKED  2

struct RaskTask {
    atomic_int   refcount;
    atomic_int   status;
    atomic_int   cancel_flag;
    char        *panic_msg;     // set on panic, owned by the task
    int64_t      result;        // task body's return value, read by join
    // Non-zero when `result` is a heap box this task owns rather than a plain
    // value — a payload wider than a machine word, or one that comes back in a
    // float register. Freed here when no join ever came for it (#963).
    int64_t      result_owned;
    // The closure allocation the task body runs out of. The task owns it for
    // the same reason it owns `result_owned` above: it is the only party
    // present at every ending. The body used to free it on the line after its
    // own call, which a panicking body longjmps past (#1223).
    void        *closure_base;

    // A `Thread.spawn` thread is the task's own and has to be joined or
    // detached along with it. A green task and a pooled job run on a thread
    // that outlives them.
    int          own_thread;
    pthread_t    thread;

    // `done_cond` is signalled when `status` leaves RUNNING, under
    // `report_lock`. The lock also guards `detached` and the decision to
    // print an unjoined panic to stderr (O4).
    pthread_mutex_t report_lock;
    pthread_cond_t  done_cond;
    int             detached;
    int             counted_detached;  // in detached_outstanding

    int64_t      task_id;        // ctrl.panic/F1
    int64_t      test_run;       // the test that spawned it (test.c)

    // The task's place in the sim scheduler (sim.c), or NULL outside sim.
    void        *sim;

    // How to wake the body out of the wait it is in, so a cancel reaches a
    // task parked in a receive, a sleep or a socket (conc.async/CN3). Set and
    // cleared by the body around the wait; `waking` counts the cancellers
    // using it, and the body doesn't leave the wait until they're done. Two
    // can overlap when this task is being joined: its joiner's canceller
    // hands the cancel on while the joiner, finding itself cancelled, does too.
    pthread_mutex_t   wait_lock;
    pthread_cond_t    wait_idle;
    RaskCancelWake   *wake;
    int               waking;
    // A thread blocked in poll can't be woken through a condvar, so it polls
    // this pipe too. Made the first time one is needed.
    int               wake_pipe[2];

    // A pooled job that hasn't started yet, and what it would run. Whoever
    // claims it first runs it: the worker that dequeues it, or a joiner that
    // finds it still waiting (`rask_task_pool_claim`).
    atomic_int        pool_queued;
    RaskTaskFn        pool_func;
    void             *pool_env;
    // Its body runs on a pool worker, so a join it makes from there may run
    // a job itself rather than hold the worker idle.
    int               on_pool;
};

// A thread blocking in the runtime says so, for the green scheduler's deadlock
// check (defined at the end of this file).
void rask_thread_wait_begin(const char *what);
void rask_thread_wait_end(void);

// What `cancelled()` reads: the task whose body this thread is running.
static __thread RaskTask *current_task;

// O4: detached tasks still running. A detached task's panic *must* reach
// stderr, and a task racing process exit doesn't satisfy that — the report just
// vanishes, which is the failure O4 exists to prevent. `main` waits for this to
// reach zero before returning (rask_await_detached_tasks).
static atomic_int detached_outstanding;

RaskTask *rask_task_new(void) {
    RaskTask *t = (RaskTask *)rask_alloc(sizeof(RaskTask));
    // Assigned whole rather than field by field, which is what stops a field
    // added later from being read as whatever the allocator left there. C99
    // zero-fills every member this literal doesn't name, so "nobody wrote a
    // line for it" means NULL and 0 instead of a pointer `rask_task_release`
    // would free. That is #1223: `closure_base` was added to this struct and
    // the pooled path never set it, so the release freed garbage and ran drop
    // glue on it.
    *t = (RaskTask){
        .task_id = rask_next_task_id(),
        .test_run = rask_test_run_here(),
        .wake_pipe = { -1, -1 },
    };
    atomic_init(&t->refcount, 2);  // handle + runner
    atomic_init(&t->status, RASK_TASK_RUNNING);
    atomic_init(&t->cancel_flag, 0);
    pthread_cond_init(&t->done_cond, NULL);
    pthread_mutex_init(&t->report_lock, NULL);
    pthread_mutex_init(&t->wait_lock, NULL);
    pthread_cond_init(&t->wait_idle, NULL);
    RASK_SIM_TRACE_TASK(rask_panic_task_id(), "spawn", t->task_id, NULL);
    return t;
}

// A closure bound to its task may not reach another one. The checker refuses
// a link, a `Local` box or a `@local` value a task block names; this catches
// the two it can't see: a block in a generic body whose `T` turned out to be
// one (checked as the task adopts the block), and a closure value the block
// captured, which carries what it captured out of sight (checked by lowering
// for each one).
void rask_closure_refuse_crossing(void *closure_base) {
    if (rask_closure_task_bound(closure_base)) {
        rask_panic("spawn: this task would hold a link, a `Local` box or a "
                   "`@local` value, and another task would then reach what "
                   "this one still can [mem.ownership/T2, conc.sync/SH7, "
                   "mem.resources/RL1]. Copy the values the task needs out "
                   "before spawning, or use a Mutex or Readers box");
    }
}

// A closure inside a value leaving for another task: an element of a
// container, a field, a channel message (#2221). Its type doesn't say what it
// captured, so the walk that carries the value over asks its header.
void rask_closure_refuse_carried(void *closure_base) {
    if (rask_closure_task_bound(closure_base)) {
        rask_panic("a closure that captured a link, a `Local` box or a `@local` "
                   "value is leaving for another task inside a value it was put in, "
                   "and that task would then reach what this one still can "
                   "[mem.ownership/T2, conc.sync/SH7, mem.resources/RL1]. Copy "
                   "the values the closure needs out before building it, or use a "
                   "Mutex or Readers box");
    }
}

// Set while `rask_task_spawn_borrowed` starts a task: its closure lives in
// the spawning frame, which outlives the task, so the task doesn't own it.
static __thread int tl_spawn_borrowed;

void rask_task_adopt_closure(RaskTask *t, void *closure_base, int64_t result_owned) {
    t->result_owned = result_owned;
    if (tl_spawn_borrowed) return;
    rask_closure_refuse_crossing(closure_base);
    t->closure_base = closure_base;
}

// A task that borrows its frame (conc.async/S5). Its closure points into the
// frame and lives there, so the task neither owns nor frees it. The frame
// can't unwind while the task may still be using it: a panic drains the
// held-access list before any frame goes, so the join is registered there,
// and the handle's own join takes it back off.
static void join_and_discard(int64_t h);

RaskTask *rask_task_spawn_borrowed(int64_t target, void *closure_ptr, int64_t result_owned,
                                   int8_t requires_pool) {
    tl_spawn_borrowed = 1;
    RaskTask *t;
    switch (target) {
        case 0:  t = rask_green_closure_spawn(closure_ptr, result_owned); break;
        case 1:  t = rask_thread_spawn(closure_ptr, result_owned); break;
        default: t = rask_threadpool_spawn(closure_ptr, result_owned, requires_pool); break;
    }
    tl_spawn_borrowed = 0;
    rask_access_push(join_and_discard, (int64_t)(intptr_t)t);
    return t;
}

int64_t rask_task_id(RaskTask *t) {
    return t->task_id;
}

void rask_task_set_current(RaskTask *t) {
    current_task = t;
}

int64_t rask_task_test_run(void) {
    return current_task ? current_task->test_run : -1;
}


void rask_task_release(RaskTask *t) {
    if (atomic_fetch_sub_explicit(&t->refcount, 1, memory_order_acq_rel) == 1) {
        // `strdup`'d by panic.c, so not ours to hand to `rask_free`.
        free(t->panic_msg);
        // The task body's closure allocation, whichever way the body ended.
        if (t->closure_base) rask_closure_free(t->closure_base);
        // Still set means nobody took it — a detached task whose value no
        // join ever came for.
        if (t->result_owned && t->result) rask_free((void *)(intptr_t)t->result);
        pthread_cond_destroy(&t->done_cond);
        pthread_mutex_destroy(&t->report_lock);
        pthread_mutex_destroy(&t->wait_lock);
        pthread_cond_destroy(&t->wait_idle);
        if (t->wake_pipe[0] >= 0) {
            close(t->wake_pipe[0]);
            close(t->wake_pipe[1]);
        }
        rask_free(t);
    }
}

// Record how the body ended and wake whoever waits for it. The one ending for
// every kind of task.
void rask_task_finish(RaskTask *t, int64_t result, char *panic_msg) {
    RASK_SIM_TRACE_TASK(t->task_id, panic_msg ? "panic" : "done", -1, panic_msg);
    pthread_mutex_lock(&t->report_lock);
    t->result = result;
    t->panic_msg = panic_msg;
    atomic_store_explicit(&t->status, panic_msg ? RASK_TASK_PANICKED : RASK_TASK_OK,
                          memory_order_release);
    // O4: already detached — no join is coming to read the message, so report
    // it now. F1: task id prefix, since a runtime task is what panicked.
    if (t->detached && t->panic_msg) {
        fprintf(stderr, "task %lld panic at %s\n", (long long)t->task_id, t->panic_msg);
        free(t->panic_msg);
        t->panic_msg = NULL;
    }
    // O4: done reporting either way, so `main` no longer has to wait for it.
    if (t->counted_detached) {
        t->counted_detached = 0;
        atomic_fetch_sub_explicit(&detached_outstanding, 1, memory_order_release);
#ifdef RASK_SIM
        rask_sim_notify(&detached_outstanding);
#endif
    }
    rask_task_cond_broadcast(&t->done_cond);
    pthread_mutex_unlock(&t->report_lock);
}

// ─── Thread entry point ────────────────────────────────────

typedef struct {
    RaskTaskFn  func;
    void       *env;
    RaskTask   *task;
    void      (*done)(void);   // after the body, however it ended; may be NULL
} TaskEntry;

// ─── Task slots ────────────────────────────────────────────
//
// `using Multitasking(workers: n)` bounds how many tasks run at once. Where
// there is a green scheduler that bound is its worker count; where there isn't,
// a task is an OS thread and nothing counted them — `workers: 2` with six
// spawns ran six bodies at once (#1111). So the scope installs a count here and
// a body waits for one of the slots.
//
// Installed only by `rask_runtime_init` in green_threads.c, which exists only
// on a build without the scheduler, so `slots_total` is 0 and all of this is
// inert otherwise. Inside such a scope the bound covers every task body,
// `Thread.spawn` and a pooled job included — they aren't Multitasking tasks and
// the green build wouldn't count them, which is the one place the two differ.

// A queue, not a count: each taker draws a ticket and runs when its ticket is
// among the first `slots_total` not yet finished. First come, first served, so
// a task that steps aside at a safe point (below) goes behind whoever was
// already waiting instead of racing them for the slot it just gave up.
static pthread_mutex_t slot_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t  slot_freed = PTHREAD_COND_INITIALIZER;
static int64_t         slots_total;   // 0 = no bound installed
static uint64_t        slot_next;     // tickets drawn
static uint64_t        slot_granted;  // tickets below this may run
static __thread int    slot_held;
// Safe points since the slot was taken, when, and how many this turn gets.
static __thread int64_t slot_points;
static __thread int64_t slot_since_ns;
static __thread int64_t slot_budget_points;

// This file's share of a task's thread-local state (rask_task_tls_swap).
typedef struct {
    RaskTask *current;
    int       slot_held;
    int64_t   slot_points;
    int64_t   slot_since_ns;
    int64_t   slot_budget_points;
} ThreadTls;

size_t rask_thread_tls_size(void) {
    return sizeof(ThreadTls);
}

void rask_thread_tls_swap(void *blob) {
    ThreadTls *t = (ThreadTls *)blob;
    ThreadTls live = { current_task, slot_held, slot_points, slot_since_ns, slot_budget_points };
    current_task = t->current;
    slot_held = t->slot_held;
    slot_points = t->slot_points;
    slot_since_ns = t->slot_since_ns;
    slot_budget_points = t->slot_budget_points;
    *t = live;
}

static int under_sim(void) {
#ifdef RASK_SIM
    return rask_sim_active();
#else
    return 0;
#endif
}

static int64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

// Someone is queued behind the running tasks. The flag codegen checks follows
// it, so a task holding a slot reaches `rask_task_slot_preempt` at its next
// safe point only while there is someone to hand the slot to.
static void slot_flag_update_locked(void) {
    int waiting = slots_total > 0 && slot_next > slot_granted;
    __atomic_store_n(&rask_preempt_requested, waiting, __ATOMIC_RELEASE);
}

// `n <= 0` is `using Multitasking` with no count, which the green scheduler
// reads as one worker per CPU. It used to install a single slot here, so a
// default scope on this path ran one task body at a time.
void rask_task_slots_install(int64_t n) {
    if (n <= 0) {
#ifdef RASK_SIM
        // The machine's CPU count can't be an input to a replay (determinism/D1),
        // so a default scope under sim has no bound at all.
        if (rask_sim_active()) return;
#endif
        n = (int64_t)sysconf(_SC_NPROCESSORS_ONLN);
        if (n <= 0) n = 1;
    }
    pthread_mutex_lock(&slot_lock);
    slots_total = n;
    slot_granted = slot_next + (uint64_t)n;
    slot_flag_update_locked();
    pthread_mutex_unlock(&slot_lock);
}

// ─── The one active `using Multitasking` (conc.async/C1) ───
//
// A second block entered while one is open is a panic, from wherever it is
// entered: a task that calls a function opening its own block lands here. Both
// scheduler builds start and stop through these two, so the answer is the same
// on either. Without it the inner block's shutdown waited for every task to
// finish, itself included, and the program hung.
static atomic_int scope_active;

void rask_scope_enter(void) {
    if (atomic_exchange(&scope_active, 1)) {
        rask_panic("nested `using Multitasking` blocks are not allowed\n"
                   "only one block may be active per process at a time");
    }
}

void rask_scope_leave(void) {
    atomic_store(&scope_active, 0);
}

// A panic in the body of a block skips the block's end: the cleanup that closes
// it runs on the way out of `return` and `try`, not on an unwind. A program's
// main task then ends the process, but the test runner survives it and starts
// the next test, which has to find the scheduler closed and not take its own
// first block for a nested one.
void rask_scope_close_if_open(void) {
    if (atomic_load(&scope_active)) {
        rask_runtime_shutdown();
    }
}

void rask_task_slots_clear(void) {
    pthread_mutex_lock(&slot_lock);
    slots_total = 0;
    slot_flag_update_locked();
    rask_task_cond_broadcast(&slot_freed);
    pthread_mutex_unlock(&slot_lock);
}

// The bound is observable — at most n bodies running — so sim keeps it too,
// and waiting for a slot is a scheduling point like any other wait.
static void slot_take(void) {
    pthread_mutex_lock(&slot_lock);
    if (slots_total == 0) {
        pthread_mutex_unlock(&slot_lock);
        return;
    }
    uint64_t ticket = slot_next++;
    slot_flag_update_locked();
    while (ticket >= slot_granted && slots_total != 0) {
        rask_task_cond_wait(&slot_freed, &slot_lock, "a free worker slot");
    }
    slot_flag_update_locked();
    pthread_mutex_unlock(&slot_lock);
    slot_held = 1;
    slot_points = 0;
    slot_since_ns = under_sim() ? 0 : monotonic_ns();
#ifdef RASK_SIM
    slot_budget_points = under_sim() ? rask_sim_preempt_budget() : 0;
#endif
}

// Returns 1 when a slot was given back.
static int slot_give(void) {
    if (!slot_held) return 0;
    slot_held = 0;
    pthread_mutex_lock(&slot_lock);
    slot_granted++;
    slot_flag_update_locked();
    // Every waiter checks its own ticket, so all of them hear it.
    rask_task_cond_broadcast(&slot_freed);
    pthread_mutex_unlock(&slot_lock);
    return 1;
}

// Preemption without a green scheduler (conc.runtime/P1). A task is a thread
// holding one of the slots, and one that computes without ever waiting kept it
// to the end: under `workers: 1` a task spinning on a flag another task sets
// never finished. Past its budget, with another task waiting, it gives its slot
// back at a safe point and queues for one again, behind the waiters.
//
// The budget is the green scheduler's 10 ms, except under sim, where it is a
// count of safe points drawn from the seed each turn: a replay can't depend on
// how fast the machine is, and different seeds step tasks aside at different
// places.
#define SLOT_BUDGET_NS     (10LL * 1000000LL)
#define SLOT_CLOCK_EVERY   256

void rask_task_slot_preempt(void) {
    if (!slot_held) return;
    slot_points++;
    if (under_sim()) {
        if (slot_points < slot_budget_points) return;
    } else {
        if (slot_points % SLOT_CLOCK_EVERY != 0) return;
        if (monotonic_ns() - slot_since_ns < SLOT_BUDGET_NS) return;
    }
    pthread_mutex_lock(&slot_lock);
    int waiting = slot_next > slot_granted;
    pthread_mutex_unlock(&slot_lock);
    if (!waiting) {
        slot_points = 0;
        slot_since_ns = under_sim() ? 0 : monotonic_ns();
        return;
    }
    slot_give();
    slot_take();
}

// A task that waits isn't running, so it gives its slot back for the length of
// the wait, the way a green fiber gives back its worker: `join`, a lock, a
// condition, a sleep, a socket (`rask_task_cond_wait` and friends in sim.h).
// Without it `workers: 1` couldn't run a task that another waits on, and a task
// stepped aside inside a lock would leave the next one blocked on that lock
// holding the only slot. Only a slot that was given up is taken back: the
// block's own body isn't a task and never held one, and taking one after its
// join starved a task of the only slot (#1346).
int  rask_task_slot_release(void) { return slot_give(); }
void rask_task_slot_retake(int released) { if (released) slot_take(); }

// Run one task body to completion and record how it ended. Shared by the
// one-thread-per-spawn path below and by the pool workers in threadpool.c,
// which run many of these back to back on the same thread. A green task runs
// its body in green.c, which has its own panic frame per fiber.
void rask_task_run_body(RaskTask *t, RaskTaskFn func, void *env) {
    slot_take();
    current_task = t;

    rask_panic_install();
    jmp_buf *jb = rask_panic_jmpbuf();
    rask_panic_set_task_id(t->task_id); // F1

    int64_t result = 0;
    char *panic_msg = NULL;
    if (setjmp(*jb) == 0) {
        rask_panic_activate();
        result = func(env);
    } else {
        // Returned via longjmp from rask_panic
        panic_msg = rask_panic_take_message();
    }
    rask_panic_set_task_id(0);
    rask_panic_remove();
    current_task = NULL;

    rask_task_finish(t, result, panic_msg);

    // Last, so a joiner waiting for this task's slot doesn't start before the
    // task has finished reporting.
    slot_give();
}

// The body and the runner's share of the task, on whatever runs it.
static void task_entry_run(TaskEntry *entry) {
    RaskTask *t = entry->task;
    RaskTaskFn func = entry->func;
    void *env = entry->env;
    void (*done)(void) = entry->done;
    rask_free(entry);
    rask_task_run_body(t, func, env);
    rask_task_release(t);
    if (done) done();
}

static void *task_thread_entry(void *arg) {
    rask_fp_reset();
    rask_stack_guard_thread_init();
    rask_outside_thread_start();
    task_entry_run((TaskEntry *)arg);
    rask_outside_thread_exit();
    rask_thread_end();
    return NULL;
}

#ifdef RASK_SIM
// Under sim a task is a fiber the seeded scheduler switches to (sim.c).
static void task_fiber_entry(void *arg) {
    task_entry_run((TaskEntry *)arg);
}
#endif

// ─── Threads ───────────────────────────────────────────────

static RaskTask *task_spawn_thread(RaskTaskFn func, void *env, void *closure_base,
                                   int64_t result_owned, void (*done)(void)) {
    RaskTask *t = rask_task_new();
    rask_task_adopt_closure(t, closure_base, result_owned);
    t->own_thread = 1;

    TaskEntry *entry = (TaskEntry *)rask_alloc(sizeof(TaskEntry));
    *entry = (TaskEntry){ .func = func, .env = env, .task = t, .done = done };

#ifdef RASK_SIM
    if (rask_sim_active()) {
        t->sim = rask_sim_task_spawn(t->task_id, task_fiber_entry, entry);
        RASK_SIM_POINT();
        return t;
    }
#endif
    int err = rask_thread_create(&t->thread, task_thread_entry, entry);
    if (err != 0) {
        rask_free(entry);
        // The closure was never run, and the caller still thinks it's theirs.
        t->closure_base = NULL;
        rask_task_release(t);
        rask_task_release(t); // drop both refs
        rask_panic_fmt("spawn failed: pthread_create returned %d", err);
    }
    RASK_SIM_POINT();
    return t;
}

// ─── Handle (conc.async/H1–H5) ─────────────────────────────

static RaskTask *handle_task(void *h, const char *op) {
    if (!h) rask_panic_fmt("%s on a consumed Handle", op);
    return (RaskTask *)h;
}

static void run_inline(RaskTask *t, RaskTaskFn func, void *env);
static void request_cancel(RaskTask *t);

// A cancelled task's join hands the cancel on to the task it joins
// (conc.async/CN6): what it waits for is part of its work. `request_cancel`
// knows this wake by its function and walks on to `w->a` itself, so a chain
// of joins doesn't cost the canceller a stack frame per task.
static void cancel_joined(RaskCancelWake *w) {
    request_cancel((RaskTask *)w->a);
}

// Wait for the body to finish. A green joiner parks rather than holding its
// worker; `rask_task_cond_wait` knows which it is.
static void wait_done(RaskTask *t) {
    // The join is a wait a cancel reaches, but it doesn't end it: the cancel
    // goes to the joined task, and the join waits on for that task to end.
    RaskCancelWake hand_on = { .wake = cancel_joined, .a = t };
    if (rask_cancel_wait_begin(&hand_on)) request_cancel(t);
    // A pool worker joining a pooled job nobody has started runs it here
    // rather than wait: a worker then only ever waits for a job another
    // thread is already running, which is what keeps a task that spawns and
    // joins inside a small pool from waiting on a job queued behind it. Any
    // other thread waits, so the pool never runs more jobs than it has
    // workers (conc.async/B6).
    if (current_task && current_task->on_pool && rask_task_pool_claim(t)) {
        t->on_pool = 1;
        run_inline(t, t->pool_func, t->pool_env);
    }
    // Read by the deadlock report while this waits, so it names the task.
    char what[48];
    snprintf(what, sizeof(what), "join(task %lld)", (long long)t->task_id);
    pthread_mutex_lock(&t->report_lock);
    while (atomic_load_explicit(&t->status, memory_order_acquire) == RASK_TASK_RUNNING) {
        rask_task_cond_wait(&t->done_cond, &t->report_lock, what);
    }
    pthread_mutex_unlock(&t->report_lock);
    if (t->own_thread) {
#ifdef RASK_SIM
        // A sim task is a fiber, with no thread to join; its stack goes back
        // when it finishes.
        if (t->sim) {
            rask_sim_task_join(t->sim);
        } else
#endif
        pthread_join(t->thread, NULL);
    }
    rask_cancel_wait_end();
}

// ─── Running a task in place ───────────────────────────────

typedef struct {
    RaskTaskFn func;
    void      *env;
    int64_t    result;
} InlineRun;

static void inline_body(void *a, void *b) {
    (void)b;
    InlineRun *run = (InlineRun *)a;
    run->result = run->func(run->env);
}

// Run a task's body on this thread, now, inside whatever this thread is
// already doing: a joiner that took its job back off the queue, or a
// `requires_pool: false` spawn with no pool. The task's panic is caught here
// and becomes its result, the same as on a worker; the task this thread was
// running stays current around it.
static void run_inline(RaskTask *t, RaskTaskFn func, void *env) {
    RaskTask *outer = current_task;
    int64_t outer_id = rask_panic_task_id();
    current_task = t;
    rask_panic_set_task_id(t->task_id);
    InlineRun run = { .func = func, .env = env, .result = 0 };
    RaskCaughtPanic *caught = rask_panic_catch(inline_body, &run, NULL);
    rask_panic_set_task_id(outer_id);
    current_task = outer;
    char *msg = NULL;
    if (caught) {
        msg = strdup(caught->message ? caught->message : "(unknown panic)");
        rask_panic_discard(caught);
    }
    rask_task_finish(t, run.result, msg);
}

void rask_task_mark_on_pool(RaskTask *t) {
    t->on_pool = 1;
}

void rask_task_pool_queue(RaskTask *t, RaskTaskFn func, void *env) {
    t->pool_func = func;
    t->pool_env = env;
    atomic_store_explicit(&t->pool_queued, 1, memory_order_release);
}

int rask_task_pool_claim(RaskTask *t) {
    int expected = 1;
    return atomic_compare_exchange_strong_explicit(
        &t->pool_queued, &expected, 0, memory_order_acq_rel, memory_order_acquire);
}

void rask_task_run_inline(RaskTask *t, RaskTaskFn func, void *env) {
    run_inline(t, func, env);
}

// Join, splitting "how it ended" from "what it produced". Folding both into one
// int64_t read a task returning -1 back as a panic. `*msg_out` is always left a
// valid string. Consumes the handle.
int64_t rask_handle_join(void *h, int64_t *value_out, RaskStr *msg_out) {
    RaskTask *t = handle_task(h, "join");
    // A task borrowing this frame registered its join for the panic path
    // (`rask_task_spawn_borrowed`); this is that join.
    rask_access_pop((int64_t)(intptr_t)h);
    wait_done(t);
    RASK_SIM_TRACE_TASK(rask_panic_task_id(), "join", t->task_id, NULL);

    int64_t outcome;
    if (atomic_load_explicit(&t->status, memory_order_acquire) == RASK_TASK_PANICKED) {
        rask_string_from(msg_out, t->panic_msg ? t->panic_msg : "");
        if (value_out) *value_out = 0;
        outcome = RASK_JOIN_PANICKED;
    } else {
        rask_string_new(msg_out);
        if (value_out) *value_out = t->result;
        // Ownership of a boxed result moves to the caller — clearing it stops
        // `rask_task_release` from freeing what the caller is about to read.
        t->result = 0;
        outcome = RASK_JOIN_OK;
    }
    rask_task_release(t);
    return outcome;
}

// Raise the cancel flag and wake the task if it's parked (CN3). If it is
// parked in a join, do the same for the task it joins, and on down (CN6).
static void request_cancel(RaskTask *t) {
    // The task reached through a join, kept alive by a ref of our own once
    // its joiner's wake is let go.
    RaskTask *held = NULL;
    while (t) {
        atomic_store_explicit(&t->cancel_flag, 1, memory_order_seq_cst);
        // Wake it if it's parked. The body registers its wake before it last
        // reads the flag, and this reads the wake after raising the flag, so
        // one of the two always sees the other.
        RaskTask *next = NULL;
        pthread_mutex_lock(&t->wait_lock);
        RaskCancelWake *w = t->wake;
        if (w && w->wake == cancel_joined) {
            // The joiner holds the joined task until its join ends, which it
            // can't while its wake is registered, so it is live here.
            next = (RaskTask *)w->a;
            atomic_fetch_add_explicit(&next->refcount, 1, memory_order_relaxed);
            w = NULL;
        } else if (w) {
            t->waking++;
        }
        pthread_mutex_unlock(&t->wait_lock);
        if (w) {
            w->wake(w);
            pthread_mutex_lock(&t->wait_lock);
            if (--t->waking == 0) rask_task_cond_broadcast(&t->wait_idle);
            pthread_mutex_unlock(&t->wait_lock);
        }
        if (held) rask_task_release(held);
        held = next;
        t = next;
    }
}

// CN1: raise the flag, then wait. What the body returned is the answer, even
// if it stopped early because it was asked to: it may be holding a value only
// the caller can consume (CN4).
int64_t rask_handle_cancel(void *h, int64_t *value_out, RaskStr *msg_out) {
    RaskTask *t = handle_task(h, "cancel");
    RASK_SIM_POINT();
    request_cancel(t);
    return rask_handle_join(h, value_out, msg_out);
}

// The panic path's join of a borrowing task (B5): cancel it, wait, and let the
// result go. Without the cancel, a task parked on a receive whose send the
// dying frame never reaches waits forever, and so does the unwind.
static void join_and_discard(int64_t h) {
    RaskTask *t = (RaskTask *)(intptr_t)h;
    request_cancel(t);
    wait_done(t);
    rask_task_release(t);
}

void rask_handle_detach(void *h) {
    RaskTask *t = handle_task(h, "detach");
    RASK_SIM_POINT();
    pthread_mutex_lock(&t->report_lock);
    t->detached = 1;
    int status = atomic_load_explicit(&t->status, memory_order_acquire);
    if (status == RASK_TASK_RUNNING) {
        atomic_fetch_add_explicit(&detached_outstanding, 1, memory_order_relaxed);
        t->counted_detached = 1;
    }
    // O4: the task may have already panicked and finished before detach()
    // ran — same "report now, nobody will join" rule applies.
    if (status == RASK_TASK_PANICKED && t->panic_msg) {
        fprintf(stderr, "task %lld panic at %s\n", (long long)t->task_id, t->panic_msg);
        free(t->panic_msg);
        t->panic_msg = NULL;
    }
    pthread_mutex_unlock(&t->report_lock);

    if (t->own_thread && !t->sim) pthread_detach(t->thread);
    rask_task_release(t);
}

int8_t rask_handle_cancelled(void) {
    RASK_SIM_POINT();
    RaskTask *t = current_task;
    if (!t) return 0;
    return atomic_load_explicit(&t->cancel_flag, memory_order_acquire) ? 1 : 0;
}

// ─── Waits a cancel ends (conc.async/CN3) ──────────────────
//
// A wait that a cancel should end registers how to wake it, then loops on its
// own condition and on `rask_cancel_requested()`. The waker lives on the
// waiter's stack, so `rask_cancel_wait_end` doesn't return while a canceller
// is still calling it.

int rask_cancel_requested(void) {
    RaskTask *t = current_task;
    return t && atomic_load_explicit(&t->cancel_flag, memory_order_seq_cst);
}

int rask_cancel_wait_begin(RaskCancelWake *w) {
    RaskTask *t = current_task;
    if (!t) return 0;
    pthread_mutex_lock(&t->wait_lock);
    t->wake = w;
    pthread_mutex_unlock(&t->wait_lock);
    return atomic_load_explicit(&t->cancel_flag, memory_order_seq_cst);
}

void rask_cancel_wait_end(void) {
    RaskTask *t = current_task;
    if (!t) return;
    pthread_mutex_lock(&t->wait_lock);
    while (t->waking) {
        rask_task_cond_wait(&t->wait_idle, &t->wait_lock, "a cancel to finish");
    }
    t->wake = NULL;
    pthread_mutex_unlock(&t->wait_lock);
}

// The waker for a condvar wait: `a` is the mutex, `b` the condvar.
static void wake_cond(RaskCancelWake *w) {
    pthread_mutex_lock((pthread_mutex_t *)w->a);
    rask_task_cond_broadcast((pthread_cond_t *)w->b);
    pthread_mutex_unlock((pthread_mutex_t *)w->a);
}

RaskCancelWake rask_cancel_wake_cond(void *m, void *c) {
    return (RaskCancelWake){ .wake = wake_cond, .a = m, .b = c };
}

// ─── A thread waiting on a socket ──────────────────────────

static void wake_pipe_write(RaskCancelWake *w) {
    char one = 1;
    ssize_t ignored = write((int)(intptr_t)w->a, &one, 1);
    (void)ignored;
}

int64_t rask_io_clock_ns(void) {
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_time_ns();
#endif
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

int64_t rask_io_deadline_after(int64_t limit_ns) {
    int64_t now = rask_io_clock_ns();
    return limit_ns > INT64_MAX - now ? 0 : now + limit_ns;
}

// How long poll may sleep before `deadline_ns`: -1 for ever, else whole
// milliseconds rounded up, so a wake never comes before the deadline and
// then waits again for a sliver.
static int poll_ms_until(int64_t deadline_ns) {
    if (deadline_ns == 0) return -1;
    int64_t left = deadline_ns - rask_io_clock_ns();
    if (left <= 0) return 0;
    int64_t ms = (left + 999999) / 1000000;
    return ms > INT_MAX ? INT_MAX : (int)ms;
}

// Block until `fd` is ready, the task is cancelled or the deadline passes
// (`rask_io_wait`'s answers). The thread polls the task's wake pipe beside
// the socket, since a condvar can't interrupt poll.
int rask_thread_io_wait(int64_t fd, int64_t want_write, int64_t deadline_ns) {
    short events = want_write ? POLLOUT : POLLIN;
    RaskTask *t = current_task;
    if (!t) {
        struct pollfd p = { .fd = (int)fd, .events = events };
        for (;;) {
            int n = poll(&p, 1, poll_ms_until(deadline_ns));
            if (n < 0 && errno == EINTR) continue;
            if (n == 0) return RASK_IO_TIMED_OUT;
            return RASK_IO_READY;
        }
    }
    if (t->wake_pipe[0] < 0) {
        if (pipe(t->wake_pipe) < 0) {
            rask_panic_fmt("cancellable wait: pipe failed: %s", strerror(errno));
        }
        // Drained without blocking; a byte left from an earlier cancel only
        // wakes a wait that would see the flag anyway.
        fcntl(t->wake_pipe[0], F_SETFL, fcntl(t->wake_pipe[0], F_GETFL) | O_NONBLOCK);
    }
    RaskCancelWake w = { .wake = wake_pipe_write, .a = (void *)(intptr_t)t->wake_pipe[1] };
    int cancelled = rask_cancel_wait_begin(&w);
    int timed_out = 0;
    struct pollfd p[2] = {
        { .fd = (int)fd, .events = events },
        { .fd = t->wake_pipe[0], .events = POLLIN },
    };
    rask_thread_wait_begin(want_write ? "a socket to take a write" : "a socket to be readable");
    int released = rask_task_slot_release();
    while (!cancelled) {
        int n = poll(p, 2, poll_ms_until(deadline_ns));
        if (n < 0 && errno == EINTR) continue;
        if (n == 0) {
            timed_out = 1;
            break;
        }
        if (p[1].revents) {
            char buf[16];
            while (read(t->wake_pipe[0], buf, sizeof(buf)) == sizeof(buf)) {}
        }
        cancelled = rask_cancel_requested();
        if (n < 0 || p[0].revents) break;
    }
    rask_thread_wait_end();
    rask_cancel_wait_end();
    rask_task_slot_retake(released);
    if (cancelled) return RASK_IO_CANCELLED;
    return timed_out ? RASK_IO_TIMED_OUT : RASK_IO_READY;
}

#ifdef RASK_SIM
static void wake_sim_sleeper(RaskCancelWake *w) {
    rask_sim_wake(w->a);
}
#endif

// A task's thread asleep: a timed wait a cancel can broadcast.
static int thread_sleep_cancellable(int64_t ns) {
    pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
    pthread_cond_t c = PTHREAD_COND_INITIALIZER;
    struct timespec now, until;
    clock_gettime(CLOCK_REALTIME, &now);
    int64_t end_ns = (int64_t)now.tv_sec * 1000000000LL + now.tv_nsec + ns;
    until.tv_sec = end_ns / 1000000000LL;
    until.tv_nsec = end_ns % 1000000000LL;

    RaskCancelWake w = rask_cancel_wake_cond(&m, &c);
    int cancelled = rask_cancel_wait_begin(&w);
    int released = rask_task_slot_release();
    pthread_mutex_lock(&m);
    rask_thread_wait_begin("a sleep");
    while (!cancelled) {
        if (pthread_cond_timedwait(&c, &m, &until) == ETIMEDOUT) break;
        cancelled = rask_cancel_requested();
    }
    rask_thread_wait_end();
    pthread_mutex_unlock(&m);
    rask_cancel_wait_end();
    rask_task_slot_retake(released);
    pthread_cond_destroy(&c);
    pthread_mutex_destroy(&m);
    return cancelled;
}

// 0, or RASK_CANCELLED when a cancel ended the sleep early (conc.async/CN3).
int64_t rask_sleep_ns(int64_t ns) {
    int cancelled = 0;
#ifdef RASK_SIM
    // A green task sleeps on green.c's timers, which run on sim's clock.
    if (rask_sim_active() && !rask_fiber_active()) {
        RaskCancelWake w = { .wake = wake_sim_sleeper, .a = rask_sim_self() };
        cancelled = rask_cancel_wait_begin(&w);
        if (!cancelled) {
            int released = rask_task_slot_release();
            rask_sim_sleep(ns);
            rask_task_slot_retake(released);
            cancelled = rask_cancel_requested();
        }
        rask_cancel_wait_end();
        return cancelled ? RASK_CANCELLED : 0;
    }
#endif
    if (ns <= 0) return 0;
    if (rask_fiber_active()) {
        // A green task parks and leaves its worker to the others.
        cancelled = rask_fiber_sleep_ns(ns);
    } else if (current_task) {
        cancelled = thread_sleep_cancellable(ns);
    } else {
        // Nothing can cancel the scope's own thread. A signal (the preemption
        // tick among them) ends a nanosleep early, so it resumes for the rest.
        struct timespec ts = { .tv_sec = ns / 1000000000LL, .tv_nsec = ns % 1000000000LL };
        while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {}
    }
    return cancelled ? RASK_CANCELLED : 0;
}

// Sleep for the given number of milliseconds.
int64_t rask_time_sleep_ms(int64_t ms) {
    rask_sleep_ns(ms * 1000000LL);
    return 0;
}

// ─── Codegen wrappers ──────────────────────────────────────
// Closure-aware spawn for the MIR codegen layer.
// Closure layout: [func_ptr(8) | captures...]
// The wrapper extracts func/env, runs the task, and frees the closure.

typedef struct {
    RaskTaskFn     func;
    void          *env;
} RaskSpawnCtx;

static int64_t closure_spawn_entry(void *arg) {
    RaskSpawnCtx *ctx = (RaskSpawnCtx *)arg;
    RaskTaskFn func = ctx->func;
    void *env = ctx->env;
    rask_free(ctx);

    // The closure allocation is the state's to free, not this frame's. It used
    // to be freed right here, on the line after the call — which a panicking
    // body longjmps straight past, one frame up into `rask_task_run_body`,
    // taking the local that held the pointer with it. Handing it to the state
    // is what makes the two endings agree; freeing it here *as well* would
    // need this frame to tell the state, and the thread is already running by
    // the time the spawner could have said which state that is.
    return func(env);
}

// `result_owned`: the closure hands back a heap box rather than a plain value.
// See `RaskTask::result_owned`.
RaskTask *rask_closure_spawn(void *closure_ptr, int64_t result_owned) {
    return rask_closure_spawn_then(closure_ptr, result_owned, NULL);
}

// `done` runs on the task's thread once the body has ended, panic included.
RaskTask *rask_closure_spawn_then(void *closure_ptr, int64_t result_owned, void (*done)(void)) {
    RaskTaskFn func = *(RaskTaskFn *)(closure_ptr);
    void *env = (char *)closure_ptr + 8;

    RaskSpawnCtx *ctx = (RaskSpawnCtx *)rask_alloc(sizeof(RaskSpawnCtx));
    *ctx = (RaskSpawnCtx){ .func = func, .env = env };
    return task_spawn_thread(closure_spawn_entry, ctx, closure_ptr, result_owned, done);
}

// `Thread.spawn` — a raw OS thread, which sim can't schedule (sim/B1). Task
// spawns reach `rask_closure_spawn` directly, so this is the only entry that
// refuses.
RaskTask *rask_thread_spawn(void *closure_ptr, int64_t result_owned) {
#ifdef RASK_SIM
    if (rask_sim_active()) {
        rask_panic("Thread.spawn is not simulated: sim picks which task runs "
                   "next from the seed, and a raw OS thread would run outside "
                   "that (sim/B1). Use `spawn` in `using Multitasking { }`, or "
                   "`using ThreadPool { }`, which sim schedules like tasks");
    }
#endif
    return rask_closure_spawn(closure_ptr, result_owned);
}

// O4: wait for detached tasks to finish reporting. Called from `main` after
// rask_main returns, so a detached panic can't be lost to process exit. Only
// waits for tasks that were still running when they were detached, so a program
// with none pays nothing.
void rask_await_detached_tasks(void) {
#ifdef RASK_SIM
    if (rask_sim_active()) {
        while (atomic_load_explicit(&detached_outstanding, memory_order_acquire) > 0) {
            rask_sim_park(&detached_outstanding, "detached tasks to finish");
        }
        return;
    }
#endif
    // A detached task can't be joined, so poll. The wait is bounded by the
    // task's own runtime, not by this interval.
    while (atomic_load_explicit(&detached_outstanding, memory_order_acquire) > 0) {
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 200000 };  // 0.2 ms
        nanosleep(&ts, NULL);
    }
}

// ─── Threads that could wake a task ────────────────────────
//
// The green scheduler reports a deadlock when every task is parked and nothing
// can wake one (green.c). A parked task can be woken from outside the fibers
// too: by the scope's own thread, a `Thread.spawn` thread or a pool worker. So
// the scheduler also needs to know that each of those is itself stuck in a
// wait, and not running code that might still send or unlock.
//
// `outside_running` counts program threads outside the scheduler that aren't
// in an untimed runtime wait. The scope's thread counts from the start; the
// threads this runtime creates count from when they start. A thread in a
// blocking syscall, a sleep or a timed wait stays counted, which only ever
// errs towards not reporting.

#define OUTSIDE_SLOTS 32

static atomic_int  outside_running = 1;
static atomic_long outside_waits_done;
static pthread_mutex_t outside_lock = PTHREAD_MUTEX_INITIALIZER;
static const char *outside_what[OUTSIDE_SLOTS];
static int outside_waiting;
static __thread int tl_outside_slot = -1;

void rask_outside_thread_start(void) {
    atomic_fetch_add_explicit(&outside_running, 1, memory_order_seq_cst);
}

void rask_outside_thread_exit(void) {
    atomic_fetch_sub_explicit(&outside_running, 1, memory_order_seq_cst);
}

void rask_thread_wait_begin(const char *what) {
    pthread_mutex_lock(&outside_lock);
    outside_waiting++;
    for (int i = 0; i < OUTSIDE_SLOTS; i++) {
        if (!outside_what[i]) {
            outside_what[i] = what ? what : "a wakeup";
            tl_outside_slot = i;
            break;
        }
    }
    pthread_mutex_unlock(&outside_lock);
    atomic_fetch_sub_explicit(&outside_running, 1, memory_order_seq_cst);
}

void rask_thread_wait_end(void) {
    atomic_fetch_add_explicit(&outside_running, 1, memory_order_seq_cst);
    atomic_fetch_add_explicit(&outside_waits_done, 1, memory_order_relaxed);
    pthread_mutex_lock(&outside_lock);
    outside_waiting--;
    if (tl_outside_slot >= 0) {
        outside_what[tl_outside_slot] = NULL;
        tl_outside_slot = -1;
    }
    pthread_mutex_unlock(&outside_lock);
}

int64_t rask_outside_running(void) {
    return atomic_load_explicit(&outside_running, memory_order_seq_cst);
}

// Changes whenever an outside thread comes out of a wait.
int64_t rask_outside_progress(void) {
    return atomic_load_explicit(&outside_waits_done, memory_order_relaxed);
}

// One line per outside thread that is waiting, for the deadlock report.
void rask_outside_report(FILE *out) {
    pthread_mutex_lock(&outside_lock);
    int named = 0;
    for (int i = 0; i < OUTSIDE_SLOTS; i++) {
        if (outside_what[i]) {
            fprintf(out, "  a thread outside the tasks, waiting on %s\n", outside_what[i]);
            named++;
        }
    }
    if (outside_waiting > named) {
        fprintf(out, "  %d more thread(s) outside the tasks, waiting\n", outside_waiting - named);
    }
    pthread_mutex_unlock(&outside_lock);
}
