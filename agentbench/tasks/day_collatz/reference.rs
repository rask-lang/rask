// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut n: u64 = line.parse().unwrap();
            let mut steps = 0;
            let mut peak = n;
            while n != 1 {
                n = if n % 2 == 0 { n / 2 } else { 3 * n + 1 };
                steps += 1;
                peak = peak.max(n);
            }
            format!("{steps} {peak}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
