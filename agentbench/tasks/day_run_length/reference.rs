// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn encode(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let run = chars[i..].iter().take_while(|&&c| c == chars[i]).count();
        out.push_str(&format!("{run}{}", chars[i]));
        i += run;
    }
    out
}

fn decode(text: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for c in text.chars() {
        if let Some(d) = c.to_digit(10) {
            count = count * 10 + d as usize;
        } else {
            out.push_str(&c.to_string().repeat(count));
            count = 0;
        }
    }
    out
}

fn solve(input: &str) -> String {
    input
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
            if cmd == "encode" { encode(arg) } else { decode(arg) }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
