#!/usr/bin/env python3
# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""v0.8 part B's number (#2123): programs where the ownership check on MIR
(`rask ownership`) gives the verdict the fixture expects.

- tests/suite and examples: every program `rask check` accepts must get
  nothing from the check either.
- tests/compile_errors: a file with a marker naming an ownership code must
  get that code under each such marker. Files with none are out of scope:
  the frontend answers them, and the MIR check never sees them.

Usage: tests/mir_ownership_count.py [rask binary] [--list]
"""
import os
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
args = [a for a in sys.argv[1:] if not a.startswith("--")]
LIST = "--list" in sys.argv
RASK = args[0] if args else os.path.join(ROOT, "compiler/target/release/rask")

CODES = os.path.join(ROOT, "compiler/crates/rask-diagnostics/src/codes.rs")
# One entry per line: `"E0800" => ("use after move", Ownership,`.
OWNERSHIP = set(re.findall(r'^\s*"(E\d{4})" => \(.*, Ownership,\s*$', open(CODES).read(), re.M))
CODE = re.compile(r"(?<![A-Za-z0-9])([EWR]\d{4})(?![A-Za-z0-9])")


def markers(text):
    """Each marker's line and codes; a run of comment-only markers is one."""
    found, run = [], False
    for i, raw in enumerate(text.splitlines(), 1):
        t = raw.lstrip()
        standalone = t.startswith("//")
        is_marker = t.startswith("// ERROR") if standalone else any(
            c.lstrip().startswith("ERROR") for c in raw.split("//")[1:])
        if not is_marker:
            run = False
            continue
        codes = CODE.findall(raw)
        if standalone and run:
            found[-1][1].extend(codes)
            continue
        found.append((i, codes))
        run = standalone
    return found


def error_sites(out):
    sites, code = set(), None
    for line in out.splitlines():
        if line.startswith("error"):
            m = re.match(r"error\[(\w+)\]", line)
            code = m.group(1) if m else ""
        elif line.startswith("warning"):
            code = None
        m = re.match(r"\s*--> .*:(\d+):\d+$", line)
        if m and code is not None:
            sites.add((int(m.group(1)), code))
    return sites


def run(path):
    p = subprocess.run([RASK, "ownership", path], capture_output=True, text=True, timeout=300)
    return p.returncode, p.stdout + p.stderr


def judge(path):
    text = open(path).read()
    if "/suite/" in path or "/examples/" in path:
        # A suite program the frontend rejects is a pending feature or a
        # known bug; it has no verdict to match.
        if subprocess.run([RASK, "check", path], capture_output=True, timeout=300).returncode:
            return path, None, "", None
        code, out = run(path)
        errs = [l for l in out.splitlines() if l.startswith("error")]
        return path, code == 0, "" if code == 0 else (errs[:1] or out.strip().splitlines()[:1]), None
    ms = markers(text)
    owned = [(i, (line, codes)) for i, (line, codes) in enumerate(ms) if OWNERSHIP & set(codes)]
    if not owned:
        return path, None, "", None
    _, out = run(path)
    sites = error_sites(out)
    missing = []
    for i, (line, codes) in owned:
        nxt = ms[i + 1][0] if i + 1 < len(ms) else 1 << 30
        if not any(line <= l < nxt and c in codes for l, c in sites):
            missing.append(line)
    return path, not missing, f"unanswered at {missing}" if missing else "", (len(owned) - len(missing), len(owned))


def main():
    files = sorted(
        [os.path.join(ROOT, "tests/suite", f) for f in os.listdir(os.path.join(ROOT, "tests/suite")) if f.endswith(".rk")]
        + [os.path.join(ROOT, "tests/compile_errors", f) for f in os.listdir(os.path.join(ROOT, "tests/compile_errors")) if f.endswith(".rk")]
        + [os.path.join(d, f) for d, _, fs in os.walk(os.path.join(ROOT, "examples")) for f in fs if f.endswith(".rk")])
    with ThreadPoolExecutor(os.cpu_count()) as ex:
        results = [r for r in ex.map(judge, files) if r[1] is not None]
    good = sum(1 for r in results if r[1])
    for kind in ("suite", "examples", "compile_errors"):
        part = [r for r in results if f"/{kind}/" in r[0]]
        print(f"{kind}: {sum(1 for r in part if r[1])} of {len(part)}")
    marks = [r[3] for r in results if r[3]]
    print(f"compile_errors markers: {sum(a for a, _ in marks)} of {sum(b for _, b in marks)}")
    print(f"total: {good} of {len(results)}")
    if LIST:
        for path, ok, why, _ in results:
            if not ok:
                print(f"FAIL {os.path.relpath(path, ROOT)}: {why}")


main()
