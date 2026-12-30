#!/usr/bin/env bash
# SPDX-License-Identifier: (MIT OR Apache-2.0)
#
# Install gate. Follows the install page as a new reader would, on a clean
# HOME with nothing from the build environment:
#
#   1. docs/install.sh, pointed at the binary under test, installs it to
#      ~/.local/bin and prints the PATH line to add;
#   2. a clone of the repository, made the way the install page says;
#   3. the tour's first step runs, and the second passes once its answer is
#      in place, with only the installed binary on PATH.
#
# Nothing ran install.sh before, and it is the first thing every new reader
# runs. The other gates set RASK_RUNTIME_DIR and run the binary from the
# build tree, so a binary that only works there passes them all (v0.1.1
# shipped like that).
#
# Usage:  tests/install_gate.sh
# Exit:   0 = the install page's steps work.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RASK="$ROOT/compiler/target/release/rask"

if [ ! -x "$RASK" ]; then
    echo "no rask binary at $RASK — cargo build --release -p rask-cli" >&2
    exit 1
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
HOME_DIR="$WORK/home"
mkdir -p "$HOME_DIR"

failed=0
fail() { echo "FAIL: $*"; failed=1; }

# A reader's shell: their HOME and the system PATH, nothing this job exported.
reader() {
    env -i HOME="$HOME_DIR" PATH="${READER_PATH:-/usr/local/bin:/usr/bin:/bin}" "$@"
}

# 1. Install.
out="$(reader RASK_DOWNLOAD_URL="file://$RASK" sh "$ROOT/docs/install.sh" 2>&1)"
echo "$out"
[ -x "$HOME_DIR/.local/bin/rask" ] || fail "install.sh left no binary in ~/.local/bin"
grep -q '^Installed ' <<<"$out" || fail "install.sh didn't say what it installed"
grep -qF 'export PATH="$HOME/.local/bin:$PATH"' <<<"$out" \
    || fail "install.sh didn't print the PATH line for ~/.local/bin"

# 2. Clone, as the install page's "Get the tour" says.
clone_line="$(grep -m1 '^git clone --depth 1 --branch release ' "$ROOT/docs/book/src/getting-started/installation.md")"
[ -n "$clone_line" ] || fail "no 'git clone --depth 1 --branch release' line on the install page"
# The page clones GitHub; this clones the commit under test instead. The
# --branch the page names is dropped: it is published at release time.
git clone -q --depth 1 "file://$ROOT" "$WORK/rask" || fail "git clone failed"

# 3. The tour, with only the installed binary on PATH.
export READER_PATH="$HOME_DIR/.local/bin:/usr/local/bin:/usr/bin:/bin"
LEARN="$WORK/rask/docs/book/src/learn"
hello="$(cd "$LEARN" && reader rask run 01-hello.rk 2>&1)"
[ "$hello" = "Hello, Rask!" ] || fail "rask run 01-hello.rk printed: $hello"

if (cd "$LEARN" && reader rask test 02-functions.rk >/dev/null 2>&1); then
    fail "02-functions.rk passes before it's done"
fi
cp "$LEARN/solutions/02-functions.rk" "$LEARN/02-functions.rk"
(cd "$LEARN" && reader rask test 02-functions.rk) || fail "02-functions.rk fails with its answer in place"

if [ "$failed" -ne 0 ]; then
    echo "install gate: FAILED"
    exit 1
fi
echo "install gate: ok"
