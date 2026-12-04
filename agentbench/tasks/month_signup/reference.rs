// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashSet;

#[derive(Clone, Copy)]
enum Problem {
    MissingField,
    BadEmail,
    BadAge,
    AgeOutOfRange,
    DuplicateEmail,
}

impl Problem {
    // The order the summary lists them in.
    const ALL: [Problem; 5] = [
        Problem::MissingField,
        Problem::BadEmail,
        Problem::BadAge,
        Problem::AgeOutOfRange,
        Problem::DuplicateEmail,
    ];

    fn label(self) -> &'static str {
        match self {
            Problem::MissingField => "missing field",
            Problem::BadEmail => "bad email",
            Problem::BadAge => "bad age",
            Problem::AgeOutOfRange => "age out of range",
            Problem::DuplicateEmail => "duplicate email",
        }
    }
}

fn valid_email(email: &str) -> bool {
    let parts: Vec<&str> = email.split('@').collect();
    let [local, domain] = parts[..] else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

fn is_integer(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn validate(fields: &[&str], seen: &HashSet<String>) -> Result<(), Problem> {
    let [_, email, age] = fields else {
        return Err(Problem::MissingField);
    };
    if fields.iter().any(|f| f.is_empty()) {
        return Err(Problem::MissingField);
    }
    if !valid_email(email) {
        return Err(Problem::BadEmail);
    }
    if !is_integer(age) {
        return Err(Problem::BadAge);
    }
    // A number too long to parse is out of range either way.
    match age.parse::<i64>() {
        Ok(n) if (13..=120).contains(&n) => {}
        _ => return Err(Problem::AgeOutOfRange),
    }
    if seen.contains(&email.to_ascii_lowercase()) {
        return Err(Problem::DuplicateEmail);
    }
    Ok(())
}

fn solve(input: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut counts = [0usize; 5];
    let mut seen: HashSet<String> = HashSet::new();
    for (i, line) in input.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(';').map(str::trim).collect();
        match validate(&fields, &seen) {
            Ok(()) => {
                seen.insert(fields[1].to_ascii_lowercase());
                out.push(format!("line {}: ok {}", i + 1, fields[0]));
            }
            Err(problem) => {
                counts[problem as usize] += 1;
                out.push(format!("line {}: {}", i + 1, problem.label()));
            }
        }
    }
    out.push(format!("accepted {}", seen.len()));
    for problem in Problem::ALL {
        if counts[problem as usize] > 0 {
            out.push(format!("{}: {}", problem.label(), counts[problem as usize]));
        }
    }
    out.join("\n")
}
