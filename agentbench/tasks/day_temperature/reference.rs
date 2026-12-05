// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let nums: Vec<i64> = input.split_whitespace().map(|t| t.parse().unwrap()).collect();
    let (start, stop, step) = (nums[0], nums[1], nums[2]);
    if step <= 0 {
        return String::new();
    }
    let mut out = Vec::new();
    let mut c = start;
    while c <= stop {
        let fahrenheit = c as f64 * 9.0 / 5.0 + 32.0;
        out.push(format!("{c} {fahrenheit:.1}"));
        c += step;
    }
    out.join("\n")
}
