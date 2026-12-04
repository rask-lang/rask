// SPDX-License-Identifier: (MIT OR Apache-2.0)
enum Token {
    Literal(u8),
    AnyRun, // *
    AnyOne, // ?
    Class { ranges: Vec<(u8, u8)>, negate: bool },
}

impl Token {
    fn matches(&self, c: u8) -> bool {
        match self {
            Token::AnyOne => true,
            Token::Literal(l) => *l == c,
            Token::Class { ranges, negate } => {
                ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi) != *negate
            }
            Token::AnyRun => unreachable!("handled by the matcher"),
        }
    }
}

/// Reads a [...] class starting at p[start]. Returns the class and the index
/// after it, or None when the class is never closed.
fn parse_class(p: &[u8], start: usize) -> Option<(Token, usize)> {
    let mut j = start + 1;
    let negate = p.get(j) == Some(&b'!');
    if negate {
        j += 1;
    }
    let mut ranges = Vec::new();
    let mut first = true;
    while j < p.len() && (p[j] != b']' || first) {
        first = false;
        if j + 2 < p.len() && p[j + 1] == b'-' && p[j + 2] != b']' {
            ranges.push((p[j], p[j + 2]));
            j += 3;
        } else {
            ranges.push((p[j], p[j]));
            j += 1;
        }
    }
    if j >= p.len() {
        return None;
    }
    Some((Token::Class { ranges, negate }, j + 1))
}

fn tokenize(p: &[u8]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            b'*' => tokens.push(Token::AnyRun),
            b'?' => tokens.push(Token::AnyOne),
            b'[' => {
                if let Some((class, next)) = parse_class(p, i) {
                    tokens.push(class);
                    i = next;
                    continue;
                }
                tokens.push(Token::Literal(b'['));
            }
            c => tokens.push(Token::Literal(c)),
        }
        i += 1;
    }
    tokens
}

fn matches(tokens: &[Token], s: &[u8]) -> bool {
    // reach[k] says whether the tokens so far can match exactly s[..k].
    let mut reach = vec![false; s.len() + 1];
    reach[0] = true;
    for token in tokens {
        let mut next = vec![false; s.len() + 1];
        if let Token::AnyRun = token {
            let mut seen = false;
            for k in 0..=s.len() {
                seen |= reach[k];
                next[k] = seen;
            }
        } else {
            for k in 0..s.len() {
                if reach[k] && token.matches(s[k]) {
                    next[k + 1] = true;
                }
            }
        }
        reach = next;
    }
    reach[s.len()]
}

fn solve(input: &str) -> String {
    input
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (pattern, text) = line.split_once(' ').unwrap_or((line, ""));
            if matches(&tokenize(pattern.as_bytes()), text.as_bytes()) { "match" } else { "no match" }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
