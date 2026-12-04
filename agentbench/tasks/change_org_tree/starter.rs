// SPDX-License-Identifier: (MIT OR Apache-2.0)

/// A person owns their reports, so the chart is a tree of nested values.
struct Person {
    name: String,
    reports: Vec<Person>,
}

fn find<'a>(people: &'a [Person], name: &str) -> Option<&'a Person> {
    for p in people {
        if p.name == name {
            return Some(p);
        }
        if let Some(found) = find(&p.reports, name) {
            return Some(found);
        }
    }
    None
}

fn find_mut<'a>(people: &'a mut [Person], name: &str) -> Option<&'a mut Person> {
    for p in people.iter_mut() {
        if p.name == name {
            return Some(p);
        }
        if let Some(found) = find_mut(&mut p.reports, name) {
            return Some(found);
        }
    }
    None
}

/// Everyone below this person, at any depth.
fn headcount(p: &Person) -> usize {
    p.reports.len() + p.reports.iter().map(headcount).sum::<usize>()
}

fn render(people: &[Person], depth: usize, out: &mut Vec<String>) {
    for p in people {
        out.push(format!("{}{}", "  ".repeat(depth), p.name));
        render(&p.reports, depth + 1, out);
    }
}

fn solve(input: &str) -> String {
    let mut tops: Vec<Person> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        match cmd {
            "hire" => {
                let (name, boss) = (w[1], w[2]);
                let person = Person { name: name.to_string(), reports: Vec::new() };
                if find(&tops, name).is_some() {
                    out.push(format!("error: duplicate {name}"));
                } else if boss == "-" {
                    tops.push(person);
                } else if let Some(b) = find_mut(&mut tops, boss) {
                    b.reports.push(person);
                } else {
                    out.push(format!("error: unknown boss {boss}"));
                }
            }
            "show" => {
                if tops.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    render(&tops, 0, &mut out);
                }
            }
            "team" => match find(&tops, w[1]) {
                Some(p) => out.push(headcount(p).to_string()),
                None => out.push(format!("error: unknown {}", w[1])),
            },
            _ => {}
        }
    }
    out.join("\n")
}
