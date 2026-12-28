// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Primitive type spellings, in one place.
//!
//! Every crate needs to ask "is this name a primitive", and each one used to
//! carry its own literal list. They disagreed: the resolver's set had no
//! `string` and no `int`/`uint`, the interpreter's had both, and nothing said
//! which was right.
//!
//! The sets differ for real reasons, so they're named instead of merged — a
//! caller picks the question it means and the spellings are written once.
//! Name→type conversions (`"i8"` → `MirType::I8` and friends) stay with the type
//! they produce; only the spelling sets live here.

/// P1/P2: signed integers that fit a machine register.
pub const SIGNED_INTS: &[&str] = &["i8", "i16", "i32", "i64", "isize"];

/// P1/P2: unsigned integers that fit a machine register.
pub const UNSIGNED_INTS: &[&str] = &["u8", "u16", "u32", "u64", "usize"];

/// The 128-bit integers, kept apart because they behave differently nearly
/// everywhere: their own runtime representation (`Int128`/`Uint128`), their own
/// method sets, and `string.parse<T>` doesn't take them.
pub const WIDE_INTS: &[&str] = &["i128", "u128"];

/// P3: IEEE 754 floats.
pub const FLOATS: &[&str] = &["f32", "f64"];

/// P4/P5: the non-numeric scalars.
pub const BOOL_AND_CHAR: &[&str] = &["bool", "char"];

/// An integer that fits a register — no 128-bit.
pub fn is_machine_integer(name: &str) -> bool {
    SIGNED_INTS.contains(&name) || UNSIGNED_INTS.contains(&name)
}

/// Any integer spelling, 128-bit included.
pub fn is_integer(name: &str) -> bool {
    is_machine_integer(name) || WIDE_INTS.contains(&name)
}

pub fn is_float(name: &str) -> bool {
    FLOATS.contains(&name)
}

/// The spec's primitive set: integers, floats, `bool`, `char`. No `string` —
/// it's a builtin type with a heap buffer, not a scalar.
pub fn is_scalar(name: &str) -> bool {
    is_machine_integer(name)
        || WIDE_INTS.contains(&name)
        || FLOATS.contains(&name)
        || BOOL_AND_CHAR.contains(&name)
}

/// The spellings whose value is a string's 16 bytes: `string`, and `bytes`,
/// which is the same value without the UTF-8 rule (std.bytes/BY3). A native
/// that returns one fills an out-parameter.
pub fn is_string_valued(name: &str) -> bool {
    name == "string" || name == "bytes"
}

/// Every spelling that names a primitive-ish builtin, `string` and `bytes`
/// included. For code asking "do I recognize this type name at all".
pub fn is_builtin_value_type(name: &str) -> bool {
    is_scalar(name) || name == "string" || name == "bytes"
}

/// type.simd/T2: the element types a `Lanes<T, N>` takes. `bool` lanes are masks.
pub const SIMD_ELEMS: &[&str] = &["i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "f32", "f64", "bool"];

/// type.simd/T3: a power of two from 2 to 64.
pub fn is_simd_lane_count(n: usize) -> bool {
    n.is_power_of_two() && (2..=64).contains(&n)
}

/// The `{T}x{N}` shorthand for `Lanes<T, N>` (`f32x4`): its element spelling
/// and lane count. The `math` module exports every one of these and `Lanes`.
pub fn simd_alias(name: &str) -> Option<(&'static str, usize)> {
    let (elem, lanes) = name.rsplit_once('x')?;
    let elem = SIMD_ELEMS.iter().find(|e| **e == elem)?;
    // `f32x04` is not a spelling of `f32x4`.
    if lanes.starts_with('0') {
        return None;
    }
    let lanes: usize = lanes.parse().ok()?;
    is_simd_lane_count(lanes).then_some((elem, lanes))
}

/// Every `{T}x{N}` shorthand, for the `math` module's export list.
pub fn simd_alias_names() -> impl Iterator<Item = String> {
    SIMD_ELEMS.iter().flat_map(|e| {
        (1..=6).map(move |p| format!("{e}x{}", 1usize << p))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_aliases_follow_the_pattern() {
        assert_eq!(simd_alias("f32x4"), Some(("f32", 4)));
        assert_eq!(simd_alias("boolx64"), Some(("bool", 64)));
        assert_eq!(simd_alias("f32x3"), None);
        assert_eq!(simd_alias("f32x128"), None);
        assert_eq!(simd_alias("f32x1"), None);
        assert_eq!(simd_alias("charx4"), None);
        assert_eq!(simd_alias("f32x04"), None);
        assert_eq!(simd_alias_names().count(), SIMD_ELEMS.len() * 6);
        assert!(simd_alias_names().all(|n| simd_alias(&n).is_some()));
    }

    #[test]
    fn the_spec_set_excludes_string() {
        assert!(is_scalar("i64"));
        assert!(is_scalar("usize"));
        assert!(is_scalar("f32"));
        assert!(is_scalar("char"));
        assert!(!is_scalar("string"));
        assert!(!is_scalar("int"));
        assert!(!is_scalar("Vec"));
    }

    #[test]
    fn the_wide_set_includes_string() {
        assert!(is_builtin_value_type("string"));
        assert!(is_builtin_value_type("bytes"));
        assert!(!is_builtin_value_type("int"));
        assert!(is_builtin_value_type("i8"));
        assert!(!is_builtin_value_type("Vec"));
    }

    #[test]
    fn integers_cover_both_signs() {
        for n in SIGNED_INTS.iter().chain(UNSIGNED_INTS.iter()) {
            assert!(is_integer(n), "{} should be an integer", n);
        }
        assert!(is_integer("i128"));
        assert!(!is_integer("int"));
        assert!(!is_integer("f64"));
        assert!(!is_integer("bool"));
    }

    #[test]
    fn machine_integers_exclude_the_wide_ones() {
        assert!(is_machine_integer("i64"));
        assert!(is_machine_integer("usize"));
        assert!(!is_machine_integer("i128"));
        assert!(!is_machine_integer("u128"));
    }

    /// The sets are meant to be disjoint; an overlap would make "which question
    /// am I asking" ambiguous again.
    #[test]
    fn the_groups_do_not_overlap() {
        let groups = [SIGNED_INTS, UNSIGNED_INTS, WIDE_INTS, FLOATS, BOOL_AND_CHAR];
        for (i, a) in groups.iter().enumerate() {
            for b in groups.iter().skip(i + 1) {
                for name in a.iter() {
                    assert!(!b.contains(name), "{} is in two groups", name);
                }
            }
        }
    }
}
