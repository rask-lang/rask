// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn tokenize(line: &str) -> String {
    let b = line.as_bytes();
    let mut tokens: Vec<String> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b' ' || c == b'\t' {
            i += 1;
        } else if c.is_ascii_digit() {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < b.len() && b[j] == b'.' && b[j + 1].is_ascii_digit() {
                j += 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
            }
            tokens.push(format!("NUM({})", &line[i..j]));
            i = j;
        } else if is_ident_start(c) {
            let mut j = i;
            while j < b.len() && (is_ident_start(b[j]) || b[j].is_ascii_digit()) {
                j += 1;
            }
            tokens.push(format!("IDENT({})", &line[i..j]));
            i = j;
        } else if matches!(line.get(i..i + 2), Some("==" | "!=" | "<=" | ">=" | "**")) {
            tokens.push(format!("OP({})", &line[i..i + 2]));
            i += 2;
        } else if "+-*/%<>=!".contains(c as char) {
            tokens.push(format!("OP({})", c as char));
            i += 1;
        } else if c == b'(' {
            tokens.push("LPAREN".to_string());
            i += 1;
        } else if c == b')' {
            tokens.push("RPAREN".to_string());
            i += 1;
        } else {
            return format!("error: unexpected '{}' at {}", c as char, i + 1);
        }
    }
    tokens.join(" ")
}

fn solve(input: &str) -> String {
    input.split('\n').map(tokenize).collect::<Vec<_>>().join("\n")
}
