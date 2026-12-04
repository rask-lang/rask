// SPDX-License-Identifier: (MIT OR Apache-2.0)
struct Row {
    name: String,
    score: i64,
}

fn parse_row(line: &str) -> Option<Row> {
    let fields: Vec<&str> = line.split(',').collect();
    let [name, score] = fields[..] else {
        return None;
    };
    let score = score.trim();
    let digits = score.strip_prefix('-').unwrap_or(score);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Row { name: name.trim().to_string(), score: score.parse().ok()? })
}

fn solve(input: &str) -> String {
    let rows: Vec<Row> = input
        .split('\n')
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .filter_map(parse_row)
        .collect();
    let Some(first) = rows.first() else {
        return "rows 0\ntotal 0\nbest none".to_string();
    };
    let mut best = first;
    for r in &rows {
        if r.score > best.score {
            best = r;
        }
    }
    let total: i64 = rows.iter().map(|r| r.score).sum();
    format!("rows {}\ntotal {}\nbest {} {}", rows.len(), total, best.name, best.score)
}
