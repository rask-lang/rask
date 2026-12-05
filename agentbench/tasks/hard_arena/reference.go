// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

// A battle on a line. Units lock onto an enemy and hit it once it is in range;
// a unit at 0 hp or below falls when the round ends.
type Unit struct {
	name   string
	team   string
	x      int64
	hp     int64
	attack int64
	rng    int64
	thorns int64
	target *Unit
}

func (u *Unit) alive() bool { return u.hp > 0 }

func (u *Unit) distance(o *Unit) int64 {
	d := u.x - o.x
	if d < 0 {
		return -d
	}
	return d
}

type Battle struct {
	units []*Unit
	log   []string
}

func num(s string) int64 {
	n, _ := strconv.ParseInt(s, 10, 64)
	return n
}

func parseBattle(lines []string) *Battle {
	b := &Battle{}
	for _, line := range lines {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		u := &Unit{name: w[0], team: w[1], x: num(w[2]), hp: num(w[3]), attack: num(w[4]), rng: num(w[5])}
		if len(w) > 6 {
			u.thorns = num(w[6])
		}
		b.units = append(b.units, u)
	}
	return b
}

// The living enemy nearest to u; the earlier one wins a tie.
func (b *Battle) nearestEnemy(u *Unit) *Unit {
	var best *Unit
	for _, e := range b.units {
		if e.team == u.team || !e.alive() {
			continue
		}
		if best == nil || u.distance(e) < u.distance(best) {
			best = e
		}
	}
	return best
}

func (b *Battle) act(u *Unit) {
	if !u.alive() {
		return
	}
	if u.target == nil || !u.target.alive() {
		u.target = b.nearestEnemy(u)
	}
	t := u.target
	if t == nil {
		return
	}
	if u.distance(t) <= u.rng {
		t.hp -= u.attack
		if t.thorns > 0 {
			u.hp -= t.thorns
		}
	} else if t.x > u.x {
		u.x++
	} else {
		u.x--
	}
}

func (b *Battle) round() {
	for _, u := range b.units {
		b.act(u)
	}
	living := b.units[:0]
	for _, u := range b.units {
		if u.alive() {
			living = append(living, u)
		} else {
			b.log = append(b.log, u.name+" falls")
		}
	}
	b.units = living
	for _, u := range b.units {
		if u.target != nil && !u.target.alive() {
			u.target = nil
		}
	}
}

func (b *Battle) focus(team, name string) {
	var target *Unit
	for _, u := range b.units {
		if u.name == name {
			target = u
			break
		}
	}
	if target == nil {
		b.log = append(b.log, "error: no unit "+name)
		return
	}
	if target.team == team {
		b.log = append(b.log, fmt.Sprintf("error: %s is on team %s", name, team))
		return
	}
	for _, u := range b.units {
		if u.team == team {
			u.target = target
		}
	}
}

func (b *Battle) status() {
	if len(b.units) == 0 {
		b.log = append(b.log, "(nobody)")
		return
	}
	for _, u := range b.units {
		aim := "-"
		if u.target != nil {
			aim = u.target.name
		}
		b.log = append(b.log, fmt.Sprintf("%s hp=%d x=%d target=%s", u.name, u.hp, u.x, aim))
	}
}

func solve(input string) string {
	var setup, commands []string
	seenDivider := false
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "---" {
			seenDivider = true
		} else if seenDivider {
			commands = append(commands, line)
		} else {
			setup = append(setup, line)
		}
	}
	b := parseBattle(setup)
	for _, command := range commands {
		w := strings.Fields(command)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "tick":
			n := num(w[1])
			for k := int64(0); k < n; k++ {
				b.round()
			}
		case "status":
			b.status()
		case "focus":
			b.focus(w[1], w[2])
		}
	}
	return strings.Join(b.log, "\n")
}
