/* SPDX-License-Identifier: (MIT OR Apache-2.0) */

// pthreads for the browser build, as cooperative fibers on its one thread.
//
// A thread runs until it blocks (a lock held by another, a condition wait, a
// join, a sleep) or yields; then the next runnable one runs, in the order
// they became runnable. Nothing preempts, so a program that doesn't depend on
// timing prints what it prints natively.
//
// Each fiber is its own wasm stack, which only the host can switch: JSPI
// (`WebAssembly.Suspending` / `promising`). `rask_host_suspend` parks the
// calling stack and resumes `next` (or starts it, through the exported
// `rask_fiber_start`); `rask_host_schedule` does the same for a fiber that
// has finished and only needs to hand over. The C shadow stack pointer is a
// plain global, so it is saved and restored around every switch.
//
// Time is virtual on top of the host clock: when every fiber is asleep or
// waiting with a deadline (or yielding, which is how a poll loop waits), the
// clock jumps to the earliest deadline instead of waiting for it. A program
// that sleeps finishes at once and reads the time it would have read.

#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

#include "../rask_runtime.h"

#define IMPORT(name) __attribute__((import_module("rask"), import_name(name)))

IMPORT("suspend") void rask_host_suspend(int64_t self, int64_t next, int32_t start);
IMPORT("schedule") void rask_host_schedule(int64_t next, int32_t start);
IMPORT("now") double rask_host_now_ms(int32_t realtime);

// The runtime's `main`, renamed by the build.
extern int rask_runtime_main(int argc, char **argv);

// green_threads.c: the green scheduler's per-thread state (sim.c swaps it too).
extern void rask_green_thread_tls_swap(void *blob);
extern size_t rask_green_thread_tls_size(void);

enum { NEW, RUNNABLE, BLOCKED, DONE };

#define MAX_KEYS 64
/* Sized against the engine's own stack, like the main fiber's (see
 * crates/rask-wasm/build.rs): about 1200 Rask calls plus the guard's reserve. */
#define DEFAULT_STACK ((2560u + 256u) << 10)

struct RaskFiber {
    int64_t id;
    int state;
    int detached;
    void *(*fn)(void *);
    void *arg;
    void *ret;
    char *stack;
    size_t stack_size;
    void *saved_sp;
    void *tls;
    void *green_tls;
    struct RaskFiber *joiner;
    struct RaskFiber *next_run;
    // The wait queue this fiber is on, and its link in it.
    struct RaskFiber **wait_head;
    struct RaskFiber *next_wait;
    int64_t deadline;   // virtual ns; 0: none
    int timed_out;
    void *keys[MAX_KEYS];
};

typedef struct RaskFiber Fiber;

static Fiber main_fiber = {.id = 0, .state = RUNNABLE};
static Fiber **fibers;          // by id
static int64_t fiber_count, fiber_cap;
static Fiber *current = &main_fiber;
static Fiber *run_head, *run_tail;
static Fiber *reap;             // finished and detached; freed on the next switch
// Fibers other than main that haven't finished. While there are any, the
// safe points codegen puts at every function entry and loop back-edge call
// `rask_preempt_point`, which yields now and then (green_threads.c): one
// thread runs everything, so a task spinning on a flag another task sets
// would otherwise never let that task run.
static int64_t others_live;

static void others_changed(int64_t by) {
    others_live += by;
    rask_preempt_requested = others_live > 0;
}
static int64_t clock_offset_ns;

static void (*key_dtors[MAX_KEYS])(void *);
static unsigned key_count;

// ─── Shadow stack ──────────────────────────────────────────

static inline void *get_sp(void) {
    void *sp;
    __asm__ volatile("global.get __stack_pointer\n\tlocal.set %0" : "=r"(sp));
    return sp;
}

static inline void set_sp(void *sp) {
    __asm__ volatile("local.get %0\n\tglobal.set __stack_pointer" : : "r"(sp));
}

// ─── Clock ─────────────────────────────────────────────────

static int64_t host_ns(int realtime) { return (int64_t)(rask_host_now_ms(realtime) * 1e6); }
static int64_t now_ns(void) { return host_ns(0) + clock_offset_ns; }

int clock_gettime(clockid_t clk, struct timespec *ts) {
    int64_t ns = host_ns(clk == CLOCK_REALTIME) + clock_offset_ns;
    ts->tv_sec = ns / 1000000000;
    ts->tv_nsec = ns % 1000000000;
    return 0;
}

time_t time(time_t *t) {
    time_t s = (time_t)((host_ns(1) + clock_offset_ns) / 1000000000);
    if (t) *t = s;
    return s;
}

int gettimeofday(struct timeval *restrict tv, void *restrict tz) {
    (void)tz;
    int64_t ns = host_ns(1) + clock_offset_ns;
    tv->tv_sec = ns / 1000000000;
    tv->tv_usec = (ns % 1000000000) / 1000;
    return 0;
}

// A deadline in CLOCK_REALTIME (what pthread_cond_timedwait takes) as a
// monotonic one. Callers built it from the clock above, which already
// includes the virtual offset, so both sides of the subtraction must too.
static int64_t realtime_to_mono(const struct timespec *t) {
    int64_t real = (int64_t)t->tv_sec * 1000000000 + t->tv_nsec;
    return real - (host_ns(1) + clock_offset_ns) + now_ns();
}

// ─── Run queue ─────────────────────────────────────────────

static void make_runnable(Fiber *f) {
    if (f->state == NEW) {
        // Already queued by create.
    } else {
        f->state = RUNNABLE;
    }
    f->next_run = NULL;
    if (run_tail) run_tail->next_run = f;
    else run_head = f;
    run_tail = f;
}

static Fiber *pop_runnable(void) {
    Fiber *f = run_head;
    if (f) {
        run_head = f->next_run;
        if (!run_head) run_tail = NULL;
        f->next_run = NULL;
    }
    return f;
}

static void wait_remove(Fiber *f) {
    if (!f->wait_head) return;
    for (Fiber **p = f->wait_head; *p; p = &(*p)->next_wait) {
        if (*p == f) {
            *p = f->next_wait;
            break;
        }
    }
    f->wait_head = NULL;
    f->next_wait = NULL;
}

static void wait_append(Fiber **head, Fiber *f) {
    Fiber **p = head;
    while (*p) p = &(*p)->next_wait;
    *p = f;
    f->next_wait = NULL;
    f->wait_head = head;
}

// Wake the first fiber on a wait queue; 0 when it was empty.
static int wake_one(Fiber **head) {
    Fiber *f = *head;
    if (!f) return 0;
    wait_remove(f);
    f->deadline = 0;
    make_runnable(f);
    return 1;
}

static void swap_tls(struct RaskFiber *out, struct RaskFiber *in);

// ─── Exit ──────────────────────────────────────────────────

static jmp_buf exit_jump;
static int exit_requested;
static int exit_code;

int rask_wasm_run_main(int argc, char **argv) {
    current = &main_fiber;
    if (setjmp(exit_jump)) return exit_code;
    return rask_runtime_main(argc, argv);
}

// `exit` from any fiber ends the run with `code`. The main fiber is the one
// whose stack the run started on, so the jump happens there: from another
// fiber, main is woken and this one parks for good.
_Noreturn void rask_wasm_exit(int code) {
    if (!exit_requested) {
        exit_requested = 1;
        exit_code = code;
    }
    if (current == &main_fiber) longjmp(exit_jump, 1);
    Fiber *self = current;
    wait_remove(&main_fiber);
    self->state = BLOCKED;
    swap_tls(self, &main_fiber);
    current = &main_fiber;
    rask_host_suspend(self->id, main_fiber.id, 0);
    __builtin_unreachable();
}

// ─── Switching ─────────────────────────────────────────────

_Noreturn static void deadlock(void) {
    fprintf(stderr, "rask: deadlock: every task is waiting and nothing can wake one\n");
    _exit(101);
}

// The earliest sleeper or timed waiter, woken with the clock moved to its
// deadline; NULL when there is none.
static Fiber *wake_earliest_timer(void) {
    Fiber *best = NULL;
    for (int64_t i = 0; i <= fiber_count; i++) {
        Fiber *f = i == 0 ? &main_fiber : fibers[i - 1];
        if (f && f->state == BLOCKED && f->deadline && (!best || f->deadline < best->deadline)) best = f;
    }
    if (!best) return NULL;
    int64_t now = now_ns();
    if (best->deadline > now) clock_offset_ns += best->deadline - now;
    wait_remove(best);
    best->deadline = 0;
    best->timed_out = 1;
    best->state = RUNNABLE;
    return best;
}

static void free_fiber(Fiber *f) {
    fibers[f->id - 1] = NULL;
    free(f->stack);
    free(f->tls);
    free(f->green_tls);
    free(f);
}

// The host's own per-thread state (the interpreter's, in Rust) moves with
// the fiber too.
static void (*switch_hook)(int64_t from, int64_t to);
void rask_wasm_set_switch_hook(void (*hook)(int64_t from, int64_t to)) { switch_hook = hook; }

static void swap_tls(Fiber *out, Fiber *in) {
    if (switch_hook) switch_hook(out->id, in->id);
    rask_task_tls_swap(out->tls);
    rask_task_tls_swap(in->tls);
    rask_green_thread_tls_swap(out->green_tls);
    rask_green_thread_tls_swap(in->green_tls);
}

static Fiber *next_to_run(void) {
    Fiber *next = pop_runnable();
    if (!next) next = wake_earliest_timer();
    if (!next) deadlock();
    return next;
}

// Hand the thread to whatever runs next. `current` has set its own state
// first: RUNNABLE and queued (yield), BLOCKED (a wait) or DONE.
static void reschedule(void) {
    Fiber *self = current;
    Fiber *next = next_to_run();
    if (next == self) {
        self->state = RUNNABLE;
        return;
    }
    if (reap) {
        free_fiber(reap);
        reap = NULL;
    }
    int start = next->state == NEW;
    if (start) next->state = RUNNABLE;
    swap_tls(self, next);
    current = next;
    void *sp = get_sp();
    rask_host_suspend(self->id, next->id, start);
    set_sp(sp);
    if (exit_requested && self == &main_fiber) longjmp(exit_jump, 1);
}

// Block until woken, or until `deadline` (virtual ns, 0: none). Returns 1 on
// timeout.
static int block(int64_t deadline) {
    current->state = BLOCKED;
    current->deadline = deadline;
    current->timed_out = 0;
    reschedule();
    return current->timed_out;
}

// The entry point the host calls on a fresh stack for a new fiber.
__attribute__((export_name("rask_fiber_start"))) void rask_fiber_start(int64_t id) {
    Fiber *self = fibers[id - 1];
    set_sp(self->stack + self->stack_size);
    self->ret = self->fn(self->arg);
    for (unsigned k = 0; k < key_count; k++) {
        if (key_dtors[k] && self->keys[k]) {
            void *v = self->keys[k];
            self->keys[k] = NULL;
            key_dtors[k](v);
        }
    }
    self->state = DONE;
    others_changed(-1);
    if (self->joiner) {
        make_runnable(self->joiner);
        self->joiner = NULL;
    }
    Fiber *next = next_to_run();
    if (reap) {
        free_fiber(reap);
        reap = NULL;
    }
    // Its stack is still in use until this function returns.
    if (self->detached) reap = self;
    int start = next->state == NEW;
    if (start) next->state = RUNNABLE;
    swap_tls(self, next);
    current = next;
    rask_host_schedule(next->id, start);
}

// ─── Threads ───────────────────────────────────────────────

int pthread_attr_init(pthread_attr_t *a) { memset(a, 0, sizeof *a); return 0; }
int pthread_attr_destroy(pthread_attr_t *a) { (void)a; return 0; }
int pthread_attr_setstacksize(pthread_attr_t *a, size_t n) { a->stack_size = n; return 0; }
int pthread_attr_getstacksize(const pthread_attr_t *restrict a, size_t *restrict n) {
    *n = a->stack_size ? a->stack_size : DEFAULT_STACK;
    return 0;
}
int pthread_attr_setdetachstate(pthread_attr_t *a, int s) { a->detached = s == PTHREAD_CREATE_DETACHED; return 0; }

// The main fiber runs on the stack the linker reserved.
extern char __stack_low[], __stack_high[];

void rask_wasm_stack_bounds(char **lo, char **hi) {
    if (current == &main_fiber) {
        *lo = __stack_low;
        *hi = __stack_high;
    } else {
        *lo = current->stack;
        *hi = current->stack + current->stack_size;
    }
}

int pthread_create(pthread_t *restrict t, const pthread_attr_t *restrict attr, void *(*fn)(void *), void *restrict arg) {
    if (!main_fiber.tls) {
        // The main fiber's blob holds the others' state while it runs; it
        // starts zeroed like theirs.
        main_fiber.tls = calloc(1, rask_task_tls_size());
        main_fiber.green_tls = calloc(1, rask_green_thread_tls_size());
        if (!main_fiber.tls || !main_fiber.green_tls) return EAGAIN;
    }
    Fiber *f = calloc(1, sizeof *f);
    if (!f) return EAGAIN;
    f->stack_size = attr && attr->stack_size ? attr->stack_size : DEFAULT_STACK;
    f->stack_size = (f->stack_size + 15) & ~(size_t)15;
    f->stack = malloc(f->stack_size);
    f->tls = calloc(1, rask_task_tls_size());
    f->green_tls = calloc(1, rask_green_thread_tls_size());
    if (!f->stack || !f->tls || !f->green_tls) {
        free(f->stack);
        free(f->tls);
        free(f->green_tls);
        free(f);
        return EAGAIN;
    }
    if (fiber_count == fiber_cap) {
        int64_t cap = fiber_cap ? fiber_cap * 2 : 16;
        Fiber **grown = realloc(fibers, (size_t)cap * sizeof *grown);
        if (!grown) {
            free(f->stack);
            free(f->tls);
            free(f->green_tls);
            free(f);
            return EAGAIN;
        }
        fibers = grown;
        fiber_cap = cap;
    }
    fibers[fiber_count++] = f;
    f->id = fiber_count;
    f->fn = fn;
    f->arg = arg;
    f->detached = attr && attr->detached;
    f->state = NEW;
    others_changed(1);
    make_runnable(f);
    *t = f;
    return 0;
}

int pthread_join(pthread_t t, void **ret) {
    if (t == current) return EDEADLK;
    if (t->joiner || t->detached) return EINVAL;
    while (t->state != DONE) {
        t->joiner = current;
        block(0);
    }
    if (ret) *ret = t->ret;
    free_fiber(t);
    return 0;
}

int pthread_detach(pthread_t t) {
    if (t->state == DONE) {
        if (t != current) free_fiber(t);
        else t->detached = 1;
        return 0;
    }
    t->detached = 1;
    return 0;
}

pthread_t pthread_self(void) { return current; }
int pthread_equal(pthread_t a, pthread_t b) { return a == b; }

// A yield with nothing runnable still hands over if some task sleeps: the
// caller is waiting on another task (polling a channel, say), so it counts as
// waiting and the clock jumps to the earliest sleeper. Otherwise a poll loop
// against a task in `sleep` would spin forever on a clock that never moves.
int sched_yield(void) {
    if (!run_head) {
        Fiber *sleeper = wake_earliest_timer();
        if (!sleeper) return 0;
        make_runnable(sleeper);
    }
    make_runnable(current);
    reschedule();
    return 0;
}

int nanosleep(const struct timespec *req, struct timespec *rem) {
    int64_t d = (int64_t)req->tv_sec * 1000000000 + req->tv_nsec;
    if (rem) rem->tv_sec = rem->tv_nsec = 0;
    if (d <= 0) return sched_yield();
    block(now_ns() + d);
    return 0;
}

unsigned sleep(unsigned s) {
    struct timespec t = {(time_t)s, 0};
    nanosleep(&t, NULL);
    return 0;
}

int usleep(unsigned us) {
    struct timespec t = {(time_t)(us / 1000000), (long)(us % 1000000) * 1000};
    return nanosleep(&t, NULL);
}

// ─── Mutexes ───────────────────────────────────────────────

int pthread_mutexattr_init(pthread_mutexattr_t *a) { a->kind = PTHREAD_MUTEX_NORMAL; return 0; }
int pthread_mutexattr_settype(pthread_mutexattr_t *a, int kind) { a->kind = kind; return 0; }
int pthread_mutexattr_destroy(pthread_mutexattr_t *a) { (void)a; return 0; }

int pthread_mutex_init(pthread_mutex_t *restrict m, const pthread_mutexattr_t *restrict a) {
    memset(m, 0, sizeof *m);
    m->kind = a ? a->kind : PTHREAD_MUTEX_NORMAL;
    return 0;
}

int pthread_mutex_destroy(pthread_mutex_t *m) { return m->owner ? EBUSY : 0; }

int pthread_mutex_trylock(pthread_mutex_t *m) {
    if (!m->owner) {
        m->owner = current;
        m->count = 1;
        return 0;
    }
    if (m->owner == current && m->kind == PTHREAD_MUTEX_RECURSIVE) {
        m->count++;
        return 0;
    }
    return EBUSY;
}

int pthread_mutex_lock(pthread_mutex_t *m) {
    for (;;) {
        int r = pthread_mutex_trylock(m);
        if (r != EBUSY) return r;
        // A normal mutex locked twice by its owner hangs natively; here that
        // is the deadlock report, unless another fiber can still run.
        if (m->owner == current && m->kind == PTHREAD_MUTEX_ERRORCHECK) return EDEADLK;
        wait_append((Fiber **)&m->waiters, current);
        block(0);
    }
}

int pthread_mutex_unlock(pthread_mutex_t *m) {
    if (m->owner != current) return EPERM;
    if (--m->count > 0) return 0;
    m->owner = NULL;
    wake_one((Fiber **)&m->waiters);
    return 0;
}

// ─── Condition variables ───────────────────────────────────

int pthread_cond_init(pthread_cond_t *restrict c, const pthread_condattr_t *restrict a) {
    (void)a;
    c->waiters = NULL;
    return 0;
}

int pthread_cond_destroy(pthread_cond_t *c) { return c->waiters ? EBUSY : 0; }

static int cond_wait_until(pthread_cond_t *c, pthread_mutex_t *m, int64_t deadline) {
    if (m->owner != current) return EPERM;
    int count = m->count;
    wait_append((Fiber **)&c->waiters, current);
    m->count = 1;
    pthread_mutex_unlock(m);
    int timed_out = block(deadline);
    pthread_mutex_lock(m);
    m->count = count;
    return timed_out ? ETIMEDOUT : 0;
}

int pthread_cond_wait(pthread_cond_t *restrict c, pthread_mutex_t *restrict m) { return cond_wait_until(c, m, 0); }

int pthread_cond_timedwait(pthread_cond_t *restrict c, pthread_mutex_t *restrict m, const struct timespec *restrict abstime) {
    int64_t deadline = realtime_to_mono(abstime);
    if (deadline <= now_ns()) deadline = now_ns() + 1;
    return cond_wait_until(c, m, deadline);
}

int pthread_cond_signal(pthread_cond_t *c) {
    wake_one((Fiber **)&c->waiters);
    return 0;
}

int pthread_cond_broadcast(pthread_cond_t *c) {
    while (wake_one((Fiber **)&c->waiters)) {}
    return 0;
}

// ─── Reader-writer locks ───────────────────────────────────

int pthread_rwlock_init(pthread_rwlock_t *restrict l, const pthread_rwlockattr_t *restrict a) {
    (void)a;
    memset(l, 0, sizeof *l);
    return 0;
}

int pthread_rwlock_destroy(pthread_rwlock_t *l) { return l->writer || l->readers ? EBUSY : 0; }

int pthread_rwlock_tryrdlock(pthread_rwlock_t *l) {
    if (l->writer) return EBUSY;
    l->readers++;
    return 0;
}

int pthread_rwlock_trywrlock(pthread_rwlock_t *l) {
    if (l->writer || l->readers) return EBUSY;
    l->writer = current;
    return 0;
}

int pthread_rwlock_rdlock(pthread_rwlock_t *l) {
    while (pthread_rwlock_tryrdlock(l) == EBUSY) {
        if (l->writer == current) return EDEADLK;
        wait_append((Fiber **)&l->waiters, current);
        block(0);
    }
    return 0;
}

int pthread_rwlock_wrlock(pthread_rwlock_t *l) {
    while (pthread_rwlock_trywrlock(l) == EBUSY) {
        if (l->writer == current) return EDEADLK;
        wait_append((Fiber **)&l->waiters, current);
        block(0);
    }
    return 0;
}

// Every waiter retries; the ones that still can't get it queue again.
int pthread_rwlock_unlock(pthread_rwlock_t *l) {
    if (l->writer == current) l->writer = NULL;
    else if (l->readers > 0) l->readers--;
    else return EPERM;
    if (!l->writer && !l->readers) {
        while (wake_one((Fiber **)&l->waiters)) {}
    }
    return 0;
}

// ─── Once and keys ─────────────────────────────────────────

int pthread_once(pthread_once_t *o, void (*fn)(void)) {
    while (*o == 1) sched_yield();
    if (*o == 0) {
        *o = 1;
        fn();
        *o = 2;
    }
    return 0;
}

int pthread_key_create(pthread_key_t *k, void (*dtor)(void *)) {
    if (key_count == MAX_KEYS) return EAGAIN;
    key_dtors[key_count] = dtor;
    *k = key_count++;
    return 0;
}

void *pthread_getspecific(pthread_key_t k) { return k < MAX_KEYS ? current->keys[k] : NULL; }

int pthread_setspecific(pthread_key_t k, const void *v) {
    if (k >= key_count) return EINVAL;
    current->keys[k] = (void *)v;
    return 0;
}
