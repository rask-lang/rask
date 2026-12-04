// SPDX-License-Identifier: (MIT OR Apache-2.0)
struct Todo {
    id: u32,
    text: String,
    done: bool,
}

fn solve(input: &str) -> String {
    let mut items: Vec<Todo> = Vec::new();
    let mut next_id = 1;
    let mut out: Vec<String> = Vec::new();

    for line in input.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
        match cmd {
            "add" => {
                items.push(Todo { id: next_id, text: rest.to_string(), done: false });
                out.push(format!("added {next_id}"));
                next_id += 1;
            }
            "done" | "remove" => {
                let found = rest
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .and_then(|id| items.iter().position(|it| it.id == id));
                match found {
                    None => out.push(format!("error: no item {rest}")),
                    Some(i) if cmd == "done" => items[i].done = true,
                    Some(i) => {
                        items.remove(i);
                    }
                }
            }
            "list" => {
                let shown: Vec<String> = items
                    .iter()
                    .filter(|it| match rest {
                        "" => true,
                        "open" => !it.done,
                        "done" => it.done,
                        _ => false,
                    })
                    .map(|it| format!("{} [{}] {}", it.id, if it.done { 'x' } else { ' ' }, it.text))
                    .collect();
                if shown.is_empty() {
                    out.push("(nothing)".to_string());
                } else {
                    out.extend(shown);
                }
            }
            _ => {}
        }
    }
    out.join("\n")
}
