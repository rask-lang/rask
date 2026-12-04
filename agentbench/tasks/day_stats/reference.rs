// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let vals: Vec<f64> = input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.parse().unwrap())
        .collect();
    if vals.is_empty() {
        return "no data".to_string();
    }
    let sum = vals.iter().fold(0.0, |acc, v| acc + v);
    let lo = vals.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    [
        format!("count {}", vals.len()),
        format!("sum {sum:.2}"),
        format!("min {lo:.2}"),
        format!("max {hi:.2}"),
        format!("mean {:.2}", sum / vals.len() as f64),
        format!("span {:.2}", hi - lo),
    ]
    .join("\n")
}
