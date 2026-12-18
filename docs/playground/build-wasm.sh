#!/bin/sh
# SPDX-License-Identifier: (MIT OR Apache-2.0)
#
# Builds the playground's engine, docs/playground/pkg/rask.wasm: rask-miri and
# the C runtime for wasm64. The deploy, CI and docs/serve.sh all run this, so
# what CI tests is what the site ships.
#
# Needs:
#   - a nightly toolchain with rust-src (wasm64 is tier 3, so std is built here)
#   - clang 19 or newer for the C. Set RASK_WASM_CC to one, or install the
#     `ziglang` Python package (`pip install ziglang`), whose clang is used.
#     RASK_WASM_AR names the archiver; zig's `ar` goes with zig's clang.
set -e

here="$(cd "$(dirname "$0")" && pwd)"
compiler="$here/../../compiler"
target="${CARGO_TARGET_DIR:-$compiler/target}"

if [ -z "$RASK_WASM_CC" ]; then
    py="${PYTHON:-python3}"
    zig_dir="$("$py" -c 'import ziglang, os; print(os.path.dirname(ziglang.__file__))' 2>/dev/null)" || {
        echo "build-wasm.sh: no clang for wasm64. Set RASK_WASM_CC to clang 19+, or pip install ziglang." >&2
        exit 1
    }
    # zig's clang can't find its own headers when run as `python -m ziglang`,
    # hence the explicit resource dir.
    mkdir -p "$target/wasm-cc"
    cat > "$target/wasm-cc/cc" <<EOF
#!/bin/sh
exec "$py" -m ziglang clang -resource-dir "$zig_dir/lib" "\$@"
EOF
    cat > "$target/wasm-cc/ar" <<EOF
#!/bin/sh
exec "$py" -m ziglang ar "\$@"
EOF
    chmod +x "$target/wasm-cc/cc" "$target/wasm-cc/ar"
    RASK_WASM_CC="$target/wasm-cc/cc"
    RASK_WASM_AR="${RASK_WASM_AR:-$target/wasm-cc/ar}"
fi
export RASK_WASM_CC RASK_WASM_AR

cd "$compiler"
cargo +nightly build --release \
    -Zbuild-std=std,panic_abort -Zbuild-std-features=compiler-builtins-mem \
    --target wasm64-unknown-unknown -p rask-wasm

mkdir -p "$here/pkg"
cp "$target/wasm64-unknown-unknown/release/rask_wasm.wasm" "$here/pkg/rask.wasm"
echo "wrote docs/playground/pkg/rask.wasm"
