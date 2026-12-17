// SPDX-License-Identifier: (MIT OR Apache-2.0)

// Addresses of the runtime data a compiled program reads directly. An
// in-process run has no linker to resolve them, so it asks here.
// `rask_stack_limit` is thread-local: the address is only good on the
// calling thread, so callers ask again on every read.

#include <stdint.h>

extern __thread char *rask_stack_limit;
extern int32_t rask_preempt_requested;

char **rask_sys_stack_limit_addr(void) { return &rask_stack_limit; }
int32_t *rask_sys_preempt_addr(void) { return &rask_preempt_requested; }
