#![cfg(feature = "cli")]
#![forbid(unsafe_code)]

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

fn octra_sqlite() -> Command {
    Command::new(env!("CARGO_BIN_EXE_octra-sqlite"))
}

#[test]
fn status_limits_json_is_machine_readable_without_wallet() {
    let output = octra_sqlite()
        .args(["status", "--limits", "--json"])
        .output()
        .expect("run octra-sqlite status --limits --json");
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["type"], "limits");
    assert_eq!(value["schema"], "octra-sqlite.cli.v2");
    assert_eq!(value["result"]["limit_error"], "result_limit_exceeded");
    assert_eq!(
        value["auth"]["auto_read_policy"],
        serde_json::json!({
            "field": "privacy_class",
            "public_value": "public",
        })
    );
    assert!(
        value["trace"]["modes"]
            .as_array()
            .unwrap()
            .contains(&Value::String("summary".to_string()))
    );
}

#[test]
fn help_json_lists_six_verbs_and_implicit_sql() {
    let output = octra_sqlite()
        .args(["--help", "--json"])
        .output()
        .expect("run octra-sqlite --help --json");
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["type"], "help");
    assert_eq!(value["schema"], "octra-sqlite.cli.v2");
    let names: Vec<&str> = value["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["sql", "new", "restore", "status", "receipt", "upgrade", "config"]
    );
}

#[test]
fn restore_dry_run_json_errors_keep_stable_codes_and_schema() {
    let output = octra_sqlite()
        .args(["restore", "--dry-run", "--json"])
        .stdin(Stdio::null())
        .output()
        .expect("run failing octra-sqlite restore --dry-run --json");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let value: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["type"], "error");
    assert_eq!(value["schema"], "octra-sqlite.cli.v2");
    assert_eq!(value["exit_code"], 1);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("restore requires")
    );

    let run_piped = |sql: &str| {
        let mut child = octra_sqlite()
            .args(["restore", "--dry-run", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(sql.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };

    let oversized = run_piped(&"x".repeat(8_192));
    assert_eq!(oversized.status.code(), Some(1));
    let val: Value = serde_json::from_slice(&oversized.stderr).unwrap();
    assert_eq!(val["error"]["code"], "sql_too_large");

    let tx = run_piped("savepoint before_write;");
    assert_eq!(tx.status.code(), Some(1));
    let val: Value = serde_json::from_slice(&tx.stderr).unwrap();
    assert_eq!(val["error"]["code"], "transactions_not_supported");

    let ok = run_piped("BEGIN TRANSACTION;\nCREATE TABLE t(id int);\nCOMMIT;\n");
    assert!(ok.status.success());
    let val: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["type"], "restore_dry_run");
    assert_eq!(val["syntax_checked"], false);
    assert_eq!(val["plan"]["executable_statements"], 1);
    assert_eq!(val["plan"]["skipped_statements"], 2);
}

#[test]
fn config_wallet_target_and_new_errors_keep_stable_codes() {
    let dir = std::env::temp_dir().join(format!("octra-sqlite-json-v2-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("config.json");

    let output = octra_sqlite()
        .args(["config", "--import-wallet", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["error"]["code"], "wallet_error");

    let output = octra_sqlite()
        .args(["config", "--save", "demo", "oct://devnet/octABC", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .output()
        .unwrap();
    assert!(output.status.success());
    let saved: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(saved["schema"], "octra-sqlite.cli.v2");
    assert_eq!(saved["databases"]["demo"], "oct://devnet/octABC");

    let dup = octra_sqlite()
        .args(["new", "demo", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .output()
        .unwrap();
    assert_eq!(dup.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&dup.stderr).unwrap();
    assert_eq!(value["error"]["code"], "target_error");

    let missing_wallet = dir.join("missing-wallet.json");
    let mw = octra_sqlite()
        .args(["new", "fresh", "--json", "--wallet"])
        .arg(&missing_wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(mw.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&mw.stderr).unwrap();
    assert_eq!(value["error"]["code"], "wallet_error");

    // Legacy unscoped OCTRA_SQLITE_WRITE_OU must fail closed.
    let legacy = octra_sqlite()
        .args(["new", "demo2", "--json", "create table t(id integer);"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env("OCTRA_PRIVATE_KEY_B64", "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=")
        .env("OCTRA_SQLITE_WRITE_OU", "15000000")
        .output()
        .unwrap();
    assert_eq!(legacy.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&legacy.stderr).unwrap();
    assert_eq!(err["error"]["code"], "budget_error");
    assert!(err["error"]["message"].as_str().unwrap().contains("OCTRA_SQLITE_DEVNET_WRITE_OU"));

    // status --local --json with missing explicit wallet exits 1 with ok:false.
    let st = octra_sqlite()
        .args(["status", "--local", "--json", "--wallet"])
        .arg(&missing_wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(1));
    let st_json: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_json["ok"], false);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn removed_verbs_and_bad_flags_emit_json_envelope_and_exit_code_2() {
    for removed in ["deploy", "setup", "verify", "check", "limits", "commands", "database", "wallet", "open"] {
        let out = octra_sqlite()
            .args([removed, "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "verb {removed}");
        assert!(out.stdout.is_empty());
        let value: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["type"], "error");
        assert_eq!(value["schema"], "octra-sqlite.cli.v2");
        assert_eq!(value["exit_code"], 2);
        assert_eq!(value["error"]["code"], "invalid_arguments");
    }

    let bad_flag = octra_sqlite()
        .args(["art", "--definitely-not-a-flag", "--json"])
        .output()
        .unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));

    let version = octra_sqlite().args(["--version"]).output().unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));
}
