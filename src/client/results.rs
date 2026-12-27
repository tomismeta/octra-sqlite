use super::error::{Error, ErrorKind, Result};
#[cfg(any(feature = "cli", test))]
use super::wallet::address_from_public_key;
use crate::protocol::osr1::{DecodedTable, SqlValue};
use crate::protocol::submission_policy::{
    ReceiptCircleMatch, ReceiptDisposition, ReceiptDispositionInput, evaluate_receipt_disposition,
};
use serde_json::{Value, json};

/// Strict, explicit conversion from a borrowed [`SqlValue`] cell.
pub trait FromSql<'a>: Sized {
    /// Convert a borrowed [`SqlValue`] cell without implicit lossy coercions.
    fn from_sql(value: &'a SqlValue) -> Result<Self>;
}

impl<'a> FromSql<'a> for &'a SqlValue {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        Ok(value)
    }
}

impl<'a> FromSql<'a> for SqlValue {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        Ok(value.clone())
    }
}

impl<'a> FromSql<'a> for i64 {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        match value {
            SqlValue::Integer(n) => Ok(*n),
            other => Err(type_mismatch("INTEGER", other)),
        }
    }
}

impl<'a> FromSql<'a> for i32 {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        let n = i64::from_sql(value)?;
        i32::try_from(n)
            .map_err(|_| Error::with_kind(ErrorKind::Decode, format!("INTEGER {n} overflows i32")))
    }
}

impl<'a> FromSql<'a> for u64 {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        let n = i64::from_sql(value)?;
        u64::try_from(n).map_err(|_| {
            Error::with_kind(
                ErrorKind::Decode,
                format!("INTEGER {n} cannot be represented as u64"),
            )
        })
    }
}

impl<'a> FromSql<'a> for usize {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        let n = i64::from_sql(value)?;
        usize::try_from(n).map_err(|_| {
            Error::with_kind(
                ErrorKind::Decode,
                format!("INTEGER {n} cannot be represented as usize"),
            )
        })
    }
}

impl<'a> FromSql<'a> for f64 {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        match value {
            SqlValue::Real(v) => Ok(*v),
            other => Err(type_mismatch("REAL", other)),
        }
    }
}

impl<'a> FromSql<'a> for &'a str {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        match value {
            SqlValue::Text(text) => Ok(text.as_str()),
            other => Err(type_mismatch("TEXT", other)),
        }
    }
}

impl<'a> FromSql<'a> for String {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        <&str>::from_sql(value).map(str::to_string)
    }
}

impl<'a> FromSql<'a> for &'a [u8] {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        match value {
            SqlValue::Blob(bytes) => Ok(bytes.as_slice()),
            other => Err(type_mismatch("BLOB", other)),
        }
    }
}

impl<'a> FromSql<'a> for Vec<u8> {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        <&[u8]>::from_sql(value).map(<[u8]>::to_vec)
    }
}

impl<'a, T: FromSql<'a>> FromSql<'a> for Option<T> {
    fn from_sql(value: &'a SqlValue) -> Result<Self> {
        match value {
            SqlValue::Null => Ok(None),
            other => T::from_sql(other).map(Some),
        }
    }
}

fn type_mismatch(expected: &str, actual: &SqlValue) -> Error {
    let actual_name = match actual {
        SqlValue::Null => "NULL",
        SqlValue::Integer(_) => "INTEGER",
        SqlValue::Real(_) => "REAL",
        SqlValue::Text(_) => "TEXT",
        SqlValue::Blob(_) => "BLOB",
    };
    Error::with_kind(
        ErrorKind::Decode,
        format!("expected SQLite {expected} value, got {actual_name}"),
    )
}

/// Borrowed row inside a [`QueryResult`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [SqlValue],
}

impl<'a> Row<'a> {
    /// Return the column names for this row.
    pub fn columns(&self) -> &'a [String] {
        self.columns
    }

    /// Return all cells in column order.
    pub fn values(&self) -> &'a [SqlValue] {
        self.values
    }

    /// Return the number of columns in this row.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Return `true` when this row has no columns.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Borrow the raw [`SqlValue`] at zero-based column `index`.
    pub fn value(&self, index: usize) -> Option<&'a SqlValue> {
        self.values.get(index)
    }

    /// Borrow the raw [`SqlValue`] for a unique column `name`.
    ///
    /// Fails closed when the column is absent or duplicated; use [`Row::get`]
    /// or [`Row::value`] for positional access on duplicate column names.
    pub fn value_by_name(&self, name: &str) -> Result<&'a SqlValue> {
        let mut matched: Option<usize> = None;
        for (index, column) in self.columns.iter().enumerate() {
            if column == name {
                if matched.is_some() {
                    return Err(Error::with_kind(
                        ErrorKind::Decode,
                        format!(
                            "ambiguous column name '{name}'; use positional row.get(index) instead"
                        ),
                    ));
                }
                matched = Some(index);
            }
        }
        let index = matched.ok_or_else(|| {
            Error::with_kind(ErrorKind::Decode, format!("unknown column '{name}'"))
        })?;
        self.values.get(index).ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Decode,
                format!("column index {index} out of bounds"),
            )
        })
    }

    /// Decode the cell at zero-based column `index` using strict [`FromSql`] rules.
    pub fn get<T: FromSql<'a>>(&self, index: usize) -> Result<T> {
        let value = self.values.get(index).ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Decode,
                format!(
                    "column index {index} out of bounds for row with {} columns",
                    self.values.len()
                ),
            )
        })?;
        T::from_sql(value)
    }

    /// Decode the cell for a unique column `name` using strict [`FromSql`] rules.
    pub fn get_by_name<T: FromSql<'a>>(&self, name: &str) -> Result<T> {
        let value = self.value_by_name(name)?;
        T::from_sql(value)
    }
}

/// Result of read SQL with validated rectangular native SQLite values.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    columns: Vec<String>,
    rows: Vec<Vec<SqlValue>>,
}

impl QueryResult {
    /// Construct a validated [`QueryResult`] directly from a decoded OSR1 table.
    pub fn from_decoded_table(table: DecodedTable) -> Result<Self> {
        for row in &table.rows {
            if row.len() != table.columns.len() {
                return Err(Error::with_kind(
                    ErrorKind::Decode,
                    format!(
                        "query result row has {} cells but {} columns",
                        row.len(),
                        table.columns.len()
                    ),
                ));
            }
        }
        Ok(Self {
            columns: table.columns,
            rows: table.rows,
        })
    }

    /// Decode a canonical JSON query table envelope into validated native rows.
    pub fn from_value(value: Value) -> Result<Self> {
        let columns = value
            .get("columns")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::with_kind(ErrorKind::Decode, "query result missing columns"))?
            .iter()
            .map(|column| {
                column.as_str().map(str::to_string).ok_or_else(|| {
                    Error::with_kind(ErrorKind::Decode, "query result column must be a string")
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rows = value
            .get("rows")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::with_kind(ErrorKind::Decode, "query result missing rows"))?
            .iter()
            .map(|row| {
                let cells = row.as_array().ok_or_else(|| {
                    Error::with_kind(ErrorKind::Decode, "query result row must be an array")
                })?;
                cells
                    .iter()
                    .map(|cell| {
                        SqlValue::from_json_value(cell)
                            .map_err(|error| Error::with_kind(ErrorKind::Decode, error.to_string()))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;
        let row_count = match value.get("row_count").and_then(Value::as_u64) {
            Some(count) => usize::try_from(count).map_err(|_| {
                Error::with_kind(ErrorKind::Decode, "query result row_count exceeds usize")
            })?,
            None => rows.len(),
        };
        if row_count != rows.len() {
            return Err(Error::with_kind(
                ErrorKind::Decode,
                format!(
                    "query result row_count {row_count} does not match {} rows",
                    rows.len()
                ),
            ));
        }
        Self::from_decoded_table(DecodedTable { columns, rows })
    }

    /// Return the column names in query order.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Return the number of returned rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Return `true` when the query returned zero rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Borrow the row at zero-based `index`.
    pub fn row(&self, index: usize) -> Option<Row<'_>> {
        self.rows.get(index).map(|values| Row {
            columns: &self.columns,
            values,
        })
    }

    /// Iterate over borrowed [`Row`] views in query order.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = Row<'_>> + DoubleEndedIterator {
        self.rows.iter().map(|values| Row {
            columns: &self.columns,
            values,
        })
    }

    /// Render this query result into the canonical JSON table envelope.
    pub fn to_json_value(&self) -> Value {
        let rows = self
            .rows
            .iter()
            .map(|row| Value::Array(row.iter().map(SqlValue::to_json_value).collect()))
            .collect::<Vec<_>>();
        json!({
            "ok": true,
            "codec": "octra_sqlite_result_v1",
            "columns": self.columns,
            "rows": rows,
            "row_count": self.rows.len(),
        })
    }
}

/// Submitted Octra transaction returned by no-wait write paths.
#[derive(Debug, Clone, PartialEq)]
pub struct SubmittedTransaction {
    /// Target Circle ID.
    pub circle: String,
    /// Submitting wallet address.
    pub wallet: String,
    /// Verified transaction hash matching the locally computed transaction `body_hash`.
    pub tx_hash: String,
    /// Raw submit result.
    pub result: Value,
}

impl SubmittedTransaction {
    /// Decode a raw transaction-submission response.
    pub fn from_value(value: Value) -> Result<Self> {
        let circle = string_field(&value, "circle")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::with_kind(ErrorKind::Submission, "submitted transaction missing circle")
            })?;
        let wallet = string_field(&value, "wallet")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::with_kind(ErrorKind::Submission, "submitted transaction missing wallet")
            })?;
        let tx_hash = string_field(&value, "tx_hash")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::with_code(
                    ErrorKind::Submission,
                    "missing_tx_hash",
                    "submitted transaction missing tx_hash",
                )
            })?;
        let result = value.get("result").cloned().ok_or_else(|| {
            Error::with_kind(ErrorKind::Submission, "submitted transaction missing result")
        })?;
        Ok(Self {
            circle,
            wallet,
            tx_hash,
            result,
        })
    }
}

/// Result of a write that has been submitted and confirmed.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecuteResult {
    /// Submitted transaction metadata.
    pub submitted: SubmittedTransaction,
    /// Confirmed transaction receipt.
    pub receipt: Value,
}

impl ExecuteResult {
    /// Decode a confirmed execution response and fail if its receipt failed or targeted another Circle.
    pub fn from_value(value: Value) -> Result<Self> {
        let submitted = SubmittedTransaction::from_value(value.clone())?;
        let receipt = value
            .get("receipt")
            .cloned()
            .ok_or_else(|| Error::with_kind(ErrorKind::Receipt, "exec result missing receipt"))?;
        verify_receipt_for_circle(&receipt, &submitted.circle)?;
        Ok(Self { submitted, receipt })
    }

    /// Return the deterministic runtime effort reported by Octra, when present.
    pub fn effort(&self) -> Option<u64> {
        u64_field(&self.receipt, "effort")
    }
}

/// Circle-backed SQLite storage state and effective limits.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageInfo {
    /// Storage implementation used by the Circle program.
    pub storage: String,
    /// Stable-storage key containing the active database metadata.
    pub meta_key: String,
    /// Whether database metadata has been initialized.
    pub exists: bool,
    /// SQLite page size in bytes.
    pub page_size: u64,
    /// Current SQLite file size in bytes.
    pub file_bytes: u64,
    /// Current SQLite page count.
    pub page_count: u64,
    /// Active storage generation.
    pub generation: u64,
    /// Atomic commit protocol used by the page VFS.
    pub commit_protocol: String,
    /// Stored metadata format version.
    pub meta_version: u64,
    /// Last accepted owner-write sequence, when used by the deployed engine.
    pub owner_sequence: Option<u64>,
    /// Maximum pages that one execution may dirty.
    pub max_dirty_pages: u64,
    /// Maximum pages served by one `backup_chunk` call, when reported by the engine.
    pub max_backup_chunk_pages: Option<u64>,
    /// Maximum SQLite pages allowed by this engine.
    pub max_db_pages: u64,
    /// Maximum SQLite file size in bytes, when reported by the engine.
    pub max_db_file_bytes: Option<u64>,
    /// Circle stable-storage ceiling in bytes, when reported by the engine.
    pub stable_storage_limit_bytes: Option<u64>,
    /// Deterministic read-query SQLite step budget, when reported by the engine.
    pub query_vdbe_steps: Option<u64>,
    /// Deterministic write-execution SQLite step budget, when reported by the engine.
    pub exec_vdbe_steps: Option<u64>,
    raw: Value,
}

impl StorageInfo {
    /// Decode a raw `storage_info` response.
    pub fn from_value(value: Value) -> Result<Self> {
        Ok(Self {
            storage: required_string_field(&value, "storage")?,
            meta_key: required_string_field(&value, "meta_key")?,
            exists: value
                .get("exists")
                .and_then(Value::as_bool)
                .ok_or_else(|| decode_field_error("storage_info", "exists"))?,
            page_size: required_u64_field(&value, "page_size")?,
            file_bytes: required_u64_field(&value, "file_bytes")?,
            page_count: required_u64_field(&value, "page_count")?,
            generation: required_u64_field(&value, "generation")?,
            commit_protocol: required_string_field(&value, "commit_protocol")?,
            meta_version: required_u64_field(&value, "meta_version")?,
            owner_sequence: optional_u64_field(&value, "owner_sequence")?,
            max_dirty_pages: required_u64_field(&value, "max_dirty_pages")?,
            max_backup_chunk_pages: optional_u64_field(&value, "max_backup_chunk_pages")?,
            max_db_pages: required_u64_field(&value, "max_db_pages")?,
            max_db_file_bytes: optional_u64_field(&value, "max_db_file_bytes")?,
            stable_storage_limit_bytes: optional_u64_field(&value, "stable_storage_limit_bytes")?,
            query_vdbe_steps: optional_u64_field(&value, "query_vdbe_steps")?,
            exec_vdbe_steps: optional_u64_field(&value, "exec_vdbe_steps")?,
            raw: value,
        })
    }

    /// Return the original `storage_info` response.
    pub fn raw(&self) -> &Value {
        &self.raw
    }
}

/// Deployed Circle program metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramInfo {
    /// Circle program version when reported by Octra.
    pub version: Option<String>,
    /// Deployed personalized WASM SHA-256 when reported by Octra.
    pub code_hash: Option<String>,
    /// Deployed WASM byte length when reported by Octra.
    pub code_bytes: Option<u64>,
    raw: Value,
}

impl ProgramInfo {
    /// Decode a raw Circle program-info response.
    pub fn from_value(value: Value) -> Result<Self> {
        Ok(Self {
            version: string_field(&value, "version"),
            code_hash: string_field(&value, "code_hash"),
            code_bytes: value
                .get("code_bytes")
                .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok())),
            raw: value,
        })
    }

    /// Return the original program-info response.
    pub fn raw(&self) -> &Value {
        &self.raw
    }
}

/// Owner-write authorization metadata exposed by the Circle program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthInfo {
    /// Whether owner-write authorization is configured.
    pub configured: bool,
    /// Database identity bound into OSW1 owner-write intents.
    pub db_id: String,
    /// Owner public key accepted by the Circle program.
    pub owner_pubkey: Option<String>,
    /// Next owner-write sequence when the Circle reports it.
    pub owner_sequence: Option<u64>,
}

/// Extract the Circle address reported by a receipt payload.
pub(crate) fn receipt_circle(receipt: &Value) -> Option<&str> {
    receipt
        .get("contract")
        .or_else(|| receipt.get("circle"))
        .or_else(|| receipt.get("to_"))
        .or_else(|| receipt.get("to"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Verify that a receipt identifies and matches `expected_circle`.
pub(crate) fn verify_receipt_circle(receipt: &Value, expected_circle: &str) -> Result<()> {
    let Some(actual_circle) = receipt_circle(receipt) else {
        return Err(Error::with_code_and_details(
            ErrorKind::Receipt,
            "receipt_target_mismatch",
            format!(
                "receipt does not identify its Circle; refusing to confirm against {expected_circle}"
            ),
            [
                ("circle", Value::String(expected_circle.to_string())),
                ("next", Value::String("inspect_status".to_string())),
            ],
        ));
    };
    if actual_circle != expected_circle {
        return Err(Error::with_code_and_details(
            ErrorKind::Receipt,
            "receipt_target_mismatch",
            format!(
                "receipt Circle {actual_circle} does not match selected database Circle {expected_circle}"
            ),
            [
                ("circle", Value::String(expected_circle.to_string())),
                ("receipt_circle", Value::String(actual_circle.to_string())),
                ("next", Value::String("inspect_status".to_string())),
            ],
        ));
    }
    Ok(())
}

/// Canonical receipt disposition decoder: verifies Circle identity AND execution success.
pub(crate) fn verify_receipt_for_circle(receipt: &Value, expected_circle: &str) -> Result<()> {
    let circle_match = match receipt_circle(receipt) {
        None => ReceiptCircleMatch::Missing,
        Some(actual) if actual == expected_circle => ReceiptCircleMatch::Matched,
        Some(_) => ReceiptCircleMatch::Mismatch,
    };
    let has_sql_error_topic = has_event_topic(receipt, "octra.sqlite.error");
    let input = ReceiptDispositionInput {
        circle: circle_match,
        success_true: receipt.get("success").and_then(Value::as_bool) == Some(true),
        has_receipt_error: receipt.get("error").is_some_and(|error| !error.is_null()),
        has_sqlite_error_event: has_sql_error_topic,
    };
    match evaluate_receipt_disposition(input) {
        ReceiptDisposition::Confirmed => Ok(()),
        ReceiptDisposition::TargetMismatch => verify_receipt_circle(receipt, expected_circle),
        ReceiptDisposition::ExecutionFailed => ensure_receipt_success(receipt),
    }
}

/// Derive the Octra address for an OSW1 `owner_pubkey` and verify it matches `circle_owner` when both exist.
#[cfg(any(feature = "cli", test))]
pub(crate) fn verify_owner_authority(
    circle_owner: Option<&str>,
    auth: &AuthInfo,
) -> Result<Option<String>> {
    if !auth.configured {
        return Ok(None);
    }
    let Some(owner_pubkey_hex) = auth.owner_pubkey.as_deref() else {
        return Ok(None);
    };
    let bytes = hex::decode(owner_pubkey_hex).map_err(|error| {
        Error::with_kind(
            ErrorKind::Decode,
            format!("decoding auth_info owner_pubkey hex: {error}"),
        )
    })?;
    let pubkey: [u8; 32] = bytes.try_into().map_err(|_| {
        Error::with_kind(ErrorKind::Decode, "auth_info owner_pubkey must be 32 bytes")
    })?;
    let osw1_owner_address = address_from_public_key(&pubkey);
    if let Some(circle_owner) = circle_owner
        && circle_owner != osw1_owner_address
    {
        return Err(Error::with_code_and_details(
            ErrorKind::Authorization,
            "owner_authority_mismatch",
            format!(
                "Circle owner {circle_owner} does not match OSW1 write-owner address {osw1_owner_address}"
            ),
            [
                ("circle_owner", Value::String(circle_owner.to_string())),
                (
                    "osw1_owner_address",
                    Value::String(osw1_owner_address.clone()),
                ),
                ("next", Value::String("inspect_status".to_string())),
            ],
        ));
    }
    Ok(Some(osw1_owner_address))
}

pub(crate) fn ensure_receipt_success(receipt: &Value) -> Result<()> {
    let has_sql_error_topic = has_event_topic(receipt, "octra.sqlite.error");
    let sql_error = event_values(receipt, "octra.sqlite.error");
    let failed = receipt.get("success").and_then(Value::as_bool) != Some(true)
        || receipt.get("error").is_some_and(|error| !error.is_null())
        || has_sql_error_topic;
    if failed {
        let detail = sql_error
            .as_deref()
            .map(format_sql_error_event)
            .unwrap_or_else(|| {
                if has_sql_error_topic {
                    "malformed octra.sqlite.error event".to_string()
                } else {
                    receipt_error_text(receipt)
                }
            });
        let message = format!("SQL execution failed: {detail}");
        return match sql_error.as_deref().and_then(sql_error_code) {
            Some(code) => Err(Error::with_code(ErrorKind::Receipt, code, message)),
            None if has_sql_error_topic => {
                Err(Error::with_code(ErrorKind::Receipt, "sqlite_exec_failed", message))
            }
            None => Err(Error::with_kind(ErrorKind::Receipt, message)),
        };
    }
    Ok(())
}

fn has_event_topic(receipt: &Value, topic: &str) -> bool {
    receipt
        .get("events")
        .and_then(Value::as_array)
        .is_some_and(|events| {
            events
                .iter()
                .any(|event| event.get("event").and_then(Value::as_str) == Some(topic))
        })
}

fn event_values(receipt: &Value, topic: &str) -> Option<String> {
    receipt
        .get("events")?
        .as_array()?
        .iter()
        .find(|event| event.get("event").and_then(Value::as_str) == Some(topic))
        .and_then(|event| event.get("values"))
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(value_to_event_text)
                .collect::<Vec<_>>()
                .join(", ")
        })
}

fn receipt_error_text(receipt: &Value) -> String {
    receipt
        .get("error")
        .filter(|error| !error.is_null())
        .map(value_to_compact_text)
        .unwrap_or_else(|| value_to_compact_text(receipt))
}

fn value_to_compact_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

fn value_to_event_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value_to_compact_text(value))
}

fn format_sql_error_event(error: &str) -> String {
    match error.split_once(':') {
        Some((code, detail)) if !detail.is_empty() => {
            format!("database error ({code}): {detail}")
        }
        _ => error.to_string(),
    }
}

fn sql_error_code(error: &str) -> Option<&str> {
    let code = error.split_once(':').map(|(code, _)| code).unwrap_or(error);
    (!code.is_empty()).then_some(code)
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value
        .get(key)
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
}

fn required_u64_field(value: &Value, key: &str) -> Result<u64> {
    u64_field(value, key).ok_or_else(|| decode_field_error("storage_info", key))
}

fn optional_u64_field(value: &Value, key: &str) -> Result<Option<u64>> {
    match value.get(key) {
        None => Ok(None),
        Some(_) => u64_field(value, key)
            .map(Some)
            .ok_or_else(|| decode_field_error("storage_info", key)),
    }
}

fn required_string_field(value: &Value, key: &str) -> Result<String> {
    string_field(value, key).ok_or_else(|| decode_field_error("storage_info", key))
}

fn decode_field_error(subject: &str, key: &str) -> Error {
    Error::with_kind(
        ErrorKind::Decode,
        format!("{subject} missing or invalid {key}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn query_result_validates_rectangular_rows() {
        let error = QueryResult::from_value(json!({
            "columns": ["a", "b"],
            "rows": [[1]],
            "row_count": 1,
        }))
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Decode);
    }

    #[test]
    fn native_row_access_enforces_strict_types_and_duplicate_column_ambiguity() {
        let table = DecodedTable {
            columns: vec![
                "id".to_string(),
                "name".to_string(),
                "score".to_string(),
                "raw".to_string(),
                "note".to_string(),
                "id".to_string(),
            ],
            rows: vec![vec![
                SqlValue::Integer(-7),
                SqlValue::Text("Ada".to_string()),
                SqlValue::Real(3.5),
                SqlValue::Blob(vec![0x00, 0x41]),
                SqlValue::Null,
                SqlValue::Integer(99),
            ]],
        };
        let result = QueryResult::from_decoded_table(table).unwrap();
        assert_eq!(result.len(), 1);
        assert!(!result.is_empty());
        assert_eq!(result.columns().len(), 6);

        let row = result.row(0).unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), -7);
        assert_eq!(row.get::<i64>(5).unwrap(), 99);
        assert_eq!(row.get_by_name::<&str>("name").unwrap(), "Ada");
        assert_eq!(row.get_by_name::<f64>("score").unwrap(), 3.5);
        assert_eq!(row.get_by_name::<&[u8]>("raw").unwrap(), &[0x00, 0x41]);
        assert_eq!(row.get_by_name::<Option<&str>>("note").unwrap(), None);
        assert_eq!(row.get_by_name::<Option<&str>>("name").unwrap(), Some("Ada"));

        // Duplicate column name fails closed on named access; positional works.
        assert_eq!(
            row.get_by_name::<i64>("id").unwrap_err().kind(),
            ErrorKind::Decode
        );
        // Overflow and cross-type coercions fail closed.
        assert_eq!(row.get::<u64>(0).unwrap_err().kind(), ErrorKind::Decode);
        assert_eq!(
            row.get_by_name::<i64>("name").unwrap_err().kind(),
            ErrorKind::Decode
        );
        assert_eq!(
            row.get_by_name::<&str>("raw").unwrap_err().kind(),
            ErrorKind::Decode
        );
    }

    #[test]
    fn receipt_success_with_sql_error_event_is_failed_execution() {
        let receipt = json!({
            "success": true,
            "error": null,
            "events": [{
                "event": "octra.sqlite.error",
                "values": ["sqlite_exec_failed:no such table: correction"]
            }]
        });
        let error = ensure_receipt_success(&receipt).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Receipt);
        assert!(
            error
                .to_string()
                .contains("database error (sqlite_exec_failed): no such table: correction")
        );

        // Malformed octra.sqlite.error event (missing or non-array values) must still fail closed.
        for malformed in [
            json!({"contract":"octABC","success":true,"events":[{"event":"octra.sqlite.error"}]}),
            json!({"contract":"octABC","success":true,"events":[{"event":"octra.sqlite.error","values":"bad"}]}),
            json!({"contract":"octABC","success":true,"events":[{"event":"octra.sqlite.error","values":null}]}),
        ] {
            let err = verify_receipt_for_circle(&malformed, "octABC").unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Receipt);
            assert_eq!(err.code(), Some("sqlite_exec_failed"));
        }
    }

    #[test]
    fn receipt_without_explicit_success_fails_closed() {
        let error = ensure_receipt_success(&json!({"events": []})).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Receipt);
    }

    #[test]
    fn execute_result_exposes_numeric_or_string_effort() {
        let result = |effort| {
            ExecuteResult::from_value(json!({
                "circle": "octABC",
                "wallet": "octOwner",
                "tx_hash": "abc",
                "result": {"tx_hash": "abc"},
                "receipt": {"contract": "octABC", "success": true, "effort": effort},
            }))
            .unwrap()
        };
        assert_eq!(result(json!(227)).effort(), Some(227));
        assert_eq!(result(json!("17117")).effort(), Some(17_117));
    }

    #[test]
    fn verify_receipt_for_circle_fails_closed_on_missing_or_mismatched_circle() {
        assert!(
            verify_receipt_for_circle(&json!({"contract": "octABC", "success": true}), "octABC")
                .is_ok()
        );
        let missing = verify_receipt_for_circle(&json!({"success": true}), "octABC").unwrap_err();
        assert_eq!(missing.code(), Some("receipt_target_mismatch"));
        let mismatch =
            verify_receipt_for_circle(&json!({"contract": "octOTHER", "success": true}), "octABC")
                .unwrap_err();
        assert_eq!(mismatch.code(), Some("receipt_target_mismatch"));
    }

    #[test]
    fn verify_owner_authority_detects_circle_owner_vs_osw1_divergence() {
        let key = crate::client::wallet::SecretKey::from_bytes([7u8; 32]);
        let matching_addr = key.address().to_string();
        let auth = AuthInfo {
            configured: true,
            db_id: "11".repeat(32),
            owner_pubkey: Some(hex::encode(key.public_key_bytes())),
            owner_sequence: Some(1),
        };
        assert_eq!(
            verify_owner_authority(Some(&matching_addr), &auth).unwrap(),
            Some(matching_addr.clone())
        );
        let err = verify_owner_authority(Some("octDifferentOwner"), &auth).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Authorization);
        assert_eq!(err.code(), Some("owner_authority_mismatch"));
    }

    #[test]
    fn storage_info_accepts_historical_shape_without_new_limits() {
        let info = StorageInfo::from_value(json!({
            "storage": "circle_key_value_page_vfs",
            "meta_key": "octra.sqlite.vfs.v1.meta",
            "exists": false,
            "page_size": 4096,
            "file_bytes": 0,
            "page_count": 0,
            "generation": 0,
            "commit_protocol": "generation_manifest_v4",
            "meta_version": 4,
            "max_dirty_pages": 1024,
            "max_db_pages": 8192,
        }))
        .unwrap();
        assert_eq!(info.max_db_file_bytes, None);
        assert_eq!(info.stable_storage_limit_bytes, None);
        assert_eq!(info.query_vdbe_steps, None);
        assert_eq!(info.exec_vdbe_steps, None);
        assert_eq!(info.owner_sequence, None);
    }

    #[test]
    fn storage_info_rejects_missing_stable_fields() {
        let error = StorageInfo::from_value(json!({})).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Decode);
        assert!(error.to_string().contains("storage"));
    }

    #[test]
    fn storage_info_rejects_malformed_optional_fields() {
        let error = StorageInfo::from_value(json!({
            "storage": "circle_key_value_page_vfs",
            "meta_key": "octra.sqlite.vfs.v1.meta",
            "exists": false,
            "page_size": 4096,
            "file_bytes": 0,
            "page_count": 0,
            "generation": 0,
            "commit_protocol": "generation_manifest_v4",
            "meta_version": 4,
            "owner_sequence": 0,
            "max_dirty_pages": 1024,
            "max_db_pages": 8192,
            "max_db_file_bytes": "invalid",
        }))
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Decode);
        assert!(error.to_string().contains("max_db_file_bytes"));
    }
}
