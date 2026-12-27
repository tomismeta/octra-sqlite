use std::fs;
use std::path::Path;

#[test]
fn protocol_layer_stays_transport_and_cli_free() {
    let forbidden = [
        "anyhow",
        "ureq",
        "clap",
        "dirs",
        "std::env",
        "std::fs",
        "PathBuf",
        "println!",
        "eprintln!",
    ];
    for path in source_files("src/protocol") {
        let text = fs::read_to_string(&path).unwrap();
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} must not contain {needle}",
                path.display()
            );
        }
    }
}

#[test]
fn client_layer_does_not_depend_on_cli_rendering() {
    let forbidden = [
        "clap",
        "crate::cli::",
        "crate::cli;",
        "cli::",
        "OutputMode",
        "print_result",
    ];
    for path in source_files("src/client") {
        let text = fs::read_to_string(&path).unwrap();
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} must not contain {needle}",
                path.display()
            );
        }
    }
}

#[test]
fn cli_orchestrator_is_organized_by_responsibility_and_zero_bloat_deps() {
    let orchestrator = fs::read_to_string("src/cli/mod.rs").unwrap();
    for module in [
        "args",
        "context",
        "error",
        "inspect",
        "lifecycle",
        "output",
        "portability",
        "shell",
        "sql",
        "sqlite3_adapter",
        "tests",
    ] {
        assert!(
            orchestrator.contains(&format!("mod {module};")),
            "CLI orchestrator must retain the {module} responsibility boundary"
        );
    }
    for workflow in [
        "fn cmd_new(",
        "fn cmd_sql(",
        "fn cmd_restore(",
        "fn cmd_status(",
        "fn cmd_receipt(",
        "fn cmd_upgrade(",
        "fn cmd_config(",
    ] {
        assert!(
            !orchestrator.contains(workflow),
            "{workflow} belongs in its focused CLI module"
        );
    }
    for path in source_files("src/cli") {
        let text = fs::read_to_string(&path).unwrap();
        for forbidden in ["clap::", "rustyline::", "rpassword::", "anyhow::"] {
            assert!(
                !text.contains(forbidden),
                "{} must not depend on removed bloat crate {forbidden}",
                path.display()
            );
        }
    }
}

#[test]
fn cli_modules_do_not_use_top_level_wildcard_imports() {
    for path in source_files("src/cli") {
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.starts_with("use super::*;"),
            "{} must use explicit imports instead of top-level `use super::*;`",
            path.display()
        );
    }
}

#[test]
fn library_core_stays_free_of_ambient_env_and_ad_hoc_transports() {
    for file in [
        "src/client/session.rs",
        "src/client/wallet.rs",
        "src/client/write.rs",
    ] {
        let text = fs::read_to_string(file).unwrap();
        let prod = text.split("#[cfg(test)]").next().unwrap_or(&text);
        assert!(
            !prod.contains("env::var"),
            "{file} must not read ambient environment variables in production code"
        );
    }
    let raw = fs::read_to_string("src/client/raw.rs").unwrap();
    assert!(
        !raw.contains("HttpTransport::default"),
        "src/client/raw.rs must not construct ad-hoc HttpTransport instances"
    );
    let database = fs::read_to_string("src/client/database.rs").unwrap();
    assert!(
        !database.contains("HttpTransport::default"),
        "src/client/database.rs must not construct ad-hoc HttpTransport instances"
    );
    for path in source_files("src") {
        let text = fs::read_to_string(&path).unwrap();
        let prod = text.split("#[cfg(test)]").next().unwrap_or(&text);
        assert!(
            !prod.contains("build_control_session"),
            "{} must not contain removed fake-circle build_control_session",
            path.display()
        );
        assert!(
            !prod.contains("ClientOptions"),
            "{} must not contain removed ClientOptions",
            path.display()
        );
        assert!(
            !prod.contains("\"call_work\""),
            "{} must never auto-send OSW1 write intents to unsigned call_work",
            path.display()
        );
        if path != Path::new("src/cli/sqlite3_adapter.rs") {
            assert!(
                !prod.contains("Command::new(\"sqlite3\")")
                    && !prod.contains("ProcessCommand::new(\"sqlite3\")"),
                "{} must route host sqlite3 calls through src/cli/sqlite3_adapter.rs",
                path.display()
            );
        }
    }
}

fn source_files(dir: impl AsRef<Path>) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    collect_source_files(dir.as_ref(), &mut out);
    out
}

fn collect_source_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_source_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}
