# octra-sqlite

**Real SQLite inside an Octra Circle.**

[![crates.io](https://img.shields.io/crates/v/octra-sqlite.svg)](https://crates.io/crates/octra-sqlite)
[![docs.rs](https://docs.rs/octra-sqlite/badge.svg)](https://docs.rs/octra-sqlite)
[![ci](https://github.com/tomismeta/octra-sqlite/actions/workflows/ci.yml/badge.svg)](https://github.com/tomismeta/octra-sqlite/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MIT-6f42c1)](./LICENSE)
[![sqlite](https://img.shields.io/badge/sqlite-3.55.0-0f766e)](https://sqlite.org/)

`octra-sqlite` runs the SQLite `3.55.0` C engine inside an Octra `wasm_v1` Circle.
It provides a minimal 6-verb SQLite-shaped CLI (zero `clap`/`rustyline`/`anyhow`
bloat, `~2.3 MiB` macOS release binary with hybrid post-quantum TLS and embedded
SQLite WASM) and a small Rust client for live Circle state: query public
databases without a wallet, create sealed or public-read databases with an Octra
wallet, and verify what was deployed.

If you're new to Octra, start with the official
[Octra docs](https://docs.octra.org/) and
[Circles guide](https://docs.octra.org/user-docs/circles).

- Real SQLite `3.55.0`: SQL runs inside the bundled SQLite C amalgamation.
- Octra-native writes: state-changing SQL is owner-signed through OSW1 owner
  write intent (`libsodium 1.0.23` Ref10 Ed25519 inside WASM).
- Public when you choose: public-read databases can be queried without a
  wallet; sealed databases remain the default.
- Verifiable deployment: the bundled WASM, rebuild inputs, audit script, hashes,
  and live devnet proof metadata ship with each release.

## CLI Quick Start

You need Rust/Cargo 1.96+ from a current Rust toolchain ([rustup](https://rustup.rs/)).
The Circle WASM is embedded and compressed inside the binary; no local WASM
toolchain is required.

```sh
cargo +stable install octra-sqlite --locked
```

Read a public database immediately, no wallet required:

```sh
octra-sqlite 'oct://devnet/octQfYK2fE9RvR9kfj8FJfMBQw1e4EzfHB8Q5Z9J2DCnRBQ' \
  "select id, name from artist order by id;"
```

Open the same database in the interactive `sqlite>` shell:

```sh
octra-sqlite 'oct://devnet/octQfYK2fE9RvR9kfj8FJfMBQw1e4EzfHB8Q5Z9J2DCnRBQ'
```

Configure a funded Octra wallet and create a database:

```sh
octra-sqlite config --wallet ~/wallet.json --network devnet
octra-sqlite new art < examples/artists.sql
octra-sqlite status art --ready
octra-sqlite art "select * from artist order by name;"
```

## Rust Client Quick Start

```toml
[dependencies]
octra-sqlite = "0.7"
```

```rust,no_run
use octra_sqlite::{Client, Result, sql};

fn main() -> Result<()> {
    let client = Client::default();
    let db = client.database(
        "oct://devnet/octQfYK2fE9RvR9kfj8FJfMBQw1e4EzfHB8Q5Z9J2DCnRBQ",
    )?;
    let query = format!(
        "select id, name from artist where name <> {} order by id;",
        sql::text_literal("Unknown")?
    );
    let rows = db.query(&query)?;
    for row in rows.rows() {
        let id: i64 = row.get(0)?;
        let name: &str = row.get_by_name("name")?;
        println!("{id}: {name}");
    }
    Ok(())
}
```

The crate root exports the first-story API: `Client`, `ClientBuilder`,
`Database`, `QueryResult`, `Row`, `SqlValue`, `FromSql`, `ExecuteResult`,
`SubmittedTransaction`, `AuthInfo`, `ProgramInfo`, `StorageInfo`, `ReadMode`,
`Ou`, `SecretKey`, `sql`, `Value`, `Error`, `ErrorKind`, and `Result`.

Writes always take an explicit typed `Ou` budget (`Database::execute(sql, ou)`,
`Database::submit(sql, ou)` + `Database::wait(&submitted)`, or consuming
`prepare_write` -> `sign` -> `submit_signed`). See
[docs/library-boundary.md](./docs/library-boundary.md).

## Writes And Read Modes

Databases are `sealed` by default. Under the current upstream RPC contract,
sealed reads require signed Octra view auth from the Circle owner; writes use
owner-signed OSW1 calls. Neither sealed nor public mode encrypts SQL or stored
data, and write SQL/values are visible in Octra transaction history. See
[docs/policy.md](./docs/policy.md#current-model).

Public-read databases are explicit:

```sh
octra-sqlite new public_art --read-mode public --file examples/artists.sql
```

Public-read SQL queries use unsigned `octra_circleView` and allow walletless
`backup_chunk` export. Writes remain owner-signed OSW1 calls in both modes.
Raw `oct://` targets auto-detect `privacy_class` once per session (`?read_mode=sealed`
or `?read_mode=public` overrides explicitly). `--read-only` is a client-side
write guard, not an authentication mode.

## Wallets

Public-read queries need no wallet. Sealed reads and writes require the Circle
owner's wallet:

```sh
octra-sqlite config --wallet ./wallet.json
printf '%s' "$OCTRA_PRIVATE_KEY_B64" | octra-sqlite config --import-wallet --stdin --output ./wallet.json
octra-sqlite status --local
```

Supported wallet inputs are an official Octra wallet-generator `wallet.json`,
an existing plaintext wallet JSON, or a private key imported via stdin.
Encrypted WebCLI `.oct` files are rejected with import guidance.

## Upgrades

Use `upgrade` to move an existing Circle to the bundled SQLite `3.55.0` engine
while preserving Circle ID, SQLite pages, read mode, and OSW1 owner identity:

```sh
octra-sqlite upgrade art --dry-run
octra-sqlite upgrade art --backup-dir ~/.octra/sqlite/upgrades
octra-sqlite upgrade --rollback ~/.octra/sqlite/upgrades/devnet-oct...-sqlite-3.54.1-20261227
```

Before updating, `upgrade` verifies Circle ownership and OSW1 owner alignment,
checks local config writability, backs up the database, recovers rollback WASM
(via `octra_circleProgramAuth`, tx history, local artifact, or `--previous-wasm`),
writes atomic durable checkpoints (`prepared -> applied -> complete`), submits
one `circle_program_update`, and verifies `sqlite_version()`. On mainnet, any
`> 1 OCT` deploy, upgrade, or rollback requires explicit `--create-ou` / `--ou`
or interactive confirmation showing the exact OCT cost (bare `--yes` never
silently authorizes `> 1 OCT`).

## CLI Commands (6 Verbs + Implicit SQL)

`DATABASE` may be a saved local name or a raw `oct://NETWORK/<circle>` URI.
Prefix `--` to escape a saved database whose name collides with a command verb.

| Command | Purpose |
| --- | --- |
| `octra-sqlite [DATABASE] [SQL...]` | Open interactive `sqlite>` shell or run SQL/dot-commands (`--file`, `--read-only`, `--ou`, `--trace-rpc-json`, `--json`). |
| `octra-sqlite new NAME [SQL...]` | Create a Circle-backed SQLite database (`--read-mode`, `--file`, `--create-ou`, `--ou`, `--manifest`, `--resume URI`). |
| `octra-sqlite restore [DATABASE]` | Validate offline (`--dry-run`) or execute chunked SQL batches (`--file`, stdin, `--ou`, `--bootstrap-owner`, `--json-summary`). |
| `octra-sqlite status [DATABASE]` | Inspect local config/wallet/limits or live Circle health (`--local`, `--limits`, `--ready`, `--verify`, `--integrity`, `--write-smoke`). |
| `octra-sqlite receipt TX_HASH [DATABASE]` | Wait for and verify a submitted Circle transaction receipt without resubmitting SQL. |
| `octra-sqlite upgrade DATABASE` | Back up, upgrade, and verify a Circle (`--dry-run`, `--rollback BUNDLE`, `--previous-wasm`, `--force-after-writes`, `--ou`, `--yes`). |
| `octra-sqlite config [FLAGS]` | Show or update wallet, network profile, and saved database names (`--wallet`, `--import-wallet`, `--network`, `--rpc`, `--save`, `--default`, `--remove`). |

Machine-readable discovery is generated directly from the command table via
`octra-sqlite --help --json`, and static engine limits via
`octra-sqlite status --limits --json` (JSON schema `octra-sqlite.cli.v2`).

### Migrating from `v0.6.4` to `v0.7.0`

Removed `v0.6.4` verbs fail closed with exit code `2` (`invalid_arguments`) and
point to their `v0.7.0` replacements:

- `setup` -> `config --wallet PATH --network devnet` (or `config --import-wallet --stdin`)
- `open DATABASE` -> `octra-sqlite DATABASE`
- `database list|info|set|default|remove` -> `config` / `config --save NAME URI` / `config --default NAME` / `config --remove NAME`
- `wallet status|attach|import` -> `status --local` / `config --wallet PATH` / `config --import-wallet --stdin`
- `check` -> `restore --dry-run [--file PATH]`
- `verify` -> `status DATABASE --verify [--integrity] [--write-smoke]`
- `limits` -> `status --limits`
- `commands` -> `--help --json`
- `deploy --circle URI --bootstrap-owner` -> `new --resume URI`
- `upgrade rollback BUNDLE` -> `upgrade --rollback BUNDLE`

## `sqlite>` Shell (14 Commands)

Run `octra-sqlite DATABASE` to open the `sqlite>` shell.

| Dot command | Purpose |
| --- | --- |
| `.help` | Show shell commands. |
| `.quit` | Exit the shell. |
| `.open DATABASE` | Switch target database and reset per-DB write budget. |
| `.show` | Show target URI, wallet, access policy, mode, and headers. |
| `.mode MODE` | Set output mode: `box`, `table`, `list`, `json`, `line`, or `csv`. |
| `.headers on\|off` | Show or hide column headers. |
| `.tables` | List tables. |
| `.schema [TABLE]` | Show schema DDL. |
| `.indexes [TABLE]` | List indexes. |
| `.fullschema` | Show full SQLite schema via hardened local snapshot. |
| `.read FILE` | Execute SQL script from a file. |
| `.import --csv [--skip N] FILE TABLE` | Import CSV rows into a table. |
| `.backup [main] FILE` | Export generation-pinned `.sqlite` backup file. |
| `.dump [OBJECTS]` | Render SQL dump via hardened local `sqlite3` snapshot. |

## Backup And Restore

```sh
octra-sqlite art ".backup main art.sqlite"
sqlite3 art.sqlite "pragma integrity_check;"

octra-sqlite art ".dump" > art.sql
octra-sqlite new art_copy
octra-sqlite restore art_copy --dry-run --file art.sql
octra-sqlite restore art_copy --file art.sql
```

Local `sqlite3` (`>= 3.37.0` for `-safe` mode) is optional and used only for
exported-file integrity checks, `.dump`, and `.fullschema`.

## Verifiability & Stability

MSRV is Rust 1.96. The `0.7.0` release manifest is
[release/octra-sqlite-0.7.0.json](./release/octra-sqlite-0.7.0.json)
(`542,326` bytes, SHA-256 `fa119457…`, SQLite `3.55.0`). Local release gates run
via `bash scripts/local-gates.sh`. `octra-sqlite` is alpha software for Octra
testing; do not store secrets or irreplaceable production data.

## Reference

- [API docs](https://docs.rs/octra-sqlite)
- [Public surface](./docs/public-surface.md)
- [Headless setup](./docs/headless.md)
- [JSON output](./docs/json-output.md)
- [Operations](./docs/operations.md)
- [Storage model](./docs/storage-model.md)
- [Authorization policy](./docs/policy.md)
- [Toolchain and builds](./docs/toolchain.md)
- [OSR1](./docs/spec/osr1.md) / [OSW1](./docs/spec/osw1.md)

## License, Contributing, Security

MIT ([LICENSE](./LICENSE)). See [CONTRIBUTING.md](./CONTRIBUTING.md) and
[SECURITY.md](./SECURITY.md).
