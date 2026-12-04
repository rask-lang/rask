# SPDX-License-Identifier: (MIT OR Apache-2.0)
from common import write, cases
import random
R = random.Random(11)

def sections(inp):
    lines = inp.split("\n")
    i = lines.index("---")
    return "\n".join(lines[:i]), "\n".join(lines[i + 1:])

# 17 config
def config(inp):
    text, queries = sections(inp)
    cfg = {}
    for line in text.split("\n"):
        s = line.strip()
        if not s or s.startswith("#") or "=" not in s: continue
        k, _, v = s.partition("=")
        cfg[k.strip()] = v.strip()
    out = []
    for q in queries.split("\n"):
        if not q.strip(): continue
        kind, _, key = q.strip().partition(" ")
        if key not in cfg: out.append(f"missing key: {key}"); continue
        v = cfg[key]
        if kind == "text": out.append(v)
        else:
            try:
                if not (v.lstrip("-").isdigit() and v.count("-") <= 1 and (not v.startswith("-") or len(v) > 1) and "-" not in v[1:]): raise ValueError
                out.append(str(int(v)))
            except ValueError: out.append(f"not a number for {key}: {v}")
    return "\n".join(out)
CFG = "# server\nname = web\nport=8080\n\nport = 9090\ndebug\n  # indented comment\nretries = -3\nratio = 1.5\nempty =\n"
write("week_config", "Read a key=value config", "week", ["strings", "maps", "errors"], """
The input is a config file, then a line holding exactly `---`, then queries.

The config has one `key=value` pair per line. Blank lines and lines whose first
non-blank character is `#` are skipped, and so is any line with no `=`. The key
is everything before the first `=`, the value everything after it, both with
surrounding whitespace trimmed. A repeated key takes its last value. A value may
be empty.

Each query line is `text <key>` or `number <key>`, where the key is the rest of
the line after the first space. Output one line per query:

- `text`: the value
- `number`: the value as a decimal integer, optionally with a leading `-`. Print
  it back without leading zeros. If the value isn't an integer, output
  `not a number for <key>: <value>`
- if the key isn't in the config, either query outputs `missing key: <key>`
""", cases(config, [CFG + "---\ntext name\nnumber port\nnumber host",
                    "a=1\n---\nnumber a\ntext a", "x = hello world\n---\nnumber x"]),
    cases(config, [CFG + "---\nnumber retries\nnumber ratio\ntext empty\nnumber empty\ntext debug",
                   "k=v=w\n---\ntext k", "#a=1\n---\ntext a\ntext #a", "n = 007\nm = -0\nz = +5\nq = 1 2\n---\nnumber n\nnumber m\nnumber z\nnumber q",
                   "  spaced key  =  spaced value  \n---\ntext spaced key", "---\ntext anything",
                   "a=1\na=2\na=\n---\ntext a\nnumber a", "neg=-\n---\nnumber neg"]))

# 18 csv
def csv(inp):
    rows = []
    for line in inp.split("\n")[1:]:
        if not line.strip(): continue
        f = line.split(",")
        if len(f) != 2: continue
        name, score = f[0].strip(), f[1].strip()
        try:
            if not score.lstrip("-").isdigit() or score.count("-") > 1 or ("-" in score and not score.startswith("-")): raise ValueError
            rows.append((name, int(score)))
        except ValueError: continue
    if not rows: return "rows 0\ntotal 0\nbest none"
    best = rows[0]
    for r in rows:
        if r[1] > best[1]: best = r
    return f"rows {len(rows)}\ntotal {sum(r[1] for r in rows)}\nbest {best[0]} {best[1]}"
write("week_csv", "Read a forgiving CSV", "week", ["strings", "parsing", "structs"], """
The input is a two-column CSV. The first line is a header and is always
skipped. Every other line is `name,score`.

Read it forgivingly: skip blank lines, lines that don't split into exactly two
comma-separated fields, and lines whose score (after trimming whitespace) isn't
a decimal integer with an optional leading `-`. Trim whitespace around both
fields.

Output three lines:

```
rows <how many rows were kept>
total <sum of their scores>
best <name> <score>
```

`best` is the row with the highest score; on a tie, the earliest row wins. With
no rows kept, the last line is `best none`.
""", cases(csv, ["name,score\nada,90\nbob,85\ncy,90", "name,score\n", "name,score\nx,1,2\ny,abc\n z , -4 "]),
    cases(csv, ["name,score\n\n\nann,3", "name,score\na,-1\nb,-2", "header only", "name,score\na,1.5\nb,+2\nc,2-\nd,--3\ne,",
                "name,score\n" + "\n".join(f"p{i},{R.randint(-100, 100)}" for i in range(60)), "name,score\n,5\nq,7"]))

# 19 inventory
def inv(inp):
    items, queries = sections(inp)
    db = []
    for l in items.split("\n"):
        if not l.strip(): continue
        name, sku, price = [x.strip() for x in l.split("|")]
        db.append((name, sku or None, int(price)))
    out = []
    for q in queries.split("\n"):
        if not q.strip(): continue
        cmd, _, arg = q.partition(" ")
        if cmd == "labels":
            out.append(", ".join(f"{n} ({s})" if s else n for n, s, _ in db))
            continue
        hit = next((it for it in db if it[0] == arg), None)
        if cmd == "sku": out.append(hit[1] if hit and hit[1] else "unknown")
        elif cmd == "price": out.append(str(hit[2]) if hit else "-1")
    return "\n".join(out)
ITEMS = "bolt | B-100 | 25\nnut |  | 10\nwasher | W-7 | 5\nnut | N-2 | 12\n"
write("week_inventory", "An inventory with missing fields", "week", ["optionals", "structs", "strings"], """
The input is an inventory, a line holding exactly `---`, then queries.

Each inventory line is `name | sku | price`, with whitespace around each field
to be trimmed. The SKU may be empty, meaning the item has none. The price is an
integer number of cents. Names can repeat; a lookup by name always means the
first item with that name.

Queries, one per line, each producing one line of output:

- `sku <name>` — the item's SKU, or `unknown` if there's no such item or it has
  no SKU
- `price <name>` — the price, or `-1` if there's no such item
- `labels` — every item in order, as `name (sku)` or just `name` when it has no
  SKU, joined by `, `
""", cases(inv, [ITEMS + "---\nsku bolt\nsku nut\nprice washer\nprice screw", ITEMS + "---\nlabels", "a | | 1\n---\nsku a\nsku b"]),
    cases(inv, [ITEMS + "---\nprice nut\nsku washer\nlabels\nsku screw", "x|y|0\n---\nprice x\nlabels",
                "---\nlabels\nprice a", "big item | SKU 9 | 100000\n---\nsku big item\nprice big item",
                "\n".join(f"item{i % 7} | {'S' + str(i) if i % 3 else ''} | {i * 10}" for i in range(20)) + "\n---\n" + "\n".join(f"sku item{i}\nprice item{i}" for i in range(9)) + "\nlabels"]))

# 20 roster
def roster(inp):
    people_txt, queries = sections(inp)
    people = []
    for l in people_txt.split("\n"):
        if not l.strip(): continue
        n, a, c = l.split(",")
        people.append((n.strip(), int(a), c.strip()))
    out = []
    for q in queries.split("\n"):
        if not q.strip(): continue
        cmd, _, arg = q.partition(" ")
        if cmd == "by_age": out.append(" ".join(p[0] for p in sorted(people, key=lambda p: p[1])))
        elif cmd == "city": out.append(" ".join(p[0] for p in people if p[2] == arg))
        elif cmd == "average":
            out.append(f"{sum(p[1] for p in people) / len(people):.2f}" if people else "0.00")
        elif cmd == "oldest":
            if not people: out.append("none")
            else:
                best = people[0]
                for p in people:
                    if p[1] > best[1]: best = p
                out.append(best[0])
    return "\n".join(out)
PEOPLE = "ada,36,London\nbob,25,Paris\ncy,36,Oslo\ndee,19,London\neve,25,Paris"
write("week_roster", "Sort and filter a roster", "week", ["sorting", "closures", "structs"], """
The input is a list of people, a line holding exactly `---`, then queries.

Each person line is `name,age,city` (age is a non-negative integer; trim
whitespace around name and city). Each query produces one line:

- `by_age` — every name, youngest first, separated by single spaces. People of
  the same age keep their original order.
- `city <city>` — the names of everyone in that city, in input order, separated
  by spaces (an empty line if nobody lives there)
- `average` — the mean age with exactly two digits after the decimal point;
  `0.00` when there are no people
- `oldest` — the name of the oldest person, the earliest one on a tie; `none`
  when there are no people
""", cases(roster, [PEOPLE + "\n---\nby_age\ncity London\naverage\noldest", PEOPLE + "\n---\ncity Rome", "---\naverage\noldest\nby_age"]),
    cases(roster, [PEOPLE + "\n---\ncity Paris\nby_age\nby_age", "solo,0,Nowhere\n---\naverage\noldest\nby_age",
                   "\n".join(f"p{i},{R.randint(0, 9)},{R.choice(['A', 'B', 'C'])}" for i in range(40)) + "\n---\nby_age\ncity A\ncity B\naverage\noldest",
                   " x , 3 , New York \n---\ncity New York", "a,1,X\nb,2,X\n---\naverage"]))

# 21 rpn
def rpn(inp):
    out = []
    for l in inp.split("\n"):
        toks = l.split()
        if not toks: out.append("error: empty expression"); continue
        st = []; err = None
        for t in toks:
            if t in "+-*" and len(t) == 1:
                if len(st) < 2: err = "not enough operands"; break
                b = st.pop(); a = st.pop()
                st.append(a + b if t == "+" else a - b if t == "-" else a * b)
            else:
                try:
                    if not (t.lstrip("-").isdigit() and t.count("-") <= 1 and (t[0] == "-" or "-" not in t)): raise ValueError
                    st.append(int(t))
                except ValueError: err = f"bad token: {t}"; break
        if err is None and len(st) > 1: err = "leftover operands"
        out.append(f"error: {err}" if err else str(st[0]))
    return "\n".join(out)
write("week_rpn", "Evaluate reverse Polish notation", "week", ["enums", "errors", "stacks"], """
Each line of the input is one reverse-Polish expression: integers and the
operators `+`, `-` and `*`, separated by whitespace. Operands accumulate on a
stack; an operator pops two and pushes the result. `3 4 +` is 7 and
`5 1 2 + *` is 15. The operator takes the two most recent operands in the order
they were pushed, so `5 3 -` is 2, not -2. An integer may have a leading `-`
(`-3`); a lone `-` is the operator.

Output one line per input line: the value, or one of these errors:

- `error: empty expression` — the line has no tokens
- `error: not enough operands` — an operator found fewer than two values waiting
- `error: leftover operands` — more than one value left at the end
- `error: bad token: <token>` — a token that is neither an integer nor an
  operator

Report the first error met while reading left to right; `leftover operands` is
only checked at the end. Values fit in a signed 64-bit integer.
""", cases(rpn, ["3 4 +\n5 1 2 + *\n5 3 -", "+\n1 2", "2 x *"]),
    cases(rpn, ["", "   ", "-3 -4 *\n-3 4 -", "1 +\n1 2 3 + + +", "1 2 3\n1 2 / 3", "10 2 - 3 -\n2 3 4 * +",
                "1000000 1000000 *\n0 0 -", "7\n-0", "1 2 + x", "4 --5 +"]))

# 22 shapes
import math
def shapes(inp):
    items = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        p = l.split()
        kind = p[0]; nums = list(map(float, p[1:]))
        if kind == "circle": a = 3.14159 * nums[0] * nums[0]
        elif kind == "rectangle": a = nums[0] * nums[1]
        else: a = 0.5 * nums[0] * nums[1]
        items.append((kind, a))
    out = [f"{k} {a:.2f}" for k, a in items]
    total = sum(a for _, a in items)
    out.append(f"total {total:.2f}")
    if items:
        best = items[0]
        for it in items:
            if it[1] > best[1]: best = it
        out.append(f"largest {best[0]}")
    else: out.append("largest none")
    return "\n".join(out)
write("week_shapes", "Areas of mixed shapes", "week", ["interfaces", "floats", "formatting"], """
Each non-blank line of the input is a shape:

- `circle <radius>`
- `rectangle <width> <height>`
- `triangle <base> <height>`

The numbers are non-negative decimals. Use 3.14159 for pi. Output one line per
shape, `<kind> <area>`, then `total <sum of areas>`, then
`largest <kind>` naming the shape with the biggest area — the earliest on a tie,
`none` if there are no shapes. Every area and the total have exactly two digits
after the decimal point.
""", cases(shapes, ["circle 1\nrectangle 3 4\ntriangle 3 4", "", "rectangle 2 2\nrectangle 4 1"]),
    cases(shapes, ["circle 0", "triangle 10 10\nrectangle 5 10\ncircle 2.5", "circle 0.5\ncircle 0.5",
                   "\n".join(R.choice(["circle " + str(R.randint(1, 20) / 4), "rectangle " + str(R.randint(1, 30) / 2) + " " + str(R.randint(1, 9)), "triangle " + str(R.randint(1, 9)) + " " + str(R.randint(1, 9))]) for _ in range(25)),
                   "\n\ntriangle 1 1\n"]))

# 23 stack machine
def stackm(inp):
    st = []; out = []
    for l in inp.split("\n"):
        p = l.split()
        if not p: continue
        c = p[0]
        if c == "push": st.append(int(p[1]))
        elif c == "pop": out.append(str(st.pop()) if st else "empty")
        elif c == "peek": out.append(str(st[-1]) if st else "empty")
        elif c == "size": out.append(str(len(st)))
        elif c == "dup":
            if st: st.append(st[-1])
            else: out.append("empty")
        elif c == "swap":
            if len(st) >= 2: st[-1], st[-2] = st[-2], st[-1]
            else: out.append("too few")
        elif c == "dump": out.append(" ".join(map(str, st)) if st else "(empty)")
    return "\n".join(out)
write("week_stack", "A stack machine", "week", ["generics", "stacks", "optionals"], """
The input is a list of commands, one per line, run in order against a stack of
integers that starts empty. Blank lines are skipped.

- `push <n>` — push n (fits in a signed 64-bit integer); no output
- `pop` — remove the top and output it
- `peek` — output the top without removing it
- `size` — output how many values are on the stack
- `dup` — push a copy of the top; no output
- `swap` — exchange the top two values; no output
- `dump` — output the whole stack bottom to top, separated by spaces, or
  `(empty)`

`pop`, `peek` and `dup` on an empty stack output `empty` and change nothing.
`swap` with fewer than two values outputs `too few` and changes nothing.
""", cases(stackm, ["push 1\npush 2\npeek\npop\npop\npop", "push 5\ndup\nsize\ndump", "swap\ndump"]),
    cases(stackm, ["push 1\nswap\npush 2\nswap\ndump", "dup\npeek\nsize", "push -9223372036854775807\npeek",
                   "\n".join(R.choice(["push " + str(R.randint(-50, 50)), "pop", "peek", "size", "dup", "swap", "dump"]) for _ in range(120)),
                   "\n\npush 3\n\npop\n"]))

# 24 bank ledger
def bank(inp):
    acc = {}; out = []
    for l in inp.split("\n"):
        p = l.split()
        if not p: continue
        c = p[0]
        if c == "open":
            if p[1] in acc: out.append(f"error: {p[1]} already exists")
            else: acc[p[1]] = 0
        elif c == "deposit":
            if p[1] not in acc: out.append(f"error: no account {p[1]}")
            elif int(p[2]) <= 0: out.append("error: amount must be positive")
            else: acc[p[1]] += int(p[2])
        elif c == "withdraw":
            if p[1] not in acc: out.append(f"error: no account {p[1]}")
            elif int(p[2]) <= 0: out.append("error: amount must be positive")
            elif acc[p[1]] < int(p[2]): out.append(f"error: insufficient funds in {p[1]}")
            else: acc[p[1]] -= int(p[2])
        elif c == "transfer":
            a, b, n = p[1], p[2], int(p[3])
            if a not in acc: out.append(f"error: no account {a}")
            elif b not in acc: out.append(f"error: no account {b}")
            elif n <= 0: out.append("error: amount must be positive")
            elif acc[a] < n: out.append(f"error: insufficient funds in {a}")
            else: acc[a] -= n; acc[b] += n
        elif c == "balance":
            out.append(f"{p[1]} {acc[p[1]]}" if p[1] in acc else f"error: no account {p[1]}")
        elif c == "report":
            out.extend(f"{k} {acc[k]}" for k in sorted(acc))
    return "\n".join(out)
write("week_bank", "A bank ledger", "week", ["maps", "errors", "enums"], """
The input is a list of commands, one per line, against a set of accounts that
starts empty. Names are single words; amounts are integers. Blank lines are
skipped.

- `open <name>` — create an account with balance 0
- `deposit <name> <amount>`
- `withdraw <name> <amount>`
- `transfer <from> <to> <amount>`
- `balance <name>` — output `<name> <balance>`
- `report` — output `<name> <balance>` for every account, one per line, sorted
  by name (byte order)

A command that can't be carried out changes nothing and outputs one error line.
Check in this order and report the first that applies:

1. `error: <name> already exists` — `open` of an existing account
2. `error: no account <name>` — for `transfer`, check the source first
3. `error: amount must be positive` — zero or negative amount
4. `error: insufficient funds in <name>` — a withdrawal or transfer larger than
   the balance

A transfer from an account to itself follows the same rules and leaves the
balance unchanged.
""", cases(bank, ["open ann\ndeposit ann 100\nwithdraw ann 30\nbalance ann", "open a\nopen a\nwithdraw a 1\nbalance b",
                  "open x\nopen y\ndeposit x 50\ntransfer x y 20\nreport"]),
    cases(bank, ["deposit nobody 5\ntransfer a b 1", "open a\ndeposit a 0\ndeposit a -5\nwithdraw a 0\nbalance a",
                 "open a\nopen b\ntransfer a c 5\ntransfer c a 5\ntransfer a b 0\ntransfer a b 1\nreport",
                 "open a\ndeposit a 10\ntransfer a a 10\ntransfer a a 11\nbalance a",
                 "open zed\nopen Amy\nopen bob\nreport", "report",
                 "\n".join(["open a", "open b", "open c"] + [R.choice([f"deposit {R.choice('abcd')} {R.randint(-5, 50)}", f"withdraw {R.choice('abc')} {R.randint(1, 60)}", f"transfer {R.choice('abc')} {R.choice('abc')} {R.randint(0, 40)}", f"balance {R.choice('abcd')}"]) for _ in range(80)] + ["report"])]))

# 25 matrix
def matrix(inp):
    blocks = [b for b in inp.split("\n\n")]
    def parse(b): return [list(map(int, r.split())) for r in b.strip().split("\n")]
    A, B = parse(blocks[0]), parse(blocks[1])
    if len(A[0]) != len(B): return "error: shapes do not match"
    C = [[sum(A[i][k] * B[k][j] for k in range(len(B))) for j in range(len(B[0]))] for i in range(len(A))]
    return "\n".join(" ".join(map(str, r)) for r in C)
def mk(r, c, lo=-9, hi=9): return "\n".join(" ".join(str(R.randint(lo, hi)) for _ in range(c)) for _ in range(r))
write("week_matrix", "Multiply two matrices", "week", ["arrays", "nested loops"], """
The input is two integer matrices separated by one blank line. Each matrix is
one row per line, entries separated by single spaces; every row of a matrix has
the same length, and each matrix has at least one row.

Output their product A × B, one row per line, entries separated by single
spaces. If A's column count differs from B's row count, output
`error: shapes do not match` instead. Entries and every intermediate sum fit in
a signed 64-bit integer.
""", cases(matrix, ["1 2\n3 4\n\n5 6\n7 8", "1 2 3\n\n4\n5\n6", "1 2\n\n1 2"]),
    cases(matrix, ["7\n\n-3", "1\n2\n3\n\n4 5 6", mk(4, 5) + "\n\n" + mk(5, 3), mk(3, 3) + "\n\n" + mk(2, 3),
                   mk(10, 10, -1000, 1000) + "\n\n" + mk(10, 10, -1000, 1000), "0 0\n0 0\n\n1 1\n1 1"]))

# 26 brackets
def brackets(inp):
    out = []
    pairs = {")": "(", "]": "[", "}": "{"}
    for l in inp.split("\n"):
        st = []; res = None
        for i, ch in enumerate(l):
            if ch in "([{": st.append((ch, i))
            elif ch in ")]}":
                if not st or st[-1][0] != pairs[ch]: res = f"unexpected {ch} at {i + 1}"; break
                st.pop()
        if res is None: res = "ok" if not st else f"unclosed {st[-1][0]} at {st[-1][1] + 1}"
        out.append(res)
    return "\n".join(out)
write("week_brackets", "Check brackets", "week", ["stacks", "strings"], """
For each line of the input, check that its brackets `()`, `[]` and `{}` are
balanced and properly nested. Every other character is ignored. Output one line
per input line:

- `ok`
- `unexpected <char> at <column>` — the first closing bracket that has no
  matching opener, or closes the wrong kind
- `unclosed <char> at <column>` — no unexpected closer, but an opener was never
  closed; report the innermost one, the one opened last

Columns count characters from 1. Every line counts, including blank ones (a
blank line is `ok`). The input is ASCII.
""", cases(brackets, ["(a[b]{c})\n(]\n((x)", "", "{[()()]}\n)"]),
    cases(brackets, ["([)]", "((((", "a(b)c]d", "[{}](", "}{", "no brackets at all\n\n()", "\n".join("".join(R.choice("()[]{}ab") for _ in range(R.randint(1, 30))) for _ in range(30))]))

# 27 word wrap
def wrap(inp):
    first, _, text = inp.partition("\n")
    w = int(first)
    words = text.split()
    lines = []; cur = ""
    for word in words:
        if not cur: cur = word
        elif len(cur) + 1 + len(word) <= w: cur += " " + word
        else: lines.append(cur); cur = word
    if cur: lines.append(cur)
    return "\n".join(lines)
LOREM = "the quick brown fox jumps over the lazy dog and keeps running until the sun goes down behind the hills"
write("week_wordwrap", "Word wrap", "week", ["strings", "greedy"], """
The first line of the input is a positive integer width. The rest of the input
is text. Split the text into words on any whitespace (newlines included), then
lay the words out greedily: put as many words on a line as fit, separated by
single spaces, with each line at most width characters. A word longer than the
width goes on a line of its own, unbroken.

Output the lines. Text with no words produces no output. The text is ASCII.
""", cases(wrap, ["10\nthe quick brown fox jumps", "5\nabcdefgh ij", "20\n"]),
    cases(wrap, ["1\na b c", "3\nabc abc", "4\nabc abc", "15\n" + LOREM, "40\n" + LOREM.replace(" ", "\n  "), "8\n   lead and trail   ", "100\n" + LOREM]))

# 28 intervals
def merge(inp):
    iv = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        a, b = map(int, l.split())
        iv.append((min(a, b), max(a, b)))
    iv.sort()
    out = []
    for a, b in iv:
        if out and a <= out[-1][1]: out[-1][1] = max(out[-1][1], b)
        else: out.append([a, b])
    return "\n".join(f"{a} {b}" for a, b in out)
write("week_intervals", "Merge intervals", "week", ["sorting", "arrays"], """
Each non-blank line of the input is a closed interval: two integers separated
by a space. If the first is larger than the second, the interval runs from the
smaller to the larger.

Merge every pair of intervals that overlap or touch at an endpoint (`1 3` and
`3 5` merge to `1 5`; `1 2` and `3 4` stay apart). Output the merged intervals
in ascending order, one per line, as `start end`.
""", cases(merge, ["1 3\n2 6\n8 10\n15 18", "1 4\n4 5", "5 1"]),
    cases(merge, ["", "1 2\n3 4", "1 10\n2 3\n4 5", "-5 -1\n-1 0\n10 20\n0 0", "7 7\n7 7",
                  "\n".join(f"{R.randint(-100, 100)} {R.randint(-100, 100)}" for _ in range(50))]))

# 29 lru cache
from collections import OrderedDict
def lru(inp):
    lines = inp.split("\n")
    cap = int(lines[0]); c = OrderedDict(); out = []
    for l in lines[1:]:
        p = l.split()
        if not p: continue
        if p[0] == "put":
            k, v = p[1], p[2]
            if k in c: c.move_to_end(k)
            c[k] = v
            if len(c) > cap:
                old, _ = c.popitem(last=False)
                out.append(f"evict {old}")
        elif p[0] == "get":
            if p[1] in c: c.move_to_end(p[1]); out.append(c[p[1]])
            else: out.append("miss")
        elif p[0] == "keys":
            out.append(" ".join(reversed(c.keys())) if c else "(empty)")
    return "\n".join(out)
write("week_lru", "An LRU cache", "week", ["maps", "data structures"], """
The first line of the input is the cache capacity, a positive integer. Each
following line is a command against a least-recently-used cache of string keys
and string values (single words). Blank lines are skipped.

- `put <key> <value>` — store the value. If the key is new and the cache is
  now over capacity, remove the least recently used key and output
  `evict <key>`. No output otherwise.
- `get <key>` — output the value, or `miss`
- `keys` — output the keys from most to least recently used, separated by
  spaces, or `(empty)`

Both `put` and a successful `get` make the key the most recently used.
""", cases(lru, ["2\nput a 1\nput b 2\nget a\nput c 3\nget b\nkeys", "1\nput x 1\nput x 2\nget x", "3\nkeys\nget z"]),
    cases(lru, ["1\nput a 1\nput b 2\nput c 3\nkeys", "2\nput a 1\nput b 2\nput a 3\nput c 4\nkeys\nget a",
                "3\nput a 1\nput b 2\nput c 3\nget a\nget b\nput d 4\nkeys",
                "4\n" + "\n".join(R.choice([f"put k{R.randint(0, 7)} v{R.randint(0, 99)}", f"get k{R.randint(0, 7)}", "keys"]) for _ in range(150))]))

# 30 dates
import datetime
def dates(inp):
    out = []
    names = ["Monday","Tuesday","Wednesday","Thursday","Friday","Saturday","Sunday"]
    def pd(s):
        try:
            y, m, d = s.split("-")
            if len(y) != 4 or len(m) != 2 or len(d) != 2: return None
            return datetime.date(int(y), int(m), int(d))
        except Exception: return None
    for l in inp.split("\n"):
        p = l.split()
        if not p: continue
        if p[0] == "weekday":
            d = pd(p[1]); out.append(names[d.weekday()] if d else f"invalid date: {p[1]}")
        else:
            a, b = pd(p[1]), pd(p[2])
            if not a: out.append(f"invalid date: {p[1]}")
            elif not b: out.append(f"invalid date: {p[2]}")
            else: out.append(str((b - a).days))
    return "\n".join(out)
write("week_dates", "Calendar arithmetic", "week", ["integers", "validation"], """
Each non-blank line of the input is a query on dates written `YYYY-MM-DD`
(exactly four, two and two digits) in the proleptic Gregorian calendar, years
0001 through 9999:

- `weekday <date>` — output the day of the week in English, capitalized
  (`Monday` … `Sunday`)
- `between <date1> <date2>` — output the number of days from date1 to date2,
  negative when date2 is earlier

A date that doesn't exist (`2023-02-29`, `2024-13-01`) or isn't written in that
shape outputs `invalid date: <text>` instead; for `between`, report the first
invalid one. Leap years follow the Gregorian rule: divisible by 4, except
centuries, except centuries divisible by 400.

You may not use a date library.
""", cases(dates, ["weekday 2024-03-15\nbetween 2024-01-01 2024-12-31", "weekday 2023-02-29", "between 2000-03-01 2000-02-28"]),
    cases(dates, ["weekday 0001-01-01\nweekday 9999-12-31", "between 0001-01-01 9999-12-31", "weekday 1900-02-29\nweekday 2000-02-29",
                  "between 2024-1-01 2024-01-02\nbetween 2024-01-01 2024-02-30", "weekday 1970-01-01\nweekday 2038-01-19",
                  "\n".join(f"between {datetime.date(R.randint(1, 9999), R.randint(1, 12), R.randint(1, 28))} {datetime.date(R.randint(1, 9999), R.randint(1, 12), R.randint(1, 28))}".replace(" ", " ") for _ in range(10)),
                  "weekday 2024-00-10\nweekday 2024-04-31\nweekday abcd-ef-gh"]))

# 31 grid paths
def grid(inp):
    rows = [l for l in inp.split("\n") if l.strip()]
    h, w = len(rows), len(rows[0])
    M = 1_000_000_007
    dp = [[0] * w for _ in range(h)]
    for i in range(h):
        for j in range(w):
            if rows[i][j] == "#": continue
            if i == 0 and j == 0: dp[i][j] = 1; continue
            dp[i][j] = ((dp[i - 1][j] if i else 0) + (dp[i][j - 1] if j else 0)) % M
    return str(dp[h - 1][w - 1])
def mkgrid(h, w, p):
    g = [["#" if R.random() < p else "." for _ in range(w)] for _ in range(h)]
    return "\n".join("".join(r) for r in g)
write("week_grid_paths", "Count grid paths", "week", ["dynamic programming", "2d arrays"], """
The input is a rectangular grid, one row per line, of `.` (open) and `#`
(blocked). Count the paths from the top-left cell to the bottom-right cell that
move only right or down and never enter a blocked cell. Output the count modulo
1000000007.

If either corner is blocked the answer is 0. A 1×1 open grid has one path.
""", cases(grid, ["...\n...\n...", "..#\n...\n#..", "#."]),
    cases(grid, [".", "#", "..\n.#", ".." * 1, "." * 50 + "\n" + "." * 50, "\n".join("." * 60 for _ in range(60)), mkgrid(40, 40, 0.15).replace("#", ".", 1)[:0] + "." + mkgrid(40, 40, 0.15)[1:-1] + ".", mkgrid(8, 30, 0.3)]))

# 32 tokenizer
def tokenize(inp):
    out = []
    for l in inp.split("\n"):
        toks = []; i = 0; err = None
        while i < len(l):
            ch = l[i]
            if ch in " \t": i += 1; continue
            if ch.isdigit():
                j = i
                while j < len(l) and l[j].isdigit(): j += 1
                if j < len(l) and l[j] == "." and j + 1 < len(l) and l[j + 1].isdigit():
                    j += 1
                    while j < len(l) and l[j].isdigit(): j += 1
                toks.append(f"NUM({l[i:j]})"); i = j
            elif ch.isalpha() or ch == "_":
                j = i
                while j < len(l) and (l[j].isalnum() or l[j] == "_"): j += 1
                toks.append(f"IDENT({l[i:j]})"); i = j
            elif l[i:i + 2] in ("==", "!=", "<=", ">=", "**"):
                toks.append(f"OP({l[i:i + 2]})"); i += 2
            elif ch in "+-*/%<>=!":
                toks.append(f"OP({ch})"); i += 1
            elif ch in "()":
                toks.append("LPAREN" if ch == "(" else "RPAREN"); i += 1
            else:
                err = f"error: unexpected '{ch}' at {i + 1}"; break
        out.append(err if err else " ".join(toks))
    return "\n".join(out)
write("week_tokenizer", "Tokenize expressions", "week", ["enums", "strings", "lexing"], """
Each line of the input is an expression. Split it into tokens and output them on
one line, separated by single spaces, as:

- `NUM(<text>)` — digits, optionally followed by `.` and at least one more digit
  (`3`, `3.25`). `3.` is the number `3` followed by an unexpected `.`.
- `IDENT(<text>)` — an ASCII letter or `_`, then any ASCII letters, digits or `_`
- `OP(<text>)` — one of `==` `!=` `<=` `>=` `**`, or one of `+ - * / % < > = !`.
  Always take the two-character operator when it matches.
- `LPAREN` and `RPAREN` for `(` and `)`

Spaces and tabs separate tokens and are otherwise ignored. At the first other
character, output `error: unexpected '<char>' at <column>` for that line instead
(columns count from 1). An empty line outputs an empty line. The input is ASCII.
""", cases(tokenize, ["x1 = (a + 3.5) * b_2", "a<=b!=c**2", "1 + $"]),
    cases(tokenize, ["", "3.", "3.x", "  42  ", "_ __ a_b9", "!!==", "(((x)))", "1.2.3", "a\tb", "9 ; 9", ">=<=>"]))

# 33 bar chart
def bars(inp):
    rows = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        name, val = l.rsplit(" ", 1)
        rows.append((name.strip(), int(val)))
    if not rows: return ""
    w = max(len(n) for n, _ in rows); mx = max(v for _, v in rows)
    out = []
    for n, v in rows:
        n_hash = 0 if mx == 0 else (v * 20 + mx // 2) // mx
        out.append(f"{n.ljust(w)} | {'#' * n_hash} {v}")
    return "\n".join(out)
write("week_bar_chart", "Text bar chart", "week", ["strings", "formatting", "integers"], """
Each non-blank line of the input is a label and a non-negative integer value,
separated by the last space on the line (the label may contain spaces). Draw a
horizontal bar chart, one line per input row in input order:

```
<label padded with spaces to the longest label's length> | <bar> <value>
```

The bar is `#` repeated round(value × 20 / max) times, where max is the largest
value; round halves up, using integer arithmetic. If max is 0 every bar is empty
(the line then has two spaces between `|` and the value). Labels are ASCII.
""", cases(bars, ["apples 10\nkiwi 5\nbananas 20", "a 0\nb 0", "x 3"]),
    cases(bars, ["", "one 1\ntwo 2\nthree 3", "long label here 7\nx 40", "a 1\nb 40", "\n".join(f"item {i} {R.randint(0, 1000)}" for i in range(15)), "z 999999999"]))

# 34 spreadsheet columns
def col_name(n):
    s = ""
    while n > 0:
        n -= 1; s = chr(65 + n % 26) + s; n //= 26
    return s
def col_num(s):
    n = 0
    for ch in s: n = n * 26 + ord(ch) - 64
    return n
def cols(inp):
    out = []
    for l in inp.split("\n"):
        l = l.strip()
        if not l: continue
        if l.isdigit(): out.append(col_name(int(l)) if int(l) > 0 else "error")
        elif all("A" <= c <= "Z" for c in l): out.append(str(col_num(l)))
        else: out.append("error")
    return "\n".join(out)
write("week_columns", "Spreadsheet column names", "week", ["integers", "strings"], """
Spreadsheet columns are named A, B, …, Z, AA, AB, …, AZ, BA, … ZZ, AAA, and so
on: column 1 is A, 26 is Z, 27 is AA, 702 is ZZ, 703 is AAA.

Each non-blank line of the input is either a positive decimal number, which you
convert to its column name, or a name made only of uppercase ASCII letters,
which you convert to its number. Output one line per input line. Anything else
(0, lowercase, mixed letters and digits) outputs `error`. Numbers and results
fit in a signed 64-bit integer.
""", cases(cols, ["1\n28\nAB", "702\nZZ\n703", "0"]),
    cases(cols, ["26\nZ\n27\nAA", "16384\nXFD", "abc\nA1", "18278\nZZZ\n18279", "\n".join(str(R.randint(1, 10**9)) for _ in range(10)),
                 "\n".join(col_name(R.randint(1, 10**8)) for _ in range(10)), "FXSHRXW"]))

# 35 todo list
def todo(inp):
    items = []; nid = 1; out = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        cmd, _, rest = l.partition(" ")
        if cmd == "add":
            items.append({"id": nid, "text": rest, "done": False}); out.append(f"added {nid}"); nid += 1
        elif cmd in ("done", "remove"):
            try: i = int(rest)
            except ValueError: i = None
            it = next((x for x in items if x["id"] == i), None)
            if it is None: out.append(f"error: no item {rest}"); continue
            if cmd == "done": it["done"] = True
            else: items.remove(it)
        elif cmd == "list":
            sel = [x for x in items if rest == "" or (rest == "open" and not x["done"]) or (rest == "done" and x["done"])]
            if not sel: out.append("(nothing)")
            for x in sel: out.append(f"{x['id']} [{'x' if x['done'] else ' '}] {x['text']}")
    return "\n".join(out)
write("week_todo", "A todo list", "week", ["structs", "vectors", "parsing"], """
The input is a list of commands, one per line, against a todo list that starts
empty. Blank lines are skipped.

- `add <text>` — add an item with the rest of the line as its text; items get
  ids 1, 2, 3, … in order, and an id is never reused. Output `added <id>`.
- `done <id>` — mark the item done; no output
- `remove <id>` — delete the item; no output
- `list`, `list open`, `list done` — output every item, only the not-done
  ones, or only the done ones, in the order they were added, one per line as
  `<id> [ ] <text>` or `<id> [x] <text>`. If none match, output `(nothing)`.

`done` or `remove` of an id that doesn't exist (never added, already removed, or
not a number) outputs `error: no item <what was given>`. Marking a done item
done again is fine.
""", cases(todo, ["add buy milk\nadd call mom\ndone 1\nlist", "list\nremove 3", "add a\nremove 1\nadd b\nlist open\nlist done"]),
    cases(todo, ["add x\ndone 1\ndone 1\nlist done\nlist open", "remove abc\ndone -1", "add   spaced  text \nlist",
                 "add a\nadd b\nadd c\nremove 2\ndone 3\nlist\nremove 2",
                 "\n".join(R.choice([f"add task {R.randint(1, 99)}", f"done {R.randint(1, 30)}", f"remove {R.randint(1, 30)}", "list", "list open", "list done"]) for _ in range(100))]))
