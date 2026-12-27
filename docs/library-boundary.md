# Library Boundary

`octra-sqlite` has four maintained Rust layers.

## Root

The crate root is the first-story application API:

```rust
use octra_sqlite::{Client, Ou, sql};

let client = Client::from_default_config()?;
let db = client.database("organization")?;
let query = format!(
    "select id, first_name from person where last_name = {} order by id;",
    sql::text_literal("Lovelace")?
);
let rows = db.query(&query)?;
for row in rows.rows() {
    let id: i64 = row.get(0)?;
    let name: &str = row.get_by_name("first_name")?;
    println!("{id}: {name}");
}
```

Root exports are intentionally small:

- `Client`, `ClientBuilder`, `Database`, and `SecretKey`
- `QueryResult`, `Row`, `SqlValue`, `FromSql`, `ExecuteResult`, and
  `SubmittedTransaction`
- `AuthInfo`, `ProgramInfo`, `StorageInfo`, `ReadMode`, and `Ou`
- `sql` (`text_literal`, `blob_literal`)
- `Value`, `Error`, `ErrorKind`, and `Result`

`Client` is the control plane: explicit configuration, non-`Clone` secret key
material, shared `Transport` ownership, and database selection. `Client::default()`
is purely in-memory with zero filesystem or environment reads. `Database` is the
data plane: SQL reads, writes, and inspection.

The CLI's routine SQL, shell, backup, restore, and inspection paths share this
same `Database` and `Client` transport boundary. CLI-only workflows keep
operator concerns (RPC tracing, script batching, restore, deployment, and engine
upgrades) in `src/cli/` without inflating the root API.

### Native Query Results

`Database::query(sql)` decodes OSR1 payloads directly into an opaque
`QueryResult` holding validated rectangular rows of native `SqlValue` cells
(`Null`, `Integer(i64)`, `Real(f64)`, `Text(String)`, `Blob(Vec<u8>)`) without
a JSON round-trip. `Row<'a>` borrows columns and cells from `QueryResult`:

- `row.get::<T>(index)` and `row.get_by_name::<T>(name)` enforce strict
  `FromSql<'a>` conversions (no silent string-to-number or BLOB-to-UTF-8
  coercions; integer overflow fails closed; `Option<T>` maps `NULL` to `None`).
- Duplicate column names fail closed with an ambiguity error on named access;
  positional access always works.
- Non-OSR1 `query_typed` payloads that are not recognized contract errors fail
  closed with `ErrorKind::Decode` rather than producing empty tables.

### Explicit Budgets & Consuming Write Capabilities

- `Database::execute(sql, ou)` signs with OCE1 opening framing (verified against
  `octra_runtimeVersion` and `octra_recommendedFee`), verifies the returned
  `tx_hash` against local `body_hash`, and waits for a verified receipt targeting
  the selected Circle.
- `Database::submit(sql, ou)` returns `SubmittedTransaction` (with required
  `circle`, `wallet`, and verified `tx_hash`); pass it to `Database::wait(&submitted)`
  to complete confirmation.
- Staged signing uses consuming, non-`Clone` capabilities:
  `prepare_write(sql, ou) -> PreparedWrite`, `sign(prepared) -> SignedWrite`,
  and `submit_signed(signed)` / `submit_signed_and_wait(signed)`.
- `Ou` wraps `NonZeroU64`; budgets below `minimum` fail closed with
  `budget_below_minimum` (never auto-escalated) and budgets exceeding
  `max_useful_ou` on rate-scaled networks such as mainnet (`154,000` OU cap at
  `work_per_raw = 1000`) fail closed with `budget_exceeds_work_cap` pre-signing.
- `Database::storage_info()` returns typed VFS state and optional engine limits
  (including `max_backup_chunk_pages`). `Database::recommended_fee(op_type)`
  queries `octra_recommendedFee`. `ExecuteResult::effort()` exposes confirmed
  runtime effort when Octra reports it.

Receipt waits poll at most 45 times with two-second pauses between attempts
(transport retries/latency are additional), treating numeric RPC error 112 as
receipt absence. After exhaustion, one transaction-status lookup recognizes
`rejected`, `failed`, and `dropped` as `ErrorKind::Receipt` with codes
`transaction_rejected`, `transaction_failed`, and `transaction_dropped`.
Details retain `tx_hash`, `status`, and the returned `transaction`.
Unresolved absence remains a timeout in the library; other RPC errors remain
errors. The CLI maps unresolved submitted writes to `receipt_pending` without
masking terminal errors. Neither waiting nor no-wait submission replays SQL.

`Error::kind()` supplies a stable broad category. `Error::code()` preserves a
precise machine-readable code supplied by a remote source or assigned at a
local protocol boundary. Callers should not classify human error text.

## Client

`octra_sqlite::client` is the advanced application integration layer.

It exposes local config types and helpers:

- `Config`, `NetworkConfig`, `DatabaseMetadata`, `NetworkPin`, `RuntimeVersion`,
  and `TxSigningMode`
- `config_path`, `load_config`, and `write_config`

It exposes the supported transport seam:

- `Transport`
- `HttpTransport`, `DestinationPolicy`, and `RpcTraceMode` (behind `http`)

It exposes the advanced write/signer and fee types:

- `PreparedWrite`, `PreparedOwnerWrite`, `SignedWrite`
- `FeeQuote`, `Ou`

## Raw

`octra_sqlite::client::raw` is narrow, transport-bound RPC plumbing for
adapters and operational tooling (`view`, `circle_info`, `program_info`,
`circle_program`, `transaction`, `transactions_by_address`, `runtime_version`,
`recommended_fee`). Every helper binds to an explicit `&Client<T>` or
`&Database<T>` and never constructs implicit HTTP transports.

## Protocol

`octra_sqlite::protocol` is transport-independent, IO-free wire format support:

- `budget`: `Ou`, `FeeQuote`, and rate/cap-aware Circle compute work math
- `osr1`: direct native `SqlValue` / `DecodedTable` and JSON OSR1 decoding
- `osw1`: owner write intent framing (with NUL and byte-length guards)
- `sql`: `text_literal` and `blob_literal` formatters
- `target`: `oct://` database URI parsing and read modes
- `tx`: validated canonical Octra `Tx`, `body_hash`, `RuntimeVersion`,
  `NetworkPin`, and OCE1 opening signing frames

Adapters should not reimplement OSR1, OSW1, target parsing, or transaction
canonicalization.

## Boundaries

The CLI remains the primary product surface for humans and automation. Rust
applications use the root `Client`/`Database` API first.

Do not add servers, frameworks, query builders, ORMs, agent runtimes,
compatibility aliases, or duplicated command surfaces to the core repo. Those
belong in examples or downstream adapters if they earn their weight.
