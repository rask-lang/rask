// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// One name on one topic, with an inbox for that topic.
struct Subscriber {
    name: String,
    inbox: Vec<String>,
}

/// Each topic keeps its own list of subscribers.
struct Broker {
    topics: HashMap<String, Vec<Subscriber>>,
}

impl Broker {
    fn new() -> Broker {
        Broker { topics: HashMap::new() }
    }

    fn position(&self, topic: &str, name: &str) -> Option<usize> {
        self.topics.get(topic)?.iter().position(|s| s.name == name)
    }

    fn subscribe(&mut self, topic: &str, name: &str) -> Result<(), String> {
        if self.position(topic, name).is_some() {
            return Err(format!("{name} already subscribed to {topic}"));
        }
        self.topics
            .entry(topic.to_string())
            .or_default()
            .push(Subscriber { name: name.to_string(), inbox: Vec::new() });
        Ok(())
    }

    fn publish(&mut self, topic: &str, text: &str) -> usize {
        let Some(subs) = self.topics.get_mut(topic) else {
            return 0;
        };
        for s in subs.iter_mut() {
            s.inbox.push(text.to_string());
        }
        subs.len()
    }

    fn read(&mut self, topic: &str, name: &str) -> Result<String, String> {
        let Some(at) = self.position(topic, name) else {
            return Err(format!("{name} is not subscribed to {topic}"));
        };
        let inbox = &mut self.topics.get_mut(topic).unwrap()[at].inbox;
        let items = std::mem::take(inbox);
        Ok(if items.is_empty() { "(none)".to_string() } else { items.join(" ") })
    }

    fn subscribers(&self, topic: &str) -> String {
        let names: Vec<&str> = match self.topics.get(topic) {
            Some(subs) => subs.iter().map(|s| s.name.as_str()).collect(),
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
            "publish" => out.push(format!("delivered {}", broker.publish(w[1], w[2]))),
            "read" => match broker.read(w[1], w[2]) {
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
