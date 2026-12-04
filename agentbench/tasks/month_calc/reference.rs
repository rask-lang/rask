// SPDX-License-Identifier: (MIT OR Apache-2.0)
struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

type Calc = Result<i64, String>;

impl Parser<'_> {
    /// Skips spaces and returns the next character, if there is one.
    fn peek(&mut self) -> Option<u8> {
        while self.s.get(self.pos) == Some(&b' ') {
            self.pos += 1;
        }
        self.s.get(self.pos).copied()
    }

    fn unexpected(&mut self) -> String {
        match self.peek() {
            Some(c) => format!("unexpected '{}' at {}", c as char, self.pos + 1),
            None => "unexpected end".to_string(),
        }
    }

    fn expr(&mut self) -> Calc {
        let mut v = self.term()?;
        while let Some(op @ (b'+' | b'-')) = self.peek() {
            self.pos += 1;
            let r = self.term()?;
            v = if op == b'+' { v + r } else { v - r };
        }
        Ok(v)
    }

    fn term(&mut self) -> Calc {
        let mut v = self.unary()?;
        while let Some(op @ (b'*' | b'/' | b'%')) = self.peek() {
            let column = self.pos + 1;
            self.pos += 1;
            let r = self.unary()?;
            v = match op {
                b'*' => v * r,
                _ if r == 0 => return Err(format!("division by zero at {column}")),
                b'/' => v / r,
                _ => v % r,
            };
        }
        Ok(v)
    }

    fn unary(&mut self) -> Calc {
        if self.peek() == Some(b'-') {
            self.pos += 1;
            return Ok(-self.unary()?);
        }
        self.atom()
    }

    fn atom(&mut self) -> Calc {
        match self.peek() {
            None => Err("unexpected end".to_string()),
            Some(b'(') => {
                self.pos += 1;
                let v = self.expr()?;
                if self.peek() != Some(b')') {
                    return Err(self.unexpected());
                }
                self.pos += 1;
                Ok(v)
            }
            Some(c) if c.is_ascii_digit() => {
                let start = self.pos;
                while self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
                let digits = std::str::from_utf8(&self.s[start..self.pos]).unwrap();
                Ok(digits.parse().unwrap())
            }
            Some(_) => Err(self.unexpected()),
        }
    }
}

fn evaluate(line: &str) -> String {
    let mut p = Parser { s: line.as_bytes(), pos: 0 };
    if p.peek().is_none() {
        return "error: empty".to_string();
    }
    let result = p.expr().and_then(|v| match p.peek() {
        Some(_) => Err(p.unexpected()),
        None => Ok(v),
    });
    match result {
        Ok(v) => v.to_string(),
        Err(message) => format!("error: {message}"),
    }
}

fn solve(input: &str) -> String {
    input.split('\n').map(evaluate).collect::<Vec<_>>().join("\n")
}
