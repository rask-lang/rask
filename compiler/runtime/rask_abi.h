// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// Generated from `rask_mono::runtime_abi`. Don't edit it here: change the
// table there and run `RASK_BLESS=1 cargo test -p rask-mono runtime_abi`.

#ifndef RASK_ABI_H
#define RASK_ABI_H

// `T?` and `T or E`: the tag of the present side (`Some`, `Ok`).
#define RASK_TAG_PRESENT 0

// The tag of the absent or failed side (`None`, `Err`).
#define RASK_TAG_ABSENT 1

// Where a `T or E` keeps the source line its error came from: a
// `uint32_t`, zero for none (`rask_types::abi`).
#define RASK_RESULT_ORIGIN_LINE_OFFSET 4

// Where it keeps the file: a `uint64_t`, the file's index in
// `rask_origin_files` plus one, zero for none.
#define RASK_RESULT_ORIGIN_FILE_OFFSET 8

// How the runtime reads one element of a vector it formats or sorts. The
// vector only records a width, and a four-byte element could be an i32,
// a u32 or an f32 — which print and order differently — so the caller
// says which.
#define RASK_ELEM_KIND_SIGNED 0
#define RASK_ELEM_KIND_UNSIGNED 1
#define RASK_ELEM_KIND_FLOAT 2
#define RASK_ELEM_KIND_BOOL 3
#define RASK_ELEM_KIND_STRING 4
#define RASK_ELEM_KIND_CHAR 5

// How a sort hands its comparator two elements. An integer goes in a
// register, widened from the element's own width.
#define RASK_SORT_PASS_WORD 0

// A pointer to each element: aggregates and strings.
#define RASK_SORT_PASS_ADDRESS 1

// A 128-bit integer, as one value in two registers.
#define RASK_SORT_PASS_WIDE 2

// A float goes in a float register, so the comparator is called through
// a signature that says so.
#define RASK_SORT_PASS_F64 3
#define RASK_SORT_PASS_F32 4

// `MemoryOrder`'s tags, in its declaration order in stdlib/sync.rk; a
// test holds the two together. The runtime maps each to a C11 order.
#define RASK_MEMORY_ORDER_RELAXED 0
#define RASK_MEMORY_ORDER_ACQUIRE 1
#define RASK_MEMORY_ORDER_RELEASE 2
#define RASK_MEMORY_ORDER_ACQ_REL 3
#define RASK_MEMORY_ORDER_SEQ_CST 4

// A `RaskStr` holds up to this many bytes inline. Its last byte is the
// inline capacity left, so an empty string's is this.
#define RASK_SSO_MAX 15

// Where a `RaskVec` keeps its element buffer and its element width.
// Codegen reads both to index a vector whose bounds check is already
// proven, without calling into the runtime.
#define RASK_VEC_DATA_OFFSET 0
#define RASK_VEC_ELEM_SIZE_OFFSET 24

// The bit of a `RaskStr`'s second word that marks the heap form.
#define RASK_STRING_HEAP_BIT 63

// The bit that marks a heap value starting partway into its buffer (a
// view). Clear, the rest of the word is the length.
#define RASK_STRING_START_BIT 62

// A heap buffer's header: a u32 count, four spare bytes, a u64
// capacity. The data follows. A `Vec<u8>` reserves the same header so
// it freezes into `bytes` without moving.
#define RASK_STRING_HEADER_SIZE 16

// An owned-entry word: the byte offset in the low 28 bits, the kind in
// the top 4.
#define RASK_OWNED_KIND_SHIFT 28
#define RASK_OWNED_OFFSET_MASK 268435455
#define RASK_OWNED_STRING 0
#define RASK_OWNED_VEC 1
#define RASK_OWNED_MAP 2

// A guard: the entries after it apply when a tag holds one value.
#define RASK_OWNED_TAG_IF 3
#define RASK_OWNED_CLOSURE 4
#define RASK_OWNED_TRAITBOX 5
#define RASK_OWNED_HEAP 6

// The value here is described by the list being walked, from its start.
#define RASK_OWNED_SELF 7

// An optional link inside the element (`Link<T>?`): owns nothing, but the
// rack has to find it to null it when its node is deleted (`Vec<Cursor>`,
// #1804).
#define RASK_OWNED_LINK 8

// A handle that frees itself (`@handle(release: …)`). The entry's offset
// bits hold two things: the byte offset below
// `RASK_OWNED_HANDLE_INDEX_SHIFT`, and above it the handle's index in
// `RASK_HANDLE_RELEASES`.
#define RASK_OWNED_HANDLE 9
#define RASK_OWNED_HANDLE_INDEX_SHIFT 20
#define RASK_OWNED_HANDLE_OFFSET_MASK 1048575

// The element *is* a link (`Vec<Link<T>>`, a `Map` of them): the whole
// list, alone. Owns nothing; it lets a container that arrives whole, a
// clone above all, record its own edges (#1972).
#define RASK_OWNED_ELEM_LINK 10

// A plain `Link<T>` inside the element. It has no none to be set to, so
// when its node is deleted the container loses the whole entry, as it
// would an element that is a link (mem.racks/RK15, #2333). Everything
// that finds `RASK_OWNED_LINK` slots finds these too.
#define RASK_OWNED_REQUIRED_LINK 11

// A closure value is a function pointer with its environment after it,
// and these words in front: block size, owned-entry list, its length,
// flags, clone function (`rask_closure_alloc` in alloc.c). Codegen
// writes the same header for a closure on the stack.
#define RASK_CLOSURE_HEADER_WORDS 5

// Flag bits: it captured a link or a `Local` box, which `spawn` refuses
// (#1356); and the block is a heap one, clear for a stack closure.
#define RASK_CLOSURE_TASK_BOUND 1
#define RASK_CLOSURE_HEAP 2

// Where the flags word keeps the environment's alignment, as a power of
// two, and the lead padding an over-aligned heap environment slid the
// header up by.
#define RASK_CLOSURE_ALIGN_SHIFT 8
#define RASK_CLOSURE_LEAD_SHIFT 32

// Word indexes into a vtable (`rask_mir::vtable_layout`): the concrete
// value's size and alignment, which size an interface box's block, and
// what the value owns, as an owned-entry list and its length (null and 0
// for a value that owns nothing). A box's release and a crossing's cut
// both walk that list.
#define RASK_VTABLE_SIZE_WORD 0
#define RASK_VTABLE_ALIGN_WORD 1
#define RASK_VTABLE_OWNED_ENTRIES_WORD 2
#define RASK_VTABLE_OWNED_COUNT_WORD 3

// What a rack node's link field holds: `Link<T>` / `Link<T>?`,
// `Vec<Link<T>>`, `Map<K, Link<T>>`.
#define RASK_RACK_FIELD_LINK 0
#define RASK_RACK_FIELD_VEC 1
#define RASK_RACK_FIELD_MAP 2

// How a string-out-param call ended.
#define RASK_STROUT_OK 0

// The error out-param holds the message: `IoError.Other(msg)`.
#define RASK_STROUT_ERROR 1

// The input ran out: `IoError.UnexpectedEof`.
#define RASK_STROUT_EOF 2

// A parsed JSON value's kind.
#define RASK_JSON_NULL 0
#define RASK_JSON_BOOL 1
#define RASK_JSON_NUM 2
#define RASK_JSON_STR 3
#define RASK_JSON_ARR 4
#define RASK_JSON_OBJ 5

// `rask_json_decode_into`'s status, in `JsonError` variant order after OK.
#define RASK_JSON_OK 0
#define RASK_JSON_ERR_PARSE 1
#define RASK_JSON_ERR_TYPE 2
#define RASK_JSON_ERR_MISSING 3
#define RASK_JSON_ERR_REFUSED 4

// Which text of a failed decode `rask_json_error_message` hands back.
#define RASK_JSON_TEXT_MESSAGE 0
#define RASK_JSON_TEXT_PATH 1

// A decode shape's kind.
#define RASK_JSHAPE_BOOL 0
#define RASK_JSHAPE_I8 1
#define RASK_JSHAPE_I16 2
#define RASK_JSHAPE_I32 3
#define RASK_JSHAPE_I64 4
#define RASK_JSHAPE_U8 5
#define RASK_JSHAPE_U16 6
#define RASK_JSHAPE_U32 7
#define RASK_JSHAPE_U64 8
#define RASK_JSHAPE_F32 9
#define RASK_JSHAPE_F64 10
#define RASK_JSHAPE_STRING 11

// A `char`, as its code point in four bytes. Claims build these; JSON
// has no `char` yet.
#define RASK_JSHAPE_CHAR 12

// 128-bit integers, which JSON numbers can't carry. Claims build these.
#define RASK_JSHAPE_I128 13
#define RASK_JSHAPE_U128 14
#define RASK_JSHAPE_PRIM_COUNT 15
#define RASK_JSHAPE_VEC 15
#define RASK_JSHAPE_MAP 16
#define RASK_JSHAPE_OPT 17
#define RASK_JSHAPE_STRUCT 18

// An enum: a tag, and per variant its wire name and a struct of its
// payload, tagged as std.encoding/E22–E24 write it.
#define RASK_JSHAPE_ENUM 19

// A `T or E`: the tag, and the `T` or the `E` at the payload. Claims
// build these; JSON has no form for a result.
#define RASK_JSHAPE_RESULT 20

// A type that builds itself through `claims.Generate`: the shape holds
// the function that calls its `generate`. Claims only.
#define RASK_JSHAPE_GENERATED 21

// A type that decodes through its own `decode` (std.encoding/E12b): the
// shape of what `decode` reads, and the function that calls it.
#define RASK_JSHAPE_CUSTOM 22

// `[T; N]`: N elements of one shape, back to back in place.
#define RASK_JSHAPE_ARRAY 23

// A type met again inside its own shape (`kids: Vec<Tree>` in `Tree`):
// a pointer back to the enclosing shape, which owns it. Freeing a
// shape never follows one.
#define RASK_JSHAPE_REF 24

// A decode shape field flag: off the wire (`private` or `@no_serialize`),
// never read from the input.
#define RASK_JFIELD_NOT_SERIALIZED 1

// How a joined task ended.
#define RASK_JOIN_OK 0
#define RASK_JOIN_PANICKED 1

// A channel operation's status.
#define RASK_CHAN_OK 0
#define RASK_CHAN_CLOSED (-1)
#define RASK_CHAN_FULL (-2)
#define RASK_CHAN_EMPTY (-3)
#define RASK_CHAN_CANCELLED (-4)

// Every stdlib handle's declared release, in index order: what a
// `RASK_OWNED_HANDLE` entry calls.
#define RASK_HANDLE_RELEASES(X) \
    X(rask_atomic_free) \
    X(rask_cell_free) \
    X(rask_cstring_free) \
    X(rask_map_free) \
    X(rask_mutex_drop) \
    X(rask_rack_free) \
    X(rask_recver_drop_i64) \
    X(rask_rng_free) \
    X(rask_sender_drop_i64) \
    X(rask_shared_drop_i64) \
    X(rask_staged_free) \
    X(rask_string_builder_free) \
    X(rask_vec_free)

#endif
