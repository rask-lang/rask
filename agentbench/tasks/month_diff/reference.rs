// SPDX-License-Identifier: (MIT OR Apache-2.0)
/// The lines of one side: a text with nothing in it has none.
fn text_lines<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    if lines.join("\n").is_empty() {
        Vec::new()
    } else {
        lines.to_vec()
    }
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);
    let a = text_lines(&lines[..sep]);
    let b = text_lines(&lines[sep + 1..]);
    let (n, m) = (a.len(), b.len());

    // lcs[i][j] is the length of the longest common subsequence of a[i..] and b[j..].
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push(format!("  {}", a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(format!("- {}", a[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", b[j]));
            j += 1;
        }
    }
    out.join("\n")
}
