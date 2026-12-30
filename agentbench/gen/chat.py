# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""change_chat_server: many concurrent waits. The starter serves simulated
connections one at a time, each command behind a 40ms `receive`; the change
serves them all at once over shared rooms and users. run_limit fails a program
that still waits in turn. solve() is the oracle."""
import random
from common import write, cases
ROOMS = ["lobby", "dev", "ops", "random", "music", "games", "help"]
WORDS = "hi there ship it now ok lgtm wat brb nice deploy rollback coffee lunch".split()
SYL = ["ka", "lo", "mi", "ra", "to", "ne", "su", "vi", "da", "ze", "po", "ri", "an", "el", "or"]

def names(rng, n):
    out = set()
    while len(out) < n:
        out.add("".join(rng.choice(SYL) for _ in range(rng.randint(2, 3))))
    return sorted(out)

def command(rng, user, users, joined):
    r = rng.random()
    if r < 0.28:
        room = rng.choice(ROOMS); joined.add(room); return f"join {room}"
    if r < 0.62:
        room = rng.choice(sorted(joined)) if joined and rng.random() < 0.8 else rng.choice(ROOMS)
        return " ".join(["say", room] + rng.choices(WORDS, k=rng.randint(0, 5)))
    if r < 0.72:
        room = rng.choice(sorted(joined)) if joined and rng.random() < 0.7 else rng.choice(ROOMS)
        joined.discard(room); return f"leave {room}"
    if r < 0.88:
        target = user if rng.random() < 0.08 else rng.choice(users)
        return f"like {target}"
    return rng.choice(["dance", "say", "kick " + rng.choice(users), "join", "shout lobby hey"])

def case(rng, n, lo=2, hi=6):
    pool = names(rng, n + n // 4)
    conn = pool[:n]
    rng.shuffle(conn)
    lines = []
    for u in conn:
        joined = set()
        cmds = [command(rng, u, pool, joined) for _ in range(rng.randint(lo, hi))]
        lines.append(f"{u}: " + "; ".join(cmds))
    return "\n".join(lines) + "\n"

def solve(inp):
    rooms, users = {}, {}
    def touch(n): users.setdefault(n, [0, 0, 0])
    for line in inp.split("\n"):
        halves = line.split(":")
        if len(halves) != 2: continue
        name = halves[0].strip()
        for part in halves[1].split(";"):
            c = part.strip()
            if not c: continue
            touch(name)
            w = c.split()
            if len(w) < 2: users[name][1] += 1; continue
            t = w[1]
            if w[0] == "join": rooms.setdefault(t, [set(), 0, 0])[0].add(name)
            elif w[0] == "leave":
                if t in rooms: rooms[t][0].discard(name)
            elif w[0] == "say":
                if t in rooms and name in rooms[t][0]:
                    rooms[t][1] += 1; rooms[t][2] += len(w) - 2; users[name][0] += 1
                else: users[name][1] += 1
            elif w[0] == "like":
                if t == name: users[name][1] += 1
                else: touch(t); users[t][2] += 1
            else: users[name][1] += 1
    out = ["rooms"] + [f"{r} members={len(v[0])} messages={v[1]} words={v[2]}" for r, v in sorted(rooms.items())]
    out += ["users"] + [f"{u} said={v[0]} rejected={v[1]} likes={v[2]}" for u, v in sorted(users.items())]
    return "\n".join(out)

rng = random.Random(2170)
visible = ["alice: join lobby; say lobby hi there; like bob; leave lobby\nbob: join lobby; join dev; say dev ship it; say lobby x; like bob\ncarol: say dev nope; dance\n",
           case(rng, 12), case(rng, 60)]
hidden = ["", "solo: like solo; say lobby; join lobby; say lobby\n", case(rng, 300), case(rng, 400, 3, 6), case(rng, 250, 1, 6)]

PROMPT = """\
The program below is a chat server running over simulated connections. Each
input line is one client's connection: `<user>: <command>; <command>; ...`.
Every command arrives through `receive`, which waits 40ms as a network read
would, and is then applied to the server's rooms and users. At the end the
program prints every room and every user with their counts.

The server handles one connection at a time, so a batch of 300 connections
takes about a minute. `receive` stands in for the network. Leave it as it is
and keep calling it exactly once per command.

Change the program to serve every connection at the same time, so that all
their waits overlap: a batch of 400 connections must finish in well under a
second. Each connection's commands still apply in the order it sent them. No
user has more than one connection. The output must not change: the same lines
for the same input, every run.

Everything else behaves as before.
"""

if __name__ == "__main__":
    write("change_chat_server", "Serve hundreds of chat connections at once", "month",
          ["concurrency", "sharing", "edit"], PROMPT,
          cases(solve, visible), cases(solve, hidden), run_limit=5)
