# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Change tasks: the model gets a working program (starter.*) and a change to make.

Each task directory holds a starter and a reference per language. The starter is
the program as it is today; the reference is the starter with the change made.
The Python solutions here are the oracle for the expected outputs."""
from common import write, cases, lines
import random

def pick(r, xs): return xs[r.randrange(len(xs))]

# ---------------------------------------------------------------- kv_lru
def kv_lru(inp):
    values, order, cap = {}, [], None
    out = []
    def touch(k):
        if k in order: order.remove(k)
        order.append(k)
    def evict():
        while cap is not None and len(values) > cap:
            old = order.pop(0)
            del values[old]
            out.append(f"evict {old}")
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        if c == "set":
            values[p[1]] = p[2]; touch(p[1]); evict()
        elif c == "get":
            if p[1] in values: touch(p[1]); out.append(values[p[1]])
            else: out.append("none")
        elif c == "del":
            if p[1] in values:
                del values[p[1]]; order.remove(p[1]); out.append("deleted")
            else: out.append("absent")
        elif c == "size": out.append(str(len(values)))
        elif c == "keys": out.append(" ".join(sorted(values)) or "(empty)")
        elif c == "cap": cap = int(p[1]); evict()
        elif c == "order": out.append(" ".join(order) or "(empty)")
    return "\n".join(out)

def kv_random(seed, n, keys, cap_at=None):
    r = random.Random(seed)
    ops = []
    for i in range(n):
        if cap_at and i in cap_at: ops.append(f"cap {cap_at[i]}"); continue
        k = pick(r, keys)
        x = r.random()
        if x < 0.45: ops.append(f"set {k} v{r.randrange(100)}")
        elif x < 0.75: ops.append(f"get {k}")
        elif x < 0.85: ops.append(f"del {k}")
        elif x < 0.92: ops.append("order")
        elif x < 0.96: ops.append("keys")
        else: ops.append("size")
    return "\n".join(ops) + "\n"

write("change_kv_lru", "Give a key-value store a capacity", "week", ["state", "maps", "edit"], """
The program below is a key-value store driven by command lines, one per line.
Add a capacity and least-recently-used eviction.

A new command `cap <n>` (n is at least 1) sets the capacity. Before the first
`cap` the store is unbounded. Whenever the store holds more than `cap` keys,
the least recently used key is evicted, repeatedly, until it fits, and each
eviction prints `evict <key>`. That applies when `cap` lowers the capacity below
the current size, and after a `set` that adds a new key. Raising the capacity
evicts nothing.

A key counts as used when it is set (new or existing) or read by a `get` that
finds it. A `get` of a missing key, `del`, `size` and `keys` don't change
recency. Setting an existing key never evicts anything.

A new command `order` prints the keys from least to most recently used,
separated by single spaces, or `(empty)` when there are none.

Everything else behaves as before.
""", cases(kv_lru, [
    "set a 1\nset b 2\ncap 2\nset c 3\nget b\nset d 4\norder\nkeys\n",
    "cap 3\nset a 1\nset b 2\nset c 3\nget a\nset d 4\nset e 5\norder\nsize\n",
    "set x 1\nset y 2\nset z 3\ncap 1\norder\nget x\nget z\n",
]), cases(kv_lru, [
    "order\nkeys\nsize\nget a\ndel a\n",
    "cap 2\nset a 1\nset b 2\nset a 9\nset c 3\norder\nget a\nget b\n",
    "cap 2\nset a 1\nset b 2\ndel a\nset c 3\nset d 4\norder\nsize\n",
    "cap 1\nset a 1\nset b 2\nset c 3\nget a\nget c\norder\n",
    "set a 1\nset b 2\nset c 3\nset d 4\nget a\ncap 3\norder\ncap 10\nset e 5\norder\nsize\n",
    "cap 3\nset a 1\nset b 2\nset c 3\nget zz\nsize\nkeys\norder\nset d 4\norder\n",
    "cap 2\nset a 1\nset b 2\nset a 1\nset b 2\nset a 5\norder\nkeys\n",
    kv_random(1, 60, "abcde", {20: 3}),
    kv_random(2, 80, "abcdefgh", {10: 4, 40: 2, 60: 6}),
    kv_random(3, 70, "abc", {5: 2}),
]))

# ---------------------------------------------------------------- text_undo
def text_undo(inp):
    buf, undo, redo, out = "", [], [], []
    def apply(e, inverse):
        nonlocal buf
        kind, pos, text = e
        if (kind == "i") != inverse:
            buf = buf[:pos] + text + buf[pos:]
        else:
            buf = buf[:pos] + buf[pos + len(text):]
    for line in lines(inp):
        if not line.strip(): continue
        cmd, _, rest = line.partition(" ")
        if cmd == "insert":
            pos_s, _, text = rest.partition(" ")
            pos = int(pos_s)
            if pos > len(buf): out.append(f"error: position {pos} out of range"); continue
            e = ("i", pos, text); apply(e, False); undo.append(e); redo.clear()
        elif cmd == "delete":
            pos, n = map(int, rest.split())
            if pos + n > len(buf): out.append(f"error: range {pos}+{n} out of range"); continue
            e = ("d", pos, buf[pos:pos + n]); apply(e, False); undo.append(e); redo.clear()
        elif cmd == "undo":
            if not undo: out.append("nothing to undo"); continue
            e = undo.pop(); apply(e, True); redo.append(e)
        elif cmd == "redo":
            if not redo: out.append("nothing to redo"); continue
            e = redo.pop(); apply(e, False); undo.append(e)
        elif cmd == "show": out.append(f"|{buf}|")
        elif cmd == "len": out.append(str(len(buf)))
    return "\n".join(out)

WORDS = ["a", "bc", "hello", "x y", " z", "the  end", "42", "ab cd ef"]
def text_random(seed, n):
    r, ops = random.Random(seed), []
    for _ in range(n):
        size = int(text_undo("\n".join(ops + ["len"])).split("\n")[-1])
        x = r.random()
        if x < 0.3:
            ops.append(f"insert {r.randint(0, size + (1 if r.random() < 0.08 else 0))} {pick(r, WORDS)}")
        elif x < 0.5:
            ops.append(f"delete {r.randint(0, max(size - 1, 0))} {r.randint(1, 4)}")
        elif x < 0.65: ops.append("undo")
        elif x < 0.75: ops.append("redo")
        elif x < 0.9: ops.append("show")
        else: ops.append("len")
    return "\n".join(ops) + "\n"

write("change_text_undo", "Add undo and redo to a text buffer", "week", ["state", "edit", "history"], """
The program below is a text buffer driven by command lines, one per line:
`insert <pos> <text>` puts the text (everything after the position, spaces
included) at index `pos`, `delete <pos> <n>` removes `n` characters from `pos`,
`show` prints the buffer between bars, and `len` prints its length. An edit that
doesn't fit prints an error and changes nothing.

Add two commands, `undo` and `redo`.

`undo` reverses the most recent edit that succeeded and hasn't been undone
yet, so repeated `undo` walks back through the history. `redo` applies again
the edit most recently undone. A successful `insert` or `delete` after an `undo`
throws away whatever could still be redone. An edit that failed with an error
isn't part of the history and doesn't throw anything away. `show` and `len`
aren't edits either.

With nothing to undo, `undo` prints `nothing to undo`; with nothing to redo,
`redo` prints `nothing to redo`. A successful `undo` or `redo` prints nothing.
Everything else behaves as before.
""", cases(text_undo, [
    "insert 0 hello\ninsert 5  world\nshow\nundo\nshow\nredo\nshow\n",
    "insert 0 abcdef\ndelete 1 3\nshow\nundo\nshow\nundo\nshow\nundo\n",
    "insert 0 one\nundo\ninsert 0 two\nredo\nshow\nlen\n",
]), cases(text_undo, [
    "undo\nredo\nshow\nlen\n",
    "insert 0 abc\ndelete 0 3\nshow\nundo\nshow\nredo\nshow\nredo\n",
    "insert 2 x\ninsert 0 ab\ninsert 3 y\ninsert 2 c\nshow\nundo\nundo\nshow\nredo\nshow\n",
    "insert 0 abc\nundo\nundo\nredo\nredo\nredo\nshow\n",
    "insert 0 abcdef\nundo\ndelete 1 9\nredo\nshow\n",
    "insert 0 abcdef\ndelete 2 2\nundo\ninsert 6 !\nredo\nshow\nundo\nundo\nundo\nundo\nshow\n",
    "insert 0 a b\ninsert 1  mid\ndelete 0 1\nshow\nundo\nundo\nundo\nshow\nredo\nredo\nredo\nredo\nshow\nlen\n",
    "insert 0 abc\ndelete 1 1\ndelete 0 1\nundo\ninsert 1 Z\nundo\nundo\nshow\nredo\nshow\n",
    text_random(1, 60), text_random(2, 80), text_random(3, 80),
]))

# ---------------------------------------------------------------- org_tree
def org_tree(inp):
    boss, reports, tops, out = {}, {}, [], []
    def siblings(b): return tops if b == "-" else reports[b]
    def within(name, root):
        while name != "-":
            if name == root: return True
            name = boss[name]
        return False
    def render(names, depth):
        for n in names:
            out.append("  " * depth + n)
            render(reports[n], depth + 1)
    def size(n): return sum(1 + size(r) for r in reports[n])
    for line in lines(inp):
        p = line.split()
        if not p: continue
        if p[0] == "hire":
            name, b = p[1], p[2]
            if name in boss: out.append(f"error: duplicate {name}"); continue
            if b != "-" and b not in boss: out.append(f"error: unknown boss {b}"); continue
            boss[name] = b; reports[name] = []; siblings(b).append(name)
        elif p[0] == "show":
            if tops: render(tops, 0)
            else: out.append("(empty)")
        elif p[0] == "team":
            out.append(str(size(p[1])) if p[1] in boss else f"error: unknown {p[1]}")
        elif p[0] == "move":
            name, b = p[1], p[2]
            if name not in boss: out.append(f"error: unknown {name}"); continue
            if b != "-" and b not in boss: out.append(f"error: unknown boss {b}"); continue
            if b != "-" and within(b, name): out.append("error: cycle"); continue
            siblings(boss[name]).remove(name)
            boss[name] = b; siblings(b).append(name)
        elif p[0] == "chain":
            if p[1] not in boss: out.append(f"error: unknown {p[1]}"); continue
            names, n = [], p[1]
            while n != "-": names.append(n); n = boss[n]
            out.append(" > ".join(names))
    return "\n".join(out)

NAMES = ["ann", "bob", "cy", "di", "ed", "flo", "gus", "hal", "ivy", "jo", "kim", "lee"]
def org_random(seed, n, moves=True):
    r, ops, hired = random.Random(seed), [], []
    for i in range(n):
        x = r.random()
        if x < 0.4 and len(hired) < len(NAMES):
            name = NAMES[len(hired)]
            b = "-" if not hired or r.random() < 0.15 else pick(r, hired)
            ops.append(f"hire {name} {b}"); hired.append(name)
        elif x < 0.7 and moves and hired:
            ops.append(f"move {pick(r, hired)} {'-' if r.random() < 0.15 else pick(r, hired)}")
        elif x < 0.8 and hired: ops.append(f"chain {pick(r, hired)}")
        elif x < 0.9 and hired: ops.append(f"team {pick(r, hired)}")
        else: ops.append("show")
    ops.append("show")
    return "\n".join(ops) + "\n"

BASE = "hire ann -\nhire bob ann\nhire cy ann\nhire di bob\nhire ed di\nhire flo cy\n"
write("change_org_tree", "Reparent people in an org chart", "week", ["state", "trees", "edit"], """
The program below is an org chart driven by command lines. `hire <name> <boss>`
adds a person under a boss (a boss of `-` means top level), `show` prints the
chart with every person on their own line, indented by two spaces per level of
depth and reports in the order they were hired, and `team <name>` prints how many
people are below someone at any depth. Mistakes print an error line and change
nothing.

Add two commands.

`move <name> <boss>` takes a person, with everyone below them, out from under
their current boss and puts them last among the reports of the new boss (or last
among the top level when the boss is `-`). Moving someone under the boss they
already have still puts them last. Moving someone under themselves or under one
of their own reports would cut the chart in two: print `error: cycle` and
change nothing. An unknown name prints `error: unknown <name>`, an unknown new
boss `error: unknown boss <boss>`, checked in that order, before the cycle test.

`chain <name>` prints the path from a person up to the top, names joined by
` > `, like `ed > di > bob > ann`. A top-level person prints just their name,
and an unknown name prints `error: unknown <name>`.

Everything else behaves as before.
""", cases(org_tree, [
    BASE + "show\nmove di cy\nshow\nchain ed\nteam cy\n",
    BASE + "move bob -\nmove cy bob\nshow\nchain flo\nmove ann flo\n",
    "hire a -\nhire b a\nhire c b\nchain c\nchain a\nmove a c\nmove b b\nshow\n",
]), cases(org_tree, [
    "show\nchain x\nmove x y\nteam x\n",
    BASE + "move ed ann\nmove ed ann\nshow\nteam ann\nteam di\n",
    BASE + "move zed ann\nmove ed zed\nmove zed zed\nchain zed\n",
    BASE + "move ann ed\nmove ann di\nmove ann ann\nshow\n",
    BASE + "move flo -\nmove bob -\nmove ed -\nshow\nchain ed\nchain flo\nteam bob\n",
    BASE + "hire ann cy\nhire gus zed\nmove cy bob\nhire gus cy\nshow\nchain gus\nteam ann\n",
    BASE + "move bob cy\nmove di ann\nmove cy di\nshow\nchain flo\nchain ed\n",
    "hire r -\nhire s -\nmove r s\nshow\nmove s r\nmove r -\nshow\nchain r\nteam s\n",
    org_random(1, 40), org_random(2, 50), org_random(3, 60),
]))

# ---------------------------------------------------------------- joint_accounts
def joint_accounts(inp):
    acct, bal, nxt = {}, {}, 1      # member -> account id, account id -> balance
    out = []
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        err = None
        if c == "join":
            if p[1] in acct: err = f"duplicate {p[1]}"
            else: acct[p[1]] = nxt; bal[nxt] = 0; nxt += 1
        elif c == "deposit":
            if p[1] not in acct: err = f"unknown {p[1]}"
            else: bal[acct[p[1]]] += int(p[2])
        elif c == "withdraw":
            if p[1] not in acct: err = f"unknown {p[1]}"
            elif bal[acct[p[1]]] < int(p[2]): err = "insufficient funds"
            else: bal[acct[p[1]]] -= int(p[2])
        elif c == "transfer":
            if p[1] not in acct: err = f"unknown {p[1]}"
            elif p[2] not in acct: err = f"unknown {p[2]}"
            elif bal[acct[p[1]]] < int(p[3]): err = "insufficient funds"
            else:
                bal[acct[p[1]]] -= int(p[3]); bal[acct[p[2]]] += int(p[3])
        elif c == "share":
            if p[1] not in acct: err = f"unknown {p[1]}"
            elif p[2] not in acct: err = f"unknown {p[2]}"
            elif acct[p[1]] != acct[p[2]]:
                keep, drop = acct[p[1]], acct[p[2]]
                bal[keep] += bal.pop(drop)
                for n in acct:
                    if acct[n] == drop: acct[n] = keep
        elif c == "balance":
            if p[1] not in acct: err = f"unknown {p[1]}"
            else: out.append(f"{p[1]}: {bal[acct[p[1]]]}")
        elif c == "holders":
            if p[1] not in acct: err = f"unknown {p[1]}"
            else: out.append(" ".join(sorted(n for n in acct if acct[n] == acct[p[1]])))
        elif c == "report":
            for n in sorted(acct): out.append(f"{n} {bal[acct[n]]}")
            out.append(f"total {sum(bal.values())}")
        if err: out.append("error: " + err)
    return "\n".join(out)

PEOPLE = ["amy", "ben", "cat", "dan", "eve", "fay", "gus", "hal"]
def joint_random(seed, n):
    r, ops, joined = random.Random(seed), [], []
    for i in range(n):
        x = r.random()
        if x < 0.25 and len(joined) < len(PEOPLE):
            name = PEOPLE[len(joined)]; joined.append(name); ops.append(f"join {name}")
        elif not joined: ops.append("report")
        elif x < 0.45: ops.append(f"deposit {pick(r, joined)} {r.randrange(1, 100)}")
        elif x < 0.55: ops.append(f"withdraw {pick(r, joined)} {r.randrange(1, 80)}")
        elif x < 0.67: ops.append(f"transfer {pick(r, joined)} {pick(r, joined)} {r.randrange(1, 60)}")
        elif x < 0.80: ops.append(f"share {pick(r, joined)} {pick(r, joined)}")
        elif x < 0.86: ops.append(f"holders {pick(r, joined)}")
        elif x < 0.93: ops.append(f"balance {pick(r, joined)}")
        else: ops.append("report")
    ops.append("report")
    return "\n".join(ops) + "\n"

JOINT = "join ann\njoin bob\njoin cy\ndeposit ann 100\ndeposit bob 40\ndeposit cy 7\n"
write("change_joint_accounts", "Let members share an account", "week", ["sharing", "state", "edit"], """
The program below is a small bank driven by command lines. `join <name>` opens
an account for a member, `deposit <name> <amount>` and `withdraw <name> <amount>`
change a balance, `transfer <from> <to> <amount>` moves money, `balance <name>`
prints `<name>: <balance>`, and `report` prints one `<name> <balance>` line per
member in name order, then `total <sum>`. Mistakes print an error line and
change nothing: `error: duplicate <name>` when joining twice, `error: unknown
<name>` for a name that has not joined (a transfer checks the sender first),
and `error: insufficient funds`.

Add joint accounts.

`share <a> <b>` makes `a` and `b` hold one account together. Their two balances
are added into it, and anyone who already shared an account with either of them
joins it too. From then on a deposit, withdrawal or transfer by any holder
changes the balance every holder sees. Sharing with someone you already share
with does nothing, and `share a a` does nothing. `share` checks `a` first and
then `b` for `error: unknown <name>`.

`holders <name>` prints everyone who holds the same account as `name`, in name
order, separated by single spaces (just the name when it is held alone). An
unknown name prints `error: unknown <name>`.

`report` still prints one line per member, but `total` counts each shared
account once, not once per holder.

Everything else behaves as before.
""", cases(joint_accounts, [
    JOINT + "share ann bob\nbalance ann\nbalance bob\nholders bob\nreport\n",
    JOINT + "share ann bob\nshare cy bob\nwithdraw cy 20\nreport\nholders ann\n",
    "join x\njoin y\nshare x y\ndeposit y 5\nbalance x\ntransfer x y 3\nreport\n",
]), cases(joint_accounts, [
    "report\nholders z\nshare a b\nbalance a\n",
    JOINT + "share ann ann\nholders ann\nreport\n",
    JOINT + "share ann bob\nshare bob ann\nshare ann bob\nreport\nbalance bob\n",
    JOINT + "share zed ann\nshare ann zed\nshare zed zed\nholders zed\nreport\n",
    JOINT + "share ann bob\ntransfer ann bob 50\nreport\ntransfer bob cy 140\nreport\n",
    JOINT + "share ann bob\nwithdraw bob 141\nwithdraw bob 140\nbalance ann\nwithdraw ann 1\n",
    JOINT + "share ann cy\nshare bob cy\nholders bob\ndeposit bob 3\nreport\n",
    JOINT + "share ann bob\njoin ann\njoin dan\nshare dan bob\nholders dan\nreport\n",
    JOINT + "share cy ann\nshare bob ann\nholders cy\nholders bob\nreport\ndeposit ann 1\nbalance bob\n",
    "join p\njoin q\njoin r\njoin s\nshare p q\nshare r s\nreport\nshare q s\nholders p\nreport\n",
    joint_random(1, 40), joint_random(2, 50), joint_random(3, 60),
]))

# ---------------------------------------------------------------- graph_delete
def graph_delete(inp):
    nodes = {}                      # name -> out-neighbours in the order added
    out = []
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        err = None
        if c == "node":
            if p[1] in nodes: err = f"duplicate {p[1]}"
            else: nodes[p[1]] = []
        elif c == "edge":
            if p[1] not in nodes: err = f"unknown {p[1]}"
            elif p[2] not in nodes: err = f"unknown {p[2]}"
            elif p[2] not in nodes[p[1]]: nodes[p[1]].append(p[2])
        elif c == "out":
            if p[1] not in nodes: err = f"unknown {p[1]}"
            else: out.append(" ".join(nodes[p[1]]) or "(none)")
        elif c == "in":
            if p[1] not in nodes: err = f"unknown {p[1]}"
            else: out.append(" ".join(sorted(n for n in nodes if p[1] in nodes[n])) or "(none)")
        elif c == "count":
            out.append(f"{len(nodes)} nodes {sum(len(v) for v in nodes.values())} edges")
        elif c == "delete":
            if p[1] not in nodes: err = f"unknown {p[1]}"
            else:
                del nodes[p[1]]
                for v in nodes.values():
                    if p[1] in v: v.remove(p[1])
        elif c == "path":
            if p[1] not in nodes: err = f"unknown {p[1]}"
            elif p[2] not in nodes: err = f"unknown {p[2]}"
            else:
                prev, queue, seen = {}, [p[1]], {p[1]}
                for at in queue:
                    for nxt in nodes[at]:
                        if nxt not in seen: seen.add(nxt); prev[nxt] = at; queue.append(nxt)
                if p[2] not in seen: out.append("no path")
                else:
                    path, at = [p[2]], p[2]
                    while at != p[1]: at = prev[at]; path.append(at)
                    out.append(" > ".join(reversed(path)))
        if err: out.append("error: " + err)
    return "\n".join(out)

GNAMES = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]
def graph_random(seed, n, deletes=True):
    r, ops, made = random.Random(seed), [], 0
    for i in range(n):
        x = r.random()
        if x < 0.2 and made < 14:
            ops.append(f"node {GNAMES[r.randrange(len(GNAMES))]}"); made += 1
        elif x < 0.55: ops.append(f"edge {pick(r, GNAMES)} {pick(r, GNAMES)}")
        elif x < 0.65: ops.append(f"path {pick(r, GNAMES)} {pick(r, GNAMES)}")
        elif x < 0.72: ops.append(f"out {pick(r, GNAMES)}")
        elif x < 0.78: ops.append(f"in {pick(r, GNAMES)}")
        elif x < 0.88 and deletes: ops.append(f"delete {pick(r, GNAMES)}")
        else: ops.append("count")
    ops.append("count")
    return "\n".join(ops) + "\n"

GRAPH = "node a\nnode b\nnode c\nnode d\nedge a b\nedge a c\nedge b d\nedge c d\nedge d a\n"
write("change_graph_delete", "Delete nodes from a graph", "week", ["sharing", "graphs", "edit"], """
The program below is a directed graph driven by command lines. `node <name>`
adds a node, `edge <from> <to>` adds an edge (adding an edge that already exists
changes nothing, and an edge from a node to itself is fine), `out <name>` prints
the names its edges lead to in the order the edges were added, or `(none)`,
`count` prints `<N> nodes <M> edges`, and `path <from> <to>` prints the route
with the fewest hops as names joined by ` > ` (`no path` when there is none).
When two routes are equally short, the one found by trying each node's edges in
the order they were added wins. Mistakes print an error line and change nothing:
`error: duplicate <name>` and `error: unknown <name>` (for `edge` and `path` the
first name is checked before the second).

Add two commands.

`delete <name>` removes a node and every edge that leads to it or from it. The
remaining edges keep their order. The name can be added again later, as a new
node that has no edges, and nothing the old node had comes back with it. An
unknown name prints `error: unknown <name>`.

`in <name>` prints the names of the nodes that have an edge to `name`, in name
order separated by single spaces, or `(none)`. An unknown name prints
`error: unknown <name>`.

Everything else behaves as before.
""", cases(graph_delete, [
    GRAPH + "delete b\nout a\nin d\ncount\npath a d\n",
    GRAPH + "path a d\ndelete c\npath a d\ndelete b\npath a d\nout a\n",
    GRAPH + "delete a\nnode a\nout d\nin a\nout a\ncount\n",
]), cases(graph_delete, [
    "count\nout x\nin x\ndelete x\npath x y\n",
    GRAPH + "edge a a\nedge a a\nout a\nin a\ndelete a\ncount\nin d\n",
    GRAPH + "delete d\nin d\nout b\nout c\ncount\nedge b c\nout b\n",
    GRAPH + "edge a d\nedge a b\nout a\ndelete b\nout a\nnode b\nedge a b\nout a\nin b\n",
    GRAPH + "delete a\ndelete a\npath a b\npath b a\npath b d\nin b\n",
    GRAPH + "node e\nedge d e\nedge e a\ndelete d\npath a e\npath e a\nin a\nin e\ncount\n",
    GRAPH + "delete b\ndelete c\ndelete d\ndelete a\ncount\nnode a\nin a\nout a\n",
    "node p\nnode q\nedge p q\nedge q p\ndelete p\nnode p\nedge q p\nin q\nin p\nout q\nout p\npath q p\npath p q\n",
    "node a\nnode b\nnode c\nedge a b\nedge b c\nedge a c\npath a c\ndelete c\nnode c\nedge b c\npath a c\nin c\n",
    graph_random(1, 40), graph_random(2, 50), graph_random(3, 60), graph_random(4, 70),
]))

# ---------------------------------------------------------------- pubsub
def pubsub(inp):
    topics, inbox = {}, {}          # topic -> names in subscription order; name -> pending
    out = []
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        err = None
        if c == "subscribe":
            if p[2] in topics.get(p[1], []): err = f"{p[2]} already subscribed to {p[1]}"
            else: topics.setdefault(p[1], []).append(p[2]); inbox.setdefault(p[2], [])
        elif c == "unsubscribe":
            if p[2] not in topics.get(p[1], []): err = f"{p[2]} is not subscribed to {p[1]}"
            else: topics[p[1]].remove(p[2])
        elif c == "publish":
            subs = topics.get(p[1], [])
            for n in subs: inbox[n].append(f"{p[1]}:{p[2]}")
            out.append(f"delivered {len(subs)}")
        elif c == "read":
            if p[1] not in inbox: err = f"unknown {p[1]}"
            else: out.append(" ".join(inbox[p[1]]) or "(none)"); inbox[p[1]] = []
        elif c == "subscribers":
            out.append(" ".join(topics.get(p[1], [])) or "(none)")
        if err: out.append("error: " + err)
    return "\n".join(out)

TOPICS = ["news", "sport", "tech"]
SUBS = ["ann", "bob", "cy", "di"]
def pubsub_random(seed, n):
    r, ops, k = random.Random(seed), [], 0
    for i in range(n):
        x = r.random()
        if x < 0.3: ops.append(f"subscribe {pick(r, TOPICS)} {pick(r, SUBS)}")
        elif x < 0.38: ops.append(f"unsubscribe {pick(r, TOPICS)} {pick(r, SUBS)}")
        elif x < 0.7: k += 1; ops.append(f"publish {pick(r, TOPICS)} m{k}")
        elif x < 0.9: ops.append(f"read {pick(r, SUBS)}")
        else: ops.append(f"subscribers {pick(r, TOPICS)}")
    ops.append("read ann\nread bob")
    return "\n".join(ops) + "\n"

write("change_pubsub", "One inbox for every topic", "week", ["sharing", "state", "edit"], """
The program below is a message broker driven by command lines. `subscribe
<topic> <name>` adds a subscriber to a topic (topics come into being when
someone subscribes), `publish <topic> <text>` hands the text to every current
subscriber of the topic, in subscription order, and prints `delivered <n>` with
the number of subscribers it reached (`delivered 0` for a topic nobody has
joined), `read <topic> <name>` prints what that subscriber has waiting on the
topic, oldest first and separated by single spaces, then empties it (or prints
`(none)` when nothing waits), and `subscribers <topic>` prints the names on a
topic in subscription order, or `(none)`. Subscribing twice to the same topic
prints `error: <name> already subscribed to <topic>`, and reading as someone who
is not on the topic prints `error: <name> is not subscribed to <topic>`.

Change it so that a name is one subscriber with one inbox, however many topics
they join.

`read <name>` replaces `read <topic> <name>`. It prints everything waiting for
that subscriber from all their topics, oldest first, each item written as
`<topic>:<text>` and separated by single spaces, then empties the inbox (or
prints `(none)` when nothing waits). A name that has never subscribed to
anything prints `error: unknown <name>`.

Add `unsubscribe <topic> <name>`, which removes the name from the topic.
Messages already in their inbox stay there, and later publishes to the topic no
longer reach them. If they were not on the topic, print `error: <name> is not
subscribed to <topic>`. Subscribing again afterwards puts the name at the end of
the topic's list, and the inbox is the same one as before.

Everything else behaves as before.
""", cases(pubsub, [
    "subscribe news ann\nsubscribe sport ann\nsubscribe news bob\npublish news a\npublish sport b\nread ann\nread bob\nread ann\n",
    "subscribe news ann\nsubscribe news bob\nunsubscribe news ann\npublish news x\nread ann\nread bob\nsubscribers news\n",
    "subscribe t ann\nsubscribe t ann\nread zed\npublish u m\nsubscribers u\nunsubscribe u ann\n",
]), cases(pubsub, [
    "read ann\nsubscribers news\npublish news a\nunsubscribe news ann\n",
    "subscribe a x\nsubscribe b x\nsubscribe c x\npublish c 1\npublish a 2\npublish b 3\npublish c 4\nread x\nread x\n",
    "subscribe news ann\npublish news a\nunsubscribe news ann\npublish news b\nread ann\nsubscribe news ann\npublish news c\nread ann\n",
    "subscribe t a\nsubscribe t b\nsubscribe t c\nunsubscribe t a\nsubscribe t a\nsubscribers t\npublish t m\nread a\nread c\n",
    "subscribe t a\nsubscribe u a\nunsubscribe t a\nunsubscribe t a\npublish t 1\npublish u 2\nread a\nsubscribers t\nsubscribers u\n",
    "subscribe t a\nsubscribe t b\npublish t 1\nread a\npublish t 2\nread b\nread a\nread b\n",
    "subscribe news ann\nsubscribe news bob\nsubscribe sport bob\npublish news 1\npublish sport 2\npublish news 3\nread bob\nread ann\nunsubscribe news bob\npublish news 4\nread bob\nread ann\n",
    "subscribe t a\nunsubscribe t a\nsubscribers t\nread a\npublish t x\nread a\n",
    "subscribe t a\nsubscribe t b\nunsubscribe t b\nunsubscribe t zed\nunsubscribe nope a\nread b\nread zed\n",
    pubsub_random(1, 40), pubsub_random(2, 50), pubsub_random(3, 60),
]))

# ---------------------------------------------------------------- fanout
def fanout(inp):
    out = []
    for line in lines(inp):
        p = line.split()
        if p: out.append(f"{p[0]} {int(p[1]) * int(p[1]) % 1000}")
    return "\n".join(out)

def fan_jobs(seed, n, blanks=False):
    r, rows = random.Random(seed), []
    for i in range(n):
        rows.append(f"{pick(r, ['load', 'fetch', 'sync', 'scan'])}{i} {r.randrange(-50, 100000)}")
        if blanks and r.random() < 0.15: rows.append("")
    return "\n".join(rows) + ("\n" if rows else "")

# Seconds the whole native run may take. Every job waits 100ms: the visible and
# hidden cases together are 64 + 157 jobs, which one at a time is over 20s and
# on 8 threads about 3s.
write("change_fanout", "Run a batch of jobs on eight threads", "week", ["concurrency", "edit"], """
The program below reads a batch of jobs, one per line as `<name> <size>`, runs
each through `slow`, and prints the results one per line in the order the jobs
came in. It does the jobs one after another, and `slow` waits 100ms, so a batch
of 64 takes over six seconds.

`slow` stands in for a remote call. Leave it as it is and keep calling it
exactly once per job.

Change `solve` to run the jobs on 8 worker threads so the waits overlap. The
output must not change: the same lines in the same order, whichever job
finishes first, and the same output every run.

Everything else behaves as before.
""", cases(fanout, [
    fan_jobs(1, 8), fan_jobs(2, 16), fan_jobs(3, 16), fan_jobs(4, 24),
]), cases(fanout, [
    "", fan_jobs(5, 1), fan_jobs(6, 3), fan_jobs(7, 9),
    fan_jobs(8, 8), fan_jobs(9, 16, blanks=True), fan_jobs(10, 24),
    fan_jobs(11, 24, blanks=True), fan_jobs(12, 32), fan_jobs(13, 40),
]), run_limit=7)

# ---------------------------------------------------------------- totals
def totals(inp):
    owed, unknown = {}, 0
    for line in lines(inp):
        p = line.split()
        if not p: continue
        owed.setdefault(p[0], 0)
        if p[1].startswith("x"): unknown += 1
        else: owed[p[0]] += (len(p[1]) * 7 % 50 + 3) * int(p[2])
    return "\n".join([f"{n} {owed[n]}" for n in sorted(owed)] + [f"unknown {unknown}"])

def order_lines(seed, n, blanks=False):
    r, rows = random.Random(seed), []
    for i in range(n):
        rows.append(f"{pick(r, ['ann', 'bob', 'cy', 'di', 'ed', 'flo'])} "
                    f"{pick(r, ['bolt', 'nut', 'washer', 'gear', 'xray', 'spring', 'xcrate', 'plate'])} "
                    f"{r.randrange(1, 50)}")
        if blanks and r.random() < 0.15: rows.append("")
    return "\n".join(rows) + ("\n" if rows else "")

# Same budget as change_fanout: 64 + 160 lookups of 100ms each.
write("change_totals", "Price orders on eight threads", "week", ["concurrency", "sharing", "edit"], """
The program below prices a batch of orders, one per line as `<customer> <item>
<quantity>`, and prints what each customer owes: one `<customer> <total>` line
per customer in name order, then `unknown <n>`, the number of orders whose item
the catalogue doesn't know. Each order's price comes from `slow`, which waits
100ms and answers the unit price, or -1 for an unknown item; unknown orders add
nothing to a total, but the customer still gets a line. It does the lookups one
after another, so a batch of 64 takes over six seconds.

`slow` stands in for a lookup over the network. Leave it as it is and keep
calling it exactly once per order.

Change `solve` to do the lookups on 8 worker threads so the waits overlap, with
the totals kept in one place that all the workers add to. The output must not
change, and must be the same every run, whichever lookup finishes first.

Everything else behaves as before.
""", cases(totals, [
    order_lines(1, 8), order_lines(2, 16), order_lines(3, 16), order_lines(4, 24),
]), cases(totals, [
    "", order_lines(5, 1), order_lines(6, 3), order_lines(7, 9),
    order_lines(8, 8), order_lines(9, 16, blanks=True), order_lines(10, 24),
    order_lines(11, 24, blanks=True), order_lines(12, 32), order_lines(13, 40),
    "ann xray 3\nann xcrate 9\nbob xray 1\n",
]), run_limit=7)

# ---------------------------------------------------------------- inventory_reserve
def inventory_reserve(inp):
    on_hand, held = {}, {}          # item -> units; reservation id -> (item, units)
    out = []
    def reserved(item): return sum(n for i, n in held.values() if i == item)
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        err = None
        if c == "stock":
            on_hand[p[1]] = on_hand.get(p[1], 0) + int(p[2])
        elif c == "take":
            if p[1] not in on_hand: err = f"unknown {p[1]}"
            elif on_hand[p[1]] - reserved(p[1]) < int(p[2]):
                err = f"only {on_hand[p[1]] - reserved(p[1])} {p[1]} available"
            else: on_hand[p[1]] -= int(p[2])
        elif c == "count":
            if p[1] not in on_hand: err = f"unknown {p[1]}"
            else: out.append(str(on_hand[p[1]] - reserved(p[1])))
        elif c == "reserve":
            if p[1] in held: err = f"duplicate reservation {p[1]}"
            elif p[2] not in on_hand: err = f"unknown {p[2]}"
            elif on_hand[p[2]] - reserved(p[2]) < int(p[3]):
                err = f"only {on_hand[p[2]] - reserved(p[2])} {p[2]} available"
            else: held[p[1]] = (p[2], int(p[3]))
        elif c == "release":
            if p[1] not in held: err = f"unknown reservation {p[1]}"
            else: del held[p[1]]
        elif c == "collect":
            if p[1] not in held: err = f"unknown reservation {p[1]}"
            else:
                item, n = held.pop(p[1])
                on_hand[item] -= n
        elif c == "report":
            if not on_hand: out.append("(empty)")
            for item in sorted(on_hand):
                r = reserved(item)
                out.append(f"{item} {on_hand[item]}" + (f" ({r} reserved)" if r else ""))
        if err: out.append("error: " + err)
    return "\n".join(out)

INV_ITEMS = ["bolt", "nut", "gear"]
def inventory_random(seed, n):
    r, ops, ids = random.Random(seed), [], 0
    for i in range(n):
        x = r.random()
        if x < 0.2: ops.append(f"stock {pick(r, INV_ITEMS)} {r.randrange(1, 20)}")
        elif x < 0.3: ops.append(f"take {pick(r, INV_ITEMS)} {r.randrange(1, 12)}")
        elif x < 0.5: ids += 1; ops.append(f"reserve r{ids} {pick(r, INV_ITEMS)} {r.randrange(1, 12)}")
        elif x < 0.6: ops.append(f"release r{r.randrange(1, ids + 2)}")
        elif x < 0.7: ops.append(f"collect r{r.randrange(1, ids + 2)}")
        elif x < 0.8: ops.append(f"count {pick(r, INV_ITEMS)}")
        else: ops.append("report")
    ops.append("report")
    return "\n".join(ops) + "\n"

write("change_inventory_reserve", "Reserve stock before it ships", "week", ["edit", "state", "maps"], """
The program below tracks stock in a warehouse, driven by command lines.
`stock <item> <n>` adds `n` units of an item, `take <item> <n>` removes them
(`error: only <h> <item> on hand` when fewer than `n` are there, `error:
unknown <item>` for an item that was never stocked), `count <item>` prints how
many units there are, and `report` prints one `<item> <units>` line per item in
name order, or `(empty)`. A command that prints an error line changes nothing.

Add reservations, which set units aside for an order that has not shipped yet.

`reserve <id> <item> <n>` sets aside `n` units under the reservation name `id`.
It checks, in this order, `error: duplicate reservation <id>`, `error: unknown
<item>`, and `error: only <a> <item> available`. A reservation name can be used
again once its reservation has ended.

`release <id>` ends a reservation and puts its units back on offer, and
`collect <id>` ends it by shipping them: the units leave the warehouse. An
unknown reservation name prints `error: unknown reservation <id>` for both.

Reserved units are still in the warehouse but are no longer available. The
available units of an item are the units there are, minus the units reserved.
`take` can only take available units, so its error becomes `error: only <a>
<item> available`, and `count` prints the available units. `report` still
prints the units in the warehouse, and adds ` (<r> reserved)` after the number
for an item that has `r` units reserved, when `r` is more than zero.

Everything else behaves as before.
""", cases(inventory_reserve, [
    "stock bolt 10\nstock nut 4\nreserve a bolt 6\ncount bolt\ntake bolt 5\ntake bolt 4\nreport\n",
    "stock gear 5\nreserve x gear 5\nreserve x gear 1\nreserve y gear 1\nrelease x\ncount gear\nrelease x\ncollect y\n",
    "stock bolt 8\nreserve a bolt 3\nreserve b bolt 4\ncollect a\nreport\ncount bolt\nreserve c bolt 2\ncollect b\nreport\n",
]), cases(inventory_reserve, [
    "report\ncount x\ntake x 1\nreserve a x 1\nrelease a\ncollect a\n",
    "stock bolt 5\nreserve a bolt 5\ncount bolt\ntake bolt 1\nstock bolt 2\ntake bolt 2\ncount bolt\nreport\n",
    "stock bolt 5\nreserve a bolt 2\nrelease a\nreserve a bolt 5\nreport\ncollect a\nreport\ncollect a\n",
    "stock bolt 5\nstock nut 5\nreserve a bolt 1\nreserve b nut 2\nreserve c bolt 4\nreport\ncount bolt\ncount nut\n",
    "stock bolt 5\nreserve a bolt 6\nreserve a bolt 1\nreserve a nut 1\nreserve b nut 1\nreport\n",
    "stock bolt 3\nreserve a bolt 1\nreserve a bolt 9\nreserve a zzz 1\ncount bolt\nrelease a\ncount bolt\n",
    "stock bolt 10\nreserve a bolt 3\nreserve b bolt 3\ncollect a\ncollect b\nreport\nstock bolt 1\nreport\n",
    "stock nut 2\nreserve a nut 2\ntake nut 1\ncollect a\ncount nut\nreport\ntake nut 1\n",
    "stock bolt 4\nreserve a bolt 4\ncollect a\nreserve a bolt 1\nstock bolt 1\nreserve a bolt 1\nreport\nrelease a\nreport\n",
    inventory_random(1, 40), inventory_random(2, 50), inventory_random(3, 60),
]))

# ---------------------------------------------------------------- cart_discounts
def cart_discounts(inp):
    lines_, order = {}, []          # item -> [qty, price, deal k or 0]
    coupon = 0
    out = []
    def line_total(l): return (l[0] - (l[0] // l[2] if l[2] else 0)) * l[1]
    def total():
        t = sum(line_total(lines_[i]) for i in order)
        return t * (100 - coupon) // 100
    def total_text():
        return f"total {total()}" + (f" ({coupon}% off)" if coupon else "")
    for line in lines(inp):
        p = line.split()
        if not p: continue
        c = p[0]
        err = None
        if c == "add":
            item, q, price = p[1], int(p[2]), int(p[3])
            if item in lines_:
                if lines_[item][1] != price: err = f"{item} is priced {lines_[item][1]}"
                else: lines_[item][0] += q
            else:
                lines_[item] = [q, price, 0]; order.append(item)
        elif c == "remove":
            item, q = p[1], int(p[2])
            if item not in lines_: err = f"unknown {item}"
            elif lines_[item][0] < q: err = f"only {lines_[item][0]} {item} in cart"
            else:
                lines_[item][0] -= q
                if lines_[item][0] == 0:
                    del lines_[item]; order.remove(item)
        elif c == "deal":
            item, k = p[1], int(p[2])
            if k < 2: err = f"bad deal {k}"
            elif item not in lines_: err = f"unknown {item}"
            else: lines_[item][2] = k
        elif c == "coupon":
            pct = int(p[1])
            if pct < 0 or pct > 99: err = f"bad percent {pct}"
            else: coupon = pct
        elif c == "total":
            out.append(total_text())
        elif c == "show":
            if not order: out.append("(empty)")
            else:
                for item in order:
                    q, price, k = lines_[item]
                    out.append(f"{item} x{q} @{price}" + (f" (every {k}th free)" if k else ""))
                out.append(total_text())
        if err: out.append("error: " + err)
    return "\n".join(out)

CART_ITEMS = ["pen", "ink", "pad", "tape"]
CART_PRICE = {"pen": 120, "ink": 455, "pad": 799, "tape": 95}
def cart_random(seed, n):
    r, ops = random.Random(seed), []
    for i in range(n):
        x, item = r.random(), pick(r, CART_ITEMS)
        if x < 0.3:
            price = CART_PRICE[item] + (7 if r.random() < 0.1 else 0)
            ops.append(f"add {item} {r.randrange(1, 8)} {price}")
        elif x < 0.4: ops.append(f"remove {item} {r.randrange(1, 6)}")
        elif x < 0.55: ops.append(f"deal {item} {r.randrange(1, 5)}")
        elif x < 0.65: ops.append(f"coupon {r.choice([0, 5, 10, 15, 33, 99, 100])}")
        elif x < 0.8: ops.append("total")
        else: ops.append("show")
    ops.append("show")
    return "\n".join(ops) + "\n"

write("change_cart_discounts", "Discounts on a shopping cart", "week", ["edit", "state", "structs"], """
The program below keeps a shopping cart, driven by command lines. `add <item>
<n> <price>` puts `n` units of an item in the cart at a price in cents; adding
an item that is already there with the same price raises its count, and with a
different price prints `error: <item> is priced <p>` (`p` being the price in
the cart) and changes nothing. `remove <item> <n>` takes `n` units out
(`error: unknown <item>`, or `error: only <q> <item> in cart`); a line whose
count reaches zero leaves the cart. `total` prints `total <cents>`, and `show`
prints one `<item> x<n> @<price>` line per item in the order the items were
first added, then the total line, or `(empty)` for an empty cart.

Add two kinds of discount.

`deal <item> <k>` makes every `k`th unit of that item free: a line of `n` units
is charged for `n - n / k` units (integer division). It checks `error: bad deal
<k>` for a `k` below 2 first, then `error: unknown <item>` for an item not in
the cart. A new deal on the item replaces the old one. The deal belongs to the
item's line in the cart: if the line leaves the cart, so does its deal, and
adding the item again later starts without one. Lines with a deal show it after
the price, as `<item> x<n> @<price> (every <k>th free)`.

`coupon <pct>` takes `pct` percent off the whole cart, after the deals; the
total is `sum * (100 - pct) / 100` with integer division, rounded down once on
the whole sum, not per line. `pct` must be 0 to 99, otherwise `error: bad
percent <pct>`; 0 removes the coupon, and a new coupon replaces the old one. The
coupon stays when the cart empties. While a coupon is active, the total line
ends with ` (<pct>% off)`, in both `total` and `show`.

Everything else behaves as before.
""", cases(cart_discounts, [
    "add pen 4 120\nadd ink 2 455\ndeal pen 2\nshow\ncoupon 10\ntotal\n",
    "add pad 3 799\nadd pad 1 800\nremove pad 5\nremove pad 1\nshow\nremove pad 3\nshow\n",
    "add tape 7 95\ndeal tape 3\ntotal\nremove tape 3\nshow\ndeal tape 1\ndeal pen 2\n",
]), cases(cart_discounts, [
    "show\ntotal\ncoupon 20\ntotal\nshow\n",
    "add pen 5 120\ndeal pen 5\nshow\nremove pen 5\nshow\nadd pen 5 120\nshow\n",
    "add ink 3 455\ndeal ink 2\ndeal ink 3\nshow\ndeal ink 0\ndeal zzz 2\ndeal zzz 1\n",
    "add pen 1 99\nadd ink 1 99\ncoupon 33\ntotal\ncoupon 100\ncoupon -1\ncoupon 0\ntotal\n",
    "add pen 3 33\nadd ink 3 33\ncoupon 50\ntotal\nshow\ncoupon 99\ntotal\n",
    "add pen 3 120\ndeal pen 3\ndeal pen 2\nshow\ntotal\nremove pen 1\nshow\nremove pen 2\nshow\n",
    "add pen 2 120\ncoupon 10\nremove pen 2\ntotal\nshow\nadd ink 1 455\nshow\n",
    "add pen 2 120\nadd pen 2 121\nadd ink 1 455\nadd pen 1 120\ndeal ink 2\nshow\nremove ink 1\nadd ink 1 455\nshow\n",
    "add pad 2 799\nadd tape 3 95\nadd pen 4 120\ndeal tape 3\ndeal pen 4\ncoupon 15\nshow\nremove pen 1\nshow\n",
    "add pen 1 1\ndeal pen 2\ncoupon 5\ntotal\nremove pen 1\ntotal\nshow\n",
    cart_random(1, 40), cart_random(2, 50), cart_random(3, 60),
]))

if __name__ == "__main__":
    pass
