// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// JSON value tree + shape-driven typed decoding.
//
// Two halves. The parser turns a string into a RaskJsonVal tree (RFC 8259,
// nesting and all). The decoder walks that tree against a *shape* — a
// description of the target type the compiler builds at the call site — and
// writes the fields straight into the destination's storage.
//
// The shape exists because the codegen backend has no reflection at runtime.
// `json.decode<User>(s)` lowers to a handful of rask_json_shape_* calls that
// spell out User's fields (name, offset, kind), then one rask_json_decode_into.
// Nesting, arrays, and maps recurse here in C instead of unrolling into MIR.

#include "rask_runtime.h"
#include "value_shape.h"

#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// ─── Value tree ───────────────────────────────────────────────────

struct RaskJsonVal {
    uint8_t kind;
    union {
        int8_t b;
        double num;
        RaskStr str;
        struct {
            RaskJsonVal **items;
            int32_t len;
            int32_t cap;
        } arr;
        struct {
            RaskStr *keys;
            RaskJsonVal **vals;
            int32_t len;
            int32_t cap;
        } obj;
    } as;
};

// Nesting cap. The parser recurses, so a hostile "[[[[[…" would otherwise walk
// off the stack before it ever reached the decoder.
#define JSON_MAX_DEPTH 256

// ─── Error reporting ──────────────────────────────────────────────

static _Thread_local char json_err_msg[512];
// Where a refusal happened, as the decoders word a path (`field ports[1]`).
static _Thread_local char json_err_path[256];
static _Thread_local int64_t json_err_kind = RASK_JSON_OK;

static void json_fail(int64_t kind, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(json_err_msg, sizeof(json_err_msg), fmt, ap);
    va_end(ap);
    json_err_kind = kind;
}

int64_t rask_json_error_kind(void) {
    return json_err_kind;
}

// The message of the failed decode, or where it happened (a refusal keeps the
// two apart).
void rask_json_error_message(RaskStr *out, int64_t part) {
    const char *text = part == RASK_JSON_TEXT_PATH ? json_err_path : json_err_msg;
    rask_string_from_bytes(out, text, (int64_t)strlen(text));
}

// ─── Parser ───────────────────────────────────────────────────────

typedef struct {
    const char *p;
    const char *end;
    int depth;
} JsonScan;

static RaskJsonVal *json_val_new(uint8_t kind) {
    RaskJsonVal *v = (RaskJsonVal *)rask_alloc((int64_t)sizeof(RaskJsonVal));
    memset(v, 0, sizeof(RaskJsonVal));
    v->kind = kind;
    return v;
}

void rask_json_tree_free(RaskJsonVal *v) {
    if (!v) return;
    switch (v->kind) {
        case RASK_JSON_STR:
            rask_string_free(&v->as.str);
            break;
        case RASK_JSON_ARR:
            for (int32_t i = 0; i < v->as.arr.len; i++) {
                rask_json_tree_free(v->as.arr.items[i]);
            }
            rask_free(v->as.arr.items);
            break;
        case RASK_JSON_OBJ:
            for (int32_t i = 0; i < v->as.obj.len; i++) {
                rask_string_free(&v->as.obj.keys[i]);
                rask_json_tree_free(v->as.obj.vals[i]);
            }
            rask_free(v->as.obj.keys);
            rask_free(v->as.obj.vals);
            break;
        default:
            break;
    }
    rask_free(v);
}

static void json_arr_push(RaskJsonVal *v, RaskJsonVal *item) {
    if (v->as.arr.len == v->as.arr.cap) {
        int32_t old = v->as.arr.cap;
        int32_t cap = old ? old * 2 : 8;
        v->as.arr.items = (RaskJsonVal **)rask_realloc(
            v->as.arr.items,
            (int64_t)old * (int64_t)sizeof(RaskJsonVal *),
            (int64_t)cap * (int64_t)sizeof(RaskJsonVal *));
        v->as.arr.cap = cap;
    }
    v->as.arr.items[v->as.arr.len++] = item;
}

// Last value wins for a repeated key (J5) — replace in place so the key order
// still reflects first appearance, which is what a Map<string, T> decode sees.
static void json_obj_put(RaskJsonVal *v, RaskStr *key, RaskJsonVal *val) {
    for (int32_t i = 0; i < v->as.obj.len; i++) {
        if (rask_string_eq(&v->as.obj.keys[i], key)) {
            rask_string_free(key);
            rask_json_tree_free(v->as.obj.vals[i]);
            v->as.obj.vals[i] = val;
            return;
        }
    }
    if (v->as.obj.len == v->as.obj.cap) {
        int32_t old = v->as.obj.cap;
        int32_t cap = old ? old * 2 : 8;
        v->as.obj.keys = (RaskStr *)rask_realloc(
            v->as.obj.keys,
            (int64_t)old * (int64_t)sizeof(RaskStr),
            (int64_t)cap * (int64_t)sizeof(RaskStr));
        v->as.obj.vals = (RaskJsonVal **)rask_realloc(
            v->as.obj.vals,
            (int64_t)old * (int64_t)sizeof(RaskJsonVal *),
            (int64_t)cap * (int64_t)sizeof(RaskJsonVal *));
        v->as.obj.cap = cap;
    }
    v->as.obj.keys[v->as.obj.len] = *key;
    v->as.obj.vals[v->as.obj.len] = val;
    v->as.obj.len++;
}

static void json_skip_space(JsonScan *s) {
    while (s->p < s->end) {
        char c = *s->p;
        if (c == ' ' || c == '\t' || c == '\n' || c == '\r') s->p++;
        else break;
    }
}

static int64_t json_offset(const JsonScan *s, const char *base) {
    return (int64_t)(s->p - base);
}

// Growable byte buffer for a string with escapes.
typedef struct {
    char *data;
    int64_t len;
    int64_t cap;
} JsonStrBuf;

static void jsb_push(JsonStrBuf *b, const char *src, int64_t n) {
    if (b->len + n > b->cap) {
        int64_t old = b->cap;
        int64_t cap = old ? old * 2 : 32;
        while (cap < b->len + n) cap *= 2;
        b->data = (char *)rask_realloc(b->data, old, cap);
        b->cap = cap;
    }
    memcpy(b->data + b->len, src, (size_t)n);
    b->len += n;
}

static void jsb_push_utf8(JsonStrBuf *b, uint32_t cp) {
    char tmp[4];
    if (cp < 0x80) {
        tmp[0] = (char)cp;
        jsb_push(b, tmp, 1);
    } else if (cp < 0x800) {
        tmp[0] = (char)(0xC0 | (cp >> 6));
        tmp[1] = (char)(0x80 | (cp & 0x3F));
        jsb_push(b, tmp, 2);
    } else if (cp < 0x10000) {
        tmp[0] = (char)(0xE0 | (cp >> 12));
        tmp[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        tmp[2] = (char)(0x80 | (cp & 0x3F));
        jsb_push(b, tmp, 3);
    } else {
        tmp[0] = (char)(0xF0 | (cp >> 18));
        tmp[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
        tmp[2] = (char)(0x80 | ((cp >> 6) & 0x3F));
        tmp[3] = (char)(0x80 | (cp & 0x3F));
        jsb_push(b, tmp, 4);
    }
}

static int json_hex4(JsonScan *s, uint32_t *out) {
    if (s->end - s->p < 4) return 0;
    uint32_t v = 0;
    for (int i = 0; i < 4; i++) {
        char c = s->p[i];
        uint32_t d;
        if (c >= '0' && c <= '9') d = (uint32_t)(c - '0');
        else if (c >= 'a' && c <= 'f') d = (uint32_t)(c - 'a' + 10);
        else if (c >= 'A' && c <= 'F') d = (uint32_t)(c - 'A' + 10);
        else return 0;
        v = v * 16 + d;
    }
    s->p += 4;
    *out = v;
    return 1;
}

// Parses a quoted string into `out`. Returns 0 and sets the error on failure.
static int json_scan_string(JsonScan *s, const char *base, RaskStr *out) {
    if (s->p >= s->end) {
        json_fail(RASK_JSON_ERR_PARSE, "unexpected end of input, expected '\"'");
        return 0;
    }
    if (*s->p != '"') {
        // Says which character it found, the way the interpreter's message
        // does — the two wordings were the last thing left disagreeing about a
        // failed decode (#847).
        json_fail(RASK_JSON_ERR_PARSE, "expected '\"', found '%c' at byte %lld",
                  *s->p, (long long)json_offset(s, base));
        return 0;
    }
    s->p++;
    const char *start = s->p;
    int escaped = 0;
    while (s->p < s->end && *s->p != '"') {
        if (*s->p == '\\') {
            escaped = 1;
            s->p += 2;
        } else {
            s->p++;
        }
    }
    if (s->p >= s->end) {
        json_fail(RASK_JSON_ERR_PARSE, "unterminated string starting at byte %lld",
                  (long long)(start - base - 1));
        return 0;
    }
    if (!escaped) {
        rask_string_from_bytes(out, start, (int64_t)(s->p - start));
        s->p++;
        return 1;
    }

    // Re-scan, this time expanding escapes.
    JsonStrBuf b = {NULL, 0, 0};
    const char *stop = s->p;
    s->p = start;
    while (s->p < stop) {
        if (*s->p != '\\') {
            const char *run = s->p;
            while (s->p < stop && *s->p != '\\') s->p++;
            jsb_push(&b, run, (int64_t)(s->p - run));
            continue;
        }
        s->p++;
        if (s->p >= stop) break;
        char c = *s->p++;
        switch (c) {
            case '"':  jsb_push(&b, "\"", 1); break;
            case '\\': jsb_push(&b, "\\", 1); break;
            case '/':  jsb_push(&b, "/", 1); break;
            case 'b':  jsb_push(&b, "\b", 1); break;
            case 'f':  jsb_push(&b, "\f", 1); break;
            case 'n':  jsb_push(&b, "\n", 1); break;
            case 'r':  jsb_push(&b, "\r", 1); break;
            case 't':  jsb_push(&b, "\t", 1); break;
            case 'u': {
                uint32_t cp;
                if (!json_hex4(s, &cp)) {
                    json_fail(RASK_JSON_ERR_PARSE, "bad \\u escape at byte %lld",
                              (long long)json_offset(s, base));
                    rask_free(b.data);
                    return 0;
                }
                // Surrogate pair: 😀 is one code point, not two.
                if (cp >= 0xD800 && cp <= 0xDBFF && stop - s->p >= 6
                    && s->p[0] == '\\' && s->p[1] == 'u') {
                    const char *save = s->p;
                    s->p += 2;
                    uint32_t lo;
                    if (json_hex4(s, &lo) && lo >= 0xDC00 && lo <= 0xDFFF) {
                        cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                    } else {
                        s->p = save;
                    }
                }
                // A lone surrogate isn't a code point; U+FFFD keeps the output
                // valid UTF-8 rather than smuggling a broken sequence through.
                if (cp >= 0xD800 && cp <= 0xDFFF) cp = 0xFFFD;
                jsb_push_utf8(&b, cp);
                break;
            }
            default:
                json_fail(RASK_JSON_ERR_PARSE, "invalid escape '\\%c' at byte %lld",
                          c, (long long)json_offset(s, base));
                rask_free(b.data);
                return 0;
        }
    }
    s->p = stop + 1;
    rask_string_from_bytes(out, b.data ? b.data : "", b.len);
    rask_free(b.data);
    return 1;
}

static RaskJsonVal *json_scan_value(JsonScan *s, const char *base);

static RaskJsonVal *json_scan_array(JsonScan *s, const char *base) {
    RaskJsonVal *v = json_val_new(RASK_JSON_ARR);
    s->p++; // '['
    json_skip_space(s);
    if (s->p < s->end && *s->p == ']') {
        s->p++;
        return v;
    }
    for (;;) {
        RaskJsonVal *item = json_scan_value(s, base);
        if (!item) {
            rask_json_tree_free(v);
            return NULL;
        }
        json_arr_push(v, item);
        json_skip_space(s);
        if (s->p < s->end && *s->p == ',') {
            s->p++;
            continue;
        }
        if (s->p < s->end && *s->p == ']') {
            s->p++;
            return v;
        }
        json_fail(RASK_JSON_ERR_PARSE, "expected ',' or ']' at byte %lld",
                  (long long)json_offset(s, base));
        rask_json_tree_free(v);
        return NULL;
    }
}

static RaskJsonVal *json_scan_object(JsonScan *s, const char *base) {
    RaskJsonVal *v = json_val_new(RASK_JSON_OBJ);
    s->p++; // '{'
    json_skip_space(s);
    if (s->p < s->end && *s->p == '}') {
        s->p++;
        return v;
    }
    for (;;) {
        json_skip_space(s);
        RaskStr key;
        if (!json_scan_string(s, base, &key)) {
            rask_json_tree_free(v);
            return NULL;
        }
        json_skip_space(s);
        if (s->p >= s->end || *s->p != ':') {
            json_fail(RASK_JSON_ERR_PARSE, "expected ':' after object key at byte %lld",
                      (long long)json_offset(s, base));
            rask_string_free(&key);
            rask_json_tree_free(v);
            return NULL;
        }
        s->p++;
        RaskJsonVal *val = json_scan_value(s, base);
        if (!val) {
            rask_string_free(&key);
            rask_json_tree_free(v);
            return NULL;
        }
        json_obj_put(v, &key, val);
        json_skip_space(s);
        if (s->p < s->end && *s->p == ',') {
            s->p++;
            continue;
        }
        if (s->p < s->end && *s->p == '}') {
            s->p++;
            return v;
        }
        json_fail(RASK_JSON_ERR_PARSE, "expected ',' or '}' at byte %lld",
                  (long long)json_offset(s, base));
        rask_json_tree_free(v);
        return NULL;
    }
}

static RaskJsonVal *json_scan_number(JsonScan *s, const char *base) {
    const char *start = s->p;
    if (s->p < s->end && *s->p == '-') s->p++;
    if (s->p < s->end && *s->p == '0') {
        s->p++;
    } else if (s->p < s->end && *s->p >= '1' && *s->p <= '9') {
        while (s->p < s->end && *s->p >= '0' && *s->p <= '9') s->p++;
    } else {
        json_fail(RASK_JSON_ERR_PARSE, "expected a digit at byte %lld",
                  (long long)json_offset(s, base));
        return NULL;
    }
    if (s->p < s->end && *s->p == '.') {
        s->p++;
        if (s->p >= s->end || *s->p < '0' || *s->p > '9') {
            json_fail(RASK_JSON_ERR_PARSE, "expected a digit after '.' at byte %lld",
                      (long long)json_offset(s, base));
            return NULL;
        }
        while (s->p < s->end && *s->p >= '0' && *s->p <= '9') s->p++;
    }
    if (s->p < s->end && (*s->p == 'e' || *s->p == 'E')) {
        s->p++;
        if (s->p < s->end && (*s->p == '+' || *s->p == '-')) s->p++;
        if (s->p >= s->end || *s->p < '0' || *s->p > '9') {
            json_fail(RASK_JSON_ERR_PARSE, "expected a digit in the exponent at byte %lld",
                      (long long)json_offset(s, base));
            return NULL;
        }
        while (s->p < s->end && *s->p >= '0' && *s->p <= '9') s->p++;
    }

    // strtod needs a terminator; the input slice may not have one.
    char tmp[64];
    int64_t n = (int64_t)(s->p - start);
    RaskJsonVal *v = json_val_new(RASK_JSON_NUM);
    if (n < (int64_t)sizeof(tmp)) {
        memcpy(tmp, start, (size_t)n);
        tmp[n] = '\0';
        v->as.num = strtod(tmp, NULL);
    } else {
        char *heap = (char *)rask_alloc(n + 1);
        memcpy(heap, start, (size_t)n);
        heap[n] = '\0';
        v->as.num = strtod(heap, NULL);
        rask_free(heap);
    }
    return v;
}

static int json_lit(JsonScan *s, const char *lit, int64_t n) {
    if (s->end - s->p < n) return 0;
    return memcmp(s->p, lit, (size_t)n) == 0;
}

static RaskJsonVal *json_scan_value(JsonScan *s, const char *base) {
    if (++s->depth > JSON_MAX_DEPTH) {
        json_fail(RASK_JSON_ERR_PARSE, "nesting deeper than %d levels", JSON_MAX_DEPTH);
        s->depth--;
        return NULL;
    }
    json_skip_space(s);
    RaskJsonVal *v = NULL;
    if (s->p >= s->end) {
        json_fail(RASK_JSON_ERR_PARSE, "unexpected end of input");
        s->depth--;
        return NULL;
    }
    char c = *s->p;
    if (c == '{') {
        v = json_scan_object(s, base);
    } else if (c == '[') {
        v = json_scan_array(s, base);
    } else if (c == '"') {
        v = json_val_new(RASK_JSON_STR);
        if (!json_scan_string(s, base, &v->as.str)) {
            rask_free(v);
            v = NULL;
        }
    } else if (json_lit(s, "true", 4)) {
        v = json_val_new(RASK_JSON_BOOL);
        v->as.b = 1;
        s->p += 4;
    } else if (json_lit(s, "false", 5)) {
        v = json_val_new(RASK_JSON_BOOL);
        v->as.b = 0;
        s->p += 5;
    } else if (json_lit(s, "null", 4)) {
        v = json_val_new(RASK_JSON_NULL);
        s->p += 4;
    } else if (c == '-' || (c >= '0' && c <= '9')) {
        v = json_scan_number(s, base);
    } else {
        json_fail(RASK_JSON_ERR_PARSE, "unexpected character '%c' at byte %lld",
                  c, (long long)json_offset(s, base));
    }
    s->depth--;
    return v;
}

RaskJsonVal *rask_json_tree_parse(const RaskStr *s) {
    json_err_kind = RASK_JSON_OK;
    json_err_msg[0] = '\0';

    const char *base = rask_string_ptr(s);
    int64_t len = rask_string_len(s);
    JsonScan scan = {base, base + len, 0};

    RaskJsonVal *v = json_scan_value(&scan, base);
    if (!v) return NULL;
    json_skip_space(&scan);
    if (scan.p != scan.end) {
        json_fail(RASK_JSON_ERR_PARSE, "trailing content after the JSON value at byte %lld",
                  (long long)json_offset(&scan, base));
        rask_json_tree_free(v);
        return NULL;
    }
    return v;
}

// ─── Shapes ───────────────────────────────────────────────────────
//
// The structs are in value_shape.h, which claims.c walks too.

// One shared node per primitive kind — a decode call allocates only for the
// aggregate parts of its type.
static RaskJsonShape json_prim_shapes[RASK_JSHAPE_PRIM_COUNT];
static int json_prims_ready = 0;

static int64_t json_prim_width(int64_t kind) {
    switch (kind) {
        case RASK_JSHAPE_BOOL: case RASK_JSHAPE_I8: case RASK_JSHAPE_U8:  return 1;
        case RASK_JSHAPE_I16: case RASK_JSHAPE_U16:                       return 2;
        case RASK_JSHAPE_I32: case RASK_JSHAPE_U32: case RASK_JSHAPE_F32:
        case RASK_JSHAPE_CHAR:                                            return 4;
        case RASK_JSHAPE_STRING: case RASK_JSHAPE_I128: case RASK_JSHAPE_U128: return 16;
        default:                                                          return 8;
    }
}

RaskJsonShape *rask_json_shape_prim(int64_t kind) {
    if (kind < 0 || kind >= RASK_JSHAPE_PRIM_COUNT) kind = RASK_JSHAPE_I64;
    if (!json_prims_ready) {
        for (int i = 0; i < RASK_JSHAPE_PRIM_COUNT; i++) {
            json_prim_shapes[i].kind = i;
            json_prim_shapes[i].slot = json_prim_width(i);
            json_prim_shapes[i].is_static = 1;
        }
        json_prims_ready = 1;
    }
    return &json_prim_shapes[kind];
}

static RaskJsonShape *json_shape_new(int64_t kind, int64_t slot) {
    RaskJsonShape *s = (RaskJsonShape *)rask_alloc((int64_t)sizeof(RaskJsonShape));
    memset(s, 0, sizeof(RaskJsonShape));
    s->kind = kind;
    s->slot = slot;
    return s;
}

static char *json_copy_key(const RaskStr *key) {
    int64_t klen = rask_string_len(key);
    char *copy = (char *)rask_alloc(klen + 1);
    memcpy(copy, rask_string_ptr(key), (size_t)klen);
    copy[klen] = '\0';
    return copy;
}

RaskJsonShape *rask_json_shape_struct(int64_t size) {
    return json_shape_new(RASK_JSHAPE_STRUCT, size);
}

RaskJsonShape *rask_json_shape_vec(RaskJsonShape *elem, int64_t elem_slot,
                                   const int32_t *owned, int64_t n_owned, int64_t align) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_VEC, elem_slot);
    s->elem = elem;
    s->elem_owned = owned;
    s->n_elem_owned = n_owned;
    s->elem_align = align;
    return s;
}

RaskJsonShape *rask_json_shape_map(RaskJsonShape *val, int64_t val_slot,
                                   const int32_t *owned, int64_t n_owned, int64_t align) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_MAP, val_slot);
    s->elem = val;
    s->elem_owned = owned;
    s->n_elem_owned = n_owned;
    s->elem_align = align;
    return s;
}

RaskJsonShape *rask_json_shape_opt(RaskJsonShape *inner, int64_t total_size,
                                   int64_t payload_offset) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_OPT, total_size);
    s->elem = inner;
    s->payload_offset = payload_offset;
    return s;
}

void rask_json_shape_field(RaskJsonShape *s, const RaskStr *key, int64_t offset,
                           RaskJsonShape *fs, int64_t flags, RaskJsonFill fill) {
    if (!s) return;
    if (s->nfields == s->cap) {
        int32_t old = s->cap;
        int32_t cap = old ? old * 2 : 8;
        s->fields = (struct RaskJsonField *)rask_realloc(
            s->fields,
            (int64_t)old * (int64_t)sizeof(struct RaskJsonField),
            (int64_t)cap * (int64_t)sizeof(struct RaskJsonField));
        s->cap = cap;
    }
    struct RaskJsonField *f = &s->fields[s->nfields++];
    f->key = json_copy_key(key);
    f->offset = offset;
    f->shape = fs;
    f->flags = flags;
    f->fill = fill;
}

RaskJsonShape *rask_json_shape_enum(int64_t size, int64_t tag_offset, int64_t tag_width) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_ENUM, size);
    s->tag_offset = tag_offset;
    s->tag_width = tag_width;
    return s;
}

RaskJsonShape *rask_json_shape_result(RaskJsonShape *ok, RaskJsonShape *err, int64_t total_size,
                                      int64_t payload_offset) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_RESULT, total_size);
    s->elem = ok;
    s->err = err;
    s->payload_offset = payload_offset;
    return s;
}

RaskJsonShape *rask_json_shape_custom(int64_t size, RaskJsonShape *wire, int64_t wire_size,
                                      void *decode, const int32_t *owned, int64_t n_owned,
                                      int64_t align) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_CUSTOM, size);
    s->elem = wire;
    s->wire_size = wire_size;
    s->elem_owned = owned;
    s->n_elem_owned = n_owned;
    s->elem_align = align;
    s->custom = (RaskJsonCustom)decode;
    return s;
}

// Why the custom decode that just ran refused, for the decoder to put behind
// the path it happened at.
static _Thread_local char json_reject_msg[384];

void rask_json_custom_reject(const RaskStr *msg) {
    int64_t n = rask_string_len(msg);
    if (n >= (int64_t)sizeof(json_reject_msg)) n = (int64_t)sizeof(json_reject_msg) - 1;
    memcpy(json_reject_msg, rask_string_ptr(msg), (size_t)n);
    json_reject_msg[n] = '\0';
}

RaskJsonShape *rask_json_shape_generated(int64_t size, void *generate) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_GENERATED, size);
    s->generate = (RaskJsonFill)generate;
    return s;
}

void rask_json_shape_map_key(RaskJsonShape *map, RaskJsonShape *key) {
    rask_json_shape_free(map->key);
    map->key = key;
}

void rask_json_shape_variant(RaskJsonShape *s, int64_t tag, RaskJsonShape *payload,
                             const RaskStr *name, int64_t bare) {
    if (!s) return;
    if (s->nvariants == s->vcap) {
        int32_t old = s->vcap;
        int32_t cap = old ? old * 2 : 4;
        s->variants = (struct RaskJsonVariant *)rask_realloc(
            s->variants,
            (int64_t)old * (int64_t)sizeof(struct RaskJsonVariant),
            (int64_t)cap * (int64_t)sizeof(struct RaskJsonVariant));
        s->vcap = cap;
    }
    struct RaskJsonVariant *v = &s->variants[s->nvariants++];
    v->tag = tag;
    v->payload = payload;
    v->name = json_copy_key(name);
    v->bare = bare != 0;
}

void rask_json_shape_enum_tag(RaskJsonShape *s, const RaskStr *key) {
    if (!s) return;
    rask_free(s->tag_key);
    s->tag_key = json_copy_key(key);
}

RaskJsonShape *rask_json_shape_array(RaskJsonShape *elem, int64_t elem_slot, int64_t count) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_ARRAY, elem_slot);
    s->elem = elem;
    s->count = count;
    return s;
}

// The enclosing shape for a type that holds itself. A decode follows it; a
// free doesn't, since the target owns this node, not the other way round.
RaskJsonShape *rask_json_shape_ref(RaskJsonShape *target) {
    RaskJsonShape *s = json_shape_new(RASK_JSHAPE_REF, target ? target->slot : 0);
    s->elem = target;
    return s;
}

// Point a back-reference made before its target existed: a newtype that
// holds itself is a Vec's or Map's shape, made after its element's.
void rask_json_shape_ref_bind(RaskJsonShape *ref, RaskJsonShape *target) {
    ref->elem = target;
    ref->slot = target->slot;
}

void rask_json_shape_free(RaskJsonShape *s) {
    if (!s || s->is_static) return;
    if (s->kind == RASK_JSHAPE_REF) {
        rask_free(s);
        return;
    }
    for (int32_t i = 0; i < s->nfields; i++) {
        rask_free(s->fields[i].key);
        rask_json_shape_free(s->fields[i].shape);
    }
    rask_free(s->fields);
    for (int32_t i = 0; i < s->nvariants; i++) {
        rask_free(s->variants[i].name);
        rask_json_shape_free(s->variants[i].payload);
    }
    rask_free(s->variants);
    rask_free(s->tag_key);
    rask_json_shape_free(s->elem);
    rask_json_shape_free(s->err);
    rask_json_shape_free(s->key);
    rask_free(s);
}

// ─── Decoding ─────────────────────────────────────────────────────

static const char *json_kind_name(uint8_t kind) {
    switch (kind) {
        case RASK_JSON_NULL: return "null";
        case RASK_JSON_BOOL: return "a boolean";
        case RASK_JSON_NUM:  return "a number";
        case RASK_JSON_STR:  return "a string";
        case RASK_JSON_ARR:  return "an array";
        default:             return "an object";
    }
}

static const char *json_shape_name(int64_t kind) {
    switch (kind) {
        case RASK_JSHAPE_BOOL:   return "bool";
        case RASK_JSHAPE_STRING: return "string";
        case RASK_JSHAPE_F32:    return "f32";
        case RASK_JSHAPE_F64:    return "f64";
        case RASK_JSHAPE_VEC:    return "a list";
        case RASK_JSHAPE_MAP:    return "a map";
        case RASK_JSHAPE_STRUCT: return "a struct";
        default:                 return "an integer";
    }
}

// Writes an integer into a `width`-byte slot — the integer's own width,
// wherever the slot is.
static void json_store_int(void *dst, int64_t width, int64_t v) {
    switch (width) {
        case 1: { int8_t  x = (int8_t)v;  memcpy(dst, &x, 1); break; }
        case 2: { int16_t x = (int16_t)v; memcpy(dst, &x, 2); break; }
        case 4: { int32_t x = (int32_t)v; memcpy(dst, &x, 4); break; }
        default: memcpy(dst, &v, 8); break;
    }
}

// The range an integer kind holds, as `lo <= x < hi`, and how a message names
// it ("a u16"). Every bound is a power of two, so a double holds it exactly.
static const char *json_int_range(int64_t kind, double *lo, double *hi) {
    switch (kind) {
        case RASK_JSHAPE_I8:  *lo = -128.0;        *hi = 128.0;                  return "an i8";
        case RASK_JSHAPE_I16: *lo = -32768.0;      *hi = 32768.0;                return "an i16";
        case RASK_JSHAPE_I32: *lo = -2147483648.0; *hi = 2147483648.0;          return "an i32";
        case RASK_JSHAPE_U8:  *lo = 0.0;           *hi = 256.0;                  return "a u8";
        case RASK_JSHAPE_U16: *lo = 0.0;           *hi = 65536.0;                return "a u16";
        case RASK_JSHAPE_U32: *lo = 0.0;           *hi = 4294967296.0;           return "a u32";
        case RASK_JSHAPE_U64: *lo = 0.0;           *hi = 18446744073709551616.0; return "a u64";
        default:              *lo = -9223372036854775808.0; *hi = 9223372036854775808.0; return "an i64";
    }
}

static int json_decode_into_slot(void *dst, RaskJsonShape *shape,
                                 RaskJsonVal *v, const char *path);

// A `T?` slot is [tag:1][payload at shape->payload_offset] (rask_mono::abi).
static int json_decode_opt(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                           const char *path) {
    int64_t at = shape->payload_offset;
    if (!v || v->kind == RASK_JSON_NULL) {
        *(uint8_t *)dst = RASK_TAG_ABSENT;
        memset((char *)dst + at, 0, (size_t)(shape->slot > at ? shape->slot - at : 0));
        return 1;
    }
    *(uint8_t *)dst = RASK_TAG_PRESENT;
    return json_decode_into_slot((char *)dst + at, shape->elem, v, path);
}

// Does an absent member decode without being there? A `T?` takes `none`, and
// so does a custom decode whose wire type is one (std.encoding/E12b).
static int json_shape_takes_absent(const RaskJsonShape *shape) {
    while (shape && (shape->kind == RASK_JSHAPE_CUSTOM || shape->kind == RASK_JSHAPE_REF)) {
        shape = shape->elem;
    }
    return shape && shape->kind == RASK_JSHAPE_OPT;
}

// A type's own `decode`: read the input as the wire type, the normal way, and
// hand the result over. The wire value belongs to the function it's handed to.
static int json_decode_custom(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                              const char *path) {
    int64_t size = shape->wire_size > 16 ? shape->wire_size : 16;
    void *wire = rask_alloc(size);
    memset(wire, 0, (size_t)size);
    if (!json_decode_into_slot(wire, shape->elem, v, path)) {
        rask_owned_release_all(wire, shape->elem_owned, shape->n_elem_owned);
        rask_free(wire);
        return 0;
    }
    json_reject_msg[0] = '\0';
    int64_t refused = shape->custom(wire, dst);
    rask_free(wire);
    if (refused) {
        // The message is the type's own reason; where it happened is kept
        // apart so a format that knows its columns can name the right one.
        json_fail(RASK_JSON_ERR_REFUSED, "%s", json_reject_msg);
        snprintf(json_err_path, sizeof(json_err_path), "%s", path[0] ? path : "the value");
        return 0;
    }
    return 1;
}

static int json_decode_struct(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                              const char *path) {
    if (v->kind != RASK_JSON_OBJ) {
        json_fail(RASK_JSON_ERR_TYPE, "%s should be an object, found %s",
                  path[0] ? path : "the value", json_kind_name(v->kind));
        return 0;
    }
    for (int32_t i = 0; i < shape->nfields; i++) {
        struct RaskJsonField *f = &shape->fields[i];
        if (f->flags & RASK_JFIELD_NOT_SERIALIZED) {
            f->fill((char *)dst + f->offset);
            continue;
        }
        RaskJsonVal *member = NULL;
        for (int32_t j = 0; j < v->as.obj.len; j++) {
            const char *k = rask_string_ptr(&v->as.obj.keys[j]);
            int64_t klen = rask_string_len(&v->as.obj.keys[j]);
            if ((int64_t)strlen(f->key) == klen && memcmp(k, f->key, (size_t)klen) == 0) {
                member = v->as.obj.vals[j];
                break;
            }
        }
        char child[256];
        snprintf(child, sizeof(child), "%s%s%s", path, path[0] ? "." : "field ", f->key);

        if (!member) {
            // A field with a default takes it (E20, type.structs/FD6).
            if (f->fill) {
                f->fill((char *)dst + f->offset);
                continue;
            }
            // A `T?` field takes `none`; anything else has to be there (J9).
            if (json_shape_takes_absent(f->shape)) {
                if (!json_decode_into_slot((char *)dst + f->offset, f->shape, NULL, child)) return 0;
                continue;
            }
            json_fail(RASK_JSON_ERR_MISSING, "field \"%s\" not found in the JSON object", f->key);
            return 0;
        }
        if (!json_decode_into_slot((char *)dst + f->offset, f->shape, member, child)) {
            return 0;
        }
    }
    return 1;
}

static int json_decode_vec(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                           const char *path) {
    if (v->kind != RASK_JSON_ARR) {
        json_fail(RASK_JSON_ERR_TYPE, "%s should be a list, found %s",
                  path[0] ? path : "the value", json_kind_name(v->kind));
        return 0;
    }
    int64_t slot = shape->slot;
    RaskVec *vec = rask_vec_with_capacity(slot, v->as.arr.len,
                                          shape->elem_owned, shape->n_elem_owned,
                                          shape->elem_align);
    char stack_slot[64];
    char *cell = slot <= (int64_t)sizeof(stack_slot)
        ? stack_slot
        : (char *)rask_alloc(slot);
    for (int32_t i = 0; i < v->as.arr.len; i++) {
        memset(cell, 0, (size_t)slot);
        char child[256];
        snprintf(child, sizeof(child), "%s[%d]", path[0] ? path : "the list", i);
        if (!json_decode_into_slot(cell, shape->elem, v->as.arr.items[i], child)) {
            rask_owned_release_all(cell, shape->elem_owned, shape->n_elem_owned);
            if (cell != stack_slot) rask_free(cell);
            rask_vec_free(vec);
            return 0;
        }
        rask_vec_push(vec, cell);
    }
    if (cell != stack_slot) rask_free(cell);
    memcpy(dst, &vec, sizeof(RaskVec *));
    return 1;
}

static int json_decode_map(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                           const char *path) {
    if (v->kind != RASK_JSON_OBJ) {
        json_fail(RASK_JSON_ERR_TYPE, "%s should be an object, found %s",
                  path[0] ? path : "the value", json_kind_name(v->kind));
        return 0;
    }
    int64_t slot = shape->slot;
    RaskMap *map = rask_map_new_string_keys(16, slot,
                                            rask_elem_strs_one, 1, 0,
                                            shape->elem_owned, shape->n_elem_owned,
                                            shape->elem_align);
    char stack_slot[64];
    char *cell = slot <= (int64_t)sizeof(stack_slot)
        ? stack_slot
        : (char *)rask_alloc(slot);
    for (int32_t i = 0; i < v->as.obj.len; i++) {
        memset(cell, 0, (size_t)slot);
        char child[256];
        snprintf(child, sizeof(child), "%s%s%s", path, path[0] ? "." : "key ",
                 rask_string_ptr(&v->as.obj.keys[i]));
        if (!json_decode_into_slot(cell, shape->elem, v->as.obj.vals[i], child)) {
            rask_owned_release_all(cell, shape->elem_owned, shape->n_elem_owned);
            if (cell != stack_slot) rask_free(cell);
            rask_map_free(map);
            return 0;
        }
        RaskStr key = v->as.obj.keys[i];
        rask_string_clone(&key);
        rask_map_insert(map, &key, cell);
    }
    if (cell != stack_slot) rask_free(cell);
    memcpy(dst, &map, sizeof(RaskMap *));
    return 1;
}

static struct RaskJsonVariant *json_find_variant(RaskJsonShape *shape, const RaskStr *name) {
    int64_t len = rask_string_len(name);
    const char *p = rask_string_ptr(name);
    for (int32_t i = 0; i < shape->nvariants; i++) {
        struct RaskJsonVariant *var = &shape->variants[i];
        if ((int64_t)strlen(var->name) == len && memcmp(var->name, p, (size_t)len) == 0) return var;
    }
    return NULL;
}

// An enum, tagged the way std.encoding/E22–E24 write it. External: a unit
// variant is its name as a string, any other is an object with the name as
// its one key, holding the lone unnamed payload itself (E23) or the fields.
// Internal (`@tag`): an object whose tag member names the variant, with the
// fields beside it.
static int json_decode_enum(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                            const char *path) {
    const char *where = path[0] ? path : "the value";
    struct RaskJsonVariant *var = NULL;
    RaskJsonVal *body = NULL;
    if (shape->tag_key) {
        if (v->kind != RASK_JSON_OBJ) {
            json_fail(RASK_JSON_ERR_TYPE, "%s should be an object, found %s", where, json_kind_name(v->kind));
            return 0;
        }
        RaskJsonVal *tag = NULL;
        for (int32_t j = 0; j < v->as.obj.len; j++) {
            const RaskStr *k = &v->as.obj.keys[j];
            if ((int64_t)strlen(shape->tag_key) == rask_string_len(k)
                && memcmp(rask_string_ptr(k), shape->tag_key, strlen(shape->tag_key)) == 0) {
                tag = v->as.obj.vals[j];
                break;
            }
        }
        if (!tag) {
            json_fail(RASK_JSON_ERR_MISSING, "field \"%s\" not found in the JSON object", shape->tag_key);
            return 0;
        }
        if (tag->kind != RASK_JSON_STR) {
            json_fail(RASK_JSON_ERR_TYPE, "%s.%s should be a string, found %s", where, shape->tag_key,
                      json_kind_name(tag->kind));
            return 0;
        }
        var = json_find_variant(shape, &tag->as.str);
        if (!var) {
            json_fail(RASK_JSON_ERR_TYPE, "%s names no variant: \"%.*s\"", where,
                      (int)rask_string_len(&tag->as.str), rask_string_ptr(&tag->as.str));
            return 0;
        }
        body = v;
    } else if (v->kind == RASK_JSON_STR) {
        var = json_find_variant(shape, &v->as.str);
        if (!var) {
            json_fail(RASK_JSON_ERR_TYPE, "%s names no variant: \"%.*s\"", where,
                      (int)rask_string_len(&v->as.str), rask_string_ptr(&v->as.str));
            return 0;
        }
        if (var->payload) {
            json_fail(RASK_JSON_ERR_TYPE, "%s: variant \"%s\" has a payload, so it is an object", where, var->name);
            return 0;
        }
    } else if (v->kind == RASK_JSON_OBJ && v->as.obj.len == 1) {
        var = json_find_variant(shape, &v->as.obj.keys[0]);
        if (!var) {
            json_fail(RASK_JSON_ERR_TYPE, "%s names no variant: \"%.*s\"", where,
                      (int)rask_string_len(&v->as.obj.keys[0]), rask_string_ptr(&v->as.obj.keys[0]));
            return 0;
        }
        if (!var->payload) {
            json_fail(RASK_JSON_ERR_TYPE, "%s: variant \"%s\" has no payload, so it is a string", where, var->name);
            return 0;
        }
        body = v->as.obj.vals[0];
    } else {
        json_fail(RASK_JSON_ERR_TYPE, "%s should be a variant name or an object with one key, found %s",
                  where, json_kind_name(v->kind));
        return 0;
    }
    json_store_int((char *)dst + shape->tag_offset, shape->tag_width, var->tag);
    if (!var->payload) return 1;
    char child[256];
    snprintf(child, sizeof(child), "%s%s%s", path, path[0] ? "." : "variant ", var->name);
    if (var->bare) {
        struct RaskJsonField *f = &var->payload->fields[0];
        return json_decode_into_slot((char *)dst + f->offset, f->shape, body, child);
    }
    return json_decode_struct(dst, var->payload, body, shape->tag_key ? path : child);
}

// `[T; N]`: a list of exactly N, written in place.
static int json_decode_array(void *dst, RaskJsonShape *shape, RaskJsonVal *v,
                             const char *path) {
    const char *where = path[0] ? path : "the list";
    if (v->kind != RASK_JSON_ARR) {
        json_fail(RASK_JSON_ERR_TYPE, "%s should be a list, found %s", where, json_kind_name(v->kind));
        return 0;
    }
    if ((int64_t)v->as.arr.len != shape->count) {
        json_fail(RASK_JSON_ERR_TYPE, "%s should hold %lld items, found %d", where,
                  (long long)shape->count, v->as.arr.len);
        return 0;
    }
    for (int32_t i = 0; i < v->as.arr.len; i++) {
        char child[256];
        snprintf(child, sizeof(child), "%s[%d]", where, i);
        if (!json_decode_into_slot((char *)dst + (int64_t)i * shape->slot, shape->elem,
                                   v->as.arr.items[i], child)) {
            return 0;
        }
    }
    return 1;
}

static int json_decode_into_slot(void *dst, RaskJsonShape *shape,
                                 RaskJsonVal *v, const char *path) {
    if (shape && shape->kind == RASK_JSHAPE_REF) shape = shape->elem;
    if (!shape) return 1;
    if (shape->kind == RASK_JSHAPE_OPT) {
        return json_decode_opt(dst, shape, v, path);
    }
    if (shape->kind == RASK_JSHAPE_CUSTOM) {
        return json_decode_custom(dst, shape, v, path);
    }
    if (!v) {
        json_fail(RASK_JSON_ERR_MISSING, "%s is missing", path[0] ? path : "the value");
        return 0;
    }
    switch (shape->kind) {
        case RASK_JSHAPE_STRUCT: return json_decode_struct(dst, shape, v, path);
        case RASK_JSHAPE_VEC:    return json_decode_vec(dst, shape, v, path);
        case RASK_JSHAPE_MAP:    return json_decode_map(dst, shape, v, path);
        case RASK_JSHAPE_ENUM:   return json_decode_enum(dst, shape, v, path);
        case RASK_JSHAPE_ARRAY:  return json_decode_array(dst, shape, v, path);
        // Claims build these shapes; JSON has no form for them (std.json), so
        // lowering never asks the decoder for one.
        case RASK_JSHAPE_CHAR:
        case RASK_JSHAPE_I128:
        case RASK_JSHAPE_U128:
        case RASK_JSHAPE_RESULT:
        case RASK_JSHAPE_GENERATED:
            json_fail(RASK_JSON_ERR_TYPE, "%s has no JSON form yet", path[0] ? path : "the value");
            return 0;
        case RASK_JSHAPE_STRING: {
            if (v->kind != RASK_JSON_STR) break;
            RaskStr s = v->as.str;
            rask_string_clone(&s);
            memcpy(dst, &s, sizeof(RaskStr));
            return 1;
        }
        case RASK_JSHAPE_BOOL: {
            if (v->kind != RASK_JSON_BOOL) break;
            json_store_int(dst, shape->slot, v->as.b ? 1 : 0);
            return 1;
        }
        case RASK_JSHAPE_F32: {
            if (v->kind != RASK_JSON_NUM) break;
            float f = (float)v->as.num;
            memcpy(dst, &f, sizeof(float));
            return 1;
        }
        case RASK_JSHAPE_F64: {
            if (v->kind != RASK_JSON_NUM) break;
            double d = v->as.num;
            memcpy(dst, &d, sizeof(double));
            return 1;
        }
        default: {
            if (v->kind != RASK_JSON_NUM) break;
            // A number that doesn't fit the type is an error, not its low
            // bits (#1953). A fraction is cut toward zero first (std.json J2).
            double whole = trunc(v->as.num);
            double lo, hi;
            const char *name = json_int_range(shape->kind, &lo, &hi);
            if (!(whole >= lo && whole < hi)) {
                json_fail(RASK_JSON_ERR_TYPE, "%s should be %s, found %.0f",
                          path[0] ? path : "the value", name, whole);
                return 0;
            }
            if (shape->kind == RASK_JSHAPE_U64) {
                json_store_int(dst, shape->slot, (int64_t)(uint64_t)whole);
            } else {
                json_store_int(dst, shape->slot, (int64_t)whole);
            }
            return 1;
        }
    }
    json_fail(RASK_JSON_ERR_TYPE, "%s should be %s, found %s",
              path[0] ? path : "the value", json_shape_name(shape->kind),
              json_kind_name(v->kind));
    return 0;
}

// A decode that fails partway leaves the fields it read before the bad one in
// `dst`: the caller owns the destination, zeroed before the call, and frees it
// whole, so what was never reached frees as nothing.
int64_t rask_json_decode_into(void *dst, RaskJsonShape *shape, const RaskStr *input) {
    json_err_kind = RASK_JSON_OK;
    json_err_msg[0] = '\0';
    json_err_path[0] = '\0';

    RaskJsonVal *tree = rask_json_tree_parse(input);
    if (!tree) return json_err_kind ? json_err_kind : RASK_JSON_ERR_PARSE;

    int ok = json_decode_into_slot(dst, shape, tree, "");
    rask_json_tree_free(tree);
    if (ok) {
        json_err_kind = RASK_JSON_OK;
        return RASK_JSON_OK;
    }
    return json_err_kind ? json_err_kind : RASK_JSON_ERR_TYPE;
}

// ─── Pretty printing ──────────────────────────────────────────────

// Re-indent compact JSON text into the form `JsonValue.to_string_pretty`
// produces: two spaces per level, `": "` after a key, and `[]` / `{}` left
// inline when empty.
//
// `json.encode_pretty` on a struct shared the compact encoder with
// `json.encode` and came back identical to it, while the interpreter — which
// routes a JsonValue through the Rask pretty printer — indented (#847). The
// struct encoder writes text, not a value tree, so the indentation goes on
// afterwards.
void rask_json_pretty(RaskStr *out, const RaskStr *compact) {
    int64_t len = rask_string_len(compact);
    const char *d = rask_string_ptr(compact);

    // Worst case: a newline plus two spaces per level at every structural
    // character. Depth is bounded by the input length, so bound the growth by
    // a factor rather than trying to be exact.
    size_t cap = (size_t)len * 4 + 64;
    char *buf = (char *)rask_alloc((int64_t)cap);
    size_t o = 0;
    int depth = 0;
    int in_string = 0;

    #define PUSH(ch) do { if (o + 1 < cap) buf[o++] = (ch); } while (0)
    #define INDENT(n) do { for (int _i = 0; _i < (n) * 2; _i++) PUSH(' '); } while (0)

    for (int64_t i = 0; i < len; i++) {
        char c = d[i];
        if (in_string) {
            PUSH(c);
            if (c == '\\' && i + 1 < len) { i++; PUSH(d[i]); }
            else if (c == '"') { in_string = 0; }
            continue;
        }
        switch (c) {
            case '"':
                in_string = 1;
                PUSH(c);
                break;
            case '{':
            case '[': {
                char close = c == '{' ? '}' : ']';
                if (i + 1 < len && d[i + 1] == close) {
                    PUSH(c);
                    PUSH(close);
                    i++;
                } else {
                    PUSH(c);
                    PUSH('\n');
                    depth++;
                    INDENT(depth);
                }
                break;
            }
            case '}':
            case ']':
                PUSH('\n');
                depth--;
                INDENT(depth);
                PUSH(c);
                break;
            case ',':
                PUSH(c);
                PUSH('\n');
                INDENT(depth);
                break;
            case ':':
                PUSH(c);
                PUSH(' ');
                break;
            default:
                PUSH(c);
                break;
        }
    }
    #undef PUSH
    #undef INDENT

    rask_string_from_bytes(out, buf, (int64_t)o);
    rask_realloc(buf, (int64_t)cap, 0);
}
