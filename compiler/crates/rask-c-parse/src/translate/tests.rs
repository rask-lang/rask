// SPDX-License-Identifier: (MIT OR Apache-2.0)

use super::*;

/// `src` as the library's own header, translated.
pub(crate) fn bind(src: &str) -> String {
    let parsed = crate::parse_c_header(src).expect("parse failed");
    translate(&parsed, &Options { header: "lib.h", hiding: &[], own: &|_| true }).source
}

fn has(out: &str, want: &str) {
    assert!(out.contains(want), "missing `{}` in:\n{}", want, out);
}

#[test]
fn functions_and_pointers() {
    let out = bind("int open(const char *path, int flags);\nvoid free(void *ptr);\nsize_t strlen(const char *s);");
    has(&out, "func open(path: *u8?, flags: c_int) -> c_int");
    has(&out, "func free(ptr: *void?)\n");
    has(&out, "func strlen(s: *u8?) -> c_size");
}

#[test]
fn variadic_and_void_params() {
    let out = bind("int printf(const char *fmt, ...);\nint getpid(void);");
    has(&out, "func printf(fmt: *u8?, ...) -> c_int");
    has(&out, "func getpid() -> c_int");
}

#[test]
fn structs_are_c_layout_and_capitalized() {
    let out = bind("struct point { int x; float y; };\nstruct sqlite3;");
    // C spells it with its tag, which a macro's C needs (PP4).
    has(&out, "@layout(C)\n@c_name(\"struct point\", header: \"lib.h\")\npublic struct Point {\n    public x: c_int\n    public y: f32\n}");
    has(&out, "extern \"C\" struct Sqlite3");
    // A typedef'd one is spelled as Rask spells it, and still says where
    // C finds it, for a macro from another header handed one (#1729).
    let out = bind("typedef struct Rect { int w; } Rect;\ntypedef struct { int h; } Size;");
    has(&out, "@layout(C)\n@c_name(\"Rect\", header: \"lib.h\")\npublic struct Rect {");
    has(&out, "@layout(C)\n@c_name(\"Size\", header: \"lib.h\")\npublic struct Size {");
}

#[test]
fn unions_and_bitfields() {
    let out = bind("typedef union { int i; float f; } Bits;\ntypedef struct { unsigned flag : 1; unsigned kind : 3; } Packed;");
    has(&out, "public union Bits {\n    public i: c_int\n    public f: f32\n}");
    has(&out, "    @bits(1) public flag: c_uint\n    @bits(3) public kind: c_uint\n");
    // A union C knows only by its tag says how C spells it.
    let out = bind("union num { int i; float f; };");
    has(&out, "@c_name(\"union num\", header: \"lib.h\")\npublic union Num {");
}

#[test]
fn nested_anonymous_members_get_names() {
    let out = bind("struct Ev { int type; union { int key; float axis; }; struct { int x, y; } pos; };");
    has(&out, "@c_name(none)\npublic union Ev_anon0 {");
    has(&out, "public anon1: Ev_anon0");
    has(&out, "@c_name(\"__typeof__(((struct Ev *)0)->pos)\", header: \"lib.h\")\npublic struct Ev_anon1 {");
    has(&out, "public pos: Ev_anon1");
    has(&out, "public type_: c_int");
}

#[test]
fn enums_are_integers() {
    let out = bind("typedef enum { RED = 1, GREEN = 1 << 2, BLUE } Color;\nenum { ANON = 7 };\ntypedef enum { DOWN = -1, UP = 1 } Dir;");
    // GCC's and Clang's choice: unsigned with no negative enumerator.
    has(&out, "public type alias Color = c_uint");
    has(&out, "public type alias Dir = c_int");
    has(&out, "public const GREEN: Color = 4");
    has(&out, "public const BLUE: Color = 5");
    has(&out, "public const ANON: c_int = 7");
}

#[test]
fn macros_evaluate_or_leave_a_comment() {
    let out = bind("typedef unsigned int Uint32;\n#define A 0x01\n#define B (1 << 1)\n#define AB (A | B)\n#define W ((Uint32)0x20)\n#define BIG 0x80000000\n#define NAME \"lib\"\n#define F 1.5\n#define MAX(a, b) ((a) > (b) ? (a) : (b))\n#define ODD __attribute__((x))\n");
    has(&out, "public const A: c_int = 1");
    has(&out, "public const B: c_int = 2");
    has(&out, "public const AB: c_int = 3");
    has(&out, "public const W: c_uint = 32");
    has(&out, "public const BIG: c_uint = 2147483648");
    has(&out, "public const NAME: string = \"lib\"");
    has(&out, "public const F: f64 = 1.5");
    // A function-like macro is callable, its types from each call (PP4).
    has(&out, "@c_macro(\"((a > b) ? a : b)\", header: \"lib.h\")\nextern \"C\" func MAX(a: _, b: _) -> _");
}

#[test]
fn constants_through_function_like_macros() {
    let out = bind("#define U64_C(c) c ## UL\n#define FLAG_A U64_C(0x20)\n#define POS_MASK 0x2FFF0000u\n#define POS_DISPLAY(X) (POS_MASK|(X))\n#define POS_CENTERED POS_DISPLAY(0)\n#define OLD_NAME new_name\n");
    has(&out, "public const FLAG_A: c_ulong = 32");
    has(&out, "public const POS_CENTERED: c_uint = 805240832");
    assert!(!out.contains("OLD_NAME"), "a rename leaves no comment:\n{}", out);
}

#[test]
fn static_inline_gets_marked() {
    let out = bind("static inline int twice(int n) { return n * 2; }\nstatic int hidden(void) { return 1; }");
    has(&out, "@inline_from(\"lib.h\")\nextern \"C\" func twice(n: c_int) -> c_int");
    assert!(!out.contains("hidden"), "{}", out);
}

#[test]
fn callback_context_is_found() {
    let out = bind("typedef void (*Cb)(void *userdata, int n);\nvoid on_event(Cb cb, void *userdata);\nvoid qsort(void *base, size_t n, size_t sz, int (*cmp)(const void *, const void *));");
    has(&out, "@context(cb, userdata, at: 0)\nextern \"C\" func on_event(cb: Cb, userdata: *void?)");
    has(&out, "func qsort(base: *void?, n: c_size, sz: c_size, cmp: *func(*void?, *void?) -> c_int)");
}

#[test]
fn keywords_and_hiding() {
    let parsed = crate::parse_c_header("int keep(int type, int match);\nint hide(void);").unwrap();
    let out = translate(&parsed, &Options { header: "lib.h", hiding: &["hide".into()], own: &|_| true }).source;
    has(&out, "func keep(type_: c_int, match_: c_int) -> c_int");
    assert!(!out.contains("hide"), "{}", out);
}

#[test]
fn foreign_types_follow_how_they_are_used() {
    let src = "# 1 \"/usr/include/sys.h\"\nstruct timeval { long tv_sec; long tv_usec; };\nstruct big { int a; };\nint unused_sys(void);\n# 1 \"lib.h\"\nint wait(struct timeval t);\nint peek(struct big *b);\n";
    let parsed = crate::parse_c_header(src).unwrap();
    let out = translate(&parsed, &Options { header: "lib.h", hiding: &[], own: &|f| f == "lib.h" }).source;
    has(&out, "public struct Timeval {");
    has(&out, "extern \"C\" struct Big");
    assert!(!out.contains("unused_sys"), "{}", out);
}

#[test]
fn the_probe_header() {
    let out = bind(include_str!("probe.h"));
    eprintln!("{}", out);
    has(&out, "public struct Pair {\n    public a: Point\n");
    has(&out, "public const LIB_FLAG_B: c_int = 2");
    has(&out, "public type alias Cmp_fn = *func(c_int, c_int) -> c_int");
}

#[test]
fn pointer_to_pointer_parenthesizes_the_inner_optional() {
    let out = bind("void get(void **out, int **rows);");
    has(&out, "out: *(*void?)?");
    has(&out, "rows: *(*c_int?)?");
}

#[test]
fn a_float_constant_keeps_its_c_type() {
    let out = bind("#define PI_F 3.14159265358979323846f\n#define PI_D 3.14159265358979323846\n#define HALF (PI_F / 2)\n");
    has(&out, "public const PI_F: f32 = 3.1415927");
    has(&out, "public const PI_D: f64 = 3.141592653589793");
    has(&out, "public const HALF: f32 = 1.5707964");
}

#[test]
fn function_like_macros_become_callable() {
    let out = bind("#define NS_PER_MS 1000000ULL\n#define NS_TO_MS(NS) ((NS) / NS_PER_MS)\n#define LOCKED(S) (((S)->flags & 1) != 0)\n#define LOG(fmt, ...) printf(fmt, __VA_ARGS__)\nint real(int x);\n#define real(x) real(x)\n");
    // Constants go in as typed values, so the body stands on its own.
    has(&out, "@c_macro(\"(NS / ((unsigned long)1000000))\", header: \"lib.h\")\nextern \"C\" func NS_TO_MS(NS: _) -> _");
    // One that reads memory names its header, which the call is compiled with.
    has(&out, "@c_macro(\"(((S->flags) & 1) != 0)\", header: \"lib.h\")\nextern \"C\" func LOCKED(S: _) -> _");
    // One that isn't an expression is still declared, with the reason a call gets.
    has(&out, "@c_macro(unusable: \"takes a variable number of arguments\")");
    // A macro shadowing a function leaves the function.
    assert!(!out.contains("func real(x: _)"), "{out}");
}

/// C's layout attributes become Rask's, and a layout Rask can't write makes
/// the type opaque rather than wrong (#3085).
#[test]
fn layout_attributes_carry_over_or_make_the_type_opaque() {
    let out = bind(
        "struct al { long a; } __attribute__((aligned(16)));\n\
         struct __attribute__((__packed__)) pk { char c; int i; };\n\
         typedef struct { long a; } __attribute__((aligned(32))) Wide;\n\
         struct ok { long long x __attribute__((aligned(8))); };\n\
         struct fa { char c; _Alignas(16) long x; };\n\
         union __attribute__((aligned(16))) ua { long a; };\n\
         struct both { int a; } __attribute__((packed, aligned(4)));\n\
         long sink(struct fa f);\n\
         long keep(struct fa *f);",
    );
    has(&out, "@layout(C)\n@align(16)\n@c_name(\"struct al\"");
    has(&out, "@layout(C)\n@packed\n@c_name(\"struct pk\"");
    has(&out, "@layout(C)\n@align(32)\n@c_name(\"Wide\"");
    // An alignment a field has anyway changes nothing.
    has(&out, "@layout(C)\n@c_name(\"struct ok\", header: \"lib.h\")\npublic struct Ok {");
    // A field aligned past its type says so on the field.
    has(&out, "public struct Fa {\n    public c: c_char\n    @align(16) public x: c_long\n}");
    has(&out, "// skipped `ua`: its layout: a union with its own alignment");
    // Packed and aligned: fields back to back, the struct aligned to 4.
    has(&out, "@layout(C)\n@packed\n@align(4)\n@c_name(\"struct both\"");
    has(&out, "func sink(f: Fa) -> c_long");
    has(&out, "func keep(f: *Fa?) -> c_long");
}

/// A member's `aligned(N)` becomes the field's `@align(N)` where it moves
/// the field: past its type's alignment, or anywhere in a packed struct.
/// A union field or a bitfield can't take one, so those stay opaque.
#[test]
fn an_aligned_member_becomes_an_aligned_field() {
    let out = bind(
        "struct __attribute__((packed)) pa { char c; int i __attribute__((aligned(2))); };
         struct two { char c; int a, b __attribute__((aligned(8))); };
         struct all { char c; int __attribute__((aligned(8))) a, b; };
         union uf { char c; int i __attribute__((aligned(16))); };
         struct bf { char c; int b : 3 __attribute__((aligned(8))); };",
    );
    has(&out, "@packed\n@c_name(\"struct pa\", header: \"lib.h\")\npublic struct Pa {\n    public c: c_char\n    @align(2) public i: c_int\n}");
    // After a declarator it's that one's; before the first, every one's.
    has(&out, "public struct Two {\n    public c: c_char\n    public a: c_int\n    @align(8) public b: c_int\n}");
    has(&out, "public struct All {\n    public c: c_char\n    @align(8) public a: c_int\n    @align(8) public b: c_int\n}");
    has(&out, "// skipped `uf`: its layout: a union field aligned to 16 bytes");
    has(&out, "// skipped `bf`: its layout: a bitfield aligned to 8 bytes");
}

/// C ignores an `aligned(N)` no bigger than the member's own alignment, and
/// Rask refuses a field `@align` that does nothing, so bindc leaves it out:
/// for a scalar, and for a record whose fields set its alignment.
#[test]
fn an_alignment_the_member_already_has_is_left_out() {
    let out = bind(
        "struct inner { long a; };
         struct cov { char c; struct inner x __attribute__((aligned(8))); long l __attribute__((aligned(4))); };
         struct up { char c; struct inner x __attribute__((aligned(16))); };",
    );
    has(&out, "public struct Cov {\n    public c: c_char\n    public x: Inner\n    public l: c_long\n}");
    has(&out, "public struct Up {\n    public c: c_char\n    @align(16) public x: Inner\n}");
}

/// The alignment bindc works out has to be C's: a member's `aligned(N)`
/// raises its record's, a packed record keeps only its members' explicit
/// ones, and an enum is as wide as the integer it binds to. Got wrong, a
/// function passing a 32-aligned struct wasn't skipped, and a harmless
/// `aligned(N)` was written where Rask refuses one that does nothing.
#[test]
fn alignment_counts_member_alignment_packing_and_enum_width() {
    let out = bind(
        "struct w32 { char c; double d __attribute__((aligned(32))); };
         double takew(struct w32 s);
         struct __attribute__((packed)) pw { char c; int i __attribute__((aligned(32))); };
         double takepw(struct pw s);
         struct __attribute__((packed)) pin { char c; int i __attribute__((aligned(4))); };
         struct outer { char c; struct pin x __attribute__((aligned(4))); };
         enum big { SMALL = 1, HUGE = 0x100000000LL };
         struct holds { char c; enum big e __attribute__((aligned(8))); };
         enum __attribute__((packed)) pe { PA, PB };
         struct b4 { char c; enum pe e __attribute__((aligned(2))); char d; };
         struct b1 { char c; int b : 3 __attribute__((aligned(4))); char d; };",
    );
    has(&out, "// skipped `takew`: it passes `W32` by value, aligned to 32 bytes");
    has(&out, "// skipped `takepw`: it passes `Pw` by value, aligned to 32 bytes");
    has(&out, "public struct Outer {\n    public c: c_char\n    public x: Pin\n}");
    has(&out, "public struct Holds {\n    public c: c_char\n    public e: Big\n}");
    has(&out, "public struct B4 {\n    public c: c_char\n    @align(2) public e: Pe\n    public d: c_char\n}");
    has(&out, "// skipped `b1`: its layout: a bitfield aligned to 4 bytes");
}

/// A Rask alias is its target exactly, so a typedef aligned differently is
/// opaque, and a struct holding one by value with it: dropping the
/// attribute put `Outer.t` at offset 8 where C has 16.
#[test]
fn an_aligned_typedef_is_opaque_and_so_is_what_holds_it() {
    let out = bind(
        "typedef struct S { long a; long b; } T __attribute__((aligned(16)));\n\
         struct Outer { char c; T t; };\n\
         typedef double same __attribute__((aligned(8)));\n\
         typedef int __attribute__((aligned(16))) i16;\n\
         struct bare { char c; } __attribute__((aligned));\n\
         long useT(T t);",
    );
    has(&out, "// skipped `T`: its layout: it's aligned to 16 bytes, which Rask can't give an alias");
    has(&out, "extern \"C\" struct T\n");
    has(&out, "// skipped `Outer`: its field `t` holds `T`");
    has(&out, "public type alias Same = f64");
    has(&out, "// skipped `i16`");
    // A bare `aligned` follows the C compiler's flags, which bindc can't see.
    has(&out, "// skipped `bare`: its layout: its alignment isn't a plain number of bytes");
    has(&out, "// skipped `useT`: it passes `T` by value");
}

/// Compilers disagree on where an argument aligned past 16 goes, in a call
/// to C or a callback C makes; a result comes back through memory the
/// caller picks, so returning one is fine.
#[test]
fn a_struct_aligned_past_sixteen_crosses_only_as_a_result() {
    let out = bind(
        "struct __attribute__((aligned(32))) A { double d[4]; };\n\
         struct H { struct A a; };\n\
         typedef long (*cb)(long k, struct A s);\n\
         long pass(struct A a);\n\
         long holder(struct H h);\n\
         struct A give(void);\n\
         void reg(cb f);",
    );
    has(&out, "// skipped `pass`: it passes `A` by value, aligned to 32 bytes");
    has(&out, "// skipped `holder`: it passes `H` by value, aligned to 32 bytes");
    has(&out, "// skipped `reg`: it passes `A` by value, aligned to 32 bytes");
    has(&out, "func give() -> A");
}

/// An attribute after the typedef name of an anonymous struct aligns the
/// name: GCC gives `TA` 16-byte alignment and leaves it 24 bytes, where
/// Rask's `@align(16)` would make it 32.
#[test]
fn an_attribute_after_an_anonymous_structs_typedef_name_makes_it_opaque() {
    let out = bind(
        "typedef struct { long long a, b, c; } TA __attribute__((aligned(16)));\n\
         typedef struct { long long a; } TB;",
    );
    has(&out, "// skipped `TA`: its layout: its typedef name carries a layout attribute");
    has(&out, "extern \"C\" struct TA\n");
    has(&out, "public struct TB {");
}

/// A packed record's bitfields straddle their type's boundaries in C, which
/// Rask's whole-unit bitfields can't copy.
#[test]
fn a_packed_struct_with_bitfields_is_opaque() {
    let out = bind(
        "struct __attribute__((packed)) P { unsigned char a; unsigned int b : 4; unsigned int c : 20; };\n\
         struct __attribute__((packed)) Q { unsigned char a; unsigned int b; };",
    );
    has(&out, "// skipped `P`: its layout: it's packed and has bitfields");
    has(&out, "@packed");
}

/// GCC's packed enum takes the smallest integer that holds its values.
#[test]
fn a_packed_enum_is_the_smallest_integer_that_holds_it() {
    let out = bind(
        "enum __attribute__((packed)) Small { SA, SB = 200 };\n\
         enum Wide { WA, WB = 200 } __attribute__((packed, aligned(1)));\n\
         typedef enum __attribute__((packed)) { NA = -1, NB = 200 } Neg;\n\
         enum Plain { PA };",
    );
    has(&out, "public type alias Small = u8");
    has(&out, "public type alias Neg = i16");
    has(&out, "public type alias Plain = c_uint");
}

/// GCC and Clang's 128-bit integers are Rask's `i128` and `u128`, so a
/// struct holding one is a real struct, not one around an opaque type
/// (#3086). A macro doing arithmetic on one is left out: bindc's constant
/// evaluator holds values in an `i128`, too narrow for `unsigned __int128`.
#[test]
fn a_128_bit_integer_is_i128_or_u128() {
    let out = bind(
        "struct wide { __int128 a; long b; };\n\
         __int128 dbl(__int128 x);\n\
         unsigned __int128 udbl(unsigned __int128 x);\n\
         __uint128_t ut(__int128_t x, signed __int128 y);\n\
         #define BIG ((__int128)1 << 100)",
    );
    has(&out, "public struct Wide {\n    public a: i128\n    public b: c_long\n}");
    has(&out, "func dbl(x: i128) -> i128");
    has(&out, "func udbl(x: u128) -> u128");
    has(&out, "func ut(x: i128, y: i128) -> u128");
    assert!(!out.contains("Int128"), "{out}");
    assert!(!out.contains("const BIG"), "{out}");
}

/// C takes a type's keywords in any order, `__int128` included.
#[test]
fn type_keywords_come_in_any_order() {
    let out = bind(
        "struct a { __int128 unsigned u; int unsigned i; long int unsigned l; };\n\
         typedef __int128 signed S;\n\
         __int128 unsigned f(void);",
    );
    has(&out, "public struct A {\n    public u: u128\n    public i: c_uint\n    public l: c_ulong\n}");
    has(&out, "public type alias S = i128");
    has(&out, "func f() -> u128");
}

/// `@bits` packs at most 64 bits, so a record with a bitfield of
/// `__int128` is opaque, and a function passing it by value is skipped.
#[test]
fn a_128_bit_bitfield_leaves_its_record_opaque() {
    let out = bind("struct f { unsigned __int128 lo : 64; unsigned __int128 hi : 64; };\nlong sum(struct f x);");
    has(&out, "extern \"C\" struct F\n");
    has(&out, "// skipped `sum`: it passes `F` by value");
    assert!(!out.contains("@bits("), "{out}");
}

/// A record the header declares and never defines has no layout: a
/// function passing one by value is skipped, not bound to an opaque type
/// Rask would then refuse.
#[test]
fn a_function_passing_an_undefined_record_is_skipped() {
    let out = bind("struct later;\nstruct later make_later(void);\nvoid use_later(struct later *p);");
    has(&out, "// skipped `make_later`: it passes `Later` by value");
    has(&out, "func use_later(p: *Later?)");
}

// `__builtin_va_list` is never declared: stdio.h's `vprintf` takes it by
// value, and an opaque type can't cross by value (E1041).
#[test]
fn a_function_passing_an_undeclared_type_is_skipped() {
    let out = bind("typedef __builtin_va_list va_list;\nint vprintf(const char *f, va_list ap);\nint puts(const char *s);");
    has(&out, "// skipped `vprintf`: it passes `Builtin_va_list` by value");
    has(&out, "func puts(s: *u8?) -> c_int");
}
