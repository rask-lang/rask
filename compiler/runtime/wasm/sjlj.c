/* SPDX-License-Identifier: (MIT OR Apache-2.0) */

// setjmp/longjmp on wasm, which can't save or restore a stack: LLVM rewrites
// every function that calls setjmp (`-mllvm -wasm-enable-sjlj`) into one
// that catches a wasm exception, and longjmp throws it. These are the four
// pieces that rewrite calls into, the same as emscripten's and wasi-libc's.
//
// It is its own file: clang can't compile these in a file that also calls
// setjmp.

#include <stdint.h>

struct jmp_buf_impl {
    void *func_invocation_id;
    uint32_t label;
    struct {
        void *env;
        int val;
    } arg;
};

void __wasm_setjmp(void *env, uint32_t label, void *func_invocation_id) {
    struct jmp_buf_impl *jb = env;
    jb->func_invocation_id = func_invocation_id;
    jb->label = label;
}

uint32_t __wasm_setjmp_test(void *env, void *func_invocation_id) {
    struct jmp_buf_impl *jb = env;
    return jb->func_invocation_id == func_invocation_id ? jb->label : 0;
}

void __wasm_longjmp(void *env, int val) {
    struct jmp_buf_impl *jb = env;
    if (val == 0) val = 1;
    jb->arg.env = env;
    jb->arg.val = val;
    __builtin_wasm_throw(1, &jb->arg);
}

// The exception tag longjmp throws, carrying a pointer to `arg`.
__asm__(".globl __c_longjmp\n.tagtype __c_longjmp i64\n__c_longjmp:\n");
