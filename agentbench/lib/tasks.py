# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Task loading.

A task is a directory:

    task.toml       title, horizon, concepts, and the prompt
    cases.toml      [[visible]] and [[hidden]] input/output pairs
    reference.rk    hand-written solutions, one per language
    reference.go
    reference.rs
    starter.rk      optional: a working program the task asks to change, one
    starter.go      per language. The model gets it in the prompt and replies
    starter.rs      with the whole changed file.

A multi-file task keeps each language's files in a directory instead:
`reference/rask/`, `reference/go/`, `reference/rust/`, and the same under
`starter/`. The model sees every file labelled by its path and replies with
only the files it changed, each block opening with `// file: <path>`; those
replace the starter's copies. In Rust `main.rs` is the crate root and holds
`solve`; Rask and Go put every file in one package.

task.toml may set `run_limit`, the seconds the compiled program gets.

Every language gets the same prompt and the same cases, and writes the same
function: `solve` takes the whole input as a string and returns the whole
output as a string. The visible cases are shown in the prompt and their
failures go back to the model; the hidden ones run once, on the answer the
model stopped with, and a failure there is a bug that survived review.

The references are what make the numbers mean anything. Without them a red
task could be "the model can't write this" or "the toolchain can't build this"
and there's no telling from the outside. `bench.py selftest` runs every one;
a task whose Rask reference is red goes in quarantine.txt against an issue.
"""

from __future__ import annotations

import re
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

from .langs import Case

BENCH_ROOT = Path(__file__).resolve().parents[1]
TASK_ROOT = BENCH_ROOT / "tasks"
QUARANTINE = BENCH_ROOT / "quarantine.txt"

HORIZONS = ("day", "week", "month")

_FENCE = re.compile(r"```([A-Za-z0-9_+-]*)[ \t]*\n(.*?)```", re.DOTALL)


# A solution is one file's text, or a package: relative path -> text.
Source = str | dict[str, str]

_FILE_HEADER = re.compile(r"\A[ \t]*//[ \t]*file:[ \t]*(\S+)[ \t]*\n?")
_SAFE_PATH = re.compile(r"\A[A-Za-z0-9_][A-Za-z0-9_.-]*(/[A-Za-z0-9_][A-Za-z0-9_.-]*)*\Z")


@dataclass
class Task:
    id: str
    title: str
    horizon: str
    concepts: list[str]
    issues: list[str]
    prompt: str
    visible: list[Case]
    hidden: list[Case]
    references: dict[str, Source] = field(default_factory=dict)
    starters: dict[str, Source] = field(default_factory=dict)
    # Seconds the compiled program may run, when the task needs it tighter
    # than the build timeout: a task that asks for work done in parallel
    # fails a program that does it one job at a time.
    run_limit: float | None = None
    path: Path | None = None

    @property
    def all_cases(self) -> list[Case]:
        return self.visible + self.hidden


def extract_code(reply: str, aliases: tuple = ()) -> str:
    """Pull source out of a model reply.

    Take every fenced block tagged with the language (or untagged) and join
    them — a reply that splits a type and its methods across two blocks is
    common. With no fences at all, assume the whole reply is source.
    """
    blocks = _FENCE.findall(reply)
    if not blocks:
        return reply.strip()
    wanted = [body for tag, body in blocks if not tag or tag.lower() in aliases]
    chosen = wanted or [body for _, body in blocks]
    return "\n\n".join(b.strip() for b in chosen)


def extract_files(reply: str) -> dict[str, str]:
    """The files a reply to a multi-file task sends: every fenced block whose
    first line is `// file: <path>`. Blocks without that line are dropped."""
    out = {}
    for _, body in _FENCE.findall(reply):
        head = _FILE_HEADER.match(body)
        if head:
            out[head.group(1)] = body[head.end():].strip() + "\n"
    return out


def bad_path(path: str, ext: str) -> str | None:
    """Why a file path from a reply can't be written, or None."""
    if not _SAFE_PATH.match(path) or ".." in path.split("/"):
        return f"`{path}` is not a relative path made of letters, digits, `_`, `-`, `.` and `/`"
    if not path.endswith("." + ext):
        return f"`{path}` does not end in `.{ext}`"
    return None


def render_files(files: dict[str, str], fence: str) -> str:
    """Files as a reply would send them, one labelled block each."""
    return "\n\n".join(f"```{fence}\n// file: {path}\n{text.strip()}\n```"
                        for path, text in files.items())


def as_reply(source: Source, fence: str) -> str:
    """A solution written out the way a model is asked to reply with it."""
    if isinstance(source, dict):
        return render_files(source, fence)
    return f"```{fence}\n{source.strip()}\n```"


def _read_source(directory: Path, kind: str, lang: str, ext: str) -> Source | None:
    single = directory / f"{kind}.{ext}"
    if single.is_file():
        return single.read_text(encoding="utf-8")
    tree = directory / kind / lang
    if tree.is_dir():
        return {p.relative_to(tree).as_posix(): p.read_text(encoding="utf-8")
                for p in sorted(tree.rglob(f"*.{ext}"))}
    return None


def _cases(rows: list[dict], where: str) -> list[Case]:
    out = []
    for i, row in enumerate(rows):
        if "input" not in row or "output" not in row:
            raise ValueError(f"{where}[{i}]: a case needs `input` and `output`")
        out.append(Case(row["input"], row["output"]))
    return out


def load_task(directory: Path) -> Task:
    meta = tomllib.loads((directory / "task.toml").read_text(encoding="utf-8"))
    cases = tomllib.loads((directory / "cases.toml").read_text(encoding="utf-8"))
    horizon = meta.get("horizon", "day")
    if horizon not in HORIZONS:
        raise ValueError(f"{directory.name}: horizon must be one of {HORIZONS}")
    visible = _cases(cases.get("visible", []), f"{directory.name}/visible")
    hidden = _cases(cases.get("hidden", []), f"{directory.name}/hidden")
    if not visible or not hidden:
        raise ValueError(f"{directory.name}: needs at least one visible and one hidden case")
    references, starters = {}, {}
    for lang, ext in (("rask", "rk"), ("go", "go"), ("rust", "rs")):
        reference = _read_source(directory, "reference", lang, ext)
        if reference is not None:
            references[lang] = reference
        starter = _read_source(directory, "starter", lang, ext)
        if starter is not None:
            starters[lang] = starter
    return Task(
        id=directory.name,
        title=meta["title"],
        horizon=horizon,
        concepts=list(meta.get("concepts", [])),
        issues=[str(i) for i in meta.get("issues", [])],
        prompt=meta["prompt"].strip(),
        visible=visible,
        hidden=hidden,
        references=references,
        starters=starters,
        run_limit=meta.get("run_limit"),
        path=directory,
    )


def load_tasks(select: str | None = None, root: Path = TASK_ROOT) -> list[Task]:
    """Load every task, optionally filtered by horizon, id, concept, or substring."""
    out = []
    for directory in sorted(root.iterdir()):
        if not (directory / "task.toml").is_file():
            continue
        task = load_task(directory)
        if select and not _matches(task, select):
            continue
        out.append(task)
    return out


def _matches(task: Task, select: str) -> bool:
    for term in select.split(","):
        term = term.strip()
        if not term:
            continue
        if term == task.horizon or term == task.id or term in task.id:
            return True
        if term in task.concepts:
            return True
    return False


def quarantined() -> dict[str, str]:
    """Tasks whose Rask reference doesn't build today, mapped to why.

    A quarantined task leaves the scored set for every language, so the three
    columns always cover the same problems.
    """
    if not QUARANTINE.is_file():
        return {}
    out = {}
    for line in QUARANTINE.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        out[parts[0]] = parts[1].strip() if len(parts) > 1 else ""
    return out
