// SPDX-License-Identifier: (MIT OR Apache-2.0)

// A one-line text editor with one cursor, driven by commands.

struct Editor {
    text: String,
    cursor: usize,
}

impl Editor {
    fn type_text(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn back(&mut self, n: usize) {
        let a = self.cursor - n.min(self.cursor);
        self.text.replace_range(a..self.cursor, "");
        self.cursor = a;
    }

    fn left(&mut self, n: usize) {
        self.cursor = self.cursor.saturating_sub(n);
    }

    fn right(&mut self, n: usize) {
        self.cursor = (self.cursor + n).min(self.text.len());
    }

    fn show(&self) -> String {
        format!("{}|{}", &self.text[..self.cursor], &self.text[self.cursor..])
    }
}

fn solve(input: &str) -> String {
    let mut editor = Editor { text: String::new(), cursor: 0 };
    let mut out = Vec::new();
    for line in input.lines() {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        let n = || rest.parse::<usize>().unwrap();
        match command {
            "type" => editor.type_text(rest),
            "back" => editor.back(n()),
            "left" => editor.left(n()),
            "right" => editor.right(n()),
            "home" => editor.cursor = 0,
            "end" => editor.cursor = editor.text.len(),
            "show" => out.push(editor.show()),
            _ => {}
        }
    }
    out.join("\n")
}
