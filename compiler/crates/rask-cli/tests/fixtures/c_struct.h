/* SPDX-License-Identifier: (MIT OR Apache-2.0) */
/* Structs crossing the C ABI by value, both ways — one per System V class, so a
   misclassification shows up as a wrong number rather than a crash.

   Rect      8 bytes, one integer piece
   Vec2      8 bytes, one SSE piece (two packed floats)
   Vec2d    16 bytes, two SSE pieces
   Stamp    16 bytes, one SSE and one integer piece
   Triple   24 bytes, too big for registers — copied onto the stack
   Rgba      4 bytes, one integer piece
   Seg      16 bytes, two Vec2 — four floats behind two nested structs
   Tri      12 bytes, a float[2] and a float — three floats behind an array
   Pair     16 bytes, two integer pieces */

typedef struct { int width; int height; } Rect;
typedef struct { float x; float y; } Vec2;
typedef struct { double x; double y; } Vec2d;
typedef struct { double t; long id; } Stamp;
typedef struct { long a; long b; long c; } Triple;
typedef struct { unsigned char r, g, b, a; } Rgba;
typedef struct { Vec2 a; Vec2 b; } Seg;
typedef struct { float v[2]; float w; } Tri;
typedef struct { long a; long b; } Pair;

int rask_test_area(Rect r);
float rask_test_vec2_sum(Vec2 v);
double rask_test_vec2d_sum(Vec2d v);
double rask_test_stamp(Stamp s);
long rask_test_triple(Triple t);
int rask_test_rgba(Rgba c);
int rask_test_mixed(Rect r, int k, Vec2d v);
float rask_test_seg(Seg s);
float rask_test_tri(Tri t);
/* A two-register struct with one integer register left goes on the stack
   whole. System V gives that register to the next word (after five);
   AArch64 leaves it empty and puts every later word on the stack (after
   seven). */
long rask_test_pair_after_five(long a, long b, long c, long d, long e, Pair p, long f);
long rask_test_pair_after_seven(long a, long b, long c, long d, long e, long f, long g, Pair p, long h);
/* A struct that needs two registers when one is left goes on the stack whole,
   even with nothing after it to take the spare register; with a hidden
   return pointer one register fewer is free. */
long rask_test_pair_last(long a, long b, long c, long d, long e, Pair p);
Triple rask_test_pair_last_back(long a, long b, long c, long d, Pair p);
/* Stamp needs one float and one integer register: with either class used up
   it goes on the stack whole, and later arguments still take registers. */
long rask_test_stamp_no_ints(long a, long b, long c, long d, long e, long f, Stamp s, long g);
double rask_test_stamp_no_floats(double a, double b, double c, double d, double e, double f, double g, double h,
                                 Stamp s, double i, long k);
/* The same classes coming back: a returned struct travels by its own rule
   (registers by class, or a hidden pointer for Triple). */
Rect rask_test_make(int w, int h);
Vec2 rask_test_make_vec2(float x, float y);
Vec2d rask_test_make_vec2d(double x, double y);
Stamp rask_test_make_stamp(double t, long id);
Triple rask_test_make_triple(long a, long b, long c);
Rgba rask_test_make_rgba(int base);
Seg rask_test_make_seg(float base);
Tri rask_test_make_tri(float base);

/* C calling Rask: each takes a function the Rask side wrote and calls it
   with a struct, or reads the struct it returns. */
int rask_test_call_area(int (*f)(Rect));
float rask_test_call_vec2(float (*f)(Vec2));
double rask_test_call_stamp(double (*f)(Stamp));
long rask_test_call_triple(long (*f)(Triple));
float rask_test_call_seg(float (*f)(Seg));
int rask_test_call_make(Rect (*f)(int, int));
float rask_test_call_make_vec2(Vec2 (*f)(float, float));
double rask_test_call_make_stamp(Stamp (*f)(double, long));
long rask_test_call_make_triple(Triple (*f)(long, long, long));
float rask_test_call_make_tri(Tri (*f)(float));
long rask_test_call_pair_after_five(long (*f)(long, long, long, long, long, Pair, long));
long rask_test_call_pair_after_seven(long (*f)(long, long, long, long, long, long, long, Pair, long));
long rask_test_call_pair_last(long (*f)(long, long, long, long, long, Pair));
