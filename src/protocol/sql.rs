//! Small SQL literal formatters for Octra SQLite SQL-text queries and writes.
//!
//! The Circle contract accepts SQL text rather than wire bind parameters. Use
//! [`text_literal`] and [`blob_literal`] when embedding untrusted text or bytes
//! inside a SQL statement instead of hand-rolling string escaping.

use super::error::{Error, Result};

/// Format a UTF-8 string as a SQLite single-quoted `TEXT` literal.
///
/// Rejects embedded NUL (`\0`) bytes because SQLite C APIs and the Circle
/// contract reject NUL-containing SQL text rather than silently truncating it.
pub fn text_literal(value: &str) -> Result<String> {
    if value.as_bytes().contains(&0) {
        return Err(Error::new("SQL text literal must not contain NUL bytes"));
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Format arbitrary bytes as a SQLite hex `BLOB` literal (`X'...'`).
pub fn blob_literal(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2 + 3);
    out.push_str("X'");
    out.push_str(&hex::encode(bytes));
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_literal_escapes_single_quotes_and_preserves_utf8() {
        assert_eq!(text_literal("").unwrap(), "''");
        assert_eq!(text_literal("O'Reilly").unwrap(), "'O''Reilly'");
        assert_eq!(text_literal("héllo ✓").unwrap(), "'héllo ✓'");
        assert_eq!(text_literal("a''b").unwrap(), "'a''''b'");
    }

    #[test]
    fn text_literal_rejects_embedded_nul() {
        assert!(text_literal("abc\0def").is_err());
    }

    #[test]
    fn blob_literal_encodes_arbitrary_bytes_including_nul() {
        assert_eq!(blob_literal(&[]), "X''");
        assert_eq!(blob_literal(&[0x00, 0x41, 0xff]), "X'0041ff'");
    }
}
