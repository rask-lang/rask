/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
/* The playground's libc: just what the runtime uses (runtime/wasm/README.md). */
#pragma once
#include <stddef.h>
#include <stdint.h>
typedef long ssize_t;
typedef long long off_t;
typedef int pid_t;
typedef unsigned uid_t;
typedef unsigned gid_t;
typedef unsigned mode_t;
typedef long long time_t;
typedef long suseconds_t;
typedef int clockid_t;
typedef unsigned long long dev_t;
typedef unsigned long long ino_t;
typedef unsigned long nlink_t;
typedef long blksize_t;
typedef long long blkcnt_t;
