/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#include <sys/socket.h>
#define AI_PASSIVE 1
#define EAI_NONAME (-2)
#define EAI_FAIL (-4)
struct addrinfo { int ai_flags, ai_family, ai_socktype, ai_protocol; socklen_t ai_addrlen; struct sockaddr *ai_addr; char *ai_canonname; struct addrinfo *ai_next; };
int getaddrinfo(const char *restrict host, const char *restrict serv, const struct addrinfo *restrict hints, struct addrinfo **restrict res);
void freeaddrinfo(struct addrinfo *ai);
const char *gai_strerror(int e);
