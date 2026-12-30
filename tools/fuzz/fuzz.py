#!/usr/bin/env python3
# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Differential fuzzer: random Rask programs, native vs interpreter.

    tools/fuzz/fuzz.py run [--seed N] [--count N | --time SECS] [--jobs N] [--valgrind]
    tools/fuzz/fuzz.py one SEED            # generate, run, print the verdict
    tools/fuzz/fuzz.py test FILE.rk SIG    # exit 0 while FILE still fails with SIG
    tools/fuzz/fuzz.py reduce FILE.rk      # shrink FILE to a minimal repro

Each seed gives one program (tools/fuzz/gen.py). It is checked, compiled and
run natively with the leak check on, and run on the MIR interpreter. A finding
is saved under tools/fuzz/out/ (gitignored) as SEED.rk plus SEED.txt with both
outputs and its signature. The signature names the failure precisely enough
that the reducer can't wander off to a different bug: the kind, how each
backend ended, and for a compiler panic the panic site.

Kinds:
  diverge   both backends ran, outputs or exit status differ
  crash     the compiler panicked (check, compile or interp)
  leak      native run reports memory never released
  memcheck  valgrind reports an error in the native binary (--valgrind)
  timeout   one backend hung where the other finished
  slow      compiling took longer than SLOW_COMPILE seconds
  invalid   the generator wrote a program `rask check` rejects (a generator
            bug, or a checker bug; reported, not filed automatically)
"""

import argparse
import concurrent.futures as cf
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
import gen  # noqa: E402

RASK = os.environ.get("RASK", os.path.join(ROOT, "compiler/target/release/rask"))
OUT = os.environ.get("FUZZ_OUT", os.path.join(HERE, "out"))
TIMEOUT = 20
SLOW_COMPILE = 15  # seconds; a few hundred lines should compile in about one
ENV = dict(os.environ, RASK_RUNTIME_DIR=os.path.join(ROOT, "compiler/runtime"))

PANIC_RE = re.compile(r"panicked at ([^\s:]+:\d+)")


def run(cmd, timeout=TIMEOUT, env=None):
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                           env=env or ENV, errors="replace")
        return p.returncode, p.stdout, errors_only(p.stderr)
    except subprocess.TimeoutExpired as e:
        out = e.stdout.decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
        return "timeout", out, ""


def ending(rc):
    """How a process ended, coarse enough to compare across backends."""
    if rc == "timeout":
        return "timeout"
    if rc == 0:
        return "ok"
    if rc < 0 or rc >= 128:
        return "signal"
    return "fail"


def compiler_panic(stderr):
    """The site of a compiler panic or self-reported internal error, or None."""
    m = PANIC_RE.search(stderr)
    if m and ("RUST_BACKTRACE" in stderr or "thread '" in stderr):
        return m.group(1)
    for line in stderr.splitlines():
        if "this is a compiler bug" in line or "internal compiler error" in line:
            # numbers (locals, type ids) vary as the program shrinks
            return re.sub(r"\d+", "N", line.split(" — ")[0])[:160]
    return None


def errors_only(stderr):
    """Drop warning blocks; what's left is errors and runtime output."""
    blocks = re.split(r"\n(?=\S)", stderr)
    keep = [b for b in blocks if not b.startswith("warning") and not b.lstrip().startswith("= ")]
    return "\n".join(keep)


def strip(out):
    return re.sub(r"\([0-9]+ms\)", "", out)


def evaluate(path, valgrind=False):
    """Return (signature or None, details dict)."""
    d = {}
    rc, out, err = run([RASK, "check", path], timeout=60)
    p = compiler_panic(err)
    if p:
        return f"crash:check:{p}", {"stderr": err}
    if rc != 0:
        errs = [l for l in err.splitlines() if l.startswith("error")]
        return "invalid", {"stderr": err, "first": errs[0] if errs else err[-300:]}

    with tempfile.TemporaryDirectory() as tmp:
        exe = os.path.join(tmp, "prog")
        t0 = time.time()
        rc, cout, cerr = run([RASK, "compile", path, "-o", exe], timeout=120)
        d["compile_secs"] = time.time() - t0
        p = compiler_panic(cerr)
        if p:
            return f"crash:compile:{p}", {"stderr": cerr}
        # the interpreter runs the whole frontend and the MIR passes first
        irc, iout, ierr = run([RASK, "run", "--interp", path], timeout=120)
        p = compiler_panic(ierr)
        if p:
            return f"crash:interp:{p}", {"stderr": ierr}
        d["interp_rc"], d["interp_out"], d["interp_err"] = irc, iout, ierr
        if rc != 0:
            return f"crash:compile:rc{rc}", {"stderr": cerr, **d}
        env = dict(ENV, RASK_LEAK_CHECK="1")
        nrc, nout, nerr = run([exe], env=env)
        d["native_rc"], d["native_out"], d["native_err"] = nrc, nout, nerr
        ie, ne = ending(irc), ending(nrc)
        if "timeout" in (ie, ne) and ie != ne:
            return f"timeout:{ne}:{ie}", d
        if ie == "timeout":
            return "timeout:both", d
        leaked = "never released" in nerr
        if strip(iout) != strip(nout) or ie != ne:
            if not (leaked and ie == "ok" and strip(iout) == strip(nout)):
                return f"diverge:{ne}:{ie}", d
        if leaked:
            return "leak", d
        if d["compile_secs"] > SLOW_COMPILE:
            return "slow:compile", d
        if valgrind and ne == "ok":
            vrc, vout, verr = run(["valgrind", "--leak-check=no", "--errors-for-leak-kinds=none",
                                   "--error-exitcode=99", "--quiet", exe], timeout=240)
            if vrc == 99:
                first = next((l for l in verr.splitlines() if re.match(r"==\d+== \S", l)), "")
                d["valgrind"] = verr
                kind = re.sub(r"^==\d+== ", "", first).split(" of size")[0].split(" at 0x")[0]
                return f"memcheck:{kind}", d
    return None, d


def first_diff(a, b):
    al, bl = a.splitlines(), b.splitlines()
    for i in range(max(len(al), len(bl))):
        x = al[i] if i < len(al) else "<missing>"
        y = bl[i] if i < len(bl) else "<missing>"
        if x != y:
            return i + 1, x, y
    return None


def report(sig, d):
    lines = [f"signature: {sig}"]
    if "compile_secs" in d:
        lines.append(f"compile time: {d['compile_secs']:.1f}s")
    for k in ("native", "interp"):
        if f"{k}_rc" in d:
            lines.append(f"--- {k} (exit {d[f'{k}_rc']}) stdout:")
            lines.append(d[f"{k}_out"].rstrip()[-3000:])
            if d[f"{k}_err"].strip():
                lines.append(f"--- {k} stderr:")
                lines.append(d[f"{k}_err"].rstrip()[-3000:])
    if "native_out" in d and "interp_out" in d:
        fd = first_diff(strip(d["native_out"]), strip(d["interp_out"]))
        if fd:
            lines.append(f"first difference at line {fd[0]}: native {fd[1]!r} vs interp {fd[2]!r}")
    if "valgrind" in d:
        lines.append("--- valgrind:")
        lines.append(d["valgrind"][-4000:])
    if "stderr" in d and "native_rc" not in d:
        lines.append("--- stderr:")
        lines.append(d["stderr"][-4000:])
    return "\n".join(lines) + "\n"


def one_seed(seed, valgrind, size):
    src = gen.generate(seed, size)
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, f"s{seed}.rk")
        with open(path, "w") as f:
            f.write(src)
        sig, d = evaluate(path, valgrind)
    return seed, src, sig, d


def save(seed, src, sig, d):
    sub = "invalid" if sig == "invalid" else "found"
    os.makedirs(os.path.join(OUT, sub), exist_ok=True)
    base = os.path.join(OUT, sub, str(seed))
    with open(base + ".rk", "w") as f:
        f.write(src)
    with open(base + ".txt", "w") as f:
        f.write(report(sig, d) if sig != "invalid" else d.get("stderr", ""))


def cmd_run(a):
    if not os.path.exists(RASK):
        sys.exit(f"rask binary not found at {RASK}; build with: cd compiler && cargo build --release -p rask-cli")
    start = a.seed if a.seed is not None else int.from_bytes(os.urandom(4), "little")
    print(f"fuzz: starting at seed {start}, jobs {a.jobs}", flush=True)
    deadline = time.time() + a.time if a.time else None
    counts = {}
    sigs = {}
    seed = start
    done = 0
    with cf.ThreadPoolExecutor(a.jobs) as ex:
        pending = set()

        def more():
            nonlocal seed
            while len(pending) < a.jobs * 2:
                if a.count and seed - start >= a.count:
                    return
                if deadline and time.time() > deadline:
                    return
                pending.add(ex.submit(one_seed, seed, a.valgrind, a.size))
                seed += 1

        more()
        while pending:
            fin, _ = cf.wait(pending, return_when=cf.FIRST_COMPLETED)
            for fu in fin:
                pending.discard(fu)
                s, src, sig, d = fu.result()
                done += 1
                kind = (sig or "pass").split(":")[0]
                counts[kind] = counts.get(kind, 0) + 1
                if sig:
                    save(s, src, sig, d)
                    if sig == "invalid":
                        if a.verbose:
                            print(f"  invalid {s}: {d.get('first', '')}", flush=True)
                    else:
                        new = sig not in sigs
                        sigs.setdefault(sig, []).append(s)
                        print(f"  {'NEW ' if new else ''}{sig}  seed {s}", flush=True)
            more()
    print(f"fuzz: {done} programs, seeds {start}..{seed - 1}: " +
          ", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
    for sig, seeds in sorted(sigs.items()):
        print(f"  {sig}: seeds {' '.join(map(str, seeds[:8]))}{' …' if len(seeds) > 8 else ''}")
    return 0


def cmd_one(a):
    s, src, sig, d = one_seed(a.seed, a.valgrind, a.size)
    if sig:
        save(s, src, sig, d)
    print(report(sig, d) if sig and sig != "invalid" else (sig or "pass"))
    if sig == "invalid":
        print(d["stderr"])
    return 1 if sig else 0


def cmd_test(a):
    sig, _ = evaluate(a.file, valgrind=a.sig.startswith("memcheck"))
    return 0 if sig == a.sig else 1


def cmd_reduce(a):
    if not shutil.which("shrinkray"):
        sys.exit("shrinkray not found: pip install shrinkray")
    sig = a.sig
    if not sig:
        sig, _ = evaluate(a.file, valgrind=a.valgrind)
        if not sig or sig == "invalid":
            sys.exit(f"{a.file} does not fail ({sig or 'pass'}); nothing to reduce")
    print(f"reduce: pinning signature {sig}", flush=True)
    out = a.output or re.sub(r"\.rk$", "", a.file) + ".min.rk"
    shutil.copy(a.file, out)
    with tempfile.TemporaryDirectory() as tmp:
        script = os.path.join(tmp, "interesting.sh")
        with open(script, "w") as f:
            f.write("#!/bin/sh\n")
            f.write(f"exec {sys.executable} {os.path.abspath(__file__)} test \"$1\" '{sig}'\n")
        os.chmod(script, 0o755)
        cmd = ["shrinkray", "--ui=basic", f"--parallelism={a.jobs}", "--timeout", "300", script, out]
        subprocess.run(cmd)
    print(f"reduce: {out}")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--seed", type=int)
    r.add_argument("--count", type=int)
    r.add_argument("--time", type=float)
    r.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    r.add_argument("--valgrind", action="store_true")
    r.add_argument("--size", type=float, default=1.0)
    r.add_argument("-v", "--verbose", action="store_true")
    o = sub.add_parser("one")
    o.add_argument("seed", type=int)
    o.add_argument("--valgrind", action="store_true")
    o.add_argument("--size", type=float, default=1.0)
    t = sub.add_parser("test")
    t.add_argument("file")
    t.add_argument("sig")
    d = sub.add_parser("reduce")
    d.add_argument("file")
    d.add_argument("--sig")
    d.add_argument("-o", "--output")
    d.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    d.add_argument("--valgrind", action="store_true")
    a = ap.parse_args()
    if a.cmd == "run" and not a.count and not a.time:
        a.count = 100
    return {"run": cmd_run, "one": cmd_one, "test": cmd_test, "reduce": cmd_reduce}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
