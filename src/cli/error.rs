use crate::client::{Error as ClientError, ErrorKind};
use serde_json::Value;
use std::fmt;
use std::io;

#[derive(Debug)]
struct CliErrorInner {
    code: Option<&'static str>,
    message: String,
    source: Option<ClientError>,
    contexts: Vec<String>,
}

/// Typed CLI error preserving machine-readable automation codes and structured details.
///
/// Boxed internally so `Result<T, CliError>` stays pointer-sized on every hot return path.
#[derive(Debug)]
pub struct CliError(Box<CliErrorInner>);

/// Result alias for CLI operations.
pub(super) type CliResult<T> = std::result::Result<T, CliError>;

impl CliError {
    pub(super) fn msg(message: impl Into<String>) -> Self {
        Self(Box::new(CliErrorInner {
            code: None,
            message: message.into(),
            source: None,
            contexts: Vec::new(),
        }))
    }

    pub(super) fn coded(code: &'static str, message: impl Into<String>) -> Self {
        Self(Box::new(CliErrorInner {
            code: Some(code),
            message: message.into(),
            source: None,
            contexts: Vec::new(),
        }))
    }

    pub(super) fn context(mut self, ctx: impl Into<String>) -> Self {
        self.0.contexts.push(ctx.into());
        self
    }

    pub(super) fn client_source(&self) -> Option<&ClientError> {
        self.0.source.as_ref()
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for ctx in self.0.contexts.iter().rev() {
            write!(f, "{ctx}: ")?;
        }
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .source
            .as_ref()
            .map(|err| err as &(dyn std::error::Error + 'static))
    }
}

impl From<ClientError> for CliError {
    fn from(error: ClientError) -> Self {
        let message = error.to_string();
        Self(Box::new(CliErrorInner {
            code: None,
            message,
            source: Some(error),
            contexts: Vec::new(),
        }))
    }
}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        Self::msg(error.to_string())
    }
}

impl From<serde_json::Error> for CliError {
    fn from(error: serde_json::Error) -> Self {
        Self::msg(error.to_string())
    }
}

impl From<hex::FromHexError> for CliError {
    fn from(error: hex::FromHexError) -> Self {
        Self::msg(error.to_string())
    }
}

impl From<base64::DecodeError> for CliError {
    fn from(error: base64::DecodeError) -> Self {
        Self::msg(error.to_string())
    }
}

impl From<std::num::ParseIntError> for CliError {
    fn from(error: std::num::ParseIntError) -> Self {
        Self::msg(error.to_string())
    }
}

impl From<crate::protocol::error::Error> for CliError {
    fn from(error: crate::protocol::error::Error) -> Self {
        Self::msg(error.to_string())
    }
}

pub(super) trait ResultExt<T> {
    fn context(self, ctx: impl Into<String>) -> CliResult<T>;
    fn with_context<F, S>(self, f: F) -> CliResult<T>
    where
        F: FnOnce() -> S,
        S: Into<String>;
}

impl<T, E: Into<CliError>> ResultExt<T> for std::result::Result<T, E> {
    fn context(self, ctx: impl Into<String>) -> CliResult<T> {
        self.map_err(|err| err.into().context(ctx))
    }

    fn with_context<F, S>(self, f: F) -> CliResult<T>
    where
        F: FnOnce() -> S,
        S: Into<String>,
    {
        self.map_err(|err| err.into().context(f()))
    }
}

pub(super) fn coded_error(code: &'static str, message: impl Into<String>) -> CliError {
    CliError::coded(code, message)
}

pub(super) fn auth_error(message: impl Into<String>) -> CliError {
    coded_error("auth_failed", message)
}

pub(super) fn auth_info_error(message: impl Into<String>) -> CliError {
    coded_error("auth_uninitialized", message)
}

pub(super) fn target_error(message: impl Into<String>) -> CliError {
    coded_error("target_error", message)
}

pub(super) fn wallet_error(message: impl Into<String>) -> CliError {
    coded_error("wallet_error", message)
}

pub(super) fn with_fallback_code(error: CliError, code: &'static str) -> CliError {
    match classified_error_code(&error) {
        Some(existing) if existing != "command_failed" => error,
        _ => coded_error(code, error.to_string()),
    }
}

/// Return the stable CLI automation code for an error.
pub fn error_code(error: &CliError) -> &'static str {
    classified_error_code(error).unwrap_or("command_failed")
}

/// Return the canonical process exit code (`2` for invalid CLI usage, `1` for runtime failures).
pub fn exit_code(error: &CliError) -> i32 {
    if error_code(error) == "invalid_arguments" {
        2
    } else {
        1
    }
}

/// Return a closed-set machine-readable next recovery action for known automation errors.
pub fn error_next_action(error: &CliError) -> Option<&'static str> {
    if let Some(client_error) = error.client_source()
        && let Some(explicit) = client_error
            .details()
            .and_then(|details| details.get("next"))
            .and_then(Value::as_str)
    {
        match explicit {
            "check_receipt" => return Some("check_receipt"),
            "retry" => return Some("retry"),
            "inspect_status" => return Some("inspect_status"),
            "upgrade" => return Some("upgrade"),
            "configure_wallet" => return Some("configure_wallet"),
            "adjust_ou" => return Some("adjust_ou"),
            "fund_wallet" => return Some("fund_wallet"),
            "resume_program_install" => return Some("resume_program_install"),
            _ => {}
        }
    }
    match error_code(error) {
        "receipt_pending"
        | "missing_tx_hash"
        | "submission_indeterminate"
        | "transaction_unconfirmed" => Some("check_receipt"),
        "rpc_rate_limited" | "rpc_unavailable" | "timeout" => Some("retry"),
        "wallet_error" | "auth_failed" => Some("configure_wallet"),
        "budget_error"
        | "budget_below_minimum"
        | "budget_exceeds_work_cap"
        | "exec_budget_exceeded"
        | "query_budget_exceeded" => Some("adjust_ou"),
        "insufficient_balance" => Some("fund_wallet"),
        "sealed_program_install_incomplete" => Some("resume_program_install"),
        "network_profile_mismatch"
        | "auth_db_id_mismatch"
        | "tx_hash_mismatch"
        | "transaction_rejected"
        | "transaction_failed"
        | "transaction_dropped"
        | "bootstrap_unverified"
        | "owner_authority_mismatch"
        | "unsupported_privacy_class"
        | "restore_partially_applied" => Some("inspect_status"),
        _ => None,
    }
}

/// Return an operator-facing hint for stable errors with a known recovery path.
pub fn error_hint(error: &CliError) -> Option<&'static str> {
    match error_code(error) {
        "query_budget_exceeded" | "exec_budget_exceeded" => Some(
            "SQL exceeded Circle fuel; reduce joins, window-function work, or LIMIT size, or use an index-backed access pattern.",
        ),
        "network_profile_mismatch" => Some(
            "Check your configured network, RPC URL, chain_id, and signing_domain with `octra-sqlite status`.",
        ),
        _ => None,
    }
}

pub(super) fn is_valid_tx_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn format_receipt_next_command(tx_hash: &str, database: &str) -> Option<String> {
    if !is_valid_tx_hash(tx_hash)
        || database.is_empty()
        || database.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n'))
    {
        return None;
    }
    Some(format!(
        "octra-sqlite receipt {tx_hash} {} --json",
        shell_quote_arg(database)
    ))
}

fn shell_quote_arg(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
        })
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Return structured error details when a typed source supplies them.
pub fn error_details(error: &CliError) -> Option<Value> {
    let client_error = error.client_source()?;
    let details = client_error.details()?;
    let mut value = serde_json::to_value(details).ok()?;
    if let Some(object) = value.as_object_mut() {
        if matches!(
            client_error.code(),
            Some(
                "receipt_pending"
                    | "missing_tx_hash"
                    | "submission_indeterminate"
                    | "transaction_unconfirmed"
            )
        ) && !object.contains_key("next_command")
            && let Some(database) = object.get("database").and_then(Value::as_str)
            && let Some(tx_hash) = object
                .get("expected_tx_hash")
                .or_else(|| object.get("tx_hash"))
                .and_then(Value::as_str)
            && let Some(command) = format_receipt_next_command(tx_hash, database)
        {
            object.insert("next_command".to_string(), Value::String(command));
        }
        if !object.contains_key("next")
            && let Some(action) = error_next_action(error)
        {
            object.insert("next".to_string(), Value::String(action.to_string()));
        }
    }
    Some(value)
}

fn classified_error_code(error: &CliError) -> Option<&'static str> {
    if let Some(code) = error.0.code {
        return Some(code);
    }
    error.client_source().map(client_error_code)
}

fn client_error_code(error: &ClientError) -> &'static str {
    if let Some(code) = error.code() {
        return match code {
            "rpc_rate_limited" => "rpc_rate_limited",
            "rpc_non_json" => "rpc_non_json",
            "target_error" => "target_error",
            "storage_uninitialized" => "storage_uninitialized",
            "auth_uninitialized" => "auth_uninitialized",
            "result_limit_exceeded" => "result_limit_exceeded",
            "query_budget_exceeded" => "query_budget_exceeded",
            "exec_budget_exceeded" => "exec_budget_exceeded",
            "receipt_pending" => "receipt_pending",
            "receipt_target_mismatch" => "target_error",
            "response_too_large" => "result_too_large",
            "transaction_rejected" => "transaction_rejected",
            "transaction_failed" => "transaction_failed",
            "transaction_dropped" => "transaction_dropped",
            "network_profile_mismatch" => "network_profile_mismatch",
            "missing_tx_hash" => "missing_tx_hash",
            "submission_indeterminate" => "submission_indeterminate",
            "transaction_unconfirmed" => "transaction_unconfirmed",
            "tx_hash_mismatch" => "tx_hash_mismatch",
            "bootstrap_unverified" => "bootstrap_unverified",
            "invalid_arguments" => "invalid_arguments",
            "budget_below_minimum" => "budget_below_minimum",
            "budget_exceeds_work_cap" => "budget_exceeds_work_cap",
            "insufficient_balance" => "insufficient_balance",
            "sealed_program_install_incomplete" => "sealed_program_install_incomplete",
            "owner_authority_mismatch" => "owner_authority_mismatch",
            "auth_db_id_mismatch" => "auth_db_id_mismatch",
            "unsupported_privacy_class" => "unsupported_privacy_class",
            "restore_partially_applied" => "restore_partially_applied",
            code if code.starts_with("auth_") => "auth_failed",
            code if code.starts_with("sqlite_") && error.kind() != ErrorKind::Receipt => {
                "sql_rejected"
            }
            _ => default_client_error_code(error.kind()),
        };
    }
    default_client_error_code(error.kind())
}

fn default_client_error_code(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Authorization => "auth_failed",
        ErrorKind::Budget => "budget_error",
        ErrorKind::Config => "config_error",
        ErrorKind::Decode | ErrorKind::Protocol => "decode_error",
        ErrorKind::Receipt => "circle_write_failed",
        ErrorKind::Rpc => "rpc_error",
        ErrorKind::Sql => "sql_rejected",
        ErrorKind::Submission => "submission_failed",
        ErrorKind::Timeout => "timeout",
        ErrorKind::Transport => "rpc_unavailable",
        ErrorKind::Wallet => "wallet_error",
        ErrorKind::Io | ErrorKind::Other => "command_failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coded_cli_error_keeps_its_automation_code_through_context() {
        let error = coded_error("read_only", "SQL would write").context("running SQL");
        assert_eq!(error_code(&error), "read_only");
        assert_eq!(error.to_string(), "running SQL: SQL would write");
    }

    #[test]
    fn client_source_code_takes_precedence_over_error_kind() {
        let error = CliError::from(ClientError::with_code(
            ErrorKind::Rpc,
            "query_budget_exceeded",
            "query exceeded deterministic SQLite work limit",
        ));
        assert_eq!(error_code(&error), "query_budget_exceeded");
        assert!(error_hint(&error).is_some());
    }

    #[test]
    fn client_error_details_survive_classification() {
        let tx_hash = "ab".repeat(32);
        let error = CliError::from(ClientError::with_code_and_details(
            ErrorKind::Timeout,
            "receipt_pending",
            "receipt pending",
            [
                ("tx_hash", Value::String(tx_hash.clone())),
                ("database", Value::String("oct://devnet/octABC".to_string())),
                ("ou", Value::String("200000".to_string())),
            ],
        ));
        let details = error_details(&error).unwrap();
        assert_eq!(details["tx_hash"], tx_hash);
        assert_eq!(
            details["next_command"],
            format!("octra-sqlite receipt {tx_hash} oct://devnet/octABC --json")
        );
        assert_eq!(details["ou"], "200000");
    }

    #[test]
    fn stable_error_vocabulary_and_fallbacks_remain_typed() {
        let untyped = with_fallback_code(CliError::msg("wallet path is required"), "wallet_error");
        assert_eq!(error_code(&untyped), "wallet_error");
        let typed = with_fallback_code(
            CliError::from(ClientError::with_kind(
                ErrorKind::Config,
                "config could not be read",
            )),
            "wallet_error",
        );
        assert_eq!(error_code(&typed), "config_error");

        let db_id_err = CliError::from(ClientError::with_code(
            ErrorKind::Authorization,
            "auth_db_id_mismatch",
            "db_id mismatch",
        ));
        assert_eq!(error_code(&db_id_err), "auth_db_id_mismatch");
        assert_eq!(error_next_action(&db_id_err), Some("inspect_status"));

        let poll_transport_err = CliError::from(
            ClientError::with_kind(ErrorKind::Transport, "connection reset")
                .with_detail("tx_hash", Value::String("abc123".to_string()))
                .with_detail("next", Value::String("check_receipt".to_string())),
        );
        assert_eq!(error_next_action(&poll_transport_err), Some("check_receipt"));
    }
}
