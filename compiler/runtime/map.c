// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Map — open-addressing hash map with linear probing.
// Separate arrays for slot states, keys, and values.
// Default hash: FNV-1a. Default equality: memcmp.

#include "rask_runtime.h"
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <time.h>
#include <unistd.h>

#define MAP_EMPTY     0
#define MAP_OCCUPIED  1
#define MAP_TOMBSTONE 2

#define MAP_INITIAL_CAP 16
#define MAP_LOAD_MAX_NUM 3  // load factor = 3/4 = 0.75
#define MAP_LOAD_MAX_DEN 4

struct RaskMap {
    int64_t    key_size;
    int64_t    val_size;
    int64_t    cap;
    int64_t    len;
    int64_t    tombstones;
    uint8_t   *states;
    char      *keys;
    char      *vals;
    RaskHashFn hash_fn;
    RaskEqFn   eq_fn;
    // The process seed when this map was made. A map places its keys with the
    // seed it started with, so changing the process seed later can't strand
    // them: sim sets it after the runtime has started (sim/SD1).
    uint64_t   seed;
    // Value pointers currently lent out. Rehashing moves `vals`, so it is
    // refused while one is outstanding rather than left to dangle.
    int64_t    borrows;
    // Holds the value an overwrite displaced, so `insert` can hand it back
    // after the slot has been written over. Allocated on the first overwrite
    // and reused; good until the next one, which is the same window
    // `rask_map_take`'s pointer already gets.
    char      *displaced;
    // Where the strings sit inside one key and inside one value, handed over
    // once at construction. See `RaskElemStrs` in rask_runtime.h.
    RaskElemStrs key_strs;
    RaskElemStrs val_strs;
    // The rack's edge records that name this map; see `RaskVec.link_edges`.
    void *link_edges;
    // Whether values hold links inside them; see `RaskVec.links`.
    int32_t links;
    // Whether keys hold links: 0 not at all, 1 the key is one, 2 inside it (a
    // tuple or struct key, or a vector the key holds). Fixed by `key_strs`, so
    // set at construction.
    int32_t key_links;
    // Loops walking a snapshot of the entries right now, newest first. A
    // delete in the body drops entries the snapshot still points into, so
    // while one is open a dropped entry's key and value go to `grave`, released
    // when the last loop ends, and each walk marks the entry gone so the loop
    // skips it.
    RaskMapWalk *walks;
    char   *grave;
    int64_t grave_len;
    int64_t grave_cap;
    // Freed while a loop still walks it: the entries are in the grave and the
    // last walk to close frees the rest.
    int     freed_in_walk;
};

struct RaskMapWalk {
    RaskMapWalk *prev;
    RaskMap     *map;
    // The snapshot's entries by table slot, in snapshot order (ascending),
    // and which of them were dropped since.
    int64_t     *slots;
    uint8_t     *gone;
    int64_t      len;
};

// ─── Hash seed ───────────────────────────────────────────────
// Mixed into bucket placement (see `map_bucket_hash`) so map layout — and
// thus iteration order — differs run to run: an attacker can no longer
// precompute FNV-1a collisions (HashDoS), and no program can come to depend
// on the exact order, matching determinism/D7 for production. Under sim the
// seed comes from the run's seed instead, through rask_map_set_seed.
//
// Not mixed into the hash *functions*: those are the public `.hash()`, which
// has to answer the same number for the same content every run (#744).
static uint64_t g_map_seed;
static pthread_once_t g_map_seed_once = PTHREAD_ONCE_INIT;

static uint64_t map_seed_splitmix64(uint64_t z) {
    z += 0x9e3779b97f4a7c15ULL;
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
    return z ^ (z >> 31);
}

static void map_seed_init(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t raw = (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
    raw ^= (uint64_t)getpid() << 32;
    raw ^= (uint64_t)(uintptr_t)&g_map_seed; // ASLR salt
    g_map_seed = map_seed_splitmix64(raw);
}

static uint64_t map_seed(void) {
    pthread_once(&g_map_seed_once, map_seed_init);
    return g_map_seed;
}

// Lets a future sim runtime pin map hashing to a value derived from the sim
// seed (for replay-exact order) instead of process entropy. Meant to be
// called once, single-threaded, during startup before any Map exists.
void rask_map_set_seed(uint64_t seed) {
    pthread_once(&g_map_seed_once, map_seed_init);
    g_map_seed = seed;
}

// ─── Built-in hash/eq ───────────────────────────────────────

uint64_t rask_hash_bytes(const void *key, int64_t key_size) {
    const uint8_t *p = (const uint8_t *)key;
    uint64_t h = 0xcbf29ce484222325ULL;
    for (int64_t i = 0; i < key_size; i++) {
        h ^= p[i];
        h *= 0x100000001b3ULL;
    }
    return h;
}

int rask_eq_bytes(const void *a, const void *b, int64_t key_size) {
    return memcmp(a, b, (size_t)key_size) == 0;
}

// `x.hash()` on an integer, a bool or a char (type.generics/HA1).
//
// Same FNV-1a over the value's little-endian bytes that an int-keyed Map buckets
// with, so a value and the same value used as a Map key agree. Unseeded, for the
// reason spelled out below `map_bucket_hash`: the seed belongs to bucket
// placement, not to the hash of a value — `.hash()` has to be as stable as `==`.
//
// `width` bytes are read from `lo` and then, if 16 are asked for, from `hi`. That
// covers every width from a 1-byte bool to a 16-byte u128 without the caller
// having to spell an address, which for a 128-bit value in a register it can't.
uint64_t rask_int_hash(uint64_t lo, uint64_t hi, int64_t width) {
    uint8_t bytes[16];
    for (int i = 0; i < 8; i++) {
        bytes[i] = (uint8_t)(lo >> (i * 8));
        bytes[8 + i] = (uint8_t)(hi >> (i * 8));
    }
    if (width < 1) width = 1;
    if (width > 16) width = 16;
    return rask_hash_bytes(bytes, width);
}

// Link-keyed maps: the slot holds a node address, and the bucket comes from the
// node's slot index rather than that address. `rask_link_slot` says why.
// Equality stays `memcmp` — two links are equal when they name the same node.
uint64_t rask_hash_link_key(const void *key, int64_t key_size) {
    (void)key_size;
    int64_t slot = rask_link_slot(*(void *const *)key);
    return rask_int_hash((uint64_t)slot, 0, 8);
}

// `l.hash()` on a link. Same number the bucket comes from, so a link and the
// same link used as a Map key agree — and unseeded, like every other `.hash()`
// (see `map_bucket_hash`).
uint64_t rask_link_hash(const void *link) {
    return rask_hash_link_key(&link, 8);
}

// String-keyed maps: key slot holds a 16-byte RaskStr value, hash/eq use string content
uint64_t rask_hash_string_key(const void *key, int64_t key_size) {
    (void)key_size;
    const RaskStr *s = (const RaskStr *)key;
    int64_t len = rask_string_len(s);
    const char *data = rask_string_ptr(s);
    uint64_t h = 0xcbf29ce484222325ULL;
    for (int64_t i = 0; i < len; i++) {
        h ^= (uint8_t)data[i];
        h *= 0x100000001b3ULL;
    }
    return h;
}

int rask_eq_string_key(const void *a, const void *b, int64_t key_size) {
    (void)key_size;
    const RaskStr *sa = (const RaskStr *)a;
    const RaskStr *sb = (const RaskStr *)b;
    // Fast path: bitwise identical (same SSO or same heap pointer+len)
    if (memcmp(sa, sb, 16) == 0) return 1;
    int64_t la = rask_string_len(sa);
    int64_t lb = rask_string_len(sb);
    if (la != lb) return 0;
    return memcmp(rask_string_ptr(sa), rask_string_ptr(sb), (size_t)la) == 0;
}

// ─── Internal ───────────────────────────────────────────────

static void map_alloc_tables(RaskMap *m, int64_t cap) {
    m->cap = cap;
    m->states = (uint8_t *)rask_alloc(cap);
    memset(m->states, MAP_EMPTY, (size_t)cap);
    m->keys = (char *)rask_alloc_aligned(rask_safe_mul(cap, m->key_size), m->key_strs.align);
    m->vals = (char *)rask_alloc_aligned(rask_safe_mul(cap, m->val_size), m->val_strs.align);
}

// Where the per-process seed belongs: bucket placement, not the hash value.
//
// It used to be mixed into the FNV accumulator inside `rask_hash_bytes` and
// `rask_hash_string_key`. Those are also what `string.hash()` is built on, so
// the public method inherited the randomization and answered a different number
// every run — while the interpreter, which seeds only its iteration order,
// answered the same number every time (#744). `.hash()` on a value should be as
// stable as `==` on it.
//
// Splitmix64 rather than a bare XOR because the bucket is `h % cap`: the seed
// has to reach the low bits, and this is the same mixer the seed itself is
// built with.
static uint64_t map_bucket_hash(const RaskMap *m, const void *key) {
    return map_seed_splitmix64(m->hash_fn(key, m->key_size) ^ m->seed);
}

static int64_t map_find_slot(const RaskMap *m, const void *key) {
    uint64_t h = map_bucket_hash(m, key);
    int64_t idx = (int64_t)(h % (uint64_t)m->cap);
    int64_t first_tombstone = -1;

    for (int64_t i = 0; i < m->cap; i++) {
        int64_t slot = (idx + i) % m->cap;
        uint8_t state = m->states[slot];

        if (state == MAP_EMPTY) {
            return (first_tombstone >= 0) ? first_tombstone : slot;
        }
        if (state == MAP_TOMBSTONE) {
            if (first_tombstone < 0) first_tombstone = slot;
            continue;
        }
        // MAP_OCCUPIED — compare key
        if (m->eq_fn(m->keys + slot * m->key_size, key, m->key_size)) {
            return slot;
        }
    }
    // Table is full (shouldn't happen with load factor < 1)
    return (first_tombstone >= 0) ? first_tombstone : -1;
}

// Every mutator that moves the value array or frees it goes through this.
static void map_check_no_borrows(const RaskMap *m, const char *op) {
    if (m && m->borrows > 0) {
        rask_panic_fmt("Map.%s while one of its values was being modified — "
                       "the value reference would dangle", op);
    }
}

static inline int map_links_inline(RaskMap *m);

static void map_drop_borrow(int64_t handle) {
    RaskMap *m = (RaskMap *)(intptr_t)handle;
    if (m && m->borrows > 0) m->borrows--;
    if (m) rask_link_map_loan_close(m);
}

// Value pointer lent straight out of the table, so a `mutate` callee writes the
// real value instead of a copy. Paired with rask_map_release_elem.
void *rask_map_borrow_elem(RaskMap *m, const void *key) {
    void *slot = rask_map_get(m, key);
    if (!slot) {
        // Same failure as `rask_map_get_unwrap` below — one key, absent, reached
        // by `m[k]` — so the same words. Two spellings of one panic diverge from
        // the interpreter no matter which one it happens to match (ctrl.panic/F3).
        rask_panic("key not found in map");
    }
    m->borrows++;
    // A callee that panics never reaches the release the caller emitted after
    // the call; the held-access list gives it back on the way out (ctrl.panic/U3).
    rask_access_push(map_drop_borrow, (int64_t)(intptr_t)m);
    // A callee can write links into the value; the rack has to see them
    // counted against `m` once it's back (rack.c, "Loans of a container entry").
    if (map_links_inline(m) || rask_elem_strs_are_links(&m->val_strs)) {
        rask_link_map_loan_open(m, slot);
    }
    return slot;
}

// The same loan for a value the caller already holds the address of: a
// `with m[k] as e` binding handed to a `mutate` call.
void rask_map_lend_value(RaskMap *m, void *value) {
    if (!m) return;
    m->borrows++;
    rask_access_push(map_drop_borrow, (int64_t)(intptr_t)m);
    if (map_links_inline(m) || rask_elem_strs_are_links(&m->val_strs)) {
        rask_link_map_loan_open(m, value);
    }
}

void rask_map_release_elem(RaskMap *m) {
    map_drop_borrow((int64_t)(intptr_t)m);
    rask_access_pop((int64_t)(intptr_t)m);
}

static int64_t map_insert_impl(RaskMap *m, const void *key, const void *val,
                               void **displaced_out);

// Place every entry again in fresh tables of `new_cap`.
static void map_reseat(RaskMap *m, int64_t new_cap) {
    int64_t old_cap = m->cap;
    uint8_t *old_states = m->states;
    char *old_keys = m->keys;
    char *old_vals = m->vals;

    map_alloc_tables(m, new_cap);
    m->len = 0;
    m->tombstones = 0;

    // The entries move, they don't arrive: the rack's records name the map,
    // not a slot, so nothing is registered again.
    for (int64_t i = 0; i < old_cap; i++) {
        if (old_states[i] == MAP_OCCUPIED) {
            map_insert_impl(m, old_keys + i * m->key_size,
                            old_vals + i * m->val_size, NULL);
        }
    }

    rask_realloc(old_states, old_cap, 0);
    rask_realloc(old_keys, rask_safe_mul(old_cap, m->key_size), 0);
    rask_realloc(old_vals, rask_safe_mul(old_cap, m->val_size), 0);
}

static void map_rehash(RaskMap *m) {
    map_check_no_borrows(m, "insert");
    map_reseat(m, m->cap * 2);
}

// ─── Public API ─────────────────────────────────────────────

// Take a reference to what one key/value pair owns, for a map about to insert
// a copy of it (`Map.from` on an array the caller keeps).
//
// Into a scratch copy rather than in place: retaining a *nested container*
// replaces the handle with a clone, and doing that to the source would leave
// the original with nothing pointing at it. The bytes it writes are what gets
// inserted, so the entry owns what it names.
static void map_retain_entry(const RaskMap *m, char *key, char *val) {
    rask_owned_retain_all(key, m->key_strs.offsets, m->key_strs.count);
    rask_owned_retain_all(val, m->val_strs.offsets, m->val_strs.count);
}

// Take references for the first occupied slot at or after `slot` of a map
// that copied its entries from another, and return that slot, or -1 when
// there are none left. A step of the clone work list (`rask_clone_contents`).
//
// In place, since `m` is the copy: retaining a nested container replaces its
// handle with a clone, and the copy is the one that should hold it. A key
// holding a container keeps its hash, as the clone has the same contents.
int64_t rask_map_retain_from(RaskMap *m, int64_t slot) {
    for (int64_t i = slot; i < m->cap; i++) {
        if (m->states[i] != MAP_OCCUPIED) continue;
        rask_owned_retain_all(m->keys + i * m->key_size, m->key_strs.offsets, m->key_strs.count);
        rask_owned_retain_all(m->vals + i * m->val_size, m->val_strs.offsets, m->val_strs.count);
        return i;
    }
    return -1;
}

// Every constructor's element description, gathered so the tables can be
// allocated at the elements' alignment.
#define MAP_ELEMS(k, nk, ka, v, nv, va) \
    (RaskElemStrs){ .offsets = (k), .count = (nk), .align = (ka) }, \
    (RaskElemStrs){ .offsets = (v), .count = (nv), .align = (va) }

// The one constructor. `cap` is a hint: it decides the first table size and
// nothing else, so a map built with one grows exactly like a map built
// without. Probing is `% cap`, so any positive number works — no rounding to
// a power of two.
static inline int map_links_inline(RaskMap *m) {
    if (__builtin_expect(m->links == 1, 1)) return 0;
    return m->links == 2 || rask_map_holds_struct_links(m);
}

int64_t rask_map_keys_hold_links(const RaskMap *m) {
    return m && m->key_links != 0;
}

// Whether an element described by `s` can hold a link, itself or through a
// vector it holds.
static int strs_reach_links(const RaskElemStrs *s) {
    for (int64_t i = 0; s->offsets && i < s->count; i++) {
        uint32_t kind = (uint32_t)s->offsets[i] >> RASK_OWNED_KIND_SHIFT;
        if (kind == RASK_OWNED_LINK || kind == RASK_OWNED_REQUIRED_LINK
            || kind == RASK_OWNED_ELEM_LINK || kind == RASK_OWNED_VEC) return 1;
    }
    return 0;
}

typedef struct {
    RaskLinkSlotFn fn;
    void *ctx;
} KeyLinkWalk;

// Each link slot inside a vector a key holds, at any depth. A `Map` isn't
// Hashable, so no key holds one.
static void key_vec_links(void **slot, uint32_t kind, void *ctx) {
    if (kind != RASK_OWNED_VEC) return;
    RaskVec *v = (RaskVec *)*slot;
    if (!v) return;
    const RaskElemStrs *s = rask_vec_elem_strs(v);
    if (!strs_reach_links(s)) return;
    KeyLinkWalk *w = (KeyLinkWalk *)ctx;
    int bare = rask_elem_strs_are_links(s) != 0;
    for (int64_t i = 0; i < rask_vec_len(v); i++) {
        char *e = rask_vec_get_unchecked(v, i);
        if (bare) {
            w->fn((void **)e, w->ctx);
            continue;
        }
        rask_elem_links(e, s, w->fn, w->ctx);
        rask_elem_containers(e, s, key_vec_links, ctx);
    }
}

// Every link slot in one key: the key itself when it is a link, or each slot
// its description lists when it holds links inside (a tuple or struct key),
// and each link in a vector the key holds. All of them are the map's: a
// delete drops the entry rather than changing the key (mem.racks/RK15).
void rask_map_key_links(const RaskMap *m, char *key, RaskLinkSlotFn fn, void *ctx) {
    if (!m || !key) return;
    if (m->key_links == 1) {
        fn((void **)key, ctx);
    } else if (m->key_links == 2) {
        rask_elem_links(key, &m->key_strs, fn, ctx);
        KeyLinkWalk w = { fn, ctx };
        rask_elem_containers(key, &m->key_strs, key_vec_links, &w);
    }
}

// Each vector holding links inside a key, at any depth, outer ones first.
static void key_vecs(void **slot, uint32_t kind, void *ctx) {
    if (kind != RASK_OWNED_VEC) return;
    RaskVec *v = (RaskVec *)*slot;
    if (!v) return;
    const RaskElemStrs *s = rask_vec_elem_strs(v);
    if (!strs_reach_links(s)) return;
    ((void (*)(RaskVec *))ctx)(v);
    if (rask_elem_strs_are_links(s)) return;
    for (int64_t i = 0; i < rask_vec_len(v); i++) {
        rask_elem_containers(rask_vec_get_unchecked(v, i), s, key_vecs, ctx);
    }
}

static void each_key_vec(const RaskMap *m, char *key, void (*fn)(RaskVec *)) {
    if (m->key_links == 2) rask_elem_containers(key, &m->key_strs, key_vecs, (void *)fn);
}

// A vector inside a key stops keeping records of its own: the map's records
// cover its links, so a delete drops the entry instead of removing an element
// and changing the key in place (#3066). Run when the key goes in, before the
// map records the links.
static void key_vec_quiet(RaskVec *v) {
    rask_link_forget_vec(v);
    rask_vec_set_in_key(v, 1);
}

static void key_vecs_quiet(const RaskMap *m, char *key) {
    each_key_vec(m, key, key_vec_quiet);
}

// The key is the caller's again, so its vectors keep their own links in step.
static void key_vec_handed_back(RaskVec *v) {
    rask_vec_set_in_key(v, 0);
    rask_link_register_vec(v);
}

void rask_map_quiet_key_vecs(RaskMap *m) {
    if (!m || m->key_links != 2) return;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) key_vecs_quiet(m, m->keys + i * m->key_size);
    }
}

// The same, over every key in the map.
void rask_map_each_key_link(RaskMap *m, RaskLinkSlotFn fn, void *ctx) {
    if (!m || m->key_links == 0) return;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) rask_map_key_links(m, m->keys + i * m->key_size, fn, ctx);
    }
}

int64_t rask_map_values_are_links(RaskMap *m) {
    return m && (rask_map_holds_struct_links(m) || rask_elem_strs_are_links(&m->val_strs));
}

static void register_key_slot_cb(void **slot, void *ctx) {
    rask_link_register_entry((RaskMap *)ctx, *slot);
}

// A link in a key names its node like a link value does, and a delete has to
// find the entry to drop it (mem.racks/RK15). Registered here rather than by
// the caller: only the map knows whether the key was new or already counted.
static void map_register_key(RaskMap *m, const void *key) {
    if (m->key_links == 0) return;
    key_vecs_quiet(m, (char *)key);
    rask_map_key_links(m, (char *)key, register_key_slot_cb, m);
}

static int32_t key_links_of(const RaskElemStrs *s) {
    if (rask_elem_strs_are_links(s)) return 1;
    for (int64_t i = 0; s->offsets && i < s->count; i++) {
        uint32_t kind = (uint32_t)s->offsets[i] >> RASK_OWNED_KIND_SHIFT;
        if (kind == RASK_OWNED_LINK || kind == RASK_OWNED_REQUIRED_LINK
            || kind == RASK_OWNED_VEC) return 2;
    }
    return 0;
}

static RaskMap *map_new(int64_t key_size, int64_t val_size,
                        RaskHashFn hash, RaskEqFn eq, int64_t cap,
                        RaskElemStrs key_strs, RaskElemStrs val_strs) {
    RaskMap *m = (RaskMap *)rask_alloc(sizeof(RaskMap));
    *m = (RaskMap){
        .key_size = key_size,
        .val_size = val_size,
        .hash_fn = hash,
        .eq_fn = eq,
        .seed = map_seed(),
        .displaced = NULL,
        .key_strs = key_strs,
        .val_strs = val_strs,
        .key_links = key_links_of(&key_strs),
    };
    map_alloc_tables(m, cap > 0 ? cap : MAP_INITIAL_CAP);
    return m;
}

void **rask_map_link_edges(RaskMap *m) {
    return &m->link_edges;
}

RaskMap *rask_map_new(int64_t key_size, int64_t val_size,
                      const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                      const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, rask_hash_bytes, rask_eq_bytes, MAP_INITIAL_CAP,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

RaskMap *rask_map_new_string_keys(int64_t key_size, int64_t val_size,
                                  const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                  const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, rask_hash_string_key, rask_eq_string_key, MAP_INITIAL_CAP,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

RaskMap *rask_map_new_link_keys(int64_t key_size, int64_t val_size,
                                const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, rask_hash_link_key, rask_eq_bytes, MAP_INITIAL_CAP,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

// A key the language compares through its own `eq` and `hash`: a struct, an
// enum, a Vec. The compiler hands in two functions that call them, so a map
// buckets a key by what `==` and `.hash()` say about it, not by its bytes. A
// struct holding a heap string has a pointer in those bytes, and two equal
// keys with different pointers used to land in different buckets (#1391).
RaskMap *rask_map_new_keyed(int64_t key_size, int64_t val_size,
                            RaskHashFn hash, RaskEqFn eq,
                            const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                            const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, hash, eq, MAP_INITIAL_CAP,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

RaskMap *rask_map_new_keyed_cap(int64_t key_size, int64_t val_size, int64_t cap,
                                RaskHashFn hash, RaskEqFn eq,
                                const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, hash, eq, cap,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

RaskMap *rask_map_new_cap(int64_t key_size, int64_t val_size, int64_t cap,
                          const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                          const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, rask_hash_bytes, rask_eq_bytes, cap,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

RaskMap *rask_map_new_string_keys_cap(int64_t key_size, int64_t val_size, int64_t cap,
                                      const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                      const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, rask_hash_string_key, rask_eq_string_key, cap,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

RaskMap *rask_map_new_link_keys_cap(int64_t key_size, int64_t val_size, int64_t cap,
                                    const int32_t *key_offs, int64_t n_key_offs, int64_t key_align,
                                    const int32_t *val_offs, int64_t n_val_offs, int64_t val_align) {
    return map_new(key_size, val_size, rask_hash_link_key, rask_eq_bytes, cap,
                   MAP_ELEMS(key_offs, n_key_offs, key_align, val_offs, n_val_offs, val_align));
}

// Releases every string the keys and values hold, then the map itself. The two
// maps came from the constructor — see `RaskElemStrs`.
static void map_bury(RaskMap *m, int64_t slot, char *key, char *value);

void rask_map_free(RaskMap *m) {
    if (!m) return;
    map_check_no_borrows(m, "free");
    if (m->link_edges) rask_link_holder_died(&m->link_edges);
    // A delete inside a loop over this map can free it (the map sits in the
    // deleted node, or in an entry the delete drops). Every entry goes to the
    // grave, so the loop skips the rest and its current entry stays readable,
    // and the walk that closes last frees the map.
    if (m->walks) {
        for (int64_t i = 0; m->states && i < m->cap; i++) {
            if (m->states[i] != MAP_OCCUPIED) continue;
            m->states[i] = MAP_TOMBSTONE;
            m->len--;
            m->tombstones++;
            map_bury(m, i, m->keys + i * m->key_size, m->vals + i * m->val_size);
        }
        m->freed_in_walk = 1;
        return;
    }
    int has_key = m->key_strs.offsets && m->key_strs.count > 0;
    int has_val = m->val_strs.offsets && m->val_strs.count > 0;
    if ((has_key || has_val) && m->states) {
        for (int64_t i = 0; i < m->cap; i++) {
            if (m->states[i] != MAP_OCCUPIED) continue;
            if (has_key) {
                rask_owned_release_all(m->keys + i * m->key_size,
                                       m->key_strs.offsets, m->key_strs.count);
            }
            if (has_val) {
                rask_owned_release_all(m->vals + i * m->val_size,
                                       m->val_strs.offsets, m->val_strs.count);
            }
        }
    }
    if (m->states) rask_realloc(m->states, m->cap, 0);
    if (m->keys) rask_realloc(m->keys, rask_safe_mul(m->cap, m->key_size), 0);
    if (m->vals) rask_realloc(m->vals, rask_safe_mul(m->cap, m->val_size), 0);
    if (m->displaced) rask_realloc(m->displaced, m->val_size, 0);
    if (m->grave) rask_realloc(m->grave, rask_safe_mul(m->grave_cap, m->key_size + m->val_size), 0);
    rask_realloc(m, (int64_t)sizeof(RaskMap), 0);
}

int64_t rask_map_len(const RaskMap *m) {
    return m ? m->len : 0;
}

// Writes the entry and reports what it displaced.
//
// `displaced_out`, when given, is set to a pointer to the old value on an
// overwrite and to NULL on a fresh key. The slot is about to be written over,
// so the old bytes are copied into the map's scratch buffer first — returning
// the slot pointer the way `rask_map_take` does would hand back the *new*
// value. Without it nobody gets the old value, so the map releases it.
static int64_t map_insert_impl(RaskMap *m, const void *key, const void *val,
                               void **displaced_out) {
    if (displaced_out) *displaced_out = NULL;
    if (!m) return -1;

    // Rehash if occupied + tombstones exceed load threshold.
    // Tombstones degrade probe chains just like occupied slots.
    if ((m->len + m->tombstones + 1) * MAP_LOAD_MAX_DEN > m->cap * MAP_LOAD_MAX_NUM) {
        map_rehash(m);
    }

    int64_t slot = map_find_slot(m, key);
    if (slot < 0) {
        // Shouldn't happen after rehash
        map_rehash(m);
        slot = map_find_slot(m, key);
    }

    uint8_t prev_state = m->states[slot];
    if (displaced_out && prev_state == MAP_OCCUPIED) {
        if (!m->displaced) {
            m->displaced = (char *)rask_alloc_aligned(m->val_size, m->val_strs.align);
        }
        memcpy(m->displaced, m->vals + slot * m->val_size, (size_t)m->val_size);
        *displaced_out = m->displaced;
    } else if (prev_state == MAP_OCCUPIED) {
        rask_owned_release_all(m->vals + slot * m->val_size,
                               m->val_strs.offsets, m->val_strs.count);
    }
    if (prev_state == MAP_OCCUPIED) {
        // The key is already here, equal to the one handed in. Keep the stored
        // one and release the newcomer, which the caller gave to the map: two
        // equal strings are still two buffers, and copying over the stored key
        // left it to nobody (#1432). The caller's buffer is a spill slot it is
        // done with, so the release may write to it.
        rask_owned_release_all((char *)key, m->key_strs.offsets, m->key_strs.count);
    } else {
        memcpy(m->keys + slot * m->key_size, key, (size_t)m->key_size);
    }
    memcpy(m->vals + slot * m->val_size, val, (size_t)m->val_size);
    m->states[slot] = MAP_OCCUPIED;
    if (prev_state == MAP_TOMBSTONE) m->tombstones--;
    if (prev_state != MAP_OCCUPIED) m->len++;
    return (prev_state == MAP_OCCUPIED) ? 1 : 0;
}

// Returns 0 if inserted new, 1 if updated existing. Used where the caller
// discards the answer — `m[k] = v`, rehashing, cloning, the runtime's own maps.
int64_t rask_map_insert(RaskMap *m, const void *key, const void *val) {
    int64_t r = map_insert_impl(m, key, val, NULL);
    if (map_links_inline(m)) rask_link_register_entry_fields(m, val);
    if (r == 0) map_register_key(m, key);
    return r;
}

int64_t rask_map_holds_struct_links(RaskMap *m) {
    if (!m) return 0;
    if (!m->links) {
        m->links = 1;
        for (int64_t i = 0; m->val_strs.offsets && i < m->val_strs.count; i++) {
            uint32_t kind = (uint32_t)m->val_strs.offsets[i] >> RASK_OWNED_KIND_SHIFT;
            if (kind == RASK_OWNED_LINK || kind == RASK_OWNED_REQUIRED_LINK) {
                m->links = 2;
            }
        }
    }
    return m->links == 2;
}

const RaskElemStrs *rask_map_val_strs(const RaskMap *m) {
    return &m->val_strs;
}

// The entries, walked as the map leaves for another task: with `sever`, every
// rack they hold is cut loose (mem.racks/RK24); either way a closure among
// them that may not cross is refused.
void rask_map_crossing(RaskMap *m, int sever) {
    if (!m || !m->states) return;
    void (*walk)(char *, const int32_t *, int64_t) =
        sever ? rask_owned_sever_all : rask_owned_refuse_crossing;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] != MAP_OCCUPIED) continue;
        walk(m->keys + i * m->key_size, m->key_strs.offsets, m->key_strs.count);
        walk(m->vals + i * m->val_size, m->val_strs.offsets, m->val_strs.count);
    }
}

void rask_map_each_value(RaskMap *m, void (*fn)(char *value, void *ctx), void *ctx) {
    if (!m) return;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) fn(m->vals + i * m->val_size, ctx);
    }
}

// The keys in place, for reading.
void rask_map_each_key(RaskMap *m, void (*fn)(char *key, void *ctx), void *ctx) {
    if (!m) return;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) fn(m->keys + i * m->key_size, ctx);
    }
}

// Rewrite each link in each key in place, then place every entry again, since
// a rewritten key can hash elsewhere. `fn` must keep distinct keys distinct.
// `Rack.snapshot()` uses it: the copy compacts a rack with holes, so a link
// key re-pointed at the copy can land in another slot and so another bucket.
void rask_map_rekey_links(RaskMap *m, RaskLinkSlotFn fn, void *ctx) {
    if (!m || m->len == 0 || m->key_links == 0) return;
    map_check_no_borrows(m, "rekey");
    rask_map_each_key_link(m, fn, ctx);
    map_reseat(m, m->cap);
}

// `Map.insert` is declared `-> V?`, so this is what it calls: a pointer to the
// displaced value, or NULL if the key was fresh. Same NULL-is-none shape as
// `rask_map_take`, so codegen adapts it with `RetAdapt::DerefOption`.
void *rask_map_insert_displaced(RaskMap *m, const void *key, const void *val) {
    void *old = NULL;
    int64_t r = map_insert_impl(m, key, val, &old);
    if (map_links_inline(m)) rask_link_register_entry_fields(m, val);
    if (r == 0) map_register_key(m, key);
    return old;
}

void *rask_map_get(const RaskMap *m, const void *key) {
    if (!m || m->len == 0) return NULL;

    uint64_t h = map_bucket_hash(m, key);
    int64_t idx = (int64_t)(h % (uint64_t)m->cap);

    for (int64_t i = 0; i < m->cap; i++) {
        int64_t slot = (idx + i) % m->cap;
        uint8_t state = m->states[slot];

        if (state == MAP_EMPTY) return NULL;
        if (state == MAP_TOMBSTONE) continue;
        if (m->eq_fn(m->keys + slot * m->key_size, key, m->key_size)) {
            return m->vals + slot * m->val_size;
        }
    }
    return NULL;
}

void *rask_map_get_unwrap(const RaskMap *m, const void *key) {
    void *result = rask_map_get(m, key);
    if (!result) {
        // Named a method Rask doesn't have — the stdlib's Map has `get`
        // returning `V?`, and `m[k]` is what the user wrote to get here.
        rask_panic("key not found in map");
    }
    return result;
}

// Remove and hand back the value. `Map.remove` is declared `-> Option<V>`, so
// the caller needs the value, not just whether something was there. The slot is
// tombstoned but its bytes are left alone, so the returned pointer stays good
// until the map is next written — the same window `rask_map_get`'s callers
// already copy within.
void *rask_map_take(RaskMap *m, const void *key) {
    map_check_no_borrows(m, "remove");
    if (!m || m->len == 0) return NULL;

    uint64_t h = map_bucket_hash(m, key);
    int64_t idx = (int64_t)(h % (uint64_t)m->cap);

    for (int64_t i = 0; i < m->cap; i++) {
        int64_t slot = (idx + i) % m->cap;
        uint8_t state = m->states[slot];

        if (state == MAP_EMPTY) return NULL;
        if (state == MAP_TOMBSTONE) continue;
        if (m->eq_fn(m->keys + slot * m->key_size, key, m->key_size)) {
            m->states[slot] = MAP_TOMBSTONE;
            m->len--;
            m->tombstones++;
            // The value leaves with its links; the map's records on their
            // nodes count one entry fewer (#1818). Counted while the key is
            // still whole: a vector inside it is read for its links.
            if (m->link_edges) {
                rask_link_entry_gone(m, m->keys + slot * m->key_size,
                                     m->vals + slot * m->val_size);
            }
            // The value goes to the caller. The key the map stored is nobody's
            // once the entry is gone, and the caller's own `key` is a separate
            // buffer that stays theirs (#1873).
            rask_owned_release_all(m->keys + slot * m->key_size,
                                   m->key_strs.offsets, m->key_strs.count);
            return m->vals + slot * m->val_size;
        }
    }
    return NULL;
}

int64_t rask_map_remove(RaskMap *m, const void *key) {
    return rask_map_take(m, key) != NULL ? 0 : -1;
}

int64_t rask_map_contains(const RaskMap *m, const void *key) {
    return rask_map_get(m, key) != NULL;
}

int64_t rask_map_is_empty(const RaskMap *m) {
    return (!m || m->len == 0) ? 1 : 0;
}

void rask_map_clear(RaskMap *m) {
    map_check_no_borrows(m, "clear");
    if (!m) return;
    // What the entries own goes back first; resetting the states leaves no way
    // to find them (#1828).
    int has_key = m->key_strs.offsets && m->key_strs.count > 0;
    int has_val = m->val_strs.offsets && m->val_strs.count > 0;
    int has_links = m->link_edges != NULL;
    if (has_key || has_val || has_links) {
        for (int64_t i = 0; i < m->cap; i++) {
            if (m->states[i] != MAP_OCCUPIED) continue;
            // Out of the map before its links are counted back, so a check
            // of what the map still names doesn't find the leaving entry.
            if (has_links) {
                m->states[i] = MAP_EMPTY;
                rask_link_entry_gone(m, m->keys + i * m->key_size, m->vals + i * m->val_size);
            }
            if (has_key) {
                rask_owned_release_all(m->keys + i * m->key_size,
                                       m->key_strs.offsets, m->key_strs.count);
            }
            if (has_val) {
                rask_owned_release_all(m->vals + i * m->val_size,
                                       m->val_strs.offsets, m->val_strs.count);
            }
        }
    }
    memset(m->states, MAP_EMPTY, (size_t)m->cap);
    m->len = 0;
    m->tombstones = 0;
}

RaskVec *rask_map_keys(const RaskMap *m) {
    RaskVec *v = rask_vec_new(m ? m->key_size : 8,
                              m ? m->key_strs.offsets : NULL,
                              m ? m->key_strs.count : 0,
                              m ? m->key_strs.align : 0);
    if (!m) return v;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) {
            rask_vec_push(v, m->keys + i * m->key_size);
        }
    }
    rask_vec_retain_all(v);
    return v;
}

RaskVec *rask_map_values(const RaskMap *m) {
    RaskVec *v = rask_vec_new(m ? m->val_size : 8,
                              m ? m->val_strs.offsets : NULL,
                              m ? m->val_strs.count : 0,
                              m ? m->val_strs.align : 0);
    if (!m) return v;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) {
            rask_vec_push(v, m->vals + i * m->val_size);
        }
    }
    rask_vec_retain_all(v);
    return v;
}

// The entries as a Vec of `(key, value)` tuples. Where the value sits and how
// big an entry is are the caller's: a tuple puts each field at its own
// alignment, which the runtime can't see from the sizes. Putting the value at
// the next eight-byte boundary read every value of a `Map<i32, i32>` four
// bytes early.
RaskVec *rask_map_entries(const RaskMap *m, int64_t voff, int64_t stride) {
    if (!m) return rask_vec_new(stride, NULL, 0, 0);
    // Where the pair's strings land. The two shapes worth a static map are the
    // ones programs actually iterate: a string key with a string value, and a
    // string key with anything else. Any other arrangement would need an
    // offsets array with the vector's own lifetime, so it gets none — and is
    // exactly the case #1035 tracks.
    const int32_t *pair_offs = NULL;
    int64_t n_pair_offs = 0;
    int key_is_str = m->key_strs.count == 1 && m->key_strs.offsets
                     && m->key_strs.offsets[0] == 0;
    int val_is_str = m->val_strs.count == 1 && m->val_strs.offsets
                     && m->val_strs.offsets[0] == 0;
    if (key_is_str && val_is_str && voff == 16) {
        pair_offs = rask_elem_strs_pair;
        n_pair_offs = 2;
    } else if (key_is_str) {
        pair_offs = rask_elem_strs_one;
        n_pair_offs = 1;
    }
    int64_t pair_align = m->key_strs.align > m->val_strs.align
        ? m->key_strs.align : m->val_strs.align;
    RaskVec *v = rask_vec_with_capacity(stride, m->len, pair_offs, n_pair_offs, pair_align);
    char *pair = (char *)rask_alloc(stride);
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) {
            memset(pair, 0, (size_t)stride);
            memcpy(pair, m->keys + i * m->key_size, (size_t)m->key_size);
            memcpy(pair + voff, m->vals + i * m->val_size, (size_t)m->val_size);
            rask_vec_push(v, pair);
        }
    }
    rask_free(pair);
    rask_vec_retain_all(v);
    return v;
}

// `Map.from(pairs)` on an array held somewhere: insert a copy of each
// `(key, value)` tuple, laid out as `rask_map_entries` lays one out. The array
// keeps its own, so each entry takes references of its own first. A repeated key keeps the later value and releases the earlier.
void rask_map_insert_pairs(RaskMap *m, const char *pairs, int64_t count,
                           int64_t voff, int64_t stride) {
    if (!m || !pairs) return;
    char *key_copy = (char *)rask_alloc(m->key_size);
    char *val_copy = (char *)rask_alloc(m->val_size);
    for (int64_t i = 0; i < count; i++) {
        const char *pair = pairs + i * stride;
        memcpy(key_copy, pair, (size_t)m->key_size);
        memcpy(val_copy, pair + voff, (size_t)m->val_size);
        map_retain_entry(m, key_copy, val_copy);
        rask_map_insert(m, key_copy, val_copy);
    }
    rask_realloc(key_copy, m->key_size, 0);
    rask_realloc(val_copy, m->val_size, 0);
}

// `m.take_all()`: every entry moved out into a Vec of `(key, value)` tuples,
// laid out as `rask_map_entries` lays one out, and the map left empty with its
// table. A move, so nothing is retained on the way out or released on the way
// in — what the map held now belongs to the Vec, whose element map lowering
// works out from the tuple's type (unlike `entries`, which only borrows and
// can get by on a guess).
RaskVec *rask_map_take_all(RaskMap *m, int64_t voff, int64_t stride,
                           const int32_t *pair_offs, int64_t n_pair_offs,
                           int64_t pair_align) {
    if (!m) return rask_vec_new(stride, pair_offs, n_pair_offs, pair_align);
    map_check_no_borrows(m, "take_all");
    RaskVec *v = rask_vec_with_capacity(stride, m->len, pair_offs, n_pair_offs, pair_align);
    char *pair = (char *)rask_alloc(stride);
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) {
            // A vector inside the key is the caller's again, so it keeps its
            // own links in step from here on.
            each_key_vec(m, m->keys + i * m->key_size, key_vec_handed_back);
            memset(pair, 0, (size_t)stride);
            memcpy(pair, m->keys + i * m->key_size, (size_t)m->key_size);
            memcpy(pair + voff, m->vals + i * m->val_size, (size_t)m->val_size);
            rask_vec_push(v, pair);
        }
        m->states[i] = MAP_EMPTY;
    }
    rask_free(pair);
    m->len = 0;
    m->tombstones = 0;
    // Empty now, so it names nothing.
    if (m->link_edges) rask_link_holder_died(&m->link_edges);
    return v;
}

// Slot for slot, under the source's seed, so no key is hashed again. Hashing
// a key can run its own Rask `hash` or `eq`, and that code can clone and drop
// values while a clone's work list still has to visit them.
RaskMap *rask_map_clone(const RaskMap *m) {
    if (!m) return rask_map_new(8, 8, NULL, 0, 0, NULL, 0, 0);
    RaskMap *dst = map_new(m->key_size, m->val_size, m->hash_fn, m->eq_fn, m->cap,
                           m->key_strs, m->val_strs);
    dst->seed = m->seed;
    memcpy(dst->states, m->states, (size_t)m->cap);
    memcpy(dst->keys, m->keys, (size_t)rask_safe_mul(m->cap, m->key_size));
    memcpy(dst->vals, m->vals, (size_t)rask_safe_mul(m->cap, m->val_size));
    dst->len = m->len;
    dst->tombstones = m->tombstones;
    // The entries name what the source's do until the work list gives each
    // one references of its own. Nothing reads `dst` before that: the drain
    // finishes inside the outermost clone.
    rask_clone_contents(RASK_CLONE_MAP, dst);
    return dst;
}

// Drop every entry `drop` picks by its key or value: one naming a deleted node
// (mem.racks/RK3), or one naming another rack when a rack moves to another
// task (RK24).
//
// An entry dropped while a loop walks a snapshot of the map: each walk marks
// it gone, and its key and value wait in the grave for the last walk to end.
static void map_bury(RaskMap *m, int64_t slot, char *key, char *value) {
    for (RaskMapWalk *w = m->walks; w; w = w->prev) {
        int64_t lo = 0, hi = w->len;
        while (lo < hi) {
            int64_t mid = lo + (hi - lo) / 2;
            if (w->slots[mid] < slot) lo = mid + 1; else hi = mid;
        }
        if (lo < w->len && w->slots[lo] == slot) w->gone[lo] = 1;
    }
    // The key is no map's now but the loop still reads it, so its vectors
    // keep their own links again: the delete under way removes the node from
    // them as it would from any vector.
    each_key_vec(m, key, key_vec_handed_back);
    int64_t entry = m->key_size + m->val_size;
    if (m->grave_len == m->grave_cap) {
        int64_t cap = m->grave_cap ? m->grave_cap * 2 : 4;
        m->grave = (char *)rask_realloc(m->grave, rask_safe_mul(m->grave_cap, entry),
                                        rask_safe_mul(cap, entry));
        m->grave_cap = cap;
    }
    char *at = m->grave + m->grave_len * entry;
    memcpy(at, key, (size_t)m->key_size);
    memcpy(at + m->key_size, value, (size_t)m->val_size);
    m->grave_len++;
}

// `for entry in m` over a map whose entries a delete can drop: opened once the
// snapshot is taken, so slot order here is snapshot order.
RaskMapWalk *rask_map_walk_open(RaskMap *m) {
    RaskMapWalk *w = (RaskMapWalk *)rask_alloc(sizeof(RaskMapWalk));
    *w = (RaskMapWalk){ .prev = NULL, .map = m };
    if (!m) return w;
    int64_t n = m->len > 0 ? m->len : 1;
    w->slots = (int64_t *)rask_alloc(rask_safe_mul(n, (int64_t)sizeof(int64_t)));
    w->gone = (uint8_t *)rask_alloc(n);
    memset(w->gone, 0, (size_t)n);
    for (int64_t i = 0; m->states && i < m->cap; i++) {
        if (m->states[i] == MAP_OCCUPIED) w->slots[w->len++] = i;
    }
    w->prev = m->walks;
    m->walks = w;
    return w;
}

// Whether the snapshot's entry `i` was dropped since the walk began.
int64_t rask_map_walk_gone(RaskMapWalk *w, int64_t i) {
    return w->map && i >= 0 && i < w->len && w->gone[i];
}

void rask_map_walk_close(RaskMapWalk *w) {
    RaskMap *m = w->map;
    if (m) {
        for (RaskMapWalk **p = &m->walks; *p; p = &(*p)->prev) {
            if (*p == w) { *p = w->prev; break; }
        }
        if (!m->walks && m->grave_len > 0) {
            int64_t entry = m->key_size + m->val_size;
            for (int64_t i = 0; i < m->grave_len; i++) {
                char *at = m->grave + i * entry;
                rask_owned_release_all(at, m->key_strs.offsets, m->key_strs.count);
                rask_owned_release_all(at + m->key_size, m->val_strs.offsets, m->val_strs.count);
            }
            m->grave_len = 0;
        }
        rask_free(w->slots);
        rask_free(w->gone);
        if (!m->walks && m->freed_in_walk) rask_map_free(m);
    }
    rask_free(w);
}

// The index-maintenance move a database makes when a row goes away — the entry
// leaves, it does not become a `none` under a live key. The key goes with it,
// so what it owns is released.
int64_t rask_map_drop_where(RaskMap *m, int (*drop)(char *key, char *value, void *ctx), void *ctx) {
    map_check_no_borrows(m, "drop_where");
    if (!m || !m->states) return 0;
    int64_t dropped = 0;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] != MAP_OCCUPIED) continue;
        char *key = m->keys + i * m->key_size;
        char *value = m->vals + i * m->val_size;
        if (!drop(key, value, ctx)) continue;
        // Out of the map before its links are counted back, as in `clear`.
        m->states[i] = MAP_TOMBSTONE;
        m->len--;
        m->tombstones++;
        if (m->link_edges) rask_link_entry_gone(m, key, value);
        if (m->walks) {
            map_bury(m, i, key, value);
        } else {
            rask_owned_release_all(key, m->key_strs.offsets, m->key_strs.count);
            rask_owned_release_all(value, m->val_strs.offsets, m->val_strs.count);
        }
        dropped++;
    }
    return dropped;
}

// Rewrite every value in place through `f`. For `Rack.snapshot()`, where a
// `Map<K, Link<T>>` field's values have to be re-pointed at the copied nodes:
// the values live in the map's own storage, which the caller can't reach.
void rask_map_map_values_ptr(RaskMap *m, void *(*f)(void *value, void *ctx), void *ctx) {
    map_check_no_borrows(m, "map_values_ptr");
    if (!m || m->val_size != (int64_t)sizeof(void *)) return;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->states[i] != MAP_OCCUPIED) continue;
        void *v;
        memcpy(&v, m->vals + i * m->val_size, sizeof(v));
        void *next = f(v, ctx);
        memcpy(m->vals + i * m->val_size, &next, sizeof(next));
    }
}
