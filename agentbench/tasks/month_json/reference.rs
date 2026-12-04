// SPDX-License-Identifier: (MIT OR Apache-2.0)
enum Json {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>), // in document order
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while self.s.get(self.pos).is_some_and(|c| b" \t\n\r".contains(c)) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.skip_space();
        if self.s.get(self.pos) == Some(&c) {
            self.pos += 1;
            return true;
        }
        false
    }

    fn eat_literal(&mut self, lit: &str) -> bool {
        if self.s[self.pos..].starts_with(lit.as_bytes()) {
            self.pos += lit.len();
            return true;
        }
        false
    }

    fn value(&mut self) -> Option<Json> {
        self.skip_space();
        match *self.s.get(self.pos)? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(Json::Str),
            b'-' | b'0'..=b'9' => self.number(),
            _ if self.eat_literal("true") => Some(Json::Bool(true)),
            _ if self.eat_literal("false") => Some(Json::Bool(false)),
            _ if self.eat_literal("null") => Some(Json::Null),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.pos;
        if self.s[self.pos] == b'-' {
            self.pos += 1;
        }
        let digits_from = self.pos;
        while self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        let digits = &self.s[digits_from..self.pos];
        if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
            return None;
        }
        let text = String::from_utf8_lossy(&self.s[start..self.pos]).into_owned();
        Some(Json::Number(if text == "-0" { "0".to_string() } else { text }))
    }

    fn string(&mut self) -> Option<String> {
        self.pos += 1; // opening quote
        let mut bytes = Vec::new();
        while let Some(&c) = self.s.get(self.pos) {
            self.pos += 1;
            match c {
                b'"' => return String::from_utf8(bytes).ok(),
                b'\\' => {
                    let escaped = *self.s.get(self.pos)?;
                    if escaped != b'"' && escaped != b'\\' {
                        return None;
                    }
                    bytes.push(escaped);
                    self.pos += 1;
                }
                0..=0x1f => return None,
                _ => bytes.push(c),
            }
        }
        None
    }

    fn array(&mut self) -> Option<Json> {
        self.pos += 1; // [
        let mut items = Vec::new();
        if self.eat(b']') {
            return Some(Json::Array(items));
        }
        loop {
            items.push(self.value()?);
            if self.eat(b']') {
                return Some(Json::Array(items));
            }
            if !self.eat(b',') {
                return None;
            }
        }
    }

    fn object(&mut self) -> Option<Json> {
        self.pos += 1; // {
        let mut members = Vec::new();
        if self.eat(b'}') {
            return Some(Json::Object(members));
        }
        loop {
            self.skip_space();
            if self.s.get(self.pos) != Some(&b'"') {
                return None;
            }
            let key = self.string()?;
            if !self.eat(b':') {
                return None;
            }
            members.push((key, self.value()?));
            if self.eat(b'}') {
                return Some(Json::Object(members));
            }
            if !self.eat(b',') {
                return None;
            }
        }
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn encode(v: &Json) -> String {
    match v {
        Json::Null => "null".to_string(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.clone(),
        Json::Str(s) => quote(s),
        Json::Array(items) => {
            let parts: Vec<String> = items.iter().map(encode).collect();
            format!("[{}]", parts.join(","))
        }
        Json::Object(members) => {
            let parts: Vec<String> =
                members.iter().map(|(k, v)| format!("{}:{}", quote(k), encode(v))).collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

enum Step<'a> {
    Key(&'a str),
    Index(&'a str),
}

/// Every `.key` and `[n]` in the query, in order; anything else is skipped.
fn steps(q: &str) -> Vec<Step<'_>> {
    let b = q.as_bytes();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut steps = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'.' && i + 1 < b.len() && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_') {
            let mut j = i + 1;
            while j < b.len() && is_ident(b[j]) {
                j += 1;
            }
            steps.push(Step::Key(&q[i + 1..j]));
            i = j;
        } else if b[i] == b'[' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && b.get(j) == Some(&b']') {
                steps.push(Step::Index(&q[i + 1..j]));
                i = j + 1;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    steps
}

fn query<'a>(root: &'a Json, q: &str) -> Option<&'a Json> {
    let mut cur = root;
    for step in steps(q) {
        cur = match (step, cur) {
            (Step::Key(key), Json::Object(members)) => {
                &members.iter().find(|(k, _)| k == key)?.1
            }
            (Step::Index(n), Json::Array(items)) => items.get(n.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);

    let doc = lines[..sep].join("\n");
    let mut p = Parser { s: doc.as_bytes(), pos: 0 };
    let root = p.value();
    p.skip_space();
    let Some(root) = root.filter(|_| p.pos == p.s.len()) else {
        return "error: invalid document".to_string();
    };

    lines[sep + 1..]
        .iter()
        .map(|q| q.trim())
        .filter(|q| !q.is_empty())
        .map(|q| match query(&root, q) {
            Some(v) => encode(v),
            None => "not found".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
