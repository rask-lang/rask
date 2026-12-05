// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

fn solve(input: &str) -> String {
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let k: usize = first.trim().parse().unwrap();

    let lowered = rest.to_lowercase();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for word in lowered.split_whitespace() {
        *counts.entry(word).or_insert(0) += 1;
    }
    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    ranked
        .iter()
        .take(k)
        .map(|(word, n)| format!("{word} {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}
