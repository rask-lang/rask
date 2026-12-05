// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let mut out = Vec::new();
    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let n: i64 = line.parse().unwrap();
        let digits = n.unsigned_abs().to_string();
        let sum: u32 = digits.chars().filter_map(|c| c.to_digit(10)).sum();
        let reversed: String = digits.chars().rev().collect();
        // Parsing and printing drops the leading zeros the reversal can create.
        let rev: u64 = reversed.parse().unwrap();
        let sign = if n < 0 { "-" } else { "" };
        let palindrome = if n >= 0 && reversed == digits { "yes" } else { "no" };
        out.push(format!("{sum} {sign}{rev} {palindrome}"));
    }
    out.join("\n")
}
