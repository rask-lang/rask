// SPDX-License-Identifier: (MIT OR Apache-2.0)
struct Person {
    name: String,
    age: u32,
    city: String,
}

fn parse_person(line: &str) -> Person {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    Person { name: f[0].to_string(), age: f[1].parse().unwrap(), city: f[2].to_string() }
}

fn names<'a>(people: impl IntoIterator<Item = &'a Person>) -> String {
    people.into_iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(" ")
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);
    let people: Vec<Person> = lines[..sep]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| parse_person(line))
        .collect();

    let mut out = Vec::new();
    for q in &lines[sep + 1..] {
        if q.trim().is_empty() {
            continue;
        }
        let (cmd, arg) = q.split_once(' ').unwrap_or((q, ""));
        match cmd {
            "by_age" => {
                let mut sorted: Vec<&Person> = people.iter().collect();
                sorted.sort_by_key(|p| p.age); // stable, so equal ages keep input order
                out.push(names(sorted));
            }
            "city" => out.push(names(people.iter().filter(|p| p.city == arg))),
            "average" => {
                let sum: u32 = people.iter().map(|p| p.age).sum();
                let mean = if people.is_empty() { 0.0 } else { sum as f64 / people.len() as f64 };
                out.push(format!("{mean:.2}"));
            }
            "oldest" => {
                let mut oldest: Option<&Person> = None;
                for p in &people {
                    if oldest.map_or(true, |o| p.age > o.age) {
                        oldest = Some(p);
                    }
                }
                out.push(oldest.map_or("none", |p| p.name.as_str()).to_string());
            }
            _ => {}
        }
    }
    out.join("\n")
}
