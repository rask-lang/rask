// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::BTreeMap;

struct Bank {
    accounts: BTreeMap<String, i64>, // sorted by name, which is what `report` prints
}

impl Bank {
    fn balance_of(&self, name: &str) -> Result<i64, String> {
        self.accounts.get(name).copied().ok_or_else(|| format!("no account {name}"))
    }

    fn open(&mut self, name: &str) -> Result<(), String> {
        if self.accounts.contains_key(name) {
            return Err(format!("{name} already exists"));
        }
        self.accounts.insert(name.to_string(), 0);
        Ok(())
    }

    fn deposit(&mut self, name: &str, amount: i64) -> Result<(), String> {
        self.balance_of(name)?;
        if amount <= 0 {
            return Err("amount must be positive".to_string());
        }
        *self.accounts.get_mut(name).unwrap() += amount;
        Ok(())
    }

    fn withdraw(&mut self, name: &str, amount: i64) -> Result<(), String> {
        let balance = self.balance_of(name)?;
        if amount <= 0 {
            return Err("amount must be positive".to_string());
        }
        if balance < amount {
            return Err(format!("insufficient funds in {name}"));
        }
        *self.accounts.get_mut(name).unwrap() -= amount;
        Ok(())
    }

    fn transfer(&mut self, from: &str, to: &str, amount: i64) -> Result<(), String> {
        let balance = self.balance_of(from)?;
        self.balance_of(to)?;
        if amount <= 0 {
            return Err("amount must be positive".to_string());
        }
        if balance < amount {
            return Err(format!("insufficient funds in {from}"));
        }
        *self.accounts.get_mut(from).unwrap() -= amount;
        *self.accounts.get_mut(to).unwrap() += amount;
        Ok(())
    }
}

fn solve(input: &str) -> String {
    let mut bank = Bank { accounts: BTreeMap::new() };
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = p.first() else {
            continue;
        };
        let amount = |i: usize| p[i].parse::<i64>().unwrap();
        let result = match cmd {
            "open" => bank.open(p[1]),
            "deposit" => bank.deposit(p[1], amount(2)),
            "withdraw" => bank.withdraw(p[1], amount(2)),
            "transfer" => bank.transfer(p[1], p[2], amount(3)),
            "balance" => bank.balance_of(p[1]).map(|b| out.push(format!("{} {b}", p[1]))),
            "report" => {
                out.extend(bank.accounts.iter().map(|(name, b)| format!("{name} {b}")));
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(message) = result {
            out.push(format!("error: {message}"));
        }
    }
    out.join("\n")
}
