# Toolchain

The reference user path does not require a WASM toolchain. The repo ships the
audited Circle WASM at `circle/wasm/octra_sqlite_circle.wasm`; `octra-sqlite new`
and `octra-sqlite deploy` use that artifact by default.

## User Requirements

- Rust/Cargo 1.96 or newer for the CLI. `rustup stable` is recommended; distro
  packages can lag behind the lockfile. Use `cargo +stable ...` or
  `rustup default stable` when a server still defaults to an older toolchain.
  Cargo must support lockfile version 4.
- The stock `sqlite3` CLI only for local export/integrity workflows: `.dump`,
  `.fullschema`, and `verify --integrity`.
- A funded Octra wallet for writes and deploy/update calls on the configured
  network.
- Network access to the configured Octra RPC.

Users do not need Docker, Python, WABT, WASI, a C compiler, or local `sqlite3`
for the cold start path.

When copying source to a server, prefer a Git-native archive so platform
sidecar files are not included:

```sh
git archive --format=tar HEAD | tar -x -C /opt/octra-sqlite/source
```

If you must create a tarball on macOS, disable AppleDouble files:

```sh
COPYFILE_DISABLE=1 tar -cf octra-sqlite.tar .
```

## Builder Requirements

Only builders who modify `circle/source/octra_sqlite_circle.c` need:

- A WASI-capable `clang` that supports `--target=wasm32-wasip1`.
- `wasm-objdump` from WABT for import/export auditing.

Homebrew LLVM builders can set `WASI_SYSROOT` to the `wasi-libc` sysroot:

```sh
WASI_SYSROOT=/opt/homebrew/opt/wasi-libc/share/wasi-sysroot \
CC=/opt/homebrew/opt/llvm/bin/clang \
bash scripts/build-wasm.sh
```

## Current Bundled Build

The current bundled Circle WASM artifact is:

```text
compiler Homebrew clang version 22.1.8
wasm_opt wasm-opt version 134 (version_134.a) -Oz --converge --low-memory-unused --zero-filled-memory --strip-producers --merge-similar-functions
crypto libsodium 1.0.23-RELEASE Ref10 detached Ed25519 (fe_25_5)
sqlite_version 3.55.0
sqlite_sha256 f069740dddc13f3fe8d07e8f3a9f37032b5c575e5df9a1b92ee1e979463d90eb
sqlite3_c_upstream_sha3_256 0ec0baba5c3f7d2a1b50193495f90d4336bf218d7d10ee29af0c7dedf16d3156
amalgamation_zip_sha3_256 d1ae05ff834bde94ce8d795034d3727ea12fae09711b96703539ba580b824214
code_bytes 542326
base64_bytes 723104
scalar_load_work 11569664
code_hash fa119457948f830149ae9085903d0c2c8f181074c30cead1a8e634fbf4e87c7a
artifact circle/wasm/octra_sqlite_circle.wasm
```

The same values are recorded in `release/octra-sqlite-0.7.0.json` and checked by
`octra-sqlite status`. `scripts/audit-wasm.sh` verifies both the exact
import/export allowlist and upstream `circle_wasm_native` module `code_shape`
caps (`types=55/10000`, `imports=8/256`, `functions=1472/10000`,
`globals=1/1000`, `tables=1/1`, `memories=1/1`, `exports=5/256`,
`elements=1/1000`, `data_segments=311/1000`, `arity=13/32`, `locals=53/4096`).
Live devnet and mainnet proofs for `0.7.0` are recorded separately once
completed.

OSW1 verification uses verbatim vendored **libsodium `1.0.23-RELEASE`** Ref10
detached Ed25519 (`fe_25_5`) and SHA-512 sources (provenance in
`circle/crypto/libsodium-1.0.23/PROVENANCE.json`), compiled under unified `-Oz`
LTO alongside SQLite `3.55.0` and post-optimized with Binaryen
`wasm-opt -Oz --converge`. Verification runs strictly detached in-place
(`ED25519_COMPAT` undefined: canonical scalar/key checks plus small-order
rejection) without copying the signature and message into recovery buffers.

The JavaScript host and the original Wasmtime harness did not meter native
fuel. Passing those paths alone is not proof that a write fits Octra's native
runtime. The reproducible fixture below used 11,873,213 fuel against the
pinned public source snapshot; the original size-only artifact exhausted the
standard 20,000,000 limit. This is not a universal SQL budget guarantee.
The live node reports source `f7637a7eda10b78702ad56844707f7fd308db0e3`;
its exact source archive was unavailable (404), so equivalence to the replay
snapshot has not been established. Live deployment proof is separate.
A subsequent isolated devnet deployment confirmed the signed default/Unicode
fixture at 11,876,379 receipt effort with an explicit 15,000,000 OU budget;
persisted rows, backup integrity, and non-owner sealed-read rejection passed.
This fresh-deployment proof does not cover network upgrade or rollback.
That deployment used the preceding artifact (`6108d174…`), not the current
verifier-capacity correction (`69b9a16e…`). A separate fresh devnet deployment
of the current artifact has now confirmed its personalized program identity,
owner-signed sealed reads, default/Unicode persisted rows, and backup
integrity, plus signed non-owner sealed-read rejection. Normal devnet upgrade
from 3.53.4 to 3.54.1, clean rollback, and re-upgrade preserved the exact rows.
A new post-upgrade write, independent three-row read, and backup integrity
passed; rollback dry-run refused to cross the post-upgrade write.

Private-file replacement relies on Rust 1.96's native `std::fs::rename`
replacement support on Windows, without a delete-first fallback. Source/API
review is not native Windows execution proof; that runtime verification
remains outstanding.

The release manifest JSON is also the source of truth for the small historical
metadata catalog of blessed previous Circle WASM epochs: release range, byte
length, base WASM SHA-256, and GitHub source URL. The crate does not bundle
those old WASM bytes. `upgrade` uses the catalog only to guide operators toward
the correct previous artifact; actual rollback bytes still come from chain
history, local artifacts, or `--previous-wasm`, and are accepted only after the
reconstructed personalized hash matches the live program hash exactly.

## Reproduce The Native Fuel Check

`scripts/check-native-fuel.py` performs an offline, standard-profile native
replay with a public deterministic test seed, not a user wallet. It checks a
signed default/Unicode write, exact persisted rows, signature tampering, and
replay rejection. It requires Python 3, Node, a C compiler, and a separately
built native host. These are optional verification tools, not client/runtime
dependencies. The script fails closed if the unused HFHE service is invoked.

The measured native host was built from public LiteNode snapshot
[`ce9cef504b`](https://github.com/octra-labs/lite_node/tree/ce9cef504b),
covering both `standard` (`20,000,000` fuel) and `active_update`
(`meter_guest_writes=true`, `154,000,000` fuel) profiles. On macOS, after
extracting that snapshot:

```sh
export LITENODE=/path/to/lite_node-ce9cef504b
native_target="$(mktemp -d)"
cargo rustc --locked --release \
  --manifest-path "$LITENODE/lib/core/circle_wasm_native/Cargo.toml" \
  --target-dir "$native_target" --lib -- \
  --crate-type=cdylib -C link-arg=-Wl,-undefined,dynamic_lookup
python3 scripts/check-native-fuel.py --matrix --native-library \
  "$native_target"/release/deps/liboctra_circle_wasm_host-*.dylib
```

Measured for the bundled `0.7.0` SQLite `3.55.0` artifact (`fa119457…`,
`542,326` bytes, `scalar_entry_work = 11,569,664`):

- `write_effort_standard`: `2,528,724` WASM (`14,098,388` full consensus <= `20M`);
  `write_effort_active_update`: `2,532,864` WASM (`14,102,528` full consensus)
- `multi_statement_batch_20_rows` (`5,019` SQL bytes): `4,108,748` WASM (`15,678,412` full consensus <= `20M`)
- `query_effort`: `865,149` WASM (`12,434,813` full consensus <= `20M`);
  `query_typed_effort`: `863,202` WASM (`12,432,866` full consensus)
- `bad_signature_effort`: `1,035,838` WASM (`12,605,502` full consensus);
  `replay_effort`: `1,038,655` WASM (`12,608,319` full consensus)
- `cte_limit_rejection` (10-level nested CTE bomb): `2,665,515` WASM (`14,235,179` full consensus <= `20M`, `too many CTEs`)
- `backup_chunk` (`8` pages): `1,019,984` WASM (`12,589,648` full consensus, `43,847` bytes);
  (`32` pages): `4,049,012` WASM (`15,618,676` full consensus <= `20M`, `174,920` bytes)
- Sparse single-row `active_update` writes across DB size (full consensus):
  `13,429,154` (`2` pages) -> `13,445,277` (`128` pages) -> `13,559,546`
  (`1,024` pages) -> `13,951,279` (`4,096` pages) -> `14,457,837` (`8,069` pages / `33.05 MB`; all `<= 20M`).

Re-run this check after every compiler or crypto change before updating release
integrity constants. The build rejects non-Clang compilers and ignored/failed
unroll directives; that alone is not a substitute for measured native execution.

## Optional Rebuild

If you change the contract source, rebuild locally with:

```sh
bash scripts/build-wasm.sh
```

`scripts/build-wasm.sh` still prints the compiler version, SQLite source hash,
WASM byte length, and WASM SHA-256 hash on every build.

Docker and Python are not required for the normal build or client. Python is
used only by the optional native fuel audit above.
