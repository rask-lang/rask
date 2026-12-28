/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
/* The C side of `c_i128.rk`. Every argument is weighted differently, so one
   landing in the wrong register or stack slot gives a different number. */

typedef __int128 i128;
typedef unsigned __int128 u128;

/* x86-64: a in rdi, x in rsi:rdx. aarch64: a in x0, x in x2:x3 (a 128-bit
   integer starts at an even register, so x1 is skipped). */
i128 rask_i128_after_one(long a, i128 x) { return x + a; }

/* x86-64: five words leave only r9, too few for x, so x goes on the stack
   and f still takes r9. aarch64: x in x6:x7, f on the stack. */
i128 rask_i128_after_five(long a, long b, long c, long d, long e, i128 x, long f) {
    return x + a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * f;
}

/* aarch64: seven words leave only x7, so x goes on the stack, 16-aligned,
   and g after it goes on the stack too: x7 stays unused. */
i128 rask_i128_after_seven(long a, long b, long c, long d, long e, long f, long g, i128 x, long h) {
    return x + a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * f + 7 * g + 8 * h;
}

/* Halves swapped, so a result read from the wrong half is caught. */
u128 rask_u128_swap(u128 x) { return (x << 64) | (x >> 64); }

/* C calling Rask with the same shape. */
i128 rask_i128_call(i128 (*f)(long, i128)) {
    i128 x = ((i128)0x0123456789abcdefLL << 64) | (u128)0x0fedcba987654321ULL;
    return f(3, x);
}
