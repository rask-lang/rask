/* SPDX-License-Identifier: (MIT OR Apache-2.0) */

// The part of a C library the runtime uses, for the browser build. See
// README.md for why the runtime brings its own.
//
// What the host has to give lives in Rust (rask-runtime-sys, src/wasm.rs):
// memory, output, and float text both ways, so the program's own allocator
// is the only one and float formatting rounds exactly. There is no
// filesystem, network, process or signal: those calls fail with errno set,
// the way they would on a machine that lacks them.

#include <ctype.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <execinfo.h>
#include <fcntl.h>
#include <netdb.h>
#include <arpa/inet.h>
#include <poll.h>
#include <signal.h>
#include <sys/wait.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

// ─── From the host (rask-runtime-sys) ──────────────────────

extern void rask_wasm_write(int fd, const char *p, size_t n);
extern size_t rask_wasm_fmt_float(char *out, size_t cap, double v, int conv, int prec, int alt);
// Decimal text, `inf`, `infinity` and `nan` only: no hex floats and no
// `nan(...)`. Every caller in the runtime checks the syntax first.
extern double rask_wasm_strtod(const char *s, char **end);
extern float rask_wasm_strtof(const char *s, char **end);
// fiber.c
extern _Noreturn void rask_wasm_exit(int code);

// ─── errno ─────────────────────────────────────────────────

static int errno_value;
int *__errno_location(void) { return &errno_value; }

char *strerror(int e) {
    switch (e) {
    case 0: return "Success";
    case EPERM: return "Operation not permitted";
    case ENOENT: return "No such file or directory";
    case EBADF: return "Bad file descriptor";
    case EAGAIN: return "Resource temporarily unavailable";
    case ENOMEM: return "Cannot allocate memory";
    case EACCES: return "Permission denied";
    case EEXIST: return "File exists";
    case ENOTDIR: return "Not a directory";
    case EISDIR: return "Is a directory";
    case EINVAL: return "Invalid argument";
    case ERANGE: return "Numerical result out of range";
    case EDEADLK: return "Resource deadlock avoided";
    case ENOSYS: return "Function not implemented";
    case ENOTSUP: return "Operation not supported";
    case ETIMEDOUT: return "Connection timed out";
    case EMSGSIZE: return "Message too long";
    default: return "Unknown error";
    }
}

void perror(const char *s) {
    if (s && *s) fprintf(stderr, "%s: %s\n", s, strerror(errno_value));
    else fprintf(stderr, "%s\n", strerror(errno_value));
}

// ─── Strings ───────────────────────────────────────────────
// memcpy, memmove, memset and memcmp come from Rust's compiler_builtins.

void *memchr(const void *s, int c, size_t n) {
    const unsigned char *p = s;
    for (size_t i = 0; i < n; i++) if (p[i] == (unsigned char)c) return (void *)(p + i);
    return NULL;
}

size_t strlen(const char *s) { const char *p = s; while (*p) p++; return (size_t)(p - s); }
size_t strnlen(const char *s, size_t n) { size_t i = 0; while (i < n && s[i]) i++; return i; }

int strcmp(const char *a, const char *b) {
    while (*a && *a == *b) { a++; b++; }
    return (unsigned char)*a - (unsigned char)*b;
}

int strncmp(const char *a, const char *b, size_t n) {
    for (; n; n--, a++, b++) {
        if (*a != *b || !*a) return (unsigned char)*a - (unsigned char)*b;
    }
    return 0;
}

int strcasecmp(const char *a, const char *b) {
    while (*a && tolower((unsigned char)*a) == tolower((unsigned char)*b)) { a++; b++; }
    return tolower((unsigned char)*a) - tolower((unsigned char)*b);
}

int strncasecmp(const char *a, const char *b, size_t n) {
    for (; n; n--, a++, b++) {
        int x = tolower((unsigned char)*a), y = tolower((unsigned char)*b);
        if (x != y || !x) return x - y;
    }
    return 0;
}

char *strcpy(char *restrict d, const char *restrict s) { char *r = d; while ((*d++ = *s++)) {} return r; }

char *strncpy(char *restrict d, const char *restrict s, size_t n) {
    size_t i = 0;
    for (; i < n && s[i]; i++) d[i] = s[i];
    for (; i < n; i++) d[i] = 0;
    return d;
}

char *strcat(char *restrict d, const char *restrict s) { strcpy(d + strlen(d), s); return d; }

char *strchr(const char *s, int c) {
    for (;; s++) {
        if (*s == (char)c) return (char *)s;
        if (!*s) return NULL;
    }
}

char *strrchr(const char *s, int c) {
    const char *last = NULL;
    for (;; s++) {
        if (*s == (char)c) last = s;
        if (!*s) return (char *)last;
    }
}

char *strstr(const char *h, const char *n) {
    size_t len = strlen(n);
    if (!len) return (char *)h;
    for (; *h; h++) if (*h == *n && strncmp(h, n, len) == 0) return (char *)h;
    return NULL;
}

char *strdup(const char *s) { return strndup(s, strlen(s)); }

char *strndup(const char *s, size_t n) {
    n = strnlen(s, n);
    char *d = malloc(n + 1);
    if (!d) return NULL;
    memcpy(d, s, n);
    d[n] = 0;
    return d;
}

size_t strspn(const char *s, const char *accept) {
    size_t i = 0;
    while (s[i] && strchr(accept, s[i])) i++;
    return i;
}

size_t strcspn(const char *s, const char *reject) {
    size_t i = 0;
    while (s[i] && !strchr(reject, s[i])) i++;
    return i;
}

// ─── ctype (the C locale) ──────────────────────────────────

int isdigit(int c) { return c >= '0' && c <= '9'; }
int isupper(int c) { return c >= 'A' && c <= 'Z'; }
int islower(int c) { return c >= 'a' && c <= 'z'; }
int isalpha(int c) { return isupper(c) || islower(c); }
int isalnum(int c) { return isalpha(c) || isdigit(c); }
int isspace(int c) { return c == ' ' || (c >= '\t' && c <= '\r'); }
int isxdigit(int c) { return isdigit(c) || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F'); }
int isprint(int c) { return c >= 0x20 && c < 0x7f; }
int isgraph(int c) { return c > 0x20 && c < 0x7f; }
int iscntrl(int c) { return (c >= 0 && c < 0x20) || c == 0x7f; }
int ispunct(int c) { return isgraph(c) && !isalnum(c); }
int toupper(int c) { return islower(c) ? c - 32 : c; }
int tolower(int c) { return isupper(c) ? c + 32 : c; }

// ─── Numbers from text ─────────────────────────────────────

// Magnitude in `*mag`, the sign in the return; `*any` says a digit was read.
static int scan_integer(const char *s, char **end, int base, unsigned long long *mag, int *overflow) {
    const char *p = s;
    while (isspace((unsigned char)*p)) p++;
    int neg = 0;
    if (*p == '+' || *p == '-') neg = *p++ == '-';
    if ((base == 0 || base == 16) && p[0] == '0' && (p[1] == 'x' || p[1] == 'X') && isxdigit((unsigned char)p[2])) {
        p += 2;
        base = 16;
    } else if (base == 0) {
        base = p[0] == '0' ? 8 : 10;
    }
    unsigned long long v = 0;
    const char *digits = p;
    *overflow = 0;
    for (;; p++) {
        int d;
        if (isdigit((unsigned char)*p)) d = *p - '0';
        else if (isalpha((unsigned char)*p)) d = tolower((unsigned char)*p) - 'a' + 10;
        else break;
        if (d >= base) break;
        if (v > (~0ULL - (unsigned)d) / (unsigned)base) *overflow = 1;
        v = v * (unsigned)base + (unsigned)d;
    }
    if (p == digits) {
        if (end) *end = (char *)s;
        *mag = 0;
        return 0;
    }
    if (end) *end = (char *)p;
    *mag = v;
    return neg;
}

long long strtoll(const char *restrict s, char **restrict end, int base) {
    unsigned long long m;
    int over;
    int neg = scan_integer(s, end, base, &m, &over);
    if (over || m > (neg ? (unsigned long long)INT64_MAX + 1 : (unsigned long long)INT64_MAX)) {
        errno_value = ERANGE;
        return neg ? INT64_MIN : INT64_MAX;
    }
    return neg ? (long long)(0 - m) : (long long)m;
}

unsigned long long strtoull(const char *restrict s, char **restrict end, int base) {
    unsigned long long m;
    int over;
    int neg = scan_integer(s, end, base, &m, &over);
    if (over) {
        errno_value = ERANGE;
        return ~0ULL;
    }
    return neg ? 0 - m : m;
}

long strtol(const char *restrict s, char **restrict end, int base) { return (long)strtoll(s, end, base); }
unsigned long strtoul(const char *restrict s, char **restrict end, int base) { return (unsigned long)strtoull(s, end, base); }
double strtod(const char *restrict s, char **restrict end) { return rask_wasm_strtod(s, end); }

float strtof(const char *restrict s, char **restrict end) { return rask_wasm_strtof(s, end); }

int atoi(const char *s) { return (int)strtol(s, NULL, 10); }
long atol(const char *s) { return strtol(s, NULL, 10); }
long long atoll(const char *s) { return strtoll(s, NULL, 10); }
double atof(const char *s) { return strtod(s, NULL); }

int abs(int x) { return x < 0 ? -x : x; }
long labs(long x) { return x < 0 ? -x : x; }
long long llabs(long long x) { return x < 0 ? -x : x; }

static unsigned long long rand_state = 1;
void srand(unsigned seed) { rand_state = seed; }
int rand(void) {
    rand_state = rand_state * 6364136223846793005ULL + 1;
    return (int)(rand_state >> 33);
}

// ─── Sorting ───────────────────────────────────────────────

static void swap_bytes(char *a, char *b, size_t n) {
    while (n--) { char t = *a; *a++ = *b; *b++ = t; }
}

// Heapsort: no recursion, no scratch memory, O(n log n) on any input.
static void sift_down(char *base, size_t root, size_t n, size_t size, int (*cmp)(const void *, const void *)) {
    for (;;) {
        size_t child = 2 * root + 1;
        if (child >= n) return;
        if (child + 1 < n && cmp(base + child * size, base + (child + 1) * size) < 0) child++;
        if (cmp(base + root * size, base + child * size) >= 0) return;
        swap_bytes(base + root * size, base + child * size, size);
        root = child;
    }
}

void qsort(void *base, size_t n, size_t size, int (*cmp)(const void *, const void *)) {
    char *b = base;
    if (n < 2) return;
    for (size_t i = n / 2; i-- > 0;) sift_down(b, i, n, size, cmp);
    for (size_t end = n - 1; end > 0; end--) {
        swap_bytes(b, b + end * size, size);
        sift_down(b, 0, end, size, cmp);
    }
}

void *bsearch(const void *key, const void *base, size_t n, size_t size, int (*cmp)(const void *, const void *)) {
    const char *b = base;
    while (n) {
        size_t mid = n / 2;
        int c = cmp(key, b + mid * size);
        if (c == 0) return (void *)(b + mid * size);
        if (c > 0) { b += (mid + 1) * size; n -= mid + 1; }
        else n = mid;
    }
    return NULL;
}

// ─── Environment and exit ──────────────────────────────────

static char *no_env[1];
char **environ = no_env;
static int env_owned;

char *getenv(const char *name) {
    size_t len = strlen(name);
    for (char **e = environ; *e; e++) {
        if (strncmp(*e, name, len) == 0 && (*e)[len] == '=') return *e + len + 1;
    }
    return NULL;
}

int unsetenv(const char *name) {
    size_t len = strlen(name);
    char **w = environ;
    for (char **e = environ; *e; e++) {
        if (strncmp(*e, name, len) == 0 && (*e)[len] == '=') {
            if (env_owned) free(*e);
        } else {
            *w++ = *e;
        }
    }
    *w = NULL;
    return 0;
}

int setenv(const char *name, const char *value, int overwrite) {
    if (!name || !*name || strchr(name, '=')) {
        errno_value = EINVAL;
        return -1;
    }
    if (getenv(name) && !overwrite) return 0;
    unsetenv(name);
    size_t n = 0;
    while (environ[n]) n++;
    char **next = malloc((n + 2) * sizeof *next);
    size_t nl = strlen(name), vl = strlen(value);
    char *entry = malloc(nl + vl + 2);
    if (!next || !entry) {
        free(next);
        free(entry);
        errno_value = ENOMEM;
        return -1;
    }
    memcpy(entry, name, nl);
    entry[nl] = '=';
    memcpy(entry + nl + 1, value, vl + 1);
    memcpy(next, environ, n * sizeof *next);
    next[n] = entry;
    next[n + 1] = NULL;
    if (env_owned) free(environ);
    environ = next;
    env_owned = 1;
    return 0;
}

#define MAX_ATEXIT 32
static void (*atexit_fns[MAX_ATEXIT])(void);
static int atexit_count;

int atexit(void (*fn)(void)) {
    if (atexit_count == MAX_ATEXIT) return -1;
    atexit_fns[atexit_count++] = fn;
    return 0;
}

_Noreturn void exit(int code) {
    while (atexit_count > 0) atexit_fns[--atexit_count]();
    rask_wasm_exit(code);
}

_Noreturn void _Exit(int code) { rask_wasm_exit(code); }
_Noreturn void _exit(int code) { rask_wasm_exit(code); }

// The same status a shell reports for a process killed by SIGABRT.
_Noreturn void abort(void) { rask_wasm_exit(128 + SIGABRT); }

// ─── Signals ───────────────────────────────────────────────
// Nothing on wasm raises one: a trap ends the run in the host.

sighandler_t signal(int sig, sighandler_t h) {
    (void)sig;
    (void)h;
    return SIG_DFL;
}

int raise(int sig) { rask_wasm_exit(128 + sig); }

// ─── Formatted output ──────────────────────────────────────

typedef struct {
    char *buf;    // NULL: count only
    size_t cap;
    size_t len;
    FILE *file;   // non-NULL: flush to it
} Sink;

struct RaskWasmFile {
    int fd;
    int eof;
    int err;
};

static FILE files[3] = {{0, 1, 0}, {1, 0, 0}, {2, 0, 0}};
FILE *const stdin = &files[0];
FILE *const stdout = &files[1];
FILE *const stderr = &files[2];

static void sink_flush(Sink *s) {
    if (s->file && s->len) {
        rask_wasm_write(s->file->fd, s->buf, s->len);
        s->len = 0;
    }
}

static size_t sink_total;

static void put(Sink *s, const char *p, size_t n) {
    sink_total += n;
    if (s->file) {
        while (n) {
            size_t room = s->cap - s->len;
            if (!room) { sink_flush(s); room = s->cap; }
            size_t k = n < room ? n : room;
            memcpy(s->buf + s->len, p, k);
            s->len += k;
            p += k;
            n -= k;
        }
        return;
    }
    if (s->len < s->cap) {
        size_t room = s->cap - s->len;
        memcpy(s->buf + s->len, p, n < room ? n : room);
    }
    s->len += n;
}

static void pad(Sink *s, char c, int n) {
    char block[32];
    memset(block, c, sizeof block);
    while (n > 0) {
        int k = n < (int)sizeof block ? n : (int)sizeof block;
        put(s, block, (size_t)k);
        n -= k;
    }
}

enum { F_MINUS = 1, F_PLUS = 2, F_SPACE = 4, F_ALT = 8, F_ZERO = 16 };

// One field: sign/prefix, then `body`, padded to `width` per the flags.
// `zeros` is extra leading zeros from an integer precision.
static void emit(Sink *s, int flags, int width, const char *prefix, int zeros, const char *body, size_t n) {
    int plen = (int)strlen(prefix);
    int total = plen + zeros + (int)n;
    if (!(flags & F_MINUS) && !(flags & F_ZERO)) pad(s, ' ', width - total);
    put(s, prefix, (size_t)plen);
    if (!(flags & F_MINUS) && (flags & F_ZERO)) pad(s, '0', width - total);
    pad(s, '0', zeros);
    put(s, body, n);
    if (flags & F_MINUS) pad(s, ' ', width - total);
}

static int format(Sink *s, const char *fmt, va_list ap) {
    sink_total = 0;
    for (const char *p = fmt; *p; p++) {
        if (*p != '%') {
            const char *q = p;
            while (q[1] && q[1] != '%') q++;
            put(s, p, (size_t)(q - p + 1));
            p = q;
            continue;
        }
        p++;
        int flags = 0;
        for (;; p++) {
            if (*p == '-') flags |= F_MINUS;
            else if (*p == '+') flags |= F_PLUS;
            else if (*p == ' ') flags |= F_SPACE;
            else if (*p == '#') flags |= F_ALT;
            else if (*p == '0') flags |= F_ZERO;
            else break;
        }
        int width = 0;
        if (*p == '*') {
            width = va_arg(ap, int);
            if (width < 0) { flags |= F_MINUS; width = -width; }
            p++;
        } else {
            while (isdigit((unsigned char)*p)) width = width * 10 + (*p++ - '0');
        }
        int prec = -1;
        if (*p == '.') {
            p++;
            prec = 0;
            if (*p == '*') {
                prec = va_arg(ap, int);
                p++;
            } else {
                while (isdigit((unsigned char)*p)) prec = prec * 10 + (*p++ - '0');
            }
        }
        // Length: 0 int, 1 char, 2 short, 3 long, 4 long long, 5 size_t / ptrdiff_t / intmax_t.
        int length = 0;
        if (*p == 'h') { length = p[1] == 'h' ? 1 : 2; p += p[1] == 'h' ? 2 : 1; }
        else if (*p == 'l') { length = p[1] == 'l' ? 4 : 3; p += p[1] == 'l' ? 2 : 1; }
        else if (*p == 'z' || *p == 'j' || *p == 't') { length = 5; p++; }
        else if (*p == 'L') { p++; }

        char conv = *p;
        char tmp[80];
        switch (conv) {
        case '%':
            put(s, "%", 1);
            break;
        case 'c': {
            char c = (char)va_arg(ap, int);
            emit(s, flags & F_MINUS, width, "", 0, &c, 1);
            break;
        }
        case 's': {
            const char *str = va_arg(ap, const char *);
            if (!str) str = "(null)";
            size_t n = prec >= 0 ? strnlen(str, (size_t)prec) : strlen(str);
            emit(s, flags & F_MINUS, width, "", 0, str, n);
            break;
        }
        case 'd': case 'i': case 'u': case 'x': case 'X': case 'o': case 'p': {
            unsigned long long v;
            int neg = 0;
            if (conv == 'p') {
                v = (uintptr_t)va_arg(ap, void *);
                flags |= F_ALT;
            } else if (conv == 'd' || conv == 'i') {
                long long sv;
                switch (length) {
                case 3: sv = va_arg(ap, long); break;
                case 4: sv = va_arg(ap, long long); break;
                case 5: sv = (long long)va_arg(ap, ptrdiff_t); break;
                default: sv = va_arg(ap, int); break;
                }
                if (length == 1) sv = (signed char)sv;
                if (length == 2) sv = (short)sv;
                neg = sv < 0;
                v = neg ? 0 - (unsigned long long)sv : (unsigned long long)sv;
            } else {
                switch (length) {
                case 3: v = va_arg(ap, unsigned long); break;
                case 4: v = va_arg(ap, unsigned long long); break;
                case 5: v = va_arg(ap, size_t); break;
                default: v = va_arg(ap, unsigned int); break;
                }
                if (length == 1) v = (unsigned char)v;
                if (length == 2) v = (unsigned short)v;
            }
            unsigned base = conv == 'o' ? 8 : (conv == 'd' || conv == 'i' || conv == 'u') ? 10 : 16;
            const char *digits = conv == 'X' ? "0123456789ABCDEF" : "0123456789abcdef";
            char *end = tmp + sizeof tmp, *q = end;
            while (v) { *--q = digits[v % base]; v /= base; }
            if (q == end && prec != 0) *--q = '0';
            int n = (int)(end - q);
            const char *prefix = "";
            if (neg) prefix = "-";
            else if ((conv == 'd' || conv == 'i') && (flags & F_PLUS)) prefix = "+";
            else if ((conv == 'd' || conv == 'i') && (flags & F_SPACE)) prefix = " ";
            else if ((flags & F_ALT) && base == 16 && !(n == 1 && *q == '0' && conv != 'p')) prefix = conv == 'X' ? "0X" : "0x";
            int zeros = prec > n ? prec - n : 0;
            if ((flags & F_ALT) && base == 8 && *q != '0' && !zeros) zeros = 1;
            if (prec >= 0) flags &= ~F_ZERO;
            emit(s, flags, width, prefix, zeros, q, (size_t)n);
            break;
        }
        case 'e': case 'E': case 'f': case 'F': case 'g': case 'G': case 'a': case 'A': {
            double v = va_arg(ap, double);
            const char *prefix = "";
            if (__builtin_signbit(v)) { prefix = "-"; v = -v; }
            else if (flags & F_PLUS) prefix = "+";
            else if (flags & F_SPACE) prefix = " ";
            if (__builtin_isinf(v) || __builtin_isnan(v)) {
                int upper = conv >= 'A' && conv <= 'Z';
                const char *t = __builtin_isnan(v) ? (upper ? "NAN" : "nan") : (upper ? "INF" : "inf");
                emit(s, flags & ~F_ZERO, width, prefix, 0, t, 3);
                break;
            }
            // %f of a huge value is ~310 digits plus the precision.
            size_t cap = 330 + (size_t)(prec > 0 ? prec : 0);
            char small[400];
            char *body = cap <= sizeof small ? small : malloc(cap);
            if (!body) break;
            size_t n = rask_wasm_fmt_float(body, cap, v, conv, prec, (flags & F_ALT) != 0);
            emit(s, flags, width, prefix, 0, body, n);
            if (body != small) free(body);
            break;
        }
        case 'n':
            *va_arg(ap, int *) = (int)sink_total;
            break;
        default:
            // An unknown conversion prints as written.
            put(s, p - 1, 2);
            break;
        }
        if (!*p) break;
    }
    return (int)sink_total;
}

int vsnprintf(char *restrict buf, size_t n, const char *restrict fmt, va_list ap) {
    Sink s = {buf, n ? n - 1 : 0, 0, NULL};
    int r = format(&s, fmt, ap);
    if (n) buf[s.len < n - 1 ? s.len : n - 1] = 0;
    return r;
}

int snprintf(char *restrict buf, size_t n, const char *restrict fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsnprintf(buf, n, fmt, ap);
    va_end(ap);
    return r;
}

int vsprintf(char *restrict buf, const char *restrict fmt, va_list ap) { return vsnprintf(buf, (size_t)-1 / 2, fmt, ap); }

int sprintf(char *restrict buf, const char *restrict fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsprintf(buf, fmt, ap);
    va_end(ap);
    return r;
}

int vfprintf(FILE *restrict f, const char *restrict fmt, va_list ap) {
    if (f == stdin) {
        errno_value = EBADF;
        return -1;
    }
    char buf[512];
    Sink s = {buf, sizeof buf, 0, f};
    int r = format(&s, fmt, ap);
    sink_flush(&s);
    return r;
}

int fprintf(FILE *restrict f, const char *restrict fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vfprintf(f, fmt, ap);
    va_end(ap);
    return r;
}

int vprintf(const char *restrict fmt, va_list ap) { return vfprintf(stdout, fmt, ap); }

int printf(const char *restrict fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vfprintf(stdout, fmt, ap);
    va_end(ap);
    return r;
}

// ─── Streams ───────────────────────────────────────────────
// stdout and stderr go straight to the host, which buffers; stdin is empty.

size_t fwrite(const void *restrict p, size_t size, size_t n, FILE *restrict f) {
    if (f == stdin) {
        f->err = 1;
        return 0;
    }
    rask_wasm_write(f->fd, p, size * n);
    return n;
}

int fputs(const char *restrict str, FILE *restrict f) { return fwrite(str, 1, strlen(str), f) == strlen(str) ? 0 : EOF; }
int puts(const char *str) { return fputs(str, stdout) == EOF ? EOF : fputc('\n', stdout); }

int fputc(int c, FILE *f) {
    char ch = (char)c;
    return fwrite(&ch, 1, 1, f) == 1 ? (unsigned char)c : EOF;
}

int putc(int c, FILE *f) { return fputc(c, f); }
int putchar(int c) { return fputc(c, stdout); }

size_t fread(void *restrict p, size_t size, size_t n, FILE *restrict f) {
    (void)p;
    (void)size;
    (void)n;
    f->eof = 1;
    return 0;
}

int fgetc(FILE *f) { f->eof = 1; return EOF; }
int getc(FILE *f) { return fgetc(f); }
int getchar(void) { return fgetc(stdin); }

char *fgets(char *restrict str, int n, FILE *restrict f) {
    (void)str;
    (void)n;
    f->eof = 1;
    return NULL;
}

int fflush(FILE *f) { (void)f; return 0; }
int ferror(FILE *f) { return f->err; }
int feof(FILE *f) { return f->eof; }
void clearerr(FILE *f) { f->eof = f->err = 0; }
int fileno(FILE *f) { return f->fd; }

// One thread runs at a time and nothing switches inside a write.
void flockfile(FILE *f) { (void)f; }
void funlockfile(FILE *f) { (void)f; }

int setvbuf(FILE *restrict f, char *restrict buf, int mode, size_t size) {
    (void)f; (void)buf; (void)mode; (void)size;
    return 0;
}

FILE *fopen(const char *restrict path, const char *restrict mode) {
    (void)path;
    (void)mode;
    errno_value = ENOENT;
    return NULL;
}

FILE *fdopen(int fd, const char *mode) {
    (void)mode;
    if (fd >= 0 && fd <= 2) return &files[fd];
    errno_value = EBADF;
    return NULL;
}

// The three standard streams are the only ones that exist, and they stay open.
int fclose(FILE *f) { (void)f; return 0; }

int fseek(FILE *f, long off, int whence) {
    (void)f; (void)off; (void)whence;
    errno_value = ESPIPE;
    return -1;
}

long ftell(FILE *f) {
    (void)f;
    errno_value = ESPIPE;
    return -1;
}

// ─── File descriptors ──────────────────────────────────────
// 0, 1 and 2 exist; there is no filesystem behind any other.

ssize_t write(int fd, const void *buf, size_t n) {
    if (fd != 1 && fd != 2) {
        errno_value = EBADF;
        return -1;
    }
    rask_wasm_write(fd, buf, n);
    return (ssize_t)n;
}

ssize_t read(int fd, void *buf, size_t n) {
    (void)buf;
    (void)n;
    if (fd == 0) return 0;
    errno_value = EBADF;
    return -1;
}

int close(int fd) { return fd >= 0 && fd <= 2 ? 0 : (errno_value = EBADF, -1); }

int dup(int fd) {
    (void)fd;
    errno_value = EMFILE;
    return -1;
}

int dup2(int fd, int to) {
    (void)fd;
    (void)to;
    errno_value = EMFILE;
    return -1;
}

int pipe(int fds[2]) {
    (void)fds;
    errno_value = ENOSYS;
    return -1;
}

int fcntl(int fd, int cmd, ...) {
    (void)cmd;
    if (fd >= 0 && fd <= 2) return 0;
    errno_value = EBADF;
    return -1;
}

int ioctl(int fd, unsigned long req, ...) {
    (void)fd;
    (void)req;
    errno_value = ENOTTY;
    return -1;
}

int isatty(int fd) {
    (void)fd;
    errno_value = ENOTTY;
    return 0;
}

off_t lseek(int fd, off_t off, int whence) {
    (void)fd; (void)off; (void)whence;
    errno_value = ESPIPE;
    return -1;
}

int poll(struct pollfd *fds, nfds_t n, int timeout_ms) {
    (void)fds; (void)n; (void)timeout_ms;
    errno_value = ENOSYS;
    return -1;
}

static int no_file(void) {
    errno_value = ENOENT;
    return -1;
}

int open(const char *path, int flags, ...) { (void)path; (void)flags; return no_file(); }
int stat(const char *restrict path, struct stat *restrict st) { (void)path; (void)st; return no_file(); }
int lstat(const char *restrict path, struct stat *restrict st) { (void)path; (void)st; return no_file(); }
int access(const char *path, int mode) { (void)path; (void)mode; return no_file(); }
int unlink(const char *path) { (void)path; return no_file(); }
int rmdir(const char *path) { (void)path; return no_file(); }
int remove(const char *path) { (void)path; return no_file(); }
int rename(const char *old, const char *new_) { (void)old; (void)new_; return no_file(); }
int chdir(const char *path) { (void)path; return no_file(); }

int mkdir(const char *path, mode_t mode) {
    (void)path;
    (void)mode;
    errno_value = EROFS;
    return -1;
}

int fstat(int fd, struct stat *st) {
    if (fd < 0 || fd > 2) {
        errno_value = EBADF;
        return -1;
    }
    memset(st, 0, sizeof *st);
    st->st_mode = 0020000; // character device
    return 0;
}

char *getcwd(char *buf, size_t n) {
    if (n < 2) {
        errno_value = ERANGE;
        return NULL;
    }
    buf[0] = '/';
    buf[1] = 0;
    return buf;
}

DIR *opendir(const char *path) {
    (void)path;
    errno_value = ENOENT;
    return NULL;
}

struct dirent *readdir(DIR *d) { (void)d; return NULL; }
int closedir(DIR *d) { (void)d; return 0; }

// ─── Sockets: no network ───────────────────────────────────

static int no_net(void) {
    errno_value = ENOSYS;
    return -1;
}

int socket(int domain, int type, int proto) { (void)domain; (void)type; (void)proto; return no_net(); }
int bind(int fd, const struct sockaddr *a, socklen_t n) { (void)fd; (void)a; (void)n; return no_net(); }
int listen(int fd, int backlog) { (void)fd; (void)backlog; return no_net(); }
int accept(int fd, struct sockaddr *restrict a, socklen_t *restrict n) { (void)fd; (void)a; (void)n; return no_net(); }
int connect(int fd, const struct sockaddr *a, socklen_t n) { (void)fd; (void)a; (void)n; return no_net(); }
int shutdown(int fd, int how) { (void)fd; (void)how; return no_net(); }
ssize_t send(int fd, const void *b, size_t n, int fl) { (void)fd; (void)b; (void)n; (void)fl; return no_net(); }
ssize_t recv(int fd, void *b, size_t n, int fl) { (void)fd; (void)b; (void)n; (void)fl; return no_net(); }

ssize_t sendto(int fd, const void *b, size_t n, int fl, const struct sockaddr *a, socklen_t an) {
    (void)fd; (void)b; (void)n; (void)fl; (void)a; (void)an;
    return no_net();
}

ssize_t recvfrom(int fd, void *restrict b, size_t n, int fl, struct sockaddr *restrict a, socklen_t *restrict an) {
    (void)fd; (void)b; (void)n; (void)fl; (void)a; (void)an;
    return no_net();
}

int getsockname(int fd, struct sockaddr *restrict a, socklen_t *restrict n) { (void)fd; (void)a; (void)n; return no_net(); }
int getpeername(int fd, struct sockaddr *restrict a, socklen_t *restrict n) { (void)fd; (void)a; (void)n; return no_net(); }

int setsockopt(int fd, int level, int name, const void *v, socklen_t n) {
    (void)fd; (void)level; (void)name; (void)v; (void)n;
    return no_net();
}

int getsockopt(int fd, int level, int name, void *restrict v, socklen_t *restrict n) {
    (void)fd; (void)level; (void)name; (void)v; (void)n;
    return no_net();
}

int getaddrinfo(const char *restrict host, const char *restrict serv, const struct addrinfo *restrict hints,
                struct addrinfo **restrict res) {
    (void)host; (void)serv; (void)hints;
    *res = NULL;
    return EAI_FAIL;
}

void freeaddrinfo(struct addrinfo *ai) { (void)ai; }
const char *gai_strerror(int e) { (void)e; return "no network in this build"; }

const char *inet_ntop(int af, const void *restrict src, char *restrict dst, socklen_t n) {
    const unsigned char *b = src;
    int w;
    if (af == AF_INET) {
        w = snprintf(dst, n, "%u.%u.%u.%u", b[0], b[1], b[2], b[3]);
    } else if (af == AF_INET6) {
        // Every group written out; no `::` compression.
        w = snprintf(dst, n, "%x:%x:%x:%x:%x:%x:%x:%x", b[0] << 8 | b[1], b[2] << 8 | b[3], b[4] << 8 | b[5],
                     b[6] << 8 | b[7], b[8] << 8 | b[9], b[10] << 8 | b[11], b[12] << 8 | b[13], b[14] << 8 | b[15]);
    } else {
        errno_value = EAFNOSUPPORT;
        return NULL;
    }
    if (w < 0 || (socklen_t)w >= n) {
        errno_value = ENOSPC;
        return NULL;
    }
    return dst;
}

// ─── Process ───────────────────────────────────────────────

pid_t getpid(void) { return 1; }

// No other processes: `process.c` reports these as a failed spawn.
pid_t fork(void) {
    errno_value = ENOSYS;
    return -1;
}

int execvp(const char *file, char *const argv[]) {
    (void)file;
    (void)argv;
    errno_value = ENOSYS;
    return -1;
}

pid_t waitpid(pid_t pid, int *status, int options) {
    (void)pid;
    (void)status;
    (void)options;
    errno_value = ECHILD;
    return -1;
}

int kill(pid_t pid, int sig) {
    (void)pid;
    (void)sig;
    errno_value = ESRCH;
    return -1;
}

long sysconf(int name) {
    switch (name) {
    case _SC_NPROCESSORS_ONLN: return 1;
    case _SC_PAGESIZE: return 65536;
    default:
        errno_value = EINVAL;
        return -1;
    }
}

// No symbols in the module, so the leak trace prints addresses.
int dladdr(const void *addr, Dl_info *info) {
    (void)addr;
    (void)info;
    return 0;
}

// wasm can't walk its own stack; a panic's backtrace is empty.
int backtrace(void **frames, int n) {
    (void)frames;
    (void)n;
    return 0;
}

void backtrace_symbols_fd(void *const *frames, int n, int fd) {
    (void)frames;
    (void)n;
    (void)fd;
}

// libm (fma, round, fmod, ...) comes from Rust's compiler_builtins, a port of
// musl's: exact where C requires it, which core-math's error bounds assume.
