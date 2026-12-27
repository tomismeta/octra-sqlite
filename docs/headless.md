# Headless Setup

Use the same 6-verb CLI on a server or VPS. Keep secrets in private files or
environment variables, never shell history or argv.

## Wallet File

Attach an existing plaintext wallet JSON (official generator or normalized
`address`/`private_key_b64`/`public_key_b64` shape):

```sh
octra-sqlite config --wallet /secure/path/wallet.json --network devnet
```

Or import a private key over stdin without putting it in shell history:

```sh
printf '%s' "$OCTRA_PRIVATE_KEY_B64" | \
  octra-sqlite config --import-wallet --stdin --output /secure/path/wallet.json
```

Encrypted WebCLI `.oct` files are rejected with import guidance. Lock down
service directories with restrictive permissions:

```sh
sudo install -d -m 0750 -o root -g octra-sqlite /etc/octra-sqlite
sudo install -m 0640 -o root -g octra-sqlite wallet.json /etc/octra-sqlite/wallet.json
```

## Config Path

Override `~/.octra/sqlite.json` per process with `OCTRA_SQLITE_CONFIG`. Config
files are parsed under `#[serde(deny_unknown_fields)]`:

```json
{
  "network": "mainnet",
  "wallet": "/etc/octra-sqlite/wallet.json",
  "databases": {
    "main": "oct://mainnet/oct..."
  }
}
```

```sh
OCTRA_SQLITE_CONFIG=/etc/octra-sqlite/config.json octra-sqlite status main --ready --json
```

## Server Checklist

Install with Rust/Cargo 1.96+:

```sh
cargo +stable install octra-sqlite --locked
```

Inspect, verify, restore, and follow receipts with JSON output (`octra-sqlite.cli.v2`):

```sh
octra-sqlite config --json
octra-sqlite status DATABASE --local --json
octra-sqlite status DATABASE --ready --verify --json
octra-sqlite new DATABASE < schema.sql
octra-sqlite restore DATABASE --dry-run --file dump.sql --json
octra-sqlite restore DATABASE --file dump.sql --json-summary
octra-sqlite receipt TX_HASH DATABASE --json
```

Write budgets default by verified network pin (`20000000` OU on devnet,
`25000` OU on mainnet, `1000` OU on custom pinned chains) and can be set via
`--ou` or `OCTRA_SQLITE_<NETWORK>_WRITE_OU`. Mainnet `> 1 OCT` deploys,
upgrades, and rollbacks require explicit `--create-ou` / `--ou` (bare `--yes`
never bypasses this guard).

`--read-only` is a client write guard; it does not change read authentication.
Use `--trace-rpc-json FILE --trace-rpc-json-mode summary` for compact read
debugging logs (kept private and out of git).
