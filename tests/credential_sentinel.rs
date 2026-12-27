#![cfg(feature = "cli")]
#![forbid(unsafe_code)]

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use octra_sqlite::SecretKey;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const CANARY_SEED: [u8; 32] = [
    0x3a, 0x7c, 0x91, 0x04, 0xe8, 0x55, 0x19, 0xbf, 0x42, 0xd7, 0x60, 0x2b, 0x8f, 0x13, 0xa6,
    0x59, 0xc0, 0x77, 0x2e, 0x94, 0x11, 0xf3, 0x68, 0x0d, 0xba, 0x45, 0x83, 0x29, 0xe1, 0x50,
    0x7f, 0xce,
];

fn canary_needles() -> Vec<String> {
    let secret = SecretKey::from_bytes(CANARY_SEED);
    let mut expanded = Vec::with_capacity(64);
    expanded.extend_from_slice(&CANARY_SEED);
    expanded.extend_from_slice(&secret.public_key_bytes());
    vec![
        hex::encode(CANARY_SEED),
        hex::encode(CANARY_SEED).to_ascii_uppercase(),
        BASE64.encode(CANARY_SEED),
        BASE64.encode(&expanded),
    ]
}

fn assert_no_canary(label: &str, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    for needle in canary_needles() {
        assert!(
            !text.contains(&needle),
            "{label} leaked canary credential form ({} chars)",
            needle.len()
        );
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "octra-sqlite-sentinel-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn octra_sqlite() -> Command {
    Command::new(env!("CARGO_BIN_EXE_octra-sqlite"))
}

fn encode_osr1_single_int(col: &str, value: i64) -> String {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"OSR1");
    buf.extend_from_slice(&1u32.to_be_bytes()); // col count
    buf.extend_from_slice(&1u32.to_be_bytes()); // row count
    buf.extend_from_slice(&(col.len() as u32).to_be_bytes());
    buf.extend_from_slice(col.as_bytes());
    buf.push(1); // integer tag
    buf.extend_from_slice(&(value as u64).to_be_bytes());
    format!("OSR1:{}", BASE64.encode(&buf))
}

fn spawn_mock_rpc(
    expected_requests: usize,
    handler: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_len
                {
                    break;
                }
            }
            let body = header_end
                .map(|end| &raw[end..raw.len().min(end + content_len)])
                .unwrap_or(&[]);
            let body_text = String::from_utf8_lossy(body).into_owned();
            captured_bg.lock().unwrap().push(body_text.clone());
            let req: Value = serde_json::from_str(&body_text).unwrap_or_else(|_| json!({}));
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            let params = req.get("params").cloned().unwrap_or_else(|| json!([]));
            let response = handler(method, &params);
            let resp_bytes = serde_json::to_vec(&response).unwrap();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_bytes.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&resp_bytes);
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), captured, handle)
}

#[test]
fn wallet_import_and_config_never_leak_canary_secret() {
    let dir = temp_dir("wallet-import");
    let config_path = dir.join("config.json");
    let wallet_path = dir.join("wallet.json");
    let canary_b64 = BASE64.encode(CANARY_SEED);

    let mut child = octra_sqlite()
        .args(["config", "--import-wallet", "--stdin", "--output"])
        .arg(&wallet_path)
        .arg("--json")
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .env_remove("OCTRA_PUBLIC_KEY_B64")
        .env_remove("OCTRA_WALLET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{canary_b64}\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "wallet import failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_canary("wallet import stdout", &output.stdout);
    assert_no_canary("wallet import stderr", &output.stderr);

    let config_bytes = fs::read(&config_path).unwrap();
    assert_no_canary("saved config.json", &config_bytes);

    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&wallet_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let config_out = octra_sqlite()
        .args(["config", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert!(config_out.status.success());
    assert_no_canary("config --json stdout", &config_out.stdout);
    assert_no_canary("config --json stderr", &config_out.stderr);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rpc_trace_wire_and_errors_never_leak_canary_secret() {
    let dir = temp_dir("rpc-trace");
    let config_path = dir.join("config.json");
    let trace_path = dir.join("trace.jsonl");
    let canary_b64 = BASE64.encode(CANARY_SEED);
    let osr1_b64 = encode_osr1_single_int("one", 1);

    let (rpc_url, captured, handle) = spawn_mock_rpc(1, move |method, _params| {
        assert_eq!(method, "octra_circleViewAuth");
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "result": osr1_b64 }
        })
    });

    let output = octra_sqlite()
        .args([
            "oct://devnet/octABC?read_mode=sealed",
            "--rpc",
            &rpc_url,
            "--trace-rpc-json",
        ])
        .arg(&trace_path)
        .args(["--json", "select 1 as one;"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env("OCTRA_PRIVATE_KEY_B64", &canary_b64)
        .env_remove("OCTRA_PUBLIC_KEY_B64")
        .env_remove("OCTRA_WALLET")
        .output()
        .unwrap();
    handle.join().unwrap();

    assert!(
        output.status.success(),
        "traced query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_canary("query stdout", &output.stdout);
    assert_no_canary("query stderr", &output.stderr);
    let trace_bytes = fs::read(&trace_path).unwrap();
    assert_no_canary("rpc trace jsonl", &trace_bytes);
    for (idx, body) in captured.lock().unwrap().iter().enumerate() {
        assert_no_canary(&format!("wire request #{idx}"), body.as_bytes());
    }

    // Malformed env secret must never be echoed back in error output.
    let malformed = format!("{canary_b64}!not-base64");
    let bad = octra_sqlite()
        .args([
            "oct://devnet/octABC?read_mode=sealed",
            "--rpc",
            &rpc_url,
            "--json",
            "select 1;",
        ])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env("OCTRA_PRIVATE_KEY_B64", &malformed)
        .env_remove("OCTRA_PUBLIC_KEY_B64")
        .env_remove("OCTRA_WALLET")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert_no_canary("malformed secret stdout", &bad.stdout);
    assert_no_canary("malformed secret stderr", &bad.stderr);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn child_sqlite3_process_never_inherits_wallet_env_vars() {
    let dir = temp_dir("child-env");
    let config_path = dir.join("config.json");
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let env_dump = dir.join("child-env.txt");
    let fake_sqlite = bin_dir.join("sqlite3");
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *\" -version \"*) case \" $* \" in *\" -init /dev/null \"*) echo '3.51.0 2025-06-12'; exit 0 ;; *) echo 'missing -init /dev/null' >&2; exit 2 ;; esac ;; esac\nenv > '{}'\necho ok\n",
        env_dump.display()
    );
    fs::write(&fake_sqlite, script).unwrap();
    fs::set_permissions(&fake_sqlite, fs::Permissions::from_mode(0o755)).unwrap();

    let canary_b64 = BASE64.encode(CANARY_SEED);
    let dummy_page = vec![0u8; 4096];
    let dummy_page_b64 = BASE64.encode(&dummy_page);
    let osr1_b64 = encode_osr1_single_int("sqlite_version", 1);

    let (rpc_url, _captured, handle) = spawn_mock_rpc(2, move |method, params| {
        assert_eq!(method, "octra_circleView");
        let view = params[1].as_str().unwrap_or("");
        let result = match view {
            "storage_info" => json!({
                "generation": 1,
                "page_count": 1,
                "file_bytes": 4096,
            }),
            "backup_chunk" => json!({
                "ok": true,
                "generation": 1,
                "start_page": 1,
                "chunk_pages": 1,
                "page_count": 1,
                "file_bytes": 4096,
                "data_b64": dummy_page_b64,
            }),
            _ => json!({ "result": osr1_b64 }),
        };
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": result,
        })
    });

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let canary_pub_b64 = SecretKey::from_bytes(CANARY_SEED)
        .public_key_b64()
        .to_string();
    let output = octra_sqlite()
        .args([
            "oct://devnet/octABC?read_mode=public",
            "--rpc",
            &rpc_url,
            ".dump",
        ])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env("PATH", &path_env)
        .env("OCTRA_PRIVATE_KEY_B64", &canary_b64)
        .env("OCTRA_PUBLIC_KEY_B64", &canary_pub_b64)
        .env("OCTRA_WALLET", dir.join("wallet.json"))
        .output()
        .unwrap();
    handle.join().unwrap();

    assert!(
        output.status.success(),
        ".dump with fake sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let child_env = fs::read(&env_dump).expect("fake sqlite3 should have run");
    let child_env_str = String::from_utf8_lossy(&child_env);
    assert!(
        !child_env_str.contains("OCTRA_PRIVATE_KEY_B64="),
        "child sqlite3 inherited OCTRA_PRIVATE_KEY_B64"
    );
    assert!(
        !child_env_str.contains("OCTRA_PUBLIC_KEY_B64="),
        "child sqlite3 inherited OCTRA_PUBLIC_KEY_B64"
    );
    assert!(
        !child_env_str.contains("OCTRA_WALLET="),
        "child sqlite3 inherited OCTRA_WALLET"
    );
    assert_no_canary("child sqlite3 env", &child_env);
    assert_no_canary(".dump stdout", &output.stdout);
    assert_no_canary(".dump stderr", &output.stderr);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn malformed_wallet_json_never_echoes_secret_key_in_error_output() {
    let dir = temp_dir("malformed-wallet");
    let config_path = dir.join("config.json");
    let bad_wallet = dir.join("bad-wallet.json");
    let canary_b64 = BASE64.encode(CANARY_SEED);
    // Mistyped wallet shape where secret string is placed where WalletKeyPair struct is expected.
    fs::write(&bad_wallet, format!(r#"{{"keyPair":"{canary_b64}"}}"#)).unwrap();

    let output = octra_sqlite()
        .args(["status", "--local", "--json", "--wallet"])
        .arg(&bad_wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    // Failed wallet status --json must also exit non-zero (1).
    assert_eq!(output.status.code(), Some(1));
    assert_no_canary("malformed wallet stdout", &output.stdout);
    assert_no_canary("malformed wallet stderr", &output.stderr);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sentinel_rpc_redaction_wallet_collision_and_precedence_guards() {
    let dir = temp_dir("sentinel-guards");
    let config_path = dir.join("config.json");
    let canary_b64 = BASE64.encode(CANARY_SEED);

    // RPC credentials in URL must never appear in config/status CLI output.
    let rpc_out = octra_sqlite()
        .args([
            "config",
            "--rpc",
            "https://user:CANARY_RPC@rpc.example/v1/CANARY_RPC?token=CANARY_RPC",
            "--json",
        ])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(rpc_out.status.success());
    let rpc_stdout = String::from_utf8_lossy(&rpc_out.stdout);
    assert!(!rpc_stdout.contains("CANARY_RPC"), "config --json leaked RPC credential: {rpc_stdout}");
    let limits_out = octra_sqlite()
        .args(["status", "oct://devnet/octABC", "--limits", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(limits_out.status.success());
    assert!(!String::from_utf8_lossy(&limits_out.stdout).contains("CANARY_RPC"));

    // --private-key-b64=<secret> must never echo secret.
    let inline_flag = octra_sqlite()
        .args(["config", &format!("--private-key-b64={canary_b64}"), "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .output()
        .unwrap();
    assert_eq!(inline_flag.status.code(), Some(2));
    assert_no_canary("inline secret flag stdout", &inline_flag.stdout);
    assert_no_canary("inline secret flag stderr", &inline_flag.stderr);

    // Wallet import colliding with OCTRA_SQLITE_CONFIG must fail before creating either file.
    let colliding = dir.join("same-path.json");
    let mut child = octra_sqlite()
        .args(["config", "--import-wallet", "--stdin", "--output"])
        .arg(&colliding)
        .arg("--json")
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &colliding)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{canary_b64}\n").as_bytes())
        .unwrap();
    let collide_out = child.wait_with_output().unwrap();
    assert_eq!(collide_out.status.code(), Some(1));
    assert!(!colliding.exists(), "colliding config/wallet file must not be created");

    // --import-wallet --force without --output must refuse overwriting a different-address wallet.
    let mut first = octra_sqlite()
        .args(["config", "--import-wallet", "--stdin", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    first
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{canary_b64}\n").as_bytes())
        .unwrap();
    assert!(first.wait_with_output().unwrap().status.success());

    let other_b64 = BASE64.encode([0x55u8; 32]);
    let mut overwrite = octra_sqlite()
        .args(["config", "--import-wallet", "--stdin", "--force", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    overwrite
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{other_b64}\n").as_bytes())
        .unwrap();
    assert_eq!(overwrite.wait_with_output().unwrap().status.code(), Some(1));

    // Unparseable file at default wallet path must also refuse `--force` without `--output`.
    let corrupt_dir = temp_dir("corrupt-wallet-guard");
    let corrupt_cfg = corrupt_dir.join("config.json");
    fs::write(corrupt_dir.join("wallet.json"), b"not-valid-json").unwrap();
    let mut overwrite_corrupt = octra_sqlite()
        .args(["config", "--import-wallet", "--stdin", "--force", "--json"])
        .env("HOME", &corrupt_dir)
        .env("OCTRA_SQLITE_CONFIG", &corrupt_cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    overwrite_corrupt
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{other_b64}\n").as_bytes())
        .unwrap();
    assert_eq!(overwrite_corrupt.wait_with_output().unwrap().status.code(), Some(1));
    assert_eq!(fs::read(corrupt_dir.join("wallet.json")).unwrap(), b"not-valid-json");
    let _ = fs::remove_dir_all(&corrupt_dir);

    // config --save preserves ?read_mode=sealed and rejects oct:// alias names.
    let save_sealed = octra_sqlite()
        .args(["config", "--save", "prod", "oct://devnet/octPROD?read_mode=sealed", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(save_sealed.status.success());
    let saved_json: Value = serde_json::from_slice(&save_sealed.stdout).unwrap();
    assert_eq!(saved_json["databases"]["prod"], "oct://devnet/octPROD?read_mode=sealed");

    let bad_alias = octra_sqlite()
        .args(["config", "--save", "oct://devnet/octA", "oct://devnet/octB", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .output()
        .unwrap();
    assert_eq!(bad_alias.status.code(), Some(1));

    // OCTRA_SQLITE_DATABASE overrides config.default_database.
    let env_target = octra_sqlite()
        .args(["status", "--limits", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env("OCTRA_SQLITE_DATABASE", "oct://devnet/octSTAGING")
        .output()
        .unwrap();
    assert!(env_target.status.success());
    let env_json: Value = serde_json::from_slice(&env_target.stdout).unwrap();
    assert_eq!(env_json["target"]["circle"], "octSTAGING");

    // Explicit --wallet combined with OCTRA_PRIVATE_KEY_B64 fails closed (even when --caller is supplied).
    let conflict = octra_sqlite()
        .args(["status", "--local", "--json", "--caller", "octExplicit", "--wallet"])
        .arg(dir.join("wallet.json"))
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &config_path)
        .env("OCTRA_PRIVATE_KEY_B64", &canary_b64)
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(1));

    // Non-UTF-8 argv returns exit code 2 with JSON envelope instead of SIGABRT.
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let non_utf8 = OsStr::from_bytes(b"\xff.sql");
        let bad_argv = octra_sqlite()
            .arg("art")
            .arg("--file")
            .arg(non_utf8)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(bad_argv.status.code(), Some(2));
        let err: Value = serde_json::from_slice(&bad_argv.stderr).unwrap();
        assert_eq!(err["error"]["code"], "invalid_arguments");
    }

    let _ = fs::remove_dir_all(&dir);
}
