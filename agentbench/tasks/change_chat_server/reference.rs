// SPDX-License-Identifier: (MIT OR Apache-2.0)
// A chat server over simulated connections. Each input line is one client's
// connection: `<user>: <command>; <command>; ...`. Every command arrives
// through `receive`, which waits as a network read would, and then changes
// the server's rooms and users.
//
// Every connection gets its own thread, so all their waits overlap. The
// server sits behind one mutex, taken only to apply a command that has
// already arrived, never across a wait.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

#[derive(Default)]
struct Room {
    members: BTreeSet<String>,
    messages: i64,
    words: i64,
}

#[derive(Default)]
struct User {
    said: i64,
    rejected: i64,
    likes: i64,
}

#[derive(Default)]
struct Server {
    rooms: BTreeMap<String, Room>,
    users: BTreeMap<String, User>,
}

struct Connection {
    user: String,
    commands: Vec<String>,
}

// Stands in for reading one request off the network: about 40ms each.
fn receive(command: &str) -> String {
    thread::sleep(Duration::from_millis(40));
    command.to_string()
}

fn parse(input: &str) -> Vec<Connection> {
    let mut out = Vec::new();
    for line in input.split('\n') {
        let halves: Vec<&str> = line.split(':').collect();
        if halves.len() != 2 {
            continue;
        }
        let commands = halves[1]
            .split(';')
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        out.push(Connection { user: halves[0].trim().to_string(), commands });
    }
    out
}

impl Server {
    // The user's record, made on first sight.
    fn user(&mut self, name: &str) -> &mut User {
        self.users.entry(name.to_string()).or_default()
    }

    fn handle(&mut self, name: &str, command: &str) {
        self.user(name);
        let w: Vec<&str> = command.split_whitespace().collect();
        if w.len() < 2 {
            self.user(name).rejected += 1;
            return;
        }
        let target = w[1];
        match w[0] {
            "join" => {
                self.rooms.entry(target.to_string()).or_default().members.insert(name.to_string());
            }
            "leave" => {
                if let Some(room) = self.rooms.get_mut(target) {
                    room.members.remove(name);
                }
            }
            "say" => match self.rooms.get_mut(target) {
                Some(room) if room.members.contains(name) => {
                    room.messages += 1;
                    room.words += (w.len() - 2) as i64;
                    self.user(name).said += 1;
                }
                _ => self.user(name).rejected += 1,
            },
            "like" => {
                if target == name {
                    self.user(name).rejected += 1;
                } else {
                    self.user(target).likes += 1;
                }
            }
            _ => self.user(name).rejected += 1,
        }
    }

    fn report(&self) -> String {
        let mut lines = vec!["rooms".to_string()];
        for (r, room) in &self.rooms {
            lines.push(format!("{} members={} messages={} words={}",
                               r, room.members.len(), room.messages, room.words));
        }
        lines.push("users".to_string());
        for (u, user) in &self.users {
            lines.push(format!("{} said={} rejected={} likes={}",
                               u, user.said, user.rejected, user.likes));
        }
        lines.join("\n")
    }
}

fn serve(server: &Mutex<Server>, conn: Connection) {
    for c in &conn.commands {
        let command = receive(c);
        server.lock().unwrap().handle(&conn.user, &command);
    }
}

fn solve(input: &str) -> String {
    let server = Mutex::new(Server::default());
    thread::scope(|scope| {
        for conn in parse(input) {
            let server = &server;
            scope.spawn(move || serve(server, conn));
        }
    });
    let report = server.lock().unwrap().report();
    report
}
