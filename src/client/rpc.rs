#[cfg(feature = "cli")]
use super::session::NetworkSession;
use super::{
    error::{Error, ErrorKind, Result},
    results::{AuthInfo, QueryResult},
    session::Session,
    transport::Transport,
};
use crate::crypto::sha256_hex;
use crate::protocol::budget::FeeQuote;
use crate::protocol::osr1::{TYPED_PREFIX, decode_typed_result, decode_typed_table};
#[cfg(any(feature = "cli", test))]
use crate::protocol::submission_policy::{TxStatus, TxWaitAction, evaluate_tx_status};
use crate::protocol::target::ReadMode;
use crate::protocol::tx::{NetworkPin, RuntimeVersion, TxSigningMode};
use serde_json::{Value, json};
use std::time::Duration;

/// Resolve effective read mode (`Public` or `Sealed`) once per bounded `Session`,
/// eliminating repeated `octra_circleInfo` discovery RPCs under `ReadMode::Auto`.
pub(super) fn resolve_effective_read_mode<T: Transport>(
    transport: &T,
    session: &Session,
) -> Result<ReadMode> {
    match session.target().read_mode {
        ReadMode::Public => Ok(ReadMode::Public),
        ReadMode::Sealed => Ok(ReadMode::Sealed),
        ReadMode::Auto => {
            if let Some(cached) = session.cached_read_mode() {
                return Ok(cached);
            }
            let info = circle_info_with(transport, session)?;
            validate_supported_privacy_class(&info)?;
            let resolved = if circle_info_allows_unsigned_read(&info) {
                ReadMode::Public
            } else {
                ReadMode::Sealed
            };
            session.cache_read_mode(resolved);
            Ok(resolved)
        }
    }
}

pub(super) fn view_with<T: Transport>(
    transport: &T,
    session: &Session,
    method: &str,
    params: Vec<Value>,
) -> Result<Value> {
    decode_rpc_result(raw_view_with(transport, session, method, params)?)
}

fn raw_view_with<T: Transport>(
    transport: &T,
    session: &Session,
    method: &str,
    params: Vec<Value>,
) -> Result<Value> {
    if resolve_effective_read_mode(transport, session)? == ReadMode::Public {
        return public_raw_view_with(transport, session, method, params);
    }
    signed_raw_view_with(transport, session, method, params)
}

fn circle_auth_message(op: &str, circle_id: &str, caller: &str, subject: &str) -> String {
    format!(
        "octra_circle_auth_v2|{}:{}|{}:{}|{}:{}|{}:{}",
        op.len(),
        op,
        circle_id.len(),
        circle_id,
        caller.len(),
        caller,
        subject.len(),
        subject
    )
}

fn signed_raw_view_with<T: Transport>(
    transport: &T,
    session: &Session,
    method: &str,
    params: Vec<Value>,
) -> Result<Value> {
    let params_json = serde_json::to_string(&params).map_err(|error| {
        Error::with_kind(
            ErrorKind::Decode,
            format!("serializing JSON payload: {error}"),
        )
    })?;
    let params_hash = sha256_hex(params_json.as_bytes());
    let message = circle_auth_message(
        "octra_circle_view",
        &session.target().circle,
        session.caller(),
        &format!("{method}|{params_hash}|0"),
    );
    let signature = session.sign_view_auth_b64(&message)?;
    rpc_call(
        transport,
        session,
        "octra_circleViewAuth",
        json!([
            session.target().circle,
            method,
            params,
            session.caller(),
            session.public_key_b64()?,
            signature,
            false
        ]),
    )
}

fn public_raw_view_with<T: Transport>(
    transport: &T,
    session: &Session,
    method: &str,
    params: Vec<Value>,
) -> Result<Value> {
    rpc_call(
        transport,
        session,
        "octra_circleView",
        json!([
            session.target().circle,
            method,
            params,
            session.caller(),
            false
        ]),
    )
}

pub(super) fn circle_info_with<T: Transport>(transport: &T, session: &Session) -> Result<Value> {
    rpc_call(
        transport,
        session,
        "octra_circleInfo",
        json!([session.target().circle]),
    )
}

pub(crate) fn circle_info_allows_unsigned_read(info: &Value) -> bool {
    info.get("privacy_class").and_then(Value::as_str) == Some("public")
}

pub(crate) fn validate_supported_privacy_class(info: &Value) -> Result<()> {
    match info.get("privacy_class").and_then(Value::as_str) {
        Some(class @ ("scoped" | "circle")) => Err(Error::with_code_and_details(
            ErrorKind::Protocol,
            "unsupported_privacy_class",
            format!(
                "Circle privacy_class '{class}' is not supported by octra-sqlite; only 'sealed' and 'public' Circles are supported"
            ),
            [
                ("privacy_class", Value::String(class.to_string())),
                ("next", Value::String("inspect_status".to_string())),
            ],
        )),
        _ => Ok(()),
    }
}

pub(super) fn recommended_fee_with<T: Transport>(
    transport: &T,
    rpc: &str,
    op_type: &str,
) -> Result<FeeQuote> {
    let raw = transport.call(rpc, "octra_recommendedFee", json!([op_type]))?;
    parse_fee_quote(&raw)
}

fn parse_fee_quote(raw: &Value) -> Result<FeeQuote> {
    let Some(object) = raw.as_object() else {
        return Err(Error::with_kind(
            ErrorKind::Decode,
            "octra_recommendedFee response must be a JSON object",
        ));
    };
    let parse_u64 = |key: &str| -> Result<Option<u64>> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => n.as_u64().map(Some).ok_or_else(|| {
                Error::with_kind(
                    ErrorKind::Decode,
                    format!("octra_recommendedFee {key} must be a non-negative integer"),
                )
            }),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Error::with_kind(
                        ErrorKind::Decode,
                        format!("octra_recommendedFee {key} must be a non-negative decimal integer"),
                    ));
                }
                trimmed.parse::<u64>().map(Some).map_err(|_| {
                    Error::with_kind(
                        ErrorKind::Decode,
                        format!("octra_recommendedFee {key} exceeds u64 range"),
                    )
                })
            }
            Some(_) => Err(Error::with_kind(
                ErrorKind::Decode,
                format!("octra_recommendedFee {key} must be a decimal integer or string"),
            )),
        }
    };
    let lane = match object.get("lane") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(Error::with_kind(
                ErrorKind::Decode,
                "octra_recommendedFee lane must be a string",
            ));
        }
    };
    Ok(FeeQuote {
        minimum: parse_u64("minimum")?,
        base_fee: parse_u64("base_fee")?,
        recommended: parse_u64("recommended")?,
        work_per_raw: parse_u64("work_per_raw")?,
        work_cap: parse_u64("work_cap")?,
        lane,
    })
}

pub(super) fn query_typed_table_with<T: Transport>(
    transport: &T,
    session: &Session,
    sql: &str,
) -> Result<QueryResult> {
    let raw = raw_view_with(
        transport,
        session,
        "query_typed",
        vec![Value::String(sql.to_string())],
    )?;
    decode_query_typed_result(raw)
}

fn decode_query_typed_result(result: Value) -> Result<QueryResult> {
    let text = result
        .get("result")
        .and_then(Value::as_str)
        .or_else(|| result.as_str());
    if let Some(text) = text {
        if let Some(encoded) = text.strip_prefix(TYPED_PREFIX) {
            let table = decode_typed_table(encoded)?;
            return QueryResult::from_decoded_table(table);
        }
        if let Ok(value) = serde_json::from_str::<Value>(text)
            && let Some((code, error)) = contract_error(&value)
        {
            let kind = if code.starts_with("auth_") {
                ErrorKind::Authorization
            } else {
                ErrorKind::Rpc
            };
            return Err(Error::with_code(kind, code, error));
        }
        return Err(Error::with_kind(
            ErrorKind::Decode,
            "query_typed response was neither an OSR1 typed result nor a contract error",
        ));
    }
    if let Some((code, error)) = contract_error(&result) {
        let kind = if code.starts_with("auth_") {
            ErrorKind::Authorization
        } else {
            ErrorKind::Rpc
        };
        return Err(Error::with_code(kind, code, error));
    }
    Err(Error::with_kind(
        ErrorKind::Decode,
        "query_typed response was neither an OSR1 typed result nor a contract error",
    ))
}

pub(super) fn auth_info_with<T: Transport>(transport: &T, session: &Session) -> Result<AuthInfo> {
    let value = view_with(transport, session, "auth_info", vec![])?;
    let configured = value
        .get("configured")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let db_id = value
        .get("db_id")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::with_kind(ErrorKind::Decode, "auth_info missing db_id"))?
        .to_string();
    let owner_pubkey = value
        .get("owner_pubkey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let owner_sequence = value.get("owner_sequence").and_then(Value::as_u64);
    Ok(AuthInfo {
        configured,
        db_id,
        owner_pubkey,
        owner_sequence,
    })
}

pub(super) fn program_info_with<T: Transport>(transport: &T, session: &Session) -> Result<Value> {
    if resolve_effective_read_mode(transport, session)? == ReadMode::Public {
        return public_program_info_with(transport, session);
    }
    let message = circle_auth_message(
        "octra_circle_program_info",
        &session.target().circle,
        session.caller(),
        "",
    );
    let signature = session.sign_program_info_b64(&message)?;
    rpc_call(
        transport,
        session,
        "octra_circleProgramInfoAuth",
        json!([
            session.target().circle,
            session.caller(),
            session.public_key_b64()?,
            signature
        ]),
    )
}

fn public_program_info_with<T: Transport>(transport: &T, session: &Session) -> Result<Value> {
    rpc_call(
        transport,
        session,
        "octra_circleProgramInfo",
        json!([session.target().circle]),
    )
}

pub(super) fn circle_program_with<T: Transport>(transport: &T, session: &Session) -> Result<Value> {
    if resolve_effective_read_mode(transport, session)? == ReadMode::Public {
        return public_circle_program_with(transport, session);
    }
    let message = circle_auth_message(
        "octra_circle_program",
        &session.target().circle,
        session.caller(),
        "",
    );
    let signature = session.sign_program_info_b64(&message)?;
    rpc_call(
        transport,
        session,
        "octra_circleProgramAuth",
        json!([
            session.target().circle,
            session.caller(),
            session.public_key_b64()?,
            signature
        ]),
    )
}

fn public_circle_program_with<T: Transport>(transport: &T, session: &Session) -> Result<Value> {
    rpc_call(
        transport,
        session,
        "octra_circleProgram",
        json!([session.target().circle]),
    )
}

#[cfg(feature = "cli")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct AccountSnapshot {
    pub(crate) next_nonce: i64,
    pub(crate) balance_raw: u128,
}

#[cfg(feature = "cli")]
pub(super) fn account_snapshot_for_network<T: Transport>(
    transport: &T,
    session: &NetworkSession,
) -> Result<AccountSnapshot> {
    let balance = transport.call(session.rpc(), "octra_balance", json!([session.caller()]))?;
    let next_nonce = next_nonce_from_balance(&balance)?;
    let balance_raw = balance
        .get("balance_raw")
        .and_then(|v| {
            v.as_u64()
                .map(u128::from)
                .or_else(|| v.as_str()?.trim().parse::<u128>().ok())
        })
        .ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Decode,
                "balance response missing or invalid balance_raw",
            )
        })?;
    Ok(AccountSnapshot {
        next_nonce,
        balance_raw,
    })
}

pub(super) fn next_nonce_with<T: Transport>(transport: &T, session: &Session) -> Result<i64> {
    next_nonce_for_account(transport, session.rpc(), session.caller())
}

#[cfg(feature = "cli")]
pub(super) fn next_nonce_for_network<T: Transport>(
    transport: &T,
    session: &NetworkSession,
) -> Result<i64> {
    next_nonce_for_account(transport, session.rpc(), session.caller())
}

fn next_nonce_for_account<T: Transport>(transport: &T, rpc: &str, caller: &str) -> Result<i64> {
    let balance = transport.call(rpc, "octra_balance", json!([caller]))?;
    next_nonce_from_balance(&balance)
}

fn next_nonce_from_balance(balance: &Value) -> Result<i64> {
    let value = balance
        .get("pending_nonce")
        .or_else(|| balance.get("nonce"))
        .ok_or_else(|| Error::with_kind(ErrorKind::Decode, "balance response missing nonce"))?;
    let nonce = value
        .as_i64()
        .or_else(|| value.as_str()?.parse::<i64>().ok())
        .filter(|nonce| *nonce >= 0)
        .ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Decode,
                "balance response nonce must be a non-negative integer",
            )
        })?;
    nonce
        .checked_add(1)
        .ok_or_else(|| Error::with_kind(ErrorKind::Decode, "balance response nonce exceeds i64"))
}

pub(super) fn verify_runtime_signing_mode<T: Transport>(
    transport: &T,
    rpc: &str,
    pin: &NetworkPin,
) -> Result<TxSigningMode> {
    let raw = transport
        .call(rpc, "octra_runtimeVersion", json!([]))
        .map_err(|error| {
            error.with_context("cannot verify transaction RPC network via octra_runtimeVersion")
        })?;
    let runtime = RuntimeVersion::from_value(&raw).map_err(|error| {
        Error::with_code_and_details(
            ErrorKind::Protocol,
            "network_profile_mismatch",
            error.to_string(),
            [
                ("expected_chain_id", Value::String(pin.chain_id().to_string())),
                (
                    "expected_domain",
                    Value::String(pin.signing_domain().to_string()),
                ),
                ("next", Value::String("inspect_status".to_string())),
            ],
        )
    })?;
    runtime.verify_pin(pin).map_err(|error| {
        Error::with_code_and_details(
            ErrorKind::Protocol,
            "network_profile_mismatch",
            error.to_string(),
            [
                ("expected_chain_id", Value::String(pin.chain_id().to_string())),
                (
                    "expected_domain",
                    Value::String(pin.signing_domain().to_string()),
                ),
                (
                    "rpc_chain_id",
                    Value::String(runtime.chain_id().to_string()),
                ),
                ("next", Value::String("inspect_status".to_string())),
            ],
        )
    })
}

pub(super) fn rpc_call<T: Transport>(
    transport: &T,
    session: &Session,
    method: &str,
    params: Value,
) -> Result<Value> {
    transport.call(session.rpc(), method, params)
}

pub(super) fn wait_for_receipt_with<T: Transport>(
    transport: &T,
    session: &Session,
    tx_hash: &str,
) -> Result<Value> {
    wait_for_receipt_with_policy(transport, session, tx_hash, 45, Duration::from_secs(2))
}

fn wait_for_receipt_with_policy<T: Transport>(
    transport: &T,
    session: &Session,
    tx_hash: &str,
    attempts: usize,
    delay: Duration,
) -> Result<Value> {
    let mut last_error = None;
    for attempt in 0..attempts {
        let result = rpc_call(transport, session, "contract_receipt", json!([tx_hash]));
        match result {
            Ok(receipt) if !receipt.is_null() => return Ok(receipt),
            Ok(_) => last_error = None,
            Err(error) if rpc_not_found(&error) => last_error = None,
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    // A rejected or dropped transaction may never have a contract receipt.
    // Consult its disposition once, without doubling every receipt poll.
    match rpc_call(transport, session, "octra_transaction", json!([tx_hash])) {
        Ok(transaction) => {
            if let Some(error) = terminal_transaction_error(tx_hash, transaction) {
                return Err(error);
            }
        }
        Err(error) if rpc_not_found(&error) => {}
        Err(error) => {
            if last_error.is_none() {
                last_error = Some(error);
            }
        }
    }
    if let Some(error) = last_error {
        return Err(error
            .with_detail("tx_hash", Value::String(tx_hash.to_string()))
            .with_detail("next", Value::String("check_receipt".to_string()))
            .with_context(format!("waiting for receipt {tx_hash}")));
    }
    Err(Error::with_kind(
        ErrorKind::Timeout,
        format!("timed out waiting for receipt {tx_hash}"),
    ))
}

#[cfg(feature = "cli")]
pub(super) fn wait_for_transaction_with<T: Transport>(
    transport: &T,
    rpc: &str,
    tx_hash: &str,
) -> Result<Value> {
    wait_for_transaction_with_policy(transport, rpc, tx_hash, 60, Duration::from_secs(2))
}

#[cfg(any(feature = "cli", test))]
fn wait_for_transaction_with_policy<T: Transport>(
    transport: &T,
    rpc: &str,
    tx_hash: &str,
    attempts: usize,
    delay: Duration,
) -> Result<Value> {
    let mut last_error = None;
    for attempt in 0..attempts {
        match transport.call(rpc, "octra_transaction", json!([tx_hash])) {
            Ok(transaction) => {
                let status = parse_tx_status(transaction.get("status").and_then(Value::as_str));
                match evaluate_tx_status(status) {
                    TxWaitAction::Confirmed => return Ok(transaction),
                    TxWaitAction::TerminalFailure => {
                        if let Some(error) = terminal_transaction_error(tx_hash, transaction) {
                            return Err(error);
                        }
                    }
                    TxWaitAction::KeepPolling => last_error = None,
                }
            }
            Err(error) if rpc_not_found(&error) => last_error = None,
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    if let Some(error) = last_error {
        return Err(Error::with_code_and_details(
            ErrorKind::Timeout,
            "transaction_unconfirmed",
            format!("waiting for transaction {tx_hash} failed after polling: {error}"),
            [
                ("tx_hash", Value::String(tx_hash.to_string())),
                ("cause", Value::String(error.to_string())),
                ("next", Value::String("check_receipt".to_string())),
            ],
        ));
    }
    Err(Error::with_code_and_details(
        ErrorKind::Timeout,
        "transaction_unconfirmed",
        format!("timed out waiting for transaction {tx_hash} confirmation"),
        [
            ("tx_hash", Value::String(tx_hash.to_string())),
            ("next", Value::String("check_receipt".to_string())),
        ],
    ))
}

#[cfg(any(feature = "cli", test))]
fn parse_tx_status(status: Option<&str>) -> TxStatus {
    match status {
        Some("pending") => TxStatus::Pending,
        Some("accepted") => TxStatus::Accepted,
        Some("confirmed") => TxStatus::Confirmed,
        Some("rejected") => TxStatus::Rejected,
        Some("failed") => TxStatus::Failed,
        Some("dropped") => TxStatus::Dropped,
        _ => TxStatus::Unknown,
    }
}

fn rpc_not_found(error: &Error) -> bool {
    error.kind() == ErrorKind::Rpc && error.code() == Some("rpc_not_found")
}

fn terminal_transaction_error(tx_hash: &str, transaction: Value) -> Option<Error> {
    let status = transaction.get("status").and_then(Value::as_str)?;
    let code = match status {
        "rejected" => "transaction_rejected",
        "failed" => "transaction_failed",
        "dropped" => "transaction_dropped",
        _ => return None,
    };
    Some(Error::with_code_and_details(
        ErrorKind::Receipt,
        code,
        format!("transaction {tx_hash} {status}: {transaction}"),
        [
            ("tx_hash", Value::String(tx_hash.to_string())),
            ("status", Value::String(status.to_string())),
            ("transaction", transaction),
            ("next", Value::String("inspect_status".to_string())),
        ],
    ))
}

pub(super) fn compact_json(value: &Value) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn decode_rpc_result(result: Value) -> Result<Value> {
    if let Some(text) = result.get("result").and_then(Value::as_str) {
        return decode_method_result(text);
    }
    if let Some(text) = result.as_str() {
        return decode_method_result(text);
    }
    Ok(result)
}

fn decode_method_result(text: &str) -> Result<Value> {
    if let Some(encoded) = text.strip_prefix(TYPED_PREFIX) {
        return Ok(decode_typed_result(encoded)?);
    }
    let value = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()));
    if let Some((code, error)) = contract_error(&value) {
        let kind = if code.starts_with("auth_") {
            ErrorKind::Authorization
        } else {
            ErrorKind::Rpc
        };
        return Err(Error::with_code(kind, code, error));
    }
    Ok(value)
}

fn contract_error(value: &Value) -> Option<(&str, String)> {
    let object = value.as_object()?;
    let failed = object.get("ok").and_then(Value::as_bool) == Some(false);
    let code = object.get("error").and_then(Value::as_str);
    if !failed && code.is_none() {
        return None;
    }
    let code = code.unwrap_or("contract_error");
    let message = match object.get("detail").and_then(Value::as_str) {
        Some(detail) if !detail.is_empty() => format!("database error ({code}): {detail}"),
        _ => format!("database error ({code})"),
    };
    Some((code, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::session::ClientBuilder;
    use crate::client::wallet::SecretKey;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ed25519_dalek::{Signature, VerifyingKey};

    struct V2Transport;

    impl Transport for V2Transport {
        fn call(&self, _rpc: &str, method: &str, params: Value) -> Result<Value> {
            let (domain, circle, caller, subject, key, signature) = match method {
                "octra_circleViewAuth" => (
                    "octra_circle_view",
                    params[0].as_str().unwrap(),
                    params[3].as_str().unwrap(),
                    format!(
                        "{}|{}|0",
                        params[1].as_str().unwrap(),
                        sha256_hex(&serde_json::to_vec(&params[2]).unwrap())
                    ),
                    params[4].as_str().unwrap(),
                    params[5].as_str().unwrap(),
                ),
                "octra_circleProgramInfoAuth" => (
                    "octra_circle_program_info",
                    params[0].as_str().unwrap(),
                    params[1].as_str().unwrap(),
                    String::new(),
                    params[2].as_str().unwrap(),
                    params[3].as_str().unwrap(),
                ),
                "octra_circleProgramAuth" => (
                    "octra_circle_program",
                    params[0].as_str().unwrap(),
                    params[1].as_str().unwrap(),
                    String::new(),
                    params[2].as_str().unwrap(),
                    params[3].as_str().unwrap(),
                ),
                _ => panic!("unexpected RPC {method}"),
            };
            let key = VerifyingKey::from_bytes(&STANDARD.decode(key).unwrap().try_into().unwrap())
                .unwrap();
            let signature = Signature::from_slice(&STANDARD.decode(signature).unwrap()).unwrap();
            // Independent upstream frame implementation: lengths count encoded bytes.
            let frame = |parts: &[&str]| {
                let mut bytes = b"octra_circle_auth_v2".to_vec();
                for part in parts {
                    bytes.extend_from_slice(format!("|{}:", part.len()).as_bytes());
                    bytes.extend_from_slice(part.as_bytes());
                }
                bytes
            };
            key.verify_strict(&frame(&[domain, circle, caller, &subject]), &signature)
                .map_err(|_| Error::with_kind(ErrorKind::Authorization, "invalid v2 signature"))?;
            for changed in [
                frame(&["wrong_domain", circle, caller, &subject]),
                frame(&[domain, "another_circle", caller, &subject]),
                frame(&[domain, circle, "another_caller", &subject]),
                frame(&[domain, circle, caller, &format!("wrong_method|{subject}")]),
                frame(&[domain, circle, caller, &format!("{subject}tampered_params")]),
            ] {
                assert!(key.verify_strict(&changed, &signature).is_err());
            }
            Ok(json!({"verified": true}))
        }
    }

    #[test]
    fn signed_reads_verify_against_upstream_v2_frames() {
        let session = test_session();
        for sql in ["select 42;", "select 'héllo ✓';"] {
            assert_eq!(
                decode_rpc_result(
                    signed_raw_view_with(&V2Transport, &session, "query", vec![json!(sql)])
                        .unwrap()
                )
                .unwrap(),
                json!({"verified": true})
            );
        }
        assert_eq!(
            program_info_with(&V2Transport, &session).unwrap(),
            json!({"verified": true})
        );
        assert_eq!(
            circle_program_with(&V2Transport, &session).unwrap(),
            json!({"verified": true})
        );
    }

    #[test]
    fn v2_frames_preserve_utf8_delimiters_and_empty_subjects() {
        assert_eq!(
            circle_auth_message("op", "圈", "a|b", "hé|✓:"),
            "octra_circle_auth_v2|2:op|3:圈|3:a|b|8:hé|✓:"
        );
        assert_eq!(
            circle_auth_message("op", "c", "a", ""),
            "octra_circle_auth_v2|2:op|1:c|1:a|0:"
        );
    }

    struct OutcomeTransport {
        responses: std::cell::RefCell<std::collections::VecDeque<(&'static str, Result<Value>)>>,
    }

    impl OutcomeTransport {
        fn new(responses: impl IntoIterator<Item = (&'static str, Result<Value>)>) -> Self {
            Self {
                responses: std::cell::RefCell::new(responses.into_iter().collect()),
            }
        }

        fn exhausted(&self) {
            assert!(self.responses.borrow().is_empty());
        }
    }

    impl Transport for OutcomeTransport {
        fn call(&self, _rpc: &str, method: &str, params: Value) -> Result<Value> {
            let (expected, result) = self.responses.borrow_mut().pop_front().unwrap();
            assert_eq!(method, expected);
            assert_eq!(params, json!(["abc123"]));
            result
        }
    }

    fn missing_outcome() -> Result<Value> {
        Err(Error::with_code(
            ErrorKind::Rpc,
            "rpc_not_found",
            "requested outcome not found",
        ))
    }

    fn test_session() -> Session {
        ClientBuilder::new()
            .rpc("mock://rpc")
            .secret_key(SecretKey::from_bytes([1u8; 32]))
            .into_client_state()
            .unwrap()
            .open_session("oct://devnet/octABC?read_mode=sealed")
            .unwrap()
    }

    #[test]
    fn nonce_parsing_accepts_numbers_and_decimal_strings() {
        assert_eq!(
            next_nonce_from_balance(&json!({"pending_nonce": 41})).unwrap(),
            42
        );
        assert_eq!(next_nonce_from_balance(&json!({"nonce": "9"})).unwrap(), 10);
    }

    #[test]
    fn nonce_parsing_fails_closed() {
        for value in [
            json!({}),
            json!({"nonce": null}),
            json!({"nonce": "nope"}),
            json!({"nonce": -1}),
            json!({"nonce": i64::MAX}),
        ] {
            assert!(next_nonce_from_balance(&value).is_err(), "{value}");
        }
    }

    #[test]
    fn contract_auth_errors_keep_authorization_kind_and_source_code() {
        let error = decode_method_result(
            r#"{"ok":false,"error":"auth_denied","detail":"signer is not the owner"}"#,
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Authorization);
        assert_eq!(error.code(), Some("auth_denied"));
    }

    #[test]
    fn receipt_wait_resolves_terminal_dispositions_once_after_exhaustion() {
        for status in ["rejected", "failed", "dropped"] {
            let transaction = json!({
                "status": status,
                "error": {"reason": "insufficient budget"},
                "detail": {"required": 1234}
            });
            let transport = OutcomeTransport::new([
                ("contract_receipt", missing_outcome()),
                ("contract_receipt", Ok(Value::Null)),
                ("contract_receipt", missing_outcome()),
                ("octra_transaction", Ok(transaction.clone())),
            ]);
            let error = wait_for_receipt_with_policy(
                &transport,
                &test_session(),
                "abc123",
                3,
                Duration::ZERO,
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Receipt);
            assert_eq!(error.code(), Some(format!("transaction_{status}").as_str()));
            let details = error.details().unwrap();
            assert_eq!(details["tx_hash"], "abc123");
            assert_eq!(details["status"], status);
            assert_eq!(details["transaction"], transaction);
            assert!(error.to_string().contains("insufficient budget"));
            transport.exhausted();
        }
    }

    #[test]
    fn receipt_wait_preserves_receipts_without_transaction_lookup() {
        for receipt in [
            json!({"success": true, "contract": "octABC"}),
            json!({"success": false, "error": "sqlite_exec_failed"}),
        ] {
            let transport = OutcomeTransport::new([
                ("contract_receipt", missing_outcome()),
                ("contract_receipt", Ok(receipt.clone())),
            ]);
            assert_eq!(
                wait_for_receipt_with_policy(
                    &transport,
                    &test_session(),
                    "abc123",
                    3,
                    Duration::ZERO,
                )
                .unwrap(),
                receipt
            );
            transport.exhausted();
        }
    }

    #[test]
    fn receipt_wait_keeps_nonterminal_and_unknown_dispositions_unresolved() {
        for transaction in [
            Ok(json!({"status": "pending"})),
            Ok(json!({"status": "accepted"})),
            Ok(json!({"status": "confirmed"})),
            Ok(json!({"status": "unknown"})),
            Ok(Value::Null),
            missing_outcome(),
        ] {
            let transport = OutcomeTransport::new([
                ("contract_receipt", missing_outcome()),
                ("contract_receipt", Ok(Value::Null)),
                ("octra_transaction", transaction),
            ]);
            let error = wait_for_receipt_with_policy(
                &transport,
                &test_session(),
                "abc123",
                2,
                Duration::ZERO,
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Timeout);
            assert!(error.to_string().contains("abc123"));
            transport.exhausted();
        }
    }

    #[test]
    fn receipt_wait_does_not_mask_rpc_or_transport_errors_as_pending() {
        for kind in [
            ErrorKind::Rpc,
            ErrorKind::Transport,
            ErrorKind::Authorization,
        ] {
            let source = Error::with_code(kind, "source_failure", "unavailable");
            for responses in [
                vec![
                    ("contract_receipt", Ok(Value::Null)),
                    ("contract_receipt", Err(source.clone())),
                    ("octra_transaction", Ok(json!({"status": "pending"}))),
                ],
                vec![
                    ("contract_receipt", missing_outcome()),
                    ("contract_receipt", Ok(Value::Null)),
                    ("octra_transaction", Err(source.clone())),
                ],
            ] {
                let transport = OutcomeTransport::new(responses);
                let error = wait_for_receipt_with_policy(
                    &transport,
                    &test_session(),
                    "abc123",
                    2,
                    Duration::ZERO,
                )
                .unwrap_err();
                assert_eq!(error.kind(), kind);
                assert_eq!(error.code(), source.code());
                assert!(error.to_string().contains("waiting for receipt abc123"));
                let details = error.details().unwrap();
                assert_eq!(details["tx_hash"], "abc123");
                assert_eq!(details["next"], "check_receipt");
                transport.exhausted();
            }
        }
    }

    #[test]
    fn transaction_wait_stops_on_terminal_failure_after_pending() {
        for status in ["rejected", "failed", "dropped"] {
            let transaction = json!({
                "status": status, "reason": "expired", "detail": "removed from staging"
            });
            let transport = OutcomeTransport::new([
                ("octra_transaction", Ok(json!({"status": "pending"}))),
                ("octra_transaction", Ok(transaction.clone())),
            ]);
            let error = wait_for_transaction_with_policy(
                &transport,
                "mock://rpc",
                "abc123",
                60,
                Duration::ZERO,
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Receipt);
            assert_eq!(error.details().unwrap()["transaction"], transaction);
            assert_eq!(error.details().unwrap()["tx_hash"], "abc123");
            transport.exhausted();
        }
    }

    #[test]
    fn transaction_wait_requires_confirmed_and_continues_polling_through_accepted() {
        let confirmed = json!({"status": "confirmed"});
        let transport = OutcomeTransport::new([
            ("octra_transaction", missing_outcome()),
            ("octra_transaction", Ok(json!({"status": "accepted"}))),
            ("octra_transaction", Ok(confirmed.clone())),
        ]);
        assert_eq!(
            wait_for_transaction_with_policy(
                &transport,
                "mock://rpc",
                "abc123",
                3,
                Duration::ZERO,
            )
            .unwrap(),
            confirmed
        );
        transport.exhausted();

        for responses in [
            vec![("octra_transaction", missing_outcome())],
            vec![("octra_transaction", Ok(json!({"status": "pending"})))],
            vec![("octra_transaction", Ok(json!({"status": "accepted"})))],
            vec![(
                "octra_transaction",
                Err(Error::with_kind(ErrorKind::Transport, "connection lost")),
            )],
            vec![
                ("octra_transaction", Ok(json!({"status": "pending"}))),
                (
                    "octra_transaction",
                    Err(Error::with_kind(ErrorKind::Transport, "connection lost")),
                ),
            ],
        ] {
            let attempts = responses.len();
            let transport = OutcomeTransport::new(responses);
            let error = wait_for_transaction_with_policy(
                &transport,
                "mock://rpc",
                "abc123",
                attempts,
                Duration::ZERO,
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Timeout);
            assert_eq!(error.code(), Some("transaction_unconfirmed"));
            let details = error.details().unwrap();
            assert_eq!(details["tx_hash"], "abc123");
            assert_eq!(details["next"], "check_receipt");
            transport.exhausted();
        }
    }
}
