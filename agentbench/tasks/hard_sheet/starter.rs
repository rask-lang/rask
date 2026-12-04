// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

// A small spreadsheet. A cell holds a number or a formula: cells and integers
// joined by `+` and `-`. A formula is worked out whenever something reads it.

struct Term {
    sign: i64,
    cell: Option<String>, // none when the term is a number
    number: i64,
}

/// `A1+3-B2` → +A1, +3, -B2.
fn parse_terms(expr: &str) -> Vec<Term> {
    let mut terms = Vec::new();
    let mut sign = 1;
    let mut body = String::new();
    let flush = |terms: &mut Vec<Term>, sign: i64, body: &str| {
        if body.is_empty() {
            return;
        }
        match body.parse::<i64>() {
            Ok(n) => terms.push(Term { sign, cell: None, number: n }),
            Err(_) => terms.push(Term { sign, cell: Some(body.to_string()), number: 0 }),
        }
    };
    for c in expr.chars() {
        if c == '+' || c == '-' {
            flush(&mut terms, sign, &body);
            body.clear();
            sign = if c == '-' { -1 } else { 1 };
        } else {
            body.push(c);
        }
    }
    flush(&mut terms, sign, &body);
    terms
}

/// Column first, then row as a number: A2 < A10 < B1.
fn cell_key(cell: &str) -> (u8, u32) {
    (cell.as_bytes()[0], cell[1..].parse().unwrap())
}

enum Cell {
    Number(i64),
    Formula(String),
}

struct Sheet {
    cells: HashMap<String, Cell>,
}

impl Sheet {
    fn value(&self, cell: &str) -> i64 {
        match self.cells.get(cell) {
            None => 0,
            Some(Cell::Number(n)) => *n,
            Some(Cell::Formula(f)) => parse_terms(f)
                .iter()
                .map(|t| match &t.cell {
                    None => t.sign * t.number,
                    Some(c) => t.sign * self.value(c),
                })
                .sum(),
        }
    }

    fn set(&mut self, cell: &str, text: &str) {
        let c = match text.strip_prefix('=') {
            Some(f) => Cell::Formula(f.to_string()),
            None => Cell::Number(text.parse().unwrap()),
        };
        self.cells.insert(cell.to_string(), c);
    }

    fn clear(&mut self, cell: &str) {
        self.cells.remove(cell);
    }

    fn show(&self) -> Vec<String> {
        let mut names: Vec<&String> = self.cells.keys().collect();
        if names.is_empty() {
            return vec!["(empty)".to_string()];
        }
        names.sort_by_key(|n| cell_key(n));
        names
            .into_iter()
            .map(|name| match &self.cells[name] {
                Cell::Number(_) => format!("{} = {}", name, self.value(name)),
                Cell::Formula(f) => format!("{} = {} ({})", name, self.value(name), f),
            })
            .collect()
    }
}

fn solve(input: &str) -> String {
    let mut sheet = Sheet { cells: HashMap::new() };
    let mut out = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        if w.is_empty() {
            continue;
        }
        match w[0] {
            "set" => sheet.set(w[1], w[2]),
            "clear" => sheet.clear(w[1]),
            "get" => out.push(sheet.value(w[1]).to_string()),
            "show" => out.extend(sheet.show()),
            _ => {}
        }
    }
    out.join("\n")
}
