// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Synchronization primitives (conc.sync/SY1-SY4).
//
// Mutex<T>:   exclusive access via `with` blocks (conc.sync/MX1-MX2)
// Shared<T>:  multiple-reader / exclusive-writer via `with` blocks (conc.sync/R1-R3)
//
// Primary access is `with`-based blocks (conc.sync/WS1-WS4): the protected data
// is only reachable inside the block, preventing reference escapes.
// Non-blocking variants (try_read/try_write) take a closure.

#include "rask_runtime.h"
#include "sim.h"

#include <stdlib.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <pthread.h>

// The program's own `Shared` and `Mutex` values, as the trace sees them
// (sim/TR2). Traced here rather than in sim.h's wrappers, which every internal
// wait goes through too: a join's wait is not a lock the program took.
static inline void user_rdlock(pthread_rwlock_t *l, const char *what) {
    rask_task_rwlock_rdlock(l, what);
    RASK_SIM_TRACE("acquire", what, l);
}
static inline void user_wrlock(pthread_rwlock_t *l, const char *what) {
    rask_task_rwlock_wrlock(l, what);
    RASK_SIM_TRACE("acquire", what, l);
}
static inline void user_rwunlock(pthread_rwlock_t *l) {
    RASK_SIM_TRACE("release", NULL, l);
    rask_task_rwlock_unlock(l);
}
static inline void user_lock(pthread_mutex_t *m, const char *what) {
    rask_task_mutex_lock(m, what);
    RASK_SIM_TRACE("acquire", what, m);
}
static inline void user_unlock(pthread_mutex_t *m) {
    RASK_SIM_TRACE("release", NULL, m);
    rask_task_mutex_unlock(m);
}

// ─── Every box ─────────────────────────────────────────────
//
// Each box struct starts with its own release, so a box holding another box
// can let go of it without knowing which strategy the inner one has. The outer
// box's payload kind only says "a box" (#1302).

typedef struct RaskBoxHeader {
    void (*release)(void *box);
} RaskBoxHeader;

static void mutex_release(void *box);
static void shared_release(void *box);
static void cell_release(void *box);

// ─── Mutex ─────────────────────────────────────────────────

struct RaskMutex {
    RaskBoxHeader   header;
    pthread_mutex_t lock;
    void           *data;
    int64_t         data_size;
    int64_t         data_align;
    _Atomic int64_t refcount;
    // What the payload owns, so the last release can give it back. See
    // `box_payload_free`.
    RaskElemStrs    payload;
};

// A box owns its payload: `Shared.mutex(Map.new())` moves the map in, and only
// the runtime knows when the *last* reference goes, which is when the map has
// to be given back. What the payload owns, and where, comes from lowering at
// construction as the same element description a `Vec` of that type carries,
// so a payload that is a struct holding a string, an optional vector or another
// box is released the way it would be as a vector element.
static void box_payload_free(const RaskElemStrs *payload, void *data) {
    if (!data || !payload->offsets) return;
    rask_owned_release_all((char *)data, payload->offsets, payload->count);
}

RaskMutex *rask_mutex_new(const void *initial_data, int64_t data_size, int64_t data_align) {
    if (data_size <= 0) {
        rask_panic("Mutex data size must be positive");
    }

    RaskMutex *m = (RaskMutex *)rask_alloc(sizeof(RaskMutex));
    *m = (RaskMutex){
        .header = { .release = mutex_release },
        .data_size = data_size,
        .data_align = data_align,
        .data = rask_alloc_aligned(data_size, data_align),
        .payload = { NULL, 0, 0 },
    };
    pthread_mutex_init(&m->lock, NULL);
    atomic_store(&m->refcount, 1);
    memcpy(m->data, initial_data, (size_t)data_size);
    return m;
}

void rask_mutex_free(RaskMutex *m) {
    if (!m) return;
    if (atomic_fetch_sub(&m->refcount, 1) > 1) return;
    pthread_mutex_destroy(&m->lock);
    box_payload_free(&m->payload, m->data);
    rask_free(m->data);
    rask_free(m);
}

// ─── Shared (RwLock) ───────────────────────────────────────

struct RaskShared {
    RaskBoxHeader    header;
    pthread_rwlock_t lock;
    void            *data;
    int64_t          data_size;
    int64_t          data_align;
    _Atomic int64_t  refcount;
    RaskElemStrs     payload;
};

RaskShared *rask_shared_new(const void *initial_data, int64_t data_size, int64_t data_align) {
    if (data_size <= 0) {
        rask_panic("Shared data size must be positive");
    }

    RaskShared *s = (RaskShared *)rask_alloc(sizeof(RaskShared));
    *s = (RaskShared){
        .header = { .release = shared_release },
        .data_size = data_size,
        .data_align = data_align,
        .data = rask_alloc_aligned(data_size, data_align),
        .payload = { NULL, 0, 0 },
    };
    pthread_rwlock_init(&s->lock, NULL);
    atomic_store(&s->refcount, 1);
    memcpy(s->data, initial_data, (size_t)data_size);
    return s;
}

void rask_shared_free(RaskShared *s) {
    if (!s) return;
    if (atomic_fetch_sub(&s->refcount, 1) > 1) return;
    pthread_rwlock_destroy(&s->lock);
    box_payload_free(&s->payload, s->data);
    rask_free(s->data);
    rask_free(s);
}

// ─── i64-based codegen wrappers ────────────────────────────
//
// Rask closure layout (see closures.rs): [func_ptr | env...]
// Calling convention: func_ptr(env_ptr, args...) where env_ptr = closure + 8.
// Only the non-blocking `try_*` forms take a closure; every blocking access
// is an acquire/release pair around code in the caller's frame.

typedef int64_t (*RaskClosureFn1)(int64_t env, int64_t arg);

int64_t rask_shared_clone_i64(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    atomic_fetch_add(&s->refcount, 1);
    return shared;
}

void rask_shared_drop_i64(int64_t shared) {
    rask_shared_free((RaskShared *)(intptr_t)shared);
}

// ─── Staged access (conc.sync/ST1–ST4) ─────────────────────
//
// `with box.staged() as v { … }` binds a working copy under the exclusive lock:
// a clone of the payload, so the body's writes and replacements touch nothing
// the box holds (ST1). Every non-panic exit commits it as one move, releasing
// the value it replaces (ST2); unwinding releases the copy instead (ST3), so a
// panic between two field writes leaves survivors the last committed state
// rather than a half-written one.
//
// The commit/discard split rides the machinery already here: codegen schedules
// the commit as the block's inline cleanup, which every ordinary exit chains
// through, and the acquire registers the *discard* on the held-access stack that
// `rask_panic` drains. A panic therefore skips the commit and runs the discard
// without either path knowing about the other.
//
// The copy is made one of two ways. When the payload's clone runs no program
// code, `_acquire` copies the bytes and retains what they own. When it does (a
// `clone` the program wrote, anywhere inside), `_open` takes the lock and hands
// back the payload's address; the compiled code calls that clone, stores the
// result in the working copy and says so with `rask_staged_filled`. Until then
// the working copy holds nothing, and a panic in the clone releases nothing.
//
// One frame per live staged block, on a per-thread stack. conc.sync/DL1 rejects
// nested `with` on sync boxes, so the depth is one in practice; a list costs
// nothing and keeps a lock taken through a function call honest.

typedef struct StagedFrame {
    int64_t             handle;   // the box, as codegen names it
    void               *scratch;  // the working copy
    void               *payload;  // where a commit puts it back
    const RaskElemStrs *owned;    // what a payload owns, to clone and release
    int64_t             size;
    int                 filled;   // the working copy holds a value
    struct StagedFrame *next;
} StagedFrame;

static __thread StagedFrame *tl_staged = NULL;

// The running task's staged frames, moved with it when it parks — see
// rask_task_tls_swap in panic.c.
void *rask_staged_stack_swap(void *head) {
    void *old = tl_staged;
    tl_staged = (StagedFrame *)head;
    return old;
}

// Set a working copy aside, empty, and hand back its address. The caller has
// already taken the lock.
static int64_t staged_begin(int64_t handle, void *payload, const RaskElemStrs *owned,
                            int64_t size, int64_t align, RaskReleaseFn discard) {
    StagedFrame *f = (StagedFrame *)malloc(sizeof(StagedFrame));
    void *scratch = rask_alloc_aligned(size, align);
    if (!f || !scratch) {
        rask_panic("out of memory staging a locked value");
    }
    *f = (StagedFrame){
        .handle = handle,
        .scratch = scratch,
        .payload = payload,
        .owned = owned,
        .size = size,
        .filled = 0,
        .next = tl_staged,
    };
    tl_staged  = f;
    rask_access_push(discard, handle);
    return (int64_t)(intptr_t)scratch;
}

static StagedFrame *staged_find(int64_t handle) {
    for (StagedFrame *f = tl_staged; f; f = f->next) {
        if (f->handle == handle) return f;
    }
    return NULL;
}

// The runtime's copy: the bytes, with what they own retained.
static int64_t staged_begin_copy(int64_t handle, void *payload, const RaskElemStrs *owned,
                                 int64_t size, int64_t align, RaskReleaseFn discard) {
    int64_t at = staged_begin(handle, payload, owned, size, align, discard);
    StagedFrame *f = tl_staged;
    memcpy(f->scratch, payload, (size_t)size);
    rask_owned_retain_all((char *)f->scratch, owned->offsets, owned->count);
    f->filled = 1;
    return at;
}

// The compiled code stored its clone in this box's working copy.
void rask_staged_filled(int64_t handle) {
    StagedFrame *f = staged_find(handle);
    if (f) f->filled = 1;
}

// Unlink this box's frame. Returns NULL when there isn't one, which means the
// block already exited — a commit and a discard both racing one exit is the bug
// this guards, and doing nothing twice is the safe answer.
static StagedFrame *staged_take(int64_t handle) {
    StagedFrame **link = &tl_staged;
    while (*link) {
        if ((*link)->handle == handle) {
            StagedFrame *f = *link;
            *link = f->next;
            return f;
        }
        link = &(*link)->next;
    }
    return NULL;
}

static void staged_free(StagedFrame *f) {
    rask_realloc(f->scratch, f->size, 0);
    free(f);
}

// ST2: release the value the copy replaces, move the copy in, then unlock.
// `rask_access_pop` cancels the discard this box registered — the block exited
// the ordinary way.
static int staged_commit(int64_t handle) {
    StagedFrame *f = staged_take(handle);
    if (!f) return 0;
    rask_owned_release_all((char *)f->payload, f->owned->offsets, f->owned->count);
    memcpy(f->payload, f->scratch, (size_t)f->size);
    staged_free(f);
    rask_access_pop(handle);
    return 1;
}

// ST3: release the copy uncommitted. Reached from the unwind drain, so the
// access entry is already gone.
static int staged_abandon(int64_t handle) {
    StagedFrame *f = staged_take(handle);
    if (!f) return 0;
    if (f->filled) {
        rask_owned_release_all((char *)f->scratch, f->owned->offsets, f->owned->count);
    }
    staged_free(f);
    return 1;
}

void rask_mutex_staged_discard(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    if (staged_abandon(mutex)) {
        user_unlock(&m->lock);
    }
}

int64_t rask_mutex_staged_acquire(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    user_lock(&m->lock, "Mutex lock");
    return staged_begin_copy(mutex, m->data, &m->payload, m->data_size, m->data_align, rask_mutex_staged_discard);
}

int64_t rask_mutex_staged_open(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    user_lock(&m->lock, "Mutex lock");
    staged_begin(mutex, m->data, &m->payload, m->data_size, m->data_align, rask_mutex_staged_discard);
    return (int64_t)(intptr_t)m->data;
}

// The working copy's address, for a word-sized payload codegen loaded into a
// local and has to store back before the commit.
int64_t rask_mutex_staged_data(int64_t mutex) {
    StagedFrame *f = staged_find(mutex);
    if (f) return (int64_t)(intptr_t)f->scratch;
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    return (int64_t)(intptr_t)m->data;
}

void rask_mutex_staged_commit(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    if (staged_commit(mutex)) {
        user_unlock(&m->lock);
    }
}

void rask_shared_staged_discard(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    if (staged_abandon(shared)) {
        user_rwunlock(&s->lock);
    }
}

int64_t rask_shared_staged_acquire(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    user_wrlock(&s->lock, "Shared write");
    return staged_begin_copy(shared, s->data, &s->payload, s->data_size, s->data_align, rask_shared_staged_discard);
}

int64_t rask_shared_staged_open(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    user_wrlock(&s->lock, "Shared write");
    staged_begin(shared, s->data, &s->payload, s->data_size, s->data_align, rask_shared_staged_discard);
    return (int64_t)(intptr_t)s->data;
}

int64_t rask_shared_staged_data(int64_t shared) {
    StagedFrame *f = staged_find(shared);
    if (f) return (int64_t)(intptr_t)f->scratch;
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    return (int64_t)(intptr_t)s->data;
}

void rask_shared_staged_commit(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    if (staged_commit(shared)) {
        user_rwunlock(&s->lock);
    }
}

// ─── Mutex i64/ptr codegen wrappers ──────────────────────

int64_t rask_mutex_new_ptr(int64_t data_ptr, int64_t data_size, const int32_t *owned,
                           int64_t n_owned, int64_t data_align) {
    RaskMutex *m = rask_mutex_new((const void *)(intptr_t)data_ptr, data_size, data_align);
    m->payload = (RaskElemStrs){ owned, n_owned, data_align };
    return (int64_t)(intptr_t)m;
}

// Acquire/release pair for every blocking access under `Mutex`: the `with`
// block or the chained expression runs in the caller's frame, so it returns
// aggregates (a `T or E` result) through the normal ABI. Acquire locks and
// hands back the data pointer; release unlocks.
int64_t rask_mutex_acquire(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    user_lock(&m->lock, "Mutex lock");
    // U3/U4: a panic before the inline release would leave this held forever.
    rask_access_push(rask_mutex_release, mutex);
    return (int64_t)(intptr_t)m->data;
}

void rask_mutex_release(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    rask_access_pop(mutex);
    user_unlock(&m->lock);
}

// The payload's address without touching the lock. `with m.lock() as v { ... }`
// loads a word-sized payload into a local, so the local has to be written back
// before the lock is released — and acquire already consumed its own result.
// Only ever called while the lock is held.
int64_t rask_mutex_data(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    return (int64_t)(intptr_t)m->data;
}

// `m.try_read(f)` / `try_write(f)` (conc.sync/R3): take the lock if it is
// free and hand back the payload's address, or 0 if someone holds it. The
// closure runs in the caller's frame, which then calls rask_mutex_release; the
// access is registered so a panic inside the closure still unlocks (U3/U4).
int64_t rask_mutex_try_acquire(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    if (rask_task_mutex_trylock(&m->lock) != 0) return 0;
    RASK_SIM_TRACE("acquire", "Mutex try_lock", &m->lock);
    rask_access_push(rask_mutex_release, mutex);   // U3/U4
    return (int64_t)(intptr_t)m->data;
}

int64_t rask_mutex_clone(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    atomic_fetch_add(&m->refcount, 1);
    return mutex;
}

void rask_mutex_drop(int64_t mutex) {
    rask_mutex_free((RaskMutex *)(intptr_t)mutex);
}

// ─── Pointer-based wrappers for aggregate types ──────────
//
// These work with any data size. Every access hands back the payload's address
// inside the box, not a copy, so writes land in place.

int64_t rask_shared_new_ptr(int64_t data_ptr, int64_t data_size, const int32_t *owned,
                            int64_t n_owned, int64_t data_align) {
    RaskShared *s = rask_shared_new((const void *)(intptr_t)data_ptr, data_size, data_align);
    s->payload = (RaskElemStrs){ owned, n_owned, data_align };
    return (int64_t)(intptr_t)s;
}

// Acquire/release for the direct `shared.read()/.write()` guard form, mirroring
// the Mutex pair. The following method or field access runs in the caller's
// frame so it can return aggregates. Read takes a shared lock, write exclusive.
int64_t rask_shared_read_acquire(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    user_rdlock(&s->lock, "Shared read");
    rask_access_push(rask_shared_release, shared);   // U3/U4
    return (int64_t)(intptr_t)s->data;
}

int64_t rask_shared_write_acquire(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    user_wrlock(&s->lock, "Shared write");
    rask_access_push(rask_shared_release, shared);   // U3/U4
    return (int64_t)(intptr_t)s->data;
}

// The payload's address without touching the lock — the Shared counterpart of
// rask_mutex_data. Only ever called while the lock is held.
int64_t rask_shared_data(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    return (int64_t)(intptr_t)s->data;
}

void rask_shared_release(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    rask_access_pop(shared);
    user_rwunlock(&s->lock);
}

// Non-blocking acquire for `try_read`/`try_write` (conc.sync/R3): the
// payload's address with the lock held, or 0 if contended. The caller runs the
// closure and then calls rask_shared_release.
int64_t rask_shared_try_read_acquire(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    if (rask_task_rwlock_tryrdlock(&s->lock) != 0) return 0;
    RASK_SIM_TRACE("acquire", "Shared try_read", &s->lock);
    rask_access_push(rask_shared_release, shared);   // U3/U4
    return (int64_t)(intptr_t)s->data;
}

int64_t rask_shared_try_write_acquire(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    if (rask_task_rwlock_trywrlock(&s->lock) != 0) return 0;
    RASK_SIM_TRACE("acquire", "Shared try_write", &s->lock);
    rask_access_push(rask_shared_release, shared);   // U3/U4
    return (int64_t)(intptr_t)s->data;
}


// ─── Cell ───────────────────────────────────────────────────
//
// The `Local` strategy of `Shared`. No lock — a `Local` box never leaves its
// task, so `get`/`set` are a plain copy in and out of a heap slot, and the
// handle count needs no atomics. The slot keeps the value at a stable address,
// which is what lets a `const` binding hand out a mutable interior.

typedef struct {
    RaskBoxHeader header;
    int64_t       data_size;
    int64_t       data_align;
    void         *data;
    RaskElemStrs  payload;
    int64_t       refcount;
} RaskCell;

int64_t rask_cell_new(int64_t data_ptr, int64_t data_size, const int32_t *owned,
                      int64_t n_owned, int64_t data_align) {
    if (data_size <= 0) rask_panic("Shared data size must be positive");
    RaskCell *c = (RaskCell *)rask_alloc(sizeof(RaskCell));
    *c = (RaskCell){
        .header = { .release = cell_release },
        .data_size = data_size,
        .data_align = data_align,
        .data = rask_alloc_aligned(data_size, data_align),
        .payload = { owned, n_owned, data_align },
        .refcount = 1,
    };
    if (data_ptr) {
        memcpy(c->data, (const void *)(intptr_t)data_ptr, (size_t)data_size);
    } else {
        memset(c->data, 0, (size_t)data_size);
    }
    return (int64_t)(intptr_t)c;
}

// The slot's address. Codegen loads a scalar through it, or copies an
// aggregate out of it — same convention as Shared's guard pointer.
int64_t rask_cell_get(int64_t cell) {
    RaskCell *c = (RaskCell *)(intptr_t)cell;
    RASK_CHECK_NONNULL(c, "Cell.get: cell is null");
    return (int64_t)(intptr_t)c->data;
}

void rask_cell_set(int64_t cell, int64_t data_ptr) {
    RaskCell *c = (RaskCell *)(intptr_t)cell;
    RASK_CHECK_NONNULL(c, "Cell.set: cell is null");
    if (data_ptr) {
        memcpy(c->data, (const void *)(intptr_t)data_ptr, (size_t)c->data_size);
    }
}

// Copy the old value out, then swap the new one in. The old value goes to the
// caller's own destination: returning it by address meant allocating a block
// for it, which the caller copied out of and nobody freed — every `replace`
// leaked its payload's width.
void rask_cell_replace(int64_t cell, int64_t data_ptr, int64_t out) {
    RaskCell *c = (RaskCell *)(intptr_t)cell;
    RASK_CHECK_NONNULL(c, "Cell.replace: cell is null");
    if (out) memcpy((void *)(intptr_t)out, c->data, (size_t)c->data_size);
    if (data_ptr) {
        memcpy(c->data, (const void *)(intptr_t)data_ptr, (size_t)c->data_size);
    }
}

// `take` consumes the box and yields what it held (conc.sync/SH9). The payload
// goes to the caller's destination first, then the box goes away, which is why
// it needs the out-param: handing back a pointer into the block would need the
// block kept alive to keep the pointer valid.
//
// Only a box holding a linear value can be taken, and such a box can't be
// cloned, so this is the last handle. No `box_payload_free`: whatever the
// payload owns is the caller's now.
void rask_cell_take(int64_t cell, int64_t out) {
    RaskCell *c = (RaskCell *)(intptr_t)cell;
    RASK_CHECK_NONNULL(c, "Shared.take: box is null");
    if (out) memcpy((void *)(intptr_t)out, c->data, (size_t)c->data_size);
    rask_free(c->data);
    rask_free(c);
}

int64_t rask_cell_clone(int64_t cell) {
    RaskCell *c = (RaskCell *)(intptr_t)cell;
    RASK_CHECK_NONNULL(c, "Shared.clone: cell is null");
    c->refcount++;
    return cell;
}

void rask_cell_free(int64_t cell) {
    RaskCell *c = (RaskCell *)(intptr_t)cell;
    if (!c) return;
    if (--c->refcount > 0) return;
    box_payload_free(&c->payload, c->data);
    rask_free(c->data);
    rask_free(c);
}

// ─── get / set / replace under a lock ──────────────────────────────────────
//
// conc.sync puts these on `Shared<T, S>` for every strategy, not just `Local`.
// The `Local` versions above are a plain copy in and out of a heap slot; under
// a lock they are the same copy with the lock held. Without these, `get` on a
// locking box type-checked and then failed to link (`Function not found:
// Shared_get`) — the interpreter answered it because it has one uniform box.
//
// `get` returns the slot's address, matching the Cell and guard-pointer
// convention: codegen loads a scalar through it or copies an aggregate out. The
// lock is released before the caller reads, which is the same window `read()`
// hands out for an inline access — a single-expression shorthand, not a
// critical section (CE6).

int64_t rask_shared_get(int64_t shared) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    RASK_CHECK_NONNULL(s, "Shared.get: box is null");
    return (int64_t)(intptr_t)s->data;
}

void rask_shared_set(int64_t shared, int64_t data_ptr) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    RASK_CHECK_NONNULL(s, "Shared.set: box is null");
    if (!data_ptr) return;
    user_wrlock(&s->lock, "Shared write");
    memcpy(s->data, (const void *)(intptr_t)data_ptr, (size_t)s->data_size);
    user_rwunlock(&s->lock);
}

void rask_shared_replace(int64_t shared, int64_t data_ptr, int64_t out) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    RASK_CHECK_NONNULL(s, "Shared.replace: box is null");
    user_wrlock(&s->lock, "Shared write");
    if (out) memcpy((void *)(intptr_t)out, s->data, (size_t)s->data_size);
    if (data_ptr) {
        memcpy(s->data, (const void *)(intptr_t)data_ptr, (size_t)s->data_size);
    }
    user_rwunlock(&s->lock);
}

int64_t rask_mutex_get(int64_t mutex) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    RASK_CHECK_NONNULL(m, "Shared.get: box is null");
    return (int64_t)(intptr_t)m->data;
}

void rask_mutex_set(int64_t mutex, int64_t data_ptr) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    RASK_CHECK_NONNULL(m, "Shared.set: box is null");
    if (!data_ptr) return;
    user_lock(&m->lock, "Mutex lock");
    memcpy(m->data, (const void *)(intptr_t)data_ptr, (size_t)m->data_size);
    user_unlock(&m->lock);
}

void rask_mutex_replace(int64_t mutex, int64_t data_ptr, int64_t out) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    RASK_CHECK_NONNULL(m, "Shared.replace: box is null");
    user_lock(&m->lock, "Mutex lock");
    if (out) memcpy((void *)(intptr_t)out, m->data, (size_t)m->data_size);
    if (data_ptr) {
        memcpy(m->data, (const void *)(intptr_t)data_ptr, (size_t)m->data_size);
    }
    user_unlock(&m->lock);
}

void rask_shared_take(int64_t shared, int64_t out) {
    RaskShared *s = (RaskShared *)(intptr_t)shared;
    RASK_CHECK_NONNULL(s, "Shared.take: box is null");
    if (out) memcpy((void *)(intptr_t)out, s->data, (size_t)s->data_size);
    pthread_rwlock_destroy(&s->lock);
    rask_free(s->data);
    rask_free(s);
}

void rask_mutex_take(int64_t mutex, int64_t out) {
    RaskMutex *m = (RaskMutex *)(intptr_t)mutex;
    RASK_CHECK_NONNULL(m, "Shared.take: box is null");
    if (out) memcpy((void *)(intptr_t)out, m->data, (size_t)m->data_size);
    pthread_mutex_destroy(&m->lock);
    rask_free(m->data);
    rask_free(m);
}

// A locking box leaving for another task as a clone of this one (#2352): a
// closure in its payload that captured a link, a `Local` box or a `@local`
// value would be called from there. The payload is read under the box's lock,
// since other tasks may already hold clones, except where this task holds the
// lock itself. The lock goes on the held-access list, so a refusal's panic
// releases it.
void rask_box_refuse_crossing(int64_t box, int is_mutex) {
    if (!box) return;
    const RaskElemStrs *payload = is_mutex ? &((RaskMutex *)(intptr_t)box)->payload
                                           : &((RaskShared *)(intptr_t)box)->payload;
    if (!rask_owned_may_hold_closure(payload->offsets, payload->count)) return;
    if (rask_access_held(box)) {
        void *data = is_mutex ? ((RaskMutex *)(intptr_t)box)->data : ((RaskShared *)(intptr_t)box)->data;
        rask_owned_refuse_crossing((char *)data, payload->offsets, payload->count);
    } else if (is_mutex) {
        char *data = (char *)(intptr_t)rask_mutex_acquire(box);
        rask_owned_refuse_crossing(data, payload->offsets, payload->count);
        rask_mutex_release(box);
    } else {
        char *data = (char *)(intptr_t)rask_shared_read_acquire(box);
        rask_owned_refuse_crossing(data, payload->offsets, payload->count);
        rask_shared_release(box);
    }
}

// The three releases a box header points at.
static void mutex_release(void *box) { rask_mutex_free((RaskMutex *)box); }
static void shared_release(void *box) { rask_shared_free((RaskShared *)box); }
static void cell_release(void *box) { rask_cell_free((int64_t)(intptr_t)box); }
