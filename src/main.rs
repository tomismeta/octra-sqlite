#![forbid(unsafe_code)]

use octra_sqlite::cli::{
    CLI_SCHEMA, CliError, error_code, error_details, error_hint, error_next_action, exit_code,
    run_with_exit_code,
};

fn main() {
    install_redacted_panic_hook();
    match run_with_exit_code() {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(error) => {
            let code = exit_code(&error);
            let message = error.to_string();
            if wants_json_error() {
                eprintln!("{}", error_envelope(&error, &message, code));
            } else {
                eprintln!("error: {message}");
                if let Some(hint) = error_hint(&error) {
                    eprintln!("hint: {hint}");
                }
            }
            std::process::exit(code);
        }
    }
}

fn install_redacted_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|loc| format!("{}:{}", loc.file(), loc.line()))
            .unwrap_or_else(|| "unknown".to_string());
        eprintln!(
            "internal error: octra-sqlite panicked at {location} (details redacted to avoid leaking sensitive state)"
        );
    }));
}

fn wants_json_error() -> bool {
    std::env::args_os().any(|arg| arg.to_str().is_some_and(is_json_error_arg))
}

fn is_json_error_arg(arg: &str) -> bool {
    arg == "--json" || arg == "--json-summary"
}

fn error_envelope(error: &CliError, message: &str, code: i32) -> serde_json::Value {
    let mut error_object = serde_json::json!({
        "code": error_code(error),
        "message": message,
    });
    if let Some(details) = error_details(error)
        && let Some(object) = error_object.as_object_mut()
    {
        object.insert("details".to_string(), details);
    }
    if let Some(next) = error_next_action(error)
        && let Some(object) = error_object.as_object_mut()
    {
        object.insert(
            "next".to_string(),
            serde_json::Value::String(next.to_string()),
        );
    }
    if let Some(hint) = error_hint(error)
        && let Some(object) = error_object.as_object_mut()
    {
        object.insert(
            "hint".to_string(),
            serde_json::Value::String(hint.to_string()),
        );
    }
    serde_json::json!({
        "ok": false,
        "type": "error",
        "schema": CLI_SCHEMA,
        "exit_code": code,
        "error": error_object,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_errors_are_requested_by_summary_output_too() {
        assert!(is_json_error_arg("--json"));
        assert!(is_json_error_arg("--json-summary"));
        assert!(!is_json_error_arg("--trace-rpc-json"));
    }
}
