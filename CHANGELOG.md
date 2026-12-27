# Changelog

## 0.7.0

Breaking client, CLI, protocol, and SQLite engine release aligning `octra-sqlite`
with current Octra mainnet (`octra-mainnet`) and SQLite 3.55.0.

### SQLite 3.55.0 & Circle WASM Engine

- Upgraded the vendored Circle SQLite amalgamation from `3.54.1` to `3.55.0`
  (verified SHA3-256) and pruned superseded `3.53.*` / `3.54.1` vendor trees.
- Enforced SQLite `3.55.0`'s `SQLITE_LIMIT_CTES` (`128`) inside the Circle
  engine to stop exponential nested-CTE cursor blowups deterministically.
- Replaced TweetNaCl's 16-limb `crypto_sign_open` (`8.77M` fuel) with verbatim
  vendored **libsodium `1.0.23-RELEASE`** Ref10 detached Ed25519 verification
  (`fe_25_5`, strict RFC 8032 canonicality and small-order rejection,
  `circle/crypto/libsodium-1.0.23/PROVENANCE.json`), switched Circle VFS and
  allocator paths to WASM `bulk-memory` (`memory.copy` / `memory.fill`), direct
  aligned page reads, single-call `host_kv_get`, in-place bump `realloc`,
  direct `sqlite3_mem_methods`, compile-time SQLite Circle defaults (zero
  per-call `PRAGMA` SQL parsing), safe verbatim-amalgamation `SQLITE_OMIT_*`
  flags (including `-DSQLITE_OMIT_TCL_VARIABLE`), and `wasm-opt -Oz --converge`:
  cuts verification fuel **8.5x** (`8.77M` -> `1.04M`), query fuel **~2x**
  (`1.43M` -> `863K`), and full consensus write effort from `25.77M` to
  `14.10M` (`+5.90M` headroom under the `20M` standard cap).
- Qualified streamed `backup_chunk` transfers up to `32` pages (`128 KiB` raw /
  `175 KiB` response, `15.62M` full-consensus view effort under Octra's `20M`
  view ceiling — **4x fewer RPCs**), advertised via
  `storage_info.max_backup_chunk_pages`, with automatic halving fallback down to
  `8` pages on range, response-size, or view-fuel errors.
- Fixed `gc_replaced_pages` in `OSQLVFS4` so shrinking a legacy `OSQLVFS1`
  direct-page database deletes shrunk `gen=0` page keys instead of leaving stale
  pages reachable on a future sparse regrow.
- Aligned embedded-NUL byte rejection and exact SQL byte-length framing across
  `circle/source/octra_sqlite_circle.c` and Rust `protocol::osw1::frame`.
- Extended `scripts/audit-wasm.sh` to enforce upstream `circle_wasm_native`
  module `code_shape` caps (`functions`, `globals`, `segments`, `types`,
  `imports`, `exports`, `arity`, `locals`, `tables`, `memories`).
- Rebuilt the bundled Circle WASM (`542,326` bytes, `scalar_load_work`
  `11,569,664`, SHA-256
  `fa119457948f830149ae9085903d0c2c8f181074c30cead1a8e634fbf4e87c7a`), added
  `0.6.4` to `historical_wasm_catalog`, and published
  `release/octra-sqlite-0.7.0.json`.

### Octra Mainnet Compatibility & Protocol Hardening

- Implemented upstream OCE1 opening transaction signing
  (`["octra:transaction:circle", chain_id, signing_domain, canonical_tx]`),
  verified bit-for-bit against upstream `webcli` and `lite_node` golden vectors.
- Added fail-closed `octra_runtimeVersion` pin verification (`NetworkPin`,
  `RuntimeVersion`, `TxSigningMode`) before every transaction signature: mainnet
  requires `opening` signing with exact `chain_id` and `domain` match; custom
  networks require explicit pins.
- Added validated private-field `protocol::tx::Tx::unsigned(...)` with canonical
  decimal normalization, control-character escaping, and local `body_hash`
  verification on every `octra_submit` (failing closed on `missing_tx_hash` or
  `tx_hash_mismatch`).
- Added `octra_recommendedFee` integration and rate/cap-aware compute budgeting
  (`Ou(NonZeroU64)`, `FeeQuote`, `Database::recommended_fee`): rejects budgets
  below `minimum` without silent escalation (`budget_below_minimum`) and blocks
  devnet-sized `15M` OU budgets on mainnet (`budget_exceeds_work_cap`) before
  signing.
- Replaced unscoped `OCTRA_SQLITE_WRITE_OU` / `OCTRA_SQLITE_VERIFY_WRITE_OU`
  with network-scoped `OCTRA_SQLITE_<NETWORK>_WRITE_OU` /
  `OCTRA_SQLITE_<NETWORK>_VERIFY_WRITE_OU` (`20000000` devnet default under
  `scalar_work` and `20M` cap, `25000` mainnet default = `25M` work); legacy
  unscoped env vars fail closed with migration guidance.
- Derived `deploy_circle` and `circle_program_update` minimum OU from
  `max(network_minimum, 16 * len(code_b64))` on devnet (`11,569,664` OU for the
  bundled `0.7.0` WASM under active `scalar_work`) and from
  `max(network_minimum, 200,000)` on mainnet (`200,000` OU / `0.20 OCT`, matching
  upstream `rule_graph.ml` and `circle_metadata` signed-fee billing with a
  pinned `1.0 OCT` RPC-minimum ceiling), blocking silent `> 1 OCT` mainnet
  deploys without explicit authorization and never silently escalating explicit
  `--ou` / `--create-ou`.
- Added mainnet two-step sealed provisioning (`deploy_circle` with
  `privacy_class: "sealed"` and `code_b64: null`, followed by owner
  `circle_program_update`) to match upstream `tx_envelope.ml` public-image rules
  without silently downgrading sealed databases to public.
- Narrowly retried read-only views (never `octra_submit`) on transient JSON-RPC
  `-32005` (`Program view busy` / `circle view busy`), excluding view timeouts.
- Rejected unsupported Circle privacy classes (`scoped`, `circle`) with
  `unsupported_privacy_class`, and detected `circle_owner` vs OSW1 owner-key
  divergence (`owner_authority_mismatch`) in `status`, `verify`, and `upgrade`.
- Made `octra_circleProgram` / `octra_circleProgramAuth` the first-choice
  rollback WASM recovery path in `upgrade`, tolerated WASM fuel exhaustion on
  pre-upgrade `sqlite_version()` (while keeping ownership, storage/auth,
  `already_current`, and post-upgrade `3.55.0` verification fail-closed) so
  fuel-trapped legacy Circles can still upgrade in place, fixed
  post-`--write-smoke` rollback guard preservation (including reconciliation
  for historical `v0.6.4` bundles), and rejected contradictory `--skip-backup
  --require-integrity` flags.

### Breaking Rust API, Transport & Security Hardening

- Enforced `#![forbid(unsafe_code)]` across the crate and installed a redacted
  panic hook in `src/main.rs` alongside a whole-binary credential sentinel test.
- Replaced `ClientOptions` with non-`Clone`/non-`Debug` `ClientBuilder` and
  non-`Clone`/zeroizing `SecretKey` (supporting official `keyPair.secretKey`
  wallets in core); `Client::default()` now performs zero filesystem or env reads.
- Eliminated ad-hoc `HttpTransport` construction across `client::raw` and CLI;
  upgraded to `ureq 3.6` + `rustls 0.23.49` (`aws-lc-rs`, hybrid post-quantum
  `X25519MLKEM768`) and lean `wasmtime` (`cargo audit --deny warnings` clean,
  zero `ring`), moving `ed25519-dalek 3.0` (`curve25519-dalek 5.1.1`) and
  `sha2 0.11` to dev-dependency differential tests. Added
  SSRF/DNS-rebinding `DestinationPolicy`, disabled redirects and ambient proxies,
  and separated unpooled write submission from pooled reads.
- Added native `SqlValue`, opaque `QueryResult`, borrowed `Row<'a>`, strict
  `FromSql<'a>` (with duplicate-column ambiguity checks), and `sql::text_literal`
  / `sql::blob_literal`; decoded OSR1 directly to native values and failed closed
  on non-OSR1 `query_typed` payloads instead of returning empty tables.
- Collapsed `Database` writes onto explicit-budget `execute(sql, ou)`,
  `submit(sql, ou)`, `wait(&submitted)`, and single-use consuming `PreparedWrite`
  / `SignedWrite` capabilities (removed `src/client/safety.rs`).
- Removed `--private-key-b64` / `--public-key-b64` argv flags, `--build` /
  `--wasm` from `new`, `--allow-unconfigured` from `deploy`, and legacy env vars
  `OCTRA_SQLITE_TARGET`, `OCTRA_CIRCLE_ID`, and
  `OCTRA_SQLITE_EMIT_SQL_ONCHAIN_EVENT`.

### Radical CLI, Runtime & Binary Minimalism

- Cut the public CLI from 15 commands + 8 nested subcommands + 3 interactive
  wizards + a 267-LOC handwritten `commands` catalog to **6 verbs + implicit SQL**
  (`[sql] [DATABASE] [SQL]`, `new` with `--resume`, `restore` with `--dry-run`,
  `status` with `--ready`/`--verify`/`--integrity`/`--write-smoke`/`--local`/`--limits`,
  `receipt`, `upgrade` with `--rollback`, and `config`), and cut the interactive
  shell from 24 to **14 dot-commands**. Removed `v0.6.4` verbs fail closed with
  exit code `2` (`invalid_arguments`) and exact migration guidance; `--` escapes
  saved database names colliding with verbs.
- Bumped the CLI JSON envelope schema identifier from `octra-sqlite.cli.v1` to
  `octra-sqlite.cli.v2` (without touching `OSR1`, `OSW1`, `OSQLVFS4`, or
  `octra-sqlite.upgrade.bundle.v1`) and auto-generated `--help --json` directly
  from the single command table.
- Eliminated duplicate CLI machinery: one single-pass SQL scanner & compiled
  `ScriptPlan` (4 splits -> 1, 2 batch constructions -> 1) with validated owner
  authority (`verify_pinned_db_id`), one canonical receipt verdict, direct
  borrowed `QueryResult` table/list/CSV rendering (zero JSON round-trips for
  human output), one unified `DatabaseObservation` model, and one
  `install_circle_program` primitive preserving all durable upgrade checkpoints.
- Cut redundant RPC traffic: per-session cached `ReadMode::Auto` discovery
  (508 -> 255 max Auto backup RPCs, 11 -> 5 Auto status, 16 -> 6 Auto verify),
  combined balance+nonce preflight on sealed `new`, single `auth_info` read per
  status/verify, single `schema_typed` deriving tables locally, atomic
  `CREATE+INSERT` `--write-smoke` (1 fewer paid tx), adjacent verified
  `program_info` reuse, and lazy HTTP transport initialization.
- Removed `clap`, `rustyline`, `rpassword`, `anyhow`, `dirs`, `ed25519-dalek`,
  and `sha2` from default runtime dependencies (reusing `aws-lc-rs` for SHA-256
  and Ed25519 while keeping hybrid PQ-TLS `X25519MLKEM768`), deflate-compressed
  the embedded Circle WASM in `build.rs` (`542,326` bytes deflate-compressed), derived
  the manifest path from `CARGO_PKG_VERSION`, enforced `#[serde(deny_unknown_fields)]`
  on config, and tuned `[profile.release]` (`opt-level="z"`, `lto="fat"`,
  `codegen-units=1`, `strip=true`, `panic="abort"`), shrinking the macOS arm64
  release binary by **~69%** (`7.59 MiB` -> `~2.31 MiB`, `40` total runtime crates).
- Added wire-only deterministic fault simulation (`tests/stateful_sim.rs`),
  atomic config durability tests, a turnkey local verification harness
  (`scripts/local-gates.sh`) with a hard binary-size ceiling, and a tightened
  10-bullet `AGENTS.md` contributor contract.

### CLI, Shell, Portability & Formal Verification

- Centralized all host `sqlite3` invocations in one hardened adapter
  (`-init /dev/null -batch -bail -safe -readonly`, stripped wallet env vars,
  private `0700` temp snapshot dirs, flag-like `.dump` selector rejection) and
  added preflight rejection for Circle-disallowed `3.55.0` SQL statements.
- Unified interactive `sqlite>` shell and `restore` onto one shared SQL
  completeness scanner (multi-line quotes, comments, triggers), made dot-command
  errors recoverable, and reset per-database write budgets on `.open`.
- Tuned multi-statement SQL script and `restore` batching to `1,500`-byte /
  `10`-statement targets with solo-batch isolation for `CREATE [UNIQUE] INDEX`
  and `REINDEX` (single statements up to `8,191` bytes still execute alone),
  keeping multi-table indexed `.dump -> restore` batches inside Octra's active
  `scalar_work` `20M` consensus ceiling.
- Enforced `--read-only` across interactive `.read` / `.import`, unified CLI
  exit codes (`0`/`1`/`2`) and JSON envelopes (with closed-set `error.next`
  recovery actions), and emitted structured `restore_partially_applied` details
  on multi-batch restore failures.
- Added private zero-dependency `formal/kani/` proofs over 5 pure production
  policy kernels (`8/8` harnesses, 100% `kani::cover!` satisfied) and upgraded
  `scripts/check-native-fuel.py` for the full `lite_node` `active_update` /
  `backup_chunk` / CTE / 8,069-page scaling matrix.
- Local gates, `8/8` Kani proofs, `26/26` WASM behavior suite, offline native
  fuel matrix, live devnet qualification (including `v0.6.4 -> v0.7.0` upgrade
  and rollback), and read-only mainnet preflight all passed.

## 0.6.4

- Updated existing TLS dependencies to `rustls` 0.23.46,
  `rustls-webpki` 0.103.16, and `webpki-roots` 1.0.10; raised the optional
  Wasmtime behavior-harness minimum to 36.0.19. These patch updates add no
  direct dependencies and do not change the bundled Circle WASM.
- Updated the 0.6.4 maintenance release to SQLite 3.54.1 with an engine
  identity derived from SQLite's compiled version. The WASM behavior suite
  covers function-valued defaults and rejection of adding
  a `rowid` column without changing existing rows or schema.
- Verified local storage upgrade and reopen from 3.53.4 through 3.54.1 and
  back on the pinned upstream JavaScript host. Network upgrade and rollback
  were verified separately on an isolated devnet Circle.
- Cut signed views and program-info reads over to upstream length-prefixed
  `octra_circle_auth_v2` frames, preserving public read routing and OSW1 writes.
- Corrected current sealed-read capability facts and documentation to
  Circle-owner authentication under the upstream RPC contract. Public reads
  permit complete-file export; neither mode encrypts SQL or stored data.
- Added 0.6.3 artifact metadata to the historical rollback catalog while
  preserving prior releases and their dated network evidence.
- Reduced OSW1 verification fuel by compiling TweetNaCl at `-O3` without
  LTO and fully unrolling its fixed field-multiplication loops, preserving
  arithmetic and authorization. Added a metered signed-write regression
  that fails on the original size-only artifact.
- Replayed signed writes in the pinned public native-host source snapshot:
  the original artifact exhausts the standard 20-million-fuel cap; the
  reproducible offline fixture uses 11,873,213 fuel with the optimized artifact.
  Source-snapshot equivalence to the deployed node is not established.
  Added an optional native replay utility covering persistence, bad signatures,
  and replay protection without user wallets or network access.
- Confirmed the preceding `6108d174…` artifact's isolated devnet write at
  11,876,379 receipt effort, including persisted default/Unicode rows, backup
  integrity, and non-owner sealed-read rejection.
- Confirmed a fresh devnet deployment of the current `69b9a16e…` artifact,
  owner-signed sealed reads, persisted default/Unicode rows, and backup
  integrity, plus non-owner sealed-read rejection.
- Verified normal devnet upgrade from 3.53.4 to 3.54.1, clean rollback, and
  re-upgrade with the original rows preserved. A new post-upgrade write,
  independent three-row read, and backup integrity passed; rollback dry-run
  refused to cross that write. No mainnet rollout was performed.
- Corrected operational guidance: 1,000 and 200,000 OU both receive the
  same native 1-million-effort floor. Larger explicit budgets affect fees;
  the CLI does not silently raise them. Missing receipts require transaction
  status inspection before any retry.
- Aligned walletless public reads with Octra's `privacy_class: public`
  program-view policy across historical and current browser/resource modes.
- Added typed `Database::storage_info()` inspection while preserving the raw
  response and compatibility with previously deployed SQLite Circles.
- Added `ExecuteResult::effort()` for confirmed runtime effort reported by
  Octra receipts, without changing the CLI command language or Circle WASM.
- Added typed explicit-budget `Database::execute_with_ou`,
  `execute_no_wait_with_ou`, `prepare_write_with_ou`, and
  `prepare_write_no_wait_with_ou`; existing methods retain `1000` OU.
- Receipt polling now recognizes numeric receipt-not-found code 112 and makes
  one transaction-status lookup after bounded receipt exhaustion. Rejected,
  failed, and dropped transactions retain precise terminal errors in the CLI
  instead of being reported as pending; submissions are never replayed.
- Rollback rechecks the reviewed program hash, storage generation, and owner
  sequence immediately before submission, aborting changed state for replan
  even with `--force-after-writes`. External writers must still be paused:
  this client guard is not an atomic chain-side comparison.
- Private-file replacement uses native `std::fs::rename` on Windows without
  deleting the destination first. Native Windows runtime verification remains
  outstanding.
- Corrected the OSW1 verifier output buffer to hold the full signature plus
  message required by TweetNaCl, including maximum-length `exec`/`exec_trace`
  inputs. The rebuilt artifact is 633,864 bytes, SHA-256
  `69b9a16e7d92084b7383cb8564d757784f249a24ca54ce49bb01a158a3a3fa2d`.

## 0.6.3

- Rebuilt the bundled Circle WASM with SQLite 3.53.4, taking SQLite's
  upstream fixes for problems in 3.53.0 through 3.53.3.
- Added the 0.6.1-0.6.2 Circle WASM as a metadata-only historical upgrade
  catalog entry so rollback recovery can identify the previous 3.53.3 epoch
  without bundling old WASM bytes.
- Added `--ou` for ordinary CLI SQL writes, `new` initializer SQL, and restore
  batches, plus `OCTRA_SQLITE_WRITE_OU` as the CLI write budget default.
- Added `verify --write-ou`, `upgrade --write-smoke --write-ou`, and
  `OCTRA_SQLITE_VERIFY_WRITE_OU` for confirmed write-smoke rehearsals.
- Added `receipt TX_HASH [DATABASE] --json` for following an already-submitted
  Circle transaction without resubmitting SQL.
- Added `nonce` and signed `ou` metadata to submitted write results and
  introduced the stable `receipt_pending` CLI error code for accepted writes
  whose receipt is not available before the wait deadline.
- Promoted `sqlite_version` and `program_version` to stable top-level
  `status --json` fields alongside `read_ready`, `write_ready`,
  `engine_current`, and `upgrade_needed`.
- Added operator hints for query/write execution budget exhaustion while
  keeping the existing `query_budget_exceeded` and `exec_budget_exceeded`
  automation codes.
- Split `verify --write-smoke` into explicit create, insert, query, and cleanup
  steps and report each write in JSON output.
- Added a pre-upgrade local metadata writability check so service config
  permission problems fail before the Circle program update is submitted.
- Updated the release manifest, toolchain record, README badge, and roadmap for
  the 3.53.4 engine epoch.
- Recorded the Octra Vitals mainnet upgrade proof before crates.io publish.
- Added a WASM harness smoke test for the 3.53.4 engine path: version reporting,
  expression-index reads, JSON extraction, and malformed JSONB failure.
- Updated the optional `wasm-behavior` harness dependency to `wasmtime` 36.0.13
  to keep `cargo audit` green.
- Made the GitHub Release publish workflow idempotent when the crate version is
  already present on crates.io.
- Kept OSR1/OSW1, owner-write authorization, storage accounting, execution
  budgets, root Rust entry points, and runtime dependencies unchanged from
  `0.6.2`.

## 0.6.2

- Routed ordinary one-statement CLI query and execute through the same
  `Database` data plane used by Rust applications, while keeping tracing,
  scripts, restore, deploy, verify, and upgrade on explicit control-plane
  plumbing.
- Split the CLI catch-all module into focused onboarding,
  database, SQL, inspection, deployment, catalog, and test modules without
  changing commands or output envelopes.
- Preserved precise RPC, Circle, receipt, and local policy error codes at their
  construction sites; added `Error::code()` while retaining the existing CLI
  JSON error vocabulary and broad `ErrorKind` categories.
- Curated the docs.rs crate landing page and advanced module boundaries while
  keeping the README focused on product use.
- Added the GitHub-side trusted-publishing workflow from exact release tags
  through a dedicated release environment; crates.io-side publisher
  registration remains the one-time setup before using OIDC publish.
- Zeroized pasted/imported private-key text on every exit path and made the
  standalone `wasm-behavior` test feature self-contained without changing the
  resolved dependency set.
- Kept SQLite 3.53.3, the bundled Circle WASM, OSR1/OSW1, owner-write
  authorization, top-level CLI commands, JSON envelopes, and root Rust types
  unchanged from `0.6.1`.

## 0.6.1

- Added deterministic SQLite progress-handler budgets: 5,000,000 VDBE steps
  per query and 25,000,000 per exec, with stable limit errors and rollback on
  exhausted writes.
- Corrected current generation-manifest capacity to 8,069 pages and 33.05 MB
  of SQLite file data under Octra's 33.55 MB key-plus-value storage cap, while
  retaining 8,192 legacy VFS read slots. Upgrade preflight refuses a legacy
  database that is already larger than the target engine can write.
- Exposed the 1,024-dirty-page per-exec limit in human and JSON capability
  output, with bulk-update guidance.
- Made upgrade preflight read durable owner sequence from `storage_info` when
  storage-independent `auth_info` omits it.
- Made config parsing, nonce decoding, receipt confirmation, query row counts,
  and OSR1 decoding fail closed; OSR1 now rejects oversized counts, invalid
  UTF-8, non-finite reals, and allocation/offset overflow.
- Routed public `ProgramInfo` reads through the unsigned Octra RPC and made
  explicit URI read modes take precedence over saved metadata.
- Removed the ambient WASM deployment override. Normal upgrades now use only
  the integrity-checked embedded release artifact; deliberate custom deploys
  require explicit command flags.
- Made upgrade bundles durable before chain submission with atomic
  `prepared -> applied -> complete` manifest transitions.
- Replaced fixed smoke tables with unique collision-safe tables; verify always
  attempts a confirmed cleanup and reports cleanup failure.
- Made config, backup, upgrade-manifest, and RPC-trace files private and atomic
  where applicable; RPC tracing now refuses to overwrite an existing file.
- Made sealed-read and write-transaction visibility explicit in human output,
  manifests, `limits --json`, README, security guidance, and operations docs.
- Documented that public-read access permits full database backup and that
  foreign-key enforcement is currently off.
- Kept SQLite 3.53.3, OSR1/OSW1 wire formats, owner-write authorization, root
  Rust API, and the eight-import/five-export WASM surface unchanged.

## 0.6.0

- Rebuilt the bundled Circle WASM with SQLite 3.53.3.
- Added `octra-sqlite upgrade` as a setup-style guided workflow and
  `octra-sqlite upgrade DATABASE` as the direct safe in-place engine upgrade
  path for existing database Circles.
- Added `upgrade --dry-run` for owner, storage, rollback, and target-engine
  preflight without writing.
- Added private local upgrade bundles containing the SQLite backup, recovered
  previous personalized WASM when available, and an `upgrade.json` manifest
  with the engine epoch boundary.
- Named default upgrade bundles with network, Circle ID, previous SQLite
  version, and date.
- Added `octra-sqlite upgrade rollback BUNDLE` to restore the previous verified
  Circle program from an upgrade bundle.
- Made rollback refuse to cross post-upgrade writes unless
  `--force-after-writes` is supplied; forced rollback takes a fresh backup
  first.
- Made `--write-smoke` clean up its smoke table after the write cycle while
  still recording that clean rollback now requires `--force-after-writes`.
- Restored public deployment/read proof sections and personalization fields in
  the release manifest so the upgraded live WASM hash remains reproducible.
- Embedded the bundled Circle WASM and release manifest in the binary so
  installed builds do not depend on the source/build directory at runtime.
- Added a release-manifest-backed, metadata-only historical WASM catalog plus
  `upgrade --previous-wasm PATH` for rollback recovery from older
  owner-personalized deployments without bundling old WASM bytes in the crate.
- Made the rollback-byte bypass explicit as `upgrade --unsafe-no-rollback`;
  the normal upgrade path still refuses to apply without rollback bytes.
- Renamed the full-SQL event opt-in to
  `OCTRA_SQLITE_EMIT_SQL_ONCHAIN_EVENT` so the permanence of SQL event tracing
  is visible at the call site.
- Made `rollback.clean` nullable when live counters are unavailable, while
  keeping rollback fail-closed.
- Added `engine_current` and `upgrade_needed` status JSON fields so healthy old
  engines are reported as upgrade candidates instead of generic failures.
- Made no-op upgrade preflight report `status: "already_current"` and mark
  rollback as not relevant.
- Raised the documented MSRV to Rust/Cargo 1.96+ after downstream staging
  exposed 1.88 install incompatibility with the resolved CLI dependency set.
- Kept OSR1/OSW1 wire formats, read modes, owner-write authorization, JSON
  envelope schema, and the Rust root API unchanged from `0.5.2`.

## 0.5.2

- Made raw Circle targets detect the Octra read surface from Circle metadata, so
  public-read databases can be opened with `oct://NETWORK/CIRCLE` without
  adding `?read_mode=public`.
- Split `status --json` readiness into `read_ready` and `write_ready`. The
  top-level `ready` and `status --ready` gate now track read/query readiness,
  while owner-write capability is reported separately.
- Reduced setup/wallet warning noise for explicit public-capable targets:
  walletless public reads are reported as a supported mode, not a broken owner
  setup.
- Preserved malformed wallet-load errors on public-read sessions, so public
  reads can continue without hiding why signed operations are unavailable.
- Added masked feedback for interactive private-key paste while keeping input
  out of shell history.
- Added `cargo audit` to CI for published-crate supply-chain checks.
- Raised the documented MSRV to Rust/Cargo 1.88+ so the lockfile can use
  patched HTTP cookie/time dependencies without a supply-chain audit ignore.
- Kept the bundled Circle WASM, OSR1/OSW1 wire formats, deployed event strings,
  and on-chain contract behavior unchanged from `0.5.1`.

## 0.5.1

- Refactored the README for public package readers: CLI and Rust client quick
  starts now appear above the fold, Octra context, the root Rust API, read
  modes, wallet setup, verifiability, stability, CLI commands, and shell
  dot-command reference stay visible.
- Added crates.io/docs.rs badges, MSRV/stability notes,
  license/contributing/security links, and a crates.io-safe ASCII architecture
  diagram.
- Added `Client::default()` for config-free public reads, mirrored the README's
  Rust example in crate docs, and guarded the constructor in the public-surface
  test.
- Swapped the default HTTP transport dependency from `reqwest` to `ureq` and
  moved the crate to Rust edition 2024.
- Refreshed `CONTRIBUTING.md` and included it with `SECURITY.md` in the crate
  package so README links resolve from crates.io.
- Added CI coverage for clippy and the `http`-without-`cli` feature
  configuration used by docs.rs.
- Kept CLI commands, JSON envelopes, Rust API, OSR1/OSW1 wire formats, bundled
  Circle WASM, and public-read behavior unchanged from `0.5.0`.

## 0.5.0

- Reshaped the Rust public API for the first crates.io-ready debut:
  `Client -> Database -> query/execute/inspect`.
- Promoted the first-story Rust types to the crate root:
  `Client`, `ClientOptions`, `Database`, `QueryResult`, `ExecuteResult`,
  `SubmittedTransaction`, `AuthInfo`, `ProgramInfo`, `ReadMode`, `Value`,
  `Error`, `ErrorKind`, and `Result`.
- Moved raw session/RPC helpers under `client::raw`.
- Renamed public Rust API types for consistent product vocabulary and removed
  old aliases before any public Rust production users existed.
- Added `Database::wait(&SubmittedTransaction)` so `execute_no_wait` has a
  complete high-level confirmation path.
- Replaced the old free operation-safety helper with `Operation::safety()`.
- Settled saved-database CLI naming on `database default NAME`.
- Added a public-surface compile tripwire and a config alias-cycle guard.
- Updated Rust examples and library-boundary docs to use root imports.
- Kept the bundled Circle WASM, OSR1/OSW1 wire formats, CLI commands, JSON
  envelopes, and public-read behavior unchanged from `0.4.0`.

## 0.4.0

- Added explicit public-read database creation with
  `new DATABASE --read-mode public`.
- Added public-read routing: public database reads use `octra_circleView`, while
  sealed database reads keep `octra_circleViewAuth`.
- Recorded a devnet public-read proof Circle with unsigned SQL reads and an
  on-chain non-owner write rejection.
- Kept writes unchanged: all state-changing SQL still uses owner-signed OSW1
  calls.
- Saved read-mode and Circle tuple metadata for new databases and exposed it in
  manifests, `database list`, `database info`, `status`, `limits --json`, and
  `commands --json`.
- Made raw `oct://` targets default to sealed reads unless saved metadata or an
  explicit `?read_mode=public`/`?read_mode=auto` marker says otherwise.
- Simplified interactive `new` to the product path: explicit database name,
  read mode, confirmation. Wallet, network, default database, and manifest path
  are resolved from configuration and conventions.
- Simplified `setup` to wallet and network configuration. Database defaults are
  established by `new`.
- Added a shared wallet onboarding flow for `setup` and guided `new`: use
  `wallet.json` from the official Octra wallet generator, attach existing
  plaintext wallet JSON, paste a private key through a hidden terminal prompt,
  or continue without a wallet for public-read queries only.
- Accepted the official Octra wallet-generator JSON shape
  (`keyPair.publicKey` / `keyPair.secretKey`) and preserved that file shape when
  importing through the generator-guided setup path.
- Added `rpassword` as a CLI-only dependency for no-echo interactive private-key
  import; the protocol/client core and `--no-default-features` build stay
  dependency-light.
- Kept `.oct` WebCLI wallets out of the direct import path: they are explained
  as encrypted/PIN-protected and reserved for a future paired, confirming
  external signer flow.
- Shortened human `new` output and added a manifest `read_uri` field for
  shareable public-read database URIs.
- Removed redundant public command surfaces: `init`, `quickstart`, command
  aliases, option aliases, and legacy config aliases.
- Kept `setup --yes` as the scriptable setup path and `new --sample NAME` as
  the built-in sample path.
- Updated README and reference docs around one clean cold-start path and
  explicit sealed/public read modes.
- Made walletless public-read the first cold-start path in README.

## 0.3.4

- Added guided `octra-sqlite new` database creation for interactive first-run
  setup.
- Added `new --schema FILE --manifest FILE --json` for scriptable database
  creation with a machine-readable deployment manifest.
- Added `commands --json` for machine-readable command and JSON-envelope
  discovery.
- Refuse to create a new saved database when the local database name already
  exists, before any Circle creation or spend.
- Added `new` to the stable CLI JSON envelope documentation.
- Tightened public docs around database-first ontology and neutral headless
  setup examples.

## 0.3.3

- Added compact RPC trace modes: `full`, `summary`, `request_only`, and
  `response_meta`, with `full` preserved as the default exact trace.
- Expanded `limits --json` into the supported automation capability surface for
  versions, SQL/result limits, restore behavior, auth boundaries, and trace
  modes.
- Tightened JSON error output with `exit_code` and stable error classifications
  for SQL rejection, auth, result limits, RPC, wallet, target, and write
  failures.
- Added a binary-level JSON contract fixture for `limits --json` and JSON error
  envelopes.
- Rebuilt the bundled Circle WASM so `auth_info` no longer reads SQLite page
  metadata, allowing owner-signed first writes on empty sealed database Circles.
- Added `deploy --bootstrap-owner` for explicit owner-checked recovery of an
  empty Circle whose deployed program cannot expose `auth_info` before first
  storage pages exist.
- Added `restore --bootstrap-owner` for the exact empty-storage cache bootstrap
  case: first restore batch only, full `oct://` URI required, OSW1 signed, then
  normal `auth_info` verification resumes.
- Made `restore --bootstrap-owner` idempotent after bootstrap: if `auth_info`
  is already readable, restore continues through the normal owner-auth path.
- Added bounded retry/backoff for transient RPC read/view/receipt failures,
  including rate limits and non-JSON gateway responses, without replaying write
  submissions.
- Added `status --json` readiness booleans and `wallet status` for headless
  wallet path, permissions, caller, and target read/write checks.
- Reduced restore/backfill RPC pressure by reusing verified owner-auth metadata
  during a restore run while still signing every write.
- Made restore batch failures compact by default, with SQL hash and preview;
  full SQL text is available with `--verbose-sql`.
- Persisted local creation metadata for new saved databases: owner wallet,
  owner public key, database id, code hash, code bytes, create transaction, and
  bootstrap program update transaction.
- Published a refreshed devnet proof for the rebuilt 0.3.3 Circle WASM,
  including write-smoke, backup integrity, and non-owner write rejection
  evidence.
- Documented Rust/Cargo 1.87+, pinned source installs, read/write auth,
  restore/backfill happy path, result limits, and compact trace usage.
- Added local tool settings to `.gitignore` so machine-specific files cannot be
  committed accidentally.

## 0.3.2

- Added `--trace-rpc-json FILE` for one-shot read SQL JSON-RPC trace files.
- Added `restore --json-summary` for compact restore automation output.
- Documented stable CLI JSON envelope shapes in `docs/json-output.md`.
- Documented rustup/Cargo lockfile expectations and service-user install
  permissions for headless deployments.
- Kept the bundled Circle WASM unchanged from 0.3.1.

## 0.3.1

- Added `restore DATABASE --file dump.sql` for large SQL restores with internal
  batching, progress, and stable JSON output.
- Added `DATABASE --sql-file FILE` and stdin execution so automation does not
  need to pass large SQL through shell arguments.
- Added `check DATABASE --sql-file dump.sql` to validate script size, batching,
  and known restore limits without writing.
- Added `limits [DATABASE]` to expose statement-size, restore, transaction,
  owner-write, and read-only guard behavior.
- Added `--json` output for `status`, `verify`, `database list`,
  `database info`, `restore`, `check`, and `limits`.
- Added structured JSON errors for automation, including `sql_too_large`,
  `transactions_not_supported`, `read_only`, `database_error`, `wallet_error`,
  `target_error`, and `rpc_error`.
- Added `--read-only` for one-shot SQL execution.
- Documented headless/server use, large restore, idempotent imports, concurrency,
  and migration guidance.
- Rebuilt the bundled Circle WASM so query tail validation delegates to SQLite
  instead of a contract-owned SQL comment parser.

## 0.3.0

- Added `.backup ?main? FILE` and `.save FILE` to export Circle-backed SQLite
  pages as a normal local `.sqlite` file.
- Added `verify --integrity`, which exports a pinned backup and runs local
  `sqlite3` `pragma integrity_check;`.
- Added SQLite-shaped portability commands: `.dump`, `.read`, `.output`,
  `.once`, `.import --csv`, `.indexes`, and `.fullschema`.
- Changed `.dump` and `.fullschema` to render from a pinned local SQLite
  snapshot using stock `sqlite3`, instead of a project-specific SQL renderer.
- Added backup chunk streaming to the Circle view API, pinned to a generation so
  backups fail if storage changes mid-stream.
- Removed the public Remilia database from bundled defaults; examples remain
  explicit under `examples/`.
- Added crates.io package metadata and an intentional package include list.
- Rebuilt the bundled Circle WASM for the backup view surface.

## 0.2.1

- Made the protocol/client core build without HTTP or CLI dependencies.
- Kept normal `cargo install --path . --locked` behavior unchanged through
  default features.
- Hardened wallet signing state so sessions keep a signer instead of cloned
  private-key strings.
- Verified supplied public keys match the private key and tightened supported
  private-key forms.
- Removed the client-side SQL read/write prefix heuristic; the CLI now defers
  single-statement classification to SQLite inside the Circle.
- Preserved script-style `.read` and multi-statement execution through the
  signed write path.
- Removed undocumented legacy top-level aliases in favor of the SQLite-shaped
  `octra-sqlite DATABASE "SQL"` path, `database`/`db`, `status`, and `verify`.
- Retired `.proof` as a synonym until a real proof artifact exists.
- Added plain explorer links for writes and live status when a network explorer
  profile is configured.
- Fixed `new --no-name` follow-up instructions so status uses the `oct://` URI.
- Rebuilt the bundled Circle WASM so single-statement reads accept SQLite
  trailing comments.

## 0.2.0

- Refactored the Rust code around a reusable protocol/client boundary while
  keeping the SQLite-shaped CLI as the primary user experience.
- Added the reusable client-to-database API shape for
  native Rust callers.
- Added devnet and mainnet network profiles, with devnet defaulting to
  `https://devnet.octrascan.io/rpc` and mainnet preloaded as
  `https://octra.network/rpc`.
- Added the public Remilia example database to bundled config.
- Added a tiny read-only Remilia API example under `examples/remilia-read-api/`.
- Improved SQLite error expressiveness for both read and write failures.
- Preserved owner-only write intent enforcement for state-changing SQL.
- Refactored the code so REST APIs, MCP servers, A2A agents, web apps, and
  other transports can build on the same protocol/client core.
- Added protocol/client tests and configuration hygiene checks.
- Kept the bundled Circle WASM artifact unchanged from the audited devnet proof.

## 0.1.0

- Added `octra-sqlite new NAME`, a SQLite-style database creation flow that
  creates a Circle with native signed RPC, deploys the SQLite WASM,
  saves an `oct://` database URI, and can initialize schema/data with sqlite-style
  positional SQL, stdin, `--sql`, or `--read`.
- Added `octra-sqlite setup`, `octra-sqlite quickstart NAME`, wallet
  auto-discovery, and `new --sample remilia` for the beginner path while keeping
  flag-driven `init`, `new`, and `deploy` for advanced users.
- Added `octra-sqlite status` and `release/octra-sqlite-0.1.0.json` so a clean
  checkout can validate config, wallet discovery, the bundled WASM artifact,
  manifest metadata, and live database health.
- Added `octra-sqlite config`, `octra-sqlite database info`, and shell `.show`
  so the CLI exposes wallet, RPC, database, and shell state directly.
- Changed the page VFS from full-generation snapshots to sparse
  `OSQLVFS3` manifest commits: successful writes now persist dirty pages, one
  manifest, and metadata, then garbage-collect replaced page versions.
- Collapsed the public CLI toward the stock `sqlite3` feel: `octra-sqlite DB
  "SQL"` and one-shot dot commands are the primary path, with CSV mode, timer,
  and output redirection in the shell.
- Split the Rust CLI into focused modules for command orchestration, output
  rendering, and OSR1 typed-result decoding.
- Deployed a clean `v0.1.0` reference program to a public devnet Circle.
- Proved live SQLite writes with receipt-confirmed create, insert, update, and
  delete transactions.
- Added typed result methods for `REAL` and `BLOB` support outside legacy JSON.
- Pinned SQLite `now` to a deterministic VFS timestamp.
- Added allocator overflow guards and VFS-level read-only enforcement.
- Documented current policy, wallet-role, and key-value atomicity boundaries.
- Replaced the stale Docker-based CI step with Rust tests, shell syntax checks,
  bundled WASM size/hash checks, import/export audit, and the Wasmtime behavior
  harness.
- Removed archived Python/proof tooling from the public reference surface and
  rewrote the README around the minimal user journey.
- Moved concrete SQL walkthroughs into `examples/` so the README stays generic
  and minimal.
