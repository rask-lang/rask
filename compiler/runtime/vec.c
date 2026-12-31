// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Vec — growable array storing elements as raw bytes.
// Growth factor: 2x. Initial allocation deferred until first push.

#include "rask_runtime.h"
#include <errno.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>

struct RaskVec {
    char   *data;
    int64_t len;
    int64_t cap;
    int64_t elem_size;
    // How many element pointers are currently lent out. A callee holding a
    // pointer into `data` is only safe while `data` stays put, so growing with
    // a borrow outstanding is refused instead of left to corrupt memory.
    int64_t borrows;
    // std.collections/CP1-CP3: the ceiling this vector may not grow past, or
    // -1 for unbounded. `cap` is the allocation, which grows on demand; this is
    // a promise about how large the vector is allowed to get. `Vec.fixed(0)` is
    // a legitimate bound of zero, so unbounded can't be spelled 0.
    int64_t bound;
    // Where the strings sit inside one element, handed over once at
    // construction. See `RaskElemStrs` in rask_runtime.h for why the container
    // carries this rather than every `free` site working it out.
    RaskElemStrs strs;
    // The rack's edge records that name this vector, chained through the
    // records themselves (rack.c). Freeing the vector drops them, so a record
    // can't outlive the storage it names — whichever elements it still holds.
    void *link_edges;
    // Loops walking this vector right now, each a `RaskVecCursor` in its
    // frame. A removal moves back every cursor past the removed entry, so a
    // loop whose body deletes nodes the vector links to neither skips an entry
    // nor reads past the end (#1805).
    RaskVecCursor *cursors;
    // Whether elements hold links inside them (`Vec<Cursor>`): 0 not asked
    // yet, 1 no, 2 yes. Asked of the element map once.
    int32_t links;
    // Held inside a map key: the map's records cover its links and nothing
    // registers the vector itself, or a delete would change the key in place
    // (#3066).
    int32_t in_key;
};

static void vec_check_no_borrows(const RaskVec *v, const char *op);
static void vec_detach_cursors(RaskVec *v);
// The element-links check on the push path: a field read once the vector has
// been asked, so a vector of plain values pays a predictable branch.
static inline int vec_links_inline(RaskVec *v) {
    if (__builtin_expect(v->links == 1, 1)) return 0;
    return v->links == 2 || rask_vec_holds_struct_links(v);
}

// Elements that are links or hold them: `Vec<Link<T>>` or `Vec<Cursor>`.
static inline int vec_holds_links(RaskVec *v) {
    return vec_links_inline(v) || rask_elem_strs_are_links(&v->strs);
}

// ─── Element buffer ─────────────────────────────────────────
//
// A vector of one-byte elements keeps a string header in front of its data
// and one spare byte after it, so `freeze` hands the allocation to `bytes`
// as it stands (std.bytes/BY7). `data` points past the header either way,
// which is all codegen and the rest of this file see.

static int64_t vec_buf_lead(int64_t elem_size) {
    return elem_size == 1 ? RASK_STRING_HEADER_SIZE : 0;
}

static int64_t vec_buf_size(int64_t elem_size, int64_t cap) {
    if (elem_size == 1) return rask_safe_add(RASK_STRING_HEADER_SIZE + 1, cap);
    return rask_safe_mul(elem_size, cap);
}

static char *vec_buf_alloc(int64_t elem_size, int64_t cap, int64_t align) {
    char *base = (char *)rask_alloc_aligned(vec_buf_size(elem_size, cap), align);
    return base + vec_buf_lead(elem_size);
}

static char *vec_buf_realloc(char *data, int64_t elem_size, int64_t old_cap,
                             int64_t new_cap, int64_t align) {
    if (!data) return vec_buf_alloc(elem_size, new_cap, align);
    int64_t lead = vec_buf_lead(elem_size);
    char *base = (char *)rask_realloc_aligned(data - lead, vec_buf_size(elem_size, old_cap),
                                              vec_buf_size(elem_size, new_cap), align);
    return base + lead;
}

static void vec_buf_free(char *data, int64_t elem_size, int64_t cap) {
    if (!data) return;
    rask_realloc(data - vec_buf_lead(elem_size), vec_buf_size(elem_size, cap), 0);
}

const int32_t rask_elem_strs_one[1] = {0};
const int32_t rask_elem_strs_pair[2] = {0, 16};
// The element *is* a container handle: one entry, offset zero, kind VEC. What
// a runtime call that builds a `Vec<Vec<T>>` has to hand its result, or the
// free walks the outer array and leaves every inner vector behind.
const int32_t rask_elem_vec_one[1] = {(int32_t)(RASK_OWNED_VEC << RASK_OWNED_KIND_SHIFT)};

// Every stdlib handle's release, indexed the way `RASK_OWNED_HANDLE` entries
// and handle box payloads index them. The releases take a handle word, some
// typed as a pointer and some as `int64_t`; compiled code already calls each
// one with a single word in the first argument register, and this table calls
// them the same way.
#define RASK_HANDLE_RELEASE_ENTRY(f) (void (*)(void *))(f),
void (*const rask_handle_releases[])(void *) = {
    RASK_HANDLE_RELEASES(RASK_HANDLE_RELEASE_ENTRY)
};
#undef RASK_HANDLE_RELEASE_ENTRY
const int64_t rask_handle_release_count =
    (int64_t)(sizeof rask_handle_releases / sizeof rask_handle_releases[0]);

void rask_handle_release(int64_t index, void *handle) {
    if (!handle || index < 0 || index >= rask_handle_release_count) return;
    rask_handle_releases[index](handle);
}

// ─── Releasing what owns more ───────────────────────────────
//
// Freeing a value frees what it owns first, and that is recursive: a `Vec`
// of trees frees each tree's `Vec` of children, a `Heap` chain frees the
// next link. Done by plain recursion, a deep enough structure runs the C
// stack past the Rask stack limit, and C code has no check of its own, so
// the drop of an 8000-link chain in a task died in the stack guard.
//
// So a nested release that would run within RELEASE_ROOM of the limit is
// queued instead, and the outermost release on the thread (the drain) runs
// the queue in a loop once its own work is done. Every queued release starts
// back at the drain's depth, so the stack a free uses is bounded whatever
// the shape of the value. Only the order of frees that deep changes, and
// nothing observes it: what a release runs frees memory and drops counts.
//
// Stack room alone is not enough. A sanitizer can bound call depth in frames
// rather than bytes (TSan keeps its own stack of about 64K entries), and a
// 200,000-deep value overflowed that with 100 KB of real stack still free.
// So a release also queues once it is RELEASE_DEPTH levels into the drain;
// below that, plain recursion keeps the queue empty for ordinary values.
//
// A free can panic (a `Vec` freed while borrowed), and the longjmp leaves
// the drain behind. `rask_release_unwound` runs at every catch and drops a
// queue whose drain is gone; what was in it leaks, which a panic in the
// middle of a free already does.

#define RELEASE_ROOM (64 * 1024)
#define RELEASE_DEPTH 512

typedef enum {
    PENDING_HEAP, PENDING_VEC, PENDING_MAP, PENDING_CLOSURE, PENDING_BOX, PENDING_HANDLE,
} PendingKind;

typedef struct PendingRelease {
    PendingKind kind;
    int32_t index;              // PENDING_HANDLE: which release
    void *p;
    const int64_t *vtable;      // PENDING_BOX
    const int32_t *entries;     // PENDING_HEAP: what the block holds
    int64_t count;
    const int32_t *root;
    int64_t root_count;
} PendingRelease;

// Frees never yield, so a drain starts and ends on one thread without the
// task switching out from under it: thread-local is task-local here.
static __thread PendingRelease *pending;
static __thread int64_t pending_len, pending_cap;
static __thread char *drain_frame;
static __thread int64_t release_depth;

// SEVER cuts racks loose as a value crosses to another task; REFUSE only
// looks for what may not cross, before anything is cut.
typedef enum { OWNED_RELEASE, OWNED_RETAIN, OWNED_SEVER, OWNED_REFUSE } RaskOwnedOp;

static void owned_walk_from(char *elem, const int32_t *entries, int64_t count,
                            const int32_t *root, int64_t root_count,
                            RaskOwnedOp op);
static void clone_heap_contents(char *copy, const int32_t *entries, int64_t count,
                                const int32_t *root, int64_t root_count);

static void queue_drop(void) {
    if (pending) rask_realloc(pending, pending_cap * (int64_t)sizeof *pending, 0);
    pending = NULL;
    pending_len = pending_cap = 0;
    drain_frame = NULL;
    release_depth = 0;
}

static void release_run(const PendingRelease *r) {
    switch (r->kind) {
        case PENDING_HEAP:
            if (r->entries && r->count > 0) {
                owned_walk_from(r->p, r->entries, r->count, r->root, r->root_count, OWNED_RELEASE);
            }
            rask_free(r->p);
            break;
        case PENDING_VEC:     rask_vec_free((RaskVec *)r->p); break;
        case PENDING_MAP:     rask_map_free((RaskMap *)r->p); break;
        case PENDING_CLOSURE: rask_closure_free(r->p); break;
        case PENDING_BOX:     rask_box_release(r->p, r->vtable, 1); break;
        case PENDING_HANDLE:  rask_handle_release(r->index, r->p); break;
    }
}

static void release_nested(PendingRelease r) {
    if (!r.p) return;
    char *here = (char *)__builtin_frame_address(0);
    if (drain_frame) {
        if (release_depth >= RELEASE_DEPTH
            || (rask_stack_limit && here < rask_stack_limit + RELEASE_ROOM)) {
            if (pending_len == pending_cap) {
                int64_t cap = pending_cap ? pending_cap * 2 : 64;
                pending = rask_realloc(pending, pending_cap * (int64_t)sizeof *pending,
                                       cap * (int64_t)sizeof *pending);
                pending_cap = cap;
            }
            pending[pending_len++] = r;
        } else {
            release_depth++;
            release_run(&r);
            release_depth--;
        }
        return;
    }
    drain_frame = here;
    release_run(&r);
    while (pending_len > 0) {
        PendingRelease next = pending[--pending_len];
        release_run(&next);
    }
    queue_drop();
}

static void clone_work_drop(void);

void rask_release_unwound(void) {
    if (drain_frame && (char *)__builtin_frame_address(0) > drain_frame) {
        queue_drop();
    }
    clone_work_drop();
    rask_clone_skip_code(0);
}

// One entry of an element map. Shared by every container's free and retain
// walks — the encoding is described next to `RaskElemStrs` in the header.
void rask_owned_release(char *elem, int32_t entry) {
    char *at = elem + (entry & RASK_OWNED_OFFSET_MASK);
    switch ((uint32_t)entry >> RASK_OWNED_KIND_SHIFT) {
        // The offset bits split in two: the byte offset, and above it which
        // release the handle declared.
        case RASK_OWNED_HANDLE: {
            int32_t bits = entry & RASK_OWNED_OFFSET_MASK;
            void **slot = (void **)(elem + (bits & RASK_OWNED_HANDLE_OFFSET_MASK));
            release_nested((PendingRelease){ .kind = PENDING_HANDLE, .p = *slot,
                                             .index = bits >> RASK_OWNED_HANDLE_INDEX_SHIFT });
            *slot = NULL;
            break;
        }
        case RASK_OWNED_STRING:
            rask_string_free((const RaskStr *)at);
            break;
        case RASK_OWNED_VEC:
            release_nested((PendingRelease){ .kind = PENDING_VEC, .p = *(RaskVec **)at });
            *(RaskVec **)at = NULL;
            break;
        case RASK_OWNED_MAP:
            release_nested((PendingRelease){ .kind = PENDING_MAP, .p = *(RaskMap **)at });
            *(RaskMap **)at = NULL;
            break;
        // The block describes itself, so there is nothing to look up: its
        // header lists what the environment owns, and the free walks that
        // list before giving the bytes back.
        case RASK_OWNED_CLOSURE:
            release_nested((PendingRelease){ .kind = PENDING_CLOSURE, .p = *(void **)at });
            break;
        // A box in a container owns its value — it was moved in, which the
        // checker enforces (using the local again after `v.push(h)` is E0800).
        // So the value's own contents go first, through the vtable's
        // owned-entry list, and then the block. The vtable half points at static
        // data and is nobody's to free.
        //
        // `TraitDrop` deliberately doesn't do this: that one is a box built for
        // a call, which borrows, and the frame still owns what's inside.
        case RASK_OWNED_TRAITBOX: {
            int64_t *fat = (int64_t *)at;
            void *data = (void *)(intptr_t)fat[0];
            const int64_t *vt = (const int64_t *)(intptr_t)fat[1];
            release_nested((PendingRelease){ .kind = PENDING_BOX, .p = data, .vtable = vt });
            fat[0] = 0;
            break;
        }
        default:
            break;
    }
}

// The handle a copy of an element holds. A `Shared` box is one counted pointer,
// so its clone is the same pointer with one more reference. A channel end is an
// allocation per end, so its clone is a new pointer, and the copy's slot must
// hold that one, or both copies give back the original. Any other handle (a
// `Random`, an `Atomic`) has one owner and isn't copied this way.
static void *handle_retain(int64_t index, void *handle) {
    if (!handle || index < 0 || index >= rask_handle_release_count) return handle;
    void (*release)(void *) = rask_handle_releases[index];
    int64_t h = (int64_t)(intptr_t)handle;
    if (release == (void (*)(void *))rask_sender_drop_i64) {
        h = rask_sender_clone_i64(h);
    } else if (release == (void (*)(void *))rask_recver_drop_i64) {
        h = rask_recver_clone_i64(h);
    } else if (release == (void (*)(void *))rask_shared_drop_i64) {
        h = rask_shared_clone_i64(h);
    } else if (release == (void (*)(void *))rask_mutex_drop) {
        h = rask_mutex_clone(h);
    } else if (release == (void (*)(void *))rask_cell_free) {
        h = rask_cell_clone(h);
    }
    return (void *)(intptr_t)h;
}

void rask_owned_retain(char *elem, int32_t entry) {
    char *at = elem + (entry & RASK_OWNED_OFFSET_MASK);
    switch ((uint32_t)entry >> RASK_OWNED_KIND_SHIFT) {
        case RASK_OWNED_HANDLE: {
            int32_t bits = entry & RASK_OWNED_OFFSET_MASK;
            void **slot = (void **)(elem + (bits & RASK_OWNED_HANDLE_OFFSET_MASK));
            *slot = handle_retain(bits >> RASK_OWNED_HANDLE_INDEX_SHIFT, *slot);
            break;
        }
        case RASK_OWNED_STRING:
            rask_string_clone((const RaskStr *)at);
            break;
        // A nested container can't be shared by two owners, so the copy gets
        // one of its own. The handle written back is what makes the derived
        // container's element point at it.
        case RASK_OWNED_VEC: {
            RaskVec *inner = *(RaskVec **)at;
            if (inner) *(RaskVec **)at = rask_vec_clone(inner);
            break;
        }
        case RASK_OWNED_MAP: {
            RaskMap *inner = *(RaskMap **)at;
            if (inner) *(RaskMap **)at = rask_map_clone(inner);
            break;
        }
        // A closure has one owner like a nested container (mem.closures/CV1),
        // so the copy gets a clone of its own.
        case RASK_OWNED_CLOSURE: {
            void *inner = *(void **)at;
            if (inner) *(void **)at = rask_closure_clone(inner);
            break;
        }
        case RASK_OWNED_TRAITBOX:
            rask_box_retain((void *)(intptr_t)*(int64_t *)at);
            break;
        // A reference to the same box, not a copy of it. A derived container
        // copies element bytes and a box's element is a pointer, so without
        // this the second release would free one block twice. Copying the value
        // instead would mean copying whatever it holds, and Rask doesn't deep
        // clone implicitly — so `boxes.skip(1).to_vec()` shares its boxes.
        // `boxes.clone()` is refused by the checker (E0965, #2318).
        default:
            break;
    }
}

// What a value leaving for another task does to each entry (mem.racks/RK24):
// SEVER cuts every rack it reaches loose; both ops refuse a closure that
// captured a link, a `Local` box or a `@local` value (conc.sync/SH7), since its
// type doesn't show what it holds. A rack is a handle whose release is
// `rask_rack_free`; a container or a closure is searched with its own element
// map, which it carries. Plain recursion: unlike a drop, this runs once per
// send, and only for a value whose type may hold a rack or a closure.
static void owned_crossing(char *elem, int32_t entry, RaskOwnedOp op) {
    char *at = elem + (entry & RASK_OWNED_OFFSET_MASK);
    switch ((uint32_t)entry >> RASK_OWNED_KIND_SHIFT) {
        case RASK_OWNED_HANDLE: {
            int32_t bits = entry & RASK_OWNED_OFFSET_MASK;
            void **slot = (void **)(elem + (bits & RASK_OWNED_HANDLE_OFFSET_MASK));
            int64_t index = bits >> RASK_OWNED_HANDLE_INDEX_SHIFT;
            if (index >= 0 && index < rask_handle_release_count
                && rask_handle_releases[index] == (void (*)(void *))rask_rack_free) {
                if (op == OWNED_SEVER) rask_rack_sever((RaskRack *)*slot);
                else rask_rack_refuse_crossing((RaskRack *)*slot);
            } else if (index >= 0 && index < rask_handle_release_count
                       && (rask_handle_releases[index] == (void (*)(void *))rask_mutex_drop
                           || rask_handle_releases[index] == (void (*)(void *))rask_shared_drop_i64)) {
                // A locking box goes over as a clone: both tasks reach one
                // payload, so nothing in it is cut, but a closure in it is
                // refused like one in plain sight (#2352).
                rask_box_refuse_crossing((int64_t)(intptr_t)*slot,
                                         rask_handle_releases[index] == (void (*)(void *))rask_mutex_drop);
            }
            break;
        }
        case RASK_OWNED_VEC: {
            RaskVec *v = *(RaskVec **)at;
            if (!v || !v->strs.offsets) break;
            for (int64_t i = 0; i < v->len; i++) {
                owned_walk_from(v->data + i * v->elem_size, v->strs.offsets, v->strs.count,
                                v->strs.offsets, v->strs.count, op);
            }
            break;
        }
        case RASK_OWNED_MAP:
            rask_map_crossing(*(RaskMap **)at, op == OWNED_SEVER);
            break;
        case RASK_OWNED_CLOSURE:
            rask_closure_refuse_carried(*(void **)at);
            rask_closure_crossing(*(void **)at, op == OWNED_SEVER);
            break;
        // The element type says only `any I`; the vtable says what the boxed
        // value owns, so a rack inside it is cut like one in plain sight
        // (#2291).
        case RASK_OWNED_TRAITBOX: {
            int64_t *fat = (int64_t *)at;
            char *data = (char *)(intptr_t)fat[0];
            const int64_t *vt = (const int64_t *)(intptr_t)fat[1];
            if (!data || !vt) break;
            const int32_t *in = (const int32_t *)(intptr_t)vt[RASK_VTABLE_OWNED_ENTRIES_WORD];
            int64_t n = vt[RASK_VTABLE_OWNED_COUNT_WORD];
            owned_walk_from(data, in, n, in, n, op);
            break;
        }
        default:
            break;
    }
}

// Walk a whole element map, honouring the tag guards.
//
// A guard says "the next N entries apply only if the tag at this offset holds
// this value", so the walk has to be able to skip — which is why this isn't a
// loop over the three single-entry functions above. Arms nest: a variant whose
// payload is another enum contributes a guard inside a guard, and the recursion
// bottoms out because each arm is strictly shorter than the list holding it.
// `root`/`root_count` are the list this walk started from, carried down so a
// `RASK_OWNED_SELF` entry can start it over. That is how a recursive type is
// described: the block inside a `Cons` holds another `List`, and the entries
// for it are the ones already in hand.
static void owned_walk_from(char *elem, const int32_t *entries, int64_t count,
                            const int32_t *root, int64_t root_count,
                            RaskOwnedOp op) {
    if (!elem || !entries) return;
    for (int64_t i = 0; i < count; i++) {
        int32_t e = entries[i];
        uint32_t kind = (uint32_t)e >> RASK_OWNED_KIND_SHIFT;
        if (kind == RASK_OWNED_TAG_IF) {
            int64_t body;
            int live = rask_owned_guard(elem, entries, count, &i, &body);
            if (live < 0) return;
            if (live) {
                owned_walk_from(elem, entries + i + 1, body, root, root_count, op);
            }
            i += body;
            continue;
        }
        if (kind == RASK_OWNED_HEAP) {
            int64_t body, size;
            if (rask_owned_heap(entries, count, &i, &body, &size) < 0) return;
            char **slot = (char **)(elem + (e & RASK_OWNED_OFFSET_MASK));
            char *block = *slot;
            // A body that is a lone `SELF` holds the value this walk started
            // from; any other body is a list of its own (rask_runtime.h).
            const int32_t *in = entries + i + 1;
            int back = body == 1 && (uint32_t)in[0] == ((uint32_t)RASK_OWNED_SELF << RASK_OWNED_KIND_SHIFT);
            const int32_t *broot = back ? root : in;
            int64_t broot_count = back ? root_count : body;
            if (block && (op == OWNED_SEVER || op == OWNED_REFUSE)) {
                owned_walk_from(block, in, body, broot, broot_count, op);
            } else if (block) {
                if (op == OWNED_RELEASE) {
                    // What the block holds goes first: after the free there
                    // is nothing left to walk.
                    release_nested((PendingRelease){
                        .kind = PENDING_HEAP, .p = block,
                        .entries = in, .count = body,
                        .root = broot, .root_count = broot_count });
                    *slot = NULL;
                } else {
                    // A block has one owner, so the copy gets a block of its
                    // own (mem.heap, Cloneable). Its contents take their
                    // references through the clone work list, so a long
                    // chain of blocks doesn't recurse in C.
                    char *copy = (char *)rask_alloc(size > 0 ? size : 1);
                    memcpy(copy, block, (size_t)size);
                    *slot = copy;
                    if (body > 0) clone_heap_contents(copy, in, body, broot, broot_count);
                }
            }
            i += body;
            continue;
        }
        if (kind == RASK_OWNED_SELF) {
            // Start the list over against the value at this offset. The guards
            // in it are what end the recursion: a variant that owns nothing
            // matches none of them.
            owned_walk_from(elem + (e & RASK_OWNED_OFFSET_MASK),
                            root, root_count, root, root_count, op);
            continue;
        }
        switch (op) {
            case OWNED_RELEASE: rask_owned_release(elem, e); break;
            case OWNED_RETAIN:  rask_owned_retain(elem, e);  break;
            case OWNED_SEVER:
            case OWNED_REFUSE:  owned_crossing(elem, e, op); break;
        }
    }
}

static void owned_walk(char *elem, const int32_t *entries, int64_t count, RaskOwnedOp op) {
    owned_walk_from(elem, entries, count, entries, count, op);
}

void rask_owned_release_all(char *elem, const int32_t *entries, int64_t count) {
    owned_walk(elem, entries, count, OWNED_RELEASE);
}

// A `Heap<T>` field: `slot` holds the pointer, `entries` describe a `T`.
//
// The description is T's, with no entry for the slot itself, and that is the
// whole point — a `RASK_OWNED_SELF` inside it means "a T lives here", so the
// list it restarts from has to *be* T's, at every depth. Handing the walk a
// list that began with the slot's own entry made the first `SELF` read T's
// first bytes as a pointer: a `List`'s tag is 1, and 0x1 is not an address.
void rask_heap_field_release(char *slot, const int32_t *entries, int64_t count) {
    if (!slot) return;
    char **p = (char **)slot;
    char *block = *p;
    if (!block) return;
    release_nested((PendingRelease){
        .kind = PENDING_HEAP, .p = block,
        .entries = entries, .count = entries ? count : 0,
        .root = entries, .root_count = entries ? count : 0 });
    *p = NULL;
}

void rask_owned_retain_all(char *elem, const int32_t *entries, int64_t count) {
    owned_walk(elem, entries, count, OWNED_RETAIN);
}

void rask_owned_sever_all(char *elem, const int32_t *entries, int64_t count) {
    owned_walk(elem, entries, count, OWNED_SEVER);
}

// The compiled form: the value by address, then its owned-entry map, which
// codegen reads off the value's type.
void rask_owned_sever(char *value, int64_t count, const int32_t *entries) {
    owned_walk(value, entries, count, OWNED_SEVER);
}

void rask_owned_refuse_crossing(char *value, const int32_t *entries, int64_t count) {
    owned_walk(value, entries, count, OWNED_REFUSE);
}

// Whether a value with this element map may hold a closure anywhere: one in
// plain sight, or something the crossing walk looks inside (a container, an
// `any I` box, a `Heap` block, a handle). Lets that walk skip a rack's nodes or
// a box's payload, and the lock it would take, when they hold only plain data
// and strings. A guard's or heap entry's extra words read as strings here,
// which errs on the side of walking.
int rask_owned_may_hold_closure(const int32_t *entries, int64_t count) {
    if (!entries) return 0;
    for (int64_t i = 0; i < count; i++) {
        switch ((uint32_t)entries[i] >> RASK_OWNED_KIND_SHIFT) {
            case RASK_OWNED_VEC: case RASK_OWNED_MAP: case RASK_OWNED_CLOSURE:
            case RASK_OWNED_TRAITBOX: case RASK_OWNED_HEAP: case RASK_OWNED_SELF:
            case RASK_OWNED_HANDLE:
                return 1;
            default:
                break;
        }
    }
    return 0;
}

// ─── Copying what a copied container holds (#2084) ─────────
//
// Cloning a container copies its element bytes, and then every element has to
// take references of its own: a nested vector, map or closure gets cloned in
// turn. Done by recursion, that went as deep as the data, in C, where the
// entry check can't see it: a value nested 20,000 deep built by a plain loop
// ran through the reserve below the Rask frame and aborted.
//
// So a clone makes only the container itself and puts it on a work list; the
// first clone on the thread drains the list. Each entry is a copy plus a
// cursor into its elements. The drain takes one element of the entry on top,
// whose retain may push more copies, so it goes depth first and the list holds
// one entry per level plus the copies one element made, never a whole level.
// A list that fits in `CLONE_LOCAL` entries lives in the draining frame.
//
// Nothing in a drain yields or runs Rask code, so the list is per thread and a
// drain starts and ends on one. That's why a map clone copies its table rather
// than inserting each entry: inserting hashes the key, and a key's own `hash`
// could clone and drop values the list hasn't reached yet. A panic can leave a drain (an over-aligned
// element with an allocator that can't align); `rask_release_unwound` drops
// the list then, and what was copied so far leaks.

#define CLONE_LOCAL 32

// A heap block's copy is one more kind of entry, private to this file: what
// the block holds, and the list a `SELF` inside it starts over.
#define CLONE_HEAP ((RaskCloneKind)(RASK_CLONE_CLOSURE + 1))

typedef struct CloneWork {
    RaskCloneKind kind;
    void *copy;
    int64_t next;   // VEC: next element; MAP: next slot
    const int32_t *entries, *root;   // HEAP only
    int64_t count, root_count;
} CloneWork;

static __thread CloneWork *clone_work;  // NULL when no drain is running
static __thread int64_t clone_len, clone_cap;
static __thread int clone_on_heap;
// Set while the compiler's own copy of a closure runs (`rask_closure_copy`):
// a closure reached inside it is copied the same way, its clone function
// skipped. Nothing in such a copy runs Rask code.
static __thread int clone_skips_code;

static void clone_work_drop(void) {
    if (!clone_work) return;
    if (clone_on_heap) {
        rask_realloc(clone_work, clone_cap * (int64_t)sizeof *clone_work, 0);
    }
    clone_work = NULL;
    clone_len = clone_cap = 0;
    clone_on_heap = 0;
}

int rask_clone_skip_code(int skip) {
    int was = clone_skips_code;
    clone_skips_code = skip;
    return was;
}

int rask_clone_runs_code(void) {
    return !clone_skips_code;
}

static void clone_push_work(CloneWork w) {
    if (clone_len == clone_cap) {
        int64_t cap = clone_cap * 2;
        CloneWork *grown;
        if (clone_on_heap) {
            grown = rask_realloc(clone_work, clone_cap * (int64_t)sizeof *grown,
                                 cap * (int64_t)sizeof *grown);
        } else {
            grown = rask_alloc(cap * (int64_t)sizeof *grown);
            memcpy(grown, clone_work, (size_t)(clone_len * (int64_t)sizeof *grown));
            clone_on_heap = 1;
        }
        clone_work = grown;
        clone_cap = cap;
    }
    clone_work[clone_len++] = w;
}

static void clone_push(RaskCloneKind kind, void *copy) {
    clone_push_work((CloneWork){ .kind = kind, .copy = copy });
}

// One step on the entry on top. Its retain can push, which may move the list,
// so the entry is found again by index rather than held by pointer.
static void clone_step(void) {
    int64_t top = clone_len - 1;
    CloneWork w = clone_work[top];
    switch (w.kind) {
        case RASK_CLONE_VEC: {
            RaskVec *v = (RaskVec *)w.copy;
            if (!v->strs.offsets || v->strs.count <= 0 || !v->data || w.next >= v->len) {
                clone_len--;
                // The copy holds the same links as the source, and the rack
                // has to hear about it or a delete leaves the copy naming a
                // freed node. Every vector a deep clone makes comes through
                // here, so each level is recorded once (#1972).
                if (rask_vec_holds_struct_links(v) || rask_elem_strs_are_links(&v->strs)) {
                    rask_link_register_vec(v);
                }
                return;
            }
            clone_work[top].next = w.next + 1;
            rask_owned_retain_all(v->data + w.next * v->elem_size,
                                  v->strs.offsets, v->strs.count);
            return;
        }
        case RASK_CLONE_MAP: {
            RaskMap *m = (RaskMap *)w.copy;
            int64_t at = rask_map_retain_from(m, w.next);
            if (at < 0) {
                clone_len--;
                // The copy holds the source's links, and the rack has to hear
                // about it or a delete leaves the copy naming a freed node
                // (#1972). Recorded once the entries are the copy's own: before
                // that a key still holds the source's vectors, whose copies
                // record themselves as they are made and are taken over here.
                if (rask_map_values_are_links(m) || rask_map_keys_hold_links(m)) {
                    rask_link_register_map(m);
                }
                return;
            }
            clone_work[top].next = at + 1;
            return;
        }
        case RASK_CLONE_CLOSURE:
            clone_len--;
            rask_closure_retain_env(w.copy);
            return;
        case CLONE_HEAP:
            clone_len--;
            owned_walk_from((char *)w.copy, w.entries, w.count, w.root, w.root_count, OWNED_RETAIN);
            return;
    }
}

static void clone_drain(CloneWork first) {
    if (clone_work) {
        clone_push_work(first);
        return;
    }
    CloneWork local[CLONE_LOCAL];
    clone_work = local;
    clone_cap = CLONE_LOCAL;
    clone_len = 0;
    clone_on_heap = 0;
    clone_push_work(first);
    while (clone_len > 0) clone_step();
    clone_work_drop();
}

void rask_clone_contents(RaskCloneKind kind, void *copy) {
    if (!copy) return;
    clone_drain((CloneWork){ .kind = kind, .copy = copy });
}

// A closure's clone function is Rask code: it clones values and those clones
// drain their own work. Inside a drain that's running, a nested drain only
// queues its work and returns, and the Rask code would go on with a copy not
// yet made its own. So the running list is set aside for the call.
void rask_clone_run_code(RaskClosureCloneFn fn, void *copy_env, const void *src_env) {
    CloneWork *work = clone_work;
    int64_t len = clone_len, cap = clone_cap;
    int on_heap = clone_on_heap;
    clone_work = NULL;
    clone_len = clone_cap = 0;
    clone_on_heap = 0;
    fn(copy_env, src_env);
    clone_work = work;
    clone_len = len;
    clone_cap = cap;
    clone_on_heap = on_heap;
}

static void clone_heap_contents(char *copy, const int32_t *entries, int64_t count,
                                const int32_t *root, int64_t root_count) {
    clone_drain((CloneWork){ .kind = CLONE_HEAP, .copy = copy, .entries = entries,
                             .count = count, .root = root, .root_count = root_count });
}

// `entries` describe the slot: a `HEAP` entry at offset 0 and its body. The
// retain walk on a slot holding `block` writes the copy's address into it.
// Without a description the only answer would be the same block, and two
// owners of one block free it twice, so that's a compiler bug, said loudly.
void *rask_heap_clone(void *block, const int32_t *entries, int64_t count, int64_t align) {
    (void)align;
    if (!block) return NULL;
    if (!entries || count <= 0) {
        rask_panic("internal: a `Heap` clone with no description of the block");
    }
    void *slot = block;
    rask_owned_retain_all((char *)&slot, entries, count);
    return slot;
}

// Take a reference to everything `count` elements starting at `from` own.
//
// A vector derived from another — clone, slice, chunk, skip — copies element
// bytes. Two vectors then point at one string buffer, and whichever is freed
// second reads memory that is already gone. Copying the map is what makes the
// copy an owner, so it has to take the reference that goes with it.
static void vec_retain_elems(const RaskVec *v, int64_t from, int64_t count) {
    if (!v || !v->strs.offsets || v->strs.count <= 0 || !v->data) return;
    for (int64_t i = from; i < from + count; i++) {
        rask_owned_retain_all(v->data + i * v->elem_size, v->strs.offsets, v->strs.count);
    }
}

RaskVec *rask_vec_new(int64_t elem_size, const int32_t *str_offs, int64_t n_str_offs,
                      int64_t elem_align) {
    RaskVec *v = (RaskVec *)rask_alloc(sizeof(RaskVec));
    *v = (RaskVec){
        .data = NULL,
        .elem_size = elem_size,
        .bound = -1,
        .strs = { .offsets = str_offs, .count = n_str_offs, .align = elem_align },
    };
    return v;
}

RaskVec *rask_vec_with_capacity(int64_t elem_size, int64_t cap,
                                const int32_t *str_offs, int64_t n_str_offs,
                                int64_t elem_align) {
    RaskVec *v = (RaskVec *)rask_alloc(sizeof(RaskVec));
    *v = (RaskVec){
        .elem_size = elem_size,
        // CP1: a capacity hint pre-allocates but sets no ceiling.
        .bound = -1,
        .strs = { .offsets = str_offs, .count = n_str_offs, .align = elem_align },
    };
    if (cap > 0) {
        v->data = vec_buf_alloc(elem_size, cap, elem_align);
        v->cap = cap;
    } else {
        v->data = NULL;
        v->cap = 0;
    }
    return v;
}

// A `Vec<u8>` holding `n` raw bytes, one byte per element — the layout
// compiled code gives a `Vec<u8>`.
RaskVec *rask_vec_from_bytes(const void *data, int64_t n) {
    RaskVec *v = rask_vec_new(1, NULL, 0, 0);
    if (n <= 0) return v;
    v->data = vec_buf_alloc(1, n, 0);
    v->cap = n;
    v->len = n;
    memcpy(v->data, data, (size_t)n);
    return v;
}

// `v.freeze()` (std.bytes/BY7): the vector's allocation becomes the bytes'
// buffer as it stands. A one-byte vector keeps a string header in front of
// its data for exactly this. Takes the vector.
void rask_vec_freeze(RaskStr *out, RaskVec *v) {
    if (v->elem_size != 1) rask_panic("freeze on a vector whose elements aren't bytes");
    vec_check_no_borrows(v, "freeze");
    uint8_t *header = v->data ? (uint8_t *)v->data - RASK_STRING_HEADER_SIZE : NULL;
    rask_bytes_adopt(out, header, v->len, v->cap);
    rask_realloc(v, (int64_t)sizeof(RaskVec), 0);
}

// `b.to_vec()` (std.bytes/BY8): the buffer itself when `b` was its only
// holder, a copy otherwise. Takes `b`, so a copy gives its count back.
RaskVec *rask_bytes_to_vec(const RaskStr *b) {
    int64_t len = rask_string_len(b);
    int64_t cap = 0;
    uint8_t *header = rask_bytes_release_sole(b, &cap);
    if (!header) {
        RaskVec *copy = rask_vec_from_bytes(rask_string_ptr(b), len);
        rask_string_free(b);
        return copy;
    }
    RaskVec *v = rask_vec_new(1, NULL, 0, 0);
    v->data = (char *)header + RASK_STRING_HEADER_SIZE;
    v->len = len;
    v->cap = cap;
    return v;
}

// elem_size comes from the caller: a static array of fat pointers (trait
// objects, slices) has 16-byte elements, not 8.
RaskVec *rask_vec_from_static(const char *data, int64_t count, int64_t elem_size,
                              const int32_t *str_offs, int64_t n_str_offs,
                              int64_t elem_align) {
    if (elem_size <= 0) rask_panic("vector element size must be positive");
    RaskVec *v = (RaskVec *)rask_alloc(sizeof(RaskVec));
    *v = (RaskVec){
        .len = count,
        .cap = count,
        .elem_size = elem_size,
        .bound = -1,
        .strs = { .offsets = str_offs, .count = n_str_offs, .align = elem_align },
    };
    int64_t total = rask_safe_mul(elem_size, count);
    v->data = vec_buf_alloc(elem_size, count, elem_align);
    memcpy(v->data, data, total);
    // No retain on the elements. The array these bytes came from owns a
    // reference already — lowering emits an `rc_inc` before storing a string
    // header into a literal's slot and an `rc_dec` on the name afterwards, so
    // the slot is the owner by the time this runs — and the array is a
    // temporary the frame never releases. Taking the bytes over takes that
    // reference with them.
    //
    // Taking a second one on top leaked the buffer once per runtime-built
    // element: `let v: Vec<string> = ["built {n}", "a literal"]` never gave
    // the first one back. A literal element carries a sentinel refcount that
    // every release walks away from, which is why an all-literal vector was
    // fine and this went unseen — as did the version of
    // `t_boxed_value_contents.rk` whose strings were all literals.
    return v;
}

// A Vec over a copy of a fixed array's elements, for the methods an array
// borrows from `Vec`. The array keeps ownership: the copy carries the element
// map, so `clone` retains what it should, but `rask_vec_free_view` gives back
// only the copy. Built with `rask_vec_from_static`, which takes the elements
// over, two calls on one `[string; 3]` released every string twice (#1405).
RaskVec *rask_vec_view(const char *data, int64_t count, int64_t elem_size,
                       const int32_t *str_offs, int64_t n_str_offs,
                       int64_t elem_align) {
    if (elem_size <= 0) rask_panic("vector element size must be positive");
    RaskVec *v = (RaskVec *)rask_alloc(sizeof(RaskVec));
    *v = (RaskVec){
        .len = count,
        .cap = count,
        .elem_size = elem_size,
        .bound = -1,
        .strs = { .offsets = str_offs, .count = n_str_offs, .align = elem_align },
    };
    int64_t total = rask_safe_mul(elem_size, count);
    v->data = vec_buf_alloc(elem_size, count, elem_align);
    memcpy(v->data, data, total);
    return v;
}

void rask_vec_free_view(RaskVec *v) {
    if (!v) return;
    vec_check_no_borrows(v, "free");
    vec_detach_cursors(v);
    if (v->link_edges) rask_link_holder_died(&v->link_edges);
    vec_buf_free(v->data, v->elem_size, v->cap);
    rask_realloc(v, (int64_t)sizeof(RaskVec), 0);
}

// Copy a view's elements back into the array it was made from, after a
// `mutate self` method reordered or replaced them. The two share a layout, and
// the methods an array may call never change the length.
void rask_vec_copy_back(const RaskVec *v, char *dst) {
    if (!v || !dst || v->len <= 0) return;
    memcpy(dst, v->data, (size_t)(v->len * v->elem_size));
}

// Releases every string the elements hold, then the vector itself.
//
// The map came from the constructor: `Vec<string>` is the one-entry case at
// offset zero, a `Vec<Holder>` lists each string field, and elements that own
// nothing have no map at all.
// A loop is still walking this vector — the body deleted the node that owned
// it. The loop's next step stops, and its exit leaves the vector alone.
static void vec_detach_cursors(RaskVec *v) {
    for (RaskVecCursor *c = v->cursors; c; c = c->next) c->detached = 1;
    v->cursors = NULL;
}

void rask_vec_free(RaskVec *v) {
    if (!v) return;
    vec_check_no_borrows(v, "free");
    vec_detach_cursors(v);
    if (v->link_edges) rask_link_holder_died(&v->link_edges);
    if (v->strs.offsets && v->strs.count > 0 && v->data) {
        for (int64_t i = 0; i < v->len; i++) {
            rask_owned_release_all(v->data + i * v->elem_size, v->strs.offsets, v->strs.count);
        }
    }
    vec_buf_free(v->data, v->elem_size, v->cap);
    rask_realloc(v, (int64_t)sizeof(RaskVec), 0);
}

void **rask_vec_link_edges(RaskVec *v) {
    return &v->link_edges;
}

int64_t rask_vec_len(const RaskVec *v) {
    return v ? v->len : 0;
}

// mem.unsafe/PT7: does `[p, p + access)` lie inside `v`'s elements? A debug
// build asks before an access through a pointer that came from `v.as_ptr()`.
int64_t rask_ptr_in_vec(int64_t p, const RaskVec *v, int64_t access) {
    if (!v) return 0;
    int64_t off = p - (int64_t)(intptr_t)v->data;
    return off >= 0 && off + access <= v->len * v->elem_size;
}

int64_t rask_vec_capacity(const RaskVec *v) {
    return v ? v->cap : 0;
}

// CP3: bounded and pre-allocated at creation. A bound of 0 is legal — the
// vector is permanently full — so unbounded is -1, never 0.
RaskVec *rask_vec_fixed(int64_t elem_size, int64_t n,
                        const int32_t *str_offs, int64_t n_str_offs,
                        int64_t elem_align) {
    if (n < 0) rask_panic("Vec.fixed needs a non-negative bound");
    RaskVec *v = rask_vec_with_capacity(elem_size, n, str_offs, n_str_offs, elem_align);
    v->bound = n;
    return v;
}

// CP1/CP2: the ceiling, or -1 when there isn't one. The Rask-facing
// `capacity()` and `remaining()` answer `none` on -1.
int64_t rask_vec_bound(const RaskVec *v) {
    return v ? v->bound : -1;
}

// Room left before the bound, or -1 when unbounded.
int64_t rask_vec_remaining(const RaskVec *v) {
    if (!v || v->bound < 0) return -1;
    return v->bound - v->len;
}

int64_t rask_vec_is_bounded(const RaskVec *v) {
    return (v && v->bound >= 0) ? 1 : 0;
}

int64_t rask_vec_is_full(const RaskVec *v) {
    return (v && v->bound >= 0 && v->len >= v->bound) ? 1 : 0;
}

// C2: growth past the bound panics. `try_push` is the variant that hands the
// value back instead.
static int vec_at_bound(const RaskVec *v) {
    return v->bound >= 0 && v->len >= v->bound;
}

static int vec_grow(RaskVec *v, int64_t needed) {
    if (needed <= v->cap) return 0;
    // Reallocating moves `data`, which would leave every lent-out element
    // pointer dangling. mem.ownership: a stale reference is caught at the
    // access, never silent.
    if (v->borrows > 0) {
        rask_panic("Vec grew while one of its elements was being modified — "
                   "the element reference would dangle");
    }
    int64_t new_cap = v->cap ? v->cap : 4;
    while (new_cap < needed) {
        if (new_cap > INT64_MAX / 2) rask_panic("Vec capacity overflow");
        new_cap *= 2;
    }
    v->data = vec_buf_realloc(v->data, v->elem_size, v->cap, new_cap, v->strs.align);
    v->cap = new_cap;
    return 0;
}

// Every mutator that moves elements or frees the buffer goes through this.
// Writing *into* an element (rask_vec_replace) is fine — nothing moves.
static void vec_check_no_borrows(const RaskVec *v, const char *op) {
    if (v && v->borrows > 0) {
        rask_panic_fmt("Vec.%s while one of its elements was being modified — "
                       "the element reference would dangle", op);
    }
}

static void vec_drop_borrow(int64_t handle) {
    RaskVec *v = (RaskVec *)(intptr_t)handle;
    if (v && v->borrows > 0) v->borrows--;
    if (v) rask_link_vec_loan_close(v);
}

// A fixed-size array's index check failed. The message is the one a vector
// index gives, so the same mistake reads the same on either collection.
void rask_panic_index(int64_t index, int64_t len) {
    rask_panic_fmt("index out of bounds: index is %lld but length is %lld",
                   (long long)index, (long long)len);
}

// `xs[start..end]` cut past the end, or backwards (type.arrays/AR1).
void rask_panic_range(int64_t start, int64_t end, int64_t len) {
    rask_panic_fmt("range out of bounds: %lld..%lld of length %lld",
                   (long long)start, (long long)end, (long long)len);
}

// Two `[T]` arguments of one call, at least one `mutate`, share elements (type.arrays/AR6),
// or two cuts one `with` binds do (`in_with`, AR7). Lowering calls this only
// where the bounds didn't settle it (AR8).
void rask_views_disjoint(const void *a, int64_t a_len, const void *b, int64_t b_len, int64_t size, int64_t in_with) {
    if (a_len <= 0 || b_len <= 0) return;
    intptr_t as = (intptr_t)a, ae = as + (intptr_t)(a_len * size);
    intptr_t bs = (intptr_t)b, be = bs + (intptr_t)(b_len * size);
    if (as < be && bs < ae) {
        intptr_t lo = as > bs ? as : bs, hi = ae < be ? ae : be;
        long long shared = (long long)((hi - lo) / size);
        rask_panic_fmt(in_with
                           ? "two `with` bindings reach overlapping parts of one array: they share %lld element%s"
                           : "an array passed as `mutate` overlaps another array in the same call: they share %lld element%s",
                       shared, shared == 1 ? "" : "s");
    }
}

// Lend out a pointer straight into the buffer, so a callee writing through a
// `mutate` parameter writes the real element instead of a copy. Paired with
// rask_vec_release_elem; in between, anything that would move the buffer panics.
void *rask_vec_borrow_elem(RaskVec *v, int64_t index) {
    if (!v || index < 0 || index >= v->len) {
        rask_panic_fmt("index out of bounds: index is %lld but length is %lld",
                       (long long)index, (long long)(v ? v->len : 0));
    }
    v->borrows++;
    // A callee that panics never reaches the release the caller emitted after
    // the call. The held-access list gives it back on the way out (ctrl.panic/U3),
    // so the caller's unwinding can free the vector it was lent from.
    rask_access_push(vec_drop_borrow, (int64_t)(intptr_t)v);
    char *elem = v->data + index * v->elem_size;
    // A callee can write links into the element; the rack has to see them
    // counted against `v` once it's back (rack.c, "Loans of a container entry").
    if (vec_holds_links(v)) rask_link_vec_loan_open(v, elem);
    return elem;
}

// The same loan for an element the caller already holds the address of: a
// `with v[i] as e` or `for mutate e in v` binding handed to a `mutate` call.
void rask_vec_lend_elem(RaskVec *v, void *elem) {
    if (!v) return;
    v->borrows++;
    rask_access_push(vec_drop_borrow, (int64_t)(intptr_t)v);
    if (vec_holds_links(v)) rask_link_vec_loan_open(v, elem);
}

void rask_vec_release_elem(RaskVec *v) {
    vec_drop_borrow((int64_t)(intptr_t)v);
    rask_access_pop((int64_t)(intptr_t)v);
}

int64_t rask_vec_push(RaskVec *v, const void *elem) {
    if (!v) return -1;
    if (vec_at_bound(v)) {
        rask_panic_fmt("push failed - collection at capacity (bound %lld)",
                       (long long)v->bound);
    }
    if (vec_grow(v, v->len + 1) != 0) return -1;
    memcpy(v->data + v->len * v->elem_size, elem, (size_t)v->elem_size);
    v->len++;
    if (vec_links_inline(v)) rask_link_register_element_fields(v, elem);
    return 0;
}

// std.collections/C2: 0 on success, 1 when the vector is at its bound. The
// allocator panics on OOM rather than reporting it, so `GrowError.NoMemory`
// has no path to come from here yet.
int64_t rask_vec_try_push(RaskVec *v, const void *elem) {
    if (!v) return 1;
    if (vec_at_bound(v)) return 1;
    return rask_vec_push(v, elem) == 0 ? 0 : 1;
}

void *rask_vec_get(const RaskVec *v, int64_t index) {
    if (!v || index < 0 || index >= v->len) {
        rask_panic_fmt("index out of bounds: index is %lld but length is %lld",
                       (long long)index, (long long)(v ? v->len : 0));
    }
    return v->data + index * v->elem_size;
}

// Unchecked variant — bounds already proven by the compiler.
// Codegen indexes a vector inline at these offsets (rask_abi.h).
_Static_assert(offsetof(RaskVec, data) == RASK_VEC_DATA_OFFSET, "RaskVec.data moved");
_Static_assert(offsetof(RaskVec, elem_size) == RASK_VEC_ELEM_SIZE_OFFSET, "RaskVec.elem_size moved");

void *rask_vec_get_unchecked(const RaskVec *v, int64_t index) {
    return v->data + index * v->elem_size;
}

// Safe get (V3): NULL on OOB (Option None), else pointer to element. No panic.
// Indexing (`v[i]`) uses rask_vec_get instead, which panics on OOB.
void *rask_vec_get_opt(const RaskVec *v, int64_t index) {
    if (!v || index < 0 || index >= v->len) {
        return NULL;
    }
    return v->data + index * v->elem_size;
}

static char *vec_slot(RaskVec *v, int64_t index) {
    if (!v || index < 0 || index >= v->len) {
        rask_panic_fmt("index out of bounds: index is %lld but length is %lld",
                       (long long)index, (long long)(v ? v->len : 0));
    }
    return v->data + index * v->elem_size;
}

// `v.replace(i, x)`, and `v[i] = x`, which is the same call with the result
// dropped: the slot takes `elem` and its old element goes to `out`, owned by
// the caller now, so nothing is released here.
int64_t rask_vec_replace(RaskVec *v, int64_t index, const void *elem, void *out) {
    char *slot = vec_slot(v, index);
    if (out) memcpy(out, slot, (size_t)v->elem_size);
    memcpy(slot, elem, (size_t)v->elem_size);
    if (vec_links_inline(v)) rask_link_register_element_fields(v, elem);
    return 0;
}

// Entry `index` is leaving `v`: take it out, then tell the rack, so a check
// of what the vector still holds doesn't find the entry on its way out. The
// bytes go past the new end, where `pop` leaves them too.
static void vec_take_out(RaskVec *v, int64_t index) {
    int64_t remaining = v->len - index - 1;
    if (!v->link_edges || remaining == 0) {
        if (remaining > 0) {
            memmove(v->data + index * v->elem_size,
                    v->data + (index + 1) * v->elem_size,
                    (size_t)(remaining * v->elem_size));
        }
        v->len--;
        if (v->link_edges) rask_link_element_gone(v, v->data + v->len * v->elem_size);
        return;
    }
    char small[64];
    char *gone = v->elem_size <= (int64_t)sizeof(small) ? small : (char *)rask_alloc(v->elem_size);
    memcpy(gone, v->data + index * v->elem_size, (size_t)v->elem_size);
    memmove(v->data + index * v->elem_size,
            v->data + (index + 1) * v->elem_size,
            (size_t)(remaining * v->elem_size));
    v->len--;
    memcpy(v->data + v->len * v->elem_size, gone, (size_t)v->elem_size);
    if (gone != small) rask_free(gone);
    rask_link_element_gone(v, v->data + v->len * v->elem_size);
}

// Pop returns NULL when empty (Option encoding via DerefOption codegen
// adapter — same convention as rask_map_get). On success, returns a
// pointer into the buffer for the just-vacated slot; the codegen reads
// out the bytes into the destination Option payload before any
// subsequent vec mutation could clobber it.
void *rask_vec_pop(RaskVec *v) {
    vec_check_no_borrows(v, "pop");
    if (!v || v->len == 0) {
        return NULL;
    }
    v->len--;
    char *slot = v->data + v->len * v->elem_size;
    if (v->link_edges) rask_link_element_gone(v, slot);
    return slot;
}

int64_t rask_vec_remove(RaskVec *v, int64_t index) {
    vec_check_no_borrows(v, "remove");
    if (!v || index < 0 || index >= v->len) {
        rask_panic_fmt("index out of bounds: index is %lld but length is %lld",
                       (long long)index, (long long)(v ? v->len : 0));
    }
    vec_take_out(v, index);
    return 0;
}

// The elements go, so what they own goes with them. Dropping only the length
// leaked every string a cleared `Vec<string>` held, and `take_all` (a
// retaining copy, then this) left each element one reference too many.
void rask_vec_clear(RaskVec *v) {
    vec_check_no_borrows(v, "clear");
    if (!v) return;
    if (v->link_edges) {
        // Emptied first, for the same reason as `vec_take_out`.
        int64_t n = v->len;
        v->len = 0;
        for (int64_t i = 0; i < n; i++) rask_link_element_gone(v, v->data + i * v->elem_size);
        v->len = n;
    }
    if (v->strs.offsets && v->strs.count > 0 && v->data) {
        for (int64_t i = 0; i < v->len; i++) {
            rask_owned_release_all(v->data + i * v->elem_size, v->strs.offsets, v->strs.count);
        }
    }
    v->len = 0;
}

int64_t rask_vec_reserve(RaskVec *v, int64_t additional) {
    if (!v) return -1;
    if (additional < 0) rask_panic("Vec.reserve needs a non-negative count");
    int64_t needed = rask_safe_add(v->len, additional);
    if (v->bound >= 0 && needed > v->bound) {
        rask_panic_fmt("Vec.reserve(%lld) exceeds the capacity bound of %lld",
                       (long long)additional, (long long)v->bound);
    }
    return vec_grow(v, needed);
}

// How many elements the buffer has room for. Same unit as `len()` — bytes would
// make the pair read wrong.
int64_t rask_vec_allocated(const RaskVec *v) {
    return v ? v->cap : 0;
}

// Give back everything past `min_cap` elements, keeping at least `len`. A
// bounded vector is pre-allocated at its bound (CP3) and stays that way:
// shrinking one would make a later push reallocate past its own promise.
static void vec_shrink(RaskVec *v, int64_t min_cap) {
    if (!v || v->bound >= 0) return;
    vec_check_no_borrows(v, "shrink");
    int64_t want = v->len > min_cap ? v->len : min_cap;
    if (want >= v->cap) return;
    if (want == 0) {
        vec_buf_free(v->data, v->elem_size, v->cap);
        v->data = NULL;
        v->cap = 0;
        return;
    }
    v->data = vec_buf_realloc(v->data, v->elem_size, v->cap, want, v->strs.align);
    v->cap = want;
}

void rask_vec_shrink_to(RaskVec *v, int64_t min_capacity) {
    vec_shrink(v, min_capacity < 0 ? 0 : min_capacity);
}

int64_t rask_vec_is_empty(const RaskVec *v) {
    return (!v || v->len == 0) ? 1 : 0;
}

int64_t rask_vec_insert_at(RaskVec *v, int64_t index, const void *elem) {
    vec_check_no_borrows(v, "insert");
    if (!v || index < 0 || index > v->len) {
        rask_panic_fmt("insert index out of bounds: index is %lld but length is %lld",
                       (long long)index, (long long)(v ? v->len : 0));
    }
    if (vec_grow(v, v->len + 1) != 0) return -1;
    // Shift elements right to make room
    int64_t to_move = v->len - index;
    if (to_move > 0) {
        memmove(v->data + (index + 1) * v->elem_size,
                v->data + index * v->elem_size,
                (size_t)(to_move * v->elem_size));
    }
    memcpy(v->data + index * v->elem_size, elem, (size_t)v->elem_size);
    v->len++;
    if (vec_links_inline(v)) rask_link_register_element_fields(v, elem);
    return 0;
}

int64_t rask_vec_remove_at(RaskVec *v, int64_t index, void *out) {
    vec_check_no_borrows(v, "remove_at");
    if (!v || index < 0 || index >= v->len) {
        rask_panic_fmt("index out of bounds: index is %lld but length is %lld",
                       (long long)index, (long long)(v ? v->len : 0));
    }
    for (RaskVecCursor *c = v->cursors; c; c = c->next) {
        if (index < c->next_index) c->next_index--;
        if (index < c->end) c->end--;
    }
    if (out) {
        memcpy(out, v->data + index * v->elem_size, (size_t)v->elem_size);
    }
    vec_take_out(v, index);
    return 0;
}

int64_t rask_vec_drop_where(RaskVec *v, int (*drop)(char *elem, void *ctx), void *ctx) {
    if (!v) return 0;
    int64_t dropped = 0;
    for (int64_t i = v->len - 1; i >= 0; i--) {
        if (!drop(v->data + i * v->elem_size, ctx)) continue;
        rask_vec_remove_at(v, i, NULL);
        // The removed element's bytes sit just past the end now.
        rask_owned_release_all(v->data + v->len * v->elem_size, v->strs.offsets, v->strs.count);
        dropped++;
    }
    return dropped;
}

// ─── Links inside elements ──────────────────────────────────
//
// An element of struct type can hold links (`Vec<Cursor>`), and the rack has to
// find them: delete nulls the ones naming the dying node. The element map says
// where they are, as `RASK_OWNED_LINK` and `RASK_OWNED_REQUIRED_LINK` entries next to the strings and
// containers, and the same tag guards decide whether an enum payload's link is
// live.

static int is_link_kind(uint32_t kind) {
    return kind == RASK_OWNED_LINK || kind == RASK_OWNED_REQUIRED_LINK;
}

// Every link slot, or with `required` only the plain `Link<T>` ones.
static void links_walk_from(char *elem, const int32_t *entries, int64_t count, int required,
                            RaskLinkSlotFn fn, void *ctx) {
    if (!elem || !entries) return;
    for (int64_t i = 0; i < count; i++) {
        int32_t e = entries[i];
        uint32_t kind = (uint32_t)e >> RASK_OWNED_KIND_SHIFT;
        if (kind == RASK_OWNED_TAG_IF) {
            int64_t body;
            int live = rask_owned_guard(elem, entries, count, &i, &body);
            if (live < 0) return;
            if (live) {
                links_walk_from(elem, entries + i + 1, body, required, fn, ctx);
            }
            i += body;
            continue;
        }
        // What a heap block or a recursive value holds is out of reach of a
        // link slot here: a node never sits behind one.
        if (kind == RASK_OWNED_HEAP) {
            int64_t body, size;
            if (rask_owned_heap(entries, count, &i, &body, &size) < 0) return;
            i += body;
            continue;
        }
        if (required ? kind == RASK_OWNED_REQUIRED_LINK : is_link_kind(kind)) {
            fn((void **)(elem + (e & RASK_OWNED_OFFSET_MASK)), ctx);
        }
    }
}

// Only the entries under a guard, and only the slots in `[lo, hi)`. The links
// outside any guard a node or a struct records some other way.
static void guarded_walk_from(char *base, const int32_t *entries, int64_t count, int guarded,
                              int64_t lo, int64_t hi, RaskLinkSlotFn fn, void *ctx) {
    if (!base || !entries) return;
    for (int64_t i = 0; i < count; i++) {
        int32_t e = entries[i];
        uint32_t kind = (uint32_t)e >> RASK_OWNED_KIND_SHIFT;
        if (kind == RASK_OWNED_TAG_IF) {
            int64_t body;
            int live = rask_owned_guard(base, entries, count, &i, &body);
            if (live < 0) return;
            if (live) {
                guarded_walk_from(base, entries + i + 1, body, 1, lo, hi, fn, ctx);
            }
            i += body;
            continue;
        }
        if (kind == RASK_OWNED_HEAP) {
            int64_t body, size;
            if (rask_owned_heap(entries, count, &i, &body, &size) < 0) return;
            i += body;
            continue;
        }
        if (is_link_kind(kind) && guarded) {
            int64_t off = e & RASK_OWNED_OFFSET_MASK;
            if (off >= lo && off < hi) fn((void **)(base + off), ctx);
        }
    }
}

void rask_guarded_links(char *base, const int32_t *entries, int64_t count,
                        int64_t lo, int64_t hi, RaskLinkSlotFn fn, void *ctx) {
    guarded_walk_from(base, entries, count, 0, lo, hi, fn, ctx);
}

void rask_elem_links(char *elem, const RaskElemStrs *strs, RaskLinkSlotFn fn, void *ctx) {
    if (strs) links_walk_from(elem, strs->offsets, strs->count, 0, fn, ctx);
}

void rask_elem_required_links(char *elem, const RaskElemStrs *strs, RaskLinkSlotFn fn, void *ctx) {
    if (strs) links_walk_from(elem, strs->offsets, strs->count, 1, fn, ctx);
}

void rask_owned_links(char *base, const int32_t *entries, int64_t count,
                      RaskLinkSlotFn fn, void *ctx) {
    links_walk_from(base, entries, count, 0, fn, ctx);
}

static void containers_walk_from(char *elem, const int32_t *entries, int64_t count,
                                 RaskContainerSlotFn fn, void *ctx) {
    if (!elem || !entries) return;
    for (int64_t i = 0; i < count; i++) {
        int32_t e = entries[i];
        uint32_t kind = (uint32_t)e >> RASK_OWNED_KIND_SHIFT;
        if (kind == RASK_OWNED_TAG_IF) {
            int64_t body;
            int live = rask_owned_guard(elem, entries, count, &i, &body);
            if (live < 0) return;
            if (live) {
                containers_walk_from(elem, entries + i + 1, body, fn, ctx);
            }
            i += body;
            continue;
        }
        // Behind a heap block is out of reach, as for links.
        if (kind == RASK_OWNED_HEAP) {
            int64_t body, size;
            if (rask_owned_heap(entries, count, &i, &body, &size) < 0) return;
            i += body;
            continue;
        }
        if (kind == RASK_OWNED_VEC || kind == RASK_OWNED_MAP) {
            fn((void **)(elem + (e & RASK_OWNED_OFFSET_MASK)), kind, ctx);
        }
    }
}

void rask_elem_containers(char *elem, const RaskElemStrs *strs, RaskContainerSlotFn fn, void *ctx) {
    if (strs) containers_walk_from(elem, strs->offsets, strs->count, fn, ctx);
}

static int32_t elem_strs_links(const RaskElemStrs *s) {
    for (int64_t i = 0; s->offsets && i < s->count; i++) {
        if (is_link_kind((uint32_t)s->offsets[i] >> RASK_OWNED_KIND_SHIFT)) return 2;
    }
    return 1;
}

int64_t rask_elem_strs_are_links(const RaskElemStrs *s) {
    return s && s->offsets && s->count == 1
        && ((uint32_t)s->offsets[0] >> RASK_OWNED_KIND_SHIFT) == RASK_OWNED_ELEM_LINK;
}

int64_t rask_vec_holds_struct_links(RaskVec *v) {
    if (!v) return 0;
    if (!v->links) v->links = elem_strs_links(&v->strs);
    return v->links == 2;
}

const RaskElemStrs *rask_vec_elem_strs(const RaskVec *v) {
    return &v->strs;
}

// ─── Loops that tolerate removal ────────────────────────────
//
// A loop over a vector of links can delete the nodes it walks, and each delete
// takes the node's entry out of the vector. An index loop with the length read
// up front then skips the entry after each removal and reads past the end. The
// loop registers its cursor instead and asks for each index; a removal moves
// the cursor back. Every entry still present when the loop gets to it is
// visited once.

// `[start, end)` is what the loop walks — a `skip`/`take` narrows it — and is
// clamped to the vector as it stands.
void rask_vec_iter_begin(RaskVec *v, RaskVecCursor *c, int64_t start, int64_t end) {
    if (start < 0) start = 0;
    if (end > v->len) end = v->len;
    c->next_index = start;
    c->end = end;
    c->detached = 0;
    c->next = v->cursors;
    v->cursors = c;
}

// The index to visit next, or -1 when the loop is done.
int64_t rask_vec_iter_next(RaskVec *v, RaskVecCursor *c) {
    if (c->detached || c->next_index >= c->end || c->next_index >= v->len) return -1;
    return c->next_index++;
}

// `forget` is set for a temporary the loop registered: nothing can reach it
// once the loop is done, so its edge records go too. A detached cursor means
// the vector was freed during the loop, and its records went with it.
void rask_vec_iter_end(RaskVec *v, RaskVecCursor *c, int64_t forget) {
    if (c->detached) return;
    if (forget) rask_link_forget_vec(v);
    for (RaskVecCursor **p = &v->cursors; *p; p = &(*p)->next) {
        if (*p == c) {
            *p = c->next;
            return;
        }
    }
}

void rask_vec_set_in_key(RaskVec *v, int32_t on) {
    if (v) v->in_key = on;
}

int32_t rask_vec_in_key(const RaskVec *v) {
    return v ? v->in_key : 0;
}

// clone: a copy of the Vec. Nested containers and closures are copied too;
// strings and boxes are shared by reference.
RaskVec *rask_vec_clone(const RaskVec *src) {
    if (!src) return rask_vec_new(8, NULL, 0, 0);
    RaskVec *dst = rask_vec_with_capacity(src->elem_size, src->len,
                                          src->strs.offsets, src->strs.count, src->strs.align);
    if (src->len > 0) {
        memcpy(dst->data, src->data, (size_t)(src->len * src->elem_size));
    }
    dst->len = src->len;
    // The elements' references, and the rack's record of the copy, come from
    // the clone work list, which doesn't recurse into nested containers.
    rask_clone_contents(RASK_CLONE_VEC, dst);
    return dst;
}

// `v.take_all()` hands the elements over and leaves `v` empty (I3). A move,
// not a copy: the bytes go to a fresh vector that owns them from here, and `v`
// keeps its buffer with nothing in it. Copying with a retain and then clearing
// cost a reference per element and, for nested containers, a deep clone.
RaskVec *rask_vec_take_all(RaskVec *v) {
    vec_check_no_borrows(v, "take_all");
    if (!v) return rask_vec_new(8, NULL, 0, 0);
    RaskVec *out = rask_vec_with_capacity(v->elem_size, v->len,
                                          v->strs.offsets, v->strs.count, v->strs.align);
    if (v->len > 0) {
        memcpy(out->data, v->data, (size_t)(v->len * v->elem_size));
    }
    out->len = v->len;
    v->len = 0;
    return out;
}

// `let old = self.f` ahead of `self.f = …`: the field's bytes, for a binding
// that owns them from here. The field is zeroed, so it owns nothing either way
// the old value goes next: written over in place, or released whole when a
// local is rebuilt from its own fields (`c = Cursor(label: c.label, …)`).
int64_t rask_field_take(void *field, int64_t size, void *out) {
    if (out && field) {
        memcpy(out, field, (size_t)size);
        memset(field, 0, (size_t)size);
    }
    return 0;
}

// `for x in v.take_all()`: the loop binding takes element `index` over. The
// slot is zeroed so the free at the end releases only what the loop never
// reached (a `break`, or a filtered-out element) — every release treats an
// all-zero element as owning nothing.
int64_t rask_vec_move_out(RaskVec *v, int64_t index, void *out) {
    char *slot = vec_slot(v, index);
    if (out) memcpy(out, slot, (size_t)v->elem_size);
    memset(slot, 0, (size_t)v->elem_size);
    return 0;
}

// rask_string_append is the builder primitive: when the accumulator is the sole
// owner of its buffer it appends in place and hands the SAME buffer back, so the
// result aliases the accumulator. Freeing the accumulator after appending
// therefore frees the buffer the result now owns — the join wrote into freed
// memory and produced garbage or tripped the allocator (#414/#461). The other
// paths (SSO promote, shared detach) either allocate fresh or drop the old
// reference themselves, so there is nothing for the caller to free either way.

// join(vec_of_strings, separator) — concatenate strings with separator.
// join(vec_of_strings, separator) — a Vec stores its elements inline.
void rask_vec_join(RaskStr *out, const RaskVec *src, const RaskStr *sep) {
    rask_string_new(out);
    if (!src || src->len == 0) return;
    for (int64_t i = 0; i < src->len; i++) {
        if (i > 0 && sep) {
            RaskStr tmp;
            rask_string_append(&tmp, out, sep);
            *out = tmp;
        }
        const RaskStr *elem = (const RaskStr *)(src->data + i * src->elem_size);
        RaskStr tmp;
        rask_string_append(&tmp, out, elem);
        *out = tmp;
    }
}

// One element as text, read at its own width as what `kind`
// (RASK_ELEM_KIND_*) says it is. `quoted` is the `debug` form: a string or a
// char comes out quoted and escaped, the way it does inside a derived struct
// rendering. Without it, the form `join` and `to_string` write.
static void vec_scalar_text(RaskStr *out, int64_t kind, const uint8_t *p, int64_t size,
                            int quoted) {
    switch (kind) {
        case RASK_ELEM_KIND_UNSIGNED: {
            uint64_t val;
            switch (size) {
                case 1:  val = *(const uint8_t *)p; break;
                case 2:  val = *(const uint16_t *)p; break;
                case 4:  val = *(const uint32_t *)p; break;
                default: val = *(const uint64_t *)p; break;
            }
            rask_u64_to_string(out, val);
            return;
        }
        case RASK_ELEM_KIND_FLOAT:
            if (size == 4) {
                rask_f64_to_string(out, (double)*(const float *)p);
            } else {
                rask_f64_to_string(out, *(const double *)p);
            }
            return;
        case RASK_ELEM_KIND_BOOL:
            rask_bool_to_string(out, *(const uint8_t *)p != 0);
            return;
        case RASK_ELEM_KIND_STRING:
            if (quoted) {
                rask_string_debug(out, (const RaskStr *)p);
            } else {
                *out = *(const RaskStr *)p;
                rask_string_clone(out);
            }
            return;
        case RASK_ELEM_KIND_CHAR:
            if (quoted) {
                rask_char_debug(out, *(const int32_t *)p);
            } else {
                rask_char_to_string(out, *(const int32_t *)p);
            }
            return;
        default: {
            int64_t val;
            switch (size) {
                case 1:  val = *(const int8_t *)p; break;
                case 2:  val = *(const int16_t *)p; break;
                case 4:  val = *(const int32_t *)p; break;
                default: val = *(const int64_t *)p; break;
            }
            rask_i64_to_string(out, val);
            return;
        }
    }
}

// join(vec, separator) for anything but strings: each element as it prints,
// `kind` (RASK_ELEM_KIND_*) saying what the bytes are. The width can't: a
// one-byte element is a u8, an i8 or a bool, and reading every element as a
// signed integer printed a `u8` 200 as -56 and a float as its bits.
void rask_vec_join_scalar(RaskStr *out, const RaskVec *src, const RaskStr *sep,
                          int64_t kind) {
    rask_string_new(out);
    if (!src || src->len == 0) return;
    for (int64_t i = 0; i < src->len; i++) {
        if (i > 0 && sep) {
            RaskStr tmp;
            rask_string_append(&tmp, out, sep);
            *out = tmp;
        }
        RaskStr s;
        vec_scalar_text(&s, kind, src->data + i * src->elem_size, src->elem_size, 0);
        RaskStr tmp;
        rask_string_append(&tmp, out, &s);
        rask_string_free(&s);
        *out = tmp;
    }
}

// debug(vec) — `[1, 2, 3]`, the developer-facing rendering (std.fmt/G2).
//
// `kind` says how to read one element, for the reason `join_scalar` takes it.
// Elements the caller can't classify never reach here — lowering renders those
// as `[…]` rather than guessing, so there is no kind meaning "unknown".
void rask_vec_debug(RaskStr *out, const RaskVec *src, int64_t kind) {
    RaskStr open_br, close_br, comma;
    rask_string_from(&open_br, "[");
    rask_string_from(&close_br, "]");
    rask_string_from(&comma, ", ");

    *out = open_br;
    if (src) {
        for (int64_t i = 0; i < src->len; i++) {
            if (i > 0) {
                RaskStr t;
                rask_string_append(&t, out, &comma);
                *out = t;
            }
            RaskStr elem;
            vec_scalar_text(&elem, kind, src->data + i * src->elem_size, src->elem_size, 1);
            RaskStr t;
            rask_string_append(&t, out, &elem);
            rask_string_free(&elem);
            *out = t;
        }
    }
    RaskStr t;
    rask_string_append(&t, out, &close_br);
    *out = t;
    rask_string_free(&comma);
    rask_string_free(&close_br);
}

// Take a reference to every string in every element. A container built by
// copying another's elements is an owner only once it has done this.
void rask_vec_retain_all(RaskVec *v) {
    if (v) vec_retain_elems(v, 0, v->len);
}

// chunks(vec, chunk_size) — returns a Vec of Vec* pointers, each a sub-range view.
// Each chunk is a freshly allocated Vec with copied elements.
RaskVec *rask_vec_chunks(const RaskVec *src, int64_t chunk_size) {
    // A Vec of Vec handles. Saying so is what makes freeing the result free
    // the chunks: with a NULL element map the free gave back the array of
    // pointers and every chunk in it leaked.
    RaskVec *result = rask_vec_new(8, rask_elem_vec_one, 1, 0);
    if (!src || chunk_size <= 0) return result;
    for (int64_t i = 0; i < src->len; i += chunk_size) {
        int64_t remaining = src->len - i;
        int64_t this_chunk = remaining < chunk_size ? remaining : chunk_size;
        RaskVec *chunk = rask_vec_with_capacity(src->elem_size, this_chunk,
                                                src->strs.offsets, src->strs.count, src->strs.align);
        memcpy(chunk->data, src->data + i * src->elem_size,
               (size_t)(this_chunk * src->elem_size));
        chunk->len = this_chunk;
        vec_retain_elems(chunk, 0, chunk->len);
        int64_t chunk_ptr = (int64_t)(uintptr_t)chunk;
        rask_vec_push(result, &chunk_ptr);
    }
    return result;
}

// collect — identity (Vec is already materialized).
RaskVec *rask_vec_collect(const RaskVec *src) {
    return rask_vec_clone(src);
}

// as_ptr(vec) — raw pointer to underlying buffer (unsafe).
int64_t rask_vec_as_ptr(const RaskVec *v) {
    return v ? (int64_t)(uintptr_t)v->data : 0;
}

// sort(vec) — in-place sort using default i64 comparison.
// Bottom-up merge sort — std.collections/SO1, "stable by default".
//
// qsort makes no stability promise, and glibc's introsort actively reorders
// equal elements. That is observable the moment a comparator looks at less than
// the whole element: `users.sort_by(|a, b| a.score.compare(b.score))` shuffled
// same-score users on native while the interpreter (Rust's stable sort_by) kept
// them in place.
//
// One scratch buffer, ping-ponged between passes, so each pass is a linear
// merge and nothing is copied twice. The `<= 0` on the merge is the whole of
// stability: on a tie the left run's element goes first, and the left run is
// always the earlier one.
//
// Used by sort_by only. Stability is observable exactly when the comparator
// looks at less than the whole element, and that is what sort_by is for — the
// plain sorts compare whole scalars and whole strings, where two equal elements
// are indistinguishable and which one lands first cannot be detected. Measured
// on a million i64: 304ms here against 224ms for qsort, plus n*elem_size of
// scratch. That is a lot to pay for a property nobody can observe, so they keep
// qsort. Don't "unify" these without re-measuring.
//
// `ctx` is handed to every `cmp` call. A comparator is user code: it can sort
// another Vec, or park its task and resume on another worker thread, so what
// the comparison needs travels with this call, not in globals (#2083).
static void rask_stable_sort(void *base, int64_t n, int64_t size,
                             int (*cmp)(const void *, const void *, const void *),
                             const void *ctx) {
    if (!base || n < 2 || size <= 0) return;
    char *src = (char *)base;
    char *buf = (char *)rask_alloc(rask_safe_mul(n, size));
    char *dst = buf;

    for (int64_t width = 1; width < n; width *= 2) {
        for (int64_t lo = 0; lo < n; lo += 2 * width) {
            int64_t mid = lo + width;
            int64_t hi = lo + 2 * width;
            if (mid > n) mid = n;
            if (hi > n) hi = n;
            int64_t i = lo, j = mid, k = lo;
            while (i < mid && j < hi) {
                if (cmp(src + i * size, src + j * size, ctx) <= 0)
                    memcpy(dst + k++ * size, src + i++ * size, (size_t)size);
                else
                    memcpy(dst + k++ * size, src + j++ * size, (size_t)size);
            }
            while (i < mid) memcpy(dst + k++ * size, src + i++ * size, (size_t)size);
            while (j < hi)  memcpy(dst + k++ * size, src + j++ * size, (size_t)size);
        }
        char *swap = src; src = dst; dst = swap;
    }

    // An odd number of passes leaves the result in the scratch buffer.
    if (src != (char *)base) memcpy(base, src, (size_t)rask_safe_mul(n, size));
    rask_realloc(buf, rask_safe_mul(n, size), 0);
}

// sort(vec) for Vec<string> — lexicographic, the same order `<` gives.
//
// Compared as raw bytes, a 16-byte RaskStr ordered short strings by their
// inline characters as a little-endian number and long ones by heap pointer:
// ["pear", "apple"] came back unsorted, and which order you got depended on the
// allocator. Compare the contents instead.
static int rask_str_compare_elem(const void *a, const void *b) {
    return (int)rask_string_compare((const RaskStr *)a, (const RaskStr *)b);
}

void rask_vec_sort_str(RaskVec *v) {
    vec_check_no_borrows(v, "sort");
    if (!v || v->len <= 1) return;
    qsort(v->data, (size_t)v->len, (size_t)v->elem_size, rask_str_compare_elem);
}

// The float total order from type.operators/ORD3.
//
// Compared as int64_t, floats are wrong twice over: a negative float's bit
// pattern orders backwards against another negative (-1.5 sorted before -2.5),
// and a NaN lands wherever its sign bit puts it.
//
// The transform is the standard IEEE totalOrder key: for a negative value flip
// every bit, for a non-negative one set only the sign bit. Ascending unsigned
// order over the result is ascending float order.
//
// Every NaN is first made the one positive quiet NaN, so all of them are equal
// and sit above +inf (ORD3). IEEE's own totalOrder would put a negative NaN
// first, and x86 makes `0.0 / 0.0` negative where ARM makes it positive, so the
// same sort gave different answers by machine (#2197).
static uint64_t rask_f64_order_key(double d) {
    uint64_t bits;
    if (d != d) return 0x7ff8000000000000ULL | 0x8000000000000000ULL;
    memcpy(&bits, &d, sizeof bits);
    return (bits & 0x8000000000000000ULL) ? ~bits : (bits | 0x8000000000000000ULL);
}

static int rask_f64_compare(const void *a, const void *b) {
    uint64_t ka = rask_f64_order_key(*(const double *)a);
    uint64_t kb = rask_f64_order_key(*(const double *)b);
    if (ka < kb) return -1;
    if (ka > kb) return 1;
    return 0;
}

// Sort by the scalar at offset 0 of each element, read as `key_kind` (one of
// the `RASK_ELEM_KIND_*` codes) of `key_size` bytes.
//
// Two callers. `sort()` on a Vec of scalars, where that scalar is the element:
// the width and signedness have to come from lowering, because the header only
// carries a slot width — read as int64_t, a u64 above i64::MAX sorted ahead of
// 3, and an i128 compared its low word only. And `{m:debug}`, which sorts a
// map's (key, value) pairs by key: a map has no order of its own to print
// (std.collections, determinism/D7).
//
// `qsort` takes no context argument portably, hence the thread-locals; a sort
// is not reentrant here.
static _Thread_local int64_t tl_pair_key_kind;
static _Thread_local int64_t tl_pair_key_size;

static int64_t pair_key_signed(const void *p) {
    switch (tl_pair_key_size) {
        case 1:  return *(const int8_t *)p;
        case 2:  return *(const int16_t *)p;
        case 4:  return *(const int32_t *)p;
        default: return *(const int64_t *)p;
    }
}

static uint64_t pair_key_unsigned(const void *p) {
    switch (tl_pair_key_size) {
        case 1:  return *(const uint8_t *)p;
        case 2:  return *(const uint16_t *)p;
        case 4:  return *(const uint32_t *)p;
        default: return *(const uint64_t *)p;
    }
}

static int rask_pair_key_compare(const void *a, const void *b) {
    switch (tl_pair_key_kind) {
        case RASK_ELEM_KIND_STRING:
            return rask_str_compare_elem(a, b);
        case RASK_ELEM_KIND_FLOAT: {
            if (tl_pair_key_size == 4) {
                double da = *(const float *)a, db = *(const float *)b;
                return rask_f64_compare(&da, &db);
            }
            return rask_f64_compare(a, b);
        }
        case RASK_ELEM_KIND_UNSIGNED:
        case RASK_ELEM_KIND_CHAR:
        case RASK_ELEM_KIND_BOOL: {
            if (tl_pair_key_size == 16) {
                RaskU128 va, vb;
                memcpy(&va, a, sizeof va);
                memcpy(&vb, b, sizeof vb);
                return va < vb ? -1 : (va > vb ? 1 : 0);
            }
            uint64_t va = pair_key_unsigned(a), vb = pair_key_unsigned(b);
            return va < vb ? -1 : (va > vb ? 1 : 0);
        }
        default: {
            if (tl_pair_key_size == 16) {
                RaskI128 va, vb;
                memcpy(&va, a, sizeof va);
                memcpy(&vb, b, sizeof vb);
                return va < vb ? -1 : (va > vb ? 1 : 0);
            }
            int64_t va = pair_key_signed(a), vb = pair_key_signed(b);
            return va < vb ? -1 : (va > vb ? 1 : 0);
        }
    }
}

void rask_vec_sort_scalar(RaskVec *v, int64_t key_kind, int64_t key_size) {
    vec_check_no_borrows(v, "sort");
    if (!v || v->len <= 1) return;
    tl_pair_key_kind = key_kind;
    tl_pair_key_size = key_size;
    qsort(v->data, (size_t)v->len, (size_t)v->elem_size, rask_pair_key_compare);
}

// compare(a, b) on f64 — the same total order, returning an Ordering *tag*.
//
// Less=0, Equal=1, Greater=2, from rask_stdlib::ORDERING_VARIANTS. Not -1/0/1:
// the value feeds a match on Ordering variants, and a C-style sign would match
// no arm at all.
int64_t rask_f64_compare_total(double a, double b) {
    uint64_t ka = rask_f64_order_key(a);
    uint64_t kb = rask_f64_order_key(b);
    if (ka < kb) return 0;  /* Less */
    if (ka > kb) return 2;  /* Greater */
    return 1;               /* Equal */
}

// sort_by(vec, comparator) — in-place sort with a closure comparator.
//
// `comparator` is a Rask closure block, not a bare function pointer: the code
// address sits at offset 0 and the environment follows, and the call takes the
// env as its first argument (see closures.rs). Calling the block address
// directly jumped into the closure's own data.
//
// `pass` says how the two elements are handed over, and lowering decides it
// from the element type (RASK_SORT_PASS_*): an aggregate or a string is a
// pointer to its slot, a 128-bit integer is the slot's two words, a float goes
// in a float register, and any other integer is read at its own width and
// passed in a word. That matches what the closure body compiles to —
// `|a, b| a.rank.compare(b.rank)` reads fields through a pointer, while
// `Vec<i64>` compares plain integers. It used to be guessed here from the slot
// width, and an eight-byte struct had its field passed where its address
// belonged. An i128 got its low word as the whole argument, and the closure
// read its high half from whatever register came next (#1408).
// Returns <0 / 0 / >0.
/* Ordering's tags, from rask-stdlib's ORDERING_VARIANTS: Less, Equal, Greater. */
#define RASK_ORDERING_EQUAL 1

typedef int64_t (*RaskCmpFn)(int64_t env, int64_t a, int64_t b);
// A 128-bit value is one C argument; the ABI splits it over two registers the
// same way Cranelift splits an `i128` parameter.
typedef int64_t (*RaskCmpFn128)(int64_t env, __int128 a, __int128 b);
typedef int64_t (*RaskCmpFnF64)(int64_t env, double a, double b);
typedef int64_t (*RaskCmpFnF32)(int64_t env, float a, float b);

// One `sort_by` or `sort_by_key` call's comparison.
typedef struct {
    int64_t comparator;
    int64_t pass;
    // The width of what `a` and `b` point at.
    int64_t size;
    // `sort_by_key` only: the keys the index permutation is ordered by.
    const char *keys;
} RaskSortCtx;

// Call the comparator on the elements stored at `a` and `b`, the way
// `s->pass` says it takes them; returns the Ordering tag.
static int64_t rask_sort_call(const RaskSortCtx *s, const char *a, const char *b) {
    int64_t env = CLOSURE_ENV(s->comparator);
    void *code = (void *)(uintptr_t)CLOSURE_FUNC(s->comparator);
    switch (s->pass) {
    case RASK_SORT_PASS_ADDRESS:
        return ((RaskCmpFn)code)(env, (int64_t)(uintptr_t)a, (int64_t)(uintptr_t)b);
    case RASK_SORT_PASS_WIDE: {
        __int128 wa, wb;
        memcpy(&wa, a, sizeof wa);
        memcpy(&wb, b, sizeof wb);
        return ((RaskCmpFn128)code)(env, wa, wb);
    }
    case RASK_SORT_PASS_F64:
        return ((RaskCmpFnF64)code)(env, *(const double *)a, *(const double *)b);
    case RASK_SORT_PASS_F32:
        return ((RaskCmpFnF32)code)(env, *(const float *)a, *(const float *)b);
    default: {
        // The comparator reads only the low bytes of the register its
        // parameter type names, so zero-filling the rest is enough.
        size_t n = s->size > 0 && s->size < 8 ? (size_t)s->size : 8;
        int64_t wa = 0, wb = 0;
        memcpy(&wa, a, n);
        memcpy(&wb, b, n);
        return ((RaskCmpFn)code)(env, wa, wb);
    }
    }
}

static int rask_sort_by_adapter(const void *a, const void *b, const void *ctx) {
    /* The comparator is declared `-> Ordering`, and an Ordering crosses this
       boundary as its tag: Less 0, Equal 1, Greater 2. The sort wants a sign, so
       the mapping is tag - 1.

       Reading the tag as a sign instead — as this used to — makes Less look
       like "equal" and Equal look like "greater", so a comparator that answers
       Equal for every pair reversed the whole vector. Ascending sorts still
       came out ascending, because (0, +, +) is monotone in the true ordering,
       which is why it went unnoticed. */
    return (int)(rask_sort_call((const RaskSortCtx *)ctx, a, b) - RASK_ORDERING_EQUAL);
}

void rask_vec_sort_by(RaskVec *v, int64_t comparator, int64_t pass) {
    vec_check_no_borrows(v, "sort_by");
    if (!v || v->len <= 1 || !comparator) return;
    RaskSortCtx ctx = { comparator, pass, v->elem_size, NULL };
    rask_stable_sort(v->data, v->len, v->elem_size, rask_sort_by_adapter, &ctx);
}

// sort_by_key(vec, keys, comparator) — order `v` by a parallel Vec of keys.
//
// `sort_by_key` extracts each element's key once into `keys` and then has to
// sort `v` by them. It used to do that with an insertion sort emitted in MIR:
// correct and stable, and O(n²), because the key comparison lives in generated
// code and there was no way to hand it to a sort written in C. There is now —
// lowering emits a standalone comparator and passes its closure block, the same
// shape `sort_by` takes — so this is the merge sort doing the work (#942).
//
// Sorted indirectly, through an index permutation: the comparator reads keys
// and the payload being moved is elements, so the two can't be the same array.
// The merge sort is stable and the indices start in order, which is exactly
// what stability means here — two elements whose keys tie keep their original
// order, and `sort_by_key` has to guarantee that because the interpreter does.
//
// `keys` is read, not reordered. It belongs to the lowering, which drops it.
static int rask_sort_keys_adapter(const void *pa, const void *pb, const void *ctx) {
    const RaskSortCtx *s = (const RaskSortCtx *)ctx;
    const char *ka = s->keys + *(const int64_t *)pa * s->size;
    const char *kb = s->keys + *(const int64_t *)pb * s->size;
    // Same Ordering-tag-to-sign conversion `sort_by` needs: Less 0, Equal 1,
    // Greater 2.
    return (int)(rask_sort_call(s, ka, kb) - RASK_ORDERING_EQUAL);
}

void rask_vec_sort_by_keys(RaskVec *v, RaskVec *keys, int64_t comparator, int64_t pass) {
    vec_check_no_borrows(v, "sort_by_key");
    if (!v || v->len <= 1 || !keys || !comparator) return;
    if (keys->len < v->len) {
        rask_panic("sort_by_key: fewer keys than elements");
        return;
    }

    int64_t n = v->len;
    int64_t *order = (int64_t *)rask_alloc(rask_safe_mul(n, (int64_t)sizeof(int64_t)));
    for (int64_t i = 0; i < n; i++) order[i] = i;

    RaskSortCtx ctx = { comparator, pass, keys->elem_size, keys->data };
    rask_stable_sort(order, n, (int64_t)sizeof(int64_t), rask_sort_keys_adapter, &ctx);

    // Permute through a copy: moving elements one at a time would overwrite a
    // source that a later index still refers to.
    int64_t es = v->elem_size;
    int64_t bytes = rask_safe_mul(n, es);
    char *sorted = (char *)rask_alloc(bytes);
    for (int64_t i = 0; i < n; i++) {
        memcpy(sorted + i * es, v->data + order[i] * es, (size_t)es);
    }
    memcpy(v->data, sorted, (size_t)bytes);

    rask_realloc(sorted, bytes, 0);
    rask_realloc(order, rask_safe_mul(n, (int64_t)sizeof(int64_t)), 0);
}

static void swap_bytes(char *a, char *b, int64_t n) {
    for (int64_t k = 0; k < n; k++) {
        char t = a[k];
        a[k] = b[k];
        b[k] = t;
    }
}

// reverse(vec) — in-place reversal. Any element size: a `T or E` is wider
// than the 16 bytes a stack buffer here used to allow for.
void rask_vec_reverse(RaskVec *v) {
    vec_check_no_borrows(v, "reverse");
    if (!v || v->len <= 1) return;
    int64_t es = v->elem_size;
    char *lo = v->data;
    char *hi = v->data + (v->len - 1) * es;
    while (lo < hi) {
        swap_bytes(lo, hi, es);
        lo += es;
        hi -= es;
    }
}

// swap(i, j) — exchange two elements in place. Out-of-range indices panic,
// same as indexing does; a silent no-op would hide the mistake.
void rask_vec_swap(RaskVec *v, int64_t i, int64_t j) {
    vec_check_no_borrows(v, "swap");
    if (!v) return;
    if (i < 0 || i >= v->len || j < 0 || j >= v->len) {
        rask_panic("Vec.swap: index out of bounds");
        return;
    }
    if (i == j) return;
    int64_t es = v->elem_size;
    swap_bytes(v->data + i * es, v->data + j * es, es);
}

// first(vec) — pointer to the first element, or NULL when empty.
// `first()` is declared `-> Option<T>`, so empty is `none`, not a panic.
void *rask_vec_first(const RaskVec *v) {
    if (!v || v->len == 0) return NULL;
    return v->data;
}

// last(vec) — pointer to the last element, or NULL when empty.
void *rask_vec_last(const RaskVec *v) {
    if (!v || v->len == 0) return NULL;
    return v->data + (v->len - 1) * v->elem_size;
}

// skip(vec, n) — returns a new Vec with the first n elements removed.
RaskVec *rask_iter_skip(const RaskVec *src, int64_t n) {
    if (!src) return rask_vec_new(8, NULL, 0, 0);
    if (n < 0) n = 0;
    int64_t new_len = src->len - n;
    if (new_len <= 0) return rask_vec_new(src->elem_size, src->strs.offsets, src->strs.count, src->strs.align);
    RaskVec *dst = rask_vec_with_capacity(src->elem_size, new_len,
                                          src->strs.offsets, src->strs.count, src->strs.align);
    memcpy(dst->data, src->data + n * src->elem_size, (size_t)(new_len * src->elem_size));
    dst->len = new_len;
    vec_retain_elems(dst, 0, dst->len);
    return dst;
}

// take(vec, n) — returns a new Vec holding at most the first n elements.
// Fusion handles `v.take(n)` inside a chain; this is the standalone call, where
// the result is bound to a variable and there is no loop to fold it into.
RaskVec *rask_iter_take(const RaskVec *src, int64_t n) {
    if (!src) return rask_vec_new(8, NULL, 0, 0);
    if (n < 0) n = 0;
    int64_t new_len = src->len < n ? src->len : n;
    if (new_len <= 0) return rask_vec_new(src->elem_size, src->strs.offsets, src->strs.count, src->strs.align);
    RaskVec *dst = rask_vec_with_capacity(src->elem_size, new_len,
                                          src->strs.offsets, src->strs.count, src->strs.align);
    memcpy(dst->data, src->data, (size_t)(new_len * src->elem_size));
    dst->len = new_len;
    vec_retain_elems(dst, 0, dst->len);
    return dst;
}

// A `Vec<u8>`'s bytes to a file: 0, or -1 with errno set, like the other File
// writes (runtime.c). Used by self-hosted fs.write_bytes.
int64_t rask_fwrite_vec(int64_t fptr, const RaskVec *v) {
    FILE *f = (FILE *)(uintptr_t)fptr;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    int64_t len = v ? v->len : 0;
    if (len <= 0) return 0;
    return rask_fwrite_all(f, v->data, (size_t)len);
}
