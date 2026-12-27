# Storage Model

This project runs the real SQLite engine in a `wasm_v1` Circle and implements a
small SQLite VFS whose durable file is Circle key-value storage.

## Layout

- Meta key: `octra.sqlite.vfs.v1.meta`
- Legacy page keys: `octra.sqlite.vfs.v1.page.<8-hex-page-number>`
- Generation page keys:
  `octra.sqlite.vfs.v1.gen.<16-hex-generation>.page.<8-hex-page-number>`
- Generation manifest keys:
  `octra.sqlite.vfs.v1.gen.<16-hex-generation>.manifest`
- Page size: `4096`
- Storage label: `circle_key_value_page_vfs`
- Current writable database limit: `8069` pages
- Current SQLite file limit: `33050624` bytes (`33.05 MB`)
- Octra stable-storage limit: `33554432` key-plus-value bytes (`33.55 MB`)
- Legacy VFS read slots: `8192` pages
- Max dirty pages per `exec`: `1024`
- Max `backup_chunk` pages per view: `32` (automatic client halving fallback
  `32 -> 16 -> 8` for older Circles and constrained RPCs)
- Max CTE cursor limit (`SQLITE_LIMIT_CTES`): `128`

The metadata record stores the durable main-file size, active generation, and
last accepted owner write sequence. Pages are always stored as fixed 4096-byte
values. SQLite temp and journal files are memory-backed inside a single
invocation; only the main database file is durable.

The current limit accounts for the generation-page key, 4096-byte page value,
8-byte manifest entry, metadata record, and manifest key. Each live page costs
4158 stable-storage bytes in the current layout; fixed metadata costs 109
bytes. Therefore `floor((33554432 - 109) / 4158) = 8069` pages. The 8192-slot
internal arrays remain so an unusually large legacy layout can still be read,
but new writes cannot grow beyond the current 8069-page stable layout. This
capacity assumes the Circle's stable storage is dedicated to this VFS; unrelated
keys reduce the space available to SQLite.

The [live devnet capacity probe](https://github.com/tomismeta/octra-sqlite/blob/main/docs/proofs/devnet.md)
reached exactly this page/file limit. The larger 33.55 MB figure is the Octra
stable-storage envelope, not the SQLite file payload available inside the
current VFS layout.

## Application Data Plane

SQLite stable storage owns relational state: rows, indexes, constraints,
metadata, and references. Large documents and media may instead live as Octra
Circle assets, with their canonical path, digest, content type, and application
metadata indexed in SQLite. This keeps binary payloads from consuming database
pages while preserving SQL discovery and integrity checks.

Asset access follows the Circle's independent resource policy. Asset writes
are outside SQLite transactions, backups, restores, and engine rollback; an
indexed digest proves payload integrity, not atomic referential integrity.

That is an application architecture, not a second octra-sqlite storage API.
The crate will not hide Circle assets behind a key-value facade or teach SQLite
to fetch pages from another Circle. A database remains a complete SQLite file
inside one Circle. Workloads that outgrow one database should partition by
complete application-owned databases, such as tenant or bounded time range,
with routing outside SQLite.

The file-size and dirty-page limits are independent. A single statement that
changes more than 1024 distinct pages fails even when the database is well below
its total file-size ceiling. Bulk updates should use deterministic primary-key
ranges so each accepted `exec` stays bounded and retryable.

## Write Path

`exec` opens SQLite through the page VFS, starts `begin immediate`, runs the user
SQL under the SQLite authorizer, commits inside SQLite, then flushes dirty pages
to Circle key-value storage. The response reports whether pages were persisted,
the dirty-page count, the file size, and SQLite's change count.

User SQL is capped at 25,000,000 deterministic SQLite VDBE steps through
`sqlite3_progress_handler`. If exhausted, the transaction rolls back with
`exec_budget_exceeded` before any dirty pages are promoted.

The dirty-page buffer stays in the contract. It keeps writes staged inside the
invocation until SQLite has accepted the transaction. After SQLite commits, the
contract writes a new generation of page keys and promotes the metadata key
last:

- Write dirty pages under the next generation.
- Write a compact manifest mapping each logical page to its physical generation.
- Write metadata version `OSQLVFS4` with file size, generation, and owner
  sequence last.
- Readers use only the manifest named by metadata.

The manifest value is an array of big-endian `u64` generation numbers, one per
logical page in the durable SQLite file. This keeps successful commits sparse:
an update writes dirty pages, one manifest, and metadata. After metadata
promotion, replaced or shrunk physical page versions (including shrunk legacy
`OSQLVFS1` direct-page keys) and the previous manifest are deleted best-effort,
so steady-state storage stays bounded to one live physical value per logical
page plus one manifest. Existing `OSQLVFS1`–`OSQLVFS3` databases remain
readable; the next successful write promotes them to `OSQLVFS4`.

## Read Path

`query` opens an existing database with `SQLITE_OPEN_READONLY` and enables
SQLite `query_only`. It accepts one read-only statement, rejects dangerous
surface area with `sqlite3_set_authorizer`, and returns bounded JSON rows.

The legacy JSON codec intentionally supports only `NULL`, `INTEGER`, and
`TEXT`. `REAL` and `BLOB` results fail closed there.

The typed `query_typed` and `schema_typed` methods return an `OSR1:<base64>`
string. The decoded payload is:

```text
OSR1
u32 column_count
u32 row_count
repeat column_count:
  u32 utf8_name_len
  utf8_name_bytes
repeat row_count * column_count:
  u8 tag
  value bytes
```

Cell tags are:

- `0`: NULL
- `1`: signed 64-bit integer
- `2`: IEEE-754 double as canonical big-endian bits
- `3`: UTF-8 text with a 32-bit byte length
- `4`: blob with a 32-bit byte length

This keeps JSON escaping and presentation out of the contract for clients that
use the typed path. JSON methods remain as a compatibility layer.

Queries are capped at 5,000,000 deterministic SQLite VDBE steps and fail with
`query_budget_exceeded`. The row, response-byte, SQL-byte, and VDBE limits are
independent: a query that returns one row can still exhaust its work budget.

## Persistence Semantics Pass

The current public web client and docs describe Circle deployment, resources,
policy hashes, member roots, and local APIs, but they do not yet document an
explicit all-or-nothing guarantee for every individual WASM key-value write made
during an update. The generation commit protocol means the reference no longer
needs that answer for correctness, though a documented guarantee could simplify
a future version.

The live harness can run a write smoke test when supplied with a funded wallet.
Without writer credentials it still proves live reads, schema, storage, and
SQLite-client access.

## Minimalism Decisions

The page VFS is the right seam for "real SQLite semantics on Octra": it uses
SQLite's official storage extension point and avoids rewriting the SQL engine.
The contract should stay small around that seam:

- Keep SQLite heavily omitted, but do not enable flags that introduce unsupported
  imports or change semantics silently.
- Audit final WASM imports and exports after every build.
- Keep client rendering and convenience tooling outside the contract.
- Keep policy separate from the VFS until caller identity is documented as
  stable across supported networks and the migration and security design is
  approved.

SQLite progress handling bounds engine work inside this contract. General WASM
fuel remains an Octra runtime responsibility because the contract cannot meter
host or runtime work outside SQLite. Current LiteNode source enforces an outer
WASM fuel ceiling; the narrower SQLite budgets remain useful, stable product
limits.
