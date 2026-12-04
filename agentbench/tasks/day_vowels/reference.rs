// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    input
        .split('\n')
        .map(|line| {
            let mut vowels = 0;
            let mut consonants = 0;
            for c in line.chars().filter(char::is_ascii_alphabetic) {
                if "aeiouAEIOU".contains(c) {
                    vowels += 1;
                } else {
                    consonants += 1;
                }
            }
            format!("{vowels} {consonants}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
