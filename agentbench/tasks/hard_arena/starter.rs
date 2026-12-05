// SPDX-License-Identifier: (MIT OR Apache-2.0)

// A battle on a line. Units close in on the nearest enemy and hit it once it is
// in range; a unit at 0 hp or below falls when the round ends.
struct Unit {
    name: String,
    team: String,
    x: i64,
    hp: i64,
    attack: i64,
    range: i64,
}

impl Unit {
    fn alive(&self) -> bool {
        self.hp > 0
    }

    fn distance(&self, other: &Unit) -> i64 {
        (self.x - other.x).abs()
    }

    fn describe(&self) -> String {
        format!("{} hp={} x={}", self.name, self.hp, self.x)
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
            });
        }
        Battle { units, log: Vec::new() }
    }

    /// The index of the living enemy nearest to unit `i`; the earlier one wins a tie.
    fn nearest_enemy(&self, i: usize) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut best_distance = 0;
        for j in 0..self.units.len() {
            if self.units[j].team == self.units[i].team || !self.units[j].alive() {
                continue;
            }
            let d = self.units[i].distance(&self.units[j]);
            if best.is_none() || d < best_distance {
                best = Some(j);
                best_distance = d;
            }
        }
        best
    }

    fn act(&mut self, i: usize) {
        if !self.units[i].alive() {
            return;
        }
        let Some(j) = self.nearest_enemy(i) else { return };
        if self.units[i].distance(&self.units[j]) <= self.units[i].range {
            let attack = self.units[i].attack;
            self.units[j].hp -= attack;
        } else if self.units[j].x > self.units[i].x {
            self.units[i].x += 1;
        } else {
            self.units[i].x -= 1;
        }
    }

    fn bury(&mut self) {
        for unit in &self.units {
            if !unit.alive() {
                self.log.push(format!("{} falls", unit.name));
            }
        }
        self.units.retain(|u| u.alive());
    }

    fn round(&mut self) {
        for i in 0..self.units.len() {
            self.act(i);
        }
        self.bury();
    }

    fn status(&mut self) {
        if self.units.is_empty() {
            self.log.push("(nobody)".to_string());
            return;
        }
        for unit in &self.units {
            self.log.push(unit.describe());
        }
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
            _ => {}
        }
    }
    battle.log.join("\n")
}
