use super::args::{NewArgs, TargetArgs, UpgradeArgs};
use super::context::{CliContext, non_empty_env, non_empty_secret_env};
use super::error::{CliError, CliResult, ResultExt, auth_error, auth_info_error, target_error, wallet_error};
use super::inspect::{
    DatabaseObservation, ObserveOptions, match_historical_wasm, observe_database, program_owner,
    reject_encrypted_oct_wallet, smoke_table_name, canonical_existing_wallet_path,
};
use super::output::{print_json, value_to_string};
use super::portability::{
    ScriptExecMode, SqlScriptExecution, backup_database_with_storage, compile_sql_script,
    execute_compiled_plan, run_local_sqlite_integrity,
};
use super::sql::{
    canonical_database_uri, database_identity, read_sql_file_arg, read_stdin_sql, script_plan_json,
    with_explorer, write_envelope, write_result_summary,
};
use super::sqlite3_adapter::{HostSqlite3Status, probe_sqlite3_safe_mode};
use super::{
    CLI_SCHEMA, DB_ID_PLACEHOLDER, DEFAULT_WASM_REL, EXPECTED_WASM_BYTES, EXPECTED_WASM_SHA256,
    MAX_DB_FILE_BYTES, MAX_DB_PAGES, OWNER_PUBKEY_PLACEHOLDER, SQLITE_VERSION,
    UPGRADE_BUNDLE_SCHEMA, compute_required_code_deploy_ou, default_write_ou_for_pin,
    embedded_wasm_bytes, format_ou_as_oct, now_timestamp, print_field, prompt_yes_no,
    resolve_code_deploy_ou, resolve_shell_deploy_ou, resolve_target,
    resolve_verify_write_ou_for_network, resolve_write_ou_for_network, sha256_hex,
};
use crate::{
    client::{
        AuthInfo, Config, Database, DatabaseMetadata, Error, ErrorKind, NetworkClient, Ou,
        Transport, config_path, load_config,
        raw::{discover_wallet_path, wallet_file_material},
        redact_rpc_url, verify_owner_authority, write_config,
    },
    crypto::Sha256Hasher,
    protocol::{
        base58,
        budget::MAINNET_DEPLOY_MINIMUM_CAP_OU,
        target::ReadMode,
        tx::{NetworkPin, Tx},
        upgrade_guard::{
            RollbackGuardInput, RollbackGuardResult, RollbackIdentityError,
            evaluate_rollback_guard_policy, rollback_permitted,
        },
    },
};
use base64::{Engine as _, engine::general_purpose};
use serde_json::{Map, Value, json};
use std::env;
use std::fs;
use std::io::{self, IsTerminal};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub(super) struct AuthPatch {
    pub(super) owner_pubkey_hex: String,
    pub(super) db_id_hex: String,
    pub(super) owner_pubkey_offset: usize,
    pub(super) db_id_offset: usize,
}

struct ProgramUpdateOutcome {
    submitted: Value,
    tx_hash: Option<String>,
    confirmation: Option<Value>,
    program_info: Value,
}

struct CreatedCircle {
    circle: String,
    owner: String,
    code_hash: String,
    code_bytes: usize,
    auth_patch: AuthPatch,
    tx_hash: Option<String>,
    confirmation: Option<Value>,
    program_install_tx_hash: Option<String>,
    program_install_confirmation: Option<Value>,
    installed_program_info: Option<Value>,
    two_step_sealed: bool,
}

struct UpgradeSnapshot {
    program_info: Value,
    storage: Value,
    auth: AuthInfo,
    sqlite_version: Option<String>,
    sqlite_version_error: Option<String>,
    code_hash: String,
    code_bytes: Option<u64>,
    storage_generation: Option<u64>,
    owner_sequence: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpgradeSnapshotMode {
    PreUpgrade,
    GuardOnly,
    StrictPostUpgrade,
    PostRollback,
}

struct PreparedUpgradeWasm {
    source: String,
    bytes: Vec<u8>,
    hash: String,
    patch: AuthPatch,
}

struct RecoveredWasm {
    bytes: Vec<u8>,
    hash: String,
    source: String,
    tx_hash: Option<String>,
}

struct UpgradeBundlePaths {
    bundle_dir: PathBuf,
    backup: PathBuf,
    previous_wasm: PathBuf,
    manifest: PathBuf,
}

// ---------------------------------------------------------------------------
// Single unified Circle WASM installation primitive
// ---------------------------------------------------------------------------

fn install_circle_program<T: Transport>(
    db: &Database<T>,
    wasm: &[u8],
    ou: Ou,
    expected_hash: &str,
) -> CliResult<ProgramUpdateOutcome> {
    let message = serde_json::to_string(&json!({
        "code_b64": general_purpose::STANDARD.encode(wasm),
    }))?;
    let tx = Tx::unsigned(
        db.caller(),
        &db.target().circle,
        db.next_nonce()?,
        ou.as_decimal_string(),
        now_timestamp(),
        "circle_program_update",
    )?
    .with_message(message)
    .with_public_key(db.public_key_b64()?);
    let submitted = db.submit_tx_raw(tx, true)?;
    let tx_hash = submitted
        .get("tx_hash")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            CliError::msg(
                "circle_program_update submission succeeded without returning tx_hash; refusing to assume installation",
            )
        })?;
    let confirmation = Some(redact_code_payload(db.wait_for_transaction_raw(&tx_hash)?));
    let program_info = wait_for_program_info(db, expected_hash)?;
    Ok(ProgramUpdateOutcome {
        submitted,
        tx_hash: Some(tx_hash),
        confirmation,
        program_info,
    })
}

fn wait_for_program_info<T: Transport>(db: &Database<T>, expected_hash: &str) -> CliResult<Value> {
    wait_for_program_info_with_delay(db, expected_hash, 30, std::time::Duration::from_secs(2))
}

fn wait_for_program_info_with_delay<T: Transport>(
    db: &Database<T>,
    expected_hash: &str,
    max_attempts: usize,
    delay: std::time::Duration,
) -> CliResult<Value> {
    let mut last_observed_hash: Option<String> = None;
    for attempt in 0..max_attempts {
        if let Ok(info) = db.program_info_raw() {
            let hash = info
                .get("code_hash")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if hash == expected_hash {
                return Ok(info);
            }
            last_observed_hash = Some(hash.to_string());
        }
        if attempt + 1 < max_attempts && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    match last_observed_hash {
        Some(observed) => Err(CliError::msg(format!(
            "timed out waiting for deployed code hash {expected_hash}; last observed code hash was '{observed}'"
        ))),
        None => Err(CliError::msg("timed out waiting for deployed program info")),
    }
}

// ---------------------------------------------------------------------------
// `octra-sqlite new` and `octra-sqlite new --resume URI`
// ---------------------------------------------------------------------------

pub(super) fn cmd_new<T: Transport + Clone>(ctx: &CliContext<T>, args: NewArgs) -> CliResult<()> {
    if let Some(resume_uri) = args.resume.clone() {
        return cmd_new_resume(ctx, args, &resume_uri);
    }

    let name = args.name.as_deref().ok_or_else(|| {
        CliError::coded(
            "invalid_arguments",
            "database name is required: `octra-sqlite new NAME [SQL...]` (or `--resume URI`)",
        )
    })?;

    let config = load_config()?;
    ensure_new_database_name_available(&args, &config, name)?;
    ensure_wallet_for_database_creation(&args, &config)?;
    let init_sql = collect_initializer_sql(&args)?;
    if args.no_wait && !init_sql.is_empty() {
        return Err(CliError::msg(
            "--no-wait cannot be combined with initializer SQL; wait for Circle creation or run SQL after creation",
        ));
    }
    let network = args
        .network
        .clone()
        .or_else(|| config.network.clone())
        .ok_or_else(|| CliError::msg("network is required; pass --network or run `octra-sqlite config --network devnet`"))?;
    let control_args = TargetArgs {
        target: None,
        wallet: args.wallet.clone(),
        rpc: args.rpc.clone(),
        caller: args.caller.clone(),
    };
    let network_client = ctx.open_network(&control_args, &network)?;
    let pin = network_client.require_network_pin()?;
    let initializer_write_ou = if args.ou.is_some() || !init_sql.is_empty() {
        Some(resolve_write_ou_for_network(
            args.ou.as_deref(),
            &network,
            Some(pin),
        )?)
    } else {
        None
    };

    let read_mode = args.read_mode;
    let two_step_sealed = uses_two_step_sealed_create(pin, read_mode);
    if two_step_sealed && args.no_wait {
        return Err(CliError::msg(
            "--no-wait cannot be used with mainnet sealed database creation because the sealed Circle must confirm before WASM installation",
        ));
    }

    let shell_ou = if two_step_sealed {
        let shell_min = network_client
            .recommended_fee_for_policy("deploy_circle")?
            .and_then(|q| q.minimum);
        Some(resolve_shell_deploy_ou(pin, shell_min)?)
    } else {
        None
    };
    let deploy_fee_op = if two_step_sealed {
        "circle_program_update"
    } else {
        "deploy_circle"
    };
    let fee_minimum = network_client
        .recommended_fee_for_policy(deploy_fee_op)?
        .and_then(|q| q.minimum);

    let can_prompt_spend = !args.yes && !args.json && io::stdin().is_terminal();
    let planned_create_ou = compute_required_code_deploy_ou(pin, EXPECTED_WASM_BYTES, fee_minimum)?;
    let planned_total_ou = shell_ou
        .map_or(0, Ou::get)
        .saturating_add(planned_create_ou.get());
    let mut explicit_spend_confirmed = false;
    if can_prompt_spend
        && args.create_ou.is_none()
        && pin.is_mainnet()
        && planned_total_ou > MAINNET_DEPLOY_MINIMUM_CAP_OU
    {
        let prompt = if let Some(shell) = shell_ou {
            format!(
                "create sealed database on MAINNET for {} ({} shell + {} install)?",
                format_ou_as_oct(planned_total_ou),
                format_ou_as_oct(shell.get()),
                format_ou_as_oct(planned_create_ou.get()),
            )
        } else {
            format!(
                "create database on MAINNET for {}?",
                format_ou_as_oct(planned_create_ou.get())
            )
        };
        if !prompt_yes_no(&prompt, false)? {
            return Err(CliError::msg("cancelled"));
        }
        explicit_spend_confirmed = true;
    }

    if pin.is_mainnet()
        && args.create_ou.is_none()
        && planned_total_ou > MAINNET_DEPLOY_MINIMUM_CAP_OU
        && !explicit_spend_confirmed
    {
        return Err(super::error::coded_error(
            "budget_error",
            format!(
                "mainnet database creation requires {} total OU ({}); pass --create-ou {} explicitly to authorize this spend",
                planned_total_ou,
                format_ou_as_oct(planned_total_ou),
                planned_create_ou.get(),
            ),
        ));
    }

    let create_ou = resolve_code_deploy_ou(
        args.create_ou.as_deref(),
        "--create-ou",
        pin,
        &network,
        EXPECTED_WASM_BYTES,
        fee_minimum,
        explicit_spend_confirmed,
    )?;

    if !args.json {
        print_field("network", &network);
        print_field("rpc", redact_rpc_url(network_client.rpc()));
        if let Some(shell) = shell_ou {
            let total = shell.get().saturating_add(create_ou.get());
            print_field(
                "budget",
                format!(
                    "2-step sealed: {} shell + {} install = {}",
                    format_ou_as_oct(shell.get()),
                    format_ou_as_oct(create_ou.get()),
                    format_ou_as_oct(total),
                ),
            );
        } else {
            print_field(
                "budget",
                format!("{create_ou} OU ({})", format_ou_as_oct(create_ou.get())),
            );
        }
        if !init_sql.is_empty() {
            let write_ou =
                initializer_write_ou.unwrap_or_else(|| default_write_ou_for_pin(Some(pin)));
            print_field(
                "initializer budget",
                format!("{write_ou} OU ({})", format_ou_as_oct(write_ou.get())),
            );
        }
    }

    let created = create_circle(
        &network_client,
        args.no_wait,
        &network,
        read_mode,
        shell_ou,
        create_ou,
    )?;
    let target_uri = format!("oct://{network}/{}", created.circle);
    let mut default_database = false;
    if !args.no_name {
        default_database = save_new_database_name(&args, &target_uri, &created).map_err(|err| {
            circle_recovery_error(
                "save_database_name",
                &network,
                &created.circle,
                created.tx_hash.as_deref(),
                false,
                None,
                err,
            )
        })?;
    }

    // Reuse the creation session directly with known read_mode + freshly bound db_id
    // instead of reloading config and reconstructing sessions twice.
    let circle_db = network_client.open_circle_database(
        created.circle.clone(),
        read_mode,
        Some(created.auth_patch.db_id_hex.clone()),
    );
    let explorer_base = ctx.explorer_base(&network);

    let mut initializer_results = Vec::new();
    let mut initializer_plans = Vec::new();
    if !init_sql.is_empty() {
        let write_ou = initializer_write_ou
            .ok_or_else(|| CliError::msg("initializer write OU was not resolved"))?;
        for sql in &init_sql {
            let compiled = compile_sql_script(sql)?;
            initializer_plans.push(script_plan_json(&compiled.summary));
            let mut execution = execute_compiled_plan(
                &circle_db,
                &compiled,
                ScriptExecMode::Normal { no_wait: false },
                write_ou,
                false,
                |_| {},
            )
            .with_context(|| {
                format!(
                    "initializer failed after Circle creation ({target_uri}); inspect before retrying"
                )
            })?
            .execution;
            for result in &mut execution.results {
                let raw = std::mem::take(result);
                *result = with_explorer(raw, &circle_db, explorer_base.as_deref());
            }
            if !args.json {
                print_field("initializer", format!("{} statements", execution.statements));
            }
            initializer_results.push(execution);
        }
    }

    let readiness = if args.no_wait {
        json!({ "checked": false, "reason": "no_wait" })
    } else {
        // Seed adjacent verified program_info when no initializer ran to save 1 RPC.
        let seeded_info = if init_sql.is_empty() {
            created.installed_program_info.clone()
        } else {
            None
        };
        observation_readiness_json(&observe_database(
            &circle_db,
            ObserveOptions {
                seeded_program_info: seeded_info,
                extended_verify: false,
                skip_sqlite_version: false,
            },
        ))
    };

    let manifest_value = build_new_manifest(
        &args,
        name,
        &target_uri,
        &network,
        &created,
        network_client.caller(),
        network_client.rpc(),
        explorer_base.as_deref(),
        &init_sql,
        &initializer_plans,
        &initializer_results,
        readiness,
    );
    let manifest_path = if let Some(path) = &args.manifest {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        replace_private_json(path, &manifest_value)?;
        Some(path.clone())
    } else {
        None
    };

    if args.json {
        let mut envelope = manifest_value;
        if let Some(object) = envelope.as_object_mut() {
            object.insert("ok".to_string(), Value::Bool(true));
            object.insert("type".to_string(), Value::String("new".to_string()));
            object.insert("schema".to_string(), Value::String(CLI_SCHEMA.to_string()));
            if let Some(path) = &manifest_path {
                object.insert(
                    "manifest_path".to_string(),
                    Value::String(path.display().to_string()),
                );
            }
        }
        return print_json(&envelope);
    }

    let followup = if args.no_name { target_uri.as_str() } else { name };
    print_field("created", if args.no_name { "(not saved)" } else { name });
    print_field("uri", &target_uri);
    print_field("read_mode", read_mode.as_str());
    print_field("default", if default_database { "yes" } else { "no" });
    if let Some(path) = manifest_path {
        print_field("manifest", path.display().to_string());
    }
    if let Some(hash) = &created.tx_hash {
        print_field("tx", hash);
    }
    if let Some(hash) = &created.program_install_tx_hash {
        print_field("install_tx", hash);
    }
    print_field("next", format!("octra-sqlite {followup} \".tables\""));
    Ok(())
}

/// Complete WASM installation onto an existing owned empty sealed Circle shell
/// without ever creating a second Circle.
fn cmd_new_resume<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: NewArgs,
    resume_uri: &str,
) -> CliResult<()> {
    if !resume_uri.starts_with("oct://") {
        return Err(target_error(
            "`new --resume` requires an explicit oct://NETWORK/CIRCLE_ID URI",
        ));
    }
    if args.no_wait {
        return Err(CliError::msg(
            "`new --resume` requires confirmation; omit --no-wait",
        ));
    }
    if args.file.is_some() || !args.sql_args.is_empty() {
        return Err(CliError::msg(
            "`new --resume` only installs the bundled WASM; run SQL after resume succeeds",
        ));
    }
    let explicit_ou = match (&args.create_ou, &args.ou) {
        (Some(a), Some(b)) if a != b => {
            return Err(CliError::coded(
                "invalid_arguments",
                "conflicting --create-ou and --ou values on `new --resume`",
            ));
        }
        (Some(a), _) => Some(a.as_str()),
        (None, Some(b)) => Some(b.as_str()),
        (None, None) => None,
    };

    let target_args = TargetArgs {
        target: Some(resume_uri.to_string()),
        wallet: args.wallet.clone(),
        rpc: args.rpc.clone(),
        caller: args.caller.clone(),
    };
    let db = ctx.open_database(&target_args)?;
    let info = db
        .program_info_raw()
        .context("reading Circle program info before resuming WASM installation")?;
    match program_owner(&info) {
        Some(owner) if owner == db.caller() => {}
        Some(owner) => {
            return Err(auth_error(format!(
                "Circle owner is {owner}; current wallet {} cannot resume WASM installation",
                db.caller()
            )));
        }
        None => {
            return Err(auth_error(
                "Circle program info did not expose an owner; refusing `new --resume`",
            ));
        }
    }
    ensure_circle_empty_for_resume(
        &db.target().circle,
        &canonical_database_uri(db.target()),
        &info,
    )?;

    let mut wasm = embedded_wasm_bytes()?.to_vec();
    let owner_pubkey = db.intent_public_key()?;
    let auth_patch =
        patch_wasm_auth_for_owner_key(&mut wasm, &db.target().network, db.caller(), &owner_pubkey)?;
    let code_hash = sha256_hex(&wasm);

    let pin = db.require_network_pin()?;
    let fee_minimum = db
        .recommended_fee_for_policy("circle_program_update")?
        .and_then(|q| q.minimum);
    let planned_ou = compute_required_code_deploy_ou(pin, wasm.len(), fee_minimum)?;
    let mut explicit_spend_confirmed = false;
    if !args.yes
        && !args.json
        && explicit_ou.is_none()
        && io::stdin().is_terminal()
        && pin.is_mainnet()
        && planned_ou.get() > MAINNET_DEPLOY_MINIMUM_CAP_OU
    {
        let prompt = format!(
            "install WASM onto {} on MAINNET for {}?",
            canonical_database_uri(db.target()),
            format_ou_as_oct(planned_ou.get()),
        );
        if !prompt_yes_no(&prompt, false)? {
            return Err(CliError::msg("cancelled"));
        }
        explicit_spend_confirmed = true;
    }

    let install_ou = resolve_code_deploy_ou(
        explicit_ou,
        "--create-ou",
        pin,
        &db.target().network,
        wasm.len(),
        fee_minimum,
        explicit_spend_confirmed,
    )?;

    let outcome = install_circle_program(&db, &wasm, install_ou, &code_hash)?;
    let saved = save_database_metadata(
        &db,
        Some(&outcome.program_info),
        &auth_patch.owner_pubkey_hex,
        &auth_patch.db_id_hex,
        &code_hash,
        wasm.len(),
        outcome.tx_hash.clone(),
    )?;

    if args.json {
        return print_json(&json!({
            "ok": true,
            "type": "new_resume",
            "schema": CLI_SCHEMA,
            "database": database_identity(&db),
            "code_bytes": wasm.len(),
            "code_hash": code_hash,
            "tx_hash": outcome.tx_hash,
            "auth_patch": {
                "owner_pubkey": auth_patch.owner_pubkey_hex,
                "db_id": auth_patch.db_id_hex,
                "owner_pubkey_offset": auth_patch.owner_pubkey_offset,
                "db_id_offset": auth_patch.db_id_offset,
            },
            "confirmation": outcome.confirmation,
            "program_info": outcome.program_info,
            "metadata_saved": saved,
        }));
    }
    print_field("resumed", canonical_database_uri(db.target()));
    print_field("code_hash", &code_hash);
    if let Some(hash) = &outcome.tx_hash {
        print_field("tx", hash);
    }
    Ok(())
}

pub(super) fn uses_two_step_sealed_create(pin: &NetworkPin, read_mode: ReadMode) -> bool {
    pin.is_mainnet() && read_mode != ReadMode::Public
}

fn create_circle<T: Transport>(
    network_client: &NetworkClient<T>,
    no_wait: bool,
    network: &str,
    read_mode: ReadMode,
    shell_ou: Option<Ou>,
    program_ou: Ou,
) -> CliResult<CreatedCircle> {
    let pin = network_client.require_network_pin()?;
    let two_step_sealed = uses_two_step_sealed_create(pin, read_mode);
    let mut wasm = embedded_wasm_bytes()?.to_vec();
    let auth_patch = patch_wasm_auth_for_owner_key(
        &mut wasm,
        network,
        network_client.caller(),
        &network_client.intent_public_key(),
    )?;
    let code_hash = sha256_hex(&wasm);

    if two_step_sealed {
        let shell_ou = shell_ou.ok_or_else(|| {
            CliError::msg("internal error: two-step sealed provisioning requires shell OU")
        })?;
        // Single combined balance + pending-nonce RPC BEFORE spending shell fee.
        let account = network_client.account_snapshot().map_err(|err| {
            err.with_context(
                "cannot verify wallet balance and nonce before submitting 2-step sealed Circle shell",
            )
        })?;
        let balance_raw = account.balance_raw;
        let total_needed = u128::from(shell_ou.get()) + u128::from(program_ou.get());
        if balance_raw < total_needed {
            let total_u64 = u64::try_from(total_needed).unwrap_or(u64::MAX);
            let bal_u64 = u64::try_from(balance_raw).unwrap_or(u64::MAX);
            return Err(Error::with_code_and_details(
                ErrorKind::Budget,
                "insufficient_balance",
                format!(
                    "wallet balance {} ({balance_raw} raw) is below required 2-step sealed provisioning total {} ({} shell + {} WASM install); refusing to create an empty shell Circle",
                    format_ou_as_oct(bal_u64),
                    format_ou_as_oct(total_u64),
                    format_ou_as_oct(shell_ou.get()),
                    format_ou_as_oct(program_ou.get()),
                ),
                [
                    ("balance_raw", json!(balance_raw.to_string())),
                    ("shell_ou", json!(shell_ou.get())),
                    ("program_install_ou", json!(program_ou.get())),
                    ("total_required_ou", json!(total_needed.to_string())),
                    ("next", Value::String("fund_wallet".to_string())),
                ],
            )
            .into());
        }
        let shell_payload = circle_deploy_payload_json(None, read_mode)?;
        let circle = circle_id_of_deploy(
            network_client.caller(),
            account.next_nonce as u64,
            &shell_payload,
        );
        let shell_tx = Tx::unsigned(
            network_client.caller(),
            &circle,
            account.next_nonce,
            shell_ou.as_decimal_string(),
            now_timestamp(),
            "deploy_circle",
        )?
        .with_message(shell_payload)
        .with_public_key(network_client.public_key_b64());
        let shell_res = network_client.submit_tx(shell_tx).map_err(|e| {
            let hash = extract_tx_hash_from_error(&e);
            circle_recovery_error(
                "submit_shell",
                network,
                &circle,
                hash.as_deref(),
                true,
                Some(program_ou),
                e.into(),
            )
        })?;
        let tx_hash = shell_res
            .get("tx_hash")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                circle_recovery_error(
                    "submit_shell",
                    network,
                    &circle,
                    None,
                    true,
                    Some(program_ou),
                    CliError::msg(
                        "sealed Circle shell submission succeeded without returning tx_hash; refusing to install WASM onto unconfirmed Circle",
                    ),
                )
            })?;
        let raw_confirmation = network_client.wait_for_transaction(&tx_hash).map_err(|e| {
            circle_recovery_error(
                "wait_shell_confirmation",
                network,
                &circle,
                Some(&tx_hash),
                true,
                Some(program_ou),
                e.into(),
            )
        })?;
        verify_deploy_confirmation_circle(&raw_confirmation, &circle).map_err(|e| {
            circle_recovery_error(
                "verify_shell_circle",
                network,
                &circle,
                Some(&tx_hash),
                true,
                Some(program_ou),
                e,
            )
        })?;
        let confirmation = Some(redact_code_payload(raw_confirmation));

        let circle_db = network_client.open_circle_database(
            circle.clone(),
            read_mode,
            Some(auth_patch.db_id_hex.clone()),
        );
        let outcome = install_sealed_with_recovery(
            &circle_db,
            network,
            &circle,
            &tx_hash,
            &wasm,
            &code_hash,
            &auth_patch,
            program_ou,
        )?;
        return Ok(CreatedCircle {
            circle,
            owner: network_client.caller().to_string(),
            code_hash,
            code_bytes: wasm.len(),
            auth_patch,
            tx_hash: Some(tx_hash),
            confirmation,
            program_install_tx_hash: outcome.tx_hash,
            program_install_confirmation: outcome.confirmation,
            installed_program_info: Some(outcome.program_info),
            two_step_sealed: true,
        });
    }

    let code_b64 = general_purpose::STANDARD.encode(&wasm);
    let payload_json = circle_deploy_payload_json(Some(&code_b64), read_mode)?;
    let nonce = network_client.next_nonce()?;
    let circle = circle_id_of_deploy(network_client.caller(), nonce as u64, &payload_json);
    let tx = Tx::unsigned(
        network_client.caller(),
        &circle,
        nonce,
        program_ou.as_decimal_string(),
        now_timestamp(),
        "deploy_circle",
    )?
    .with_message(payload_json)
    .with_public_key(network_client.public_key_b64());
    let result = network_client.submit_tx(tx).map_err(|e| {
        let hash = extract_tx_hash_from_error(&e);
        circle_recovery_error(
            "submit_create",
            network,
            &circle,
            hash.as_deref(),
            false,
            None,
            e.into(),
        )
    })?;
    let tx_hash = result
        .get("tx_hash")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
        .map(str::to_string);
    let confirmation = if no_wait {
        None
    } else if let Some(hash) = tx_hash.as_deref() {
        let raw_confirmation = network_client.wait_for_transaction(hash).map_err(|e| {
            circle_recovery_error(
                "wait_create_confirmation",
                network,
                &circle,
                Some(hash),
                false,
                None,
                e.into(),
            )
        })?;
        verify_deploy_confirmation_circle(&raw_confirmation, &circle).map_err(|e| {
            circle_recovery_error(
                "verify_create_circle",
                network,
                &circle,
                Some(hash),
                false,
                None,
                e,
            )
        })?;
        Some(redact_code_payload(raw_confirmation))
    } else {
        return Err(circle_recovery_error(
            "submit_create",
            network,
            &circle,
            None,
            false,
            None,
            CliError::msg("deploy_circle submission succeeded without returning tx_hash"),
        ));
    };
    let installed_program_info = if no_wait {
        None
    } else {
        let circle_db = network_client.open_circle_database(
            circle.clone(),
            read_mode,
            Some(auth_patch.db_id_hex.clone()),
        );
        Some(wait_for_program_info(&circle_db, &code_hash).map_err(|e| {
            circle_recovery_error(
                "wait_program_info",
                network,
                &circle,
                tx_hash.as_deref(),
                false,
                None,
                e,
            )
        })?)
    };
    Ok(CreatedCircle {
        circle,
        owner: network_client.caller().to_string(),
        code_hash,
        code_bytes: wasm.len(),
        auth_patch,
        tx_hash,
        confirmation,
        program_install_tx_hash: None,
        program_install_confirmation: None,
        installed_program_info,
        two_step_sealed: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn install_sealed_with_recovery<T: Transport>(
    circle_db: &Database<T>,
    network: &str,
    circle: &str,
    shell_tx_hash: &str,
    wasm: &[u8],
    code_hash: &str,
    auth_patch: &AuthPatch,
    program_ou: Ou,
) -> CliResult<ProgramUpdateOutcome> {
    let recovery_err = |stage: &str, install_tx_hash: Option<&str>, cause: CliError| -> CliError {
        let target_uri = format!("oct://{network}/{circle}");
        let submitted_or_indeterminate = install_tx_hash.is_some() || stage == "submit_install";
        let recovery_command = match install_tx_hash {
            Some(hash) => format!(
                "octra-sqlite receipt {hash} {target_uri} --json (then octra-sqlite status {target_uri} --json)"
            ),
            None if stage == "submit_install" => format!(
                "octra-sqlite status {target_uri} --json (reconcile first; only if no program is installed, run: octra-sqlite new --resume {target_uri} --create-ou {})",
                program_ou.get()
            ),
            None => format!(
                "octra-sqlite new --resume {target_uri} --create-ou {}",
                program_ou.get()
            ),
        };
        let mut details = vec![
            ("circle", Value::String(circle.to_string())),
            ("database_uri", Value::String(target_uri.clone())),
            ("network", Value::String(network.to_string())),
            ("owner", Value::String(circle_db.caller().to_string())),
            ("shell_tx_hash", Value::String(shell_tx_hash.to_string())),
            ("stage", Value::String(stage.to_string())),
            ("expected_code_hash", Value::String(code_hash.to_string())),
            (
                "owner_pubkey",
                Value::String(auth_patch.owner_pubkey_hex.clone()),
            ),
            ("db_id", Value::String(auth_patch.db_id_hex.clone())),
            ("recovery_command", Value::String(recovery_command.clone())),
            (
                "next",
                Value::String(
                    if submitted_or_indeterminate {
                        "inspect_status"
                    } else {
                        "resume_program_install"
                    }
                    .to_string(),
                ),
            ),
        ];
        if let Some(hash) = install_tx_hash {
            details.push(("program_install_tx_hash", Value::String(hash.to_string())));
        }
        Error::with_code_and_details(
            ErrorKind::Rpc,
            "sealed_program_install_incomplete",
            format!(
                "sealed Circle shell {target_uri} confirmed (shell_tx_hash={shell_tx_hash}), but WASM installation failed at {stage}: {cause}; do NOT re-run `new` (which creates a second Circle). Recover with: {recovery_command}"
            ),
            details,
        )
        .into()
    };

    let code_b64 = general_purpose::STANDARD.encode(wasm);
    let msg = serde_json::to_string(&json!({ "code_b64": code_b64 }))
        .map_err(|e| recovery_err("encode_payload", None, e.into()))?;
    let nonce = circle_db
        .next_nonce()
        .map_err(|e| recovery_err("next_nonce", None, e.into()))?;
    let pk_b64 = circle_db
        .public_key_b64()
        .map_err(|e| recovery_err("public_key", None, e.into()))?;
    let tx = Tx::unsigned(
        circle_db.caller(),
        circle,
        nonce,
        program_ou.as_decimal_string(),
        now_timestamp(),
        "circle_program_update",
    )
    .map_err(|e| recovery_err("build_install_tx", None, e.into()))?
    .with_message(msg)
    .with_public_key(pk_b64);
    let submitted = circle_db.submit_tx_raw(tx, true).map_err(|e| {
        let expected_hash = extract_tx_hash_from_error(&e);
        recovery_err("submit_install", expected_hash.as_deref(), e.into())
    })?;
    let install_tx_hash = submitted
        .get("tx_hash")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            recovery_err(
                "submit_install",
                None,
                CliError::msg("circle_program_update submission did not return tx_hash"),
            )
        })?;
    let confirmation = circle_db
        .wait_for_transaction_raw(&install_tx_hash)
        .map_err(|e| recovery_err("wait_install_confirmation", Some(&install_tx_hash), e.into()))?;
    let program_info = wait_for_program_info(circle_db, code_hash)
        .map_err(|e| recovery_err("wait_program_info", Some(&install_tx_hash), e))?;
    Ok(ProgramUpdateOutcome {
        submitted,
        tx_hash: Some(install_tx_hash),
        confirmation: Some(redact_code_payload(confirmation)),
        program_info,
    })
}

fn ensure_new_database_name_available(args: &NewArgs, config: &Config, name: &str) -> CliResult<()> {
    if args.no_name {
        return Ok(());
    }
    if let Some(existing_uri) = config.databases.get(name) {
        return Err(target_error(format!(
            "database name '{name}' already exists for database URI {existing_uri}; remove it with `octra-sqlite config --remove {name}`"
        )));
    }
    Ok(())
}

fn ensure_wallet_for_database_creation(args: &NewArgs, config: &Config) -> CliResult<()> {
    let env_key = non_empty_secret_env("OCTRA_PRIVATE_KEY_B64")?;
    if args.wallet.is_some() && env_key.is_some() {
        return Err(wallet_error(
            "pass either --wallet PATH or OCTRA_PRIVATE_KEY_B64, not both",
        ));
    }
    if args.wallet.is_none() && env_key.is_some() {
        return Ok(());
    }
    let path = args
        .wallet
        .clone()
        .or_else(|| non_empty_env("OCTRA_WALLET").map(PathBuf::from))
        .or_else(|| config.wallet.as_ref().map(PathBuf::from))
        .or_else(discover_wallet_path)
        .ok_or_else(|| {
            wallet_error(
                "database creation requires a wallet; run `octra-sqlite config --wallet PATH`, pass --wallet, or set OCTRA_PRIVATE_KEY_B64",
            )
        })?;
    reject_encrypted_oct_wallet(&path)?;
    let path = canonical_existing_wallet_path(&path)?;
    wallet_file_material(&path)?;
    Ok(())
}

fn ensure_circle_empty_for_resume(circle: &str, uri: &str, info: &Value) -> CliResult<()> {
    if let Some(has_program) = info.get("has_program") {
        match has_program.as_bool() {
            Some(false) => {}
            Some(true) => {
                return Err(CliError::msg(format!(
                    "Circle {circle} reports has_program=true; refusing `new --resume` to preserve its OSW1 db_id. Inspect with `octra-sqlite status {uri} --json`."
                )));
            }
            None => {
                return Err(CliError::msg(format!(
                    "Circle {circle} program info returned malformed has_program field; refusing `new --resume`"
                )));
            }
        }
    }
    if let Some(code_bytes_val) = info.get("code_bytes")
        && !code_bytes_val.is_null()
    {
        match json_u64_relaxed(code_bytes_val) {
            Some(0) => {}
            Some(bytes) => {
                return Err(CliError::msg(format!(
                    "Circle {circle} already has {bytes} bytes of installed code; refusing `new --resume` to preserve its OSW1 db_id. Inspect with `octra-sqlite status {uri} --json`."
                )));
            }
            None => {
                return Err(CliError::msg(format!(
                    "Circle {circle} program info returned malformed code_bytes field; refusing `new --resume`"
                )));
            }
        }
    }
    let has_program_false = info.get("has_program").and_then(Value::as_bool) == Some(false);
    let code_bytes_zero = info
        .get("code_bytes")
        .and_then(json_u64_relaxed)
        .is_some_and(|b| b == 0);
    match info.get("code_hash") {
        Some(Value::Null) => {
            if has_program_false && (info.get("code_bytes").is_none() || code_bytes_zero) {
                Ok(())
            } else {
                Err(CliError::msg(format!(
                    "Circle {circle} program info returned null code_hash without affirmative has_program=false; refusing `new --resume`"
                )))
            }
        }
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || (trimmed.len() == 64 && trimmed.bytes().all(|b| b == b'0'))
            {
                Ok(())
            } else {
                Err(CliError::msg(format!(
                    "Circle {circle} already has an installed or non-empty program hash (code_hash={trimmed}); refusing `new --resume` to preserve its OSW1 db_id. Inspect with `octra-sqlite status {uri} --json`."
                )))
            }
        }
        Some(_) => Err(CliError::msg(format!(
            "Circle {circle} program info returned non-string code_hash; refusing `new --resume`"
        ))),
        None => {
            if has_program_false && code_bytes_zero {
                Ok(())
            } else {
                Err(CliError::msg(format!(
                    "Circle {circle} program info omitted code_hash without affirmative has_program=false and code_bytes=0; refusing `new --resume`"
                )))
            }
        }
    }
}

fn extract_tx_hash_from_error(error: &Error) -> Option<String> {
    let details = error.details()?;
    details
        .get("expected_tx_hash")
        .or_else(|| details.get("tx_hash"))
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
}

fn verify_deploy_confirmation_circle(confirmation: &Value, expected_circle: &str) -> CliResult<()> {
    let observed = confirmation
        .get("contract")
        .and_then(Value::as_str)
        .or_else(|| confirmation.pointer("/transaction/to_").and_then(Value::as_str))
        .or_else(|| confirmation.pointer("/transaction/to").and_then(Value::as_str))
        .or_else(|| confirmation.get("circle").and_then(Value::as_str));
    if let Some(actual) = observed
        && !actual.is_empty()
        && actual != expected_circle
    {
        return Err(CliError::msg(format!(
            "deploy confirmation Circle {actual} does not match locally derived Circle {expected_circle}"
        )));
    }
    Ok(())
}

fn circle_recovery_error(
    stage: &str,
    network: &str,
    circle: &str,
    tx_hash: Option<&str>,
    sealed_shell_step: bool,
    program_ou: Option<Ou>,
    cause: CliError,
) -> CliError {
    let target_uri = format!("oct://{network}/{circle}");
    let recovery_command = match (tx_hash, sealed_shell_step, program_ou) {
        (Some(hash), true, Some(ou)) => format!(
            "octra-sqlite receipt {hash} {target_uri} --json (then if confirmed empty shell, run: octra-sqlite new --resume {target_uri} --create-ou {})",
            ou.get()
        ),
        (Some(hash), _, _) => format!(
            "octra-sqlite receipt {hash} {target_uri} --json (then octra-sqlite status {target_uri} --json)"
        ),
        (None, true, Some(ou)) => format!(
            "octra-sqlite status {target_uri} --json (if confirmed empty shell, run: octra-sqlite new --resume {target_uri} --create-ou {})",
            ou.get()
        ),
        (None, _, _) => format!("octra-sqlite status {target_uri} --json"),
    };
    let next = if tx_hash.is_some() {
        "check_receipt"
    } else {
        "inspect_status"
    };
    let mut details = vec![
        ("circle", Value::String(circle.to_string())),
        ("database_uri", Value::String(target_uri.clone())),
        ("network", Value::String(network.to_string())),
        ("stage", Value::String(stage.to_string())),
        ("recovery_command", Value::String(recovery_command.clone())),
        ("next", Value::String(next.to_string())),
    ];
    if let Some(hash) = tx_hash {
        details.push(("tx_hash", Value::String(hash.to_string())));
    }
    Error::with_code_and_details(
        ErrorKind::Rpc,
        "circle_create_incomplete",
        format!(
            "database creation failed at {stage} for {target_uri}: {cause}; do NOT re-run `new` before checking state. Recover with: {recovery_command}"
        ),
        details,
    )
    .into()
}

fn collect_initializer_sql(args: &NewArgs) -> CliResult<Vec<String>> {
    let mut init_sql = Vec::new();
    if let Some(path) = &args.file {
        init_sql.push(read_sql_file_arg(path)?);
    }
    if !args.sql_args.is_empty() {
        init_sql.extend(args.sql_args.iter().cloned());
    }
    if init_sql.is_empty()
        && let Some(sql) = read_stdin_sql()?
    {
        init_sql.push(sql);
    }
    Ok(init_sql)
}

fn save_new_database_name(
    args: &NewArgs,
    target_uri: &str,
    created: &CreatedCircle,
) -> CliResult<bool> {
    let name = args
        .name
        .as_deref()
        .ok_or_else(|| CliError::msg("database name is required"))?;
    let mut config = load_config()?;
    if let Some(existing_uri) = config.databases.get(name)
        && existing_uri != target_uri
    {
        return Err(target_error(format!(
            "database name '{name}' was claimed concurrently by {existing_uri}; save this database manually with `octra-sqlite config --save <NAME> {target_uri}`"
        )));
    }
    let (privacy_class, browser_mode, resource_mode) = deploy_tuple(args.read_mode);
    config
        .databases
        .insert(name.to_string(), target_uri.to_string());
    config.database_metadata.insert(
        name.to_string(),
        DatabaseMetadata {
            uri: target_uri.to_string(),
            network: target_uri
                .strip_prefix("oct://")
                .and_then(|v| v.split_once('/').map(|(net, _)| net.to_string()))
                .unwrap_or_default(),
            circle: created.circle.clone(),
            read_mode: args.read_mode,
            privacy_class: privacy_class.to_string(),
            browser_mode: browser_mode.to_string(),
            resource_mode: resource_mode.to_string(),
            owner: created.owner.clone(),
            owner_pubkey: created.auth_patch.owner_pubkey_hex.clone(),
            db_id: created.auth_patch.db_id_hex.clone(),
            code_hash: created.code_hash.clone(),
            code_bytes: created.code_bytes,
            create_tx: created.tx_hash.clone(),
            program_update_tx: created.program_install_tx_hash.clone(),
        },
    );
    if args.default || config.default_database.is_none() {
        config.default_database = Some(name.to_string());
    }
    let is_default = config.default_database.as_deref() == Some(name);
    write_config(&config)?;
    Ok(is_default)
}

fn observation_readiness_json(obs: &DatabaseObservation) -> Value {
    let mut items = Map::new();
    let mut errors = Map::new();
    match &obs.program_info {
        Ok(_) => {
            items.insert("circle_reachable".into(), Value::Bool(true));
        }
        Err(e) => {
            items.insert("circle_reachable".into(), Value::Bool(false));
            errors.insert("circle_reachable".into(), Value::String(e.clone()));
        }
    }
    match &obs.auth {
        Ok(auth) => {
            items.insert("auth_readable".into(), Value::Bool(true));
            items.insert("owner_write_configured".into(), Value::Bool(auth.configured));
        }
        Err(e) => {
            items.insert("auth_readable".into(), Value::Bool(false));
            items.insert("owner_write_configured".into(), Value::Bool(false));
            errors.insert("auth_readable".into(), Value::String(e.clone()));
        }
    }
    match &obs.storage {
        Ok(s) => {
            let init = s.get("page_count").and_then(Value::as_u64).unwrap_or(0) > 0;
            items.insert("storage_initialized".into(), Value::Bool(init));
        }
        Err(e) => {
            items.insert("storage_initialized".into(), Value::Bool(false));
            errors.insert("storage_initialized".into(), Value::String(e.clone()));
        }
    }
    match &obs.sqlite_version {
        Ok(v) => {
            items.insert("sqlite_ready".into(), Value::Bool(true));
            items.insert("query_ready".into(), Value::Bool(true));
            items.insert("sqlite_version".into(), Value::String(v.clone()));
        }
        Err(e) => {
            items.insert("sqlite_ready".into(), Value::Bool(false));
            items.insert("query_ready".into(), Value::Bool(false));
            errors.insert("sqlite_ready".into(), Value::String(e.clone()));
        }
    }
    let ready = ["circle_reachable", "auth_readable", "sqlite_ready", "query_ready"]
        .into_iter()
        .all(|k| items.get(k).and_then(Value::as_bool) == Some(true));
    json!({
        "checked": true,
        "ready": ready,
        "items": items,
        "errors": errors,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_new_manifest(
    args: &NewArgs,
    name: &str,
    target_uri: &str,
    network: &str,
    created: &CreatedCircle,
    owner: &str,
    rpc: &str,
    explorer_base: Option<&str>,
    init_sql: &[String],
    initializer_plans: &[Value],
    initializer_results: &[SqlScriptExecution],
    readiness: Value,
) -> Value {
    let (privacy_class, browser_mode, resource_mode) = deploy_tuple(args.read_mode);
    let initializer_writes: Vec<Value> = initializer_results
        .iter()
        .flat_map(|exec| exec.results.iter().map(write_result_summary))
        .collect();
    let initializer_sha256 = (!init_sql.is_empty()).then(|| sha256_hex(init_sql.join("\n").as_bytes()));
    let circle_url = explorer_base.map(|b| format!("{b}/address.html?addr={}", created.circle));
    let tx_url = created
        .tx_hash
        .as_deref()
        .and_then(|h| explorer_base.map(|b| format!("{b}/tx.html?hash={h}")));
    let install_tx_url = created
        .program_install_tx_hash
        .as_deref()
        .and_then(|h| explorer_base.map(|b| format!("{b}/tx.html?hash={h}")));
    let target_label = if args.no_name { target_uri } else { name };
    json!({
        "manifest_version": "octra-sqlite.database.v1",
        "status": if args.no_wait { "submitted" } else { "ready" },
        "database": {
            "name": if args.no_name { Value::Null } else { Value::String(name.to_string()) },
            "uri": target_uri,
            "network": network,
            "circle": created.circle,
            "circle_url": circle_url,
            "rpc": redact_rpc_url(rpc),
            "read": {
                "mode": args.read_mode.as_str(),
                "privacy_class": privacy_class,
                "browser_mode": browser_mode,
                "resource_mode": resource_mode,
            },
        },
        "owner": {
            "wallet": owner,
            "write_auth": "OSW1 owner write intent",
            "owner_pubkey": created.auth_patch.owner_pubkey_hex,
            "db_id": created.auth_patch.db_id_hex,
        },
        "program": {
            "runtime": "wasm_v1",
            "wasm_hash": created.code_hash,
            "wasm_bytes": created.code_bytes,
            "source": "bundled",
        },
        "create": {
            "two_step_sealed": created.two_step_sealed,
            "tx_hash": created.tx_hash,
            "tx_url": tx_url,
            "confirmation": created.confirmation,
            "program_install_tx_hash": created.program_install_tx_hash,
            "program_install_tx_url": install_tx_url,
            "program_install_confirmation": created.program_install_confirmation,
        },
        "initializer": {
            "present": !init_sql.is_empty(),
            "file": args.file.as_ref().map(|p| p.display().to_string()),
            "source_count": init_sql.len(),
            "source_bytes": init_sql.iter().map(String::len).sum::<usize>(),
            "sha256": initializer_sha256,
            "plans": initializer_plans,
            "statements": initializer_results.iter().map(|e| e.statements).sum::<usize>(),
            "batches": initializer_results.iter().map(|e| e.batches).sum::<usize>(),
            "writes": initializer_writes,
        },
        "readiness": readiness,
        "next": {
            "status": format!("octra-sqlite status {target_label} --ready"),
            "tables": format!("octra-sqlite {target_label} \".tables\""),
        }
    })
}

// ---------------------------------------------------------------------------
// `octra-sqlite upgrade DATABASE` and `octra-sqlite upgrade --rollback BUNDLE`
// ---------------------------------------------------------------------------

pub(super) fn cmd_upgrade<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: UpgradeArgs,
) -> CliResult<()> {
    if args.skip_backup && args.require_integrity {
        return Err(CliError::msg(
            "--skip-backup cannot be combined with --require-integrity",
        ));
    }
    if let Some(bundle) = args.rollback.clone() {
        return cmd_upgrade_rollback(ctx, args, &bundle);
    }
    cmd_upgrade_apply(ctx, args)
}

fn cmd_upgrade_apply<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: UpgradeArgs,
) -> CliResult<()> {
    if args.write_ou.is_some() && !args.write_smoke {
        return Err(CliError::msg(
            "upgrade --write-ou requires --write-smoke; use `status --write-smoke --write-ou` for standalone write checks",
        ));
    }
    let requested = args.target.clone().ok_or_else(|| {
        CliError::coded(
            "invalid_arguments",
            "upgrade requires DATABASE (or `--rollback BUNDLE`)",
        )
    })?;
    let target_args = TargetArgs {
        target: Some(requested.clone()),
        wallet: args.wallet.clone(),
        rpc: args.rpc.clone(),
        caller: args.caller.clone(),
    };
    let db = ctx.open_database(&target_args)?;
    let explorer_base = ctx.explorer_base(&db.target().network);
    let write_smoke_ou = if args.write_smoke {
        Some(resolve_verify_write_ou_for_network(
            args.write_ou.as_deref(),
            &db.target().network,
            db.network_pin(),
        )?)
    } else {
        None
    };

    let before = read_upgrade_snapshot(&db, None, UpgradeSnapshotMode::PreUpgrade)
        .context("reading current database state")?;
    ensure_upgrade_owner(&db, &before)?;
    let target_wasm = prepare_upgrade_wasm(&before.auth)?;
    let already_current = before.code_hash == target_wasm.hash;
    if already_current && before.sqlite_version.is_none() {
        return Err(CliError::msg(format!(
            "database already matches the target program hash, but sqlite_version() failed: {}",
            before
                .sqlite_version_error
                .as_deref()
                .unwrap_or("unknown error")
        )));
    }
    if already_current && args.write_smoke {
        return Err(CliError::msg(
            "upgrade --write-smoke only runs after an engine upgrade; use `status --write-smoke` for already-current databases",
        ));
    }
    if !already_current {
        ensure_target_storage_capacity(&before.storage)?;
    }

    let rollback = if already_current {
        None
    } else {
        recover_live_wasm(&db, &before, args.previous_wasm.as_deref())?
    };
    if !already_current && rollback.is_none() && !args.unsafe_no_rollback {
        return Err(CliError::msg(rollback_recovery_error(&before)));
    }

    let (pin_for_upgrade, fee_minimum, planned_update_ou) = if already_current {
        (None, None, None)
    } else {
        let pin = db.require_network_pin()?.clone();
        let fee_min = db
            .recommended_fee_for_policy("circle_program_update")?
            .and_then(|q| q.minimum);
        let planned = if args.ou.is_some() {
            resolve_code_deploy_ou(
                args.ou.as_deref(),
                "--ou",
                &pin,
                &db.target().network,
                target_wasm.bytes.len(),
                fee_min,
                false,
            )?
        } else {
            compute_required_code_deploy_ou(&pin, target_wasm.bytes.len(), fee_min)?
        };
        (Some(pin), fee_min, Some(planned))
    };

    let bundle_paths = if already_current {
        None
    } else {
        Some(default_or_requested_bundle_paths(
            args.backup_dir.as_deref(),
            &db,
            &before,
        )?)
    };

    let plan_mode = if already_current {
        "already_current"
    } else if args.dry_run {
        "dry_run"
    } else {
        "planned"
    };
    let plan_json = json!({
        "ok": true,
        "type": "upgrade",
        "schema": CLI_SCHEMA,
        "mode": plan_mode,
        "status": if already_current { "already_current" } else { "upgrade_needed" },
        "upgrade_required": !already_current,
        "dry_run": args.dry_run,
        "database": database_identity(&db),
        "from": snapshot_program_json(&before),
        "to": target_program_json(&target_wasm),
        "rollback": if already_current {
            json!({ "relevant": false, "available": false, "reason": "already_current" })
        } else {
            rollback_json(rollback.as_ref(), None, &before, None, None)
        },
        "bundle": bundle_paths.as_ref().map(|p| bundle_json(&p.bundle_dir, Some(&p.manifest))).unwrap_or(Value::Null),
        "backup": bundle_paths.as_ref().map(|p| json!({ "path": p.backup.display().to_string() })).unwrap_or(Value::Null),
        "budget": planned_update_ou.map(|ou| json!({ "ou": ou.get(), "oct": format_ou_as_oct(ou.get()) })).unwrap_or(Value::Null),
        "write_smoke": {
            "requested": write_smoke_ou.is_some(),
            "ou": write_smoke_ou.map(Ou::as_decimal_string),
        },
    });

    if args.dry_run || already_current {
        if already_current && !args.dry_run {
            repair_stale_local_metadata_if_needed(&db, &before)?;
        }
        if args.json {
            return print_json(&plan_json);
        }
        print_field("database", canonical_database_uri(db.target()));
        print_field("mode", plan_mode);
        print_field("sqlite", format!("{} -> {SQLITE_VERSION}", display_sqlite_version(&before)));
        print_field("program hash", format!("{} -> {}", before.code_hash, target_wasm.hash));
        if let Some(ou) = planned_update_ou {
            print_field("budget", format!("{ou} OU ({})", format_ou_as_oct(ou.get())));
        }
        if !already_current {
            print_field("rollback available", rollback.is_some().to_string());
            if let Some(p) = &bundle_paths {
                print_field("bundle", p.bundle_dir.display().to_string());
            }
        }
        return Ok(());
    }

    let pin = pin_for_upgrade
        .as_ref()
        .ok_or_else(|| CliError::msg("missing network pin for upgrade"))?;
    let planned_ou = planned_update_ou.expect("planned_update_ou set when !already_current");
    let mut explicit_spend_confirmed = false;
    if !args.yes {
        if !io::stdin().is_terminal() {
            return Err(CliError::msg("upgrade requires --yes when stdin is not a terminal"));
        }
        if args.json {
            return Err(CliError::msg(
                "upgrade --json writes require --yes; use --dry-run --json for preflight",
            ));
        }
        print_field("database", canonical_database_uri(db.target()));
        print_field("sqlite", format!("{} -> {SQLITE_VERSION}", display_sqlite_version(&before)));
        print_field("budget", format!("{planned_ou} OU ({})", format_ou_as_oct(planned_ou.get())));
        print_field("rollback available", rollback.is_some().to_string());
        let prompt = if pin.is_mainnet() && planned_ou.get() > MAINNET_DEPLOY_MINIMUM_CAP_OU {
            format!(
                "upgrade this database on MAINNET for {}",
                format_ou_as_oct(planned_ou.get())
            )
        } else {
            "upgrade this database now".to_string()
        };
        if !prompt_yes_no(&prompt, false)? {
            return Err(CliError::msg("upgrade cancelled"));
        }
        explicit_spend_confirmed = true;
    }

    // Authorize exact spend BEFORE writing local bundle or submitting.
    let update_ou = resolve_code_deploy_ou(
        args.ou.as_deref(),
        "--ou",
        pin,
        &db.target().network,
        target_wasm.bytes.len(),
        fee_minimum,
        explicit_spend_confirmed,
    )?;

    ensure_local_metadata_writable().context(
        "local database metadata must be writable before upgrade; set OCTRA_SQLITE_CONFIG to a writable path",
    )?;
    let bundle_paths =
        create_exclusive_bundle_paths(args.backup_dir.as_deref(), &db, &before)?;
    let previous_wasm_path = if let Some(recovered) = rollback.as_ref() {
        write_private_bytes(&bundle_paths.previous_wasm, &recovered.bytes)?;
        Some(bundle_paths.previous_wasm.clone())
    } else {
        None
    };

    let backup_json = if args.skip_backup {
        json!({ "skipped": true, "reason": "operator_requested" })
    } else {
        take_upgrade_backup(
            &db,
            &bundle_paths.backup,
            args.require_integrity,
            Some(&before.storage),
        )?
    };

    let guard = read_upgrade_snapshot(&db, None, UpgradeSnapshotMode::GuardOnly)
        .context("reading database state after backup")?;
    ensure_upgrade_guard_unchanged(&before, &guard, "pre-upgrade")?;

    let manifest_file = bundle_paths.manifest.clone();
    let created_at = unix_seconds();
    let render_manifest = |status: &str,
                           after: Option<&UpgradeSnapshot>,
                           update: Option<&ProgramUpdateOutcome>,
                           clean: Option<bool>,
                           smoke: Option<&Value>,
                           saved: &[String]| {
        build_upgrade_manifest(UpgradeManifestState {
            status,
            created_at_unix: created_at,
            db: &db,
            explorer_base: explorer_base.as_deref(),
            before: &before,
            guard: &guard,
            after,
            target_wasm: &target_wasm,
            rollback: rollback.as_ref(),
            previous_wasm_path: previous_wasm_path.as_deref(),
            backup: &backup_json,
            update,
            clean_rollback: clean,
            write_smoke: smoke,
            saved_metadata: saved,
        })
    };

    // Durable checkpoint 1: prepared (BEFORE chain mutation).
    create_private_json(
        &manifest_file,
        &render_manifest("prepared", None, None, None, None, &[]),
    )?;

    let update = install_circle_program(&db, &target_wasm.bytes, update_ou, &target_wasm.hash)
        .with_context(|| {
            format!(
                "program update submission or confirmation failed; prepared recovery manifest is at {}",
                manifest_file.display()
            )
        })?;

    // Reuse adjacent verified program_info from install_circle_program to save 1 RPC.
    let after = read_upgrade_snapshot(
        &db,
        Some(update.program_info.clone()),
        UpgradeSnapshotMode::StrictPostUpgrade,
    )
    .with_context(|| {
        format!(
            "program update may be applied; could not read post-upgrade state; prepared recovery manifest is at {}",
            manifest_file.display()
        )
    })?;
    if after.sqlite_version.as_deref() != Some(SQLITE_VERSION) {
        return Err(CliError::msg(format!(
            "sqlite_version() returned {}; expected {SQLITE_VERSION} (recovery manifest at {})",
            after.sqlite_version.as_deref().unwrap_or("<missing>"),
            manifest_file.display()
        )));
    }
    let applied_clean = clean_rollback_state(&guard, &after);

    // Durable checkpoint 2: applied (AFTER chain confirmation, BEFORE metadata update).
    replace_private_json(
        &manifest_file,
        &render_manifest("applied", Some(&after), Some(&update), applied_clean, None, &[]),
    )
    .with_context(|| {
        format!(
            "program update is applied; could not record applied state at {}",
            manifest_file.display()
        )
    })?;

    let saved_metadata = save_database_metadata(
        &db,
        Some(&after.program_info),
        &target_wasm.patch.owner_pubkey_hex,
        &target_wasm.patch.db_id_hex,
        &target_wasm.hash,
        target_wasm.bytes.len(),
        update.tx_hash.clone(),
    )
    .with_context(|| {
        format!(
            "program update is applied; local metadata not finalized; recovery manifest remains at {}",
            manifest_file.display()
        )
    })?;

    let mut final_after = after;
    let mut clean_rollback = clean_rollback_state(&guard, &final_after);
    let mut write_smoke = None;

    if let Some(write_ou) = write_smoke_ou {
        let table = smoke_table_name("upgrade", &db);
        let sql = format!(
            "create table {table}(id integer primary key, checked_at text not null);\n\
             insert into {table}(checked_at) values (datetime('now'));\n\
             drop table {table};"
        );
        let result = with_explorer(
            db.execute_value_with_ou(&sql, false, write_ou)?,
            &db,
            explorer_base.as_deref(),
        );
        write_smoke = Some(write_envelope(&db, result, Some(3)));
        final_after = read_upgrade_snapshot(&db, None, UpgradeSnapshotMode::StrictPostUpgrade)?;
        if final_after.sqlite_version.as_deref() != Some(SQLITE_VERSION) {
            return Err(CliError::msg(format!(
                "sqlite_version() returned {}; expected {SQLITE_VERSION}",
                final_after.sqlite_version.as_deref().unwrap_or("<missing>")
            )));
        }
        clean_rollback = clean_rollback_state(&guard, &final_after);
    }

    // Durable checkpoint 3: complete (written ONCE after metadata AND optional write smoke succeed).
    let manifest = render_manifest(
        "complete",
        Some(&final_after),
        Some(&update),
        clean_rollback,
        write_smoke.as_ref(),
        &saved_metadata,
    );
    replace_private_json(&manifest_file, &manifest)?;

    if args.json {
        return print_json(&json!({
            "ok": true,
            "type": "upgrade",
            "schema": CLI_SCHEMA,
            "mode": "applied",
            "status": "applied",
            "upgrade_required": true,
            "dry_run": false,
            "database": database_identity(&db),
            "from": snapshot_program_json(&before),
            "to": snapshot_program_json(&final_after),
            "target": target_program_json(&target_wasm),
            "backup": backup_json,
            "rollback": rollback_json(
                rollback.as_ref(),
                previous_wasm_path.as_deref(),
                &guard,
                Some(&final_after),
                clean_rollback,
            ),
            "transaction": program_update_json(&update, explorer_base.as_deref()),
            "verification": {
                "sqlite_version": final_after.sqlite_version,
                "storage_generation_unchanged": optional_counter_unchanged(before.storage_generation, final_after.storage_generation),
                "owner_sequence_unchanged": optional_counter_unchanged(before.owner_sequence, final_after.owner_sequence),
            },
            "write_smoke": write_smoke,
            "metadata_saved": saved_metadata,
            "bundle": bundle_json(&bundle_paths.bundle_dir, Some(&manifest_file)),
            "manifest": manifest,
        }));
    }

    print_field("database", canonical_database_uri(db.target()));
    print_field("sqlite", format!("{} -> {SQLITE_VERSION}", display_sqlite_version(&before)));
    print_field("program hash", format!("{} -> {}", before.code_hash, target_wasm.hash));
    if let Some(hash) = update.tx_hash.as_deref() {
        print_field("tx", hash);
    }
    print_field(
        "backup",
        backup_json
            .get("path")
            .map(value_to_string)
            .unwrap_or_else(|| "skipped".to_string()),
    );
    print_field("bundle", bundle_paths.bundle_dir.display().to_string());
    print_field(
        "rollback clean",
        match clean_rollback {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        },
    );
    print_field("verify", format!("octra-sqlite status {requested} --ready"));
    Ok(())
}

fn cmd_upgrade_rollback<T: Transport + Clone>(
    ctx: &CliContext<T>,
    args: UpgradeArgs,
    bundle: &Path,
) -> CliResult<()> {
    let manifest_path = bundle.join("upgrade.json");
    let manifest_text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .with_context(|| format!("parsing {}", manifest_path.display()))?;
    if manifest.get("schema").and_then(Value::as_str) != Some(UPGRADE_BUNDLE_SCHEMA) {
        return Err(CliError::msg(format!(
            "{} is not an octra-sqlite upgrade bundle",
            manifest_path.display()
        )));
    }
    let uri = manifest
        .pointer("/database/uri")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::msg("upgrade bundle missing database.uri"))?;
    let target_args = TargetArgs {
        target: Some(uri.to_string()),
        wallet: args.wallet.clone(),
        rpc: args.rpc.clone(),
        caller: args.caller.clone(),
    };
    let db = ctx.open_database(&target_args)?;
    let explorer_base = ctx.explorer_base(&db.target().network);
    let before = read_upgrade_snapshot(&db, None, UpgradeSnapshotMode::PreUpgrade)
        .context("reading current database state")?;
    ensure_upgrade_owner(&db, &before)?;

    let writes_after_upgrade = evaluate_rollback_guard(&manifest, &before)?;
    let previous_wasm_rel = manifest
        .pointer("/rollback/wasm")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::msg("upgrade bundle does not contain rollback WASM"))?;
    let previous_wasm_path = if Path::new(previous_wasm_rel).is_absolute() {
        PathBuf::from(previous_wasm_rel)
    } else {
        bundle.join(previous_wasm_rel)
    };
    let previous_wasm = fs::read(&previous_wasm_path)
        .with_context(|| format!("reading {}", previous_wasm_path.display()))?;
    let previous_hash = sha256_hex(&previous_wasm);
    let expected_previous_hash = manifest
        .pointer("/from/code_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::msg("upgrade bundle missing from.code_hash"))?;
    if previous_hash != expected_previous_hash {
        return Err(CliError::msg(format!(
            "rollback WASM hash {previous_hash} does not match bundle from.code_hash {expected_previous_hash}"
        )));
    }
    verify_rollback_wasm_identity_and_provenance(&previous_wasm, &before.auth)?;

    if !rollback_permitted(
        Ok(RollbackGuardResult {
            writes_after_upgrade,
        }),
        args.force_after_writes,
    ) {
        return Err(CliError::msg(
            "database changed after upgrade; rollback would cross writes. Re-run with --force-after-writes after review.",
        ));
    }

    let pin = db.require_network_pin()?.clone();
    let fee_minimum = db
        .recommended_fee_for_policy("circle_program_update")?
        .and_then(|q| q.minimum);
    let planned_ou = if args.ou.is_some() {
        resolve_code_deploy_ou(
            args.ou.as_deref(),
            "--ou",
            &pin,
            &db.target().network,
            previous_wasm.len(),
            fee_minimum,
            false,
        )?
    } else {
        compute_required_code_deploy_ou(&pin, previous_wasm.len(), fee_minimum)?
    };

    if args.dry_run {
        let plan = json!({
            "ok": true,
            "type": "upgrade_rollback",
            "schema": CLI_SCHEMA,
            "mode": "dry_run",
            "database": database_identity(&db),
            "from": snapshot_program_json(&before),
            "to": manifest.get("from").cloned().unwrap_or(Value::Null),
            "budget": { "ou": planned_ou.get(), "oct": format_ou_as_oct(planned_ou.get()) },
            "bundle": bundle_json(bundle, Some(&manifest_path)),
            "writes_after_upgrade": writes_after_upgrade,
            "force_after_writes": args.force_after_writes,
        });
        if args.json {
            return print_json(&plan);
        }
        print_field("database", canonical_database_uri(db.target()));
        print_field("mode", "dry_run");
        print_field("program hash", format!("{} -> {expected_previous_hash}", before.code_hash));
        print_field("budget", format!("{planned_ou} OU ({})", format_ou_as_oct(planned_ou.get())));
        print_field("writes_after_upgrade", writes_after_upgrade.to_string());
        return Ok(());
    }

    let mut explicit_spend_confirmed = false;
    if !args.yes {
        if !io::stdin().is_terminal() {
            return Err(CliError::msg(
                "upgrade --rollback requires --yes when stdin is not a terminal",
            ));
        }
        if args.json {
            return Err(CliError::msg(
                "upgrade --rollback --json writes require --yes; use --dry-run --json for preflight",
            ));
        }
        print_field("database", canonical_database_uri(db.target()));
        print_field("program hash", format!("{} -> {expected_previous_hash}", before.code_hash));
        print_field("budget", format!("{planned_ou} OU ({})", format_ou_as_oct(planned_ou.get())));
        let prompt = if pin.is_mainnet() && planned_ou.get() > MAINNET_DEPLOY_MINIMUM_CAP_OU {
            format!(
                "rollback this database on MAINNET for {}",
                format_ou_as_oct(planned_ou.get())
            )
        } else {
            "rollback this database".to_string()
        };
        if !prompt_yes_no(&prompt, false)? {
            return Err(CliError::msg("rollback cancelled"));
        }
        explicit_spend_confirmed = true;
    }

    let rollback_ou = resolve_code_deploy_ou(
        args.ou.as_deref(),
        "--ou",
        &pin,
        &db.target().network,
        previous_wasm.len(),
        fee_minimum,
        explicit_spend_confirmed,
    )?;

    let forced_backup = if writes_after_upgrade {
        create_private_dir(bundle)?;
        let path = bundle.join(format!("rollback-force-backup-{}.sqlite", unix_seconds()));
        take_upgrade_backup(&db, &path, args.require_integrity, Some(&before.storage))?
    } else {
        Value::Null
    };

    let update = submit_rollback_if_unchanged(
        &before,
        || read_upgrade_snapshot(&db, None, UpgradeSnapshotMode::GuardOnly),
        || install_circle_program(&db, &previous_wasm, rollback_ou, &previous_hash),
    )?;
    let after = read_upgrade_snapshot(
        &db,
        Some(update.program_info.clone()),
        UpgradeSnapshotMode::PostRollback,
    )
    .context("reading database state after rollback")?;
    save_database_metadata(
        &db,
        Some(&after.program_info),
        before
            .auth
            .owner_pubkey
            .as_deref()
            .ok_or_else(|| auth_info_error("auth_info missing owner_pubkey"))?,
        &before.auth.db_id,
        &previous_hash,
        previous_wasm.len(),
        update.tx_hash.clone(),
    )?;

    if args.json {
        return print_json(&json!({
            "ok": true,
            "type": "upgrade_rollback",
            "schema": CLI_SCHEMA,
            "mode": "applied",
            "database": database_identity(&db),
            "from": snapshot_program_json(&before),
            "to": snapshot_program_json(&after),
            "bundle": bundle_json(bundle, Some(&manifest_path)),
            "writes_after_upgrade": writes_after_upgrade,
            "forced_backup": forced_backup,
            "transaction": program_update_json(&update, explorer_base.as_deref()),
        }));
    }
    print_field("database", canonical_database_uri(db.target()));
    print_field("program hash", format!("{} -> {previous_hash}", before.code_hash));
    if let Some(hash) = update.tx_hash.as_deref() {
        print_field("tx", hash);
    }
    if writes_after_upgrade {
        print_field(
            "forced backup",
            forced_backup
                .get("path")
                .map(value_to_string)
                .unwrap_or_else(|| "written".to_string()),
        );
    }
    Ok(())
}

fn evaluate_rollback_guard(manifest: &Value, live: &UpgradeSnapshot) -> CliResult<bool> {
    let schema_matches = manifest.get("schema").and_then(Value::as_str) == Some(UPGRADE_BUNDLE_SCHEMA);
    let upgraded_hash = manifest.pointer("/to/code_hash").and_then(Value::as_str);
    let input = RollbackGuardInput {
        schema_matches,
        upgraded_hash_matches: upgraded_hash == Some(live.code_hash.as_str()),
        db_id_matches: manifest
            .pointer("/from/auth/db_id")
            .and_then(Value::as_str)
            .is_none_or(|id| id == live.auth.db_id),
        owner_pubkey_matches: manifest
            .pointer("/from/auth/owner_pubkey")
            .and_then(Value::as_str)
            .is_none_or(|pk| live.auth.owner_pubkey.as_deref() == Some(pk)),
        rollback_clean_flag: manifest.pointer("/rollback/clean").and_then(Value::as_bool),
        guard_sequence: manifest
            .pointer("/rollback/guard/owner_sequence")
            .and_then(Value::as_u64),
        guard_generation: manifest
            .pointer("/rollback/guard/storage_generation")
            .and_then(Value::as_u64),
        from_sequence: manifest.pointer("/from/auth/owner_sequence").and_then(Value::as_u64),
        from_generation: manifest.pointer("/from/storage/generation").and_then(Value::as_u64),
        live_sequence: live.owner_sequence,
        live_generation: live.storage_generation,
    };
    match evaluate_rollback_guard_policy(input) {
        Ok(result) => Ok(result.writes_after_upgrade),
        Err(RollbackIdentityError::UnexpectedSchema) => {
            Err(CliError::msg("upgrade bundle has unexpected schema"))
        }
        Err(RollbackIdentityError::UpgradedHashMismatch) => Err(CliError::msg(match upgraded_hash {
            Some(expected) => format!(
                "live program hash {} does not match bundle upgraded hash {expected}; refusing rollback",
                live.code_hash
            ),
            None => "upgrade bundle missing to.code_hash".to_string(),
        })),
        Err(RollbackIdentityError::DbIdMismatch) => Err(CliError::msg(format!(
            "live database id {} does not match bundle database id; refusing rollback",
            live.auth.db_id
        ))),
        Err(RollbackIdentityError::OwnerPubkeyMismatch) => Err(CliError::msg(
            "live database owner public key does not match bundle owner public key; refusing rollback",
        )),
    }
}

fn submit_rollback_if_unchanged<T>(
    reviewed: &UpgradeSnapshot,
    read_snapshot: impl FnOnce() -> CliResult<UpgradeSnapshot>,
    submit: impl FnOnce() -> CliResult<T>,
) -> CliResult<T> {
    let current = read_snapshot().context("reading database state immediately before rollback")?;
    if reviewed.code_hash != current.code_hash {
        return Err(CliError::msg(format!(
            "pre-rollback program hash changed from {} to {}; re-run rollback to review the changed state",
            reviewed.code_hash, current.code_hash
        )));
    }
    ensure_upgrade_guard_unchanged(reviewed, &current, "pre-rollback").context(
        "database changed after rollback review; re-run rollback to review the changed state",
    )?;
    submit()
}

fn is_wasm_fuel_exhaustion_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("all fuel consumed")
        || lower.contains("out of fuel")
        || lower.contains("query_budget_exceeded")
}

fn display_sqlite_version(snapshot: &UpgradeSnapshot) -> &str {
    snapshot
        .sqlite_version
        .as_deref()
        .unwrap_or("unknown (fuel exhausted)")
}

fn read_upgrade_snapshot<T: Transport>(
    db: &Database<T>,
    seeded_program_info: Option<Value>,
    mode: UpgradeSnapshotMode,
) -> CliResult<UpgradeSnapshot> {
    let obs = observe_database(
        db,
        ObserveOptions {
            seeded_program_info,
            extended_verify: false,
            skip_sqlite_version: mode == UpgradeSnapshotMode::GuardOnly,
        },
    );
    let program_info = obs.program_info.map_err(CliError::msg)?;
    let storage = obs.storage.map_err(CliError::msg)?;
    let auth = obs.auth.map_err(CliError::msg)?;
    let (sqlite_version, sqlite_version_error) = match mode {
        UpgradeSnapshotMode::GuardOnly => (None, None),
        UpgradeSnapshotMode::StrictPostUpgrade => {
            (Some(obs.sqlite_version.map_err(CliError::msg)?), None)
        }
        UpgradeSnapshotMode::PreUpgrade | UpgradeSnapshotMode::PostRollback => {
            match obs.sqlite_version {
                Ok(version) => (Some(version), None),
                Err(err) if is_wasm_fuel_exhaustion_error(&err) => (None, Some(err)),
                Err(err) => return Err(CliError::msg(err)),
            }
        }
    };
    let code_hash = program_info
        .get("code_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::msg("program_info missing code_hash"))?
        .to_string();
    let code_bytes = program_info.get("code_bytes").and_then(json_u64_relaxed);
    let storage_generation = storage.get("generation").and_then(json_u64_relaxed);
    let owner_sequence = auth
        .owner_sequence
        .or_else(|| storage.get("owner_sequence").and_then(json_u64_relaxed));
    Ok(UpgradeSnapshot {
        program_info,
        storage,
        auth,
        sqlite_version,
        sqlite_version_error,
        code_hash,
        code_bytes,
        storage_generation,
        owner_sequence,
    })
}

fn ensure_upgrade_owner<T: Transport>(db: &Database<T>, snapshot: &UpgradeSnapshot) -> CliResult<()> {
    match program_owner(&snapshot.program_info) {
        Some(owner) if owner == db.caller() => {}
        Some(owner) => {
            return Err(auth_error(format!(
                "Circle owner is {owner}; current wallet {} cannot upgrade this database",
                db.caller()
            )));
        }
        None => {
            return Err(auth_error(
                "Circle program info did not expose an owner; refusing upgrade",
            ));
        }
    }
    if !snapshot.auth.configured {
        return Err(auth_error(
            "database is not OSW1 owner-write configured; refusing upgrade",
        ));
    }
    verify_owner_authority(program_owner(&snapshot.program_info), &snapshot.auth)?;
    let owner_pubkey = snapshot
        .auth
        .owner_pubkey
        .as_deref()
        .ok_or_else(|| auth_info_error("auth_info missing owner_pubkey"))?;
    if owner_pubkey != hex::encode(db.intent_public_key()?) {
        return Err(auth_error(
            "active wallet does not match the database OSW1 owner public key",
        ));
    }
    Ok(())
}

fn ensure_target_storage_capacity(storage: &Value) -> CliResult<()> {
    let page_count = storage
        .get("page_count")
        .and_then(json_u64_relaxed)
        .ok_or_else(|| CliError::msg("storage_info missing page_count; refusing upgrade"))?;
    let file_bytes = storage
        .get("file_bytes")
        .and_then(json_u64_relaxed)
        .ok_or_else(|| CliError::msg("storage_info missing file_bytes; refusing upgrade"))?;
    if page_count > MAX_DB_PAGES as u64 || file_bytes > MAX_DB_FILE_BYTES as u64 {
        return Err(CliError::msg(format!(
            "database exceeds target engine writable capacity of {MAX_DB_PAGES} pages ({MAX_DB_FILE_BYTES} bytes)"
        )));
    }
    Ok(())
}

fn prepare_upgrade_wasm(auth: &AuthInfo) -> CliResult<PreparedUpgradeWasm> {
    let mut bytes = embedded_wasm_bytes()?.to_vec();
    let patch = patch_wasm_auth_from_info(&mut bytes, auth)?;
    let hash = sha256_hex(&bytes);
    Ok(PreparedUpgradeWasm {
        source: format!("embedded:{DEFAULT_WASM_REL}"),
        bytes,
        hash,
        patch,
    })
}

fn recover_live_wasm<T: Transport>(
    db: &Database<T>,
    before: &UpgradeSnapshot,
    previous_wasm: Option<&Path>,
) -> CliResult<Option<RecoveredWasm>> {
    let expected_hash = &before.code_hash;
    if let Some(path) = previous_wasm {
        return Ok(Some(recover_wasm_from_path(
            path,
            before,
            expected_hash,
            "operator_previous_wasm",
        )?));
    }
    if let Ok(program) = db.circle_program_raw()
        && let Some(recovered) = recover_wasm_from_circle_program(&program, &before.auth, expected_hash)
    {
        return Ok(Some(recovered));
    }
    for tx_hash in local_program_tx_candidates(db)? {
        if let Ok(tx) = db.transaction_raw(&tx_hash)
            && let Some(bytes) = wasm_from_json(&tx, expected_hash)
            && verify_recovered_wasm_catalog_provenance(&bytes, &before.auth)
        {
            return Ok(Some(RecoveredWasm {
                bytes,
                hash: expected_hash.to_string(),
                source: "transaction".to_string(),
                tx_hash: Some(tx_hash),
            }));
        }
    }
    let mut offset = 0u64;
    while offset < 500 {
        let page = match db.transactions_by_address_raw(&db.target().circle, 100, offset) {
            Ok(value) => value,
            Err(_) if offset == 0 => break,
            Err(error) => return Err(error.into()),
        };
        if let Some(bytes) = wasm_from_json(&page, expected_hash)
            && verify_recovered_wasm_catalog_provenance(&bytes, &before.auth)
        {
            return Ok(Some(RecoveredWasm {
                bytes,
                hash: expected_hash.to_string(),
                source: "address_history".to_string(),
                tx_hash: find_tx_hash_with_code(&page),
            }));
        }
        let count = page
            .as_array()
            .map(Vec::len)
            .or_else(|| page.get("transactions").and_then(Value::as_array).map(Vec::len))
            .or_else(|| page.get("txs").and_then(Value::as_array).map(Vec::len))
            .unwrap_or(0);
        if count < 100 {
            break;
        }
        offset += 100;
    }
    // Check explicit env override or local checkout artifact only (no Cargo registry scraping).
    for path in local_wasm_candidates() {
        if let Ok(recovered) = recover_wasm_from_path(&path, before, expected_hash, "local_artifact") {
            return Ok(Some(recovered));
        }
    }
    Ok(None)
}

fn recover_wasm_from_circle_program(
    program: &Value,
    auth: &AuthInfo,
    expected_hash: &str,
) -> Option<RecoveredWasm> {
    if program.get("has_program").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let code_b64 = program.get("code_b64").and_then(Value::as_str)?;
    if let Some(reported) = program.get("code_hash").and_then(Value::as_str)
        && reported != expected_hash
    {
        return None;
    }
    let bytes = general_purpose::STANDARD.decode(code_b64).ok()?;
    if sha256_hex(&bytes) != expected_hash || !verify_recovered_wasm_catalog_provenance(&bytes, auth) {
        return None;
    }
    Some(RecoveredWasm {
        bytes,
        hash: expected_hash.to_string(),
        source: "circle_program".to_string(),
        tx_hash: None,
    })
}

fn verify_recovered_wasm_catalog_provenance(bytes: &[u8], auth: &AuthInfo) -> bool {
    let raw_hash = sha256_hex(bytes);
    if raw_hash == EXPECTED_WASM_SHA256
        || match_historical_wasm(&raw_hash, None).is_some_and(|m| m.exact_hash)
    {
        return true;
    }
    if !auth.configured {
        return false;
    }
    let Some(owner_hex) = auth.owner_pubkey.as_deref() else {
        return false;
    };
    let (Ok(owner_bytes), Ok(db_id_bytes)) = (hex::decode(owner_hex), hex::decode(&auth.db_id)) else {
        return false;
    };
    if owner_bytes.len() != 32 || db_id_bytes.len() != 32 {
        return false;
    }
    let mut unpersonalized = bytes.to_vec();
    if !replace_unique_32(&mut unpersonalized, &owner_bytes, OWNER_PUBKEY_PLACEHOLDER)
        || !replace_unique_32(&mut unpersonalized, &db_id_bytes, DB_ID_PLACEHOLDER)
    {
        return false;
    }
    let base_hash = sha256_hex(&unpersonalized);
    base_hash == EXPECTED_WASM_SHA256
        || match_historical_wasm(&base_hash, None).is_some_and(|m| m.exact_hash)
}

fn replace_unique_32(haystack: &mut [u8], needle: &[u8], replacement: &[u8; 32]) -> bool {
    let positions: Vec<usize> = haystack
        .windows(32)
        .enumerate()
        .filter_map(|(idx, window)| (window == needle).then_some(idx))
        .collect();
    if positions.len() != 1 {
        return false;
    }
    haystack[positions[0]..positions[0] + 32].copy_from_slice(replacement);
    true
}

fn recover_wasm_from_path(
    path: &Path,
    before: &UpgradeSnapshot,
    expected_hash: &str,
    source: &str,
) -> CliResult<RecoveredWasm> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if sha256_hex(&bytes) == expected_hash {
        return Ok(RecoveredWasm {
            bytes,
            hash: expected_hash.to_string(),
            source: source.to_string(),
            tx_hash: None,
        });
    }
    let mut patched = bytes;
    if patch_wasm_auth_from_info(&mut patched, &before.auth).is_ok()
        && sha256_hex(&patched) == expected_hash
    {
        return Ok(RecoveredWasm {
            bytes: patched,
            hash: expected_hash.to_string(),
            source: format!("{source}:personalized"),
            tx_hash: None,
        });
    }
    Err(CliError::msg(format!(
        "{} does not match the current live program hash before or after OSW1 personalization",
        path.display()
    )))
}

fn local_wasm_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(path) = env::var("OCTRA_SQLITE_PREVIOUS_WASM") {
        paths.push(PathBuf::from(path));
    }
    if let Some(path) = find_project_file(DEFAULT_WASM_REL)
        && !paths.contains(&path)
    {
        paths.push(path);
    }
    paths
}

fn rollback_recovery_error(before: &UpgradeSnapshot) -> String {
    let base = "could not recover the currently deployed WASM for rollback; pass --previous-wasm PATH or set OCTRA_SQLITE_PREVIOUS_WASM (or --unsafe-no-rollback to continue without rollback bytes)";
    match match_historical_wasm(&before.code_hash, before.code_bytes) {
        Some(m) => format!(
            "{base}. Live program {} historical metadata for {} (SQLite {}, {} bytes, sha256 {}, source {}).",
            if m.exact_hash { "matches" } else { "may match" },
            m.releases,
            m.sqlite_version,
            m.bytes,
            m.sha256,
            m.source_url
        ),
        None => base.to_string(),
    }
}

fn local_program_tx_candidates<T: Transport>(db: &Database<T>) -> CliResult<Vec<String>> {
    let config = load_config()?;
    let uri = canonical_database_uri(db.target());
    let mut candidates = Vec::new();
    for m in config.database_metadata.values().filter(|m| {
        m.uri == uri || (m.network == db.target().network && m.circle == db.target().circle)
    }) {
        for tx in [m.program_update_tx.as_deref(), m.create_tx.as_deref()].into_iter().flatten() {
            if !candidates.iter().any(|existing| existing == tx) {
                candidates.push(tx.to_string());
            }
        }
    }
    Ok(candidates)
}

fn wasm_from_json(value: &Value, expected_hash: &str) -> Option<Vec<u8>> {
    match value {
        Value::Object(map) => {
            if let Some(code) = map.get("code_b64").and_then(Value::as_str)
                && let Ok(bytes) = general_purpose::STANDARD.decode(code)
                && sha256_hex(&bytes) == expected_hash
            {
                return Some(bytes);
            }
            map.values().find_map(|v| wasm_from_json(v, expected_hash))
        }
        Value::Array(values) => values.iter().find_map(|v| wasm_from_json(v, expected_hash)),
        Value::String(text) if text.contains("code_b64") => {
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|parsed| wasm_from_json(&parsed, expected_hash))
        }
        _ => None,
    }
}

fn find_tx_hash_with_code(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if map.values().any(value_contains_code_b64)
                && let Some(hash) = map
                    .get("tx_hash")
                    .or_else(|| map.get("hash"))
                    .and_then(Value::as_str)
            {
                return Some(hash.to_string());
            }
            map.values().find_map(find_tx_hash_with_code)
        }
        Value::Array(values) => values.iter().find_map(find_tx_hash_with_code),
        _ => None,
    }
}

fn value_contains_code_b64(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key("code_b64") || map.values().any(value_contains_code_b64)
        }
        Value::Array(values) => values.iter().any(value_contains_code_b64),
        Value::String(text) => text.contains("code_b64"),
        _ => false,
    }
}

fn verify_rollback_wasm_identity_and_provenance(bytes: &[u8], auth: &AuthInfo) -> CliResult<()> {
    if !auth.configured {
        return Err(auth_error(
            "refusing rollback onto an unconfigured OSW1 database",
        ));
    }
    let owner_hex = auth
        .owner_pubkey
        .as_deref()
        .ok_or_else(|| auth_info_error("auth_info missing owner_pubkey"))?;
    let owner_bytes = hex_to_32("owner_pubkey", owner_hex)?;
    let db_id_bytes = hex_to_32("db_id", &auth.db_id)?;
    let mut scratch = bytes.to_vec();
    if !replace_unique_32(&mut scratch, &owner_bytes, OWNER_PUBKEY_PLACEHOLDER)
        || !replace_unique_32(&mut scratch, &db_id_bytes, DB_ID_PLACEHOLDER)
    {
        return Err(auth_error(
            "rollback WASM does not uniquely bind this database's live OSW1 owner_pubkey and db_id; refusing rollback",
        ));
    }
    let base_hash = sha256_hex(&scratch);
    let known = base_hash == EXPECTED_WASM_SHA256
        || match_historical_wasm(&base_hash, None).is_some_and(|m| m.exact_hash);
    if !known {
        return Err(auth_error(format!(
            "rollback WASM base hash {base_hash} does not match any verified release in the historical catalog; refusing unverified rollback WASM"
        )));
    }
    Ok(())
}

fn repair_stale_local_metadata_if_needed<T: Transport>(
    db: &Database<T>,
    before: &UpgradeSnapshot,
) -> CliResult<()> {
    let config = load_config()?;
    let uri = canonical_database_uri(db.target());
    let needs_repair = config
        .database_metadata
        .values()
        .filter(|m| {
            m.uri == uri || (m.network == db.target().network && m.circle == db.target().circle)
        })
        .any(|m| m.code_hash != before.code_hash);
    if !needs_repair {
        return Ok(());
    }
    let Some(owner_pubkey) = before.auth.owner_pubkey.as_deref() else {
        return Ok(());
    };
    let code_bytes = before
        .code_bytes
        .and_then(|b| usize::try_from(b).ok())
        .unwrap_or(EXPECTED_WASM_BYTES);
    save_database_metadata(
        db,
        Some(&before.program_info),
        owner_pubkey,
        &before.auth.db_id,
        &before.code_hash,
        code_bytes,
        None,
    )?;
    Ok(())
}

fn bundle_root_and_label<T: Transport>(
    requested: Option<&Path>,
    db: &Database<T>,
    before: &UpgradeSnapshot,
) -> CliResult<(PathBuf, String)> {
    let root = requested.map(Path::to_path_buf).unwrap_or(
        config_path()?
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("sqlite")
            .join("upgrades"),
    );
    let label = format!(
        "{}-{}-sqlite-{}-{}",
        sanitize_path_component(&db.target().network),
        sanitize_path_component(&db.target().circle),
        sanitize_path_component(before.sqlite_version.as_deref().unwrap_or("unknown")),
        utc_date_label(unix_seconds())
    );
    Ok((root, label))
}

fn bundle_paths_for_dir(bundle_dir: PathBuf, fallback_label: String) -> UpgradeBundlePaths {
    let stem = bundle_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or(fallback_label);
    UpgradeBundlePaths {
        backup: bundle_dir.join(format!("{stem}.sqlite")),
        previous_wasm: bundle_dir.join("previous.wasm"),
        manifest: bundle_dir.join("upgrade.json"),
        bundle_dir,
    }
}

fn default_or_requested_bundle_paths<T: Transport>(
    requested: Option<&Path>,
    db: &Database<T>,
    before: &UpgradeSnapshot,
) -> CliResult<UpgradeBundlePaths> {
    let (root, label) = bundle_root_and_label(requested, db, before)?;
    let mut bundle_dir = root.join(&label);
    if bundle_dir.exists() {
        let mut chosen = None;
        for idx in 2..1000 {
            let candidate = root.join(format!("{label}-{idx}"));
            if !candidate.exists() {
                chosen = Some(candidate);
                break;
            }
        }
        bundle_dir = chosen.ok_or_else(|| {
            CliError::msg(format!(
                "exhausted unique upgrade bundle directories under {} for {label}",
                root.display()
            ))
        })?;
    }
    Ok(bundle_paths_for_dir(bundle_dir, label))
}

fn create_exclusive_bundle_paths<T: Transport>(
    requested: Option<&Path>,
    db: &Database<T>,
    before: &UpgradeSnapshot,
) -> CliResult<UpgradeBundlePaths> {
    let (root, label) = bundle_root_and_label(requested, db, before)?;
    create_private_dir(&root)?;
    for idx in 1..1000 {
        let candidate = if idx == 1 {
            root.join(&label)
        } else {
            root.join(format!("{label}-{idx}"))
        };
        match fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("restricting {}", candidate.display()))?;
                return Ok(bundle_paths_for_dir(candidate, label));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(CliError::from(err)
                    .context(format!("creating exclusive bundle {}", candidate.display())));
            }
        }
    }
    Err(CliError::msg(format!(
        "exhausted unique upgrade bundle directories under {} for {label}",
        root.display()
    )))
}

fn ensure_local_metadata_writable() -> CliResult<()> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let (tmp, file) = crate::private_file::create_temporary_near(&path, "octra-sqlite-config")?;
    drop(file);
    fs::remove_file(&tmp)?;
    Ok(())
}

fn take_upgrade_backup<T: Transport>(
    db: &Database<T>,
    path: &Path,
    require_integrity: bool,
    seeded_storage: Option<&Value>,
) -> CliResult<Value> {
    let summary = backup_database_with_storage(db, path, seeded_storage)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let integrity = match probe_sqlite3_safe_mode() {
        HostSqlite3Status::Ready(_) => json!({
            "checked": true,
            "result": run_local_sqlite_integrity(path)?,
        }),
        HostSqlite3Status::NotFound if require_integrity => {
            return Err(CliError::msg(
                "sqlite3 is required by --require-integrity but was not found on PATH",
            ));
        }
        HostSqlite3Status::NotFound => json!({ "checked": false, "reason": "sqlite3_not_found" }),
        HostSqlite3Status::Unsupported(detail) if require_integrity => {
            return Err(CliError::msg(detail));
        }
        HostSqlite3Status::Unsupported(detail) => json!({
            "checked": false,
            "reason": "sqlite3_version_unsupported",
            "detail": detail,
        }),
    };
    Ok(json!({
        "skipped": false,
        "path": path.display().to_string(),
        "bytes": summary.bytes,
        "pages": summary.pages,
        "generation": summary.generation,
        "sha256": summary.sha256,
        "integrity": integrity,
    }))
}

fn ensure_upgrade_guard_unchanged(
    before: &UpgradeSnapshot,
    after: &UpgradeSnapshot,
    label: &str,
) -> CliResult<()> {
    if before.code_hash != after.code_hash {
        return Err(CliError::msg(format!(
            "{label} program hash changed from {} to {}; refusing to overwrite intervening program update",
            before.code_hash, after.code_hash
        )));
    }
    if before.auth.db_id != after.auth.db_id || before.auth.owner_pubkey != after.auth.owner_pubkey {
        return Err(CliError::msg(format!(
            "{label} OSW1 database identity changed during operation; refusing to continue"
        )));
    }
    if (before.storage_generation.is_none() && before.owner_sequence.is_none())
        || (after.storage_generation.is_none() && after.owner_sequence.is_none())
    {
        return Err(CliError::msg(format!(
            "{label} write-concurrency counters (storage.generation and owner_sequence) are both unavailable; refusing unguarded mutation"
        )));
    }
    if before.storage_generation != after.storage_generation {
        return Err(CliError::msg(format!(
            "{label} storage generation changed from {:?} to {:?}; another write may be in flight",
            before.storage_generation, after.storage_generation
        )));
    }
    if before.owner_sequence != after.owner_sequence {
        return Err(CliError::msg(format!(
            "{label} owner sequence changed from {:?} to {:?}; another write may be in flight",
            before.owner_sequence, after.owner_sequence
        )));
    }
    Ok(())
}

struct UpgradeManifestState<'a, T: Transport> {
    status: &'a str,
    created_at_unix: u64,
    db: &'a Database<T>,
    explorer_base: Option<&'a str>,
    before: &'a UpgradeSnapshot,
    guard: &'a UpgradeSnapshot,
    after: Option<&'a UpgradeSnapshot>,
    target_wasm: &'a PreparedUpgradeWasm,
    rollback: Option<&'a RecoveredWasm>,
    previous_wasm_path: Option<&'a Path>,
    backup: &'a Value,
    update: Option<&'a ProgramUpdateOutcome>,
    clean_rollback: Option<bool>,
    write_smoke: Option<&'a Value>,
    saved_metadata: &'a [String],
}

fn build_upgrade_manifest<T: Transport>(s: UpgradeManifestState<'_, T>) -> Value {
    let to_value = match s.after {
        Some(after) => snapshot_program_json(after),
        None => target_program_json(s.target_wasm),
    };
    let to_hash = s.after.map(|a| a.code_hash.as_str()).unwrap_or(&s.target_wasm.hash);
    json!({
        "schema": UPGRADE_BUNDLE_SCHEMA,
        "status": s.status,
        "created_at_unix": s.created_at_unix,
        "status_updated_at_unix": unix_seconds(),
        "cli_version": env!("CARGO_PKG_VERSION"),
        "database": database_identity(s.db),
        "from": snapshot_program_json(s.before),
        "to": to_value,
        "target": target_program_json(s.target_wasm),
        "backup": s.backup,
        "rollback": rollback_json(
            s.rollback,
            s.previous_wasm_path,
            s.guard,
            s.after,
            s.clean_rollback,
        ),
        "transaction": s.update.map(|u| program_update_json(u, s.explorer_base)).unwrap_or(Value::Null),
        "write_smoke": s.write_smoke,
        "metadata_saved": s.saved_metadata,
        "epoch": {
            "boundary": "circle_program_update",
            "from_code_hash": s.before.code_hash,
            "to_code_hash": to_hash,
            "tx_hash": s.update.and_then(|u| u.tx_hash.clone()),
            "note": "Replay byte identity is per deployed engine epoch; keep this boundary with backups and traces."
        }
    })
}

fn snapshot_program_json(s: &UpgradeSnapshot) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("sqlite_version".to_string(), json!(s.sqlite_version));
    if let Some(err) = &s.sqlite_version_error {
        map.insert("sqlite_version_error".to_string(), json!(err));
    }
    map.insert("code_hash".to_string(), json!(s.code_hash));
    map.insert("code_bytes".to_string(), json!(s.code_bytes));
    map.insert("program_info".to_string(), s.program_info.clone());
    map.insert(
        "storage".to_string(),
        json!({
            "generation": s.storage_generation,
            "page_count": s.storage.get("page_count").cloned().unwrap_or(Value::Null),
            "file_bytes": s.storage.get("file_bytes").cloned().unwrap_or(Value::Null),
        }),
    );
    map.insert(
        "auth".to_string(),
        json!({
            "configured": s.auth.configured,
            "owner_pubkey": s.auth.owner_pubkey,
            "db_id": s.auth.db_id,
            "owner_sequence": s.owner_sequence,
        }),
    );
    Value::Object(map)
}

fn target_program_json(t: &PreparedUpgradeWasm) -> Value {
    json!({
        "sqlite_version": SQLITE_VERSION,
        "code_hash": t.hash,
        "code_bytes": t.bytes.len(),
        "wasm": &t.source,
        "auth_patch": {
            "owner_pubkey": t.patch.owner_pubkey_hex,
            "db_id": t.patch.db_id_hex,
            "owner_pubkey_offset": t.patch.owner_pubkey_offset,
            "db_id_offset": t.patch.db_id_offset,
        }
    })
}

fn rollback_json(
    rollback: Option<&RecoveredWasm>,
    wasm_path: Option<&Path>,
    guard: &UpgradeSnapshot,
    observed: Option<&UpgradeSnapshot>,
    clean: Option<bool>,
) -> Value {
    match rollback {
        Some(recovered) => {
            let mut obj = json!({
                "available": true,
                "code_hash": recovered.hash,
                "code_bytes": recovered.bytes.len(),
                "source": recovered.source,
                "tx_hash": recovered.tx_hash,
                "wasm": wasm_path.map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string())),
                "clean": clean,
                "clean_reason": match clean { Some(true) => None, Some(false) => Some("counter_changed"), None => Some("counter_unknown") },
                "guard": {
                    "storage_generation": guard.storage_generation,
                    "owner_sequence": guard.owner_sequence,
                }
            });
            if let Some(obs) = observed
                && let Some(map) = obj.as_object_mut()
            {
                map.insert(
                    "observed".to_string(),
                    json!({
                        "storage_generation": obs.storage_generation,
                        "owner_sequence": obs.owner_sequence,
                    }),
                );
            }
            obj
        }
        None => json!({ "available": false, "reason": "previous_wasm_not_recovered" }),
    }
}

fn bundle_json(bundle: &Path, manifest: Option<&Path>) -> Value {
    json!({
        "path": bundle.display().to_string(),
        "manifest": manifest.map(|p| p.display().to_string()),
    })
}

fn program_update_json(update: &ProgramUpdateOutcome, explorer_base: Option<&str>) -> Value {
    json!({
        "tx_hash": update.tx_hash,
        "tx_url": update.tx_hash.as_deref().and_then(|h| explorer_base.map(|b| format!("{b}/tx.html?hash={h}"))),
        "submitted": update.submitted,
        "confirmation": update.confirmation,
        "program_info": update.program_info,
    })
}

fn optional_counter_unchanged(before: Option<u64>, after: Option<u64>) -> Option<bool> {
    Some(before? == after?)
}

fn clean_rollback_state(before: &UpgradeSnapshot, after: &UpgradeSnapshot) -> Option<bool> {
    let storage = optional_counter_unchanged(before.storage_generation, after.storage_generation);
    let owner = optional_counter_unchanged(before.owner_sequence, after.owner_sequence);
    if storage == Some(false) || owner == Some(false) {
        Some(false)
    } else if storage == Some(true) && owner == Some(true) {
        Some(true)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Shared WASM patching, deploy framing, redaction, and metadata persistence
// ---------------------------------------------------------------------------

pub(super) fn hex_to_32(label: &str, text: &str) -> CliResult<[u8; 32]> {
    let bytes = hex::decode(text).with_context(|| format!("decoding {label} hex"))?;
    if bytes.len() != 32 {
        return Err(CliError::msg(format!("{label} must decode to 32 bytes")));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub(super) fn patch_wasm_auth_for_owner_key(
    wasm: &mut [u8],
    network: &str,
    caller: &str,
    owner_pubkey: &[u8; 32],
) -> CliResult<AuthPatch> {
    let entropy = crate::crypto::random_bytes_32().map_err(CliError::msg)?;
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"octra-sqlite.db-id.v1");
    hasher.update(network.as_bytes());
    hasher.update(&[0]);
    hasher.update(caller.as_bytes());
    hasher.update(owner_pubkey);
    hasher.update(now_timestamp().to_string().as_bytes());
    hasher.update(&entropy);
    let db_id = hasher.finalize_bytes();
    patch_wasm_auth_bytes(wasm, owner_pubkey, &db_id)
}

pub(super) fn patch_wasm_auth_bytes(
    wasm: &mut [u8],
    owner_pubkey: &[u8; 32],
    db_id: &[u8; 32],
) -> CliResult<AuthPatch> {
    let owner_pubkey_offset = replace_wasm_placeholder(wasm, OWNER_PUBKEY_PLACEHOLDER, owner_pubkey)
        .context("patching owner public key into Circle WASM")?;
    let db_id_offset = replace_wasm_placeholder(wasm, DB_ID_PLACEHOLDER, db_id)
        .context("patching database id into Circle WASM")?;
    Ok(AuthPatch {
        owner_pubkey_hex: hex::encode(owner_pubkey),
        db_id_hex: hex::encode(db_id),
        owner_pubkey_offset,
        db_id_offset,
    })
}

pub(super) fn patch_wasm_auth_from_info(wasm: &mut [u8], auth: &AuthInfo) -> CliResult<AuthPatch> {
    if !auth.configured {
        return Err(auth_info_error("auth_info reports unconfigured OSW1 auth"));
    }
    let owner_pubkey = hex_to_32(
        "owner_pubkey",
        auth.owner_pubkey
            .as_deref()
            .ok_or_else(|| auth_info_error("auth_info missing owner_pubkey"))?,
    )?;
    let db_id = hex_to_32("db_id", &auth.db_id)?;
    patch_wasm_auth_bytes(wasm, &owner_pubkey, &db_id)
}

fn replace_wasm_placeholder(
    wasm: &mut [u8],
    placeholder: &[u8],
    replacement: &[u8],
) -> CliResult<usize> {
    if placeholder.len() != replacement.len() {
        return Err(CliError::msg("placeholder and replacement lengths differ"));
    }
    let mut found = None;
    let mut count = 0usize;
    for (index, window) in wasm.windows(placeholder.len()).enumerate() {
        if window == placeholder {
            found = Some(index);
            count += 1;
        }
    }
    match (found, count) {
        (Some(index), 1) => {
            wasm[index..index + replacement.len()].copy_from_slice(replacement);
            Ok(index)
        }
        (_, 0) => Err(CliError::msg(
            "auth placeholder not found; rebuild the bundled WASM from this checkout",
        )),
        _ => Err(CliError::msg(format!(
            "auth placeholder appeared {count} times; refusing ambiguous patch"
        ))),
    }
}

pub(super) fn circle_deploy_payload_json(
    code_b64: Option<&str>,
    read_mode: ReadMode,
) -> CliResult<String> {
    let code = match code_b64 {
        Some(value) => serde_json::to_string(value)?,
        None => "null".to_string(),
    };
    let (privacy_class, browser_mode, resource_mode) = deploy_tuple(read_mode);
    Ok(format!(
        "{{\"runtime\":\"wasm_v1\",\"privacy_class\":\"{privacy_class}\",\"browser_mode\":\"{browser_mode}\",\"resource_mode\":\"{resource_mode}\",\"code_b64\":{code},\"policy_hash\":null,\"members_root\":null,\"export_policy\":null,\"limits\":{{\"max_stable_bytes\":\"33554432\",\"max_assets_bytes\":\"33554432\",\"max_inline_value\":\"65536\",\"max_wasm_bytes\":\"33554432\"}}}}"
    ))
}

pub(super) fn deploy_tuple(read_mode: ReadMode) -> (&'static str, &'static str, &'static str) {
    match read_mode {
        ReadMode::Public => ("public", "gateway_allowed", "public_resources"),
        ReadMode::Auto | ReadMode::Sealed => ("sealed", "native_sealed", "sealed_read"),
    }
}

pub(super) fn circle_id_of_deploy(deployer: &str, nonce: u64, payload_json: &str) -> String {
    let payload_hash = hex::encode(h256_raw_frame(
        "octra:circle_deploy_payload:v1",
        &[payload_json.as_bytes()],
    ));
    let nonce_bytes = nonce.to_be_bytes();
    let seed = h256_raw_frame(
        "octra:circle_deploy_id:v1",
        &[deployer.as_bytes(), &nonce_bytes, payload_hash.as_bytes()],
    );
    let b58 = base58::encode(&seed);
    let part = if b58.len() >= 44 {
        b58[..44].to_string()
    } else if b58.is_empty() {
        "1".repeat(44)
    } else {
        b58.repeat(44usize.div_ceil(b58.len())).chars().take(44).collect()
    };
    format!("oct{part}")
}

pub(super) fn h256_raw_frame(tag: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(tag.as_bytes());
    hasher.update(&[0]);
    for part in parts {
        hasher.update(&(part.len() as u32).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize_bytes()
}

pub(super) fn redact_code_payload(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                let redacted = match (key.as_str(), val) {
                    ("message", Value::String(message)) if message.contains("\"code_b64\"") => {
                        Value::String("{\"code_b64\":\"<redacted>\"}".to_string())
                    }
                    ("code_b64", Value::String(_)) => Value::String("<redacted>".to_string()),
                    (_, other) => redact_code_payload(other),
                };
                out.insert(key, redacted);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(redact_code_payload).collect()),
        other => other,
    }
}

pub(super) fn save_database_metadata<T: Transport>(
    db: &Database<T>,
    observed_program_info: Option<&Value>,
    owner_pubkey: &str,
    db_id: &str,
    code_hash: &str,
    code_bytes: usize,
    tx_hash: Option<String>,
) -> CliResult<Vec<String>> {
    let mut config = load_config()?;
    let uri = canonical_database_uri(db.target());
    let mut keys: Vec<String> = config
        .databases
        .iter()
        .filter_map(|(name, database)| {
            resolve_target(database, &config)
                .ok()
                .filter(|t| t.network == db.target().network && t.circle == db.target().circle)
                .map(|_| name.clone())
        })
        .collect();
    if keys.is_empty() {
        keys.push(uri.clone());
    }
    let existing = config.database_metadata.values().find(|m| {
        m.network == db.target().network && m.circle == db.target().circle
    });
    let create_tx = existing.and_then(|m| m.create_tx.clone());
    let existing_update_tx = existing.and_then(|m| m.program_update_tx.clone());
    let chain_read_mode = observed_program_info
        .and_then(|info| info.get("privacy_class").and_then(Value::as_str))
        .and_then(|pc| match pc {
            "public" => Some(ReadMode::Public),
            "sealed" => Some(ReadMode::Sealed),
            _ => None,
        });
    let existing_privacy = existing.map(|m| {
        (
            m.read_mode,
            m.privacy_class.clone(),
            m.browser_mode.clone(),
            m.resource_mode.clone(),
        )
    });
    let fallback_tuple = deploy_tuple(db.target().read_mode);
    for key in &keys {
        let entry_existing = config
            .database_metadata
            .get(key)
            .filter(|m| m.network == db.target().network && m.circle == db.target().circle)
            .map(|m| {
                (
                    m.read_mode,
                    m.privacy_class.clone(),
                    m.browser_mode.clone(),
                    m.resource_mode.clone(),
                )
            });
        let (read_mode, privacy_class, browser_mode, resource_mode) =
            if let Some(mode) = chain_read_mode {
                let (pc, bm, rm) = deploy_tuple(mode);
                (mode, pc.to_string(), bm.to_string(), rm.to_string())
            } else if let Some(prev) = entry_existing.or_else(|| existing_privacy.clone()) {
                prev
            } else {
                (
                    db.target().read_mode,
                    fallback_tuple.0.to_string(),
                    fallback_tuple.1.to_string(),
                    fallback_tuple.2.to_string(),
                )
            };
        config.database_metadata.insert(
            key.clone(),
            DatabaseMetadata {
                uri: uri.clone(),
                network: db.target().network.clone(),
                circle: db.target().circle.clone(),
                read_mode,
                privacy_class,
                browser_mode,
                resource_mode,
                owner: db.caller().to_string(),
                owner_pubkey: owner_pubkey.to_string(),
                db_id: db_id.to_string(),
                code_hash: code_hash.to_string(),
                code_bytes,
                create_tx: create_tx.clone(),
                program_update_tx: tx_hash.clone().or_else(|| existing_update_tx.clone()),
            },
        );
    }
    write_config(&config)?;
    Ok(keys)
}

pub(super) fn find_project_file(relative: &str) -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(root) = env::var("OCTRA_SQLITE_ROOT") {
        roots.push(PathBuf::from(root));
    }
    if let Ok(cwd) = env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        roots.push(dir.to_path_buf());
    }
    roots.into_iter().map(|r| r.join(relative)).find(|p| p.is_file())
}

fn create_private_dir(path: &Path) -> CliResult<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restricting {}", path.display()))?;
    Ok(())
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> CliResult<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    crate::private_file::write_new(path, bytes)
        .with_context(|| format!("writing {}", path.display()))
}

fn create_private_json(path: &Path, value: &Value) -> CliResult<()> {
    let text = serde_json::to_string_pretty(value)? + "\n";
    write_private_bytes(path, text.as_bytes())
}

fn replace_private_json(path: &Path, value: &Value) -> CliResult<()> {
    let text = serde_json::to_string_pretty(value)? + "\n";
    crate::private_file::atomic_replace(path, text.as_bytes())
        .with_context(|| format!("replacing {} atomically", path.display()))
}

fn sanitize_path_component(value: &str) -> String {
    let out: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if out.is_empty() { "unknown".to_string() } else { out }
}

fn json_u64_relaxed(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn utc_date_label(timestamp: u64) -> String {
    let z = (timestamp / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}{month:02}{day:02}")
}

#[cfg(test)]
pub(super) fn create_circle_for_test<T: Transport>(
    network_client: &NetworkClient<T>,
    network: &str,
    read_mode: ReadMode,
    shell_ou: Option<Ou>,
    program_ou: Ou,
) -> CliResult<()> {
    create_circle(network_client, false, network, read_mode, shell_ou, program_ou).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(code_hash: &str, generation: u64, sequence: u64) -> UpgradeSnapshot {
        UpgradeSnapshot {
            program_info: json!({ "code_hash": code_hash, "owner": "octOwner" }),
            storage: json!({ "generation": generation, "page_count": 2, "file_bytes": 8192 }),
            auth: AuthInfo {
                configured: true,
                owner_pubkey: Some("aa".repeat(32)),
                db_id: "bb".repeat(32),
                owner_sequence: Some(sequence),
            },
            sqlite_version: Some(SQLITE_VERSION.to_string()),
            sqlite_version_error: None,
            code_hash: code_hash.to_string(),
            code_bytes: Some(EXPECTED_WASM_BYTES as u64),
            storage_generation: Some(generation),
            owner_sequence: Some(sequence),
        }
    }

    #[test]
    fn rollback_guard_blocks_identity_drift_and_detects_post_upgrade_writes() {
        let manifest = json!({
            "schema": UPGRADE_BUNDLE_SCHEMA,
            "from": {
                "code_hash": "oldhash",
                "auth": { "owner_pubkey": "aa".repeat(32), "db_id": "bb".repeat(32), "owner_sequence": 5 },
                "storage": { "generation": 10 }
            },
            "to": { "code_hash": "newhash" },
            "rollback": { "clean": true, "guard": { "owner_sequence": 5, "storage_generation": 10 } }
        });
        assert!(!evaluate_rollback_guard(&manifest, &sample_snapshot("newhash", 10, 5)).unwrap());
        assert!(evaluate_rollback_guard(&manifest, &sample_snapshot("newhash", 11, 5)).unwrap());
        assert!(evaluate_rollback_guard(&manifest, &sample_snapshot("wronghash", 10, 5)).is_err());
    }

    #[test]
    fn pre_submit_rollback_recheck_aborts_if_generation_drifts() {
        let reviewed = sample_snapshot("newhash", 10, 5);
        let drifted = sample_snapshot("newhash", 11, 5);
        let mut submitted = false;
        let err = submit_rollback_if_unchanged(
            &reviewed,
            || Ok(drifted),
            || {
                submitted = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(!submitted);
        assert!(err.to_string().contains("generation changed"));
    }

    #[test]
    fn redact_code_payload_strips_nested_code_b64_recursively() {
        let input = json!({
            "tx_hash": "abc",
            "transaction": {
                "message": "{\"code_b64\":\"AAAA\"}",
                "nested": [{ "code_b64": "BBBB" }]
            }
        });
        let redacted = redact_code_payload(input);
        assert_eq!(redacted["transaction"]["message"], "{\"code_b64\":\"<redacted>\"}");
        assert_eq!(redacted["transaction"]["nested"][0]["code_b64"], "<redacted>");
    }

    #[test]
    fn recovered_wasm_provenance_accepts_personalized_bundled_and_rejects_forged() {
        let mut wasm = embedded_wasm_bytes().unwrap().to_vec();
        let owner = [0x11u8; 32];
        let db_id = [0x22u8; 32];
        patch_wasm_auth_bytes(&mut wasm, &owner, &db_id).unwrap();
        let auth = AuthInfo {
            configured: true,
            owner_pubkey: Some(hex::encode(owner)),
            db_id: hex::encode(db_id),
            owner_sequence: Some(1),
        };
        assert!(verify_recovered_wasm_catalog_provenance(&wasm, &auth));
        assert!(verify_rollback_wasm_identity_and_provenance(&wasm, &auth).is_ok());
        wasm[0] ^= 0xff;
        assert!(!verify_recovered_wasm_catalog_provenance(&wasm, &auth));
        assert!(verify_rollback_wasm_identity_and_provenance(&wasm, &auth).is_err());

        // Arbitrary small WASM without db_id / owner_pubkey fails rollback provenance check.
        assert!(verify_rollback_wasm_identity_and_provenance(b"\0asm\x01\0\0\0", &auth).is_err());
    }

    #[test]
    fn resume_empty_guard_fails_closed_on_missing_or_contradictory_program_info() {
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "has_program": true, "code_bytes": 542326})
        ).is_err());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner"})
        ).is_err());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "code_hash": "0"})
        ).is_err());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "code_hash": 123})
        ).is_err());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "code_hash": null})
        ).is_err());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "has_program": false})
        ).is_err());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "code_hash": null, "has_program": false, "code_bytes": 0})
        ).is_ok());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "code_hash": "", "has_program": false, "code_bytes": 0})
        ).is_ok());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "code_hash": "0".repeat(64)})
        ).is_ok());
        assert!(ensure_circle_empty_for_resume(
            "octABC",
            "oct://mainnet/octABC",
            &json!({"owner": "octOwner", "has_program": false, "code_bytes": 0})
        ).is_ok());
    }

    #[test]
    fn upgrade_guard_rejects_intervening_program_change_and_missing_counters() {
        let a = sample_snapshot("hash_a", 10, 5);
        let b = sample_snapshot("hash_b", 10, 5);
        assert!(ensure_upgrade_guard_unchanged(&a, &b, "pre-upgrade").is_err());

        let mut none_counters = sample_snapshot("hash_a", 10, 5);
        none_counters.storage_generation = None;
        none_counters.owner_sequence = None;
        assert!(ensure_upgrade_guard_unchanged(&none_counters, &none_counters, "pre-upgrade").is_err());
    }

    #[test]
    fn db_id_generation_includes_random_entropy_across_calls() {
        let base = embedded_wasm_bytes().unwrap();
        let mut w1 = base.to_vec();
        let mut w2 = base.to_vec();
        let p1 = patch_wasm_auth_for_owner_key(&mut w1, "devnet", "octOwner", &[7u8; 32]).unwrap();
        let p2 = patch_wasm_auth_for_owner_key(&mut w2, "devnet", "octOwner", &[7u8; 32]).unwrap();
        assert_ne!(p1.db_id_hex, p2.db_id_hex);
    }

    #[test]
    fn wait_for_program_info_retries_past_stale_hash() {
        #[derive(Clone)]
        struct StaleThenFresh {
            calls: std::sync::Arc<std::sync::Mutex<usize>>,
        }
        impl Transport for StaleThenFresh {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> crate::client::Result<Value> {
                assert_eq!(method, "octra_circleProgramInfo");
                let mut n = self.calls.lock().unwrap();
                *n += 1;
                let hash = if *n == 1 { "old_hash" } else { "new_hash" };
                Ok(json!({ "code_hash": hash }))
            }
        }
        let calls = std::sync::Arc::new(std::sync::Mutex::new(0));
        let db = crate::client::ClientBuilder::new()
            .rpc("mock://rpc")
            .build_with_transport(StaleThenFresh {
                calls: std::sync::Arc::clone(&calls),
            })
            .unwrap()
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        let info = wait_for_program_info_with_delay(&db, "new_hash", 3, std::time::Duration::ZERO).unwrap();
        assert_eq!(info["code_hash"], "new_hash");
        assert_eq!(*calls.lock().unwrap(), 2);
    }
}
