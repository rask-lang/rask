// SPDX-License-Identifier: (MIT OR Apache-2.0)
struct Item {
    name: String,
    sku: Option<String>,
    price: i64,
}

fn parse_item(line: &str) -> Item {
    let mut fields = line.split('|').map(str::trim);
    let name = fields.next().unwrap().to_string();
    let sku = fields.next().filter(|s| !s.is_empty()).map(str::to_string);
    let price = fields.next().unwrap().parse().unwrap();
    Item { name, sku, price }
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);

    let items: Vec<Item> = lines[..sep]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| parse_item(line))
        .collect();
    let find = |name: &str| items.iter().find(|it| it.name == name);

    let mut out = Vec::new();
    for q in &lines[sep + 1..] {
        if q.trim().is_empty() {
            continue;
        }
        let (cmd, arg) = q.split_once(' ').unwrap_or((q, ""));
        match cmd {
            "sku" => {
                let sku = find(arg).and_then(|it| it.sku.as_deref());
                out.push(sku.unwrap_or("unknown").to_string());
            }
            "price" => out.push(find(arg).map_or(-1, |it| it.price).to_string()),
            "labels" => {
                let labels: Vec<String> = items
                    .iter()
                    .map(|it| match &it.sku {
                        Some(sku) => format!("{} ({sku})", it.name),
                        None => it.name.clone(),
                    })
                    .collect();
                out.push(labels.join(", "));
            }
            _ => {}
        }
    }
    out.join("\n")
}
