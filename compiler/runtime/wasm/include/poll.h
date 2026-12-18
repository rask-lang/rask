/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#define POLLIN 1
#define POLLOUT 4
#define POLLERR 8
#define POLLHUP 16
typedef unsigned long nfds_t;
struct pollfd { int fd; short events; short revents; };
int poll(struct pollfd *fds, nfds_t n, int timeout_ms);
