# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Hard change tasks: a working program of a few hundred lines and a change that
reaches into state held across calls, shared between owners, or touched from
threads. These are where a borrow checker is supposed to cost something, so the
starters are written the way a person would write them before the change, not
shaped to make the change easy.

The Python solutions here are the oracle for the expected outputs."""
from common import write, cases, lines, sections
import random, re

def pick(r, xs): return xs[r.randrange(len(xs))]

# ---------------------------------------------------------------- arena
def arena(inp):
    head, cmds = sections(inp)
    units = []
    for line in head:
        p = line.split()
        if not p: continue
        units.append(dict(name=p[0], team=p[1], x=int(p[2]), hp=int(p[3]), atk=int(p[4]),
                          rng=int(p[5]), thorns=int(p[6]) if len(p) > 6 else 0, target=None))
    out = []
    def alive(u): return u["hp"] > 0
    def nearest(u):
        best = None
        for e in units:
            if e["team"] == u["team"] or not alive(e): continue
            if best is None or abs(e["x"] - u["x"]) < abs(best["x"] - u["x"]): best = e
        return best
    def tick():
        for u in list(units):
            if not alive(u): continue
            t = u["target"]
            if t is None or not alive(t):
                t = nearest(u); u["target"] = t
            if t is None: continue
            d = t["x"] - u["x"]
            if abs(d) <= u["rng"]:
                t["hp"] -= u["atk"]
                if t["thorns"] > 0: u["hp"] -= t["thorns"]
            else:
                u["x"] += 1 if d > 0 else -1
        fallen = [u for u in units if not alive(u)]
        for u in fallen: out.append(f"{u['name']} falls")
        units[:] = [u for u in units if alive(u)]
        for u in units:
            if u["target"] is not None and not alive(u["target"]): u["target"] = None
    for line in cmds:
        p = line.split()
        if not p: continue
        if p[0] == "tick":
            for _ in range(int(p[1])): tick()
        elif p[0] == "status":
            if not units: out.append("(nobody)")
            for u in units:
                t = u["target"]["name"] if u["target"] is not None else "-"
                out.append(f"{u['name']} hp={u['hp']} x={u['x']} target={t}")
        elif p[0] == "focus":
            team, name = p[1], p[2]
            e = next((u for u in units if u["name"] == name), None)
            if e is None: out.append(f"error: no unit {name}")
            elif e["team"] == team: out.append(f"error: {name} is on team {team}")
            else:
                for u in units:
                    if u["team"] == team: u["target"] = e
    return "\n".join(out)

def arena_random(seed, n_units, n_cmds, thorny=0.3):
    r = random.Random(seed)
    names = ["ash", "bly", "cor", "dax", "eve", "fen", "gil", "hal", "ivo", "jet", "kai", "lux",
             "mo", "nix", "oro", "pim"]
    r.shuffle(names)
    head, teams = [], {}
    for i in range(n_units):
        team = "red" if i % 2 == 0 else "blue"
        if r.random() < 0.2: team = pick(r, ["red", "blue"])
        teams[names[i]] = team
        f = [names[i], team, str(r.randrange(-12, 13)), str(r.randrange(6, 30)),
             str(r.randrange(1, 7)), str(r.randrange(1, 4))]
        if r.random() < thorny: f.append(str(r.randrange(1, 4)))
        head.append(" ".join(f))
    cmds = []
    for _ in range(n_cmds):
        x = r.random()
        if x < 0.5: cmds.append(f"tick {r.randrange(1, 4)}")
        elif x < 0.8: cmds.append("status")
        else:
            nm = pick(r, names[:n_units] + ["zed"])
            cmds.append(f"focus {pick(r, ['red', 'blue'])} {nm}")
    cmds.append("status")
    return "\n".join(head + ["---"] + cmds) + "\n"

write("hard_arena", "Lock targets in an arena battle", "month", ["state", "edit", "structs"], """
The program below runs a battle on a line. Before the `---` line, each line is a
unit: `<name> <team> <x> <hp> <attack> <range>`. After it come commands: `tick
<n>` runs n rounds, and `status` prints every living unit in input order.

In a round, each living unit in input order finds the nearest living enemy (a
unit on another team; on equal distance, the one earlier in the input). If that
enemy is within range (distance at most `range`) the unit hits it, taking
`attack` off its hp; otherwise the unit steps one toward it. A unit whose hp drops
to 0 or below stops acting at once. When the round ends, every such unit, in
input order, prints `<name> falls` and leaves the battle.

Make three changes.

1. Targets stick. A unit keeps the enemy it last chose for as long as that enemy
   is alive (hp above 0), even when another enemy comes nearer. Only when it has
   no target, or its target is no longer alive, does it choose the nearest
   living enemy, which becomes its target. A target that falls is forgotten.

2. Thorns. A unit line may carry a seventh number, `thorns` (0 when absent).
   Whenever a unit hits an enemy whose thorns is above 0, the attacker loses that
   many hp, also when the hit drops the enemy. An attacker that drops to 0 or
   below this way stops acting and falls at the end of the round like any other.

3. A new command `focus <team> <name>` makes every living unit on `<team>` take
   the unit `<name>` as its target. If no living unit has that name, print
   `error: no unit <name>`; if it is on `<team>` itself, print `error: <name> is
   on team <team>`. Either way nothing changes.

`status` now prints `<name> hp=<hp> x=<x> target=<target>`, with `-` when the
unit has no target. Once nobody is left it prints `(nobody)`.

Everything else behaves as before.
""", cases(arena, [
    "ash red 0 10 3 1\nbly blue 5 10 2 1\ncor blue -6 10 2 1\n---\ntick 2\nstatus\ntick 3\nstatus\n",
    "ash red 0 6 2 2 3\nbly blue 2 9 4 2\n---\ntick 1\nstatus\ntick 1\nstatus\n",
    "ash red 0 20 2 1\nbly blue 3 8 2 1\ncor blue 9 8 2 1\n---\nfocus red cor\ntick 4\nstatus\nfocus red bly\nfocus blue cor\nfocus red zed\n",
]), cases(arena, [
    "ash red 0 5 1 1\n---\ntick 3\nstatus\n",
    "ash red 0 3 5 1 2\nbly blue 1 3 5 1 2\n---\ntick 1\nstatus\n",
    "ash red 0 4 9 1\nbly blue 1 4 9 1\ncor blue 1 9 1 1\n---\ntick 1\nstatus\ntick 1\nstatus\ntick 5\nstatus\n",
    "ash red 0 30 1 1\nbly blue 4 30 1 1\ncor blue -2 30 1 1\n---\ntick 2\nstatus\ntick 3\nstatus\n",
    "ash red 0 30 1 3\nbly blue 2 2 1 1\ncor blue 3 30 1 1 2\n---\ntick 1\nstatus\ntick 1\nstatus\n",
    "ash red 0 10 2 1\nbly blue 6 10 2 1\n---\nfocus blue ash\nstatus\nfocus red ash\nfocus blue bly\ntick 2\nstatus\n",
    arena_random(1, 6, 12), arena_random(2, 8, 16), arena_random(3, 10, 20),
    arena_random(4, 12, 24, thorny=0.6), arena_random(5, 16, 30), arena_random(6, 9, 18, thorny=0.0),
]))

# ---------------------------------------------------------------- sheet
CELL = re.compile(r"^[A-Z][1-9][0-9]?$")

def sheet(inp):
    cells = {}            # cell -> ("lit", n) | ("f", expr, refs)
    values = {}
    readers = {}          # cell -> set of formula cells that read it
    evals = [0]
    out = []
    def terms(expr):
        return re.findall(r"[+-]?[^+-]+", expr)
    def refs_of(expr):
        return [t.lstrip("+-") for t in terms(expr) if not t.lstrip("+-").isdigit()]
    def evaluate(c):
        _, expr, _ = cells[c]
        evals[0] += 1
        total = 0
        for t in terms(expr):
            sign = -1 if t.startswith("-") else 1
            body = t.lstrip("+-")
            total += sign * (int(body) if body.isdigit() else values.get(body, 0))
        values[c] = total
    def reaches(start, goal):
        # Does `start` read `goal`, directly or through other formulas?
        seen, stack = set(), [start]
        while stack:
            c = stack.pop()
            if c == goal: return True
            if c in seen: continue
            seen.add(c)
            if c in cells and cells[c][0] == "f": stack.extend(cells[c][2])
        return False
    def dependents(c):
        seen, stack = set(), [c]
        while stack:
            for d in readers.get(stack.pop(), ()):
                if d not in seen: seen.add(d); stack.append(d)
        return seen
    def order(cs):
        # Each cell after every cell in `cs` it reads.
        done, res = set(), []
        def visit(c):
            if c in done: return
            done.add(c)
            for r in cells[c][2]:
                if r in cs: visit(r)
            res.append(c)
        for c in sorted(cs, key=key): visit(c)
        return res
    def key(c): return (c[0], int(c[1:]))
    def unlink(c):
        if c in cells and cells[c][0] == "f":
            for r in cells[c][2]: readers[r].discard(c)
    def recompute(c):
        todo = dependents(c)
        if c in cells and cells[c][0] == "f": todo.add(c)
        for d in order(todo): evaluate(d)
    def show_val(c):
        return values.get(c, 0)
    for line in lines(inp):
        p = line.split()
        if not p: continue
        if p[0] == "set":
            c, v = p[1], p[2]
            if v.startswith("="):
                expr = v[1:]
                rs = refs_of(expr)
                if any(reaches(r, c) for r in rs):
                    out.append(f"error: cycle at {c}"); continue
                unlink(c)
                cells[c] = ("f", expr, rs)
                for r in rs: readers.setdefault(r, set()).add(c)
            else:
                unlink(c)
                cells[c] = ("lit", int(v)); values[c] = int(v)
            recompute(c)
        elif p[0] == "clear":
            c = p[1]
            if c in cells:
                unlink(c); del cells[c]; values.pop(c, None)
                recompute(c)
        elif p[0] == "get":
            out.append(str(show_val(p[1])))
        elif p[0] == "show":
            if not cells: out.append("(empty)")
            for c in sorted(cells, key=key):
                if cells[c][0] == "f": out.append(f"{c} = {show_val(c)} ({cells[c][1]})")
                else: out.append(f"{c} = {show_val(c)}")
        elif p[0] == "deps":
            ds = sorted(dependents(p[1]), key=key)
            out.append(" ".join(ds) if ds else "(none)")
        elif p[0] == "evals":
            out.append(str(evals[0]))
    return "\n".join(out)

def sheet_random(seed, n, cyc=0.15):
    r = random.Random(seed)
    names = [f"{c}{i}" for c in "ABCD" for i in range(1, 6)]
    ops = []
    for _ in range(n):
        x = r.random()
        c = pick(r, names)
        if x < 0.25: ops.append(f"set {c} {r.randrange(-20, 50)}")
        elif x < 0.55:
            k = r.randrange(1, 4)
            parts = [pick(r, names) if r.random() < 0.75 else str(r.randrange(0, 10)) for _ in range(k)]
            if r.random() < cyc: parts[0] = c
            expr = parts[0] + "".join(pick(r, "+-") + t for t in parts[1:])
            ops.append(f"set {c} ={expr}")
        elif x < 0.62: ops.append(f"clear {c}")
        elif x < 0.75: ops.append(f"get {c}")
        elif x < 0.85: ops.append(f"deps {c}")
        elif x < 0.93: ops.append("evals")
        else: ops.append("show")
    ops += ["show", "evals"]
    return "\n".join(ops) + "\n"

write("hard_sheet", "Cache spreadsheet values and catch cycles", "month", ["state", "graphs", "edit"], """
The program below is a small spreadsheet driven by commands, one per line. A
cell is a letter and a number from 1 to 99 (`A1`, `C12`).

- `set <cell> <value>`: `<value>` is an integer, or `=` and a formula: cells and
  non-negative integers joined by `+` and `-` with no spaces (`=A1+B2-3`). An
  empty cell reads as 0.
- `clear <cell>` empties the cell.
- `get <cell>` prints its value.
- `show` prints every non-empty cell in column then row order (`A2` before
  `A10` before `B1`): `<cell> = <value>`, plus ` (<formula>)` for a formula,
  without the `=`. With no cells it prints `(empty)`.

Today a formula is worked out from scratch every time something reads it, and
an input that makes a formula read itself, directly or through other formulas,
never ends. Make three changes.

1. Cycles. A `set` that would make a cell read itself, directly or through
   other formulas, prints `error: cycle at <cell>` and leaves the cell as it
   was.

2. Cached values. A formula is worked out when it is set and when something it
   reads changes, and `get` and `show` read the stored value. After a `set` or
   a `clear` of a cell, that cell (when it now holds a formula) and every
   formula that reads it, directly or through other formulas, is worked out
   again exactly once, each one after every cell it reads is up to date.
   Nothing else is. A new command `evals` prints how many times any formula
   has been worked out since the start. `set` with a plain integer, `clear`, a
   rejected `set` and `clear` of an empty cell work out no formula themselves.

3. A new command `deps <cell>` prints every cell whose formula reads `<cell>`,
   directly or through other formulas, in `show` order, separated by single
   spaces, or `(none)` when there are none. `<cell>` may be empty.

Everything else behaves as before.
""", cases(sheet, [
    "set A1 5\nset B1 =A1+3\nset C1 =B1+B1-A1\nget C1\nevals\nset A1 10\nget C1\nevals\nshow\n",
    "set A1 =B1+1\nset B1 =C1\nset C1 =A1\nset C1 7\nget A1\ndeps C1\ndeps A1\nevals\n",
    "set A1 2\nset A2 =A1+A1\nset A3 =A2+A1\nclear A1\nshow\nevals\nset A1 =A3\nset A1 1\nshow\nevals\n",
]), cases(sheet, [
    "show\nevals\ndeps A1\nget Z9\n",
    "set A1 =A1\nset A1 =1+A1\nshow\nevals\n",
    "set B1 =A1\nset C1 =A1+B1\nset D1 =C1+B1+A1\nset A1 1\nevals\nget D1\nset A1 2\nevals\nget D1\n",
    "set A1 =3\nset A2 =A1-10\nset A10 =A2+A2\nshow\nevals\nclear A2\nshow\nevals\nclear A2\nevals\n",
    "set A1 1\nset B1 =A1\nset B1 =2\nset A1 9\nevals\ndeps A1\nshow\n",
    "set A1 =B1\nset B1 =A1+1\nset B1 =C1\nset C1 4\nget A1\nevals\nset C1 =A1\nget C1\ndeps B1\n",
    sheet_random(1, 30), sheet_random(2, 40), sheet_random(3, 50), sheet_random(4, 60, cyc=0.3),
    sheet_random(5, 80), sheet_random(6, 100),
]))

# ---------------------------------------------------------------- sweep
def sweep(inp):
    accts, rules, out = {}, [], []
    class Loop(Exception): pass
    def check(state):
        for rule in rules:
            if rule[0] == "watch":
                _, a, n = rule
                if accts[a] < n: state["out"].append(f"alert {a} {accts[a]}")
            else:
                _, a, n, dest = rule
                if accts[a] > n:
                    amt = accts[a] - n
                    state["sweeps"] += 1
                    if state["sweeps"] > 20: raise Loop()
                    accts[a] -= amt; accts[dest] += amt
                    state["out"].append(f"sweep {a} {amt} {dest}")
                    check(state)
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        if c == "open":
            if p[1] in accts: out.append(f"error: {p[1]} exists")
            else: accts[p[1]] = int(p[2])
        elif c == "move":
            a, b, amt = p[1], p[2], int(p[3])
            missing = next((x for x in (a, b) if x not in accts), None)
            if missing: out.append(f"error: no account {missing}"); continue
            if accts[a] < amt: out.append(f"error: insufficient {a}"); continue
            saved = dict(accts)
            accts[a] -= amt; accts[b] += amt
            state = {"sweeps": 0, "out": []}
            try:
                check(state); out.extend(state["out"])
            except Loop:
                accts.clear(); accts.update(saved); out.append("error: sweep loop")
        elif c == "watch":
            if p[1] not in accts: out.append(f"error: no account {p[1]}")
            else: rules.append(("watch", p[1], int(p[3])))
        elif c == "sweep":
            a, n, dest = p[1], int(p[3]), p[5]
            missing = next((x for x in (a, dest) if x not in accts), None)
            if missing: out.append(f"error: no account {missing}")
            elif a == dest: out.append("error: sweep to self")
            else: rules.append(("sweep", a, n, dest))
        elif c == "balance":
            out.append(str(accts[p[1]]) if p[1] in accts else f"error: no account {p[1]}")
        elif c == "list":
            if not accts: out.append("(none)")
            for a in sorted(accts): out.append(f"{a} {accts[a]}")
    return "\n".join(out)

def sweep_random(seed, n, loops=True):
    r = random.Random(seed)
    names = ["ops", "pay", "res", "tax", "fun", "sav"]
    ops = [f"open {a} {r.randrange(0, 200)}" for a in names[:4]]
    for _ in range(n):
        x = r.random()
        a, b = pick(r, names), pick(r, names)
        if x < 0.45: ops.append(f"move {a} {b} {r.randrange(1, 120)}")
        elif x < 0.55: ops.append(f"watch {a} below {r.randrange(0, 100)}")
        elif x < 0.67 and (loops or r.random() < 0.5): ops.append(f"sweep {a} above {r.randrange(0, 150)} to {b}")
        elif x < 0.72: ops.append(f"open {a} {r.randrange(0, 200)}")
        elif x < 0.85: ops.append(f"balance {a}")
        else: ops.append("list")
    ops.append("list")
    return "\n".join(ops) + "\n"

write("hard_sweep", "Sweep rules that move money", "month", ["state", "sharing", "edit"], """
The program below keeps bank accounts, driven by commands, one per line.

- `open <account> <amount>` opens an account (`error: <account> exists` if it
  already does).
- `move <from> <to> <amount>` moves money. It prints `error: no account <name>`
  for the first of the two that doesn't exist, or `error: insufficient <from>`
  when `<from>` holds less than `<amount>`, and then does nothing.
- `watch <account> below <n>` adds a rule.
- `balance <account>` prints the balance, `list` prints `<account> <balance>`
  for every account in name order, or `(none)`.

After every move that succeeds, the rules are checked in the order they were
added: a watch rule whose account now holds less than `n` prints `alert
<account> <balance>`.

Add a second kind of rule, `sweep <account> above <n> to <dest>`. It prints
`error: no account <name>` for the first of the two that doesn't exist, or
`error: sweep to self` when they are the same, and is then not added.

When a sweep rule is checked and its account holds more than `n`, it moves the
excess (balance minus `n`) to `<dest>` and prints `sweep <account> <excess>
<dest>`. That move is a successful move like any other: the rules are checked
again, from the first, and that whole check finishes before the check that fired
the sweep goes on to its next rule. Every rule is checked against the balances
at the moment its turn comes.

Sweeps can chase each other forever. If one command causes more than 20 sweeps,
it is a loop: the command then has no effect at all, every balance stays as it
was before it, and its only output is `error: sweep loop`.

Everything else behaves as before.
""", cases(sweep, [
    "open ops 100\nopen sav 0\nsweep ops above 50 to sav\nmove sav ops 0\nmove ops sav 10\nlist\nopen ops 3\n",
    "open a 10\nopen b 0\nopen c 0\nsweep a above 5 to b\nsweep b above 1 to c\nwatch c below 100\nmove c a 0\nlist\n",
    "open a 10\nopen b 10\nsweep a above 0 to b\nsweep b above 0 to a\nmove a b 1\nlist\nsweep a above 0 to a\nsweep a above 0 to zed\n",
]), cases(sweep, [
    "list\nmove a b 1\nbalance a\n",
    "open a 5\nopen b 0\nmove a b 6\nmove a zed 1\nmove zed a 1\nmove a b 5\nlist\n",
    "open a 30\nopen b 0\nwatch a below 25\nsweep a above 20 to b\nwatch a below 25\nmove b a 0\nlist\n",
    "open a 0\nopen b 0\nopen c 0\nsweep a above 0 to b\nsweep b above 0 to c\nsweep c above 0 to a\nwatch a below 1\nmove a b 0\nopen d 5\nmove d a 5\nlist\n",
    "open a 100\nopen b 0\nopen c 0\nsweep a above 10 to b\nsweep a above 5 to c\nsweep b above 50 to c\nmove a b 0\nlist\nmove c a 100\nlist\n",
    "open a 25\nopen b 0\nsweep a above 20 to b\nsweep b above 1 to a\nmove b a 0\nlist\nmove a b 1\nlist\n",
    sweep_random(1, 30), sweep_random(2, 40), sweep_random(3, 50, loops=False),
    sweep_random(4, 60), sweep_random(5, 80), sweep_random(6, 100, loops=False),
]))

# ---------------------------------------------------------------- views
def views(inp):
    text = [""]
    pos = {"main": 0}
    active = ["main"]
    history = []   # (kind, at, s, view, view_pos_before)
    out = []
    def shift_insert(at, k, skip):
        for v in pos:
            if v != skip and pos[v] > at: pos[v] += k
    def shift_delete(a, b, skip):
        for v in pos:
            if v == skip: continue
            if a < pos[v] <= b: pos[v] = a
            elif pos[v] > b: pos[v] -= b - a
    for line in lines(inp):
        cmd, _, rest = line.partition(" ")
        v = active[0]
        if cmd == "type":
            at = pos[v]
            history.append(("ins", at, rest, v, at))
            text[0] = text[0][:at] + rest + text[0][at:]
            pos[v] = at + len(rest)
            shift_insert(at, len(rest), v)
        elif cmd == "back":
            n = min(int(rest), pos[v])
            if n == 0: continue
            b = pos[v]; a = b - n
            history.append(("del", a, text[0][a:b], v, b))
            text[0] = text[0][:a] + text[0][b:]
            pos[v] = a
            shift_delete(a, b, v)
        elif cmd == "left": pos[v] = max(0, pos[v] - int(rest))
        elif cmd == "right": pos[v] = min(len(text[0]), pos[v] + int(rest))
        elif cmd == "home": pos[v] = 0
        elif cmd == "end": pos[v] = len(text[0])
        elif cmd == "show":
            out.append(text[0][:pos[v]] + "|" + text[0][pos[v]:])
        elif cmd == "open":
            if rest in pos: out.append(f"error: view {rest} exists")
            else: pos[rest] = 0
        elif cmd == "use":
            if rest not in pos: out.append(f"error: no view {rest}")
            else: active[0] = rest
        elif cmd == "close":
            if rest not in pos: out.append(f"error: no view {rest}")
            elif rest == v: out.append(f"error: {rest} is active")
            else: del pos[rest]
        elif cmd == "views":
            for name in sorted(pos):
                out.append(f"{name} {pos[name]}" + (" *" if name == v else ""))
        elif cmd == "undo":
            if not history: out.append("error: nothing to undo"); continue
            kind, at, s, who, before = history.pop()
            skip = who if who in pos else None
            if kind == "ins":
                text[0] = text[0][:at] + text[0][at + len(s):]
                shift_delete(at, at + len(s), skip)
            else:
                text[0] = text[0][:at] + s + text[0][at:]
                shift_insert(at, len(s), skip)
            if skip is not None: pos[skip] = before
    return "\n".join(out)

def views_random(seed, n):
    r = random.Random(seed)
    words = ["ab", "cde", "x", "f g", " hi", "rust", "k", "mno"]
    names = ["main", "left", "right", "top"]
    ops = []
    for _ in range(n):
        x = r.random()
        if x < 0.22: ops.append(f"type {pick(r, words)}")
        elif x < 0.32: ops.append(f"back {r.randrange(0, 4)}")
        elif x < 0.40: ops.append(f"{pick(r, ['left', 'right'])} {r.randrange(0, 5)}")
        elif x < 0.44: ops.append(pick(r, ["home", "end"]))
        elif x < 0.52: ops.append(f"open {pick(r, names)}")
        elif x < 0.62: ops.append(f"use {pick(r, names)}")
        elif x < 0.66: ops.append(f"close {pick(r, names)}")
        elif x < 0.76: ops.append("undo")
        elif x < 0.88: ops.append("show")
        else: ops.append("views")
    ops += ["show", "views"]
    return "\n".join(ops) + "\n"

write("hard_views", "Several views on one document, with undo", "month", ["sharing", "state", "edit"], """
The program below is a one-line text editor driven by commands, one per line.
It has one cursor, a position between characters from 0 to the text's length.

- `type <text>` inserts everything after the first space at the cursor, and the
  cursor ends up after it.
- `back <n>` deletes up to n characters before the cursor.
- `left <n>`, `right <n>`, `home` and `end` move the cursor, never past either end.
- `show` prints the text with `|` at the cursor.

Make the editor hold several views of the same text, each with its own cursor.

- There is one view at the start, `main`, at position 0, and it is active.
  Every command above acts through the active view.
- `open <name>` adds a view at position 0 without switching to it (`error: view
  <name> exists` if there is one).
- `use <name>` makes it the active view (`error: no view <name>`).
- `close <name>` removes it (`error: no view <name>`, or `error: <name> is
  active`).
- `views` prints `<name> <position>` for every view in name order, with ` *`
  after the active one.

An edit through one view moves the other views' cursors so they stay on the same
text. Inserting k characters at position p moves every other cursor above p up
by k; a cursor at exactly p stays. Deleting the characters from a to b moves
every other cursor between a (exclusive) and b (inclusive) to a, and every cursor
above b down by b - a.

Add `undo`. It takes back the most recent edit not yet undone, from whichever
view made it: a `type` or a `back` that deleted at least one character. Its text
goes back to what it was, and the other cursors move by the rules above, as if
the reverse edit had been made. The view that made the edit, if it is still
open, gets back the cursor position it had just before that edit. With nothing
left to undo it prints `error: nothing to undo`.

Everything else behaves as before.
""", cases(views, [
    "type hello\nopen side\nuse side\nend\nuse main\nhome\ntype >>\nshow\nviews\n",
    "type abcdef\nopen b\nuse b\nright 4\nuse main\nleft 3\nback 2\nviews\nundo\nviews\nshow\n",
    "type one\nopen x\nuse x\ntype two-\nuse main\ntype !\nundo\nundo\nshow\nviews\nundo\nclose main\nclose x\n",
]), cases(views, [
    "show\nviews\nundo\nback 3\nundo\n",
    "type abc\nback 5\nshow\nundo\nshow\nundo\nshow\nundo\n",
    "type abc\nopen b\nuse b\nright 3\nuse main\nhome\nleft 1\ntype xy\nviews\nundo\nviews\nshow\n",
    "type abcdef\nopen b\nopen c\nuse b\nright 2\nuse c\nright 5\nuse main\nback 3\nviews\nundo\nviews\nshow\n",
    "type abc\nopen b\nuse b\nend\ntype def\nuse main\nclose b\nend\nundo\nviews\nshow\nundo\nshow\n",
    "open main\nuse zed\nclose zed\nclose main\nopen a\nopen a\nuse a\nclose main\nviews\n",
    views_random(1, 30), views_random(2, 40), views_random(3, 50), views_random(4, 60),
    views_random(5, 80), views_random(6, 100),
]))

# ---------------------------------------------------------------- memo threads
def lookup_value(name):
    return sum(name.encode()) * 7 % 90 + 10

def memo(inp):
    head, queries = sections(inp)
    recipes = {}
    for line in head:
        p = line.split()
        if not p: continue
        recipes[p[0]] = None if p[1] == "base" else p[2:]
    memo_, calls = {}, [0]
    def cost(item):
        if item in memo_: return memo_[item]
        if recipes[item] is None:
            calls[0] += 1; v = lookup_value(item)
        else:
            v = 1 + sum(cost(x) for x in recipes[item])
        memo_[item] = v
        return v
    out = []
    for q in queries:
        q = q.strip()
        if not q: continue
        out.append(f"{q} {cost(q)}" if q in recipes else f"{q} unknown")
    out.append(f"lookups {calls[0]}")
    return "\n".join(out)

def memo_random(seed, n_base, n_compound, n_queries, unknown=0.1):
    r = random.Random(seed)
    letters = "abcdefghijklmnopqrstuvwxyz"
    def nm(i, pre): return pre + letters[i % 26] + (letters[i // 26] if i >= 26 else "")
    bases = [nm(i, "b") for i in range(n_base)]
    comps = [nm(i, "c") for i in range(n_compound)]
    head = [f"{b} base" for b in bases]
    known = list(bases)
    for c in comps:
        k = r.randrange(2, 5)
        head.append(f"{c} = " + " ".join(pick(r, known) for _ in range(k)))
        known.append(c)
    r.shuffle(head)  # recipes may refer to items defined later
    qs = []
    for _ in range(n_queries):
        qs.append(pick(r, comps + bases) if r.random() > unknown else "zz" + pick(r, letters))
    return "\n".join(head + ["---"] + qs) + "\n"

write("hard_memo_threads", "Price a recipe book on eight threads", "month", ["concurrency", "sharing", "edit"], """
The program below prices items from a recipe book. Before the `---` line, each
line is `<item> base` or `<item> = <part> <part> ...` (a part may repeat, and a
recipe may name items defined further down). After it, each line is a query: an
item name.

A base item's price comes from `lookup`, which waits 100ms. A recipe's price is 1
plus the prices of its parts. The program remembers every price it has worked
out, so each base item is looked up at most once. It prints `<item> <price>` for
each query in order (`<item> unknown` for a name with no line), then `lookups
<n>`, the number of `lookup` calls.

`lookup` stands in for a remote call. Leave it as it is. Books with fifty base
items behind the queries take over five seconds.

Change the program so lookups run on 8 worker threads and the waits overlap. The
output must not change: the same lines in the same order, every run, and still
at most one `lookup` per base item, so `lookups` doesn't change either.

Everything else behaves as before.
""", cases(memo, [
    "bolt base\nnut base\nhinge = bolt bolt nut\ndoor = hinge hinge panel\npanel base\n---\ndoor\nhinge\nbolt\nlatch\n",
    memo_random(1, 16, 10, 8), memo_random(2, 24, 16, 12),
]), cases(memo, [
    "---\nzz\n",
    "a base\n---\n\na\na\n",
    memo_random(3, 8, 4, 3, unknown=0.5), memo_random(4, 32, 20, 16),
    memo_random(5, 48, 30, 20), memo_random(6, 52, 40, 30), memo_random(7, 40, 40, 6),
]), run_limit=3)

if __name__ == "__main__":
    pass
