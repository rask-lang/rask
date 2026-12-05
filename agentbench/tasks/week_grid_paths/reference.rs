// SPDX-License-Identifier: (MIT OR Apache-2.0)
const MODULUS: u64 = 1_000_000_007;

fn solve(input: &str) -> String {
    let grid: Vec<&[u8]> = input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::as_bytes)
        .collect();
    let (h, w) = (grid.len(), grid[0].len());

    // paths[i][j] counts the ways to reach cell (i, j).
    let mut paths = vec![vec![0u64; w]; h];
    for i in 0..h {
        for j in 0..w {
            if grid[i][j] == b'#' {
                continue;
            }
            if i == 0 && j == 0 {
                paths[i][j] = 1;
                continue;
            }
            let from_above = if i > 0 { paths[i - 1][j] } else { 0 };
            let from_left = if j > 0 { paths[i][j - 1] } else { 0 };
            paths[i][j] = (from_above + from_left) % MODULUS;
        }
    }
    paths[h - 1][w - 1].to_string()
}
