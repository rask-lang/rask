// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Rask runtime — print functions, I/O, resource tracking, and entry point.
// Collection and string implementations live in vec.c, map.c, pool.c, string.c.

#include "rask_runtime.h"
#include "sim.h"
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <unistd.h>
#include <fcntl.h>
#include <string.h>
#include <strings.h>
#include <signal.h>
#include <errno.h>

// Forward declaration — user's main function, exported from the Rask module as rask_main
extern void rask_main(void);

// Free what module-level consts hold. Generated alongside `rask_main`, empty
// when the program has no const worth freeing — so this is one symbol to link
// against rather than a conditional one (#1116).
extern void rask_const_free(void);

// ─── Print functions ──────────────────────────────────────────────

// One implementation per type, parameterized on the stream; the stdout and
// stderr entry points below are thin wrappers. Codegen calls the wrappers
// directly — it picks the pair from the builtin's name, so there's no
// stream argument to thread through MIR.
static void rask_fput_i64(FILE *out, int64_t val) {
    fprintf(out, "%lld", (long long)val);
}

static void rask_fput_bool(FILE *out, int8_t val) {
    fputs(val ? "true" : "false", out);
}

static void rask_fput_f64(FILE *out, double val) {
    char buf[RASK_F64_BUF_SIZE];
    rask_fmt_double(buf, sizeof(buf), val);
    fputs(buf, out);
}

static void rask_fput_f32(FILE *out, float val) {
    char buf[RASK_F64_BUF_SIZE];
    rask_fmt_float(buf, sizeof(buf), val);
    fputs(buf, out);
}

static void rask_fput_char(FILE *out, int32_t codepoint) {
    if (codepoint < 0x80) {
        putc(codepoint, out);
    } else if (codepoint < 0x800) {
        putc(0xC0 | (codepoint >> 6), out);
        putc(0x80 | (codepoint & 0x3F), out);
    } else if (codepoint < 0x10000) {
        putc(0xE0 | (codepoint >> 12), out);
        putc(0x80 | ((codepoint >> 6) & 0x3F), out);
        putc(0x80 | (codepoint & 0x3F), out);
    } else {
        putc(0xF0 | (codepoint >> 18), out);
        putc(0x80 | ((codepoint >> 12) & 0x3F), out);
        putc(0x80 | ((codepoint >> 6) & 0x3F), out);
        putc(0x80 | (codepoint & 0x3F), out);
    }
}

static void rask_fput_u64(FILE *out, uint64_t val) {
    fprintf(out, "%llu", (unsigned long long)val);
}

static void rask_fput_string(FILE *out, const RaskStr *s) {
    fputs(rask_string_ptr(s), out);
}

// ─── One print call, one line ──────────────────────────────
//
// A single `println("a {b} c")` is at least two writes — the text and the
// newline — and a multi-argument one is more. Two threads printing at once
// used to splice mid-line: "line 0 from thread 2line 194 from thread 1".
// Holding the stream's lock across the whole call makes one call atomic.
// stdio's own per-call locking is recursive, so the individual fputs inside
// just re-take a lock this thread already has.
//
// The depth counter is what makes it safe to panic mid-line: a longjmp out of
// here would otherwise leave the lock held forever and deadlock every later
// print. rask_print_unlock_all() runs on the panic path and unwinds it.
static __thread int print_lock_depth;
static __thread int eprint_lock_depth;

void rask_print_lock(void)    { flockfile(stdout); print_lock_depth++; }
void rask_print_unlock(void)  { if (print_lock_depth > 0) { print_lock_depth--; funlockfile(stdout); } }
void rask_eprint_lock(void)   { flockfile(stderr); eprint_lock_depth++; }
void rask_eprint_unlock(void) { if (eprint_lock_depth > 0) { eprint_lock_depth--; funlockfile(stderr); } }

// A line is half printed: another fiber on this thread would splice into it.
int rask_print_lock_held(void) {
    return print_lock_depth > 0 || eprint_lock_depth > 0;
}

// Drop whatever this thread still holds. Called before a panic longjmps past
// the matching unlock, and before the panic reporter writes to stderr.
void rask_print_unlock_all(void) {
    while (print_lock_depth > 0)  { print_lock_depth--;  funlockfile(stdout); }
    while (eprint_lock_depth > 0) { eprint_lock_depth--; funlockfile(stderr); }
}

// Under `--sim --trace`, what a task prints goes into its lane too (sim/TR2).
// Formatted a second time into memory, so the trace has the exact text the
// program wrote without stdout being taken over.
#ifdef RASK_SIM
#define TRACE_PRINT(put, val) do { \
        if (rask_sim_tracing()) { \
            char buf_[128]; \
            FILE *m_ = fmemopen(buf_, sizeof(buf_), "w"); \
            if (m_) { put(m_, val); long n_ = ftell(m_); fclose(m_); \
                      if (n_ > 0) rask_sim_trace_text(buf_, (size_t)n_); } \
        } \
    } while (0)
#else
#define TRACE_PRINT(put, val) ((void)0)
#endif

void rask_print_i64(int64_t val) { rask_fput_i64(stdout, val); TRACE_PRINT(rask_fput_i64, val); }
void rask_print_bool(int8_t val) { rask_fput_bool(stdout, val); TRACE_PRINT(rask_fput_bool, val); }
void rask_print_f64(double val) { rask_fput_f64(stdout, val); TRACE_PRINT(rask_fput_f64, val); }
void rask_print_f32(float val) { rask_fput_f32(stdout, val); TRACE_PRINT(rask_fput_f32, val); }
void rask_print_char(int32_t codepoint) { rask_fput_char(stdout, codepoint); TRACE_PRINT(rask_fput_char, codepoint); }
void rask_print_u64(uint64_t val) { rask_fput_u64(stdout, val); TRACE_PRINT(rask_fput_u64, val); }
void rask_print_string(const RaskStr *s) {
    rask_fput_string(stdout, s);
#ifdef RASK_SIM
    if (rask_sim_tracing()) rask_sim_trace_text(rask_string_ptr(s), (size_t)rask_string_len(s));
#endif
}
void rask_print_newline(void) {
    putchar('\n');
#ifdef RASK_SIM
    if (rask_sim_tracing()) rask_sim_trace_line_end();
#endif
}

void rask_eprint_i64(int64_t val) { rask_fput_i64(stderr, val); }
void rask_eprint_bool(int8_t val) { rask_fput_bool(stderr, val); }
void rask_eprint_f64(double val) { rask_fput_f64(stderr, val); }
void rask_eprint_f32(float val) { rask_fput_f32(stderr, val); }
void rask_eprint_char(int32_t codepoint) { rask_fput_char(stderr, codepoint); }
void rask_eprint_u64(uint64_t val) { rask_fput_u64(stderr, val); }
void rask_eprint_string(const RaskStr *s) { rask_fput_string(stderr, s); }
void rask_eprint_newline(void) { putc('\n', stderr); }

// ─── Runtime support ──────────────────────────────────────────────

void rask_exit(int64_t code) {
    exit((int)code);
}

// struct.targets/EX4: an error returned from main is a failed run — status 1.
// A panic is 101 and goes through rask_panic instead. `msg` is optional; when
// the error type has no message() there's nothing to print but the fact.
// Debug aid: fill the stack region that later frames will occupy with a nonzero
// pattern. A codegen path that reads a slot it never wrote sees 0 on a
// freshly-mapped stack and looks correct, which is why such bugs only show up
// after a program has run a while. Poisoning makes the read deterministic.
// Opt-in via RASK_POISON_STACK; when off this costs one load.
// The buffer is in a frame of its own, pushed only when poisoning is on: a
// program started with a small stack has no 192 KiB to spare otherwise.
__attribute__((noinline)) static void poison_below(void) {
    volatile unsigned char buf[192 * 1024];
    memset((void *)buf, 0xAA, sizeof buf);
    (void)buf[0];
}

__attribute__((noinline)) void rask_poison_stack(void) {
    static int enabled = -1;
    if (enabled < 0) {
        const char *e = getenv("RASK_POISON_STACK");
        enabled = (e && *e && *e != '0') ? 1 : 0;
    }
    if (enabled) {
        poison_below();
    }
}

_Noreturn void rask_main_error_exit(const RaskStr *msg) {
    fflush(stdout);
    if (msg && rask_string_len(msg) > 0) {
        fprintf(stderr, "error: main returned an error: %.*s\n", (int)rask_string_len(msg), rask_string_ptr(msg));
    } else {
        fprintf(stderr, "error: main returned an error\n");
    }
    exit(1);
}

// ─── Checked-arithmetic panic messages (ctrl.panic/F3) ─────
//
// F3: a panic message is a deterministic function of the failing operation's
// operands. Codegen used to emit a wholly static string — "integer overflow:
// addition exceeds i32 range [...]" — where the interpreter said "integer
// overflow: 2147483647 + 1 exceeds i32 range [...]". The type and range were
// there; the two numbers that actually overflowed weren't, so a user natively
// couldn't see which values got them there.
//
// `tail` is the static half codegen already had ("i32 range [...]"), `op` the
// operator's symbol. The operands come in as raw i64 words with `is_unsigned`
// saying how to read them, matching how the interpreter reinterprets a stored
// i64 as its kind's logical value.

_Noreturn void rask_panic_overflow_binary(const char *file, int32_t line, int32_t col,
                                          const char *op, const char *tail,
                                          int64_t lhs, int64_t rhs, int32_t is_unsigned) {
    char buf[RASK_PANIC_MSG_MAX];
    if (is_unsigned) {
        snprintf(buf, sizeof(buf), "integer overflow: %llu %s %llu exceeds %s",
                 (unsigned long long)lhs, op ? op : "?", (unsigned long long)rhs,
                 tail ? tail : "range");
    } else {
        snprintf(buf, sizeof(buf), "integer overflow: %lld %s %lld exceeds %s",
                 (long long)lhs, op ? op : "?", (long long)rhs, tail ? tail : "range");
    }
    rask_panic_at(file, line, col, buf);
}

_Noreturn void rask_panic_overflow_neg(const char *file, int32_t line, int32_t col,
                                       const char *tail, int64_t operand) {
    char buf[RASK_PANIC_MSG_MAX];
    snprintf(buf, sizeof(buf), "integer overflow: negating %lld exceeds %s",
             (long long)operand, tail ? tail : "range");
    rask_panic_at(file, line, col, buf);
}

_Noreturn void rask_panic_shift_amount(const char *file, int32_t line, int32_t col,
                                       const char *tail, int64_t amount) {
    char buf[RASK_PANIC_MSG_MAX];
    snprintf(buf, sizeof(buf), "shift amount %lld exceeds %s",
             (long long)amount, tail ? tail : "bit width");
    rask_panic_at(file, line, col, buf);
}

// `x!` failed. The two cases are different mistakes — nothing was there, versus
// a failure the code threw away — so they say so. `was_error` comes from the
// operand's type at the `!`, which is the only place that knows.
static const char *forced_message(int32_t was_error) {
    return was_error ? "! on a value that was an error"
                     : "! on a value that was absent";
}

void rask_panic_unwrap(int32_t was_error) {
    rask_panic(forced_message(was_error));
}

// A message that is built from Rask strings is a block of exactly its size.
// Every failure path below used to format into a fixed buffer (512 bytes, or 2
// KB), so a long string in an assertion, an error's `message()` or a hand-written
// panic came out cut off where the interpreter printed it whole. The length
// travels with each string because `rask_string_ptr` isn't NUL-terminated for
// every representation, and the pieces are copied by length rather than through
// `%.*s`, whose precision is an `int`.
typedef struct {
    char  *p;
    size_t len;
    size_t cap;
} MsgBuf;

static void msgbuf_put(MsgBuf *m, const char *text, size_t n) {
    if (m->len + n + 1 > m->cap) {
        size_t cap = m->cap ? m->cap : 64;
        while (cap < m->len + n + 1) cap *= 2;
        char *p = (char *)realloc(m->p, cap);
        if (!p) {
            fputs("panic: out of memory building a message\n", stderr);
            abort();
        }
        m->p = p;
        m->cap = cap;
    }
    memcpy(m->p + m->len, text, n);
    m->len += n;
    m->p[m->len] = '\0';
}

static void msgbuf_cstr(MsgBuf *m, const char *text) {
    msgbuf_put(m, text, strlen(text));
}

static void msgbuf_str(MsgBuf *m, const RaskStr *s) {
    int64_t len = s ? rask_string_len(s) : 0;
    msgbuf_put(m, s ? rask_string_ptr(s) : "", len > 0 ? (size_t)len : 0);
}

// Always a real block, even for an empty message, so the caller can free it.
static char *msgbuf_take(MsgBuf *m) {
    if (!m->p) msgbuf_put(m, "", 0);
    return m->p;
}

static char *string_text(const RaskStr *msg) {
    MsgBuf m = {0};
    msgbuf_str(&m, msg);
    return msgbuf_take(&m);
}

// `r!` on the error branch, with the error's own `message()` already rendered.
// ER15 says `!` panics using it, and every error type has one — so the reader
// gets "no route" rather than only "it was an error" (#1009). The absent case
// keeps `rask_panic_unwrap`: "absent" is the whole content there, and a `T?`
// has no error to ask.
static char *forced_error_text(const RaskStr *msg) {
    if (!msg || rask_string_len(msg) <= 0) {
        return rask_msg_format("%s", forced_message(1));
    }
    MsgBuf m = {0};
    msgbuf_cstr(&m, "! on a value that was an error: ");
    msgbuf_str(&m, msg);
    return msgbuf_take(&m);
}

// A Rask string as a C string, for the failure paths whose C side takes one:
// assert and check messages, skip reasons, panics. Per thread, and good until
// the next call — each caller prints or copies it straight away. The block
// grows to the longest message that thread has asked for.
static __thread char *message_buf;
static __thread size_t message_cap;

const char *rask_string_message(const RaskStr *s) {
    char *buf = message_buf;
    size_t cap = message_cap;
    int64_t len = s ? rask_string_len(s) : 0;
    size_t n = len > 0 ? (size_t)len : 0;
    if (cap < n + 1) {
        char *grown = (char *)realloc(buf, n + 1);
        if (!grown) {
            fputs("panic: out of memory building a message\n", stderr);
            abort();
        }
        buf = message_buf = grown;
        cap = message_cap = n + 1;
    }
    if (n) memcpy(buf, rask_string_ptr(s), n);
    buf[n] = '\0';
    return buf;
}

// What a thread that ran Rask code holds for itself, released on its way out.
// The message buffer lived until the process did, so every task thread that
// panicked left its message behind (#2080).
void rask_thread_end(void) {
    free(message_buf);
    message_buf = NULL;
    message_cap = 0;
    rask_stack_guard_thread_exit();
}

/* Panic with a Rask string as-is. `rask_panic` takes a C string, so a message
 * the compiled program built at run time — a `try` in a test block reporting
 * the error's own `message()` — had no way in. */
void rask_panic_str(const RaskStr *msg) {
    rask_panic_owned(string_text(msg));
}

void rask_panic_str_at(const char *file, int32_t line, int32_t col,
                       const RaskStr *msg) {
    rask_panic_at_owned(file, line, col, string_text(msg));
}

void rask_panic_forced_error(const RaskStr *msg) {
    rask_panic_owned(forced_error_text(msg));
}

void rask_panic_forced_error_at(const char *file, int32_t line, int32_t col,
                                const RaskStr *msg) {
    rask_panic_at_owned(file, line, col, forced_error_text(msg));
}

void rask_assert_fail(void) {
    rask_panic("assertion failed");
}

void rask_panic_unwrap_at(const char *file, int32_t line, int32_t col,
                          int32_t was_error) {
    rask_panic_at(file, line, col, forced_message(was_error));
}

void rask_assert_fail_at(const char *file, int32_t line, int32_t col) {
    rask_panic_at(file, line, col, "assertion failed");
}

void rask_assert_fail_msg(const char *msg) {
    rask_panic(msg ? msg : "assertion failed");
}

void rask_assert_fail_msg_at(const char *msg, const char *file,
                             int32_t line, int32_t col) {
    rask_panic_at(file, line, col, msg ? msg : "assertion failed");
}

// `assert` and `check` ask the same question and differ only in what happens
// after the answer — one unwinds, the other records and carries on. So the
// message is built once per operand kind and the two entry points below each
// formatter decide where it goes. Native `check` used to skip all of this and
// report the bare words "check failed", which said nothing about which check or
// what the values were, while the interpreter reported both.
static void fmt_cmp_i64(char *buf, size_t n, const char *what,
                        int64_t left, int64_t right, const char *op) {
    snprintf(buf, n, "%s: %lld %s %lld (left: %lld, right: %lld)",
             what, (long long)left, op ? op : "?",
             (long long)right, (long long)left, (long long)right);
}

void rask_assert_fail_cmp_i64(int64_t left, int64_t right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_i64(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_i64(int64_t left, int64_t right,
                             const char *op, const char *file,
                             int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_i64(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

// Bools reach here as scalars too, and `1 == 0` for `true == false` is the same
// mistake as the char one below: the number is the representation, not the
// value the reader wrote. The interpreter has always printed `true`/`false`,
// so this is also what makes a failed bool comparison read the same on both
// backends.
static void fmt_cmp_bool(char *buf, size_t n, const char *what,
                         int64_t left, int64_t right, const char *op) {
    const char *l = left ? "true" : "false";
    const char *r = right ? "true" : "false";
    snprintf(buf, n, "%s: %s %s %s (left: %s, right: %s)",
             what, l, op ? op : "?", r, l, r);
}

void rask_assert_fail_cmp_bool(int64_t left, int64_t right,
                               const char *op, const char *file,
                               int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_bool(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_bool(int64_t left, int64_t right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_bool(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

// Chars reach here as scalars, same as integers — but reporting `120 == 121`
// for `'x' == 'y'` tells the reader nothing. Print the characters.
static void fmt_cmp_char(char *buf, size_t n, const char *what,
                         int64_t left, int64_t right, const char *op) {
    RaskStr ls, rs;
    rask_char_to_string(&ls, (int32_t)left);
    rask_char_to_string(&rs, (int32_t)right);
    const char *lbuf = rask_string_ptr(&ls);
    const char *rbuf = rask_string_ptr(&rs);
    snprintf(buf, n, "%s: '%s' %s '%s' (left: '%s', right: '%s')",
             what, lbuf, op ? op : "?", rbuf, lbuf, rbuf);
}

void rask_assert_fail_cmp_char(int64_t left, int64_t right,
                               const char *op, const char *file,
                               int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_char(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_char(int64_t left, int64_t right,
                               const char *op, const char *file,
                               int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_char(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

// The two string operands arrive as `RaskStr *`, not as C strings. Read as
// `const char *` they printed the struct's first bytes — which for a short
// string *are* the characters, because those live inline, and for anything
// past the inline cap are a pointer. So a long string's assertion message came
// out as four bytes of garbage while a short one looked perfect (#848).
static char *fmt_cmp_str(const char *what, const RaskStr *left, const RaskStr *right,
                         const char *op) {
    // Quoted, because an empty string and a trailing space are invisible
    // otherwise (#848). No `(left:, right:)` half: the quotes already show
    // both, and the interpreter's renderer stops here too — the two printing
    // the same text is the point (#994). Strings carry no bound, so the message
    // is built to fit them.
    MsgBuf m = {0};
    msgbuf_cstr(&m, what);
    msgbuf_cstr(&m, ": \"");
    if (left) msgbuf_str(&m, left); else msgbuf_cstr(&m, "(null)");
    msgbuf_cstr(&m, "\" ");
    msgbuf_cstr(&m, op ? op : "?");
    msgbuf_cstr(&m, " \"");
    if (right) msgbuf_str(&m, right); else msgbuf_cstr(&m, "(null)");
    msgbuf_cstr(&m, "\"");
    return msgbuf_take(&m);
}

void rask_assert_fail_cmp_str(const RaskStr *left, const RaskStr *right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    rask_panic_at_owned(file, line, col, fmt_cmp_str("assertion failed", left, right, op));
}

void rask_check_fail_cmp_str(const RaskStr *left, const RaskStr *right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char *buf = fmt_cmp_str("check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
    free(buf);
}

// A comparison of values that aren't scalars: a Vec, a struct, an optional.
// Lowering renders each side in `{:debug}` form and hands over the two strings,
// so there is nothing type-specific to do here. Same line as the scalar kinds,
// `(left:, right:)` tail included, which is also what the interpreter prints.
// A rendered Vec is as long as the Vec, so the message is built to fit.
static char *fmt_cmp_debug(const char *what, const RaskStr *left, const RaskStr *right,
                           const char *op) {
    MsgBuf m = {0};
    msgbuf_cstr(&m, what);
    msgbuf_cstr(&m, ": ");
    msgbuf_str(&m, left);
    msgbuf_cstr(&m, " ");
    msgbuf_cstr(&m, op ? op : "?");
    msgbuf_cstr(&m, " ");
    msgbuf_str(&m, right);
    msgbuf_cstr(&m, " (left: ");
    msgbuf_str(&m, left);
    msgbuf_cstr(&m, ", right: ");
    msgbuf_str(&m, right);
    msgbuf_cstr(&m, ")");
    return msgbuf_take(&m);
}

void rask_assert_fail_cmp_debug(const RaskStr *left, const RaskStr *right,
                                const char *op, const char *file,
                                int32_t line, int32_t col) {
    rask_panic_at_owned(file, line, col, fmt_cmp_debug("assertion failed", left, right, op));
}

void rask_check_fail_cmp_debug(const RaskStr *left, const RaskStr *right,
                               const char *op, const char *file,
                               int32_t line, int32_t col) {
    char *buf = fmt_cmp_debug("check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
    free(buf);
}

// `%g` here rounded both operands to 6 significant digits, so two floats that
// differ past the 6th printed as the same number — "assertion failed: 1 == 1"
// for 1.000000001 vs 1.000000002, which reads like the assert machinery is
// broken rather than like a failing test (#898). Use the same formatter
// `println` already uses: shortest round-trip, never exponent
// form. What matters is that a reader comparing this message against a
// `println` of the same value sees one number, not two.
static void fmt_cmp_f64(char *buf, size_t n, const char *what,
                        double left, double right, const char *op) {
    char l[RASK_F64_BUF_SIZE], r[RASK_F64_BUF_SIZE];
    rask_fmt_double(l, sizeof(l), left);
    rask_fmt_double(r, sizeof(r), right);
    snprintf(buf, n, "%s: %s %s %s (left: %s, right: %s)",
             what, l, op ? op : "?", r, l, r);
}

void rask_assert_fail_cmp_f64(double left, double right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_f64(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_f64(double left, double right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_f64(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

// f32 operands get their own helper because the shortest round-trip depends on
// the width you check against. Widening to double first and formatting as a
// double spells out the f32's exact binary value — 1.1f reports as
// 1.100000023841858 — which is why `println` has had a separate f32 formatter
// all along. Reaching the f64 helper, an f32 assert printed a number no `println`
// of the same value would ever show.
static void fmt_cmp_f32(char *buf, size_t n, const char *what,
                        float left, float right, const char *op) {
    char l[RASK_F64_BUF_SIZE], r[RASK_F64_BUF_SIZE];
    rask_fmt_float(l, sizeof(l), left);
    rask_fmt_float(r, sizeof(r), right);
    snprintf(buf, n, "%s: %s %s %s (left: %s, right: %s)",
             what, l, op ? op : "?", r, l, r);
}

void rask_assert_fail_cmp_f32(float left, float right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_f32(buf, sizeof(buf), "assertion failed", left, right, op);
    rask_panic_at(file, line, col, buf);
}

void rask_check_fail_cmp_f32(float left, float right,
                              const char *op, const char *file,
                              int32_t line, int32_t col) {
    char buf[RASK_PANIC_MSG_MAX];
    fmt_cmp_f32(buf, sizeof(buf), "check failed", left, right, op);
    (void)file; (void)line; (void)col;
    rask_check_fail(buf);
}

// ─── I/O primitives ──────────────────────────────────────────────
// Thin wrappers around POSIX syscalls. Return values match POSIX
// conventions: bytes transferred on success, -1 on error.

#include <sys/socket.h>

// Every fd read, write and close goes through these rather than the syscall:
// under sim an fd may be one of sim's in-memory sockets (sim_net.c), which the
// kernel has never heard of.
//
// Sockets this runtime opens are non-blocking (`sock_nonblocking`), so a read
// or write that would block comes back EAGAIN and waits in `rask_io_wait`: a
// green task parks there and its worker runs another, anything else blocks in
// poll. A file or a pipe is blocking and never says EAGAIN, so it reads as
// before.
static void sock_nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL);
    if (flags >= 0) fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

static int would_block(void) {
    return errno == EAGAIN || errno == EWOULDBLOCK;
}

// A socket's timeout (net/N11) is kept in the kernel's SO_RCVTIMEO and
// SO_SNDTIMEO. Those do nothing on a non-blocking socket, so they are only
// storage here: read back when a call is about to wait, which costs one
// syscall on the slow path and none on the fast one, and every dup of the
// socket sees the same value. 0 means no limit.
static int64_t sock_timeout_ns(int64_t fd, int want_write) {
    struct timeval tv;
    socklen_t len = sizeof tv;
    if (getsockopt((int)fd, SOL_SOCKET, want_write ? SO_SNDTIMEO : SO_RCVTIMEO, &tv, &len) < 0) {
        return 0;
    }
    if (tv.tv_sec >= INT64_MAX / 1000000000LL) return INT64_MAX;
    return (int64_t)tv.tv_sec * 1000000000LL + (int64_t)tv.tv_usec * 1000LL;
}

// When a wait that starts now must end, or 0 for never. A `limit_ns` above
// 0 is this call's own and overrides the socket's.
static int64_t sock_deadline(int64_t fd, int want_write, int64_t limit_ns) {
    int64_t limit = limit_ns > 0 ? limit_ns : sock_timeout_ns(fd, want_write);
    return limit > 0 ? rask_io_deadline_after(limit) : 0;
}

// Wait for `fd`, failing the call as the OS would when the wait ends without
// it: ECANCELED reaches Rask as `IoError.Cancelled`, ETIMEDOUT as
// `IoError.TimedOut`. 0 when ready.
static int sock_wait(int64_t fd, int want_write, int64_t deadline_ns) {
    switch (rask_io_wait(fd, want_write, deadline_ns)) {
    case RASK_IO_READY: return 0;
    case RASK_IO_CANCELLED: errno = ECANCELED; return -1;
    default: errno = ETIMEDOUT; return -1;
    }
}

// One read, waiting at most `limit_ns`, or with 0 the socket's own timeout.
// `*deadline` is shared by every sock_read of one call, as sock_write's is:
// -1 until the first wait sets it, then when the call must end (0: never).
static ssize_t sock_read(int64_t fd, void *buf, size_t n, int64_t limit_ns, int64_t *deadline) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) return (ssize_t)rask_sim_net_read(fd, buf, n, limit_ns, deadline);
#endif
    for (;;) {
        ssize_t got = read((int)fd, buf, n);
        if (got >= 0 || !would_block()) return got;
        if (*deadline < 0) *deadline = sock_deadline(fd, 0, limit_ns);
        if (sock_wait(fd, 0, *deadline)) return -1;
    }
}

// All of it, as a blocking write would: a non-blocking one can stop part way.
// `*deadline` is shared by every sock_write of one call, so a peer that drains
// slowly can't stretch the call past its limit: -1 until the first wait sets
// it, then when the call must end (0 for never).
static ssize_t sock_write(int64_t fd, const void *buf, size_t n, int64_t *deadline) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) return (ssize_t)rask_sim_net_write(fd, buf, n, deadline);
#endif
    size_t done = 0;
    while (done < n) {
        ssize_t put = write((int)fd, (const char *)buf + done, n - done);
        if (put >= 0) {
            done += (size_t)put;
        } else if (would_block()) {
            if (*deadline < 0) *deadline = sock_deadline(fd, 1, 0);
            if (sock_wait(fd, 1, *deadline)) return done > 0 ? (ssize_t)done : -1;
        } else {
            return done > 0 ? (ssize_t)done : -1;
        }
    }
    return (ssize_t)done;
}

static int sock_close(int64_t fd) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) return rask_sim_net_close(fd);
#endif
    return close((int)fd);
}

static int64_t sock_dup(int64_t fd) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) return rask_sim_net_dup(fd);
#endif
    return (int64_t)dup((int)fd);
}

static int sock_shutdown_write(int64_t fd) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) return rask_sim_net_shutdown_write(fd);
#endif
    // ENOTCONN means the connection is already over (the peer finished and
    // the socket moved on, or it was reset): the write side is gone, which
    // is what was asked, so it counts as done (net/N10).
    if (shutdown((int)fd, SHUT_WR) < 0 && errno != ENOTCONN) return -1;
    return 0;
}

static int sock_accept(int64_t listen_fd) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(listen_fd)) return (int)rask_sim_net_accept(listen_fd);
#endif
    for (;;) {
        int client = accept((int)listen_fd, NULL, NULL);
        if (client >= 0) {
            // Linux doesn't pass O_NONBLOCK on to an accepted socket.
            sock_nonblocking(client);
            return client;
        }
        if (!would_block()) return -1;
        if (sock_wait(listen_fd, 0, 0)) return -1;
    }
}

int64_t rask_io_open(const char *path, int64_t flags, int64_t mode) {
    // A raw fd has no overlay behind it, so under sim only a read-only open
    // is allowed through (sim/B3, B5).
    if (((int)flags & O_ACCMODE) != O_RDONLY || ((int)flags & (O_CREAT | O_TRUNC))) {
        RASK_SIM_UNSIMULATED("opening `%s` to write through a raw fd", path);
    }
    return (int64_t)open(path, (int)flags, (mode_t)mode);
}

int64_t rask_io_close(int64_t fd) {
    return (int64_t)sock_close(fd);
}

int64_t rask_io_read(int64_t fd, void *buf, int64_t len) {
    int64_t deadline = -1;
    return (int64_t)sock_read(fd, buf, (size_t)len, 0, &deadline);
}

int64_t rask_io_write(int64_t fd, const void *buf, int64_t len) {
    int64_t deadline = -1;
    return (int64_t)sock_write(fd, buf, (size_t)len, &deadline);
}


// ─── Clone (shallow copy for i64-sized values) ───────────────────
// Strings and collection handles are pointer-sized; clone is identity.
int64_t rask_clone(int64_t value) { return value; }

// ─── IO module ────────────────────────────────────────────────────

// Writes the line, or says why there isn't one. Distinguishing EOF from a
// blank line is what stops every `loop { }` over stdin spinning once the input
// runs out; distinguishing EOF from a read *error* is what stops a failure
// being reported as end-of-input (#682).
int64_t rask_io_read_line(RaskStr *out, RaskStr *err_out) {
    RASK_SIM_UNSIMULATED("reading stdin");
    char buf[4096];
    rask_string_new(err_out);
    if (!fgets(buf, sizeof(buf), stdin)) {
        rask_string_new(out);
        if (ferror(stdin)) {
            rask_string_from(err_out, rask_io_error_text(errno));
            return RASK_STROUT_ERROR;
        }
        return RASK_STROUT_EOF;
    }
    size_t len = strlen(buf);
    if (len > 0 && buf[len - 1] == '\n') buf[--len] = '\0';
    if (len > 0 && buf[len - 1] == '\r') buf[--len] = '\0';
    rask_string_from_bytes(out, buf, (int64_t)len);
    return RASK_STROUT_OK;
}

// ─── FS module ────────────────────────────────────────────────────


// std.io/K1, K3. `whence` is 0 = Start, 1 = End, 2 = Current, which is the
// order `SeekFrom`'s variants are declared in — the enum is the source and this
// follows it rather than SEEK_SET's numbering.
//
// Both hand back the absolute position they landed on, or -1 with errno set,
// which is the shape every other file native here uses.
int64_t rask_file_seek(int64_t file, int64_t whence, int64_t offset) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) return -1;
    int w = whence == 1 ? SEEK_END : (whence == 2 ? SEEK_CUR : SEEK_SET);
    if (fseek(f, (long)offset, w) != 0) return -1;
    return (int64_t)ftell(f);
}

int64_t rask_file_position(int64_t file) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) return -1;
    return (int64_t)ftell(f);
}

// The handle, or -1 with errno set when `fopen` failed — the `File?` that
// `fs.open` turns into an IoError in Rask, where both backends read the same
// source. A failed open used to come back as a NULL `File`, which sailed
// through as a success until the first read (#858).
int64_t rask_fs_open(const RaskStr *path) {
    const char *p = rask_string_ptr(path);
    FILE *f = rask_libc_fopen(p, "r");
    return f ? (int64_t)(uintptr_t)f : -1;
}

int64_t rask_fs_create(const RaskStr *path) {
    const char *p = rask_string_ptr(path);
    FILE *f = rask_libc_fopen(p, "w");
    return f ? (int64_t)(uintptr_t)f : -1;
}

#include <sys/stat.h>
#include <dirent.h>

// Thin wrappers for libc functions whose names clash with Rask methods
// or that access C structs. Self-hosted stdlib calls these via extern "C".
// Every file operation in the stdlib reaches the filesystem through these,
// fs.rk and the natives here alike. Under sim that makes them the one place the
// overlay has to stand (sim/B5): reads the overlay has nothing for go to the
// real tree, and every change lands in memory.
int32_t rask_libc_rename(const char *from, const char *to) {
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_fs_rename(from, to);
#endif
    return rename(from, to);
}

// `fs.remove_file`: a file or a link, never a directory. `remove(3)` would
// take an empty directory too, which the interpreter's `remove_file` refuses
// with EISDIR — so one call answered two ways.
int32_t rask_libc_unlink(const char *path) {
#ifdef RASK_SIM
    if (rask_sim_active()) {
        struct stat st;
        if (rask_sim_fs_stat(path, &st) == 0 && S_ISDIR(st.st_mode)) {
            errno = EISDIR;
            return -1;
        }
        return rask_sim_fs_remove(path);
    }
#endif
    return unlink(path);
}

int32_t rask_libc_mkdir(const char *path, uint32_t mode) {
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_fs_mkdir(path);
#endif
    return mkdir(path, mode);
}

static int path_stat(const char *path, struct stat *st);

// `mkdir`, where a directory already there counts as made: one step of
// `fs.create_dir_all`. 0, or -1 with errno set — a file in the way is EEXIST.
int32_t rask_libc_mkdir_or_dir(const char *path, uint32_t mode) {
    if (rask_libc_mkdir(path, mode) == 0) return 0;
    int err = errno;
    struct stat st;
    if (err == EEXIST && path_stat(path, &st) == 0 && S_ISDIR(st.st_mode)) return 0;
    errno = err;
    return -1;
}

void *rask_libc_fopen(const char *path, const char *mode) {
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_fs_fopen(path, mode);
#endif
    return fopen(path, mode);
}

// The rest of what fs.rk calls in libc, passed straight through. fs.rk
// declares these names rather than libc's so that a program's `import c`
// of a libc header keeps the header's own declarations (#2984).
int32_t rask_libc_fclose(void *f) { return fclose((FILE *)f); }
int32_t rask_libc_ferror(void *f) { return ferror((FILE *)f); }
size_t rask_libc_fread(void *ptr, size_t size, size_t count, void *f) {
    return fread(ptr, size, count, (FILE *)f);
}
size_t rask_libc_fwrite(const void *ptr, size_t size, size_t count, void *f) {
    return fwrite(ptr, size, count, (FILE *)f);
}
int32_t rask_libc_fseek(void *f, int64_t offset, int32_t whence) {
    return fseek((FILE *)f, (long)offset, whence);
}
int64_t rask_libc_ftell(void *f) { return (int64_t)ftell((FILE *)f); }
size_t rask_libc_strlen(const char *s) { return strlen(s); }
char *rask_libc_getcwd(char *buf, size_t size) { return getcwd(buf, size); }
char *rask_libc_getenv(const char *name) { return getenv(name); }
char *rask_libc_realpath(const char *path, char *resolved) {
    return realpath(path, resolved);
}

static int path_stat(const char *path, struct stat *st) {
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_fs_stat(path, st);
#endif
    return stat(path, st);
}

int32_t rask_libc_access(const char *path, int32_t mode) {
#ifdef RASK_SIM
    // Existence is all sim answers: the overlay has no permissions to check.
    if (rask_sim_active()) {
        struct stat st;
        return rask_sim_fs_stat(path, &st);
    }
#endif
    return access(path, mode);
}

// A directory being listed. `fs.list_dir` walks this rather than libc's DIR so
// that sim can hand it the overlay's view instead (sim/B5): `names` is set and
// `dir` isn't.
typedef struct {
    DIR    *dir;
    char  **names;
    size_t  count;
    size_t  next;
} RaskDir;

void *rask_libc_opendir(const char *path) {
    RaskDir *d = (RaskDir *)calloc(1, sizeof(RaskDir));
    if (!d) return NULL;
#ifdef RASK_SIM
    if (rask_sim_active()) {
        d->names = rask_sim_fs_list(path, &d->count);
        if (!d->names) {
            free(d);
            return NULL;
        }
        return d;
    }
#endif
    d->dir = opendir(path);
    if (!d->dir) {
        free(d);
        return NULL;
    }
    return d;
}

// The next entry's name, or NULL at the end. Includes "." and "..", as
// readdir does.
const char *rask_libc_readdir(void *handle) {
    RaskDir *d = (RaskDir *)handle;
    if (d->dir) {
        struct dirent *e = readdir(d->dir);
        return e ? e->d_name : NULL;
    }
    return d->next < d->count ? d->names[d->next++] : NULL;
}

int32_t rask_libc_closedir(void *handle) {
    RaskDir *d = (RaskDir *)handle;
    int32_t rc = 0;
    if (d->dir) rc = closedir(d->dir);
    for (size_t i = 0; i < d->count; i++) free(d->names[i]);
    free(d->names);
    free(d);
    return rc;
}

// ─── errno → IoError ──────────────────────────────────────────────
//
// The self-hosted `fs.*` functions used to throw errno away and hand back
// `IoError.Other("could not open file")`, while the interpreter built the
// real variant from Rust's std::io::Error — so one failure read two
// different ways depending on the backend (#674). These three let the Rask
// side rebuild what the interpreter produces. The interpreter is the
// reference, so the wording below matches its `std::io::Error` output.

// `errno` is a macro over a thread-local, so Rask can't name it directly.
int32_t rask_io_errno(void) { return errno; }

// IoError variant index for an errno, in stdlib/io.rk declaration order.
// The E* values differ across platforms, so the mapping lives on this side
// rather than as numbers hardcoded in Rask.
int32_t rask_io_error_kind(int32_t err) {
    switch (err) {
        case ENOENT: return 0;                  // NotFound
        case EACCES: case EPERM: return 1;      // PermissionDenied
        case EEXIST: return 2;                  // AlreadyExists
        case EPIPE: return 3;                   // BrokenPipe
        case ECONNRESET: return 4;              // ConnectionReset
        case ETIMEDOUT: return 5;               // TimedOut
        case ECANCELED: return 8;               // Cancelled
        default: return 7;                      // Other
    }
}

// "No such file or directory (os error 2)" — the exact shape Rust's
// std::io::Error prints, so both backends say the same thing. The buffer is
// thread-local and the caller copies out of it immediately via string.from_raw.
const char *rask_io_error_text(int32_t err) {
    static _Thread_local char buf[256];
    snprintf(buf, sizeof(buf), "%s (os error %d)", strerror(err), err);
    return buf;
}

// `rask_io_error_text` as a Rask string, for `IoError.last_os_error()`.
void rask_io_error_message(RaskStr *out, int32_t err) {
    rask_string_from(out, rask_io_error_text(err));
}


// Stat helpers — return individual fields so Rask doesn't need struct access
// One stat, then read the fields off it. Rask can't hold a `struct stat`, and
// the three separate helpers below are three syscalls on a file that can change
// between them — plus none of them can tell "size 0" from "no such file". These
// report failure once and leave errno set for `IoError.last_os_error()` (#674).
static __thread struct stat rask_stat_buf;

int64_t rask_fs_stat_load(const RaskStr *path) {
    return path_stat(rask_string_ptr(path), &rask_stat_buf) == 0 ? 0 : -1;
}

// `File.metadata`: the same slot, filled from the open handle. Flushed first,
// so the size counts what this handle has written. Under sim a file is a
// cookie stream with no descriptor, and this fails with EBADF.
int64_t rask_file_stat_load(int64_t file) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    if (fflush(f) != 0) return -1;
    int fd = fileno(f);
    if (fd < 0) {
        errno = EBADF;
        return -1;
    }
    return fstat(fd, &rask_stat_buf) == 0 ? 0 : -1;
}
// Unsigned: st_size is non-negative after a successful stat, and `Metadata.size`
// is a u64 — `i64 as u64` is a sign reinterpret the cast rules reject (CV3).
uint64_t rask_stat_loaded_size(void) { return (uint64_t)rask_stat_buf.st_size; }
int64_t rask_stat_loaded_mtime(void) { return (int64_t)rask_stat_buf.st_mtime; }
int64_t rask_stat_loaded_atime(void) { return (int64_t)rask_stat_buf.st_atime; }

// What `path` is, without following a symlink: 1 file, 2 directory,
// 3 symlink, 4 anything else, or -1 with errno set. `fs.remove_dir_all` asks
// it so a link to a directory is removed as a link, never walked into. Sim
// has no links, and its stat is the answer there.
int64_t rask_fs_kind(const RaskStr *path) {
    struct stat st;
    const char *p = rask_string_ptr(path);
#ifdef RASK_SIM
    if (rask_sim_active()) {
        if (rask_sim_fs_stat(p, &st) != 0) return -1;
    } else
#endif
    if (lstat(p, &st) != 0) return -1;
    if (S_ISLNK(st.st_mode)) return 3;
    if (S_ISDIR(st.st_mode)) return 2;
    if (S_ISREG(st.st_mode)) return 1;
    return 4;
}

// `rmdir`: an empty directory only, where `remove` takes a file too.
int64_t rask_fs_remove_dir(const RaskStr *path) {
    const char *p = rask_string_ptr(path);
#ifdef RASK_SIM
    if (rask_sim_active()) {
        struct stat st;
        if (rask_sim_fs_stat(p, &st) == 0 && !S_ISDIR(st.st_mode)) {
            errno = ENOTDIR;
            return -1;
        }
        return rask_sim_fs_remove(p) == 0 ? 0 : -1;
    }
#endif
    return rmdir(p) == 0 ? 0 : -1;
}

// The names in a directory, without "." and "..": a RaskVec of strings, or
// -1 with errno set. `fs.read_dir` builds its entries from these.
int64_t rask_fs_read_dir_names(const RaskStr *path) {
    void *dir = rask_libc_opendir(rask_string_ptr(path));
    if (!dir) return -1;
    RaskVec *v = rask_vec_new(16, rask_elem_strs_one, 1, 0);
    const char *name;
    while ((name = rask_libc_readdir(dir)) != NULL) {
        if (strcmp(name, ".") == 0 || strcmp(name, "..") == 0) continue;
        RaskStr s;
        rask_string_from(&s, name);
        rask_vec_push(v, &s);
    }
    rask_libc_closedir(dir);
    return (int64_t)(uintptr_t)v;
}

// `fs.open_with`: the handle, or -1 with errno set. `flags` is the bits
// stdlib/fs.rk packs from an `OpenOptions` — 1 read, 2 write, 4 append,
// 8 create, 16 truncate — after it has rejected the combinations that open
// nothing. open(2) rather than fopen, because fopen's mode strings can't say
// "create, don't truncate". Sim's overlay only speaks fopen, so there the
// nearest mode stands in.
int64_t rask_fs_open_with(const RaskStr *path, int64_t flags) {
    const char *p = rask_string_ptr(path);
    int rd = (flags & 1) != 0, wr = (flags & 2) != 0, ap = (flags & 4) != 0;
    int cr = (flags & 8) != 0, tr = (flags & 16) != 0;
    const char *mode;
    if (ap) mode = rd ? "a+" : "a";
    else if (wr && (cr || tr)) mode = rd ? "w+" : "w";
    else if (wr) mode = "r+";
    else mode = "r";
#ifdef RASK_SIM
    if (rask_sim_active()) {
        FILE *f = rask_sim_fs_fopen(p, mode);
        return f ? (int64_t)(uintptr_t)f : -1;
    }
#endif
    int oflags = O_CLOEXEC;
    if ((wr || ap) && rd) oflags |= O_RDWR;
    else if (wr || ap) oflags |= O_WRONLY;
    else oflags |= O_RDONLY;
    if (ap) oflags |= O_APPEND;
    if (cr) oflags |= O_CREAT;
    if (tr) oflags |= O_TRUNC;
    int fd = open(p, oflags, 0666);
    if (fd < 0) return -1;
    FILE *f = fdopen(fd, mode);
    if (!f) {
        int err = errno;
        close(fd);
        errno = err;
        return -1;
    }
    return (int64_t)(uintptr_t)f;
}


// ─── File instance methods ────────────────────────────────────────
// Operate on FILE* handles returned by rask_fs_open / rask_fs_create.

// Read from the current position to EOF. Returns a RaskVec<u8>* (cast to
// int64_t), or -1 with errno set — `File.read_bytes` in stdlib/io.rk turns
// that into the IoError, which the runtime can't build, and `read_text` is
// that plus UTF-8 validation. A null handle is EBADF.
//
// Chunked rather than sized by ftell/fseek: a pipe or a terminal has no size to
// seek to, and a stream opened write-only reports one anyway (0). `ferror`
// says whether the read failed; the old sized read answered an empty Vec for a
// file it could not read at all.
int64_t rask_file_read_bytes(int64_t file) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    size_t cap = 4096, len = 0;
    char *buf = (char *)rask_alloc((int64_t)cap);
    for (;;) {
        if (len == cap) {
            buf = (char *)rask_realloc(buf, (int64_t)cap, (int64_t)(cap * 2));
            cap *= 2;
        }
        size_t n = fread(buf + len, 1, cap - len, f);
        len += n;
        if (n == 0) break;
    }
    if (ferror(f)) {
        int err = errno ? errno : EIO;
        rask_free(buf);
        errno = err;
        return -1;
    }
    RaskVec *v = rask_vec_from_bytes(buf, (int64_t)len);
    rask_free(buf);
    return (int64_t)(uintptr_t)v;
}

// One `fread` of up to `max` bytes: a RaskVec<u8>*, empty at the end of the
// file, or -1 with errno set. What `File.read` fills its buffer from.
int64_t rask_file_read_some(int64_t file, int64_t max) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    if (max <= 0) max = 1;
    char *buf = (char *)rask_alloc(max);
    size_t n = fread(buf, 1, (size_t)max, f);
    if (n == 0 && ferror(f)) {
        int err = errno ? errno : EIO;
        rask_free(buf);
        errno = err;
        return -1;
    }
    RaskVec *v = rask_vec_from_bytes(buf, (int64_t)n);
    rask_free(buf);
    return (int64_t)(uintptr_t)v;
}

// Hand what stdio holds for this file to the OS. 0, or -1 with errno set.
int64_t rask_file_flush(int64_t file) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    return fflush(f) == 0 ? 0 : -1;
}

// The File writes and close report 0, or -1 with errno set: the IoError is
// built on the Rask side (stdlib/io.rk), which the runtime can't do. A null
// handle is EBADF.

// `ferror`, not the count, says whether a write failed: an unbuffered cookie
// stream (the sim overlay's) reports the whole count for a write that failed.
int64_t rask_fwrite_all(void *stream, const char *ptr, size_t len) {
    FILE *f = (FILE *)stream;
    while (len > 0) {
        size_t written = fwrite(ptr, 1, len, f);
        if (ferror(f) || written == 0) {
            if (errno == 0) errno = EIO;
            return -1;
        }
        ptr += written;
        len -= written;
    }
    return 0;
}

int64_t rask_file_write_bytes(int64_t file, int64_t vec_ptr) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    return rask_fwrite_vec(file, (const RaskVec *)(uintptr_t)vec_ptr);
}

int64_t rask_file_write(int64_t file, const RaskStr *content) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) {
        errno = EBADF;
        return -1;
    }
    return rask_fwrite_all(f, rask_string_ptr(content), (size_t)rask_string_len(content));
}

int64_t rask_file_write_line(int64_t file, const RaskStr *content) {
    if (rask_file_write(file, content) != 0) return -1;
    return rask_fwrite_all((FILE *)(uintptr_t)file, "\n", 1);
}

// Buffered bytes reach the file here, so this is where a full disk usually
// says so.
int64_t rask_file_close(int64_t file) {
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) return 0;
    return fclose(f) == 0 ? 0 : -1;
}

RaskVec *rask_file_lines(int64_t file) {
    RaskVec *v = rask_vec_new(16, rask_elem_strs_one, 1, 0);
    FILE *f = (FILE *)(uintptr_t)file;
    if (!f) return v;
    // Rewind to start
    fseek(f, 0, SEEK_SET);
    char buf[4096];
    while (fgets(buf, sizeof(buf), f)) {
        size_t len = strlen(buf);
        if (len > 0 && buf[len - 1] == '\n') buf[--len] = '\0';
        if (len > 0 && buf[len - 1] == '\r') buf[--len] = '\0';
        RaskStr line;
        rask_string_from_bytes(&line, buf, (int64_t)len);
        rask_vec_push(v, &line);
    }
    return v;
}

// ─── Net module ───────────────────────────────────────────────────

#include <sys/socket.h>
#include <netinet/in.h>
#include <arpa/inet.h>
#include <netdb.h>
#include <math.h>


// Split "host:port" on the last colon. Returns 0 when there is no colon or
// either half is unusable — an address is host *and* port, and guessing a
// missing half is how "not-an-address" came to bind 0.0.0.0:0 and report
// success (#863).
static int net_split_addr(const RaskStr *addr, char *host, size_t host_cap,
                          char *port, size_t port_cap) {
    const char *a = rask_string_ptr(addr);
    const char *colon = strrchr(a, ':');
    if (!colon) return 0;
    size_t hlen = (size_t)(colon - a);
    size_t plen = strlen(colon + 1);
    if (hlen == 0 || hlen >= host_cap) return 0;
    if (plen == 0 || plen >= port_cap) return 0;
    memcpy(host, a, hlen);
    host[hlen] = '\0';
    memcpy(port, colon + 1, plen + 1);
    return 1;
}

// The listening fd, or -1 with errno set. `net.tcp_listen` asks
// `rask_net_resolves` first, so a name that doesn't resolve is reported as
// such; the errno here covers a name that stopped resolving in between.
int64_t rask_net_tcp_listen(const RaskStr *addr) {
    char host[256];
    char port_str[16];
    if (!net_split_addr(addr, host, sizeof(host), port_str, sizeof(port_str))) {
        errno = EINVAL;
        return -1;
    }
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_net_listen(host, port_str);
#endif

    // getaddrinfo rather than inet_pton, so "localhost:0" resolves the way it
    // does on the interpreter side — and so a name that resolves to nothing is
    // a failure instead of a silent 0.0.0.0.
    struct addrinfo hints, *result;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_PASSIVE;

    if (getaddrinfo(host, port_str, &hints, &result) != 0) {
        errno = EADDRNOTAVAIL;
        return -1;
    }

    int fd = socket(result->ai_family, result->ai_socktype, result->ai_protocol);
    if (fd < 0) {
        freeaddrinfo(result);
        return -1;
    }

    int opt = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &opt, sizeof(opt));
    sock_nonblocking(fd);

    if (bind(fd, result->ai_addr, result->ai_addrlen) < 0) {
        int saved = errno;
        close(fd);
        freeaddrinfo(result);
        errno = saved;
        return -1;
    }
    freeaddrinfo(result);
    if (listen(fd, 128) < 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    return (int64_t)fd;
}

int64_t rask_net_tcp_accept(int64_t listen_fd) {
    int client = sock_accept(listen_fd);
    return (int64_t)client;
}

// Connect to host:port, giving up at `deadline_ns` (0: never). The fd, or -1
// with errno set; as with listen, a name that doesn't resolve was caught by
// `rask_net_resolves` before this. The name lookup itself is not bounded:
// getaddrinfo blocks and takes no timeout.
static int64_t net_connect_fd(const char *host, const char *port_str, int64_t deadline_ns) {
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_net_connect(host, port_str, deadline_ns);
#endif
    // Resolve hostname via getaddrinfo (handles both IPs and DNS names)
    struct addrinfo hints, *result;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;

    if (getaddrinfo(host, port_str, &hints, &result) != 0) {
        errno = EADDRNOTAVAIL;
        return -1;
    }

    int fd = socket(result->ai_family, result->ai_socktype, result->ai_protocol);
    if (fd < 0) {
        freeaddrinfo(result);
        return -1;
    }

    // Non-blocking, so a slow handshake parks a task instead of its worker:
    // EINPROGRESS, wait for writable, then SO_ERROR says how it went.
    sock_nonblocking(fd);
    if (connect(fd, result->ai_addr, result->ai_addrlen) < 0) {
        if (errno != EINPROGRESS) {
            int saved = errno;
            close(fd);
            freeaddrinfo(result);
            errno = saved;
            return -1;
        }
        if (sock_wait(fd, 1, deadline_ns)) {
            int saved = errno;
            close(fd);
            freeaddrinfo(result);
            errno = saved;
            return -1;
        }
        int err = 0;
        socklen_t len = sizeof(err);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &len) < 0 || err != 0) {
            close(fd);
            freeaddrinfo(result);
            errno = err ? err : errno;
            return -1;
        }
    }

    freeaddrinfo(result);
    return (int64_t)fd;
}

int64_t rask_net_tcp_connect(const RaskStr *addr) {
    char host[256];
    char port_str[16];
    if (!net_split_addr(addr, host, sizeof(host), port_str, sizeof(port_str))) {
        errno = EINVAL;
        return -1;
    }
    return net_connect_fd(host, port_str, 0);
}

// `rask_net_tcp_connect`, failing with ETIMEDOUT once `limit_ns` has passed.
int64_t rask_net_tcp_connect_within(const RaskStr *addr, int64_t limit_ns) {
    char host[256];
    char port_str[16];
    if (!net_split_addr(addr, host, sizeof(host), port_str, sizeof(port_str))) {
        errno = EINVAL;
        return -1;
    }
    if (limit_ns <= 0) {
        errno = ETIMEDOUT;
        return -1;
    }
    return net_connect_fd(host, port_str, rask_io_deadline_after(limit_ns));
}

// How long each read or write on `fd` may wait, 0 for no limit (net/N11).
int64_t rask_net_set_timeout(int64_t fd, int64_t limit_ns) {
    if (limit_ns < 0) limit_ns = 0;
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) return rask_sim_net_set_timeout(fd, limit_ns);
#endif
    struct timeval tv = { .tv_sec = (time_t)(limit_ns / 1000000000LL),
                          .tv_usec = (suseconds_t)((limit_ns % 1000000000LL + 999) / 1000) };
    if (tv.tv_usec >= 1000000) { tv.tv_sec += 1; tv.tv_usec -= 1000000; }
    if (setsockopt((int)fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) < 0) return -1;
    if (setsockopt((int)fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv) < 0) return -1;
    return 0;
}

// ─── Socket I/O ───────────────────────────────────────────────────

// One read of whatever has arrived on a connection, up to `max` bytes, as a
// `Vec<u8>` cast to i64: empty at the end of the stream, -1 with errno set when
// the read failed. stdlib/http.rk frames its messages on top of this, so the
// framing is Rask both backends run rather than a C copy of it here.
// A `limit_ns` above 0 bounds this read's wait in place of the socket's
// timeout (net/N11), so a caller with a deadline of its own needn't change
// the socket's setting each time.
int64_t rask_net_read_some(int64_t fd, int64_t max, int64_t limit_ns) {
    if (max <= 0) max = 1;
    if (max > 65536) max = 65536;
    char buf[65536];
    int64_t deadline = -1;
    ssize_t n = sock_read(fd, buf, (size_t)max, limit_ns, &deadline);
    if (n < 0) return -1;
    RaskVec *v = rask_vec_from_bytes(buf, n);
    return (int64_t)(uintptr_t)v;
}

// Write a RaskStr to fd. Returns bytes written or -1.
int64_t rask_io_write_string(int64_t fd, int64_t str_ptr) {
    const RaskStr *s = (const RaskStr *)(uintptr_t)str_ptr;
    if (!s) return 0;
    const char *data = rask_string_ptr(s);
    int64_t len = rask_string_len(s);
    int64_t written = 0;
    int64_t deadline = -1;
    while (written < len) {
        ssize_t n = sock_write(fd, data + written, (size_t)(len - written), &deadline);
        if (n < 0) return -1;
        written += n;
    }
    return written;
}

// ─── Standard streams ─────────────────────────────────────────────
//
// Through stdio rather than write(2), so a handle's output interleaves with
// `println` in the order the program wrote it — `println` is buffered, and a
// raw fd write would jump the queue.
//
// The stream is named by a number the Rask handle carries: 1 = stdout,
// 2 = stderr, 0 = stdin. `Stdout`/`Stderr`/`Stdin` used to be empty structs with
// no native entry point for anything (#859), which left the stream id nowhere to
// live.
static FILE *std_stream(int64_t which) {
    if (which == 2) return stderr;
    if (which == 0) return stdin;
    return stdout;
}

int64_t rask_io_std_write_text(int64_t which, int64_t str_ptr) {
    const RaskStr *s = (const RaskStr *)(uintptr_t)str_ptr;
    if (!s) return 0;
    FILE *f = std_stream(which);
    int64_t len = rask_string_len(s);
    if (len <= 0) return 0;
    size_t n = fwrite(rask_string_ptr(s), 1, (size_t)len, f);
    return n == (size_t)len ? len : -1;
}

// A `Vec<u8>`'s buffer is its bytes, one per element.
int64_t rask_io_std_write_bytes(int64_t which, int64_t vec_ptr) {
    const RaskVec *v = (const RaskVec *)(uintptr_t)vec_ptr;
    int64_t len = rask_vec_len(v);
    if (len <= 0) return 0;
    size_t n = fwrite(rask_vec_get(v, 0), 1, (size_t)len, std_stream(which));
    return n == (size_t)len ? len : -1;
}

int64_t rask_io_std_flush(int64_t which) {
    return fflush(std_stream(which)) == 0 ? 0 : -1;
}

// Read up to `max` bytes from stdin, stopping at end of input. Returns a
// `Vec<u8>` cast to i64.
int64_t rask_io_std_read_bytes(int64_t max) {
    RASK_SIM_UNSIMULATED("reading stdin");
    RaskVec *v = rask_vec_new(1, NULL, 0, 0);
    if (max <= 0) return (int64_t)(uintptr_t)v;
    for (int64_t i = 0; i < max; i++) {
        int c = fgetc(stdin);
        if (c == EOF) break;
        uint8_t byte = (uint8_t)c;
        rask_vec_push(v, &byte);
    }
    return (int64_t)(uintptr_t)v;
}

// Close a network socket (listening or connected).
void rask_net_close(int64_t fd) {
    if (fd >= 0) sock_close(fd);
}

// A second descriptor for the same socket, or -1 with errno set.
int64_t rask_net_dup(int64_t fd) {
    if (fd < 0) {
        errno = EBADF;
        return -1;
    }
    return sock_dup(fd);
}

// Half-close: no more sending, reads still work (net/N10). 0, or -1 with
// errno set.
int64_t rask_net_shutdown_write(int64_t fd) {
    if (fd < 0) {
        errno = EBADF;
        return -1;
    }
    return (int64_t)sock_shutdown_write(fd);
}

// Write all data to a TCP connection. Returns 0 on success, -1 on error.
int64_t rask_net_write_all(int64_t fd, int64_t str_ptr) {
    const RaskStr *s = (const RaskStr *)(intptr_t)str_ptr;
    const char *data = rask_string_ptr(s);
    int64_t len = rask_string_len(s);
    int64_t written = 0;
    int64_t deadline = -1;
    while (written < len) {
        ssize_t n = sock_write(fd, data + written, (size_t)(len - written), &deadline);
        if (n < 0) return -1;
        written += n;
    }
    return 0;
}

// Read until the peer closes into a fresh Vec<u8>, or -1 with errno set.
// The socket's limit covers the whole call (net/N11).
int64_t rask_net_read_bytes(int64_t fd) {
    char *buf = (char *)rask_alloc(65536);
    int64_t total = 0;
    int64_t cap = 65536;
    int64_t deadline = -1;
    for (;;) {
        ssize_t n = sock_read(fd, buf + total, (size_t)(cap - total), 0, &deadline);
        if (n == 0) break;
        // A failed read isn't the end of the stream: what arrived so far is
        // not the message, and handing it back as one hid a reset connection.
        if (n < 0) {
            int err = errno;
            rask_free(buf);
            errno = err;
            return -1;
        }
        total += n;
        if (total >= cap) {
            cap *= 2;
            buf = (char *)rask_realloc(buf, cap / 2, cap);
        }
    }
    RaskVec *v = rask_vec_from_bytes(buf, total);
    rask_free(buf);
    return (int64_t)(uintptr_t)v;
}

// Write all bytes in a Vec<u8> to a TCP connection. Returns 0 on success, -1 on error.
int64_t rask_net_write_bytes(int64_t fd, int64_t vec_ptr) {
    const RaskVec *v = (const RaskVec *)(intptr_t)vec_ptr;
    int64_t len = rask_vec_len(v);
    if (len <= 0) return 0;
    const char *bytes = (const char *)rask_vec_get(v, 0);
    int64_t written = 0;
    int64_t deadline = -1;
    while (written < len) {
        ssize_t n = sock_write(fd, bytes + written, (size_t)(len - written), &deadline);
        if (n < 0) return -1;
        written += n;
    }
    return 0;
}

// Get the remote address of a TCP connection as "ip:port" string.
void rask_net_remote_addr(RaskStr *out, int64_t fd) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) {
        char buf[64];
        rask_sim_net_addr(fd, 1, buf, sizeof(buf));
        rask_string_from(out, buf);
        return;
    }
#endif
    struct sockaddr_in addr;
    socklen_t addrlen = sizeof(addr);
    if (getpeername((int)fd, (struct sockaddr *)&addr, &addrlen) < 0) {
        rask_string_from(out, "unknown");
        return;
    }
    char ip[INET_ADDRSTRLEN];
    inet_ntop(AF_INET, &addr.sin_addr, ip, sizeof(ip));
    char buf[64];
    snprintf(buf, sizeof(buf), "%s:%d", ip, ntohs(addr.sin_port));
    rask_string_from(out, buf);
}

// ─── UDP ───────────────────────────────────────────────────────

// Largest payload one IPv4 datagram carries.
#define UDP_MAX_PAYLOAD 65507

// Resolve host:port for a datagram socket. 0, or -2 when it names nothing.
static int udp_resolve(const char *host, const char *port, struct sockaddr_storage *out,
                       socklen_t *out_len) {
    struct addrinfo hints, *result;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_DGRAM;
    if (getaddrinfo(host, port, &hints, &result) != 0) return -2;
    memcpy(out, result->ai_addr, result->ai_addrlen);
    *out_len = result->ai_addrlen;
    freeaddrinfo(result);
    return 0;
}

// Whether "host:port" names an IPv4 address (net.resolves). Under sim the
// bind decides: sim's network is loopback only, and it says so by name.
int8_t rask_net_resolves(const RaskStr *addr) {
    char host[256];
    char port_str[16];
    if (!net_split_addr(addr, host, sizeof(host), port_str, sizeof(port_str))) return 0;
#ifdef RASK_SIM
    if (rask_sim_active()) return 1;
#endif
    struct sockaddr_storage sa;
    socklen_t sa_len;
    return udp_resolve(host, port_str, &sa, &sa_len) == 0;
}

// net.resolve: every address `host` names, IPv4 and IPv6, as strings in the
// order getaddrinfo ranks them — a RaskVec of strings, or -1 when the name
// doesn't resolve. One socket type in the hints, so each address comes once
// rather than once per protocol.
int64_t rask_net_resolve(const RaskStr *host) {
    const char *h = rask_string_ptr(host);
    RASK_SIM_UNSIMULATED("resolving `%s`", h);
    struct addrinfo hints, *result;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(h, NULL, &hints, &result) != 0) return -1;
    RaskVec *v = rask_vec_new(16, rask_elem_strs_one, 1, 0);
    for (struct addrinfo *a = result; a; a = a->ai_next) {
        char buf[INET6_ADDRSTRLEN];
        const void *src = a->ai_family == AF_INET
            ? (const void *)&((struct sockaddr_in *)a->ai_addr)->sin_addr
            : (const void *)&((struct sockaddr_in6 *)a->ai_addr)->sin6_addr;
        if (a->ai_family != AF_INET && a->ai_family != AF_INET6) continue;
        if (!inet_ntop(a->ai_family, src, buf, sizeof(buf))) continue;
        RaskStr s;
        rask_string_from(&s, buf);
        rask_vec_push(v, &s);
    }
    freeaddrinfo(result);
    return (int64_t)(uintptr_t)v;
}

// net.udp_bind: the fd, or -1 with errno set.
int64_t rask_net_udp_bind(const RaskStr *addr) {
    char host[256];
    char port_str[16];
    if (!net_split_addr(addr, host, sizeof(host), port_str, sizeof(port_str))) {
        errno = EINVAL;
        return -1;
    }
#ifdef RASK_SIM
    if (rask_sim_active()) return rask_sim_net_udp_bind(host, port_str);
#endif
    struct sockaddr_storage sa;
    socklen_t sa_len;
    if (udp_resolve(host, port_str, &sa, &sa_len) != 0) {
        // Resolved a moment ago in net.resolves, gone now.
        errno = EADDRNOTAVAIL;
        return -1;
    }
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return -1;
    if (bind(fd, (struct sockaddr *)&sa, sa_len) < 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    sock_nonblocking(fd);
    return (int64_t)fd;
}

// Send one datagram: 0, -1 with errno set, -2 when `addr` doesn't resolve.
int64_t rask_net_udp_send_to(int64_t fd, int64_t vec_ptr, const RaskStr *addr) {
    char host[256];
    char port_str[16];
    if (!net_split_addr(addr, host, sizeof(host), port_str, sizeof(port_str))) {
        return -2;
    }
    const RaskVec *v = (const RaskVec *)(intptr_t)vec_ptr;
    int64_t len = rask_vec_len(v);
    if (len > UDP_MAX_PAYLOAD) {
        errno = EMSGSIZE;
        return -1;
    }
    const char *bytes = (const char *)(uintptr_t)rask_vec_as_ptr(v);
    int64_t result;
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) {
        return rask_sim_net_send_to(fd, bytes, (size_t)len, host, port_str);
    }
#endif
    struct sockaddr_storage sa;
    socklen_t sa_len;
    if (udp_resolve(host, port_str, &sa, &sa_len) != 0) return -2;
    for (;;) {
        ssize_t put = sendto((int)fd, bytes, (size_t)len, 0, (struct sockaddr *)&sa, sa_len);
        if (put >= 0) {
            result = 0;
            break;
        }
        if (!would_block()) {
            result = -1;
            break;
        }
        if (sock_wait(fd, 1, 0)) {
            result = -1;
            break;
        }
    }
    return result;
}

// One datagram: a Vec<u8> of the payload, then the sender as "ip:port", then
// that address's length in one byte; or -1 with errno set. stdlib/net.rk
// takes it apart. Without `wait`, an empty Vec when nothing has arrived: a
// real one always has the length byte.
static int64_t udp_receive(int64_t fd, int wait) {
    static __thread char buf[UDP_MAX_PAYLOAD + 64];
    char from[64];
    ssize_t n;
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) {
        n = (ssize_t)rask_sim_net_receive_from(fd, buf, UDP_MAX_PAYLOAD, from, sizeof(from), wait);
        if (n == -2) return (int64_t)(uintptr_t)rask_vec_from_bytes(buf, 0);
        if (n < 0) return -1;
        goto got;
    }
#endif
    for (;;) {
        struct sockaddr_in sa;
        socklen_t sa_len = sizeof(sa);
        n = recvfrom((int)fd, buf, UDP_MAX_PAYLOAD, 0, (struct sockaddr *)&sa, &sa_len);
        if (n >= 0) {
            char ip[INET_ADDRSTRLEN];
            inet_ntop(AF_INET, &sa.sin_addr, ip, sizeof(ip));
            snprintf(from, sizeof(from), "%s:%d", ip, ntohs(sa.sin_port));
            break;
        }
        if (!would_block()) return -1;
        if (!wait) return (int64_t)(uintptr_t)rask_vec_from_bytes(buf, 0);
        if (sock_wait(fd, 0, 0)) return -1;
    }
#ifdef RASK_SIM
got:
#endif
    {
        size_t from_len = strlen(from);
        memcpy(buf + n, from, from_len);
        buf[n + (ssize_t)from_len] = (char)from_len;
        RaskVec *v = rask_vec_from_bytes(buf, n + (int64_t)from_len + 1);
        return (int64_t)(uintptr_t)v;
    }
}

// UdpSocket.receive_from: waits.
int64_t rask_net_udp_receive(int64_t fd) {
    return udp_receive(fd, 1);
}

// UdpSocket.try_receive_from: doesn't.
int64_t rask_net_udp_try_receive(int64_t fd) {
    return udp_receive(fd, 0);
}

// Local address a listener/connection is bound to (TcpListener.local_addr).
void rask_net_local_addr(RaskStr *out, int64_t fd) {
#ifdef RASK_SIM
    if (rask_sim_net_owns(fd)) {
        char buf[64];
        rask_sim_net_addr(fd, 0, buf, sizeof(buf));
        rask_string_from(out, buf);
        return;
    }
#endif
    struct sockaddr_in addr;
    socklen_t addrlen = sizeof(addr);
    if (getsockname((int)fd, (struct sockaddr *)&addr, &addrlen) < 0) {
        rask_string_from(out, "unknown");
        return;
    }
    char ip[INET_ADDRSTRLEN];
    inet_ntop(AF_INET, &addr.sin_addr, ip, sizeof(ip));
    char buf[64];
    snprintf(buf, sizeof(buf), "%s:%d", ip, ntohs(addr.sin_port));
    rask_string_from(out, buf);
}

// `fs.metadata` is implemented in Rask now (stdlib/fs.rk). The C version
// returned NULL on failure, which codegen handed back as a valid `Metadata`,
// so the `catch` never ran and reading a field went through null — a `T or E`
// needs its error built on the Rask side (#674). `rask_stat_load` and the
// `rask_stat_loaded_*` readers above are what replaced it.


// Stub: create a Map from a static array of key-value pairs.
int64_t rask_map_from(int64_t pairs_ptr) {
    (void)pairs_ptr;
    return (int64_t)(uintptr_t)rask_map_new(8, 8, NULL, 0, 0, NULL, 0, 0);
}

// ─── JSON module ──────────────────────────────────────────────────

// Growable JSON buffer
struct RaskJsonBuf {
    char *data;
    int64_t len;
    int64_t cap;
    int field_count;
};

static void json_buf_grow(struct RaskJsonBuf *b, int64_t needed) {
    int64_t required = rask_safe_add(b->len, needed);
    if (required <= b->cap) return;
    int64_t new_cap = b->cap;
    if (new_cap > INT64_MAX / 2) rask_panic("JSON buffer overflow");
    new_cap *= 2;
    if (new_cap < required) new_cap = required;
    b->data = (char *)rask_realloc(b->data, b->cap, new_cap);
    b->cap = new_cap;
}

static void json_buf_append(struct RaskJsonBuf *b, const char *s, int64_t len) {
    json_buf_grow(b, len);
    memcpy(b->data + b->len, s, (size_t)len);
    b->len += len;
}

static void json_buf_append_cstr(struct RaskJsonBuf *b, const char *s) {
    json_buf_append(b, s, (int64_t)strlen(s));
}

// Every byte below 0x20 has to be escaped for the text to be JSON at all
// (RFC 8259 §7); the interpreter writes them as `\uXXXX`, so this does too.
static void json_buf_append_escaped(struct RaskJsonBuf *b, const char *s, int64_t len) {
    json_buf_append(b, "\"", 1);
    for (int64_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)s[i];
        switch (c) {
            case '"':  json_buf_append(b, "\\\"", 2); break;
            case '\\': json_buf_append(b, "\\\\", 2); break;
            case '\n': json_buf_append(b, "\\n", 2); break;
            case '\r': json_buf_append(b, "\\r", 2); break;
            case '\t': json_buf_append(b, "\\t", 2); break;
            case '\b': json_buf_append(b, "\\b", 2); break;
            case '\f': json_buf_append(b, "\\f", 2); break;
            default:
                if (c < 0x20) {
                    char esc[7];
                    snprintf(esc, sizeof esc, "\\u%04x", c);
                    json_buf_append(b, esc, 6);
                } else {
                    json_buf_append(b, (const char *)&s[i], 1);
                }
        }
    }
    json_buf_append(b, "\"", 1);
}

RaskJsonBuf *rask_json_buf_new(void) {
    RaskJsonBuf *b = (RaskJsonBuf *)rask_alloc(sizeof(RaskJsonBuf));
    *b = (RaskJsonBuf){ .cap = 256 };
    b->data = (char *)rask_alloc(b->cap);
    json_buf_append_cstr(b, "{");
    return b;
}

void rask_json_buf_add_string(RaskJsonBuf *buf, const RaskStr *key, const RaskStr *val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(key), rask_string_len(key));
    json_buf_append_cstr(buf, ":");
    json_buf_append_escaped(buf, rask_string_ptr(val), rask_string_len(val));
    buf->field_count++;
}

// A `u64` past i64::MAX is a positive number, not the negative its bits read
// as (#1967).
void rask_json_buf_add_u64(RaskJsonBuf *buf, const RaskStr *key, uint64_t val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(key), rask_string_len(key));
    char num[32];
    snprintf(num, sizeof(num), ":%llu", (unsigned long long)val);
    json_buf_append_cstr(buf, num);
    buf->field_count++;
}

void rask_json_buf_add_i64(RaskJsonBuf *buf, const RaskStr *key, int64_t val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(key), rask_string_len(key));
    char num[32];
    snprintf(num, sizeof(num), ":%lld", (long long)val);
    json_buf_append_cstr(buf, num);
    buf->field_count++;
}

// JSON has no NaN or infinity, so those are written as `null`, which is what
// the interpreter writes (#1966). Everything else is the formatter `to_string`
// uses.
static void json_fmt_double(char *out, size_t size, double val) {
    if (isnan(val) || isinf(val)) {
        snprintf(out, size, "null");
        return;
    }
    rask_fmt_double(out, size, val);
}

void rask_json_buf_add_f64(RaskJsonBuf *buf, const RaskStr *key, double val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(key), rask_string_len(key));
    char num[RASK_F64_BUF_SIZE + 1];
    num[0] = ':';
    json_fmt_double(num + 1, sizeof(num) - 1, val);
    json_buf_append_cstr(buf, num);
    buf->field_count++;
}

void rask_json_buf_add_bool(RaskJsonBuf *buf, const RaskStr *key, int64_t val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(key), rask_string_len(key));
    json_buf_append_cstr(buf, val ? ":true" : ":false");
    buf->field_count++;
}

void rask_json_buf_add_raw(RaskJsonBuf *buf, const RaskStr *key, const RaskStr *raw_json) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(key), rask_string_len(key));
    json_buf_append_cstr(buf, ":");
    json_buf_append(buf, rask_string_ptr(raw_json), rask_string_len(raw_json));
    buf->field_count++;
}

void rask_json_buf_finish(RaskStr *out, RaskJsonBuf *buf) {
    json_buf_append_cstr(buf, "}");
    rask_string_from_bytes(out, buf->data, buf->len);
    rask_free(buf->data);
    rask_free(buf);
}

// ─── JSON array buffer ──────────────────────────────────────────

RaskJsonBuf *rask_json_buf_new_array(void) {
    RaskJsonBuf *b = (RaskJsonBuf *)rask_alloc(sizeof(RaskJsonBuf));
    *b = (RaskJsonBuf){ .cap = 256 };
    b->data = (char *)rask_alloc(b->cap);
    json_buf_append_cstr(b, "[");
    return b;
}

void rask_json_buf_array_add_raw(RaskJsonBuf *buf, const RaskStr *raw_json) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append(buf, rask_string_ptr(raw_json), rask_string_len(raw_json));
    buf->field_count++;
}

void rask_json_buf_array_add_string(RaskJsonBuf *buf, const RaskStr *val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_escaped(buf, rask_string_ptr(val), rask_string_len(val));
    buf->field_count++;
}

void rask_json_buf_array_add_i64(RaskJsonBuf *buf, int64_t val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    char num[32];
    snprintf(num, sizeof(num), "%lld", (long long)val);
    json_buf_append_cstr(buf, num);
    buf->field_count++;
}

void rask_json_buf_array_add_u64(RaskJsonBuf *buf, uint64_t val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    char num[32];
    snprintf(num, sizeof(num), "%llu", (unsigned long long)val);
    json_buf_append_cstr(buf, num);
    buf->field_count++;
}

void rask_json_buf_array_add_f64(RaskJsonBuf *buf, double val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    char num[RASK_F64_BUF_SIZE];
    json_fmt_double(num, sizeof(num), val);
    json_buf_append_cstr(buf, num);
    buf->field_count++;
}

void rask_json_buf_array_add_bool(RaskJsonBuf *buf, int64_t val) {
    if (buf->field_count > 0) json_buf_append_cstr(buf, ",");
    json_buf_append_cstr(buf, val ? "true" : "false");
    buf->field_count++;
}

void rask_json_buf_finish_array(RaskStr *out, RaskJsonBuf *buf) {
    json_buf_append_cstr(buf, "]");
    rask_string_from_bytes(out, buf->data, buf->len);
    rask_free(buf->data);
    rask_free(buf);
}

void rask_json_encode_string(RaskStr *out, const RaskStr *s) {
    struct RaskJsonBuf b;
    b.cap = 256;
    b.data = (char *)rask_alloc(b.cap);
    b.len = 0;
    b.field_count = 0;
    json_buf_append_escaped(&b, rask_string_ptr(s), rask_string_len(s));
    rask_string_from_bytes(out, b.data, b.len);
    rask_free(b.data);
}

void rask_json_encode_i64(RaskStr *out, int64_t val) {
    char buf[32];
    int len = snprintf(buf, sizeof(buf), "%lld", (long long)val);
    rask_string_from_bytes(out, buf, (int64_t)len);
}

void rask_json_encode_u64(RaskStr *out, uint64_t val) {
    char buf[32];
    int len = snprintf(buf, sizeof(buf), "%llu", (unsigned long long)val);
    rask_string_from_bytes(out, buf, (int64_t)len);
}

void rask_json_encode_f64(RaskStr *out, double val) {
    char buf[RASK_F64_BUF_SIZE];
    json_fmt_double(buf, sizeof(buf), val);
    rask_string_from_bytes(out, buf, (int64_t)strlen(buf));
}

// ─── Error origin (ER15/ER16) ────────────────────────────────────

// Each source file's name at its file id, generated by codegen alongside
// `rask_main`. Null where the id names no file.
extern const char *const rask_origin_files[];
extern const uint64_t rask_origin_file_count;

// Read the origin out of a `T or E` and format it as `file:line`. The file is
// stored as its id plus one, so zero means the error was never raised in
// Rask source.
void rask_result_origin(RaskStr *out, const void *result_ptr) {
    uint32_t origin_line;
    uint64_t origin_file;
    memcpy(&origin_line, (const char *)result_ptr + RASK_RESULT_ORIGIN_LINE_OFFSET,
           sizeof(origin_line));
    memcpy(&origin_file, (const char *)result_ptr + RASK_RESULT_ORIGIN_FILE_OFFSET,
           sizeof(origin_file));
    if (origin_line > 0) {
        const char *file = NULL;
        if (origin_file > 0 && origin_file <= rask_origin_file_count) {
            file = rask_origin_files[origin_file - 1];
        }
        char buf[256];
        snprintf(buf, sizeof(buf), "%s:%u", file ? file : "<unknown>", (unsigned)origin_line);
        rask_string_from(out, buf);
    } else {
        rask_string_from(out, "<no origin>");
    }
}

// ─── Resource tracking ──────────────────────────────────────────
// Whether an `ensure`'s value was consumed, so its cleanup stands down (C1/C2).
// The token is the address of a flag in the owning frame — codegen allocates
// the slot and writes it; this reads it for the cleanup path and the unwind
// thunk alike.

int64_t rask_resource_is_consumed(int64_t token) {
    return *(const int64_t *)(intptr_t)token;
}

// ─── Runtime checks ──────────────────────────────────────────────

// When RASK_RUNTIME_CHECKS=1 is set, null-pointer and validity checks
// are active in the C runtime. Debug builds (RASK_DEBUG) always check.
int rask_runtime_checks_enabled = 0;

// ─── Entry point ──────────────────────────────────────────────────

// Flush stdout, then let the signal kill us as it would have. stdout is fully
// buffered when it's a pipe, so everything printed before a crash used to be
// lost — which puts the crash earlier than it really was, every time (#605).
// Reset to the default handler and re-raise rather than exiting, so the parent
// still sees "died on signal N".
//
// A bad memory access also says where it landed, and whether that address was
// unmapped or mapped without the access it needed (a guard page, read-only
// data). Under valgrind the second kind is silent: memcheck reports only on
// memory it considers unaddressable, and the re-raised signal ends the run
// without its usual "Process terminating" note, so this line is the only
// record of where such a crash happened (#2339).
static void fatal_fault_note(int sig, const siginfo_t *info) {
    // Only these codes carry the faulting address. A wild pointer on x86-64
    // (high bits not canonical, as in a 0xAA-poisoned slot) is a general
    // protection fault: SI_KERNEL with si_addr 0, which would read as a null
    // dereference. A signal some process sent carries none either.
    const char *why;
    if (sig == SIGSEGV && info->si_code == SEGV_MAPERR) why = " (unmapped)\n";
    else if (sig == SIGSEGV && info->si_code == SEGV_ACCERR) why = " (mapped, access not permitted)\n";
    else if (sig == SIGBUS && (info->si_code == BUS_ADRALN || info->si_code == BUS_ADRERR
                               || info->si_code == BUS_OBJERR)) why = "\n";
#ifdef SI_KERNEL
    else if (sig == SIGSEGV && info->si_code == SI_KERNEL) why = NULL;
#endif
    else return;
    char buf[128];
    size_t n = 0;
    const char *head = sig == SIGSEGV ? "fatal: SIGSEGV" : "fatal: SIGBUS";
    while (*head) buf[n++] = *head++;
    if (!why) {
        const char *rest = " (address not reported: a pointer outside any possible mapping)\n";
        while (*rest) buf[n++] = *rest++;
    } else {
        const char *at = " at 0x";
        while (*at) buf[n++] = *at++;
        uintptr_t addr = (uintptr_t)info->si_addr;
        char hex[2 * sizeof addr];
        size_t h = 0;
        do {
            hex[h++] = "0123456789abcdef"[addr & 0xf];
            addr >>= 4;
        } while (addr);
        while (h) buf[n++] = hex[--h];
        while (*why) buf[n++] = *why++;
    }
    ssize_t ignored = write(2, buf, n);
    (void)ignored;
}

static void rask_fatal_signal(int sig, siginfo_t *info, void *uctx) {
    (void)uctx;
    fflush(stdout);
    fflush(stderr);
    if (info) fatal_fault_note(sig, info);
    signal(sig, SIG_DFL);
    raise(sig);
}

int main(int argc, char **argv) {
    rask_fp_reset();
    signal(SIGPIPE, SIG_IGN);
    struct sigaction fatal;
    memset(&fatal, 0, sizeof fatal);
    fatal.sa_sigaction = rask_fatal_signal;
    fatal.sa_flags = SA_SIGINFO;
    sigemptyset(&fatal.sa_mask);
    sigaction(SIGSEGV, &fatal, NULL);
    sigaction(SIGILL, &fatal, NULL);
    sigaction(SIGBUS, &fatal, NULL);
    sigaction(SIGFPE, &fatal, NULL);
    sigaction(SIGABRT, &fatal, NULL);
    const char *checks_env = getenv("RASK_RUNTIME_CHECKS");
    if (checks_env && checks_env[0] == '1') {
        rask_runtime_checks_enabled = 1;
    }
    const char *strdbg_env = getenv("RASK_STRING_DEBUG");
    if (strdbg_env && strdbg_env[0] == '1') {
        rask_string_debug_enabled = 1;
    }
    const char *leak_env = getenv("RASK_LEAK_CHECK");
    if (leak_env && leak_env[0] == '1') {
        rask_leak_check_enabled = 1;
    }
    // Before the first allocation, or the table starts with holes in it.
    rask_leak_trace_init();
    rask_args_init(argc, argv);
    rask_stack_guard_thread_init();
    rask_poison_stack();
    rask_main();
    // O4: a detached task's panic report can't be lost to process exit.
    rask_await_detached_tasks();
    // After the tasks, not before: a detached task can still be reading a
    // module-level const while main is returning.
    rask_const_free();
    rask_signals_release();
    rask_leak_check();
    return 0;
}
