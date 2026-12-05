// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn solve(input: &str) -> String {
    let mut stack: Vec<i64> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = parts.first() else {
            continue;
        };
        match cmd {
            "push" => stack.push(parts[1].parse().unwrap()),
            "pop" => out.push(stack.pop().map_or("empty".to_string(), |v| v.to_string())),
            "peek" => out.push(stack.last().map_or("empty".to_string(), |v| v.to_string())),
            "size" => out.push(stack.len().to_string()),
            "dup" => match stack.last().copied() {
                Some(top) => stack.push(top),
                None => out.push("empty".to_string()),
            },
            "swap" => {
                let n = stack.len();
                if n < 2 {
                    out.push("too few".to_string());
                } else {
                    stack.swap(n - 1, n - 2);
                }
            }
            "dump" => {
                if stack.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    let items: Vec<String> = stack.iter().map(i64::to_string).collect();
                    out.push(items.join(" "));
                }
            }
            _ => {}
        }
    }
    out.join("\n")
}
