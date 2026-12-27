#[cfg(feature = "http")]
use super::config::load_config;
#[cfg(feature = "cli")]
use super::rpc::{
    AccountSnapshot, account_snapshot_for_network, next_nonce_for_network, next_nonce_with,
    wait_for_transaction_with,
};
#[cfg(any(feature = "http", test))]
use super::session::ClientBuilder;
#[cfg(any(feature = "cli", test))]
use super::session::NetworkSession;
#[cfg(feature = "http")]
use super::transport::HttpTransport;
#[cfg(feature = "cli")]
use super::write::{
    fetch_recommended_fee_for_policy, prepare_write_with_owner_auth, sign_and_submit_tx_with,
};
#[cfg(any(feature = "cli", test))]
use super::write::sign_and_submit_network_tx_with;
use super::{
    config::Config,
    error::{Error, ErrorKind, Result},
    results::{
        AuthInfo, ExecuteResult, ProgramInfo, QueryResult, StorageInfo, SubmittedTransaction,
        verify_receipt_for_circle,
    },
    rpc::{
        auth_info_with, circle_info_with, circle_program_with, program_info_with,
        query_typed_table_with, recommended_fee_with, view_with, wait_for_receipt_with,
    },
    session::{ClientState, Session},
    transport::Transport,
    write::{PreparedWrite, SignedWrite, prepare_write_with, sign_write, submit_signed_write_with},
};
use crate::protocol::budget::{FeeQuote, Ou};
use crate::protocol::target::DatabaseTarget;
#[cfg(feature = "cli")]
use crate::protocol::target::ReadMode;
#[cfg(feature = "cli")]
use crate::protocol::tx::NetworkPin;
#[cfg(any(feature = "cli", test))]
use crate::protocol::tx::Tx;
use serde_json::Value;
#[cfg(feature = "cli")]
use serde_json::json;
use std::sync::Arc;

#[cfg(feature = "http")]
/// Configured client used to open Circle-backed SQLite databases.
///
/// [`Client::default`] is purely in-memory: it uses bundled network profiles,
/// reads no files, reads no environment variables, and discovers no wallets.
pub struct Client<T = HttpTransport> {
    state: ClientState,
    transport: Arc<T>,
}

#[cfg(not(feature = "http"))]
/// Configured client used to open Circle-backed SQLite databases.
pub struct Client<T> {
    state: ClientState,
    transport: Arc<T>,
}

impl<T> Clone for Client<T> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            transport: Arc::clone(&self.transport),
        }
    }
}

#[cfg(feature = "http")]
impl Default for Client<HttpTransport> {
    fn default() -> Self {
        Self {
            state: ClientState::bundled_default(),
            transport: Arc::new(HttpTransport::new()),
        }
    }
}

#[cfg(feature = "http")]
impl Client<HttpTransport> {
    /// Start an explicit [`ClientBuilder`].
    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Load the default local config once and construct a client with [`HttpTransport`].
    pub fn from_default_config() -> Result<Self> {
        let config = load_config()?;
        Self::from_config(config)
    }

    /// Construct a client from an explicit [`Config`] with [`HttpTransport`].
    pub fn from_config(config: Config) -> Result<Self> {
        let mut builder = ClientBuilder::new();
        if let Some(wallet) = config.wallet.clone() {
            builder = builder.wallet_file(wallet);
        }
        builder.config(config).build()
    }
}

impl<T: Transport> Client<T> {
    pub(crate) fn from_parts(state: ClientState, transport: Arc<T>) -> Self {
        Self { state, transport }
    }

    /// Return the active configuration captured by this client.
    pub fn config(&self) -> &Config {
        &self.state.config
    }

    /// Return the underlying RPC transport shared by all databases opened from this client.
    pub fn transport(&self) -> &T {
        self.transport.as_ref()
    }

    /// Open a database by saved name, Circle ID, or `oct://` URI.
    pub fn database(&self, target: impl Into<String>) -> Result<Database<T>> {
        let session = self.state.open_session(&target.into())?;
        Ok(Database {
            session,
            transport: Arc::clone(&self.transport),
        })
    }

    /// Open the configured `default_database`, if one is set in this client's config.
    pub fn default_database(&self) -> Result<Database<T>> {
        let name = self.state.config.default_database.as_deref().ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Config,
                "no database supplied and no default database is configured",
            )
        })?;
        self.database(name)
    }

    #[cfg(any(feature = "cli", test))]
    pub(crate) fn open_network(&self, network: &str) -> Result<NetworkClient<T>> {
        let session = self.state.open_network(network)?;
        Ok(NetworkClient {
            session,
            transport: Arc::clone(&self.transport),
        })
    }
}

/// Network-scoped client for control-plane RPCs without a Circle ID (such as `deploy_circle`).
#[cfg(any(feature = "cli", test))]
pub(crate) struct NetworkClient<T> {
    session: NetworkSession,
    transport: Arc<T>,
}

#[cfg(any(feature = "cli", test))]
impl<T> Clone for NetworkClient<T> {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            transport: Arc::clone(&self.transport),
        }
    }
}

#[cfg(any(feature = "cli", test))]
impl<T: Transport> NetworkClient<T> {
    #[cfg(feature = "cli")]
    pub(crate) fn rpc(&self) -> &str {
        self.session.rpc()
    }

    pub(crate) fn caller(&self) -> &str {
        self.session.caller()
    }

    pub(crate) fn public_key_b64(&self) -> &str {
        self.session.public_key_b64()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn intent_public_key(&self) -> [u8; 32] {
        self.session.intent_public_key()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn require_network_pin(&self) -> Result<&NetworkPin> {
        self.session.require_network_pin()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn next_nonce(&self) -> Result<i64> {
        next_nonce_for_network(self.transport.as_ref(), &self.session)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn account_snapshot(&self) -> Result<AccountSnapshot> {
        account_snapshot_for_network(self.transport.as_ref(), &self.session)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn recommended_fee_for_policy(&self, op_type: &str) -> Result<Option<FeeQuote>> {
        let pin = self.session.require_network_pin()?;
        fetch_recommended_fee_for_policy(self.transport.as_ref(), self.session.rpc(), pin, op_type)
    }

    pub(crate) fn submit_tx(&self, tx: Tx) -> Result<Value> {
        sign_and_submit_network_tx_with(self.transport.as_ref(), &self.session, tx)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn wait_for_transaction(&self, tx_hash: &str) -> Result<Value> {
        wait_for_transaction_with(self.transport.as_ref(), self.session.rpc(), tx_hash)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn open_circle_database(
        &self,
        circle: String,
        read_mode: ReadMode,
        explicit_db_id: Option<String>,
    ) -> Database<T> {
        Database {
            session: self
                .session
                .to_circle_session(circle, read_mode, explicit_db_id),
            transport: Arc::clone(&self.transport),
        }
    }
}

#[cfg(feature = "http")]
/// Opened Circle-backed SQLite database.
pub struct Database<T = HttpTransport> {
    session: Session,
    transport: Arc<T>,
}

#[cfg(not(feature = "http"))]
/// Opened Circle-backed SQLite database.
pub struct Database<T> {
    session: Session,
    transport: Arc<T>,
}

impl<T> Clone for Database<T> {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            transport: Arc::clone(&self.transport),
        }
    }
}

impl<T: Transport> Database<T> {
    /// Return the resolved database target.
    pub fn target(&self) -> &DatabaseTarget {
        self.session.target()
    }

    /// Return the resolved Octra RPC endpoint URL.
    pub fn rpc(&self) -> &str {
        self.session.rpc()
    }

    /// Return the active caller address used for reads and owner writes.
    pub fn caller(&self) -> &str {
        self.session.caller()
    }

    /// Return the underlying RPC transport.
    pub fn transport(&self) -> &T {
        self.transport.as_ref()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn network_pin(&self) -> Option<&NetworkPin> {
        self.session.network_pin()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn require_network_pin(&self) -> Result<&NetworkPin> {
        self.session.require_network_pin()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn recommended_fee_for_policy(&self, op_type: &str) -> Result<Option<FeeQuote>> {
        let pin = self.session.require_network_pin()?;
        fetch_recommended_fee_for_policy(self.transport.as_ref(), self.session.rpc(), pin, op_type)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn wallet_load_error(&self) -> Option<&str> {
        self.session.wallet_load_error()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn public_key_b64(&self) -> Result<&str> {
        self.session.public_key_b64()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn intent_public_key(&self) -> Result<[u8; 32]> {
        self.session.intent_public_key()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn open_other(&self, target: &str) -> Result<Self> {
        Ok(Self {
            session: self.session.open_database(target)?,
            transport: Arc::clone(&self.transport),
        })
    }

    #[cfg(feature = "cli")]
    pub(crate) fn with_transport<U: Transport>(&self, transport: U) -> Database<U> {
        Database {
            session: self.session.clone(),
            transport: Arc::new(transport),
        }
    }

    /// Run read-only SQL and return native typed SQLite rows decoded directly from OSR1.
    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        query_typed_table_with(self.transport.as_ref(), &self.session, sql)
    }

    #[cfg(test)]
    pub(crate) fn query_value(&self, sql: &str) -> Result<Value> {
        Ok(self.query(sql)?.to_json_value())
    }

    pub(crate) fn view_raw(&self, method: &str, params: Vec<Value>) -> Result<Value> {
        view_with(self.transport.as_ref(), &self.session, method, params)
    }

    pub(crate) fn circle_info_raw(&self) -> Result<Value> {
        circle_info_with(self.transport.as_ref(), &self.session)
    }

    pub(crate) fn program_info_raw(&self) -> Result<Value> {
        program_info_with(self.transport.as_ref(), &self.session)
    }

    pub(crate) fn circle_program_raw(&self) -> Result<Value> {
        circle_program_with(self.transport.as_ref(), &self.session)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn next_nonce(&self) -> Result<i64> {
        next_nonce_with(self.transport.as_ref(), &self.session)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn submit_tx_raw(&self, tx: Tx, no_wait: bool) -> Result<Value> {
        sign_and_submit_tx_with(self.transport.as_ref(), &self.session, tx, no_wait)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn wait_for_receipt_raw(&self, tx_hash: &str) -> Result<Value> {
        wait_for_receipt_with(self.transport.as_ref(), &self.session, tx_hash)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn wait_for_transaction_raw(&self, tx_hash: &str) -> Result<Value> {
        wait_for_transaction_with(self.transport.as_ref(), self.session.rpc(), tx_hash)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn transaction_raw(&self, tx_hash: &str) -> Result<Value> {
        self.transport
            .call(self.session.rpc(), "octra_transaction", json!([tx_hash]))
    }

    #[cfg(feature = "cli")]
    pub(crate) fn transactions_by_address_raw(
        &self,
        address: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Value> {
        self.transport.call(
            self.session.rpc(),
            "octra_transactionsByAddress",
            json!([address, limit, offset]),
        )
    }

    /// Submit a write with an explicit [`Ou`] budget and wait for its verified receipt.
    pub fn execute(&self, sql: &str, ou: Ou) -> Result<ExecuteResult> {
        ExecuteResult::from_value(self.execute_value_with_ou(sql, false, ou)?)
    }

    /// Submit a write with an explicit [`Ou`] budget without waiting for confirmation.
    pub fn submit(&self, sql: &str, ou: Ou) -> Result<SubmittedTransaction> {
        SubmittedTransaction::from_value(self.execute_value_with_ou(sql, true, ou)?)
    }

    /// Query `octra_recommendedFee` for an operation type (e.g., `"circle_call"`, `"deploy_circle"`).
    pub fn recommended_fee(&self, op_type: &str) -> Result<FeeQuote> {
        recommended_fee_with(self.transport.as_ref(), self.session.rpc(), op_type)
    }

    pub(crate) fn execute_value_with_ou(&self, sql: &str, no_wait: bool, ou: Ou) -> Result<Value> {
        let prepared = self.prepare_write(sql, ou)?;
        let signed = self.sign(prepared)?;
        submit_signed_write_with(self.transport.as_ref(), &self.session, signed, no_wait)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn execute_value_with_owner_auth_ou(
        &self,
        sql: &str,
        db_id: &str,
        owner_pubkey: &str,
        ou: Ou,
        verify_pinned_db_id: bool,
    ) -> Result<Value> {
        let prepared = prepare_write_with_owner_auth(
            self.transport.as_ref(),
            &self.session,
            sql,
            db_id,
            owner_pubkey,
            ou,
            verify_pinned_db_id,
        )?;
        let signed = sign_write(&self.session, prepared)?;
        submit_signed_write_with(self.transport.as_ref(), &self.session, signed, false)
    }

    /// Prepare a write with an explicit [`Ou`] budget for later single-use signing and submission.
    pub fn prepare_write(&self, sql: &str, ou: Ou) -> Result<PreparedWrite> {
        prepare_write_with(self.transport.as_ref(), &self.session, sql, ou)
    }

    /// Sign a prepared write with the database session wallet, consuming it so it cannot be reused.
    pub fn sign(&self, prepared: PreparedWrite) -> Result<SignedWrite> {
        sign_write(&self.session, prepared)
    }

    /// Submit a signed write without waiting for confirmation, consuming it.
    pub fn submit_signed(&self, signed: SignedWrite) -> Result<SubmittedTransaction> {
        SubmittedTransaction::from_value(submit_signed_write_with(
            self.transport.as_ref(),
            &self.session,
            signed,
            true,
        )?)
    }

    /// Submit a signed write and wait for its verified receipt, consuming it.
    pub fn submit_signed_and_wait(&self, signed: SignedWrite) -> Result<ExecuteResult> {
        ExecuteResult::from_value(submit_signed_write_with(
            self.transport.as_ref(),
            &self.session,
            signed,
            false,
        )?)
    }

    /// Wait for a submitted transaction receipt and verify both Circle identity and SQL execution status.
    pub fn wait(&self, submitted: &SubmittedTransaction) -> Result<ExecuteResult> {
        let expected_circle = &self.session.target().circle;
        if submitted.circle != *expected_circle {
            return Err(Error::with_code_and_details(
                ErrorKind::Receipt,
                "receipt_target_mismatch",
                format!(
                    "submitted transaction Circle {} does not match selected database Circle {expected_circle}",
                    submitted.circle
                ),
                [
                    ("circle", Value::String(expected_circle.clone())),
                    ("submitted_circle", Value::String(submitted.circle.clone())),
                    ("next", Value::String("inspect_status".to_string())),
                ],
            ));
        }
        let receipt = wait_for_receipt_with(
            self.transport.as_ref(),
            &self.session,
            &submitted.tx_hash,
        )?;
        verify_receipt_for_circle(&receipt, expected_circle)
            .map_err(|error| error.with_context(format!("tx_hash: {}", submitted.tx_hash)))?;
        let mut value = serde_json::Map::new();
        value.insert("circle".to_string(), Value::String(submitted.circle.clone()));
        value.insert("wallet".to_string(), Value::String(submitted.wallet.clone()));
        value.insert(
            "tx_hash".to_string(),
            Value::String(submitted.tx_hash.clone()),
        );
        value.insert("result".to_string(), submitted.result.clone());
        value.insert("receipt".to_string(), receipt);
        ExecuteResult::from_value(Value::Object(value))
    }

    /// Read owner-write authorization metadata.
    pub fn auth_info(&self) -> Result<AuthInfo> {
        auth_info_with(self.transport.as_ref(), &self.session)
    }

    /// Read deployed Circle program metadata.
    pub fn program_info(&self) -> Result<ProgramInfo> {
        ProgramInfo::from_value(program_info_with(self.transport.as_ref(), &self.session)?)
    }

    /// Read Circle-backed SQLite storage state and effective limits.
    pub fn storage_info(&self) -> Result<StorageInfo> {
        StorageInfo::from_value(view_with(
            self.transport.as_ref(),
            &self.session,
            "storage_info",
            vec![],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::wallet::SecretKey;
    use crate::client::{Error, ErrorKind};
    use crate::protocol::tx::Tx;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct MockTransport {
        calls: Arc<Mutex<Vec<String>>>,
        receipt: Arc<Mutex<Value>>,
        runtime: Value,
        public_modes: Option<(&'static str, &'static str)>,
    }

    impl Default for MockTransport {
        fn default() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                receipt: Arc::new(Mutex::new(json!({
                    "contract": "octABC",
                    "success": true,
                    "error": null,
                    "method": "exec",
                }))),
                runtime: json!({
                    "chain_id": "octra-devnet-9871-cluster",
                    "tx_signing": { "mode": "opening", "domain": "octra-devnet-9871-cluster" }
                }),
                public_modes: None,
            }
        }
    }

    impl MockTransport {
        fn with_receipt(receipt: Value) -> Self {
            Self {
                receipt: Arc::new(Mutex::new(receipt)),
                ..Self::default()
            }
        }

        fn public_read_circle() -> Self {
            Self {
                public_modes: Some(("gateway_allowed", "public_resources")),
                ..Self::default()
            }
        }

        fn public_native_read_circle() -> Self {
            Self {
                public_modes: Some(("native_sealed", "public_resources")),
                ..Self::default()
            }
        }
    }

    impl Transport for MockTransport {
        fn call(&self, _rpc: &str, method: &str, params: Value) -> Result<Value> {
            self.calls.lock().unwrap().push(method.to_string());
            match method {
                "octra_circleInfo" => {
                    if let Some((browser_mode, resource_mode)) = self.public_modes {
                        Ok(json!({
                            "privacy_class": "public",
                            "browser_mode": browser_mode,
                            "resource_mode": resource_mode,
                        }))
                    } else {
                        Ok(json!({
                            "privacy_class": "sealed",
                            "browser_mode": "native_sealed",
                            "resource_mode": "sealed_read",
                        }))
                    }
                }
                "octra_circleViewAuth" => {
                    let circle_method = params
                        .as_array()
                        .and_then(|params| params.get(1))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if circle_method == "auth_info" {
                        return Ok(json!({
                            "configured": true,
                            "db_id": "1111111111111111111111111111111111111111111111111111111111111111",
                        }));
                    }
                    if circle_method == "storage_info" {
                        return Ok(storage_info_fixture());
                    }
                    let vector: Value =
                        serde_json::from_str(include_str!("../../tests/fixtures/osr1/basic.json"))
                            .unwrap();
                    Ok(Value::String(format!(
                        "OSR1:{}",
                        vector["payload_b64"].as_str().unwrap()
                    )))
                }
                "octra_circleView" => {
                    let circle_method = params
                        .as_array()
                        .and_then(|params| params.get(1))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if circle_method == "storage_info" {
                        return Ok(storage_info_fixture());
                    }
                    let vector: Value =
                        serde_json::from_str(include_str!("../../tests/fixtures/osr1/basic.json"))
                            .unwrap();
                    Ok(Value::String(format!(
                        "OSR1:{}",
                        vector["payload_b64"].as_str().unwrap()
                    )))
                }
                "octra_circleProgramInfo" | "octra_circleProgramInfoAuth" => Ok(json!({
                    "version": "wasm-v1",
                    "code_hash": "abc",
                    "code_bytes": 123,
                })),
                "octra_runtimeVersion" => Ok(self.runtime.clone()),
                "octra_balance" => Ok(json!({ "pending_nonce": 41 })),
                "octra_submit" => Ok(json!({
                    "tx_hash": crate::client::write::test_wire_tx_hash(&params[0])
                })),
                "contract_receipt" => Ok(self.receipt.lock().unwrap().clone()),
                _ => Err(Error::with_kind(
                    ErrorKind::Other,
                    format!("unexpected method {method}"),
                )),
            }
        }
    }

    struct ContractErrorTransport;

    impl Transport for ContractErrorTransport {
        fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
            match method {
                "octra_circleViewAuth" => Ok(Value::String(
                    r#"{"ok":false,"error":"sqlite_prepare_failed","detail":"no such table: companion"}"#.to_string(),
                )),
                _ => Err(Error::with_kind(
                    ErrorKind::Other,
                    format!("unexpected method {method}"),
                )),
            }
        }
    }

    fn signed_client<T: Transport>(transport: T) -> Client<T> {
        ClientBuilder::new()
            .rpc("mock://rpc")
            .secret_key(SecretKey::from_bytes([1u8; 32]))
            .build_with_transport(transport)
            .unwrap()
    }

    fn public_client<T: Transport>(transport: T) -> Client<T> {
        ClientBuilder::new()
            .rpc("mock://rpc")
            .build_with_transport(transport)
            .unwrap()
    }

    fn storage_info_fixture() -> Value {
        json!({
            "ok": true,
            "storage": "circle_key_value_page_vfs",
            "meta_key": "octra.sqlite.vfs.v1.meta",
            "exists": true,
            "page_size": 4096,
            "file_bytes": 8192,
            "page_count": 2,
            "generation": 7,
            "commit_protocol": "generation_manifest_v4",
            "meta_version": 4,
            "owner_sequence": 9,
            "max_dirty_pages": 1024,
            "max_db_pages": 8069,
            "max_db_file_bytes": 33_050_624,
            "stable_storage_limit_bytes": 33_554_432,
            "query_vdbe_steps": 5_000_000,
            "exec_vdbe_steps": 25_000_000,
        })
    }

    #[test]
    fn database_query_uses_transport_and_returns_typed_rows() {
        let transport = MockTransport::default();
        let calls = transport.calls.clone();
        let db = signed_client(transport)
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let result = db.query("select * from demo").unwrap();
        assert_eq!(result.columns()[0], "nil");
        assert_eq!(result.len(), 1);
        let row = result.row(0).unwrap();
        assert_eq!(row.get_by_name::<i64>("integer").unwrap(), -7);
        assert_eq!(row.get_by_name::<&str>("text").unwrap(), "Ada");
        assert_eq!(row.get_by_name::<&[u8]>("blob").unwrap(), b"AB");
        assert_eq!(calls.lock().unwrap().as_slice(), ["octra_circleViewAuth"]);
    }

    #[test]
    fn public_database_query_uses_unsigned_circle_view() {
        let transport = MockTransport::default();
        let calls = transport.calls.clone();
        let db = public_client(transport)
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        let result = db.query("select * from demo").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(calls.lock().unwrap().as_slice(), ["octra_circleView"]);
    }

    #[test]
    fn auto_database_query_detects_public_circle_without_wallet() {
        let transport = MockTransport::public_read_circle();
        let calls = transport.calls.clone();
        let db = public_client(transport)
            .database("oct://devnet/octABC")
            .unwrap();
        let result = db.query("select * from demo").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["octra_circleInfo", "octra_circleView"]
        );
    }

    #[test]
    fn auto_database_query_uses_octra_privacy_class_for_native_public_circle() {
        let transport = MockTransport::public_native_read_circle();
        let calls = transport.calls.clone();
        let db = public_client(transport)
            .database("oct://devnet/octABC")
            .unwrap();
        assert_eq!(db.query("select 1").unwrap().len(), 1);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["octra_circleInfo", "octra_circleView"]
        );
    }

    #[test]
    fn query_typed_rejects_malformed_non_osr1_payloads_instead_of_empty_table() {
        struct JunkQueryTransport;
        impl Transport for JunkQueryTransport {
            fn call(&self, _rpc: &str, _method: &str, _params: Value) -> Result<Value> {
                Ok(json!({ "result": "{\"ok\":true,\"unexpected\":123}" }))
            }
        }
        let client = ClientBuilder::new()
            .rpc("mock://rpc")
            .build_with_transport(JunkQueryTransport)
            .unwrap();
        let db = client
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        let err = db.query("select 1;").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Decode);
        let err_val = db.query_value("select 1;").unwrap_err();
        assert_eq!(err_val.kind(), ErrorKind::Decode);
    }

    #[test]
    fn public_program_info_uses_unsigned_rpc_without_wallet() {
        let transport = MockTransport::default();
        let calls = transport.calls.clone();
        let db = public_client(transport)
            .database("oct://devnet/octABC?read_mode=public")
            .unwrap();
        let info = db.program_info().unwrap();
        assert_eq!(info.code_hash.as_deref(), Some("abc"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["octra_circleProgramInfo"]
        );
    }

    #[test]
    fn auto_program_info_detects_public_circle_without_wallet() {
        let transport = MockTransport::public_read_circle();
        let calls = transport.calls.clone();
        let db = public_client(transport)
            .database("oct://devnet/octABC")
            .unwrap();
        assert_eq!(db.program_info().unwrap().code_hash.as_deref(), Some("abc"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["octra_circleInfo", "octra_circleProgramInfo"]
        );
    }

    #[test]
    fn database_storage_info_returns_typed_state_and_limits() {
        let db = signed_client(MockTransport::default())
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let info = db.storage_info().unwrap();
        assert_eq!(info.page_size, 4096);
        assert_eq!(info.file_bytes, 8192);
        assert_eq!(info.owner_sequence, Some(9));
        assert_eq!(info.max_db_file_bytes, Some(33_050_624));
        assert_eq!(info.query_vdbe_steps, Some(5_000_000));
        assert_eq!(info.raw()["generation"], 7);
    }

    #[test]
    fn database_query_surfaces_contract_sql_errors() {
        let db = signed_client(ContractErrorTransport)
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let error = db.query("select * from companion;").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Rpc);
        assert!(error.to_string().contains("sqlite_prepare_failed"));
        assert!(error.to_string().contains("no such table: companion"));
    }

    #[test]
    fn database_execute_errors_on_failed_receipt() {
        let transport = MockTransport::with_receipt(json!({
            "contract": "octABC",
            "success": false,
            "error": "near \"bad\": syntax error",
            "method": "exec",
        }));
        let db = signed_client(transport)
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let error = db.execute("bad sql", Ou::DEFAULT_DEVNET).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Receipt);
        assert!(error.to_string().contains("syntax error"));
        assert!(error.to_string().contains("tx_hash: "));
    }

    #[test]
    fn database_execute_preserves_receipt_error_code_with_tx_context() {
        let transport = MockTransport::with_receipt(json!({
            "contract": "octABC",
            "success": true,
            "error": null,
            "events": [{
                "event": "octra.sqlite.error",
                "values": ["exec_budget_exceeded:statement exceeded execution budget"]
            }]
        }));
        let db = signed_client(transport)
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let error = db
            .execute("select expensive_work();", Ou::DEFAULT_DEVNET)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Receipt);
        assert_eq!(error.code(), Some("exec_budget_exceeded"));
        assert!(error.to_string().contains("execution budget"));
        assert!(error.to_string().contains("tx_hash: "));
    }

    #[test]
    fn database_execute_and_wait_reject_missing_or_mismatched_receipt_circle() {
        for bad_receipt in [
            json!({"success": true, "error": null}),
            json!({"contract": "octOTHER", "success": true, "error": null}),
        ] {
            let db = signed_client(MockTransport::with_receipt(bad_receipt.clone()))
                .database("oct://devnet/octABC?read_mode=sealed")
                .unwrap();
            let err = db
                .execute("create table demo(id integer);", Ou::DEFAULT_DEVNET)
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Receipt);
            assert_eq!(err.code(), Some("receipt_target_mismatch"));

            let submitted = db
                .submit("create table demo(id integer);", Ou::DEFAULT_DEVNET)
                .unwrap();
            let wait_err = db.wait(&submitted).unwrap_err();
            assert_eq!(wait_err.kind(), ErrorKind::Receipt);
            assert_eq!(wait_err.code(), Some("receipt_target_mismatch"));
        }
    }

    #[test]
    fn auto_query_rejects_unsupported_scoped_and_circle_privacy_classes() {
        struct ScopedCircleTransport(&'static str);
        impl Transport for ScopedCircleTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
                assert_eq!(method, "octra_circleInfo");
                Ok(json!({
                    "privacy_class": self.0,
                    "browser_mode": "native_sealed",
                    "resource_mode": "sealed_read"
                }))
            }
        }
        for class in ["scoped", "circle"] {
            let db = public_client(ScopedCircleTransport(class))
                .database("oct://devnet/octABC")
                .unwrap();
            let err = db.query("select 1;").unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Protocol);
            assert_eq!(err.code(), Some("unsupported_privacy_class"));
        }
    }

    #[test]
    fn generic_tx_submit_allows_deploy_destination_through_network_client() {
        let transport = MockTransport::default();
        let calls = transport.calls.clone();
        let client = signed_client(transport);
        let network = client.open_network("devnet").unwrap();
        let tx = Tx::unsigned(
            network.caller(),
            "octNewCircle",
            42,
            "1000",
            1000.0,
            "deploy_circle",
        )
        .unwrap()
        .with_message("{}")
        .with_public_key(network.public_key_b64());
        let result = network.submit_tx(tx).unwrap();
        assert_eq!(result["circle"], "octNewCircle");
        assert_eq!(result["tx_hash"].as_str().unwrap().len(), 64);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["octra_runtimeVersion", "octra_submit"]
        );
    }

    #[test]
    fn prepared_write_must_match_signing_database() {
        let client = signed_client(MockTransport::default());
        let db_a = client
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let db_b = client
            .database("oct://devnet/octDEF?read_mode=sealed")
            .unwrap();
        let prepared = db_a
            .prepare_write("create table demo(id integer);", Ou::DEFAULT_DEVNET)
            .unwrap();
        let error = db_b.sign(prepared).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Authorization);
    }
}
