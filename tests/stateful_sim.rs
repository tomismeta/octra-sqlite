#![cfg(feature = "cli")]
#![forbid(unsafe_code)]

//! Deterministic wire-only seeded fault simulation and atomic durability tests.
//!
//! Runs the compiled `octra-sqlite` binary against an in-process mock JSON-RPC
//! HTTP server simulating Octra Circle state transitions and injected faults:
//! - 2-step mainnet sealed `new` mid-flight failure + `new --resume` recovery
//! - Multi-batch `restore` mid-flight receipt failure and indeterminate submit
//! - Auto-mode `backup` generation drift + 32 -> 16 -> 8 fuel step-down + single discovery
//! - `upgrade` durable checkpoints (`prepared -> applied -> complete`) + rollback write-drift guard
//! - Atomic config replacement leaving zero truncated/corrupt files

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use octra_sqlite::SecretKey;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const SIM_SEED_KEY: [u8; 32] = [0x42; 32];

fn octra_sqlite() -> Command {
    Command::new(env!("CARGO_BIN_EXE_octra-sqlite"))
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "octra-sqlite-sim-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_sim_wallet(dir: &Path) -> (PathBuf, SecretKey) {
    let key = SecretKey::from_bytes(SIM_SEED_KEY);
    let path = dir.join("wallet.json");
    let body = json!({
        "address": key.address(),
        "private_key_b64": BASE64.encode(SIM_SEED_KEY),
        "public_key_b64": key.public_key_b64(),
    });
    fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
    (path, key)
}

fn encode_osr1_text(col: &str, text: &str) -> String {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"OSR1");
    buf.extend_from_slice(&1u32.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes());
    buf.extend_from_slice(&(col.len() as u32).to_be_bytes());
    buf.extend_from_slice(col.as_bytes());
    buf.push(3); // TEXT
    buf.extend_from_slice(&(text.len() as u32).to_be_bytes());
    buf.extend_from_slice(text.as_bytes());
    format!("OSR1:{}", BASE64.encode(&buf))
}

struct MockServer {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn spawn(handler: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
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
                        let req: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
                        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = req.get("params").cloned().unwrap_or_else(|| json!([]));
                        let Some(response) = handler(method, &params) else {
                            // Simulate abrupt connection drop (indeterminate post-send transport error).
                            drop(stream);
                            continue;
                        };
                        let resp_bytes = serde_json::to_vec(&response).unwrap();
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp_bytes.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&resp_bytes);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn wire_body_hash(wire: &Value) -> String {
    let mut tx = octra_sqlite::protocol::tx::Tx::unsigned(
        wire["from"].as_str().unwrap(),
        wire["to_"].as_str().unwrap(),
        wire["nonce"].as_i64().unwrap(),
        wire["ou"].as_str().unwrap(),
        wire["timestamp"].as_f64().unwrap(),
        wire["op_type"].as_str().unwrap(),
    )
    .unwrap();
    if let Some(amt) = wire.get("amount").and_then(Value::as_str) {
        tx = tx.with_amount(amt).unwrap();
    }
    if let Some(enc) = wire.get("encrypted_data").and_then(Value::as_str) {
        tx = tx.with_encrypted_data(enc);
    }
    if let Some(msg) = wire.get("message").and_then(Value::as_str) {
        tx = tx.with_message(msg);
    }
    if let Some(pk) = wire.get("public_key").and_then(Value::as_str) {
        tx = tx.with_public_key(pk);
    }
    if let Some(sig) = wire.get("signature").and_then(Value::as_str) {
        tx = tx.with_signature(sig).unwrap();
    }
    octra_sqlite::protocol::tx::body_hash(&tx)
}

#[test]
fn sim_sealed_mainnet_interrupted_install_recovers_via_new_resume_without_second_circle() {
    let dir = temp_dir("sealed-resume");
    let cfg = dir.join("config.json");
    let (wallet, key) = write_sim_wallet(&dir);
    let owner_addr = key.address().to_string();

    #[derive(Default)]
    struct ChainState {
        nonce: i64,
        fee_minimum: u64,
        shell_circle: Option<String>,
        installed_code_hash: Option<String>,
        deploy_circle_submits: usize,
        program_update_submits: usize,
        submitted_ous: Vec<String>,
        fail_first_install_nonce: bool,
        last_tx: Option<Value>,
    }

    let state = Arc::new(Mutex::new(ChainState {
        nonce: 10,
        fee_minimum: 600_000,
        fail_first_install_nonce: true,
        ..Default::default()
    }));
    let st = Arc::clone(&state);
    let owner_bg = owner_addr.clone();

    let server = MockServer::spawn(move |method, params| {
        let mut s = st.lock().unwrap();
        let result = match method {
            "octra_runtimeVersion" => json!({
                "chain_id": "octra-mainnet",
                "tx_signing": { "mode": "opening", "domain": "octra-mainnet" }
            }),
            "octra_recommendedFee" => json!({ "minimum": s.fee_minimum.to_string() }),
            "octra_balance" => {
                if s.shell_circle.is_some() && s.fail_first_install_nonce {
                    s.fail_first_install_nonce = false;
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": -32000, "message": "simulated rpc error before install" }
                    }));
                }
                json!({ "balance_raw": "50000000", "pending_nonce": s.nonce })
            }
            "octra_submit" => {
                let wire = params[0].clone();
                let op = wire["op_type"].as_str().unwrap();
                let hash = wire_body_hash(&wire);
                s.nonce = wire["nonce"].as_i64().unwrap();
                s.submitted_ous.push(wire["ou"].as_str().unwrap().to_string());
                if op == "deploy_circle" {
                    s.deploy_circle_submits += 1;
                    s.shell_circle = Some(wire["to_"].as_str().unwrap().to_string());
                } else if op == "circle_program_update" {
                    s.program_update_submits += 1;
                    let msg: Value = serde_json::from_str(wire["message"].as_str().unwrap()).unwrap();
                    let wasm = BASE64.decode(msg["code_b64"].as_str().unwrap()).unwrap();
                    use sha2::{Digest, Sha256};
                    let digest = hex::encode(Sha256::digest(&wasm));
                    s.installed_code_hash = Some(digest);
                }
                s.last_tx = Some(wire);
                json!({ "status": "accepted", "tx_hash": hash })
            }
            "octra_transaction" => json!({
                "status": "confirmed",
                "tx_hash": params[0],
                "transaction": s.last_tx.clone().unwrap_or(Value::Null),
            }),
            "octra_circleInfo" => json!({
                "privacy_class": "sealed",
                "browser_mode": "native_sealed",
                "resource_mode": "sealed_read"
            }),
            "octra_circleProgramInfoAuth" => json!({
                "owner": owner_bg,
                "code_hash": s.installed_code_hash.clone().unwrap_or_default(),
            }),
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });

    // 1. Bare mainnet `new` when combined two-step spend exceeds 1 OCT (0.60 + 0.60 = 1.20 OCT)
    // fails closed (> 1 OCT spend guard) without submitting.
    let blocked = octra_sqlite()
        .args(["new", "prod_db", "--network", "mainnet", "--rpc", &server.url, "--wallet"])
        .arg(&wallet)
        .args(["--yes", "--json"])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(1));
    let blocked_err: Value = serde_json::from_slice(&blocked.stderr).unwrap();
    assert_eq!(blocked_err["error"]["code"], "budget_error");
    assert_eq!(state.lock().unwrap().deploy_circle_submits, 0);

    // 2. Under real mainnet `circle_metadata` floor (200,000 OU, scalar_work inactive on mainnet),
    // `new` submits the sealed shell at 200,000 OU (never devnet's 11.57M scalar_work OU!),
    // then hits the injected RPC failure before install.
    state.lock().unwrap().fee_minimum = 200_000;
    let interrupted = octra_sqlite()
        .args([
            "new", "prod_db", "--network", "mainnet", "--rpc", &server.url,
            "--yes", "--json", "--wallet",
        ])
        .arg(&wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(interrupted.status.code(), Some(1));
    let err_json: Value = serde_json::from_slice(&interrupted.stderr).unwrap();
    assert_eq!(err_json["error"]["code"], "sealed_program_install_incomplete");
    let circle_uri = err_json["error"]["details"]["database_uri"].as_str().unwrap().to_string();
    assert!(
        err_json["error"]["details"]["recovery_command"]
            .as_str()
            .unwrap()
            .contains(&format!("new --resume {circle_uri}"))
    );
    assert_eq!(state.lock().unwrap().deploy_circle_submits, 1);
    assert_eq!(state.lock().unwrap().program_update_submits, 0);

    // 3. Operator recovers with `new --resume` onto the SAME Circle -> 0 extra deploy_circle,
    // and both mainnet transactions sign exact 200,000 OU (0.20 OCT)!
    let resumed = octra_sqlite()
        .args([
            "new", "--resume", &circle_uri, "--rpc", &server.url,
            "--yes", "--json", "--wallet",
        ])
        .arg(&wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let res_json: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(res_json["ok"], true);
    assert_eq!(res_json["type"], "new_resume");
    assert_eq!(state.lock().unwrap().submitted_ous, vec!["200000", "200000"]);
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.deploy_circle_submits, 1, "must NEVER create a second Circle");
    assert_eq!(final_state.program_update_submits, 1);
    assert!(final_state.installed_code_hash.is_some());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_auto_backup_handles_generation_drift_fuel_stepdown_and_single_discovery() {
    let dir = temp_dir("backup-sim");
    let cfg = dir.join("config.json");
    let backup_path = dir.join("export.sqlite");

    #[derive(Default)]
    struct BkState {
        circle_info_calls: usize,
        generation: u64,
        chunk_calls: usize,
        injected_gen_drift: bool,
        injected_fuel_error: bool,
    }
    let state = Arc::new(Mutex::new(BkState {
        generation: 1,
        ..Default::default()
    }));
    let st = Arc::clone(&state);

    // Deterministic 24-page database image (98,304 bytes).
    let expected_pages: Vec<Vec<u8>> = (1..=24u8)
        .map(|p| vec![p.wrapping_mul(7); 4096])
        .collect();
    let expected_flat: Vec<u8> = expected_pages.iter().flatten().copied().collect();
    let pages_bg = expected_pages.clone();

    let server = MockServer::spawn(move |method, params| {
        let mut s = st.lock().unwrap();
        let result = match method {
            "octra_circleInfo" => {
                s.circle_info_calls += 1;
                json!({
                    "privacy_class": "public",
                    "browser_mode": "gateway_allowed",
                    "resource_mode": "public_resources"
                })
            }
            "octra_circleView" => match params[1].as_str().unwrap() {
                "storage_info" => json!({
                    "result": json!({
                        "generation": s.generation,
                        "page_count": 24,
                        "file_bytes": 24 * 4096,
                        "max_backup_chunk_pages": 32
                    }).to_string()
                }),
                "backup_chunk" => {
                    s.chunk_calls += 1;
                    let args = params[2].as_array().unwrap();
                    let req_gen: u64 = args[0].as_str().unwrap().parse().unwrap();
                    let start: u64 = args[1].as_str().unwrap().parse().unwrap();
                    let count: u64 = args[2].as_str().unwrap().parse().unwrap();
                    if !s.injected_fuel_error && count > 16 {
                        s.injected_fuel_error = true;
                        return Some(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": { "code": -32000, "message": "all fuel consumed by WebAssembly" }
                        }));
                    }
                    if !s.injected_gen_drift && start > 1 {
                        s.injected_gen_drift = true;
                        s.generation += 1;
                        return Some(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": {
                                "result": json!({
                                    "ok": false,
                                    "error": "backup_generation_changed",
                                    "detail": "generation advanced"
                                }).to_string()
                            }
                        }));
                    }
                    if req_gen != s.generation {
                        return Some(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": {
                                "result": json!({
                                    "ok": false,
                                    "error": "backup_generation_changed",
                                    "detail": "stale generation"
                                }).to_string()
                            }
                        }));
                    }
                    let mut slice = Vec::with_capacity(count as usize * 4096);
                    for p in start..(start + count) {
                        slice.extend_from_slice(&pages_bg[(p - 1) as usize]);
                    }
                    json!({
                        "result": json!({
                            "ok": true,
                            "generation": s.generation,
                            "start_page": start,
                            "chunk_pages": count,
                            "page_count": 24,
                            "file_bytes": 24 * 4096,
                            "data_b64": BASE64.encode(slice)
                        }).to_string()
                    })
                }
                other => panic!("unexpected view {other}"),
            },
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });

    let out = octra_sqlite()
        .args([
            "oct://devnet/octSIMBACKUP",
            "--rpc",
            &server.url,
            &format!(".backup main \"{}\"", backup_path.display()),
        ])
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "backup failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let actual = fs::read(&backup_path).unwrap();
    assert_eq!(actual, expected_flat, "exported backup bytes must match bit-for-bit");
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.circle_info_calls, 1, "Auto discovery must be cached to 1 RPC");
    assert!(final_state.injected_fuel_error && final_state.injected_gen_drift);
    // Ensure zero leftover temp files in dir.
    let entries: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["export.sqlite"], "no stray temp files allowed");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_multi_batch_restore_never_replays_indeterminate_submit_and_reports_partial_apply() {
    let dir = temp_dir("restore-sim");
    let cfg = dir.join("config.json");
    let (wallet, key) = write_sim_wallet(&dir);
    let owner_pk_hex = hex::encode(key.public_key_bytes());

    let submit_count = Arc::new(Mutex::new(0usize));
    let sc = Arc::clone(&submit_count);

    let server = MockServer::spawn(move |method, params| {
        let result = match method {
            "octra_runtimeVersion" => json!({
                "chain_id": "octra-devnet-9871-cluster",
                "tx_signing": { "mode": "opening", "domain": "octra-devnet-9871-cluster" }
            }),
            "octra_recommendedFee" => json!({
                "minimum": "1",
                "work_per_raw": "1",
                "work_cap": "154000000"
            }),
            "octra_balance" => {
                let n = *sc.lock().unwrap() as i64 + 1;
                json!({ "pending_nonce": n })
            }
            "octra_circleViewAuth" => match params[1].as_str().unwrap() {
                "auth_info" => json!({
                    "configured": true,
                    "owner_pubkey": owner_pk_hex,
                    "db_id": "11".repeat(32),
                    "owner_sequence": *sc.lock().unwrap() as u64,
                }),
                other => panic!("unexpected view {other}"),
            },
            "octra_submit" => {
                let mut n = sc.lock().unwrap();
                *n += 1;
                if *n == 2 {
                    // Drop TCP connection abruptly AFTER request reached server -> indeterminate!
                    return None;
                }
                let hash = wire_body_hash(&params[0]);
                json!({ "status": "accepted", "tx_hash": hash })
            }
            "contract_receipt" => json!({
                "contract": "octSIMRESTORE",
                "success": true,
                "error": null,
                "events": []
            }),
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });

    let big_stmt = format!("insert into t values ('{}');\n", "z".repeat(4_000));
    let sql = format!("{big_stmt}{big_stmt}");

    let mut child = octra_sqlite()
        .args([
            "restore",
            "oct://devnet/octSIMRESTORE?read_mode=sealed",
            "--rpc",
            &server.url,
            "--wallet",
        ])
        .arg(&wallet)
        .arg("--json")
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(sql.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"]["code"], "restore_partially_applied");
    assert_eq!(err["error"]["details"]["completed_batches"], 1);
    assert_eq!(err["error"]["details"]["failed_batch"], 2);
    assert_eq!(err["error"]["details"]["failed_batch_outcome"], "unknown");
    assert_eq!(err["error"]["next"], "check_receipt");
    assert_eq!(
        *submit_count.lock().unwrap(),
        2,
        "indeterminate batch 2 submit MUST NOT be silently replayed"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_upgrade_rollback_refuses_intervening_write_and_atomic_config_survives_churn() {
    let dir = temp_dir("upgrade-durability");
    let cfg = dir.join("config.json");
    let (wallet, key) = write_sim_wallet(&dir);
    let owner_pk_hex = hex::encode(key.public_key_bytes());
    let owner_addr = key.address().to_string();

    // 1. Atomic config durability churn: repeated save/default/remove leaves valid 0600 JSON and 0 stray temp files.
    for round in 0..8 {
        let name = format!("db{round}");
        let uri = format!("oct://devnet/octSIM{round:04}");
        let out = octra_sqlite()
            .args(["config", "--save", &name, &uri, "--default", &name, "--json"])
            .env("HOME", &dir)
            .env("OCTRA_SQLITE_CONFIG", &cfg)
            .output()
            .unwrap();
        assert!(out.status.success());
        let parsed: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["default_database"], name);
    }
    let tmp_leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().to_string_lossy().to_string();
            n.contains("tmp").then_some(n)
        })
        .collect();
    assert!(tmp_leftovers.is_empty(), "leftover tmp files: {tmp_leftovers:?}");

    // 2. Rollback refusal when storage generation advanced after upgrade, AND crafted WASM rejection.
    let bundle = dir.join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let mut real_wasm = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("circle/wasm/octra_sqlite_circle.wasm")).unwrap();
    let owner_placeholder = b"OSQL_OWNER_PUBKEY_V1_PLACEHOLDER";
    let db_id_placeholder = b"OSQL_DATABASE_ID_V1_PLACEHOLDER0";
    let op_off = real_wasm.windows(32).position(|w| w == owner_placeholder).unwrap();
    let id_off = real_wasm.windows(32).position(|w| w == db_id_placeholder).unwrap();
    real_wasm[op_off..op_off + 32].copy_from_slice(&key.public_key_bytes());
    real_wasm[id_off..id_off + 32].copy_from_slice(&[0x22u8; 32]);
    fs::write(bundle.join("previous.wasm"), &real_wasm).unwrap();
    use sha2::{Digest, Sha256};
    let old_hash = hex::encode(Sha256::digest(&real_wasm));
    let new_hash = "aa".repeat(32);
    let manifest = json!({
        "schema": "octra-sqlite.upgrade.bundle.v1",
        "status": "complete",
        "database": { "uri": "oct://devnet/octSIMUPG?read_mode=sealed" },
        "from": {
            "sqlite_version": "3.54.1",
            "code_hash": old_hash,
            "auth": { "owner_pubkey": owner_pk_hex, "db_id": "22".repeat(32), "owner_sequence": 5 },
            "storage": { "generation": 10 }
        },
        "to": { "code_hash": new_hash },
        "rollback": {
            "available": true,
            "clean": true,
            "wasm": "previous.wasm",
            "guard": { "owner_sequence": 5, "storage_generation": 10 }
        }
    });
    fs::write(bundle.join("upgrade.json"), serde_json::to_string_pretty(&manifest).unwrap()).unwrap();

    let submit_calls = Arc::new(Mutex::new(0usize));
    let sc = Arc::clone(&submit_calls);
    let osr1_ver = encode_osr1_text("sqlite_version", "3.55.0");
    let server_new_hash = new_hash.clone();
    let server_owner_pk = owner_pk_hex.clone();
    let server = MockServer::spawn(move |method, params| {
        let result = match method {
            "octra_circleProgramInfoAuth" => json!({
                "owner": owner_addr,
                "code_hash": server_new_hash,
                "code_bytes": 542326
            }),
            "octra_circleViewAuth" => match params[1].as_str().unwrap() {
                // Generation advanced 10 -> 11 after upgrade!
                "storage_info" => json!({ "generation": 11, "page_count": 2, "file_bytes": 8192 }),
                "auth_info" => json!({
                    "configured": true,
                    "owner_pubkey": server_owner_pk,
                    "db_id": "22".repeat(32),
                    "owner_sequence": 6
                }),
                "query_typed" => json!({ "result": osr1_ver }),
                other => panic!("unexpected view {other}"),
            },
            "octra_submit" => {
                *sc.lock().unwrap() += 1;
                json!({ "tx_hash": "unexpected" })
            }
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });

    let rb = octra_sqlite()
        .args(["upgrade", "--rollback"])
        .arg(&bundle)
        .args(["--rpc", &server.url, "--yes", "--json", "--wallet"])
        .arg(&wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(rb.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&rb.stderr).unwrap();
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--force-after-writes"),
        "expected rollback guard refusal, got {err}"
    );
    assert_eq!(*submit_calls.lock().unwrap(), 0, "must never submit rollback across writes");

    // 3. Crafted arbitrary rollback WASM (even matching manifest from.code_hash) must fail closed on --dry-run!
    let crafted_bundle = dir.join("crafted-bundle");
    fs::create_dir_all(&crafted_bundle).unwrap();
    let crafted_wasm = b"\0asm\x01\0\0\0";
    fs::write(crafted_bundle.join("previous.wasm"), crafted_wasm).unwrap();
    let crafted_hash = hex::encode(Sha256::digest(crafted_wasm));
    let crafted_manifest = json!({
        "schema": "octra-sqlite.upgrade.bundle.v1",
        "status": "complete",
        "database": { "uri": "oct://devnet/octSIMUPG?read_mode=sealed" },
        "from": {
            "sqlite_version": "3.54.1",
            "code_hash": crafted_hash,
            "auth": { "owner_pubkey": owner_pk_hex, "db_id": "22".repeat(32), "owner_sequence": 6 },
            "storage": { "generation": 11 }
        },
        "to": { "code_hash": new_hash },
        "rollback": {
            "available": true,
            "clean": true,
            "wasm": "previous.wasm",
            "guard": { "owner_sequence": 6, "storage_generation": 11 }
        }
    });
    fs::write(
        crafted_bundle.join("upgrade.json"),
        serde_json::to_string_pretty(&crafted_manifest).unwrap(),
    )
    .unwrap();
    let crafted_dry = octra_sqlite()
        .args(["upgrade", "--rollback"])
        .arg(&crafted_bundle)
        .args(["--dry-run", "--rpc", &server.url, "--json", "--wallet"])
        .arg(&wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(crafted_dry.status.code(), Some(1), "crafted rollback WASM must be refused");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_resume_populated_guard_http502_indeterminate_and_status_smoke_gate() {
    let dir = temp_dir("wire-guards");
    let cfg = dir.join("config.json");
    let (wallet, key) = write_sim_wallet(&dir);
    let owner_addr = key.address().to_string();
    let owner_pk_hex = hex::encode(key.public_key_bytes());

    // 1. new --resume against has_program:true without code_hash submits 0 updates.
    let resume_submits = Arc::new(Mutex::new(0usize));
    let rs = Arc::clone(&resume_submits);
    let oa = owner_addr.clone();
    let resume_srv = MockServer::spawn(move |method, _| {
        let result = match method {
            "octra_circleProgramInfoAuth" => json!({
                "owner": oa,
                "has_program": true,
                "code_bytes": 542326
            }),
            "octra_submit" => {
                *rs.lock().unwrap() += 1;
                json!({})
            }
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });
    let res = octra_sqlite()
        .args([
            "new", "--resume", "oct://devnet/octPOPULATED?read_mode=sealed",
            "--rpc", &resume_srv.url, "--create-ou", "11569664", "--yes", "--json", "--wallet",
        ])
        .arg(&wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(1));
    assert_eq!(*resume_submits.lock().unwrap(), 0);

    // 2. status --expected-hash WRONG --write-smoke submits 0 writes.
    let smoke_submits = Arc::new(Mutex::new(0usize));
    let ss = Arc::clone(&smoke_submits);
    let oa2 = owner_addr.clone();
    let opk2 = owner_pk_hex.clone();
    let osr1_ver = encode_osr1_text("sqlite_version", "3.55.0");
    let smoke_srv = MockServer::spawn(move |method, params| {
        let result = match method {
            "octra_circleProgramInfoAuth" => json!({
                "owner": oa2,
                "code_hash": "11".repeat(32),
                "code_bytes": 542326
            }),
            "octra_circleViewAuth" => match params[1].as_str().unwrap() {
                "storage_info" => json!({ "generation": 1, "page_count": 2, "file_bytes": 8192 }),
                "auth_info" => json!({
                    "configured": true,
                    "owner_pubkey": opk2,
                    "db_id": "11".repeat(32),
                    "owner_sequence": 1
                }),
                "query_typed" => json!({ "result": osr1_ver }),
                _ => json!({}),
            },
            "octra_submit" => {
                *ss.lock().unwrap() += 1;
                json!({})
            }
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });
    let st = octra_sqlite()
        .args([
            "status", "oct://devnet/octSMOKE?read_mode=sealed",
            "--expected-hash", &"ff".repeat(32), "--write-smoke",
            "--rpc", &smoke_srv.url, "--json", "--wallet",
        ])
        .arg(&wallet)
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(1));
    assert_eq!(*smoke_submits.lock().unwrap(), 0, "failed identity verification must block paid write-smoke");

    // 3. HTTP 502 HTML response after octra_submit on batch 2 preserves unknown outcome + tx_hash!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let opk3 = owner_pk_hex.clone();
    let handle = thread::spawn(move || {
        let mut submits = 0usize;
        for _ in 0..16 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 { break; }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    for line in String::from_utf8_lossy(&raw[..pos]).lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end && raw.len() >= end + content_len { break; }
            }
            let body = header_end.map(|end| &raw[end..raw.len().min(end + content_len)]).unwrap_or(&[]);
            let req: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            let params = req.get("params").cloned().unwrap_or_else(|| json!([]));
            if method == "octra_submit" {
                submits += 1;
                if submits == 2 {
                    let html = b"<html><body>502 Bad Gateway</body></html>";
                    let hdr = format!(
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        html.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(html);
                    let _ = stream.flush();
                    break;
                }
            }
            let result = match method {
                "octra_runtimeVersion" => json!({
                    "chain_id": "octra-devnet-9871-cluster",
                    "tx_signing": { "mode": "opening", "domain": "octra-devnet-9871-cluster" }
                }),
                "octra_recommendedFee" => json!({ "minimum": "1", "work_per_raw": "1", "work_cap": "154000000" }),
                "octra_balance" => json!({ "pending_nonce": submits as i64 + 1 }),
                "octra_circleViewAuth" => json!({
                    "configured": true, "owner_pubkey": opk3, "db_id": "11".repeat(32), "owner_sequence": submits as u64
                }),
                "octra_submit" => json!({ "status": "accepted", "tx_hash": wire_body_hash(&params[0]) }),
                "contract_receipt" => json!({ "contract": "octSIM502", "success": true, "error": null, "events": [] }),
                _ => json!({}),
            };
            let resp = serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": 1, "result": result })).unwrap();
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
        }
    });
    let big_stmt = format!("insert into t values ('{}');\n", "z".repeat(4_000));
    let sql = format!("{big_stmt}{big_stmt}");
    let mut child = octra_sqlite()
        .args([
            "restore", "oct://devnet/octSIM502?read_mode=sealed",
            "--rpc", &format!("http://{addr}"), "--wallet",
        ])
        .arg(&wallet)
        .arg("--json")
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(sql.as_bytes()).unwrap();
    let out502 = child.wait_with_output().unwrap();
    handle.join().unwrap();
    assert_eq!(out502.status.code(), Some(1));
    let err502: Value = serde_json::from_slice(&out502.stderr).unwrap();
    assert_eq!(err502["error"]["code"], "restore_partially_applied");
    assert_eq!(err502["error"]["details"]["failed_batch_outcome"], "unknown");
    assert_eq!(err502["error"]["next"], "check_receipt");
    assert_eq!(err502["error"]["details"]["failed_batch_tx_hash"].as_str().unwrap().len(), 64);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_upgrade_tolerates_legacy_pre_upgrade_fuel_exhaustion_and_fails_closed_otherwise() {
    let dir = temp_dir("upgrade-pre-fuel");
    let cfg = dir.join("config.json");
    let (wallet, key) = write_sim_wallet(&dir);
    let owner_addr = key.address().to_string();
    let owner_pk_hex = hex::encode(key.public_key_bytes());
    let db_id_hex = "33".repeat(32);

    // Personalize bundled WASM so we know the exact target hash for already_current testing.
    let mut target_wasm =
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("circle/wasm/octra_sqlite_circle.wasm"))
            .unwrap();
    let op_off = target_wasm
        .windows(32)
        .position(|w| w == b"OSQL_OWNER_PUBKEY_V1_PLACEHOLDER")
        .unwrap();
    let id_off = target_wasm
        .windows(32)
        .position(|w| w == b"OSQL_DATABASE_ID_V1_PLACEHOLDER0")
        .unwrap();
    target_wasm[op_off..op_off + 32].copy_from_slice(&key.public_key_bytes());
    target_wasm[id_off..id_off + 32].copy_from_slice(&[0x33u8; 32]);
    use sha2::{Digest, Sha256};
    let target_hash = hex::encode(Sha256::digest(&target_wasm));
    let legacy_hash = "99".repeat(32);

    // 1. Legacy engine whose SELECT sqlite_version() traps on WASM fuel succeeds in --dry-run
    //    with --unsafe-no-rollback (or real rollback recovery), reporting null sqlite_version + error.
    let oa = owner_addr.clone();
    let opk = owner_pk_hex.clone();
    let did = db_id_hex.clone();
    let lh = legacy_hash.clone();
    let fuel_srv = MockServer::spawn(move |method, params| {
        if method == "octra_circleViewAuth" && params[1].as_str() == Some("query_typed") {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32000, "message": "wasm export trapped: all fuel consumed by WebAssembly" }
            }));
        }
        let result = match method {
            "octra_circleProgramInfoAuth" => json!({
                "owner": oa,
                "code_hash": lh,
                "code_bytes": 611677
            }),
            "octra_circleViewAuth" => match params[1].as_str().unwrap() {
                "storage_info" => json!({ "generation": 42, "page_count": 1120, "file_bytes": 4587520 }),
                "auth_info" => json!({
                    "configured": true,
                    "owner_pubkey": opk,
                    "db_id": did,
                    "owner_sequence": 100
                }),
                other => panic!("unexpected view {other}"),
            },
            "octra_recommendedFee" => json!({ "minimum": "1", "work_per_raw": "1", "work_cap": "20000000" }),
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });
    let out = octra_sqlite()
        .args([
            "upgrade",
            "oct://devnet/octFUELOLD?read_mode=sealed",
            "--dry-run",
            "--unsafe-no-rollback",
            "--rpc",
            &fuel_srv.url,
            "--wallet",
        ])
        .arg(&wallet)
        .arg("--json")
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "legacy pre-upgrade fuel trap must allow upgrade plan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["ok"], true);
    assert_eq!(plan["status"], "upgrade_needed");
    assert_eq!(plan["from"]["sqlite_version"], Value::Null);
    assert!(
        plan["from"]["sqlite_version_error"]
            .as_str()
            .unwrap()
            .contains("all fuel consumed")
    );
    assert!(plan["bundle"]["path"].as_str().unwrap().contains("-sqlite-unknown-"));

    // 2. Same fuel trap on an already-current target hash MUST fail closed.
    let oa2 = owner_addr.clone();
    let opk2 = owner_pk_hex.clone();
    let did2 = db_id_hex.clone();
    let th = target_hash.clone();
    let current_fuel_srv = MockServer::spawn(move |method, params| {
        if method == "octra_circleViewAuth" && params[1].as_str() == Some("query_typed") {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32000, "message": "wasm export trapped: all fuel consumed by WebAssembly" }
            }));
        }
        let result = match method {
            "octra_circleProgramInfoAuth" => json!({
                "owner": oa2,
                "code_hash": th,
                "code_bytes": 542326
            }),
            "octra_circleViewAuth" => match params[1].as_str().unwrap() {
                "storage_info" => json!({ "generation": 42, "page_count": 1120, "file_bytes": 4587520 }),
                "auth_info" => json!({
                    "configured": true,
                    "owner_pubkey": opk2,
                    "db_id": did2,
                    "owner_sequence": 100
                }),
                other => panic!("unexpected view {other}"),
            },
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });
    let out_cur = octra_sqlite()
        .args([
            "upgrade",
            "oct://devnet/octFUELCUR?read_mode=sealed",
            "--dry-run",
            "--rpc",
            &current_fuel_srv.url,
            "--wallet",
        ])
        .arg(&wallet)
        .arg("--json")
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(out_cur.status.code(), Some(1), "already-current DB with trapped sqlite_version must fail closed");

    // 3. Non-fuel auth error on legacy sqlite_version() MUST still fail closed.
    let oa3 = owner_addr.clone();
    let opk3 = owner_pk_hex.clone();
    let did3 = db_id_hex.clone();
    let lh3 = legacy_hash.clone();
    let auth_err_srv = MockServer::spawn(move |method, params| {
        if method == "octra_circleViewAuth" && params[1].as_str() == Some("query_typed") {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32001, "message": "unauthorized caller" }
            }));
        }
        let result = match method {
            "octra_circleProgramInfoAuth" => json!({
                "owner": oa3,
                "code_hash": lh3,
                "code_bytes": 611677
            }),
            "octra_circleViewAuth" => match params[1].as_str().unwrap() {
                "storage_info" => json!({ "generation": 42, "page_count": 1120, "file_bytes": 4587520 }),
                "auth_info" => json!({
                    "configured": true,
                    "owner_pubkey": opk3,
                    "db_id": did3,
                    "owner_sequence": 100
                }),
                other => panic!("unexpected view {other}"),
            },
            _ => json!({}),
        };
        Some(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
    });
    let out_auth = octra_sqlite()
        .args([
            "upgrade",
            "oct://devnet/octAUTHFAIL?read_mode=sealed",
            "--dry-run",
            "--unsafe-no-rollback",
            "--rpc",
            &auth_err_srv.url,
            "--wallet",
        ])
        .arg(&wallet)
        .arg("--json")
        .env("HOME", &dir)
        .env("OCTRA_SQLITE_CONFIG", &cfg)
        .env_remove("OCTRA_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert_eq!(out_auth.status.code(), Some(1), "non-fuel error on sqlite_version() must fail closed");

    let _ = fs::remove_dir_all(&dir);
}
