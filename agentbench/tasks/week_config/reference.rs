// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

fn is_integer(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Drops leading zeros from a valid integer, and the sign of zero.
fn normalize_integer(s: &str) -> String {
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", s),
    };
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        "0".to_string()
    } else {
        format!("{sign}{digits}")
    }
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);

    let mut cfg: HashMap<&str, &str> = HashMap::new();
    for line in &lines[..sep] {
        let s = line.trim();
        if s.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = s.split_once('=') {
            cfg.insert(k.trim(), v.trim());
        }
    }

    let mut out = Vec::new();
    for line in &lines[sep + 1..] {
        let q = line.trim();
        if q.is_empty() {
            continue;
        }
        let (kind, key) = q.split_once(' ').unwrap_or((q, ""));
        out.push(match cfg.get(key) {
            None => format!("missing key: {key}"),
            Some(value) if kind == "text" => value.to_string(),
            Some(value) if is_integer(value) => normalize_integer(value),
            Some(value) => format!("not a number for {key}: {value}"),
        });
    }
    out.join("\n")
}
