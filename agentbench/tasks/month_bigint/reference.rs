// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::cmp::Ordering;

/// A sign and a magnitude. The magnitude holds decimal digits, least
/// significant first, with no leading zeros; zero is empty and never negative.
#[derive(Clone)]
struct Number {
    negative: bool,
    magnitude: Vec<u8>,
}

impl Number {
    fn parse(s: &str) -> Number {
        let negative = s.starts_with('-');
        let digits = s.trim_start_matches('-').trim_start_matches('0');
        let magnitude: Vec<u8> = digits.bytes().rev().map(|b| b - b'0').collect();
        Number { negative: negative && !magnitude.is_empty(), magnitude }
    }

    fn render(&self) -> String {
        if self.magnitude.is_empty() {
            return "0".to_string();
        }
        let sign = if self.negative { "-" } else { "" };
        let digits: String = self.magnitude.iter().rev().map(|d| (b'0' + d) as char).collect();
        format!("{sign}{digits}")
    }

    fn negated(&self) -> Number {
        Number { negative: !self.negative && !self.magnitude.is_empty(), magnitude: self.magnitude.clone() }
    }
}

fn trim(mut m: Vec<u8>) -> Vec<u8> {
    while m.last() == Some(&0) {
        m.pop();
    }
    m
}

fn compare_magnitudes(a: &[u8], b: &[u8]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn add_magnitudes(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut sum = Vec::new();
    let mut carry = 0;
    let mut i = 0;
    while i < a.len() || i < b.len() || carry > 0 {
        let d = carry + a.get(i).copied().unwrap_or(0) + b.get(i).copied().unwrap_or(0);
        sum.push(d % 10);
        carry = d / 10;
        i += 1;
    }
    sum
}

/// a - b, where a >= b.
fn sub_magnitudes(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut diff = Vec::with_capacity(a.len());
    let mut borrow = 0i8;
    for i in 0..a.len() {
        let mut d = a[i] as i8 - borrow - b.get(i).copied().unwrap_or(0) as i8;
        borrow = 0;
        if d < 0 {
            d += 10;
            borrow = 1;
        }
        diff.push(d as u8);
    }
    trim(diff)
}

fn mul_magnitudes(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut cells = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        for (j, &y) in b.iter().enumerate() {
            cells[i + j] += x as u32 * y as u32;
        }
    }
    let mut prod = Vec::with_capacity(cells.len());
    let mut carry = 0;
    for c in cells {
        let c = c + carry;
        prod.push((c % 10) as u8);
        carry = c / 10;
    }
    trim(prod)
}

fn add(a: &Number, b: &Number) -> Number {
    if a.negative == b.negative {
        return Number { negative: a.negative, magnitude: add_magnitudes(&a.magnitude, &b.magnitude) };
    }
    match compare_magnitudes(&a.magnitude, &b.magnitude) {
        Ordering::Equal => Number { negative: false, magnitude: Vec::new() },
        Ordering::Greater => {
            Number { negative: a.negative, magnitude: sub_magnitudes(&a.magnitude, &b.magnitude) }
        }
        Ordering::Less => {
            Number { negative: b.negative, magnitude: sub_magnitudes(&b.magnitude, &a.magnitude) }
        }
    }
}

fn mul(a: &Number, b: &Number) -> Number {
    let magnitude = mul_magnitudes(&a.magnitude, &b.magnitude);
    Number { negative: a.negative != b.negative && !magnitude.is_empty(), magnitude }
}

fn solve(input: &str) -> String {
    input
        .lines()
        .filter_map(|line| {
            let [a, op, b] = line.split_whitespace().collect::<Vec<_>>()[..] else {
                return None;
            };
            let (a, b) = (Number::parse(a), Number::parse(b));
            let result = match op {
                "+" => add(&a, &b),
                "-" => add(&a, &b.negated()),
                _ => mul(&a, &b),
            };
            Some(result.render())
        })
        .collect::<Vec<_>>()
        .join("\n")
}
