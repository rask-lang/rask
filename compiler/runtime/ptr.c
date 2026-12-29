// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Raw pointer operations for unsafe code.
// Element size is passed as the last argument for sized operations.

#include <stdint.h>
#include <string.h>

int64_t rask_ptr_add(int64_t ptr, int64_t n, int64_t elem_size) {
    return ptr + n * elem_size;
}

int64_t rask_ptr_sub(int64_t ptr, int64_t n, int64_t elem_size) {
    return ptr - n * elem_size;
}

int64_t rask_ptr_offset(int64_t ptr, int64_t n, int64_t elem_size) {
    return ptr + n * elem_size;
}

int64_t rask_ptr_read(int64_t ptr, int64_t elem_size) {
    int64_t val = 0;
    memcpy(&val, (void *)(uintptr_t)ptr, (size_t)elem_size);
    return val;
}

// `p.init(v)`: `v`'s bytes, by address, so any pointee fits. Nothing that
// was there is dropped: the target holds nothing yet.
void rask_ptr_init(int64_t ptr, int64_t val_ptr, int64_t elem_size) {
    memcpy((void *)(uintptr_t)ptr, (const void *)(uintptr_t)val_ptr, (size_t)elem_size);
}

// `p.replace(v)`: the old value goes to the caller's destination, then `v`
// takes its place. Both by address, so any pointee fits. A call rather than a
// load and a store so the old value is the caller's own: a value read through
// a pointer is someone else's, and the caller never freed it.
void rask_ptr_replace(int64_t ptr, int64_t val_ptr, int64_t elem_size, int64_t out) {
    memcpy((void *)(uintptr_t)out, (void *)(uintptr_t)ptr, (size_t)elem_size);
    memcpy((void *)(uintptr_t)ptr, (const void *)(uintptr_t)val_ptr, (size_t)elem_size);
}

// Address comparison. `p == q` lands here — nothing is read
// through either pointer, so these need no unsafe block.
int64_t rask_ptr_eq(int64_t a, int64_t b) {
    return a == b;
}

int64_t rask_ptr_ne(int64_t a, int64_t b) {
    return a != b;
}

int64_t rask_ptr_is_aligned(int64_t ptr) {
    return (ptr % 8) == 0;
}

int64_t rask_ptr_is_aligned_to(int64_t ptr, int64_t n) {
    return n > 0 && (ptr % n) == 0;
}

int64_t rask_ptr_align_offset(int64_t ptr, int64_t n) {
    if (n <= 0) return 0;
    int64_t rem = ptr % n;
    return rem == 0 ? 0 : n - rem;
}
