// SPDX-License-Identifier: (MIT OR Apache-2.0)

/// A text buffer driven by command lines: insert, delete, show, len.
struct Buffer {
    text: String,
}

impl Buffer {
    fn new() -> Buffer {
        Buffer { text: String::new() }
    }

    fn insert(&mut self, pos: usize, text: &str) -> bool {
        if pos > self.text.len() {
            return false;
        }
        self.text.insert_str(pos, text);
        true
    }

    fn delete(&mut self, pos: usize, n: usize) -> bool {
        if pos + n > self.text.len() {
            return false;
        }
        self.text.replace_range(pos..pos + n, "");
        true
    }
}

/// Splits off the first word; the rest keeps its spaces.
fn split_word(line: &str) -> (&str, &str) {
    line.split_once(' ').unwrap_or((line, ""))
}

fn solve(input: &str) -> String {
    let mut buf = Buffer::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (cmd, rest) = split_word(line);
        match cmd {
            "insert" => {
                let (pos_text, text) = split_word(rest);
                let pos: usize = pos_text.parse().unwrap();
                if !buf.insert(pos, text) {
                    out.push(format!("error: position {pos} out of range"));
                }
            }
            "delete" => {
                let args: Vec<usize> = rest.split_whitespace().map(|a| a.parse().unwrap()).collect();
                if !buf.delete(args[0], args[1]) {
                    out.push(format!("error: range {}+{} out of range", args[0], args[1]));
                }
            }
            "show" => out.push(format!("|{}|", buf.text)),
            "len" => out.push(buf.text.len().to_string()),
            _ => {}
        }
    }
    out.join("\n")
}
