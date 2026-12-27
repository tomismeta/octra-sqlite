use super::error::{CliResult, ResultExt};
use crate::client::{QueryResult, SqlValue, ensure_receipt_success};
use base64::{Engine as _, engine::general_purpose};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Table,
    List,
    Json,
    Line,
    Csv,
}

impl OutputMode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            OutputMode::Table => "table",
            OutputMode::List => "list",
            OutputMode::Json => "json",
            OutputMode::Line => "line",
            OutputMode::Csv => "csv",
        }
    }
}

pub(crate) fn format_field(label: &str, detail: impl AsRef<str>) -> String {
    format!("{label}: {}\n", detail.as_ref())
}

pub(crate) fn format_status_line(status: &str, label: &str, detail: impl AsRef<str>) -> String {
    format!("{status} {label}: {}\n", detail.as_ref())
}

/// Authoritative single receipt verdict shared by human and JSON renderers.
pub(crate) fn receipt_success_status(receipt: &Value) -> Option<bool> {
    Some(ensure_receipt_success(receipt).is_ok())
}

pub(crate) fn print_exec_result(result: &Value) -> CliResult<()> {
    print!("{}", format_exec_result(result));
    Ok(())
}

pub(crate) fn format_exec_result(result: &Value) -> String {
    let mut out = String::new();
    let receipt = result.get("receipt");
    let success = receipt.and_then(receipt_success_status);
    let submitted_status = result
        .pointer("/result/status")
        .and_then(Value::as_str)
        .unwrap_or("submitted");
    let write_status = match success {
        Some(true) => "confirmed",
        Some(false) => "rejected",
        None => submitted_status,
    };
    out.push_str(&format_field("write", write_status));
    if let Some(circle) = result.get("circle").and_then(Value::as_str).or_else(|| {
        receipt
            .and_then(|r| r.get("contract"))
            .and_then(Value::as_str)
    }) {
        out.push_str(&format_field("circle", circle));
    }
    if let Some(url) = result.get("circle_url").and_then(Value::as_str) {
        out.push_str(&format_field("circle_url", url));
    }
    if let Some(wallet) = result.get("wallet").and_then(Value::as_str) {
        out.push_str(&format_field("wallet", wallet));
    }
    if let Some(hash) = result.get("tx_hash").and_then(Value::as_str) {
        out.push_str(&format_field("tx", hash));
    }
    if let Some(nonce) = result.get("nonce") {
        out.push_str(&format_field("nonce", value_to_string(nonce)));
    }
    if let Some(ou) = result.get("ou") {
        out.push_str(&format_field("ou", value_to_string(ou)));
    }
    if let Some(url) = result.get("tx_url").and_then(Value::as_str) {
        out.push_str(&format_field("tx_url", url));
    }
    if let Some(receipt) = receipt {
        let receipt_verdict = match receipt_success_status(receipt) {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        };
        out.push_str(&format_field("receipt", receipt_verdict));
        if let Some(error) = receipt.get("error").filter(|v| !v.is_null()) {
            out.push_str(&format_field("error", value_to_string(error)));
        }
        if let Some(auth) = event_values(receipt, "octra.sqlite.auth") {
            out.push_str(&format_field("auth", auth));
        }
        if let Some(sql_error) = event_values(receipt, "octra.sqlite.error") {
            out.push_str(&format_field("sql_error", sql_error));
        }
        if let Some(sql) = event_values(receipt, "octra.sqlite.exec") {
            out.push_str(&format_field("sql", sql));
        }
    }
    out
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
                .map(value_to_string)
                .collect::<Vec<_>>()
                .join(", ")
        })
}

pub(crate) fn print_json(value: &Value) -> CliResult<()> {
    print!("{}", format_json(value)?);
    Ok(())
}

pub(crate) fn format_json(value: &Value) -> CliResult<String> {
    Ok(format!("{}\n", serde_json::to_string_pretty(value)?))
}

pub(crate) fn write_text(output: Option<&Path>, text: &str) -> CliResult<()> {
    if let Some(path) = output {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let mut file = options
            .open(path)
            .with_context(|| format!("writing {}", path.display()))?;
        file.write_all(text.as_bytes())?;
    } else {
        print!("{text}");
    }
    Ok(())
}

/// Render a borrowed [`QueryResult`] directly without converting rows through `serde_json::Value`.
pub(crate) fn format_query_result(
    result: &QueryResult,
    mode: OutputMode,
    headers: bool,
) -> CliResult<String> {
    if mode == OutputMode::Json {
        return format_json(&result.to_json_value());
    }
    let columns = result.columns();
    let rows: Vec<Vec<String>> = result
        .rows()
        .map(|row| row.values().iter().map(sql_value_to_string).collect())
        .collect();
    Ok(format_rows(columns, &rows, mode, headers))
}

pub(crate) fn print_query_result(
    result: &QueryResult,
    mode: OutputMode,
    headers: bool,
) -> CliResult<()> {
    print!("{}", format_query_result(result, mode, headers)?);
    Ok(())
}

fn format_rows(columns: &[String], rows: &[Vec<String>], mode: OutputMode, headers: bool) -> String {
    match mode {
        OutputMode::Table => format_table(columns, rows, headers),
        OutputMode::List => {
            let mut out = String::new();
            if headers {
                out.push_str(&columns.join("|"));
                out.push('\n');
            }
            for row in rows {
                out.push_str(&row.join("|"));
                out.push('\n');
            }
            out
        }
        OutputMode::Line => {
            let mut out = String::new();
            for row in rows {
                for (idx, value) in row.iter().enumerate() {
                    let name = columns.get(idx).map(String::as_str).unwrap_or("");
                    out.push_str(&format!("{name} = {value}\n"));
                }
                out.push('\n');
            }
            out
        }
        OutputMode::Csv => format_csv(columns, rows, headers),
        OutputMode::Json => String::new(),
    }
}

fn format_table(columns: &[String], rows: &[Vec<String>], headers: bool) -> String {
    let mut widths: Vec<usize> = columns.iter().map(String::len).collect();
    for row in rows {
        for (idx, value) in row.iter().enumerate() {
            if idx >= widths.len() {
                widths.push(0);
            }
            widths[idx] = widths[idx].max(value.len());
        }
    }
    if widths.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    push_border(&mut out, &widths);
    if headers {
        push_row(&mut out, columns, &widths);
        push_border(&mut out, &widths);
    }
    for row in rows {
        push_row(&mut out, row, &widths);
    }
    push_border(&mut out, &widths);
    out
}

fn push_border(out: &mut String, widths: &[usize]) {
    out.push('+');
    for width in widths {
        for _ in 0..(*width + 2) {
            out.push('-');
        }
        out.push('+');
    }
    out.push('\n');
}

fn push_row(out: &mut String, values: &[String], widths: &[usize]) {
    out.push('|');
    for (idx, width) in widths.iter().enumerate() {
        let value = values.get(idx).map(String::as_str).unwrap_or("");
        out.push(' ');
        out.push_str(&format!("{value:<width$}", width = *width));
        out.push_str(" |");
    }
    out.push('\n');
}

fn format_csv(columns: &[String], rows: &[Vec<String>], headers: bool) -> String {
    let mut out = String::new();
    if headers {
        push_csv_row(&mut out, columns);
    }
    for row in rows {
        push_csv_row(&mut out, row);
    }
    out
}

fn push_csv_row(out: &mut String, values: &[String]) {
    for (idx, value) in values.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        if value.contains([',', '"', '\n', '\r']) {
            out.push('"');
            out.push_str(&value.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(value);
        }
    }
    out.push('\n');
}

pub(crate) fn sql_value_to_string(value: &SqlValue) -> String {
    match value {
        SqlValue::Null => String::new(),
        SqlValue::Integer(n) => n.to_string(),
        SqlValue::Real(v) => v.to_string(),
        SqlValue::Text(s) => s.clone(),
        SqlValue::Blob(bytes) => format!("<blob:{}>", general_purpose::STANDARD.encode(bytes)),
    }
}

pub(crate) fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("blob") => {
            format!(
                "<blob:{}>",
                map.get("base64").and_then(Value::as_str).unwrap_or("")
            )
        }
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::osr1::DecodedTable;
    use serde_json::json;

    #[test]
    fn exec_result_uses_canonical_receipt_verdict_including_malformed_error_events() {
        let confirmed = json!({
            "circle": "octCircle",
            "tx_hash": "abc123",
            "receipt": {
                "contract": "octCircle",
                "success": true,
                "events": [{"event": "octra.sqlite.exec", "values": ["sql_fnv1a64:feedface"]}]
            }
        });
        assert!(format_exec_result(&confirmed).contains("write: confirmed"));

        let malformed_sql_err = json!({
            "circle": "octCircle",
            "tx_hash": "bad123",
            "receipt": {
                "contract": "octCircle",
                "success": true,
                "events": [{"event": "octra.sqlite.error"}]
            }
        });
        assert!(format_exec_result(&malformed_sql_err).contains("write: rejected"));
    }

    #[test]
    fn direct_query_result_renders_table_list_csv_and_line() {
        let qr = QueryResult::from_decoded_table(DecodedTable {
            columns: vec!["id".to_string(), "name".to_string(), "raw".to_string()],
            rows: vec![vec![
                SqlValue::Integer(1),
                SqlValue::Text("A, \"B\"".to_string()),
                SqlValue::Blob(vec![0x41, 0x42]),
            ]],
        })
        .unwrap();
        let table = format_query_result(&qr, OutputMode::Table, true).unwrap();
        assert!(table.contains("A, \"B\""));
        assert!(table.contains("<blob:QUI=>"));
        let csv = format_query_result(&qr, OutputMode::Csv, true).unwrap();
        assert_eq!(csv, "id,name,raw\n1,\"A, \"\"B\"\"\",<blob:QUI=>\n");
    }
}
