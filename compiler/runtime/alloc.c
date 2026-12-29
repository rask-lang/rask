// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Heap allocator with swappable backend and stats tracking.
//
// Default backend: malloc/realloc/free.
// Call rask_allocator_set() before any allocations to swap in a custom
// allocator (arena, pool, debug, etc.). Not thread-safe to swap — do it
// once at startup.
//
// Stats are tracked with atomics so concurrent allocations don't lose counts.
// Peak tracking uses a compare-and-swap loop.

#include "rask_runtime.h"

#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <stdatomic.h>
#include <stdint.h>
#if defined(__linux__) || defined(__APPLE__)
#include <dlfcn.h>
#endif

// ─── Default allocator (malloc) ────────────────────────────

// What `malloc` promises on every platform the runtime builds for. A request at
// or under it takes the ordinary path, so only an `@align(N)` type past 16
// pays for the aligned one.
#define MALLOC_ALIGN 16

static void *default_alloc(int64_t size, void *ctx) {
    (void)ctx;
    return malloc((size_t)size);
}

static void *default_realloc(void *ptr, int64_t old_size, int64_t new_size, void *ctx) {
    (void)ctx;
    (void)old_size;
    return realloc(ptr, (size_t)new_size);
}

static void default_free(void *ptr, void *ctx) {
    (void)ctx;
    free(ptr);
}

// `free` takes a `posix_memalign` block on glibc, musl and macOS, so an
// over-aligned block needs no free of its own.
static void *default_alloc_aligned(int64_t size, int64_t align, void *ctx) {
    (void)ctx;
    void *ptr = NULL;
    if (posix_memalign(&ptr, (size_t)align, (size_t)size) != 0) return NULL;
    return ptr;
}

// ─── Active allocator ──────────────────────────────────────

static RaskAllocator active_allocator = {
    .alloc   = default_alloc,
    .realloc = default_realloc,
    .free    = default_free,
    .alloc_aligned = default_alloc_aligned,
    .live_blocks = NULL,
    .report_leaks = NULL,
    .ctx     = NULL,
};

// ─── Stats (atomic for thread safety) ──────────────────────

static atomic_int_least64_t stat_alloc_count;
static atomic_int_least64_t stat_free_count;
static atomic_int_least64_t stat_bytes_allocated;
static atomic_int_least64_t stat_bytes_freed;
static atomic_int_least64_t stat_current_bytes;
static atomic_int_least64_t stat_peak_bytes;

static void stats_track_alloc(int64_t size) {
    atomic_fetch_add_explicit(&stat_alloc_count, 1, memory_order_relaxed);
    atomic_fetch_add_explicit(&stat_bytes_allocated, size, memory_order_relaxed);
    int64_t current = atomic_fetch_add_explicit(&stat_current_bytes, size,
                                                 memory_order_relaxed) + size;
    // CAS loop to update peak
    int64_t peak = atomic_load_explicit(&stat_peak_bytes, memory_order_relaxed);
    while (current > peak) {
        if (atomic_compare_exchange_weak_explicit(&stat_peak_bytes, &peak, current,
                                                   memory_order_relaxed,
                                                   memory_order_relaxed)) {
            break;
        }
    }
}

static void stats_track_free(int64_t size) {
    atomic_fetch_add_explicit(&stat_free_count, 1, memory_order_relaxed);
    atomic_fetch_add_explicit(&stat_bytes_freed, size, memory_order_relaxed);
    atomic_fetch_sub_explicit(&stat_current_bytes, size, memory_order_relaxed);
}

// ─── Public API ────────────────────────────────────────────

void rask_allocator_set(const RaskAllocator *a) {
    active_allocator = *a;
}

int rask_allocator_live(int64_t *count, int64_t *bytes) {
    if (!active_allocator.live_blocks) return 0;
    *count = active_allocator.live_blocks(bytes, active_allocator.ctx);
    return 1;
}

void rask_alloc_stats(RaskAllocStats *out) {
    out->alloc_count    = atomic_load_explicit(&stat_alloc_count, memory_order_relaxed);
    out->free_count     = atomic_load_explicit(&stat_free_count, memory_order_relaxed);
    out->bytes_allocated = atomic_load_explicit(&stat_bytes_allocated, memory_order_relaxed);
    out->bytes_freed    = atomic_load_explicit(&stat_bytes_freed, memory_order_relaxed);
    out->peak_bytes     = atomic_load_explicit(&stat_peak_bytes, memory_order_relaxed);
}


// ─── Leak tracing ──────────────────────────────────────────
//
// `RASK_LEAK_CHECK=1` says *how many* allocations a program still holds;
// `RASK_LEAK_TRACE=1` says where they came from. 151 suite files leak and the
// count alone gives a bisect and nothing else, so this records the caller of
// every live allocation and groups the survivors by it at exit.
//
// The site is `__builtin_return_address(0)` inside the allocator, which is the
// runtime function that asked — `rask_vec_new`, `rask_string_from_parts`,
// `rask_closure_alloc`. Symbolized with `dladdr` when the binary exports it,
// and printed as an address otherwise (`nm -C <binary> | grep <addr>` finishes
// the job, or `addr2line -fe <binary> <addr>`).
//
// Off by default and by construction: without the environment variable nothing
// is recorded and the table is never touched.

#define LEAK_TRACE_SLOTS (1 << 17)

// The symbol an address falls in, or NULL when the binary doesn't say. A static
// link keeps its symbol table but exports nothing, so `dladdr` usually answers
// NULL there and the address gets printed instead.
static const char *rask_symbol_name(void *addr) {
#if defined(__linux__) || defined(__APPLE__)
    Dl_info info;
    if (dladdr(addr, &info) && info.dli_sname) return info.dli_sname;
#endif
    (void)addr;
    return NULL;
}

typedef struct {
    void   *ptr;   // NULL for a free slot
    int64_t size;
    void   *site;
} LeakSlot;

static LeakSlot *leak_slots;
static int rask_leak_trace_enabled;
static int leak_trace_overflowed;

void rask_leak_trace_init(void) {
    const char *env = getenv("RASK_LEAK_TRACE");
    if (!env || env[0] == '0' || env[0] == '\0') return;
    leak_slots = (LeakSlot *)calloc(LEAK_TRACE_SLOTS, sizeof(LeakSlot));
    rask_leak_trace_enabled = leak_slots != NULL;
}

static size_t leak_hash(void *ptr) {
    uintptr_t x = (uintptr_t)ptr >> 4;
    x *= 0x9E3779B97F4A7C15ull;
    return (size_t)(x >> 40) & (LEAK_TRACE_SLOTS - 1);
}

static void leak_trace_record(void *ptr, int64_t size, void *site) {
    if (!rask_leak_trace_enabled || !ptr) return;
    size_t i = leak_hash(ptr);
    for (size_t probe = 0; probe < LEAK_TRACE_SLOTS; probe++) {
        size_t at = (i + probe) & (LEAK_TRACE_SLOTS - 1);
        if (leak_slots[at].ptr == NULL || leak_slots[at].ptr == ptr) {
            leak_slots[at].ptr = ptr;
            leak_slots[at].size = size;
            leak_slots[at].site = site;
            return;
        }
    }
    leak_trace_overflowed = 1;
}

static void leak_trace_forget(void *ptr) {
    if (!rask_leak_trace_enabled || !ptr) return;
    size_t i = leak_hash(ptr);
    for (size_t probe = 0; probe < LEAK_TRACE_SLOTS; probe++) {
        size_t at = (i + probe) & (LEAK_TRACE_SLOTS - 1);
        if (leak_slots[at].ptr == ptr) {
            // Tombstone-free deletion isn't safe with linear probing, so the
            // slot keeps its place and only loses its pointer. A run long
            // enough to fill the table says so instead of lying.
            leak_slots[at].ptr = NULL;
            return;
        }
        if (leak_slots[at].ptr == NULL) return;
    }
}

// Group the survivors by allocation site, most allocations first.
void rask_leak_trace_report(void) {
    // An allocator that knows its own callers says where, better than a
    // return address can: under the interpreter that is libffi's.
    if (active_allocator.report_leaks) {
        active_allocator.report_leaks(active_allocator.ctx);
        return;
    }
    if (!rask_leak_trace_enabled) return;
    typedef struct { void *site; int64_t count; int64_t bytes; } LeakGroup;
    LeakGroup groups[256];
    int n_groups = 0;
    for (size_t i = 0; i < LEAK_TRACE_SLOTS; i++) {
        if (!leak_slots[i].ptr) continue;
        int found = -1;
        for (int g = 0; g < n_groups; g++) {
            if (groups[g].site == leak_slots[i].site) { found = g; break; }
        }
        if (found < 0) {
            if (n_groups == 256) continue;
            found = n_groups++;
            groups[found].site = leak_slots[i].site;
            groups[found].count = 0;
            groups[found].bytes = 0;
        }
        groups[found].count++;
        groups[found].bytes += leak_slots[i].size;
    }
    if (n_groups == 0) return;
    for (int a = 0; a < n_groups; a++) {
        for (int b = a + 1; b < n_groups; b++) {
            if (groups[b].count > groups[a].count) {
                LeakGroup t = groups[a];
                groups[a] = groups[b];
                groups[b] = t;
            }
        }
    }
    fprintf(stderr, "  still held, by the runtime function that allocated it:\n");
    for (int g = 0; g < n_groups; g++) {
        const char *name = rask_symbol_name(groups[g].site);
        if (name) {
            fprintf(stderr, "    %lld allocation%s, %lld bytes — %s\n",
                    (long long)groups[g].count, groups[g].count == 1 ? "" : "s",
                    (long long)groups[g].bytes, name);
        } else {
            fprintf(stderr, "    %lld allocation%s, %lld bytes — %p (addr2line -fe <binary> %p)\n",
                    (long long)groups[g].count, groups[g].count == 1 ? "" : "s",
                    (long long)groups[g].bytes, groups[g].site, groups[g].site);
        }
    }
    if (leak_trace_overflowed) {
        fprintf(stderr, "    (the trace table filled up — counts are a lower bound)\n");
    }
    fflush(stderr);
}

// The four entries share these, so each records its *own* caller as the
// allocation site. One calling another would name the inner entry instead,
// and every Vec's buffer would trace to `rask_alloc_aligned`.
static void *alloc_at(int64_t size, int64_t align, void *site) {
    if (size <= 0) {
        return NULL;
    }
    void *ptr;
    if (align <= MALLOC_ALIGN) {
        ptr = active_allocator.alloc(size, active_allocator.ctx);
    } else {
        if (!active_allocator.alloc_aligned) {
            rask_panic_fmt("rask: the installed allocator can't align to %lld bytes "
                           "(it has no `alloc_aligned`)", (long long)align);
        }
        ptr = active_allocator.alloc_aligned(size, align, active_allocator.ctx);
    }
    if (!ptr) {
        fprintf(stderr, "rask: allocation failed (%lld bytes)\n", (long long)size);
        abort();
    }
    stats_track_alloc(size);
    leak_trace_record(ptr, size, site);
    return ptr;
}

static void release_at(void *ptr, int64_t size) {
    if (!ptr) return;
    active_allocator.free(ptr, active_allocator.ctx);
    if (size > 0) stats_track_free(size);
    leak_trace_forget(ptr);
}

static void *realloc_at(void *ptr, int64_t old_size, int64_t new_size, int64_t align,
                        void *site) {
    if (new_size <= 0) {
        release_at(ptr, old_size);
        return NULL;
    }
    // There is no aligned `realloc`, so a block past 16 moves by hand: a
    // fresh aligned block, the bytes both sizes share, and the old one freed.
    if (align > MALLOC_ALIGN) {
        void *fresh = alloc_at(new_size, align, site);
        if (ptr) {
            int64_t keep = old_size < new_size ? old_size : new_size;
            if (keep > 0) memcpy(fresh, ptr, (size_t)keep);
            release_at(ptr, old_size);
        }
        return fresh;
    }
    void *new_ptr = active_allocator.realloc(ptr, old_size, new_size,
                                              active_allocator.ctx);
    if (!new_ptr) {
        fprintf(stderr, "rask: reallocation failed (%lld bytes)\n", (long long)new_size);
        abort();
    }
    // Track the delta
    if (old_size > 0) stats_track_free(old_size);
    stats_track_alloc(new_size);
    leak_trace_forget(ptr);
    leak_trace_record(new_ptr, new_size, site);
    return new_ptr;
}

void *rask_alloc(int64_t size) {
    return alloc_at(size, 0, __builtin_return_address(0));
}

void *rask_realloc(void *ptr, int64_t old_size, int64_t new_size) {
    return realloc_at(ptr, old_size, new_size, 0, __builtin_return_address(0));
}

void *rask_alloc_aligned(int64_t size, int64_t align) {
    return alloc_at(size, align, __builtin_return_address(0));
}

void *rask_realloc_aligned(void *ptr, int64_t old_size, int64_t new_size, int64_t align) {
    return realloc_at(ptr, old_size, new_size, align, __builtin_return_address(0));
}

// ─── Closure blocks ────────────────────────────────────────
//
// A closure block is `[block_size | entries | entry_count | flags | clone |
// func_ptr | captures...]` and the closure value points at `func_ptr`, so the environment
// is `closure + 8`. Every closure has the header, on the stack or the heap,
// because whoever drops or clones a closure usually didn't build it:
// `let tick = counter()` hands the caller a block whose capture layout only
// `counter` knew, and a `func` parameter can be either kind.
//
// `entries` is the owned-entry list of the environment (the same encoding a
// container's element type gets, walked by `rask_owned_*_all`): what the
// closure carried in and so owns (mem.closures/CM2). Freeing a closure releases
// those; cloning one (CV2) copies the block and retains them, which deep-copies
// a vector, a map or a closure and counts a string or a handle. NULL when the
// environment owns nothing.
//
// `clone` is the compiler's clone function for this closure literal, or NULL.
// It exists when the closure carries a value whose clone runs Rask code (a
// written `clone`, a derived one calling such, a box's clone slot): copying
// bytes and retaining would skip that code and leave both closures sharing
// what the value's clone meant to copy (#2531). It is called with the copy's
// environment and the source's, after the bytes are copied, and makes every
// owned capture in the copy its own: through the value's clone, or the
// retain walk above for the rest. The entry list stays for freeing.
//
// `flags` holds RASK_CLOSURE_TASK_BOUND (it captured a link or a `Local` box,
// which `rask_task_adopt_closure` refuses, #1356), RASK_CLOSURE_HEAP, the
// environment's alignment as a power of two, and in its top half the lead
// padding an over-aligned heap environment slid the header up by. A stack
// closure has no lead: the frame placed it aligned.

static int64_t *closure_header(const void *ptr) {
    return ((int64_t *)ptr) - RASK_CLOSURE_HEADER_WORDS;
}

static int64_t *closure_block_start(int64_t *base) {
    return (int64_t *)((char *)base - (int64_t)((uint64_t)base[3] >> RASK_CLOSURE_LEAD_SHIFT));
}

void *rask_closure_alloc(int64_t block_size, const int32_t *entries, int64_t count,
                         int64_t flags, int64_t env_align, RaskClosureCloneFn clone) {
    // The environment starts one word past the closure value.
    int64_t env_at = (RASK_CLOSURE_HEADER_WORDS + 1) * 8;
    int64_t lead = 0;
    if (env_align > 8) {
        lead = ((env_at + env_align - 1) & ~(env_align - 1)) - env_at;
    }
    int64_t log2 = 0;
    while ((INT64_C(1) << log2) < env_align) log2++;
    int64_t total = lead + block_size + RASK_CLOSURE_HEADER_WORDS * 8;
    char *start = (char *)rask_alloc_aligned(total, env_align);
    int64_t *base = (int64_t *)(start + lead);
    base[0] = total;
    base[1] = (int64_t)(intptr_t)entries;
    base[2] = entries ? count : 0;
    base[3] = (int64_t)(((uint64_t)lead << RASK_CLOSURE_LEAD_SHIFT)
                        | (uint64_t)(log2 << RASK_CLOSURE_ALIGN_SHIFT)
                        | (uint32_t)(flags | RASK_CLOSURE_HEAP));
    base[4] = (int64_t)(intptr_t)clone;
    return (void *)(base + RASK_CLOSURE_HEADER_WORDS);
}

int rask_closure_task_bound(const void *ptr) {
    if (!ptr) return 0;
    return (closure_header(ptr)[3] & RASK_CLOSURE_TASK_BOUND) != 0;
}

// Release what the environment owns, and give the block back if it is a heap
// one. A stack closure's bytes belong to its frame.
void rask_closure_free(void *ptr) {
    if (!ptr) return;
    int64_t *base = closure_header(ptr);
    const int32_t *entries = (const int32_t *)(intptr_t)base[1];
    if (entries) {
        rask_link_forget_owned((char *)ptr + 8, entries, base[2]);
        rask_owned_release_all((char *)ptr + 8, entries, base[2]);
    }
    if (base[3] & RASK_CLOSURE_HEAP) {
        rask_realloc((void *)closure_block_start(base), base[0], 0);
    }
}

// What the environment holds, walked as it leaves for another task: with
// `sever`, every rack in it is cut loose (mem.racks/RK24); either way a
// closure in it that captured what may not cross is refused.
void rask_closure_crossing(void *ptr, int sever) {
    if (!ptr) return;
    int64_t *base = closure_header(ptr);
    const int32_t *entries = (const int32_t *)(intptr_t)base[1];
    if (!entries) return;
    if (sever) rask_owned_sever_all((char *)ptr + 8, entries, base[2]);
    else rask_owned_refuse_crossing((char *)ptr + 8, entries, base[2]);
}

// A closure copy whose clone function is running, on the unwind stack.
typedef struct CopyUnwind {
    RaskUnwindRec rec;
    void *copy;
} CopyUnwind;

static void copy_unwind_run(RaskUnwindRec *self) {
    int64_t *base = closure_header(((CopyUnwind *)self)->copy);
    rask_realloc((void *)closure_block_start(base), base[0], 0);
}

// A copy of the closure's block, the environment's bytes and all, which then
// takes what it owns for itself: through the closure's clone function when
// `run_code` and the closure has one, else by the runtime's walk of the slots.
static void *closure_copy(const void *ptr, int run_code) {
    if (!ptr) return NULL;
    int64_t *base = closure_header(ptr);
    uint64_t flags = (uint64_t)base[3];
    int64_t lead = (int64_t)(flags >> RASK_CLOSURE_LEAD_SHIFT);
    int64_t align = INT64_C(1) << ((flags >> RASK_CLOSURE_ALIGN_SHIFT) & 0xff);
    int64_t block_size = base[0] - lead - RASK_CLOSURE_HEADER_WORDS * 8;
    const int32_t *entries = (const int32_t *)(intptr_t)base[1];
    RaskClosureCloneFn clone = (RaskClosureCloneFn)(intptr_t)base[4];
    void *copy = rask_closure_alloc(block_size, entries, base[2],
                                    (int64_t)(flags & RASK_CLOSURE_TASK_BOUND), align, clone);
    memcpy(copy, ptr, (size_t)block_size);
    if (clone && run_code) {
        // The function runs program code, which may panic. Until it returns
        // the copy owns nothing: its slots hold the source's bytes, and the
        // function keeps every clone it made in its own frame until all of
        // them are made. So a panic gives back the bare block, slots unread.
        CopyUnwind guard = { .rec = { .run = copy_unwind_run }, .copy = copy };
        rask_unwind_push(&guard.rec);
        rask_clone_run_code(clone, (char *)copy + 8, (const char *)ptr + 8);
        rask_unwind_pop(&guard.rec);
        // The links the copy holds sit at its own addresses now, and the rack
        // has to hear of them or a delete leaves the copy naming a freed
        // node. The function only stored values, so every slot is recorded
        // here once, whichever way it was filled.
        if (entries) rask_link_register_owned((char *)copy + 8, entries, base[2]);
    } else if (entries) {
        rask_clone_contents(RASK_CLONE_CLOSURE, copy);
    }
    return copy;
}

// A second closure with an environment of its own (mem.closures/CV2): what a
// written `.clone()` gives. Always a heap block: the copy outlives whatever
// frame the source may live in.
void *rask_closure_clone(const void *ptr) {
    return closure_copy(ptr, rask_clone_runs_code());
}

// The copy the compiler makes where no `.clone()` is written: a heap closure
// that must own a closure it was lent (mem.closures/CV3). Nobody asked for a
// clone, so no `clone` the program wrote runs, here or in a closure the
// environment holds; the slots take references as they would with no clone
// function at all.
void *rask_closure_copy(const void *ptr) {
    int skipping = rask_clone_skip_code(1);
    void *copy = closure_copy(ptr, 0);
    rask_clone_skip_code(skipping);
    return copy;
}

// The copy's environment takes references of its own: a step of the clone
// work list, so a closure holding a deeply nested value doesn't recurse.
void rask_closure_retain_env(void *copy) {
    int64_t *base = closure_header(copy);
    const int32_t *entries = (const int32_t *)(intptr_t)base[1];
    if (entries) {
        rask_owned_retain_all((char *)copy + 8, entries, base[2]);
        rask_link_register_owned((char *)copy + 8, entries, base[2]);
    }
}

// One owned capture of a closure the compiler wrote a clone function for,
// which owns no Rask-code clone: the copy's slot at `env + offset` takes
// references of its own, as the whole environment's would without the
// function. `entries` describe a value of the capture's type. Its links are
// recorded with the rest once the function is done (`closure_copy`).
void rask_closure_retain_slot(char *env, int64_t offset, const int32_t *entries,
                              int64_t count, int64_t align) {
    (void)align;
    if (!entries || count <= 0) return;
    rask_owned_retain_all(env + offset, entries, count);
}

// The captures are stored: record the links among them. Only a closure that
// captured a link calls this (codegen knows from its entry list).
void rask_closure_register_links(void *ptr) {
    if (!ptr) return;
    int64_t *base = closure_header(ptr);
    const int32_t *entries = (const int32_t *)(intptr_t)base[1];
    rask_link_register_owned((char *)ptr + 8, entries, base[2]);
}

// ─── Trait object blocks ───────────────────────────────────
//
// A box's block is `[refs | value...]` and the fat pointer's data half points
// at the value, so `self` reaches a method unchanged and nothing but these
// three functions knows the count is there.
//
// The count is for a *derived* container. `boxes.clone()`, `.skip(n)`,
// `.take(n)` and `.chunks(n)` all copy element bytes, and a box's element is a
// pointer — so without one, two vectors would name one block and the second
// release would free it again (a segfault, reproducibly). Copying the value
// instead would mean copying whatever it holds, and Rask doesn't deep clone
// implicitly: the cost stays visible, so the copy shares.
//
// The vtable says how big the value is and how it aligns, and both the alloc
// and the release read it there, so they can't disagree about where the block
// starts. The count sits in the word before the value, which is 8 in for most
// values and `align` in for anything aligned past 8.
static int64_t box_lead(const int64_t *vtable) {
    int64_t align = vtable[RASK_VTABLE_ALIGN_WORD];
    return align > 8 ? align : 8;
}

void *rask_box_alloc(const int64_t *vtable) {
    int64_t value_size = vtable[RASK_VTABLE_SIZE_WORD];
    int64_t lead = box_lead(vtable);
    int64_t total = (value_size < 8 ? 8 : value_size) + lead;
    char *start = (char *)rask_alloc_aligned(total, vtable[RASK_VTABLE_ALIGN_WORD]);
    int64_t *value = (int64_t *)(start + lead);
    value[-1] = 1;
    return (void *)value;
}

void rask_box_retain(void *value) {
    if (!value) return;
    int64_t *refs = ((int64_t *)value) - 1;
    refs[0] += 1;
}

// `owns` is false for a borrowed box, whose contents belong to the frame
// that boxed it (#1144); the block goes and the value's insides stay. A box
// that owns its value releases them through the vtable's owned-entry list,
// when the last reference goes.
void rask_box_release(void *value, const int64_t *vtable, int64_t owns) {
    if (!value) return;
    int64_t *refs = ((int64_t *)value) - 1;
    if ((refs[0] -= 1) > 0) return;
    const int32_t *entries = (const int32_t *)(intptr_t)vtable[RASK_VTABLE_OWNED_ENTRIES_WORD];
    if (owns && entries) {
        rask_owned_release_all((char *)value, entries, vtable[RASK_VTABLE_OWNED_COUNT_WORD]);
    }
    rask_free((char *)value - box_lead(vtable));
}

void rask_free(void *ptr) {
    if (ptr) {
        leak_trace_forget(ptr);
        active_allocator.free(ptr, active_allocator.ctx);
        // Note: we don't know the size here, so free_count increments
        // but bytes_freed doesn't. Use rask_realloc(ptr, old_size, 0)
        // for accurate byte tracking when size is known.
        atomic_fetch_add_explicit(&stat_free_count, 1, memory_order_relaxed);
    }
}
