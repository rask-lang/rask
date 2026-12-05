// SPDX-License-Identifier: (MIT OR Apache-2.0)

/// One change to the buffer, with what it needs to be reversed.
#[derive(Clone)]
enum Edit {
    Insert { pos: usize, text: String },
    Delete { pos: usize, text: String },
}

/// A text buffer driven by command lines. History is two stacks of edits.
struct Buffer {
    text: String,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

impl Buffer {
    fn new() -> Buffer {
        Buffer { text: String::new(), undo: Vec::new(), redo: Vec::new() }
    }

    fn apply(&mut self, edit: &Edit) {
        match edit {
            Edit::Insert { pos, text } => self.text.insert_str(*pos, text),
            Edit::Delete { pos, text } => self.text.replace_range(*pos..*pos + text.len(), ""),
        }
    }

    fn reverse(&mut self, edit: &Edit) {
        match edit {
            Edit::Insert { pos, text } => self.text.replace_range(*pos..*pos + text.len(), ""),
            Edit::Delete { pos, text } => self.text.insert_str(*pos, text),
        }
    }

    fn insert(&mut self, pos: usize, text: &str) -> bool {
        if pos > self.text.len() {
            return false;
        }
        let edit = Edit::Insert { pos, text: text.to_string() };
        self.apply(&edit);
        self.undo.push(edit);
        self.redo.clear();
        true
    }

    fn delete(&mut self, pos: usize, n: usize) -> bool {
        if pos + n > self.text.len() {
            return false;
        }
        let edit = Edit::Delete { pos, text: self.text[pos..pos + n].to_string() };
        self.apply(&edit);
        self.undo.push(edit);
        self.redo.clear();
        true
    }

    fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        self.reverse(&edit);
        self.redo.push(edit);
        true
    }

    fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        self.apply(&edit);
        self.undo.push(edit);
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
            "undo" => {
                if !buf.undo() {
                    out.push("nothing to undo".to_string());
                }
            }
            "redo" => {
                if !buf.redo() {
                    out.push("nothing to redo".to_string());
                }
            }
            "show" => out.push(format!("|{}|", buf.text)),
            "len" => out.push(buf.text.len().to_string()),
            _ => {}
        }
    }
    out.join("\n")
}
