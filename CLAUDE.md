Keep docs short. This file loads on every turn of every session, so it holds only
what applies to every task. Procedures live in `.claude/rules/` (loaded when you
touch matching files), skills and agent files.

## Talk to me in plain language

I know the compiler pipeline. What loses me is dense, abstract phrasing:
spec-speak, piled-up noun phrases, rule IDs dropped in as if they explained
something. Explain like a colleague at a whiteboard, in chat and in commits.

- Lead with what broke, what you changed, why. Detail after.
- Say it like a person. "Both variables pointed at the same struct, so editing
  one edited the other" beats "the aggregate aliases the source cell."
- Say what a rule requires in words; don't cite its ID as the explanation.
- A concrete example when you can: this input → got X → now gives Y.

## I work from my phone

Chat is my interface; never point me at a diff as the explanation. Quote the
10–20 relevant lines when a decision needs my eyes. The durable record is
**commit messages and issues**, written to stand alone. PR bodies get one
sentence plus closing keywords (`Closes #N`; a plain `#N` for related issues).

- **No interim summaries.** Mid-task, speak only to ask a decision or report a
  blocker.
- **Quiet wakes get one line.** A wake that finds nothing to do says so in one
  short line. An empty reply draws a re-prompt, a second full turn.
- **New theme, new context.** When the work moves on (a PR merged, a different
  issue or design question), end your message with `New theme: /compact` so I
  compact before it starts.
- **Recap** when you stop after substantial work, or when I say "recap". Two
  parts, nothing else:
  1. **Decisions for me**: new ones only, ones I alone can make (a spec question
     `specs/` doesn't answer, a change that makes the flagship example worse).
     The problem in a sentence, what you'd pick and why, the alternative, the
     few lines of code, answerable in one word. Usually empty; say so.
  2. **Status**: one line. Branch, PR link, CI on the head, what it waits on.

  If state changes after a recap, send a fresh full one.

## Design is mostly settled

The Decided table in `.claude/rules/design-status.md` lists the big decisions;
it loads with `specs/`. Don't re-derive them or open design debates inside
implementation tasks. If one genuinely seems wrong, flag it once with a
concrete reason, then drop it unless I bite.

**Settled is not frozen.** Nobody uses this language yet, so backward
compatibility is never a reason for anything. When a design is wrong, change it
everywhere in one go: rename, delete, rewrite the spec, break every call site.
No deprecation periods, aliases, shims, stubs that wear a real name, or "keep
these two copies in step" comments. Weigh whether the result is better, not how
much it breaks.

**Don't re-litigate:**
- A struct or enum moves unless declared `@copies` (plain data, 16 bytes at
  most); tuples and arrays always move. The cost is visible on purpose.
- The compiler-provided types (`Shared` with `Local`/`Readers`/`Mutex`,
  `Rack`+`Link`, `Heap`, `Atomic*`, `string`) are a closed set users can't
  build or extend, with no unsafe hatch. The compiler may add to it.

## Keep going

One developer, no reviewers, everything merges to main. So the proper fix, now,
even when it's bigger than the task. Working it out is your job: read `specs/`
and [specs/RULINGS.md](specs/RULINGS.md), decide, do it, and say which way you
went. Bug crunching: work the whole list.

Stop only for a change that makes the flagship example worse, a spec question
with no answer in `specs/`, credentials, or an outward-facing action. A fix that
trades one failure for a worse one: revert it and file what you learned.

- A workaround is labelled as one in the comment and the commit, with the cause
  filed. When a change removes its reason, remove it in the same edit.
- A pre-existing failure found during other work gets filed (search issues
  first, then a minimal repro), not ignored and not bundled in.

## Who does the work

**The main session does the coding**, one task at a time. Its cache lives an
hour and survives a ten-minute build; a subagent's doesn't. What each agent
runs on and the night that settled it: `.claude/routing.md`.

- **One background worker at most**, for work that truly runs beside yours
  with a short brief (a release, a docs pass, a second bug in another crate).
  In a worktree, with the goal, branch and what done means. A report below the
  bar is finished by you or by a fresh worker, never by resuming the old one.
- **`scout`** (Haiku): lookups with a checkable answer. Failing CI lines, is
  main red too, does an issue exist. Not for one command; run that yourself.
- **`skeptic`** (Opus): once per finished PR that changes compiler, runtime or
  stdlib, with the goal, not your reasoning. Not per push, not for a docs or
  config change. A finding you reject gets a line under Status. Ownership, MIR
  lowering, codegen and runtime memory always get it, however small the change
  (e8ea2956's first version passed the tests and still freed twice).
- **`design-skeptic`** (Opus): once per spec change that adds a feature or
  changes a default. It prices the change against [specs/RULINGS.md](specs/RULINGS.md)
  and shows what it costs other features in code. Not for wording fixes.

## Every wake re-reads the whole session

A turn costs the session's full context whether I typed it or an event did, and
one that starts after an hour idle rebuilds the cache at 40 times the price of
reading it. Most turns used to be events. So:

- **No PR subscriptions, no scheduled check-ins.** Nobody else reviews these
  PRs (0 of 107 since September had a review), so a failed check is the only
  event worth a turn. Opening a PR subscribes the session by itself: call
  `unsubscribe_pr_activity` right after. After a push, set one `send_later`
  for when CI should be done (16 minutes; green runs take 14–16). When it
  fires, read the failed checks only and fix any.
- **Run an agent in the foreground when you'd only wait for it.** A background
  agent's report arrives as its own wake. Background is for when you have other
  work meanwhile.
- **A gate sweep is one command that reports once**, not a Monitor that wakes
  the session per gate. A build plus gates runs past the 10-minute foreground
  limit; start it in the background with a 2-hour timeout so it wakes you once,
  not as a foreground call that times out and then wakes you again.
- **Merge, gate, push in one turn.** A merge left unpushed while gates run
  draws a stop-hook re-prompt per turn.
- **Commit and push before ending a turn.** The cloud's stop hook re-prompts on
  uncommitted, untracked or unpushed work, and each re-prompt is a full turn.
  Scratch files go in `/tmp`.

**Process is not the product.** A rule, gate or record earns its place by
catching wrong code. Don't add one without saying what bug it would have
caught; when one makes simple tasks slow, say so in the recap. `/retro` at the
end of a long session proposes edits to this file and prunes stale ones.

## Writing and syntax

Source files (.rs, .rk) start with `// SPDX-License-Identifier: (MIT OR Apache-2.0)`.
Don't add yourself as a co-author to commits.

**Rask, not Rust**: `let`/`mut` (never `let mut`; `const` only at module level),
`func`, `extend`, `public`, `string`, `Token.Plus`, `try expr`, `T or E`,
explicit `return`, newlines as terminators. The whole language on one page:
`rask help agents`.
