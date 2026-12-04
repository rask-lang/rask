// SPDX-License-Identifier: (MIT OR Apache-2.0)
const NUMERALS: [(u32, &str); 13] = [
    (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"),
    (50, "L"), (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
];

fn to_roman(mut n: u32) -> String {
    let mut out = String::new();
    for (value, symbol) in NUMERALS {
        while n >= value {
            out.push_str(symbol);
            n -= value;
        }
    }
    out
}

/// Reads the numeral greedily; the caller checks that it was canonical.
fn from_roman(mut s: &str) -> Option<u32> {
    let mut total = 0;
    while !s.is_empty() {
        let (value, symbol) = NUMERALS.iter().find(|(_, symbol)| s.starts_with(symbol))?;
        total += value;
        s = &s[symbol.len()..];
    }
    Some(total)
}

fn solve(input: &str) -> String {
    let mut out = Vec::new();
    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let result = if line.bytes().all(|b| b.is_ascii_digit()) {
            // A number too long to parse is out of range anyway.
            match line.parse::<u32>() {
                Ok(n) if (1..=3999).contains(&n) => to_roman(n),
                _ => "error".to_string(),
            }
        } else {
            match from_roman(line) {
                Some(n) if (1..=3999).contains(&n) && to_roman(n) == line => n.to_string(),
                _ => "error".to_string(),
            }
        };
        out.push(result);
    }
    out.join("\n")
}
