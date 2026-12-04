// SPDX-License-Identifier: (MIT OR Apache-2.0)
const WEEKDAYS: [&str; 7] =
    ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 0001-01-01 (a Monday) to the date, or None if it isn't a real date.
fn parse_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split('-').collect();
    let [y, m, d] = parts[..] else {
        return None;
    };
    if y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    if !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let (year, month, day): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    if year < 1 || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }

    let before = year - 1;
    let mut days = 365 * before + before / 4 - before / 100 + before / 400;
    days += (1..month).map(|m| days_in_month(year, m)).sum::<i64>();
    Some(days + day - 1)
}

fn solve(input: &str) -> String {
    let mut out = Vec::new();
    for line in input.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.is_empty() {
            continue;
        }
        let invalid = |text: &str| format!("invalid date: {text}");
        let Some(first) = parse_date(p[1]) else {
            out.push(invalid(p[1]));
            continue;
        };
        if p[0] == "weekday" {
            out.push(WEEKDAYS[(first % 7) as usize].to_string());
            continue;
        }
        match parse_date(p[2]) {
            Some(second) => out.push((second - first).to_string()),
            None => out.push(invalid(p[2])),
        }
    }
    out.join("\n")
}
