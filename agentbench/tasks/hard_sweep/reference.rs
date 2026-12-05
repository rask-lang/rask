// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

// Bank accounts driven by commands. After every move, the rules are checked in
// the order they were added; a sweep is a move too, so it checks them again.

/// A watch rule alerts below `limit`; a sweep rule moves the excess above
/// `limit` to `dest`.
struct Rule {
    account: String,
    limit: i64,
    dest: Option<String>,
}

const MAX_SWEEPS: usize = 20;

/// Too many sweeps in one command.
struct SweepLoop;

struct Bank {
    accounts: HashMap<String, i64>,
    rules: Vec<Rule>,
    out: Vec<String>,
}

impl Bank {
    /// Checks every rule once, in order.
    fn check(&mut self, sweeps: &mut usize, lines: &mut Vec<String>) -> Result<(), SweepLoop> {
        for i in 0..self.rules.len() {
            let rule = &self.rules[i];
            let balance = self.accounts[&rule.account];
            let Some(dest) = rule.dest.clone() else {
                if balance < rule.limit {
                    lines.push(format!("alert {} {}", rule.account, balance));
                }
                continue;
            };
            if balance <= rule.limit {
                continue;
            }
            *sweeps += 1;
            if *sweeps > MAX_SWEEPS {
                return Err(SweepLoop);
            }
            let account = rule.account.clone();
            let excess = balance - rule.limit;
            *self.accounts.get_mut(&account).unwrap() -= excess;
            *self.accounts.get_mut(&dest).unwrap() += excess;
            lines.push(format!("sweep {} {} {}", account, excess, dest));
            self.check(sweeps, lines)?;
        }
        Ok(())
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
        let before = self.accounts.clone();
        *self.accounts.get_mut(from).unwrap() -= amount;
        *self.accounts.get_mut(to).unwrap() += amount;
        let mut lines = Vec::new();
        match self.check(&mut 0, &mut lines) {
            Ok(()) => self.out.extend(lines),
            Err(SweepLoop) => {
                self.accounts = before;
                self.out.push("error: sweep loop".to_string());
            }
        }
    }

    fn watch(&mut self, account: &str, below: i64) {
        if !self.accounts.contains_key(account) {
            self.out.push(format!("error: no account {}", account));
            return;
        }
        self.rules.push(Rule { account: account.to_string(), limit: below, dest: None });
    }

    fn add_sweep(&mut self, account: &str, above: i64, dest: &str) {
        for name in [account, dest] {
            if !self.accounts.contains_key(name) {
                self.out.push(format!("error: no account {}", name));
                return;
            }
        }
        if account == dest {
            self.out.push("error: sweep to self".to_string());
            return;
        }
        self.rules.push(Rule { account: account.to_string(), limit: above, dest: Some(dest.to_string()) });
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
    let mut bank = Bank { accounts: HashMap::new(), rules: Vec::new(), out: Vec::new() };
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        if w.is_empty() {
            continue;
        }
        match w[0] {
            "open" => bank.open(w[1], w[2].parse().unwrap()),
            "move" => bank.transfer(w[1], w[2], w[3].parse().unwrap()),
            "watch" => bank.watch(w[1], w[3].parse().unwrap()),
            "sweep" => bank.add_sweep(w[1], w[3].parse().unwrap(), w[5]),
            "balance" => bank.balance(w[1]),
            "list" => bank.list(),
            _ => {}
        }
    }
    bank.out.join("\n")
}
