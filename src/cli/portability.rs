use super::error::{CliError, CliResult, ResultExt, auth_error, auth_info_error, coded_error};
use super::sqlite3_adapter::{PrivateSnapshotPath, run_integrity_check, run_readonly_dot_command};
use super::{BackupSummary, LEGACY_BACKUP_CHUNK_PAGES, MAX_BACKUP_CHUNK_PAGES};
use crate::client::{AuthInfo, Database, Error, ErrorKind, Transport};
use crate::crypto::Sha256Hasher;
use crate::private_file::{create_temporary_near, sync_parent};
use crate::protocol::{
    backup_policy::{
        BACKUP_PAGE_BYTES, BackupChunkExpectation, BackupChunkObserved, advance_hashed_bytes,
        next_backup_chunk_pages, validate_backup_chunk,
    },
    budget::Ou,
    sql::text_literal,
};
use base64::{Engine as _, engine::general_purpose};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(super) const MAX_SQL_TEXT_BYTES: usize = 8_191;
/// Conservative per-batch SQL budget tuned for Octra's active scalar_work 20M
/// consensus ceiling (single statements up to `MAX_SQL_TEXT_BYTES` still run alone).
pub(super) const SQL_BATCH_TARGET_BYTES: usize = 1_500;
pub(super) const SQL_BATCH_MAX_STATEMENTS: usize = 10;
const BACKUP_RETRIES: usize = 2;

#[derive(Debug)]
pub(super) struct SqlScriptExecution {
    pub(super) statements: usize,
    pub(super) batches: usize,
    pub(super) results: Vec<Value>,
}

#[derive(Debug)]
pub(super) struct BootstrapOwnerSqlScriptExecution {
    pub(super) execution: SqlScriptExecution,
    pub(super) post_auth_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SqlScriptPlan {
    pub(super) source_bytes: usize,
    pub(super) total_statements: usize,
    pub(super) executable_statements: usize,
    pub(super) skipped_statements: usize,
    pub(super) batches: usize,
    pub(super) max_statement_bytes: usize,
    pub(super) max_payload_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SqlBatchProgress {
    pub(super) batch_index: usize,
    pub(super) total_batches: usize,
    pub(super) start_statement: usize,
    pub(super) end_statement: usize,
    pub(super) statements: usize,
    pub(super) bytes: usize,
}

#[derive(Debug)]
pub(super) struct ScriptBatch {
    sql: String,
    start_statement: usize,
    end_statement: usize,
    statements: usize,
    bytes: usize,
}

/// Single-pass validated SQL script plan ready for dry-run reporting or direct batch execution.
#[derive(Debug)]
pub(super) struct CompiledScriptPlan {
    pub(super) summary: SqlScriptPlan,
    pub(super) batches: Vec<ScriptBatch>,
}

/// Validated OSW1 owner authority bound to the active wallet before batch execution.
#[derive(Clone, Debug)]
pub(super) struct ValidatedOwnerAuth {
    pub(super) db_id: String,
    pub(super) owner_pubkey: String,
}

impl ValidatedOwnerAuth {
    pub(super) fn from_live_auth<T: Transport>(
        db: &Database<T>,
        auth: &AuthInfo,
    ) -> CliResult<Self> {
        if !auth.configured {
            return Err(auth_info_error("auth_info reports unconfigured OSW1 auth"));
        }
        let owner_pubkey = auth
            .owner_pubkey
            .as_deref()
            .ok_or_else(|| auth_info_error("auth_info missing owner_pubkey"))?;
        let wallet_pubkey = hex::encode(db.intent_public_key()?);
        if wallet_pubkey != owner_pubkey {
            return Err(auth_error(
                "active wallet does not match the database OSW1 owner public key",
            ));
        }
        Ok(Self {
            db_id: auth.db_id.clone(),
            owner_pubkey: owner_pubkey.to_string(),
        })
    }
}

pub(super) enum ScriptExecMode<'a> {
    Normal { no_wait: bool },
    ValidatedOwner(&'a ValidatedOwnerAuth),
    BootstrapFirstWrite { db_id: &'a str, owner_pubkey: &'a str },
}

pub(super) fn backup_database<T: Transport>(
    db: &Database<T>,
    path: &Path,
) -> CliResult<BackupSummary> {
    backup_database_with_storage(db, path, None)
}

pub(super) fn backup_database_with_storage<T: Transport>(
    db: &Database<T>,
    path: &Path,
    initial_storage: Option<&Value>,
) -> CliResult<BackupSummary> {
    let mut last_error = None;
    for attempt in 0..=BACKUP_RETRIES {
        let seeded = if attempt == 0 { initial_storage } else { None };
        match backup_database_once(db, path, seeded) {
            Ok(summary) => return Ok(summary),
            Err(error) if backup_generation_changed(&error) => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| CliError::msg("database changed during backup; retry")))
}

fn backup_database_once<T: Transport>(
    db: &Database<T>,
    path: &Path,
    initial_storage: Option<&Value>,
) -> CliResult<BackupSummary> {
    let fetched;
    let storage = match initial_storage {
        Some(value) => value,
        None => {
            fetched = db.view_raw("storage_info", vec![])?;
            &fetched
        }
    };
    let generation = json_u64(storage, "generation")?;
    let page_count = json_u64(storage, "page_count")?;
    let file_bytes = json_u64(storage, "file_bytes")?;
    if page_count == 0 || file_bytes == 0 {
        return Err(CliError::msg("database has no SQLite pages to back up"));
    }
    let mut max_chunk_pages = storage
        .get("max_backup_chunk_pages")
        .and_then(Value::as_u64)
        .filter(|&pages| pages > 0)
        .map(|pages| pages.min(MAX_BACKUP_CHUNK_PAGES))
        .unwrap_or(LEGACY_BACKUP_CHUNK_PAGES);

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let (tmp_path, mut file) = create_temporary_near(path, "octra-sqlite-backup.sqlite")
        .with_context(|| format!("creating a private backup beside {}", path.display()))?;
    let _cleanup = TempPathCleanup(tmp_path.clone());
    let mut hasher = Sha256Hasher::new();
    let mut hashed_bytes = 0u64;
    let mut page = 1u64;
    while page <= page_count {
        let mut chunk_pages = next_backup_chunk_pages(page, page_count, max_chunk_pages);
        let chunk = loop {
            match db.view_raw(
                "backup_chunk",
                vec![
                    Value::String(generation.to_string()),
                    Value::String(page.to_string()),
                    Value::String(chunk_pages.to_string()),
                ],
            ) {
                Ok(chunk)
                    if chunk_pages > LEGACY_BACKUP_CHUNK_PAGES
                        && backup_chunk_needs_legacy_fallback(&chunk) =>
                {
                    max_chunk_pages = (chunk_pages / 2).max(LEGACY_BACKUP_CHUNK_PAGES);
                    chunk_pages = next_backup_chunk_pages(page, page_count, max_chunk_pages);
                }
                Ok(chunk) => break chunk,
                Err(error)
                    if chunk_pages > LEGACY_BACKUP_CHUNK_PAGES
                        && backup_error_needs_legacy_fallback(&error.to_string()) =>
                {
                    max_chunk_pages = (chunk_pages / 2).max(LEGACY_BACKUP_CHUNK_PAGES);
                    chunk_pages = next_backup_chunk_pages(page, page_count, max_chunk_pages);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let encoded = chunk
            .get("data_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| CliError::msg("backup chunk missing data_b64"))?;
        let bytes = general_purpose::STANDARD
            .decode(encoded)
            .context("decoding backup chunk")?;
        ensure_backup_chunk_matches(
            &chunk,
            BackupChunkExpectation {
                generation,
                start_page: page,
                chunk_pages,
                page_count,
                file_bytes,
            },
            bytes.len() as u64,
        )?;
        file.write_all(&bytes)?;
        let next_hashed = advance_hashed_bytes(hashed_bytes, bytes.len() as u64, file_bytes);
        let hash_len = (next_hashed - hashed_bytes) as usize;
        hasher.update(&bytes[..hash_len]);
        hashed_bytes = next_hashed;
        page += chunk_pages;
    }
    if hashed_bytes != file_bytes {
        return Err(CliError::msg(format!(
            "backup wrote {hashed_bytes} bytes into hash; expected {file_bytes}"
        )));
    }
    file.set_len(file_bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, path)
        .with_context(|| format!("moving {} to {}", tmp_path.display(), path.display()))?;
    sync_parent(path);
    Ok(BackupSummary {
        path: path.to_path_buf(),
        bytes: file_bytes,
        pages: page_count,
        generation,
        sha256: hasher.finalize_hex(),
    })
}

fn backup_generation_changed(error: &CliError) -> bool {
    error.to_string().contains("backup_generation_changed")
}

fn backup_chunk_needs_legacy_fallback(chunk: &Value) -> bool {
    if chunk.get("ok").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    matches!(
        chunk.get("error").and_then(Value::as_str),
        Some("backup_bad_range" | "response_too_large")
    )
}

fn backup_error_needs_legacy_fallback(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("response_too_large")
        || lower.contains("backup_bad_range")
        || lower.contains("exceeds limit")
        || lower.contains("all fuel consumed by webassembly")
        || lower.contains("circle input effort exceeds limit")
}

fn ensure_backup_chunk_matches(
    chunk: &Value,
    expected: BackupChunkExpectation,
    decoded_bytes: u64,
) -> CliResult<()> {
    let ok = chunk.get("ok").and_then(Value::as_bool) == Some(true);
    if !ok {
        let error = chunk
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("backup_failed");
        let detail = chunk
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("backup chunk failed");
        if error == "backup_generation_changed" {
            return Err(CliError::msg(format!(
                "{error}: database changed during backup; retry"
            )));
        }
        return Err(CliError::msg(format!("{error}: {detail}")));
    }
    let observed = BackupChunkObserved {
        ok,
        generation: json_u64(chunk, "generation")?,
        start_page: json_u64(chunk, "start_page")?,
        chunk_pages: json_u64(chunk, "chunk_pages")?,
        page_count: json_u64(chunk, "page_count")?,
        file_bytes: json_u64(chunk, "file_bytes")?,
        decoded_bytes,
    };
    if let Err(err) = validate_backup_chunk(expected, observed) {
        match err {
            crate::protocol::backup_policy::BackupChunkError::NotOk => {
                return Err(CliError::msg("backup_failed: backup chunk failed"));
            }
            crate::protocol::backup_policy::BackupChunkError::ByteLengthMismatch => {
                let expected_len = expected.chunk_pages.saturating_mul(BACKUP_PAGE_BYTES);
                return Err(CliError::msg(format!(
                    "backup chunk returned {decoded_bytes} bytes; expected {expected_len}"
                )));
            }
            crate::protocol::backup_policy::BackupChunkError::MetadataMismatch => {
                for (key, exp, act) in [
                    ("generation", expected.generation, observed.generation),
                    ("start_page", expected.start_page, observed.start_page),
                    ("chunk_pages", expected.chunk_pages, observed.chunk_pages),
                    ("page_count", expected.page_count, observed.page_count),
                    ("file_bytes", expected.file_bytes, observed.file_bytes),
                ] {
                    if exp != act {
                        return Err(CliError::msg(format!(
                            "backup chunk {key} changed from {exp} to {act}"
                        )));
                    }
                }
                return Err(CliError::msg("backup chunk metadata mismatch"));
            }
        }
    }
    Ok(())
}

fn json_u64(value: &Value, key: &str) -> CliResult<u64> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| CliError::msg(format!("missing numeric {key}")))
}

pub(super) fn run_local_sqlite_integrity(path: &Path) -> CliResult<String> {
    run_integrity_check(path)
}

pub(super) fn dump_database<T: Transport>(db: &Database<T>, objects: &[String]) -> CliResult<String> {
    let snapshot = PrivateSnapshotPath::create(".dump")?;
    backup_database(db, snapshot.path())?;
    run_readonly_dot_command(snapshot.path(), ".dump", objects)
}

pub(super) fn fullschema_database<T: Transport>(db: &Database<T>) -> CliResult<String> {
    let snapshot = PrivateSnapshotPath::create(".fullschema")?;
    backup_database(db, snapshot.path())?;
    run_readonly_dot_command(snapshot.path(), ".fullschema", &[])
}

struct TempPathCleanup(PathBuf);

impl Drop for TempPathCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn sql_string_literal(text: &str) -> CliResult<String> {
    text_literal(text).map_err(|error| coded_error("sql_invalid_nul", error.to_string()))
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Single-pass scanner & validator producing both the dry-run summary and executable batches.
pub(super) fn compile_sql_script(sql: &str) -> CliResult<CompiledScriptPlan> {
    let scan = scan_sql(sql);
    let total_statements = scan.statements.len();
    let mut executable_statements = 0usize;
    let mut skipped_statements = 0usize;
    let mut max_statement_bytes = 0usize;
    let mut batches = Vec::new();
    let mut batch = String::new();
    let mut start_statement = 0usize;
    let mut end_statement = 0usize;
    let mut batch_statements = 0usize;

    for (offset, span) in scan.statements.iter().enumerate() {
        let stmt_index = offset + 1;
        let statement = sql[span.start..span.end].trim();
        ensure_sql_statement_size(statement)
            .with_context(|| format!("statement {stmt_index}"))?;
        let is_wrapper = ensure_supported_restore_statement(statement)
            .with_context(|| format!("statement {stmt_index}"))?;
        if is_wrapper {
            skipped_statements += 1;
            continue;
        }
        executable_statements += 1;
        max_statement_bytes = max_statement_bytes.max(statement.len());

        let rendered = render_statement_for_batch(statement);
        let isolate_statement =
            rendered.len() >= SQL_BATCH_TARGET_BYTES || is_solo_batch_statement(statement);
        if !batch.is_empty()
            && (isolate_statement
                || batch.len() + rendered.len() >= SQL_BATCH_TARGET_BYTES
                || batch_statements >= SQL_BATCH_MAX_STATEMENTS)
        {
            push_script_batch(
                &mut batches,
                std::mem::take(&mut batch),
                start_statement,
                end_statement,
                batch_statements,
            )?;
            start_statement = 0;
            end_statement = 0;
            batch_statements = 0;
        }
        if isolate_statement {
            push_script_batch(&mut batches, rendered, stmt_index, stmt_index, 1)?;
            continue;
        }
        if batch.is_empty() {
            start_statement = stmt_index;
        }
        end_statement = stmt_index;
        batch_statements += 1;
        batch.push_str(&rendered);
    }
    if !batch.trim().is_empty() {
        push_script_batch(
            &mut batches,
            batch,
            start_statement,
            end_statement,
            batch_statements,
        )?;
    }

    let max_payload_bytes = batches.iter().map(|b| b.bytes).max().unwrap_or(0);
    let summary = SqlScriptPlan {
        source_bytes: sql.len(),
        total_statements,
        executable_statements,
        skipped_statements,
        batches: batches.len(),
        max_statement_bytes,
        max_payload_bytes,
    };
    Ok(CompiledScriptPlan { summary, batches })
}

pub(super) fn execute_sql_script<T: Transport>(
    db: &Database<T>,
    sql: &str,
    mode: ScriptExecMode<'_>,
    ou: Ou,
    verbose_sql: bool,
    progress: impl FnMut(SqlBatchProgress),
) -> CliResult<BootstrapOwnerSqlScriptExecution> {
    let compiled = compile_sql_script(sql)?;
    execute_compiled_plan(db, &compiled, mode, ou, verbose_sql, progress)
}

pub(super) fn execute_compiled_plan<T: Transport>(
    db: &Database<T>,
    compiled: &CompiledScriptPlan,
    mode: ScriptExecMode<'_>,
    ou: Ou,
    verbose_sql: bool,
    mut progress: impl FnMut(SqlBatchProgress),
) -> CliResult<BootstrapOwnerSqlScriptExecution> {
    if compiled.batches.is_empty() {
        return Ok(BootstrapOwnerSqlScriptExecution {
            execution: SqlScriptExecution {
                statements: 0,
                batches: 0,
                results: Vec::new(),
            },
            post_auth_error: None,
        });
    }

    let total_batches = compiled.batches.len();
    let total_statements = compiled.summary.executable_statements;
    let mut results = Vec::with_capacity(total_batches);
    let mut executed = 0usize;

    for (offset, batch) in compiled.batches.iter().enumerate() {
        progress(SqlBatchProgress {
            batch_index: offset + 1,
            total_batches,
            start_statement: batch.start_statement,
            end_statement: batch.end_statement,
            statements: batch.statements,
            bytes: batch.bytes,
        });

        let batch_result = match mode {
            ScriptExecMode::Normal { no_wait } => db.execute_value_with_ou(&batch.sql, no_wait, ou),
            ScriptExecMode::ValidatedOwner(auth) => db.execute_value_with_owner_auth_ou(
                &batch.sql,
                &auth.db_id,
                &auth.owner_pubkey,
                ou,
                true,
            ),
            ScriptExecMode::BootstrapFirstWrite {
                db_id,
                owner_pubkey,
            } => {
                if offset == 0 {
                    db.execute_value_with_owner_auth_ou(
                        &batch.sql,
                        db_id,
                        owner_pubkey,
                        ou,
                        false,
                    )
                } else {
                    db.execute_value_with_ou(&batch.sql, false, ou)
                }
            }
        };

        let result = match batch_result {
            Ok(result) => {
                if let Some(receipt) = result.get("receipt")
                    && let Err(receipt_err) = crate::client::ensure_receipt_success(receipt)
                {
                    let ctx = batch_context(offset, total_batches, batch, verbose_sql);
                    if offset > 0 {
                        return Err(partial_apply_error(
                            &ctx,
                            receipt_err,
                            offset,
                            total_batches,
                            executed,
                            total_statements,
                            &results,
                        ));
                    }
                    return Err(CliError::from(receipt_err).context(ctx));
                }
                result
            }
            Err(error) => {
                let ctx = batch_context(offset, total_batches, batch, verbose_sql);
                if offset > 0 {
                    return Err(partial_apply_error(
                        &ctx,
                        error,
                        offset,
                        total_batches,
                        executed,
                        total_statements,
                        &results,
                    ));
                }
                return Err(CliError::from(error).context(ctx));
            }
        };

        results.push(result);
        executed += batch.statements;

        if matches!(mode, ScriptExecMode::BootstrapFirstWrite { .. })
            && offset == 0
            && let Err(error) = db.auth_info()
        {
            return Ok(BootstrapOwnerSqlScriptExecution {
                execution: SqlScriptExecution {
                    statements: executed,
                    batches: offset + 1,
                    results,
                },
                post_auth_error: Some(error.to_string()),
            });
        }
    }

    Ok(BootstrapOwnerSqlScriptExecution {
        execution: SqlScriptExecution {
            statements: executed,
            batches: total_batches,
            results,
        },
        post_auth_error: None,
    })
}

fn partial_apply_error(
    ctx: &str,
    error: Error,
    offset: usize,
    total_batches: usize,
    executed: usize,
    total_statements: usize,
    results: &[Value],
) -> CliError {
    let completed_tx_hashes: Vec<Value> = results
        .iter()
        .filter_map(|r| r.get("tx_hash").cloned())
        .collect();
    let remaining_statements = total_statements.saturating_sub(executed);
    let failed_batch_tx_hash = error.details().and_then(|details| {
        details
            .get("expected_tx_hash")
            .or_else(|| details.get("tx_hash"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let details_request_check_receipt = error.details().is_some_and(|details| {
        details.get("next").and_then(Value::as_str) == Some("check_receipt")
    });
    let outcome_unknown = details_request_check_receipt
        || error.kind() == ErrorKind::Timeout
        || matches!(
            error.code(),
            Some(
                "receipt_pending"
                    | "missing_tx_hash"
                    | "submission_indeterminate"
                    | "transaction_unconfirmed"
                    | "tx_hash_mismatch"
            )
        );
    let next_action = if outcome_unknown {
        "check_receipt"
    } else {
        "inspect_status"
    };
    let mut details = vec![
        ("completed_batches", json!(offset)),
        ("failed_batch", json!(offset + 1)),
        ("total_batches", json!(total_batches)),
        ("applied_statements", json!(executed)),
        ("remaining_statements", json!(remaining_statements)),
        ("completed_tx_hashes", Value::Array(completed_tx_hashes)),
        (
            "failed_batch_outcome",
            Value::String(if outcome_unknown { "unknown" } else { "failed" }.to_string()),
        ),
        ("cause", Value::String(error.to_string())),
        ("next", Value::String(next_action.to_string())),
    ];
    if let Some(tx_hash) = failed_batch_tx_hash {
        details.push(("failed_batch_tx_hash", Value::String(tx_hash)));
    }
    Error::with_code_and_details(
        ErrorKind::Receipt,
        "restore_partially_applied",
        format!(
            "{ctx}: {error} ({offset} of {total_batches} batches / {executed} statements already committed)"
        ),
        details,
    )
    .into()
}

fn batch_context(
    offset: usize,
    total_batches: usize,
    batch: &ScriptBatch,
    verbose_sql: bool,
) -> String {
    let hash = crate::crypto::sha256_hex(batch.sql.as_bytes());
    let preview = sql_preview(&batch.sql, 160);
    let mut message = format!(
        "executing SQL script batch {} of {}; statements {}..{}; sql_sha256={hash}; preview={preview}",
        offset + 1,
        total_batches,
        batch.start_statement,
        batch.end_statement
    );
    if verbose_sql {
        message.push_str("; sql=");
        message.push_str(&batch.sql);
    }
    message
}

fn sql_preview(sql: &str, limit: usize) -> String {
    let compact = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= limit {
        compact
    } else {
        format!(
            "{}...<truncated {} bytes>",
            truncate_to_char_boundary(&compact, limit),
            compact.len()
        )
    }
}

fn truncate_to_char_boundary(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = 0usize;
    for (index, _) in text.char_indices() {
        if index > limit {
            break;
        }
        end = index;
    }
    &text[..end]
}

fn ensure_sql_statement_size(statement: &str) -> CliResult<()> {
    ensure_sql_len("SQL statement", statement.len())
}

pub(super) fn ensure_sql_text_fits(sql: &str) -> CliResult<()> {
    ensure_sql_statement_size(sql)
}

fn ensure_exec_payload_size(sql: &str) -> CliResult<()> {
    ensure_sql_len("SQL payload", sql.len())
}

fn ensure_sql_len(label: &str, len: usize) -> CliResult<()> {
    if len > MAX_SQL_TEXT_BYTES {
        return Err(coded_error(
            "sql_too_large",
            format!(
                "{label} is {len} bytes; Octra SQLite accepts at most {MAX_SQL_TEXT_BYTES} bytes per statement"
            ),
        ));
    }
    Ok(())
}

fn push_script_batch(
    batches: &mut Vec<ScriptBatch>,
    sql: String,
    start_statement: usize,
    end_statement: usize,
    statements: usize,
) -> CliResult<()> {
    ensure_exec_payload_size(&sql)?;
    batches.push(ScriptBatch {
        bytes: sql.len(),
        sql,
        start_statement,
        end_statement,
        statements,
    });
    Ok(())
}

fn render_statement_for_batch(statement: &str) -> String {
    let trimmed = statement.trim();
    if trimmed.len() >= SQL_BATCH_TARGET_BYTES {
        return trimmed.to_string();
    }
    let mut out = trimmed.to_string();
    if !out.ends_with(';') {
        out.push(';');
    }
    out.push('\n');
    out
}

// ---------------------------------------------------------------------------
// Unified single-pass SQL scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct SqlSpan {
    start: usize,
    end: usize,
}

struct SqlScanResult {
    statements: Vec<SqlSpan>,
    complete: bool,
}

/// Unified SQL state machine handling single/double/backtick/bracket quotes,
/// `--` and `/* */` comments, and `CREATE TRIGGER ... BEGIN ... END;` blocks.
fn scan_sql(sql: &str) -> SqlScanResult {
    let mut statements = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut saw_complete_statement = false;
    let mut has_non_comment_since_terminator = false;
    let mut chars = sql.char_indices().peekable();

    while let Some((index, ch)) = chars.next() {
        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
            }
            continue;
        }
        if in_block_comment {
            if ch == '*' && chars.peek().is_some_and(|(_, next)| *next == '/') {
                chars.next();
                in_block_comment = false;
            }
            continue;
        }
        if in_bracket {
            if ch == ']' {
                if chars.peek().is_some_and(|(_, next)| *next == ']') {
                    chars.next();
                } else {
                    in_bracket = false;
                }
            }
            continue;
        }
        if in_backtick {
            if ch == '`' {
                if chars.peek().is_some_and(|(_, next)| *next == '`') {
                    chars.next();
                } else {
                    in_backtick = false;
                }
            }
            continue;
        }
        match ch {
            '\'' if !in_double => {
                has_non_comment_since_terminator = true;
                if in_single && chars.peek().is_some_and(|(_, next)| *next == '\'') {
                    chars.next();
                } else {
                    in_single = !in_single;
                }
            }
            '"' if !in_single => {
                has_non_comment_since_terminator = true;
                if in_double && chars.peek().is_some_and(|(_, next)| *next == '"') {
                    chars.next();
                } else {
                    in_double = !in_double;
                }
            }
            '`' if !in_single && !in_double => {
                has_non_comment_since_terminator = true;
                in_backtick = true;
            }
            '[' if !in_single && !in_double => {
                has_non_comment_since_terminator = true;
                in_bracket = true;
            }
            '-' if !in_single
                && !in_double
                && chars.peek().is_some_and(|(_, next)| *next == '-') =>
            {
                chars.next();
                in_line_comment = true;
            }
            '/' if !in_single
                && !in_double
                && chars.peek().is_some_and(|(_, next)| *next == '*') =>
            {
                chars.next();
                in_block_comment = true;
            }
            ';' if !in_single && !in_double => {
                let end = index + ch.len_utf8();
                if has_non_comment_since_terminator {
                    let statement = sql[start..end].trim();
                    if !statement.is_empty() {
                        if create_trigger_statement(statement)
                            && !trigger_statement_complete_at_semicolon(statement)
                        {
                            has_non_comment_since_terminator = true;
                            continue;
                        }
                        statements.push(SqlSpan { start, end });
                        saw_complete_statement = true;
                    }
                }
                start = end;
                has_non_comment_since_terminator = false;
            }
            _ if in_single || in_double => {}
            _ if !ch.is_whitespace() => {
                has_non_comment_since_terminator = true;
            }
            _ => {}
        }
    }

    let tail = sql[start..].trim();
    if !tail.is_empty() && has_non_comment_since_terminator {
        statements.push(SqlSpan {
            start,
            end: sql.len(),
        });
    }

    let complete = saw_complete_statement
        && !in_single
        && !in_double
        && !in_backtick
        && !in_bracket
        && !in_block_comment
        && !has_non_comment_since_terminator;

    SqlScanResult {
        statements,
        complete,
    }
}

pub(super) fn is_sql_statement_complete(sql: &str) -> bool {
    scan_sql(sql).complete
}

pub(super) fn looks_like_sql_script(sql: &str) -> bool {
    scan_sql(sql).statements.len() > 1
}

#[cfg(test)]
pub(super) fn split_sql_statements(sql: &str) -> Vec<String> {
    scan_sql(sql)
        .statements
        .into_iter()
        .map(|span| sql[span.start..span.end].trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Validates a single restore statement and returns `Ok(true)` if it is a strippable dump wrapper.
fn ensure_supported_restore_statement(statement: &str) -> CliResult<bool> {
    if statement.as_bytes().contains(&0) {
        return Err(coded_error(
            "sql_invalid_nul",
            "sql_invalid_nul: SQL statement contains an embedded NUL byte",
        ));
    }
    if is_exact_supported_import_wrapper(statement) {
        return Ok(true);
    }
    let tokens: Vec<String> = sql_keyword_tokens(statement)
        .into_iter()
        .filter(|tok| tok != ";")
        .collect();
    let first = tokens.first().map(String::as_str);
    if matches!(
        first,
        Some("begin" | "commit" | "rollback" | "end" | "savepoint" | "release")
    ) {
        return Err(coded_error(
            "transactions_not_supported",
            format!(
                "transactions_not_supported: restore only strips SQLite dump wrappers (BEGIN TRANSACTION, COMMIT, PRAGMA foreign_keys); unsupported transaction control statement: {statement}"
            ),
        ));
    }
    let disallowed_reason = match first {
        Some("attach") => Some("ATTACH is denied by the Circle SQLite authorizer"),
        Some("detach") => Some("DETACH is denied by the Circle SQLite authorizer"),
        Some("pragma") => Some(
            "PRAGMA statements (other than the stripped PRAGMA foreign_keys dump wrapper) are denied by the Circle SQLite authorizer",
        ),
        Some("vacuum") => Some("VACUUM is unsupported in Circle page-VFS scripts"),
        Some("create")
            if tokens.get(1).is_some_and(|tok| tok == "virtual")
                && tokens.get(2).is_some_and(|tok| tok == "table") =>
        {
            Some("CREATE VIRTUAL TABLE is not compiled into the Circle SQLite engine")
        }
        _ if tokens.iter().any(|tok| tok == "load_extension") => {
            Some("load_extension is omitted from the Circle SQLite engine")
        }
        _ => None,
    };
    if let Some(reason) = disallowed_reason {
        return Err(coded_error(
            "unsupported_sql_statement",
            format!(
                "unsupported_sql_statement: {reason}; statement: {}",
                sql_preview(statement, 160)
            ),
        ));
    }
    Ok(false)
}

fn is_exact_supported_import_wrapper(statement: &str) -> bool {
    let stripped = strip_sql_comments_preserving_quotes(statement);
    let body = stripped
        .trim()
        .trim_end_matches(|ch: char| ch == ';' || ch.is_whitespace());
    if body.is_empty() || body.contains(';') {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    if matches!(words.as_slice(), ["begin", "transaction"] | ["commit"]) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("pragma")
        && let Some(after_fk) = rest.trim().strip_prefix("foreign_keys")
        && let Some(val) = after_fk.trim().strip_prefix('=')
    {
        return matches!(val.trim(), "on" | "off" | "0" | "1" | "true" | "false");
    }
    false
}

fn strip_sql_comments_preserving_quotes(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.char_indices().peekable();
    let mut quote: Option<char> = None;
    while let Some((idx, ch)) = chars.next() {
        if let Some(q) = quote {
            out.push(ch);
            let close = if q == '[' { ']' } else { q };
            if ch == close {
                if chars.peek().is_some_and(|(_, next)| *next == close) {
                    out.push(chars.next().unwrap().1);
                } else {
                    quote = None;
                }
            }
            continue;
        }
        if sql[idx..].starts_with("--") {
            out.push(' ');
            for (_, next_ch) in chars.by_ref() {
                if next_ch == '\n' {
                    break;
                }
            }
            continue;
        }
        if sql[idx..].starts_with("/*") {
            out.push(' ');
            let _ = chars.next();
            while let Some((_, next_ch)) = chars.next() {
                if next_ch == '*' && chars.peek().is_some_and(|(_, slash)| *slash == '/') {
                    let _ = chars.next();
                    break;
                }
            }
            continue;
        }
        if matches!(ch, '\'' | '"' | '`' | '[') {
            quote = Some(ch);
        }
        out.push(ch);
    }
    out
}

/// Statements that perform full-table B-tree builds (`CREATE [UNIQUE] INDEX`, `REINDEX`)
/// run in their own 1-statement batch so restore does not pack multiple index builds
/// with trailing inserts past Octra's 20M consensus fuel cap.
fn is_solo_batch_statement(statement: &str) -> bool {
    let tokens = sql_keyword_tokens(statement);
    match tokens.first().map(String::as_str) {
        Some("reindex") => true,
        Some("create") => match tokens.get(1).map(String::as_str) {
            Some("index") => true,
            Some("unique") => tokens.get(2).map(String::as_str) == Some("index"),
            _ => false,
        },
        _ => false,
    }
}

fn create_trigger_statement(statement: &str) -> bool {
    let tokens = sql_keyword_tokens(statement);
    if tokens.first().map(String::as_str) != Some("create") {
        return false;
    }
    let mut index = 1usize;
    if tokens
        .get(index)
        .is_some_and(|token| token == "temp" || token == "temporary")
    {
        index += 1;
    }
    tokens.get(index).is_some_and(|token| token == "trigger")
}

fn trigger_statement_complete_at_semicolon(statement: &str) -> bool {
    let mut tokens = Vec::new();
    let mut tail = Vec::new();
    scan_sql_tokens(statement, |token| {
        if token == ";" {
            tail = std::mem::take(&mut tokens);
        } else {
            tokens.push(token.to_ascii_lowercase());
        }
    });
    let last = if !tokens.is_empty() { tokens } else { tail };
    last == ["end"]
}

fn sql_keyword_tokens(sql: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    scan_sql_tokens(sql, |token| tokens.push(token.to_ascii_lowercase()));
    tokens
}

fn scan_sql_tokens(mut sql: &str, mut visit: impl FnMut(&str)) {
    while !sql.is_empty() {
        let Some((_, ch)) = sql.char_indices().next() else {
            break;
        };
        if ch.is_whitespace() {
            sql = &sql[ch.len_utf8()..];
            continue;
        }
        if sql.starts_with("--") {
            sql = sql.find('\n').map(|end| &sql[end..]).unwrap_or("");
            continue;
        }
        if sql.starts_with("/*") {
            sql = sql.find("*/").map(|end| &sql[end + 2..]).unwrap_or("");
            continue;
        }
        if matches!(ch, '\'' | '"' | '`' | '[') {
            let close = if ch == '[' { ']' } else { ch };
            sql = skip_delimited_sql(sql, close);
            continue;
        }
        if ch == ';' {
            visit(";");
            sql = &sql[1..];
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let end = sql
                .char_indices()
                .find(|(_, token_ch)| !(token_ch.is_ascii_alphanumeric() || *token_ch == '_'))
                .map(|(idx, _)| idx)
                .unwrap_or(sql.len());
            visit(&sql[..end]);
            sql = &sql[end..];
            continue;
        }
        sql = &sql[ch.len_utf8()..];
    }
}

fn skip_delimited_sql(sql: &str, close: char) -> &str {
    let mut chars = sql.char_indices();
    chars.next();
    while let Some((idx, ch)) = chars.next() {
        if ch == close {
            if chars.clone().next().is_some_and(|(_, next)| next == close) {
                chars.next();
            } else {
                return &sql[idx + ch.len_utf8()..];
            }
        }
    }
    ""
}

pub(super) fn import_csv_with_ou<T: Transport>(
    db: &Database<T>,
    path: &Path,
    table: &str,
    skip: usize,
    ou: Ou,
) -> CliResult<usize> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut inserted = 0usize;
    let mut batch = String::new();
    let mut batch_rows = 0usize;
    for (idx, row) in parse_csv_records(&text)?.into_iter().enumerate() {
        if idx < skip {
            continue;
        }
        let values = row
            .iter()
            .map(|value| sql_string_literal(value))
            .collect::<CliResult<Vec<_>>>()?
            .join(",");
        let statement = format!("insert into {} values({values});", quote_identifier(table));
        ensure_sql_statement_size(&statement)
            .with_context(|| format!("CSV row {} is too large to import", idx + 1))?;
        if !batch.is_empty()
            && (batch.len() + statement.len() + 1 >= SQL_BATCH_TARGET_BYTES
                || batch_rows >= SQL_BATCH_MAX_STATEMENTS)
        {
            ensure_exec_payload_size(&batch)?;
            db.execute_value_with_ou(&batch, false, ou)?;
            batch.clear();
            batch_rows = 0;
        }
        batch.push_str(&statement);
        batch.push('\n');
        batch_rows += 1;
        inserted += 1;
    }
    if !batch.trim().is_empty() {
        ensure_exec_payload_size(&batch)?;
        db.execute_value_with_ou(&batch, false, ou)?;
    }
    Ok(inserted)
}

fn parse_csv_records(text: &str) -> CliResult<Vec<Vec<String>>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek().is_some_and(|next| *next == '"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => in_quotes = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            '\r' => {
                if chars.peek().is_some_and(|next| *next == '\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            _ => field.push(ch),
        }
    }
    if in_quotes {
        return Err(CliError::msg("unterminated CSV quote"));
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as ProcessCommand;

    #[test]
    fn sql_statement_size_and_wrappers_are_enforced_in_single_pass() {
        assert!(ensure_sql_statement_size(&"x".repeat(MAX_SQL_TEXT_BYTES)).is_ok());
        assert!(ensure_sql_statement_size(&"x".repeat(MAX_SQL_TEXT_BYTES + 1)).is_err());

        let sql = "PRAGMA foreign_keys = OFF;\nBEGIN /* note */ TRANSACTION;\nCREATE TABLE t(id int);\nCOMMIT;";
        let compiled = compile_sql_script(sql).unwrap();
        assert_eq!(compiled.summary.total_statements, 4);
        assert_eq!(compiled.summary.executable_statements, 1);
        assert_eq!(compiled.summary.skipped_statements, 3);
        assert_eq!(compiled.batches.len(), 1);
    }

    #[test]
    fn script_plan_rejects_disallowed_transactions_and_pragmas() {
        for bad in [
            "/* abort */ ROLLBACK;",
            "-- note\nSAVEPOINT\nload_point;",
            "/* comment */ BEGIN IMMEDIATE;",
            "BEGIN; insert into t values (1); COMMIT;",
            "BEGIN TRANSACTION \"named\";",
            "COMMIT TRANSACTION;",
        ] {
            let err = compile_sql_script(bad).unwrap_err();
            assert_eq!(
                crate::cli::error_code(&err),
                "transactions_not_supported",
                "for {bad:?}: {err}"
            );
        }
        for bad in [
            "ATTACH DATABASE 'other.db' AS other;",
            "DETACH DATABASE other;",
            "PRAGMA writable_schema=ON;",
            "CREATE VIRTUAL TABLE docs USING fts5(body);",
            "VACUUM INTO 'out.sqlite';",
            "SELECT load_extension('evil.so');",
            "PRAGMA foreign_keys = OFF \"extra\";",
        ] {
            let err = compile_sql_script(bad).unwrap_err();
            assert_eq!(
                crate::cli::error_code(&err),
                "unsupported_sql_statement",
                "for {bad:?}: {err}"
            );
        }
        let nul_err = compile_sql_script("insert into t values ('a\0b');").unwrap_err();
        assert_eq!(crate::cli::error_code(&nul_err), "sql_invalid_nul");
    }

    #[test]
    fn unified_scanner_handles_quotes_comments_triggers_and_scripts() {
        assert!(!is_sql_statement_complete("select 'hello;"));
        assert!(is_sql_statement_complete("select 'hello;\nworld';"));
        assert!(!is_sql_statement_complete("select 1 /* ; */"));
        assert!(is_sql_statement_complete("select 1 /* ; */; -- trailing"));
        assert!(!is_sql_statement_complete(
            "create trigger tr after insert on t begin\n  insert into a values (1);"
        ));
        assert!(is_sql_statement_complete(
            "create trigger tr after insert on t begin\n  insert into a values (1);\nend;"
        ));
        assert!(!is_sql_statement_complete("select 1; select 2"));
        assert!(!looks_like_sql_script("select 1; -- comment"));
        assert!(looks_like_sql_script("select 1; select 2;"));
    }

    #[test]
    fn splitter_round_trips_real_sqlite_dump_when_available() {
        if ProcessCommand::new("sqlite3").arg("-version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("octra-sqlite-split-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.sqlite");
        let restored = dir.join("restored.sqlite");
        let seed = "create table person(id integer primary key, name text not null);
create table audit(person_id integer not null, note text not null);
create trigger person_audit after insert on person begin
  insert into audit(person_id, note) values (new.id, 'created; ok');
end;
insert into person(name) values ('Ada; Lovelace'),('Grace Hopper');";
        assert!(ProcessCommand::new("sqlite3").arg(&source).arg(seed).status().unwrap().success());
        let dump = ProcessCommand::new("sqlite3").arg(&source).arg(".dump").output().unwrap();
        assert!(dump.status.success());
        let dump = String::from_utf8(dump.stdout).unwrap();
        let statements = split_sql_statements(&dump);
        assert!(statements.iter().any(|sql| sql.contains("CREATE TRIGGER")));
        assert!(statements.iter().any(|sql| sql.contains("created; ok")));
        let split_dump = dir.join("split.sql");
        fs::write(&split_dump, statements.join("\n")).unwrap();
        assert!(
            ProcessCommand::new("sqlite3")
                .arg(&restored)
                .arg(format!(".read {}", split_dump.display()))
                .status()
                .unwrap()
                .success()
        );
        let integrity = ProcessCommand::new("sqlite3")
            .arg(&restored)
            .arg("pragma integrity_check;")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(integrity.stdout).unwrap().trim(), "ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_uses_32_pages_and_steps_down_on_view_fuel_or_range_errors() {
        use crate::client::ClientBuilder;
        use std::sync::{Arc, Mutex};

        enum Mode {
            AllowAll,
            FuelOver16,
            RangeOver8,
        }
        struct BackupTransport {
            advertised_max: Option<u64>,
            page_count: u64,
            mode: Mode,
            sizes: Mutex<Vec<u64>>,
        }
        impl Transport for BackupTransport {
            fn call(&self, _rpc: &str, _m: &str, params: Value) -> crate::client::Result<Value> {
                match params[1].as_str().unwrap() {
                    "storage_info" => {
                        let mut v = json!({
                            "ok": true,
                            "generation": 3,
                            "page_count": self.page_count,
                            "file_bytes": self.page_count * 4096,
                        });
                        if let Some(max) = self.advertised_max {
                            v["max_backup_chunk_pages"] = json!(max);
                        }
                        Ok(json!({ "result": v.to_string() }))
                    }
                    "backup_chunk" => {
                        let args = params[2].as_array().unwrap();
                        let start: u64 = args[1].as_str().unwrap().parse().unwrap();
                        let count: u64 = args[2].as_str().unwrap().parse().unwrap();
                        self.sizes.lock().unwrap().push(count);
                        match self.mode {
                            Mode::FuelOver16 if count > 16 => {
                                return Err(Error::with_kind(
                                    ErrorKind::Rpc,
                                    "all fuel consumed by WebAssembly",
                                ));
                            }
                            Mode::RangeOver8 if count > 8 => {
                                return Ok(json!({
                                    "result": json!({
                                        "ok": false,
                                        "error": "backup_bad_range",
                                        "detail": "max 8"
                                    }).to_string()
                                }));
                            }
                            _ => {}
                        }
                        Ok(json!({
                            "result": json!({
                                "ok": true,
                                "generation": 3,
                                "start_page": start,
                                "chunk_pages": count,
                                "page_count": self.page_count,
                                "file_bytes": self.page_count * 4096,
                                "data_b64": general_purpose::STANDARD.encode(vec![0x42u8; count as usize * 4096]),
                            }).to_string()
                        }))
                    }
                    other => panic!("unexpected {other}"),
                }
            }
        }
        struct Wrap(Arc<BackupTransport>);
        impl Transport for Wrap {
            fn call(&self, r: &str, m: &str, p: Value) -> crate::client::Result<Value> {
                self.0.call(r, m, p)
            }
        }

        let dir = std::env::temp_dir().join(format!("octra-sqlite-bk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let t32 = Arc::new(BackupTransport {
            advertised_max: Some(64),
            page_count: 40,
            mode: Mode::AllowAll,
            sizes: Mutex::new(Vec::new()),
        });
        let db32 = ClientBuilder::new()
            .rpc("mock://rpc")
            .build_with_transport(Wrap(t32.clone()))
            .unwrap()
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        assert_eq!(backup_database(&db32, &dir.join("b32.sqlite")).unwrap().pages, 40);
        assert_eq!(*t32.sizes.lock().unwrap(), vec![32, 8]);

        let t_fuel = Arc::new(BackupTransport {
            advertised_max: Some(32),
            page_count: 24,
            mode: Mode::FuelOver16,
            sizes: Mutex::new(Vec::new()),
        });
        let db_fuel = ClientBuilder::new()
            .rpc("mock://rpc")
            .build_with_transport(Wrap(t_fuel.clone()))
            .unwrap()
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        assert_eq!(backup_database(&db_fuel, &dir.join("bf.sqlite")).unwrap().pages, 24);
        assert_eq!(*t_fuel.sizes.lock().unwrap(), vec![24, 12, 12]);

        let t_fb = Arc::new(BackupTransport {
            advertised_max: Some(32),
            page_count: 10,
            mode: Mode::RangeOver8,
            sizes: Mutex::new(Vec::new()),
        });
        let db_fb = ClientBuilder::new()
            .rpc("mock://rpc")
            .build_with_transport(Wrap(t_fb.clone()))
            .unwrap()
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        assert_eq!(backup_database(&db_fb, &dir.join("bfb.sqlite")).unwrap().pages, 10);
        assert_eq!(*t_fb.sizes.lock().unwrap(), vec![10, 8, 2]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_batch_restore_failure_reports_structured_partial_apply_and_unknown_outcome() {
        use crate::client::{ClientBuilder, SecretKey};
        use crate::protocol::tx::{self, Tx};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct BatchTransport {
            submits: AtomicUsize,
            indeterminate_second: bool,
        }
        impl Transport for BatchTransport {
            fn call(&self, _rpc: &str, method: &str, params: Value) -> crate::client::Result<Value> {
                match method {
                    "octra_runtimeVersion" => Ok(json!({
                        "chain_id": "octra-devnet-9871-cluster",
                        "tx_signing": { "mode": "opening", "domain": "octra-devnet-9871-cluster" }
                    })),
                    "octra_recommendedFee" => Ok(json!({
                        "minimum": "1",
                        "work_per_raw": "1",
                        "work_cap": "154000000"
                    })),
                    "octra_balance" => Ok(json!({ "pending_nonce": 10 })),
                    "octra_circleViewAuth" => Ok(json!({
                        "configured": true,
                        "db_id": "11".repeat(32)
                    })),
                    "octra_submit" => {
                        let n = self.submits.fetch_add(1, Ordering::SeqCst);
                        if self.indeterminate_second && n == 1 {
                            return Err(Error::with_kind(
                                ErrorKind::Transport,
                                "connection reset after submit send",
                            ));
                        }
                        let wire = &params[0];
                        let tx = Tx::unsigned(
                            wire["from"].as_str().unwrap(),
                            wire["to_"].as_str().unwrap(),
                            wire["nonce"].as_i64().unwrap(),
                            wire["ou"].as_str().unwrap(),
                            wire["timestamp"].as_f64().unwrap(),
                            wire["op_type"].as_str().unwrap(),
                        )
                        .unwrap()
                        .with_amount(wire["amount"].as_str().unwrap())
                        .unwrap()
                        .with_encrypted_data(wire["encrypted_data"].as_str().unwrap())
                        .with_message(wire["message"].as_str().unwrap())
                        .with_public_key(wire["public_key"].as_str().unwrap())
                        .with_signature(wire["signature"].as_str().unwrap())
                        .unwrap();
                        Ok(json!({ "tx_hash": tx::body_hash(&tx) }))
                    }
                    "contract_receipt" => {
                        if !self.indeterminate_second && self.submits.load(Ordering::SeqCst) >= 2 {
                            return Ok(json!({
                                "contract": "octABC",
                                "success": false,
                                "error": "sqlite_exec_failed: constraint failed"
                            }));
                        }
                        Ok(json!({ "contract": "octABC", "success": true, "error": null }))
                    }
                    _ => panic!("unexpected {method}"),
                }
            }
        }

        let big_stmt = format!("insert into t values ('{}');", "a".repeat(4_000));
        let script = format!("{big_stmt}\n{big_stmt}");

        for (indeterminate, expected_outcome, expected_next) in [
            (false, "failed", "inspect_status"),
            (true, "unknown", "check_receipt"),
        ] {
            let db = ClientBuilder::new()
                .rpc("mock://rpc")
                .secret_key(SecretKey::from_bytes([1u8; 32]))
                .build_with_transport(BatchTransport {
                    submits: AtomicUsize::new(0),
                    indeterminate_second: indeterminate,
                })
                .unwrap()
                .database("oct://devnet/octABC?read_mode=sealed")
                .unwrap();
            let err = execute_sql_script(
                &db,
                &script,
                ScriptExecMode::Normal { no_wait: false },
                Ou::DEFAULT_DEVNET,
                false,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(crate::cli::error_code(&err), "restore_partially_applied");
            let details = crate::cli::error_details(&err).unwrap();
            assert_eq!(details["completed_batches"], 1);
            assert_eq!(details["failed_batch"], 2);
            assert_eq!(details["failed_batch_outcome"], expected_outcome);
            assert_eq!(details["next"], expected_next);
            assert_eq!(details["failed_batch_tx_hash"].as_str().unwrap().len(), 64);
        }
    }
}
