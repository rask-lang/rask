/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#include <time.h>
struct timeval { time_t tv_sec; suseconds_t tv_usec; };
int gettimeofday(struct timeval *restrict tv, void *restrict tz);
