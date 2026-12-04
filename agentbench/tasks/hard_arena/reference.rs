// SPDX-License-Identifier: (MIT OR Apache-2.0)

// A battle on a line. Units lock onto an enemy and hit it once it is in range;
// a unit at 0 hp or below falls when the round ends.
//
// Units are kept by index and never removed, so a target index stays valid;
// a fallen unit is marked gone instead.
struct Unit {
    name: String,
    team: String,
    x: i64,
    hp: i64,
    attack: i64,
    range: i64,
    thorns: i64,
    target: Option<usize>,
    gone: bool,
}

impl Unit {
    fn alive(&self) -> bool {
        !self.gone && self.hp > 0
    }
}

struct Battle {
    units: Vec<Unit>,
    log: Vec<String>,
}

impl Battle {
    fn parse(lines: &[&str]) -> Battle {
        let mut units = Vec::new();
        for line in lines {
            let w: Vec<&str> = line.split_whitespace().collect();
            if w.is_empty() {
                continue;
            }
            units.push(Unit {
                name: w[0].to_string(),
                team: w[1].to_string(),
                x: w[2].parse().unwrap(),
                hp: w[3].parse().unwrap(),
                attack: w[4].parse().unwrap(),
                range: w[5].parse().unwrap(),
                thorns: if w.len() > 6 { w[6].parse().unwrap() } else { 0 },
                target: None,
                gone: false,
            });
        }
        Battle { units, log: Vec::new() }
    }

    fn distance(&self, a: usize, b: usize) -> i64 {
        (self.units[a].x - self.units[b].x).abs()
    }

    /// The living enemy nearest to unit `i`; the earlier one wins a tie.
    fn nearest_enemy(&self, i: usize) -> Option<usize> {
        let mut best: Option<usize> = None;
        for j in 0..self.units.len() {
            if self.units[j].team == self.units[i].team || !self.units[j].alive() {
                continue;
            }
            if best.map_or(true, |b| self.distance(i, j) < self.distance(i, b)) {
                best = Some(j);
            }
        }
        best
    }

    fn act(&mut self, i: usize) {
        if !self.units[i].alive() {
            return;
        }
        let keep = self.units[i].target.is_some_and(|t| self.units[t].alive());
        if !keep {
            self.units[i].target = self.nearest_enemy(i);
        }
        let Some(t) = self.units[i].target else { return };
        if self.distance(i, t) <= self.units[i].range {
            let attack = self.units[i].attack;
            self.units[t].hp -= attack;
            let thorns = self.units[t].thorns;
            if thorns > 0 {
                self.units[i].hp -= thorns;
            }
        } else if self.units[t].x > self.units[i].x {
            self.units[i].x += 1;
        } else {
            self.units[i].x -= 1;
        }
    }

    fn round(&mut self) {
        for i in 0..self.units.len() {
            self.act(i);
        }
        for i in 0..self.units.len() {
            if !self.units[i].gone && self.units[i].hp <= 0 {
                self.units[i].gone = true;
                self.log.push(format!("{} falls", self.units[i].name));
            }
        }
        for i in 0..self.units.len() {
            if let Some(t) = self.units[i].target {
                if self.units[t].gone {
                    self.units[i].target = None;
                }
            }
        }
    }

    fn focus(&mut self, team: &str, name: &str) {
        let Some(t) = (0..self.units.len()).find(|&j| self.units[j].alive() && self.units[j].name == name) else {
            self.log.push(format!("error: no unit {}", name));
            return;
        };
        if self.units[t].team == team {
            self.log.push(format!("error: {} is on team {}", name, team));
            return;
        }
        for u in self.units.iter_mut() {
            if u.alive() && u.team == team {
                u.target = Some(t);
            }
        }
    }

    fn status(&mut self) {
        let mut lines = Vec::new();
        for u in self.units.iter().filter(|u| u.alive()) {
            let aim = u.target.map_or("-".to_string(), |t| self.units[t].name.clone());
            lines.push(format!("{} hp={} x={} target={}", u.name, u.hp, u.x, aim));
        }
        if lines.is_empty() {
            lines.push("(nobody)".to_string());
        }
        self.log.extend(lines);
    }
}

fn solve(input: &str) -> String {
    let mut setup = Vec::new();
    let mut commands = Vec::new();
    let mut seen_divider = false;
    for line in input.lines() {
        if line.trim() == "---" {
            seen_divider = true;
        } else if seen_divider {
            commands.push(line);
        } else {
            setup.push(line);
        }
    }
    let mut battle = Battle::parse(&setup);
    for command in commands {
        let w: Vec<&str> = command.split_whitespace().collect();
        if w.is_empty() {
            continue;
        }
        match w[0] {
            "tick" => {
                let n: i64 = w[1].parse().unwrap();
                for _ in 0..n {
                    battle.round();
                }
            }
            "status" => battle.status(),
            "focus" => battle.focus(w[1], w[2]),
            _ => {}
        }
    }
    battle.log.join("\n")
}
