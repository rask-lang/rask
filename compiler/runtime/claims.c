// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Claims (type.claims): building a claim's inputs, and the runner that calls a
// claim once per input.
//
// Each input is built from the shape its type's call site describes (the same
// shapes json.decode reads, value_shape.h), by making a choice wherever the
// type allows more than one value. Sampling reads those choices from bytes the
// claim's seed produces, shrinking from bytes the CLI cut down, and an
// exhaustive run from the digits of an index. Bytes past the end read as
// zero, and zero is always the smallest choice, so a shorter or lower byte
// string is a smaller input.

#include "rask_runtime.h"
#include "sim.h"
#include "value_shape.h"
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// ─── Choices ────────────────────────────────────────────────

#define SAMPLE_BYTES 1024

static uint8_t  ch_bytes[SAMPLE_BYTES];
static size_t   ch_len;
static size_t   ch_pos;
static int      ch_by_index;
static uint64_t ch_index;

// The bytes as the input used them: each draw written back as the value it
// chose, so `0x15` read for a one-in-four choice is reported as `0x01`. The
// shrinker keeps what the runner reports, so bytes that mean nothing to the
// input reach their smallest in one round instead of one step per round.
static uint8_t ch_used[SAMPLE_BYTES];

static uint8_t next_byte(void) {
    uint8_t b = ch_pos < ch_len ? ch_bytes[ch_pos] : 0;
    if (ch_pos < SAMPLE_BYTES) ch_used[ch_pos] = b;
    ch_pos++;
    return b;
}

static uint64_t draw(uint64_t bound) {
    if (bound <= 1) return 0;
    if (ch_by_index) {
        uint64_t digit = ch_index % bound;
        ch_index /= bound;
        return digit;
    }
    size_t start = ch_pos;
    uint64_t v = 0;
    for (uint64_t max = bound - 1; max; max >>= 8) {
        v = (v << 8) | next_byte();
    }
    v %= bound;
    uint64_t rest = v;
    for (size_t i = ch_pos; i-- > start;) {
        if (i < SAMPLE_BYTES) ch_used[i] = (uint8_t)rest;
        rest >>= 8;
    }
    return v;
}

static int64_t zigzag(uint64_t z) {
    return (int64_t)(z >> 1) ^ -(int64_t)(z & 1);
}

static int64_t sign_extend(uint64_t v, int64_t bits) {
    if (bits >= 64) return (int64_t)v;
    uint64_t sign = 1ULL << (bits - 1);
    v &= (sign << 1) - 1;
    return (int64_t)((v ^ sign) - sign);
}

static uint64_t raw_bits(int64_t bits) {
    uint64_t v = 0;
    for (int64_t i = 0; i < bits; i += 8) {
        v = (v << 8) | next_byte();
    }
    return v;
}

// An integer of `bits` width. Mostly small, sometimes anything: a claim about
// `u32` is usually broken first near zero or at the edges.
static int64_t draw_int(int64_t bits, int is_signed) {
    if (ch_by_index) {
        uint64_t v = draw(bits >= 64 ? UINT64_MAX : 1ULL << bits);
        return is_signed ? sign_extend(v, bits) : (int64_t)v;
    }
    if (draw(4) < 3) {
        uint64_t z = draw(33);
        return is_signed ? zigzag(z) : (int64_t)z;
    }
    uint64_t v = raw_bits(bits);
    return is_signed ? sign_extend(v, bits) : (int64_t)v;
}

// Finite floats only. NaN and the infinities break every equality law, so a
// claim about floats is written with tolerances and NaN is its own claim.
static double draw_float(void) {
    switch (draw(4)) {
    case 0:
        return (double)zigzag(draw(33));
    case 1:
        return (double)zigzag(draw(2001)) / (double)(1 + draw(100));
    case 2: {
        uint64_t bits = raw_bits(64);
        double d;
        memcpy(&d, &bits, sizeof d);
        return isfinite(d) ? d : 0.0;
    }
    default: {
        static const double edges[] = { 0.0, -0.0, 0.5, 1e-9, 1e9, 2.2250738585072014e-308,
                                        1.7976931348623157e308 };
        return edges[draw(sizeof edges / sizeof edges[0])];
    }
    }
}

// How the inputs print, one `name = value` per input, in the order the claim
// takes them. Lowering renders each through the type's Debug.
static char  *note_buf;
static size_t note_len;
static size_t note_cap;

static void note_append(const char *text, size_t n) {
    if (note_len + n + 1 > note_cap) {
        size_t cap = note_cap ? note_cap * 2 : 256;
        while (cap < note_len + n + 1) cap *= 2;
        char *grown = realloc(note_buf, cap);
        if (!grown) return;
        note_buf = grown;
        note_cap = cap;
    }
    memcpy(note_buf + note_len, text, n);
    note_len += n;
    note_buf[note_len] = '\0';
}

void rask_claim_note_input(const RaskStr *text) {
    if (note_len > 0) note_append(", ", 2);
    note_append(rask_string_ptr(text), (size_t)rask_string_len(text));
}

// ─── Building a value from its shape ────────────────────────

// Past this depth a list, map, string or optional is empty, so a type that
// holds itself through a `Vec` still ends.
#define MAX_DEPTH 8

static int64_t prim_bits(int64_t kind, int *is_signed) {
    *is_signed = kind >= RASK_JSHAPE_I8 && kind <= RASK_JSHAPE_I64;
    switch (kind) {
    case RASK_JSHAPE_I8: case RASK_JSHAPE_U8: return 8;
    case RASK_JSHAPE_I16: case RASK_JSHAPE_U16: return 16;
    case RASK_JSHAPE_I32: case RASK_JSHAPE_U32: return 32;
    default: return 64;
    }
}

static void store_int(void *dst, int64_t width, int64_t v) {
    switch (width) {
    case 1: { int8_t x = (int8_t)v; memcpy(dst, &x, 1); break; }
    case 2: { int16_t x = (int16_t)v; memcpy(dst, &x, 2); break; }
    case 4: { int32_t x = (int32_t)v; memcpy(dst, &x, 4); break; }
    default: memcpy(dst, &v, 8); break;
    }
}

// A few characters that break text handling, more often than random ones would.
static const uint32_t ALPHABET[] = { 'a', 'b', 'Z', '0', ' ', '\n', 0xE9 /* é */, '"' };
#define ALPHABET_LEN (sizeof ALPHABET / sizeof ALPHABET[0])

static uint32_t draw_char(void) {
    return ALPHABET[draw(ALPHABET_LEN)];
}

// How many elements one input's lists, maps and strings may hold between
// them, drawn from the input's first byte: four per unit, so up to 1020.
// One in four stopping each list keeps a flat one short, but a type that
// holds itself through two of them (`Alpha` a `Vec<Beta>`, `Beta` a
// `Map<string, Alpha>`) has about nine children per level and grows until
// the bytes run out. Every such input then read every byte, so no shorter
// byte string counted as smaller and shrinking crawled one byte per round
// (#2383). With the budget a choice of its own, the shrinker lowers that one
// byte and the input shrinks with it; a claim that needs a big input still
// gets one from most samples.
#define ELEMENTS_PER_UNIT 4

static int64_t elements_left;

// Where the bytes the current element may read end. Each element of a list
// or map is held to half the elements and half the bytes left, so the first
// one's subtree can't use them all and leave its siblings none. Without it a
// `Vec<Beta>` whose `Beta` holds a `Map<string, Alpha>` came out with one
// map entry whose value ate every byte, and a claim about a wide top level
// held for a thousand samples (#2402).
static size_t bytes_end;

// Hands the next element its share; `leave_element` gives back what it
// didn't use.
struct Share { int64_t left; size_t end; };

static struct Share enter_element(void) {
    struct Share outer = { elements_left, bytes_end };
    elements_left /= 2;
    if (ch_pos < bytes_end) bytes_end = ch_pos + (bytes_end - ch_pos) / 2;
    return outer;
}

static void leave_element(struct Share outer, int64_t given) {
    elements_left = outer.left - (given - elements_left);
    bytes_end = outer.end;
}

// Whether a list, map or string takes another element: one in four stops it.
// The byte is read even when the depth or the budget stops the list anyway:
// a list that ended for free would make a bigger value read fewer bytes than
// a smaller one, and the shrinker, which keeps whichever reads fewer, would
// settle on the bigger.
static int another(int depth) {
    int wants = draw(4) != 0;
    if (!wants) return 0;
    if (depth >= MAX_DEPTH || elements_left <= 0 || ch_pos > bytes_end) {
        // Reported as zero, the smallest byte that stops it: the byte chose
        // nothing, and a leftover one would cost the shrinker a round.
        if (!ch_by_index && ch_pos - 1 < SAMPLE_BYTES) ch_used[ch_pos - 1] = 0;
        return 0;
    }
    elements_left--;
    return 1;
}

static void fill(void *dst, RaskJsonShape *shape, int depth);

// Set when a type's own `decode` refused the input being built.
static int input_refused;

static void fill_string(void *dst, int depth) {
    char buf[256];
    size_t n = 0;
    while (n + 4 <= sizeof buf && another(depth)) {
        uint32_t c = draw_char();
        if (c < 0x80) {
            buf[n++] = (char)c;
        } else {
            buf[n++] = (char)(0xC0 | (c >> 6));
            buf[n++] = (char)(0x80 | (c & 0x3F));
        }
    }
    RaskStr s;
    rask_string_from_bytes(&s, buf, (int64_t)n);
    memcpy(dst, &s, sizeof s);
}

static void fill_container_elems(RaskJsonShape *shape, int depth, void *container, int is_map) {
    int64_t slot = shape->slot;
    char stack_slot[64];
    char *cell = slot <= (int64_t)sizeof stack_slot ? stack_slot : (char *)rask_alloc(slot);
    while (another(depth)) {
        memset(cell, 0, (size_t)slot);
        struct Share outer = enter_element();
        int64_t given = elements_left;
        if (is_map) {
            // A string key unless the shape names another; those are
            // primitives, at most 16 bytes.
            _Alignas(16) char key[16] = { 0 };
            if (shape->key) {
                fill(key, shape->key, depth + 1);
            } else {
                fill_string(key, depth + 1);
            }
            fill(cell, shape->elem, depth + 1);
            rask_map_insert((RaskMap *)container, key, cell);
        } else {
            fill(cell, shape->elem, depth + 1);
            rask_vec_push((RaskVec *)container, cell);
        }
        leave_element(outer, given);
    }
    if (cell != stack_slot) rask_free(cell);
}

static void fill(void *dst, RaskJsonShape *shape, int depth) {
    // A type inside itself sits behind a Vec, Map or `T?`, and those stop
    // growing with depth, so following the reference ends.
    if (shape && shape->kind == RASK_JSHAPE_REF) shape = shape->elem;
    if (!shape) return;
    switch (shape->kind) {
    case RASK_JSHAPE_BOOL:
        store_int(dst, 1, (int64_t)draw(2));
        return;
    case RASK_JSHAPE_F32: {
        float f = (float)draw_float();
        memcpy(dst, &f, sizeof f);
        return;
    }
    case RASK_JSHAPE_F64: {
        double d = draw_float();
        memcpy(dst, &d, sizeof d);
        return;
    }
    case RASK_JSHAPE_CHAR: {
        uint32_t c = draw_char();
        memcpy(dst, &c, sizeof c);
        return;
    }
    case RASK_JSHAPE_STRING:
        fill_string(dst, depth);
        return;
    case RASK_JSHAPE_VEC: {
        RaskVec *v = rask_vec_with_capacity(shape->slot, 0, shape->elem_owned,
                                            shape->n_elem_owned, shape->elem_align);
        fill_container_elems(shape, depth, v, 0);
        memcpy(dst, &v, sizeof v);
        return;
    }
    case RASK_JSHAPE_MAP: {
        RaskMap *m = shape->key
            ? rask_map_new(shape->key->slot, shape->slot, NULL, 0, shape->key->slot,
                           shape->elem_owned, shape->n_elem_owned, shape->elem_align)
            : rask_map_new_string_keys(16, shape->slot, rask_elem_strs_one, 1, 0,
                                       shape->elem_owned, shape->n_elem_owned,
                                       shape->elem_align);
        fill_container_elems(shape, depth, m, 1);
        memcpy(dst, &m, sizeof m);
        return;
    }
    case RASK_JSHAPE_OPT: {
        // An exhaustive walk spends one digit on present-or-not; sampling makes
        // `none` one input in four.
        int present = ch_by_index ? draw(2) == 1 : (depth < MAX_DEPTH && draw(4) != 0);
        *(uint8_t *)dst = present ? RASK_TAG_PRESENT : RASK_TAG_ABSENT;
        if (present) fill((char *)dst + shape->payload_offset, shape->elem, depth + 1);
        return;
    }
    case RASK_JSHAPE_STRUCT:
        for (int32_t i = 0; i < shape->nfields; i++) {
            struct RaskJsonField *f = &shape->fields[i];
            // A field the wire form leaves out takes its default, as in a
            // decode: a claim gets the values a decode could build.
            if (f->flags & RASK_JFIELD_NOT_SERIALIZED) {
                if (f->fill) f->fill((char *)dst + f->offset);
                continue;
            }
            fill((char *)dst + f->offset, f->shape, depth);
        }
        return;
    case RASK_JSHAPE_GENERATED:
        if (shape->generate) shape->generate(dst);
        return;
    case RASK_JSHAPE_CUSTOM: {
        // Built the way a decode builds it: the wire value first, then the
        // type's own `decode`. One it refuses isn't an input a decode could
        // have made, so the input is discarded (type.claims/CL5).
        int64_t size = shape->wire_size > 16 ? shape->wire_size : 16;
        void *wire = rask_alloc(size);
        memset(wire, 0, (size_t)size);
        fill(wire, shape->elem, depth);
        int64_t refused = shape->custom(wire, dst);
        rask_free(wire);
        if (refused) {
            input_refused = 1;
            rask_panic("the type's own decode refused this input");
        }
        return;
    }
    case RASK_JSHAPE_RESULT: {
        uint64_t failed = draw(2);
        *(uint8_t *)dst = failed ? RASK_TAG_ABSENT : RASK_TAG_PRESENT;
        fill((char *)dst + shape->payload_offset, failed ? shape->err : shape->elem, depth + 1);
        return;
    }
    case RASK_JSHAPE_I128:
    case RASK_JSHAPE_U128: {
        int is_signed = shape->kind == RASK_JSHAPE_I128;
        int64_t low = draw_int(64, is_signed);
        int64_t high = is_signed && low < 0 ? -1 : 0;
        // Now and then a value past 64 bits, where a narrowing bug shows.
        if (!ch_by_index && draw(8) == 0) high = (int64_t)raw_bits(64);
        memcpy(dst, &low, 8);
        memcpy((char *)dst + 8, &high, 8);
        return;
    }
    case RASK_JSHAPE_ARRAY:
        for (int64_t i = 0; i < shape->count; i++) {
            fill((char *)dst + i * shape->slot, shape->elem, depth);
        }
        return;
    case RASK_JSHAPE_ENUM: {
        if (shape->nvariants == 0) return;
        struct RaskJsonVariant *v = &shape->variants[draw((uint64_t)shape->nvariants)];
        store_int((char *)dst + shape->tag_offset, shape->tag_width, v->tag);
        fill(dst, v->payload, depth);
        return;
    }
    default: {
        int is_signed;
        int64_t bits = prim_bits(shape->kind, &is_signed);
        store_int(dst, bits / 8, draw_int(bits, is_signed));
        return;
    }
    }
}

// How many index values an exhaustive walk of `shape` takes, 0 when it can't be
// walked. `*distinct` is how many different values those cover: a sum spends a
// digit on the branch and as many as its widest branch after it, so the
// narrower branches leave digits unused (claims.c skips those as repeats).
static uint64_t walk_of(RaskJsonShape *shape, uint64_t *distinct) {
    if (!shape) { *distinct = 1; return 1; }
    switch (shape->kind) {
    case RASK_JSHAPE_BOOL: *distinct = 2; return 2;
    case RASK_JSHAPE_I8: case RASK_JSHAPE_U8: *distinct = 256; return 256;
    case RASK_JSHAPE_OPT: {
        uint64_t d, w = walk_of(shape->elem, &d);
        if (!w) return 0;
        *distinct = d + 1;
        return w > UINT64_MAX / 2 ? 0 : 2 * w;
    }
    case RASK_JSHAPE_STRUCT: {
        uint64_t w = 1, n = 1;
        for (int32_t i = 0; i < shape->nfields; i++) {
            uint64_t d, fw = walk_of(shape->fields[i].shape, &d);
            if (!fw || w > UINT64_MAX / fw) return 0;
            w *= fw;
            n *= d;
        }
        *distinct = n;
        return w;
    }
    case RASK_JSHAPE_ARRAY: {
        uint64_t w = 1, n = 1;
        for (int64_t i = 0; i < shape->count; i++) {
            uint64_t d, ew = walk_of(shape->elem, &d);
            if (!ew || w > UINT64_MAX / ew) return 0;
            w *= ew;
            n = d && n > UINT64_MAX / d ? UINT64_MAX : n * d;
        }
        *distinct = n;
        return w;
    }
    case RASK_JSHAPE_RESULT: {
        uint64_t dok, dfail;
        uint64_t wok = walk_of(shape->elem, &dok), wfail = walk_of(shape->err, &dfail);
        if (!wok || !wfail) return 0;
        *distinct = dok + dfail;
        uint64_t widest = wok > wfail ? wok : wfail;
        return widest > UINT64_MAX / 2 ? 0 : 2 * widest;
    }
    case RASK_JSHAPE_ENUM: {
        uint64_t widest = 1, n = 0;
        for (int32_t i = 0; i < shape->nvariants; i++) {
            uint64_t d, vw = walk_of(shape->variants[i].payload, &d);
            if (!vw) return 0;
            if (vw > widest) widest = vw;
            n += d;
        }
        *distinct = n;
        if (widest > UINT64_MAX / (uint64_t)shape->nvariants) return 0;
        return widest * (uint64_t)shape->nvariants;
    }
    default:
        return 0;
    }
}

// The input's walk so far: every `claims.input` multiplies its own in.
static uint64_t input_walk;
static uint64_t input_distinct;

// `claims.input<T>(name)`: build one input of the shape `shape` at `dst`.
void rask_claim_fill(void *dst, RaskJsonShape *shape) {
    uint64_t d, w = walk_of(shape, &d);
    if (!w || !input_walk || input_walk > UINT64_MAX / w) {
        input_walk = 0;
    } else {
        input_walk *= w;
        input_distinct *= d;
    }
    fill(dst, shape, 0);
}

uint64_t rask_claim_below(uint64_t n) {
    return draw(n);
}

// The last statement of every claim body calls this (type.claims/CL5): a body
// that returned before it discarded its input.
static int body_done;

void rask_claim_reached_end(void) {
    body_done = 1;
}

// ─── Step budget (type.claims/D2) ───────────────────────────
//
// Counted, never timed, so an input that runs out does so at the same place
// every build. Sim runs one task at a time, so a plain counter is exact.

static int64_t steps;
static int64_t step_budget;
static int     over_budget;

void rask_claim_step(void) {
    if (step_budget > 0 && ++steps > step_budget) {
        // Off before unwinding: `ensure` blocks run instrumented code too.
        step_budget = 0;
        over_budget = 1;
        rask_panic("the input ran past the claim's step budget");
    }
}

// ─── Runner ─────────────────────────────────────────────────

#define DEFAULT_SAMPLES 1000
// An exhaustive run walks index digits, and a sum type's branches leave
// unused digits, so the walk can be longer than the domain it covers.
#define MAX_WALK (1LL << 20)

// Read by `rask_claim_start`, before sim seals the environment (sim/B4) and
// before any Rask code runs. Not a load-time constructor, for the reason
// `rask_test_take_record_mark` gives.
static int64_t cfg_samples = DEFAULT_SAMPLES;
static int64_t cfg_shrink_claim = -1;
static int64_t cfg_shrink_input = -1;
static char   *cfg_shrink_path;
static uint64_t cfg_seed_offset;
static char    *cfg_only;   // ",2,5,": run only these claims; NULL runs all

static void claim_config_take(void) {
    const char *n = getenv("RASK_CLAIM_SAMPLES");
    if (n && *n) cfg_samples = strtoll(n, NULL, 10);
    // `<claim>:<input>:<path>`: run only that claim, on the candidates in
    // <path>, under the sim seed input <input> ran with.
    const char *shrink = getenv("RASK_CLAIM_SHRINK");
    if (shrink && *shrink) {
        char *end;
        cfg_shrink_claim = strtoll(shrink, &end, 10);
        if (*end == ':') cfg_shrink_input = strtoll(end + 1, &end, 10);
        if (*end == ':') cfg_shrink_path = strdup(end + 1);
    }
    // `--claim-seeds`: the k-th seed past the build's own.
    const char *offset = getenv("RASK_CLAIM_SEED_OFFSET");
    if (offset && *offset) cfg_seed_offset = strtoull(offset, NULL, 10);
    // The claims whose verdicts weren't cached (type.claims/D4), by index.
    const char *only = getenv("RASK_CLAIM_ONLY");
    if (only && *only) {
        size_t n = strlen(only);
        cfg_only = malloc(n + 3);
        if (cfg_only) snprintf(cfg_only, n + 3, ",%s,", only);
    }
    unsetenv("RASK_CLAIM_ONLY");
    unsetenv("RASK_CLAIM_SAMPLES");
    unsetenv("RASK_CLAIM_SHRINK");
    unsetenv("RASK_CLAIM_SEED_OFFSET");
}

static uint64_t mix(uint64_t x) {
    x += 0x9e3779b97f4a7c15ULL;
    x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ULL;
    x = (x ^ (x >> 27)) * 0x94d049bb133111ebULL;
    return x ^ (x >> 31);
}

static uint64_t input_sim_seed(uint64_t claim_seed, int64_t input) {
    return mix(claim_seed ^ mix((uint64_t)input * 2 + 1));
}

static void sample_bytes(uint64_t claim_seed, int64_t input) {
    uint64_t state = mix(claim_seed ^ mix((uint64_t)input * 2));
    for (size_t i = 0; i < SAMPLE_BYTES; i += 8) {
        state = mix(state);
        memcpy(ch_bytes + i, &state, 8);
    }
    ch_len = SAMPLE_BYTES;
}

enum { OUT_PASS, OUT_FAIL, OUT_DISCARD, OUT_REFUSED, OUT_BUDGET, OUT_REPEAT };

static const char *outcome_name(int out) {
    switch (out) {
    case OUT_PASS: return "pass";
    case OUT_FAIL: return "fail";
    case OUT_DISCARD: return "discard";
    case OUT_REFUSED: return "refused";
    case OUT_BUDGET: return "budget";
    default: return "repeat";
    }
}

// Whether the input just run met another task, the clock or simulated I/O:
// each of those is a step of sim's scheduler.
static int reached_scheduling_point(void) {
#ifdef RASK_SIM
    return rask_sim_step() > 0;
#else
    return 0;
#endif
}

// One input, from choices already in place. `*msg` is malloc'd or NULL.
static int run_input(void (*fn)(void), uint64_t sim_seed, int64_t budget, char **msg) {
    *msg = NULL;
    ch_pos = 0;
    note_len = 0;
    if (note_buf) note_buf[0] = '\0';
    steps = 0;
    step_budget = budget;
    over_budget = 0;
    input_refused = 0;
    body_done = 0;
    // An exhaustive walk only reaches shapes without lists, so it spends no
    // digit on a budget.
    elements_left = ch_by_index ? INT64_MAX : (int64_t)draw(256) * ELEMENTS_PER_UNIT;
    bytes_end = ch_by_index ? SIZE_MAX : SAMPLE_BYTES;
#ifdef RASK_SIM
    if (!rask_sim_reseed(sim_seed)) {
        *msg = strdup("a task the previous input started was still running when this one began; "
                      "a claim has to join every task it spawns");
        return OUT_FAIL;
    }
#else
    (void)sim_seed;
#endif
    int expects_fail = 0;
    int outcome = rask_test_call(fn, msg, &expects_fail);
    step_budget = 0;
    rask_await_detached_tasks();
    if (ch_by_index && ch_index != 0) return OUT_REPEAT;
    if (over_budget) return OUT_BUDGET;
    if (input_refused) return OUT_REFUSED;
    if (outcome == RASK_TEST_SKIPPED) return OUT_DISCARD;
    if (outcome == RASK_TEST_PASSED && !body_done) return OUT_DISCARD;
    return outcome == RASK_TEST_FAILED ? OUT_FAIL : OUT_PASS;
}

// Every byte the input read, the zeros past the end included: cutting a
// trailing byte off doesn't make an input smaller when it reads it anyway.
static void print_hex_used(void) {
    size_t used = ch_pos < SAMPLE_BYTES ? ch_pos : SAMPLE_BYTES;
    for (size_t i = 0; i < used; i++) printf("%02x", ch_used[i]);
}

static void print_input_fields(int out, const char *msg) {
    printf("\"result\":\"%s\",\"input\":\"", outcome_name(out));
    rask_test_json_escaped(note_buf ? note_buf : "");
    printf("\",\"error\":\"");
    rask_test_json_escaped(msg ? msg : "");
    printf("\",\"choices\":\"");
    if (!ch_by_index) print_hex_used();
    printf("\"");
}

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    return -1;
}

static size_t parse_hex(const char *line, uint8_t *out) {
    size_t n = 0;
    for (const char *p = line; p[0] && p[1] && hex_val(p[0]) >= 0 && hex_val(p[1]) >= 0; p += 2) {
        if (n == SAMPLE_BYTES) break;
        out[n++] = (uint8_t)(hex_val(p[0]) * 16 + hex_val(p[1]));
    }
    return n;
}

// Whether the bytes the input just used come before `bar`: shorter first,
// then lower, the order the shrinker keeps.
static int used_before(const uint8_t *bar, size_t bar_len) {
    size_t used = ch_pos < SAMPLE_BYTES ? ch_pos : SAMPLE_BYTES;
    if (used != bar_len) return used < bar_len;
    return memcmp(ch_used, bar, used) < 0;
}

// One edit of a shrink pass, applied to `cur` into `out`. 0 when it doesn't
// fit `cur` any more (an earlier edit in the pass made it shorter).
//   d <i> <n>        delete n bytes at i
//   z <i> <n>        zero n bytes at i
//   s <i> <v>        set byte i to v
//   w <i> <w> <k>    lower the w-byte big-endian number at i by 2^k
static int apply_edit(const char *line, const uint8_t *cur, size_t cur_len, uint8_t *out, size_t *out_len) {
    char op;
    long long i, a, k = 0;
    int got = sscanf(line, "%c %lld %lld %lld", &op, &i, &a, &k);
    if (got < 3 || i < 0 || a < 0) return 0;
    size_t at = (size_t)i, n = (size_t)a;
    memcpy(out, cur, cur_len);
    *out_len = cur_len;
    switch (op) {
    case 'd':
        if (at + n > cur_len) return 0;
        memmove(out + at, cur + at + n, cur_len - at - n);
        *out_len = cur_len - n;
        return 1;
    case 'z':
        if (at + n > cur_len) return 0;
        memset(out + at, 0, n);
        return 1;
    case 's':
        if (at >= cur_len || n > 255) return 0;
        out[at] = (uint8_t)n;
        return 1;
    case 'w': {
        if (got < 4 || n < 1 || n > 8 || at + n > cur_len || k < 0 || k >= (long long)(8 * n)) return 0;
        uint64_t v = 0;
        for (size_t j = 0; j < n; j++) v = (v << 8) | cur[at + j];
        uint64_t step = 1ULL << k;
        if (v < step) return 0;
        v -= step;
        for (size_t j = n; j-- > 0;) { out[at + j] = (uint8_t)v; v >>= 8; }
        return 1;
    }
    default:
        return 0;
    }
}

// Shorter first, then lower: the order the shrinker keeps.
static int bytes_before(const uint8_t *a, size_t a_len, const uint8_t *b, size_t b_len) {
    if (a_len != b_len) return a_len < b_len;
    return memcmp(a, b, a_len) < 0;
}

// Shrink mode, one greedy pass. The file's first line is the smallest failing
// input so far, each line after it an edit. Every edit is applied to the best
// input the pass has reached, and kept when the result still fails and used
// fewer or lower bytes. One record per edit kept. A pass over a tree and an
// integer after it shrinks both, where taking one step per run spent the
// shrinker's rounds on the tree (#2401).
//
// A candidate's input can read more bytes than the candidate holds (a
// deleted byte read anyway, as a zero), so failing alone isn't enough: what
// it used is compared.
static int64_t run_candidates(void (*fn)(void), const char *name, uint64_t seed, int64_t budget) {
    FILE *f = fopen(cfg_shrink_path, "r");
    if (!f) {
        fprintf(stderr, "claims: can't read shrink candidates from %s\n", cfg_shrink_path);
        return 1;
    }
    static char line[2 * SAMPLE_BYTES + 8];
    static uint8_t cur[SAMPLE_BYTES];
    static uint8_t cand[SAMPLE_BYTES];
    size_t cur_len = fgets(line, sizeof line, f) ? parse_hex(line, cur) : 0;
    int64_t j = 0;
    while (fgets(line, sizeof line, f)) {
        size_t cand_len;
        if (!apply_edit(line, cur, cur_len, cand, &cand_len)) continue;
        if (!bytes_before(cand, cand_len, cur, cur_len)) continue;
        memcpy(ch_bytes, cand, cand_len);
        ch_len = cand_len;
        char *msg;
        int out = run_input(fn, input_sim_seed(seed, cfg_shrink_input), budget, &msg);
        if (out == OUT_FAIL && used_before(cur, cur_len)) {
            printf("%s{\"claim\":\"", rask_test_record_mark());
            rask_test_json_escaped(name);
            printf("\",\"candidate\":%lld,", (long long)j++);
            print_input_fields(out, msg);
            printf("}\n");
            fflush(stdout);
            cur_len = ch_pos < SAMPLE_BYTES ? ch_pos : SAMPLE_BYTES;
            memcpy(cur, ch_used, cur_len);
        }
        free(msg);
    }
    fclose(f);
    return 0;
}

void rask_claim_start(void) {
    claim_config_take();
    rask_test_take_record_mark();
#ifdef RASK_SIM
    rask_sim_begin(0, 10000000);
#endif
}

int64_t rask_claim_run(void (*fn)(void), const char *name, int64_t seed, int64_t budget) {
    static int64_t claim_index;
    int64_t me = claim_index++;
    if (cfg_only) {
        char want[32];
        snprintf(want, sizeof want, ",%lld,", (long long)me);
        if (!strstr(cfg_only, want)) return 0;
    }
    if (cfg_seed_offset) seed = (int64_t)mix((uint64_t)seed ^ mix(cfg_seed_offset));
    if (cfg_shrink_claim >= 0) {
        if (me != cfg_shrink_claim) return 0;
        ch_by_index = 0;
        return run_candidates(fn, name, (uint64_t)seed, budget);
    }

    // The first input is the one every choice at zero builds, run as index 0
    // of an exhaustive walk. Building it measures the walk the claim's inputs
    // take; when that's small enough the walk carries on, and otherwise the
    // rest are sampled.
    int exhaustive = 1;
    int64_t walk = 1;
    uint64_t distinct = 1;
    int64_t tried = 0, discarded = 0, refused = 0, budget_hits = 0;
    char *budget_input = NULL;
    int failed = 0;
    int scheduled = 0;

    for (int64_t i = 0; i < walk; i++) {
        if (exhaustive) {
            ch_by_index = 1;
            ch_index = (uint64_t)i;
        } else {
            ch_by_index = 0;
            sample_bytes((uint64_t)seed, i);
        }
        input_walk = 1;
        input_distinct = 1;
        char *msg;
        int out = run_input(fn, input_sim_seed((uint64_t)seed, i), budget, &msg);
        if (i == 0 && !scheduled) {
            exhaustive = input_walk > 0 && input_walk <= MAX_WALK;
            walk = exhaustive ? (int64_t)input_walk : cfg_samples;
            distinct = input_distinct;
        }
        if (out != OUT_FAIL && reached_scheduling_point()) scheduled = 1;
        // Every input under one schedule isn't every input: the schedule and
        // the faults are choices too, and they're sampled (type.claims/V2).
        if (exhaustive && scheduled && out != OUT_FAIL) {
            free(msg);
            exhaustive = 0;
            walk = cfg_samples;
            tried = discarded = refused = budget_hits = 0;
            free(budget_input);
            budget_input = NULL;
            i = -1;
            continue;
        }
        // Another seed changes nothing about a claim walked in full.
        if (cfg_seed_offset && exhaustive) {
            free(msg);
            break;
        }
        if (out == OUT_REPEAT) {
            free(msg);
            continue;
        }
        tried++;
        if (out == OUT_DISCARD) discarded++;
        if (out == OUT_REFUSED) refused++;
        if (out == OUT_BUDGET && budget_hits++ == 0 && note_buf) budget_input = strdup(note_buf);
        if (out == OUT_FAIL) {
            printf("%s{\"claim\":\"", rask_test_record_mark());
            rask_test_json_escaped(name);
            printf("\",\"index\":%lld,", (long long)i);
            print_input_fields(out, msg);
            printf("}\n");
            failed = 1;
            free(msg);
            break;
        }
        free(msg);
    }
    ch_by_index = 0;

    printf("%s{\"claim\":\"", rask_test_record_mark());
    rask_test_json_escaped(name);
    printf("\",\"done\":true,\"mode\":\"%s\",\"tried\":%lld,\"distinct\":%llu,\"discarded\":%lld,"
           "\"refused\":%lld,\"over_budget\":%lld,\"scheduled\":%s,\"budget_input\":\"",
           exhaustive ? "all" : "sampled", (long long)tried, (unsigned long long)distinct,
           (long long)discarded, (long long)refused, (long long)budget_hits, scheduled ? "true" : "false");
    rask_test_json_escaped(budget_input ? budget_input : "");
    printf("\",\"failed\":%s}\n", failed ? "true" : "false");
    fflush(stdout);
    free(budget_input);
    return failed;
}
