// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// An account is shared by every member who holds it. Holders keep clones of
/// one `Rc`, and `Rc::ptr_eq` says whether two members hold the same account.
struct Account {
    balance: i64,
}

type Handle = Rc<RefCell<Account>>;

struct Bank {
    members: HashMap<String, Handle>,
}

impl Bank {
    fn new() -> Bank {
        Bank { members: HashMap::new() }
    }

    fn get(&self, name: &str) -> Result<&Handle, String> {
        self.members.get(name).ok_or_else(|| format!("unknown {name}"))
    }

    fn join(&mut self, name: &str) -> Result<(), String> {
        if self.members.contains_key(name) {
            return Err(format!("duplicate {name}"));
        }
        self.members.insert(name.to_string(), Rc::new(RefCell::new(Account { balance: 0 })));
        Ok(())
    }

    fn deposit(&mut self, name: &str, amount: i64) -> Result<(), String> {
        self.get(name)?.borrow_mut().balance += amount;
        Ok(())
    }

    fn withdraw(&mut self, name: &str, amount: i64) -> Result<(), String> {
        let mut acct = self.get(name)?.borrow_mut();
        if acct.balance < amount {
            return Err("insufficient funds".to_string());
        }
        acct.balance -= amount;
        Ok(())
    }

    fn transfer(&mut self, from: &str, to: &str, amount: i64) -> Result<(), String> {
        let (f, t) = (self.get(from)?, self.get(to)?);
        if f.borrow().balance < amount {
            return Err("insufficient funds".to_string());
        }
        f.borrow_mut().balance -= amount;
        t.borrow_mut().balance += amount;
        Ok(())
    }

    /// `a` and `b` end up holding one account, along with everyone who held either.
    fn share(&mut self, a: &str, b: &str) -> Result<(), String> {
        let keep = self.get(a)?.clone();
        let drop = self.get(b)?.clone();
        if Rc::ptr_eq(&keep, &drop) {
            return Ok(());
        }
        keep.borrow_mut().balance += drop.borrow().balance;
        for handle in self.members.values_mut() {
            if Rc::ptr_eq(handle, &drop) {
                *handle = keep.clone();
            }
        }
        Ok(())
    }

    fn holders(&self, name: &str) -> Vec<&String> {
        let mine = &self.members[name];
        self.names().into_iter().filter(|n| Rc::ptr_eq(&self.members[*n], mine)).collect()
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
            "share" => result = bank.share(w[1], w[2]),
            "balance" => match bank.get(w[1]) {
                Ok(acct) => out.push(format!("{}: {}", w[1], acct.borrow().balance)),
                Err(e) => result = Err(e),
            },
            "holders" => match bank.get(w[1]) {
                Ok(_) => {
                    let names: Vec<&str> = bank.holders(w[1]).into_iter().map(|n| n.as_str()).collect();
                    out.push(names.join(" "));
                }
                Err(e) => result = Err(e),
            },
            "report" => {
                let mut total: i64 = 0;
                let mut counted: Vec<&Handle> = Vec::new();
                for name in bank.names() {
                    let acct = &bank.members[name];
                    let balance = acct.borrow().balance;
                    out.push(format!("{name} {balance}"));
                    if !counted.iter().any(|c| Rc::ptr_eq(c, acct)) {
                        counted.push(acct);
                        total += balance;
                    }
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
