#!/usr/bin/env bash
# SPDX-License-Identifier: (MIT OR Apache-2.0)
#
# Multi-package build gate.
#
# Nothing in the repo declared a dependency. `grep -rn 'dep "'` across projects/,
# examples/ and tests/ found no hits, so `rask build` across a package boundary
# had no coverage at all — which is how #1112 got in: a library that exports a
# function returning its own struct can't be consumed, and *every* consumer
# fails, whether or not it calls that function.
#
# Each fixture in tests/packages/ is a `libpkg/` and an `app/` that depends on it
# by path. This builds `app/`, runs it, and diffs against `expected.txt`.
#
# A fixture that must be *rejected* carries `expected_error.txt` instead of
# `expected.txt`: the build has to fail and its output has to contain that text.
# Without it the harness could only say "this builds and prints X", so a rule
# that exists to reject something across a package boundary had nowhere to be
# tested.
#
# A fixture that isn't expected to build goes in tests/known_fail_packages.txt
# with its tracking issue — same shape as tests/known_fail_examples.txt. One that
# starts working is reported so the line can be deleted.
#
# Usage:  tests/packages_gate.sh
# Exit:   0 = every fixture builds and matches (or is listed), 1 = otherwise.

set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG_DIR="$ROOT/tests/packages"
KNOWN_FAIL="$ROOT/tests/known_fail_packages.txt"

# `RASK` from the environment runs the gate against another build.
if [ -n "${RASK:-}" ]; then
    :
elif [ -x "$ROOT/compiler/target/release/rask" ]; then
    RASK="$ROOT/compiler/target/release/rask"
elif [ -x "$ROOT/compiler/target/debug/rask" ]; then
    RASK="$ROOT/compiler/target/debug/rask"
else
    echo "error: rask binary not found; build with 'cargo build --release -p rask-cli'" >&2
    exit 2
fi
export RASK_RUNTIME_DIR="${RASK_RUNTIME_DIR:-$ROOT/compiler/runtime}"

known_fail() {
    [ -f "$KNOWN_FAIL" ] || return 1
    grep -qE "^$1([[:space:]]|#|$)" "$KNOWN_FAIL"
}

ok=0
failed=0
expected=0
fixed=()
failures=()

for app in "$PKG_DIR"/*/app; do
    [ -d "$app" ] || continue
    name="$(basename "$(dirname "$app")")"
    expected_out="$(dirname "$app")/expected.txt"
    expected_err="$(dirname "$app")/expected_error.txt"

    # No build directory and no lockfile: the dependency is a relative path in
    # this same tree, so a committed lockfile pins nothing and its checksum goes
    # stale the moment anyone edits the fixture's library — "dependency 'libpkg'
    # has changed" is a confusing way to report a change you just made on purpose.
    rm -rf "$app/build" "$app/rask.lock"

    # A fixture that is about the release build says so in `profile.txt`.
    # Some rules only exist there — `std.testing/T1` strips test blocks in
    # release, and `struct.build/D4a` hangs off that — so without this the
    # gate could only ever see half of them.
    profile="debug"
    profile_file="$(dirname "$app")/profile.txt"
    [ -f "$profile_file" ] && profile="$(tr -d '[:space:]' < "$profile_file")"
    if [ "$profile" = "release" ]; then
        build_out="$(cd "$app" && "$RASK" build --release 2>&1)"
    else
        build_out="$(cd "$app" && "$RASK" build 2>&1)"
    fi
    build_rc=$?

    got=""
    run_rc=1
    if [ $build_rc -eq 0 ]; then
        # The binary takes the package's name, which is the app directory's.
        bin="$app/build/$profile/$(basename "$app")"
        if [ -x "$bin" ]; then
            got="$("$bin" 2>&1)"
            run_rc=$?
        fi
    fi

    # A fixture that must not build: the error is the expected output.
    if [ -f "$expected_err" ]; then
        if [ $build_rc -eq 0 ]; then
            failed=$((failed + 1))
            failures+=("$name — built, and it is meant to be rejected")
        elif ! echo "$build_out" | grep -qF "$(cat "$expected_err")"; then
            failed=$((failed + 1))
            failures+=("$name — rejected, but not with $(cat "$expected_err")")
        elif [ "$profile" = "release" ]; then
            ok=$((ok + 1))
        else
            # The interpreter has to refuse it too: the capability check
            # once lived in `rask build` alone, so `rask run --interp`
            # ran a dependency's FFI nobody had allowed (#2452).
            interp_out="$(cd "$app" && "$RASK" run --interp . 2>&1)"
            if echo "$interp_out" | grep -qF "$(cat "$expected_err")"; then
                ok=$((ok + 1))
            else
                failed=$((failed + 1))
                failures+=("$name — rejected by build, not by run --interp")
            fi
        fi
        continue
    fi

    if [ $build_rc -ne 0 ] || [ $run_rc -ne 0 ]; then
        if known_fail "$name"; then
            expected=$((expected + 1))
        else
            failed=$((failed + 1))
            detail="$(echo "$build_out" | grep -m1 'error' || echo "exit $build_rc")"
            failures+=("$name — $detail")
        fi
        continue
    fi

    if [ ! -f "$expected_out" ]; then
        failed=$((failed + 1))
        failures+=("$name — no expected.txt")
        continue
    fi

    # A fixture with `test` blocks runs on the interpreter too, and the two
    # backends have to agree. Multi-package programs reached only native until
    # `--interp` learned directory mode, which is how XC5's interpreter half sat
    # unexercised while native was already right: two packages conforming one
    # type to one trait, and the interpreter ran whichever block it read last.
    if grep -qs '^test "' "$app"/*.rk; then
        interp_out="$(cd "$app" && "$RASK" test --interp . 2>&1)"
        interp_rc=$?
        if [ $interp_rc -ne 0 ] && ! known_fail "$name"; then
            failed=$((failed + 1))
            failures+=("$name — its tests fail on the interpreter: $(echo "$interp_out" | grep -m1 '✗\|error' || echo "exit $interp_rc")")
            continue
        fi
    fi

    if [ "$got" = "$(cat "$expected_out")" ]; then
        ok=$((ok + 1))
        if known_fail "$name"; then
            fixed+=("$name")
        fi
    elif known_fail "$name"; then
        # A listed fixture may fail either way — #1123 builds and links and
        # then prints 0 for every constant it was handed. "Doesn't build" is
        # not the only way a package boundary goes wrong.
        expected=$((expected + 1))
    else
        failed=$((failed + 1))
        failures+=("$name — output differs from expected.txt")
    fi
done

echo "──────────────────────────────────────────────────"
for f in "${failures[@]-}"; do
    [ -n "$f" ] && echo "FAIL: $f"
done
for f in "${fixed[@]-}"; do
    [ -n "$f" ] && echo "FIXED (drop its line from known_fail_packages.txt): $f"
done
echo "packages gate: $ok ok, $failed failed, $expected known-fail"

if [ ${#fixed[@]} -gt 0 ] && [ -n "${fixed[0]-}" ]; then
    exit 1
fi
[ "$failed" -eq 0 ]
