// SPDX-License-Identifier: (MIT OR Apache-2.0)

/// One item in the cart; prices are in cents.
struct Line {
    item: String,
    qty: i64,
    price: i64,
}

/// Lines stay in the order the items were first added.
struct Cart {
    lines: Vec<Line>,
}

impl Cart {
    fn new() -> Cart {
        Cart { lines: Vec::new() }
    }

    fn find(&self, item: &str) -> Option<usize> {
        self.lines.iter().position(|l| l.item == item)
    }

    fn add(&mut self, item: &str, n: i64, price: i64) -> Result<(), String> {
        match self.find(item) {
            Some(i) => {
                let line = &mut self.lines[i];
                if line.price != price {
                    return Err(format!("{item} is priced {}", line.price));
                }
                line.qty += n;
            }
            None => self.lines.push(Line { item: item.to_string(), qty: n, price }),
        }
        Ok(())
    }

    fn remove(&mut self, item: &str, n: i64) -> Result<(), String> {
        let i = self.find(item).ok_or_else(|| format!("unknown {item}"))?;
        let line = &mut self.lines[i];
        if line.qty < n {
            return Err(format!("only {} {item} in cart", line.qty));
        }
        line.qty -= n;
        if line.qty == 0 {
            self.lines.remove(i);
        }
        Ok(())
    }

    fn total(&self) -> i64 {
        self.lines.iter().map(|l| l.qty * l.price).sum()
    }
}

fn solve(input: &str) -> String {
    let mut cart = Cart::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        let mut result: Result<(), String> = Ok(());
        match cmd {
            "add" => result = cart.add(w[1], w[2].parse().unwrap(), w[3].parse().unwrap()),
            "remove" => result = cart.remove(w[1], w[2].parse().unwrap()),
            "total" => out.push(format!("total {}", cart.total())),
            "show" => {
                if cart.lines.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    for l in &cart.lines {
                        out.push(format!("{} x{} @{}", l.item, l.qty, l.price));
                    }
                    out.push(format!("total {}", cart.total()));
                }
            }
            _ => {}
        }
        if let Err(e) = result {
            out.push(format!("error: {e}"));
        }
    }
    out.join("\n")
}
