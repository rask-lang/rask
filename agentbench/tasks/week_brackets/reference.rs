// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn check(line: &str) -> String {
    let mut stack: Vec<(char, usize)> = Vec::new();
    for (i, c) in line.chars().enumerate() {
        let column = i + 1;
        match c {
            '(' | '[' | '{' => stack.push((c, column)),
            ')' | ']' | '}' => {
                let want = match c {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                match stack.last() {
                    Some(&(open, _)) if open == want => {
                        stack.pop();
                    }
                    _ => return format!("unexpected {c} at {column}"),
                }
            }
            _ => {}
        }
    }
    match stack.last() {
        Some((open, column)) => format!("unclosed {open} at {column}"),
        None => "ok".to_string(),
    }
}

fn solve(input: &str) -> String {
    input.split('\n').map(check).collect::<Vec<_>>().join("\n")
}
