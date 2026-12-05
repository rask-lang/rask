// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

fn solve(input: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut counts: HashMap<&str, u32> = HashMap::new();
    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let score: i64 = line.parse().unwrap();
        let grade = match score {
            s if !(0..=100).contains(&s) => "invalid",
            90.. => "A",
            80.. => "B",
            70.. => "C",
            60.. => "D",
            _ => "F",
        };
        out.push(grade.to_string());
        if grade != "invalid" {
            *counts.entry(grade).or_insert(0) += 1;
        }
    }
    let tally: Vec<String> = ["A", "B", "C", "D", "F"]
        .iter()
        .filter_map(|letter| counts.get(letter).map(|n| format!("{letter}={n}")))
        .collect();
    out.push(tally.join(" "));
    out.join("\n")
}
