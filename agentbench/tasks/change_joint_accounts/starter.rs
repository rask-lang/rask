// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// A member owns an account of their own.
struct Member {
    balance: i64,
}

struct Bank {
    members: HashMap<String, Member>,
}

impl Bank {
    fn new() -> Bank {
        Bank { members: HashMap::new() }
    }

    fn join(&mut self, name: &str) -> Result<(), String> {
        if self.members.contains_key(name) {
            return Err(format!("duplicate {name}"));
        }
        self.members.insert(name.to_string(), Member { balance: 0 });
        Ok(())
    }

    fn deposit(&mut self, name: &str, amount: i64) -> Result<(), String> {
        let m = self.members.get_mut(name).ok_or_else(|| format!("unknown {name}"))?;
        m.balance += amount;
        Ok(())
    }

    fn withdraw(&mut self, name: &str, amount: i64) -> Result<(), String> {
        let m = self.members.get_mut(name).ok_or_else(|| format!("unknown {name}"))?;
        if m.balance < amount {
            return Err("insufficient funds".to_string());
        }
        m.balance -= amount;
        Ok(())
    }

    fn transfer(&mut self, from: &str, to: &str, amount: i64) -> Result<(), String> {
        if !self.members.contains_key(from) {
            return Err(format!("unknown {from}"));
        }
        if !self.members.contains_key(to) {
            return Err(format!("unknown {to}"));
        }
        if self.members[from].balance < amount {
            return Err("insufficient funds".to_string());
        }
        self.members.get_mut(from).unwrap().balance -= amount;
        self.members.get_mut(to).unwrap().balance += amount;
        Ok(())
    }

    fn names(&self) -> Vec<&String> {
        let mut names: Vec<&String> = self.members.keys().collect();
        names.sort();
        names
    }
}

fn solve(input: &str) -> String {
    let mut bank = Bank::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        let mut result: Result<(), String> = Ok(());
        match cmd {
            "join" => result = bank.join(w[1]),
            "deposit" => result = bank.deposit(w[1], w[2].parse().unwrap()),
            "withdraw" => result = bank.withdraw(w[1], w[2].parse().unwrap()),
            "transfer" => result = bank.transfer(w[1], w[2], w[3].parse().unwrap()),
            "balance" => match bank.members.get(w[1]) {
                Some(m) => out.push(format!("{}: {}", w[1], m.balance)),
                None => result = Err(format!("unknown {}", w[1])),
            },
            "report" => {
                let mut total: i64 = 0;
                for name in bank.names() {
                    let balance = bank.members[name].balance;
                    out.push(format!("{name} {balance}"));
                    total += balance;
                }
                out.push(format!("total {total}"));
            }
            _ => {}
        }
        if let Err(e) = result {
            out.push(format!("error: {e}"));
        }
    }
    out.join("\n")
}
