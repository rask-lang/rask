// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

// Bank accounts driven by commands. After every move, the watch rules are
// checked in the order they were added.

struct Watch {
    account: String,
    below: i64,
}

struct Bank {
    accounts: HashMap<String, i64>,
    watches: Vec<Watch>,
    out: Vec<String>,
}

impl Bank {
    fn check(&mut self) {
        for w in &self.watches {
            let balance = self.accounts[&w.account];
            if balance < w.below {
                self.out.push(format!("alert {} {}", w.account, balance));
            }
        }
    }

    fn open(&mut self, account: &str, amount: i64) {
        if self.accounts.contains_key(account) {
            self.out.push(format!("error: {} exists", account));
            return;
        }
        self.accounts.insert(account.to_string(), amount);
    }

    fn transfer(&mut self, from: &str, to: &str, amount: i64) {
        for name in [from, to] {
            if !self.accounts.contains_key(name) {
                self.out.push(format!("error: no account {}", name));
                return;
            }
        }
        if self.accounts[from] < amount {
            self.out.push(format!("error: insufficient {}", from));
            return;
        }
        *self.accounts.get_mut(from).unwrap() -= amount;
        *self.accounts.get_mut(to).unwrap() += amount;
        self.check();
    }

    fn watch(&mut self, account: &str, below: i64) {
        if !self.accounts.contains_key(account) {
            self.out.push(format!("error: no account {}", account));
            return;
        }
        self.watches.push(Watch { account: account.to_string(), below });
    }

    fn balance(&mut self, account: &str) {
        match self.accounts.get(account) {
            Some(b) => self.out.push(b.to_string()),
            None => self.out.push(format!("error: no account {}", account)),
        }
    }

    fn list(&mut self) {
        let mut names: Vec<&String> = self.accounts.keys().collect();
        if names.is_empty() {
            self.out.push("(none)".to_string());
            return;
        }
        names.sort();
        for name in names {
            self.out.push(format!("{} {}", name, self.accounts[name]));
        }
    }
}

fn solve(input: &str) -> String {
    let mut bank = Bank { accounts: HashMap::new(), watches: Vec::new(), out: Vec::new() };
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        if w.is_empty() {
            continue;
        }
        match w[0] {
            "open" => bank.open(w[1], w[2].parse().unwrap()),
            "move" => bank.transfer(w[1], w[2], w[3].parse().unwrap()),
            "watch" => bank.watch(w[1], w[3].parse().unwrap()),
            "balance" => bank.balance(w[1]),
            "list" => bank.list(),
            _ => {}
        }
    }
    bank.out.join("\n")
}
