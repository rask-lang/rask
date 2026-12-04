// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let mut intervals: Vec<(i64, i64)> = input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut nums = line.split_whitespace().map(|t| t.parse::<i64>().unwrap());
            let (a, b) = (nums.next().unwrap(), nums.next().unwrap());
            (a.min(b), a.max(b))
        })
        .collect();
    intervals.sort_unstable();

    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in intervals {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
        .iter()
        .map(|(start, end)| format!("{start} {end}"))
        .collect::<Vec<_>>()
        .join("\n")
}
