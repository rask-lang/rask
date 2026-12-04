// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn classify(line: &str) -> &'static str {
    let mut sides: Vec<i64> = line.split_whitespace().map(|t| t.parse().unwrap()).collect();
    sides.sort_unstable();
    let (a, b, c) = (sides[0], sides[1], sides[2]);
    if a <= 0 || a + b <= c {
        "invalid"
    } else if a == c {
        "equilateral"
    } else if a == b || b == c {
        "isosceles"
    } else {
        "scalene"
    }
}

fn solve(input: &str) -> String {
    input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(classify)
        .collect::<Vec<_>>()
        .join("\n")
}
