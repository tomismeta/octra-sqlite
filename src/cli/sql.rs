use super::CLI_SCHEMA;
use super::args::{RestoreArgs, SqlArgs, TargetArgs, TraceRpcJsonMode};
use super::context::{AccessPolicy, CliContext, resolve_target_string};
use super::error::{CliError, CliResult, ResultExt, auth_error, coded_error};
use super::inspect::program_owner;
use super::lifecycle::{hex_to_32, patch_wasm_auth_bytes};
use super::output::{
    OutputMode, format_exec_result, format_json, format_query_result, format_status_line,
    print_json, receipt_success_status, sql_value_to_string, value_to_string, write_text,
};
use super::portability::{
    MAX_SQL_TEXT_BYTES, SQL_BATCH_MAX_STATEMENTS, SQL_BATCH_TARGET_BYTES, ScriptExecMode,
    SqlBatchProgress, SqlScriptExecution, SqlScriptPlan, ValidatedOwnerAuth, compile_sql_script,
    ensure_sql_text_fits, execute_compiled_plan, looks_like_sql_script,
};
use super::shell::{run_dot_command, run_shell};
use super::{embedded_wasm_bytes, print_field, resolve_target, resolve_write_ou_for_network, sha256_hex};
use crate::{
    client::{
        AuthInfo, Database, Error, ErrorKind, HttpTransport, QueryResult, RpcTraceMode, Transport,
        load_config, redact_rpc_url,
    },
    protocol::target::DatabaseTarget as Target,
};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::Path;

pub(super) fn cmd_sql(ctx: &CliContext<HttpTransport>, args: SqlArgs) -> CliResult<()> {
    if args.trace_rpc_json.is_none() && args.trace_rpc_json_mode != TraceRpcJsonMode::Full {
        return Err(CliError::msg(
            "--trace-rpc-json-mode requires --trace-rpc-json",
        ));
    }
    let db = ctx.open_database(&args.target)?;
    let explorer_base = ctx.explorer_base(&db.target().network);
    let trace_mode = RpcTraceMode::from(args.trace_rpc_json_mode);
    let trace_rpc_json = args
        .trace_rpc_json
        .as_deref()
        .map(|path| (path, trace_mode));
    let mode = if args.json {
        OutputMode::Json
    } else {
        OutputMode::Table
    };
    let access = AccessPolicy::from_read_only(args.read_only);
    warn_wallet_load_error_for_public_reads(&db, mode);

    let sql_input = if let Some(path) = &args.file {
        Some(read_sql_file_arg(path)?)
    } else if !args.sql.is_empty() {
        Some(args.sql.join(" "))
    } else {
        read_stdin_sql()?
    };
    if let Some(sql) = sql_input {
        return run_one_sql_to(
            &db,
            &sql,
            SqlRunOptions {
                mode,
                headers: true,
                output: None,
                access,
                trace_rpc_json,
                write_ou: args.ou.as_deref(),
                explorer_base: explorer_base.as_deref(),
            },
        );
    }
    if args.trace_rpc_json.is_some() {
        return Err(CliError::msg(
            "--trace-rpc-json requires one SQL statement; interactive shell tracing is not supported",
        ));
    }
    run_shell(db, mode, access, args.ou, explorer_base)
}

fn warn_wallet_load_error_for_public_reads<T: Transport>(db: &Database<T>, mode: OutputMode) {
    if mode == OutputMode::Json {
        return;
    }
    if let Some(error) = db.wallet_load_error() {
        eprint!(
            "{}",
            format_status_line(
                "warn",
                "wallet",
                format!("failed to load; public reads can continue without it: {error}")
            )
        );
    }
}

pub(super) fn cmd_restore<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: RestoreArgs,
) -> CliResult<()> {
    let sql = match args.file.as_deref() {
        Some(path) => read_sql_file_arg(path)?,
        None => read_stdin_sql()?
            .ok_or_else(|| CliError::msg("restore requires --file PATH or piped SQL on stdin"))?,
    };
    let compiled = compile_sql_script(&sql)?;
    if args.dry_run {
        return render_restore_dry_run(&args.target, &compiled.summary, args.json || args.json_summary);
    }

    let db = ctx.open_database(&args.target)?;
    let explorer_base = ctx.explorer_base(&db.target().network);
    let bootstrap_owner = if args.bootstrap_owner {
        Some(resolve_bootstrap_owner_mode(&args.target, &db)?)
    } else {
        None
    };
    let json_output = args.json || args.json_summary;
    if !json_output {
        print_field("database", canonical_database_uri(db.target()));
        print_field("statements", compiled.summary.executable_statements.to_string());
        print_field("batches", compiled.summary.batches.to_string());
        if compiled.summary.skipped_statements > 0 {
            print_field(
                "skipped",
                format!(
                    "{} SQLite dump wrapper statements",
                    compiled.summary.skipped_statements
                ),
            );
        }
        if compiled.summary.batches > 1 {
            print_field(
                "atomicity",
                "each batch is atomic; the full restore can partially apply",
            );
        }
        match &bootstrap_owner {
            Some(BootstrapOwnerMode::FirstWrite(_)) => {
                print_field("bootstrap owner", "first batch only; OSW1 signed");
            }
            Some(BootstrapOwnerMode::AlreadyBootstrapped(_)) => {
                print_field("bootstrap owner", "already bootstrapped; running normal restore");
            }
            None => {}
        }
    }

    let mut progress_events = Vec::new();
    let mut post_auth_error = None;
    let write_ou = resolve_write_ou_for_network(
        args.ou.as_deref(),
        &db.target().network,
        db.network_pin(),
    )?;

    let mut on_progress = |progress: SqlBatchProgress| {
        if !json_output {
            print_field("restore", format_progress(&progress));
        }
        if args.json {
            progress_events.push(progress);
        }
    };
    let mut execution = match &bootstrap_owner {
        Some(BootstrapOwnerMode::FirstWrite(metadata)) => {
            let outcome = execute_compiled_plan(
                &db,
                &compiled,
                ScriptExecMode::BootstrapFirstWrite {
                    db_id: &metadata.db_id,
                    owner_pubkey: &metadata.owner_pubkey,
                },
                write_ou,
                args.verbose_sql,
                &mut on_progress,
            )?;
            post_auth_error = outcome.post_auth_error;
            outcome.execution
        }
        Some(BootstrapOwnerMode::AlreadyBootstrapped(auth)) => {
            let validated = ValidatedOwnerAuth::from_live_auth(&db, auth)?;
            execute_compiled_plan(
                &db,
                &compiled,
                ScriptExecMode::ValidatedOwner(&validated),
                write_ou,
                args.verbose_sql,
                &mut on_progress,
            )?
            .execution
        }
        None => {
            let auth = db.auth_info().context("reading owner auth for restore")?;
            let validated = ValidatedOwnerAuth::from_live_auth(&db, &auth)?;
            execute_compiled_plan(
                &db,
                &compiled,
                ScriptExecMode::ValidatedOwner(&validated),
                write_ou,
                args.verbose_sql,
                &mut on_progress,
            )?
            .execution
        }
    };

    for result in &mut execution.results {
        let raw = std::mem::take(result);
        *result = with_explorer(raw, &db, explorer_base.as_deref());
    }
    if let Some(error) = post_auth_error {
        return report_bootstrap_post_auth_failure(
            &db,
            &compiled.summary,
            &execution,
            &progress_events,
            bootstrap_owner.as_ref(),
            args.json_summary,
            args.json,
            &error,
        );
    }
    if args.json_summary {
        print_json(&add_bootstrap_owner_json(
            restore_summary_envelope(&db, &compiled.summary, &execution),
            bootstrap_owner.as_ref(),
        ))
    } else if args.json {
        print_json(&add_bootstrap_owner_json(
            script_envelope("restore", &db, &compiled.summary, &execution, &progress_events),
            bootstrap_owner.as_ref(),
        ))
    } else {
        print_field(
            "complete",
            format!(
                "{} statements in {} batches",
                execution.statements, execution.batches
            ),
        );
        Ok(())
    }
}

fn render_restore_dry_run(
    target_args: &TargetArgs,
    plan: &SqlScriptPlan,
    json_mode: bool,
) -> CliResult<()> {
    let target = resolve_optional_target(target_args)?;
    let warnings = script_plan_warnings(plan);
    if json_mode {
        return print_json(&json!({
            "ok": true,
            "type": "restore_dry_run",
            "schema": CLI_SCHEMA,
            "dry_run": true,
            "syntax_checked": false,
            "target": target,
            "plan": script_plan_json(plan),
            "warnings": warnings,
        }));
    }
    print_field("dry_run", "ok");
    print_field("syntax", "not checked; SQLite validates SQL when run");
    if let Some(target) = target {
        print_field("database", target["uri"].as_str().unwrap_or(""));
    }
    print_field("statements", plan.executable_statements.to_string());
    print_field("batches", plan.batches.to_string());
    print_field("max statement bytes", plan.max_statement_bytes.to_string());
    for warning in warnings {
        print_field("warning", warning);
    }
    Ok(())
}

pub(super) fn resolve_optional_target(args: &TargetArgs) -> CliResult<Option<Value>> {
    let explicit = args.target.is_some();
    let config = match load_config() {
        Ok(config) => config,
        Err(error) if explicit => {
            return Err(CliError::from(error).context("loading config to resolve database"));
        }
        Err(_) => return Ok(None),
    };
    let Some(requested) = resolve_target_string(args, &config) else {
        return Ok(None);
    };
    let target = match resolve_target(&requested, &config) {
        Ok(target) => target,
        Err(error) if explicit => return Err(error.context("resolving database")),
        Err(_) => return Ok(None),
    };
    Ok(Some(json!({
        "requested": requested,
        "uri": canonical_database_uri(&target),
        "raw": target.raw,
        "network": target.network,
        "circle": target.circle,
        "rpc": redact_rpc_url(&target.rpc),
    })))
}

#[allow(clippy::too_many_arguments)]
fn report_bootstrap_post_auth_failure<T: Transport>(
    db: &Database<T>,
    plan: &SqlScriptPlan,
    execution: &SqlScriptExecution,
    progress: &[SqlBatchProgress],
    mode: Option<&BootstrapOwnerMode>,
    json_summary: bool,
    json_full: bool,
    post_auth_error: &str,
) -> CliResult<()> {
    let first_write = execution
        .results
        .first()
        .map(write_result_summary)
        .unwrap_or_else(|| json!({"status": "missing"}));
    if !json_summary && !json_full {
        print_field("bootstrap first write", value_to_string(&first_write));
        print_field("post auth_info", "failed");
        print_field("auth_info error", post_auth_error);
    }
    let base = if json_summary {
        restore_summary_envelope(db, plan, execution)
    } else {
        script_envelope("restore", db, plan, execution, progress)
    };
    let mut details_value = add_bootstrap_owner_json(base, mode);
    if let Some(object) = details_value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(false));
        object.insert(
            "status".to_string(),
            Value::String("bootstrap_post_auth_failed".to_string()),
        );
        object.insert(
            "post_auth_info".to_string(),
            json!({ "ok": false, "error": post_auth_error }),
        );
        object.insert("first_write".to_string(), first_write.clone());
        object.insert("next".to_string(), Value::String("inspect_status".to_string()));
    }
    let detail_pairs = details_value
        .as_object()
        .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>())
        .unwrap_or_default();
    Err(Error::with_code_and_details(
        ErrorKind::Receipt,
        "bootstrap_unverified",
        format!(
            "bootstrap first write was submitted but post-write auth_info still failed; first_write={}; post_auth_info_error={post_auth_error}",
            serde_json::to_string(&first_write)?
        ),
        detail_pairs,
    )
    .into())
}

#[derive(Clone, Debug)]
enum BootstrapOwnerMode {
    FirstWrite(BootstrapOwnerMetadata),
    AlreadyBootstrapped(AuthInfo),
}

#[derive(Clone, Debug)]
struct BootstrapOwnerMetadata {
    uri: String,
    owner: String,
    owner_pubkey: String,
    db_id: String,
    code_hash: String,
}

fn resolve_bootstrap_owner_mode<T: Transport>(
    target_args: &TargetArgs,
    db: &Database<T>,
) -> CliResult<BootstrapOwnerMode> {
    let requested = target_args.target.as_deref().ok_or_else(|| {
        coded_error(
            "target_error",
            "--bootstrap-owner requires an explicit oct://NETWORK/CIRCLE database URI",
        )
    })?;
    if !requested.starts_with("oct://") {
        return Err(coded_error(
            "target_error",
            "--bootstrap-owner requires an explicit oct://NETWORK/CIRCLE database URI",
        ));
    }

    match db.auth_info() {
        Ok(auth) => return Ok(BootstrapOwnerMode::AlreadyBootstrapped(auth)),
        Err(error) if is_empty_storage_cache_error(&error.to_string()) => {}
        Err(error) => {
            return Err(CliError::msg(format!(
                "--bootstrap-owner only handles empty storage-cache auth_info failures; auth_info failed with: {error}"
            )));
        }
    }

    let config = load_config()?;
    let uri = canonical_database_uri(db.target());
    let stored = config
        .database_metadata
        .values()
        .find(|m| {
            m.uri == uri || (m.network == db.target().network && m.circle == db.target().circle)
        })
        .ok_or_else(|| {
            CliError::msg(format!(
                "missing bootstrap metadata for {uri}; run `octra-sqlite new --resume {uri}` with this CLI"
            ))
        })?;
    let metadata = BootstrapOwnerMetadata {
        uri,
        owner: stored.owner.clone(),
        owner_pubkey: stored.owner_pubkey.clone(),
        db_id: stored.db_id.clone(),
        code_hash: stored.code_hash.clone(),
    };
    if metadata.owner != db.caller() {
        return Err(auth_error(format!(
            "bootstrap metadata owner {} does not match current wallet {}",
            metadata.owner,
            db.caller()
        )));
    }
    if metadata.owner_pubkey != hex::encode(db.intent_public_key()?) {
        return Err(auth_error(
            "bootstrap metadata owner public key does not match the active wallet",
        ));
    }
    let mut wasm = embedded_wasm_bytes()?.to_vec();
    let owner_pubkey = hex_to_32("owner_pubkey", &metadata.owner_pubkey)?;
    let db_id = hex_to_32("db_id", &metadata.db_id)?;
    patch_wasm_auth_bytes(&mut wasm, &owner_pubkey, &db_id)?;
    let expected_code_hash = sha256_hex(&wasm);
    if metadata.code_hash != expected_code_hash {
        return Err(CliError::msg(format!(
            "bootstrap metadata code hash {} does not match locally personalized bundled WASM {expected_code_hash}",
            metadata.code_hash
        )));
    }
    let info = db
        .program_info_raw()
        .context("reading Circle program info for bootstrap-owner")?;
    match program_owner(&info) {
        Some(owner) if owner == db.caller() => {}
        Some(owner) => {
            return Err(auth_error(format!(
                "Circle owner is {owner}; current wallet {} cannot bootstrap owner writes",
                db.caller()
            )));
        }
        None => {
            return Err(auth_error(
                "Circle program info did not expose an owner; refusing bootstrap-owner",
            ));
        }
    }
    let live_code_hash = info
        .get("code_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::msg("Circle program info missing code_hash"))?;
    if live_code_hash != expected_code_hash {
        return Err(CliError::msg(format!(
            "live program hash {live_code_hash} does not match locally personalized bundled WASM {expected_code_hash}"
        )));
    }
    Ok(BootstrapOwnerMode::FirstWrite(metadata))
}

fn is_empty_storage_cache_error(text: &str) -> bool {
    const ZERO_ROOT: &str = "0000000000000000000000000000000000000000000000000000000000000000";
    text.contains("missing storage cache") && text.contains(ZERO_ROOT)
}

fn add_bootstrap_owner_json(mut value: Value, mode: Option<&BootstrapOwnerMode>) -> Value {
    let Some(mode) = mode else {
        return value;
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("bootstrap_owner".to_string(), Value::Bool(true));
        let bootstrap = match mode {
            BootstrapOwnerMode::FirstWrite(metadata) => json!({
                "mode": "owner_first_write",
                "reason": "empty_storage_cache",
                "uri": metadata.uri,
                "owner": metadata.owner,
                "owner_pubkey": metadata.owner_pubkey,
                "db_id": metadata.db_id,
                "code_hash": metadata.code_hash,
            }),
            BootstrapOwnerMode::AlreadyBootstrapped(_) => json!({
                "mode": "normal_restore",
                "reason": "already_bootstrapped",
            }),
        };
        object.insert("bootstrap".to_string(), bootstrap);
    }
    value
}

pub(super) fn read_sql_file_arg(path: &Path) -> CliResult<String> {
    if path == Path::new("-") {
        return read_stdin_sql()?.ok_or_else(|| CliError::msg("stdin did not contain SQL"));
    }
    fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

pub(super) fn read_stdin_sql() -> CliResult<Option<String>> {
    if io::stdin().is_terminal() {
        return Ok(None);
    }
    let mut sql = String::new();
    io::stdin().read_to_string(&mut sql)?;
    if sql.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(sql))
    }
}

pub(super) struct SqlRunOptions<'a> {
    pub(super) mode: OutputMode,
    pub(super) headers: bool,
    pub(super) output: Option<&'a Path>,
    pub(super) access: AccessPolicy,
    pub(super) trace_rpc_json: Option<(&'a Path, RpcTraceMode)>,
    pub(super) write_ou: Option<&'a str>,
    pub(super) explorer_base: Option<&'a str>,
}

pub(super) fn run_one_sql_to<T: Transport>(
    db: &Database<T>,
    sql: &str,
    options: SqlRunOptions<'_>,
) -> CliResult<()> {
    let trimmed = sql.trim();
    if trimmed.starts_with('.') && !trimmed.contains('\n') {
        if options.trace_rpc_json.is_some() {
            return Err(CliError::msg(
                "--trace-rpc-json supports one read-only SQL statement, not dot commands",
            ));
        }
        if options.access.is_read_only() && write_dot_command(trimmed) {
            return Err(coded_error(
                "read_only",
                "read_only: dot command may write to the database",
            ));
        }
        run_dot_command(
            db.clone(),
            options.mode,
            options.headers,
            options.access,
            options.output,
            trimmed,
            options.write_ou,
            options.explorer_base,
        )?;
        return Ok(());
    }
    if looks_like_sql_script(sql) {
        if options.trace_rpc_json.is_some() {
            return Err(CliError::msg(
                "--trace-rpc-json supports one read-only SQL statement, not SQL scripts",
            ));
        }
        if options.access.is_read_only() {
            return Err(coded_error(
                "read_only",
                "read_only: multi-statement SQL scripts are not submitted in read-only mode",
            ));
        }
        return run_exec_script_to(
            db,
            sql,
            options.mode,
            options.output,
            options.write_ou,
            options.explorer_base,
        );
    }
    ensure_sql_text_fits(sql)?;
    let query_result = match options.trace_rpc_json {
        Some((path, mode)) => {
            let traced = db.with_transport(HttpTransport::with_trace_jsonl_mode(path, mode)?);
            traced.query(sql)
        }
        None => db.query(sql),
    };
    match query_result {
        Ok(result) => {
            if options.mode == OutputMode::Json {
                write_text(
                    options.output,
                    &format_json(&query_envelope(db, &result))?,
                )
            } else {
                write_text(
                    options.output,
                    &format_query_result(&result, options.mode, options.headers)?,
                )
            }
        }
        Err(error) if sqlite_requires_exec(&error) => {
            if options.trace_rpc_json.is_some() {
                return Err(CliError::msg("--trace-rpc-json is read-only; SQL would write"));
            }
            if options.access.is_read_only() {
                return Err(coded_error(
                    "read_only",
                    "read_only: SQL would write; remove --read-only to sign and submit it",
                ));
            }
            let write_ou = resolve_write_ou_for_network(
                options.write_ou,
                &db.target().network,
                db.network_pin(),
            )?;
            let result = with_explorer(
                db.execute_value_with_ou(sql, false, write_ou)?,
                db,
                options.explorer_base,
            );
            if options.mode == OutputMode::Json {
                write_text(
                    options.output,
                    &format_json(&write_envelope(db, result, None))?,
                )
            } else {
                write_text(options.output, &format_exec_result(&result))
            }
        }
        Err(error) => Err(error.into()),
    }
}

fn run_exec_script_to<T: Transport>(
    db: &Database<T>,
    sql: &str,
    mode: OutputMode,
    output: Option<&Path>,
    write_ou: Option<&str>,
    explorer_base: Option<&str>,
) -> CliResult<()> {
    let compiled = compile_sql_script(sql)?;
    let mut progress_events = Vec::new();
    let write_ou =
        resolve_write_ou_for_network(write_ou, &db.target().network, db.network_pin())?;
    let validated = if compiled.batches.len() > 1 {
        db.auth_info()
            .ok()
            .and_then(|auth| ValidatedOwnerAuth::from_live_auth(db, &auth).ok())
    } else {
        None
    };
    let exec_mode = match validated.as_ref() {
        Some(auth) => ScriptExecMode::ValidatedOwner(auth),
        None => ScriptExecMode::Normal { no_wait: false },
    };
    let mut execution = execute_compiled_plan(db, &compiled, exec_mode, write_ou, false, |p| {
        progress_events.push(p);
    })?
    .execution;
    for result in &mut execution.results {
        let raw = std::mem::take(result);
        *result = with_explorer(raw, db, explorer_base);
    }
    if mode == OutputMode::Json {
        write_text(
            output,
            &format_json(&script_envelope(
                "write_script",
                db,
                &compiled.summary,
                &execution,
                &progress_events,
            ))?,
        )
    } else {
        let mut rendered = String::new();
        for result in &execution.results {
            rendered.push_str(&format_exec_result(result));
        }
        rendered.push_str(&format!(
            "script: {} statements in {} batches\n",
            execution.statements, execution.batches
        ));
        write_text(output, &rendered)
    }
}

fn write_dot_command(command: &str) -> bool {
    matches!(
        command
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        ".read" | ".import"
    )
}

pub(super) fn with_explorer<T: Transport>(
    mut result: Value,
    db: &Database<T>,
    explorer_base: Option<&str>,
) -> Value {
    let Some(base) = explorer_base else {
        return result;
    };
    let Some(object) = result.as_object_mut() else {
        return result;
    };
    object.insert(
        "circle_url".to_string(),
        Value::String(format!("{base}/address.html?addr={}", db.target().circle)),
    );
    if let Some(tx_hash) = object.get("tx_hash").and_then(Value::as_str).map(str::to_string) {
        object.insert(
            "tx_url".to_string(),
            Value::String(format!("{base}/tx.html?hash={tx_hash}")),
        );
    }
    result
}

fn format_progress(progress: &SqlBatchProgress) -> String {
    format!(
        "batch {}/{} statements {}..{} ({} statements, {} bytes)",
        progress.batch_index,
        progress.total_batches,
        progress.start_statement,
        progress.end_statement,
        progress.statements,
        progress.bytes
    )
}

fn query_envelope<T: Transport>(db: &Database<T>, result: &QueryResult) -> Value {
    let raw = result.to_json_value();
    json!({
        "ok": true,
        "type": "query",
        "schema": CLI_SCHEMA,
        "database": database_identity(db),
        "columns": raw["columns"],
        "rows": raw["rows"],
        "row_count": result.len(),
        "result": raw,
    })
}

pub(super) fn write_envelope<T: Transport>(
    db: &Database<T>,
    result: Value,
    statements: Option<usize>,
) -> Value {
    let summary = write_result_summary(&result);
    let ok = summary.get("status").and_then(Value::as_str) != Some("rejected");
    json!({
        "ok": ok,
        "type": "write",
        "schema": CLI_SCHEMA,
        "database": database_identity(db),
        "status": summary["status"].clone(),
        "tx_hash": summary["tx_hash"].clone(),
        "nonce": summary["nonce"].clone(),
        "ou": summary["ou"].clone(),
        "statements": statements,
        "cost": summary["cost"].clone(),
        "receipt": result.get("receipt").cloned().unwrap_or(Value::Null),
        "result": result,
    })
}

fn restore_summary_envelope<T: Transport>(
    db: &Database<T>,
    plan: &SqlScriptPlan,
    execution: &SqlScriptExecution,
) -> Value {
    let mut confirmed = 0usize;
    let mut submitted = 0usize;
    let mut failed = Vec::new();
    let mut first_tx_hash = Value::Null;
    let mut last_tx_hash = Value::Null;
    let mut first_tx_url = Value::Null;
    let mut last_tx_url = Value::Null;
    for (idx, raw) in execution.results.iter().enumerate() {
        let summary = write_result_summary(raw);
        match summary.get("status").and_then(Value::as_str) {
            Some("confirmed") => confirmed += 1,
            Some("submitted") => submitted += 1,
            Some("rejected") => failed.push(summary.clone()),
            _ => {}
        }
        if idx == 0 {
            first_tx_hash = summary["tx_hash"].clone();
            first_tx_url = summary["tx_url"].clone();
        }
        last_tx_hash = summary["tx_hash"].clone();
        last_tx_url = summary["tx_url"].clone();
    }
    json!({
        "ok": failed.is_empty(),
        "type": "restore",
        "schema": CLI_SCHEMA,
        "summary": true,
        "database": database_identity(db),
        "plan": script_plan_json(plan),
        "statements": execution.statements,
        "batches": execution.batches,
        "writes": {
            "total": execution.results.len(),
            "confirmed": confirmed,
            "submitted": submitted,
            "rejected": failed.len(),
            "first_tx_hash": first_tx_hash,
            "last_tx_hash": last_tx_hash,
            "first_tx_url": first_tx_url,
            "last_tx_url": last_tx_url,
            "failed": failed,
        }
    })
}

fn script_envelope<T: Transport>(
    envelope_type: &str,
    db: &Database<T>,
    plan: &SqlScriptPlan,
    execution: &SqlScriptExecution,
    progress: &[SqlBatchProgress],
) -> Value {
    json!({
        "ok": true,
        "type": envelope_type,
        "schema": CLI_SCHEMA,
        "database": database_identity(db),
        "plan": script_plan_json(plan),
        "statements": execution.statements,
        "batches": execution.batches,
        "progress": progress.iter().map(|p| json!({
            "batch_index": p.batch_index,
            "total_batches": p.total_batches,
            "start_statement": p.start_statement,
            "end_statement": p.end_statement,
            "statements": p.statements,
            "bytes": p.bytes,
        })).collect::<Vec<_>>(),
        "writes": execution.results.iter().map(write_result_summary).collect::<Vec<_>>(),
    })
}

pub(super) fn write_result_summary(result: &Value) -> Value {
    let receipt = result.get("receipt");
    let status = match receipt.and_then(receipt_success_status) {
        Some(true) => "confirmed",
        Some(false) => "rejected",
        None => result
            .pointer("/result/status")
            .and_then(Value::as_str)
            .unwrap_or("submitted"),
    };
    json!({
        "status": status,
        "tx_hash": result.get("tx_hash").cloned().unwrap_or(Value::Null),
        "tx_url": result.get("tx_url").cloned().unwrap_or(Value::Null),
        "circle_url": result.get("circle_url").cloned().unwrap_or(Value::Null),
        "nonce": result.get("nonce").cloned().unwrap_or(Value::Null),
        "ou": result.get("ou").cloned().unwrap_or(Value::Null),
        "cost": {
            "ou": result.pointer("/result/ou_cost").cloned().unwrap_or(Value::Null),
            "effort": receipt.and_then(|r| r.get("effort")).cloned().unwrap_or(Value::Null),
        }
    })
}

pub(super) fn script_plan_json(plan: &SqlScriptPlan) -> Value {
    json!({
        "source_bytes": plan.source_bytes,
        "total_statements": plan.total_statements,
        "executable_statements": plan.executable_statements,
        "skipped_statements": plan.skipped_statements,
        "batches": plan.batches,
        "max_statement_bytes": plan.max_statement_bytes,
        "max_payload_bytes": plan.max_payload_bytes,
        "max_sql_bytes": MAX_SQL_TEXT_BYTES,
        "batch_target_bytes": SQL_BATCH_TARGET_BYTES,
        "batch_max_statements": SQL_BATCH_MAX_STATEMENTS,
    })
}

fn script_plan_warnings(plan: &SqlScriptPlan) -> Vec<String> {
    let mut warnings = Vec::new();
    if plan.skipped_statements > 0 {
        warnings.push(format!(
            "{} SQLite dump wrapper statements will be skipped",
            plan.skipped_statements
        ));
    }
    if plan.batches > 1 {
        warnings.push("multi-batch restore can partially apply; make SQL idempotent".to_string());
    }
    warnings
}

pub(super) fn database_identity<T: Transport>(db: &Database<T>) -> Value {
    let target = db.target();
    json!({
        "uri": canonical_database_uri(target),
        "raw": &target.raw,
        "network": &target.network,
        "circle": &target.circle,
        "rpc": redact_rpc_url(&target.rpc),
        "wallet": db.caller(),
        "read_mode": target.read_mode.as_str(),
    })
}

pub(super) fn canonical_database_uri(target: &Target) -> String {
    format!("oct://{}/{}", target.network, target.circle)
}

pub(super) fn format_schema_query_result(result: &QueryResult) -> CliResult<String> {
    let sql_idx = result
        .columns()
        .iter()
        .position(|col| col == "sql")
        .ok_or_else(|| CliError::msg("schema result missing sql column"))?;
    let mut out = String::new();
    for row in result.rows() {
        let Some(cell) = row.value(sql_idx) else {
            continue;
        };
        let rendered = sql_value_to_string(cell);
        let sql = rendered.trim();
        if sql.is_empty() {
            continue;
        }
        out.push_str(sql);
        if !sql.ends_with(';') {
            out.push(';');
        }
        out.push('\n');
    }
    Ok(out)
}

fn sqlite_requires_exec(error: &Error) -> bool {
    error.kind() == ErrorKind::Rpc && error.code() == Some("sqlite_readonly_required")
}
