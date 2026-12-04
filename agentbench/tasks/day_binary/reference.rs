// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let n: i64 = line.parse().unwrap();
            let sign = if n < 0 { "-" } else { "" };
            let magnitude = n.unsigned_abs();
            format!("{sign}{magnitude:b} {sign}{magnitude:x}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
