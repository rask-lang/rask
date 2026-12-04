// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let rows: Vec<(&str, u64)> = input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (label, value) = line.rsplit_once(' ').unwrap();
            (label.trim(), value.parse().unwrap())
        })
        .collect();
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    let max_value = rows.iter().map(|&(_, v)| v).max().unwrap_or(0);

    rows.iter()
        .map(|&(label, value)| {
            let bar = if max_value == 0 { 0 } else { (value * 20 + max_value / 2) / max_value };
            format!("{label:<width$} | {} {value}", "#".repeat(bar as usize))
        })
        .collect::<Vec<_>>()
        .join("\n")
}
