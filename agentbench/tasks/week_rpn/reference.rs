// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn evaluate(line: &str) -> Result<i64, String> {
    let mut tokens = line.split_whitespace().peekable();
    if tokens.peek().is_none() {
        return Err("empty expression".to_string());
    }
    let mut stack: Vec<i64> = Vec::new();
    for tok in tokens {
        match tok {
            "+" | "-" | "*" => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("not enough operands".to_string());
                };
                stack.push(match tok {
                    "+" => a + b,
                    "-" => a - b,
                    _ => a * b,
                });
            }
            _ => {
                let digits = tok.strip_prefix('-').unwrap_or(tok);
                let well_formed = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
                match tok.parse::<i64>() {
                    Ok(n) if well_formed => stack.push(n),
                    _ => return Err(format!("bad token: {tok}")),
                }
            }
        }
    }
    match stack[..] {
        [value] => Ok(value),
        _ => Err("leftover operands".to_string()),
    }
}

fn solve(input: &str) -> String {
    input
        .split('\n')
        .map(|line| match evaluate(line) {
            Ok(value) => value.to_string(),
            Err(message) => format!("error: {message}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
