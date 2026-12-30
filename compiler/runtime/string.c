// SPDX-License-Identifier: (MIT OR Apache-2.0)

// String — 16-byte tagged union with small string optimization (SSO).
//
// SSO mode (MSB of byte 15 = 0):
//   [data: u8[15]][remaining: u8]   remaining = 15 - len
//   Unused data bytes zeroed → always null-terminated.
//
// Heap mode (MSB of byte 15 = 1):
//   [header_ptr: *u8 (8B)][tagged_len: u64 (8B)]
//   Header: { atomic_u32 refcount, u32 reserved, u64 capacity, u8 data[] }
//   Single contiguous allocation.
//
//   Bit 62 of tagged_len says whether the value starts partway in.
//   Clear: the value is its whole buffer, tagged_len = len | HEAP (62-bit
//   len), and the data is NUL-terminated, which the C surface
//   (`rask_string_ptr`) relies on.
//   Set: a view. It shares its source's buffer and holds a count on it
//   (std.strings/V1); tagged_len = len | start << 31 | START | HEAP, 31 bits
//   each, and nothing terminates it.
//
// `bytes` is the same value without the UTF-8 rule, so everything here that
// doesn't look at characters serves both.
//
// Refcounting only applies to heap mode. SSO strings have no refcount.
// Sentinel refcount (UINT32_MAX) marks static literals — never freed.

#include "rask_runtime.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <math.h>
#include <unistd.h>
#include <errno.h>
#include <stdatomic.h>

// Live heap string buffers. `RASK_LEAK_CHECK=1` makes a program that still
// holds any at exit fail loudly instead of quietly handing them to the OS —
// which is what "Rask is leak free" has to mean if it is to mean anything.
//
// Declared `_Atomic`, so it's touched with the C11 functions, not the
// `__atomic_*` builtins the refcounts below use. Those builtins want a plain
// object; gcc lets the mix through and clang rejects it outright.
static _Atomic int64_t rask_string_live_buffers = 0;

int rask_leak_check_enabled = 0;

#define RASK_HEAP_FLAG   ((uint64_t)1 << RASK_STRING_HEAP_BIT)
#define STR_START_FLAG   ((uint64_t)1 << RASK_STRING_START_BIT)
#define STR_WHOLE_MAX    (STR_START_FLAG - 1)
#define STR_PART_BITS    31
#define STR_PART_MAX     (((uint64_t)1 << STR_PART_BITS) - 1)
#define STR_HEADER       RASK_STRING_HEADER_SIZE
#define RASK_RC_SENTINEL UINT32_MAX

// The count, read on its own. A string shared between tasks has its count
// changed by atomic adds on other threads, so a plain read of it is a data
// race even when all it asks is "is this a literal" — the sentinel never
// changes, which is why relaxed is enough.
static inline uint32_t rc_load(const uint32_t *rc) {
    return __atomic_load_n(rc, __ATOMIC_RELAXED);
}

// ─── Inline helpers ─────────────────────────────────────────

static inline int str_is_heap(const RaskStr *s) {
    return (s->raw[15] & 0x80) != 0;
}

static inline int64_t str_len(const RaskStr *s) {
    if (str_is_heap(s)) {
        uint64_t t = s->heap.tagged_len & ~RASK_HEAP_FLAG;
        return (int64_t)((t & STR_START_FLAG) ? (t & STR_PART_MAX) : t);
    }
    return 15 - (int64_t)s->sso.remaining;
}

/// Where a heap value's bytes begin in its buffer: 0 for a whole buffer, the
/// range's start for a view.
static inline uint64_t str_start(const RaskStr *s) {
    uint64_t t = s->heap.tagged_len;
    return (t & STR_START_FLAG) ? (t >> STR_PART_BITS) & STR_PART_MAX : 0;
}

/// A heap value that is its whole buffer: NUL-terminated, may grow in place.
static inline int str_is_whole(const RaskStr *s) {
    return (s->heap.tagged_len & STR_START_FLAG) == 0;
}

static inline uint64_t str_tag_whole(int64_t len) {
    return (uint64_t)len | RASK_HEAP_FLAG;
}

/// A view's word. A range past what 31 bits hold panics: copying it instead
/// would hide an O(n) allocation behind `.view()`.
static inline uint64_t str_tag_view(uint64_t start, int64_t len) {
    if (start > STR_PART_MAX || (uint64_t)len > STR_PART_MAX) {
        rask_panic_fmt(
            "a view of bytes %llu..%llu is past the 2 GiB a view can reach - "
            "`.to_bytes()` or `.to_string()` copies the range out instead",
            (unsigned long long)start, (unsigned long long)(start + (uint64_t)len));
    }
    return (uint64_t)len | (start << STR_PART_BITS) | STR_START_FLAG | RASK_HEAP_FLAG;
}

// Heap header: [refcount: u32][reserved: u32][capacity: u64][data: u8[cap+1]]
static inline uint8_t *hdr_data(uint8_t *header) {
    return header + STR_HEADER;
}

static inline uint64_t hdr_cap(const uint8_t *header) {
    return *(const uint64_t *)(header + 8);
}

static inline void hdr_set_cap(uint8_t *header, uint64_t cap) {
    *(uint64_t *)(header + 8) = cap;
}

static inline size_t hdr_alloc_size(uint64_t cap) {
    return STR_HEADER + (size_t)cap + 1;
}

static inline const char *str_data(const RaskStr *s) {
    if (str_is_heap(s))
        return (const char *)(hdr_data(s->heap.header) + str_start(s));
    return (const char *)s->sso.data;
}

static inline uint32_t *heap_rc(const RaskStr *s) {
    return (uint32_t *)s->heap.header;
}

static inline uint64_t heap_cap(const RaskStr *s) {
    return hdr_cap(s->heap.header);
}

// ─── Constructors ───────────────────────────────────────────

static void str_make_sso(RaskStr *out, const char *data, int64_t len) {
    memset(out->raw, 0, 16);
    if (len > 0) memcpy(out->sso.data, data, (size_t)len);
    out->sso.remaining = (uint8_t)(15 - len);
}

/// One place to allocate a header, so one place counts them. The count
/// starts at one.
static uint8_t *str_alloc_header(int64_t cap) {
    if ((uint64_t)cap > STR_WHOLE_MAX) rask_panic("string or bytes longer than 2^62 bytes");
    uint8_t *header = (uint8_t *)rask_alloc((int64_t)hdr_alloc_size((uint64_t)cap));
    atomic_fetch_add_explicit(&rask_string_live_buffers, 1, memory_order_relaxed);
    *(uint32_t *)header = 1;
    *(uint32_t *)(header + 4) = 0;
    hdr_set_cap(header, (uint64_t)cap);
    return header;
}

/// The other half of `str_alloc_header`, for a buffer whose count is gone.
static void str_release_header(uint8_t *header) {
    atomic_fetch_sub_explicit(&rask_string_live_buffers, 1, memory_order_relaxed);
    rask_realloc(header, (int64_t)hdr_alloc_size(hdr_cap(header)), 0);
}

static void str_make_heap(RaskStr *out, const char *data, int64_t len) {
    uint8_t *header = str_alloc_header(len);
    if (len > 0) memcpy(hdr_data(header), data, (size_t)len);
    hdr_data(header)[len] = '\0';
    out->heap.header = header;
    out->heap.tagged_len = str_tag_whole(len);
}

static void str_make(RaskStr *out, const char *data, int64_t len) {
    if (len <= RASK_SSO_MAX)
        str_make_sso(out, data, len);
    else
        str_make_heap(out, data, len);
}

void rask_string_new(RaskStr *out) {
    str_make_sso(out, NULL, 0);
}

void rask_string_from(RaskStr *out, const char *cstr) {
    if (!cstr) { rask_string_new(out); return; }
    int64_t len = (int64_t)strlen(cstr);
    str_make(out, cstr, len);
}

void rask_string_from_bytes(RaskStr *out, const char *data, int64_t len) {
    if (!data || len <= 0) { rask_string_new(out); return; }
    str_make(out, data, len);
}

// ─── RC operations ──────────────────────────────────────────

// `RASK_STRING_DEBUG=1` turns a wrong refcount into a message instead of a
// silent wrong answer.
//
// Getting string ownership wrong reads as data corruption several steps later:
// the buffer is freed, malloc hands the same bytes to the next allocation, and
// what comes out is the *other* value. That's most of a day of bisecting, every
// time. Under this flag a buffer that reaches zero is filled with 0xDE and its
// refcount is set to a poison word, and the allocation is deliberately kept —
// so the next touch of the same header lands on the poison and says so, naming
// the operation, instead of landing on whatever moved in.
//
// It leaks by construction. That's the point: the process is meant to die on
// the first mistake, not to survive.
#define RASK_RC_POISON ((uint32_t)0xDEADBEEF)

int rask_string_debug_enabled = 0;

static void rc_poison_check(const uint32_t *rc, const char *op) {
    if (rc_load(rc) != RASK_RC_POISON) return;
    fprintf(stderr,
            "rask: string %s on a buffer that was already released\n"
            "  the last reference was dropped and something still points at it\n",
            op);
    fflush(stderr);
    abort();
}

void rask_string_free(const RaskStr *s) {
    if (!str_is_heap(s)) return;
    uint32_t *rc = heap_rc(s);
    if (rc_load(rc) == RASK_RC_SENTINEL) return;
    if (__builtin_expect(rask_string_debug_enabled, 0)) {
        rc_poison_check(rc, "release");
    }
    if (__atomic_sub_fetch(rc, 1, __ATOMIC_ACQ_REL) == 0) {
        if (__builtin_expect(rask_string_debug_enabled, 0)) {
            atomic_fetch_sub_explicit(&rask_string_live_buffers, 1, memory_order_relaxed);
            memset(hdr_data(s->heap.header), 0xDE, (size_t)heap_cap(s) + 1);
            *rc = RASK_RC_POISON;
            return;
        }
        str_release_header(s->heap.header);
    }
}

/// Everything this program allocated and never gave back.
///
/// Called at the end of `main`. Handing memory to the OS on exit is not the
/// same as not leaking: a long-running program never gets there, and a leak
/// that only shows up under load is the expensive kind to find.
///
/// The count is every `rask_alloc` the runtime made, not just strings — so a
/// `Vec` handle, a data array, a closure box and a trait object are all in it.
/// A clean program ends at exactly zero, which is what makes this usable as a
/// gate rather than a threshold: the runtime itself holds nothing at exit.
///
/// The string tally comes out alongside when it's nonzero, because a leaked
/// refcount is a different bug from a leaked allocation and it saves a bisect
/// to know which one this is.
void rask_leak_check(void) {
    if (!rask_leak_check_enabled) return;

    // The two debugging modes don't compose. `RASK_STRING_DEBUG` keeps every
    // released buffer on purpose so a later touch of it can be caught, which
    // makes every correct release look like a leak. Say so rather than
    // reporting thousands of phantoms.
    if (rask_string_debug_enabled) {
        fprintf(stderr,
                "rask: RASK_LEAK_CHECK is off — RASK_STRING_DEBUG keeps released\n"
                "  buffers on purpose, so the two can't be used together. Run them\n"
                "  one at a time.\n");
        fflush(stderr);
        return;
    }

    // An allocator keeping its own books counts exactly, bytes included, and
    // only its own blocks: under the interpreter the stats also hold what the
    // compiler allocated before the program started.
    int64_t live_allocs = 0, live_bytes = 0;
    int exact = rask_allocator_live(&live_allocs, &live_bytes);
    // Otherwise the allocation count is the verdict, not the byte total. `rask_free`
    // isn't told the size of what it releases, so `bytes_freed` undercounts
    // every free that goes through it — a program that gave everything back
    // still reported "32 bytes never released, in 0 allocations". The count is
    // exact on both sides, so a clean program ends at exactly zero live
    // allocations, and that is what makes this a gate rather than a threshold.
    if (!exact) {
        RaskAllocStats st;
        rask_alloc_stats(&st);
        live_allocs = st.alloc_count - st.free_count;
        live_bytes = st.bytes_allocated - st.bytes_freed;
    }
    if (live_allocs <= 0) return;

    // `_exit` below skips stdio's flush, and to a pipe stdout is fully
    // buffered: a leaking program's whole output vanished, leaving only the
    // report to debug from.
    fflush(stdout);

    int64_t live_strings = atomic_load_explicit(&rask_string_live_buffers, memory_order_acquire);
    fprintf(stderr,
            "rask: %lld allocation%s never released (%lld bytes%s)\n",
            (long long)live_allocs,
            live_allocs == 1 ? "" : "s",
            (long long)live_bytes,
            exact ? "" : ", undercounted");
    // The string counter is process-wide like the stats, so it is only told
    // when the stats are the source; an exact allocator names every block's
    // line instead.
    if (!exact && live_strings > 0) {
        fprintf(stderr, "  %lld of them %s a heap string still holding a reference\n",
                (long long)live_strings, live_strings == 1 ? "is" : "are");
    }
    // `RASK_LEAK_TRACE=1` adds where they came from; without it, a hint that
    // the question is answerable.
    rask_leak_trace_report();
    fflush(stderr);
    _exit(97);
}

void rask_string_clone(const RaskStr *s) {
    if (!str_is_heap(s)) return;
    uint32_t *rc = heap_rc(s);
    if (rc_load(rc) == RASK_RC_SENTINEL) return;
    if (__builtin_expect(rask_string_debug_enabled, 0)) {
        rc_poison_check(rc, "retain");
    }
    __atomic_add_fetch(rc, 1, __ATOMIC_RELAXED);
}

// ─── Accessors ──────────────────────────────────────────────

int64_t rask_string_len(const RaskStr *s) {
    return str_len(s);
}

const char *rask_string_ptr(const RaskStr *s) {
    return str_data(s);
}

// mem.unsafe/PT7, for a pointer from `s.as_ptr()`. The buffer is
// NUL-terminated, so a read may reach the terminator; a write may not.
int64_t rask_ptr_in_str(int64_t p, const RaskStr *s, int64_t access, int64_t write) {
    int64_t off = p - (int64_t)(intptr_t)str_data(s);
    int64_t end = str_len(s) + (write ? 0 : 1);
    return off >= 0 && off + access <= end;
}

int64_t rask_string_is_empty(const RaskStr *s) {
    return str_len(s) == 0 ? 1 : 0;
}

// FNV-1a over the contents, matching what string-keyed maps hash with — a
// string and the same string used as a Map key must agree.
int64_t rask_string_hash(const RaskStr *s) {
    return (int64_t)rask_hash_string_key(s, 0);
}

// ─── Equality and comparison ────────────────────────────────

int64_t rask_string_eq(const RaskStr *a, const RaskStr *b) {
    int64_t alen = str_len(a);
    int64_t blen = str_len(b);
    if (alen != blen) return 0;
    if (alen == 0) return 1;
    return memcmp(str_data(a), str_data(b), (size_t)alen) == 0;
}

int64_t rask_string_compare(const RaskStr *a, const RaskStr *b) {
    const char *ad = str_data(a);
    int64_t alen = str_len(a);
    const char *bd = str_data(b);
    int64_t blen = str_len(b);
    int64_t min_len = alen < blen ? alen : blen;
    int cmp = memcmp(ad, bd, (size_t)min_len);
    if (cmp != 0) return cmp < 0 ? -1 : 1;
    if (alen < blen) return -1;
    if (alen > blen) return 1;
    return 0;
}

int64_t rask_string_lt(const RaskStr *a, const RaskStr *b) {
    return rask_string_compare(a, b) < 0;
}
int64_t rask_string_gt(const RaskStr *a, const RaskStr *b) {
    return rask_string_compare(a, b) > 0;
}
int64_t rask_string_le(const RaskStr *a, const RaskStr *b) {
    return rask_string_compare(a, b) <= 0;
}
int64_t rask_string_ge(const RaskStr *a, const RaskStr *b) {
    return rask_string_compare(a, b) >= 0;
}

// ─── Read-only operations ───────────────────────────────────

// The byte, or -1 past the end: `byte_at` answers `u8?`, and a negative
// return is its `none`. Answering 0 there made every miss `some(0)`.
int64_t rask_string_byte_at(const RaskStr *s, int64_t pos) {
    int64_t len = str_len(s);
    if (pos < 0 || pos >= len) return -1;
    return (int64_t)(uint8_t)str_data(s)[pos];
}


int64_t rask_string_contains(const RaskStr *haystack, const RaskStr *needle) {
    int64_t hlen = str_len(haystack);
    int64_t nlen = str_len(needle);
    if (nlen == 0) return 1;
    if (nlen > hlen) return 0;
    const char *h = str_data(haystack);
    const char *n = str_data(needle);
    for (int64_t i = 0; i <= hlen - nlen; i++) {
        if (memcmp(h + i, n, (size_t)nlen) == 0) return 1;
    }
    return 0;
}

int64_t rask_string_starts_with(const RaskStr *s, const RaskStr *prefix) {
    int64_t slen = str_len(s);
    int64_t plen = str_len(prefix);
    if (plen == 0) return 1;
    if (slen < plen) return 0;
    return memcmp(str_data(s), str_data(prefix), (size_t)plen) == 0 ? 1 : 0;
}

int64_t rask_string_ends_with(const RaskStr *s, const RaskStr *suffix) {
    int64_t slen = str_len(s);
    int64_t xlen = str_len(suffix);
    if (xlen == 0) return 1;
    if (slen < xlen) return 0;
    return memcmp(str_data(s) + slen - xlen, str_data(suffix), (size_t)xlen) == 0 ? 1 : 0;
}

int64_t rask_string_find(const RaskStr *haystack, const RaskStr *needle) {
    int64_t hlen = str_len(haystack);
    int64_t nlen = str_len(needle);
    if (nlen == 0) return 0;
    if (nlen > hlen) return -1;
    const char *h = str_data(haystack);
    const char *n = str_data(needle);
    for (int64_t i = 0; i <= hlen - nlen; i++) {
        if (memcmp(h + i, n, (size_t)nlen) == 0) return i;
    }
    return -1;
}

int64_t rask_string_rfind(const RaskStr *haystack, const RaskStr *needle) {
    int64_t hlen = str_len(haystack);
    int64_t nlen = str_len(needle);
    if (nlen == 0) return hlen;
    if (nlen > hlen) return -1;
    const char *h = str_data(haystack);
    const char *n = str_data(needle);
    for (int64_t i = hlen - nlen; i >= 0; i--) {
        if (memcmp(h + i, n, (size_t)nlen) == 0) return i;
    }
    return -1;
}

int64_t rask_string_parse_int(const RaskStr *s) {
    if (str_len(s) == 0) return 0;
    return (int64_t)atoll(str_data(s));
}

double rask_string_parse_float(const RaskStr *s) {
    if (str_len(s) == 0) return 0.0;
    return atof(str_data(s));
}

// A NUL-terminated copy of a RaskStr for strtod, which needs a terminator a
// length-counted string doesn't guarantee. Uses `buf` when it fits and the
// heap otherwise: a number can be long (`0.000…1`, zero-padded digits), and a
// fixed buffer called those out of range while the interpreter parsed them.
// Free the result with `parse_cstr_free(result, buf)`.
static char *parse_cstr(const char *d, int64_t len, char *buf, size_t cap) {
    char *out = (size_t)len < cap ? buf : (char *)malloc((size_t)len + 1);
    if (!out) rask_panic("out of memory");
    memcpy(out, d, (size_t)len);
    out[len] = '\0';
    return out;
}

static void parse_cstr_free(char *p, char *buf) {
    if (p != buf) free(p);
}

// The byte range a parse reads: the text with Unicode whitespace trimmed off
// both ends, as the interpreter's Rust `trim` does. Trimming only space, tab,
// newline and return rejected `"\u{b}5"` natively while the interpreter read 5.
static void parse_trim(const RaskStr *s, int64_t *start, int64_t *end) {
    int64_t len = str_len(s);
    *start = rask_string_trim_start_at(s, 0, len);
    *end = rask_string_trim_end_at(s, *start, len);
}

// Which `ParseError` a failed parse is, in stdlib/string.rk's variant order:
// 0 Empty, 1 Invalid, 2 OutOfRange.
//
// The rule is the interpreter's, so the two agree: trim, then an empty
// remainder is Empty, a remainder made only of digits and `+-.` is OutOfRange
// (it looked like a number and didn't fit), and anything else is Invalid.
static int64_t parse_error_tag(const RaskStr *s) {
    const char *d = str_data(s);
    int64_t i, j;
    parse_trim(s, &i, &j);
    if (j <= i) return 0;                  // Empty
    for (int64_t k = i; k < j; k++) {
        char c = d[k];
        int numeric = (c >= '0' && c <= '9') || c == '-' || c == '+' || c == '.';
        if (!numeric) return 1;            // Invalid
    }
    return 2;                              // OutOfRange
}

// The digits of an integer parse, read straight off the string, for every
// width. Rules: surrounding whitespace trimmed, one optional sign, at least
// one digit, nothing else, and the magnitude at most `limit`. The caller
// applies the sign and its own range.
//
// The 64-bit widths used `strtoll` on a copy in a 64-byte buffer, so a
// zero-padded `"000…001"` past 63 characters was "out of range" on native and
// 1 on the interpreter; and libc has no 128-bit `strtoll` at all. The
// magnitude is gathered unsigned, so a signed minimum, one past the maximum,
// fits before the sign goes on.
static int64_t parse_u128_magnitude(const RaskStr *s, RaskU128 limit,
                                    RaskU128 *mag, int *negative) {
    const char *d = str_data(s);
    int64_t i, len;
    parse_trim(s, &i, &len);
    *negative = 0;
    if (i < len && (d[i] == '+' || d[i] == '-')) { *negative = (d[i] == '-'); i++; }
    if (i == len) return 1 + parse_error_tag(s);
    RaskU128 v = 0;
    for (; i < len; i++) {
        if (d[i] < '0' || d[i] > '9') return 1 + parse_error_tag(s);
        unsigned digit = (unsigned)(d[i] - '0');
        if (v > (limit - digit) / 10) return 1 + parse_error_tag(s);
        v = v * 10 + digit;
    }
    *mag = v;
    return 0;
}

// Parsing with a failure signal. Writes the value through `out` and returns 0
// on success, or `1 + the ParseError tag` on failure. atoll/atof can't report
// anything, so "0" and "notanumber" were indistinguishable and every parse
// looked successful (#472).
//
// The tag rides in the status because the caller has nowhere else to get it:
// codegen wrote the Result's Err tag and left the `ParseError` payload slot
// untouched, so which failure the program matched on was whatever was on the
// stack — usually `Empty`, and on a stack that had been used, a tag no variant
// has, which reached the match's `unreachable` and killed the process with
// SIGILL. `examples/13_string_operations.rk` died there.
//
// Matches the interpreter: surrounding whitespace is trimmed, then the whole
// remaining string must be a number. Leading garbage, trailing garbage, an
// empty string and out-of-range all fail. This is the 64-bit signed parse the
// narrower widths build on; each of those checks its own range (#837).
int64_t rask_string_parse_int_into(const RaskStr *s, int64_t *out) {
    RaskU128 mag = 0;
    int negative = 0;
    int64_t status = parse_u128_magnitude(s, (RaskU128)INT64_MAX + 1, &mag, &negative);
    if (status != 0) return status;
    if (!negative && mag > (RaskU128)INT64_MAX) return 1 + parse_error_tag(s);
    *out = negative ? (int64_t)(0 - (uint64_t)mag) : (int64_t)mag;
    return 0;
}

// The unsigned targets: the whole of `u64`, and no sign but `+` (#837).
int64_t rask_string_parse_uint_into(const RaskStr *s, uint64_t *out) {
    RaskU128 mag = 0;
    int negative = 0;
    int64_t status = parse_u128_magnitude(s, (RaskU128)UINT64_MAX, &mag, &negative);
    if (status != 0) return status;
    if (negative) return 1 + parse_error_tag(s);
    *out = (uint64_t)mag;
    return 0;
}

// Per-width parses. Every integer width shared the 64-bit parse and the
// caller narrowed whatever came back, so `"70000".parse<u8>()` succeeded —
// native truncating to 112, the interpreter keeping 70000. A value that
// doesn't fit the target is out of range, and now says so (#837).
#define PARSE_OUT_OF_RANGE 2

#define RASK_PARSE_SIGNED(NAME, LO, HI)                                  \
    int64_t NAME(const RaskStr *s, int64_t *out) {                       \
        int64_t v = 0;                                                   \
        int64_t status = rask_string_parse_int_into(s, &v);              \
        if (status != 0) return status;                                  \
        if (v < (LO) || v > (HI)) return 1 + PARSE_OUT_OF_RANGE;         \
        *out = v;                                                        \
        return 0;                                                        \
    }

#define RASK_PARSE_UNSIGNED(NAME, HI)                                    \
    int64_t NAME(const RaskStr *s, uint64_t *out) {                      \
        uint64_t v = 0;                                                  \
        int64_t status = rask_string_parse_uint_into(s, &v);             \
        if (status != 0) return status;                                  \
        if (v > (HI)) return 1 + PARSE_OUT_OF_RANGE;                     \
        *out = v;                                                        \
        return 0;                                                        \
    }

RASK_PARSE_SIGNED(rask_string_parse_i8_into, INT8_MIN, INT8_MAX)
RASK_PARSE_SIGNED(rask_string_parse_i16_into, INT16_MIN, INT16_MAX)
RASK_PARSE_SIGNED(rask_string_parse_i32_into, INT32_MIN, INT32_MAX)
RASK_PARSE_UNSIGNED(rask_string_parse_u8_into, UINT8_MAX)
RASK_PARSE_UNSIGNED(rask_string_parse_u16_into, UINT16_MAX)
RASK_PARSE_UNSIGNED(rask_string_parse_u32_into, UINT32_MAX)

int64_t rask_string_parse_i128_into(const RaskStr *s, RaskI128 *out) {
    RaskU128 max_pos = ((RaskU128)1 << 127) - 1;
    RaskU128 mag = 0;
    int negative = 0;
    int64_t status = parse_u128_magnitude(s, max_pos + 1, &mag, &negative);
    if (status != 0) return status;
    if (!negative && mag > max_pos) return 1 + parse_error_tag(s);
    *out = negative ? (RaskI128)(0 - mag) : (RaskI128)mag;
    return 0;
}

int64_t rask_string_parse_u128_into(const RaskStr *s, RaskU128 *out) {
    RaskU128 mag = 0;
    int negative = 0;
    int64_t status = parse_u128_magnitude(s, ~(RaskU128)0, &mag, &negative);
    if (status != 0) return status;
    if (negative) return 1 + parse_error_tag(s);   // as the u64 parse: no sign
    *out = (RaskU128)mag;
    return 0;
}

// Whether `d[0..len)` is a float as Rust's `f64` parse reads one: an optional
// sign, then `inf`, `infinity` or `nan` in any case, or digits with an optional
// fraction and exponent. `strtod` also takes hex (`0x10`), `nan(...)` and a
// leading `\v`, which the interpreter rejects.
static int parse_float_syntax(const char *d, int64_t len) {
    int64_t i = 0;
    if (i < len && (d[i] == '+' || d[i] == '-')) i++;
    int64_t rest = len - i;
    if ((rest == 3 && strncasecmp(d + i, "inf", 3) == 0) ||
        (rest == 8 && strncasecmp(d + i, "infinity", 8) == 0) ||
        (rest == 3 && strncasecmp(d + i, "nan", 3) == 0)) {
        return 1;
    }
    int64_t digits = 0;
    while (i < len && d[i] >= '0' && d[i] <= '9') { i++; digits++; }
    if (i < len && d[i] == '.') {
        i++;
        while (i < len && d[i] >= '0' && d[i] <= '9') { i++; digits++; }
    }
    if (digits == 0) return 0;
    if (i < len && (d[i] == 'e' || d[i] == 'E')) {
        i++;
        if (i < len && (d[i] == '+' || d[i] == '-')) i++;
        int64_t exp_digits = 0;
        while (i < len && d[i] >= '0' && d[i] <= '9') { i++; exp_digits++; }
        if (exp_digits == 0) return 0;
    }
    return i == len;
}

// Out of range is not an error, as in Rust: `1e400` is infinity and `1e-400`
// is zero. Failing on `ERANGE` rejected both natively.
int64_t rask_string_parse_float_into(const RaskStr *s, double *out) {
    int64_t i, j;
    parse_trim(s, &i, &j);
    const char *d = str_data(s) + i;
    if (!parse_float_syntax(d, j - i)) return 1 + parse_error_tag(s);

    char buf[64];
    char *str = parse_cstr(d, j - i, buf, sizeof buf);
    double v = strtod(str, NULL);
    parse_cstr_free(str, buf);
    *out = v;
    return 0;
}

// ─── String-producing operations (out-param) ────────────────

void rask_string_concat(RaskStr *out, const RaskStr *a, const RaskStr *b) {
    int64_t alen = str_len(a);
    int64_t blen = str_len(b);
    int64_t total = rask_safe_add(alen, blen);
    const char *ad = str_data(a);
    const char *bd = str_data(b);
    if (total <= RASK_SSO_MAX) {
        memset(out->raw, 0, 16);
        if (alen > 0) memcpy(out->sso.data, ad, (size_t)alen);
        if (blen > 0) memcpy(out->sso.data + alen, bd, (size_t)blen);
        out->sso.remaining = (uint8_t)(15 - total);
    } else {
        uint8_t *header = str_alloc_header(total);
        if (alen > 0) memcpy(hdr_data(header), ad, (size_t)alen);
        if (blen > 0) memcpy(hdr_data(header) + alen, bd, (size_t)blen);
        hdr_data(header)[total] = '\0';
        out->heap.header = header;
        out->heap.tagged_len = str_tag_whole(total);
    }
}

/* True when byte `i` of a UTF-8 string starts a character. Continuation bytes
   are 0b10xxxxxx; anything else begins one, and the end of the string counts. */
static int str_is_char_boundary(const char *d, int64_t len, int64_t i) {
    if (i == 0 || i == len) return 1;
    return ((unsigned char)d[i] & 0xC0) != 0x80;
}


// ─── UTF-8 scalar decode/encode ─────────────────────────────
// One decoder, shared by `chars()` and case conversion. `chars()` walked bytes
// once (#779's neighbour) and case conversion still did — a second hand-rolled
// loop is how those drift apart.

/// Decode the scalar at `i`, writing its width to `*width`. A truncated sequence
/// at the end yields its lead byte rather than reading past the string.
static uint32_t str_decode_at(const char *d, int64_t len, int64_t i, int64_t *width) {
    unsigned char c = (unsigned char)d[i];
    int64_t w = c < 0x80 ? 1
              : (c & 0xE0) == 0xC0 ? 2
              : (c & 0xF0) == 0xE0 ? 3
              : (c & 0xF8) == 0xF0 ? 4
              : 1;
    if (i + w > len) w = 1;
    uint32_t ch;
    switch (w) {
        case 2: ch = (uint32_t)(((c & 0x1F) << 6) | (d[i + 1] & 0x3F)); break;
        case 3: ch = (uint32_t)(((c & 0x0F) << 12) | ((d[i + 1] & 0x3F) << 6)
                              | (d[i + 2] & 0x3F)); break;
        case 4: ch = (uint32_t)(((c & 0x07) << 18) | ((d[i + 1] & 0x3F) << 12)
                              | ((d[i + 2] & 0x3F) << 6) | (d[i + 3] & 0x3F)); break;
        default: ch = c; break;
    }
    *width = w;
    return ch;
}

// `s[i]` — one byte at byte offset `i` (std.strings/U1b). Indexing panics on
// an out-of-range index rather than answering none; `byte_at` is the probe.
int64_t rask_string_index(const RaskStr *s, int64_t index) {
    int64_t len = str_len(s);
    if (index < 0 || index >= len) {
        char buf[128];
        snprintf(buf, sizeof(buf),
                 "index out of bounds: index is %lld but length is %lld bytes",
                 (long long)index, (long long)len);
        rask_panic(buf);
    }
    return (int64_t)(unsigned char)str_data(s)[index];
}

// The scalar starting at *byte* offset `index`, or -1 when the offset is out
// of range or lands inside a character. Byte-offset like every other index
// (std.strings/U1), so it's O(1): the old character-indexed version scanned
// from byte zero, which made every cursor loop quadratic.
int64_t rask_string_char_at(const RaskStr *s, int64_t index) {
    int64_t len = str_len(s);
    if (index < 0 || index >= len) return -1;
    const char *d = str_data(s);
    if (((unsigned char)d[index] & 0xC0) == 0x80) return -1;  // mid-character
    int64_t w;
    return (int64_t)str_decode_at(d, len, index, &w);
}

// Unicode White_Space, the same set Rust's `char::is_whitespace` uses. The
// runtime tested for ' ', '\t', '\n' and '\r' only, so `"\u{00A0}hi".trim()`
// kept the non-breaking space and `split_whitespace` didn't split on it, while
// the interpreter — which goes through Rust — did both (#840).
static int str_is_white_space(uint32_t c) {
    switch (c) {
        case 0x09: case 0x0A: case 0x0B: case 0x0C: case 0x0D:
        case 0x20: case 0x85: case 0xA0:
        case 0x1680:
        case 0x2000: case 0x2001: case 0x2002: case 0x2003: case 0x2004:
        case 0x2005: case 0x2006: case 0x2007: case 0x2008: case 0x2009:
        case 0x200A:
        case 0x2028: case 0x2029: case 0x202F: case 0x205F: case 0x3000:
            return 1;
        default:
            return 0;
    }
}

// The byte index one scalar back from `i`, by stepping over continuation
// bytes. Trimming from the end has to look at whole scalars, not bytes.
static int64_t str_prev_scalar(const char *d, int64_t i) {
    int64_t j = i - 1;
    while (j > 0 && ((unsigned char)d[j] & 0xC0) == 0x80) j--;
    return j < 0 ? 0 : j;
}

// The byte range left after trimming whitespace off both ends.
// Where `trim_start` would begin within `[start, end)`: past the leading
// whitespace. The one definition of what trimming skips: every trim of a
// slice goes through these two.
int64_t rask_string_trim_start_at(const RaskStr *s, int64_t start, int64_t end) {
    int64_t len = str_len(s);
    const char *d = str_data(s);
    if (end > len) end = len;
    if (start < 0) start = 0;
    while (start < end) {
        int64_t w;
        uint32_t c = str_decode_at(d, len, start, &w);
        if (!str_is_white_space(c)) break;
        start += w;
    }
    return start < end ? start : end;
}

// Where `trim_end` would stop within `[start, end)`: before the trailing
// whitespace, never before `start`.
int64_t rask_string_trim_end_at(const RaskStr *s, int64_t start, int64_t end) {
    int64_t len = str_len(s);
    const char *d = str_data(s);
    if (end > len) end = len;
    if (start < 0) start = 0;
    while (end > start) {
        int64_t prev = str_prev_scalar(d, end);
        int64_t w;
        uint32_t c = str_decode_at(d, len, prev, &w);
        if (!str_is_white_space(c)) break;
        end = prev;
    }
    return end > start ? end : start;
}

// Where the word starting at `start` ends within `[start, end)`: the first
// whitespace at or after it, or `end`. What `split_whitespace` steps over.
int64_t rask_string_word_end_at(const RaskStr *s, int64_t start, int64_t end) {
    int64_t len = str_len(s);
    const char *d = str_data(s);
    if (end > len) end = len;
    if (start < 0) start = 0;
    while (start < end) {
        int64_t w;
        uint32_t c = str_decode_at(d, len, start, &w);
        if (str_is_white_space(c)) break;
        start += w;
    }
    return start < end ? start : end;
}

/// Encode `cp` at `out`, returning the bytes written.
static int64_t str_encode_scalar(char *out, uint32_t cp) {
    if (cp < 0x80) {
        out[0] = (char)cp;
        return 1;
    }
    if (cp < 0x800) {
        out[0] = (char)(0xC0 | (cp >> 6));
        out[1] = (char)(0x80 | (cp & 0x3F));
        return 2;
    }
    if (cp < 0x10000) {
        out[0] = (char)(0xE0 | (cp >> 12));
        out[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        out[2] = (char)(0x80 | (cp & 0x3F));
        return 3;
    }
    out[0] = (char)(0xF0 | (cp >> 18));
    out[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
    out[2] = (char)(0x80 | ((cp >> 6) & 0x3F));
    out[3] = (char)(0x80 | (cp & 0x3F));
    return 4;
}

/// Shared body of `to_uppercase` / `to_lowercase`.
static void str_map_case(RaskStr *out, const RaskStr *s, int to_upper) {
    int64_t len = str_len(s);
    if (len == 0) { rask_string_new(out); return; }
    const char *d = str_data(s);
    // `RASK_CASE_MAX_GROWTH` is the worst per-scalar growth in the generated
    // tables, so this can't be short.
    int64_t cap = len * RASK_CASE_MAX_GROWTH;
    char *buf = (char *)rask_alloc(cap);
    int64_t written = 0;
    int64_t i = 0;
    while (i < len) {
        int64_t width;
        uint32_t cp = str_decode_at(d, len, i, &width);
        uint32_t mapped[3];
        int n = rask_case_map(cp, to_upper, mapped);
        for (int k = 0; k < n; k++) {
            written += str_encode_scalar(buf + written, mapped[k]);
        }
        i += width;
    }
    str_make(out, buf, written);
    rask_realloc(buf, cap, 0);
}

void rask_string_to_lowercase(RaskStr *out, const RaskStr *s) {
    str_map_case(out, s, 0);
}

void rask_string_to_uppercase(RaskStr *out, const RaskStr *s) {
    str_map_case(out, s, 1);
}

// StringView.to_string() — std.strings/V2, "copies out and releases the pin".
//
// A view shares the source's heap header, so handing back another reference
// would keep the whole source buffer alive — the exact cost V2 says
// `.to_string()` is there to escape. This allocates its own buffer instead.
// An SSO view has no header to release and str_make just re-inlines the bytes.
//
// (`view()` itself needs no function here: it is a 16-byte copy plus a refcount
// increment, which is what codegen's StringClone argument adapter already
// emits.)
void rask_string_unshare(RaskStr *out, const RaskStr *s) {
    str_make(out, str_data(s), str_len(s));
}

void rask_string_repeat(RaskStr *out, const RaskStr *s, int64_t count) {
    int64_t slen = str_len(s);
    if (slen == 0 || count <= 0) { rask_string_new(out); return; }
    int64_t total = rask_safe_mul(slen, count);
    const char *d = str_data(s);
    if (total <= RASK_SSO_MAX) {
        memset(out->raw, 0, 16);
        for (int64_t i = 0; i < count; i++)
            memcpy(out->sso.data + i * slen, d, (size_t)slen);
        out->sso.remaining = (uint8_t)(15 - total);
    } else {
        uint8_t *header = str_alloc_header(total);
        for (int64_t i = 0; i < count; i++)
            memcpy(hdr_data(header) + i * slen, d, (size_t)slen);
        hdr_data(header)[total] = '\0';
        out->heap.header = header;
        out->heap.tagged_len = str_tag_whole(total);
    }
}

// Replace every occurrence. The `limit:` form (std.strings) needs default
// arguments on methods — rask-lang/rask#1028 — so only this one is reachable
// from Rask today.
void rask_string_replace(RaskStr *out, const RaskStr *s, const RaskStr *from,
                         const RaskStr *to) {
    rask_string_replace_limit(out, s, from, to, -1);
}

/// The range `s[start..end]` covers: out of range clamps, and a cut inside a
/// character panics. False when the range is empty.
static int str_slice_range(const RaskStr *s, int64_t *start, int64_t *end) {
    int64_t slen = str_len(s);
    /* Out of range clamps — there's no ambiguity about what was meant. */
    if (*start < 0) *start = 0;
    if (*end > slen) *end = slen;
    if (*start >= *end) return 0;
    /* A cut inside a character is a different matter: it would hand back a
       `string` that isn't valid UTF-8, which the type says can't exist. The
       caller asked for something that doesn't exist, so say so rather than
       returning a nearby slice they didn't ask for. */
    const char *d = str_data(s);
    if (!str_is_char_boundary(d, slen, *start) || !str_is_char_boundary(d, slen, *end)) {
        rask_panic_fmt(
            "s[%lld..%lld] cuts a character in half - "
            "these are byte offsets, and one of them lands inside a multi-byte "
            "character. `char_indices()` gives offsets that don't.",
            (long long)*start, (long long)*end);
    }
    return 1;
}

/// `s[start..end]` sharing `s`'s buffer, for a range already checked. A range
/// of 15 bytes or less is copied inline instead (std.strings/V4) — no count,
/// nothing pinned. One past the 31 bits a view keeps its start and length in
/// panics.
static void str_view_of(RaskStr *out, const RaskStr *s, int64_t start, int64_t end) {
    int64_t len = end - start;
    uint64_t at = str_is_heap(s) ? str_start(s) + (uint64_t)start : 0;
    if (len <= RASK_SSO_MAX || !str_is_heap(s)) {
        str_make(out, str_data(s) + start, len);
        return;
    }
    uint64_t tagged = str_tag_view(at, len);
    rask_string_clone(s);
    out->heap.header = s->heap.header;
    out->heap.tagged_len = tagged;
}

// `s[start..end].view()` without the copy (std.strings/V1): the view shares
// `s`'s buffer and counts as one more reference to it. Clamps and panics as
// slicing does.
void rask_string_view_range(RaskStr *out, const RaskStr *s, int64_t start, int64_t end) {
    if (!str_slice_range(s, &start, &end)) { rask_string_new(out); return; }
    str_view_of(out, s, start, end);
}

// ─── bytes (std.bytes) ──────────────────────────────────────
//
// The same value as a string. Everything that doesn't look at characters is
// the string function itself; these are the few that differ.

/// `b[start..end]` sharing the buffer. The caller has clamped; there's no
/// character to cut.
void rask_bytes_view_range(RaskStr *out, const RaskStr *b, int64_t start, int64_t end) {
    if (start >= end) { rask_string_new(out); return; }
    str_view_of(out, b, start, end);
}

/// A string's bytes, sharing its buffer.
void rask_string_as_bytes(RaskStr *out, const RaskStr *s) {
    rask_string_clone(s);
    *out = *s;
}

/// Bytes already checked to be UTF-8, as a string sharing the buffer.
void rask_bytes_as_string(RaskStr *out, const RaskStr *b) {
    rask_string_clone(b);
    *out = *b;
}

/// Take over a byte vector's allocation: `header` is the start of a buffer
/// laid out as a string header, `cap` bytes of data and one spare byte, of
/// which the first `len` are in use. Small values go inline and the buffer is
/// given back, as for any other string.
void rask_bytes_adopt(RaskStr *out, uint8_t *header, int64_t len, int64_t cap) {
    if (len <= RASK_SSO_MAX) {
        str_make_sso(out, header ? (const char *)hdr_data(header) : NULL, len);
        if (header) rask_realloc(header, (int64_t)hdr_alloc_size((uint64_t)cap), 0);
        return;
    }
    if ((uint64_t)cap > STR_WHOLE_MAX) rask_panic("bytes longer than 2^62");
    *(uint32_t *)header = 1;
    *(uint32_t *)(header + 4) = 0;
    hdr_set_cap(header, (uint64_t)cap);
    hdr_data(header)[len] = '\0';
    atomic_fetch_add_explicit(&rask_string_live_buffers, 1, memory_order_relaxed);
    out->heap.header = header;
    out->heap.tagged_len = str_tag_whole(len);
}

/// The other way: the header of `b`'s buffer when `b` is its only holder and
/// is the whole buffer, so a byte vector can take it over. NULL otherwise,
/// and then `b` is untouched. `*cap` gets the buffer's capacity.
uint8_t *rask_bytes_release_sole(const RaskStr *b, int64_t *cap) {
    if (!str_is_heap(b) || !str_is_whole(b)) return NULL;
    uint32_t *rc = heap_rc(b);
    if (__atomic_load_n(rc, __ATOMIC_ACQUIRE) != 1) return NULL;
    atomic_fetch_sub_explicit(&rask_string_live_buffers, 1, memory_order_relaxed);
    *cap = (int64_t)heap_cap(b);
    return b->heap.header;
}

/// `{b:debug}`: the bytes as the literal that makes them, `x"89 50 4E 47"`.
void rask_bytes_debug(RaskStr *out, const RaskStr *b) {
    static const char hex[] = "0123456789ABCDEF";
    int64_t n = str_len(b);
    const uint8_t *d = (const uint8_t *)str_data(b);
    int64_t total = n == 0 ? 3 : rask_safe_add(3, rask_safe_mul(n, 3) - 1);
    char *buf = (char *)rask_alloc(total);
    int64_t at = 0;
    buf[at++] = 'x';
    buf[at++] = '"';
    for (int64_t i = 0; i < n; i++) {
        if (i > 0) buf[at++] = ' ';
        buf[at++] = hex[d[i] >> 4];
        buf[at++] = hex[d[i] & 15];
    }
    buf[at++] = '"';
    str_make(out, buf, total);
    rask_realloc(buf, total, 0);
}

void rask_string_replace_limit(RaskStr *out, const RaskStr *s, const RaskStr *from,
                               const RaskStr *to, int64_t limit) {
    int64_t slen = str_len(s);
    int64_t flen = str_len(from);
    if (slen == 0) { rask_string_new(out); return; }
    if (flen == 0) {
        // No match possible — copy input
        str_make(out, str_data(s), slen);
        return;
    }

    int64_t tlen = str_len(to);
    const char *sd = str_data(s);
    const char *fd = str_data(from);
    const char *td = str_data(to);

    // `limit` caps how many get replaced, left to right. Negative means no
    // limit — 0 has to stay available for "replace none".
    if (limit == 0) { str_make(out, str_data(s), slen); return; }

    int64_t count = 0;
    const char *p = sd;
    const char *end = sd + slen;
    while (p + flen <= end) {
        if (memcmp(p, fd, (size_t)flen) == 0) {
            count++;
            p += flen;
            if (limit >= 0 && count == limit) break;
        } else p++;
    }

    int64_t new_len = rask_safe_add(slen, rask_safe_mul(count, tlen - flen));
    char *buf = (char *)rask_alloc(new_len);
    char *dst = buf;
    p = sd;
    int64_t done = 0;
    while (p < end) {
        if ((limit < 0 || done < limit)
            && p + flen <= end && memcmp(p, fd, (size_t)flen) == 0) {
            if (tlen > 0) memcpy(dst, td, (size_t)tlen);
            dst += tlen;
            p += flen;
            done++;
        } else {
            *dst++ = *p++;
        }
    }
    str_make(out, buf, new_len);
    rask_realloc(buf, new_len, 0);
}

// Replace the first `n` occurrences (S: replacen). n <= 0 leaves the string
// alone; a larger n than there are matches just replaces them all.

// True when every byte is ASCII (0x00–0x7F).
int64_t rask_string_str_is_ascii(const RaskStr *s) {
    int64_t len = str_len(s);
    const unsigned char *p = (const unsigned char *)str_data(s);
    for (int64_t i = 0; i < len; i++) {
        if (p[i] > 0x7F) return 0;
    }
    return 1;
}

// A one-character string from a Unicode scalar (S: from_char).
void rask_string_from_char(RaskStr *out, int64_t cp) {
    char buf[4];
    int64_t n;
    uint32_t c = (uint32_t)cp;
    if (c < 0x80) {
        buf[0] = (char)c; n = 1;
    } else if (c < 0x800) {
        buf[0] = (char)(0xC0 | (c >> 6));
        buf[1] = (char)(0x80 | (c & 0x3F));
        n = 2;
    } else if (c < 0x10000) {
        buf[0] = (char)(0xE0 | (c >> 12));
        buf[1] = (char)(0x80 | ((c >> 6) & 0x3F));
        buf[2] = (char)(0x80 | (c & 0x3F));
        n = 3;
    } else {
        buf[0] = (char)(0xF0 | (c >> 18));
        buf[1] = (char)(0x80 | ((c >> 12) & 0x3F));
        buf[2] = (char)(0x80 | ((c >> 6) & 0x3F));
        buf[3] = (char)(0x80 | (c & 0x3F));
        n = 4;
    }
    str_make(out, buf, n);
}

// ─── Builder operations (out-param) ─────────────────────────
// Builder always works in heap mode. Promotes SSO to heap on first use.

// Ensure s is a sole-owner heap string. Returns header pointer.
// Writes the promoted/detached value to *out.
static uint8_t *builder_ensure_heap(RaskStr *out, const RaskStr *s) {
    int64_t len = str_len(s);
    if (!str_is_heap(s)) {
        // Promote SSO to heap
        const char *d = str_data(s);
        int64_t cap = len < 8 ? 8 : len;
        uint8_t *header = str_alloc_header(cap);
        if (len > 0) memcpy(hdr_data(header), d, (size_t)len);
        hdr_data(header)[len] = '\0';
        out->heap.header = header;
        out->heap.tagged_len = str_tag_whole(len);
        return header;
    }
    uint32_t *rc = heap_rc(s);
    uint32_t count = __atomic_load_n(rc, __ATOMIC_ACQUIRE);
    // Shared, or a view into a buffer it doesn't start: detach (COW). A view
    // can't grow in place — its bytes end where the source's next ones begin.
    if ((count != 1 && count != RASK_RC_SENTINEL) || (count == 1 && !str_is_whole(s))) {
        const char *d = str_data(s);
        int64_t cap = len;
        uint8_t *header = str_alloc_header(cap);
        if (len > 0) memcpy(hdr_data(header), d, (size_t)len);
        hdr_data(header)[len] = '\0';
        rask_string_free(s);
        out->heap.header = header;
        out->heap.tagged_len = str_tag_whole(len);
        return header;
    }
    if (count == RASK_RC_SENTINEL) {
        // Literal — create mutable copy
        const char *d = str_data(s);
        int64_t cap = len;
        uint8_t *header = str_alloc_header(cap);
        if (len > 0) memcpy(hdr_data(header), d, (size_t)len);
        hdr_data(header)[len] = '\0';
        out->heap.header = header;
        out->heap.tagged_len = str_tag_whole(len);
        return header;
    }
    // Sole owner — use as-is
    *out = *s;
    return out->heap.header;
}

static void builder_grow(RaskStr *out, int64_t needed) {
    uint64_t cap = heap_cap(out);
    if ((uint64_t)needed <= cap) return;
    int64_t new_cap = cap ? (int64_t)cap : 8;
    while (new_cap < needed) {
        if (new_cap > INT64_MAX / 2) rask_panic("string capacity overflow");
        new_cap *= 2;
    }
    out->heap.header = (uint8_t *)rask_realloc(out->heap.header,
        (int64_t)hdr_alloc_size(cap), (int64_t)hdr_alloc_size((uint64_t)new_cap));
    hdr_set_cap(out->heap.header, (uint64_t)new_cap);
}

void rask_string_push_byte(RaskStr *out, const RaskStr *s, uint8_t byte) {
    builder_ensure_heap(out, s);
    int64_t len = str_len(out);
    builder_grow(out, len + 1);
    hdr_data(out->heap.header)[len] = byte;
    len++;
    hdr_data(out->heap.header)[len] = '\0';
    out->heap.tagged_len = str_tag_whole(len);
}

void rask_string_push_char(RaskStr *out, const RaskStr *s, int32_t cp) {
    uint8_t buf[4];
    int n;
    if (cp < 0) { *out = *s; return; }
    else if (cp <= 0x7F) { buf[0] = (uint8_t)cp; n = 1; }
    else if (cp <= 0x7FF) {
        buf[0] = 0xC0 | (uint8_t)(cp >> 6);
        buf[1] = 0x80 | (uint8_t)(cp & 0x3F);
        n = 2;
    } else if (cp <= 0xFFFF) {
        if (cp >= 0xD800 && cp <= 0xDFFF) { *out = *s; return; }
        buf[0] = 0xE0 | (uint8_t)(cp >> 12);
        buf[1] = 0x80 | (uint8_t)((cp >> 6) & 0x3F);
        buf[2] = 0x80 | (uint8_t)(cp & 0x3F);
        n = 3;
    } else if (cp <= 0x10FFFF) {
        buf[0] = 0xF0 | (uint8_t)(cp >> 18);
        buf[1] = 0x80 | (uint8_t)((cp >> 12) & 0x3F);
        buf[2] = 0x80 | (uint8_t)((cp >> 6) & 0x3F);
        buf[3] = 0x80 | (uint8_t)(cp & 0x3F);
        n = 4;
    } else { *out = *s; return; }

    builder_ensure_heap(out, s);
    int64_t len = str_len(out);
    builder_grow(out, len + n);
    memcpy(hdr_data(out->heap.header) + len, buf, (size_t)n);
    len += n;
    hdr_data(out->heap.header)[len] = '\0';
    out->heap.tagged_len = str_tag_whole(len);
}

void rask_string_append(RaskStr *out, const RaskStr *s, const RaskStr *other) {
    int64_t olen = str_len(other);
    if (olen == 0) { *out = *s; return; }
    const char *od = str_data(other);
    builder_ensure_heap(out, s);
    int64_t len = str_len(out);
    builder_grow(out, len + olen);
    memcpy(hdr_data(out->heap.header) + len, od, (size_t)olen);
    len += olen;
    hdr_data(out->heap.header)[len] = '\0';
    out->heap.tagged_len = str_tag_whole(len);
}

void rask_string_append_cstr(RaskStr *out, const RaskStr *s, const char *cstr) {
    if (!cstr) { *out = *s; return; }
    int64_t clen = (int64_t)strlen(cstr);
    if (clen == 0) { *out = *s; return; }
    builder_ensure_heap(out, s);
    int64_t len = str_len(out);
    builder_grow(out, len + clen);
    memcpy(hdr_data(out->heap.header) + len, cstr, (size_t)clen);
    len += clen;
    hdr_data(out->heap.header)[len] = '\0';
    out->heap.tagged_len = str_tag_whole(len);
}

void rask_string_push_str(RaskStr *out, const RaskStr *s, const RaskStr *other) {
    rask_string_append(out, s, other);
}

// ─── Conversion to string ───────────────────────────────────

void rask_i64_to_string(RaskStr *out, int64_t val) {
    char buf[32];
    snprintf(buf, sizeof(buf), "%lld", (long long)val);
    rask_string_from(out, buf);
}

void rask_u64_to_string(RaskStr *out, uint64_t val) {
    char buf[32];
    snprintf(buf, sizeof(buf), "%llu", (unsigned long long)val);
    rask_string_from(out, buf);
}

void rask_bool_to_string(RaskStr *out, int64_t val) {
    rask_string_from(out, val ? "true" : "false");
}

// Render a double the way the interpreter does: the shortest digit string
// that reads back as the same value, never in exponent form. `%g` alone gives
// 6 significant digits, so 1234567.75 printed as 1.23457e+06 — both a loss of
// digits and a different shape from the interpreter's output.
//
// `buf` should be RASK_F64_BUF_SIZE bytes: a large magnitude in fixed notation
// needs room for every digit before the decimal point.
// Spell out a `%g` result that came back in exponent form, keeping exactly the
// digits it chose.
//
// Re-rendering with `%.*f` looked like the same thing and isn't: for 1e300 the
// shortest round-trip is one significant digit, so the decimal count comes out
// negative, and `%.0f` prints the double's *exact* value — 1 followed by 300
// digits of binary residue instead of 300 zeros. The interpreter prints the
// digits that round-trip and pads (#845).
static void str_expand_exponent(char *buf, size_t n) {
    char *e = strchr(buf, 'e');
    if (!e) return;

    int exp10 = atoi(e + 1);

    // Split the mantissa into sign, integer digits and fraction digits.
    char digits[64];
    size_t d = 0;
    int negative = 0;
    for (const char *p = buf; p < e && d + 1 < sizeof digits; p++) {
        if (*p == '-') { negative = 1; continue; }
        if (*p == '+' || *p == '.') continue;
        digits[d++] = *p;
    }
    digits[d] = '\0';
    const char *dot = strchr(buf, '.');
    int int_digits = dot && dot < e ? (int)(dot - buf - negative) : (int)d;

    // Where the decimal point lands once the exponent is applied.
    int point = int_digits + exp10;

    char outbuf[512];
    size_t o = 0;
    if (negative && o + 1 < sizeof outbuf) outbuf[o++] = '-';

    if (point <= 0) {
        // 0.000…digits
        if (o + 2 < sizeof outbuf) { outbuf[o++] = '0'; outbuf[o++] = '.'; }
        for (int i = 0; i < -point && o + 1 < sizeof outbuf; i++) outbuf[o++] = '0';
        for (size_t i = 0; i < d && o + 1 < sizeof outbuf; i++) outbuf[o++] = digits[i];
    } else if ((size_t)point >= d) {
        // digits followed by trailing zeros, no fraction.
        for (size_t i = 0; i < d && o + 1 < sizeof outbuf; i++) outbuf[o++] = digits[i];
        for (size_t i = d; i < (size_t)point && o + 1 < sizeof outbuf; i++) outbuf[o++] = '0';
    } else {
        for (size_t i = 0; i < (size_t)point && o + 1 < sizeof outbuf; i++) outbuf[o++] = digits[i];
        if (o + 1 < sizeof outbuf) outbuf[o++] = '.';
        for (size_t i = (size_t)point; i < d && o + 1 < sizeof outbuf; i++) outbuf[o++] = digits[i];
    }
    outbuf[o] = '\0';
    snprintf(buf, n, "%s", outbuf);
}

void rask_fmt_double(char *buf, size_t n, double val) {
    if (isnan(val)) { snprintf(buf, n, "NaN"); return; }
    if (isinf(val)) { snprintf(buf, n, val < 0 ? "-inf" : "inf"); return; }

    int prec = 1;
    for (; prec < 17; prec++) {
        snprintf(buf, n, "%.*g", prec, val);
        if (strtod(buf, NULL) == val) break;
    }
    if (prec >= 17) snprintf(buf, n, "%.17g", val);

    // %g switches to exponent form once the magnitude passes the precision.
    // Spell those out with the digits it already chose.
    str_expand_exponent(buf, n);
}

// Same idea for f32. Widening to double first and formatting as a double
// spells out the f32's exact binary value — 0.1f comes back as
// 0.10000000149011612 instead of 0.1, because the round-trip is checked
// against the wrong width.
void rask_fmt_float(char *buf, size_t n, float val) {
    if (isnan(val)) { snprintf(buf, n, "NaN"); return; }
    if (isinf(val)) { snprintf(buf, n, val < 0 ? "-inf" : "inf"); return; }

    int prec = 1;
    for (; prec < 9; prec++) {
        snprintf(buf, n, "%.*g", prec, (double)val);
        if (strtof(buf, NULL) == val) break;
    }
    if (prec >= 9) snprintf(buf, n, "%.9g", (double)val);

    str_expand_exponent(buf, n);
}

void rask_f64_to_string(RaskStr *out, double val) {
    char buf[RASK_F64_BUF_SIZE];
    rask_fmt_double(buf, sizeof(buf), val);
    rask_string_from(out, buf);
}

void rask_f32_to_string(RaskStr *out, float val) {
    char buf[RASK_F64_BUF_SIZE];
    rask_fmt_float(buf, sizeof(buf), val);
    rask_string_from(out, buf);
}

void rask_char_to_string(RaskStr *out, int32_t codepoint) {
    RaskStr empty;
    rask_string_new(&empty);
    rask_string_push_char(out, &empty, codepoint);
    // If the push produced a heap string from an empty builder, check if
    // the result fits in SSO. For single chars (1-4 bytes), it always does,
    // but the builder always produces heap. Compact to SSO if possible.
    if (str_is_heap(out)) {
        int64_t len = str_len(out);
        if (len <= RASK_SSO_MAX) {
            const char *d = str_data(out);
            uint8_t *header = out->heap.header;
            str_make_sso(out, d, len);
            str_release_header(header);
        }
    }
}

// ─── Format specs (std.fmt/S1) ──────────────────────────────
//
// The spec itself is parsed at compile time; what arrives here is one piece
// of it at a time. The type token picks a base conversion, then the width /
// align / fill triple pads the result — the same two stages the interpreter
// runs, so the two backends render a spec identically.

// Base 2, 8 or 16. Negative values render their two's-complement bit pattern
// at the value's own width, which is what a hex or binary spec is asking to
// see: an `i8` of -1 is `ff`. The value arrives widened to 64 bits, so `bits`
// says how much of it is the value (std.fmt/S3).
void rask_i64_to_base(RaskStr *out, int64_t val, int64_t base, int64_t upper, int64_t bits) {
    char buf[72];
    const char *digits = upper ? "0123456789ABCDEF" : "0123456789abcdef";
    uint64_t v = (uint64_t)val;
    if (bits > 0 && bits < 64) v &= ((uint64_t)1 << bits) - 1;
    if (base < 2 || base > 16) base = 10;

    int i = (int)sizeof(buf) - 1;
    buf[i] = '\0';
    if (v == 0) {
        buf[--i] = '0';
    } else {
        while (v != 0 && i > 0) {
            buf[--i] = digits[v % (uint64_t)base];
            v /= (uint64_t)base;
        }
    }
    rask_string_from(out, buf + i);
}

void rask_u64_to_base(RaskStr *out, uint64_t val, int64_t base, int64_t upper) {
    rask_i64_to_base(out, (int64_t)val, base, upper, 64);
}

void rask_f64_to_precision(RaskStr *out, double val, int64_t precision) {
    if (precision < 0) { rask_f64_to_string(out, val); return; }
    if (precision > 300) precision = 300;
    char buf[RASK_F64_BUF_SIZE];
    snprintf(buf, sizeof(buf), "%.*f", (int)precision, val);
    rask_string_from(out, buf);
}

// `{:e}`: the shortest mantissa that round-trips, then the exponent as a plain
// integer — `1.5e0`, `1.23456789e5`, `-1.2e-4` — which is what the interpreter
// prints. `%e` on its own gives `1.500000e+00`: six fixed decimals and a padded
// signed exponent, neither of which the plain rendering has. A precision fixes
// the mantissa's decimals instead of letting the round-trip pick: `{:.2e}` of
// 1.5 is `1.50e0`. Negative means none was given.
void rask_f64_to_exp(RaskStr *out, double val, int64_t precision) {
    if (isnan(val)) { rask_string_from(out, "NaN"); return; }
    if (isinf(val)) { rask_string_from(out, val < 0 ? "-inf" : "inf"); return; }
    char buf[RASK_F64_BUF_SIZE];
    if (precision < 0) {
        for (int prec = 0; prec < 17; prec++) {
            snprintf(buf, sizeof(buf), "%.*e", prec, val);
            if (strtod(buf, NULL) == val) break;
        }
    } else {
        if (precision > 300) precision = 300;
        snprintf(buf, sizeof(buf), "%.*e", (int)precision, val);
    }
    // `e+05` → `e5`, `e-04` → `e-4`.
    char *e = strchr(buf, 'e');
    if (e) {
        int exp10 = atoi(e + 1);
        snprintf(e, sizeof(buf) - (size_t)(e - buf), "e%d", exp10);
    }
    rask_string_from(out, buf);
}

// `{:.n}` on text keeps the first `n` display columns without splitting a
// grapheme (std.fmt/S5) — the same operation as `s.truncate(n)`.
void rask_string_truncate_chars(RaskStr *out, const RaskStr *s, int64_t count) {
    if (count < 0) { *out = *s; rask_string_clone(out); return; }
    rask_string_truncate(out, s, count);
}

// align: 0 left, 1 right, 2 center. Width is display columns (std.fmt/S4) —
// bytes or scalars would line up only for ASCII, which is how a table goes
// crooked the moment a name has an accent or a CJK character in it.
void rask_string_pad(RaskStr *out, const RaskStr *s, int64_t width, int64_t align, int32_t fill) {
    int64_t count = rask_string_width(s);
    if (width <= 0 || count >= width) {
        *out = *s;
        rask_string_clone(out);
        return;
    }
    int64_t padding = width - count;
    int64_t left = (align == 0) ? 0 : (align == 2) ? padding / 2 : padding;
    int64_t right = padding - left;

    // Encode the fill character once, then repeat it.
    char fill_buf[5];
    int fill_len = 0;
    uint32_t cp = (uint32_t)fill;
    if (cp < 0x80) {
        fill_buf[fill_len++] = (char)cp;
    } else if (cp < 0x800) {
        fill_buf[fill_len++] = (char)(0xC0 | (cp >> 6));
        fill_buf[fill_len++] = (char)(0x80 | (cp & 0x3F));
    } else if (cp < 0x10000) {
        fill_buf[fill_len++] = (char)(0xE0 | (cp >> 12));
        fill_buf[fill_len++] = (char)(0x80 | ((cp >> 6) & 0x3F));
        fill_buf[fill_len++] = (char)(0x80 | (cp & 0x3F));
    } else {
        fill_buf[fill_len++] = (char)(0xF0 | (cp >> 18));
        fill_buf[fill_len++] = (char)(0x80 | ((cp >> 12) & 0x3F));
        fill_buf[fill_len++] = (char)(0x80 | ((cp >> 6) & 0x3F));
        fill_buf[fill_len++] = (char)(0x80 | (cp & 0x3F));
    }

    int64_t body = str_len(s);
    int64_t total = body + (left + right) * fill_len;
    char *buf = (char *)rask_alloc((size_t)total + 1);
    if (!buf) { *out = *s; rask_string_clone(out); return; }

    int64_t pos = 0;
    for (int64_t i = 0; i < left; i++) { memcpy(buf + pos, fill_buf, (size_t)fill_len); pos += fill_len; }
    memcpy(buf + pos, str_data(s), (size_t)body);
    pos += body;
    for (int64_t i = 0; i < right; i++) { memcpy(buf + pos, fill_buf, (size_t)fill_len); pos += fill_len; }
    buf[pos] = '\0';

    str_make(out, buf, pos);
    rask_realloc(buf, (size_t)total + 1, 0);
}

// `{:debug}` on a string quotes it; on anything else debug and display agree
// for the primitives, so only these two need a runtime of their own.
//
// The quoting escapes, which is the point of it: an unescaped `"` inside the
// value produced output that can't be read back — `a"b` came out as `"a"b"`,
// three quotes and no way to tell which one ended the string.
void rask_string_debug(RaskStr *out, const RaskStr *s) {
    int64_t len = str_len(s);
    const char *data = str_data(s);
    // Worst case every byte needs two: `\n` and friends, and `\xNN` for the
    // other control bytes, which is four.
    char *buf = (char *)rask_alloc((size_t)len * 4 + 3);
    if (!buf) { *out = *s; rask_string_clone(out); return; }
    int64_t pos = 0;
    buf[pos++] = '"';
    for (int64_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)data[i];
        switch (c) {
            case '"':  buf[pos++] = '\\'; buf[pos++] = '"';  break;
            case '\\': buf[pos++] = '\\'; buf[pos++] = '\\'; break;
            case '\n': buf[pos++] = '\\'; buf[pos++] = 'n';  break;
            case '\r': buf[pos++] = '\\'; buf[pos++] = 'r';  break;
            case '\t': buf[pos++] = '\\'; buf[pos++] = 't';  break;
            default:
                if (c < 0x20 || c == 0x7f) {
                    pos += (int64_t)snprintf(buf + pos, 5, "\\x%02x", c);
                } else {
                    buf[pos++] = (char)c;
                }
        }
    }
    buf[pos++] = '"';
    buf[pos] = '\0';
    str_make(out, buf, pos);
    rask_realloc(buf, (size_t)len * 4 + 3, 0);
}

void rask_char_debug(RaskStr *out, int32_t codepoint) {
    RaskStr inner;
    rask_char_to_string(&inner, codepoint);
    int64_t len = str_len(&inner);
    char *buf = (char *)rask_alloc((size_t)len + 3);
    if (!buf) { *out = inner; return; }
    buf[0] = '\'';
    memcpy(buf + 1, str_data(&inner), (size_t)len);
    buf[len + 1] = '\'';
    buf[len + 2] = '\0';
    str_make(out, buf, len + 2);
    rask_realloc(buf, (size_t)len + 3, 0);
    rask_string_free(&inner);
}

// ─── {:debug} sink ──────────────────────────────────────────
// See rask_runtime.h. A segment is text when `render` is NULL, otherwise a
// value still to render.

typedef struct {
    void   *render;
    char   *data;     // text bytes, or the value's bytes
    int64_t len;      // text length, or the value's size
    int64_t cap;
    int64_t links;
} DebugSeg;

// Every sink and the drain in `rask_debug_close` sit on the unwind stack while
// they exist: a renderer can panic (a type's own `debug`, a failed check), and
// then nothing else holds the segments or the text so far.
struct RaskDebugSink {
    RaskUnwindRec rec;
    DebugSeg *segs;
    int64_t   len, cap;
};

static void *debug_grow(void *ptr, int64_t old_size, int64_t new_size) {
    return ptr ? rask_realloc(ptr, old_size, new_size) : rask_alloc(new_size);
}

static void debug_seg_push(RaskDebugSink *s, DebugSeg seg) {
    if (s->len == s->cap) {
        int64_t cap = s->cap ? s->cap * 2 : 8;
        s->segs = (DebugSeg *)debug_grow(s->segs, s->cap * (int64_t)sizeof(DebugSeg),
                                           cap * (int64_t)sizeof(DebugSeg));
        s->cap = cap;
    }
    s->segs[s->len++] = seg;
}

static void debug_bytes_put(char **data, int64_t *len, int64_t *cap,
                            const char *add, int64_t n) {
    if (*len + n > *cap) {
        int64_t want = *cap ? *cap * 2 : 32;
        while (want < *len + n) want *= 2;
        *data = (char *)debug_grow(*data, *cap, want);
        *cap = want;
    }
    memcpy(*data + *len, add, (size_t)n);
    *len += n;
}

static void debug_seg_free(DebugSeg *seg) {
    if (seg->data) rask_realloc(seg->data, seg->cap, 0);
}

static void debug_segs_free(RaskDebugSink *s) {
    for (int64_t i = 0; i < s->len; i++) debug_seg_free(&s->segs[i]);
    if (s->segs) rask_realloc(s->segs, s->cap * (int64_t)sizeof(DebugSeg), 0);
}

static void debug_sink_unwind(RaskUnwindRec *rec) {
    RaskDebugSink *s = (RaskDebugSink *)rec;
    debug_segs_free(s);
    rask_realloc(s, (int64_t)sizeof(RaskDebugSink), 0);
}

RaskDebugSink *rask_debug_open(void) {
    RaskDebugSink *s = (RaskDebugSink *)rask_alloc((int64_t)sizeof(RaskDebugSink));
    *s = (RaskDebugSink){ .rec = { .run = debug_sink_unwind } };
    rask_unwind_push(&s->rec);
    return s;
}

void rask_debug_text(RaskDebugSink *s, const RaskStr *text) {
    int64_t n = str_len(text);
    if (n == 0) return;
    if (s->len == 0 || s->segs[s->len - 1].render != NULL) {
        debug_seg_push(s, (DebugSeg){ NULL, NULL, 0, 0, 0 });
    }
    DebugSeg *last = &s->segs[s->len - 1];
    debug_bytes_put(&last->data, &last->len, &last->cap, str_data(text), n);
}

void rask_debug_defer(RaskDebugSink *s, void *render, const void *value,
                      int64_t size, int64_t links) {
    char *copy = (char *)rask_alloc(size > 0 ? size : 1);
    if (size > 0) memcpy(copy, value, (size_t)size);
    debug_seg_push(s, (DebugSeg){ render, copy, size, size > 0 ? size : 1, links });
}

// The drain's own state: the work stack (a sink that is never opened), the
// segment being rendered and the text so far.
typedef struct {
    RaskUnwindRec rec;
    RaskDebugSink work;
    DebugSeg      cur;
    char         *text;
    int64_t       len, cap;
} DebugDrain;

static void debug_drain_unwind(RaskUnwindRec *rec) {
    DebugDrain *d = (DebugDrain *)rec;
    debug_segs_free(&d->work);
    debug_seg_free(&d->cur);
    if (d->text) rask_realloc(d->text, d->cap, 0);
}

// The segments go on the work stack last first, so the first pops first. The
// frame is the newest sink, so its record is the top of the unwind stack.
static void debug_take_frame(RaskDebugSink *work, RaskDebugSink *frame) {
    rask_unwind_pop(&frame->rec);
    for (int64_t i = frame->len; i > 0; i--) debug_seg_push(work, frame->segs[i - 1]);
    if (frame->segs) rask_realloc(frame->segs, frame->cap * (int64_t)sizeof(DebugSeg), 0);
    rask_realloc(frame, (int64_t)sizeof(RaskDebugSink), 0);
}

void rask_debug_close(RaskStr *out, RaskDebugSink *root) {
    typedef void (*Render)(const void *, int64_t, RaskDebugSink *);
    DebugDrain d = { .rec = { .run = debug_drain_unwind } };
    // Under the root's record, so the root goes first on a panic and the
    // drain's record is left on top once the root is taken.
    d.rec.next = root->rec.next;
    root->rec.next = &d.rec;
    debug_take_frame(&d.work, root);
    while (d.work.len > 0) {
        d.cur = d.work.segs[--d.work.len];
        if (d.cur.render == NULL) {
            debug_bytes_put(&d.text, &d.len, &d.cap, d.cur.data, d.cur.len);
        } else {
            RaskDebugSink *frame = rask_debug_open();
            ((Render)d.cur.render)(d.cur.data, d.cur.links, frame);
            debug_take_frame(&d.work, frame);
        }
        debug_seg_free(&d.cur);
        d.cur = (DebugSeg){ 0 };
    }
    rask_unwind_pop(&d.rec);
    if (d.work.segs) rask_realloc(d.work.segs, d.work.cap * (int64_t)sizeof(DebugSeg), 0);
    str_make(out, d.text ? d.text : "", d.len);
    if (d.text) rask_realloc(d.text, d.cap, 0);
}

// ─── Char predicates ────────────────────────────────────────

int64_t rask_char_is_digit(int32_t c) {
    return (c >= '0' && c <= '9') ? 1 : 0;
}

int64_t rask_char_is_ascii(int32_t c) {
    return (c >= 0 && c <= 127) ? 1 : 0;
}

// The generated Unicode tables, same source as the case mappings. These used to
// be guesses: `is_alphabetic` said yes to every scalar above 127, so `€`, an em
// dash and a combining accent were all letters, and `is_numeric` knew about four
// Latin-1 fractions and nothing else (#846).
int64_t rask_char_is_alphabetic(int32_t c) {
    return rask_char_class((uint32_t)c, RASK_CLASS_ALPHABETIC);
}

int64_t rask_char_is_numeric(int32_t c) {
    return rask_char_class((uint32_t)c, RASK_CLASS_NUMERIC);
}

int64_t rask_char_is_control(int32_t c) {
    return rask_char_class((uint32_t)c, RASK_CLASS_CONTROL);
}

int64_t rask_char_is_alphanumeric(int32_t c) {
    return (rask_char_is_alphabetic(c) || rask_char_is_numeric(c)) ? 1 : 0;
}

int64_t rask_char_is_whitespace(int32_t c) {
    return str_is_white_space((uint32_t)c);
}

// std.primitives' ASCII half of the char table: fast, ASCII-only, and false
// for everything above 127 whatever its Unicode class says.
int64_t rask_char_is_ascii_alphabetic(int32_t c) {
    return ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z')) ? 1 : 0;
}

int64_t rask_char_is_ascii_digit(int32_t c) {
    return (c >= '0' && c <= '9') ? 1 : 0;
}

int64_t rask_char_is_ascii_hexdigit(int32_t c) {
    return ((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')
         || (c >= 'A' && c <= 'F')) ? 1 : 0;
}

int64_t rask_char_is_ascii_punctuation(int32_t c) {
    return ((c >= 0x21 && c <= 0x2F) || (c >= 0x3A && c <= 0x40)
         || (c >= 0x5B && c <= 0x60) || (c >= 0x7B && c <= 0x7E)) ? 1 : 0;
}

int64_t rask_char_to_ascii_lowercase(int32_t c) {
    return (c >= 'A' && c <= 'Z') ? c + 32 : c;
}

int64_t rask_char_to_ascii_uppercase(int32_t c) {
    return (c >= 'a' && c <= 'z') ? c - 32 : c;
}

int64_t rask_char_is_uppercase(int32_t c) {
    return rask_char_class((uint32_t)c, RASK_CLASS_UPPERCASE);
}

int64_t rask_char_is_lowercase(int32_t c) {
    return rask_char_class((uint32_t)c, RASK_CLASS_LOWERCASE);
}

int64_t rask_char_to_int(int32_t c) {
    return (int64_t)c;
}

int64_t rask_char_to_uppercase(int32_t c) {
    return (int64_t)rask_case_map_one((uint32_t)c, 1);
}

int64_t rask_char_to_lowercase(int32_t c) {
    return (int64_t)rask_case_map_one((uint32_t)c, 0);
}

int64_t rask_char_len_utf8(int32_t c) {
    if (c < 0x80) return 1;
    if (c < 0x800) return 2;
    if (c < 0x10000) return 3;
    return 4;
}

int64_t rask_char_eq(int32_t a, int32_t b) {
    return a == b ? 1 : 0;
}

// ─── StringBuilder ──────────────────────────────────────────
//
// Growable byte buffer backed by realloc. UTF-8 valid by construction
// (only string and char data enters through the API).

typedef struct {
    char  *data;
    int64_t len;
    int64_t cap;
} RaskStringBuilder;

int64_t rask_string_builder_new(void) {
    RaskStringBuilder *sb = (RaskStringBuilder *)rask_alloc(sizeof(RaskStringBuilder));
    *sb = (RaskStringBuilder){ .data = NULL };
    return (int64_t)(uintptr_t)sb;
}

int64_t rask_string_builder_with_capacity(int64_t cap) {
    RaskStringBuilder *sb = (RaskStringBuilder *)rask_alloc(sizeof(RaskStringBuilder));
    *sb = (RaskStringBuilder){ .data = (char *)rask_alloc((size_t)cap), .cap = cap };
    return (int64_t)(uintptr_t)sb;
}

// Grow through the tracked allocator, not bare realloc.
//
// The builder's handle came from `rask_alloc`, so every byte of it has to go
// back through the same door or the allocator's tally never balances. It didn't:
// the buffer grew with `realloc` and the whole thing was released with `free`,
// so `StringBuilder.new()` counted as an allocation and `build()` counted as
// nothing. Every program that formatted a string reported a leak it didn't have.
static void sb_grow(RaskStringBuilder *sb, int64_t extra) {
    int64_t needed = sb->len + extra;
    if (needed <= sb->cap) return;
    int64_t new_cap = sb->cap < 16 ? 16 : sb->cap;
    while (new_cap < needed) new_cap *= 2;
    sb->data = (char *)rask_realloc(sb->data, sb->cap, new_cap);
    sb->cap = new_cap;
}

void rask_string_builder_append(int64_t handle, int64_t str_ptr) {
    RaskStringBuilder *sb = (RaskStringBuilder *)(uintptr_t)handle;
    const RaskStr *s = (const RaskStr *)(uintptr_t)str_ptr;
    int64_t slen = str_len(s);
    if (slen <= 0) return;
    sb_grow(sb, slen);
    memcpy(sb->data + sb->len, str_data(s), (size_t)slen);
    sb->len += slen;
}

void rask_string_builder_append_char(int64_t handle, int64_t codepoint) {
    RaskStringBuilder *sb = (RaskStringBuilder *)(uintptr_t)handle;
    uint32_t cp = (uint32_t)codepoint;
    char buf[4];
    int n;
    if (cp < 0x80) {
        buf[0] = (char)cp; n = 1;
    } else if (cp < 0x800) {
        buf[0] = (char)(0xC0 | (cp >> 6));
        buf[1] = (char)(0x80 | (cp & 0x3F)); n = 2;
    } else if (cp < 0x10000) {
        buf[0] = (char)(0xE0 | (cp >> 12));
        buf[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        buf[2] = (char)(0x80 | (cp & 0x3F)); n = 3;
    } else {
        buf[0] = (char)(0xF0 | (cp >> 18));
        buf[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
        buf[2] = (char)(0x80 | ((cp >> 6) & 0x3F));
        buf[3] = (char)(0x80 | (cp & 0x3F)); n = 4;
    }
    sb_grow(sb, n);
    memcpy(sb->data + sb->len, buf, (size_t)n);
    sb->len += n;
}

// Consume the builder, return a string. Zero-copy when possible.
// Sized releases, so the byte tally comes back down too — `rask_free` is never
// told how much it released.
void rask_string_builder_free(int64_t handle) {
    RaskStringBuilder *sb = (RaskStringBuilder *)(uintptr_t)handle;
    if (!sb) return;
    rask_realloc(sb->data, sb->cap, 0);
    rask_realloc(sb, (int64_t)sizeof(RaskStringBuilder), 0);
}

void rask_string_builder_build(RaskStr *out, int64_t handle) {
    RaskStringBuilder *sb = (RaskStringBuilder *)(uintptr_t)handle;
    str_make(out, sb->data, sb->len);
    rask_string_builder_free(handle);
}

int64_t rask_string_builder_len(int64_t handle) {
    RaskStringBuilder *sb = (RaskStringBuilder *)(uintptr_t)handle;
    return sb->len;
}

int64_t rask_string_builder_is_empty(int64_t handle) {
    RaskStringBuilder *sb = (RaskStringBuilder *)(uintptr_t)handle;
    return sb->len == 0 ? 1 : 0;
}

// ─── Text units (std.strings/U1–U5) ────────────────────────────────────────
//
// The tables live in unicode_text.c, generated from the same crates the
// interpreter uses (scripts/gen_unicode_text). They used to be hand-written
// here and again in the interpreter, with a comment asking a human to keep the
// two copies in step.

static int str_is_regional_indicator(uint32_t c) {
    return c >= 0x1F1E6 && c <= 0x1F1FF;
}

// End of the grapheme cluster starting at byte `i` (UAX #29): CRLF stays
// together, marks and joiners attach to what precedes them, ZWJ glues emoji
// sequences, and regional indicators pair into one flag.
static int64_t str_grapheme_end(const char *d, int64_t len, int64_t i) {
    if (i >= len) return len;
    int64_t w;
    uint32_t first = str_decode_at(d, len, i, &w);
    int64_t j = i + w;

    if (first == '\r' && j < len && d[j] == '\n') return j + 1;

    // Prepend attaches to what follows, and chains: two in a row before a
    // base letter are still one cluster. Absorbing exactly one left the second
    // starting a cluster of its own, where the segmenter kept them together.
    if (rask_grapheme_is_prepend(first)) {
        while (j < len) {
            int64_t w2;
            uint32_t c = str_decode_at(d, len, j, &w2);
            j += w2;
            if (!rask_grapheme_is_prepend(c)) break;
        }
    }

    if (str_is_regional_indicator(first) && j < len) {
        int64_t w2;
        uint32_t next = str_decode_at(d, len, j, &w2);
        if (str_is_regional_indicator(next)) j += w2;
    }

    while (j < len) {
        int64_t w2;
        uint32_t c = str_decode_at(d, len, j, &w2);
        if (c == 0x200D) {                  // ZWJ — glue, then take what follows
            j += w2;
            if (j < len) {
                int64_t w3;
                str_decode_at(d, len, j, &w3);
                j += w3;
            }
            continue;
        }
        if (rask_grapheme_joins_left(c)) {
            j += w2;
            continue;
        }
        break;
    }
    return j;
}

// Columns one grapheme cluster occupies. A ZWJ sequence renders as a single
// glyph, so it counts once rather than summing its parts — 👨‍👩‍👧 is two
// columns, not six. Everything else is the sum of its scalars, which puts a
// base character's combining marks at zero.
static int64_t str_cluster_width(const char *d, int64_t len, int64_t start, int64_t end) {
    int64_t cols = 0;
    for (int64_t k = start; k < end; ) {
        int64_t w;
        uint32_t c = str_decode_at(d, len, k, &w);
        if (c == 0x200D) return 2;
        cols += rask_scalar_width(c);
        k += w;
    }
    return cols;
}

// Display columns (U2). ASCII is the byte length (U4) — the common case never
// touches a table.
int64_t rask_string_width(const RaskStr *s) {
    int64_t len = str_len(s);
    const char *d = str_data(s);
    if (rask_string_str_is_ascii(s)) {
        int64_t n = 0;
        for (int64_t i = 0; i < len; i++) {
            unsigned char c = (unsigned char)d[i];
            if (c >= 0x20 && c < 0x7F) n++;
        }
        return n;
    }
    int64_t cols = 0;
    int64_t i = 0;
    while (i < len) {
        int64_t end = str_grapheme_end(d, len, i);
        cols += str_cluster_width(d, len, i, end);
        i = end;
    }
    return cols;
}

// Cut to at most `cols` display columns, never inside a grapheme (U2).
void rask_string_truncate(RaskStr *out, const RaskStr *s, int64_t cols) {
    int64_t len = str_len(s);
    const char *d = str_data(s);
    if (cols <= 0 || len == 0) { rask_string_new(out); return; }

    int64_t used = 0;
    int64_t i = 0;
    while (i < len) {
        int64_t end = str_grapheme_end(d, len, i);
        int64_t gw = str_cluster_width(d, len, i, end);
        if (used + gw > cols) break;
        used += gw;
        i = end;
    }
    str_make(out, d, i);
}

// Reverse by graphemes (U2). Scalar reversal separated combining marks from
// the characters they sit on and tore ZWJ emoji sequences apart.
void rask_string_reverse(RaskStr *out, const RaskStr *s) {
    int64_t len = str_len(s);
    if (len == 0) { rask_string_new(out); return; }
    const char *d = str_data(s);
    char *buf = (char *)rask_alloc(len);
    int64_t written = len;
    int64_t i = 0;
    while (i < len) {
        int64_t end = str_grapheme_end(d, len, i);
        int64_t w = end - i;
        written -= w;
        for (int64_t k = 0; k < w; k++) buf[written + k] = d[i + k];
        i = end;
    }
    str_make(out, buf, len);
    rask_realloc(buf, len, 0);
}

// Where the grapheme cluster starting at byte `start` ends: what
// `graphemes()` walks with (U2). At or past the end, the length.
int64_t rask_string_grapheme_end_at(const RaskStr *s, int64_t start) {
    int64_t len = str_len(s);
    if (start >= len) return len;
    return str_grapheme_end(str_data(s), len, start);
}

// NFC (U5): canonical decomposition, canonical ordering, then canonical
// composition (UAX #15). ASCII is already normal, so the common case is a copy
// and never touches a table (U4).
void rask_string_normalized(RaskStr *out, const RaskStr *s) {
    int64_t len = str_len(s);
    const char *d = str_data(s);
    if (len == 0 || rask_string_str_is_ascii(s)) {
        str_make(out, d, len);
        return;
    }

    // Decompose. A scalar expands to at most 4 (Hangul LVT is 3, the longest
    // canonical decomposition is 2, applied recursively).
    int64_t cap = 0;
    for (int64_t i = 0; i < len; ) {
        int64_t w;
        str_decode_at(d, len, i, &w);
        i += w;
        cap += 4;
    }
    uint32_t *buf = (uint32_t *)rask_alloc(cap * (int64_t)sizeof(uint32_t));
    int64_t n = 0;
    for (int64_t i = 0; i < len; ) {
        int64_t w;
        uint32_t c = str_decode_at(d, len, i, &w);
        i += w;
        uint32_t parts[3];
        int k = rask_canonical_decompose(c, parts, 3);
        if (k == 0) {
            buf[n++] = c;
            continue;
        }
        // One more level covers every canonical decomposition in Unicode.
        for (int p = 0; p < k; p++) {
            uint32_t inner[3];
            int m = rask_canonical_decompose(parts[p], inner, 3);
            if (m == 0) buf[n++] = parts[p];
            else for (int q = 0; q < m; q++) buf[n++] = inner[q];
        }
    }

    // Canonical ordering: a stable sort of each combining run by class.
    for (int64_t i = 1; i < n; i++) {
        uint8_t ci = rask_ccc(buf[i]);
        if (ci == 0) continue;
        int64_t j = i;
        while (j > 0) {
            uint8_t cj = rask_ccc(buf[j - 1]);
            if (cj == 0 || cj <= ci) break;
            uint32_t t = buf[j - 1]; buf[j - 1] = buf[j]; buf[j] = t;
            j--;
        }
    }

    // Compose: hold the last starter, fold what follows into it when the pair
    // has a primary composite and nothing blocks it.
    int64_t outn = 0;
    int64_t starter = -1;
    uint8_t last_class = 0;
    for (int64_t i = 0; i < n; i++) {
        uint32_t c = buf[i];
        uint8_t k = rask_ccc(c);
        if (starter >= 0 && (last_class == 0 || last_class < k)) {
            uint32_t composed = rask_canonical_compose(buf[starter], c);
            if (composed != 0) {
                buf[starter] = composed;
                continue;
            }
        }
        if (k == 0) starter = outn;
        last_class = k;
        buf[outn++] = c;
    }

    // Back to UTF-8.
    char *bytes = (char *)rask_alloc(outn * 4);
    int64_t blen = 0;
    for (int64_t i = 0; i < outn; i++) {
        blen += str_encode_scalar(bytes + blen, buf[i]);
    }
    str_make(out, bytes, blen);
    rask_realloc(bytes, outn * 4, 0);
    rask_realloc(buf, cap * (int64_t)sizeof(uint32_t), 0);
}

// ─── cstring (std.strings, structure.c-interop) ─────────────────────────────
//
// An owned NUL-terminated copy of a Rask string, for the `const char*` half of
// the C surface — which is most of it: `fopen`, `dlopen`, `getenv`,
// `sqlite3_open`. There was no way to make one at all: `to_cstring` was
// `@unimplemented` and the alternative people reached for was writing `"…\0"`
// by hand (#949).
//
// A whole string's buffer does end in a NUL — `str_alloc_header` takes cap + 1
// and writes it — so `as_ptr` is not nonsense. What it can't do is refuse a
// string with an interior NUL, which C would silently read as a shorter string,
// and it owns nothing, so the pointer dies when the string does (#1118).
//
// The handle is a pointer to the malloc'd bytes, so `as_ptr` is the identity
// and the free is one call.

/// Byte offset of the first interior NUL, or -1 when there is none.
int64_t rask_string_first_nul(const RaskStr *s) {
    if (!s) return -1;
    const char *p = rask_string_ptr(s);
    int64_t n = rask_string_len(s);
    for (int64_t i = 0; i < n; i++) {
        if (p[i] == '\0') return i;
    }
    return -1;
}

/// Copy the bytes and terminate. The caller has checked for an interior NUL —
/// this is the half that allocates, so the check stays where the error type is.
int64_t rask_cstring_from_string(const RaskStr *s) {
    int64_t n = s ? rask_string_len(s) : 0;
    const char *p = s ? rask_string_ptr(s) : "";
    char *buf = (char *)rask_alloc((size_t)n + 1);
    if (n > 0) memcpy(buf, p, (size_t)n);
    buf[n] = '\0';
    return (int64_t)(uintptr_t)buf;
}

/// The `const char*` C sees. The handle already is one.
int64_t rask_cstring_as_ptr(int64_t cs) {
    return cs;
}

void rask_cstring_free(int64_t cs) {
    if (cs) rask_free((void *)(uintptr_t)cs);
}

/// The bytes up to the terminator. C promises nothing about their encoding, so
/// this is where the trip back stops being native: `string.from_utf8` validates
/// them, and it is one implementation both backends run.
RaskVec *rask_cstring_bytes(int64_t cs) {
    const char *p = (const char *)(uintptr_t)cs;
    int64_t n = p ? (int64_t)strlen(p) : 0;
    return rask_vec_from_bytes(p, n);
}
