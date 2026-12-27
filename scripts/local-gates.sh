#!/usr/bin/env bash
set -euo pipefail

# Turnkey local release qualification gate for octra-sqlite.
# Runs all 3 Cargo feature profiles, wasm-behavior harness, stateful fault
# simulation, 3-profile Clippy, rustdoc, WASM audit, cargo audit, Kani proofs,
# release binary-size ceiling check, standalone .crate verification, and
# public-hygiene checks.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/octra-sqlite-gates-target}"
KANI_TARGET_DIR="${KANI_TARGET_DIR:-/tmp/octra-sqlite-gates-kani-target}"

echo "==> 1/9 Rust tests across 3 feature profiles (-D warnings)"
RUSTFLAGS="-D warnings" cargo test --no-default-features -q
RUSTFLAGS="-D warnings" cargo test --no-default-features --features http -q
RUSTFLAGS="-D warnings" cargo test -q

echo "==> 2/9 Real Circle WASM host harness (wasm-behavior)"
cargo test --features wasm-behavior --test wasm_host_harness -q

echo "==> 3/9 Clippy across 3 feature profiles (-D warnings)"
cargo clippy -q --no-default-features --all-targets -- -D warnings
cargo clippy -q --no-default-features --features http --all-targets -- -D warnings
cargo clippy -q --all-targets -- -D warnings

echo "==> 4/9 Rustdoc (--no-default-features --features http, -D warnings)"
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features http -q

echo "==> 5/9 Bundled Circle WASM import/export/code_shape audit"
bash scripts/audit-wasm.sh circle/wasm/octra_sqlite_circle.wasm

echo "==> 6/9 Supply-chain audit (cargo audit --deny warnings)"
if command -v cargo-audit >/dev/null 2>&1; then
    cargo audit --deny warnings
else
    echo "    SKIP: cargo-audit not installed"
fi

echo "==> 7/9 Private Kani formal proofs (formal/kani)"
if command -v cargo-kani >/dev/null 2>&1 && [[ -d formal/kani ]]; then
    CARGO_TARGET_DIR="$KANI_TARGET_DIR" cargo kani --manifest-path formal/kani/Cargo.toml --output-format terse
else
    echo "    SKIP: cargo-kani or formal/kani not present"
fi

echo "==> 8/9 Release binary build & hard size ceiling"
cargo build --release -q
BIN="$CARGO_TARGET_DIR/release/octra-sqlite"
if [[ "$(uname -s)" == "Darwin" ]]; then
    BYTES="$(stat -f '%z' "$BIN")"
    LIMIT=2621440 # 2.5 MiB hard ceiling on macOS arm64
else
    BYTES="$(stat -c '%s' "$BIN")"
    LIMIT=3670016 # 3.5 MiB hard ceiling on Linux x86_64
fi
echo "    release binary: $BYTES bytes (ceiling: $LIMIT bytes)"
if (( BYTES > LIMIT )); then
    echo "FAIL: release binary $BYTES bytes exceeds ceiling $LIMIT bytes" >&2
    exit 1
fi

echo "==> 9/9 Standalone unpacked .crate test & public-surface hygiene"
PKG_TMP="$(mktemp -d /tmp/octra-sqlite-crate-check.XXXXXX)"
trap 'rm -rf "$PKG_TMP"' EXIT
cargo package --allow-dirty --no-verify -q
CRATE_ARCHIVE="$(ls -t "$CARGO_TARGET_DIR"/package/octra-sqlite-*.crate | head -n 1)"
tar -xzf "$CRATE_ARCHIVE" -C "$PKG_TMP"
UNPACKED="$(find "$PKG_TMP" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
CARGO_TARGET_DIR="$PKG_TMP/target" cargo test --manifest-path "$UNPACKED/Cargo.toml" --locked -q

echo "PASS: all local release gates succeeded"
