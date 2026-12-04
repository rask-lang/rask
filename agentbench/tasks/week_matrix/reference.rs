// SPDX-License-Identifier: (MIT OR Apache-2.0)
type Matrix = Vec<Vec<i64>>;

fn parse_matrix(block: &str) -> Matrix {
    block
        .trim()
        .lines()
        .map(|line| line.split_whitespace().map(|t| t.parse().unwrap()).collect())
        .collect()
}

fn solve(input: &str) -> String {
    let (first, second) = input.split_once("\n\n").unwrap();
    let a = parse_matrix(first);
    let b = parse_matrix(second);
    if a[0].len() != b.len() {
        return "error: shapes do not match".to_string();
    }

    a.iter()
        .map(|row| {
            (0..b[0].len())
                .map(|j| row.iter().zip(&b).map(|(x, b_row)| x * b_row[j]).sum::<i64>().to_string())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
