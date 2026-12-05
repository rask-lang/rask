// SPDX-License-Identifier: (MIT OR Apache-2.0)
/// The ASCII letters of `s`, lowercased and sorted.
fn letters(s: &str) -> Vec<char> {
    let mut v: Vec<char> = s
        .chars()
        .filter(char::is_ascii_alphabetic)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    v.sort_unstable();
    v
}

fn solve(input: &str) -> String {
    input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (a, b) = line.split_once(',').unwrap();
            if letters(a) == letters(b) { "yes" } else { "no" }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
