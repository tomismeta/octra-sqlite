// This test is an ontology tripwire. The imports are the assertion.
#![allow(unused_imports)]

use octra_sqlite::{
    AuthInfo, Client, ClientBuilder, Database, Error, ErrorKind, ExecuteResult, FromSql, Ou,
    ProgramInfo, QueryResult, ReadMode, Result, Row, SecretKey, SqlValue, StorageInfo,
    SubmittedTransaction, Value, sql,
};

use octra_sqlite::client::{
    Config, DatabaseMetadata, FeeQuote, NetworkConfig, NetworkPin, PreparedOwnerWrite,
    PreparedWrite, RuntimeVersion, SignedWrite, Transport, TxSigningMode, config_path, load_config,
    write_config,
};

#[cfg(feature = "http")]
use octra_sqlite::client::{DestinationPolicy, HttpTransport, RpcTraceMode};

use octra_sqlite::client::raw::{
    discover_wallet_path, resolve_database_target, wallet_caller,
};

use octra_sqlite::protocol::{error, osr1, osw1, sql as protocol_sql, target, tx};

#[cfg(feature = "cli")]
use octra_sqlite::cli::{error_code as cli_error_code, run, run_with_exit_code};

#[test]
fn public_surface_imports_compile() {
    assert_eq!(ReadMode::Public.as_str(), "public");
    assert_eq!(sql::text_literal("O'Reilly").unwrap(), "'O''Reilly'");
    assert_eq!(protocol_sql::blob_literal(&[0xab]), "X'ab'");
    assert!(NetworkPin::mainnet().is_mainnet());
    assert_eq!(Error::new("surface").code(), None);
    assert_eq!(Error::rpc(Some("node_err"), "node").kind(), ErrorKind::Rpc);
    assert_eq!(
        Error::rpc_not_found("missing").code(),
        Some("rpc_not_found")
    );
    let _: fn(&ExecuteResult) -> Option<u64> = ExecuteResult::effort;
    #[cfg(feature = "http")]
    {
        let _ = DestinationPolicy::default();
        let _: Client = Client::default();
        let _: fn(&Database) -> Result<StorageInfo> = Database::storage_info;
    }
}

// These consumer tests deliberately require neither the CLI nor HTTP features.
mod typed_write_budgets {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use ed25519_dalek::{Signature, SigningKey};
    use serde_json::{Value as JsonValue, json};
    use std::sync::{Arc, Mutex};

    const SQL: &str = "insert into demo(body) values ('héllo ✓');";

    #[derive(Clone, Default)]
    struct BudgetTransport {
        submitted: Arc<Mutex<Vec<JsonValue>>>,
        receipts: Arc<Mutex<usize>>,
    }

    // Assemble the upstream OCE1 opening frame independently of protocol::tx.
    fn opening_bytes(chain_id: &str, domain: &str, wire: &JsonValue) -> Vec<u8> {
        let fields = [
            "from",
            "to_",
            "amount",
            "nonce",
            "ou",
            "timestamp",
            "op_type",
            "encrypted_data",
            "message",
        ];
        let body = format!(
            "{{{}}}",
            fields
                .iter()
                .map(|field| format!("\"{field}\":{}", wire[field]))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut out = Vec::new();
        for part in ["octra:transaction:circle", chain_id, domain, &body] {
            out.extend_from_slice(&(part.len() as u32).to_be_bytes());
            out.extend_from_slice(part.as_bytes());
        }
        out
    }

    fn wire_body_hash(wire: &JsonValue) -> String {
        let tx = tx::Tx::unsigned(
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
        tx::body_hash(&tx)
    }

    fn assert_budget_is_signed(wire: &JsonValue) {
        let key = SigningKey::from_bytes(&[1; 32]).verifying_key();
        assert_eq!(wire["public_key"], BASE64.encode(key.as_bytes()));
        let signature =
            Signature::from_slice(&BASE64.decode(wire["signature"].as_str().unwrap()).unwrap())
                .unwrap();
        let bytes = opening_bytes(
            "octra-devnet-9871-cluster",
            "octra-devnet-9871-cluster",
            wire,
        );
        key.verify_strict(&bytes, &signature).unwrap();

        let mut tampered = wire.clone();
        tampered["ou"] = json!(if wire["ou"] == "1" { "2" } else { "1" });
        let tampered_bytes = opening_bytes(
            "octra-devnet-9871-cluster",
            "octra-devnet-9871-cluster",
            &tampered,
        );
        assert!(key.verify_strict(&tampered_bytes, &signature).is_err());
        let params: JsonValue = serde_json::from_str(wire["message"].as_str().unwrap()).unwrap();
        assert_eq!(params[0], SQL);
    }

    impl Transport for BudgetTransport {
        fn call(&self, _rpc: &str, method: &str, params: JsonValue) -> Result<JsonValue> {
            match method {
                "octra_runtimeVersion" => Ok(json!({
                    "chain_id": "octra-devnet-9871-cluster",
                    "tx_signing": { "mode": "opening", "domain": "octra-devnet-9871-cluster" }
                })),
                "octra_recommendedFee" => Ok(json!({
                    "lane": "circle_compute",
                    "minimum": "1",
                    "recommended": "1000",
                    "work_per_raw": "1",
                    "work_cap": "154000000"
                })),
                "octra_balance" => Ok(json!({ "pending_nonce": 41 })),
                "octra_circleViewAuth" => {
                    assert_eq!(params[1], "auth_info");
                    Ok(json!({
                        "configured": true,
                        "db_id": "1111111111111111111111111111111111111111111111111111111111111111",
                    }))
                }
                "octra_submit" => {
                    assert_budget_is_signed(&params[0]);
                    self.submitted.lock().unwrap().push(params[0].clone());
                    Ok(json!({ "tx_hash": wire_body_hash(&params[0]) }))
                }
                "contract_receipt" => {
                    *self.receipts.lock().unwrap() += 1;
                    Ok(json!({
                        "contract": "octABC",
                        "success": true,
                        "error": null,
                        "method": "exec"
                    }))
                }
                _ => panic!("unexpected RPC method {method}"),
            }
        }
    }

    fn database() -> (Database<BudgetTransport>, BudgetTransport) {
        let transport = BudgetTransport::default();
        let secret = SecretKey::from_bytes([1; 32]);
        let client = ClientBuilder::new()
            .rpc("mock://rpc")
            .secret_key(secret)
            .build_with_transport(transport.clone())
            .unwrap();
        let db = client
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        (db, transport)
    }

    #[test]
    fn explicit_budgets_reach_signed_typed_submissions_in_all_modes() {
        for (input, expected) in [
            ("1", "1"),
            ("20000000", "20000000"),
            (" 050000 ", "50000"),
        ] {
            let ou = Ou::parse(input).unwrap();
            for mode in 0..4 {
                let (db, transport) = database();
                let submitted = match mode {
                    0 => db.execute(SQL, ou).unwrap().submitted,
                    1 => db.submit(SQL, ou).unwrap(),
                    _ => {
                        let prepared = db.prepare_write(SQL, ou).unwrap();
                        assert_eq!(prepared.ou(), ou);
                        assert_eq!(prepared.ou().as_decimal_string(), expected);
                        assert_eq!(prepared.sql(), SQL);
                        assert_eq!(prepared.signing_mode(), TxSigningMode::Opening);
                        assert!(transport.submitted.lock().unwrap().is_empty());
                        let signed = db.sign(prepared).unwrap();
                        assert_budget_is_signed(&serde_json::to_value(signed.tx()).unwrap());
                        assert!(transport.submitted.lock().unwrap().is_empty());
                        if mode == 2 {
                            db.submit_signed_and_wait(signed).unwrap().submitted
                        } else {
                            db.submit_signed(signed).unwrap()
                        }
                    }
                };
                assert_eq!(submitted.tx_hash.len(), 64);
                let sent = transport.submitted.lock().unwrap();
                assert_eq!(sent.len(), 1);
                assert_eq!(sent[0]["ou"], expected);
                assert_eq!(sent[0]["nonce"], 42);
                assert_eq!(
                    *transport.receipts.lock().unwrap(),
                    usize::from(mode % 2 == 0)
                );
            }
        }
    }

    #[test]
    fn invalid_explicit_budgets_are_rejected_by_ou_parser() {
        for ou in [
            "",
            " ",
            "0",
            "-1",
            "+1",
            "1.5",
            "abc",
            "18446744073709551616",
        ] {
            assert!(Ou::parse(ou).is_err(), "OU: {ou:?}");
        }
    }

    #[test]
    fn devnet_rejects_budgets_above_standard_20m_cap_before_signing() {
        let (db, transport) = database();
        let over_cap = Ou::parse("20000001").unwrap();
        let err = db.prepare_write(SQL, over_cap).unwrap_err();
        assert_eq!(err.code(), Some("budget_exceeds_work_cap"));
        assert!(transport.submitted.lock().unwrap().is_empty());
    }

    #[test]
    fn default_typed_operations_keep_the_existing_signed_budget() {
        let (db, transport) = database();
        db.execute(SQL, Ou::DEFAULT_DEVNET).unwrap();
        db.submit(SQL, Ou::DEFAULT_DEVNET).unwrap();
        let confirmed = db.prepare_write(SQL, Ou::DEFAULT_DEVNET).unwrap();
        let no_wait = db.prepare_write(SQL, Ou::DEFAULT_DEVNET).unwrap();
        assert_eq!(confirmed.ou(), Ou::DEFAULT_DEVNET);
        assert_eq!(no_wait.ou(), Ou::DEFAULT_DEVNET);
        db.submit_signed_and_wait(db.sign(confirmed).unwrap())
            .unwrap();
        db.submit_signed(db.sign(no_wait).unwrap()).unwrap();
        let sent = transport.submitted.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert!(sent.iter().all(|wire| wire["ou"] == "20000000"));
        assert_eq!(*transport.receipts.lock().unwrap(), 2);
    }
}
