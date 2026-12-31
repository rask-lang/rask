// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Rask C runtime — data structures and utilities for native-compiled programs.
// Linked with object files produced by rask-codegen.

#ifndef RASK_RUNTIME_H
#define RASK_RUNTIME_H

#include <stdint.h>
#include <stddef.h>
#include <stdarg.h>
#include <pthread.h>

// Status codes, kind tags and encodings shared with the compiler.
#include "rask_abi.h"

/* Marks a function that can panic. Native codegen reads the mark from this
 * header and records the caller's source location before the call. */
#define RASK_PANICS

// ─── Allocator ──────────────────────────────────────────────
// Swappable allocator with optional stats tracking.
// Default uses malloc/realloc/free. Call rask_allocator_set() before any
// allocations to swap in a custom allocator.

typedef struct {
    void *(*alloc)(int64_t size, void *ctx);
    void *(*realloc)(void *ptr, int64_t old_size, int64_t new_size, void *ctx);
    void  (*free)(void *ptr, void *ctx);
    // A block aligned to `align`, a power of two past 16, that `free` takes
    // back. NULL refuses over-aligned types: asking for one panics.
    void *(*alloc_aligned)(int64_t size, int64_t align, void *ctx);
    // For `RASK_LEAK_CHECK`, an allocator that keeps its own books: how many
    // of its blocks are live and their bytes, and where they came from, in
    // place of the stats and `RASK_LEAK_TRACE`'s table. Both NULL or both set.
    int64_t (*live_blocks)(int64_t *bytes, void *ctx);
    void  (*report_leaks)(void *ctx);
    void  *ctx;
} RaskAllocator;

typedef struct {
    int64_t alloc_count;
    int64_t free_count;
    int64_t bytes_allocated;
    int64_t bytes_freed;
    int64_t peak_bytes;
} RaskAllocStats;

void  rask_allocator_set(const RaskAllocator *a);
void  rask_alloc_stats(RaskAllocStats *out);
// The live blocks by the allocator's own count, when it keeps one: 1 and the
// count, else 0.
int   rask_allocator_live(int64_t *count, int64_t *bytes);

// These use the active allocator (default: malloc/free).
void *rask_alloc(int64_t size);
void *rask_realloc(void *ptr, int64_t old_size, int64_t new_size);
void  rask_free(void *ptr);
// For a type past 16-byte alignment (`@align(N)`). At 16 or under these are
// `rask_alloc` and `rask_realloc`. The block goes back through `rask_free` or
// `rask_realloc(ptr, size, 0)` like any other.
void *rask_alloc_aligned(int64_t size, int64_t align);
void *rask_realloc_aligned(void *ptr, int64_t old_size, int64_t new_size, int64_t align);
// `env_align` is the largest alignment a capture held by value needs.
// `entries`/`count` say what the environment owns (NULL when nothing).
// `clone` is the closure's own clone function (alloc.c), NULL for most.
typedef void (*RaskClosureCloneFn)(void *copy_env, const void *src_env);
void *rask_closure_alloc(int64_t block_size, const int32_t *entries, int64_t count,
                         int64_t flags, int64_t env_align, RaskClosureCloneFn clone);
// Whether a heap closure captured a link or a `Local` box.
int   rask_closure_task_bound(const void *ptr);
RASK_PANICS void rask_closure_refuse_crossing(void *closure_base);
RASK_PANICS void rask_closure_refuse_carried(void *closure_base);
void  rask_closure_free(void *ptr);
void *rask_closure_clone(const void *ptr);
void *rask_closure_copy(const void *ptr);
void  rask_closure_retain_env(void *copy);
void  rask_closure_retain_slot(char *env, int64_t offset, const int32_t *entries,
                               int64_t count, int64_t align);
// A closure environment carries copies of the links it captured, in slots of
// its own, so the rack has to know them: delete nulls them like any other
// (#1821). Recorded once the captures are stored, forgotten when it is freed.
void  rask_closure_register_links(void *ptr);
void  rask_link_register_owned(char *base, const int32_t *entries, int64_t count);
void  rask_link_forget_owned(char *base, const int32_t *entries, int64_t count);

// A trait object's block: `[refs | value...]`, with the fat pointer's data half
// pointing at the value. See `rask_box_alloc` in alloc.c for why it counts.
void *rask_box_alloc(const int64_t *vtable);
void  rask_box_retain(void *value);
void  rask_box_release(void *value, const int64_t *vtable, int64_t owns);

// `RASK_LEAK_TRACE=1`: record where every live allocation came from, and group
// the survivors by that at exit. `RASK_LEAK_CHECK=1` counts them; this says
// which runtime function is holding them.
void  rask_leak_trace_init(void);
void  rask_leak_trace_report(void);

// Overflow-checked arithmetic for allocation sizes.
_Noreturn void rask_panic(const char *msg);
_Noreturn void rask_panic_fmt(const char *fmt, ...);

// Debug null/validity checks. Active in debug builds (RASK_DEBUG defined)
// or when the RASK_RUNTIME_CHECKS=1 environment variable is set at startup.
// In release builds without the env var, these compile to nothing.
#ifdef RASK_DEBUG
#define RASK_CHECK_NONNULL(ptr, msg) \
    do { if (!(ptr)) rask_panic(msg); } while(0)
#else
#define RASK_CHECK_NONNULL(ptr, msg) \
    do { if (__builtin_expect(rask_runtime_checks_enabled, 0) && !(ptr)) rask_panic(msg); } while(0)
#endif
extern int rask_runtime_checks_enabled;

// Fill the stack below this frame with a nonzero pattern when
// RASK_POISON_STACK is set, so reads of never-written stack slots are
// deterministic instead of accidentally reading zeros.
void rask_poison_stack(void);
// S5: a stack overflow is a panic (stack_guard.c). Every Rask function
// checks its stack pointer against `rask_stack_limit` on entry. The main
// thread calls the `main` init, every other thread that runs Rask code the
// `thread` one, and a fiber the `fiber_start` one with its own stack.
#define RASK_STACK_RESERVE (256 * 1024)
extern __thread char *rask_stack_limit;
// How many times its usual size every stack Rask code runs on gets: the
// threads the runtime starts and the tasks' fibers. 1 natively; the
// interpreter, which spends far more stack per Rask call, sets more before
// the program starts.
void   rask_stack_scale_set(size_t k);
size_t rask_stack_scale(void);
// `pthread_create` with the stack scaled.
int rask_thread_create(pthread_t *thread, void *(*fn)(void *), void *arg);
void rask_stack_guard_thread_init(void);
void rask_stack_guard_thread_exit(void);
// Release a thread's runtime state; the last call a thread makes.
void rask_thread_end(void);
void rask_stack_guard_fiber_start(char *lo, char *hi);
_Noreturn void rask_stack_overflow_at(const char *file, int32_t line, int32_t col);
// Put the limit back once the catch that ends an overflow has landed.
void rask_stack_limit_restore(void);
// A catch landed: drop a release queue whose drain the panic unwound (vec.c).
void rask_release_unwound(void);
// The stack bounds' part of `rask_task_tls_swap`.
size_t rask_stack_tls_size(void);
void   rask_stack_tls_swap(void *blob);

static inline int64_t rask_safe_mul(int64_t a, int64_t b) {
    if (a > 0 && b > 0 && a > INT64_MAX / b) rask_panic("allocation size overflow");
    return a * b;
}

static inline int64_t rask_safe_add(int64_t a, int64_t b) {
    if (a > 0 && b > 0 && a > INT64_MAX - b) rask_panic("allocation size overflow");
    return a + b;
}

// ─── Resource tracking ─────────────────────────────────────
// Reads an `ensure`'s consumed flag; `token` is the flag's address in the
// owning frame (C1/C2).
int64_t rask_resource_is_consumed(int64_t token);

// ─── Vec ────────────────────────────────────────────────────
// Growable array storing elements as raw bytes.

typedef struct RaskVec RaskVec;

// A link slot inside a container element, handed to a walker by address.
typedef void (*RaskLinkSlotFn)(void **slot, void *ctx);

// A loop's place in a vector it walks, in the loop's frame. Four words, so
// lowering can hold it as a tuple local.
//
// `end` is fixed when the loop starts, as the length read up front was: an
// entry appended during the loop isn't visited. A removal moves both
// `next_index` and `end` back. `detached` is set when the vector is freed
// while the loop is still walking it, so the loop stops instead of reading it.
typedef struct RaskVecCursor {
    int64_t                next_index;
    int64_t                end;
    int64_t                detached;
    struct RaskVecCursor  *next;
} RaskVecCursor;

// Where the strings sit inside one element.
//
// A container is a byte store: it knows how big an element is and nothing
// else, so it can't tell a sixteen-byte string from a sixteen-byte struct. It
// is told once, at construction, by the only place that knows the element type
// — lowering, reading the checker. From then on the map travels with the
// value, through a return, into another function, across an inlining, so
// `free` needs no argument and no caller has to work the answer out again.
//
// `offsets` is NULL and `count` 0 when the elements own nothing. Built by
// codegen's `string_offsets_of` from the element tag lowering emitted.
//
// Each entry is one int32: the byte offset in the low 28 bits, and what lives
// there in the top 4. The kind exists because a `Vec<Order>` whose `Order`
// holds a `Vec<Item>` has to free each element's inner vector, and a bare
// offset can only mean "string". A plain offset still reads as a string at
// that offset, so every hand-written list below keeps its meaning.
//
// `align` is the element's alignment. Past 16, which is all `malloc` promises,
// the element buffers come from `rask_alloc_aligned` (an `@align(64)` struct).
// It rides with the element map because the same constructor argument carries
// both, and a container derived from this one copies the two together.
typedef struct {
    const int32_t *offsets;
    int64_t        count;
    int64_t        align;
} RaskElemStrs;

// Owned-entry kinds, `RASK_OWNED_*` in rask_abi.h. An entry is the byte offset
// in the low `RASK_OWNED_KIND_SHIFT` bits and the kind above them.
//
// `RASK_OWNED_TAG_IF`: a guard, not a thing to free: the entries that follow apply only when the
// tag at some offset holds a particular value.
//
// This is what lets an *enum* be described. Where an enum's string or vector
// sits depends on which variant it is, so a flat list of offsets can't say —
// and a wrong offset here frees sixteen bytes that were never a handle. So an
// enum contributes one guard per variant that owns something, followed by that
// variant's own entries. `Vec<JsonValue>` is the reason: every array and object
// inside a decoded document is a variant payload, and the elements walk left
// all of it behind.
//
// Four words: the kind with the tag's byte offset inside the element, then the
// tag's width in bytes, the tag value this arm is for, and how many entries
// after the guard belong to the arm. The words after the first are plain
// numbers below 2^31, so a flat scan for link entries never mistakes one.

// The element *is* a pointer to a closure block, so there is no offset list
// inside it: one entry at offset zero. The block describes itself —
// `rask_closure_free` reads its size and what its environment owns out of the
// header words before the pointer — so releasing one needs nothing type-specific,
// and retaining one is `rask_closure_clone` writing the copy back (#1149).
// `RASK_OWNED_CLOSURE`.

// A trait box element: the 16 bytes are `[data, vtable]`, and the block `data`
// names belongs to the container. Its size is the vtable's first word, so a
// release needs nothing type-specific and a copy needs no generated glue —
// which is what a *derived* container (clone, slice, chunk) takes.
//
// What the boxed value owns is the vtable's owned-entry list
// (`RASK_VTABLE_OWNED_ENTRIES_WORD`, `RASK_VTABLE_OWNED_COUNT_WORD`): the last
// release of a box that owns its value walks it, and a sever walks it for the
// racks inside (#2291). A copy shares the block rather than walking it.
// `RASK_OWNED_TRAITBOX`.

// A `Heap<T>` at this offset: the slot holds a pointer to a block, the block
// holds a `T`, and the aggregate owns both. The entries after this one describe
// what is inside the block, the way a tag guard's do — so a release walks the
// contents first and then gives the block back, and a retain copies the block
// and takes references for the copy's contents.
//
// Three words: the kind with the pointer's byte offset inside the value, how
// many entries after these describe the block, and the block's size in bytes,
// which is what a retain copies. A block carries no size of its own.
//
// The body is a list of its own: a `RASK_OWNED_SELF` inside it means "a T lives
// here" and starts the body over. The one exception is a body that is a lone
// `SELF` at offset 0, which says the block holds the value the walk started
// from (`Cons(i64, Heap<List>)`), so it starts that list over instead.
// `RASK_OWNED_HEAP`.

// Read the heap entry at `entries[*i]`: sets `*body` to how many entries
// describe the block and `*size` to the block's size, and moves `*i` onto the
// entry's last word. -1 when the list claims more entries than it has.
static inline int rask_owned_heap(const int32_t *entries, int64_t count,
                                  int64_t *i, int64_t *body, int64_t *size) {
    if (*i + 2 >= count) return -1;
    int64_t n = entries[*i + 1];
    int64_t bytes = entries[*i + 2];
    *i += 2;
    if (n < 0 || bytes < 0 || *i + n >= count) return -1;
    *body = n;
    *size = bytes;
    return 0;
}

// The value at this offset is described by the list currently being walked,
// from its start.
//
// This is how a recursive type is described at all. `Cons(i64, Heap<List>)`
// holds a `List` inside its block, and flattening that inline would never
// finish — so the block's body is one `SELF`, and the walk starts over with the
// same entries against the block. A `Nil` matches no guard and the recursion
// ends there, on the data rather than on a depth cap.
//
// Direct self-reference only. `A` holding a `Heap<B>` holding a `Heap<A>` has
// no entry that can name A from inside B's list, so codegen describes nothing
// for that shape and it leaks — the same answer this file gives everywhere else
// it can't describe something exactly. `RASK_OWNED_SELF`.

// Decode the guard at `entries[*i]` against the value at `elem`. Sets `*body`
// to its arm's length and moves `*i` onto the guard's last word, so the arm
// starts at `*i + 1`. Returns 1 when the tag holds the guard's value, 0 when it
// doesn't, -1 when the list claims more entries than it has.
static inline int rask_owned_guard(const char *elem, const int32_t *entries, int64_t count,
                                   int64_t *i, int64_t *body) {
    int64_t g = *i;
    if (g + 3 >= count) return -1;
    const char *at = elem + (entries[g] & RASK_OWNED_OFFSET_MASK);
    int64_t width = entries[g + 1];
    int64_t value = entries[g + 2];
    int64_t n = entries[g + 3];
    *i = g + 3;
    if (n < 0 || *i + n >= count) return -1;
    *body = n;
    int64_t tag;
    switch (width) {
        case 1:  tag = (int64_t)*(const uint8_t *)at;  break;
        case 2:  tag = (int64_t)*(const uint16_t *)at; break;
        case 4:  tag = (int64_t)*(const uint32_t *)at; break;
        case 8:  tag = *(const int64_t *)at;           break;
        default: return -1;
    }
    return tag == value;
}

// The whole list, which is what every caller actually wants: a `RASK_OWNED_TAG_IF`
// entry decides whether the entries after it apply, so the walk has to be able
// to skip and cannot be a loop over the single-entry calls above.
void rask_owned_release_all(char *elem, const int32_t *entries, int64_t count);
void rask_owned_release(char *elem, int32_t entry);
// Free a handle through its stdlib type's declared release, by its index in
// `RASK_HANDLE_RELEASES`. Null handles and unknown indexes do nothing.
void rask_handle_release(int64_t index, void *handle);

// A `Heap<T>` field: releases what the block holds and then frees the block.
// `entries` describe a `T`, so a `RASK_OWNED_SELF` inside them restarts against
// the same list — which is what lets a type that holds itself be described.
void rask_heap_field_release(char *slot, const int32_t *entries, int64_t count);
void rask_owned_retain_all(char *elem, const int32_t *entries, int64_t count);
// Cut every rack the value reaches loose from this task, as a send does
// (mem.racks/RK24): through its containers, closures and heap blocks.
void rask_owned_sever_all(char *elem, const int32_t *entries, int64_t count);
RASK_PANICS void rask_owned_sever(char *value, int64_t count, const int32_t *entries);
// The same walk with nothing cut: panics on a closure inside the value that
// captured what may not cross (conc.sync/SH7). A channel runs it before it
// takes the value, so the panic never leaves its lock held.
void rask_owned_refuse_crossing(char *value, const int32_t *entries, int64_t count);
int  rask_owned_may_hold_closure(const int32_t *entries, int64_t count);
// Walks a `Mutex` (`is_mutex`) or `Readers` box's payload under its lock for a
// closure that may not cross (#2352).
void rask_box_refuse_crossing(int64_t box, int is_mutex);
void rask_closure_crossing(void *ptr, int sever);

// A container a clone just made, whose contents still need references of their
// own. They're taken from a work list on the heap, so cloning a value nested
// as deep as you like uses no more C stack than a shallow one (#2084).
typedef enum { RASK_CLONE_VEC, RASK_CLONE_MAP, RASK_CLONE_CLOSURE } RaskCloneKind;
void rask_clone_contents(RaskCloneKind kind, void *copy);
// Call a compiler-written clone function with no clone walk running, so the
// Rask code in it finishes each clone it makes before it goes on.
void rask_clone_run_code(RaskClosureCloneFn fn, void *copy_env, const void *src_env);
int rask_clone_skip_code(int skip);
int rask_clone_runs_code(void);
// `h.clone()` on a `Heap<T>`: a new block holding a copy of the value, with
// references of its own. `entries` describe a `Heap<T>` at offset 0.
void *rask_heap_clone(void *block, const int32_t *entries, int64_t count, int64_t align);

// Two maps the runtime needs constantly: a container of bare strings (one
// string, at offset zero) and one of (string, string) pairs — `split`,
// `lines`, `os.args`, `env_vars`, HTTP headers. The runtime builds those
// itself and hands them to the program, which is what frees them.
extern const int32_t rask_elem_strs_one[1];
extern const int32_t rask_elem_strs_pair[2];
// Elements that are themselves container handles, for the runtime calls that
// build a `Vec<Vec<T>>`.
extern const int32_t rask_elem_vec_one[1];

// Each element description is (offsets, count, alignment): see `RaskElemStrs`.
RaskVec *rask_vec_new(int64_t elem_size, const int32_t *str_offs, int64_t n_str_offs,
                      int64_t elem_align);
RaskVec *rask_vec_with_capacity(int64_t elem_size, int64_t cap,
                                const int32_t *str_offs, int64_t n_str_offs,
                                int64_t elem_align);
RaskVec *rask_vec_from_static(const char *data, int64_t count, int64_t elem_size,
                              const int32_t *str_offs, int64_t n_str_offs,
                              int64_t elem_align);
// A fixed array seen as a Vec: a copy of its elements that doesn't own them.
RaskVec *rask_vec_view(const char *data, int64_t count, int64_t elem_size,
                       const int32_t *str_offs, int64_t n_str_offs,
                       int64_t elem_align);
void     rask_vec_free_view(RaskVec *v);
void     rask_vec_copy_back(const RaskVec *v, char *dst);
// A `Vec<u8>` of raw bytes, one byte per element.
RaskVec *rask_vec_from_bytes(const void *data, int64_t n);
// Releases every string the elements hold, then the vector itself.
void     rask_vec_free(RaskVec *v);
// Takes a reference to every string the elements hold. A container built by
// copying another's elements owns them only after this.
void     rask_vec_retain_all(RaskVec *v);
int64_t  rask_vec_len(const RaskVec *v);
int64_t  rask_ptr_in_vec(int64_t p, const RaskVec *v, int64_t access);
// Raw pointer methods (`*T`). read/write/add/sub/offset step by whole
// elements, so they take the pointee's size.
int64_t  rask_ptr_add(int64_t ptr, int64_t n, int64_t elem_size);
int64_t  rask_ptr_sub(int64_t ptr, int64_t n, int64_t elem_size);
int64_t  rask_ptr_offset(int64_t ptr, int64_t n, int64_t elem_size);
int64_t  rask_ptr_read(int64_t ptr, int64_t elem_size);
void     rask_ptr_init(int64_t ptr, int64_t val_ptr, int64_t elem_size);
void     rask_ptr_replace(int64_t ptr, int64_t val_ptr, int64_t elem_size, int64_t out);
int64_t  rask_ptr_eq(int64_t a, int64_t b);
int64_t  rask_ptr_ne(int64_t a, int64_t b);
int64_t  rask_ptr_is_aligned(int64_t ptr);
int64_t  rask_ptr_is_aligned_to(int64_t ptr, int64_t n);
int64_t  rask_ptr_align_offset(int64_t ptr, int64_t n);
int64_t  rask_vec_as_ptr(const RaskVec *v);
int64_t  rask_vec_capacity(const RaskVec *v);
RaskVec *rask_vec_fixed(int64_t elem_size, int64_t n,
                        const int32_t *str_offs, int64_t n_str_offs,
                        int64_t elem_align);
int64_t  rask_vec_bound(const RaskVec *v);
int64_t  rask_vec_remaining(const RaskVec *v);
int64_t  rask_vec_is_bounded(const RaskVec *v);
int64_t  rask_vec_is_full(const RaskVec *v);
int64_t  rask_vec_try_push(RaskVec *v, const void *elem);
int64_t  rask_vec_push(RaskVec *v, const void *elem);
RASK_PANICS void *rask_vec_get(const RaskVec *v, int64_t index);
// A fixed-size array index past its length (native lowering checks before
// the load or store, since an array has no header to check against).
RASK_PANICS void rask_panic_index(int64_t index, int64_t len);
RASK_PANICS void rask_panic_range(int64_t start, int64_t end, int64_t len);
RASK_PANICS void rask_views_disjoint(const void *a, int64_t a_len, const void *b, int64_t b_len, int64_t size, int64_t in_with);
// Element pointer lent straight out of the buffer, so a `mutate` callee writes
// the real element instead of a copy. Between borrow and release, anything that
// would move the buffer panics rather than leave the pointer dangling.
RASK_PANICS void *rask_vec_borrow_elem(RaskVec *v, int64_t index);
void     rask_vec_release_elem(RaskVec *v);
void    *rask_vec_get_unchecked(const RaskVec *v, int64_t index);
void    *rask_vec_get_opt(const RaskVec *v, int64_t index);
void    *rask_vec_pop(RaskVec *v);
int64_t  rask_vec_remove(RaskVec *v, int64_t index);
void     rask_vec_clear(RaskVec *v);
int64_t  rask_vec_reserve(RaskVec *v, int64_t additional);
int64_t  rask_vec_allocated(const RaskVec *v);
void     rask_vec_shrink_to(RaskVec *v, int64_t min_capacity);
int64_t  rask_vec_is_empty(const RaskVec *v);
int64_t  rask_vec_insert_at(RaskVec *v, int64_t index, const void *elem);
int64_t  rask_vec_remove_at(RaskVec *v, int64_t index, void *out);
// Remove every element `drop` picks, releasing what it owns.
int64_t  rask_vec_drop_where(RaskVec *v, int (*drop)(char *elem, void *ctx), void *ctx);
int64_t  rask_vec_replace(RaskVec *v, int64_t index, const void *elem, void *out);
RaskVec *rask_iter_skip(const RaskVec *src, int64_t n);
RaskVec *rask_iter_take(const RaskVec *src, int64_t n);
RaskVec *rask_vec_clone(const RaskVec *v);
RaskVec *rask_vec_take_all(RaskVec *v);
RaskVec *rask_vec_chunks(const RaskVec *src, int64_t chunk_size);
RASK_PANICS int64_t rask_vec_move_out(RaskVec *v, int64_t index, void *out);
int64_t  rask_field_take(void *field, int64_t size, void *out);
// Sort by the scalar at offset 0 of each element — the element itself, or the
// key of a (key, value) pair. `key_kind` is one of the RASK_ELEM_KIND_* codes
// (rask_abi.h).
void     rask_vec_sort_scalar(RaskVec *v, int64_t key_kind, int64_t key_size);
RASK_PANICS void rask_vec_sort_str(RaskVec *v);
int64_t  rask_f64_compare_total(double a, double b);
// A float's bit pattern at its own width, every NaN as the one quiet NaN.
uint32_t rask_f32_to_bits(float f);
float    rask_f32_from_bits(uint32_t bits);
// The default floating-point environment, at every thread start (math.c).
void     rask_fp_reset(void);
uint64_t rask_f64_to_bits(double d);
double   rask_f64_from_bits(uint64_t bits);

// The float methods' entry points (stdlib/float.rk): math.c's wrappers, and
// the libm functions native code calls directly — only the exact ones, which
// give the same bits from every libm (math.c says why). Codegen reads its
// call signatures from these lines.
double math_sin(double x);
double math_cos(double x);
double math_tan(double x);
double math_asin(double x);
double math_acos(double x);
double math_atan(double x);
double math_atan2(double y, double x);
double math_exp(double x);
double math_ln(double x);
double math_log2(double x);
double math_log10(double x);
double math_hypot(double x, double y);
double math_to_radians(double degrees);
double math_to_degrees(double radians);
double math_fract(double x);
int8_t math_is_nan(double x);
int8_t math_is_inf(double x);
int8_t math_is_finite(double x);
double fabs(double x);
double floor(double x);
double ceil(double x);
double round(double x);
double trunc(double x);
double sqrt(double x);
double math_pow(double x, double y);
double math_powi(double x, int32_t n);

// `pass`: how the comparator takes the two elements, a RASK_SORT_PASS_* code
// (rask_abi.h). Lowering knows which; the width doesn't say. Lowering picks one
// in `sort_pass` (rask-mir lower/expr.rs).
void     rask_vec_sort_by(RaskVec *v, int64_t comparator, int64_t pass);
// Order `v` by a parallel Vec of keys, stably. `comparator` is a closure block
// over two keys — same shape sort_by takes. `keys` is read, not reordered.
// Panics only on a keys/elements length mismatch: a lowering bug.
RASK_PANICS void rask_vec_sort_by_keys(RaskVec *v, RaskVec *keys, int64_t comparator, int64_t pass);
void     rask_vec_reverse(RaskVec *v);
void     rask_vec_swap(RaskVec *v, int64_t i, int64_t j);
void    *rask_vec_first(const RaskVec *v);
void    *rask_vec_last(const RaskVec *v);

// ─── String ─────────────────────────────────────────────────
// 16-byte tagged union with small string optimization (SSO).
//
// SSO mode (MSB of byte 15 = 0):
//   [data: u8[15]][remaining: u8]   remaining = 15 - len
//   Unused data bytes zeroed → always null-terminated.
//
// Heap mode (MSB of byte 15 = 1):
//   [header_ptr: *u8 (8B)][tagged_len: u64 (8B)]
//   Header: { refcount_u32, reserved_u32, cap_u64, data[] }
//   A whole buffer: tagged_len = len | (1<<63), 62-bit len. A view sets bit
//   62 and keeps a 31-bit start and length (string.c says more).
//
// `bytes` is the same value; a string is bytes that are UTF-8.
//
// RC only applies to heap mode. Sentinel refcount (UINT32_MAX) = static literal.

typedef union {
    struct { uint8_t data[15]; uint8_t remaining; } sso;  // remaining = 15 - len
    struct { uint8_t *header; uint64_t tagged_len; } heap;
    uint8_t raw[16];
} RaskStr;

// Constructors (out-param)
void        rask_string_new(RaskStr *out);
void        rask_string_from(RaskStr *out, const char *s);
void        rask_string_from_bytes(RaskStr *out, const char *data, int64_t len);

// RC operations — codegen calls after inline tag check (RC5)
void        rask_string_free(const RaskStr *s);
void        rask_string_clone(const RaskStr *s);
void        rask_string_unshare(RaskStr *out, const RaskStr *s);

// `RASK_STRING_DEBUG=1`: a released string buffer is poisoned and kept rather
// than returned to the allocator, so the next retain or release of it says so
// and aborts instead of corrupting whatever moved into those bytes. Leaks by
// design — a debugging mode, not a hardening one.
extern int  rask_string_debug_enabled;

// `RASK_LEAK_CHECK=1`: at the end of `main`, anything this program allocated
// and never gave back is reported and the process exits 97. Every
// `rask_alloc`, not just strings — a clean program ends at exactly zero.
extern int  rask_leak_check_enabled;
void        rask_leak_check(void);

// Read-only accessors
int64_t     rask_string_len(const RaskStr *s);
int64_t     rask_ptr_in_str(int64_t p, const RaskStr *s, int64_t access, int64_t write);
const char *rask_string_ptr(const RaskStr *s);
const char *rask_string_message(const RaskStr *s);
int64_t     rask_string_is_empty(const RaskStr *s);
int64_t     rask_string_eq(const RaskStr *a, const RaskStr *b);
int64_t     rask_string_hash(const RaskStr *s);

// struct.targets/EX4: main returned its error branch — print and exit 1.
_Noreturn void rask_main_error_exit(const RaskStr *msg);

// Shortest round-tripping decimal for a double, never in exponent form.
// Matches the interpreter's float formatting. Buffers must be this big:
// a large magnitude spelled out needs every digit before the point.
#define RASK_F64_BUF_SIZE 350
void rask_fmt_double(char *buf, size_t n, double val);
void rask_fmt_float(char *buf, size_t n, float val);
void rask_f32_to_string(RaskStr *out, float val);
int64_t     rask_string_compare(const RaskStr *a, const RaskStr *b);
int64_t     rask_string_lt(const RaskStr *a, const RaskStr *b);
int64_t     rask_string_gt(const RaskStr *a, const RaskStr *b);
int64_t     rask_string_le(const RaskStr *a, const RaskStr *b);
int64_t     rask_string_ge(const RaskStr *a, const RaskStr *b);
int64_t     rask_string_byte_at(const RaskStr *s, int64_t pos);
int64_t     rask_string_char_at(const RaskStr *s, int64_t byte_offset);
RASK_PANICS int64_t rask_string_index(const RaskStr *s, int64_t index);
int64_t     rask_string_contains(const RaskStr *haystack, const RaskStr *needle);
int64_t     rask_string_starts_with(const RaskStr *s, const RaskStr *prefix);
int64_t     rask_string_ends_with(const RaskStr *s, const RaskStr *suffix);
int64_t     rask_string_find(const RaskStr *haystack, const RaskStr *needle);
int64_t     rask_string_rfind(const RaskStr *haystack, const RaskStr *needle);
int64_t     rask_string_parse_int(const RaskStr *s);
double      rask_string_parse_float(const RaskStr *s);
int64_t     rask_string_parse_int_into(const RaskStr *s, int64_t *out);
int64_t     rask_string_parse_uint_into(const RaskStr *s, uint64_t *out);
int64_t     rask_string_parse_i8_into(const RaskStr *s, int64_t *out);
int64_t     rask_string_parse_i16_into(const RaskStr *s, int64_t *out);
int64_t     rask_string_parse_i32_into(const RaskStr *s, int64_t *out);
int64_t     rask_string_parse_u8_into(const RaskStr *s, uint64_t *out);
int64_t     rask_string_parse_u16_into(const RaskStr *s, uint64_t *out);
int64_t     rask_string_parse_u32_into(const RaskStr *s, uint64_t *out);
int64_t     rask_string_parse_float_into(const RaskStr *s, double *out);

// String-producing operations (out-param: RaskStr *out as first param)
void        rask_string_concat(RaskStr *out, const RaskStr *a, const RaskStr *b);
void        rask_string_view_range(RaskStr *out, const RaskStr *s, int64_t start, int64_t end);

// bytes (std.bytes): the same value, so most of its methods are the string
// functions above. These are the ones that differ.
void        rask_bytes_view_range(RaskStr *out, const RaskStr *b, int64_t start, int64_t end);
void        rask_string_as_bytes(RaskStr *out, const RaskStr *s);
void        rask_bytes_as_string(RaskStr *out, const RaskStr *b);
void        rask_bytes_debug(RaskStr *out, const RaskStr *b);
// The seam between vec.c and string.c: freeze and to_vec hand a buffer across.
void        rask_bytes_adopt(RaskStr *out, uint8_t *header, int64_t len, int64_t cap);
uint8_t    *rask_bytes_release_sole(const RaskStr *b, int64_t *cap);
void        rask_vec_freeze(RaskStr *out, RaskVec *v);
RaskVec    *rask_bytes_to_vec(const RaskStr *b);
int64_t     rask_string_trim_start_at(const RaskStr *s, int64_t start, int64_t end);
int64_t     rask_string_trim_end_at(const RaskStr *s, int64_t start, int64_t end);
int64_t     rask_string_word_end_at(const RaskStr *s, int64_t start, int64_t end);
void        rask_string_to_lowercase(RaskStr *out, const RaskStr *s);
void        rask_string_to_uppercase(RaskStr *out, const RaskStr *s);
void        rask_string_repeat(RaskStr *out, const RaskStr *s, int64_t count);
void        rask_string_reverse(RaskStr *out, const RaskStr *s);
void        rask_string_replace(RaskStr *out, const RaskStr *s, const RaskStr *from, const RaskStr *to);
void        rask_string_replace_limit(RaskStr *out, const RaskStr *s, const RaskStr *from, const RaskStr *to, int64_t limit);
int64_t     rask_string_str_is_ascii(const RaskStr *s);

// Text units (std.strings/U1-U5): bytes index, graphemes display.
int64_t     rask_string_width(const RaskStr *s);
int64_t     rask_string_grapheme_end_at(const RaskStr *s, int64_t start);
void        rask_string_truncate(RaskStr *out, const RaskStr *s, int64_t cols);
void        rask_string_normalized(RaskStr *out, const RaskStr *s);
void        rask_string_from_char(RaskStr *out, int64_t cp);

// Builder operations (out-param: mutates string via promote-to-heap)
void        rask_string_push_byte(RaskStr *out, const RaskStr *s, uint8_t byte);
void        rask_string_push_char(RaskStr *out, const RaskStr *s, int32_t codepoint);
void        rask_string_append(RaskStr *out, const RaskStr *s, const RaskStr *other);
void        rask_string_append_cstr(RaskStr *out, const RaskStr *s, const char *cstr);
void        rask_string_push_str(RaskStr *out, const RaskStr *s, const RaskStr *other);

// ─── StringBuilder ─────────────────────────────────────────
int64_t     rask_string_builder_new(void);
int64_t     rask_string_builder_with_capacity(int64_t cap);
void        rask_string_builder_append(int64_t handle, int64_t str_ptr);
void        rask_string_builder_append_char(int64_t handle, int64_t codepoint);
void        rask_string_builder_build(RaskStr *out, int64_t handle);
// `build` consumes the builder. This is the same release on its own, for a path
// that gives up before building — `string.from_utf8` returns a `Utf8Error` from
// eight places and leaked the builder from every one of them.
void        rask_string_builder_free(int64_t handle);
int64_t     rask_string_builder_len(int64_t handle);
int64_t     rask_string_builder_is_empty(int64_t handle);

// Vec-returning operations (elements are RaskStr, elem_size=16)

// Conversion to string (out-param)
void        rask_i64_to_string(RaskStr *out, int64_t val);
void        rask_u64_to_string(RaskStr *out, uint64_t val);
void        rask_bool_to_string(RaskStr *out, int64_t val);
void        rask_f64_to_string(RaskStr *out, double val);
void        rask_char_to_string(RaskStr *out, int32_t codepoint);

// 128-bit operations Cranelift can't lower — see int128.c. Each returns
// 0 (ok), 1 (divide by zero) or 2 (overflow); the caller panics with the span.
// C11 has no 128-bit integer, so the width is a compiler extension.
__extension__ typedef __int128 RaskI128;
__extension__ typedef unsigned __int128 RaskU128;

int32_t     rask_i128_mul(RaskI128 a, RaskI128 b, RaskI128 *out);
int32_t     rask_u128_mul(RaskU128 a, RaskU128 b, RaskU128 *out);
int32_t     rask_i128_div(RaskI128 a, RaskI128 b, RaskI128 *out);
int32_t     rask_i128_rem(RaskI128 a, RaskI128 b, RaskI128 *out);
int32_t     rask_u128_div(RaskU128 a, RaskU128 b, RaskU128 *out);
int32_t     rask_u128_rem(RaskU128 a, RaskU128 b, RaskU128 *out);
void        rask_i128_to_string(RaskStr *out, RaskI128 val);
void        rask_u128_to_string(RaskStr *out, RaskU128 val);
// `parse<i128>` / `parse<u128>`: status as the other parse entries (string.c).
int64_t     rask_string_parse_i128_into(const RaskStr *s, RaskI128 *out);
int64_t     rask_string_parse_u128_into(const RaskStr *s, RaskU128 *out);
// A 128-bit index that doesn't fit i64 (see the narrowing in MIR lowering).
RASK_PANICS void rask_panic_index_i128(RaskI128 index);
RASK_PANICS void rask_panic_index_u128(RaskU128 index);
void        rask_print_i128(RaskI128 val);
void        rask_print_u128(RaskU128 val);
void        rask_eprint_i128(RaskI128 val);
void        rask_eprint_u128(RaskU128 val);
// The print family codegen calls for `print`/`println` (runtime.c).
void        rask_print_i64(int64_t val);
void        rask_print_bool(int8_t val);
void        rask_print_f64(double val);
void        rask_print_f32(float val);
void        rask_print_char(int32_t codepoint);
void        rask_print_u64(uint64_t val);
void        rask_print_string(const RaskStr *s);
void        rask_print_newline(void);
void        rask_eprint_i64(int64_t val);
void        rask_eprint_bool(int8_t val);
void        rask_eprint_f64(double val);
void        rask_eprint_f32(float val);
void        rask_eprint_char(int32_t codepoint);
void        rask_eprint_u64(uint64_t val);
void        rask_eprint_string(const RaskStr *s);
void        rask_eprint_newline(void);
void        rask_assert_fail_cmp_i128(RaskI128 left, RaskI128 right,
                                      const char *op, const char *file,
                                      int32_t line, int32_t col);
void        rask_assert_fail_cmp_u128(RaskU128 left, RaskU128 right,
                                      const char *op, const char *file,
                                      int32_t line, int32_t col);
void        rask_check_fail_cmp_i128(RaskI128 left, RaskI128 right,
                                     const char *op, const char *file,
                                     int32_t line, int32_t col);
void        rask_check_fail_cmp_u128(RaskU128 left, RaskU128 right,
                                     const char *op, const char *file,
                                     int32_t line, int32_t col);

// Format specs (std.fmt/S1). The spec is parsed at compile time; each piece
// arrives here separately — a base conversion, then padding.
void        rask_i64_to_base(RaskStr *out, int64_t val, int64_t base, int64_t upper, int64_t bits);
void        rask_u64_to_base(RaskStr *out, uint64_t val, int64_t base, int64_t upper);
void        rask_f64_to_precision(RaskStr *out, double val, int64_t precision);
void        rask_f64_to_exp(RaskStr *out, double val, int64_t precision);
void        rask_string_truncate_chars(RaskStr *out, const RaskStr *s, int64_t count);
void        rask_string_pad(RaskStr *out, const RaskStr *s, int64_t width, int64_t align, int32_t fill);
void        rask_panic_forced_error(const RaskStr *msg);
int64_t     rask_string_first_nul(const RaskStr *s);
int64_t     rask_cstring_from_string(const RaskStr *s);
int64_t     rask_cstring_as_ptr(int64_t cs);
void        rask_cstring_free(int64_t cs);
void        rask_atomic_free(int64_t ptr);
// `sync.fence` and `sync.compiler_fence`: the order crosses as its tag.
void        rask_fence(int64_t ordering);
void        rask_compiler_fence(int64_t ordering);
// Atomic<T>: the payload crosses as its bits in an int64_t, the order as its tag.
RASK_PANICS int64_t rask_atomic_new(int64_t bits, int64_t size, int64_t kind);
RASK_PANICS int64_t rask_atomic_default(int64_t size, int64_t kind);
RASK_PANICS int64_t rask_atomic_load(int64_t ptr, int64_t ordering);
RASK_PANICS void rask_atomic_store(int64_t ptr, int64_t bits, int64_t ordering);
int64_t     rask_atomic_swap(int64_t ptr, int64_t bits, int64_t ordering);
int64_t     rask_atomic_compare_exchange(int64_t ptr, int64_t expected, int64_t desired,
                                         int64_t ordering, int64_t *out_ok);
int64_t     rask_atomic_compare_exchange_weak(int64_t ptr, int64_t expected, int64_t desired,
                                              int64_t ordering, int64_t *out_ok);
int64_t     rask_atomic_fetch_add(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_sub(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_and(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_or(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_xor(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_nand(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_max(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_fetch_min(int64_t p, int64_t x, int64_t o);
int64_t     rask_atomic_into_inner(int64_t ptr);
RaskVec    *rask_cstring_bytes(int64_t cs);
void        rask_panic_str(const RaskStr *msg);
void        rask_panic_str_at(const char *file, int32_t line, int32_t col,
                              const RaskStr *msg);
void        rask_panic_forced_error_at(const char *file, int32_t line, int32_t col,
                                       const RaskStr *msg);
void        rask_string_debug(RaskStr *out, const RaskStr *s);
void        rask_char_debug(RaskStr *out, int32_t codepoint);

// `{:debug}` of anything holding a struct or enum. The text is written into a
// sink in order; a nested struct or enum is held back as its renderer, a copy
// of its bytes and its link count, and `rask_debug_close` renders those in a
// loop, one level at a time. A value as deep as a long list then renders
// without a native frame per level (#2921). The renderer is
// `void render(const void *value, int64_t links, RaskDebugSink *sink)`.
typedef struct RaskDebugSink RaskDebugSink;
RaskDebugSink *rask_debug_open(void);
void        rask_debug_text(RaskDebugSink *sink, const RaskStr *text);
void        rask_debug_defer(RaskDebugSink *sink, void *render, const void *value,
                             int64_t size, int64_t links);
void        rask_debug_close(RaskStr *out, RaskDebugSink *sink);

// ─── Path ────────────────────────────────────────────────────
// Filesystem path operations. Path is stored as a plain RaskStr.
// Option-returning methods return NULL (None) or pointer to
// thread-local RaskStr (Some). Codegen copies immediately.

// Constructors / conversions (out-param)

// Option-returning (NULL→None, &buf→Some)

// Bool-returning

// Vec<string>-returning

// Char predicates — operate on Unicode codepoints (i32).
int64_t rask_char_is_digit(int32_t c);
int64_t rask_char_is_ascii(int32_t c);
int64_t rask_char_is_alphabetic(int32_t c);
int64_t rask_char_is_numeric(int32_t c);
int64_t rask_char_is_alphanumeric(int32_t c);
int64_t rask_char_is_whitespace(int32_t c);
int64_t rask_char_is_control(int32_t c);
int64_t rask_char_is_ascii_alphabetic(int32_t c);
int64_t rask_char_is_ascii_digit(int32_t c);
int64_t rask_char_is_ascii_hexdigit(int32_t c);
int64_t rask_char_is_ascii_punctuation(int32_t c);
int64_t rask_char_to_ascii_lowercase(int32_t c);
int64_t rask_char_to_ascii_uppercase(int32_t c);
int64_t rask_char_is_uppercase(int32_t c);
int64_t rask_char_is_lowercase(int32_t c);
int64_t rask_char_to_int(int32_t c);
int64_t rask_char_to_uppercase(int32_t c);
int64_t rask_char_to_lowercase(int32_t c);
int64_t rask_char_len_utf8(int32_t c);
int64_t rask_char_eq(int32_t a, int32_t b);

// ─── Unicode case mapping (generated: unicode_case.c) ───────
//
// Case conversion used to be ASCII-only here, so `"aöb".to_uppercase()` came
// back `AöB` and Greek was left untouched entirely, while the interpreter — which
// uses Rust's std — answered `AÖB` and `αβγ` (#779). The tables are generated
// from that same source, so the two can't drift.

/// One scalar in, one scalar out.
typedef struct {
    uint32_t from;
    uint32_t to;
} RaskCaseSimple;

/// One scalar in, up to three out — `ß` uppercases to `SS`, `İ` lowercases to
/// `i` followed by a combining dot.
typedef struct {
    uint32_t from;
    uint8_t n;
    uint32_t to[3];
} RaskCaseMulti;

/// The most a single scalar can grow in bytes under either mapping.
extern const int RASK_CASE_MAX_GROWTH;

/// Map `cp`, writing up to three scalars into `out`. Returns the count, always at
/// least 1 — an unmapped scalar maps to itself.
int rask_case_map(uint32_t cp, int to_upper, uint32_t out[3]);

/// The single-scalar answer, for `char.to_uppercase()`/`to_lowercase()`.
uint32_t rask_case_map_one(uint32_t cp, int to_upper);

/// An inclusive scalar range in a character-class table.
typedef struct {
    uint32_t lo;
    uint32_t hi;
} RaskCharRange;

/// What `char.is_alphabetic()` and friends answer from. Generated from Rust's
/// own predicates, same as the case tables — `is_alphabetic` used to be "any
/// scalar above 127", so `'\u{20AC}'` and a combining accent were letters.
#define RASK_CLASS_ALPHABETIC 0
#define RASK_CLASS_NUMERIC    1
#define RASK_CLASS_LOWERCASE  2
#define RASK_CLASS_UPPERCASE  3
#define RASK_CLASS_CONTROL    4
int rask_char_class(uint32_t cp, int which);

/// Text units (std.strings/U1-U5). Generated into unicode_text.c from the same
/// crates the interpreter uses, so the backends cannot drift.
int      rask_scalar_width(uint32_t cp);
int      rask_grapheme_joins_left(uint32_t cp);
int      rask_grapheme_is_prepend(uint32_t cp);
uint8_t  rask_ccc(uint32_t cp);
int      rask_canonical_decompose(uint32_t cp, uint32_t *out, int cap);
uint32_t rask_canonical_compose(uint32_t a, uint32_t b);

// ─── Vec (string-dependent) ─────────────────────────────────
void     rask_vec_join(RaskStr *out, const RaskVec *src, const RaskStr *sep);
// `kind` is a RASK_ELEM_KIND_* code (rask_abi.h): the vector only records a
// width, and a four-byte element could be an i32, a u32 or an f32.
void     rask_vec_join_scalar(RaskStr *out, const RaskVec *src, const RaskStr *sep,
                              int64_t kind);
void     rask_vec_debug(RaskStr *out, const RaskVec *src, int64_t kind);

// ─── Map ────────────────────────────────────────────────────
// Open-addressing hash map with linear probing.
// Keys and values stored as raw bytes. Uses FNV-1a hashing + memcmp by default.
// String keys, link keys and keys compared by their own `eq`/`hash` each have
// a constructor below.

typedef struct RaskMap RaskMap;
typedef struct RaskMapWalk RaskMapWalk;

typedef uint64_t (*RaskHashFn)(const void *key, int64_t key_size);
typedef int      (*RaskEqFn)(const void *a, const void *b, int64_t key_size);

// Value pointer lent straight out of the table, so a `mutate` callee writes the
// real value. Between borrow and release, anything that would move or free the
// value array panics rather than leave the pointer dangling.
RASK_PANICS void *rask_map_borrow_elem(RaskMap *m, const void *key);
void     rask_map_release_elem(RaskMap *m);

// The two element maps are the keys' and the values'. See `RaskElemStrs`.
RaskMap *rask_map_new(int64_t key_size, int64_t val_size,
                      const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                      const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
RaskMap *rask_map_new_string_keys(int64_t key_size, int64_t val_size,
                                  const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                  const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
RaskMap *rask_map_new_link_keys(int64_t key_size, int64_t val_size,
                                const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
RaskMap *rask_map_new_keyed(int64_t key_size, int64_t val_size,
                            RaskHashFn hash, RaskEqFn eq,
                            const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                            const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
RaskMap *rask_map_new_keyed_cap(int64_t key_size, int64_t val_size, int64_t cap,
                                RaskHashFn hash, RaskEqFn eq,
                                const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
// `Map.with_capacity(n)`. A hint, like the Vec one: it pre-allocates the
// tables and sets no ceiling. `n <= 0` gets the default.
RaskMap *rask_map_new_cap(int64_t key_size, int64_t val_size, int64_t cap,
                          const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                          const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
RaskMap *rask_map_new_string_keys_cap(int64_t key_size, int64_t val_size, int64_t cap,
                                      const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                      const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
RaskMap *rask_map_new_link_keys_cap(int64_t key_size, int64_t val_size, int64_t cap,
                                    const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                    const int32_t *val_offs, int64_t n_val_offs, int64_t val_align);
// Releases every string the keys and values hold, then the map itself.
void     rask_map_free(RaskMap *m);
int64_t  rask_map_len(const RaskMap *m);
int64_t  rask_map_insert(RaskMap *m, const void *key, const void *val);
// `Map.insert` answers `V?`: a pointer to the value this call displaced, or
// NULL if the key was fresh. Good until the next insert on this map.
void    *rask_map_insert_displaced(RaskMap *m, const void *key, const void *val);
void    *rask_map_get(const RaskMap *m, const void *key);
RASK_PANICS void *rask_map_get_unwrap(const RaskMap *m, const void *key);
int64_t  rask_map_remove(RaskMap *m, const void *key);
void    *rask_map_take(RaskMap *m, const void *key);
int64_t  rask_map_contains(const RaskMap *m, const void *key);
int64_t  rask_map_is_empty(const RaskMap *m);
void     rask_map_clear(RaskMap *m);
RaskVec *rask_map_keys(const RaskMap *m);
RaskVec *rask_map_values(const RaskMap *m);
// The entries as a Vec of `(key, value)` tuples: the value `voff` bytes into
// each, entries `stride` bytes apart. The caller lays the tuple out.
RaskVec *rask_map_entries(const RaskMap *m, int64_t voff, int64_t stride);
RaskVec *rask_map_take_all(RaskMap *m, int64_t voff, int64_t stride,
                           const int32_t *pair_offs, int64_t n_pair_offs,
                           int64_t pair_align);
void     rask_map_insert_pairs(RaskMap *m, const char *pairs, int64_t count,
                               int64_t voff, int64_t stride);
RaskMap *rask_map_clone(const RaskMap *m);
int64_t  rask_map_retain_from(RaskMap *m, int64_t slot);
void     rask_map_crossing(RaskMap *m, int sever);
// Drop every entry `drop` picks by its key or value, releasing both.
int64_t  rask_map_drop_where(RaskMap *m, int (*drop)(char *key, char *value, void *ctx), void *ctx);
// Rewrite every value in place through `f` (Rack.snapshot re-points links).
void     rask_map_map_values_ptr(RaskMap *m, void *(*f)(void *value, void *ctx), void *ctx);

// Built-in hash/eq functions
uint64_t rask_hash_bytes(const void *key, int64_t key_size);
uint64_t rask_int_hash(uint64_t lo, uint64_t hi, int64_t width);
int      rask_eq_bytes(const void *a, const void *b, int64_t key_size);
// Hashes a RaskStr by content — what string-keyed maps and string.hash() use.
uint64_t rask_hash_string_key(const void *key, int64_t key_size);
uint64_t rask_hash_link_key(const void *key, int64_t key_size);
uint64_t rask_link_hash(const void *link);
// Pins the per-process seed mixed into the above (see map.c) — a hook for a
// future sim runtime, unused today.
void     rask_map_set_seed(uint64_t seed);

// ─── Rack + Link (mem.racks) ────────────────────────────────
//
// A `Link<T>` is the node's address — no ticket, no generation check. `none` is
// a null pointer, which is what makes `Link<T>?` eight bytes and lets `delete`
// null an edge with one store.

typedef struct RaskRack RaskRack;

// `none` for a link is the null address — the one address that can never name
// a node. Null buys two things here: a rack chunk arrives zeroed, so a node's
// links start out absent with nothing written, and the check is `if (!link)`.
#define RASK_LINK_NONE ((void *)0)

static inline int rask_link_is_none(const void *p) {
    return p == NULL;
}

RaskRack *rask_rack_new(void);

// A rack's structural changes, recorded now and made by `rask_rack_apply`
// (mem.racks/RK16–RK21).
typedef struct RaskStaged RaskStaged;
RaskStaged *rask_rack_staged(RaskRack *r);
void        rask_rack_apply(RaskRack *r, RaskStaged *s);
void        rask_staged_delete(RaskStaged *s, uint64_t key, void *node);
void        rask_staged_insert(RaskStaged *s, uint64_t key, const void *value, int64_t elem_size,
                               int64_t field_count, const int32_t *fields,
                               int64_t owned_count, const int32_t *owned, int64_t elem_align);
void        rask_staged_relink(RaskStaged *s, uint64_t key, void *node, void *to, void *closure);
void        rask_staged_append(RaskStaged *s, RaskStaged *other);
int64_t     rask_staged_len(const RaskStaged *s);
void        rask_staged_free(RaskStaged *s);
void      rask_rack_free(RaskRack *r);
int64_t   rask_rack_len(const RaskRack *r);
int64_t   rask_rack_is_empty(const RaskRack *r);
int64_t   rask_rack_contains(const RaskRack *r, const void *link);
// What a link-bearing field of the node type holds. Packed into the descriptor
// alongside the byte offset, two int32s per field: `RASK_RACK_FIELD_*`.

// The node type's shape arrives here rather than at `new`: `Rack.new()` has no
// argument to read `T` off. `fields` is `field_count` pairs of
// (kind, byte offset), which is what lets the fixup find a node's own edges —
// and what lets `snapshot` re-point them.
//
// `owned` is the other half, and a different question: the `offset | kind`
// entries `rask_owned_release` reads, one per string or container the payload
// owns. `fields` only lists what holds *links*, so a node's `name: string` or
// `tags: Vec<string>` was invisible and leaked one allocation per node.
void     *rask_rack_insert(RaskRack *r, const void *value, int64_t elem_size,
                           int64_t field_count, const int32_t *fields,
                           int64_t owned_count, const int32_t *owned,
                           int64_t elem_align);
void      rask_rack_delete(RaskRack *r, void *link);
void      rask_rack_sever(RaskRack *r);
void      rask_rack_refuse_crossing(RaskRack *r);
int64_t   rask_rack_take(RaskRack *r, void *link, void *out);
void      rask_rack_clear(RaskRack *r);
RaskVec  *rask_rack_nodes(const RaskRack *r);
RaskRack *rask_rack_snapshot(const RaskRack *r);
void     *rask_rack_corresponding(const RaskRack *r, const void *link);
void      rask_rack_print_stats(void);

// Edge maintenance. `set` writes the slot and keeps the target's incoming list
// in step; `forget` drops the record without writing, for a holder that is
// going away while its target stays alive.
int64_t   rask_link_slot(const void *link);
void      rask_link_set(void **slot, void *target);
// `payload.<field at offset> = target` for a node of some rack. The node's own
// link fields keep their edge record inline in the header, so this unlinks and
// re-splices in O(1) — no scan of the old target's incoming list.
void      rask_link_set_node(void *payload, int64_t offset, void *target);
// A slot inside an element of a vector or a map value: recorded against the
// container, which moves and frees the element (#2069).
void      rask_link_set_in_vec(RaskVec *v, void **slot, void *target);
void      rask_link_set_in_map(RaskMap *m, void **slot, void *target);
void      rask_link_forget(void **slot);
void      rask_link_forget_vec(RaskVec *v);
void      rask_link_forget_map(RaskMap *m);
// A link stored in a container. The record names the container, not a position:
// pushes, removals and rehashing all move entries around.
void      rask_link_register_element(RaskVec *v, void *target);
void      rask_link_element_gone(RaskVec *v, const void *elem);
void      rask_link_entry_gone(RaskMap *m, const void *key, const void *value);
void      rask_vec_lend_elem(RaskVec *v, void *elem);
void      rask_map_lend_value(RaskMap *m, void *value);
void      rask_link_vec_loan_open(RaskVec *v, void *elem);
void      rask_link_vec_loan_close(RaskVec *v);
void      rask_link_map_loan_open(RaskMap *m, void *value);
void      rask_link_map_loan_close(RaskMap *m);
void      rask_link_register_entry(RaskMap *m, void *target);
// A container that arrived whole rather than entry by entry — `filter` builds a
// fresh vector whose entries no push ever recorded.
void      rask_link_register_vec(RaskVec *v);
void      rask_link_register_map(RaskMap *m);
// The edges a struct's own fields carry, against the storage it sits in. Same
// (kind, byte offset) pairs `rask_rack_insert` takes.
void      rask_link_register_struct(void *base, int64_t field_count, const int32_t *fields);
// The other half, where that storage dies: its link slots' records go.
void      rask_link_forget_struct(void *base, int64_t field_count, const int32_t *fields);
// A container's own edge records, chained from a head the container keeps.
// `holder_died` drops every record on the chain; a container's free calls it,
// so no record outlives the storage it names.
void    **rask_vec_link_edges(RaskVec *v);
// Links inside container elements of struct type (`Vec<Cursor>`): the element
// map's `RASK_OWNED_LINK` entries say where they sit, tag guards included.
void      rask_elem_links(char *elem, const RaskElemStrs *strs, RaskLinkSlotFn fn, void *ctx);
// Only the plain `Link<T>` slots, which have no none to be set to.
void      rask_elem_required_links(char *elem, const RaskElemStrs *strs, RaskLinkSlotFn fn, void *ctx);
// The same walk over a bare owned-entry list, such as a closure environment's.
void      rask_owned_links(char *base, const int32_t *entries, int64_t count,
                           RaskLinkSlotFn fn, void *ctx);
// Each vector or map an element owns, with its kind (`RASK_OWNED_VEC` or
// `RASK_OWNED_MAP`), under the same tag guards as its links.
typedef void (*RaskContainerSlotFn)(void **slot, uint32_t kind, void *ctx);
void      rask_elem_containers(char *elem, const RaskElemStrs *strs, RaskContainerSlotFn fn, void *ctx);
// The links of a value behind a tag (`cur: Cursor?`, an enum variant's
// fields) whose variant is live, within `[lo, hi)` of the value: the entries
// of an element map that sit under a guard.
void      rask_guarded_links(char *base, const int32_t *entries, int64_t count,
                             int64_t lo, int64_t hi, RaskLinkSlotFn fn, void *ctx);
// Record (`reg`) or forget those links, for storage that isn't a container:
// a node's field, a local struct. `owned` is the value's element map.
void      rask_link_guarded_range(void *base, int64_t lo, int64_t hi, int64_t reg,
                                  int64_t count, const int32_t *owned);
// The whole value at `base`, as lowering emits it (`Link_guarded`).
void      rask_link_guarded(void *base, int64_t reg, int64_t count, const int32_t *owned);
// Whether an element map is the one entry saying each element is a link
// (`Vec<Link<T>>`, a `Map` of them).
int64_t   rask_elem_strs_are_links(const RaskElemStrs *s);
int64_t   rask_vec_holds_struct_links(RaskVec *v);
const RaskElemStrs *rask_vec_elem_strs(const RaskVec *v);
int64_t   rask_map_holds_struct_links(RaskMap *m);
// Keys that hold links (`Map<Link<T>, V>`, `Set<(Link<T>, Link<T>)>`), and
// values that hold links, bare or inside a struct.
int64_t   rask_map_keys_hold_links(const RaskMap *m);
void      rask_map_key_links(const RaskMap *m, char *key, RaskLinkSlotFn fn, void *ctx);
void      rask_map_quiet_key_vecs(RaskMap *m);
RaskMapWalk *rask_map_walk_open(RaskMap *m);
int64_t   rask_map_walk_gone(RaskMapWalk *w, int64_t i);
void      rask_map_walk_close(RaskMapWalk *w);
void      rask_vec_set_in_key(RaskVec *v, int32_t on);
int32_t   rask_vec_in_key(const RaskVec *v);
void      rask_map_each_key_link(RaskMap *m, RaskLinkSlotFn fn, void *ctx);
int64_t   rask_map_values_are_links(RaskMap *m);
const RaskElemStrs *rask_map_val_strs(const RaskMap *m);
void      rask_map_each_value(RaskMap *m, void (*fn)(char *value, void *ctx), void *ctx);
void      rask_map_each_key(RaskMap *m, void (*fn)(char *key, void *ctx), void *ctx);
void      rask_map_rekey_links(RaskMap *m, RaskLinkSlotFn fn, void *ctx);
void      rask_link_register_element_fields(RaskVec *v, const void *elem);
void      rask_link_register_entry_fields(RaskMap *m, const void *value);
// A `for` over a vector of links registers its cursor, so a delete in the body
// that removes an entry moves the cursor instead of the loop skipping one.
void      rask_vec_iter_begin(RaskVec *v, RaskVecCursor *c, int64_t start, int64_t end);
int64_t   rask_vec_iter_next(RaskVec *v, RaskVecCursor *c);
void      rask_vec_iter_end(RaskVec *v, RaskVecCursor *c, int64_t forget);
void    **rask_map_link_edges(RaskMap *m);
void      rask_link_holder_died(void **head);

// ─── Rng (random) ───────────────────────────────────────────
// xoshiro256++ PRNG. 32-byte state, heap-allocated.

typedef struct RaskRng RaskRng;

RaskRng *rask_rng_new(void);
RaskRng *rask_rng_from_seed(uint64_t seed);
void     rask_rng_free(RaskRng *rng);
uint64_t rask_rng_u64(RaskRng *rng);
int64_t  rask_rng_i64(RaskRng *rng);
double   rask_rng_f64(RaskRng *rng);
float    rask_rng_f32(RaskRng *rng);
int64_t  rask_rng_bool(RaskRng *rng);
int64_t  rask_rng_range(RaskRng *rng, int64_t lo, int64_t hi);
void     rask_rng_shuffle(RaskRng *rng, RaskVec *v);
void    *rask_rng_choice(RaskRng *rng, RaskVec *v);

// Module-level convenience (thread-local PRNG)
double   rask_random_f64(void);
float    rask_random_f32(void);
uint64_t rask_random_u64(void);
void     rask_random_shuffle(RaskVec *v);
void    *rask_random_choice(RaskVec *v);
int64_t  rask_random_i64(void);
int64_t  rask_random_bool(void);
int64_t  rask_random_range(int64_t lo, int64_t hi);

// ─── FS module ──────────────────────────────────────────────
// Higher-level file operations. Return FILE* as i64.


int64_t     rask_fwrite_vec(int64_t fptr, const RaskVec *v);

// Thin wrappers for libc functions whose names clash with Rask methods
// or that access C struct fields
int32_t     rask_libc_rename(const char *from, const char *to);
int32_t     rask_libc_unlink(const char *path);
int32_t     rask_libc_mkdir(const char *path, uint32_t mode);
int32_t     rask_libc_access(const char *path, int32_t mode);
void       *rask_libc_fopen(const char *path, const char *mode);
int32_t     rask_libc_fclose(void *f);
int32_t     rask_libc_ferror(void *f);
size_t      rask_libc_fread(void *ptr, size_t size, size_t count, void *f);
size_t      rask_libc_fwrite(const void *ptr, size_t size, size_t count, void *f);
int32_t     rask_libc_fseek(void *f, int64_t offset, int32_t whence);
int64_t     rask_libc_ftell(void *f);
size_t      rask_libc_strlen(const char *s);
char       *rask_libc_getcwd(char *buf, size_t size);
char       *rask_libc_getenv(const char *name);
char       *rask_libc_realpath(const char *path, char *resolved);
void       *rask_libc_opendir(const char *path);
const char *rask_libc_readdir(void *dir);
int32_t     rask_libc_closedir(void *dir);
int64_t     rask_fs_open(const RaskStr *path);
int64_t     rask_fs_create(const RaskStr *path);
int64_t     rask_fs_open_with(const RaskStr *path, int64_t flags);
int64_t     rask_fs_read_dir_names(const RaskStr *path);
int64_t     rask_fs_remove_dir(const RaskStr *path);
int64_t     rask_fs_kind(const RaskStr *path);

// One stat into a thread-local slot, then its fields read off one at a time:
// Rask can't hold a `struct stat`. The loads are 0, or -1 with errno set.
int64_t     rask_fs_stat_load(const RaskStr *path);
int64_t     rask_file_stat_load(int64_t file);
uint64_t    rask_stat_loaded_size(void);
int64_t     rask_stat_loaded_mtime(void);
int64_t     rask_stat_loaded_atime(void);

// ─── File instance methods ──────────────────────────────────
// Operate on FILE* handles returned by rask_fs_open/rask_fs_create.

// std.io/K1, K3. `whence` follows `SeekFrom`'s declaration order —
// 0 = Start, 1 = End, 2 = Current — not SEEK_SET's numbering. Both hand back
// the absolute position, or -1 with errno set.
int64_t     rask_file_seek(int64_t file, int64_t whence, int64_t offset);
int64_t     rask_file_position(int64_t file);
int64_t     rask_file_close(int64_t file);
// ─── String-out-param calls ────────────────────────────────
// A call that hands a string back through an out-param says how it ended, and
// carries the reason when it failed. It used to return a bare 0/1, and codegen
// turned every 1 into `IoError.UnexpectedEof` — right for `read_line`, wrong
// for a file read, which reported "unexpected end of file" for a descriptor
// that was write-only (#682).
// "Bad file descriptor (os error 9)" — the exact shape Rust's std::io::Error
// prints, which is what the interpreter reports, so both backends say the same
// thing. Defined further down runtime.c; declared here because the string-out
// calls above it need it.
const char *rask_io_error_text(int32_t err);
void rask_io_error_message(RaskStr *out, int32_t err);
int32_t rask_io_errno(void);
int32_t rask_io_error_kind(int32_t err);

// How a string-out-param call ended: `RASK_STROUT_*`. ERROR means *err_out
// holds the message (IoError.Other), EOF that the input ran out.

int64_t     rask_file_read_bytes(int64_t file);
int64_t     rask_file_read_some(int64_t file, int64_t max);
int64_t     rask_file_flush(int64_t file);
int64_t     rask_file_write(int64_t file, const RaskStr *content);
int64_t     rask_file_write_bytes(int64_t file, int64_t vec_ptr);
int64_t     rask_file_write_line(int64_t file, const RaskStr *content);
int64_t     rask_fwrite_all(void *f, const char *ptr, size_t len);  // f is a FILE *
int32_t     rask_libc_mkdir_or_dir(const char *path, uint32_t mode);
RaskVec    *rask_file_lines(int64_t file);

// ─── IO module ──────────────────────────────────────────────
// Raw file-descriptor I/O (runtime.c).
int64_t     rask_io_open(const char *path, int64_t flags, int64_t mode);
int64_t     rask_io_close(int64_t fd);
int64_t     rask_io_read(int64_t fd, void *buf, int64_t len);
int64_t     rask_io_write(int64_t fd, const void *buf, int64_t len);
int64_t     rask_io_read_line(RaskStr *out, RaskStr *err_out);
int64_t     rask_io_write_string(int64_t fd, int64_t str_ptr);
int64_t     rask_io_std_write_text(int64_t which, int64_t str_ptr);
int64_t     rask_io_std_write_bytes(int64_t which, int64_t vec_ptr);
int64_t     rask_io_std_flush(int64_t which);
int64_t     rask_io_std_read_bytes(int64_t max);

// ─── Time module ────────────────────────────────────────────
// Instant = i64 nanoseconds (CLOCK_MONOTONIC), Duration = u64 nanoseconds (D1, D4).

int64_t rask_time_Instant_now(void);
int64_t rask_time_wall_clock_nanos(void);
int64_t rask_time_Instant_elapsed(int64_t instant_ns);
uint64_t rask_time_Duration_from_nanos(uint64_t ns);
uint64_t rask_time_Duration_from_millis(uint64_t ms);
uint64_t rask_time_Duration_as_nanos(uint64_t duration_ns);
uint64_t rask_time_Duration_as_millis(uint64_t duration_ns);
uint64_t rask_time_Duration_as_micros(uint64_t duration_ns);
uint64_t rask_time_Duration_as_secs(uint64_t duration_ns);
double  rask_time_Duration_as_secs_f64(uint64_t duration_ns);
double  rask_time_Duration_as_secs_f32(uint64_t duration_ns);
uint64_t rask_time_Duration_seconds(uint64_t secs);
uint64_t rask_time_Duration_millis(uint64_t ms);
uint64_t rask_time_Duration_micros(uint64_t us);
uint64_t rask_time_Duration_nanos(uint64_t ns);
uint64_t rask_time_Duration_from_secs_f64(double secs);
int64_t rask_time_Instant_duration_since(int64_t self_ns, int64_t other_ns);

// ─── Net module ─────────────────────────────────────────────
// Basic TCP socket operations.

int64_t rask_net_tcp_listen(const RaskStr *addr);
int8_t  rask_net_resolves(const RaskStr *addr);
int64_t rask_net_resolve(const RaskStr *host);
int64_t rask_net_udp_bind(const RaskStr *addr);
int64_t rask_net_udp_send_to(int64_t fd, int64_t vec_ptr, const RaskStr *addr);
int64_t rask_net_udp_receive(int64_t fd);
int64_t rask_net_udp_try_receive(int64_t fd);
int64_t rask_net_tcp_connect(const RaskStr *addr);
int64_t rask_net_tcp_connect_within(const RaskStr *addr, int64_t limit_ns);
int64_t rask_net_set_timeout(int64_t fd, int64_t limit_ns);
int64_t rask_net_tcp_accept(int64_t listen_fd);
void    rask_net_close(int64_t fd);
int64_t rask_net_dup(int64_t fd);
int64_t rask_net_shutdown_write(int64_t fd);
int64_t rask_net_write_all(int64_t fd, int64_t str_ptr);
int64_t rask_net_read_bytes(int64_t fd);
int64_t rask_net_read_some(int64_t fd, int64_t max, int64_t limit_ns);
int64_t rask_net_write_bytes(int64_t fd, int64_t vec_ptr);
void    rask_net_remote_addr(RaskStr *out, int64_t fd);
void    rask_net_local_addr(RaskStr *out, int64_t fd);

// ─── Process ────────────────────────────────────────────────
void    rask_exit(int64_t code);
// Sim runs only: turn on the faults `mask` names. False outside sim.
int64_t rask_sim_enable_faults(int64_t mask);

// Response reading (reads until EOF for Connection: close pattern).

// ─── JSON module ────────────────────────────────────────────
// Encode helpers — used by codegen-generated struct serialization.

typedef struct RaskJsonBuf RaskJsonBuf;

RaskJsonBuf *rask_json_buf_new(void);
void         rask_json_buf_add_string(RaskJsonBuf *buf, const RaskStr *key, const RaskStr *val);
void         rask_json_buf_add_i64(RaskJsonBuf *buf, const RaskStr *key, int64_t val);
void         rask_json_buf_add_u64(RaskJsonBuf *buf, const RaskStr *key, uint64_t val);
void         rask_json_buf_add_f64(RaskJsonBuf *buf, const RaskStr *key, double val);
void         rask_json_buf_add_bool(RaskJsonBuf *buf, const RaskStr *key, int64_t val);
void         rask_json_buf_add_raw(RaskJsonBuf *buf, const RaskStr *key, const RaskStr *raw_json);
void         rask_json_buf_finish(RaskStr *out, RaskJsonBuf *buf);

void         rask_json_encode_string(RaskStr *out, const RaskStr *s);
void         rask_json_encode_i64(RaskStr *out, int64_t val);
void         rask_json_encode_u64(RaskStr *out, uint64_t val);
void         rask_json_encode_f64(RaskStr *out, double val);
// The compact encoding of a struct, indented the way `json.encode_pretty` prints.
void         rask_json_pretty(RaskStr *out, const RaskStr *compact);

// JSON array buffer — keyless element encoding for Vec serialization.
RaskJsonBuf *rask_json_buf_new_array(void);
void         rask_json_buf_array_add_raw(RaskJsonBuf *buf, const RaskStr *raw_json);
void         rask_json_buf_array_add_string(RaskJsonBuf *buf, const RaskStr *val);
void         rask_json_buf_array_add_i64(RaskJsonBuf *buf, int64_t val);
void         rask_json_buf_array_add_u64(RaskJsonBuf *buf, uint64_t val);
void         rask_json_buf_array_add_f64(RaskJsonBuf *buf, double val);
void         rask_json_buf_array_add_bool(RaskJsonBuf *buf, int64_t val);
void         rask_json_buf_finish_array(RaskStr *out, RaskJsonBuf *buf);

// ─── JSON value tree + typed decode (json.c) ────────────────
//
// `json.decode<T>(s)` lowers to: build a shape describing T, hand it and the
// input to rask_json_decode_into, read back the error kind. The shape is what
// stands in for reflection — codegen has no type info at runtime.

// Parsed value kinds: `RASK_JSON_NULL` … `RASK_JSON_OBJ`.

// Decode outcomes, `RASK_JSON_OK` and `RASK_JSON_ERR_*`. Nonzero maps onto a
// JsonError variant at the call site.

// Shape kinds. The primitives come first and their order is the index into the
// singleton table, so keep them contiguous and keep PRIM_COUNT last of them.
// `RASK_JSHAPE_*`.

// Shape field flags.
// Not in the serialized form (`@no_serialize`): encode leaves it out, and
// decode never looks for it and always runs its fill. `RASK_JFIELD_NOT_SERIALIZED`.

// Writes a field's default into its slot. Called for a field the input leaves
// out; generated per field by the call site.
typedef void (*RaskJsonFill)(void *slot);

// A type's own `decode` (std.encoding/E12b): reads the wire value at `wire`,
// consuming it, and writes the decoded value into `dst`. Returns 0, or nonzero
// after `rask_json_custom_reject` recorded why it refused.
typedef int64_t (*RaskJsonCustom)(void *wire, void *dst);

// A type's own `encode` (std.encoding/E12b), for the encoder: writes the JSON
// text of the value at `src` into the string at `out`, which the encoder frees.

typedef struct RaskJsonVal RaskJsonVal;
typedef struct RaskJsonShape RaskJsonShape;

RaskJsonVal *rask_json_tree_parse(const RaskStr *s);
void         rask_json_tree_free(RaskJsonVal *v);

RaskJsonShape *rask_json_shape_prim(int64_t kind);
RaskJsonShape *rask_json_shape_struct(int64_t size);
RaskJsonShape *rask_json_shape_vec(RaskJsonShape *elem, int64_t elem_slot,
                                   const int32_t *owned, int64_t n_owned, int64_t align);
RaskJsonShape *rask_json_shape_map(RaskJsonShape *val, int64_t val_slot,
                                   const int32_t *owned, int64_t n_owned, int64_t align);
RaskJsonShape *rask_json_shape_opt(RaskJsonShape *inner, int64_t total_size,
                                   int64_t payload_offset);
void           rask_json_shape_field(RaskJsonShape *s, const RaskStr *key, int64_t offset,
                                     RaskJsonShape *fs, int64_t flags, RaskJsonFill fill);
RaskJsonShape *rask_json_shape_enum(int64_t size, int64_t tag_offset, int64_t tag_width);
void           rask_json_shape_variant(RaskJsonShape *s, int64_t tag, RaskJsonShape *payload,
                                       const RaskStr *name, int64_t bare);
void           rask_json_shape_enum_tag(RaskJsonShape *s, const RaskStr *key);
RaskJsonShape *rask_json_shape_array(RaskJsonShape *elem, int64_t elem_slot, int64_t count);
// A `T or E`'s shape: either side, at the payload offset. Claims only.
RaskJsonShape *rask_json_shape_result(RaskJsonShape *ok, RaskJsonShape *err, int64_t total_size,
                                      int64_t payload_offset);
// A map's key, when it isn't a string: a primitive, compared by its bytes.
// The map shape takes the key shape over. Claims only; JSON keys are strings.
void           rask_json_shape_map_key(RaskJsonShape *map, RaskJsonShape *key);
// A type that builds itself (`claims.Generate`): `generate` writes one into
// the slot it's given. Claims only.
RaskJsonShape *rask_json_shape_generated(int64_t size, void *generate);
// A type with its own `decode`: its size, the shape of what `decode` reads,
// how many bytes that takes, the function that calls `decode`, and what the
// wire value owns.
RaskJsonShape *rask_json_shape_custom(int64_t size, RaskJsonShape *wire, int64_t wire_size,
                                      void *decode, const int32_t *owned, int64_t n_owned,
                                      int64_t align);
// A custom decode's refusal: the message of the error it returned.
void           rask_json_custom_reject(const RaskStr *msg);
// A type with its own `encode`: its size, and the function that gives its
// value as JSON text. Encoding only.
RaskJsonShape *rask_json_shape_ref(RaskJsonShape *target);
void rask_json_shape_ref_bind(RaskJsonShape *ref, RaskJsonShape *target);
void           rask_json_shape_free(RaskJsonShape *s);

// A decode that fails partway leaves what it read in `dst`, which the caller
// zeroed first and frees.
int64_t rask_json_decode_into(void *dst, RaskJsonShape *shape, const RaskStr *input);
int64_t rask_json_error_kind(void);
void    rask_json_error_message(RaskStr *out, int64_t part);

// ─── CLI args ───────────────────────────────────────────────

void        rask_args_init(int argc, char **argv);
int64_t     rask_args_count(void);
const char *rask_args_get(int64_t index);

// Environment variables
int64_t     rask_os_env(const RaskStr *name, RaskStr *out);
void           rask_os_env_or(RaskStr *out, const RaskStr *name, const RaskStr *def);

// ─── Print locking ─────────────────────────────────────────
// Codegen brackets the writes for one print/println call with these, so the
// whole line lands before another thread's does. Recursive: nesting is fine.
void rask_print_lock(void);
void rask_print_unlock(void);
void rask_eprint_lock(void);
void rask_eprint_unlock(void);

// Release everything this thread still holds — the panic path calls it before
// longjmping past an unlock that will never run.
void rask_print_unlock_all(void);

// ─── Panic ─────────────────────────────────────────────────
// Structured panic: aborts in main thread, catchable in spawned tasks.
// Spawned tasks use setjmp/longjmp to convert panics into JoinError.

// Room for a message whose operands are numbers, which are bounded: a double
// near the top of its range is ~309 digits with no exponent form
// (RASK_F64_BUF_SIZE), and the comparison messages print each operand twice.
// A message that carries the program's own text (a string, a Vec rendered for
// an assertion, a hand-written message) has no bound and is built to size with
// `rask_msg_format`.
#define RASK_PANIC_MSG_MAX 2048

_Noreturn void rask_panic(const char *msg);
_Noreturn void rask_panic_at(const char *file, int32_t line, int32_t col,
                             const char *msg);
_Noreturn void rask_panic_fmt(const char *fmt, ...);

// `rask_panic` and `rask_panic_at` for a message the caller malloc'd and hands
// over: no copy, and no leak on the way out.
_Noreturn void rask_panic_owned(char *msg);
_Noreturn void rask_panic_at_owned(const char *file, int32_t line, int32_t col,
                                   char *msg);

// printf into a malloc'd block of exactly the size the result needs.
char *rask_msg_format(const char *fmt, ...);
char *rask_msg_vformat(const char *fmt, va_list ap);

// ctrl.panic/A1: an `extern "C"` function's body is bracketed with these, so a
// panic inside it aborts at the boundary instead of unwinding into the C
// caller's frames. Nesting is counted; a normal return unwinds one level.
void rask_ffi_boundary_enter(void);
void rask_ffi_boundary_exit(void);
int  rask_in_ffi_boundary(void);

// Thread-local panic location — codegen sets before panicking calls
void rask_set_panic_location(const char *file, int32_t line, int32_t col);

// The user's call into the stdlib body now running, which that body's panics
// report (#2880). Codegen brackets each such call with these; `save` is a slot
// in the caller's frame that keeps the outer site until the call returns.
typedef struct RaskCallSite {
    const char *file;
    int32_t     line;
    int32_t     col;
} RaskCallSite;
void rask_call_site_enter(RaskCallSite *save, const char *file, int32_t line, int32_t col);
void rask_call_site_leave(const RaskCallSite *save);

// Location-aware panic wrappers for codegen
void rask_panic_unwrap(int32_t was_error);

// Checked-arithmetic panics that name their operands (ctrl.panic/F3). `tail` is
// the static "<type> range [min, max]" / "<type> bit width (n)" half.
_Noreturn void rask_panic_overflow_binary(const char *file, int32_t line, int32_t col,
                                          const char *op, const char *tail,
                                          int64_t lhs, int64_t rhs, int32_t is_unsigned);
_Noreturn void rask_panic_overflow_neg(const char *file, int32_t line, int32_t col,
                                       const char *tail, int64_t operand);
_Noreturn void rask_panic_shift_amount(const char *file, int32_t line, int32_t col,
                                       const char *tail, int64_t amount);
// The 128-bit forms. Separate because printing a 128-bit value needs the digit
// walk in int128.c — snprintf has no conversion for one.
_Noreturn void rask_panic_overflow_binary_i128(const char *file, int32_t line, int32_t col,
                                               const char *op, const char *tail,
                                               RaskI128 lhs, RaskI128 rhs, int32_t is_unsigned);
_Noreturn void rask_panic_overflow_neg_i128(const char *file, int32_t line, int32_t col,
                                            const char *tail, RaskI128 operand);
void rask_panic_unwrap_at(const char *file, int32_t line, int32_t col, int32_t was_error);
void rask_assert_fail(void);
void rask_assert_fail_at(const char *file, int32_t line, int32_t col);
void rask_assert_fail_msg(const char *msg);
void rask_assert_fail_msg_at(const char *msg, const char *file,
                             int32_t line, int32_t col);
// `check` records and carries on where `assert` unwinds; the message is built
// by the same formatter either way (std.testing/A1 vs A2).
void rask_check_fail(const char *msg);

// One call of a test-shaped function with the harness's panic recovery
// (test.c). `*error_msg` is malloc'd or NULL.
#define RASK_TEST_PASSED  0
#define RASK_TEST_FAILED  1
#define RASK_TEST_SKIPPED 2
int rask_test_call(void (*fn)(void), char **error_msg, int *expects_fail);
const char *rask_test_record_mark(void);
// The test and benchmark runners codegen emits (test.c, bench.c).
void rask_test_start(void);
// Take RASK_TEST_RECORD_MARK out of the environment; first thing a runner does.
void rask_test_take_record_mark(void);
int  rask_test_run(void (*fn)(void), const char *name);
void rask_test_skip(const char *reason);
void rask_test_skip_flag(void);
void rask_test_expect_fail(void);
// `expect_text(actual, "…")` (std.testing/T21): `written` is 0 when the call
// left the literal out. `site` names the call for the runner.
void rask_test_expect_text(const RaskStr *actual, const RaskStr *expected,
                           int64_t written, int64_t site);
// The test a `check` on this thread counts against: the running one, or 0
// outside a test. A spawned task carries the run of whoever spawned it, so a
// thread a test left running can't fail the next one.
int64_t rask_test_run_here(void);
void rask_bench_run(void (*fn)(void), const char *name);
void rask_test_json_escaped(const char *s);

// Claims (type.claims). `claims.input<T>` lowers to a shape of T and a call
// to rask_claim_fill, then notes how the value prints; the step counter is
// called from loop back-edges and function entries in a claim build.
void     rask_claim_fill(void *dst, RaskJsonShape *shape);
void     rask_claim_note_input(const RaskStr *text);
void     rask_claim_step(void);
void     rask_claim_start(void);
void     rask_claim_reached_end(void);
// `Choices.below(n)`: a choice below `n`, drawn like every other.
uint64_t rask_claim_below(uint64_t n);
int64_t  rask_claim_run(void (*fn)(void), const char *name, int64_t seed, int64_t budget);
void rask_check_fail_msg_at(const char *msg, const char *file,
                            int32_t line, int32_t col);
void rask_assert_fail_cmp_bool(int64_t left, int64_t right,
                               const char *op, const char *file,
                               int32_t line, int32_t col);
void rask_check_fail_cmp_bool(int64_t left, int64_t right,
                              const char *op, const char *file,
                              int32_t line, int32_t col);
void rask_check_fail_cmp_i64(int64_t left, int64_t right,
                             const char *op, const char *file,
                             int32_t line, int32_t col);
void rask_check_fail_cmp_char(int64_t left, int64_t right,
                              const char *op, const char *file,
                              int32_t line, int32_t col);
void rask_check_fail_cmp_str(const RaskStr *left, const RaskStr *right,
                             const char *op, const char *file,
                             int32_t line, int32_t col);
void rask_check_fail_cmp_f64(double left, double right,
                             const char *op, const char *file,
                             int32_t line, int32_t col);
void rask_check_fail_cmp_f32(float left, float right,
                             const char *op, const char *file,
                             int32_t line, int32_t col);

void rask_assert_fail_cmp_i64(int64_t left, int64_t right,
                              const char *op, const char *file,
                              int32_t line, int32_t col);
void rask_assert_fail_cmp_char(int64_t left, int64_t right,
                               const char *op, const char *file,
                               int32_t line, int32_t col);
void rask_assert_fail_cmp_bool(int64_t left, int64_t right,
                               const char *op, const char *file,
                               int32_t line, int32_t col);
void rask_assert_fail_cmp_str(const RaskStr *left, const RaskStr *right,
                              const char *op, const char *file,
                              int32_t line, int32_t col);
void rask_assert_fail_cmp_debug(const RaskStr *left, const RaskStr *right,
                                const char *op, const char *file,
                                int32_t line, int32_t col);
void rask_check_fail_cmp_debug(const RaskStr *left, const RaskStr *right,
                               const char *op, const char *file,
                               int32_t line, int32_t col);
void rask_assert_fail_cmp_f64(double left, double right,
                              const char *op, const char *file,
                              int32_t line, int32_t col);
void rask_assert_fail_cmp_f32(float left, float right,
                              const char *op, const char *file,
                              int32_t line, int32_t col);

// Install/remove panic handler for the current thread.
// Used internally by rask_spawn — not part of the public API.
typedef struct RaskPanicCtx RaskPanicCtx;
RaskPanicCtx *rask_panic_install(void);
void          rask_panic_remove(void);

// A panic caught where it happened: a task run in place keeps it as its result.
typedef struct RaskCaughtPanic {
    char *message;   // malloc'd
    int   located;   // the message starts with `file:line: `
} RaskCaughtPanic;
RaskCaughtPanic *rask_panic_catch(void (*fn)(void *, void *), void *a, void *b);
void             rask_panic_discard(RaskCaughtPanic *caught);

// Task ids (ctrl.panic/F1) — used internally by thread.c/green.c to prefix
// panic output with "task N" while a runtime task is executing.
int64_t rask_next_task_id(void);
void    rask_panic_set_task_id(int64_t id);

// ─── Green scheduler (M:N) ──────────────────────────────────
// Work-stealing scheduler with io_uring/epoll I/O engine.
// Tasks are stackless state machines: poll_fn(state, ctx) → 0=READY, 1=PENDING.

// Whether green.c is part of this build. It needs an I/O engine, and the only
// two are epoll and io_uring — so off Linux there is no green scheduler and
// nothing below this line is defined. `LINUX_SOURCES` in
// rask-cli/src/commands/link.rs and `LINUX_ONLY` in runtime/Makefile decide the
// same thing for the build; this is how a portable source asks. Sim keeps it:
// green.c's workers are then threads sim.c schedules from the seed.
#if defined(__linux__) && !defined(RASK_NO_GREEN)
#define RASK_HAS_GREEN 1
#else
#define RASK_HAS_GREEN 0
#endif

// Every name below is defined by green.c on a build that has the scheduler and
// by green_threads.c on one that doesn't, so a caller needs neither to care.
// Off Linux a task is an OS thread, which is what Phase A concurrency is
// (conc.strategy/A1); the difference is that tasks don't multiplex.

void      rask_runtime_init(int64_t worker_count);
void      rask_runtime_shutdown(void);

// ─── Tasks and handles (thread.c) ──────────────────────────
// Every spawn form — a green task, a thread, a pooled job — records how it
// ended in one `RaskTask`, and the `Handle<T>` user code holds is a pointer to
// it (conc.async/H5).

typedef struct RaskTask RaskTask;

// Function signature for spawned tasks: takes environment pointer, hands back
// the task's return value. A task body that returns nothing still matches this
// on every ABI Rask targets — the unused return register is simply garbage,
// and join() on a `Handle<void>` never looks at it.
typedef int64_t (*RaskTaskFn)(void *env);

// How a joined task ended. Codegen turns this into the Result tag, so the
// numbering here is the only thing the two sides have to agree on besides the
// offsets. `RASK_JOIN_OK`, `RASK_JOIN_PANICKED`.

// Wait, and report how it ended separately from the value, so a task that
// legitimately returns -1 isn't mistaken for a panic. `*value_out` gets the
// return value (0 when it panicked); `*msg_out` is always left a valid string:
// the panic message, or empty. Consumes the handle.
int64_t rask_handle_join(void *h, int64_t *value_out, RaskStr *msg_out);

// Raise the cancel flag, then join. The body's own ending is the answer.
int64_t rask_handle_cancel(void *h, int64_t *value_out, RaskStr *msg_out);

// Let it run on. Consumes the handle.
void rask_handle_detach(void *h);

// Whether whatever is running the caller has been asked to stop.
int8_t rask_handle_cancelled(void);

// A wait a cancel ends (conc.async/CN3): a channel receive or send, a sleep, a
// socket. The wait registers how to wake it, loops on its own condition and on
// `rask_cancel_requested()`, and deregisters once it has let go of its locks.
// `rask_cancel_wait_begin` answers whether the cancel came already. Outside a
// task nothing can cancel the caller, and these do nothing.
typedef struct RaskCancelWake {
    void (*wake)(struct RaskCancelWake *w);
    void *a;
    void *b;
} RaskCancelWake;
int  rask_cancel_requested(void);
int  rask_cancel_wait_begin(RaskCancelWake *w);
void rask_cancel_wait_end(void);
// The waker for a condvar wait: lock `mutex`, broadcast `cond`.
RaskCancelWake rask_cancel_wake_cond(void *mutex, void *cond);
// A thread (not a fiber) waiting on a socket, as `rask_io_wait`.
int  rask_thread_io_wait(int64_t fd, int64_t want_write, int64_t deadline_ns);

// For the runners (green.c, threadpool.c). A new task holds two refs: the
// handle's and the runner's.
RaskTask *rask_task_new(void);
// The closure allocation the body runs out of, and whether its result is a
// heap box. The task frees both if nobody takes them.
void      rask_task_adopt_closure(RaskTask *t, void *closure_base, int64_t result_owned);
// Record how the body ended and wake a joiner. `panic_msg` is NULL for a
// normal return, else a `strdup`'d message the task now owns.
void      rask_task_finish(RaskTask *t, int64_t result, char *panic_msg);
void      rask_task_release(RaskTask *t);
int64_t   rask_task_id(RaskTask *t);
// What `cancelled()` reads on this thread. A green worker sets it around each
// fiber it runs.
void      rask_task_set_current(RaskTask *t);
// The test run the running task was spawned in (`rask_test_run_here`), or -1
// on a thread that isn't running a task.
int64_t   rask_task_test_run(void);
// Run a body on the calling thread, catching its panic, then finish the task.
void      rask_task_run_body(RaskTask *t, RaskTaskFn func, void *env);

// `spawn`: a green task where there's a scheduler, a thread where there isn't.
RASK_PANICS RaskTask *rask_green_closure_spawn(void *closure_ptr, int64_t result_owned);

// ─── Threads ───────────────────────────────────────────────
// Phase A concurrency: one OS thread per spawn (conc.strategy/A1).

// ctrl.panic/O4: block until every detached task has finished reporting, so a
// detached panic can't be lost to process exit. Called from `main`.
void rask_await_detached_tasks(void);

// Program threads outside the green scheduler, for its deadlock check
// (thread.c). A thread this runtime creates counts itself in at start and out
// at exit; the scope's own thread is counted from the beginning.
void    rask_outside_thread_start(void);
void    rask_outside_thread_exit(void);
int64_t rask_outside_running(void);
int64_t rask_outside_progress(void);

// Wait until a non-blocking socket is readable (or has a connection to
// accept), or writable. A green task parks; any other caller blocks in poll.
// `deadline_ns` is a time on `rask_io_clock_ns`, or 0 to wait for ever.
// RASK_IO_READY, RASK_IO_CANCELLED when a cancel ended the wait
// (conc.async/CN3; the caller fails with ECANCELED), RASK_IO_TIMED_OUT when
// the deadline passed first (the caller fails with ETIMEDOUT).
#define RASK_IO_READY     0
#define RASK_IO_CANCELLED 1
#define RASK_IO_TIMED_OUT 2
int  rask_io_wait(int64_t fd, int64_t want_write, int64_t deadline_ns);
// The clock socket deadlines are on: CLOCK_MONOTONIC, sim's clock under sim.
int64_t rask_io_clock_ns(void);
// The deadline for a wait of `limit_ns` (above 0) starting now, or 0 (never)
// when it falls past the end of the clock: a limit of centuries is no limit.
int64_t rask_io_deadline_after(int64_t limit_ns);

// `using Multitasking(workers: n)` on a build with no green scheduler: the
// scope installs the count and a task body waits for one of the slots. Inert
// while nothing installs one. See thread.c.
void rask_task_slots_install(int64_t n);
void rask_task_slots_clear(void);
// The one active `using Multitasking` (conc.async/C1): entering a second panics.
void rask_scope_enter(void);
void rask_scope_leave(void);
void rask_scope_close_if_open(void);
int  rask_task_slot_release(void);
void rask_task_slot_retake(int released);
// Hand the slot to a waiting task if this one is past its budget.
void rask_task_slot_preempt(void);

// Sleep the current thread for the given number of nanoseconds.
int64_t rask_sleep_ns(int64_t ns);

// Spawn a thread running a closure [func_ptr | captures...].
RaskTask *rask_closure_spawn(void *closure_ptr, int64_t result_owned);
RaskTask *rask_closure_spawn_then(void *closure_ptr, int64_t result_owned, void (*done)(void));
// `Thread.spawn`: the same, refused under sim.
RASK_PANICS RaskTask *rask_thread_spawn(void *closure_ptr, int64_t result_owned);

// ─── Worker pool (threadpool.c) ────────────────────────────
// `using ThreadPool(workers: n)` brackets its block with these. Workers are
// OS threads that run a job to completion (conc.io-context/IO2) — a plain
// pool, independent of the green scheduler that `using Multitasking` starts.

// Start n workers (n <= 0 means one per core). Idempotent.
void rask_threadpool_init(int64_t worker_count);

// Drain the queue, stop the workers, join them. Idempotent.
void rask_threadpool_shutdown(void);
void rask_threadpool_close_if_open(void);

// ThreadPool.spawn — enqueues a job. Outside a `using ThreadPool` block there
// is no pool, so it falls back to one thread.
RASK_PANICS RaskTask *rask_threadpool_spawn(void *closure_ptr, int64_t result_owned, int8_t requires_pool);
// A pooled job not yet started; whoever claims it first runs it.
void      rask_task_pool_queue(RaskTask *t, RaskTaskFn func, void *env);
int       rask_task_pool_claim(RaskTask *t);
// Its body runs on a pool worker (conc.async/B6).
void      rask_task_mark_on_pool(RaskTask *t);
// Run a task's body on this thread, now, catching its panic as its result.
void      rask_task_run_inline(RaskTask *t, RaskTaskFn func, void *env);
// A task block joined in the frame that spawned it (conc.async/S5): its
// closure points into the frame, and a panic before its join waits for it.
// `target` is 0 for `spawn`, 1 for `Thread.spawn`, 2 for `ThreadPool.spawn`.
RaskTask *rask_task_spawn_borrowed(int64_t target, void *closure_ptr, int64_t result_owned,
                                   int8_t requires_pool);

// ─── Channels ──────────────────────────────────────────────
// Bounded ring buffer (capacity > 0) or rendezvous (capacity == 0).
// Reference-counted sender/receiver halves. Close-on-drop.

typedef struct RaskChannel RaskChannel;
typedef struct RaskSender  RaskSender;
typedef struct RaskRecver  RaskRecver;

// Status codes for channel operations, `RASK_CHAN_*`. CANCELLED: the task was
// cancelled while it waited (conc.async/CN3). The same code ends a sleep early.
#define RASK_CANCELLED RASK_CHAN_CANCELLED

// Create a channel. capacity=0 for rendezvous (unbuffered).
// Returns sender and receiver through out-params.
void rask_channel_new(int64_t elem_size, int64_t capacity,
                      RaskSender **tx_out, RaskRecver **rx_out);

// Blocking send. Copies elem_size bytes from data into the channel.
// Returns RASK_CHAN_OK, RASK_CHAN_CLOSED or RASK_CHAN_CANCELLED.
int64_t rask_channel_send(RaskSender *tx, const void *data);

// Blocking receive. Copies elem_size bytes from channel into data_out.
// Returns RASK_CHAN_OK or RASK_CHAN_CLOSED.
int64_t rask_channel_recv(RaskRecver *rx, void *data_out);

// Non-blocking variants.
int64_t rask_channel_try_send(RaskSender *tx, const void *data);
int64_t rask_channel_try_recv(RaskRecver *rx, void *data_out);

// Clone a sender (increment refcount). Multiple producers supported.
RaskSender *rask_sender_clone(RaskSender *tx);
RaskRecver *rask_recver_clone(RaskRecver *rx);

// Drop sender/receiver. Closes the channel half when refcount hits zero.
void rask_sender_drop(RaskSender *tx);
void rask_recver_drop(RaskRecver *rx);

// Channel wrappers for the codegen dispatch table.
// `let (tx, rx) = Channel<T>.buffered(n)`: `new` hands back the channel and
// each accessor makes the one handle of its kind. Nothing between the calls
// owns anything, which is the point — the 16-byte pair that used to carry the
// two handles could be freed by neither accessor and leaked once per channel.
int64_t rask_channel_get_tx(int64_t chan);
int64_t rask_channel_get_rx(int64_t chan);
void    rask_sender_drop_i64(int64_t tx);
void    rask_recver_drop_i64(int64_t rx);
int64_t rask_sender_clone_i64(int64_t tx);
int64_t rask_recver_clone_i64(int64_t rx);
int64_t rask_channel_try_recv_into(int64_t rx, int64_t out_ptr);
int64_t rask_channel_recv_into(int64_t rx, int64_t out_ptr);
int64_t rask_sender_close_i64(int64_t tx);
int64_t rask_recver_close_i64(int64_t rx);

// ─── Subprocess (std.os) ────────────────────────────────────
// The builder lives in Rask; this is the part that needs the OS. The captured
// output is thread-local and belongs to the most recent run on that thread.
int64_t rask_process_run(const RaskStr *program, const RaskVec *args, const RaskVec *envs,
                         const RaskStr *dir, int64_t stdin_mode, int64_t stdout_mode,
                         int64_t stderr_mode);
void    rask_process_stdout(RaskStr *out);
void     rask_process_stderr(RaskStr *out);

// std.os/C3–C4: a spawned child, reached through an opaque handle `Process`
// carries as an i64. `spawn` answers a handle or a negative errno.
int64_t  rask_process_spawn(const RaskStr *program, const RaskVec *args,
                            const RaskVec *envs, const RaskStr *dir,
                            int64_t stdin_mode, int64_t stdout_mode,
                            int64_t stderr_mode);
int64_t  rask_process_pid(int64_t handle);
int64_t  rask_process_wait(int64_t handle);
int64_t  rask_process_kill_and_wait(int64_t handle);
int64_t  rask_process_poll(int64_t handle);
int64_t  rask_process_write_stdin(int64_t handle, const RaskStr *data);
void     rask_process_read_stdout(RaskStr *out, int64_t handle);
void     rask_process_captured_stdout(RaskStr *out, int64_t handle);
void     rask_process_captured_stderr(RaskStr *out, int64_t handle);
void     rask_process_release(int64_t handle);

// os.signals (std.os/SG2): register a sender for each `Signal` in the list.
int64_t  rask_os_signal_forward(int64_t tx, const RaskVec *list);
// Drop the senders the signal reader holds, before the leak check at exit.
void     rask_signals_release(void);

// Round-robin starting offset for a native `select` with num_arms arms
// (conc.select/P1) — see rask-mir's lower_select.
int64_t rask_select_rotate(int64_t num_arms);
// A select with nothing ready: read the epoch before probing the arms, and
// if none was ready, wait for it to move (channel.c).
int64_t rask_select_epoch(void);
int64_t rask_select_wait(int64_t seen);  // 1 = cancelled

// Park the running green fiber for `ns` (green.c). Only valid on a fiber —
// check rask_fiber_active() first.
int  rask_fiber_sleep_ns(int64_t ns);  // 1 = a cancel ended it
int  rask_fiber_active(void);

// A task's share of the runtime's thread-local state, swapped on and off a
// worker thread as the task's fiber switches (panic.c).
size_t rask_task_tls_size(void);
void   rask_task_tls_swap(void *blob);

// Preemption (conc.runtime/P1-P3). Codegen checks the flag at every function
// entry and loop back-edge and calls the point when it's set. Only the green
// scheduler ever sets it; elsewhere it stays zero and the point does nothing.
extern int32_t rask_preempt_requested;
void rask_preempt_point(void);
int  rask_preempt_unsafe(void);
int  rask_panic_unwinding(void);
int  rask_print_lock_held(void);
// The parts of it thread.c and random.c keep, swapped by the call above.
size_t rask_thread_tls_size(void);
void   rask_thread_tls_swap(void *blob);
size_t rask_random_tls_size(void);
void   rask_random_tls_swap(void *blob);

// ─── Unwind stack (ctrl.panic/U1, U6) ──────────────────────
// Per-task LIFO list of what a panic runs on the way out: `ensure` hooks, and
// the unwind records of frames that own something. A record lives in its
// frame: this header, then one word per value the frame owns at the moment
// (zero for none), which `run` releases.

typedef struct RaskUnwindRec {
    struct RaskUnwindRec *next;
    void (*run)(struct RaskUnwindRec *self);
} RaskUnwindRec;

typedef void (*RaskEnsureFn)(void *ctx);

void rask_ensure_push(RaskEnsureFn fn, void *ctx);
void rask_ensure_pop(void);

// A frame's record, on entry and on every return.
void rask_unwind_push(RaskUnwindRec *rec);
void rask_unwind_pop(RaskUnwindRec *rec);

// Drain the whole stack LIFO (ctrl.panic/U1, U6, E2, E3).
void rask_ensure_run_all(void);

// A panic carried through frames the runtime doesn't see: the interpreter's,
// which catch each C call's panic (rask_panic_catch) and hand it outward
// themselves. Each frame notes the head on entry and runs what a panic would
// have run down to it on the way out; the outermost raises it again.
void *rask_unwind_head(void);
void  rask_unwind_run_to(void *head);
// Release what a panic releases before it unwinds: the print lock and the
// held accesses, down to the handler.
void  rask_panic_release_held(void);
// Raise a caught panic again: `msg` is malloc'd and owned by this call,
// `located` says it starts with `file:line: `.
_Noreturn void rask_panic_rethrow(char *msg, int located);

// Park/resume the current thread's stack head (opaque; for fiber workers).
void *rask_ensure_stack_take(void);
void  rask_ensure_stack_set(void *head);

// ─── Held access (ctrl.panic/U3, U4) ───────────────────────
// A `with` block over a sync box, and the inline `m.lock().f` form, emit an
// acquire and a release around the access. Only the release is inline, so a
// panic in between jumped straight past it and left the lock held for the rest
// of the process — the next acquirer blocked forever, including an ensure body
// running during that very unwind. Each acquire registers its release here, the
// matching release deregisters it, and the panic path drains what's left before
// running any ensure.

typedef void (*RaskReleaseFn)(int64_t handle);

void rask_access_push(RaskReleaseFn fn, int64_t handle);
int  rask_access_held(int64_t handle);
void rask_access_pop(int64_t handle);
void rask_access_release_all(void);

// Park/resume the current thread's held-access stack (opaque; fiber workers).
void *rask_access_stack_take(void);
void  rask_access_stack_set(void *head);

// ─── Mutex ─────────────────────────────────────────────────
// Exclusive access wrapper. Closure-based: data accessed only inside lock.
// Wraps pthread_mutex (conc.sync/MX1-MX2).

typedef struct RaskMutex RaskMutex;

// `data_align` past 16 puts the payload in an aligned block (`@align(64)`).
RaskMutex *rask_mutex_new(const void *initial_data, int64_t data_size, int64_t data_align);
void       rask_mutex_free(RaskMutex *m);

// Pointer-based codegen wrappers for Mutex.
int64_t rask_mutex_new_ptr(int64_t data_ptr, int64_t data_size, const int32_t *owned,
                           int64_t n_owned, int64_t data_align);
int64_t rask_mutex_acquire(int64_t mutex);
void    rask_mutex_release(int64_t mutex);
int64_t rask_mutex_data(int64_t mutex);
int64_t rask_mutex_try_acquire(int64_t mutex);
int64_t rask_shared_read_acquire(int64_t shared);
int64_t rask_shared_write_acquire(int64_t shared);
int64_t rask_shared_data(int64_t shared);
void    rask_shared_release(int64_t shared);

// Staged access (conc.sync/ST1–ST4). `acquire` locks and hands back a working
// copy; `commit` puts it back as one move and unlocks; `discard` drops it and
// unlocks. Codegen schedules the commit as the block's inline cleanup, and the
// acquire registers the discard on the unwind stack — so a panic runs one and an
// ordinary exit the other, without either path knowing about the other.
int64_t rask_mutex_staged_acquire(int64_t mutex);
int64_t rask_mutex_staged_open(int64_t mutex);
int64_t rask_mutex_staged_data(int64_t mutex);
void    rask_mutex_staged_commit(int64_t mutex);
void    rask_mutex_staged_discard(int64_t mutex);
int64_t rask_shared_staged_acquire(int64_t shared);
int64_t rask_shared_staged_open(int64_t shared);
void    rask_staged_filled(int64_t handle);
int64_t rask_shared_staged_data(int64_t shared);
void    rask_shared_staged_commit(int64_t shared);
void    rask_shared_staged_discard(int64_t shared);
int64_t rask_mutex_clone(int64_t mutex);
void    rask_mutex_drop(int64_t mutex);

// ─── Shared (RwLock) ───────────────────────────────────────
// Multiple-reader / exclusive-writer wrapper (conc.sync/SY1, R1-R3).
// Wraps pthread_rwlock.

typedef struct RaskShared RaskShared;

RaskShared *rask_shared_new(const void *initial_data, int64_t data_size, int64_t data_align);
void        rask_shared_free(RaskShared *s);

// Rask closure layout (see closures.rs): [func_ptr(8) | env...].
// The call takes the env pointer as its first argument.
#define CLOSURE_FUNC(cl)  (*(int64_t *)(intptr_t)(cl))
#define CLOSURE_ENV(cl)   ((cl) + 8)

// i64-based Shared wrappers for codegen dispatch table.
int64_t rask_shared_clone_i64(int64_t shared);
void    rask_shared_drop_i64(int64_t shared);

// Pointer-based wrappers for aggregate types (struct data).
int64_t rask_shared_new_ptr(int64_t data_ptr, int64_t data_size, const int32_t *owned,
                            int64_t n_owned, int64_t data_align);

// Cell — single-owner interior mutability (mem.cell). No lock.
uint32_t rask_os_pid(void);
_Noreturn void rask_os_exit(int32_t code);
void    rask_os_set_env(const RaskStr *name, const RaskStr *value);
void    rask_os_remove_env(const RaskStr *name);
RaskVec *rask_os_args(void);
void    rask_os_platform(RaskStr *out);
void    rask_os_arch(RaskStr *out);
RaskVec *rask_os_env_vars(void);

// std.terminal: the two questions about stdout that need the OS.
int8_t  rask_terminal_is_tty(void);
int64_t rask_terminal_size(void);

int64_t rask_cell_new(int64_t data_ptr, int64_t data_size, const int32_t *owned,
                      int64_t n_owned, int64_t data_align);
int64_t rask_cell_get(int64_t cell);
void    rask_cell_set(int64_t cell, int64_t data_ptr);
void    rask_cell_replace(int64_t cell, int64_t data_ptr, int64_t out);
void    rask_cell_take(int64_t cell, int64_t out);
int64_t rask_cell_clone(int64_t cell);
void    rask_cell_free(int64_t cell);

// `get`/`set`/`replace` under each lock — the single-expression shorthand
// (CE6) that `Local` gets for free. See sync.c for why they exist per strategy.
int64_t rask_shared_get(int64_t shared);
void    rask_shared_set(int64_t shared, int64_t data_ptr);
void    rask_shared_replace(int64_t shared, int64_t data_ptr, int64_t out);
void    rask_shared_take(int64_t shared, int64_t out);
int64_t rask_mutex_get(int64_t mutex);
void    rask_mutex_set(int64_t mutex, int64_t data_ptr);
void    rask_mutex_replace(int64_t mutex, int64_t data_ptr, int64_t out);
void    rask_mutex_take(int64_t mutex, int64_t out);
int64_t rask_shared_try_read_acquire(int64_t shared);
int64_t rask_shared_try_write_acquire(int64_t shared);

// Pointer-based channel wrappers for aggregate element types.
// `cut_on_crossing`: an element may carry a rack, in plain sight or inside an
// `any I` box, so each value is cut loose from the sending task as the
// channel takes it (mem.racks/RK24).
int64_t rask_channel_new_ptr(int64_t elem_size, int64_t capacity, int64_t cut_on_crossing,
                             const int32_t *owned, int64_t n_owned, int64_t elem_align);
int64_t rask_channel_new_unbuffered(int64_t elem_size, int64_t cut_on_crossing,
                                    const int32_t *owned, int64_t n_owned, int64_t elem_align);
int64_t rask_channel_send_ptr(int64_t tx, int64_t data_ptr);
int64_t rask_channel_try_send_ptr(int64_t tx, int64_t data_ptr);
int64_t rask_channel_recv_ptr(int64_t rx, int64_t out_ptr);

// ── Error origin (ER15/ER16) ────────────────────────────────────
// Read origin from a Result and format as "file.rk:42" string.
void rask_result_origin(RaskStr *out, const void *result_ptr);

#endif // RASK_RUNTIME_H
