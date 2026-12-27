use super::args::{ConfigArgs, ReceiptArgs, StatusArgs};
use super::context::{CliContext, resolve_caller_hint, resolve_wallet_path};
use super::error::{
    CliError, CliResult, ResultExt, auth_info_error, format_receipt_next_command, target_error,
    wallet_error, with_fallback_code,
};
use super::lifecycle::{h256_raw_frame, hex_to_32, patch_wasm_auth_bytes};
use super::output::{
    OutputMode, format_status_line, print_exec_result, print_json, print_query_result,
    value_to_string,
};
use super::portability::{
    MAX_SQL_TEXT_BYTES, SQL_BATCH_MAX_STATEMENTS, SQL_BATCH_TARGET_BYTES,
    backup_database_with_storage, run_local_sqlite_integrity,
};
use super::sql::{
    canonical_database_uri, database_identity, resolve_optional_target, with_explorer,
    write_envelope,
};
use super::sqlite3_adapter::PrivateSnapshotPath;
use super::{
    BackupSummary, CLI_SCHEMA, EMBEDDED_RELEASE_MANIFEST, EXPECTED_WASM_BYTES,
    EXPECTED_WASM_SHA256, MAX_BACKUP_CHUNK_PAGES, MAX_DB_FILE_BYTES, MAX_DB_PAGES,
    MAX_DIRTY_PAGES_PER_EXEC, MAX_EXEC_VDBE_STEPS, MAX_QUERY_VDBE_STEPS, MAX_RESPONSE_BYTES,
    MAX_RESULT_ROWS, MAX_SQLITE_CTES, RELEASE_MANIFEST_REL, SQLITE_PAGE_BYTES, SQLITE_VERSION,
    STABLE_STORAGE_LIMIT_BYTES, embedded_wasm_bytes, parse_target_uri, print_field,
    resolve_verify_write_ou_for_network, sha256_hex,
};
use crate::client::{
    AuthInfo, Database, Error, ErrorKind, ExecuteResult, Ou, QueryResult, SqlValue, Transport,
    circle_info_allows_unsigned_read, config_path, load_config,
    raw::{WalletMaterial, wallet_file_material, wallet_material_from_private_key},
    redact_rpc_url, validate_supported_privacy_class, verify_owner_authority,
    verify_receipt_circle, write_config,
};
use crate::protocol::target::{ReadMode, parse_database_target};
use serde_json::{Map, Value, json};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::{Zeroize, Zeroizing};

pub(super) struct TextArtifact {
    pub(super) source: String,
    pub(super) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HistoricalWasmMetadata {
    pub(super) releases: String,
    pub(super) sqlite_version: String,
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) source_url: String,
}

pub(super) struct MatchedWasmArtifact {
    pub(super) releases: String,
    pub(super) sqlite_version: String,
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) source_url: String,
    pub(super) exact_hash: bool,
}

/// Unified live database observation powering `status`, `status --verify`, `new`, and `upgrade`.
pub(super) struct DatabaseObservation {
    pub(super) program_info: Result<Value, String>,
    pub(super) circle_info_fallback: Option<Result<Value, String>>,
    pub(super) storage: Result<Value, String>,
    pub(super) auth: Result<AuthInfo, String>,
    pub(super) sqlite_version: Result<String, String>,
    pub(super) typed_values: Option<QueryResult>,
    pub(super) schema_typed: Option<Value>,
}

#[derive(Default)]
pub(super) struct ObserveOptions {
    pub(super) seeded_program_info: Option<Value>,
    pub(super) extended_verify: bool,
    pub(super) skip_sqlite_version: bool,
}

/// Collect live database state in one minimal RPC sequence:
/// - Known-mode status: 4 RPCs (`program_info`, `storage_info`, `auth_info`, `sqlite_version`)
/// - Auto-mode status: 5 RPCs (1 cached `circle_info` + 4 views)
/// - Known-mode verify: 5 RPCs (combined `sqlite_version` + typed probe + `schema_typed` deriving tables locally)
/// - Adjacent verified `program_info` can be seeded to save 1 RPC after `new` or `upgrade`.
pub(super) fn observe_database<T: Transport>(
    db: &Database<T>,
    opts: ObserveOptions,
) -> DatabaseObservation {
    let mut circle_info_fallback = None;
    let program_info = match opts.seeded_program_info {
        Some(info) => Ok(info),
        None => match db.program_info_raw() {
            Ok(info) => Ok(info),
            Err(error) => {
                if db.target().read_mode.allows_unsigned_read() {
                    circle_info_fallback =
                        Some(db.circle_info_raw().map_err(|err| err.to_string()));
                }
                Err(error.to_string())
            }
        },
    };
    let storage = db
        .view_raw("storage_info", vec![])
        .map_err(|err| err.to_string());
    let auth = db.auth_info().map_err(|err| err.to_string());

    let (sqlite_version, typed_values) = if opts.skip_sqlite_version {
        (Err("skipped".to_string()), None)
    } else if opts.extended_verify {
        match db.query(
            "select sqlite_version() as sqlite_version, datetime('now') as deterministic_now, 1e3 as real_value, x'4142' as blob_value;",
        ) {
            Ok(qr) => {
                let ver = qr
                    .row(0)
                    .and_then(|r| r.get::<String>(0).ok())
                    .ok_or_else(|| "sqlite_version() returned no string value".to_string());
                (ver, Some(qr))
            }
            Err(err) => (Err(err.to_string()), None),
        }
    } else {
        match db.query("select sqlite_version() as sqlite_version;") {
            Ok(qr) => {
                let ver = qr
                    .row(0)
                    .and_then(|r| r.get::<String>(0).ok())
                    .ok_or_else(|| "sqlite_version() returned no string value".to_string());
                (ver, None)
            }
            Err(err) => (Err(err.to_string()), None),
        }
    };

    let schema_typed = if opts.extended_verify {
        db.view_raw("schema_typed", vec![]).ok()
    } else {
        None
    };

    DatabaseObservation {
        program_info,
        circle_info_fallback,
        storage,
        auth,
        sqlite_version,
        typed_values,
        schema_typed,
    }
}

pub(super) fn cmd_status<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: StatusArgs,
) -> CliResult<i32> {
    if args.limits {
        let target = resolve_optional_target(&args.target)?;
        let limits = limits_json(target);
        if args.json {
            print_json(&limits)?;
        } else {
            print_limits_human(&limits);
        }
        return Ok(0);
    }
    if args.write_ou.is_some() && !args.write_smoke {
        return Err(CliError::msg(
            "--write-ou requires --write-smoke on `octra-sqlite status`",
        ));
    }
    if args.local && (args.verify || args.integrity || args.write_smoke) {
        return Err(CliError::msg(
            "--local cannot be combined with --verify, --integrity, or --write-smoke",
        ));
    }

    let mut report = StatusReport::new("status", args.json);
    let cfg_path = config_path()?;
    let explicit_target = args.target.target.is_some();

    let config = match load_config() {
        Ok(cfg) => cfg,
        Err(error) => {
            report.fail("config", error.to_string());
            check_local_artifacts(&mut report);
            return report.finish(args.ready);
        }
    };

    if cfg_path.exists() {
        report.ok("config", format!("read {}", cfg_path.display()));
    } else if explicit_target {
        report.ok(
            "config",
            format!("not found at {}; explicit database target supplied", cfg_path.display()),
        );
    } else {
        report.warn(
            "config",
            format!(
                "not found at {}; run `octra-sqlite config --wallet PATH --network devnet`",
                cfg_path.display()
            ),
        );
    }

    if let Some(default_db) = &config.default_database {
        report.ok("default database", default_db);
    } else if !explicit_target {
        report.warn(
            "default database",
            "not set; pass DATABASE or run `octra-sqlite config --default NAME`",
        );
    }

    // Check wallet + permissions (replaces old `wallet status`).
    let wallet_path = resolve_wallet_path(&args.target, &config);
    let wallet_explicit = args.target.wallet.is_some();
    let allow_walletless = !args.local
        && args.target.target.as_deref().is_some_and(|raw| {
            super::resolve_target(raw, &config)
                .ok()
                .is_some_and(|t| t.read_mode.allows_unsigned_read())
        });

    if let Some(path) = wallet_path.as_deref() {
        if path.exists() {
            report.ok("wallet", path.display().to_string());
            report_wallet_permissions(&mut report, path);
        } else if wallet_explicit || !allow_walletless {
            report.fail("wallet", format!("not found at {}", path.display()));
        } else {
            report.warn("wallet", format!("not found at {}", path.display()));
        }
    } else if env::var_os("OCTRA_PRIVATE_KEY_B64").is_some_and(|v| !v.is_empty()) {
        report.ok("wallet", "using OCTRA_PRIVATE_KEY_B64");
    } else if allow_walletless {
        report.ok("wallet", "not configured; public reads can continue without a wallet");
    } else {
        report.warn("wallet", "not configured; sealed reads and writes need signed RPC");
    }

    match resolve_caller_hint(&args.target, wallet_path.as_deref()) {
        Ok(Some(caller)) => report.ok("caller", caller),
        Ok(None) if allow_walletless => report.ok("caller", "not needed for public reads"),
        Ok(None) => report.warn("caller", "not found in wallet/env"),
        Err(error) if allow_walletless && !wallet_explicit => {
            report.warn("wallet", format!("failed to load; public reads can continue: {error}"));
        }
        Err(error) => report.fail("wallet", error.to_string()),
    }

    check_local_artifacts(&mut report);

    if args.local {
        report.warn("network", "skipped by --local");
        return report.finish(args.ready);
    }

    let db = match ctx.open_database_with_config(&args.target, config) {
        Ok(db) => db,
        Err(error) => {
            if args.verify || args.integrity || args.write_smoke {
                report.fail("network", error.to_string());
            } else {
                report.warn("network", format!("skipped; {error}"));
            }
            return report.finish(args.ready);
        }
    };

    let explorer_base = ctx.explorer_base(&db.target().network);
    let expected_hash = args.expected_hash.as_deref().unwrap_or(EXPECTED_WASM_SHA256);
    let require_program_hash = args.verify || args.expected_hash.is_some();
    let obs = observe_database(
        &db,
        ObserveOptions {
            seeded_program_info: None,
            extended_verify: args.verify,
            skip_sqlite_version: false,
        },
    );
    evaluate_live_observation(
        &mut report,
        &db,
        &obs,
        expected_hash,
        require_program_hash,
        explorer_base.as_deref(),
    );

    let mut extra = Map::new();
    if args.verify {
        match &obs.typed_values {
            Some(qr) => {
                match validate_typed_values_probe(qr) {
                    Ok(()) => report.ok("typed values", "verified text, timestamp, real, and blob"),
                    Err(err) => report.fail("typed values", err),
                }
                extra.insert("typed_values".to_string(), qr.to_json_value());
                if !args.json {
                    print_query_result(qr, OutputMode::Table, true)?;
                }
            }
            None => report.fail("typed values", "could not read typed verification probe"),
        }
        if let Some(schema) = &obs.schema_typed {
            match extract_table_names(schema) {
                Ok(table_names) => {
                    let tables = tables_json_from_names(&table_names);
                    extra.insert("schema_rows".to_string(), schema.clone());
                    extra.insert("tables".to_string(), tables);
                    if !args.json {
                        print_field(
                            "tables",
                            if table_names.is_empty() {
                                "(none)".to_string()
                            } else {
                                table_names.join(", ")
                            },
                        );
                    }
                }
                Err(err) => report.fail("schema_typed", err),
            }
        } else {
            report.fail("schema_typed", "could not read schema_typed");
        }
    }

    if args.write_smoke {
        if report.failures > 0 {
            report.warn(
                "write_smoke",
                "skipped because pre-write status verification checks failed",
            );
        } else {
            let write_ou = resolve_verify_write_ou_for_network(
                args.write_ou.as_deref(),
                &db.target().network,
                db.network_pin(),
            )?;
            let smoke = run_verify_write_smoke(&db, write_ou, explorer_base.as_deref())?;
            if !args.json {
                print_exec_result(&smoke.write)?;
                print_query_result(&smoke.rows, OutputMode::Table, true)?;
                print_exec_result(&smoke.cleanup)?;
            }
            extra.insert(
                "write_smoke".to_string(),
                verify_write_smoke_envelope(&db, smoke),
            );
        }
    }

    if args.integrity {
        let seeded_storage = obs.storage.as_ref().ok();
        let integrity = run_verify_integrity(&db, seeded_storage)?;
        report.ok(
            "integrity",
            format!(
                "{}; checked {} bytes from generation {}",
                integrity.result, integrity.summary.bytes, integrity.summary.generation
            ),
        );
        extra.insert(
            "integrity".to_string(),
            json!({
                "result": integrity.result,
                "bytes": integrity.summary.bytes,
                "pages": integrity.summary.pages,
                "generation": integrity.summary.generation,
                "sha256": integrity.summary.sha256,
            }),
        );
    }

    report.finish_with_extra(args.ready, Some(database_identity(&db)), extra)
}

fn evaluate_program_hash(
    report: &mut StatusReport,
    code_hash: &str,
    code_bytes: Option<u64>,
    expected_hash: &str,
    auth: Option<&AuthInfo>,
) {
    if code_hash == expected_hash {
        report.ok("program hash", code_hash);
        report.engine_current = Some(true);
    } else if expected_hash == EXPECTED_WASM_SHA256 {
        let personalized = auth
            .and_then(|a| personalized_wasm_hash_from_auth(a).ok().flatten());
        if personalized.as_deref() == Some(code_hash) {
            report.ok("program hash", format!("{code_hash} (owner-personalized bundled WASM)"));
            report.engine_current = Some(true);
        } else if let Some(m) = match_historical_wasm(code_hash, code_bytes) {
            report.engine_current = Some(false);
            if m.exact_hash {
                report.warn("program hash", render_historical_wasm_match(code_hash, &m));
            } else {
                report.fail("program hash", render_historical_wasm_match(code_hash, &m));
            }
        } else {
            let suffix = personalized
                .map(|p| format!(" or owner-personalized {p}"))
                .unwrap_or_default();
            report.fail("program hash", format!("{code_hash}; expected {expected_hash}{suffix}"));
        }
    } else {
        report.fail("program hash", format!("{code_hash}; expected {expected_hash}"));
    }
}

pub(super) fn evaluate_live_observation<T: Transport>(
    report: &mut StatusReport,
    db: &Database<T>,
    obs: &DatabaseObservation,
    expected_hash: &str,
    require_program_hash: bool,
    explorer_base: Option<&str>,
) {
    report.ok("rpc", redact_rpc_url(db.rpc()));
    report.ok("read_mode", db.target().read_mode.as_str());
    if let Some(base) = explorer_base {
        report.ok(
            "explorer",
            format!("{base}/address.html?addr={}", db.target().circle),
        );
    }
    let mut observed_owner: Option<String> = None;
    match &obs.program_info {
        Ok(info) => {
            report.ready("circle_reachable", true);
            report.ok("circle", &db.target().circle);
            let version = program_version_string(info);
            if let Some(ver) = version.clone() {
                report.program_version = Some(ver);
            }
            report.ok("program version", version.as_deref().unwrap_or("unknown"));
            let code_hash = info
                .get("code_hash")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let code_bytes = info
                .get("code_bytes")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            if let Some(owner) = program_owner(info) {
                observed_owner = Some(owner.to_string());
                report.ok("circle owner", owner);
                if owner == db.caller() {
                    report.ok("circle owner wallet", "current wallet");
                } else {
                    report.warn("circle owner wallet", "current wallet is not the Circle owner");
                }
            }
            evaluate_program_hash(report, code_hash, code_bytes, expected_hash, obs.auth.as_ref().ok());
        }
        Err(error) => match &obs.circle_info_fallback {
            Some(Ok(info)) => {
                report.ready("circle_reachable", true);
                if let Err(privacy_err) = validate_supported_privacy_class(info) {
                    report.fail("privacy_class", privacy_err.to_string());
                } else if circle_info_allows_unsigned_read(info) {
                    report.ok(
                        "program info",
                        format!("using Circle metadata; signed program info unavailable: {error}"),
                    );
                } else {
                    report.fail(
                        "program info",
                        format!("signed program info unavailable: {error}; Circle is not public-read"),
                    );
                }
                report.ok("circle", &db.target().circle);
                if let Some(pc) = info.get("privacy_class").and_then(Value::as_str) {
                    report.ok("privacy_class", pc);
                }
                if let Some(code_hash) = info.get("code_hash").and_then(Value::as_str) {
                    let code_bytes = info
                        .get("code_bytes")
                        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
                    evaluate_program_hash(
                        report,
                        code_hash,
                        code_bytes,
                        expected_hash,
                        obs.auth.as_ref().ok(),
                    );
                } else if require_program_hash {
                    report.fail(
                        "program hash",
                        "unverified: signed program info unavailable and circle metadata omitted code_hash",
                    );
                } else {
                    report.warn(
                        "program hash",
                        "unverified: signed program info unavailable",
                    );
                }
            }
            Some(Err(info_err)) => {
                report.ready("circle_reachable", false);
                report.fail(
                    "program info",
                    format!("{error}; unsigned circle info failed: {info_err}"),
                );
            }
            None => {
                report.ready("circle_reachable", false);
                report.fail("program info", error);
            }
        },
    }

    match &obs.storage {
        Ok(storage) => {
            let pages = storage.get("page_count").and_then(Value::as_u64).unwrap_or(0);
            report.ready("storage_initialized", pages > 0);
            report.ok(
                "storage",
                format!(
                    "{} pages, {} bytes",
                    storage.get("page_count").map(value_to_string).unwrap_or_else(|| "?".into()),
                    storage.get("file_bytes").map(value_to_string).unwrap_or_else(|| "?".into()),
                ),
            );
        }
        Err(error) => {
            report.ready("storage_initialized", false);
            report.fail("storage", error);
        }
    }

    match &obs.auth {
        Ok(auth) => {
            report.ready("auth_readable", true);
            if auth.configured {
                report.ok("auth", "OSW1 owner write intent");
                if let Err(err) = verify_owner_authority(observed_owner.as_deref(), auth) {
                    report.fail("owner authority", err.to_string());
                }
                if let Some(owner_pubkey) = auth.owner_pubkey.as_deref() {
                    report.ok("auth owner pubkey", owner_pubkey);
                    match db.intent_public_key() {
                        Ok(wallet_pk) if hex::encode(wallet_pk) == owner_pubkey => {
                            report.ready("owner_write_valid", true);
                            report.ok("auth owner wallet", "current wallet can write");
                        }
                        Ok(_) => {
                            report.ready("owner_write_valid", false);
                            report.warn("auth owner wallet", "current wallet is read-only");
                        }
                        Err(_) => {
                            report.ready("owner_write_valid", false);
                            report.ok(
                                "auth owner wallet",
                                "writes require the owner wallet",
                            );
                        }
                    }
                }
                report.ok("auth db id", &auth.db_id);
                if let Some(seq) = auth.owner_sequence {
                    report.ok("auth sequence", seq.to_string());
                }
            } else {
                report.ready("owner_write_valid", false);
                report.warn("auth", "unconfigured bundled WASM; writes are unsigned");
            }
        }
        Err(error) => {
            report.ready("auth_readable", false);
            report.ready("owner_write_valid", false);
            report.fail("auth info", error);
        }
    }

    match &obs.sqlite_version {
        Ok(ver) => {
            report.ready("sqlite_ready", true);
            report.ready("query_ready", true);
            report.sqlite_version = Some(ver.clone());
            report.ok("sqlite version", ver);
        }
        Err(error) => {
            report.ready("sqlite_ready", false);
            report.ready("query_ready", false);
            report.fail("sqlite version", error);
        }
    }
}

pub(super) struct VerifyWriteSmoke {
    pub(super) write: Value,
    pub(super) rows: QueryResult,
    pub(super) cleanup: Value,
}

/// Atomic CREATE+INSERT smoke (1 fewer paid tx than separate CREATE and INSERT) + readback + cleanup.
pub(super) fn run_verify_write_smoke<T: Transport>(
    db: &Database<T>,
    write_ou: Ou,
    explorer_base: Option<&str>,
) -> CliResult<VerifyWriteSmoke> {
    let table = smoke_table_name("verify", db);
    let setup_sql = format!(
        "create table {table}(first_name text not null, last_name text not null);\n\
         insert into {table}(first_name,last_name) values ('Ava','North'),('Cora','Moss'),('Drew','Vale');"
    );
    let write = with_explorer(
        db.execute_value_with_ou(&setup_sql, false, write_ou)?,
        db,
        explorer_base,
    );
    let rows = db.query(&format!(
        "select first_name,last_name from {table} order by first_name;"
    ));
    let cleanup = db
        .execute_value_with_ou(&format!("drop table if exists {table};"), false, write_ou)
        .map(|r| with_explorer(r, db, explorer_base));
    match (rows, cleanup) {
        (Ok(rows), Ok(cleanup)) => Ok(VerifyWriteSmoke {
            write,
            rows,
            cleanup,
        }),
        (Err(query), Ok(_)) => Err(query.into()),
        (Ok(_), Err(cleanup)) => Err(cleanup.into()),
        (Err(query), Err(cleanup)) => Err(CliError::msg(format!(
            "write smoke query failed: {query}; cleanup also failed: {cleanup}"
        ))),
    }
}

pub(super) fn verify_write_smoke_envelope<T: Transport>(
    db: &Database<T>,
    smoke: VerifyWriteSmoke,
) -> Value {
    let mut envelope = write_envelope(db, smoke.write, Some(2));
    if let Some(object) = envelope.as_object_mut() {
        object.insert("rows".to_string(), smoke.rows.to_json_value());
        object.insert(
            "cleanup".to_string(),
            write_envelope(db, smoke.cleanup, Some(1)),
        );
    }
    envelope
}

struct VerifyIntegrity {
    summary: BackupSummary,
    result: String,
}

fn run_verify_integrity<T: Transport>(
    db: &Database<T>,
    seeded_storage: Option<&Value>,
) -> CliResult<VerifyIntegrity> {
    let snapshot = PrivateSnapshotPath::create("verify-integrity")?;
    let summary = backup_database_with_storage(db, snapshot.path(), seeded_storage)?;
    let result = run_local_sqlite_integrity(snapshot.path())?;
    Ok(VerifyIntegrity { summary, result })
}

pub(super) fn validate_typed_values_probe(qr: &QueryResult) -> Result<(), String> {
    if qr.columns().len() != 4 {
        return Err(format!(
            "typed verification probe returned {} columns; expected 4",
            qr.columns().len()
        ));
    }
    let Some(row) = qr.row(0) else {
        return Err("typed verification probe returned 0 rows; expected 1".to_string());
    };
    let values = row.values();
    if values.len() != 4 {
        return Err(format!(
            "typed verification probe row had {} values; expected 4",
            values.len()
        ));
    }
    match &values[0] {
        SqlValue::Text(ver) if !ver.trim().is_empty() => {}
        other => return Err(format!("typed probe sqlite_version had unexpected value {other:?}")),
    }
    match &values[1] {
        SqlValue::Text(ts) if !ts.trim().is_empty() => {}
        other => return Err(format!("typed probe deterministic_now had unexpected value {other:?}")),
    }
    match &values[2] {
        SqlValue::Real(v) if (v - 1000.0).abs() < 1e-9 => {}
        other => return Err(format!("typed probe real_value had unexpected value {other:?}; expected 1000.0")),
    }
    match &values[3] {
        SqlValue::Blob(bytes) if bytes.as_slice() == b"AB" => {}
        other => return Err(format!("typed probe blob_value had unexpected value {other:?}; expected x'4142'")),
    }
    Ok(())
}

fn tables_json_from_names(names: &[String]) -> Value {
    let rows: Vec<Value> = names.iter().map(|name| json!([name])).collect();
    json!({
        "ok": true,
        "columns": ["name"],
        "rows": rows,
        "row_count": rows.len(),
    })
}

pub(super) fn extract_table_names(schema: &Value) -> Result<Vec<String>, String> {
    let cols = schema
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| "schema_typed response missing columns array".to_string())?;
    let ti = cols
        .iter()
        .position(|c| c.as_str() == Some("type"))
        .ok_or_else(|| "schema_typed response missing 'type' column".to_string())?;
    let ni = cols
        .iter()
        .position(|c| c.as_str() == Some("name"))
        .ok_or_else(|| "schema_typed response missing 'name' column".to_string())?;
    let rows = schema
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| "schema_typed response missing rows array".to_string())?;
    let mut names = Vec::new();
    for row in rows {
        let cells = row
            .as_array()
            .ok_or_else(|| "schema_typed response row is not an array".to_string())?;
        if cells.len() != cols.len() {
            return Err(format!(
                "schema_typed response row has {} cells; expected {}",
                cells.len(),
                cols.len()
            ));
        }
        let kind = cells
            .get(ti)
            .and_then(Value::as_str)
            .ok_or_else(|| "schema_typed row missing string 'type' value".to_string())?;
        let name = cells
            .get(ni)
            .and_then(Value::as_str)
            .ok_or_else(|| "schema_typed row missing string 'name' value".to_string())?;
        if kind == "table" {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

pub(super) fn cmd_receipt<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: ReceiptArgs,
) -> CliResult<i32> {
    let db = ctx.open_database(&args.target)?;
    let explorer_base = ctx.explorer_base(&db.target().network);
    let receipt = db
        .wait_for_receipt_raw(&args.tx_hash)
        .map_err(|error| receipt_wait_error(error, &db, &args.tx_hash))?;
    verify_receipt_circle(&receipt, &db.target().circle)?;
    let result = with_explorer(
        json!({
            "circle": db.target().circle.clone(),
            "wallet": db.caller().to_string(),
            "tx_hash": args.tx_hash,
            "result": {},
            "receipt": receipt,
        }),
        &db,
        explorer_base.as_deref(),
    );
    let success = ExecuteResult::from_value(result.clone()).is_ok();
    if args.json {
        print_json(&json!({
            "ok": success,
            "type": "receipt",
            "schema": CLI_SCHEMA,
            "database": database_identity(&db),
            "status": if success { "confirmed" } else { "rejected" },
            "tx_hash": result.get("tx_hash").cloned().unwrap_or(Value::Null),
            "tx_url": result.get("tx_url").cloned().unwrap_or(Value::Null),
            "receipt": result.get("receipt").cloned().unwrap_or(Value::Null),
            "result": result,
        }))?;
    } else {
        print_exec_result(&result)?;
    }
    Ok(if success { 0 } else { 1 })
}

fn receipt_wait_error<T: Transport>(error: Error, db: &Database<T>, tx_hash: &str) -> Error {
    if error.kind() != ErrorKind::Timeout {
        return error;
    }
    let database = canonical_database_uri(db.target());
    let next_command = format_receipt_next_command(tx_hash, &database);
    let mut details = vec![
        ("tx_hash", Value::String(tx_hash.to_string())),
        ("circle", Value::String(db.target().circle.clone())),
        ("database", Value::String(database)),
        ("nonce", Value::Null),
        ("ou", Value::Null),
        ("next", Value::String("check_receipt".to_string())),
    ];
    let message = match next_command {
        Some(cmd) => {
            details.push(("next_command", Value::String(cmd.clone())));
            format!(
                "receipt is still pending; tx_hash={tx_hash}; circle={}; next=\"{cmd}\"",
                db.target().circle
            )
        }
        None => format!(
            "receipt is still pending; tx_hash={tx_hash}; circle={}",
            db.target().circle
        ),
    };
    Error::with_code_and_details(ErrorKind::Timeout, "receipt_pending", message, details)
}

pub(super) fn cmd_config(args: ConfigArgs) -> CliResult<()> {
    let mut config = load_config()?;
    let cfg_path = config_path()?;
    let mut mutated = false;
    let mut imported_address: Option<String> = None;

    if args.wallet.is_some() && args.import_wallet.is_some() {
        return Err(wallet_error(
            "pass either --wallet PATH or --import-wallet, not both",
        ));
    }
    if let Some(path) = args.wallet.as_deref() {
        reject_encrypted_oct_wallet(path)?;
        let path = canonical_existing_wallet_path(path)?;
        let material = wallet_file_material(&path).map_err(|e| with_fallback_code(e.into(), "wallet_error"))?;
        config.wallet = Some(path.to_string_lossy().to_string());
        imported_address = Some(material.address.clone());
        mutated = true;
    }
    if let Some(source_opt) = args.import_wallet.as_ref() {
        let explicit_output = args.output.is_some();
        let output = args
            .output
            .clone()
            .unwrap_or(default_wallet_output_path()?);
        let output = absolute_wallet_output_path(&output)?;
        if paths_collide(&output, &cfg_path)? {
            return Err(wallet_error(
                "wallet output path cannot be the same file as OCTRA_SQLITE_CONFIG",
            ));
        }
        let read_from_stdin = args.stdin || source_opt.as_deref() == Some(Path::new("-"));
        let material = if read_from_stdin {
            if source_opt.is_some() && source_opt.as_deref() != Some(Path::new("-")) {
                return Err(wallet_error(
                    "--import-wallet accepts either PATH or --stdin, not both",
                ));
            }
            let secret = Zeroizing::new(read_stdin_secret(
                "--import-wallet --stdin requires a private key on stdin",
            )?);
            wallet_material_from_private_key(secret.as_str(), None)
                .map_err(|e| with_fallback_code(e.into(), "wallet_error"))?
        } else if let Some(source) = source_opt.as_deref() {
            reject_encrypted_oct_wallet(source)?;
            let source = canonical_existing_wallet_path(source)?;
            wallet_file_material(&source)
                .map_err(|e| with_fallback_code(e.into(), "wallet_error"))?
        } else {
            return Err(wallet_error(
                "--import-wallet requires a plaintext wallet PATH or --stdin",
            ));
        };
        if args.force && !explicit_output && output.exists() {
            match wallet_file_material(&output) {
                Ok(existing) if existing.address == material.address => {}
                Ok(existing) => {
                    return Err(wallet_error(format!(
                        "refusing to overwrite existing wallet {} (address {}) with a different address {} without explicit --output PATH --force",
                        output.display(),
                        existing.address,
                        material.address
                    )));
                }
                Err(error) => {
                    return Err(wallet_error(format!(
                        "refusing to overwrite unreadable existing file at default wallet path {} without explicit --output PATH --force: {error}",
                        output.display()
                    )));
                }
            }
        }
        write_wallet_json(&output, &material, args.force)?;
        imported_address = Some(material.address.clone());
        if !args.no_use {
            config.wallet = Some(output.to_string_lossy().to_string());
            mutated = true;
        }
    }

    if let Some(network) = args.network {
        config.network = Some(network);
        config.apply_active_network_profile();
        mutated = true;
    }
    if args.rpc.is_some()
        || args.explorer.is_some()
        || args.chain_id.is_some()
        || args.signing_domain.is_some()
    {
        let net_name = config
            .network
            .clone()
            .unwrap_or_else(|| "devnet".to_string());
        let profile = config.networks.entry(net_name).or_default();
        if let Some(rpc) = args.rpc {
            profile.rpc = Some(rpc.clone());
            config.rpc = Some(rpc);
        }
        if let Some(explorer) = args.explorer {
            profile.explorer = Some(explorer.clone());
            config.explorer = Some(explorer);
        }
        if let Some(chain_id) = args.chain_id {
            profile.chain_id = Some(chain_id);
        }
        if let Some(signing_domain) = args.signing_domain {
            profile.signing_domain = Some(signing_domain);
        }
        mutated = true;
    }

    if let Some((name, uri)) = args.save {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(target_error("database name cannot be empty"));
        }
        if trimmed.starts_with("oct://") {
            return Err(target_error(
                "database alias name cannot start with 'oct://'",
            ));
        }
        let raw_target = parse_database_target(&uri, config.network.as_deref(), None)
            .map_err(|e| target_error(e.to_string()))?;
        let target = parse_target_uri(&uri, &config)?;
        let saved_uri = match raw_target.read_mode {
            ReadMode::Auto => canonical_database_uri(&target),
            explicit => format!(
                "{}?read_mode={}",
                canonical_database_uri(&target),
                explicit.as_str()
            ),
        };
        let previous = config.databases.insert(name.clone(), saved_uri.clone());
        let stale_meta = config.database_metadata.get(&name).is_some_and(|m| {
            m.network != target.network || m.circle != target.circle
        });
        if stale_meta || previous.as_deref() != Some(saved_uri.as_str()) {
            config.database_metadata.remove(&name);
        }
        if config.default_database.is_none() {
            config.default_database = Some(name);
        }
        mutated = true;
    }
    if let Some(name) = args.default_name {
        if !config.databases.contains_key(&name) {
            return Err(target_error(format!(
                "unknown saved database '{name}'; save it first with `octra-sqlite config --save {name} oct://...`"
            )));
        }
        config.default_database = Some(name);
        mutated = true;
    }
    if let Some(name) = args.remove_name {
        if config.databases.remove(&name).is_none() {
            return Err(target_error(format!("unknown saved database '{name}'")));
        }
        config.database_metadata.remove(&name);
        if config.default_database.as_deref() == Some(name.as_str()) {
            config.default_database = config.databases.keys().next().cloned();
        }
        mutated = true;
    }

    if mutated {
        write_config(&config)?;
    }

    let redacted_rpc = config.rpc.as_deref().map(redact_rpc_url);
    if args.json {
        let mut redacted_networks = config.networks.clone();
        for profile in redacted_networks.values_mut() {
            profile.rpc = profile.rpc.as_deref().map(redact_rpc_url);
        }
        return print_json(&json!({
            "ok": true,
            "type": "config",
            "schema": CLI_SCHEMA,
            "config": cfg_path,
            "wallet": config.wallet,
            "wallet_address": imported_address,
            "network": config.network,
            "rpc": redacted_rpc,
            "explorer": config.explorer,
            "networks": redacted_networks,
            "default_database": config.default_database,
            "databases": config.databases,
            "database_metadata": config.database_metadata,
        }));
    }

    print_field("config", cfg_path.display().to_string());
    print_field("wallet", config.wallet.as_deref().unwrap_or("(not configured)"));
    if let Some(addr) = imported_address {
        print_field("address", addr);
    }
    print_field("network", config.network.as_deref().unwrap_or("(not configured)"));
    print_field("rpc", redacted_rpc.as_deref().unwrap_or("(not configured)"));
    print_field(
        "explorer",
        config.explorer.as_deref().unwrap_or("(not configured)"),
    );
    print_field(
        "default database",
        config.default_database.as_deref().unwrap_or("(not configured)"),
    );
    if !config.databases.is_empty() {
        println!("databases:");
        for (name, uri) in &config.databases {
            let mark = if config.default_database.as_deref() == Some(name.as_str()) {
                " (default)"
            } else {
                ""
            };
            println!("  {name}: {uri}{mark}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared inspection helpers, historical WASM catalog, and limits
// ---------------------------------------------------------------------------

pub(super) fn program_version_string(info: &Value) -> Option<String> {
    info.get("version").and_then(Value::as_str).map(str::to_string)
}

pub(super) fn program_owner(info: &Value) -> Option<&str> {
    ["owner", "program_owner"]
        .into_iter()
        .find_map(|key| info.get(key).and_then(Value::as_str))
}

pub(super) fn personalized_wasm_hash_from_auth(auth: &AuthInfo) -> CliResult<Option<String>> {
    if !auth.configured {
        return Ok(None);
    }
    let owner_pubkey = hex_to_32(
        "owner_pubkey",
        auth.owner_pubkey
            .as_deref()
            .ok_or_else(|| auth_info_error("auth_info missing owner_pubkey"))?,
    )?;
    let db_id = hex_to_32("db_id", &auth.db_id)?;
    let mut wasm = embedded_wasm_bytes()?.to_vec();
    patch_wasm_auth_bytes(&mut wasm, &owner_pubkey, &db_id)?;
    Ok(Some(sha256_hex(&wasm)))
}

pub(super) fn resolve_release_manifest() -> CliResult<TextArtifact> {
    if let Ok(path) = env::var("OCTRA_SQLITE_MANIFEST") {
        let p = PathBuf::from(path);
        if !p.is_file() {
            return Err(CliError::msg(format!(
                "OCTRA_SQLITE_MANIFEST does not exist or is not a file: {}",
                p.display()
            )));
        }
        let text = fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        return Ok(TextArtifact {
            source: p.display().to_string(),
            text,
        });
    }
    Ok(TextArtifact {
        source: format!("embedded:{RELEASE_MANIFEST_REL}"),
        text: EMBEDDED_RELEASE_MANIFEST.to_string(),
    })
}

pub(super) fn match_historical_wasm(
    expected_hash: &str,
    code_bytes: Option<u64>,
) -> Option<MatchedWasmArtifact> {
    let artifact = resolve_release_manifest().ok()?;
    let manifest: Value = serde_json::from_str(&artifact.text).ok()?;
    let entries = manifest.get("historical_wasm_catalog")?.as_array()?;
    let catalog: Vec<HistoricalWasmMetadata> = entries
        .iter()
        .filter_map(|e| {
            Some(HistoricalWasmMetadata {
                releases: e.get("releases")?.as_str()?.to_string(),
                sqlite_version: e.get("sqlite_version")?.as_str()?.to_string(),
                sha256: e.get("sha256")?.as_str()?.to_string(),
                bytes: e.get("bytes")?.as_u64()?,
                source_url: e.get("source_url")?.as_str()?.to_string(),
            })
        })
        .collect();
    if let Some(a) = catalog.iter().find(|a| a.sha256 == expected_hash) {
        return Some(MatchedWasmArtifact {
            releases: a.releases.clone(),
            sqlite_version: a.sqlite_version.clone(),
            sha256: a.sha256.clone(),
            bytes: a.bytes,
            source_url: a.source_url.clone(),
            exact_hash: true,
        });
    }
    if let Some(bytes) = code_bytes
        && let Some(a) = catalog.iter().find(|a| a.bytes == bytes)
    {
        return Some(MatchedWasmArtifact {
            releases: a.releases.clone(),
            sqlite_version: a.sqlite_version.clone(),
            sha256: a.sha256.clone(),
            bytes: a.bytes,
            source_url: a.source_url.clone(),
            exact_hash: false,
        });
    }
    None
}

fn render_historical_wasm_match(code_hash: &str, m: &MatchedWasmArtifact) -> String {
    let label = if m.exact_hash {
        "known historical WASM"
    } else {
        "possible historical WASM byte-size match"
    };
    format!(
        "{code_hash} ({label} {}, SQLite {}; upgrade available; rollback source {})",
        m.releases, m.sqlite_version, m.source_url
    )
}

pub(super) fn smoke_table_name<T: Transport>(scope: &str, db: &Database<T>) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_be_bytes();
    let digest = h256_raw_frame(
        "octra-sqlite.smoke-table.v1",
        &[
            scope.as_bytes(),
            db.target().circle.as_bytes(),
            db.caller().as_bytes(),
            &std::process::id().to_be_bytes(),
            &nonce,
        ],
    );
    format!("octra_sqlite_{scope}_{}", hex::encode(&digest[..12]))
}

pub(super) fn reject_encrypted_oct_wallet(path: &Path) -> CliResult<()> {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("oct"))
    {
        return Err(wallet_error(
            "webcli .oct wallets are encrypted and need PIN-based decryption; import the private key with `octra-sqlite config --import-wallet --stdin` or attach a plaintext wallet JSON",
        ));
    }
    Ok(())
}

pub(super) fn canonical_existing_wallet_path(path: &Path) -> CliResult<PathBuf> {
    fs::canonicalize(path)
        .map_err(|error| wallet_error(format!("wallet not found at {}: {error}", path.display())))
}

fn default_wallet_output_path() -> CliResult<PathBuf> {
    Ok(config_path()?
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wallet.json"))
}

fn absolute_wallet_output_path(path: &Path) -> CliResult<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(env::current_dir()?.join(path))
}

fn normalize_path_for_comparison(path: &Path) -> CliResult<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let mut current = abs.as_path();
    let mut tail = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            let mut out = canonical;
            for comp in tail.into_iter().rev() {
                out.push(comp);
            }
            return Ok(out);
        }
        let Some(name) = current.file_name() else {
            return Ok(abs);
        };
        tail.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            return Ok(abs);
        };
        current = parent;
    }
}

fn paths_collide(a: &Path, b: &Path) -> CliResult<bool> {
    Ok(normalize_path_for_comparison(a)? == normalize_path_for_comparison(b)?)
}

fn read_stdin_secret(error: &str) -> CliResult<String> {
    if io::stdin().is_terminal() {
        return Err(wallet_error(error));
    }
    let mut secret = String::new();
    io::stdin().read_to_string(&mut secret)?;
    Ok(secret)
}

fn write_wallet_json(path: &Path, material: &WalletMaterial, force: bool) -> CliResult<()> {
    #[derive(serde::Serialize)]
    struct WalletJson<'a> {
        address: &'a str,
        private_key_b64: &'a str,
        public_key_b64: &'a str,
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let payload = WalletJson {
        address: &material.address,
        private_key_b64: &material.private_key_b64,
        public_key_b64: &material.public_key_b64,
    };
    let mut text = serde_json::to_string_pretty(&payload)? + "\n";
    let result = if force {
        crate::private_file::atomic_replace(path, text.as_bytes())
    } else {
        crate::private_file::write_new(path, text.as_bytes())
    };
    text.zeroize();
    result.with_context(|| format!("writing wallet {}", path.display()))
}

fn report_wallet_permissions(report: &mut StatusReport, path: &Path) {
    match fs::metadata(path) {
        Ok(metadata) => {
            #[cfg(unix)]
            {
                let mode = metadata.permissions().mode() & 0o777;
                let rendered = format!("{mode:04o}");
                if mode & 0o077 == 0 {
                    report.ok("wallet permissions", rendered);
                } else {
                    report.warn("wallet permissions", format!("{rendered}; recommended 0600"));
                }
            }
            #[cfg(not(unix))]
            {
                report.ok(
                    "wallet permissions",
                    if metadata.permissions().readonly() {
                        "readonly"
                    } else {
                        "writable"
                    },
                );
            }
        }
        Err(error) => report.warn("wallet permissions", error.to_string()),
    }
}

fn check_local_artifacts(report: &mut StatusReport) {
    match resolve_release_manifest() {
        Ok(artifact) => match serde_json::from_str::<Value>(&artifact.text) {
            Ok(manifest) => {
                report.ok("release manifest", &artifact.source);
                let mh = manifest.pointer("/wasm/sha256").and_then(Value::as_str).unwrap_or_default();
                let mb = manifest.pointer("/wasm/bytes").and_then(Value::as_u64).unwrap_or_default();
                if mh == EXPECTED_WASM_SHA256 {
                    report.ok("manifest wasm hash", mh);
                } else {
                    report.fail("manifest wasm hash", format!("{mh}; expected {EXPECTED_WASM_SHA256}"));
                }
                if mb == EXPECTED_WASM_BYTES as u64 {
                    report.ok("manifest wasm bytes", mb.to_string());
                } else {
                    report.fail("manifest wasm bytes", format!("{mb}; expected {EXPECTED_WASM_BYTES}"));
                }
            }
            Err(error) => report.fail("release manifest", format!("parsing {}: {error}", artifact.source)),
        },
        Err(error) => report.fail("release manifest", error.to_string()),
    }
    match embedded_wasm_bytes() {
        Ok(bytes) => {
            report.ok("wasm bytes", format!("{} bytes (embedded)", bytes.len()));
            report.ok("wasm sha256", EXPECTED_WASM_SHA256);
        }
        Err(error) => report.fail("wasm", error.to_string()),
    }
}

fn limits_json(target: Option<Value>) -> Value {
    json!({
        "ok": true,
        "type": "limits",
        "schema": CLI_SCHEMA,
        "target": target,
        "versions": {
            "cli": env!("CARGO_PKG_VERSION"),
            "sqlite": SQLITE_VERSION,
            "json_schema": CLI_SCHEMA,
            "rpc_trace_schema": "octra-sqlite.rpc-trace.v1",
        },
        "sql": {
            "max_sql_bytes": MAX_SQL_TEXT_BYTES,
            "batch_target_bytes": SQL_BATCH_TARGET_BYTES,
            "batch_max_statements": SQL_BATCH_MAX_STATEMENTS,
            "input": ["argument", "stdin", "--file", ".read", "restore"],
        },
        "result": {
            "max_rows": MAX_RESULT_ROWS,
            "max_response_bytes": MAX_RESPONSE_BYTES,
            "limit_error": "result_limit_exceeded",
            "size_error": "result_too_large",
            "suggestion": "add a SQL LIMIT clause or narrow selected columns",
        },
        "storage": {
            "page_bytes": SQLITE_PAGE_BYTES,
            "max_pages": MAX_DB_PAGES,
            "max_file_bytes": MAX_DB_FILE_BYTES,
            "stable_storage_limit_bytes": STABLE_STORAGE_LIMIT_BYTES,
            "max_dirty_pages_per_exec": MAX_DIRTY_PAGES_PER_EXEC,
            "max_backup_chunk_pages": MAX_BACKUP_CHUNK_PAGES,
        },
        "execution": {
            "deterministic_sql_budget": true,
            "progress_interval_vdbe_steps": 1_000,
            "max_query_vdbe_steps": MAX_QUERY_VDBE_STEPS,
            "max_exec_vdbe_steps": MAX_EXEC_VDBE_STEPS,
            "max_ctes": MAX_SQLITE_CTES,
            "query_error": "query_budget_exceeded",
            "exec_error": "exec_budget_exceeded",
        },
        "auth": {
            "auto_read_policy": {
                "field": "privacy_class",
                "public_value": "public",
            },
            "read_modes": ["sealed", "public"],
            "write_model": "OSW1 owner write intent",
            "read_only_guard": "client-side --read-only",
        },
        "confidentiality": {
            "encrypted": false,
            "sealed_read_access": "authenticated_circle_owner",
            "write_sql_visible_in_transaction_history": true,
        },
        "trace": {
            "option": "--trace-rpc-json FILE",
            "modes": ["full", "summary", "request_only", "response_meta"],
        }
    })
}

fn print_limits_human(limits: &Value) {
    print_field("sqlite", SQLITE_VERSION);
    print_field("max SQL bytes", MAX_SQL_TEXT_BYTES.to_string());
    print_field("batch target bytes", SQL_BATCH_TARGET_BYTES.to_string());
    print_field("batch max statements", SQL_BATCH_MAX_STATEMENTS.to_string());
    print_field("max result rows", MAX_RESULT_ROWS.to_string());
    print_field("max database pages", MAX_DB_PAGES.to_string());
    print_field("max database bytes", MAX_DB_FILE_BYTES.to_string());
    print_field("max dirty pages per exec", MAX_DIRTY_PAGES_PER_EXEC.to_string());
    print_field("query work limit", format!("{MAX_QUERY_VDBE_STEPS} VDBE steps"));
    print_field("exec work limit", format!("{MAX_EXEC_VDBE_STEPS} VDBE steps"));
    print_field("max CTEs", MAX_SQLITE_CTES.to_string());
    print_field("transactions", "one accepted exec is atomic; restore is chunked");
    print_field("writes", "OSW1 owner write intent");
    if let Some(uri) = limits.pointer("/target/uri").and_then(Value::as_str) {
        print_field("database", uri);
    }
}

pub(super) struct StatusReport {
    label: String,
    json: bool,
    pub(super) failures: usize,
    pub(super) warnings: usize,
    sqlite_version: Option<String>,
    program_version: Option<String>,
    engine_current: Option<bool>,
    pub(super) items: Vec<Value>,
    readiness: Map<String, Value>,
}

const DATABASE_READINESS_KEYS: &[&str] = &[
    "circle_reachable",
    "auth_readable",
    "owner_write_valid",
    "storage_initialized",
    "sqlite_ready",
    "query_ready",
];
const READ_READINESS_KEYS: &[&str] = &[
    "circle_reachable",
    "auth_readable",
    "storage_initialized",
    "sqlite_ready",
    "query_ready",
];
const WRITE_READINESS_KEYS: &[&str] = &["circle_reachable", "auth_readable", "owner_write_valid"];

impl StatusReport {
    pub(super) fn new(label: &str, json: bool) -> Self {
        let mut readiness = Map::new();
        for key in DATABASE_READINESS_KEYS {
            readiness.insert((*key).to_string(), Value::Null);
        }
        Self {
            label: label.to_string(),
            json,
            failures: 0,
            warnings: 0,
            sqlite_version: None,
            program_version: None,
            engine_current: None,
            items: Vec::new(),
            readiness,
        }
    }

    fn ok(&mut self, label: &str, detail: impl AsRef<str>) {
        self.record("ok", label, detail);
    }

    fn warn(&mut self, label: &str, detail: impl AsRef<str>) {
        self.warnings += 1;
        self.record("warn", label, detail);
    }

    fn fail(&mut self, label: &str, detail: impl AsRef<str>) {
        self.failures += 1;
        self.record("fail", label, detail);
    }

    fn record(&mut self, status: &str, label: &str, detail: impl AsRef<str>) {
        let detail = detail.as_ref().to_string();
        self.items.push(json!({
            "status": status,
            "label": label,
            "detail": detail,
        }));
        if !self.json {
            print!("{}", format_status_line(status, label, &detail));
        }
    }

    fn ready(&mut self, key: &str, ready: bool) {
        self.readiness.insert(key.to_string(), Value::Bool(ready));
    }

    fn read_ready(&self) -> bool {
        READ_READINESS_KEYS
            .iter()
            .all(|k| self.readiness.get(*k).and_then(Value::as_bool) == Some(true))
    }

    fn write_ready(&self) -> bool {
        WRITE_READINESS_KEYS
            .iter()
            .all(|k| self.readiness.get(*k).and_then(Value::as_bool) == Some(true))
    }

    fn finish(self, require_ready: bool) -> CliResult<i32> {
        self.finish_with_extra(require_ready, None, Map::new())
    }

    fn finish_with_extra(
        mut self,
        require_ready: bool,
        database: Option<Value>,
        extra: Map<String, Value>,
    ) -> CliResult<i32> {
        let read_ready = self.read_ready();
        let write_ready = self.write_ready();
        let ok = self.failures == 0 && (!require_ready || read_ready);
        let upgrade_needed = self.engine_current.map(|c| !c);
        if self.json {
            self.readiness
                .insert("read_ready".to_string(), Value::Bool(read_ready));
            self.readiness
                .insert("write_ready".to_string(), Value::Bool(write_ready));
            let mut obj = Map::new();
            obj.insert("ok".to_string(), Value::Bool(ok));
            obj.insert("type".to_string(), Value::String(self.label));
            obj.insert("schema".to_string(), Value::String(CLI_SCHEMA.to_string()));
            if let Some(db) = database {
                obj.insert("database".to_string(), db);
            }
            obj.insert("ready".to_string(), Value::Bool(read_ready));
            obj.insert("read_ready".to_string(), Value::Bool(read_ready));
            obj.insert("write_ready".to_string(), Value::Bool(write_ready));
            obj.insert("sqlite_version".to_string(), json!(self.sqlite_version));
            obj.insert("program_version".to_string(), json!(self.program_version));
            obj.insert("engine_current".to_string(), json!(self.engine_current));
            obj.insert("upgrade_needed".to_string(), json!(upgrade_needed));
            obj.insert("failures".to_string(), json!(self.failures));
            obj.insert("warnings".to_string(), json!(self.warnings));
            obj.insert("readiness".to_string(), Value::Object(self.readiness));
            obj.insert("items".to_string(), Value::Array(self.items));
            for (k, v) in extra {
                obj.insert(k, v);
            }
            print_json(&Value::Object(obj))?;
            return Ok(if ok { 0 } else { 1 });
        }
        if self.failures != 0 {
            return Err(CliError::msg(format!(
                "{} found {} issue(s)",
                self.label, self.failures
            )));
        }
        if require_ready && !read_ready {
            print!("{}", format_status_line("fail", "read_ready", "false"));
            return Ok(1);
        }
        let upgrade_suffix = upgrade_needed
            .filter(|n| *n)
            .map(|_| " upgrade_needed=true")
            .unwrap_or("");
        println!(
            "{}: read_ready={} write_ready={}{}",
            self.label, read_ready, write_ready, upgrade_suffix
        );
        Ok(0)
    }
}


