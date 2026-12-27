# Public Surface

The reference repo has one primary user-facing entrypoint:

```sh
octra-sqlite
```

Keep routine workflows behind the Rust CLI first. The Rust client library is
the reusable reference client for code and agents. Lower-level scripts are only
for building, auditing, and running local release gates.

There is no separate agent command set. Humans use the readable 6-verb CLI and
14-command `sqlite>` shell. Automation, agents, and services use the exact same
commands with `--json`, `--json-summary`, `status --ready`, `--help --json`,
and `status --limits --json` (envelope schema `octra-sqlite.cli.v2`).

Runtime defaults live in `config/defaults.json`. User config overlays them
under strict `#[serde(deny_unknown_fields)]` parsing. No database names are
bundled by default.

## Command Grammar (6 Verbs + Implicit SQL)

```sh
octra-sqlite config --wallet ~/wallet.json --network devnet
octra-sqlite new art < examples/artists.sql
octra-sqlite status art --ready
octra-sqlite art ".tables"
octra-sqlite art "select * from artist;"
```

Full reference command surface:

```sh
octra-sqlite [DATABASE] [SQL...]
octra-sqlite [DATABASE] --file query.sql --read-only
octra-sqlite new NAME [SQL...]
octra-sqlite new NAME --read-mode public --file schema.sql --manifest database.json --json
octra-sqlite new --resume oct://mainnet/oct... --create-ou 11569664
octra-sqlite restore [DATABASE] --dry-run --file dump.sql
octra-sqlite restore [DATABASE] --file dump.sql --json-summary
octra-sqlite status [DATABASE] [--local | --limits | --ready | --verify | --integrity | --write-smoke]
octra-sqlite receipt TX_HASH [DATABASE] --json
octra-sqlite upgrade DATABASE [--dry-run | --yes]
octra-sqlite upgrade --rollback BUNDLE [--dry-run | --force-after-writes | --yes]
octra-sqlite config [--wallet PATH | --import-wallet [PATH|--stdin] | --network NAME | --rpc URL | --save NAME URI | --default NAME | --remove NAME]
octra-sqlite --help --json
```

Removed `v0.6.4` verbs (`setup`, `deploy`, `verify`, `check`, `limits`,
`commands`, `database`, `wallet`, `open`) fail closed with exit code `2`
(`invalid_arguments`) and migration guidance. Pass `-- NAME` to open a saved
database whose name collides with a command verb.

## Key Semantics

- `new` provisions a Circle with the bundled audited SQLite `3.55.0` WASM
  (using two-step sealed shell + `circle_program_update` on mainnet sealed
  databases), saves local metadata, and runs optional initializer SQL.
  `new --resume URI` completes WASM installation onto an existing owned empty
  Circle shell without risking a second Circle.
- `restore --dry-run` validates SQL script limits and batch planning offline
  (`syntax_checked: false`). `restore` executes batches with validated OSW1
  owner authority (`--bootstrap-owner` supports first-write recovery when
  storage cache is initially empty).
- `status` unifies local checks (`--local`), static engine limits (`--limits`),
  read/write readiness (`--ready`), extended engine/schema checks (`--verify`),
  exported SQLite integrity (`--integrity`), and atomic `CREATE+INSERT`/read/drop
  write smoke (`--write-smoke`).
- `upgrade` backs up the database, writes atomic durable checkpoints
  (`prepared -> applied -> complete`), recovers rollback WASM (via
  `octra_circleProgramAuth`, tx history, local artifact, or `--previous-wasm`),
  submits one `circle_program_update`, and verifies `sqlite_version()`.
  `upgrade --rollback BUNDLE` enforces identity, write-drift, and pre-submit
  recheck guards.
- Budgets use `--ou` / `--create-ou` / `--write-ou` or network-scoped
  `OCTRA_SQLITE_<NETWORK>_WRITE_OU` / `OCTRA_SQLITE_<NETWORK>_VERIFY_WRITE_OU`.
  Mainnet `> 1 OCT` deployments/upgrades/rollbacks never auto-approve under
  bare `--yes`.

## Repository Layout

- `src/main.rs`: minimal binary entrypoint with redacted panic hook.
- `src/crypto.rs`: unified `aws-lc-rs` SHA-256 and Ed25519 helpers.
- `src/cli/mod.rs`: thin orchestrator, budget guards, compressed embedded WASM cache.
- `src/cli/args.rs`: zero-dependency argv parser and auto-generated `--help --json`.
- `src/cli/error.rs`: boxed pointer-sized `CliError` and stable error codes.
- `src/cli/context.rs`: lazy `HttpTransport` and cached config/explorer lookup.
- `src/cli/output.rs`: plain direct `QueryResult` rendering and canonical receipt verdict.
- `src/cli/portability.rs`: single-pass SQL scanner, compiled `ScriptPlan`, generation-pinned backup, CSV import.
- `src/cli/shell.rs`: zero-dependency `BufRead` 14-command `sqlite>` REPL.
- `src/cli/sql.rs`: implicit SQL/script dispatch and `restore` (`--dry-run`, `--bootstrap-owner`).
- `src/cli/inspect.rs`: unified `DatabaseObservation`, `status`, `receipt`, and `config`.
- `src/cli/lifecycle.rs`: unified `install_circle_program`, `new`, `new --resume`, `upgrade`, `upgrade --rollback`.
- `src/cli/sqlite3_adapter.rs`: hardened host `sqlite3` adapter.
- `src/client/`: reusable Rust client (`Client`, `ClientBuilder`, `Database`, `SecretKey`, native `QueryResult`/`Row`/`SqlValue`/`FromSql`, `Ou`, consuming write capabilities, `client::raw`).
- `src/protocol/`: transport-independent wire formats (`OSR1`, `OSW1`, `Tx`, `OCE1`, `budget`, `backup_policy`, `submission_policy`, `upgrade_guard`, `target`).
- `src/private_file.rs`: owner-only atomic file replacement primitives.
- `build.rs`: deflate-9 WASM compression and `CARGO_PKG_VERSION`-derived manifest inclusion.
- `circle/source/octra_sqlite_circle.c` & `circle/wasm/octra_sqlite_circle.wasm`: freestanding C Circle contract & audited WASM.
- `scripts/local-gates.sh`, `scripts/audit-wasm.sh`, `scripts/build-wasm.sh`, `scripts/check-native-fuel.py`: verification and build scripts.
