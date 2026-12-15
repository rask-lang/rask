// SPDX-License-Identifier: (MIT OR Apache-2.0)
// 128-bit integer operations Cranelift can't lower.
//
// Cranelift's `I128` covers add, sub and mul on x64, and `sadd_overflow` /
// `uadd_overflow` and their sub counterparts have lowering rules — so checked
// `+` and `-` are free. Three things aren't there: `smul_overflow`/`umul_overflow`
// have no rule (the verifier rejects them outright at `I128`), and `sdiv`/`udiv`/
// `srem`/`urem` have no rule either. Those come through here (#762).
//
// Every entry returns a status rather than trapping, so the panic stays on the
// Rask side where the span is: the caller branches on it into the same overflow
// and divide-by-zero panics the narrower widths use (type.overflow OV1–OV4).

#include "rask_runtime.h"

#include <stdio.h>

typedef RaskI128 rask_i128;
typedef RaskU128 rask_u128;

#define RASK_I128_OK 0
#define RASK_I128_DIV_ZERO 1
#define RASK_I128_OVERFLOW 2

int32_t rask_i128_mul(rask_i128 a, rask_i128 b, rask_i128 *out) {
    if (__builtin_mul_overflow(a, b, out)) {
        return RASK_I128_OVERFLOW;
    }
    return RASK_I128_OK;
}

int32_t rask_u128_mul(rask_u128 a, rask_u128 b, rask_u128 *out) {
    if (__builtin_mul_overflow(a, b, out)) {
        return RASK_I128_OVERFLOW;
    }
    return RASK_I128_OK;
}

// The one signed division that overflows: the most negative value over -1 has
// no positive counterpart to land on.
static int i128_div_guard(rask_i128 a, rask_i128 b) {
    if (b == 0) {
        return RASK_I128_DIV_ZERO;
    }
    if (b == -1 && a == (rask_i128)1 << 127) {
        return RASK_I128_OVERFLOW;
    }
    return RASK_I128_OK;
}

int32_t rask_i128_div(rask_i128 a, rask_i128 b, rask_i128 *out) {
    int status = i128_div_guard(a, b);
    if (status != RASK_I128_OK) {
        return (int32_t)status;
    }
    *out = a / b;
    return RASK_I128_OK;
}

int32_t rask_i128_rem(rask_i128 a, rask_i128 b, rask_i128 *out) {
    int status = i128_div_guard(a, b);
    if (status != RASK_I128_OK) {
        return (int32_t)status;
    }
    *out = a % b;
    return RASK_I128_OK;
}

int32_t rask_u128_div(rask_u128 a, rask_u128 b, rask_u128 *out) {
    if (b == 0) {
        return RASK_I128_DIV_ZERO;
    }
    *out = a / b;
    return RASK_I128_OK;
}

int32_t rask_u128_rem(rask_u128 a, rask_u128 b, rask_u128 *out) {
    if (b == 0) {
        return RASK_I128_DIV_ZERO;
    }
    *out = a % b;
    return RASK_I128_OK;
}

// ─── Rendering ───────────────────────────────────────────────
//
// `printf` has no length modifier for `__int128`, so the digits come out by
// repeated division into a buffer written back to front. 39 digits is the
// widest either type reaches (`u128::MAX` is 340282366920938463463374607431768211455),
// plus a sign and a terminator.

#define RASK_I128_DIGITS 44

static char *u128_digits(rask_u128 v, char *end) {
    char *p = end;
    *--p = '\0';
    if (v == 0) {
        *--p = '0';
        return p;
    }
    while (v != 0) {
        *--p = (char)('0' + (int)(v % 10));
        v /= 10;
    }
    return p;
}

// Signed digits into the same kind of buffer. Negate in the unsigned domain:
// `-i128::MIN` has no signed value.
static char *i128_digits(rask_i128 v, char *end) {
    rask_u128 magnitude = v < 0 ? (rask_u128)0 - (rask_u128)v : (rask_u128)v;
    char *p = u128_digits(magnitude, end);
    if (v < 0) {
        *--p = '-';
    }
    return p;
}

void rask_u128_to_string(RaskStr *out, rask_u128 val) {
    char buf[RASK_I128_DIGITS];
    rask_string_from(out, u128_digits(val, buf + RASK_I128_DIGITS));
}

void rask_i128_to_string(RaskStr *out, rask_i128 val) {
    char buf[RASK_I128_DIGITS];
    rask_string_from(out, i128_digits(val, buf + RASK_I128_DIGITS));
}

void rask_print_i128(rask_i128 val) {
    char buf[RASK_I128_DIGITS];
    fputs(i128_digits(val, buf + RASK_I128_DIGITS), stdout);
}

void rask_print_u128(rask_u128 val) {
    char buf[RASK_I128_DIGITS];
    fputs(u128_digits(val, buf + RASK_I128_DIGITS), stdout);
}

// ─── Assertion failures ──────────────────────────────────────
//
// The i64 helper can't take these: narrowing to report the values would print
// exactly the wrong ones, since the values a 128-bit assertion is about are the
// ones that don't fit 64 bits.

static void fmt_cmp_i128(char *buf, size_t n, const char *what,
                        rask_i128 left, rask_i128 right, const char *op) {
    char lb[RASK_I128_DIGITS], rb[RASK_I128_DIGITS];
    const char *lbuf = i128_digits(left, lb + RASK_I128_DIGITS);
    const char *rbuf = i128_digits(right, rb + RASK_I128_DIGITS);
    snprintf(buf, n, "%s: %s %s %s (left: %s, right: %s)",
             what, lbuf, op ? op : "?", rbuf, lbuf, rbuf);
}

void rask_assert_fail_cmp_i128(rask_i128 left, rask_i128 right,
                               const char *op, const char *file,
                               int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_i128(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_i128(rask_i128 left, rask_i128 right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_i128(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

// F3 for the widest ints: the same operand-carrying overflow message the
// narrower widths get. Lives here rather than in runtime.c because printing a
// 128-bit value needs u128_digits — snprintf has no conversion for it.
_Noreturn void rask_panic_overflow_binary_i128(const char *file, int32_t line, int32_t col,
                                              const char *op, const char *tail,
                                              rask_i128 lhs, rask_i128 rhs,
                                              int32_t is_unsigned) {
    // Digits on the stack: a heap string here would never be released, since
    // rask_panic_at doesn't return.
    char lb[RASK_I128_DIGITS], rb[RASK_I128_DIGITS];
    const char *ls = is_unsigned ? u128_digits((rask_u128)lhs, lb + RASK_I128_DIGITS)
                                 : i128_digits(lhs, lb + RASK_I128_DIGITS);
    const char *rs = is_unsigned ? u128_digits((rask_u128)rhs, rb + RASK_I128_DIGITS)
                                 : i128_digits(rhs, rb + RASK_I128_DIGITS);
    char buf[RASK_PANIC_MSG_MAX];
    snprintf(buf, sizeof(buf), "integer overflow: %s %s %s exceeds %s",
             ls, op ? op : "?", rs,
             tail ? tail : "range");
    rask_panic_at(file, line, col, buf);
}

_Noreturn void rask_panic_overflow_neg_i128(const char *file, int32_t line, int32_t col,
                                            const char *tail, rask_i128 operand) {
    char ob[RASK_I128_DIGITS];
    char buf[RASK_PANIC_MSG_MAX];
    snprintf(buf, sizeof(buf), "integer overflow: negating %s exceeds %s",
             i128_digits(operand, ob + RASK_I128_DIGITS), tail ? tail : "range");
    rask_panic_at(file, line, col, buf);
}

// A 128-bit index outside i64 is past every collection's length, so the
// narrowing step in front of the index panics here before the 64-bit check
// could see a truncated value.
void rask_panic_index_i128(rask_i128 index) {
    char ib[RASK_I128_DIGITS];
    rask_panic_fmt("index out of bounds: index is %s, past any length",
                   i128_digits(index, ib + RASK_I128_DIGITS));
}

void rask_panic_index_u128(rask_u128 index) {
    char ib[RASK_I128_DIGITS];
    rask_panic_fmt("index out of bounds: index is %s, past any length",
                   u128_digits(index, ib + RASK_I128_DIGITS));
}

static void fmt_cmp_u128(char *buf, size_t n, const char *what,
                        rask_u128 left, rask_u128 right, const char *op) {
    char lb[RASK_I128_DIGITS], rb[RASK_I128_DIGITS];
    const char *lbuf = u128_digits(left, lb + RASK_I128_DIGITS);
    const char *rbuf = u128_digits(right, rb + RASK_I128_DIGITS);
    snprintf(buf, n, "%s: %s %s %s (left: %s, right: %s)",
             what, lbuf, op ? op : "?", rbuf, lbuf, rbuf);
}

void rask_assert_fail_cmp_u128(rask_u128 left, rask_u128 right,
                               const char *op, const char *file,
                               int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_u128(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_u128(rask_u128 left, rask_u128 right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_u128(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

void rask_eprint_i128(rask_i128 val) {
    char buf[RASK_I128_DIGITS];
    rask_u128 magnitude = val < 0 ? (rask_u128)0 - (rask_u128)val : (rask_u128)val;
    char *p = u128_digits(magnitude, buf + RASK_I128_DIGITS);
    if (val < 0) {
        *--p = '-';
    }
    fputs(p, stderr);
}

void rask_eprint_u128(rask_u128 val) {
    char buf[RASK_I128_DIGITS];
    fputs(u128_digits(val, buf + RASK_I128_DIGITS), stderr);
}
