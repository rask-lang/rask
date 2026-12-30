// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Rask test harness — run test functions, catch panics, report results as JSON.
// Called from generated test runner entry points.

#include "rask_runtime.h"
#include "sim.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <setjmp.h>
#include <time.h>
#include <unistd.h>
#include <pthread.h>

typedef void (*test_fn)(void);

// Panic recovery declarations from panic.c
extern RaskPanicCtx *rask_panic_install(void);
extern void          rask_panic_remove(void);
extern jmp_buf      *rask_panic_jmpbuf(void);
extern void          rask_panic_activate(void);
extern char         *rask_panic_take_message(void);

static int64_t clock_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

// Thread-local test state for skip/expect_fail
static __thread int rask_test_skipped = 0;
static __thread const char *rask_test_skip_reason = NULL;
static __thread int rask_test_expects_fail = 0;

void rask_test_skip(const char *reason) {
    // Kept past the unwind, which may free a reason the test built.
    static __thread char *reason_copy;
    free(reason_copy);
    reason_copy = rask_msg_format("%s", reason ? reason : "skipped");
    rask_test_skipped = 1;
    rask_test_skip_reason = reason_copy;
    // The reason is the program's own text. A location left by an earlier
    // call in this frame would otherwise prefix it with `file:line:` (#1519).
    rask_set_panic_location(NULL, 0, 0);
    rask_panic(reason_copy);
}

// Just set the skip flag — caller handles unwinding via panic
void rask_test_skip_flag(void) {
    rask_test_skipped = 1;
}

void rask_test_expect_fail(void) {
    rask_test_expects_fail = 1;
}

// Check failure tracking.
//
// `check` exists to collect several failures in one run (std.testing/A2), so
// reporting only the last one throws away the reason anyone reached for it —
// a test with three failing checks read the same as a test with one. The
// interpreter has always joined them with "; "; this matches it.
//
// One record per process, not per thread: tests run one at a time, and a
// `check` that fails on a thread or task the test started is the test's
// failure. Per thread, it was counted on the worker and never seen (#2898).
// Each test is a numbered run and a task remembers the run it was spawned in,
// so a detached thread failing after its test ended doesn't fail whichever
// test is running then.
static pthread_mutex_t check_lock = PTHREAD_MUTEX_INITIALIZER;
static int64_t current_run = 0;
static int rask_check_failures = 0;
static char *rask_check_last_msg;
static size_t rask_check_last_len;
static size_t rask_check_last_cap;
// Inside a test the runner reports the failed checks with the result, so the
// message isn't printed as well. Outside one there is no runner to report it.
static int rask_in_test = 0;

// check_fail — record failure without unwinding (test continues)
//
// The comparison reporters build their own "check failed: a == b (…)" and pass
// it whole, so nothing is prefixed here. A hand-written `check(cond, "msg")`
// passes only the message, and `rask_check_fail_msg_at` below is what gives it
// the same `file:line:` an `assert` with a message gets — without it a failing
// check read like an ordinary `print`.
static void check_msg_append(const char *text, size_t n, int separate) {
    size_t sep = separate ? 2 : 0;
    size_t need = rask_check_last_len + sep + n + 1;
    if (need > rask_check_last_cap) {
        size_t cap = rask_check_last_cap ? rask_check_last_cap : 256;
        while (cap < need) cap *= 2;
        char *grown = (char *)realloc(rask_check_last_msg, cap);
        if (!grown) {
            fputs("panic: out of memory recording a failed check\n", stderr);
            abort();
        }
        rask_check_last_msg = grown;
        rask_check_last_cap = cap;
    }
    if (separate) {
        memcpy(rask_check_last_msg + rask_check_last_len, "; ", 2);
    }
    memcpy(rask_check_last_msg + rask_check_last_len + sep, text, n);
    rask_check_last_len += sep + n;
    rask_check_last_msg[rask_check_last_len] = '\0';
}

int64_t rask_test_run_here(void) {
    int64_t spawned_in = rask_task_test_run();
    if (spawned_in >= 0) return spawned_in;
    pthread_mutex_lock(&check_lock);
    int64_t run = rask_in_test ? current_run : 0;
    pthread_mutex_unlock(&check_lock);
    return run;
}

void rask_check_fail(const char *msg) {
    const char *text = msg ? msg : "check failed";
    int64_t spawned_in = rask_task_test_run();

    // Every failed check is kept whole and joined, however many and however
    // long: the reader reached for `check` to see them all.
    pthread_mutex_lock(&check_lock);
    int counted = rask_in_test && (spawned_in < 0 || spawned_in == current_run);
    if (counted) {
        rask_check_failures++;
        check_msg_append(text, strlen(text), rask_check_last_len > 0);
    }
    pthread_mutex_unlock(&check_lock);
    if (!counted) {
        fprintf(stderr, "%s\n", text);
    }
}

void rask_check_fail_msg_at(const char *msg, const char *file,
                            int32_t line, int32_t col) {
    char *buf;
    if (file) {
        (void)col;
        buf = rask_msg_format("%s:%d: %s", file, (int)line,
                              msg ? msg : "check failed");
    } else {
        buf = rask_msg_format("%s", msg ? msg : "check failed");
    }
    rask_check_fail(buf);
    free(buf);
}

// ─── expect_text (std.testing/T21–T23) ─────────────────────
//
// A call that doesn't match its literal fails like a `check` and keeps the
// actual text, which goes out after the test's result record so the runner
// can show the difference and, under `--update`, write it into the source.
// `site` names the call: the runner knows which source text it is. Under
// `--update` (RASK_TEST_UPDATE, read with the record mark) a difference is
// kept without failing the test: the runner writes it in (T23).
typedef struct {
    int64_t site;
    char *text;
    size_t len;
} TextSeen;

static __thread TextSeen *texts_seen;
static __thread size_t texts_len;
static __thread size_t texts_cap;
static int texts_updating;

static void texts_clear(void) {
    for (size_t i = 0; i < texts_len; i++) free(texts_seen[i].text);
    texts_len = 0;
}

void rask_test_expect_text(const RaskStr *actual, const RaskStr *expected,
                           int64_t written, int64_t site) {
    int64_t len = actual ? rask_string_len(actual) : 0;
    const char *bytes = actual ? rask_string_ptr(actual) : "";
    if (written && expected && rask_string_eq(actual, expected)) return;
    if (!rask_in_test) {
        fputs(written ? "expected text differs\n" : "expected text not written\n", stderr);
        return;
    }
    if (texts_len == texts_cap) {
        size_t cap = texts_cap ? texts_cap * 2 : 4;
        TextSeen *grown = (TextSeen *)realloc(texts_seen, cap * sizeof *grown);
        if (!grown) {
            fputs("panic: out of memory recording expected text\n", stderr);
            abort();
        }
        texts_seen = grown;
        texts_cap = cap;
    }
    char *copy = (char *)malloc((size_t)len + 1);
    if (!copy) {
        fputs("panic: out of memory recording expected text\n", stderr);
        abort();
    }
    memcpy(copy, bytes, (size_t)len);
    copy[len] = '\0';
    texts_seen[texts_len++] = (TextSeen){ site, copy, (size_t)len };
    // Fails under --update too: whether the failure stands is known only once
    // the test is over, since `expect_fail()` may come after this call.
    rask_check_fail(written
        ? "expected text differs (`rask test --update` accepts the new text)"
        : "expected text not written (`rask test --update` writes it)");
}

// A string literal holds UTF-8 only, so text that isn't can't be written
// back; the runner says so instead of writing replacement characters.
static int utf8_valid(const unsigned char *s, size_t n) {
    size_t i = 0;
    while (i < n) {
        uint32_t c = s[i];
        size_t more;
        uint32_t min;
        if (c < 0x80) { i++; continue; }
        if ((c & 0xE0) == 0xC0) { more = 1; min = 0x80; c &= 0x1F; }
        else if ((c & 0xF0) == 0xE0) { more = 2; min = 0x800; c &= 0x0F; }
        else if ((c & 0xF8) == 0xF0) { more = 3; min = 0x10000; c &= 0x07; }
        else return 0;
        if (n - i <= more) return 0;
        for (size_t j = 1; j <= more; j++) {
            if ((s[i + j] & 0xC0) != 0x80) return 0;
            c = (c << 6) | (s[i + j] & 0x3F);
        }
        if (c < min || c > 0x10FFFF || (c >= 0xD800 && c <= 0xDFFF)) return 0;
        i += more + 1;
    }
    return 1;
}

// Every byte of the text survives: control characters, NUL included, go out
// as \u escapes.
static void json_print_bytes(const char *s, size_t n) {
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        if (c == '"') printf("\\\"");
        else if (c == '\\') printf("\\\\");
        else if (c == '\n') printf("\\n");
        else if (c == '\r') printf("\\r");
        else if (c == '\t') printf("\\t");
        else if (c < 0x20 || c == 0x7f) printf("\\u%04x", c);
        else putchar(c);
    }
}

// A test name is a string literal, so it can hold a quote, a backslash or a
// newline. The error message was escaped for the JSON line and the name wasn't,
// so a name containing `"` ended the JSON string early and the CLI's reader
// stopped there — the rest of the name simply vanished (#849).
static void json_print_escaped(const char *s) {
    for (const char *p = s; *p; p++) {
        if (*p == '"') printf("\\\"");
        else if (*p == '\\') printf("\\\\");
        else if (*p == '\n') printf("\\n");
        else if (*p == '\r') printf("\\r");
        else if (*p == '\t') printf("\\t");
        else putchar(*p);
    }
}

// Every result record starts with the mark the runner passed in
// RASK_TEST_RECORD_MARK, so the runner can tell records from what the tests
// print. The runner's entry point takes it out of the environment before any
// Rask code runs, so a test can't read it, and a program the test starts
// doesn't inherit it. Run by hand, with no mark, the records are bare JSON
// lines. Not a load-time constructor: with the runtime compiled into `rask`
// for the interpreter, that ran once in the compiler, before the runner had
// set the variable.
static char *record_mark_value;

void rask_test_take_record_mark(void) {
    const char *mark = getenv("RASK_TEST_RECORD_MARK");
    record_mark_value = strdup(mark ? mark : "");
    unsetenv("RASK_TEST_RECORD_MARK");
    const char *update = getenv("RASK_TEST_UPDATE");
    texts_updating = update && *update;
    unsetenv("RASK_TEST_UPDATE");
}

static const char *record_mark(void) {
    return record_mark_value ? record_mark_value : "";
}

// One record per text a failed expect_text kept, after the test's own.
static void texts_report(int expects_fail) {
    for (size_t i = 0; i < texts_len; i++) {
        printf("%s{\"expect_text\":%lld,\"expects_fail\":%s,\"text\":\"", record_mark(),
               (long long)texts_seen[i].site, expects_fail ? "true" : "false");
        json_print_bytes(texts_seen[i].text, texts_seen[i].len);
        printf("\"%s}\n",
               utf8_valid((const unsigned char *)texts_seen[i].text, texts_seen[i].len)
                   ? "" : ",\"utf8\":false");
    }
    texts_clear();
    fflush(stdout);
}

// For the claim runner (claims.c), whose records go to the same reader.
const char *rask_test_record_mark(void) {
    return record_mark();
}

void rask_test_json_escaped(const char *s) {
    json_print_escaped(s);
}

// ─── Sim mode ──────────────────────────────────────────────
//
// A sim test runs alone in its process (sim/I6): the runner starts the binary
// once per test, picking it in RASK_SIM_TEST and handing over its seed in
// RASK_SIM_SEED. Every other test is skipped without a word, and the process
// exits as soon as the chosen one is reported, so no task, environment
// variable or allocation outlives the test that made it.

#ifdef RASK_SIM
extern void rask_const_free(void);   // generated with the module constants

static const char *sim_current_name;

static void sim_print_position(void) {
    printf(",\"sim_step\":%lld,\"sim_time_ns\":%lld",
           (long long)rask_sim_step(), (long long)rask_sim_time_ns());
    if (rask_sim_sick_log()[0]) {
        printf(",\"sim_sick\":\"");
        json_print_escaped(rask_sim_sick_log());
        printf("\"");
    }
    if (rask_sim_fault_log()[0]) {
        printf(",\"sim_faults\":\"");
        json_print_escaped(rask_sim_fault_log());
        printf("\"");
    }
}

// A failure that can't unwind to the test's setjmp — a deadlock is noticed on
// whichever thread tried to schedule, not on the test's own.
_Noreturn void rask_test_sim_fail(const char *msg) {
    rask_sim_trace_write(sim_current_name, 0, msg);
    printf("%s{\"name\":\"", record_mark());
    json_print_escaped(sim_current_name ? sim_current_name : "");
    printf("\",\"passed\":false,\"duration_ns\":0,\"error\":\"");
    json_print_escaped(msg);
    printf("\"");
    sim_print_position();
    printf("}\n");
    fflush(NULL);
    _exit(1);
}

// Sim starts before module constants initialise, so a constant sees the
// same world the tests do: a Map built there uses the run's hash seed, and a
// constant that reads the clock or `random` reads the simulated ones.
static long sim_want;

static void sim_start(void) {
    const char *want = getenv("RASK_SIM_TEST");
    const char *seed = getenv("RASK_SIM_SEED");
    if (!want || !seed) {
        fprintf(stderr, "sim: RASK_SIM_TEST and RASK_SIM_SEED must both be set — "
                        "run sim binaries through `rask test --sim`\n");
        _exit(2);
    }
    // Set only by `--max-steps`; the default budget lives here.
    const char *steps = getenv("RASK_SIM_MAX_STEPS");
    long long max_steps = steps ? strtoll(steps, NULL, 10) : 0;
    if (max_steps <= 0) max_steps = 10000000;
    sim_want = strtol(want, NULL, 10);
    rask_sim_begin(strtoull(seed, NULL, 10), (int64_t)max_steps);
}

// Returns 1 when `name` is the test this process was started for.
// RASK_SIM_TEST is the test's position in the binary, counting from 0, so two
// tests can never answer to one request.
static int sim_select(const char *name) {
    static long next_index;
    if (next_index++ != sim_want) return 0;
    sim_current_name = name;
    return 1;
}
#endif

// Call `fn` once with panic recovery. Returns RASK_TEST_PASSED, _FAILED or
// _SKIPPED. `*error_msg` (malloc'd, may be NULL) is the failure or the skip
// reason, and `*expects_fail` whether the test called `expect_fail()`. Shared
// by the test runner below and the claim runner (claims.c), which calls one
// claim body per generated input.
int rask_test_call(test_fn fn, char **error_msg, int *expects_fail) {
    rask_test_skipped = 0;
    rask_test_skip_reason = NULL;
    rask_test_expects_fail = 0;
    pthread_mutex_lock(&check_lock);
    rask_check_failures = 0;
    rask_check_last_len = 0;
    texts_clear();
    if (rask_check_last_msg) rask_check_last_msg[0] = '\0';
    current_run++;
    rask_in_test = 1;
    pthread_mutex_unlock(&check_lock);

    rask_panic_install();
    jmp_buf *jb = rask_panic_jmpbuf();

    int failed = 0;
    char *msg = NULL;

    if (setjmp(*jb) == 0) {
        rask_panic_activate();
        fn();
    } else {
        // Returned via longjmp from rask_panic
        failed = 1;
        msg = rask_panic_take_message();
        rask_scope_close_if_open();
        rask_threadpool_close_if_open();
    }

    rask_panic_remove();

    // A failed check is a failure like a panic, and has to count before
    // expect_fail inverts the answer — it was folded in afterwards, so a test
    // whose expected failure was a `check` reported "expected failure but
    // test passed".
    //
    // Under --update a text the runner is about to write is accepted, so a
    // test whose only failed checks are its texts passes. Not one that called
    // expect_fail(): its texts are left alone, and their failure is the one
    // it expects.
    // Nor a text that isn't UTF-8, which no literal can hold.
    pthread_mutex_lock(&check_lock);
    rask_in_test = 0;
    int texts_accepted = texts_updating && !rask_test_expects_fail
        && (size_t)rask_check_failures == texts_len;
    for (size_t i = 0; texts_accepted && i < texts_len; i++) {
        texts_accepted = utf8_valid((const unsigned char *)texts_seen[i].text, texts_seen[i].len);
    }
    if (!failed && rask_check_failures > 0 && !texts_accepted) {
        failed = 1;
        msg = strdup(rask_check_last_msg ? rask_check_last_msg : "check failed");
    }
    pthread_mutex_unlock(&check_lock);

    *expects_fail = rask_test_expects_fail;
    if (rask_test_skipped) {
        if (!msg && rask_test_skip_reason) msg = strdup(rask_test_skip_reason);
        *error_msg = msg;
        return RASK_TEST_SKIPPED;
    }
    *error_msg = msg;
    return failed ? RASK_TEST_FAILED : RASK_TEST_PASSED;
}

// Catch panics, print the JSON result line. Returns 0 on pass, 1 on fail.
static int test_run_record(test_fn fn, const char *name, int *expects_fail_out) {
    int64_t start = clock_ns();
    char *error_msg = NULL;
    int expects_fail = 0;
    int outcome = rask_test_call(fn, &error_msg, &expects_fail);
    *expects_fail_out = expects_fail;
    int64_t elapsed_ns = clock_ns() - start;
    int failed = outcome == RASK_TEST_FAILED;
    int was_skipped = outcome == RASK_TEST_SKIPPED;

    // Handle skipped tests — use panic message as skip reason
    if (was_skipped) {
        printf("%s{\"name\":\"", record_mark());
           json_print_escaped(name);
           printf("\",\"passed\":true,\"duration_ns\":%lld,\"skipped\":\"",
               (long long)elapsed_ns);
        const char *reason = error_msg ? error_msg : "";
        for (const char *p = reason; *p; p++) {
            if (*p == '"') printf("\\\"");
            else if (*p == '\\') printf("\\\\");
            else if (*p == '\n') printf("\\n");
            else putchar(*p);
        }
        printf("\"}\n");
        if (error_msg) free(error_msg);
        fflush(stdout);
        return 0;
    }

    // Handle expect_fail: invert pass/fail
    if (expects_fail) {
        if (failed) {
            // Expected failure occurred — pass
            if (error_msg) free(error_msg);
            printf("%s{\"name\":\"", record_mark());
               json_print_escaped(name);
               printf("\",\"passed\":true,\"duration_ns\":%lld}\n",
                   (long long)elapsed_ns);
            fflush(stdout);
            return 0;
        } else {
            // Expected failure but test passed — fail
            printf("%s{\"name\":\"", record_mark());
               json_print_escaped(name);
               printf("\",\"passed\":false,\"duration_ns\":%lld,\"error\":\"expected failure but test passed\"}\n",
                   (long long)elapsed_ns);
            fflush(stdout);
            return 1;
        }
    }

#ifdef RASK_SIM
    rask_sim_trace_write(name, !failed, failed ? error_msg : NULL);
#endif

    // Normal case: escape quotes in error message for JSON
    if (failed) {
        printf("%s{\"name\":\"", record_mark());
           json_print_escaped(name);
           printf("\",\"passed\":false,\"duration_ns\":%lld,\"error\":\"",
               (long long)elapsed_ns);
        if (error_msg) {
            for (const char *p = error_msg; *p; p++) {
                if (*p == '"') printf("\\\"");
                else if (*p == '\\') printf("\\\\");
                else if (*p == '\n') printf("\\n");
                else putchar(*p);
            }
            free(error_msg);
        } else {
            printf("(unknown)");
        }
        printf("\"");
#ifdef RASK_SIM
        sim_print_position();
#endif
        printf("}\n");
    } else {
        printf("%s{\"name\":\"", record_mark());
           json_print_escaped(name);
           printf("\",\"passed\":true,\"duration_ns\":%lld}\n",
               (long long)elapsed_ns);
    }
    fflush(stdout);

    return failed;
}

static int test_run_one(test_fn fn, const char *name) {
    int expects_fail = 0;
    int failed = test_run_record(fn, name, &expects_fail);
    texts_report(expects_fail);
    return failed;
}

// First call of the test runner's entry point, ahead of the module constants.
void rask_test_start(void) {
    rask_test_take_record_mark();
#ifdef RASK_SIM
    sim_start();
#endif
}

// Run a single test. Returns 0 on pass, 1 on fail.
int rask_test_run(test_fn fn, const char *name) {
#ifdef RASK_SIM
    if (!sim_select(name)) return 0;
    int failed = test_run_one(fn, name);
    fflush(NULL);
    // What `main` does at exit, which this process never reaches: without it
    // RASK_LEAK_CHECK was silent under sim whatever the test leaked. Only on a
    // pass — a failed test's leak is the failure's, not a second finding.
    if (!failed) {
        rask_await_detached_tasks();
        rask_const_free();
        rask_signals_release();
        rask_leak_check();   // exits 97 when something is still held
    }
    _exit(failed);
#else
    return test_run_one(fn, name);
#endif
}
