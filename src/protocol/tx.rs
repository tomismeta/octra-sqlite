//! Canonical Octra transaction serialization, OCE1 opening signing, and body hashing.

use crate::crypto::sha256_hex;
use crate::protocol::error::{Error, Result};
use crate::protocol::signing_policy::{
    ChainClass, RuntimeSigningProfile, SigningDecision, SigningReject, decide_signing_mode,
};
use serde::Serialize;
use serde_json::Value;

/// Canonical chain ID for Octra mainnet.
pub const MAINNET_CHAIN_ID: &str = "octra-mainnet";
/// Canonical chain ID for the Octra devnet cluster.
pub const DEVNET_CHAIN_ID: &str = "octra-devnet-9871-cluster";
/// OCE1 domain tag for Circle transactions (`deploy_circle`, `circle_*`).
pub const CIRCLE_TX_DOMAIN_TAG: &str = "octra:transaction:circle";

const MAX_LABEL_LEN: usize = 1_024;
const MAX_DECIMAL_LEN: usize = 1_024;

/// Pinned Octra network identity (`chain_id` and signing `domain`) verified against `octra_runtimeVersion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPin {
    chain_id: String,
    signing_domain: String,
}

impl NetworkPin {
    /// Construct and validate an explicit network pin.
    ///
    /// When `signing_domain` is empty, it defaults to `chain_id`.
    pub fn new(chain_id: impl Into<String>, signing_domain: impl Into<String>) -> Result<Self> {
        let chain_id = chain_id.into();
        let signing_domain = signing_domain.into();
        if chain_id.is_empty() {
            return Err(Error::new("transaction chain_id is not configured"));
        }
        if !is_valid_tx_label(&chain_id) {
            return Err(Error::new(format!("invalid transaction chain_id: {chain_id:?}")));
        }
        let signing_domain = if signing_domain.is_empty() {
            chain_id.clone()
        } else {
            if !is_valid_tx_label(&signing_domain) {
                return Err(Error::new(format!(
                    "invalid transaction signing domain: {signing_domain:?}"
                )));
            }
            signing_domain
        };
        Ok(Self {
            chain_id,
            signing_domain,
        })
    }

    /// Built-in pin for Octra mainnet (`octra-mainnet`).
    pub fn mainnet() -> Self {
        Self {
            chain_id: MAINNET_CHAIN_ID.to_string(),
            signing_domain: MAINNET_CHAIN_ID.to_string(),
        }
    }

    /// Built-in pin for Octra devnet (`octra-devnet-9871-cluster`).
    pub fn devnet() -> Self {
        Self {
            chain_id: DEVNET_CHAIN_ID.to_string(),
            signing_domain: DEVNET_CHAIN_ID.to_string(),
        }
    }

    /// Return the pinned `chain_id`.
    pub fn chain_id(&self) -> &str {
        &self.chain_id
    }

    /// Return the pinned signing domain (equals `chain_id` when unscoped).
    pub fn signing_domain(&self) -> &str {
        &self.signing_domain
    }

    /// Return whether this pin targets Octra mainnet.
    pub fn is_mainnet(&self) -> bool {
        self.chain_id == MAINNET_CHAIN_ID
    }
}

/// Verified transaction signing format negotiated via `octra_runtimeVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxSigningMode {
    /// Historical unsigned JSON signing (devnet clusters without `tx_signing` only; forbidden on mainnet).
    Historical,
    /// OCE1 length-prefixed opening signing frame (`octra:transaction:*`).
    Opening,
}

/// Signing profile reported inside `octra_runtimeVersion.tx_signing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTxSigning {
    mode: String,
    domain: String,
}

impl RuntimeTxSigning {
    /// Return the reported signing mode (expected `"opening"`).
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// Return the reported signing domain (empty means `chain_id`).
    pub fn domain(&self) -> &str {
        &self.domain
    }
}

/// Verified view of an Octra node's `octra_runtimeVersion` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeVersion {
    chain_id: String,
    tx_signing: Option<RuntimeTxSigning>,
}

impl RuntimeVersion {
    /// Parse a JSON response returned by `octra_runtimeVersion`.
    pub fn from_value(value: &Value) -> Result<Self> {
        let Some(object) = value.as_object() else {
            return Err(Error::new(
                "octra_runtimeVersion response must be a JSON object",
            ));
        };
        let chain_id = object
            .get("chain_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::new("octra_runtimeVersion response missing string chain_id"))?
            .to_string();
        let tx_signing = match object.get("tx_signing") {
            None => None,
            Some(entry) => {
                let Some(ts) = entry.as_object() else {
                    return Err(Error::new(
                        "octra_runtimeVersion tx_signing must be a JSON object",
                    ));
                };
                let mode = ts
                    .get("mode")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        Error::new("octra_runtimeVersion tx_signing missing string mode")
                    })?
                    .to_string();
                let domain = ts
                    .get("domain")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        Error::new("octra_runtimeVersion tx_signing missing string domain")
                    })?
                    .to_string();
                Some(RuntimeTxSigning { mode, domain })
            }
        };
        Ok(Self {
            chain_id,
            tx_signing,
        })
    }

    /// Return the node's reported `chain_id`.
    pub fn chain_id(&self) -> &str {
        &self.chain_id
    }

    /// Return the node's reported `tx_signing` profile, if present.
    pub fn tx_signing(&self) -> Option<&RuntimeTxSigning> {
        self.tx_signing.as_ref()
    }

    /// Verify this runtime version against a pinned [`NetworkPin`] and return the required [`TxSigningMode`].
    ///
    /// Matches `octra-labs/webcli`'s `tx_format()` rules:
    /// - `chain_id` must match the pin exactly.
    /// - If `tx_signing` is absent, mainnet fails closed while non-mainnet clusters allow `Historical`.
    /// - If `tx_signing` is present, `mode` must be `"opening"` and the effective domain must match the pin.
    pub fn verify_pin(&self, pin: &NetworkPin) -> Result<TxSigningMode> {
        let chain_class = if pin.is_mainnet() {
            ChainClass::Mainnet
        } else {
            ChainClass::NonMainnet
        };
        let profile = match &self.tx_signing {
            None => RuntimeSigningProfile::Absent,
            Some(report) if report.mode != "opening" => RuntimeSigningProfile::UnsupportedMode,
            Some(report) => {
                let effective_domain = if report.domain.is_empty() {
                    pin.chain_id()
                } else {
                    report.domain.as_str()
                };
                if effective_domain == pin.signing_domain() {
                    RuntimeSigningProfile::OpeningMatchingDomain
                } else {
                    RuntimeSigningProfile::OpeningMismatchedDomain
                }
            }
        };
        match decide_signing_mode(chain_class, self.chain_id == pin.chain_id(), profile) {
            Ok(SigningDecision::Historical) => Ok(TxSigningMode::Historical),
            Ok(SigningDecision::Opening) => Ok(TxSigningMode::Opening),
            Err(SigningReject::ChainMismatch) => Err(Error::new(format!(
                "transaction RPC profile differs: rpc chain = {}, expected chain = {}",
                self.chain_id,
                pin.chain_id()
            ))),
            Err(SigningReject::MainnetRequiresOpening) => Err(Error::new(format!(
                "transaction signing profile unavailable: chain = {}, mainnet RPC must report the opening signing profile",
                pin.chain_id()
            ))),
            Err(SigningReject::ProfileMismatch) => {
                let report = self.tx_signing.as_ref();
                Err(Error::new(format!(
                    "transaction RPC profile differs: rpc chain = {}, rpc signing mode = {}, rpc domain = {}, expected domain = {}",
                    self.chain_id,
                    report.map(|r| r.mode.as_str()).unwrap_or("<missing>"),
                    report
                        .map(|r| if r.domain.is_empty() { "<default>" } else { r.domain.as_str() })
                        .unwrap_or("<missing>"),
                    pin.signing_domain()
                )))
            }
        }
    }
}

/// Validated canonical Octra transaction used by Circle deployment, updates, and calls.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tx {
    from: String,
    to_: String,
    amount: String,
    nonce: i64,
    ou: String,
    timestamp: f64,
    op_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    encrypted_data: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
    signature: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    public_key: String,
}

impl Tx {
    /// Construct a validated unsigned Octra transaction with default `amount = "0"`.
    ///
    /// Normalizes `ou` by stripping leading zeros (matching upstream `decimal_text()`),
    /// rejects negative nonces, rejects non-finite timestamps, and rejects empty
    /// required sender/recipient fields.
    pub fn unsigned(
        from: impl Into<String>,
        to_: impl Into<String>,
        nonce: i64,
        ou: impl AsRef<str>,
        timestamp: f64,
        op_type: impl Into<String>,
    ) -> Result<Self> {
        let from = from.into();
        let to_ = to_.into();
        let op_type = op_type.into();
        if from.is_empty() {
            return Err(Error::new("transaction sender (from) must not be empty"));
        }
        if to_.is_empty() {
            return Err(Error::new("transaction recipient (to_) must not be empty"));
        }
        if nonce < 0 {
            return Err(Error::new("transaction nonce must be non-negative"));
        }
        if !timestamp.is_finite() {
            return Err(Error::new("transaction timestamp must be finite"));
        }
        let timestamp = if timestamp == 0.0 { 0.0 } else { timestamp };
        let ou = normalize_decimal_text("ou", ou.as_ref())?;
        let op_type = if op_type.is_empty() {
            "standard".to_string()
        } else {
            op_type
        };
        Ok(Self {
            from,
            to_,
            amount: "0".to_string(),
            nonce,
            ou,
            timestamp,
            op_type,
            encrypted_data: String::new(),
            message: String::new(),
            signature: String::new(),
            public_key: String::new(),
        })
    }

    /// Set and normalize the native asset amount decimal string.
    pub fn with_amount(mut self, amount: impl AsRef<str>) -> Result<Self> {
        self.amount = normalize_decimal_text("amount", amount.as_ref())?;
        Ok(self)
    }

    /// Set the optional `encrypted_data` payload (e.g., Circle method name).
    pub fn with_encrypted_data(mut self, encrypted_data: impl Into<String>) -> Self {
        self.encrypted_data = encrypted_data.into();
        self
    }

    /// Set the optional `message` payload.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// Set the base64 signing public key.
    pub fn with_public_key(mut self, public_key: impl Into<String>) -> Self {
        self.public_key = public_key.into();
        self
    }

    /// Attach a detached signature to this transaction, consuming the unsigned copy.
    pub fn with_signature(mut self, signature: impl Into<String>) -> Result<Self> {
        let signature = signature.into();
        if signature.is_empty() {
            return Err(Error::new("transaction signature must not be empty"));
        }
        self.signature = signature;
        Ok(self)
    }

    /// Sender wallet address.
    pub fn from(&self) -> &str {
        &self.from
    }

    /// Destination wallet or Circle address.
    pub fn to(&self) -> &str {
        &self.to_
    }

    /// Normalized native asset amount decimal string.
    pub fn amount(&self) -> &str {
        &self.amount
    }

    /// Sender account nonce.
    pub fn nonce(&self) -> i64 {
        self.nonce
    }

    /// Normalized Octra unit budget decimal string.
    pub fn ou(&self) -> &str {
        &self.ou
    }

    /// Finite Unix timestamp in seconds.
    pub fn timestamp(&self) -> f64 {
        self.timestamp
    }

    /// Octra operation type.
    pub fn op_type(&self) -> &str {
        &self.op_type
    }

    /// Optional operation-specific `encrypted_data` payload (empty when absent).
    pub fn encrypted_data(&self) -> &str {
        &self.encrypted_data
    }

    /// Optional operation-specific `message` payload (empty when absent).
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Base64 signature (empty before signing).
    pub fn signature(&self) -> &str {
        &self.signature
    }

    /// Base64 public key (empty when omitted).
    pub fn public_key(&self) -> &str {
        &self.public_key
    }
}

/// Serialize the exact unsigned transaction JSON covered by historical and opening signatures.
pub fn canonical_tx(tx: &Tx) -> String {
    let mut s = money_json(tx);
    s.push_str(",\"op_type\":\"");
    s.push_str(&escape_json_string(&tx.op_type));
    s.push('"');
    if !tx.encrypted_data.is_empty() {
        s.push_str(",\"encrypted_data\":\"");
        s.push_str(&escape_json_string(&tx.encrypted_data));
        s.push('"');
    }
    if !tx.message.is_empty() {
        s.push_str(",\"message\":\"");
        s.push_str(&escape_json_string(&tx.message));
        s.push('"');
    }
    s.push('}');
    s
}

/// Build the OCE1 length-prefixed opening signing payload for `tx` under `pin`.
pub fn opening_signing_bytes(pin: &NetworkPin, tx: &Tx) -> Result<Vec<u8>> {
    let body = canonical_tx(tx);
    let mut out = Vec::with_capacity(body.len() + 128);
    let put = |out: &mut Vec<u8>, field: &str| -> Result<()> {
        let len = u32::try_from(field.len())
            .map_err(|_| Error::new("transaction signing field exceeds u32 wire length"))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(field.as_bytes());
        Ok(())
    };
    let family = tx_operation_label(&tx.op_type)?;
    if let Some(tag) = family {
        put(&mut out, tag)?;
        put(&mut out, pin.chain_id())?;
    } else if pin.chain_id() == pin.signing_domain() {
        put(&mut out, "octra:transaction:network")?;
    } else {
        put(&mut out, "octra:transaction:scope")?;
        put(&mut out, pin.chain_id())?;
    }
    put(&mut out, pin.signing_domain())?;
    put(&mut out, &body)?;
    Ok(out)
}

/// Build the exact bytes to sign for `tx` under a verified `(pin, mode)` pair.
pub fn signing_bytes(pin: &NetworkPin, mode: TxSigningMode, tx: &Tx) -> Result<Vec<u8>> {
    match mode {
        TxSigningMode::Historical => {
            if pin.is_mainnet() {
                return Err(Error::new(
                    "historical transaction signing is forbidden on octra-mainnet",
                ));
            }
            Ok(canonical_tx(tx).into_bytes())
        }
        TxSigningMode::Opening => opening_signing_bytes(pin, tx),
    }
}

/// Serialize the exact signed JSON body hashed to produce Octra's canonical `tx_hash`.
pub fn tx_hash_json(tx: &Tx) -> String {
    let mut s = money_json(tx);
    s.push_str(",\"signature\":\"");
    s.push_str(&escape_json_string(&tx.signature));
    s.push_str("\",\"op_type\":\"");
    s.push_str(&escape_json_string(&tx.op_type));
    s.push_str("\",\"public_key\":");
    push_nullable_json_string(&mut s, &tx.public_key);
    s.push_str(",\"message\":");
    push_nullable_json_string(&mut s, &tx.message);
    s.push_str(",\"encrypted_data\":");
    push_nullable_json_string(&mut s, &tx.encrypted_data);
    s.push('}');
    s
}

/// Compute the canonical lowercase hex SHA-256 `tx_hash` of a signed Octra transaction.
pub fn body_hash(tx: &Tx) -> String {
    sha256_hex(tx_hash_json(tx).as_bytes())
}

fn money_json(tx: &Tx) -> String {
    let mut s = String::with_capacity(256);
    s.push_str("{\"from\":\"");
    s.push_str(&escape_json_string(&tx.from));
    s.push_str("\",\"to_\":\"");
    s.push_str(&escape_json_string(&tx.to_));
    s.push_str("\",\"amount\":\"");
    s.push_str(&tx.amount);
    s.push_str("\",\"nonce\":");
    s.push_str(&tx.nonce.to_string());
    s.push_str(",\"ou\":\"");
    s.push_str(&tx.ou);
    s.push_str("\",\"timestamp\":");
    s.push_str(&canonical_timestamp(tx.timestamp));
    s
}

fn push_nullable_json_string(out: &mut String, value: &str) {
    if value.is_empty() {
        out.push_str("null");
    } else {
        out.push('"');
        out.push_str(&escape_json_string(value));
        out.push('"');
    }
}

fn tx_operation_label(op: &str) -> Result<Option<&'static str>> {
    if op == "deploy" {
        return Err(Error::new("program package required for deploy op_type"));
    }
    if matches!(
        op,
        "call" | "program_deploy" | "program_exec" | "multi_exec" | "upgrade" | "program_upgrade"
    ) {
        return Ok(Some("octra:transaction:program"));
    }
    if op == "deploy_circle" || op.starts_with("circle_") {
        return Ok(Some(CIRCLE_TX_DOMAIN_TAG));
    }
    if op == "stealth" {
        return Ok(Some("octra:transaction:stealth"));
    }
    if op == "claim" {
        return Ok(Some("octra:transaction:claim"));
    }
    Ok(None)
}

fn is_valid_tx_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_LABEL_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn normalize_decimal_text(field: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_DECIMAL_LEN
        || !trimmed.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(Error::new(format!(
            "transaction {field} must be a non-negative decimal whole integer"
        )));
    }
    let normalized = trimmed.trim_start_matches('0');
    Ok(if normalized.is_empty() {
        "0".to_string()
    } else {
        normalized.to_string()
    })
}

fn canonical_timestamp(value: f64) -> String {
    let mut text = serde_json::to_string(&value).unwrap_or_else(|_| format!("{value}"));
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        text.push_str(".0");
    }
    text
}

fn escape_json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 16);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{007f}' => {
                let byte = c as u8;
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("\\u00");
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    #[test]
    fn canonical_tx_omits_empty_optional_fields() {
        let tx = Tx::unsigned("octA", "octB", 7, "200000", 1.0, "deploy_circle")
            .unwrap()
            .with_message("{\"runtime\":\"wasm_v1\",\"code_b64\":\"QUJD\"}");
        let canonical = canonical_tx(&tx);
        assert!(!canonical.contains("encrypted_data"));
        assert!(canonical.contains("\"op_type\":\"deploy_circle\""));
        assert!(canonical.contains("\\\"runtime\\\":\\\"wasm_v1\\\""));
    }

    #[test]
    fn wire_tx_omits_empty_optional_fields_and_normalizes_decimals() {
        let tx = Tx::unsigned("octA", "octB", 7, "00200000", 1.0, "deploy_circle")
            .unwrap()
            .with_amount("000")
            .unwrap()
            .with_message("{\"runtime\":\"wasm_v1\"}")
            .with_public_key("pub")
            .with_signature("sig")
            .unwrap();
        let wire = serde_json::to_value(&tx).unwrap();
        assert!(wire.get("encrypted_data").is_none());
        assert!(wire.get("message").is_some());
        assert_eq!(wire["amount"], "0");
        assert_eq!(wire["ou"], "200000");
    }

    #[test]
    fn tx_rejects_invalid_inputs_at_construction() {
        assert!(Tx::unsigned("octA", "octB", -1, "1000", 1.0, "circle_call").is_err());
        assert!(Tx::unsigned("octA", "octB", 1, "1000", f64::NAN, "circle_call").is_err());
        assert!(Tx::unsigned("octA", "octB", 1, "1000", f64::INFINITY, "circle_call").is_err());
        assert!(
            Tx::unsigned("octA", "octB", 1, "1000", 1.0, "circle_call")
                .unwrap()
                .with_amount("-1")
                .is_err()
        );
        assert!(Tx::unsigned("octA", "octB", 1, "", 1.0, "circle_call").is_err());
    }

    #[test]
    fn upstream_golden_vectors_circle_call_and_deploy_match_bit_for_bit() {
        // Golden vectors verified against octra-labs/webcli@8788a535de and
        // octra-labs/lite_node@ce9cef504b.
        let seed = [0x07u8; 32];
        let signing_key = SigningKey::from_bytes(&seed);
        let pub_b64 = BASE64.encode(signing_key.verifying_key().as_bytes());
        assert_eq!(pub_b64, "6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=");

        // 1. circle_call with leading zeros in OU, control characters (\n, \u0007, \u007f)
        let call_tx = Tx::unsigned(
            "octJ8Uo9u28953Fpeeg7ki5H3cYhQ9V2w9Zotxr1nhFE2FJ",
            "octQfYK2fE9RvR9kfj8FJfMBQw1e4EzfHB8Q5Z9J2DCnRBQ",
            7,
            "0015000",
            1766800000.0,
            "circle_call",
        )
        .unwrap()
        .with_amount("00")
        .unwrap()
        .with_message("line1\nline2\u{0007}\u{007f}")
        .with_public_key(&pub_b64);

        let expected_call_json = "{\"from\":\"octJ8Uo9u28953Fpeeg7ki5H3cYhQ9V2w9Zotxr1nhFE2FJ\",\"to_\":\"octQfYK2fE9RvR9kfj8FJfMBQw1e4EzfHB8Q5Z9J2DCnRBQ\",\"amount\":\"0\",\"nonce\":7,\"ou\":\"15000\",\"timestamp\":1766800000.0,\"op_type\":\"circle_call\",\"message\":\"line1\\nline2\\u0007\\u007f\"}";
        assert_eq!(canonical_tx(&call_tx), expected_call_json);

        // Historical signature vector
        let sig_hist = BASE64.encode(signing_key.sign(canonical_tx(&call_tx).as_bytes()).to_bytes());
        assert_eq!(
            sig_hist,
            "g1QkCYrWFqtIAac2EG4FOUclgbBtMpPzPK9WeZ9oXYkPgxvHGhIByp032hYizTLQ+BoFxiLcewHDrAtpgXoPAw=="
        );

        // Mainnet opening frame + signature + body_hash
        let mainnet = NetworkPin::mainnet();
        let opening_bytes = opening_signing_bytes(&mainnet, &call_tx).unwrap();
        assert_eq!(
            hex::encode(&opening_bytes),
            "000000186f637472613a7472616e73616374696f6e3a636972636c650000000d6f637472612d6d61696e6e65740000000d6f637472612d6d61696e6e6574000000ec7b2266726f6d223a226f63744a38556f397532383935334670656567376b693548336359685139563277395a6f747872316e68464532464a222c22746f5f223a226f63745166594b32664539527652396b666a38464a664d425177316534457a6648423851355a394a3244436e524251222c22616d6f756e74223a2230222c226e6f6e6365223a372c226f75223a223135303030222c2274696d657374616d70223a313736363830303030302e302c226f705f74797065223a22636972636c655f63616c6c222c226d657373616765223a226c696e65315c6e6c696e65325c75303030375c7530303766227d"
        );
        let sig_opening = BASE64.encode(signing_key.sign(&opening_bytes).to_bytes());
        assert_eq!(
            sig_opening,
            "U69w6SCNdUVu3Y2YnyJafhNRxdcRDBpd9V9EJ0Dbfsj2lyTYVfJlAklOPDreCEPjLIOZKI9d408H//IhWnayCg=="
        );
        let signed_call = call_tx.clone().with_signature(&sig_opening).unwrap();
        assert_eq!(
            body_hash(&signed_call),
            "5ba95763a884f0d26be3e43eccfbd23cdf6a62b7da3958f4d9e4e26a3ea1eef1"
        );

        // Scoped signing domain vector
        let scoped = NetworkPin::new("octra-mainnet", "octra-lab-scope").unwrap();
        let scoped_bytes = opening_signing_bytes(&scoped, &call_tx).unwrap();
        assert_eq!(
            hex::encode(&scoped_bytes),
            "000000186f637472613a7472616e73616374696f6e3a636972636c650000000d6f637472612d6d61696e6e65740000000f6f637472612d6c61622d73636f7065000000ec7b2266726f6d223a226f63744a38556f397532383935334670656567376b693548336359685139563277395a6f747872316e68464532464a222c22746f5f223a226f63745166594b32664539527652396b666a38464a664d425177316534457a6648423851355a394a3244436e524251222c22616d6f756e74223a2230222c226e6f6e6365223a372c226f75223a223135303030222c2274696d657374616d70223a313736363830303030302e302c226f705f74797065223a22636972636c655f63616c6c222c226d657373616765223a226c696e65315c6e6c696e65325c75303030375c7530303766227d"
        );
        assert_eq!(
            BASE64.encode(signing_key.sign(&scoped_bytes).to_bytes()),
            "QBGJ/R0IJhApy62befItgjfV97RBZG5NTXleIKMCTR+39XvGxcuPwoS67TrsZv5vDFyTWuCJmc1Jqpd0fzxmBQ=="
        );

        // 2. deploy_circle with fractional timestamp, encrypted_data, and JSON message
        let deploy_tx = Tx::unsigned(
            "octJ8Uo9u28953Fpeeg7ki5H3cYhQ9V2w9Zotxr1nhFE2FJ",
            "octJ8Uo9u28953Fpeeg7ki5H3cYhQ9V2w9Zotxr1nhFE2FJ",
            1,
            "200125",
            1766800000.25,
            "deploy_circle",
        )
        .unwrap()
        .with_encrypted_data("AQID")
        .with_message("{\"runtime\":\"wasm_v1\"}")
        .with_public_key(&pub_b64);
        assert_eq!(
            canonical_tx(&deploy_tx),
            "{\"from\":\"octJ8Uo9u28953Fpeeg7ki5H3cYhQ9V2w9Zotxr1nhFE2FJ\",\"to_\":\"octJ8Uo9u28953Fpeeg7ki5H3cYhQ9V2w9Zotxr1nhFE2FJ\",\"amount\":\"0\",\"nonce\":1,\"ou\":\"200125\",\"timestamp\":1766800000.25,\"op_type\":\"deploy_circle\",\"encrypted_data\":\"AQID\",\"message\":\"{\\\"runtime\\\":\\\"wasm_v1\\\"}\"}"
        );
        let deploy_opening = opening_signing_bytes(&mainnet, &deploy_tx).unwrap();
        assert_eq!(
            hex::encode(&deploy_opening),
            "000000186f637472613a7472616e73616374696f6e3a636972636c650000000d6f637472612d6d61696e6e65740000000d6f637472612d6d61696e6e6574000001097b2266726f6d223a226f63744a38556f397532383935334670656567376b693548336359685139563277395a6f747872316e68464532464a222c22746f5f223a226f63744a38556f397532383935334670656567376b693548336359685139563277395a6f747872316e68464532464a222c22616d6f756e74223a2230222c226e6f6e6365223a312c226f75223a22323030313235222c2274696d657374616d70223a313736363830303030302e32352c226f705f74797065223a226465706c6f795f636972636c65222c22656e637279707465645f64617461223a2241514944222c226d657373616765223a227b5c2272756e74696d655c223a5c227761736d5f76315c227d227d"
        );
        let sig_deploy = BASE64.encode(signing_key.sign(&deploy_opening).to_bytes());
        assert_eq!(
            sig_deploy,
            "ricPW3EQHMhlSwUy7mHfeHQoDmzTyuI44WMmRdiC54PVYtkECtqowF+0jZ0RzKn+1DSrAuGj9MDoc1P1KVgvCA=="
        );
        let signed_deploy = deploy_tx.with_signature(&sig_deploy).unwrap();
        assert_eq!(
            body_hash(&signed_deploy),
            "a8b793b56ae555733e1feb0861bd06838dbc5df6f729a87e22c3e6580699c64f"
        );
    }

    #[test]
    fn runtime_version_pin_verification_fails_closed() {
        let mainnet = NetworkPin::mainnet();
        let devnet = NetworkPin::devnet();

        // Mainnet opening matches.
        let rt = RuntimeVersion::from_value(&json!({
            "chain_id": "octra-mainnet",
            "tx_signing": { "mode": "opening", "domain": "octra-mainnet" }
        }))
        .unwrap();
        assert_eq!(rt.verify_pin(&mainnet).unwrap(), TxSigningMode::Opening);
        // Empty domain in tx_signing defaults to chain_id.
        let rt_empty_domain = RuntimeVersion::from_value(&json!({
            "chain_id": "octra-mainnet",
            "tx_signing": { "mode": "opening", "domain": "" }
        }))
        .unwrap();
        assert_eq!(
            rt_empty_domain.verify_pin(&mainnet).unwrap(),
            TxSigningMode::Opening
        );

        // Mainnet without tx_signing MUST fail closed.
        let rt_no_ts = RuntimeVersion::from_value(&json!({
            "chain_id": "octra-mainnet"
        }))
        .unwrap();
        assert!(rt_no_ts.verify_pin(&mainnet).is_err());
        let sample = Tx::unsigned("a", "b", 1, "1", 1.0, "circle_call").unwrap();
        assert!(signing_bytes(&mainnet, TxSigningMode::Historical, &sample).is_err());

        // Devnet without tx_signing permits historical; devnet with opening uses opening.
        let rt_dev_hist = RuntimeVersion::from_value(&json!({
            "chain_id": "octra-devnet-9871-cluster"
        }))
        .unwrap();
        assert_eq!(
            rt_dev_hist.verify_pin(&devnet).unwrap(),
            TxSigningMode::Historical
        );
        assert!(rt_dev_hist.verify_pin(&mainnet).is_err());

        // Mismatched domain or mode fails closed.
        let rt_wrong_domain = RuntimeVersion::from_value(&json!({
            "chain_id": "octra-mainnet",
            "tx_signing": { "mode": "opening", "domain": "wrong-domain" }
        }))
        .unwrap();
        assert!(rt_wrong_domain.verify_pin(&mainnet).is_err());

        let rt_wrong_mode = RuntimeVersion::from_value(&json!({
            "chain_id": "octra-mainnet",
            "tx_signing": { "mode": "legacy", "domain": "octra-mainnet" }
        }))
        .unwrap();
        assert!(rt_wrong_mode.verify_pin(&mainnet).is_err());

        // Non-object tx_signing fails closed at parse.
        assert!(
            RuntimeVersion::from_value(&json!({
                "chain_id": "octra-devnet-9871-cluster",
                "tx_signing": null
            }))
            .is_err()
        );
    }
}
