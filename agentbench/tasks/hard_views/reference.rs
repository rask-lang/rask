// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::BTreeMap;

// A one-line text editor with several views of the same text, each with its
// own cursor, and undo.

/// One edit, enough to take it back: `s` went in at `at` (or came out of it),
/// made through `view`, whose cursor was at `before` just before.
struct Edit {
    insert: bool,
    at: usize,
    s: String,
    view: String,
    before: usize,
}

struct Editor {
    text: String,
    views: BTreeMap<String, usize>,
    active: String,
    history: Vec<Edit>,
}

impl Editor {
    fn cursor(&self) -> usize {
        self.views[&self.active]
    }

    fn move_to(&mut self, p: usize) {
        *self.views.get_mut(&self.active).unwrap() = p;
    }

    /// k characters went in at `at`: cursors above it move up. `skip` is left alone.
    fn shift_insert(&mut self, at: usize, k: usize, skip: Option<&str>) {
        for (name, p) in self.views.iter_mut() {
            if Some(name.as_str()) != skip && *p > at {
                *p += k;
            }
        }
    }

    /// [a, b) came out: cursors inside it go to a, cursors above it move down.
    fn shift_delete(&mut self, a: usize, b: usize, skip: Option<&str>) {
        for (name, p) in self.views.iter_mut() {
            if Some(name.as_str()) == skip {
                continue;
            }
            if *p > a && *p <= b {
                *p = a;
            } else if *p > b {
                *p -= b - a;
            }
        }
    }

    fn type_text(&mut self, s: &str) {
        let at = self.cursor();
        self.history.push(Edit { insert: true, at, s: s.to_string(), view: self.active.clone(), before: at });
        self.text.insert_str(at, s);
        self.move_to(at + s.len());
        let me = self.active.clone();
        self.shift_insert(at, s.len(), Some(&me));
    }

    fn back(&mut self, n: usize) {
        let b = self.cursor();
        let n = n.min(b);
        if n == 0 {
            return;
        }
        let a = b - n;
        let s = self.text[a..b].to_string();
        self.history.push(Edit { insert: false, at: a, s, view: self.active.clone(), before: b });
        self.text.replace_range(a..b, "");
        self.move_to(a);
        let me = self.active.clone();
        self.shift_delete(a, b, Some(&me));
    }

    fn undo(&mut self) -> Result<(), String> {
        let e = self.history.pop().ok_or("error: nothing to undo")?;
        // A closed view has no cursor to restore, so every open one shifts.
        let open = self.views.contains_key(&e.view);
        let skip = if open { Some(e.view.as_str()) } else { None };
        if e.insert {
            self.text.replace_range(e.at..e.at + e.s.len(), "");
            self.shift_delete(e.at, e.at + e.s.len(), skip);
        } else {
            self.text.insert_str(e.at, &e.s);
            self.shift_insert(e.at, e.s.len(), skip);
        }
        if open {
            self.views.insert(e.view.clone(), e.before);
        }
        Ok(())
    }

    fn open(&mut self, name: &str) -> Result<(), String> {
        if self.views.contains_key(name) {
            return Err(format!("error: view {} exists", name));
        }
        self.views.insert(name.to_string(), 0);
        Ok(())
    }

    fn use_view(&mut self, name: &str) -> Result<(), String> {
        if !self.views.contains_key(name) {
            return Err(format!("error: no view {}", name));
        }
        self.active = name.to_string();
        Ok(())
    }

    fn close(&mut self, name: &str) -> Result<(), String> {
        if !self.views.contains_key(name) {
            return Err(format!("error: no view {}", name));
        }
        if name == self.active {
            return Err(format!("error: {} is active", name));
        }
        self.views.remove(name);
        Ok(())
    }
}

fn solve(input: &str) -> String {
    let mut views = BTreeMap::new();
    views.insert("main".to_string(), 0);
    let mut editor = Editor { text: String::new(), views, active: "main".to_string(), history: Vec::new() };
    let mut out = Vec::new();
    for line in input.lines() {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        let n = || rest.parse::<usize>().unwrap();
        let result = match command {
            "type" => Ok(editor.type_text(rest)),
            "back" => Ok(editor.back(n())),
            "left" => Ok(editor.move_to(editor.cursor().saturating_sub(n()))),
            "right" => Ok(editor.move_to((editor.cursor() + n()).min(editor.text.len()))),
            "home" => Ok(editor.move_to(0)),
            "end" => Ok(editor.move_to(editor.text.len())),
            "show" => {
                let c = editor.cursor();
                out.push(format!("{}|{}", &editor.text[..c], &editor.text[c..]));
                Ok(())
            }
            "open" => editor.open(rest),
            "use" => editor.use_view(rest),
            "close" => editor.close(rest),
            "views" => {
                for (name, p) in &editor.views {
                    let mark = if *name == editor.active { " *" } else { "" };
                    out.push(format!("{} {}{}", name, p, mark));
                }
                Ok(())
            }
            "undo" => editor.undo(),
            _ => Ok(()),
        };
        if let Err(e) = result {
            out.push(e);
        }
    }
    out.join("\n")
}
