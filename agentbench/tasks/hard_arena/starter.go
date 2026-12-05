// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

// A battle on a line. Units close in on the nearest enemy and hit it once it is
// in range; a unit at 0 hp or below falls when the round ends.
type Unit struct {
	name   string
	team   string
	x      int64
	hp     int64
	attack int64
	rng    int64
}

func (u *Unit) alive() bool { return u.hp > 0 }

func (u *Unit) distance(o *Unit) int64 {
	d := u.x - o.x
	if d < 0 {
		return -d
	}
	return d
}

func (u *Unit) describe() string {
	return fmt.Sprintf("%s hp=%d x=%d", u.name, u.hp, u.x)
}

type Battle struct {
	units []Unit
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
		b.units = append(b.units, Unit{name: w[0], team: w[1], x: num(w[2]), hp: num(w[3]), attack: num(w[4]), rng: num(w[5])})
	}
	return b
}

// The index of the living enemy nearest to unit i; the earlier one wins a tie.
func (b *Battle) nearestEnemy(i int) int {
	best := -1
	var bestDistance int64
	for j := range b.units {
		if b.units[j].team == b.units[i].team || !b.units[j].alive() {
			continue
		}
		d := b.units[i].distance(&b.units[j])
		if best < 0 || d < bestDistance {
			best = j
			bestDistance = d
		}
	}
	return best
}

func (b *Battle) act(i int) {
	u := &b.units[i]
	if !u.alive() {
		return
	}
	j := b.nearestEnemy(i)
	if j < 0 {
		return
	}
	e := &b.units[j]
	if u.distance(e) <= u.rng {
		e.hp -= u.attack
	} else if e.x > u.x {
		u.x++
	} else {
		u.x--
	}
}

func (b *Battle) bury() {
	living := b.units[:0]
	for _, u := range b.units {
		if u.alive() {
			living = append(living, u)
		} else {
			b.log = append(b.log, u.name+" falls")
		}
	}
	b.units = living
}

func (b *Battle) round() {
	for i := range b.units {
		b.act(i)
	}
	b.bury()
}

func (b *Battle) status() {
	if len(b.units) == 0 {
		b.log = append(b.log, "(nobody)")
		return
	}
	for i := range b.units {
		b.log = append(b.log, b.units[i].describe())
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
		}
	}
	return strings.Join(b.log, "\n")
}
