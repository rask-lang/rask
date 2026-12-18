/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#include <sys/types.h>
typedef unsigned socklen_t;
typedef unsigned short sa_family_t;
#define AF_UNSPEC 0
#define AF_INET 2
#define AF_INET6 10
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define SOL_SOCKET 1
#define SO_REUSEADDR 2
#define SO_ERROR 4
#define SHUT_RD 0
#define SHUT_WR 1
#define SHUT_RDWR 2
#define MSG_NOSIGNAL 0x4000
struct sockaddr { sa_family_t sa_family; char sa_data[14]; };
struct sockaddr_storage { sa_family_t ss_family; char ss_pad[126]; };
int socket(int domain, int type, int proto);
int bind(int fd, const struct sockaddr *a, socklen_t n);
int listen(int fd, int backlog);
int accept(int fd, struct sockaddr *restrict a, socklen_t *restrict n);
int connect(int fd, const struct sockaddr *a, socklen_t n);
ssize_t send(int fd, const void *buf, size_t n, int flags);
ssize_t recv(int fd, void *buf, size_t n, int flags);
ssize_t sendto(int fd, const void *buf, size_t n, int flags, const struct sockaddr *a, socklen_t an);
ssize_t recvfrom(int fd, void *restrict buf, size_t n, int flags, struct sockaddr *restrict a, socklen_t *restrict an);
int getsockname(int fd, struct sockaddr *restrict a, socklen_t *restrict n);
int getpeername(int fd, struct sockaddr *restrict a, socklen_t *restrict n);
int setsockopt(int fd, int level, int name, const void *v, socklen_t n);
int getsockopt(int fd, int level, int name, void *restrict v, socklen_t *restrict n);
int shutdown(int fd, int how);
