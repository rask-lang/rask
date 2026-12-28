/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
int backtrace(void **frames, int n);
void backtrace_symbols_fd(void *const *frames, int n, int fd);
