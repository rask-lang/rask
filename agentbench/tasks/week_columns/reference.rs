// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn column_name(mut n: u64) -> String {
    let mut name = Vec::new();
    while n > 0 {
        n -= 1;
        name.push(b'A' + (n % 26) as u8);
        n /= 26;
    }
    name.reverse();
    String::from_utf8(name).unwrap()
}

fn column_number(name: &str) -> u64 {
    name.bytes().fold(0, |n, b| n * 26 + (b - b'A') as u64 + 1)
}

fn solve(input: &str) -> String {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            if line.bytes().all(|b| b.is_ascii_digit()) {
                match line.parse::<u64>() {
                    Ok(n) if n > 0 => column_name(n),
                    _ => "error".to_string(),
                }
            } else if line.bytes().all(|b| b.is_ascii_uppercase()) {
                column_number(line).to_string()
            } else {
                "error".to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
