// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let n: u64 = input.trim().parse().unwrap();
    let mut lines = Vec::new();
    for i in 1..=n {
        lines.push(match (i % 3, i % 5) {
            (0, 0) => "FizzBuzz".to_string(),
            (0, _) => "Fizz".to_string(),
            (_, 0) => "Buzz".to_string(),
            _ => i.to_string(),
        });
    }
    lines.join("\n")
}
