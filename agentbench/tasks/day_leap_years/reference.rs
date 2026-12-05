// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn solve(input: &str) -> String {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| if is_leap(line.parse().unwrap()) { "leap" } else { "common" })
        .collect::<Vec<_>>()
        .join("\n")
}
