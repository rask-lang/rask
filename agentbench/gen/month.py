# SPDX-License-Identifier: (MIT OR Apache-2.0)
from common import write, cases
import random, heapq, json, re
R = random.Random(23)

def sections(inp):
    lines = inp.split("\n")
    i = lines.index("---")
    return "\n".join(lines[:i]), "\n".join(lines[i + 1:])

def is_int(s):
    t = s[1:] if s.startswith("-") else s
    return t.isdigit() and t.isascii()

def alower(t): return "".join(c.lower() if c.isascii() else c for c in t)

# 36 signup validation (error kinds as a union)
def signup(inp):
    out = []; counts = {}
    order = ["missing field", "bad email", "bad age", "age out of range", "duplicate email"]
    seen = set()
    for n, l in enumerate(inp.split("\n"), 1):
        if not l.strip(): continue
        f = [x.strip() for x in l.split(";")]
        err = None
        if len(f) != 3 or any(x == "" for x in f): err = "missing field"
        else:
            name, email, age = f
            parts = email.split("@")
            if len(parts) != 2 or not parts[0] or "." not in parts[1] or parts[1].startswith(".") or parts[1].endswith("."): err = "bad email"
            elif not is_int(age): err = "bad age"
            elif not (13 <= int(age) <= 120): err = "age out of range"
            elif alower(email) in seen: err = "duplicate email"
            else: seen.add(alower(email))
        if err: out.append(f"line {n}: {err}"); counts[err] = counts.get(err, 0) + 1
        else: out.append(f"line {n}: ok {f[0]}")
    out.append(f"accepted {len(seen)}")
    for k in order:
        if k in counts: out.append(f"{k}: {counts[k]}")
    return "\n".join(out)
write("month_signup", "Validate signup records", "month", ["error unions", "validation", "strings"], """
Each line of the input is a signup record `name;email;age`. Line numbers count
every line from 1, blank lines included, but blank lines (empty or only
whitespace) are otherwise skipped. Trim whitespace around each field.

Check each record and stop at the first problem, in this order:

1. `missing field` — not exactly three fields, or any field empty after
   trimming
2. `bad email` — the email must have exactly one `@`, something before it, and
   after it a domain that contains a `.` but doesn't start or end with one
3. `bad age` — the age isn't a decimal integer (optional leading `-`, then
   ASCII digits)
4. `age out of range` — under 13 or over 120
5. `duplicate email` — an earlier accepted record has the same email,
   comparing case-insensitively (ASCII)

Output `line <n>: ok <name>` or `line <n>: <problem>` per record, then
`accepted <count>`, then one line `<problem>: <count>` for each problem that
occurred at least once, in the order listed above.
""", cases(signup, ["ada;ada@x.org;36\nbob;bob@x;20\ncy;cy@y.com;abc", "a;a@b.c;12\nb;b@b.c;121\nc;c@b.c;13", "x;X@Y.io;30\ny;x@y.io;31\n\nz;;40"]),
    cases(signup, ["", "a;a@@b.c;20\nb;@b.c;20\nc;c@.bc;20\nd;d@bc.;20\ne;e@b.c;20", "a;a@b.c;20;extra\nb;b@c.d", "  p  ;  p@q.rs  ;  50  \n   \nq;p@q.rs;50",
                   "a;a@b.c;-5\nb;b@b.c;+20\nc;c@b.c;0020\nd;d@b.c;2.5", "a;ÄÖ@b.c;20\nb;äö@b.c;20",
                   "\n".join(f"u{i};{R.choice(['u', 'v', 'w'])}{R.randint(0, 9)}@{R.choice(['ex.com', 'ex', 'EX.COM'])};{R.choice([str(R.randint(0, 130)), 'x'])}" for i in range(40))]))

# 37 inverted index
def index(inp):
    docs_txt, queries = sections(inp)
    idx = {}
    for l in docs_txt.split("\n"):
        if not l.strip(): continue
        did, _, text = l.partition(":")
        did = did.strip()
        for w in re.findall(r"[a-z0-9]+", text.lower()):
            idx.setdefault(w, set()).add(did)
    out = []
    for q in queries.split("\n"):
        if not q.strip(): continue
        alts = [a.split() for a in q.split("|")]
        res = set()
        for terms in alts:
            terms = [t.lower() for t in terms]
            if not terms: continue
            s = set(idx.get(terms[0], set()))
            for t in terms[1:]: s &= idx.get(t, set())
            res |= s
        out.append(" ".join(sorted(res)) if res else "none")
    return "\n".join(out)
DOCS = "d1: The cat sat on the mat.\nd2: A dog chased the cat!\nd3: Dogs and cats, living together.\nd10: the end"
write("month_index", "Search an inverted index", "month", ["maps", "sets", "parsing"], """
The input is a list of documents, a line holding exactly `---`, then queries.

Each document line is `<id>: <text>`; the id is everything before the first
`:`, trimmed. The words of a document are its maximal runs of ASCII letters and
digits, lowercased; everything else separates words. A document can appear on
several lines with the same id, and then its words are the union.

Each query line is one or more alternatives separated by `|`; each alternative
is one or more whitespace-separated terms. A document matches an alternative
when it contains every term (compare lowercased), and matches the query when it
matches any alternative. An alternative with no terms matches nothing.

Output one line per non-blank query: the matching ids sorted in byte order and
separated by single spaces, or `none`.
""", cases(index, [DOCS + "\n---\ncat\nthe cat\ndog | cats", DOCS + "\n---\nbird", "a: x y\n---\nX\nx z | y"]),
    cases(index, [DOCS + "\n---\nTHE\nthe | \n | \nend dogs | living", "---\nanything",
                  "a: one\nb: two\na: two\n---\none two\ntwo", "x1: foo-bar baz_qux 42\n---\nfoo bar\nbaz qux\n42\nfoo-bar",
                  "\n".join(f"doc{i}: " + " ".join(R.choice(['alpha', 'beta', 'gamma', 'delta', 'eps']) for _ in range(5)) for i in range(30)) + "\n---\nalpha beta\ngamma | delta eps\nalpha beta gamma delta eps\nzeta"]))

# 38 calculator
class CalcError(Exception): pass
def calc_line(s):
    pos = 0
    def peek():
        nonlocal pos
        while pos < len(s) and s[pos] == " ": pos += 1
        return s[pos] if pos < len(s) else None
    def expr():
        nonlocal pos
        v = term()
        while peek() in ("+", "-"):
            op = s[pos]; pos += 1
            r = term(); v = v + r if op == "+" else v - r
        return v
    def term():
        nonlocal pos
        v = unary()
        while peek() in ("*", "/", "%"):
            op = s[pos]; col = pos + 1; pos += 1
            r = unary()
            if op == "*": v *= r
            else:
                if r == 0: raise CalcError(f"division by zero at {col}")
                q = abs(v) // abs(r)
                if (v < 0) != (r < 0): q = -q
                v = q if op == "/" else v - q * r
        return v
    def unary():
        nonlocal pos
        if peek() == "-": pos += 1; return -unary()
        return atom()
    def atom():
        nonlocal pos
        c = peek()
        if c is None: raise CalcError(f"unexpected end")
        if c == "(":
            pos += 1; v = expr()
            if peek() != ")":
                if peek() is None: raise CalcError("unexpected end")
                raise CalcError(f"unexpected '{s[pos]}' at {pos + 1}")
            pos += 1; return v
        if c.isdigit():
            j = pos
            while j < len(s) and s[j].isdigit(): j += 1
            v = int(s[pos:j]); pos = j; return v
        raise CalcError(f"unexpected '{c}' at {pos + 1}")
    try:
        if peek() is None: return "error: empty"
        v = expr()
        if peek() is not None: raise CalcError(f"unexpected '{s[pos]}' at {pos + 1}")
        return str(v)
    except CalcError as e: return f"error: {e}"
def calc(inp): return "\n".join(calc_line(l) for l in inp.split("\n"))
write("month_calc", "An integer calculator", "month", ["recursive descent", "errors", "parsing"], """
Each line of the input is an integer arithmetic expression. Evaluate it and
output one line per input line.

Grammar, loosest-binding first:

```
expr   = term (('+' | '-') term)*
term   = unary (('*' | '/' | '%') unary)*
unary  = '-' unary | atom
atom   = digits | '(' expr ')'
```

Operators of the same level associate to the left. `/` divides truncating
toward zero, and `%` gives the remainder with the sign of the left operand
(`-7 / 2` is -3, `-7 % 2` is -1). Spaces may appear between any tokens and are
ignored. The input is ASCII, and every intermediate value fits in a signed
64-bit integer.

Errors, reporting the first one reached reading left to right:

- `error: empty` — the line is empty or only spaces
- `error: division by zero at <column>` — the column of the `/` or `%`
- `error: unexpected '<char>' at <column>` — a character that can't continue
  the expression there
- `error: unexpected end` — the line ended where more was needed

Columns count characters from 1.
""", cases(calc, ["1 + 2 * 3\n(1 + 2) * 3\n-7 / 2\n-7 % 2", "1 / 0\n2 +\n3 $ 4", ""]),
    cases(calc, ["--5\n-(2 - 5) * 4", "10 - 4 - 3\n100 / 10 / 5\n7 % -3", "(1 + 2\n(1 + 2))\n()", "1 2", "   \n((((((7))))))",
                 "2 * (3 + 4) * 5 - 6 / (1 + 1)", "8 % (3 - 3)\n1 / (2 - 2) + x", "9223372036854775807\n-9223372036854775807 - 1",
                 "12a\n1 +* 2", "\n".join(" ".join(R.choice(["1", "2", "3", "+", "-", "*", "(", ")", "7", "/"]) for _ in range(R.randint(1, 9))) for _ in range(25))]))

# 39 bfs shortest path
def bfs(inp):
    edges, queries = sections(inp)
    g = {}
    for l in edges.split("\n"):
        p = l.split()
        if len(p) != 2: continue
        a, b = p
        g.setdefault(a, set()).add(b); g.setdefault(b, set()).add(a)
    out = []
    for q in queries.split("\n"):
        p = q.split()
        if len(p) != 2: continue
        s, t = p
        if s == t: out.append(f"0 {s}"); continue
        if s not in g or t not in g: out.append("no path"); continue
        prev = {s: None}; frontier = [s]
        while frontier and t not in prev:
            nxt = []
            for u in frontier:
                for v in sorted(g[u]):
                    if v not in prev: prev[v] = u; nxt.append(v)
            frontier = nxt
        if t not in prev: out.append("no path"); continue
        path = [t]
        while prev[path[-1]] is not None: path.append(prev[path[-1]])
        out.append(f"{len(path) - 1} {' '.join(reversed(path))}")
    return "\n".join(out)
def rgraph(n, m):
    names = [f"n{i}" for i in range(n)]
    return "\n".join(f"{R.choice(names)} {R.choice(names)}" for _ in range(m)), names
G1 = "a b\nb c\na d\nd c\nc e\nx y"
write("month_bfs", "Shortest path in a graph", "month", ["graphs", "queues", "maps"], """
The input is an undirected graph, a line holding exactly `---`, then queries.

Each graph line is an edge `<a> <b>` between two named nodes (names have no
whitespace). Lines that don't hold exactly two names are skipped. An edge from a
node to itself is allowed and changes nothing.

Each query line is `<from> <to>`. Output the shortest path as
`<length> <node> <node> …`, where length counts edges, or `no path` (also when
either node isn't in the graph — except that a node always reaches itself with
`0 <node>`).

Among several shortest paths, pick the one breadth-first search finds when it
expands nodes level by level, visits each node's neighbours in byte order of
their names, and records a node's predecessor the first time it is reached.
""", cases(bfs, [G1 + "\n---\na e\ne a\na y", G1 + "\n---\nb d\nq q\nq r", "1 2\n2 3\n1 3\n---\n1 3"]),
    cases(bfs, [G1 + "\n---\nd b\nx x\ny x\nc a", "a a\n---\na a\na b", "---\nz z",
                *[(lambda gn: gn[0] + "\n---\n" + "\n".join(f"{R.choice(gn[1])} {R.choice(gn[1])}" for _ in range(15)))(rgraph(n, m)) for n, m in ((20, 25), (40, 45), (60, 150))],
                "bad line here\nonly\na b\n---\na b"]))

# 40 dijkstra
def dijk(inp):
    edges, queries = sections(inp)
    g = {}
    for l in edges.split("\n"):
        p = l.split()
        if len(p) != 3: continue
        g.setdefault(p[0], []).append((p[1], int(p[2])))
    out = []
    for q in queries.split("\n"):
        p = q.split()
        if len(p) != 2: continue
        s, t = p
        dist = {s: 0}; pq = [(0, s)]
        while pq:
            d, u = heapq.heappop(pq)
            if d > dist.get(u, 1 << 62): continue
            for v, w in g.get(u, []):
                nd = d + w
                if nd < dist.get(v, 1 << 62): dist[v] = nd; heapq.heappush(pq, (nd, v))
        out.append(str(dist[t]) if t in dist else "unreachable")
    return "\n".join(out)
def rwgraph(n, m, wmax):
    names = [f"c{i}" for i in range(n)]
    return "\n".join(f"{R.choice(names)} {R.choice(names)} {R.randint(0, wmax)}" for _ in range(m)), names
W1 = "a b 4\na c 1\nc b 2\nb d 5\nc d 8\nd a 1"
write("month_dijkstra", "Cheapest route", "month", ["graphs", "priority queues"], """
The input is a directed graph with weights, a line holding exactly `---`, then
queries.

Each graph line is `<from> <to> <weight>` with a non-negative integer weight;
lines without exactly three fields are skipped. There may be several edges
between the same two nodes.

Each query line is `<from> <to>`. Output the smallest total weight of a path
from one to the other, or `unreachable`. A node reaches itself at cost 0, even
when it appears in no edge. Totals fit in a signed 64-bit integer.

The graphs in the tests have up to 2000 nodes and 10000 edges, and up to 20
queries.
""", cases(dijk, [W1 + "\n---\na b\na d\nd c\nb a", W1 + "\n---\nb c\nz z\nz a", "x y 0\ny x 0\n---\nx y"]),
    cases(dijk, [W1 + "\n---\nd b\nc a", "a b 5\na b 2\nb c 1000000000000\n---\na c", "---\nq q\nq r",
                 *[(lambda gn: gn[0] + "\n---\n" + "\n".join(f"{R.choice(gn[1])} {R.choice(gn[1])}" for _ in range(q)))(rwgraph(n, m, w)) for n, m, w, q in ((30, 80, 20, 10), (2000, 10000, 1000, 20))]]))

# 41 topological order
def topo(inp):
    nodes = set(); g = {}; indeg = {}
    for l in inp.split("\n"):
        p = l.split()
        if not p: continue
        if len(p) == 1: nodes.add(p[0]); continue
        a, b = p[0], p[2]  # "a -> b"
        nodes.add(a); nodes.add(b)
        if b not in g.setdefault(a, set()):
            g[a].add(b); indeg[b] = indeg.get(b, 0) + 1
    ready = [n for n in nodes if indeg.get(n, 0) == 0]
    heapq.heapify(ready); order = []
    while ready:
        u = heapq.heappop(ready); order.append(u)
        for v in g.get(u, ()):
            indeg[v] -= 1
            if indeg[v] == 0: heapq.heappush(ready, v)
    if len(order) < len(nodes):
        return "cycle: " + " ".join(sorted(n for n in nodes if n not in set(order)))
    return "\n".join(order)
write("month_topo", "Build order", "month", ["graphs", "sorting", "priority queues"], """
Each non-blank line of the input is either a single task name, or a dependency
`<a> -> <b>` meaning a must come before b. Names have no whitespace. Repeating a
dependency changes nothing.

Output every task, one per line, in an order where each task comes after
everything it depends on. When several tasks are free to go next, take the
smallest name in byte order.

If no such order exists, output instead one line: `cycle: ` followed by, in byte
order and separated by spaces, every task that could not be placed — those
caught in a cycle and those that depend on one, directly or not.
""", cases(topo, ["b -> c\na -> c\nc -> d", "x\ny -> x\nw", "a -> b\nb -> a\nb -> c\nd"]),
    cases(topo, ["solo", "a -> a", "z -> y\ny -> x\nx -> w\nw -> v", "a -> b\na -> b\nb -> c",
                 "B -> a\na -> C\nb", "\n".join(f"t{R.randint(0, 40):02d} -> t{R.randint(0, 40):02d}" for _ in range(60)),
                 "\n".join(f"t{i} -> t{j}" for i in range(30) for j in range(i + 1, 30) if R.random() < 0.1)]))

# 42 maze with keys
def maze(inp):
    rows = [l for l in inp.split("\n") if l]
    h = len(rows); w = max(len(r) for r in rows)
    rows = [r.ljust(w, "#") for r in rows]
    for i in range(h):
        for j in range(w):
            if rows[i][j] == "S": s = (i, j)
    start = (s[0], s[1], 0)
    seen = {start}; frontier = [start]; steps = 0
    while frontier:
        nxt = []
        for i, j, k in frontier:
            if rows[i][j] == "E": return str(steps)
            for di, dj in ((1, 0), (-1, 0), (0, 1), (0, -1)):
                a, b = i + di, j + dj
                if not (0 <= a < h and 0 <= b < w): continue
                c = rows[a][b]
                if c == "#": continue
                nk = k
                if "A" <= c <= "F" and not (k >> (ord(c) - 65)) & 1: continue
                if "a" <= c <= "f": nk = k | (1 << (ord(c) - 97))
                st = (a, b, nk)
                if st not in seen: seen.add(st); nxt.append(st)
        frontier = nxt; steps += 1
    return "-1"
def rmaze(h, w):
    g = [["#" if R.random() < 0.28 else "." for _ in range(w)] for _ in range(h)]
    cells = R.sample([(i, j) for i in range(h) for j in range(w)], 8)
    for ch, (i, j) in zip("SEaAbBcC", cells): g[i][j] = ch
    return "\n".join("".join(r) for r in g)
write("month_maze", "A maze with keys and doors", "month", ["bfs", "bit sets", "2d arrays"], """
The input is a maze, one row per line. Rows may differ in length; treat missing
cells at the end of a short row as walls. Empty lines are ignored.

- `#` wall, `.` floor
- `S` the start (exactly one), `E` an exit (at least one)
- `a` to `f` keys, `A` to `F` doors

Each step moves one cell up, down, left or right, never off the grid or into a
wall. Stepping onto a key picks it up for good. A door can be entered only while
holding its key (`a` opens `A`, and so on). `S`, `E` and keys are floor.

Output the fewest steps from `S` to any `E`, or `-1` if no exit can be reached.
""", cases(maze, ["S..\n.#.\n..E", "S#E", "Sa#\n.#E\n.A."]),
    cases(maze, ["SE", "S.A.E\n#####\na....", "S\n.\n.\nE", "S..b.\n####B\nE.aA.", "S.#\n..#\n###\n..E",
                 rmaze(12, 20), rmaze(25, 40), rmaze(40, 60)]))

# 43 game of life
def life(inp):
    first, _, rest = inp.partition("\n")
    n = int(first)
    g = [list(r) for r in rest.split("\n") if r]
    h, w = len(g), len(g[0]) if g else 0
    for _ in range(n):
        ng = [["." for _ in range(w)] for _ in range(h)]
        for i in range(h):
            for j in range(w):
                c = sum(g[a][b] == "#" for a in range(i - 1, i + 2) for b in range(j - 1, j + 2) if (a, b) != (i, j) and 0 <= a < h and 0 <= b < w)
                if c == 3 or (c == 2 and g[i][j] == "#"): ng[i][j] = "#"
        g = ng
    return "\n".join("".join(r) for r in g)
def rgrid(h, w, p=0.35): return "\n".join("".join("#" if R.random() < p else "." for _ in range(w)) for _ in range(h))
write("month_life", "Game of Life", "month", ["2d arrays", "simulation"], """
The first line of the input is a generation count n (0 or more). The rest is a
rectangular grid, one row per line, of `#` (alive) and `.` (dead); blank lines
are ignored.

Run Conway's Game of Life for n generations and output the final grid in the
same format. Each cell has up to eight neighbours; cells beyond the edge of the
grid count as dead and stay dead (the grid does not grow or wrap). A live cell
with two or three live neighbours survives; a dead cell with exactly three
becomes alive; every other cell is dead in the next generation. All cells update
at once.
""", cases(life, ["1\n.....\n..#..\n..#..\n..#..\n.....", "0\n#.\n.#", "4\n......\n..#...\n...#..\n.###..\n......\n......"]),
    cases(life, ["2\n.....\n..#..\n..#..\n..#..\n.....", "1\n#", "5\n##\n##", "3\n" + rgrid(10, 10), "30\n" + rgrid(30, 40), "100\n" + rgrid(20, 25, 0.5)]))

# 44 bigint
def bigint(inp):
    out = []
    for l in inp.split("\n"):
        p = l.split()
        if len(p) != 3: continue
        a, op, b = int(p[0]), p[1], int(p[2])
        out.append(str(a + b if op == "+" else a - b if op == "-" else a * b))
    return "\n".join(out)
def big(n): return ("-" if R.random() < 0.4 else "") + str(R.randint(1, 9)) + "".join(str(R.randint(0, 9)) for _ in range(n - 1))
write("month_bigint", "Arbitrary-precision arithmetic", "month", ["arrays", "integers", "strings"], """
Each non-blank line of the input is `<a> <op> <b>`, where a and b are decimal
integers of any length with an optional leading `-` and no leading zeros (zero
is `0`), and op is `+`, `-` or `*`. Output the exact result of each line,
written the same way: no leading zeros, `-` only for negative results, never
`-0`.

Numbers in the tests have up to 400 digits. You may not use a big-number
library.
""", cases(bigint, ["99999999999999999999 + 1\n5 - 12\n-3 * 4", "123456789123456789 * 987654321987654321", "0 * -5\n7 - 7"]),
    cases(bigint, ["-1 - -1\n-0 + 0" .replace("-0 + 0", "0 + 0"), "18446744073709551616 - 1\n-9223372036854775808 - 1",
                   "\n".join(f"{big(R.randint(1, 60))} {R.choice('+-*')} {big(R.randint(1, 60))}" for _ in range(30)),
                   f"{big(400)} * {big(400)}\n{big(400)} - {big(399)}\n{big(1)} + {big(400)}", "1 * 1\n10 * 10\n100000 - 99999"]))

# 45 line diff
def diff(inp):
    a_txt, b_txt = sections(inp)
    a = a_txt.split("\n") if a_txt else []
    b = b_txt.split("\n") if b_txt else []
    n, m = len(a), len(b)
    dp = [[0] * (m + 1) for _ in range(n + 1)]
    for i in range(n - 1, -1, -1):
        for j in range(m - 1, -1, -1):
            dp[i][j] = dp[i + 1][j + 1] + 1 if a[i] == b[j] else max(dp[i + 1][j], dp[i][j + 1])
    out = []; i = j = 0
    while i < n or j < m:
        if i < n and j < m and a[i] == b[j]: out.append("  " + a[i]); i += 1; j += 1
        elif i < n and (j == m or dp[i + 1][j] >= dp[i][j + 1]): out.append("- " + a[i]); i += 1
        else: out.append("+ " + b[j]); j += 1
    return "\n".join(out)
def rlines(n): return "\n".join(R.choice(["alpha", "beta", "gamma", "delta", "", "x"]) for _ in range(n))
write("month_diff", "Line diff", "month", ["dynamic programming", "strings"], """
The input is an old text, a line holding exactly `---`, then a new text. Each
text is its lines; a text with nothing in it has no lines (so `---` alone as the
first line means the old text is empty, and as the last line that the new text
is empty).

Output a diff that keeps a longest common subsequence of lines: each line of the
output is `  <line>` (two spaces) for a kept line, `- <line>` for a line only in
the old text, `+ <line>` for a line only in the new text.

Make it deterministic this way. Let L(i, j) be the length of the longest common
subsequence of old lines i.. and new lines j.. (counting from 0). Walk from
i = 0, j = 0: if both lines exist and are equal, keep it and advance both;
otherwise, if an old line remains and either no new line remains or
L(i+1, j) ≥ L(i, j+1), output it as removed and advance i; otherwise output the
new line as added and advance j.

The texts in the tests have up to 300 lines each.
""", cases(diff, ["a\nb\nc\n---\na\nx\nc", "---\nnew", "same\n---\nsame"]),
    cases(diff, ["old\n---", "a\nb\n---\nb\na", "x\ny\nz\n---\nq\nr", "\n\n---\n", rlines(12) + "\n---\n" + rlines(15),
                 rlines(300) + "\n---\n" + rlines(280), "a\nb\nc\nd\n---\nb\nc\nd\ne"]))

# 46 sudoku
def sudoku(inp):
    rows = [l.strip() for l in inp.split("\n") if l.strip()]
    g = [[0 if c == "." else int(c) for c in r] for r in rows]
    def ok(i, j, v):
        for k in range(9):
            if g[i][k] == v or g[k][j] == v: return False
        bi, bj = i // 3 * 3, j // 3 * 3
        return all(g[bi + a][bj + b] != v for a in range(3) for b in range(3))
    for i in range(9):
        for j in range(9):
            v = g[i][j]
            if v:
                g[i][j] = 0
                if not ok(i, j, v): return "no solution"
                g[i][j] = v
    def solve():
        best = None
        for i in range(9):
            for j in range(9):
                if g[i][j] == 0:
                    opts = [v for v in range(1, 10) if ok(i, j, v)]
                    if best is None or len(opts) < len(best[2]): best = (i, j, opts)
        if best is None: return True
        i, j, opts = best
        for v in opts:
            g[i][j] = v
            if solve(): return True
        g[i][j] = 0
        return False
    if not solve(): return "no solution"
    return "\n".join("".join(map(str, r)) for r in g)
P1 = "53..7....\n6..195...\n.98....6.\n8...6...3\n4..8.3..1\n7...2...6\n.6....28.\n...419..5\n....8..79"
P_HARD = "8........\n..36.....\n.7..9.2..\n.5...7...\n....457..\n...1...3.\n..1....68\n..85...1.\n.9....4.."
P2 = "..9748...\n7........\n.2.1.9...\n..7...24.\n.64.1.59.\n.98...3..\n...8.3.2.\n........6\n...2759.."
write("month_sudoku", "Solve a Sudoku", "month", ["backtracking", "2d arrays"], """
The input is a 9×9 Sudoku, nine lines of nine characters, each a digit `1`–`9`
or `.` for an empty cell. Surrounding whitespace and blank lines are ignored.

Fill the empty cells so every row, column and 3×3 box holds each digit once, and
output the solved grid in the same format. If the given digits already break the
rule, or no filling works, output `no solution`. Every puzzle in the tests that
has a solution has exactly one.

Hidden tests include puzzles that defeat naive backtracking; each should take
well under a second.
""", cases(sudoku, [P1, P1.replace("53..7", "55..7"), P2]),
    cases(sudoku, [P_HARD, "12345678.\n........9\n" + "\n".join(["........."] * 7),
                   "\n".join("  " + r + "  " for r in P1.split("\n")), "\n\n" + P2 + "\n\n"]))

# 47 small VM
def vm(inp):
    prog = [l.split() for l in inp.split("\n")]
    regs = {}; out = []; pc = 0; steps = 0
    def val(x): return int(x) if is_int(x) else regs.get(x, 0)
    while 0 <= pc < len(prog):
        steps += 1
        if steps > 100000: out.append("error: step limit"); break
        ins = prog[pc]
        if not ins or ins[0].startswith(";"): pc += 1; continue
        op = ins[0]
        if op == "set": regs[ins[1]] = val(ins[2])
        elif op == "add": regs[ins[1]] = regs.get(ins[1], 0) + val(ins[2])
        elif op == "sub": regs[ins[1]] = regs.get(ins[1], 0) - val(ins[2])
        elif op == "mul": regs[ins[1]] = regs.get(ins[1], 0) * val(ins[2])
        elif op == "div":
            d = val(ins[2])
            if d == 0: out.append(f"error: division by zero at line {pc + 1}"); break
            a = regs.get(ins[1], 0); q = abs(a) // abs(d)
            regs[ins[1]] = q if (a < 0) == (d < 0) else -q
        elif op == "jnz":
            if val(ins[1]) != 0: pc += val(ins[2]); continue
        elif op == "print": out.append(str(val(ins[1])))
        else: out.append(f"error: unknown instruction at line {pc + 1}"); break
        pc += 1
    return "\n".join(out)
FACT = "set n 10\nset acc 1\n; loop\nmul acc n\nsub n 1\njnz n -2\nprint acc"
FIB = "set a 0\nset b 1\nset i 20\nprint a\nset t a\nadd t b\nset a b\nset b t\nsub i 1\njnz i -6"
write("month_vm", "A register machine", "month", ["interpreters", "maps", "enums"], """
The input is a program, one instruction per line, for a machine with named
integer registers. Every register starts at 0. A *value* is either an integer
literal (optional `-`, then digits) or a register name (letters only).

- `set r v` — r = v
- `add r v`, `sub r v`, `mul r v` — r = r + v, r − v, r × v
- `div r v` — r = r ÷ v, truncating toward zero
- `jnz v off` — if v is not 0, jump by off lines (a value; `-2` jumps two lines
  back, `1` is the next line); otherwise go on to the next line
- `print v` — output v on its own line

Blank lines and lines whose first token starts with `;` do nothing but still
occupy a line (jumps count them). The program stops when execution moves
outside the program.

Errors stop the program after whatever it already printed:

- `error: division by zero at line <n>`
- `error: unknown instruction at line <n>`
- `error: step limit` — the 100001st executed line, counting blank and comment
  lines

Lines count from 1. Values stay within a signed 64-bit integer.
""", cases(vm, [FACT, FIB, "set x 7\ndiv x 0\nprint x"]),
    cases(vm, ["", "print 5\nprint x\nset x -3\nprint x\ndiv x 2\nprint x", "jnz 1 0", "foo 1 2", "jnz 1 5\nprint 1",
               "jnz 1 -1", "set a 1\n\n; c\nprint a\njnz a 2\nprint 99\nprint 100", "set s 0\nset i 1000\nadd s i\nsub i 1\njnz i -2\nprint s",
               "set x 100\nset y -7\ndiv x y\nprint x\nset z 2\njnz z z\nprint 1\nprint 2"]))

# 48 union find
def uf(inp):
    parent = {}; size = {}; groups = 0; out = []
    def find(x):
        while parent[x] != x: parent[x] = parent[parent[x]]; x = parent[x]
        return x
    def add(x):
        nonlocal groups
        if x not in parent: parent[x] = x; size[x] = 1; groups += 1
    for l in inp.split("\n"):
        p = l.split()
        if not p: continue
        if p[0] == "union":
            add(p[1]); add(p[2])
            a, b = find(p[1]), find(p[2])
            if a != b: parent[a] = b; size[b] += size[a]; groups -= 1
        elif p[0] == "same":
            out.append("yes" if p[1] in parent and p[2] in parent and find(p[1]) == find(p[2]) or p[1] == p[2] else "no")
        elif p[0] == "size":
            out.append(str(size[find(p[1])]) if p[1] in parent else "1")
        elif p[0] == "groups": out.append(str(groups))
    return "\n".join(out)
write("month_unionfind", "Connected groups", "month", ["union-find", "maps"], """
The input is a list of commands over named items (names have no whitespace).
Blank lines are skipped.

- `union a b` — put a and b in the same group (merging their groups); no
  output. An item exists from the first `union` that names it.
- `same a b` — output `yes` if a and b are in the same group, else `no`. An
  item is always in the same group as itself, even if it doesn't exist yet.
- `size a` — output the number of items in a's group; `1` for an item that
  doesn't exist yet
- `groups` — output the number of groups among existing items

The tests have up to 50000 commands, so each must be close to constant time.
""", cases(uf, ["union a b\nunion c d\nsame a c\nunion b d\nsame a c\nsize a\ngroups", "same x x\nsize x\ngroups", "union a a\ngroups\nsize a"]),
    cases(uf, ["union a b\nunion b a\nunion a b\ngroups\nsize b", "same p q\nunion p q\nsame q p",
               "\n".join(R.choice([f"union u{R.randint(0, 30)} u{R.randint(0, 30)}", f"same u{R.randint(0, 30)} u{R.randint(0, 30)}", f"size u{R.randint(0, 35)}", "groups"]) for _ in range(200)),
               "\n".join(f"union n{i} n{i + 1}" for i in range(20000)) + "\nsame n0 n20000\nsize n500\ngroups\n" + "\n".join(f"same n{R.randint(0, 20000)} n{R.randint(0, 20000)}" for _ in range(20000))]))

# 49 glob
def glob_match(p, s):
    def cls(p, i):
        j = i + 1; neg = False
        if j < len(p) and p[j] == "!": neg = True; j += 1
        items = []; first = True
        while j < len(p) and (p[j] != "]" or first):
            first = False
            if j + 2 < len(p) and p[j + 1] == "-" and p[j + 2] != "]": items.append((p[j], p[j + 2])); j += 3
            else: items.append((p[j], p[j])); j += 1
        if j >= len(p): return None
        return items, neg, j + 1
    from functools import lru_cache
    @lru_cache(None)
    def m(i, k):
        if i == len(p): return k == len(s)
        c = p[i]
        if c == "*": return m(i + 1, k) or (k < len(s) and m(i, k + 1))
        if k == len(s): return False
        if c == "?": return m(i + 1, k + 1)
        if c == "[":
            r = cls(p, i)
            if r is None: return s[k] == "[" and m(i + 1, k + 1)
            items, neg, nxt = r
            hit = any(a <= s[k] <= b for a, b in items)
            return hit != neg and m(nxt, k + 1)
        return c == s[k] and m(i + 1, k + 1)
    return m(0, 0)
def globf(inp):
    out = []
    for l in inp.split("\n"):
        if not l: continue
        p, _, s = l.partition(" ")
        out.append("match" if glob_match(p, s) else "no match")
    return "\n".join(out)
write("month_glob", "Glob matching", "month", ["recursion", "dynamic programming", "strings"], """
Each non-empty line of the input is a pattern, one space, and a text (the text
is everything after the first space and may be empty or contain spaces). Output
`match` if the pattern matches the whole text, else `no match`.

- `*` matches any run of characters, including none
- `?` matches any one character
- `[...]` matches one character from a class: single characters and ranges
  `a-z` (inclusive, by byte value). `[!...]` matches one character *not* in the
  class. A `]` right after `[` or `[!` is a literal member, and a `-` first or
  last in the class is literal. A `[` with no closing `]` is a literal `[`.
- any other character matches itself

There is no escaping. The input is ASCII. Patterns in the tests are up to 40
characters with up to 10 `*`, and texts up to 200 characters; backtracking that
is exponential in the number of `*` will be too slow.
""", cases(globf, ["*.txt notes.txt\n*.txt notes.md\na?c abc", "[a-c]x bx\n[!a-c]x bx\n[]]x ]x", "* \n? "]),
    cases(globf, ["[-a]- --\n[a-]x -x\n[!]]y ]y\n[!]]y zy", "a[b c[b\na[b a[\n[ [", "**** abc\n*a*b*c* xaybzc\n*a*b*c* xaycbz",
                  "a" + "*a" * 10 + "b " + "a" * 200, "?*? a\n?*? ab\n*?*?* a b", "[0-9][0-9][0-9]-* 555-1234\n[0-9]* x9",
                  "hello world hello world\nhello* hello there friend\n*z* "]))

# 50 json path
def jsonq(inp):
    doc, queries = sections(inp)
    try: data = json.loads(doc)
    except Exception: return "error: invalid document"
    out = []
    for q in queries.split("\n"):
        q = q.strip()
        if not q: continue
        cur = data; ok = True
        for tok in re.findall(r"\.([A-Za-z_][A-Za-z0-9_]*)|\[(\d+)\]", q):
            key, idx = tok
            if key and isinstance(cur, dict) and key in cur: cur = cur[key]
            elif idx and isinstance(cur, list) and int(idx) < len(cur): cur = cur[int(idx)]
            else: ok = False; break
        out.append(json.dumps(cur, separators=(",", ":"), ensure_ascii=False) if ok else "not found")
    return "\n".join(out)
DOC = '{\n  "name": "rask",\n  "tags": ["fast", "safe"],\n  "meta": {"stars": 42, "ok": true, "none": null, "nested": {"deep": [1, [2, 3]]}},\n  "empty": {}\n}'
write("month_json", "Query a JSON document", "month", ["parsing", "enums", "recursion"], """
The input is a JSON document, a line holding exactly `---`, then queries.

The document uses this subset of JSON: objects, arrays, strings, integers
(optional `-`, no fraction or exponent), `true`, `false` and `null`, with any
whitespace between tokens. Strings use only the escapes `\\"` and `\\\\`. Object
keys are unique. If the document isn't valid by these rules, output only
`error: invalid document`.

Each query is `$` followed by zero or more steps: `.key` (key is an ASCII letter
or `_`, then letters, digits or `_`) selects an object member, and `[n]` (n a
non-negative decimal integer) selects an array element. Output one line per
non-blank query: the selected value as compact JSON — no whitespace outside
strings, object members in the document's order, strings with `"` and `\\`
escaped — or `not found` if a step doesn't apply.
""", cases(jsonq, [DOC + "\n---\n$.name\n$.tags[1]\n$.meta", DOC + "\n---\n$.meta.nested.deep[1][0]\n$.tags[2]\n$.name.x", '[1, 2\n---\n$']),
    cases(jsonq, [DOC + "\n---\n$\n$.empty\n$.meta.none\n$.meta.ok\n$[0]", '"a \\"quoted\\" \\\\ str"\n---\n$', '{"a": [ ] , "b" : 0, "c": -15}\n---\n$\n$.a[0]',
                  '{"a": 1,}\n---\n$', '{"a": 01}\n---\n$', 'tru\n---\n$', '{"x": {"y": {"z": [[], [[]], {"k": "v"}]}}}\n---\n$.x.y.z[2].k\n$.x.y.z[1][0]\n$.x.y.z[1][0][0]',
                  '{"a": 1} 2\n---\n$', '  \n  42  \n---\n$', '{"a": "two\\\\words"}\n---\n$.a']))
