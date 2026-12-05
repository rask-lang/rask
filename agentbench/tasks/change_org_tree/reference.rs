// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// People live in one arena and refer to each other by index, so a move edits
/// two lists and a boss index. Index 0 is a hidden root named "-" that the
/// top-level people report to.
struct Person {
    name: String,
    boss: Option<usize>,
    reports: Vec<usize>,
}

struct Org {
    people: Vec<Person>,
    by_name: HashMap<String, usize>,
}

const ROOT: usize = 0;

impl Org {
    fn new() -> Org {
        let root = Person { name: "-".to_string(), boss: None, reports: Vec::new() };
        Org { people: vec![root], by_name: HashMap::from([("-".to_string(), ROOT)]) }
    }

    fn hire(&mut self, name: &str, boss: &str) -> Result<(), String> {
        if self.by_name.contains_key(name) {
            return Err(format!("duplicate {name}"));
        }
        let &b = self.by_name.get(boss).ok_or_else(|| format!("unknown boss {boss}"))?;
        let id = self.people.len();
        self.people.push(Person { name: name.to_string(), boss: Some(b), reports: Vec::new() });
        self.people[b].reports.push(id);
        self.by_name.insert(name.to_string(), id);
        Ok(())
    }

    /// True when `id` is `root` or somewhere below it.
    fn within(&self, mut id: usize, root: usize) -> bool {
        loop {
            if id == root {
                return true;
            }
            match self.people[id].boss {
                Some(b) => id = b,
                None => return false,
            }
        }
    }

    fn move_to(&mut self, name: &str, boss: &str) -> Result<(), String> {
        let &id = self.by_name.get(name).ok_or_else(|| format!("unknown {name}"))?;
        let &b = self.by_name.get(boss).ok_or_else(|| format!("unknown boss {boss}"))?;
        if self.within(b, id) {
            return Err("cycle".to_string());
        }
        let old = self.people[id].boss.expect("only the root has no boss");
        self.people[old].reports.retain(|&r| r != id);
        self.people[id].boss = Some(b);
        self.people[b].reports.push(id);
        Ok(())
    }

    fn chain(&self, name: &str) -> Option<String> {
        let mut at = *self.by_name.get(name)?;
        let mut names = Vec::new();
        while at != ROOT {
            names.push(self.people[at].name.as_str());
            at = self.people[at].boss?;
        }
        Some(names.join(" > "))
    }

    fn headcount(&self, id: usize) -> usize {
        let reports = &self.people[id].reports;
        reports.len() + reports.iter().map(|&r| self.headcount(r)).sum::<usize>()
    }

    fn render(&self, ids: &[usize], depth: usize, out: &mut Vec<String>) {
        for &id in ids {
            out.push(format!("{}{}", "  ".repeat(depth), self.people[id].name));
            self.render(&self.people[id].reports, depth + 1, out);
        }
    }
}

fn solve(input: &str) -> String {
    let mut org = Org::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        match cmd {
            "hire" => {
                if let Err(e) = org.hire(w[1], w[2]) {
                    out.push(format!("error: {e}"));
                }
            }
            "move" => {
                if let Err(e) = org.move_to(w[1], w[2]) {
                    out.push(format!("error: {e}"));
                }
            }
            "show" => {
                if org.people[ROOT].reports.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    org.render(&org.people[ROOT].reports, 0, &mut out);
                }
            }
            "team" => match org.by_name.get(w[1]) {
                Some(&id) => out.push(org.headcount(id).to_string()),
                None => out.push(format!("error: unknown {}", w[1])),
            },
            "chain" => match org.chain(w[1]) {
                Some(path) => out.push(path),
                None => out.push(format!("error: unknown {}", w[1])),
            },
            _ => {}
        }
    }
    out.join("\n")
}
