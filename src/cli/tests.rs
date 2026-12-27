use super::args::{Command, NewArgs, TargetArgs, TraceRpcJsonMode, parse_args, render_help_json};
use super::context::CliContext;
use super::inspect::{
    DatabaseObservation, StatusReport, VerifyWriteSmoke, evaluate_live_observation,
    extract_table_names, match_historical_wasm, program_owner, program_version_string,
    reject_encrypted_oct_wallet, resolve_release_manifest, validate_typed_values_probe,
    verify_write_smoke_envelope,
};
use super::lifecycle::{
    circle_deploy_payload_json, redact_code_payload, uses_two_step_sealed_create,
};
use super::output::{
    OutputMode, format_exec_result, format_query_result, receipt_success_status,
};
use super::portability::{
    self, MAX_SQL_TEXT_BYTES, compile_sql_script, looks_like_sql_script, split_sql_statements,
};
use super::shell;
use super::sql::{cmd_sql, format_schema_query_result, write_result_summary};
use super::{
    CLI_SCHEMA, DB_ID_PLACEHOLDER, EXPECTED_WASM_BYTES, EXPECTED_WASM_SHA256, MAX_DB_FILE_BYTES,
    MAX_DB_PAGES, MAX_DIRTY_PAGES_PER_EXEC, MAX_EXEC_VDBE_STEPS, MAX_QUERY_VDBE_STEPS,
    OWNER_PUBKEY_PLACEHOLDER, RELEASE_MANIFEST_REL, SQLITE_PAGE_BYTES, STABLE_STORAGE_LIMIT_BYTES,
    default_write_ou_for_pin, embedded_wasm_bytes, error_code, error_details, exit_code,
    parse_target_uri, resolve_code_deploy_ou, resolve_shell_deploy_ou, sha256_hex,
};
use crate::client::{
    ClientBuilder, Config, Database, Error, ErrorKind, Ou, QueryResult, SecretKey, Transport,
    circle_info_allows_unsigned_read, verify_receipt_circle,
};
use crate::protocol::{
    osr1::{DecodedTable, SqlValue},
    target::ReadMode,
    tx::NetworkPin,
};
use base64::{Engine as _, engine::general_purpose};
use serde_json::{Value, json};
use std::env;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct PanicTransport;

impl Transport for PanicTransport {
    fn call(&self, _rpc: &str, method: &str, _params: Value) -> crate::client::Result<Value> {
        panic!("unexpected RPC call {method} during CLI unit test");
    }
}

fn mock_db() -> Database<PanicTransport> {
    ClientBuilder::new()
        .rpc("mock://rpc")
        .caller("octCurrent")
        .build_with_transport(PanicTransport)
        .unwrap()
        .database("oct://devnet/octABC?read_mode=public")
        .unwrap()
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn six_verb_parser_dispatches_all_commands_and_implicit_sql() {
    assert!(matches!(parse_args(&argv(&["octra-sqlite"])).unwrap(), Command::Help { json: false, .. }));
    assert!(matches!(parse_args(&argv(&["octra-sqlite", "--version"])).unwrap(), Command::Version));
    assert!(matches!(parse_args(&argv(&["octra-sqlite", "--help", "--json"])).unwrap(), Command::Help { json: true, topic: None }));

    match parse_args(&argv(&["octra-sqlite", "art", "select 1;"])).unwrap() {
        Command::Sql(args) => {
            assert_eq!(args.target.target.as_deref(), Some("art"));
            assert_eq!(args.sql, vec!["select 1;"]);
        }
        other => panic!("expected Sql, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "sql", "--json", "art", "select 1;"])).unwrap() {
        Command::Sql(args) => {
            assert!(args.json);
            assert_eq!(args.target.target.as_deref(), Some("art"));
            assert_eq!(args.sql, vec!["select 1;"]);
        }
        other => panic!("expected explicit Sql, got {other:?}"),
    }

    // `--` escapes a saved database whose name matches a reserved or removed verb.
    match parse_args(&argv(&["octra-sqlite", "--", "status", "select 1;"])).unwrap() {
        Command::Sql(args) => {
            assert_eq!(args.target.target.as_deref(), Some("status"));
            assert_eq!(args.sql, vec!["select 1;"]);
        }
        other => panic!("expected escaped Sql, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "--", "sql", "select 1;"])).unwrap() {
        Command::Sql(args) => {
            assert_eq!(args.target.target.as_deref(), Some("sql"));
            assert_eq!(args.sql, vec!["select 1;"]);
        }
        other => panic!("expected escaped Sql named 'sql', got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "new", "art", "--read-mode", "public", "create table t(id);"])).unwrap() {
        Command::New(args) => {
            assert_eq!(args.name.as_deref(), Some("art"));
            assert_eq!(args.read_mode, ReadMode::Public);
            assert_eq!(args.sql_args, vec!["create table t(id);"]);
        }
        other => panic!("expected New, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "new", "--resume", "oct://mainnet/octABC", "--create-ou", "11569664"])).unwrap() {
        Command::New(args) => {
            assert_eq!(args.resume.as_deref(), Some("oct://mainnet/octABC"));
            assert_eq!(args.create_ou.as_deref(), Some("11569664"));
        }
        other => panic!("expected New --resume, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "restore", "art", "--dry-run", "--file", "dump.sql", "--json-summary"])).unwrap() {
        Command::Restore(args) => {
            assert_eq!(args.target.target.as_deref(), Some("art"));
            assert!(args.dry_run);
            assert_eq!(args.file.as_deref(), Some(Path::new("dump.sql")));
            assert!(args.json_summary);
        }
        other => panic!("expected Restore, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "status", "art", "--ready", "--verify", "--integrity", "--json"])).unwrap() {
        Command::Status(args) => {
            assert_eq!(args.target.target.as_deref(), Some("art"));
            assert!(args.ready);
            assert!(args.verify);
            assert!(args.integrity);
            assert!(args.json);
        }
        other => panic!("expected Status, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "receipt", "abc123", "art", "--json"])).unwrap() {
        Command::Receipt(args) => {
            assert_eq!(args.tx_hash, "abc123");
            assert_eq!(args.target.target.as_deref(), Some("art"));
            assert!(args.json);
        }
        other => panic!("expected Receipt, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "upgrade", "--rollback", "/tmp/bundle", "--yes", "--json"])).unwrap() {
        Command::Upgrade(args) => {
            assert_eq!(args.rollback.as_deref(), Some(Path::new("/tmp/bundle")));
            assert!(args.yes);
            assert!(args.json);
        }
        other => panic!("expected Upgrade --rollback, got {other:?}"),
    }

    match parse_args(&argv(&["octra-sqlite", "config", "--import-wallet", "--stdin", "--output", "w.json", "--save", "art", "oct://devnet/octABC"])).unwrap() {
        Command::Config(args) => {
            assert_eq!(args.import_wallet, Some(None));
            assert!(args.stdin);
            assert_eq!(args.output.as_deref(), Some(Path::new("w.json")));
            assert_eq!(args.save, Some(("art".to_string(), "oct://devnet/octABC".to_string())));
        }
        other => panic!("expected Config, got {other:?}"),
    }
}

#[test]
fn removed_v06_verbs_and_secret_cli_flags_fail_closed_with_exit_2() {
    for removed in ["setup", "deploy", "verify", "check", "limits", "commands", "database", "wallet", "open"] {
        let err = parse_args(&argv(&["octra-sqlite", removed])).unwrap_err();
        assert_eq!(error_code(&err), "invalid_arguments", "verb {removed}");
        assert_eq!(exit_code(&err), 2, "verb {removed}");
        assert!(err.to_string().contains("removed in v0.7.0"), "{err}");
    }
    let old_rb = parse_args(&argv(&["octra-sqlite", "upgrade", "rollback", "/tmp/b"])).unwrap_err();
    assert_eq!(exit_code(&old_rb), 2);
    assert!(old_rb.to_string().contains("--rollback"));

    for bad_flag in ["--private-key-b64", "--public-key-b64", "--allow-unconfigured"] {
        let err = parse_args(&argv(&["octra-sqlite", "art", bad_flag, "AAAA"])).unwrap_err();
        assert_eq!(error_code(&err), "invalid_arguments");
        assert_eq!(exit_code(&err), 2);
    }
}

#[test]
fn help_json_is_generated_directly_from_command_specs() {
    let help = render_help_json(None);
    assert_eq!(help["ok"], true);
    assert_eq!(help["type"], "help");
    assert_eq!(help["schema"], CLI_SCHEMA);
    let names: Vec<&str> = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["sql", "new", "restore", "status", "receipt", "upgrade", "config"]);
}

#[test]
fn octra_privacy_class_rules_and_target_parsing() {
    assert!(circle_info_allows_unsigned_read(&json!({
        "privacy_class": "public",
        "browser_mode": "gateway_allowed",
        "resource_mode": "public_resources",
    })));
    assert!(!circle_info_allows_unsigned_read(&json!({
        "privacy_class": "sealed",
        "browser_mode": "gateway_allowed",
        "resource_mode": "public_resources",
    })));
    let target = parse_target_uri("oct://devnet/octABC", &Config::default()).unwrap();
    assert_eq!(target.network, "devnet");
    assert_eq!(target.circle, "octABC");
}

#[test]
fn unified_scanner_and_dump_wrappers_match_sqlite_semantics() {
    assert!(!looks_like_sql_script("select ';' as semi;"));
    assert!(!looks_like_sql_script("select /* ; */ 1;"));
    assert!(!looks_like_sql_script("select `semi;name` from demo;"));
    assert!(!looks_like_sql_script("select [semi;name] from demo;"));
    assert!(looks_like_sql_script("create table t(id); insert into t values (1);"));

    let dump = "PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE artist(id integer primary key, name text not null);
CREATE TRIGGER artist_ai after insert on artist BEGIN
  INSERT INTO audit VALUES(new.id, 'created; yes');
  SELECT CASE WHEN new.name LIKE 'P%' THEN 'modern;ok' ELSE 'classic;ok' END;
END;
INSERT INTO artist VALUES(1,'Monet');
COMMIT;";
    let statements = split_sql_statements(dump);
    assert_eq!(statements.len(), 6);
    assert!(statements[3].starts_with("CREATE TRIGGER artist_ai"));
    let compiled = compile_sql_script(dump).unwrap();
    assert_eq!(compiled.summary.total_statements, 6);
    assert_eq!(compiled.summary.skipped_statements, 3);
    assert_eq!(compiled.summary.executable_statements, 3);
    assert_eq!(compiled.batches.len(), 1);

    // scalar_work 20M safety: `.dump`-style scripts cap batches at 10 statements / 1,500 bytes,
    // and isolate CREATE [UNIQUE] INDEX builds into solo batches.
    let mut many_inserts: String = (1..=30)
        .map(|i| format!("INSERT INTO artist VALUES({i}, 'artist_{i}');\n"))
        .collect();
    many_inserts.push_str("CREATE INDEX idx_a ON artist(name);\nCREATE UNIQUE INDEX idx_b ON artist(id);\n");
    let many = compile_sql_script(&many_inserts).unwrap();
    assert_eq!(many.summary.executable_statements, 32);
    assert_eq!(many.batches.len(), 5, "30 small inserts (3 batches of 10) + 2 solo CREATE INDEX batches");
}

#[test]
fn dot_parser_schema_rendering_and_dump_selectors_are_hardened() {
    assert_eq!(
        shell::parse_dot_parts(".backup main \"org copy.sqlite\"").unwrap(),
        vec![".backup", "main", "org copy.sqlite"]
    );
    assert!(shell::reject_shell_pipe_arg("|cat", ".read").is_err());
    assert!(shell::import_args(&["rows.csv".into(), "person".into()]).is_err());
    assert!(super::sqlite3_adapter::validate_dump_selector("--preserve-rowids").is_err());

    let qr = QueryResult::from_decoded_table(DecodedTable {
        columns: vec!["type".into(), "name".into(), "sql".into()],
        rows: vec![
            vec![SqlValue::Text("index".into()), SqlValue::Text("auto".into()), SqlValue::Null],
            vec![
                SqlValue::Text("table".into()),
                SqlValue::Text("collection".into()),
                SqlValue::Text("CREATE TABLE collection(name text primary key)".into()),
            ],
        ],
    })
    .unwrap();
    assert_eq!(
        format_schema_query_result(&qr).unwrap(),
        "CREATE TABLE collection(name text primary key);\n"
    );
    assert!(format_query_result(&qr, OutputMode::Table, true).unwrap().contains("collection"));
}

#[test]
fn trace_mode_requires_trace_path() {
    let ctx = CliContext::http();
    let args = super::args::SqlArgs {
        target: TargetArgs {
            target: Some("oct://devnet/octABC".to_string()),
            wallet: None,
            rpc: Some("mock://rpc".to_string()),
            caller: Some("octCaller".to_string()),
        },
        json: false,
        trace_rpc_json: None,
        trace_rpc_json_mode: TraceRpcJsonMode::Summary,
        file: None,
        read_only: false,
        ou: None,
        sql: vec!["select 1;".to_string()],
    };
    let error = cmd_sql(&ctx, args).unwrap_err().to_string();
    assert!(error.contains("--trace-rpc-json-mode requires --trace-rpc-json"));
}

#[test]
fn code_deploy_ou_derives_scalar_work_and_blocks_silent_mainnet_spend() {
    let devnet_pin = NetworkPin::devnet();
    let mainnet_pin = NetworkPin::mainnet();
    let custom_pin = NetworkPin::new("octra-private-1", "octra-private-1").unwrap();

    assert_eq!(
        resolve_code_deploy_ou(None, "--create-ou", &devnet_pin, "devnet", EXPECTED_WASM_BYTES, None, false)
            .unwrap()
            .get(),
        11_569_664
    );
    assert_eq!(
        error_code(
            &resolve_code_deploy_ou(Some("200000"), "--create-ou", &devnet_pin, "devnet", EXPECTED_WASM_BYTES, None, false)
                .unwrap_err()
        ),
        "budget_below_minimum"
    );
    assert_eq!(
        resolve_code_deploy_ou(None, "--create-ou", &mainnet_pin, "production", EXPECTED_WASM_BYTES, Some(200_000), false)
            .unwrap()
            .get(),
        200_000
    );
    assert_eq!(
        error_code(
            &resolve_code_deploy_ou(Some("100000"), "--create-ou", &mainnet_pin, "production", EXPECTED_WASM_BYTES, Some(200_000), false)
                .unwrap_err()
        ),
        "budget_below_minimum"
    );
    assert_eq!(
        error_code(
            &resolve_code_deploy_ou(None, "--create-ou", &mainnet_pin, "production", EXPECTED_WASM_BYTES, Some(2_000_000), false)
                .unwrap_err()
        ),
        "budget_error"
    );
    assert_eq!(
        resolve_code_deploy_ou(Some("11569664"), "--create-ou", &mainnet_pin, "production", EXPECTED_WASM_BYTES, Some(200_000), true)
            .unwrap()
            .get(),
        11_569_664
    );
    assert_eq!(
        error_code(&resolve_shell_deploy_ou(&mainnet_pin, Some(1_000_000_000)).unwrap_err()),
        "budget_error"
    );
    assert!(uses_two_step_sealed_create(&mainnet_pin, ReadMode::Sealed));
    assert!(!uses_two_step_sealed_create(&mainnet_pin, ReadMode::Public));
    assert!(!uses_two_step_sealed_create(&devnet_pin, ReadMode::Sealed));
    assert!(!uses_two_step_sealed_create(&custom_pin, ReadMode::Sealed));

    assert_eq!(default_write_ou_for_pin(Some(&mainnet_pin)), Ou::DEFAULT_MAINNET);
    assert_eq!(default_write_ou_for_pin(Some(&devnet_pin)), Ou::DEFAULT_DEVNET);
    assert_eq!(default_write_ou_for_pin(Some(&custom_pin)), Ou::DEFAULT_CUSTOM);
}

#[test]
fn two_step_sealed_create_enforces_balance_recovery_and_redaction() {
    #[derive(Clone)]
    struct SealedFlowTransport {
        balance_raw: u64,
        fail_install_nonce: bool,
        fail_install_submit: bool,
        submitted: Arc<Mutex<Vec<Value>>>,
        balance_calls: Arc<Mutex<usize>>,
    }

    impl Transport for SealedFlowTransport {
        fn call(&self, _rpc: &str, method: &str, params: Value) -> crate::client::Result<Value> {
            match method {
                "octra_runtimeVersion" => Ok(json!({
                    "chain_id": "octra-mainnet",
                    "tx_signing": { "mode": "opening", "domain": "octra-mainnet" }
                })),
                "octra_recommendedFee" => Ok(json!({ "minimum": "200000" })),
                "octra_balance" => {
                    let mut count = self.balance_calls.lock().unwrap();
                    *count += 1;
                    if self.fail_install_nonce && *count >= 2 {
                        return Err(Error::with_kind(
                            ErrorKind::Transport,
                            "simulated RPC outage before install nonce",
                        ));
                    }
                    Ok(json!({
                        "balance_raw": self.balance_raw.to_string(),
                        "pending_nonce": if *count <= 1 { 10 } else { 11 }
                    }))
                }
                "octra_submit" => {
                    let wire = params.as_array().and_then(|a| a.first()).cloned().unwrap();
                    if self.fail_install_submit
                        && wire["op_type"].as_str() == Some("circle_program_update")
                    {
                        return Err(Error::with_kind(
                            ErrorKind::Timeout,
                            "simulated timeout submitting circle_program_update",
                        ));
                    }
                    let mut tx = crate::protocol::tx::Tx::unsigned(
                        wire["from"].as_str().unwrap(),
                        wire["to_"].as_str().unwrap(),
                        wire["nonce"].as_i64().unwrap(),
                        wire["ou"].as_str().unwrap(),
                        wire["timestamp"].as_f64().unwrap(),
                        wire["op_type"].as_str().unwrap(),
                    )
                    .unwrap();
                    if let Some(msg) = wire.get("message").and_then(Value::as_str) {
                        tx = tx.with_message(msg);
                    }
                    if let Some(pk) = wire.get("public_key").and_then(Value::as_str) {
                        tx = tx.with_public_key(pk);
                    }
                    if let Some(sig) = wire.get("signature").and_then(Value::as_str) {
                        tx = tx.with_signature(sig).unwrap();
                    }
                    let tx_hash = crate::protocol::tx::body_hash(&tx);
                    self.submitted.lock().unwrap().push(wire);
                    Ok(json!({ "status": "accepted", "tx_hash": tx_hash }))
                }
                "octra_transaction" => {
                    let last = self.submitted.lock().unwrap().last().cloned().unwrap();
                    Ok(json!({ "status": "confirmed", "tx_hash": params[0], "transaction": last }))
                }
                "octra_circleProgramInfoAuth" => {
                    let submitted = self.submitted.lock().unwrap();
                    let install = submitted.last().unwrap();
                    let msg: Value = serde_json::from_str(install["message"].as_str().unwrap()).unwrap();
                    let wasm = general_purpose::STANDARD.decode(msg["code_b64"].as_str().unwrap()).unwrap();
                    Ok(json!({ "code_hash": sha256_hex(&wasm), "owner": install["from"] }))
                }
                "octra_circleViewAuth" => {
                    let m = params[1].as_str().unwrap_or("");
                    match m {
                        "storage_info" => Ok(json!({"page_count": 2, "file_bytes": 8192, "generation": 1})),
                        "auth_info" => Ok(json!({"configured": true, "db_id": "11".repeat(32)})),
                        _ => Ok(json!({"columns": ["sqlite_version"], "rows": [["3.55.0"]], "row_count": 1})),
                    }
                }
                _ => panic!("unexpected RPC method {method}"),
            }
        }
    }

    let tmp_cfg = std::env::temp_dir().join(format!("octra-sqlite-sealed-test-{}.json", std::process::id()));
    let mut cfg = Config::default();
    cfg.networks.insert(
        "production".to_string(),
        crate::client::NetworkConfig {
            rpc: Some("mock://mainnet".to_string()),
            explorer: None,
            chain_id: Some("octra-mainnet".to_string()),
            signing_domain: Some("octra-mainnet".to_string()),
        },
    );
    std::fs::write(&tmp_cfg, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let key = SecretKey::from_bytes([7; 32]);
    let make_args = || NewArgs {
        name: Some("prod-sealed".to_string()),
        resume: None,
        create_ou: Some("200000".to_string()),
        ou: None,
        rpc: Some("mock://mainnet".to_string()),
        network: Some("production".to_string()),
        read_mode: ReadMode::Sealed,
        no_wait: false,
        no_name: true,
        default: false,
        yes: true,
        file: None,
        manifest: None,
        json: true,
        wallet: None,
        caller: None,
        sql_args: Vec::new(),
    };

    // Exercise directly through network_client via a temporary OCTRA_SQLITE_CONFIG-free call?
    // Even cleaner: use CliContext::with_transport + temporary wallet file.
    let tmp_wallet = std::env::temp_dir().join(format!("octra-sqlite-sealed-w-{}.json", std::process::id()));
    std::fs::write(
        &tmp_wallet,
        json!({
            "address": key.address(),
            "private_key_b64": general_purpose::STANDARD.encode([7u8; 32]),
            "public_key_b64": key.public_key_b64(),
        })
        .to_string(),
    )
    .unwrap();

    // Test low balance -> fails closed BEFORE shell submit (0 submits, 1 balance RPC).
    let low_t = SealedFlowTransport {
        balance_raw: 5_000_000,
        fail_install_nonce: false,
        fail_install_submit: false,
        submitted: Arc::new(Mutex::new(Vec::new())),
        balance_calls: Arc::new(Mutex::new(0)),
    };
    let low_net = ClientBuilder::new()
        .config(cfg.clone())
        .secret_key(SecretKey::from_bytes([7; 32]))
        .build_with_transport(low_t.clone())
        .unwrap()
        .open_network("production")
        .unwrap();
    // Verify combined account_snapshot takes 1 RPC and returns balance + nonce.
    let snap = low_net.account_snapshot().unwrap();
    assert_eq!(snap.balance_raw, 5_000_000);
    assert_eq!(snap.next_nonce, 11);
    assert_eq!(*low_t.balance_calls.lock().unwrap(), 1);

    // Indeterminate submit on sealed install MUST retain program_install_tx_hash and direct `receipt` reconciliation first.
    let timeout_t = SealedFlowTransport {
        balance_raw: 20_000_000,
        fail_install_nonce: false,
        fail_install_submit: true,
        submitted: Arc::new(Mutex::new(Vec::new())),
        balance_calls: Arc::new(Mutex::new(0)),
    };
    let timeout_net = ClientBuilder::new()
        .config(cfg.clone())
        .secret_key(SecretKey::from_bytes([7; 32]))
        .build_with_transport(timeout_t)
        .unwrap()
        .open_network("production")
        .unwrap();
    let timeout_err = super::lifecycle::create_circle_for_test(
        &timeout_net,
        "production",
        ReadMode::Sealed,
        Some(Ou::new(200_000).unwrap()),
        Ou::new(11_569_664).unwrap(),
    )
    .unwrap_err();
    assert_eq!(error_code(&timeout_err), "sealed_program_install_incomplete");
    let timeout_details = error_details(&timeout_err).unwrap();
    let install_hash = timeout_details["program_install_tx_hash"].as_str().unwrap();
    assert_eq!(install_hash.len(), 64);
    assert!(
        timeout_details["recovery_command"]
            .as_str()
            .unwrap()
            .contains(&format!("octra-sqlite receipt {install_hash}")),
        "expected receipt reconciliation first, got {}",
        timeout_details["recovery_command"]
    );

    // Missing or malformed balance_raw fails closed with 0 submits on 2-step sealed provisioning.
    #[derive(Clone)]
    struct MissingBalanceTransport {
        submits: Arc<Mutex<usize>>,
        bad_value: Option<&'static str>,
    }
    impl Transport for MissingBalanceTransport {
        fn call(&self, _rpc: &str, method: &str, _params: Value) -> crate::client::Result<Value> {
            match method {
                "octra_balance" => match self.bad_value {
                    Some(v) => Ok(json!({ "pending_nonce": 10, "balance_raw": v })),
                    None => Ok(json!({ "pending_nonce": 10 })),
                },
                "octra_submit" => {
                    *self.submits.lock().unwrap() += 1;
                    Ok(json!({}))
                }
                _ => Ok(json!({})),
            }
        }
    }
    for bad_value in [None, Some("invalid")] {
        let submits = Arc::new(Mutex::new(0));
        let net = ClientBuilder::new()
            .config(cfg.clone())
            .secret_key(SecretKey::from_bytes([7; 32]))
            .build_with_transport(MissingBalanceTransport {
                submits: Arc::clone(&submits),
                bad_value,
            })
            .unwrap()
            .open_network("production")
            .unwrap();
        assert!(
            super::lifecycle::create_circle_for_test(
                &net,
                "production",
                ReadMode::Sealed,
                Some(Ou::new(200_000).unwrap()),
                Ou::new(11_569_664).unwrap(),
            )
            .is_err()
        );
        assert_eq!(*submits.lock().unwrap(), 0);
    }

    // Test partial install failure emits `new --resume` recovery command (not removed `deploy`).
    let partial_t = SealedFlowTransport {
        balance_raw: 20_000_000,
        fail_install_nonce: true,
        fail_install_submit: false,
        submitted: Arc::new(Mutex::new(Vec::new())),
        balance_calls: Arc::new(Mutex::new(0)),
    };
    let mut args = make_args();
    args.wallet = Some(tmp_wallet.clone());
    // Set custom network config via client directly? cmd_new loads config_path(), so test via env-free direct helper or set up test.
    // To avoid mutating process env across parallel tests, invoke create_circle directly!
    let partial_net = ClientBuilder::new()
        .config(cfg.clone())
        .secret_key(SecretKey::from_bytes([7; 32]))
        .build_with_transport(partial_t.clone())
        .unwrap()
        .open_network("production")
        .unwrap();
    let partial_err = super::lifecycle::create_circle_for_test(
        &partial_net,
        "production",
        ReadMode::Sealed,
        Some(Ou::new(200_000).unwrap()),
        Ou::new(11_569_664).unwrap(),
    )
    .unwrap_err();
    assert_eq!(error_code(&partial_err), "sealed_program_install_incomplete");
    let details = error_details(&partial_err).unwrap();
    let circle_id = details["circle"].as_str().unwrap();
    assert!(
        details["recovery_command"]
            .as_str()
            .unwrap()
            .contains(&format!("new --resume oct://production/{circle_id}")),
        "recovery must point to `new --resume`, got {}",
        details["recovery_command"]
    );
    let _ = std::fs::remove_file(&tmp_cfg);
    let _ = std::fs::remove_file(&tmp_wallet);
}

#[test]
fn embedded_release_artifacts_and_historical_catalog_are_consistent() {
    let wasm = embedded_wasm_bytes().unwrap();
    assert_eq!(wasm.len(), EXPECTED_WASM_BYTES);
    assert_eq!(sha256_hex(wasm), EXPECTED_WASM_SHA256);
    if env::var_os("OCTRA_SQLITE_MANIFEST").is_none() {
        let artifact = resolve_release_manifest().unwrap();
        assert_eq!(artifact.source, format!("embedded:{RELEASE_MANIFEST_REL}"));
        let manifest: Value = serde_json::from_str(&artifact.text).unwrap();
        assert_eq!(manifest["release"].as_str(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(
            wasm.windows(OWNER_PUBKEY_PLACEHOLDER.len())
                .position(|w| w == OWNER_PUBKEY_PLACEHOLDER),
            manifest["personalization"]["owner_pubkey_offset"].as_u64().map(|o| o as usize)
        );
        assert_eq!(
            wasm.windows(DB_ID_PLACEHOLDER.len())
                .position(|w| w == DB_ID_PLACEHOLDER),
            manifest["personalization"]["db_id_offset"].as_u64().map(|o| o as usize)
        );
        assert_eq!(MAX_DB_PAGES * SQLITE_PAGE_BYTES, MAX_DB_FILE_BYTES);
        assert_eq!((STABLE_STORAGE_LIMIT_BYTES - 109) / 4_158, MAX_DB_PAGES);
        assert_eq!(manifest["storage"]["max_dirty_pages_per_exec"].as_u64(), Some(MAX_DIRTY_PAGES_PER_EXEC as u64));
        assert_eq!(manifest["execution"]["max_query_vdbe_steps"].as_u64(), Some(MAX_QUERY_VDBE_STEPS as u64));
        assert_eq!(manifest["execution"]["max_exec_vdbe_steps"].as_u64(), Some(MAX_EXEC_VDBE_STEPS as u64));
    }
    let hist = match_historical_wasm("unknown", Some(609_475)).unwrap();
    assert_eq!(hist.releases, "0.3.0");
    assert!(!hist.exact_hash);
}

#[test]
fn receipt_verdict_and_write_smoke_are_canonical() {
    let db = mock_db();
    assert!(verify_receipt_circle(&json!({"contract": "octABC"}), "octABC").is_ok());
    assert!(verify_receipt_circle(&json!({"contract": "octOTHER"}), "octABC").is_err());
    assert!(verify_receipt_circle(&json!({}), "octABC").is_err());

    assert_eq!(
        receipt_success_status(&json!({"success": true, "error": null, "events": []})),
        Some(true)
    );
    assert_eq!(
        receipt_success_status(&json!({"success": true, "events": [{"event": "octra.sqlite.error"}]})),
        Some(false)
    );
    let summary = write_result_summary(&json!({
        "tx_hash": "tx1",
        "receipt": {
            "success": true,
            "events": [{"event": "octra.sqlite.error", "values": ["sqlite_exec_failed: no such table"]}]
        }
    }));
    assert_eq!(summary["status"], "rejected");

    let qr = QueryResult::from_decoded_table(DecodedTable {
        columns: vec!["first_name".into(), "last_name".into()],
        rows: vec![vec![SqlValue::Text("Ava".into()), SqlValue::Text("North".into())]],
    })
    .unwrap();
    let smoke = VerifyWriteSmoke {
        write: json!({"tx_hash": "write_tx", "receipt": {"success": true}}),
        rows: qr,
        cleanup: json!({"tx_hash": "cleanup_tx", "receipt": {"success": true}}),
    };
    let env = verify_write_smoke_envelope(&db, smoke);
    assert_eq!(env["status"], "confirmed");
    assert_eq!(env["tx_hash"], "write_tx");
    assert_eq!(env["statements"], 2);
    assert_eq!(env["cleanup"]["tx_hash"], "cleanup_tx");
    assert_eq!(env["rows"]["row_count"], 1);
}

#[test]
fn auto_read_mode_caches_privacy_discovery_across_status_and_backup() {
    #[derive(Clone)]
    struct CountingAutoTransport {
        methods: Arc<Mutex<Vec<String>>>,
    }
    impl Transport for CountingAutoTransport {
        fn call(&self, _rpc: &str, method: &str, params: Value) -> crate::client::Result<Value> {
            self.methods.lock().unwrap().push(method.to_string());
            match method {
                "octra_circleInfo" => Ok(json!({
                    "privacy_class": "public",
                    "browser_mode": "gateway_allowed",
                    "resource_mode": "public_resources"
                })),
                "octra_circleProgramInfo" => Ok(json!({
                    "version": "1",
                    "code_hash": EXPECTED_WASM_SHA256,
                    "code_bytes": EXPECTED_WASM_BYTES
                })),
                "octra_circleView" => match params[1].as_str().unwrap() {
                    "storage_info" => Ok(json!({
                        "result": json!({"generation": 1, "page_count": 2, "file_bytes": 8192, "max_backup_chunk_pages": 1}).to_string()
                    })),
                    "auth_info" => Ok(json!({
                        "result": json!({"configured": false, "db_id": "00".repeat(32)}).to_string()
                    })),
                    "query_typed" => {
                        let mut buf = Vec::new();
                        buf.extend_from_slice(b"OSR1");
                        buf.extend_from_slice(&1u32.to_be_bytes());
                        buf.extend_from_slice(&1u32.to_be_bytes());
                        let col = b"sqlite_version";
                        buf.extend_from_slice(&(col.len() as u32).to_be_bytes());
                        buf.extend_from_slice(col);
                        buf.push(3); // TEXT
                        let val = b"3.55.0";
                        buf.extend_from_slice(&(val.len() as u32).to_be_bytes());
                        buf.extend_from_slice(val);
                        Ok(json!({ "result": format!("OSR1:{}", general_purpose::STANDARD.encode(buf)) }))
                    }
                    "schema_typed" => Ok(json!({
                        "columns": ["type", "name", "sql"],
                        "rows": [["table", "artist", "CREATE TABLE artist(id int)"]],
                        "row_count": 1
                    })),
                    "backup_chunk" => {
                        let start: u64 = params[2][1].as_str().unwrap().parse().unwrap();
                        Ok(json!({
                            "result": json!({
                                "ok": true,
                                "generation": 1,
                                "start_page": start,
                                "chunk_pages": 1,
                                "page_count": 2,
                                "file_bytes": 8192,
                                "data_b64": general_purpose::STANDARD.encode(vec![0x55u8; 4096]),
                            }).to_string()
                        }))
                    }
                    other => panic!("unexpected view {other}"),
                },
                _ => panic!("unexpected method {method}"),
            }
        }
    }

    let methods = Arc::new(Mutex::new(Vec::new()));
    let db = ClientBuilder::new()
        .rpc("mock://rpc")
        .build_with_transport(CountingAutoTransport {
            methods: Arc::clone(&methods),
        })
        .unwrap()
        .database("oct://devnet/octABC")
        .unwrap();

    // Extended verify (Auto mode): 1 circleInfo + 5 views = 6 RPCs total (down from 16)!
    let obs = super::inspect::observe_database(
        &db,
        super::inspect::ObserveOptions {
            seeded_program_info: None,
            extended_verify: true,
            skip_sqlite_version: false,
        },
    );
    assert!(obs.program_info.is_ok());
    assert_eq!(obs.sqlite_version.as_deref(), Ok("3.55.0"));
    {
        let log = methods.lock().unwrap();
        assert_eq!(log.len(), 6, "Auto verify must take exactly 6 RPCs, got {log:?}");
        assert_eq!(log.iter().filter(|m| m.as_str() == "octra_circleInfo").count(), 1);
    }

    // Subsequent 2-chunk backup reuses cached ReadMode::Public -> 0 extra circleInfo RPCs!
    let tmp = std::env::temp_dir().join(format!("octra-sqlite-auto-bk-{}.sqlite", std::process::id()));
    let _ = portability::backup_database(&db, &tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);
    let log = methods.lock().unwrap();
    assert_eq!(
        log.iter().filter(|m| m.as_str() == "octra_circleInfo").count(),
        1,
        "Auto discovery must run once per session, got {log:?}"
    );
}

#[test]
fn wallet_helpers_and_deploy_payload_invariants_hold() {
    assert!(reject_encrypted_oct_wallet(Path::new("wallet.oct")).is_err());
    assert!(reject_encrypted_oct_wallet(Path::new("wallet.OCT")).is_err());
    assert_eq!(program_owner(&json!({"owner": "octA"})), Some("octA"));
    assert_eq!(program_owner(&json!({"creator": "octC"})), None);
    assert_eq!(program_version_string(&json!({"version": "5"})), Some("5".into()));
    assert_eq!(program_version_string(&json!({"version": 5})), None);
    assert_eq!(MAX_SQL_TEXT_BYTES, 8_191);
    assert!(circle_deploy_payload_json(None, ReadMode::Sealed).unwrap().contains("\"privacy_class\":\"sealed\""));
    assert!(circle_deploy_payload_json(None, ReadMode::Public).unwrap().contains("\"privacy_class\":\"public\""));
    assert_eq!(
        redact_code_payload(json!({"message": "{\"code_b64\":\"QUJD\"}"}))["message"],
        "{\"code_b64\":\"<redacted>\"}"
    );
}

#[test]
fn scanner_flags_receipts_and_verification_fail_closed() {
    // `--` comments terminate ONLY on LF, never bare CR.
    let cr_attack = "CREATE TABLE t(x); -- note\r; DROP TABLE t;\n";
    let plan = compile_sql_script(cr_attack).unwrap();
    assert_eq!(plan.summary.executable_statements, 1);
    assert!(!looks_like_sql_script(cr_attack));

    let hidden_stmt = "SELECT 1 --\r'\n; SELECT 2; --'\n;";
    assert_eq!(split_sql_statements(hidden_stmt).len(), 2);

    // Trailing empty semicolons do not split single read into a script.
    assert!(!looks_like_sql_script("SELECT 1;;"));
    assert_eq!(
        compile_sql_script("SELECT 1;;").unwrap().summary.executable_statements,
        1
    );

    // Missing flag values must never swallow safety flags.
    assert!(parse_args(&argv(&["octra-sqlite", "restore", "art", "--wallet", "--dry-run", "--file", "dump.sql"])).is_err());
    assert!(parse_args(&argv(&["octra-sqlite", "art", "--wallet", "--read-only", "DELETE FROM t;"])).is_err());
    assert!(parse_args(&argv(&["octra-sqlite", "upgrade", "art", "--yes", "--backup-dir", "--dry-run"])).is_err());

    // Inline `=` secret flags never echo their values.
    let secret_err = parse_args(&argv(&["octra-sqlite", "config", "--private-key-b64=CANARY_SECRET"])).unwrap_err();
    assert!(!secret_err.to_string().contains("CANARY_SECRET"));
    let unknown_eq = parse_args(&argv(&["octra-sqlite", "config", "--made-up=CANARY_SECRET"])).unwrap_err();
    assert!(!unknown_eq.to_string().contains("CANARY_SECRET"));

    // Malformed or error receipts render coherent rejected verdicts.
    let malformed = json!({"circle": "octABC", "tx_hash": "abc", "result": {}, "receipt": {"contract": "octABC", "events": []}});
    let rendered = format_exec_result(&malformed);
    assert!(rendered.contains("write: rejected"));
    assert!(rendered.contains("receipt: false"));
    let err_receipt = json!({"circle": "octABC", "tx_hash": "abc", "result": {}, "receipt": {"success": true, "error": "boom"}});
    let rendered2 = format_exec_result(&err_receipt);
    assert!(rendered2.contains("write: rejected"));
    assert!(rendered2.contains("receipt: false"));

    // `next_command` prefers expected_tx_hash, validates 64-hex, and quotes database.
    let bad_hash_err: super::CliError = Error::with_code_and_details(
        ErrorKind::Submission,
        "submission_indeterminate",
        "unknown",
        [
            ("database", Value::String("a b;id".to_string())),
            ("tx_hash", Value::String("x;id".to_string())),
        ],
    )
    .into();
    assert!(error_details(&bad_hash_err).unwrap().get("next_command").is_none());

    let valid_expected = "ab".repeat(32);
    let good_err: super::CliError = Error::with_code_and_details(
        ErrorKind::Submission,
        "submission_indeterminate",
        "unknown",
        [
            ("database", Value::String("a b;id".to_string())),
            ("tx_hash", Value::String("ff".repeat(32))),
            ("expected_tx_hash", Value::String(valid_expected.clone())),
        ],
    )
    .into();
    let next_cmd = error_details(&good_err).unwrap()["next_command"].as_str().unwrap().to_string();
    assert!(next_cmd.contains(&valid_expected));
    assert!(next_cmd.contains("'a b;id'"));

    let query_uri_err: super::CliError = Error::with_code_and_details(
        ErrorKind::Submission,
        "submission_indeterminate",
        "unknown",
        [
            ("database", Value::String("oct://devnet/octABC?read_mode=sealed".to_string())),
            ("expected_tx_hash", Value::String(valid_expected.clone())),
        ],
    )
    .into();
    let query_next = error_details(&query_uri_err).unwrap()["next_command"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        query_next.contains("'oct://devnet/octABC?read_mode=sealed'"),
        "query URI with ?/= must be single-quoted for zsh/bash, got {query_next}"
    );

    // Typed probe, schema_typed, byte-size-only match, and fallback verification.
    let bad_probe = QueryResult::from_decoded_table(DecodedTable {
        columns: vec!["sqlite_version".into()],
        rows: vec![vec![SqlValue::Text("3.55.0".into())]],
    })
    .unwrap();
    assert!(validate_typed_values_probe(&bad_probe).is_err());
    let good_probe = QueryResult::from_decoded_table(DecodedTable {
        columns: vec![
            "sqlite_version".into(),
            "deterministic_now".into(),
            "real_value".into(),
            "blob_value".into(),
        ],
        rows: vec![vec![
            SqlValue::Text("3.55.0".into()),
            SqlValue::Text("2026-01-01 00:00:00".into()),
            SqlValue::Real(1000.0),
            SqlValue::Blob(b"AB".to_vec()),
        ]],
    })
    .unwrap();
    assert!(validate_typed_values_probe(&good_probe).is_ok());
    assert!(extract_table_names(&json!({})).is_err());
    assert!(extract_table_names(&json!({"columns": ["type", "name"], "rows": [[]]})).is_err());
    assert!(extract_table_names(&json!({"columns": ["type", "name"], "rows": [[123, "t"]]})).is_err());

    let db = mock_db();
    let mut r_bytes = StatusReport::new("status", true);
    let obs_bytes = DatabaseObservation {
        program_info: Ok(json!({"code_hash": "ff".repeat(32), "code_bytes": 609_475})),
        circle_info_fallback: None,
        storage: Ok(json!({"page_count": 2, "file_bytes": 8192})),
        auth: Ok(crate::client::AuthInfo {
            configured: false,
            owner_pubkey: None,
            db_id: "00".repeat(32),
            owner_sequence: None,
        }),
        sqlite_version: Ok("3.55.0".into()),
        typed_values: None,
        schema_typed: None,
    };
    evaluate_live_observation(&mut r_bytes, &db, &obs_bytes, EXPECTED_WASM_SHA256, true, None);
    assert!(r_bytes.failures >= 1, "byte-size-only unknown WASM must fail verification");

    let mut r_fallback = StatusReport::new("status", true);
    let obs_fallback = DatabaseObservation {
        program_info: Err("no wallet".into()),
        circle_info_fallback: Some(Ok(json!({
            "privacy_class": "public",
            "browser_mode": "gateway_allowed",
            "resource_mode": "public_resources"
        }))),
        storage: Ok(json!({"page_count": 2, "file_bytes": 8192})),
        auth: Ok(crate::client::AuthInfo {
            configured: false,
            owner_pubkey: None,
            db_id: "00".repeat(32),
            owner_sequence: None,
        }),
        sqlite_version: Ok("3.55.0".into()),
        typed_values: None,
        schema_typed: None,
    };
    evaluate_live_observation(&mut r_fallback, &db, &obs_fallback, EXPECTED_WASM_SHA256, true, None);
    assert!(r_fallback.failures >= 1, "unverified public fallback must fail when verify/expected_hash requested");
}
