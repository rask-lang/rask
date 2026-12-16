// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The runtime entries behind `string.parse<T>`.
//!
//! The runtime has one parse per width, because each narrow one range-checks
//! against its own type (`"300".parse<u8>()` is out of range, not 44). Lowering
//! picks the entry from the call's checked result type and says so by name;
//! this table is the one place those names are written, and codegen asks it
//! what a parse entry does rather than reading the spelling.

use crate::MirType;

/// What a parse entry stores through its out-parameter. Codegen loads it back
/// at that type before converting to the result slot's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseWrites {
    Int,
    /// A 16-byte integer: `parse<i128>` and `parse<u128>`.
    Int128,
    Float,
}

/// `(entry, what it writes)`. `string_parse` is the one the declaration
/// names, kept for a result slot the checker left open (a generic body not
/// yet instantiated).
const ENTRIES: &[(&str, ParseWrites)] = &[
    ("string_parse", ParseWrites::Int),
    ("rask_string_parse_i8_into", ParseWrites::Int),
    ("rask_string_parse_i16_into", ParseWrites::Int),
    ("rask_string_parse_i32_into", ParseWrites::Int),
    ("rask_string_parse_int_into", ParseWrites::Int),
    ("rask_string_parse_u8_into", ParseWrites::Int),
    ("rask_string_parse_u16_into", ParseWrites::Int),
    ("rask_string_parse_u32_into", ParseWrites::Int),
    ("rask_string_parse_uint_into", ParseWrites::Int),
    ("rask_string_parse_i128_into", ParseWrites::Int128),
    ("rask_string_parse_u128_into", ParseWrites::Int128),
    ("rask_string_parse_float_into", ParseWrites::Float),
];

/// The entry that writes a result slot whose ok side is `ok`. `None` for a
/// payload the runtime has no parse for.
pub fn entry_for_slot(ok: &MirType) -> Option<&'static str> {
    Some(match ok {
        MirType::I8 => "rask_string_parse_i8_into",
        MirType::I16 => "rask_string_parse_i16_into",
        MirType::I32 => "rask_string_parse_i32_into",
        MirType::I64 => "rask_string_parse_int_into",
        MirType::U8 => "rask_string_parse_u8_into",
        MirType::U16 => "rask_string_parse_u16_into",
        MirType::U32 => "rask_string_parse_u32_into",
        MirType::U64 => "rask_string_parse_uint_into",
        MirType::I128 => "rask_string_parse_i128_into",
        MirType::U128 => "rask_string_parse_u128_into",
        MirType::F32 => "rask_string_parse_float_into",
        MirType::F64 => "rask_string_parse_float_into",
        _ => return None,
    })
}

/// What the runtime entry `name` writes, if it is a parse entry.
pub fn writes(name: &str) -> Option<ParseWrites> {
    ENTRIES.iter().find(|(n, _)| *n == name).map(|(_, w)| *w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_slot_entry_is_listed() {
        for ok in [
            MirType::I8, MirType::I16, MirType::I32, MirType::I64, MirType::U8,
            MirType::U16, MirType::U32, MirType::U64, MirType::I128, MirType::U128,
            MirType::F32, MirType::F64,
        ] {
            let name = entry_for_slot(&ok).unwrap();
            let w = writes(name).unwrap_or_else(|| panic!("{name} is not in ENTRIES"));
            assert_eq!(w == ParseWrites::Float, matches!(ok, MirType::F32 | MirType::F64));
            assert_eq!(w == ParseWrites::Int128, matches!(ok, MirType::I128 | MirType::U128));
        }
    }

    /// Lowering calls these by C symbol, so the header has to declare them:
    /// otherwise the call isn't a runtime call and codegen never declares it.
    #[test]
    fn every_entry_is_a_runtime_symbol() {
        for (name, _) in ENTRIES.iter().filter(|(n, _)| n.starts_with("rask_")) {
            assert!(rask_stdlib::runtime_header::declares(name), "{name} is not in rask_runtime.h");
        }
    }
}
