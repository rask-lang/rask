# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Build and run a candidate `solve` in Rask, Go or Rust.

Every task has the same shape in every language: one function that takes the
whole input as a string and returns the whole output as a string. The harness
appends a `main` that calls `solve` once per case and prints each answer after
a marker line, builds it, runs it, and splits the output back into cases. The
model never writes `main` and never does I/O, so all three languages are graded
on the same problem — not on how well each one's I/O is documented.

A candidate can fail for two unrelated reasons, and the benchmark is worthless
if it blurs them:

  * the model wrote a wrong or unbuildable program  -> the model's failure
  * Rask's two backends disagree about a program    -> the compiler's failure

So a Rask candidate runs twice, interpreter and native, and a disagreement is
its own outcome. Go and Rust run once.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import time
from dataclasses import dataclass, field, asdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# Outcomes, worst-news-first. DIVERGENCE is listed above the model's own
# failures because it says the attempt measured the compiler, not the model.
OK = "ok"
DIVERGENCE = "divergence"
COMPILE_ERROR = "compile_error"
WRONG_OUTPUT = "wrong_output"
CRASH = "crash"
TIMEOUT = "timeout"

MARKER = "@@agentbench-case {}@@"
_MARKER_LINE = re.compile(r"^@@agentbench-case (\d+)@@$", re.M)
# error[E0308] (rustc and rask both print this shape)
_CODE = re.compile(r"\berror\[([A-Z]\d+)\]")


@dataclass
class Case:
    input: str
    output: str


@dataclass
class CaseResult:
    index: int
    passed: bool
    got: str | None          # None: the program died or hung before printing it


@dataclass
class Run:
    """One executable run: what it printed and how it ended."""
    label: str
    exit_code: int
    output: str
    seconds: float


@dataclass
class Verdict:
    outcome: str
    cases: list[CaseResult] = field(default_factory=list)
    build: Run | None = None
    runs: list[Run] = field(default_factory=list)
    error_codes: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return self.outcome == OK

    @property
    def failed_cases(self) -> list[int]:
        return [c.index for c in self.cases if not c.passed]

    def to_json(self) -> dict:
        return asdict(self)


def normalize(text: str) -> str:
    """Trailing whitespace on each line and at the end doesn't count."""
    return "\n".join(line.rstrip() for line in text.replace("\r\n", "\n").split("\n")).rstrip()


# --- the three languages ----------------------------------------------------

class Language:
    name = ""
    display = ""
    fence = ""                 # code-fence tag the model is asked for
    fence_aliases: tuple = ()  # tags also accepted when extracting
    ext = ""
    signature = ""

    def available(self) -> str | None:
        """None if the toolchain is here, else what's missing."""
        raise NotImplementedError

    def harness(self, cases: list[Case]) -> str:
        raise NotImplementedError

    def evaluate(self, solution: str | dict[str, str], cases: list[Case], timeout: float,
                 run_limit: float | None = None) -> Verdict:
        """Build and run `solution` (one file's text, or path -> text for a
        package) with the harness's `main`, against `cases`."""
        raise NotImplementedError


def _files(solution: "str | dict[str, str]", single: str) -> dict[str, str]:
    return dict(solution) if isinstance(solution, dict) else {single: solution}


def _write_files(work: Path, files: dict[str, str], ext: str,
                 reserved: tuple = ()) -> Run | None:
    """Write a solution's files under `work`. A path that can't be written
    comes back as a failed build, so the model is told what was wrong."""
    from .tasks import bad_path
    for path, text in files.items():
        why = bad_path(path, ext) or (f"`{path}` is the grader's own file" if path in reserved else None)
        if why:
            return Run("files", 1, f"error: {why}", 0.0)
        target = work / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text.rstrip() + "\n", encoding="utf-8")
    return None


def _run(cmd: list[str], cwd: Path, timeout: float, env: dict | None = None,
         label: str = "") -> Run:
    start = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True,
                              timeout=timeout, stdin=subprocess.DEVNULL, errors="replace")
    except subprocess.TimeoutExpired as exc:
        partial = (exc.stdout or "") + (exc.stderr or "")
        if isinstance(partial, bytes):
            partial = partial.decode("utf-8", "replace")
        return Run(label, 124, partial + f"\n[timed out after {timeout:.0f}s]",
                   time.monotonic() - start)
    return Run(label, proc.returncode, proc.stdout + proc.stderr, time.monotonic() - start)


def _run_program(cmd: list[str], cwd: Path, timeout: float, env: dict | None,
                 label: str) -> tuple[Run, str]:
    """Run a built program; return the run and its stdout alone, for case splitting."""
    start = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True,
                              timeout=timeout, stdin=subprocess.DEVNULL, errors="replace")
    except subprocess.TimeoutExpired as exc:
        out = exc.stdout or ""
        if isinstance(out, bytes):
            out = out.decode("utf-8", "replace")
        err = exc.stderr or ""
        if isinstance(err, bytes):
            err = err.decode("utf-8", "replace")
        return Run(label, 124, out + err + f"\n[timed out after {timeout:.0f}s]",
                   time.monotonic() - start), out
    return (Run(label, proc.returncode, proc.stdout + proc.stderr, time.monotonic() - start),
            proc.stdout)


def split_cases(stdout: str, count: int) -> list[str | None]:
    """The harness prints a marker line before each answer. A case the program
    never reached (it crashed or hung earlier) comes back as None."""
    got: list[str | None] = [None] * count
    marks = list(_MARKER_LINE.finditer(stdout))
    for i, mark in enumerate(marks):
        idx = int(mark.group(1))
        end = marks[i + 1].start() if i + 1 < len(marks) else len(stdout)
        if 0 <= idx < count:
            got[idx] = stdout[mark.end() + 1:end]
    return got


def grade(stdout: str, run: Run, cases: list[Case]) -> list[CaseResult]:
    pieces = split_cases(stdout, len(cases))
    finished = run.exit_code == 0
    results = []
    for i, (case, got) in enumerate(zip(cases, pieces)):
        if got is not None and not finished and i == _last_reached(pieces):
            got = None  # died while producing this one
        passed = got is not None and normalize(got) == normalize(case.output)
        results.append(CaseResult(i, passed, got))
    return results


def _last_reached(pieces: list[str | None]) -> int:
    last = -1
    for i, p in enumerate(pieces):
        if p is not None:
            last = i
    return last


def _outcome_from_run(run: Run, cases: list[CaseResult]) -> str:
    if all(c.passed for c in cases) and run.exit_code == 0:
        return OK
    if run.exit_code == 124:
        return TIMEOUT
    if run.exit_code != 0:
        return CRASH
    return WRONG_OUTPUT


# --- Rask -------------------------------------------------------------------

def find_rask() -> Path:
    """Locate the compiler the same way the shell gates do: release, then debug."""
    for candidate in ("release", "debug"):
        path = ROOT / "compiler" / "target" / candidate / "rask"
        if path.is_file() and os.access(path, os.X_OK):
            return path
    found = shutil.which("rask")
    if found:
        return Path(found)
    raise FileNotFoundError(
        "rask binary not found; build with `cd compiler && cargo build --release -p rask-cli`")


def rask_literal(text: str) -> str:
    out = []
    for ch in text:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "{":
            out.append("\\{")
        elif ch == "}":
            out.append("\\}")
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\t":
            out.append("\\t")
        elif ch == "\r":
            out.append("\\r")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append("\\u{%x}" % ord(ch))
        else:
            out.append(ch)
    return '"' + "".join(out) + '"'


class Rask(Language):
    name = "rask"
    display = "Rask"
    fence = "rask"
    fence_aliases = ("rask", "rk")
    ext = "rk"
    signature = "func solve(input: string) -> string"

    def __init__(self, binary: Path | None = None):
        self._binary = binary

    @property
    def binary(self) -> Path:
        if self._binary is None:
            self._binary = find_rask()
        return self._binary

    def available(self) -> str | None:
        try:
            self.binary
        except FileNotFoundError as exc:
            return str(exc)
        return None

    def harness(self, cases: list[Case]) -> str:
        body = []
        for i, case in enumerate(cases):
            body.append(f'    println("{MARKER.format(i)}")')
            body.append(f"    println(solve({rask_literal(case.input)}))")
        return "func main() {\n" + "\n".join(body) + "\n}\n"

    def _env(self) -> dict:
        env = dict(os.environ)
        env.setdefault("RASK_RUNTIME_DIR", str(ROOT / "compiler" / "runtime"))
        return env

    def evaluate(self, solution: str | dict[str, str], cases: list[Case], timeout: float,
                 run_limit: float | None = None) -> Verdict:
        with tempfile.TemporaryDirectory(prefix="agentbench-rask-") as tmp:
            # Every file, the harness's `main` included, is one package: the
            # directory `candidate`, so the build lands in build/debug/candidate.
            work = Path(tmp)
            pkg = work / "candidate"
            pkg.mkdir()
            refused = _write_files(pkg, _files(solution, "solution.rk"), self.ext,
                                   ("harness_main.rk",))
            if refused:
                return Verdict(COMPILE_ERROR, build=refused)
            (pkg / "harness_main.rk").write_text(self.harness(cases), encoding="utf-8")
            env = self._env()

            build = _run([str(self.binary), "build", pkg.name], work, timeout, env, "native build")
            interp, istdout = _run_program([str(self.binary), "run", pkg.name, "--interp"],
                                           work, timeout, env, "interpreter")
            codes = sorted(set(_CODE.findall(build.output)) | set(_CODE.findall(interp.output)))

            binary = pkg / "build" / "debug" / "candidate"
            native_built = build.exit_code == 0 and binary.is_file()
            interp_checked = not _check_failed(interp.output)
            if not native_built and not interp_checked:
                return Verdict(COMPILE_ERROR, build=build, runs=[interp], error_codes=codes)
            if native_built != interp_checked:
                # One backend accepts the program and the other rejects it.
                return Verdict(DIVERGENCE, build=build, runs=[interp], error_codes=codes)

            native, nstdout = _run_program([str(binary)], work, run_limit or timeout, env, "native")
            icases = grade(istdout, interp, cases)
            ncases = grade(nstdout, native, cases)
            if interp.exit_code == 124 and native.exit_code != 124:
                # The interpreter ran out of time; that's its speed, not a
                # disagreement. Native is what ships, and Go and Rust are
                # judged on their compiled programs, so judge this one on
                # native, provided every case the interpreter did finish agrees.
                reached = [c.got for c in icases if c.got is not None]
                if reached == [c.got for c in ncases[:len(reached)]]:
                    return Verdict(_outcome_from_run(native, ncases), cases=ncases, build=build,
                                   runs=[interp, native], error_codes=codes)
            if run_limit and native.exit_code == 124 and interp.exit_code != 124:
                # Native ran out of its run_limit while the interpreter (which
                # is not held to it) finished: slow, not a disagreement.
                reached = [c.got for c in ncases if c.got is not None]
                if reached == [c.got for c in icases[:len(reached)]]:
                    return Verdict(_outcome_from_run(native, ncases), cases=ncases, build=build,
                                   runs=[interp, native], error_codes=codes)
            same_answers = [c.got for c in icases] == [c.got for c in ncases]
            same_ending = (interp.exit_code == 0) == (native.exit_code == 0)
            if not (same_answers and same_ending):
                return Verdict(DIVERGENCE, cases=icases, build=build,
                               runs=[interp, native], error_codes=codes)
            return Verdict(_outcome_from_run(interp, icases), cases=icases, build=build,
                           runs=[interp, native], error_codes=codes)


def _check_failed(output: str) -> bool:
    return "Check FAILED" in output or "Build FAILED" in output or "Compile FAILED" in output


# --- Go ---------------------------------------------------------------------

def go_literal(text: str) -> str:
    out = []
    for ch in text:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\t":
            out.append("\\t")
        elif ch == "\r":
            out.append("\\r")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append("\\x%02x" % ord(ch))
        else:
            out.append(ch)
    return '"' + "".join(out) + '"'


_GO_PACKAGE = re.compile(r"^\s*(//[^\n]*\n\s*)*package\s+\w+", re.S)


class Go(Language):
    name = "go"
    display = "Go"
    fence = "go"
    fence_aliases = ("go", "golang")
    ext = "go"
    signature = "func solve(input string) string"

    def available(self) -> str | None:
        return None if shutil.which("go") else "go not found on PATH"

    def harness(self, cases: list[Case]) -> str:
        body = []
        for i, case in enumerate(cases):
            body.append(f'\tfmt.Println("{MARKER.format(i)}")')
            body.append(f"\tfmt.Println(solve({go_literal(case.input)}))")
        return ("package main\n\nimport \"fmt\"\n\nfunc main() {\n"
                + "\n".join(body) + "\n}\n")

    def _env(self) -> dict:
        env = dict(os.environ)
        env["GOTOOLCHAIN"] = "local"   # never download a toolchain mid-run
        env["GOFLAGS"] = "-mod=mod"
        env["GO111MODULE"] = "on"
        env.setdefault("GOCACHE", str(Path(tempfile.gettempdir()) / "agentbench-gocache"))
        return env

    def evaluate(self, solution: str | dict[str, str], cases: list[Case], timeout: float,
                 run_limit: float | None = None) -> Verdict:
        with tempfile.TemporaryDirectory(prefix="agentbench-go-") as tmp:
            work = Path(tmp)
            # The model writes whole files; the harness's `main` lives in
            # another file of the same package, so nothing has to merge imports.
            files = {path: text if _GO_PACKAGE.match(text) else "package main\n\n" + text
                     for path, text in _files(solution, "solution.go").items()}
            refused = _write_files(work, files, self.ext, ("harness_main.go",))
            if refused:
                return Verdict(COMPILE_ERROR, build=refused)
            (work / "harness_main.go").write_text(self.harness(cases), encoding="utf-8")
            (work / "go.mod").write_text("module solution\n\ngo 1.21\n", encoding="utf-8")
            env = self._env()
            build = _run(["go", "build", "-o", "candidate", "."], work, timeout, env, "go build")
            if build.exit_code != 0:
                return Verdict(COMPILE_ERROR, build=build)
            run, stdout = _run_program([str(work / "candidate")], work, run_limit or timeout, env, "run")
            results = grade(stdout, run, cases)
            return Verdict(_outcome_from_run(run, results), cases=results, build=build, runs=[run])


# --- Rust -------------------------------------------------------------------

def rust_literal(text: str) -> str:
    out = []
    for ch in text:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\t":
            out.append("\\t")
        elif ch == "\r":
            out.append("\\r")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append("\\u{%x}" % ord(ch))
        else:
            out.append(ch)
    return '"' + "".join(out) + '"'


class Rust(Language):
    name = "rust"
    display = "Rust"
    fence = "rust"
    fence_aliases = ("rust", "rs")
    ext = "rs"
    signature = "fn solve(input: &str) -> String"

    def available(self) -> str | None:
        return None if shutil.which("rustc") else "rustc not found on PATH"

    def harness(self, cases: list[Case]) -> str:
        body = []
        for i, case in enumerate(cases):
            body.append(f'    println!("{MARKER.format(i)}");')
            body.append(f'    println!("{{}}", solve({rust_literal(case.input)}));')
        return "fn main() {\n" + "\n".join(body) + "\n}\n"

    def evaluate(self, solution: str | dict[str, str], cases: list[Case], timeout: float,
                 run_limit: float | None = None) -> Verdict:
        with tempfile.TemporaryDirectory(prefix="agentbench-rust-") as tmp:
            # main.rs is the crate root: `solve` lives there and the harness's
            # `main` is appended to it. Other files are its modules.
            work = Path(tmp)
            files = _files(solution, "main.rs")
            if "main.rs" not in files:
                return Verdict(COMPILE_ERROR, build=Run("files", 1,
                               "error: no `main.rs`; it is the crate root and holds `solve`", 0.0))
            refused = _write_files(work, files, self.ext)
            if refused:
                return Verdict(COMPILE_ERROR, build=refused)
            prog = work / "main.rs"
            prog.write_text(f"{files['main.rs'].rstrip()}\n\n{self.harness(cases)}", encoding="utf-8")
            build = _run(["rustc", "--edition", "2021", "-O", "--cap-lints", "allow",
                          "-o", "candidate", "main.rs"], work, timeout, None, "rustc")
            codes = sorted(set(_CODE.findall(build.output)))
            if build.exit_code != 0:
                return Verdict(COMPILE_ERROR, build=build, error_codes=codes)
            run, stdout = _run_program([str(work / "candidate")], work, run_limit or timeout, None, "run")
            results = grade(stdout, run, cases)
            return Verdict(_outcome_from_run(run, results), cases=results, build=build, runs=[run])


LANGUAGES = {"rask": Rask, "go": Go, "rust": Rust}


def parse_langs(spec: str | None, rask_bin: Path | None = None) -> list[Language]:
    names = [s.strip() for s in (spec or "rask,go,rust").split(",") if s.strip()]
    out = []
    for name in names:
        if name not in LANGUAGES:
            raise ValueError(f"unknown language {name!r} (expected {', '.join(LANGUAGES)})")
        out.append(Rask(rask_bin) if name == "rask" else LANGUAGES[name]())
    return out
