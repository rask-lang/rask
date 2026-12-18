/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#include <sys/types.h>
#define STDIN_FILENO 0
#define STDOUT_FILENO 1
#define STDERR_FILENO 2
#define F_OK 0
#define R_OK 4
#define W_OK 2
#define X_OK 1
#define _SC_NPROCESSORS_ONLN 84
#define _SC_PAGESIZE 30
ssize_t read(int fd, void *buf, size_t n);
ssize_t write(int fd, const void *buf, size_t n);
int close(int fd);
int pipe(int fds[2]);
int dup(int fd);
int dup2(int fd, int to);
int access(const char *path, int mode);
int unlink(const char *path);
int rmdir(const char *path);
int chdir(const char *path);
char *getcwd(char *buf, size_t n);
pid_t getpid(void);
pid_t fork(void);
int execvp(const char *file, char *const argv[]);
int isatty(int fd);
long sysconf(int name);
unsigned sleep(unsigned s);
int usleep(unsigned us);
_Noreturn void _exit(int code);
off_t lseek(int fd, off_t off, int whence);
