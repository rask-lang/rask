// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Turns an input line into a command. Only the shape of a line is checked
// here; whether its items, bins and orders exist is the warehouse's business.

use crate::model::Line;

pub enum Command {
    NewItem { sku: String, weight: i64, kind: String },
    NewBin { id: String, zone: String, kind: String, cap: i64 },
    Receive { sku: String, qty: i64, bin: String },
    Move { sku: String, qty: i64, from: String, to: String },
    Count { bin: String, sku: String, qty: i64 },
    Place { id: String, lines: Vec<Line> },
    Ship { id: String },
    Cancel { id: String },
    Stock { sku: String },
    Bins { zone: Option<String> },
    Orders,
    Low { threshold: i64 },
    History { sku: String },
    Zones,
    BadArguments { name: String },
    Unknown { name: String },
}

/// A whole number written with digits only. Zero counts only if `zero_ok`.
fn number(text: &str, zero_ok: bool) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: i64 = text.parse().ok()?;
    if value == 0 && !zero_ok {
        return None;
    }
    Some(value)
}

fn is_kind(text: &str) -> bool {
    text == "dry" || text == "cold"
}

/// The `sku:qty` pairs after `order <id>`; None if any is malformed.
fn order_lines(pairs: &[&str]) -> Option<Vec<Line>> {
    let mut lines = Vec::new();
    for pair in pairs {
        let parts: Vec<&str> = pair.split(':').collect();
        if parts.len() != 2 || parts[0].is_empty() {
            return None;
        }
        let qty = number(parts[1], false)?;
        lines.push(Line { sku: parts[0].to_string(), qty });
    }
    Some(lines)
}

/// None for a blank line.
pub fn parse(line: &str) -> Option<Command> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let (&name, args) = words.split_first()?;
    let s = |i: usize| args[i].to_string();
    let bad = || Command::BadArguments { name: name.to_string() };
    let command = match name {
        "item" => {
            match (args.len() == 3 && is_kind(args[2]), args.get(1).and_then(|t| number(t, false))) {
                (true, Some(weight)) => Command::NewItem { sku: s(0), weight, kind: s(2) },
                _ => bad(),
            }
        }
        "bin" => match (args.len() == 4 && is_kind(args[2]), args.get(3).and_then(|t| number(t, false))) {
            (true, Some(cap)) => Command::NewBin { id: s(0), zone: s(1), kind: s(2), cap },
            _ => bad(),
        },
        "receive" => match (args.len() == 3, args.get(1).and_then(|t| number(t, false))) {
            (true, Some(qty)) => Command::Receive { sku: s(0), qty, bin: s(2) },
            _ => bad(),
        },
        "move" => match (args.len() == 4, args.get(1).and_then(|t| number(t, false))) {
            (true, Some(qty)) => Command::Move { sku: s(0), qty, from: s(2), to: s(3) },
            _ => bad(),
        },
        "count" => match (args.len() == 3, args.get(2).and_then(|t| number(t, true))) {
            (true, Some(qty)) => Command::Count { bin: s(0), sku: s(1), qty },
            _ => bad(),
        },
        "order" => match (args.len() >= 2).then(|| order_lines(&args[1..])).flatten() {
            Some(lines) => Command::Place { id: s(0), lines },
            None => bad(),
        },
        "ship" | "cancel" | "stock" | "history" if args.len() != 1 => bad(),
        "ship" => Command::Ship { id: s(0) },
        "cancel" => Command::Cancel { id: s(0) },
        "stock" => Command::Stock { sku: s(0) },
        "history" => Command::History { sku: s(0) },
        "bins" => match args.len() {
            0 => Command::Bins { zone: None },
            1 => Command::Bins { zone: Some(s(0)) },
            _ => bad(),
        },
        "orders" | "zones" if !args.is_empty() => bad(),
        "orders" => Command::Orders,
        "zones" => Command::Zones,
        "low" => match (args.len() == 1, args.first().and_then(|t| number(t, false))) {
            (true, Some(threshold)) => Command::Low { threshold },
            _ => bad(),
        },
        _ => Command::Unknown { name: name.to_string() },
    };
    Some(command)
}
