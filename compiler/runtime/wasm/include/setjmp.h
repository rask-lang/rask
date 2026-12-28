/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
/* wasm exception handling carries longjmp (wasm/sjlj.c). */
typedef long long jmp_buf[8];
int setjmp(jmp_buf env) __attribute__((returns_twice));
_Noreturn void longjmp(jmp_buf env, int val);
#define _setjmp setjmp
#define _longjmp longjmp
