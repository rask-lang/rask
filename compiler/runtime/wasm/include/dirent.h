/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
typedef struct RaskWasmDir DIR;
struct dirent { char d_name[256]; };
DIR *opendir(const char *path);
struct dirent *readdir(DIR *d);
int closedir(DIR *d);
