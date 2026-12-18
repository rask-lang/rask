/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
#pragma once
#define NAN __builtin_nan("")
#define INFINITY __builtin_inf()
#define HUGE_VAL __builtin_huge_val()
#define isnan(x) __builtin_isnan(x)
#define isinf(x) __builtin_isinf(x)
#define isfinite(x) __builtin_isfinite(x)
#define signbit(x) __builtin_signbit(x)
#define fpclassify(x) __builtin_fpclassify(FP_NAN, FP_INFINITE, FP_NORMAL, FP_SUBNORMAL, FP_ZERO, x)
#define FP_NAN 0
#define FP_INFINITE 1
#define FP_ZERO 2
#define FP_SUBNORMAL 3
#define FP_NORMAL 4
double fabs(double x);
float fabsf(float x);
double sqrt(double x);
float sqrtf(float x);
double floor(double x);
float floorf(float x);
double ceil(double x);
float ceilf(float x);
double trunc(double x);
float truncf(float x);
double nearbyint(double x);
double rint(double x);
double copysign(double x, double y);
float copysignf(float x, float y);
double fmin(double x, double y);
double fmax(double x, double y);
double round(double x);
float roundf(float x);
double fmod(double x, double y);
float fmodf(float x, float y);
double ldexp(double x, int e);
double frexp(double x, int *e);
double scalbn(double x, int e);
double modf(double x, double *ip);
