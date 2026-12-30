// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Structured panic handler.
//
// Main thread: panics print message + optional backtrace, then abort.
// Spawned tasks: panics longjmp back to the task entry point, storing the
// message for propagation as JoinError::Panicked(msg) on join.
//
// Thread-local storage holds the per-task panic context (jmp_buf + message).

#include "rask_runtime.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <setjmp.h>
#include <stdatomic.h>

#ifdef __linux__
#include <execinfo.h>
#define RASK_HAS_BACKTRACE 1
#else
#define RASK_HAS_BACKTRACE 0
#endif

// ─── Per-thread panic context ──────────────────────────────

struct RaskPanicCtx {
    jmp_buf        buf;
    int            active;   // handler installed?
    char          *message;  // heap-allocated on panic
    RaskUnwindRec *floor;    // the unwind stack's head when it was installed
    void          *access_floor; // the held-access stack's head, likewise
    int            located;  // the message starts with `file:line: `
    RaskCallSite   site;     // the call site when it was installed
};

static __thread struct RaskPanicCtx panic_ctx;

// ─── Thread-local source location for runtime panics ──────
// Codegen calls rask_set_panic_location() before any runtime function
// that can panic. rask_panic() checks these and includes file:line:col.

static __thread const char *panic_loc_file;
static __thread int32_t     panic_loc_line;
static __thread int32_t     panic_loc_col;

// The user's call into the stdlib body now running (#2880). A body written
// in Rask has no source line of its own to report, so its panics name this
// call. Codegen brackets each call from located code into such a body with
// rask_call_site_enter/leave; the caller's stack keeps the outer site, so a
// callback that calls the stdlib again puts it back on return. A panic skips
// the leaves of the frames it ends, so each handler records the site it was
// installed under and puts it back when a panic lands there.
static __thread RaskCallSite call_site;

RaskPanicCtx *rask_panic_install(void) {
    panic_ctx.active  = 0;
    panic_ctx.message = NULL;
    panic_ctx.floor   = NULL;
    panic_ctx.access_floor = NULL;
    panic_ctx.located = 0;
    return &panic_ctx;
}

void rask_panic_remove(void) {
    if (panic_ctx.message) {
        free(panic_ctx.message);
        panic_ctx.message = NULL;
    }
    panic_ctx.active = 0;
}

// Called by thread.c task entry — returns the stored jmp_buf for setjmp.
jmp_buf *rask_panic_jmpbuf(void) {
    return &panic_ctx.buf;
}

// Mark the handler as active (called after setjmp returns 0). What is on the
// unwind stack now belongs to the handler's callers, which the jump doesn't
// leave, so a panic drains only what goes on above it.
static __thread RaskUnwindRec *tl_unwind = NULL;
void rask_panic_activate(void) {
    panic_ctx.active = 1;
    panic_ctx.floor  = tl_unwind;
    panic_ctx.site   = call_site;
}

// ─── FFI boundary (ctrl.panic/A1) ──────────────────────────
//
// An `extern "C"` function with a body is called from outside Rask, so the C
// frames between the caller and the panic are frames the runtime doesn't own.
// The task-unwind path would longjmp straight over them to the enclosing task's
// setjmp — skipping whatever the C caller had on the stack. A1 says don't:
// abort at the boundary instead.
//
// A depth counter rather than a saved/restored jmp_buf, because there is no
// resuming here — the panic never unwinds past this point, it ends the process.
// Nesting is counted so a Rask → C → Rask → C → Rask chain still aborts on the
// innermost export, and a normal return unwinds the count one level at a time.
static __thread int ffi_boundary_depth;

void rask_ffi_boundary_enter(void) {
    ffi_boundary_depth++;
}

void rask_ffi_boundary_exit(void) {
    if (ffi_boundary_depth > 0) ffi_boundary_depth--;
}

int rask_in_ffi_boundary(void) {
    return ffi_boundary_depth > 0;
}

// Report and abort. Called from both panic entry points before either decides
// to longjmp.
static void ffi_boundary_abort(const char *msg) {
    rask_print_unlock_all();
    fflush(stdout);
    fprintf(stderr,
            "panic crossed an FFI boundary: %s\n"
            "  an `extern \"C\"` function cannot unwind into its C caller's frames, "
            "so the process aborts here (ctrl.panic/A1)\n",
            msg ? msg : "(unknown panic)");
    fflush(stderr);
    abort();
}

// Whatever a panic left half done below the catch: a stack overflow's
// lowered limit, a release queue whose drain it unwound.
static void catch_landed(void) {
    rask_stack_limit_restore();
    rask_release_unwound();
    // The frames the panic ended never ran their rask_call_site_leave, and a
    // location one of them stored names a line that is gone.
    call_site = panic_ctx.site;
    panic_loc_file = NULL;
    panic_loc_line = 0;
    panic_loc_col  = 0;
}

// Retrieve the panic message after longjmp. Transfers ownership to caller.
//
// Every catcher calls this on landing, so it is also where the state a panic
// left half done is put right (`catch_landed`).
char *rask_panic_take_message(void) {
    catch_landed();
    char *msg = panic_ctx.message;
    panic_ctx.message = NULL;
    return msg;
}

// ─── Task ids (ctrl.panic/F1) ───────────────────────────────
//
// One counter shared by both task backends (thread.c OS threads, green.c
// fibers) so ids stay unique regardless of which spawns which. 0 means
// "no task" — main never has one. thread.c/green.c set the current thread's
// id around each task invocation; panic output prepends it when set.

static atomic_llong next_task_id = 1;
static __thread int64_t tl_task_id = 0;

int64_t rask_next_task_id(void) {
    return atomic_fetch_add_explicit(&next_task_id, 1, memory_order_relaxed);
}

void rask_panic_set_task_id(int64_t id) {
    tl_task_id = id;
}

// The running task's id, 0 outside one (the test body, main).
int64_t rask_panic_task_id(void) {
    return tl_task_id;
}

// ─── Unwind stack (ctrl.panic/U1, U6) ──────────────────────
//
// Per-thread LIFO list of what a panic has to do on the way out, two kinds of
// record on one list. An `ensure` pushes a hook when it is registered and pops
// it on normal scope exit. A frame that owns something a panic would leave
// behind pushes its unwind record on entry and pops it on return; the record
// lives in the frame and holds a slot per value the frame owns at the moment,
// and its `run` releases each one still there.
//
// One list is what puts them in order: a frame's record goes on before any of
// its ensures, so its ensures run first and still see what it owns, and inner
// frames unwind before outer ones. Lives here, in the always-linked TU, so the
// main thread and every backend (thread.c OS tasks, green.c fibers) share it.
// green.c reaches it through the take/set accessors below.

typedef struct EnsureHook {
    RaskUnwindRec      rec;
    RaskEnsureFn       fn;
    void              *ctx;
} EnsureHook;

typedef struct HeldAccess HeldAccess;
static __thread HeldAccess *tl_held_access;

// How deep in a drain this thread is. A preemption safe point leaves an
// unwinding fiber alone.
static __thread int tl_in_unwind = 0;

static void ensure_run(RaskUnwindRec *rec) {
    EnsureHook *hook = (EnsureHook *)rec;
    RaskEnsureFn fn = hook->fn;
    void *ctx = hook->ctx;
    free(hook);
    if (fn) fn(ctx);
}

void rask_ensure_push(RaskEnsureFn fn, void *ctx) {
    EnsureHook *hook = (EnsureHook *)malloc(sizeof(EnsureHook));
    if (!hook) return;
    *hook = (EnsureHook){ .rec = { .next = tl_unwind, .run = ensure_run }, .fn = fn, .ctx = ctx };
    tl_unwind = &hook->rec;
}

void rask_ensure_pop(void) {
    RaskUnwindRec *top = tl_unwind;
    if (!top || top->run != ensure_run) return;
    tl_unwind = top->next;
    free(top);
}

void rask_unwind_push(RaskUnwindRec *rec) {
    rec->next = tl_unwind;
    tl_unwind = rec;
}

// The frame is returning. Anything still above its record is one of its own
// ensure hooks that an early exit didn't pop, and goes with it.
void rask_unwind_pop(RaskUnwindRec *rec) {
    RaskUnwindRec *r = tl_unwind;
    while (r && r != rec) r = r->next;
    if (!r) return;
    r = tl_unwind;
    while (r != rec) {
        RaskUnwindRec *next = r->next;
        if (r->run == ensure_run) free(r);
        r = next;
    }
    tl_unwind = rec->next;
}

// Save/restore the current thread's stack head. Lets a worker thread that
// multiplexes fibers (green.c) park one task's records and resume another's
// without knowing their layout.
void *rask_ensure_stack_take(void) {
    void *head = tl_unwind;
    tl_unwind = NULL;
    return head;
}

void rask_ensure_stack_set(void *head) {
    tl_unwind = (RaskUnwindRec *)head;
}

// Run what is on the stack down to `floor`, LIFO: the records of the frames a
// panic is about to jump past, and nothing below the handler it jumps to.
// Without `frames` only the ensures run: a panic leaving `main` ends the
// process, which takes the memory with it.
//
// Each record runs even if an earlier one panicked (E2); the first panic is
// already the task's, so a panic raised by one here is contained, reported to
// stderr as a secondary panic (E3), and unwinds only the frames it ran.
static void unwind_to(RaskUnwindRec *floor, int frames) {
    tl_in_unwind++;
    while (tl_unwind && tl_unwind != floor) {
        RaskUnwindRec *rec = tl_unwind;
        tl_unwind = rec->next;
        if (!frames && rec->run != ensure_run) continue;
        RaskUnwindRec *resume = tl_unwind;

        struct RaskPanicCtx saved = panic_ctx;
        if (setjmp(panic_ctx.buf) == 0) {
            panic_ctx.active  = 1;
            panic_ctx.message = NULL;
            panic_ctx.floor   = resume;
            panic_ctx.access_floor = tl_held_access;
            panic_ctx.site    = call_site;
            rec->run(rec);
        } else {
            catch_landed();
            char *m = panic_ctx.message;
            // F1: task id prefix when a runtime task is active.
            if (tl_task_id > 0) {
                fprintf(stderr, "task %lld secondary panic during unwind: %s\n",
                        (long long)tl_task_id, m ? m : "(unknown panic)");
            } else {
                fprintf(stderr, "secondary panic during unwind: %s\n",
                        m ? m : "(unknown panic)");
            }
            free(m);
            tl_unwind = resume;
        }
        panic_ctx = saved;
    }
    tl_in_unwind--;
}

void rask_ensure_run_all(void) {
    unwind_to(NULL, 1);
}

void *rask_unwind_head(void) {
    return tl_unwind;
}

// As the panic path does: with a handler to land on, every record runs;
// with none, the process is ending and only the ensures do (P4).
void rask_unwind_run_to(void *head) {
    unwind_to((RaskUnwindRec *)head, panic_ctx.active);
}

// ─── Held access (ctrl.panic/U3, U4) ───────────────────────
//
// The release half of every `with`-block and inline sync access. Codegen emits
// the release inline, so a panic in the middle of the block jumped past it and
// left the lock held: the next acquire blocked forever, and the first thing to
// try one is usually an ensure body running during the same unwind. Each
// acquire registers its release here; the matching release deregisters it; the
// panic path drains what's left, before the ensures, so a cleanup that touches
// the same box can take the lock.
//
// Keyed by handle rather than popping blindly off the top: acquire/release pairs
// nest LIFO in practice (conc.sync/DL1 rejects nested `with` on sync boxes
// outright), but a release that didn't match the top would otherwise drop
// somebody else's entry and leave a real lock held.

struct HeldAccess {
    RaskReleaseFn      fn;
    int64_t            handle;
    struct HeldAccess *next;
};

void rask_access_push(RaskReleaseFn fn, int64_t handle) {
    HeldAccess *held = (HeldAccess *)rask_alloc(sizeof(HeldAccess));
    if (!held) return;
    *held = (HeldAccess){ .fn = fn, .handle = handle, .next = tl_held_access };
    tl_held_access = held;
}

void rask_access_pop(int64_t handle) {
    HeldAccess **link = &tl_held_access;
    while (*link) {
        if ((*link)->handle == handle) {
            HeldAccess *dead = *link;
            *link = dead->next;
            rask_free(dead);
            return;
        }
        link = &(*link)->next;
    }
}

// Whether this task holds the access `handle` names: a lock it took, a
// staged copy it is working on.
int rask_access_held(int64_t handle) {
    for (HeldAccess *h = tl_held_access; h; h = h->next) {
        if (h->handle == handle) return 1;
    }
    return 0;
}

// Down to the handler's floor: a handler nested inside a frame that holds a
// lock (a task run in place, rask_panic_catch) must leave that lock held, since the
// frame is still running and still inside its `with`.
void rask_access_release_all(void) {
    HeldAccess *floor = panic_ctx.active ? (HeldAccess *)panic_ctx.access_floor : NULL;
    while (tl_held_access && tl_held_access != floor) {
        HeldAccess *held = tl_held_access;
        tl_held_access = held->next;
        RaskReleaseFn fn = held->fn;
        int64_t handle = held->handle;
        rask_free(held);
        if (fn) fn(handle);
    }
}

void *rask_access_stack_take(void) {
    void *head = tl_held_access;
    tl_held_access = NULL;
    return head;
}

void rask_access_stack_set(void *head) {
    tl_held_access = (HeldAccess *)head;
}

// ─── Backtrace ─────────────────────────────────────────────

static void print_backtrace(void) {
    // F2: backtraces are opt-in and not part of the deterministic surface.
    if (!getenv("RASK_BACKTRACE")) {
        return;
    }
#if RASK_HAS_BACKTRACE
    void *frames[64];
    int n = backtrace(frames, 64);
    if (n > 0) {
        fprintf(stderr, "backtrace:\n");
        backtrace_symbols_fd(frames, n, 2); // fd 2 = stderr
    }
#endif
}


// Whether this thread, or the fiber on it, is running a panic's unwind.
int rask_panic_unwinding(void) {
    return tl_in_unwind;
}

// Whether a preemption safe point should leave the fiber alone: it is
// unwinding, running under a C caller's frames (ctrl.panic/A1), or half way
// through a line of output (conc.runtime/P2.4).
int rask_preempt_unsafe(void) {
    return tl_in_unwind || ffi_boundary_depth > 0 || rask_print_lock_held();
}

// ─── Task-owned thread state ───────────────────────────────
//
// Everything above that belongs to the task running on a thread rather than
// to the thread: its panic handler, its ensure hooks, the locks it holds, its
// id, whether it is mid-unwind, how deep it is in FFI, where its next panic
// is, and (sync.c) its staged frames. A fiber that parks on one worker and
// resumes on another has to take all of it along, so the scheduler swaps it
// out when a task switches off a thread and back in when one switches on.
// A zeroed blob is a task that hasn't started.
//
// Anything added to this file as `__thread` has the same question to answer:
// the thread's, or the task's? The task's goes in here. Three other files keep
// task state of their own, the running task and its worker slot (thread.c),
// its `random` generator (random.c) and its stack's bounds (stack_guard.c),
// and swap it through the tail of the same blob, so one call covers a task
// wherever its state lives.

typedef struct TaskTls {
    struct RaskPanicCtx panic;
    int                 ffi_depth;
    int64_t             task_id;
    RaskUnwindRec      *ensure;
    int                 in_unwind;
    HeldAccess         *held;
    const char         *loc_file;
    int32_t             loc_line;
    int32_t             loc_col;
    RaskCallSite        site;
    void               *staged;
} TaskTls;

extern void *rask_staged_stack_swap(void *head);

// The tail parts, each 16-byte aligned after the one before.
#define TLS_ALIGN(n) (((n) + 15) & ~(size_t)15)
static size_t thread_part_at(void) { return TLS_ALIGN(sizeof(TaskTls)); }
static size_t random_part_at(void) { return thread_part_at() + TLS_ALIGN(rask_thread_tls_size()); }
static size_t stack_part_at(void) { return random_part_at() + TLS_ALIGN(rask_random_tls_size()); }

size_t rask_task_tls_size(void) {
    return stack_part_at() + rask_stack_tls_size();
}

#define SWAP(a, b) do { __typeof__(a) tmp_ = (a); (a) = (b); (b) = tmp_; } while (0)

void rask_task_tls_swap(void *blob) {
    TaskTls *t = (TaskTls *)blob;
    SWAP(panic_ctx, t->panic);
    SWAP(ffi_boundary_depth, t->ffi_depth);
    SWAP(tl_task_id, t->task_id);
    SWAP(tl_unwind, t->ensure);
    SWAP(tl_in_unwind, t->in_unwind);
    SWAP(tl_held_access, t->held);
    SWAP(panic_loc_file, t->loc_file);
    SWAP(panic_loc_line, t->loc_line);
    SWAP(panic_loc_col, t->loc_col);
    SWAP(call_site, t->site);
    t->staged = rask_staged_stack_swap(t->staged);
    rask_thread_tls_swap((char *)blob + thread_part_at());
    rask_random_tls_swap((char *)blob + random_part_at());
    rask_stack_tls_swap((char *)blob + stack_part_at());
}

#undef SWAP

void rask_set_panic_location(const char *file, int32_t line, int32_t col) {
    panic_loc_file = file;
    panic_loc_line = line;
    panic_loc_col  = col;
}

void rask_call_site_enter(RaskCallSite *save, const char *file, int32_t line, int32_t col) {
    *save = call_site;
    call_site.file = file;
    call_site.line = line;
    call_site.col  = col;
    // A location stored before the call names an earlier line. Cleared, a
    // runtime panic inside the body that stores none falls to the site.
    rask_set_panic_location(NULL, 0, 0);
}

void rask_call_site_leave(const RaskCallSite *save) {
    call_site = *save;
    // Likewise one stored inside the body or a callback it ran: the next
    // panic of the caller's that stores none would name that line.
    rask_set_panic_location(NULL, 0, 0);
}

// Where a panic with no location of its own is reported: the user's call
// into the stdlib body it came from, if any. Read once; the panic ends the
// frames that entered it.
static int take_call_site(const char **file, int32_t *line, int32_t *col) {
    if (!call_site.file || call_site.line <= 0) return 0;
    *file = call_site.file;
    *line = call_site.line;
    *col  = call_site.col;
    call_site.file = NULL;
    call_site.line = 0;
    call_site.col  = 0;
    return 1;
}

// ─── Panic entry points ────────────────────────────────────

// Down to the handler the panic jumps to. With none, the panic ends the
// process (P4): its ensures still run, and its memory goes with it.
static void rask_unwind_for_panic(void) {
    if (panic_ctx.active) {
        unwind_to(panic_ctx.floor, 1);
    } else {
        unwind_to(NULL, 0);
    }
}

// A message built to size. The panic paths used to format into a 2 KB stack
// buffer, so a failed `assert a == b` on two long Vecs, or a long message the
// program wrote, was cut off where the interpreter printed it whole. Anything
// that carries the program's own text is formatted here instead: once to
// measure, once into a block that fits.
char *rask_msg_vformat(const char *fmt, va_list ap) {
    va_list measure;
    va_copy(measure, ap);
    int n = vsnprintf(NULL, 0, fmt, measure);
    va_end(measure);
    if (n < 0) n = 0;
    char *buf = (char *)malloc((size_t)n + 1);
    if (!buf) {
        fputs("panic: out of memory building a panic message\n", stderr);
        abort();
    }
    vsnprintf(buf, (size_t)n + 1, fmt, ap);
    return buf;
}

char *rask_msg_format(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    char *buf = rask_msg_vformat(fmt, args);
    va_end(args);
    return buf;
}

static char *msg_dup(const char *msg) {
    return rask_msg_format("%s", msg ? msg : "(unknown panic)");
}

// The panic proper. `msg` is a malloc'd message this call owns: it becomes the
// task's panic message, or is printed on the way out of the process.
_Noreturn void rask_panic_owned(char *msg) {
    // If codegen set a source location, use rask_panic_at instead
    if (panic_loc_file && panic_loc_line > 0) {
        const char *f = panic_loc_file;
        int32_t l = panic_loc_line;
        int32_t c = panic_loc_col;
        panic_loc_file = NULL;
        panic_loc_line = 0;
        panic_loc_col  = 0;
        rask_panic_at_owned(f, l, c, msg);
    }
    {
        const char *f;
        int32_t l, c;
        if (take_call_site(&f, &l, &c)) rask_panic_at_owned(f, l, c, msg);
    }

    // A1: inside an exported symbol there are C frames between here and any
    // handler, so there is nothing to unwind to. Abort before the ensures run —
    // they'd be running during an unwind that isn't going to happen.
    if (ffi_boundary_depth > 0) {
        ffi_boundary_abort(msg);
    }

    // A panic raised mid-line — from inside a print argument, or from an
    // ensure that prints — would longjmp past the unlock that balances
    // codegen's print lock and deadlock every later print on other threads.
    rask_print_unlock_all();

    // U3/U4: release the locks and borrows this task still holds. Before the
    // ensures, not after — a cleanup that touches the same box has to be able to
    // take the lock, and an ensure blocking on it is a hang, not a failure.
    rask_access_release_all();

    // Unwind: run the dying frames' ensures and release what they own, down
    // to the handler (U1/U6/E2/E3). The primary panic message is set
    // afterward, so it wins over any secondary. The message is a block of its
    // own, so nothing the unwind frees can be what it reads.
    rask_unwind_for_panic();

    if (panic_ctx.active) {
        // Spawned task — store message and longjmp back to task entry
        panic_ctx.message = msg;
        panic_ctx.located = 0;
        panic_ctx.active = 0;
        longjmp(panic_ctx.buf, 1);
    }

    // Main task — a panic escaping main exits 101 after unwind (P4).
    fprintf(stderr, "panic: %s\n", msg);
    print_backtrace();
    exit(101);
}

_Noreturn void rask_panic(const char *msg) {
    rask_panic_owned(msg_dup(msg));
}

// As `rask_panic_owned`, with the source line in front of the message.
_Noreturn void rask_panic_at_owned(const char *file, int32_t line, int32_t col,
                                   char *msg) {
    // `file:line:` — no column. The message is stored and handed to user code
    // through `JoinError.Panicked(msg)`, so both backends have to agree on it,
    // and they point their columns at different sub-expressions: codegen's is
    // the last MIR statement (the panic's argument), the interpreter's is the
    // call. The line is the useful half either way, and ER15's `origin`
    // strings are already file:line (#748).
    (void)col;
    // No file: a stdlib body, whose source has none to name. The user's call
    // into it is the line to report (#2880).
    if (!file) {
        take_call_site(&file, &line, &col);
    }
    panic_loc_file = NULL;
    panic_loc_line = 0;
    panic_loc_col  = 0;
    char *buf = msg;
    // No file when the back end had no source to name (a package build, #1568).
    if (file) {
        buf = rask_msg_format("%s:%d: %s", file, line, msg);
        free(msg);
    }

    if (ffi_boundary_depth > 0) {
        ffi_boundary_abort(buf);
    }

    rask_print_unlock_all();
    rask_access_release_all();
    rask_unwind_for_panic();

    if (panic_ctx.active) {
        panic_ctx.message = buf;
        panic_ctx.located = file != NULL;
        panic_ctx.active = 0;
        longjmp(panic_ctx.buf, 1);
    }

    fprintf(stderr, file ? "panic at %s\n" : "panic: %s\n", buf);
    print_backtrace();
    exit(101);
}

void rask_panic_release_held(void) {
    rask_print_unlock_all();
    rask_access_release_all();
}

_Noreturn void rask_panic_rethrow(char *msg, int located) {
    if (ffi_boundary_depth > 0) {
        ffi_boundary_abort(msg);
    }
    rask_panic_release_held();
    rask_unwind_for_panic();
    if (panic_ctx.active) {
        panic_ctx.message = msg;
        panic_ctx.located = located;
        panic_ctx.active = 0;
        longjmp(panic_ctx.buf, 1);
    }
    fprintf(stderr, located ? "panic at %s\n" : "panic: %s\n", msg);
    print_backtrace();
    exit(101);
}

_Noreturn void rask_panic_at(const char *file, int32_t line, int32_t col,
                             const char *msg) {
    rask_panic_at_owned(file, line, col, msg_dup(msg));
}

_Noreturn void rask_panic_fmt(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    char *buf = rask_msg_vformat(fmt, args);
    va_end(args);
    rask_panic_owned(buf);
}

// ─── Catching a panic in place ─────────────────────────────

// Run `fn(a, b)` under a handler of its own, on this thread. A panic inside
// unwinds the frames `fn` pushed and releases the access it took, and no
// more, then comes back here as a message; the caller's frame, its ensures
// and its locks are left exactly as they were.
RaskCaughtPanic *rask_panic_catch(void (*fn)(void *, void *), void *a, void *b) {
    struct RaskPanicCtx saved = panic_ctx;
    RaskCaughtPanic *volatile caught = NULL;
    if (setjmp(panic_ctx.buf) == 0) {
        panic_ctx.active  = 1;
        panic_ctx.message = NULL;
        panic_ctx.floor   = tl_unwind;
        panic_ctx.access_floor = tl_held_access;
        panic_ctx.site    = call_site;
        fn(a, b);
    } else {
        catch_landed();
        caught = (RaskCaughtPanic *)malloc(sizeof(RaskCaughtPanic));
        caught->message = panic_ctx.message ? panic_ctx.message : strdup("(unknown panic)");
        caught->located = panic_ctx.located;
        panic_ctx.message = NULL;
    }
    panic_ctx = saved;
    return caught;
}

void rask_panic_discard(RaskCaughtPanic *caught) {
    if (!caught) return;
    free(caught->message);
    free(caught);
}
