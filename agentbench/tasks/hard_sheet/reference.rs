// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{HashMap, HashSet};

// A small spreadsheet. A cell holds a number or a formula: cells and integers
// joined by `+` and `-`. A formula's value is stored and worked out again only
// when something it reads changes.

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

struct Cell {
    number: i64,
    formula: Option<String>,
    terms: Vec<Term>,
    refs: Vec<String>,
}

struct Sheet {
    cells: HashMap<String, Cell>,
    values: HashMap<String, i64>,
    readers: HashMap<String, HashSet<String>>, // cell → formulas that read it
    evals: usize,
}

fn sorted(set: HashSet<String>) -> Vec<String> {
    let mut names: Vec<String> = set.into_iter().collect();
    names.sort_by_key(|n| cell_key(n));
    names
}

impl Sheet {
    fn value(&self, cell: &str) -> i64 {
        self.values.get(cell).copied().unwrap_or(0)
    }

    fn is_formula(&self, cell: &str) -> bool {
        self.cells.get(cell).is_some_and(|c| c.formula.is_some())
    }

    /// Does `start` read `goal`, directly or through other formulas?
    fn reaches(&self, start: &str, goal: &str) -> bool {
        let mut seen = HashSet::new();
        let mut stack = vec![start.to_string()];
        while let Some(c) = stack.pop() {
            if c == goal {
                return true;
            }
            if !seen.insert(c.clone()) {
                continue;
            }
            if let Some(cell) = self.cells.get(&c) {
                stack.extend(cell.refs.iter().cloned());
            }
        }
        false
    }

    /// Every formula that reads `cell`, directly or through other formulas.
    fn dependents(&self, cell: &str) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut stack = vec![cell.to_string()];
        while let Some(c) = stack.pop() {
            if let Some(rs) = self.readers.get(&c) {
                for d in rs {
                    if seen.insert(d.clone()) {
                        stack.push(d.clone());
                    }
                }
            }
        }
        seen
    }

    fn visit(&self, c: &str, pending: &HashSet<String>, done: &mut HashSet<String>, order: &mut Vec<String>) {
        if !done.insert(c.to_string()) {
            return;
        }
        for r in &self.cells[c].refs {
            if pending.contains(r) {
                self.visit(r, pending, done, order);
            }
        }
        order.push(c.to_string());
    }

    fn evaluate(&mut self, cell: &str) {
        let total = self.cells[cell]
            .terms
            .iter()
            .map(|t| match &t.cell {
                None => t.sign * t.number,
                Some(c) => t.sign * self.value(c),
            })
            .sum();
        self.evals += 1;
        self.values.insert(cell.to_string(), total);
    }

    /// `cell` changed: work out it and everything that reads it, once each,
    /// each after every cell it reads.
    fn recompute(&mut self, cell: &str) {
        let mut pending = self.dependents(cell);
        if self.is_formula(cell) {
            pending.insert(cell.to_string());
        }
        let mut done = HashSet::new();
        let mut order = Vec::new();
        for c in sorted(pending.clone()) {
            self.visit(&c, &pending, &mut done, &mut order);
        }
        for c in order {
            self.evaluate(&c);
        }
    }

    fn unlink(&mut self, cell: &str) {
        let Some(c) = self.cells.get(cell) else { return };
        for r in &c.refs {
            if let Some(rs) = self.readers.get_mut(r) {
                rs.remove(cell);
            }
        }
    }

    fn set(&mut self, cell: &str, text: &str) -> Option<String> {
        if let Some(formula) = text.strip_prefix('=') {
            let terms = parse_terms(formula);
            let refs: Vec<String> = terms.iter().filter_map(|t| t.cell.clone()).collect();
            if refs.iter().any(|r| self.reaches(r, cell)) {
                return Some(format!("error: cycle at {}", cell));
            }
            self.unlink(cell);
            for r in &refs {
                self.readers.entry(r.clone()).or_default().insert(cell.to_string());
            }
            self.cells.insert(cell.to_string(), Cell { number: 0, formula: Some(formula.to_string()), terms, refs });
        } else {
            self.unlink(cell);
            let n = text.parse().unwrap();
            self.cells.insert(cell.to_string(), Cell { number: n, formula: None, terms: Vec::new(), refs: Vec::new() });
            self.values.insert(cell.to_string(), n);
        }
        self.recompute(cell);
        None
    }

    fn clear(&mut self, cell: &str) {
        if !self.cells.contains_key(cell) {
            return;
        }
        self.unlink(cell);
        self.cells.remove(cell);
        self.values.remove(cell);
        self.recompute(cell);
    }

    fn deps(&self, cell: &str) -> String {
        let names = sorted(self.dependents(cell));
        if names.is_empty() {
            "(none)".to_string()
        } else {
            names.join(" ")
        }
    }

    fn show(&self) -> Vec<String> {
        if self.cells.is_empty() {
            return vec!["(empty)".to_string()];
        }
        sorted(self.cells.keys().cloned().collect())
            .into_iter()
            .map(|name| match &self.cells[&name].formula {
                None => format!("{} = {}", name, self.value(&name)),
                Some(f) => format!("{} = {} ({})", name, self.value(&name), f),
            })
            .collect()
    }
}

fn solve(input: &str) -> String {
    let mut sheet = Sheet { cells: HashMap::new(), values: HashMap::new(), readers: HashMap::new(), evals: 0 };
    let mut out = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        if w.is_empty() {
            continue;
        }
        match w[0] {
            "set" => {
                if let Some(e) = sheet.set(w[1], w[2]) {
                    out.push(e);
                }
            }
            "clear" => sheet.clear(w[1]),
            "get" => out.push(sheet.value(w[1]).to_string()),
            "show" => out.extend(sheet.show()),
            "deps" => out.push(sheet.deps(w[1])),
            "evals" => out.push(sheet.evals.to_string()),
            _ => {}
        }
    }
    out.join("\n")
}
