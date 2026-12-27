//! OSR1 typed SQLite result decoding.

use super::error::{Error, Result};
use base64::{Engine as _, engine::general_purpose};
use serde_json::{Value, json};

/// Prefix identifying an OSR1 typed-result payload.
pub const TYPED_PREFIX: &str = "OSR1:";
const MAX_ENVELOPE_BYTES: usize = 65_526;
const MAX_ENCODED_PAYLOAD_BYTES: usize = MAX_ENVELOPE_BYTES - TYPED_PREFIX.len();
const MAX_DECODED_PAYLOAD_BYTES: usize = (MAX_ENCODED_PAYLOAD_BYTES / 4) * 3;
const MAX_COLUMNS: usize = 128;
const MAX_ROWS: usize = 512;

/// Native SQLite cell value decoded from an OSR1 typed result.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    /// SQL `NULL`.
    Null,
    /// Signed 64-bit SQLite `INTEGER`.
    Integer(i64),
    /// Finite IEEE-754 SQLite `REAL`.
    Real(f64),
    /// Valid UTF-8 SQLite `TEXT`.
    Text(String),
    /// Raw SQLite `BLOB` bytes.
    Blob(Vec<u8>),
}

impl SqlValue {
    /// Return `true` when this value is SQL `NULL`.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Return the underlying `i64` when this value is [`SqlValue::Integer`].
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// Return the underlying `f64` when this value is [`SqlValue::Real`].
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Real(value) => Some(*value),
            _ => None,
        }
    }

    /// Borrow the underlying UTF-8 string when this value is [`SqlValue::Text`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value.as_str()),
            _ => None,
        }
    }

    /// Borrow the underlying raw bytes when this value is [`SqlValue::Blob`].
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Blob(value) => Some(value.as_slice()),
            _ => None,
        }
    }

    /// Render this cell into the canonical CLI/JSON representation.
    pub fn to_json_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Number((*value).into()),
            Self::Real(value) => serde_json::Number::from_f64(*value)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            Self::Text(value) => Value::String(value.clone()),
            Self::Blob(bytes) => json!({
                "type": "blob",
                "base64": general_purpose::STANDARD.encode(bytes),
            }),
        }
    }

    /// Decode a canonical JSON cell representation into a native [`SqlValue`].
    pub fn from_json_value(value: &Value) -> Result<Self> {
        match value {
            Value::Null => Ok(Self::Null),
            Value::Number(number) => {
                if let Some(integer) = number.as_i64() {
                    Ok(Self::Integer(integer))
                } else if number.is_u64() {
                    Err(Error::new(
                        "typed result integer exceeds signed 64-bit SQLite INTEGER range",
                    ))
                } else if let Some(real) = number.as_f64() {
                    if !real.is_finite() {
                        return Err(Error::new("typed result REAL must be finite"));
                    }
                    Ok(Self::Real(real))
                } else {
                    Err(Error::new("typed result number is out of SQLite range"))
                }
            }
            Value::String(text) => Ok(Self::Text(text.clone())),
            Value::Object(object)
                if object.get("type").and_then(Value::as_str) == Some("blob") =>
            {
                let encoded = object
                    .get("base64")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::new("typed result blob missing base64 field"))?;
                let bytes = general_purpose::STANDARD.decode(encoded)?;
                Ok(Self::Blob(bytes))
            }
            _ => Err(Error::new("unsupported JSON cell value in query result")),
        }
    }
}

/// Decoded OSR1 table with native [`SqlValue`] cells.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedTable {
    /// Column names in query order.
    pub columns: Vec<String>,
    /// Rectangular rows of native SQLite values.
    pub rows: Vec<Vec<SqlValue>>,
}

impl DecodedTable {
    /// Convert this native table into the canonical JSON table envelope.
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

/// Decode and validate a base64 OSR1 result directly into native [`SqlValue`] cells.
pub fn decode_typed_table(encoded: &str) -> Result<DecodedTable> {
    if encoded.len() > MAX_ENCODED_PAYLOAD_BYTES {
        return Err(Error::new("typed result exceeds maximum payload size"));
    }
    let raw = general_purpose::STANDARD.decode(encoded)?;
    if raw.len() > MAX_DECODED_PAYLOAD_BYTES {
        return Err(Error::new("typed result exceeds maximum payload size"));
    }
    if raw.len() < 12 || &raw[..4] != b"OSR1" {
        return Err(Error::new("bad typed result magic"));
    }
    let mut offset = 4usize;
    let col_count = read_u32(&raw, &mut offset)? as usize;
    let row_count = read_u32(&raw, &mut offset)? as usize;
    if col_count > MAX_COLUMNS {
        return Err(Error::new("typed result exceeds maximum column count"));
    }
    if row_count > MAX_ROWS {
        return Err(Error::new("typed result exceeds maximum row count"));
    }
    let cell_count = row_count
        .checked_mul(col_count)
        .ok_or_else(|| Error::new("typed result cell count overflow"))?;
    if cell_count > raw.len().saturating_sub(offset) {
        return Err(Error::new("typed result cell count exceeds payload"));
    }
    let mut columns = Vec::new();
    columns
        .try_reserve_exact(col_count)
        .map_err(|_| Error::new("typed result column allocation failed"))?;
    for _ in 0..col_count {
        let bytes = read_bytes(&raw, &mut offset)?;
        columns.push(
            String::from_utf8(bytes.to_vec())
                .map_err(|_| Error::new("typed result column name is not valid UTF-8"))?,
        );
    }
    let mut rows = Vec::new();
    rows.try_reserve_exact(row_count)
        .map_err(|_| Error::new("typed result row allocation failed"))?;
    for _ in 0..row_count {
        let mut row = Vec::new();
        row.try_reserve_exact(col_count)
            .map_err(|_| Error::new("typed result cell allocation failed"))?;
        for _ in 0..col_count {
            row.push(read_cell(&raw, &mut offset)?);
        }
        rows.push(row);
    }
    if offset != raw.len() {
        return Err(Error::new("typed result has trailing bytes"));
    }
    Ok(DecodedTable { columns, rows })
}

/// Decode and validate a base64 OSR1 result into its canonical JSON table envelope.
pub fn decode_typed_result(encoded: &str) -> Result<Value> {
    Ok(decode_typed_table(encoded)?.to_json_value())
}

fn read_u32(raw: &[u8], offset: &mut usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| Error::new("typed result offset overflow"))?;
    if end > raw.len() {
        return Err(Error::new("truncated u32"));
    }
    let value = u32::from_be_bytes(raw[*offset..end].try_into().unwrap());
    *offset = end;
    Ok(value)
}

fn read_u64(raw: &[u8], offset: &mut usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| Error::new("typed result offset overflow"))?;
    if end > raw.len() {
        return Err(Error::new("truncated u64"));
    }
    let value = u64::from_be_bytes(raw[*offset..end].try_into().unwrap());
    *offset = end;
    Ok(value)
}

fn read_bytes<'a>(raw: &'a [u8], offset: &mut usize) -> Result<&'a [u8]> {
    let len = read_u32(raw, offset)? as usize;
    let end = offset
        .checked_add(len)
        .ok_or_else(|| Error::new("typed result offset overflow"))?;
    if end > raw.len() {
        return Err(Error::new("truncated bytes"));
    }
    let bytes = &raw[*offset..end];
    *offset = end;
    Ok(bytes)
}

fn read_cell(raw: &[u8], offset: &mut usize) -> Result<SqlValue> {
    if *offset >= raw.len() {
        return Err(Error::new("truncated cell"));
    }
    let tag = raw[*offset];
    *offset += 1;
    match tag {
        0 => Ok(SqlValue::Null),
        1 => Ok(SqlValue::Integer(read_u64(raw, offset)? as i64)),
        2 => {
            let bits = read_u64(raw, offset)?;
            let value = f64::from_bits(bits);
            if !value.is_finite() {
                return Err(Error::new("typed result REAL must be finite"));
            }
            Ok(SqlValue::Real(value))
        }
        3 => Ok(SqlValue::Text(
            String::from_utf8(read_bytes(raw, offset)?.to_vec())
                .map_err(|_| Error::new("typed result TEXT is not valid UTF-8"))?,
        )),
        4 => Ok(SqlValue::Blob(read_bytes(raw, offset)?.to_vec())),
        _ => Err(Error::new(format!("unknown typed result cell tag {tag}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_typed_result_cells() {
        let vector: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/osr1/basic.json")).unwrap();
        let encoded = vector["payload_b64"].as_str().unwrap();

        let table = decode_typed_table(encoded).unwrap();
        assert_eq!(table.columns, vec!["nil", "integer", "real", "text", "blob"]);
        assert_eq!(
            table.rows,
            vec![vec![
                SqlValue::Null,
                SqlValue::Integer(-7),
                SqlValue::Real(1000.0),
                SqlValue::Text("Ada".to_string()),
                SqlValue::Blob(b"AB".to_vec()),
            ]]
        );

        let decoded = decode_typed_result(encoded).unwrap();
        assert_eq!(decoded, vector["expected"]);
        assert_eq!(decoded["columns"][1], "integer");
        assert_eq!(decoded["rows"][0][0], Value::Null);
        assert_eq!(decoded["rows"][0][1], -7);
        assert_eq!(decoded["rows"][0][2], 1000.0);
        assert_eq!(decoded["rows"][0][3], "Ada");
        assert_eq!(decoded["rows"][0][4]["base64"], "QUI=");

        // Unsigned JSON integers above i64::MAX must fail closed rather than losing precision to REAL.
        assert!(SqlValue::from_json_value(&json!(u64::MAX)).is_err());
        assert_eq!(
            SqlValue::from_json_value(&json!(i64::MAX)).unwrap(),
            SqlValue::Integer(i64::MAX)
        );
    }

    fn encode(raw: &[u8]) -> String {
        general_purpose::STANDARD.encode(raw)
    }

    #[test]
    fn rejects_counts_before_allocating() {
        let mut raw = b"OSR1".to_vec();
        raw.extend_from_slice(&u32::MAX.to_be_bytes());
        raw.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_typed_result(&encode(&raw)).is_err());
    }

    #[test]
    fn rejects_invalid_utf8() {
        let mut raw = b"OSR1".to_vec();
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.push(0xff);
        assert!(decode_typed_result(&encode(&raw)).is_err());
    }

    #[test]
    fn rejects_non_finite_reals() {
        let mut raw = b"OSR1".to_vec();
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.push(b'x');
        raw.push(2);
        raw.extend_from_slice(&f64::NAN.to_bits().to_be_bytes());
        assert!(decode_typed_result(&encode(&raw)).is_err());
    }

    #[test]
    fn rejects_oversized_payloads_before_decoding() {
        let encoded = "A".repeat(MAX_ENCODED_PAYLOAD_BYTES + 1);
        assert!(decode_typed_result(&encoded).is_err());
    }
}
