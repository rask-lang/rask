// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The integers the C runtime and the compiler both read: status codes, kind
//! tags, encodings.
//!
//! This list is the only copy. `runtime/rask_abi.h` is generated from it and
//! the runtime includes that header; `runtime_abi::tests` fails when the
//! checked-in header is stale, and `RASK_BLESS=1 cargo test -p rask-mono
//! runtime_abi` rewrites it. Each pair used to be written out on both sides
//! with a "must match" comment, and nothing checked them (#1024, #1567).
//!
//! What the encodings mean, and how the runtime walks them, is documented
//! where the runtime does the walking, in `rask_runtime.h`.

macro_rules! runtime_constants {
    ($( $(#[doc = $doc:literal])* $name:ident = $value:expr; )*) => {
        $( $(#[doc = $doc])* pub const $name: i64 = $value; )*

        /// Every constant above, by name, in order.
        pub const RUNTIME_CONSTANTS: &[(&str, i64, &[&str])] = &[
            $( (stringify!($name), $name, &[$($doc),*]) ),*
        ];
    };
}

runtime_constants! {
    /// `T?` and `T or E`: the tag of the present side (`Some`, `Ok`).
    RASK_TAG_PRESENT = rask_stdlib::wrappers::PRESENT_TAG as i64;
    /// The tag of the absent or failed side (`None`, `Err`).
    RASK_TAG_ABSENT = rask_stdlib::wrappers::ABSENT_TAG as i64;
    /// Where a `T or E` keeps the source line its error came from: a
    /// `uint32_t`, zero for none (`rask_types::abi`).
    RASK_RESULT_ORIGIN_LINE_OFFSET = rask_types::abi::RESULT_ORIGIN_LINE_OFFSET as i64;
    /// Where it keeps the file: a `uint64_t`, the file's index in
    /// `rask_origin_files` plus one, zero for none.
    RASK_RESULT_ORIGIN_FILE_OFFSET = rask_types::abi::RESULT_ORIGIN_FILE_OFFSET as i64;

    /// How the runtime reads one element of a vector it formats or sorts. The
    /// vector only records a width, and a four-byte element could be an i32,
    /// a u32 or an f32 — which print and order differently — so the caller
    /// says which.
    RASK_ELEM_KIND_SIGNED = 0;
    RASK_ELEM_KIND_UNSIGNED = 1;
    RASK_ELEM_KIND_FLOAT = 2;
    RASK_ELEM_KIND_BOOL = 3;
    RASK_ELEM_KIND_STRING = 4;
    RASK_ELEM_KIND_CHAR = 5;

    /// How a sort hands its comparator two elements. An integer goes in a
    /// register, widened from the element's own width.
    RASK_SORT_PASS_WORD = 0;
    /// A pointer to each element: aggregates and strings.
    RASK_SORT_PASS_ADDRESS = 1;
    /// A 128-bit integer, as one value in two registers.
    RASK_SORT_PASS_WIDE = 2;
    /// A float goes in a float register, so the comparator is called through
    /// a signature that says so.
    RASK_SORT_PASS_F64 = 3;
    RASK_SORT_PASS_F32 = 4;

    /// `MemoryOrder`'s tags, in its declaration order in stdlib/sync.rk; a
    /// test holds the two together. The runtime maps each to a C11 order.
    RASK_MEMORY_ORDER_RELAXED = 0;
    RASK_MEMORY_ORDER_ACQUIRE = 1;
    RASK_MEMORY_ORDER_RELEASE = 2;
    RASK_MEMORY_ORDER_ACQ_REL = 3;
    RASK_MEMORY_ORDER_SEQ_CST = 4;

    /// A `RaskStr` holds up to this many bytes inline. Its last byte is the
    /// inline capacity left, so an empty string's is this.
    RASK_SSO_MAX = 15;

    /// Where a `RaskVec` keeps its element buffer and its element width.
    /// Codegen reads both to index a vector whose bounds check is already
    /// proven, without calling into the runtime.
    RASK_VEC_DATA_OFFSET = 0;
    RASK_VEC_ELEM_SIZE_OFFSET = 24;
    /// The bit of a `RaskStr`'s second word that marks the heap form.
    RASK_STRING_HEAP_BIT = 63;
    /// The bit that marks a heap value starting partway into its buffer (a
    /// view). Clear, the rest of the word is the length.
    RASK_STRING_START_BIT = 62;
    /// A heap buffer's header: a u32 count, four spare bytes, a u64
    /// capacity. The data follows. A `Vec<u8>` reserves the same header so
    /// it freezes into `bytes` without moving.
    RASK_STRING_HEADER_SIZE = 16;

    /// An owned-entry word: the byte offset in the low 28 bits, the kind in
    /// the top 4.
    RASK_OWNED_KIND_SHIFT = 28;
    RASK_OWNED_OFFSET_MASK = 0x0FFF_FFFF;
    RASK_OWNED_STRING = 0;
    RASK_OWNED_VEC = 1;
    RASK_OWNED_MAP = 2;
    /// A guard: the entries after it apply when a tag holds one value.
    RASK_OWNED_TAG_IF = 3;
    RASK_OWNED_CLOSURE = 4;
    RASK_OWNED_TRAITBOX = 5;
    RASK_OWNED_HEAP = 6;
    /// The value here is described by the list being walked, from its start.
    RASK_OWNED_SELF = 7;
    /// An optional link inside the element (`Link<T>?`): owns nothing, but the
    /// rack has to find it to null it when its node is deleted (`Vec<Cursor>`,
    /// #1804).
    RASK_OWNED_LINK = 8;
    /// A handle that frees itself (`@handle(release: …)`). The entry's offset
    /// bits hold two things: the byte offset below
    /// `RASK_OWNED_HANDLE_INDEX_SHIFT`, and above it the handle's index in
    /// `RASK_HANDLE_RELEASES`.
    RASK_OWNED_HANDLE = 9;
    RASK_OWNED_HANDLE_INDEX_SHIFT = 20;
    RASK_OWNED_HANDLE_OFFSET_MASK = 0xF_FFFF;
    /// The element *is* a link (`Vec<Link<T>>`, a `Map` of them): the whole
    /// list, alone. Owns nothing; it lets a container that arrives whole, a
    /// clone above all, record its own edges (#1972).
    RASK_OWNED_ELEM_LINK = 10;
    /// A plain `Link<T>` inside the element. It has no none to be set to, so
    /// when its node is deleted the container loses the whole entry, as it
    /// would an element that is a link (mem.racks/RK15, #2333). Everything
    /// that finds `RASK_OWNED_LINK` slots finds these too.
    RASK_OWNED_REQUIRED_LINK = 11;

    /// A closure value is a function pointer with its environment after it,
    /// and these words in front: block size, owned-entry list, its length,
    /// flags, clone function (`rask_closure_alloc` in alloc.c). Codegen
    /// writes the same header for a closure on the stack.
    RASK_CLOSURE_HEADER_WORDS = 5;
    /// Flag bits: it captured a link or a `Local` box, which `spawn` refuses
    /// (#1356); and the block is a heap one, clear for a stack closure.
    RASK_CLOSURE_TASK_BOUND = 1;
    RASK_CLOSURE_HEAP = 2;
    /// Where the flags word keeps the environment's alignment, as a power of
    /// two, and the lead padding an over-aligned heap environment slid the
    /// header up by.
    RASK_CLOSURE_ALIGN_SHIFT = 8;
    RASK_CLOSURE_LEAD_SHIFT = 32;

    /// Word indexes into a vtable (`rask_mir::vtable_layout`): the concrete
    /// value's size and alignment, which size an interface box's block, and
    /// what the value owns, as an owned-entry list and its length (null and 0
    /// for a value that owns nothing). A box's release and a crossing's cut
    /// both walk that list.
    RASK_VTABLE_SIZE_WORD = 0;
    RASK_VTABLE_ALIGN_WORD = 1;
    RASK_VTABLE_OWNED_ENTRIES_WORD = 2;
    RASK_VTABLE_OWNED_COUNT_WORD = 3;

    /// What a rack node's link field holds: `Link<T>` / `Link<T>?`,
    /// `Vec<Link<T>>`, `Map<K, Link<T>>`.
    RASK_RACK_FIELD_LINK = 0;
    RASK_RACK_FIELD_VEC = 1;
    RASK_RACK_FIELD_MAP = 2;

    /// How a string-out-param call ended.
    RASK_STROUT_OK = 0;
    /// The error out-param holds the message: `IoError.Other(msg)`.
    RASK_STROUT_ERROR = 1;
    /// The input ran out: `IoError.UnexpectedEof`.
    RASK_STROUT_EOF = 2;

    /// A parsed JSON value's kind.
    RASK_JSON_NULL = 0;
    RASK_JSON_BOOL = 1;
    RASK_JSON_NUM = 2;
    RASK_JSON_STR = 3;
    RASK_JSON_ARR = 4;
    RASK_JSON_OBJ = 5;

    /// `rask_json_decode_into`'s status, in `JsonError` variant order after OK.
    RASK_JSON_OK = 0;
    RASK_JSON_ERR_PARSE = 1;
    RASK_JSON_ERR_TYPE = 2;
    RASK_JSON_ERR_MISSING = 3;
    RASK_JSON_ERR_REFUSED = 4;

    /// Which text of a failed decode `rask_json_error_message` hands back.
    RASK_JSON_TEXT_MESSAGE = 0;
    RASK_JSON_TEXT_PATH = 1;

    /// A decode shape's kind.
    RASK_JSHAPE_BOOL = 0;
    RASK_JSHAPE_I8 = 1;
    RASK_JSHAPE_I16 = 2;
    RASK_JSHAPE_I32 = 3;
    RASK_JSHAPE_I64 = 4;
    RASK_JSHAPE_U8 = 5;
    RASK_JSHAPE_U16 = 6;
    RASK_JSHAPE_U32 = 7;
    RASK_JSHAPE_U64 = 8;
    RASK_JSHAPE_F32 = 9;
    RASK_JSHAPE_F64 = 10;
    RASK_JSHAPE_STRING = 11;
    /// A `char`, as its code point in four bytes. Claims build these; JSON
    /// has no `char` yet.
    RASK_JSHAPE_CHAR = 12;
    /// 128-bit integers, which JSON numbers can't carry. Claims build these.
    RASK_JSHAPE_I128 = 13;
    RASK_JSHAPE_U128 = 14;
    RASK_JSHAPE_PRIM_COUNT = 15;
    RASK_JSHAPE_VEC = 15;
    RASK_JSHAPE_MAP = 16;
    RASK_JSHAPE_OPT = 17;
    RASK_JSHAPE_STRUCT = 18;
    /// An enum: a tag, and per variant its wire name and a struct of its
    /// payload, tagged as std.encoding/E22–E24 write it.
    RASK_JSHAPE_ENUM = 19;
    /// A `T or E`: the tag, and the `T` or the `E` at the payload. Claims
    /// build these; JSON has no form for a result.
    RASK_JSHAPE_RESULT = 20;
    /// A type that builds itself through `claims.Generate`: the shape holds
    /// the function that calls its `generate`. Claims only.
    RASK_JSHAPE_GENERATED = 21;
    /// A type that decodes through its own `decode` (std.encoding/E12b): the
    /// shape of what `decode` reads, and the function that calls it.
    RASK_JSHAPE_CUSTOM = 22;
    /// `[T; N]`: N elements of one shape, back to back in place.
    RASK_JSHAPE_ARRAY = 23;
    /// A type met again inside its own shape (`kids: Vec<Tree>` in `Tree`):
    /// a pointer back to the enclosing shape, which owns it. Freeing a
    /// shape never follows one.
    RASK_JSHAPE_REF = 24;

    /// A decode shape field flag: off the wire (`private` or `@no_serialize`),
    /// never read from the input.
    RASK_JFIELD_NOT_SERIALIZED = 1;

    /// How a joined task ended.
    RASK_JOIN_OK = 0;
    RASK_JOIN_PANICKED = 1;

    /// A channel operation's status.
    RASK_CHAN_OK = 0;
    RASK_CHAN_CLOSED = -1;
    RASK_CHAN_FULL = -2;
    RASK_CHAN_EMPTY = -3;
    RASK_CHAN_CANCELLED = -4;
}

/// `runtime/rask_abi.h`, as this list says it should read.
pub fn abi_header() -> String {
    let mut out = String::from(
        "// SPDX-License-Identifier: (MIT OR Apache-2.0)\n\
         //\n\
         // Generated from `rask_mono::runtime_abi`. Don't edit it here: change the\n\
         // table there and run `RASK_BLESS=1 cargo test -p rask-mono runtime_abi`.\n\
         \n\
         #ifndef RASK_ABI_H\n\
         #define RASK_ABI_H\n",
    );
    for (name, value, doc) in RUNTIME_CONSTANTS {
        if !doc.is_empty() {
            out.push('\n');
        }
        for line in *doc {
            out.push_str("//");
            out.push_str(line);
            out.push('\n');
        }
        if *value < 0 {
            out.push_str(&format!("#define {name} ({value})\n"));
        } else {
            out.push_str(&format!("#define {name} {value}\n"));
        }
    }
    // The releases a `RASK_OWNED_HANDLE` entry
    // indexes, as an X-macro the runtime builds its table from: every stdlib
    // type's `@handle(release: …)`, in `handle_release_index` order.
    out.push_str(
        "\n// Every stdlib handle's declared release, in index order: what a\n\
         // `RASK_OWNED_HANDLE` entry calls.\n\
         #define RASK_HANDLE_RELEASES(X)",
    );
    for release in rask_stdlib::handles::declared_releases() {
        out.push_str(&format!(" \\\n    X({release})"));
    }
    out.push('\n');
    out.push_str("\n#endif\n");
    out
}

/// A declared release's index in `RASK_HANDLE_RELEASES`.
pub fn handle_release_index(release: &str) -> Option<i64> {
    rask_stdlib::handles::declared_releases().iter().position(|r| *r == release).map(|i| i as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_path() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/rask_abi.h")
    }

    #[test]
    fn memory_order_tags_follow_the_declaration() {
        for (variant, tag) in [
            ("Relaxed", RASK_MEMORY_ORDER_RELAXED),
            ("Acquire", RASK_MEMORY_ORDER_ACQUIRE),
            ("Release", RASK_MEMORY_ORDER_RELEASE),
            ("AcqRel", RASK_MEMORY_ORDER_ACQ_REL),
            ("SeqCst", RASK_MEMORY_ORDER_SEQ_CST),
        ] {
            assert_eq!(
                rask_stdlib::modules::variant_tag("MemoryOrder", variant).map(i64::from),
                Some(tag),
                "MemoryOrder.{variant} in stdlib/sync.rk and its constant here disagree"
            );
        }
    }

    #[test]
    fn runtime_abi_header_is_current() {
        let want = abi_header();
        let path = header_path();
        if std::env::var_os("RASK_BLESS").is_some() {
            std::fs::write(&path, &want).expect("write rask_abi.h");
            return;
        }
        let have = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            have == want,
            "runtime/rask_abi.h is stale. Run `RASK_BLESS=1 cargo test -p rask-mono runtime_abi`"
        );
    }

    #[test]
    fn runtime_sources_define_none_of_these_themselves() {
        let runtime = header_path().parent().unwrap().to_path_buf();
        for entry in std::fs::read_dir(&runtime).unwrap() {
            let path = entry.unwrap().path();
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("c") | Some("h")) || path.ends_with("rask_abi.h") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (name, _, _) in RUNTIME_CONSTANTS {
                let define = format!("#define {name} ");
                assert!(
                    !text.lines().any(|l| l.trim_start().starts_with(&define)),
                    "{} defines {name}, which rask_abi.h owns",
                    path.display()
                );
            }
        }
    }
}
