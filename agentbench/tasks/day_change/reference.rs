// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let mut lines = input.lines().filter(|l| !l.trim().is_empty());
    let coins: Vec<usize> = lines
        .next()
        .unwrap()
        .split_whitespace()
        .map(|t| t.parse().unwrap())
        .collect();

    lines
        .map(|line| {
            let amount: usize = line.trim().parse().unwrap();
            // best[a] is the fewest coins that make a, if any combination does.
            let mut best: Vec<Option<u32>> = vec![None; amount + 1];
            best[0] = Some(0);
            for a in 1..=amount {
                best[a] = coins
                    .iter()
                    .filter(|&&c| c <= a)
                    .filter_map(|&c| best[a - c].map(|n| n + 1))
                    .min();
            }
            match best[amount] {
                Some(n) => n.to_string(),
                None => "impossible".to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
