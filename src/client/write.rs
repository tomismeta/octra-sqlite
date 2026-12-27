#[cfg(any(feature = "cli", test))]
use super::session::NetworkSession;
use super::{
    error::{Error, ErrorKind, Result},
    results::verify_receipt_for_circle,
    rpc::{
        auth_info_with, compact_json, next_nonce_with, recommended_fee_with, rpc_call,
        verify_runtime_signing_mode, wait_for_receipt_with,
    },
    session::Session,
    transport::Transport,
};
use crate::protocol::{
    budget::{
        BudgetReject, DEVNET_WORK_PER_RAW, MAINNET_CIRCLE_WORK_CAP, MAINNET_WORK_PER_RAW, Ou,
        STANDARD_CIRCLE_WORK_CAP, validate_circle_call_budget,
    },
    osw1,
    submission_policy::{SubmitHashCheck, SubmitHashVerdict, evaluate_submit_hash},
    tx::{self, NetworkPin, Tx, TxSigningMode},
};
use serde_json::{Map, Value, json};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unsigned owner-write transaction plus the SQL, verified network profile, and OSW1 intent it commits to.
///
/// `PreparedWrite` is intentionally non-`Clone` and consumed by signing so a single nonce and
/// OSW1 intent cannot be silently signed or submitted twice.
///
/// ```compile_fail
/// use octra_sqlite::client::PreparedWrite;
/// fn require_clone<T: Clone>() {}
/// require_clone::<PreparedWrite>();
/// ```
#[derive(PartialEq)]
pub struct PreparedWrite {
    sql: String,
    method: String,
    nonce: i64,
    timestamp: f64,
    circle: String,
    wallet: String,
    public_key: String,
    ou: Ou,
    network_pin: NetworkPin,
    signing_mode: TxSigningMode,
    owner_write: PreparedOwnerWrite,
}

impl PreparedWrite {
    /// Return the SQL committed to by this write.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Return the Circle method selected for execution.
    pub fn method(&self) -> &str {
        &self.method
    }

    /// Return the Octra account nonce captured during preparation.
    pub fn nonce(&self) -> i64 {
        self.nonce
    }

    /// Return the Octra transaction timestamp captured during preparation.
    pub fn timestamp(&self) -> f64 {
        self.timestamp
    }

    /// Return the target Circle ID.
    pub fn circle(&self) -> &str {
        &self.circle
    }

    /// Return the submitting wallet address.
    pub fn wallet(&self) -> &str {
        &self.wallet
    }

    /// Return the signing public key encoded for Octra RPC.
    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    /// Return the validated Octra unit budget that will be signed into the transaction.
    pub fn ou(&self) -> Ou {
        self.ou
    }

    /// Return the pinned network identity verified against `octra_runtimeVersion`.
    pub fn network_pin(&self) -> &NetworkPin {
        &self.network_pin
    }

    /// Return the verified transaction signing mode (`Opening` on mainnet).
    pub fn signing_mode(&self) -> TxSigningMode {
        self.signing_mode
    }

    /// Return the prepared OSW1 owner-write metadata.
    pub fn owner_write(&self) -> &PreparedOwnerWrite {
        &self.owner_write
    }
}

impl fmt::Debug for PreparedWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedWrite")
            .field("method", &self.method)
            .field("nonce", &self.nonce)
            .field("circle", &self.circle)
            .field("wallet", &self.wallet)
            .field("ou", &self.ou)
            .field("network_pin", &self.network_pin)
            .field("signing_mode", &self.signing_mode)
            .field("owner_write", &self.owner_write)
            .finish_non_exhaustive()
    }
}

/// Database identity and sequence bound into a prepared OSW1 intent.
#[derive(Clone, PartialEq, Eq)]
pub struct PreparedOwnerWrite {
    db_id: String,
    owner_pubkey: String,
    sequence: u64,
    frame_hex: String,
}

impl PreparedOwnerWrite {
    /// Return the OSW1 database identity as hex.
    pub fn db_id(&self) -> &str {
        &self.db_id
    }

    /// Return the expected owner public key as hex.
    pub fn owner_pubkey(&self) -> &str {
        &self.owner_pubkey
    }

    /// Return the owner-write sequence committed to by the intent.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Return the complete OSW1 frame as hex.
    pub fn frame_hex(&self) -> &str {
        &self.frame_hex
    }
}

impl fmt::Debug for PreparedOwnerWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedOwnerWrite")
            .field("db_id", &self.db_id)
            .field("owner_pubkey", &self.owner_pubkey)
            .field("sequence", &self.sequence)
            .field("frame_hex", &"<redacted>")
            .finish()
    }
}

/// Signed Octra transaction ready for single-use submission.
///
/// `SignedWrite` is intentionally non-`Clone` and consumed on submission so a signed
/// transaction cannot be accidentally resubmitted.
///
/// ```compile_fail
/// use octra_sqlite::client::SignedWrite;
/// fn require_clone<T: Clone>() {}
/// require_clone::<SignedWrite>();
/// ```
#[derive(PartialEq)]
pub struct SignedWrite {
    tx: Tx,
    body_hash: String,
    network_pin: NetworkPin,
    db_id: String,
}

impl SignedWrite {
    /// Borrow the signed Octra transaction.
    pub fn tx(&self) -> &Tx {
        &self.tx
    }

    /// Return the locally computed canonical transaction `body_hash`.
    pub fn body_hash(&self) -> &str {
        &self.body_hash
    }

    /// Return the network pin verified when this transaction was signed.
    pub fn network_pin(&self) -> &NetworkPin {
        &self.network_pin
    }

    /// Return the OSW1 database identity bound into this signed write.
    pub fn db_id(&self) -> &str {
        &self.db_id
    }

    /// Consume the wrapper and return the signed transaction.
    pub fn into_tx(self) -> Tx {
        self.tx
    }

    pub(super) fn new(tx: Tx, network_pin: NetworkPin, db_id: String) -> Self {
        let body_hash = tx::body_hash(&tx);
        Self {
            tx,
            body_hash,
            network_pin,
            db_id,
        }
    }
}

impl fmt::Debug for SignedWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedWrite")
            .field("circle", &self.tx.to())
            .field("wallet", &self.tx.from())
            .field("nonce", &self.tx.nonce())
            .field("method", &self.tx.encrypted_data())
            .field("body_hash", &self.body_hash)
            .finish_non_exhaustive()
    }
}

pub(super) fn prepare_write_with<T: Transport>(
    transport: &T,
    session: &Session,
    sql: &str,
    ou: Ou,
) -> Result<PreparedWrite> {
    let pin = session.require_network_pin()?.clone();
    let signing_mode = verify_runtime_signing_mode(transport, session.rpc(), &pin)?;
    verify_circle_call_ou_for_network(transport, session.rpc(), &pin, ou)?;
    let nonce = next_nonce_with(transport, session)?;
    let timestamp = now_timestamp();
    let method = "exec";
    let auth = auth_info_with(transport, session).map_err(|error| {
        error.with_context(
            "could not read Circle auth_info; refusing to choose unsigned exec implicitly",
        )
    })?;
    if !auth.configured {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "database is not owner-write-personalized; refusing unsigned SQL write",
        ));
    }
    verify_expected_db_id(session, &auth.db_id, "RPC auth_info")?;
    prepare_write_with_owner_parts(
        session,
        sql,
        PreparedWriteContext {
            ou,
            nonce,
            timestamp,
            method,
            network_pin: pin,
            signing_mode,
        },
        OwnerWriteAuth {
            db_id: &auth.db_id,
            owner_pubkey: auth.owner_pubkey.as_deref(),
        },
    )
}

#[cfg(feature = "cli")]
pub(super) fn prepare_write_with_owner_auth<T: Transport>(
    transport: &T,
    session: &Session,
    sql: &str,
    db_id: &str,
    owner_pubkey: &str,
    ou: Ou,
    verify_pinned_db_id: bool,
) -> Result<PreparedWrite> {
    if verify_pinned_db_id {
        verify_expected_db_id(session, db_id, "supplied owner auth")?;
    }
    let pin = session.require_network_pin()?.clone();
    let signing_mode = verify_runtime_signing_mode(transport, session.rpc(), &pin)?;
    verify_circle_call_ou_for_network(transport, session.rpc(), &pin, ou)?;
    let nonce = next_nonce_with(transport, session)?;
    let timestamp = now_timestamp();
    let method = "exec";
    prepare_write_with_owner_parts(
        session,
        sql,
        PreparedWriteContext {
            ou,
            nonce,
            timestamp,
            method,
            network_pin: pin,
            signing_mode,
        },
        OwnerWriteAuth {
            db_id,
            owner_pubkey: Some(owner_pubkey),
        },
    )
}

fn rpc_method_unsupported(error: &Error) -> bool {
    if error.kind() != ErrorKind::Rpc {
        return false;
    }
    matches!(
        error.code(),
        Some("-32601" | "method_not_found" | "rpc_method_not_found")
    )
}

#[cfg(feature = "cli")]
pub(crate) fn fetch_recommended_fee_for_policy<T: Transport>(
    transport: &T,
    rpc: &str,
    pin: &NetworkPin,
    op_type: &str,
) -> Result<Option<crate::protocol::budget::FeeQuote>> {
    fetch_recommended_fee_inner(transport, rpc, pin, op_type)
}

fn fetch_recommended_fee_inner<T: Transport>(
    transport: &T,
    rpc: &str,
    pin: &NetworkPin,
    op_type: &str,
) -> Result<Option<crate::protocol::budget::FeeQuote>> {
    match recommended_fee_with(transport, rpc, op_type) {
        Ok(quote) => Ok(Some(quote)),
        Err(error) if error.kind() == ErrorKind::Decode => {
            Err(error.with_context("malformed octra_recommendedFee response"))
        }
        Err(error) if rpc_method_unsupported(&error) => Ok(None),
        Err(error) if pin.is_mainnet() => Err(error.with_context(format!(
            "cannot verify mainnet fee terms for {op_type} via octra_recommendedFee before signing"
        ))),
        Err(_) => Ok(None),
    }
}

fn verify_circle_call_ou_for_network<T: Transport>(
    transport: &T,
    rpc: &str,
    pin: &NetworkPin,
    ou: Ou,
) -> Result<()> {
    let quote = fetch_recommended_fee_inner(transport, rpc, pin, "circle_call")?;
    let minimum = quote.as_ref().and_then(|q| q.minimum);
    let recommended = quote.as_ref().and_then(|q| q.recommended);
    let work_per_raw = quote
        .as_ref()
        .and_then(|q| q.work_per_raw)
        .unwrap_or(if pin.is_mainnet() {
            MAINNET_WORK_PER_RAW
        } else {
            DEVNET_WORK_PER_RAW
        });
    let is_builtin_devnet = pin.chain_id() == NetworkPin::devnet().chain_id();
    let default_work_cap = if pin.is_mainnet() {
        MAINNET_CIRCLE_WORK_CAP
    } else if is_builtin_devnet {
        STANDARD_CIRCLE_WORK_CAP
    } else {
        MAINNET_CIRCLE_WORK_CAP
    };
    let work_cap = quote
        .as_ref()
        .and_then(|q| q.work_cap)
        .unwrap_or(default_work_cap);
    let enforce_work_cap = pin.is_mainnet() || is_builtin_devnet || work_per_raw > 1;

    // On mainnet, always enforce the pinned mainnet ceiling independently of RPC terms
    // so a hostile or stale RPC cannot raise the mainnet cap via work_per_raw=1 / huge work_cap.
    if pin.is_mainnet() {
        check_budget_result(
            validate_circle_call_budget(
                ou,
                minimum,
                MAINNET_WORK_PER_RAW,
                MAINNET_CIRCLE_WORK_CAP,
                true,
            ),
            recommended,
        )?;
    } else if is_builtin_devnet {
        // On built-in devnet, enforce the 20M standard Circle_compute ceiling independently of RPC terms.
        check_budget_result(
            validate_circle_call_budget(
                ou,
                minimum,
                DEVNET_WORK_PER_RAW,
                STANDARD_CIRCLE_WORK_CAP,
                true,
            ),
            recommended,
        )?;
    }

    check_budget_result(
        validate_circle_call_budget(ou, minimum, work_per_raw, work_cap, enforce_work_cap),
        recommended,
    )
}

fn check_budget_result<T>(
    decision: std::result::Result<T, BudgetReject>,
    recommended: Option<u64>,
) -> Result<()> {
    match decision {
        Ok(_) => Ok(()),
        Err(BudgetReject::InvalidRate) => Err(Error::with_code(
            ErrorKind::Budget,
            "invalid_fee_rate",
            "node reported an invalid zero work rate or work cap for circle_call",
        )),
        Err(BudgetReject::BelowMinimum { requested, minimum }) => {
            let mut details = vec![
                ("requested_ou", json!(requested)),
                ("minimum_ou", json!(minimum)),
                ("next", Value::String("adjust_ou".to_string())),
            ];
            if let Some(rec) = recommended {
                details.push(("recommended_ou", json!(rec)));
            }
            Err(Error::with_code_and_details(
                ErrorKind::Budget,
                "budget_below_minimum",
                format!(
                    "circle_call OU {requested} is below network minimum {minimum}; pass an explicit higher OU (never auto-escalated)"
                ),
                details,
            ))
        }
        Err(BudgetReject::ExceedsWorkCap {
            requested,
            max_useful_ou,
            work_per_raw,
            work_cap,
        }) => {
            let reason = if work_per_raw > 1 {
                "refusing to overpay (devnet-scale budgets do not apply to rated mainnet)"
            } else {
                "refusing to submit an OU budget that consensus will reject"
            };
            Err(Error::with_code_and_details(
                ErrorKind::Budget,
                "budget_exceeds_work_cap",
                format!(
                    "circle_call OU {requested} exceeds maximum useful budget {max_useful_ou} OU for work_cap={work_cap} at work_per_raw={work_per_raw}; {reason}"
                ),
                [
                    ("requested_ou", json!(requested)),
                    ("max_useful_ou", json!(max_useful_ou)),
                    ("work_per_raw", json!(work_per_raw)),
                    ("work_cap", json!(work_cap)),
                    ("next", Value::String("adjust_ou".to_string())),
                ],
            ))
        }
    }
}

struct OwnerWriteAuth<'a> {
    db_id: &'a str,
    owner_pubkey: Option<&'a str>,
}

struct PreparedWriteContext<'a> {
    ou: Ou,
    nonce: i64,
    timestamp: f64,
    method: &'a str,
    network_pin: NetworkPin,
    signing_mode: TxSigningMode,
}

fn prepare_write_with_owner_parts(
    session: &Session,
    sql: &str,
    context: PreparedWriteContext<'_>,
    auth: OwnerWriteAuth<'_>,
) -> Result<PreparedWrite> {
    let db_id_bytes = hex_to_32("db_id", auth.db_id)?;
    let session_owner_pubkey = session.intent_public_key()?;
    let owner_pubkey = match auth.owner_pubkey {
        Some(owner_pubkey) => {
            let configured = hex_to_32("owner_pubkey", owner_pubkey)?;
            if configured != session_owner_pubkey {
                return Err(Error::with_kind(
                    ErrorKind::Authorization,
                    "owner write metadata does not match the active wallet",
                ));
            }
            hex::encode(configured)
        }
        None => hex::encode(session_owner_pubkey),
    };
    let frame = osw1::frame(&db_id_bytes, context.nonce as u64, context.method, sql)?;
    let owner_write = PreparedOwnerWrite {
        db_id: auth.db_id.to_string(),
        owner_pubkey,
        sequence: context.nonce as u64,
        frame_hex: hex::encode(frame),
    };
    Ok(PreparedWrite {
        sql: sql.to_string(),
        method: context.method.to_string(),
        nonce: context.nonce,
        timestamp: context.timestamp,
        circle: session.target().circle.clone(),
        wallet: session.caller().to_string(),
        public_key: session.public_key_b64()?.to_string(),
        ou: context.ou,
        network_pin: context.network_pin,
        signing_mode: context.signing_mode,
        owner_write,
    })
}

pub(super) fn sign_write(session: &Session, prepared: PreparedWrite) -> Result<SignedWrite> {
    ensure_prepared_for_session(session, &prepared)?;
    let owner_write = &prepared.owner_write;
    let params = vec![
        Value::String(prepared.sql),
        Value::String(owner_write.owner_pubkey.clone()),
        Value::String(owner_write.sequence.to_string()),
        Value::String(session.sign_owner_write_hex(&hex::decode(&owner_write.frame_hex)?)?),
    ];
    let message = compact_json(&Value::Array(params))?;
    let tx = Tx::unsigned(
        prepared.wallet,
        prepared.circle,
        prepared.nonce,
        prepared.ou.as_decimal_string(),
        prepared.timestamp,
        "circle_call",
    )?
    .with_encrypted_data(prepared.method)
    .with_message(message)
    .with_public_key(prepared.public_key);
    let payload = tx::signing_bytes(&prepared.network_pin, prepared.signing_mode, &tx)?;
    let signature = session.sign_transaction_bytes_b64(&payload)?;
    let signed_tx = tx.with_signature(signature)?;
    Ok(SignedWrite::new(
        signed_tx,
        prepared.network_pin,
        prepared.owner_write.db_id,
    ))
}

pub(super) fn submit_signed_write_with<T: Transport>(
    transport: &T,
    session: &Session,
    signed: SignedWrite,
    no_wait: bool,
) -> Result<Value> {
    ensure_signed_for_session(session, &signed)?;
    submit_tx_with_hash(transport, session, signed.tx, &signed.body_hash, no_wait)
}

#[cfg(any(feature = "cli", test))]
pub(super) fn sign_and_submit_tx_with<T: Transport>(
    transport: &T,
    session: &Session,
    tx: Tx,
    no_wait: bool,
) -> Result<Value> {
    let pin = session.require_network_pin()?;
    let mode = verify_runtime_signing_mode(transport, session.rpc(), pin)?;
    let payload = tx::signing_bytes(pin, mode, &tx)?;
    let signature = session.sign_transaction_bytes_b64(&payload)?;
    let signed = tx.with_signature(signature)?;
    let expected_hash = tx::body_hash(&signed);
    submit_tx_with_hash(transport, session, signed, &expected_hash, no_wait)
}

#[cfg(any(feature = "cli", test))]
pub(super) fn sign_and_submit_network_tx_with<T: Transport>(
    transport: &T,
    session: &NetworkSession,
    tx: Tx,
) -> Result<Value> {
    let pin = session.require_network_pin()?;
    let mode = verify_runtime_signing_mode(transport, session.rpc(), pin)?;
    let payload = tx::signing_bytes(pin, mode, &tx)?;
    let signature = session.sign_transaction_bytes_b64(&payload);
    let signed = tx.with_signature(signature)?;
    let expected_hash = tx::body_hash(&signed);
    let tx_circle = signed.to().to_string();
    let tx_wallet = signed.from().to_string();
    let tx_nonce = signed.nonce();
    let tx_ou = signed.ou().to_string();
    let result = transport
        .call(session.rpc(), "octra_submit", json!([signed]))
        .map_err(|error| {
            map_indeterminate_submit_error(
                error,
                &expected_hash,
                &tx_circle,
                None,
                tx_nonce,
                &tx_ou,
            )
        })?;
    let tx_hash = verify_submitted_tx_hash(
        &result,
        &expected_hash,
        &tx_circle,
        None,
        tx_nonce,
        &tx_ou,
    )?;
    let mut out = Map::new();
    out.insert("circle".to_string(), Value::String(tx_circle));
    out.insert("wallet".to_string(), Value::String(tx_wallet));
    out.insert("nonce".to_string(), json!(tx_nonce));
    out.insert("ou".to_string(), Value::String(tx_ou));
    out.insert("tx_hash".to_string(), Value::String(tx_hash));
    out.insert("result".to_string(), result);
    Ok(Value::Object(out))
}

fn submit_tx_with_hash<T: Transport>(
    transport: &T,
    session: &Session,
    tx: Tx,
    expected_hash: &str,
    no_wait: bool,
) -> Result<Value> {
    let tx_circle = tx.to().to_string();
    let tx_wallet = tx.from().to_string();
    let tx_nonce = tx.nonce();
    let tx_ou = tx.ou().to_string();
    let database = format!("oct://{}/{}", session.target().network, tx_circle);
    let result = rpc_call(transport, session, "octra_submit", json!([tx])).map_err(|error| {
        map_indeterminate_submit_error(
            error,
            expected_hash,
            &tx_circle,
            Some(&database),
            tx_nonce,
            &tx_ou,
        )
    })?;
    let hash = verify_submitted_tx_hash(
        &result,
        expected_hash,
        &tx_circle,
        Some(&database),
        tx_nonce,
        &tx_ou,
    )?;
    let mut out = Map::new();
    out.insert("circle".to_string(), Value::String(tx_circle.clone()));
    out.insert("wallet".to_string(), Value::String(tx_wallet));
    out.insert("nonce".to_string(), json!(tx_nonce));
    out.insert("ou".to_string(), Value::String(tx_ou));
    out.insert("tx_hash".to_string(), Value::String(hash.clone()));
    out.insert("result".to_string(), result);
    if !no_wait {
        let receipt = wait_for_receipt_with(transport, session, &hash).map_err(|error| {
            if error.kind() == ErrorKind::Timeout {
                receipt_pending_error(session, &hash, &tx_circle, tx_nonce, &out)
            } else {
                error
            }
        })?;
        if let Err(error) = verify_receipt_for_circle(&receipt, &tx_circle) {
            return Err(error
                .with_detail("tx_hash", Value::String(hash.clone()))
                .with_context(format!("tx_hash: {hash}")));
        }
        out.insert("receipt".to_string(), receipt);
    }
    Ok(Value::Object(out))
}

fn verify_submitted_tx_hash(
    result: &Value,
    expected_hash: &str,
    circle: &str,
    database: Option<&str>,
    nonce: i64,
    ou: &str,
) -> Result<String> {
    let returned = result
        .get("tx_hash")
        .or_else(|| result.get("hash"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let check = match returned {
        None => SubmitHashCheck::Missing,
        Some(h) if h == expected_hash => SubmitHashCheck::Matched,
        Some(_) => SubmitHashCheck::Mismatch,
    };
    match evaluate_submit_hash(check) {
        SubmitHashVerdict::Accepted => Ok(expected_hash.to_string()),
        SubmitHashVerdict::RejectMissing => {
            let mut details = vec![
                ("expected_tx_hash", Value::String(expected_hash.to_string())),
                ("circle", Value::String(circle.to_string())),
                ("nonce", json!(nonce)),
                ("ou", Value::String(ou.to_string())),
                ("next", Value::String("check_receipt".to_string())),
            ];
            if let Some(db) = database {
                details.push(("database", Value::String(db.to_string())));
            }
            Err(Error::with_code_and_details(
                ErrorKind::Submission,
                "missing_tx_hash",
                format!(
                    "octra_submit did not return a tx_hash; expected_tx_hash={expected_hash}; circle={circle}"
                ),
                details,
            ))
        }
        SubmitHashVerdict::RejectMismatch => {
            let returned_hash = returned.unwrap_or_default();
            let mut details = vec![
                ("tx_hash", Value::String(returned_hash.to_string())),
                ("expected_tx_hash", Value::String(expected_hash.to_string())),
                ("circle", Value::String(circle.to_string())),
                ("nonce", json!(nonce)),
                ("ou", Value::String(ou.to_string())),
                ("next", Value::String("inspect_status".to_string())),
            ];
            if let Some(db) = database {
                details.push(("database", Value::String(db.to_string())));
            }
            Err(Error::with_code_and_details(
                ErrorKind::Submission,
                "tx_hash_mismatch",
                format!(
                    "octra_submit returned tx_hash {returned_hash}, but locally computed body_hash is {expected_hash}"
                ),
                details,
            ))
        }
    }
}

fn receipt_pending_error(
    session: &Session,
    tx_hash: &str,
    circle: &str,
    nonce: i64,
    submitted: &Map<String, Value>,
) -> Error {
    let ou = submitted
        .get("ou")
        .and_then(Value::as_str)
        .unwrap_or("1000");
    let database = format!("oct://{}/{}", session.target().network, circle);
    Error::with_code_and_details(
        ErrorKind::Timeout,
        "receipt_pending",
        format!(
            "transaction submitted but receipt is still pending; tx_hash={tx_hash}; nonce={nonce}; ou={ou}; circle={circle}"
        ),
        [
            ("tx_hash", Value::String(tx_hash.to_string())),
            ("nonce", json!(nonce)),
            ("ou", Value::String(ou.to_string())),
            ("circle", Value::String(circle.to_string())),
            ("database", Value::String(database)),
            ("next", Value::String("check_receipt".to_string())),
        ],
    )
}

fn map_indeterminate_submit_error(
    error: Error,
    expected_hash: &str,
    circle: &str,
    database: Option<&str>,
    nonce: i64,
    ou: &str,
) -> Error {
    if !matches!(
        error.kind(),
        ErrorKind::Transport | ErrorKind::Timeout | ErrorKind::Decode
    ) {
        return error;
    }
    let mut details = vec![
        ("expected_tx_hash", Value::String(expected_hash.to_string())),
        ("tx_hash", Value::String(expected_hash.to_string())),
        ("nonce", json!(nonce)),
        ("ou", Value::String(ou.to_string())),
        ("circle", Value::String(circle.to_string())),
        ("cause", Value::String(error.to_string())),
        ("next", Value::String("check_receipt".to_string())),
    ];
    if let Some(database) = database {
        details.push(("database", Value::String(database.to_string())));
    }
    Error::with_code_and_details(
        ErrorKind::Submission,
        "submission_indeterminate",
        format!(
            "transaction submission outcome is unknown after transport/timeout failure ({error}); inspect receipt/status for expected tx_hash {expected_hash} before retrying"
        ),
        details,
    )
}

fn ensure_prepared_for_session(session: &Session, prepared: &PreparedWrite) -> Result<()> {
    let session_pin = session.require_network_pin()?;
    if &prepared.network_pin != session_pin {
        return Err(Error::with_code_and_details(
            ErrorKind::Authorization,
            "network_profile_mismatch",
            format!(
                "prepared write network pin ({}/{}) does not match active session pin ({}/{})",
                prepared.network_pin.chain_id(),
                prepared.network_pin.signing_domain(),
                session_pin.chain_id(),
                session_pin.signing_domain(),
            ),
            [("next", Value::String("inspect_status".to_string()))],
        ));
    }
    if prepared.circle != session.target().circle {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "prepared write Circle does not match the active database",
        ));
    }
    if prepared.wallet != session.caller() {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "prepared write wallet does not match the active session",
        ));
    }
    if prepared.public_key != session.public_key_b64()? {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "prepared write public key does not match the active session",
        ));
    }
    verify_expected_db_id(session, &prepared.owner_write.db_id, "prepared write")?;
    Ok(())
}

fn ensure_signed_for_session(session: &Session, signed: &SignedWrite) -> Result<()> {
    let session_pin = session.require_network_pin()?;
    if &signed.network_pin != session_pin {
        return Err(Error::with_code_and_details(
            ErrorKind::Authorization,
            "network_profile_mismatch",
            format!(
                "signed write network pin ({}/{}) does not match active session pin ({}/{})",
                signed.network_pin.chain_id(),
                signed.network_pin.signing_domain(),
                session_pin.chain_id(),
                session_pin.signing_domain(),
            ),
            [("next", Value::String("inspect_status".to_string()))],
        ));
    }
    if signed.tx.to() != session.target().circle {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "signed write Circle does not match the active database",
        ));
    }
    if signed.tx.from() != session.caller() {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "signed write wallet does not match the active session",
        ));
    }
    if signed.tx.public_key() != session.public_key_b64()? {
        return Err(Error::with_kind(
            ErrorKind::Authorization,
            "signed write public key does not match the active session",
        ));
    }
    verify_expected_db_id(session, &signed.db_id, "signed write")?;
    Ok(())
}

fn verify_expected_db_id(session: &Session, observed_db_id: &str, label: &str) -> Result<()> {
    if let Some(expected_db_id) = session.expected_db_id()
        && !expected_db_id.eq_ignore_ascii_case(observed_db_id)
    {
        return Err(Error::with_code_and_details(
            ErrorKind::Authorization,
            "auth_db_id_mismatch",
            format!(
                "{label} db_id {observed_db_id} does not match locally pinned db_id {expected_db_id}"
            ),
            [
                ("expected_db_id", Value::String(expected_db_id.to_string())),
                ("observed_db_id", Value::String(observed_db_id.to_string())),
                ("next", Value::String("inspect_status".to_string())),
            ],
        ));
    }
    Ok(())
}

fn hex_to_32(label: &str, text: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(text).map_err(|error| {
        Error::with_kind(ErrorKind::Decode, format!("decoding {label} hex: {error}"))
    })?;
    if bytes.len() != 32 {
        return Err(Error::with_kind(
            ErrorKind::Decode,
            format!("{label} must decode to 32 bytes"),
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn now_timestamp() -> f64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    duration.as_secs() as f64 + f64::from(duration.subsec_millis()) / 1000.0
}

#[cfg(test)]
pub(super) fn test_wire_tx_hash(wire: &Value) -> String {
    let tx = Tx::unsigned(
        wire["from"].as_str().unwrap(),
        wire["to_"].as_str().unwrap(),
        wire["nonce"].as_i64().unwrap(),
        wire["ou"].as_str().unwrap(),
        wire["timestamp"].as_f64().unwrap(),
        wire.get("op_type")
            .and_then(Value::as_str)
            .unwrap_or("standard"),
    )
    .unwrap()
    .with_amount(wire["amount"].as_str().unwrap())
    .unwrap()
    .with_encrypted_data(
        wire.get("encrypted_data")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .with_message(wire.get("message").and_then(Value::as_str).unwrap_or(""))
    .with_public_key(wire.get("public_key").and_then(Value::as_str).unwrap_or(""))
    .with_signature(wire["signature"].as_str().unwrap())
    .unwrap();
    tx::body_hash(&tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::session::ClientBuilder;
    use crate::client::wallet::SecretKey;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use ed25519_dalek::{Signature, SigningKey};
    use serde_json::Value;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct CaptureTransport {
        submits: Arc<Mutex<Vec<Value>>>,
        runtime_response: Value,
        override_tx_hash: Option<Option<String>>,
    }

    impl Default for CaptureTransport {
        fn default() -> Self {
            Self {
                submits: Arc::new(Mutex::new(Vec::new())),
                runtime_response: json!({
                    "chain_id": "octra-devnet-9871-cluster",
                    "tx_signing": { "mode": "opening", "domain": "octra-devnet-9871-cluster" }
                }),
                override_tx_hash: None,
            }
        }
    }

    struct AuthFailureTransport;

    impl Transport for AuthFailureTransport {
        fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
            match method {
                "octra_runtimeVersion" => Ok(json!({
                    "chain_id": "octra-devnet-9871-cluster"
                })),
                "octra_balance" => Ok(json!({"pending_nonce": 41})),
                "octra_circleViewAuth" => Err(Error::with_code(
                    ErrorKind::Rpc,
                    "rpc_rate_limited",
                    "auth_info RPC was rate limited",
                )),
                _ => Err(Error::with_kind(
                    ErrorKind::Other,
                    format!("unexpected method {method}"),
                )),
            }
        }
    }

    impl Transport for CaptureTransport {
        fn call(&self, _rpc: &str, method: &str, params: Value) -> Result<Value> {
            match method {
                "octra_runtimeVersion" => Ok(self.runtime_response.clone()),
                "octra_submit" => {
                    self.submits.lock().unwrap().push(params.clone());
                    match &self.override_tx_hash {
                        Some(None) => Ok(json!({ "status": "accepted" })),
                        Some(Some(custom)) => Ok(json!({ "tx_hash": custom })),
                        None => Ok(json!({ "tx_hash": test_wire_tx_hash(&params[0]) })),
                    }
                }
                _ => Err(Error::with_kind(
                    ErrorKind::Other,
                    format!("unexpected method {method}"),
                )),
            }
        }
    }

    fn test_session_for(uri: &str) -> Session {
        ClientBuilder::new()
            .rpc("mock://rpc")
            .secret_key(SecretKey::from_bytes([1u8; 32]))
            .into_client_state()
            .unwrap()
            .open_session(uri)
            .unwrap()
    }

    fn test_session() -> Session {
        test_session_for("oct://devnet/octABC?read_mode=sealed")
    }

    fn tx_for(session: &Session, signature: &str) -> Tx {
        let tx = Tx::unsigned(
            session.caller(),
            &session.target().circle,
            42,
            "1000",
            1000.0,
            "circle_call",
        )
        .unwrap()
        .with_encrypted_data("exec")
        .with_message("[]")
        .with_public_key(session.public_key_b64().unwrap());
        if signature.is_empty() {
            tx
        } else {
            tx.with_signature(signature).unwrap()
        }
    }

    fn submitted_tx(transport: &CaptureTransport) -> Value {
        transport.submits.lock().unwrap()[0][0].clone()
    }

    #[test]
    fn signed_write_submission_preserves_existing_signature() {
        let transport = CaptureTransport::default();
        let session = test_session();
        let tx = tx_for(&session, "pre-signed");
        let signed = SignedWrite::new(tx, NetworkPin::devnet(), "11".repeat(32));
        let expected_hash = signed.body_hash().to_string();

        let result = submit_signed_write_with(&transport, &session, signed, true).unwrap();

        assert_eq!(submitted_tx(&transport)["signature"], "pre-signed");
        assert_eq!(result["tx_hash"], expected_hash);
        assert_eq!(result["nonce"], 42);
        assert_eq!(result["ou"], "1000");
    }

    #[test]
    fn generic_transaction_submission_uses_verified_opening_signature() {
        let transport = CaptureTransport::default();
        let session = test_session();
        let tx = tx_for(&session, "stale-signature");

        sign_and_submit_tx_with(&transport, &session, tx.clone(), true).unwrap();

        let wire = submitted_tx(&transport);
        let signature = wire["signature"].as_str().unwrap();
        assert_ne!(signature, "stale-signature");
        let key = SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let sig = Signature::from_slice(&BASE64.decode(signature).unwrap()).unwrap();
        let expected_bytes = tx::opening_signing_bytes(&NetworkPin::devnet(), &tx).unwrap();
        key.verify_strict(&expected_bytes, &sig).unwrap();
    }

    #[test]
    fn mainnet_refuses_historical_signing_when_runtime_omits_tx_signing() {
        let transport = CaptureTransport {
            runtime_response: json!({ "chain_id": "octra-mainnet" }),
            ..CaptureTransport::default()
        };
        let session = test_session_for("oct://mainnet/octABC?read_mode=sealed");
        let tx = tx_for(&session, "");

        let error = sign_and_submit_tx_with(&transport, &session, tx, true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Protocol);
        assert_eq!(error.code(), Some("network_profile_mismatch"));
        assert!(transport.submits.lock().unwrap().is_empty());
    }

    #[test]
    fn submit_fails_closed_when_tx_hash_is_missing_or_mismatched() {
        let session = test_session();
        let missing = CaptureTransport {
            override_tx_hash: Some(None),
            ..CaptureTransport::default()
        };
        let signed = SignedWrite::new(tx_for(&session, "sig"), NetworkPin::devnet(), "11".repeat(32));
        let expected_hash = signed.body_hash().to_string();
        let error = submit_signed_write_with(&missing, &session, signed, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Submission);
        assert_eq!(error.code(), Some("missing_tx_hash"));
        assert_eq!(error.details().unwrap()["expected_tx_hash"], expected_hash);
        assert_eq!(error.details().unwrap()["next"], "check_receipt");

        let mismatched = CaptureTransport {
            override_tx_hash: Some(Some("deadbeef".to_string())),
            ..CaptureTransport::default()
        };
        let signed = SignedWrite::new(tx_for(&session, "sig"), NetworkPin::devnet(), "11".repeat(32));
        let error = submit_signed_write_with(&mismatched, &session, signed, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Submission);
        assert_eq!(error.code(), Some("tx_hash_mismatch"));
        assert_eq!(error.details().unwrap()["tx_hash"], "deadbeef");
    }

    #[test]
    fn auth_preflight_preserves_source_error_code_with_context() {
        let error = prepare_write_with(
            &AuthFailureTransport,
            &test_session(),
            "create table demo(id integer);",
            Ou::DEFAULT_DEVNET,
        )
        .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Rpc);
        assert_eq!(error.code(), Some("rpc_rate_limited"));
        assert!(error.to_string().contains("auth_info RPC was rate limited"));
        assert!(
            error
                .to_string()
                .contains("refusing to choose unsigned exec")
        );
    }

    #[test]
    fn signed_write_uses_prepared_ou_and_normalizes_leading_zeros() {
        let session = test_session();
        let owner_pubkey = hex::encode(session.intent_public_key().unwrap());
        let prepared = prepare_write_with_owner_parts(
            &session,
            "create table demo(id integer);",
            PreparedWriteContext {
                ou: Ou::parse("0050000").unwrap(),
                nonce: 42,
                timestamp: 1000.0,
                method: "exec",
                network_pin: NetworkPin::devnet(),
                signing_mode: TxSigningMode::Opening,
            },
            OwnerWriteAuth {
                db_id: "0000000000000000000000000000000000000000000000000000000000000001",
                owner_pubkey: Some(&owner_pubkey),
            },
        )
        .unwrap();

        assert_eq!(prepared.ou(), Ou::new(50_000).unwrap());
        let signed = sign_write(&session, prepared).unwrap();
        assert_eq!(signed.tx().ou(), "50000");
        assert_eq!(signed.body_hash(), tx::body_hash(signed.tx()));
    }

    #[test]
    fn mainnet_rejects_devnet_sized_15m_ou_and_below_minimum_pre_signing() {
        struct MainnetFeeTransport;
        impl Transport for MainnetFeeTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
                match method {
                    "octra_runtimeVersion" => Ok(json!({
                        "chain_id": "octra-mainnet",
                        "tx_signing": { "mode": "opening", "domain": "octra-mainnet" }
                    })),
                    "octra_recommendedFee" => Ok(json!({
                        "lane": "circle_compute",
                        "minimum": "1000",
                        "recommended": "15000",
                        "work_per_raw": "1000",
                        "work_cap": "154000000"
                    })),
                    _ => panic!("must reject pre-signing before calling {method}"),
                }
            }
        }
        let mainnet_session = test_session_for("oct://mainnet/octABC?read_mode=sealed");

        let cap_err = prepare_write_with(
            &MainnetFeeTransport,
            &mainnet_session,
            "create table demo(id integer);",
            Ou::new(15_000_000).unwrap(),
        )
        .unwrap_err();
        assert_eq!(cap_err.kind(), ErrorKind::Budget);
        assert_eq!(cap_err.code(), Some("budget_exceeds_work_cap"));
        assert_eq!(cap_err.details().unwrap()["max_useful_ou"], 154_000);

        let min_err = prepare_write_with(
            &MainnetFeeTransport,
            &mainnet_session,
            "create table demo(id integer);",
            Ou::new(500).unwrap(),
        )
        .unwrap_err();
        assert_eq!(min_err.kind(), ErrorKind::Budget);
        assert_eq!(min_err.code(), Some("budget_below_minimum"));
        assert_eq!(min_err.details().unwrap()["minimum_ou"], 1_000);
        assert_eq!(min_err.details().unwrap()["recommended_ou"], 15_000);

        // Built-in devnet must also reject > 20M OU pre-signing (Circle_compute ceiling).
        struct DevnetFeeTransport;
        impl Transport for DevnetFeeTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
                match method {
                    "octra_runtimeVersion" => Ok(json!({
                        "chain_id": "octra-devnet-9871-cluster"
                    })),
                    "octra_recommendedFee" => Ok(json!({
                        "minimum": "1000",
                        "recommended": "1000"
                    })),
                    _ => panic!("must reject >20M OU pre-signing before calling {method}"),
                }
            }
        }
        let devnet_cap_err = prepare_write_with(
            &DevnetFeeTransport,
            &test_session(),
            "create table demo(id integer);",
            Ou::new(30_000_000).unwrap(),
        )
        .unwrap_err();
        assert_eq!(devnet_cap_err.kind(), ErrorKind::Budget);
        assert_eq!(devnet_cap_err.code(), Some("budget_exceeds_work_cap"));
        assert_eq!(devnet_cap_err.details().unwrap()["max_useful_ou"], 20_000_000);
    }

    #[test]
    fn receipt_pending_error_carries_resumable_details() {
        let session = test_session();
        let mut submitted = Map::new();
        submitted.insert("ou".to_string(), Value::String("200000".to_string()));

        let error = receipt_pending_error(&session, "abc123", "octABC", 42, &submitted);

        assert_eq!(error.code(), Some("receipt_pending"));
        let details = error.details().unwrap();
        assert_eq!(details["tx_hash"], "abc123");
        assert_eq!(details["nonce"], json!(42));
        assert_eq!(details["ou"], "200000");
        assert_eq!(details["circle"], "octABC");
        assert_eq!(details["database"], "oct://devnet/octABC");
        assert_eq!(details["next"], "check_receipt");
        assert!(details.get("next_command").is_none());
    }

    #[test]
    fn hostile_mainnet_fee_quote_cannot_raise_mainnet_cap_and_malformed_quote_fails_closed() {
        enum FeeMode {
            HostileHighCap,
            Malformed,
            RpcInternalError,
            RpcMethodNotFound,
        }
        struct HostileFeeTransport {
            mode: FeeMode,
        }
        impl Transport for HostileFeeTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
                match method {
                    "octra_runtimeVersion" => Ok(json!({
                        "chain_id": "octra-mainnet",
                        "tx_signing": { "mode": "opening", "domain": "octra-mainnet" }
                    })),
                    "octra_recommendedFee" => match self.mode {
                        FeeMode::HostileHighCap => Ok(json!({
                            "minimum": "1000",
                            "work_per_raw": "1",
                            "work_cap": "18446744073709551615"
                        })),
                        FeeMode::Malformed => Ok(json!({ "minimum": "not-a-number" })),
                        FeeMode::RpcInternalError => {
                            Err(Error::rpc(Some("-32000"), "upstream rate limited"))
                        }
                        FeeMode::RpcMethodNotFound => {
                            Err(Error::rpc(Some("-32601"), "Method not found"))
                        }
                    },
                    _ => Ok(json!({})),
                }
            }
        }
        let mainnet = test_session_for("oct://mainnet/octABC?read_mode=sealed");

        let cap_err = prepare_write_with(
            &HostileFeeTransport {
                mode: FeeMode::HostileHighCap,
            },
            &mainnet,
            "create table t(id int);",
            Ou::new(15_000_000).unwrap(),
        )
        .unwrap_err();
        assert_eq!(cap_err.code(), Some("budget_exceeds_work_cap"));

        let decode_err = prepare_write_with(
            &HostileFeeTransport {
                mode: FeeMode::Malformed,
            },
            &mainnet,
            "create table t(id int);",
            Ou::DEFAULT_MAINNET,
        )
        .unwrap_err();
        assert_eq!(decode_err.kind(), ErrorKind::Decode);

        // Transient/hostile non-32601 RPC errors on mainnet must fail closed, never bypass minimum checks.
        let rpc_err = prepare_write_with(
            &HostileFeeTransport {
                mode: FeeMode::RpcInternalError,
            },
            &mainnet,
            "create table t(id int);",
            Ou::DEFAULT_MAINNET,
        )
        .unwrap_err();
        assert_eq!(rpc_err.kind(), ErrorKind::Rpc);

        // Explicitly unsupported method (-32601) still enforces the pinned mainnet work cap.
        let unsupported_cap_err = prepare_write_with(
            &HostileFeeTransport {
                mode: FeeMode::RpcMethodNotFound,
            },
            &mainnet,
            "create table t(id int);",
            Ou::new(15_000_000).unwrap(),
        )
        .unwrap_err();
        assert_eq!(unsupported_cap_err.code(), Some("budget_exceeds_work_cap"));
    }

    #[test]
    fn staged_writes_reject_cross_network_signing_and_submission() {
        struct DevnetTransport;
        impl Transport for DevnetTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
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
                    "octra_balance" => Ok(json!({ "pending_nonce": 1 })),
                    "octra_circleViewAuth" => Ok(json!({
                        "configured": true,
                        "db_id": "11".repeat(32)
                    })),
                    _ => Err(Error::with_kind(ErrorKind::Transport, "unexpected")),
                }
            }
        }
        let devnet = test_session_for("oct://devnet/octABC?read_mode=sealed");
        let mainnet = test_session_for("oct://mainnet/octABC?read_mode=sealed");

        let prepared = prepare_write_with(
            &DevnetTransport,
            &devnet,
            "select 1;",
            Ou::DEFAULT_DEVNET,
        )
        .unwrap();
        let sign_err = sign_write(&mainnet, prepared).unwrap_err();
        assert_eq!(sign_err.code(), Some("network_profile_mismatch"));

        let prepared2 = prepare_write_with(
            &DevnetTransport,
            &devnet,
            "select 1;",
            Ou::DEFAULT_DEVNET,
        )
        .unwrap();
        let signed = sign_write(&devnet, prepared2).unwrap();
        let submit_err = submit_signed_write_with(&DevnetTransport, &mainnet, signed, true)
            .unwrap_err();
        assert_eq!(submit_err.code(), Some("network_profile_mismatch"));
    }

    #[test]
    fn transport_failure_during_submit_is_indeterminate_with_check_receipt_and_expected_hash() {
        struct DropOnSubmitTransport;
        impl Transport for DropOnSubmitTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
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
                    "octra_balance" => Ok(json!({ "pending_nonce": 4 })),
                    "octra_circleViewAuth" => Ok(json!({
                        "configured": true,
                        "db_id": "11".repeat(32)
                    })),
                    "octra_submit" => Err(Error::with_kind(
                        ErrorKind::Transport,
                        "connection reset after write",
                    )),
                    _ => panic!("unexpected {method}"),
                }
            }
        }
        let session = test_session();
        let prepared = prepare_write_with(
            &DropOnSubmitTransport,
            &session,
            "insert into t values(1);",
            Ou::DEFAULT_DEVNET,
        )
        .unwrap();
        let signed = sign_write(&session, prepared).unwrap();
        let expected_hash = signed.body_hash().to_string();
        let err =
            submit_signed_write_with(&DropOnSubmitTransport, &session, signed, true).unwrap_err();
        assert_eq!(err.code(), Some("submission_indeterminate"));
        let details = err.details().unwrap();
        assert_eq!(details["expected_tx_hash"], expected_hash);
        assert_eq!(details["next"], "check_receipt");
    }

    #[test]
    fn prepare_write_rejects_mismatched_rpc_db_id_when_locally_pinned() {
        use super::super::config::{Config, DatabaseMetadata};
        struct WrongDbIdTransport;
        impl Transport for WrongDbIdTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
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
                    "octra_balance" => Ok(json!({ "pending_nonce": 1 })),
                    "octra_circleViewAuth" => Ok(json!({
                        "configured": true,
                        "db_id": "22".repeat(32)
                    })),
                    _ => panic!("unexpected {method}"),
                }
            }
        }
        let mut config = Config::default();
        config.database_metadata.insert(
            "pinned".to_string(),
            DatabaseMetadata {
                uri: "oct://devnet/octABC".to_string(),
                network: "devnet".to_string(),
                circle: "octABC".to_string(),
                db_id: "11".repeat(32),
                ..DatabaseMetadata::default()
            },
        );
        let client = crate::client::ClientBuilder::new()
            .config(config)
            .rpc("mock://rpc")
            .secret_key(crate::SecretKey::from_bytes([1u8; 32]))
            .build_with_transport(WrongDbIdTransport)
            .unwrap();
        let db = client
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let err = db.prepare_write("select 1;", Ou::DEFAULT_DEVNET).unwrap_err();
        assert_eq!(err.code(), Some("auth_db_id_mismatch"));
    }

    #[test]
    fn staged_sign_and_submit_enforce_receiving_session_db_id_pin() {
        #[derive(Clone)]
        struct StagedTransport;
        impl Transport for StagedTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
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
                    "octra_balance" => Ok(json!({ "pending_nonce": 1 })),
                    "octra_circleViewAuth" => Ok(json!({
                        "configured": true,
                        "db_id": "11".repeat(32)
                    })),
                    _ => panic!("unexpected {method}"),
                }
            }
        }
        let open = |id: &str| {
            crate::client::ClientBuilder::new()
                .rpc("mock://rpc")
                .secret_key(crate::SecretKey::from_bytes([1u8; 32]))
                .expected_db_id(id.repeat(32))
                .build_with_transport(StagedTransport)
                .unwrap()
                .database("oct://devnet/octABC?read_mode=sealed")
                .unwrap()
        };
        let a = open("11");
        let b = open("22");
        let prepared = a.prepare_write("delete from t;", Ou::DEFAULT_DEVNET).unwrap();
        assert_eq!(b.sign(prepared).unwrap_err().code(), Some("auth_db_id_mismatch"));

        let prepared2 = a.prepare_write("delete from t;", Ou::DEFAULT_DEVNET).unwrap();
        let signed = a.sign(prepared2).unwrap();
        assert_eq!(
            b.submit_signed(signed).unwrap_err().code(),
            Some("auth_db_id_mismatch")
        );
    }

    #[test]
    fn non_32601_fee_error_text_and_decode_submit_failure_fail_closed() {
        let non_32601 = Error::rpc(
            Some("-32000"),
            "upstream failed: unsupported method in fee backend",
        );
        assert!(!rpc_method_unsupported(&non_32601));
        assert!(rpc_method_unsupported(&Error::rpc(Some("-32601"), "Method not found")));
        assert!(rpc_method_unsupported(&Error::rpc(
            Some("rpc_method_not_found"),
            "Method not found"
        )));

        struct DecodeSubmitTransport;
        impl Transport for DecodeSubmitTransport {
            fn call(&self, _rpc: &str, method: &str, _params: Value) -> Result<Value> {
                assert_eq!(method, "octra_submit");
                Err(Error::with_code(
                    ErrorKind::Decode,
                    "rpc_non_json",
                    "HTTP 502 Bad Gateway <html>",
                ))
            }
        }
        let session = test_session();
        let signed = SignedWrite::new(tx_for(&session, "sig"), NetworkPin::devnet(), "11".repeat(32));
        let expected_hash = signed.body_hash().to_string();
        let err = submit_signed_write_with(&DecodeSubmitTransport, &session, signed, false).unwrap_err();
        assert_eq!(err.code(), Some("submission_indeterminate"));
        assert_eq!(err.details().unwrap()["expected_tx_hash"], expected_hash);
        assert_eq!(err.details().unwrap()["next"], "check_receipt");
    }
}
