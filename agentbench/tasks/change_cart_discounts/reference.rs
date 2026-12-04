// SPDX-License-Identifier: (MIT OR Apache-2.0)

/// One item in the cart; prices are in cents. A deal lives on its line, so it
/// goes when the line does.
struct Line {
    item: String,
    qty: i64,
    price: i64,
    deal: Option<i64>,
}

/// Lines stay in the order the items were first added.
struct Cart {
    lines: Vec<Line>,
    coupon: i64,
}

impl Cart {
    fn new() -> Cart {
        Cart { lines: Vec::new(), coupon: 0 }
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
            None => self.lines.push(Line { item: item.to_string(), qty: n, price, deal: None }),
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

    fn set_deal(&mut self, item: &str, k: i64) -> Result<(), String> {
        if k < 2 {
            return Err(format!("bad deal {k}"));
        }
        let i = self.find(item).ok_or_else(|| format!("unknown {item}"))?;
        self.lines[i].deal = Some(k);
        Ok(())
    }

    fn set_coupon(&mut self, pct: i64) -> Result<(), String> {
        if !(0..=99).contains(&pct) {
            return Err(format!("bad percent {pct}"));
        }
        self.coupon = pct;
        Ok(())
    }

    fn total(&self) -> i64 {
        let sum: i64 = self
            .lines
            .iter()
            .map(|l| (l.qty - l.deal.map_or(0, |k| l.qty / k)) * l.price)
            .sum();
        sum * (100 - self.coupon) / 100
    }

    fn total_text(&self) -> String {
        if self.coupon > 0 {
            format!("total {} ({}% off)", self.total(), self.coupon)
        } else {
            format!("total {}", self.total())
        }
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
            "deal" => result = cart.set_deal(w[1], w[2].parse().unwrap()),
            "coupon" => result = cart.set_coupon(w[1].parse().unwrap()),
            "total" => out.push(cart.total_text()),
            "show" => {
                if cart.lines.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    for l in &cart.lines {
                        match l.deal {
                            Some(k) => out.push(format!("{} x{} @{} (every {k}th free)", l.item, l.qty, l.price)),
                            None => out.push(format!("{} x{} @{}", l.item, l.qty, l.price)),
                        }
                    }
                    out.push(cart.total_text());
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
