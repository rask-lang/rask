// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// A subscriber is one inbox. Every topic they join holds a clone of the same
/// `Rc`, so a publish through any topic lands in the one place `read` looks.
struct Inbox {
    name: String,
    items: Vec<String>,
}

type Handle = Rc<RefCell<Inbox>>;

struct Broker {
    inboxes: HashMap<String, Handle>,
    topics: HashMap<String, Vec<Handle>>,
}

impl Broker {
    fn new() -> Broker {
        Broker { inboxes: HashMap::new(), topics: HashMap::new() }
    }

    fn position(&self, topic: &str, name: &str) -> Option<usize> {
        self.topics.get(topic)?.iter().position(|h| h.borrow().name == name)
    }

    fn subscribe(&mut self, topic: &str, name: &str) -> Result<(), String> {
        if self.position(topic, name).is_some() {
            return Err(format!("{name} already subscribed to {topic}"));
        }
        let inbox = self
            .inboxes
            .entry(name.to_string())
            .or_insert_with(|| Rc::new(RefCell::new(Inbox { name: name.to_string(), items: Vec::new() })))
            .clone();
        self.topics.entry(topic.to_string()).or_default().push(inbox);
        Ok(())
    }

    fn unsubscribe(&mut self, topic: &str, name: &str) -> Result<(), String> {
        let Some(at) = self.position(topic, name) else {
            return Err(format!("{name} is not subscribed to {topic}"));
        };
        self.topics.get_mut(topic).unwrap().remove(at);
        Ok(())
    }

    fn publish(&mut self, topic: &str, text: &str) -> usize {
        let Some(subs) = self.topics.get(topic) else {
            return 0;
        };
        for inbox in subs {
            inbox.borrow_mut().items.push(format!("{topic}:{text}"));
        }
        subs.len()
    }

    fn read(&mut self, name: &str) -> Result<String, String> {
        let inbox = self.inboxes.get(name).ok_or_else(|| format!("unknown {name}"))?;
        let items = std::mem::take(&mut inbox.borrow_mut().items);
        Ok(if items.is_empty() { "(none)".to_string() } else { items.join(" ") })
    }

    fn subscribers(&self, topic: &str) -> String {
        let names: Vec<String> = match self.topics.get(topic) {
            Some(subs) => subs.iter().map(|h| h.borrow().name.clone()).collect(),
            None => Vec::new(),
        };
        if names.is_empty() { "(none)".to_string() } else { names.join(" ") }
    }
}

fn solve(input: &str) -> String {
    let mut broker = Broker::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        let mut result: Result<(), String> = Ok(());
        match cmd {
            "subscribe" => result = broker.subscribe(w[1], w[2]),
            "unsubscribe" => result = broker.unsubscribe(w[1], w[2]),
            "publish" => out.push(format!("delivered {}", broker.publish(w[1], w[2]))),
            "read" => match broker.read(w[1]) {
                Ok(items) => out.push(items),
                Err(e) => result = Err(e),
            },
            "subscribers" => out.push(broker.subscribers(w[1])),
            _ => {}
        }
        if let Err(e) = result {
            out.push(format!("error: {e}"));
        }
    }
    out.join("\n")
}
