// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! C's float text on top of Rust's exact formatting and parsing, for the
//! playground's libc (`wasm.rs`). Plain functions, so they test natively.

pub(crate) fn fmt_float(v: f64, conv: u8, prec: Option<usize>, alt: bool) -> String {
    match conv {
        b'f' => fixed(v, prec.unwrap_or(6), alt),
        b'e' => sci(v, prec.unwrap_or(6), alt),
        b'g' => general(v, prec.unwrap_or(6), alt),
        b'a' => hex(v, prec, alt),
        _ => String::new(),
    }
}

fn fixed(v: f64, prec: usize, alt: bool) -> String {
    let mut s = format!("{v:.prec$}");
    if alt && prec == 0 {
        s.push('.');
    }
    s
}

// Rust writes `1.5e3`; C writes `1.5e+03`.
fn sci(v: f64, prec: usize, alt: bool) -> String {
    let s = format!("{v:.prec$e}");
    let (mantissa, exp) = s.split_once('e').expect("`{:e}` writes an exponent");
    let exp: i32 = exp.parse().expect("`{:e}` writes a decimal exponent");
    let dot = if alt && prec == 0 { "." } else { "" };
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}{dot}e{sign}{:02}", exp.unsigned_abs())
}

fn general(v: f64, prec: usize, alt: bool) -> String {
    let p = prec.max(1);
    // The exponent `%e` would print at this precision, after rounding.
    let x = if v == 0.0 {
        0
    } else {
        let s = format!("{v:.*e}", p - 1);
        s.split_once('e').unwrap().1.parse::<i64>().unwrap()
    };
    let mut s = if (p as i64) > x && x >= -4 {
        fixed(v, (p as i64 - 1 - x) as usize, alt)
    } else {
        sci(v, p - 1, alt)
    };
    if !alt {
        strip_zeros(&mut s);
    }
    s
}

// Trailing fraction zeros go, and the point with them if nothing follows.
fn strip_zeros(s: &mut String) {
    let Some(dot) = s.find('.') else { return };
    let end = s.find('e').unwrap_or(s.len());
    let frac = s[dot + 1..end].trim_end_matches('0').len();
    let keep = if frac == 0 { dot } else { dot + 1 + frac };
    s.replace_range(keep..end, "");
}

// `%a`: `0x1.8p+1`. Subnormals print as `0x0.…p-1022`, as glibc does.
fn hex(v: f64, prec: Option<usize>, alt: bool) -> String {
    let bits = v.to_bits();
    let raw_exp = ((bits >> 52) & 0x7ff) as i64;
    let frac = bits & ((1u64 << 52) - 1);
    let (mut lead, exp) = match (raw_exp, frac) {
        (0, 0) => (0u64, 0i64),
        (0, _) => (0, -1022),
        _ => (1, raw_exp - 1023),
    };
    // 13 hex digits of fraction; round to `prec` of them, half to even.
    let mut digits = frac;
    let mut n = 13usize;
    if let Some(p) = prec.filter(|&p| p < 13) {
        let drop = 4 * (13 - p) as u32;
        let rest = digits & ((1u64 << drop) - 1);
        let half = 1u64 << (drop - 1);
        digits >>= drop;
        if rest > half || (rest == half && digits & 1 == 1) {
            digits += 1;
            if digits >> (4 * p) != 0 {
                digits &= (1u64 << (4 * p)) - 1;
                lead += 1;
            }
        }
        n = p;
    }
    let mut body = if n == 0 { String::new() } else { format!("{digits:0n$x}") };
    match prec {
        None => body.truncate(body.trim_end_matches('0').len()),
        Some(p) => body.extend(std::iter::repeat('0').take(p.saturating_sub(13))),
    }
    let dot = if !body.is_empty() || alt { "." } else { "" };
    let sign = if exp < 0 { '-' } else { '+' };
    format!("0x{lead}{dot}{body}p{sign}{}", exp.unsigned_abs())
}

// (where the number starts, its length, whether any digit is nonzero).
pub(crate) fn float_prefix(t: &[u8]) -> (usize, usize, bool) {
    let mut i = 0;
    while i < t.len() && matches!(t[i], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        i += 1;
    }
    let start = i;
    if i < t.len() && (t[i] == b'+' || t[i] == b'-') {
        i += 1;
    }
    let word = |i: usize, w: &[u8]| t.len() >= i + w.len() && t[i..i + w.len()].eq_ignore_ascii_case(w);
    if word(i, b"infinity") {
        return (start, i + 8 - start, false);
    }
    if word(i, b"inf") || word(i, b"nan") {
        return (start, i + 3 - start, false);
    }
    let mut digits = 0;
    let mut nonzero = false;
    while i < t.len() && t[i].is_ascii_digit() {
        nonzero |= t[i] != b'0';
        i += 1;
        digits += 1;
    }
    if i < t.len() && t[i] == b'.' {
        i += 1;
        while i < t.len() && t[i].is_ascii_digit() {
            nonzero |= t[i] != b'0';
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return (start, 0, false);
    }
    if i < t.len() && (t[i] == b'e' || t[i] == b'E') {
        let mut j = i + 1;
        if j < t.len() && (t[j] == b'+' || t[j] == b'-') {
            j += 1;
        }
        if j < t.len() && t[j].is_ascii_digit() {
            while j < t.len() && t[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    (start, i - start, nonzero)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_c() {
        let cases: &[(f64, u8, Option<usize>, bool, &str)] = &[
            (1.5, b'e', None, false, "1.500000e+00"),
            (1234.5, b'e', Some(2), false, "1.23e+03"),
            (1e-300, b'e', Some(0), true, "1.e-300"),
            (0.1, b'g', Some(17), false, "0.10000000000000001"),
            (100000.0, b'g', None, false, "100000"),
            (1000000.0, b'g', None, false, "1e+06"),
            (0.0001, b'g', None, false, "0.0001"),
            (0.00001, b'g', None, false, "1e-05"),
            (2.5, b'g', Some(0), false, "2"),
            (1.0, b'g', None, true, "1.00000"),
            (0.0, b'g', None, false, "0"),
            (9.9999, b'g', Some(3), false, "10"),
            (2.5, b'f', Some(0), false, "2"),
            (1.0, b'a', None, false, "0x1p+0"),
            (3.0, b'a', None, false, "0x1.8p+1"),
            (1.96875, b'a', Some(0), false, "0x2p+0"),
            (0.0, b'a', None, false, "0x0p+0"),
        ];
        for &(v, conv, prec, alt, want) in cases {
            assert_eq!(fmt_float(v, conv, prec, alt), want, "{v} %{}", conv as char);
        }
    }

    #[test]
    fn parses_a_prefix() {
        assert_eq!(float_prefix(b"  -1.5e3x"), (2, 6, true));
        assert_eq!(float_prefix(b"1e"), (0, 1, true));
        assert_eq!(float_prefix(b"Infinity"), (0, 8, false));
        assert_eq!(float_prefix(b"."), (0, 0, false));
        assert_eq!(float_prefix(b"0.000"), (0, 5, false));
    }
}
