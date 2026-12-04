# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Write a task's task.toml and cases.toml from Python.

day.py, week.py and month.py hold one Python solve() per task: that function is
the oracle the expected outputs come from. Edit a task there and re-run the
file; the cases are regenerated with fixed random seeds."""
import os, random, sys
ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tasks")

def _ml(s):
    # TOML multi-line basic string; a newline right after the opening quotes is dropped.
    out = []
    for ch in s:
        if ch == "\\": out.append("\\\\")
        elif ch == '"': out.append('\\"')
        elif ch == "\n" or ch == "\t": out.append(ch)
        elif ord(ch) < 0x20 or ord(ch) == 0x7f: out.append("\\u%04x" % ord(ch))
        else: out.append(ch)
    body = "".join(out)
    # A line ending in whitespace would be invisible in review; escape a trailing space at EOL.
    return '"""\n' + body + '"""'

def write(task_id, title, horizon, concepts, prompt, visible, hidden, issues=()):
    d = os.path.join(ROOT, task_id)
    os.makedirs(d, exist_ok=True)
    meta = [f'title = "{title}"', f'horizon = "{horizon}"',
            "concepts = [" + ", ".join(f'"{c}"' for c in concepts) + "]",
            "issues = [" + ", ".join(f'"{i}"' for i in issues) + "]", "",
            "prompt = " + _ml(prompt.strip() + "\n"), ""]
    open(os.path.join(d, "task.toml"), "w").write("\n".join(meta))
    rows = []
    for kind, cases in (("visible", visible), ("hidden", hidden)):
        for inp, out in cases:
            rows += [f"[[{kind}]]", "input = " + _ml(inp), "output = " + _ml(out), ""]
    open(os.path.join(d, "cases.toml"), "w").write("\n".join(rows))
    # round-trip check
    import tomllib
    c = tomllib.load(open(os.path.join(d, "cases.toml"), "rb"))
    assert [(x["input"], x["output"]) for x in c["visible"]] == list(visible), task_id
    assert [(x["input"], x["output"]) for x in c["hidden"]] == list(hidden), task_id
    print(f"{task_id}: {len(visible)}+{len(hidden)}")

def cases(solve, inputs):
    return [(i, solve(i)) for i in inputs]
