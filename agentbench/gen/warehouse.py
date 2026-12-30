# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""change_warehouse_reserve: a multi-file change task. The starter is a
warehouse package (model, parse, stock, orders, report, main) where an order
stays open until `ship` picks its bins; the change makes `order` reserve stock
up front, so the order book and the bins travel together, mutably, through the
parser, the stock commands, the order commands and the reports.

run(inp, reserve=False) is the starter's behaviour and reserve=True the
change's; the expected outputs come from reserve=True. The packages themselves
live in tasks/change_warehouse_reserve/reference/ and starter/."""
import random, sys
from common import write

class Bin:
    def __init__(s, id, zone, kind, cap):
        s.id, s.zone, s.kind, s.cap = id, zone, kind, cap
        s.qty, s.res = {}, {}

class Order:
    def __init__(s, id, lines):
        s.id, s.lines, s.status, s.picks = id, lines, "open", []

def posint(t, allow_zero=False):
    if not t.isdigit(): return None
    v = int(t)
    if v == 0 and not allow_zero: return None
    return v

def run(inp, reserve):
    items, bins, orders, log, out = {}, {}, [], [], []
    def by_id(oid):
        for o in orders:
            if o.id == oid: return o
    def pick_order():
        return sorted(bins.values(), key=lambda b: (b.zone, b.id))
    def load(b): return sum(q * items[s][0] for s, q in b.qty.items())
    def avail(b, sku): return b.qty.get(sku, 0) - (b.res.get(sku, 0) if reserve else 0)
    def plan(lines):
        picks = []
        for sku, need in lines:
            for b in pick_order():
                if need == 0: break
                take = min(avail(b, sku), need)
                if take > 0:
                    picks.append((b.id, sku, take)); need -= take
            if need > 0: return None, (need, sku)
        return picks, None
    def try_reserve(o):
        picks, short = plan(o.lines)
        if picks is None: return short
        for bid, sku, q in picks:
            b = bins[bid]; b.res[sku] = b.res.get(sku, 0) + q
        o.picks, o.status = picks, "reserved"
        out.append(f"reserved {o.id}")
        return None
    def retry():
        for o in orders:
            if o.status == "waiting": try_reserve(o)
    def fits(b, sku, extra):  # room for `extra` more weight
        return load(b) + extra <= b.cap
    for line in inp.split("\n"):
        w = line.split()
        if not w: continue
        cmd, a = w[0], w[1:]
        def bad(): out.append(f"error: bad arguments to {cmd}")
        if cmd == "item":
            if len(a) != 3 or posint(a[1]) is None or a[2] not in ("dry", "cold"): bad(); continue
            if a[0] in items: out.append(f"error: item {a[0]} already exists"); continue
            items[a[0]] = (int(a[1]), a[2])
        elif cmd == "bin":
            if len(a) != 4 or a[2] not in ("dry", "cold") or posint(a[3]) is None: bad(); continue
            if a[0] in bins: out.append(f"error: bin {a[0]} already exists"); continue
            bins[a[0]] = Bin(a[0], a[1], a[2], int(a[3]))
        elif cmd == "receive":
            if len(a) != 3 or posint(a[1]) is None: bad(); continue
            sku, q, bid = a[0], int(a[1]), a[2]
            if sku not in items: out.append(f"error: no item {sku}"); continue
            if bid not in bins: out.append(f"error: no bin {bid}"); continue
            b = bins[bid]; wt, kind = items[sku]
            if kind != b.kind: out.append(f"error: {sku} is {kind}, bin {bid} is {b.kind}"); continue
            if not fits(b, sku, wt * q):
                out.append(f"error: bin {bid} has room for {(b.cap - load(b)) // wt} more {sku}"); continue
            b.qty[sku] = b.qty.get(sku, 0) + q
            log.append((sku, f"received {q} into {bid}"))
            if reserve: retry()
        elif cmd == "move":
            if len(a) != 4 or posint(a[1]) is None: bad(); continue
            sku, q, f, t = a[0], int(a[1]), a[2], a[3]
            if sku not in items: out.append(f"error: no item {sku}"); continue
            if f not in bins: out.append(f"error: no bin {f}"); continue
            if t not in bins: out.append(f"error: no bin {t}"); continue
            if f == t: out.append("error: move needs two different bins"); continue
            src, dst = bins[f], bins[t]; wt, kind = items[sku]
            if avail(src, sku) < q: out.append(f"error: bin {f} holds only {avail(src, sku)} {sku}"); continue
            if kind != dst.kind: out.append(f"error: {sku} is {kind}, bin {t} is {dst.kind}"); continue
            if not fits(dst, sku, wt * q):
                out.append(f"error: bin {t} has room for {(dst.cap - load(dst)) // wt} more {sku}"); continue
            src.qty[sku] -= q
            if src.qty[sku] == 0: del src.qty[sku]
            dst.qty[sku] = dst.qty.get(sku, 0) + q
            log.append((sku, f"moved {q} from {f} to {t}"))
        elif cmd == "count":
            if len(a) != 3 or posint(a[2], True) is None: bad(); continue
            bid, sku, q = a[0], a[1], int(a[2])
            if bid not in bins: out.append(f"error: no bin {bid}"); continue
            if sku not in items: out.append(f"error: no item {sku}"); continue
            b = bins[bid]; wt, kind = items[sku]; old = b.qty.get(sku, 0)
            if q > 0 and kind != b.kind: out.append(f"error: {sku} is {kind}, bin {bid} is {b.kind}"); continue
            if load(b) - old * wt + q * wt > b.cap: out.append(f"error: bin {bid} can't hold {q} {sku}"); continue
            r = b.res.get(sku, 0) if reserve else 0
            if q < r: out.append(f"error: bin {bid} has {r} {sku} reserved"); continue
            if q == old: out.append(f"count ok {bid} {sku}"); continue
            if q == 0: del b.qty[sku]
            else: b.qty[sku] = q
            out.append(f"adjusted {bid} {sku} {old} -> {q}")
            log.append((sku, f"counted {q} in {bid} (was {old})"))
            if reserve: retry()
        elif cmd == "order":
            if len(a) < 2: bad(); continue
            lines, ok = [], True
            for part in a[1:]:
                p = part.split(":")
                if len(p) != 2 or not p[0] or posint(p[1]) is None: ok = False; break
                lines.append((p[0], int(p[1])))
            if not ok: bad(); continue
            if by_id(a[0]): out.append(f"error: order {a[0]} already exists"); continue
            missing = next((s for s, _ in lines if s not in items), None)
            if missing: out.append(f"error: no item {missing}"); continue
            merged = []
            for s, q in lines:
                for i, (s2, q2) in enumerate(merged):
                    if s2 == s: merged[i] = (s, q2 + q); break
                else: merged.append((s, q))
            o = Order(a[0], merged); orders.append(o)
            if reserve:
                o.status = "waiting"; try_reserve(o)
        elif cmd == "ship":
            if len(a) != 1: bad(); continue
            o = by_id(a[0])
            if not o: out.append(f"error: no order {a[0]}"); continue
            want = "reserved" if reserve else "open"
            if o.status != want: out.append(f"error: order {o.id} is {o.status}"); continue
            if reserve:
                picks = o.picks
            else:
                picks, short = plan(o.lines)
                if picks is None: out.append(f"error: order {o.id} short {short[0]} {short[1]}"); continue
            out.append(f"shipped {o.id}")
            for bid, sku, q in picks:
                b = bins[bid]; b.qty[sku] -= q
                if reserve:
                    b.res[sku] -= q
                    if b.res[sku] == 0: del b.res[sku]
                if b.qty[sku] == 0: del b.qty[sku]
                out.append(f"  pick {bid} {sku} {q}")
                log.append((sku, f"picked {q} from {bid} for {o.id}"))
            o.status, o.picks = "shipped", []
        elif cmd == "cancel":
            if len(a) != 1: bad(); continue
            o = by_id(a[0])
            if not o: out.append(f"error: no order {a[0]}"); continue
            live = ("reserved", "waiting") if reserve else ("open",)
            if o.status not in live: out.append(f"error: order {o.id} is {o.status}"); continue
            for bid, sku, q in o.picks:
                b = bins[bid]; b.res[sku] -= q
                if b.res[sku] == 0: del b.res[sku]
            o.status, o.picks = "cancelled", []
            if reserve: retry()
        elif cmd == "stock":
            if len(a) != 1: bad(); continue
            sku = a[0]
            if sku not in items: out.append(f"error: no item {sku}"); continue
            held = [(b.id, b.qty[sku]) for b in pick_order() if b.qty.get(sku, 0) > 0]
            total = sum(q for _, q in held)
            where = ",".join(f"{i}:{q}" for i, q in held) or "-"
            if reserve:
                r = sum(b.res.get(sku, 0) for b in bins.values())
                out.append(f"{sku} total={total} reserved={r} bins={where}")
            else:
                out.append(f"{sku} total={total} bins={where}")
        elif cmd == "bins":
            if len(a) > 1: bad(); continue
            rows = [b for b in pick_order() if not a or b.zone == a[0]]
            if not rows: out.append("no bins")
            for b in rows:
                out.append(f"{b.id} zone={b.zone} {b.kind} load={load(b)}/{b.cap} skus={len(b.qty)}")
        elif cmd == "orders":
            if a: bad(); continue
            if not orders: out.append("no orders")
            for o in orders:
                text = f"{o.id} {o.status} " + ",".join(f"{s}:{q}" for s, q in o.lines)
                if o.status in ("open", "waiting"):
                    picks, short = plan(o.lines)
                    text += " (ready)" if picks is not None else f" (short {short[0]} {short[1]})"
                out.append(text)
        elif cmd == "low":
            if len(a) != 1 or posint(a[0]) is None: bad(); continue
            th = int(a[0]); found = False
            for sku in sorted(items):
                total = sum(avail(b, sku) for b in bins.values())
                if total < th: out.append(f"low {sku} {total}"); found = True
            if not found: out.append("low none")
        elif cmd == "history":
            if len(a) != 1: bad(); continue
            sku = a[0]
            if sku not in items: out.append(f"error: no item {sku}"); continue
            rows = [t for s, t in log if s == sku]
            if not rows: out.append(f"history {sku} empty")
            else:
                out.append(f"history {sku}")
                out += [f"  {t}" for t in rows]
        elif cmd == "zones":
            if a: bad(); continue
            zs = sorted({b.zone for b in bins.values()})
            if not zs: out.append("no zones")
            for z in zs:
                bs = [b for b in bins.values() if b.zone == z]
                l = sum(load(b) for b in bs); c = sum(b.cap for b in bs)
                out.append(f"zone {z} bins={len(bs)} load={l}/{c} fill={l * 100 // c}%")
        else:
            out.append(f"error: unknown command {cmd}")
    return "\n".join(out)


def script(rng, n, nitems=6, nbins=8):
    lines = []
    skus = rng.sample(["bolt", "nut", "gear", "pipe", "milk", "fish", "ice", "cheese", "rope", "tape", "valve", "seal"], nitems)
    kinds = {s: ("cold" if s in ("milk", "fish", "ice", "cheese") else "dry") for s in skus}
    for s in skus:
        lines.append(f"item {s} {rng.randint(1, 9)} {kinds[s]}")
    bins = []
    for i in range(nbins):
        z = rng.choice("ABC")
        bid = f"{z}{rng.randint(1, 30):02d}"
        kind = "cold" if rng.random() < 0.35 else "dry"
        bins.append(bid)
        lines.append(f"bin {bid} {z} {kind} {rng.choice([100, 200, 300, 500])}")
    orders = []
    for _ in range(n):
        r = rng.random()
        s = rng.choice(skus + ["ghost"] if rng.random() < 0.05 else skus)
        b = rng.choice(bins + ["Z99"] if rng.random() < 0.05 else bins)
        if r < 0.30:
            lines.append(f"receive {s} {rng.randint(1, 25)} {b}")
        elif r < 0.40:
            lines.append(f"move {s} {rng.randint(1, 15)} {b} {rng.choice(bins)}")
        elif r < 0.46:
            lines.append(f"count {b} {s} {rng.randint(0, 20)}")
        elif r < 0.60:
            oid = f"o{len(orders) + 1}" if rng.random() < 0.95 or not orders else rng.choice(orders)
            orders.append(oid)
            parts = [f"{rng.choice(skus)}:{rng.randint(1, 12)}" for _ in range(rng.randint(1, 3))]
            lines.append(f"order {oid} " + " ".join(parts))
        elif r < 0.70 and orders:
            lines.append(f"ship {rng.choice(orders)}")
        elif r < 0.74 and orders:
            lines.append(f"cancel {rng.choice(orders)}")
        elif r < 0.80:
            lines.append(f"stock {s}")
        elif r < 0.84:
            lines.append("orders")
        elif r < 0.87:
            lines.append(rng.choice(["bins", f"bins {rng.choice('ABCD')}"]))
        elif r < 0.90:
            lines.append(f"low {rng.randint(1, 30)}")
        elif r < 0.93:
            lines.append(f"history {s}")
        elif r < 0.95:
            lines.append("zones")
        else:
            lines.append(rng.choice(["receive bolt", "order", "ship", "audit", "move nut 0 A01 B02",
                                     "count A01 nut -1", "item x 0 dry", "bin Q1 Q warm 10", "low x"]))
    return "\n".join(lines) + "\n"

FIXED = """\
item bolt 2 dry
item milk 3 cold
bin A01 A dry 100
bin A02 A dry 60
bin C01 C cold 90
receive bolt 30 A01
receive bolt 20 A02
receive milk 10 C01
receive milk 5 A01
order o1 bolt:40 milk:4
stock bolt
order o2 bolt:20
orders
move bolt 15 A01 A02
receive bolt 10 A02
cancel o1
orders
ship o2
ship o1
count A02 bolt 0
history bolt
low 50
zones
"""

rng = random.Random(21700)
visible = [FIXED, script(rng, 60)]
hidden = ["", script(rng, 120), script(rng, 200, 8, 10), script(rng, 300, 10, 12), script(rng, 150, 4, 5)]
PROMPT = """\
The program below runs a warehouse from a script, one command per line. It is a
package of several files: the data model, the command parser, the stock
commands, the order commands, the reports, and `solve`. Every command and its
output is described by the code; read it before you change it.

Today an order is `open` until it ships, and `ship` works out which bins to
pick from at that moment. Two open orders can count on the same units, and the
one that ships second finds them gone. Change orders so that they reserve
their stock when they are placed.

Reserved units stay in their bin until the order ships, but no longer count as
available. The available units of an item in a bin are the units in the bin
minus the units reserved there. Planning an order (which bins, in pick order,
and how many from each) uses available units only.

- `order` checks its arguments as before. Then, if every line can be planned
  from available units, the order takes those picks, its units become
  reserved in those bins, its status is `reserved`, and the program prints
  `reserved <id>`. Otherwise its status is `waiting`, nothing is reserved, and
  nothing is printed.
- After every `receive`, `count` and `cancel` that succeeds, each `waiting`
  order, oldest first, tries again the same way, and prints
  `reserved <id>` if it now fits.
- `ship` works only on a `reserved` order (anything else prints `error: order
  <id> is <status>`). It picks exactly the picks the order reserved, prints
  them as before, and the units leave both the bin and the reservation.
- `cancel` works on a `reserved` or `waiting` order; a reserved order's units
  become available again.
- `move` can only move available units: `error: bin <from> holds only <a>
  <sku>` names the available units.
- `count` refuses to set a bin below what is reserved in it, after its other
  checks: `error: bin <bin> has <r> <sku> reserved`.
- `stock <sku>` prints `<sku> total=<t> reserved=<r> bins=...`, where `r` is
  the units of `sku` reserved across all bins; `total` and `bins` still count
  every unit in the bins.
- `low` compares an item's available units, summed over all bins.
- `orders` prints `reserved`, `waiting`, `shipped` or `cancelled`. A `waiting`
  order gets ` (ready)` or ` (short <n> <sku>)` as an open order did; nothing
  else gets either.
- `open` is no longer a status.

Everything else behaves as before.
"""

if __name__ == "__main__":
    for c in visible + hidden:
        if c: assert run(c, True) != run(c, False), "a case the starter already passes"
    write("change_warehouse_reserve", "Reserve stock across a warehouse package", "month",
          ["edit", "ownership", "mutation", "multi-file"], PROMPT,
          [(c, run(c, True)) for c in visible], [(c, run(c, True)) for c in hidden])
