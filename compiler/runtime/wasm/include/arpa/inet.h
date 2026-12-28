/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#include <netinet/in.h>
const char *inet_ntop(int af, const void *restrict src, char *restrict dst, socklen_t n);
int inet_pton(int af, const char *restrict src, void *restrict dst);
