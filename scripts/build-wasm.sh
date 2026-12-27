#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SQLITE_DIR="${SQLITE_DIR:-"$ROOT_DIR/vendor/sqlite/3.55.0"}"
SODIUM_DIR="$ROOT_DIR/circle/crypto/libsodium-1.0.23"
OUT="${OUT:-"$ROOT_DIR/circle/wasm/octra_sqlite_circle.wasm"}"
if [ -z "${CC:-}" ]; then
  if clang --print-targets 2>/dev/null | grep -Eq 'wasm32|WebAssembly'; then
    CC=clang
  elif [ -x /opt/homebrew/opt/llvm/bin/clang ]; then
    CC=/opt/homebrew/opt/llvm/bin/clang
  else
    CC=clang
  fi
fi

if [ -z "${WASM_OPT:-}" ]; then
  if command -v wasm-opt >/dev/null 2>&1; then
    WASM_OPT="$(command -v wasm-opt)"
  fi
fi

if [ "${REQUIRE_WASM_OPT:-1}" = "1" ]; then
  if [ -z "${WASM_OPT:-}" ]; then
    echo "wasm-opt (Binaryen 134) is required for deterministic release builds; install Binaryen or set REQUIRE_WASM_OPT=0 for unoptimized local testing." >&2
    exit 1
  fi
  if [ "${ALLOW_UNPINNED_WASM_OPT:-0}" != "1" ]; then
    wasm_opt_ver="$("$WASM_OPT" --version 2>/dev/null | sed -n '1p')"
    if ! printf '%s\n' "$wasm_opt_ver" | grep -Eq 'version 134([^0-9]|$)'; then
      echo "expected Binaryen wasm-opt version 134 for reproducible builds, got: $wasm_opt_ver" >&2
      echo "set ALLOW_UNPINNED_WASM_OPT=1 to override for local experimentation." >&2
      exit 1
    fi
  fi
fi

sha256_stream() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | awk '{print $1}'
  else
    shasum -a 256 | awk '{print $1}'
  fi
}

if [ ! -f "$SQLITE_DIR/sqlite3.c" ] || [ ! -f "$SQLITE_DIR/sqlite3.h" ]; then
  echo "SQLite amalgamation not found at $SQLITE_DIR" >&2
  echo "Set SQLITE_DIR or vendor sqlite3.c/sqlite3.h under vendor/sqlite/3.55.0." >&2
  exit 1
fi

if [ ! -f "$SODIUM_DIR/crypto_sign/ed25519/ref10/open.c" ]; then
  echo "Vendored libsodium 1.0.23 Ref10 sources not found at $SODIUM_DIR" >&2
  exit 1
fi

if ! "$CC" --version 2>/dev/null | grep -qi clang; then
  echo "The WASM Circle build requires Clang with wasm32 target support." >&2
  exit 1
fi

if ! "$CC" --print-targets 2>/dev/null | grep -Eq 'wasm32|WebAssembly'; then
  echo "$CC does not advertise a wasm32 target." >&2
  echo "Install a WASI-capable toolchain, then rerun with CC=/path/to/wasi-sdk/bin/clang." >&2
  exit 1
fi

mkdir -p "$(dirname "$OUT")"

EXTRA_CFLAGS=()
if [ -z "${WASI_SYSROOT:-}" ] && [ -d /opt/homebrew/share/wasi-sysroot ]; then
  WASI_SYSROOT=/opt/homebrew/share/wasi-sysroot
fi
if [ -n "${WASI_SYSROOT:-}" ]; then
  EXTRA_CFLAGS+=(--sysroot "$WASI_SYSROOT")
fi

BUILD_DIR="$(mktemp -d)"
trap 'rm -rf "$BUILD_DIR"' EXIT
RAW_OUT="$BUILD_DIR/octra_sqlite_circle.raw.wasm"

# Build SQLite 3.55.0, Circle VFS/engine, and verbatim libsodium 1.0.23 Ref10
# detached Ed25519 verifier (fe_25_5) together under unified LTO -Oz with
# bulk-memory/sign-ext/nontrapping-fptoint and compile-time Circle defaults so
# unused sandbox-denied code paths and per-call PRAGMA parsing are eliminated.
"$CC" \
  --target=wasm32-wasip1 \
  ${EXTRA_CFLAGS:+"${EXTRA_CFLAGS[@]}"} \
  -Oz \
  -flto \
  -nostdlib \
  -ffreestanding \
  -fno-stack-protector \
  -ffunction-sections \
  -fdata-sections \
  -mbulk-memory \
  -msign-ext \
  -mnontrapping-fptoint \
  -Werror=undefined-internal \
  -DCONFIGURED=1 \
  -DNATIVE_LITTLE_ENDIAN=1 \
  -DSODIUM_STATIC=1 \
  -DSQLITE_OS_OTHER=1 \
  -DSQLITE_THREADSAFE=0 \
  -DSQLITE_DEFAULT_MEMSTATUS=0 \
  -DSQLITE_DQS=0 \
  -DSQLITE_DEFAULT_PAGE_SIZE=4096 \
  -DSQLITE_TEMP_STORE=3 \
  -DSQLITE_DEFAULT_LOCKING_MODE=1 \
  -DSQLITE_SECURE_DELETE=1 \
  -DSQLITE_MAX_PAGE_COUNT=8069 \
  -DSQLITE_MAX_MMAP_SIZE=0 \
  -DSQLITE_DISABLE_LFS \
  -DSQLITE_DISABLE_DIRSYNC \
  -DSQLITE_DISABLE_PAGECACHE_OVERFLOW_STATS \
  -DSQLITE_LIKE_DOESNT_MATCH_BLOBS \
  -DSQLITE_OMIT_COMPILEOPTION_DIAGS \
  -DSQLITE_OMIT_DEPRECATED \
  -DSQLITE_OMIT_INTROSPECTION_PRAGMAS \
  -DSQLITE_OMIT_LOAD_EXTENSION \
  -DSQLITE_OMIT_SHARED_CACHE \
  -DSQLITE_OMIT_TRACE \
  -DSQLITE_OMIT_WAL \
  -DSQLITE_OMIT_UTF16 \
  -DSQLITE_OMIT_LOCALTIME \
  -DSQLITE_OMIT_STDIO \
  -DSQLITE_OMIT_TCL_VARIABLE \
  -DSQLITE_OMIT_GET_TABLE \
  -DSQLITE_OMIT_COMPLETE \
  -DSQLITE_OMIT_DECLTYPE \
  -DSQLITE_OMIT_DESERIALIZE \
  -DSQLITE_OMIT_INCRBLOB \
  -DSQLITE_OMIT_BUILTIN_TEST \
  -DSQLITE_DEFAULT_LOOKASIDE=256,64 \
  -DSQLITE_OMIT_TWOSIZE_LOOKASIDE \
  -DSQLITE_OMIT_EXPLAIN \
  -DSQLITE_OMIT_INTEGRITY_CHECK \
  -DSQLITE_OMIT_SCHEMA_PRAGMAS \
  -DSQLITE_OMIT_FLAG_PRAGMAS \
  -DSQLITE_OMIT_SCHEMA_VERSION_PRAGMAS \
  -DSQLITE_OMIT_MEMORYDB \
  -DSQLITE_OMIT_QUICKBALANCE \
  -DSQLITE_OMIT_XFER_OPT \
  -DSQLITE_OMIT_AUTOINIT \
  -DSQLITE_OMIT_AUXILIARY_SAFETY_CHECKS \
  -I "$SQLITE_DIR" \
  -I "$SODIUM_DIR/include/sodium" \
  -I "$SODIUM_DIR/crypto_sign/ed25519/ref10" \
  -I "$SODIUM_DIR/crypto_core/ed25519/ref10" \
  -I "$ROOT_DIR/circle/crypto" \
  "$ROOT_DIR/circle/source/octra_sqlite_circle.c" \
  "$SODIUM_DIR/crypto_sign/ed25519/ref10/open.c" \
  "$SODIUM_DIR/crypto_core/ed25519/ref10/ed25519_ref10.c" \
  "$SODIUM_DIR/crypto_hash/sha512/cp/hash_sha512_cp.c" \
  "$SODIUM_DIR/crypto_verify/verify.c" \
  "$ROOT_DIR/circle/crypto/ed25519_freestanding.c" \
  "$SQLITE_DIR/sqlite3.c" \
  -Wl,--no-entry \
  -Wl,--allow-undefined \
  -Wl,--gc-sections \
  -Wl,--strip-all \
  -Wl,-z,stack-size=1048576 \
  -Wl,--export=octra_alloc \
  -Wl,--export=octra_manifest \
  -Wl,--export=octra_query \
  -Wl,--export=octra_update \
  -o "$RAW_OUT"

if [ -n "${WASM_OPT:-}" ]; then
  "$WASM_OPT" \
    -Oz \
    --converge \
    --low-memory-unused \
    --zero-filled-memory \
    --strip-producers \
    --merge-similar-functions \
    --enable-mutable-globals \
    --enable-sign-ext \
    --enable-bulk-memory \
    --enable-nontrapping-float-to-int \
    "$RAW_OUT" \
    -o "$OUT"
else
  cp "$RAW_OUT" "$OUT"
fi

if [ "${SKIP_WASM_AUDIT:-0}" != "1" ]; then
  "$ROOT_DIR/scripts/audit-wasm.sh" "$OUT"
fi

bytes="$(wc -c < "$OUT" | tr -d ' ')"
b64_len="$(( ((bytes + 2) / 3) * 4 ))"
scalar_load_work="$(( 16 * b64_len ))"
hash="$(sha256_stream < "$OUT")"

printf 'built %s\nbytes %s\nbase64_bytes %s\nscalar_load_work %s\nsha256 %s\n' \
  "$OUT" "$bytes" "$b64_len" "$scalar_load_work" "$hash"
sqlite_hash="$(
  {
    printf 'sqlite3.c\0'
    cat "$SQLITE_DIR/sqlite3.c"
    printf '\0sqlite3.h\0'
    cat "$SQLITE_DIR/sqlite3.h"
  } | sha256_stream
)"
printf 'sqlite_sha256 %s\n' "$sqlite_hash"
printf 'compiler %s\n' "$("$CC" --version | sed -n '1p')"
if [ -n "${WASM_OPT:-}" ]; then
  printf 'wasm_opt %s\n' "$("$WASM_OPT" --version | sed -n '1p')"
else
  printf 'wasm_opt none\n'
fi
