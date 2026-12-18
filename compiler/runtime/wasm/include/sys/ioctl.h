/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#define TIOCGWINSZ 0x5413
struct winsize { unsigned short ws_row, ws_col, ws_xpixel, ws_ypixel; };
int ioctl(int fd, unsigned long req, ...);
