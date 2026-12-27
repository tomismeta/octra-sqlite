use super::context::AccessPolicy;
use super::error::{CliError, CliResult, ResultExt, coded_error, error_hint};
use super::output::{OutputMode, format_query_result, write_text};
use super::portability::{
    ScriptExecMode, backup_database, dump_database, execute_sql_script, fullschema_database,
    import_csv_with_ou, is_sql_statement_complete, sql_string_literal,
};
use super::sql::{SqlRunOptions, format_schema_query_result, run_one_sql_to};
use super::{BackupSummary, print_field, resolve_write_ou_for_network};
use crate::client::{Database, Transport};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

struct ShellState<T: Transport> {
    db: Database<T>,
    mode: OutputMode,
    headers: bool,
    access: AccessPolicy,
    output: Option<PathBuf>,
    write_ou: Option<String>,
    explorer_base: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_dot_command<T: Transport>(
    db: Database<T>,
    mode: OutputMode,
    headers: bool,
    access: AccessPolicy,
    output: Option<&Path>,
    line: &str,
    write_ou: Option<&str>,
    explorer_base: Option<&str>,
) -> CliResult<bool> {
    let mut state = ShellState {
        db,
        mode,
        headers,
        access,
        output: output.map(Path::to_path_buf),
        write_ou: write_ou.map(str::to_string),
        explorer_base: explorer_base.map(str::to_string),
    };
    handle_dot_command(&mut state, line)
}

pub(super) fn run_shell<T: Transport>(
    db: Database<T>,
    mode: OutputMode,
    access: AccessPolicy,
    write_ou: Option<String>,
    explorer_base: Option<String>,
) -> CliResult<()> {
    let interactive = io::stdin().is_terminal();
    if interactive {
        println!("SQLite on Octra ({})", db.target().network);
        print_field("circle", &db.target().circle);
        print_field("wallet", db.caller());
        if access.is_read_only() {
            print_field("access", "read-only");
        }
        println!("type .help for usage");
    }
    let mut state = ShellState {
        db,
        mode,
        headers: true,
        access,
        output: None,
        write_ou,
        explorer_base,
    };
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    let mut buffer = String::new();
    loop {
        if interactive {
            let prompt = if buffer.trim().is_empty() {
                "sqlite> "
            } else {
                "   ...> "
            };
            print!("{prompt}");
            io::stdout().flush()?;
        }
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if process_shell_line(&mut state, &mut buffer, trimmed) {
            break;
        }
    }
    Ok(())
}

fn process_shell_line<T: Transport>(
    state: &mut ShellState<T>,
    buffer: &mut String,
    line: &str,
) -> bool {
    let trimmed = line.trim();
    if buffer.trim().is_empty() {
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.starts_with('.') {
            match handle_dot_command(state, trimmed) {
                Ok(should_exit) => return should_exit,
                Err(error) => {
                    eprintln!("error: {error}");
                    if let Some(hint) = error_hint(&error) {
                        eprintln!("hint: {hint}");
                    }
                    return false;
                }
            }
        }
    }
    buffer.push_str(line);
    buffer.push('\n');
    if is_sql_statement_complete(buffer) {
        let sql = buffer.trim().to_string();
        buffer.clear();
        if let Err(error) = run_one_sql_to(
            &state.db,
            &sql,
            SqlRunOptions {
                mode: state.mode,
                headers: state.headers,
                output: state.output.as_deref(),
                access: state.access,
                trace_rpc_json: None,
                write_ou: state.write_ou.as_deref(),
                explorer_base: state.explorer_base.as_deref(),
            },
        ) {
            eprintln!("error: {error}");
            if let Some(hint) = error_hint(&error) {
                eprintln!("hint: {hint}");
            }
        }
    }
    false
}

/// 14-command SQLite shell surface.
fn handle_dot_command<T: Transport>(state: &mut ShellState<T>, line: &str) -> CliResult<bool> {
    let parts = parse_dot_parts(line)?;
    let cmd = parts.first().map(String::as_str).unwrap_or("");
    let args = &parts[1..];
    match cmd {
        ".quit" => return Ok(true),
        ".help" => print_help(),
        ".open" => {
            let target = args
                .first()
                .map(String::as_str)
                .ok_or_else(|| CliError::msg("usage: .open DATABASE"))?;
            state.db = state.db.open_other(target)?;
            if let Some(prev_ou) = state.write_ou.take() {
                eprintln!(
                    "note: cleared previous --ou {prev_ou} on .open; writes now use {} default OU",
                    state.db.target().network
                );
            }
            print_field("circle", &state.db.target().circle);
        }
        ".show" => print_shell_show(state),
        ".mode" => {
            let mode = args
                .first()
                .map(String::as_str)
                .ok_or_else(|| CliError::msg("usage: .mode box|table|list|json|line|csv"))?;
            state.mode = match mode {
                "box" | "table" => OutputMode::Table,
                "list" => OutputMode::List,
                "json" => OutputMode::Json,
                "line" => OutputMode::Line,
                "csv" => OutputMode::Csv,
                _ => return Err(CliError::msg(format!("unknown mode {mode}"))),
            };
        }
        ".headers" => {
            let value = args
                .first()
                .map(String::as_str)
                .ok_or_else(|| CliError::msg("usage: .headers on|off"))?;
            state.headers = match value {
                "on" => true,
                "off" => false,
                _ => return Err(CliError::msg("usage: .headers on|off")),
            };
        }
        ".tables" => {
            let result = state
                .db
                .query("select name from sqlite_master where type='table' order by name;")?;
            write_text(
                state.output.as_deref(),
                &format_query_result(&result, state.mode, state.headers)?,
            )?;
        }
        ".schema" => {
            let sql = if let Some(name) = args.first() {
                let lit = sql_string_literal(name)?;
                format!(
                    "select type, name, sql from sqlite_master where sql is not null and (name = {lit} or tbl_name = {lit}) order by type, name;"
                )
            } else {
                "select type, name, sql from sqlite_master where sql is not null and type in ('table','view','index','trigger') order by type, name;".to_string()
            };
            let result = state.db.query(&sql)?;
            write_text(
                state.output.as_deref(),
                &format_schema_query_result(&result)?,
            )?;
        }
        ".indexes" => {
            let sql = if let Some(table) = args.first() {
                format!(
                    "select name from sqlite_master where type='index' and tbl_name = {} order by name;",
                    sql_string_literal(table)?
                )
            } else {
                "select name from sqlite_master where type='index' order by name;".to_string()
            };
            let result = state.db.query(&sql)?;
            write_text(
                state.output.as_deref(),
                &format_query_result(&result, state.mode, state.headers)?,
            )?;
        }
        ".fullschema" => {
            write_text(state.output.as_deref(), &fullschema_database(&state.db)?)?;
        }
        ".backup" => {
            let path = backup_path_from_args(args)?;
            let summary = backup_database(&state.db, &path)?;
            print_backup_summary(&summary);
        }
        ".dump" => {
            write_text(state.output.as_deref(), &dump_database(&state.db, args)?)?;
        }
        ".read" => {
            if state.access.is_read_only() {
                return Err(coded_error(
                    "read_only",
                    "read_only: .read is disabled in read-only mode",
                ));
            }
            let path = args
                .first()
                .ok_or_else(|| CliError::msg("usage: .read FILE"))?;
            reject_shell_pipe_arg(path, ".read")?;
            let sql = fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
            let write_ou = resolve_write_ou_for_network(
                state.write_ou.as_deref(),
                &state.db.target().network,
                state.db.network_pin(),
            )?;
            execute_sql_script(
                &state.db,
                &sql,
                ScriptExecMode::Normal { no_wait: false },
                write_ou,
                false,
                |_| {},
            )?;
        }
        ".import" => {
            if state.access.is_read_only() {
                return Err(coded_error(
                    "read_only",
                    "read_only: .import is disabled in read-only mode",
                ));
            }
            let (path, table, skip) = import_args(args)?;
            let write_ou = resolve_write_ou_for_network(
                state.write_ou.as_deref(),
                &state.db.target().network,
                state.db.network_pin(),
            )?;
            let inserted = import_csv_with_ou(&state.db, &path, &table, skip, write_ou)?;
            print_field("imported", format!("{inserted} rows"));
        }
        _ => {
            return Err(CliError::msg(format!(
                "unknown command {cmd}; try .help"
            )));
        }
    }
    Ok(false)
}

fn print_help() {
    println!(
        "SQL:\n  select/insert/update/delete/create ...;\n\n\
         Commands:\n  \
         .help                  show this help\n  \
         .quit                  exit shell\n  \
         .open DATABASE         switch database name, Circle ID, or oct:// URI\n  \
         .show                  show current target and shell settings\n  \
         .mode MODE             box, table, list, json, line, or csv\n  \
         .headers on|off        show or hide column headers\n  \
         .tables                list tables\n  \
         .schema ?TABLE?        show schema\n  \
         .indexes ?TABLE?       list indexes\n  \
         .fullschema            show full SQLite schema via local snapshot\n  \
         .read FILE             execute SQL script from FILE\n  \
         .import --csv [--skip N] FILE TABLE\n                         import CSV rows into TABLE\n  \
         .backup ?main? FILE    back up main database to a SQLite file\n  \
         .dump ?OBJECTS?        render SQL text for the database or table"
    );
}

pub(super) fn parse_dot_parts(line: &str) -> CliResult<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = line.trim().chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(active) = quote {
            if ch == active {
                if chars.peek().is_some_and(|next| *next == active) {
                    chars.next();
                    current.push(active);
                } else {
                    quote = None;
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            ch if ch.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if quote.is_some() {
        return Err(CliError::msg("unterminated quoted dot-command argument"));
    }
    if !current.is_empty() {
        parts.push(current);
    }
    Ok(parts)
}

pub(super) fn backup_path_from_args(args: &[String]) -> CliResult<PathBuf> {
    match args {
        [file] => Ok(PathBuf::from(file)),
        [db, file] if db == "main" => Ok(PathBuf::from(file)),
        [db, _] => Err(CliError::msg(format!(
            "only .backup main FILE is supported; got database {db}"
        ))),
        _ => Err(CliError::msg("usage: .backup ?main? FILE")),
    }
}

pub(super) fn reject_shell_pipe_arg(value: &str, command: &str) -> CliResult<()> {
    if value.starts_with('|') {
        return Err(CliError::msg(format!(
            "{command} shell pipes are intentionally unsupported"
        )));
    }
    Ok(())
}

pub(super) fn import_args(args: &[String]) -> CliResult<(PathBuf, String, usize)> {
    let mut csv = false;
    let mut skip = 0usize;
    let mut positional = Vec::new();
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--csv" => {
                csv = true;
                index += 1;
            }
            "--skip" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| CliError::msg("usage: .import --csv --skip N FILE TABLE"))?;
                skip = value.parse::<usize>().context("parsing .import --skip")?;
                index += 2;
            }
            value if value.starts_with('-') => {
                return Err(CliError::msg(format!("unsupported .import option {value}")));
            }
            value => {
                positional.push(value.to_string());
                index += 1;
            }
        }
    }
    if !csv {
        return Err(CliError::msg("only .import --csv FILE TABLE is supported"));
    }
    if positional.len() != 2 {
        return Err(CliError::msg("usage: .import --csv [--skip N] FILE TABLE"));
    }
    reject_shell_pipe_arg(&positional[0], ".import")?;
    Ok((PathBuf::from(&positional[0]), positional[1].clone(), skip))
}

fn print_backup_summary(summary: &BackupSummary) {
    print_field("backup", summary.path.display().to_string());
    print_field(
        "database",
        format!(
            "{} bytes, {} pages, generation {}",
            summary.bytes, summary.pages, summary.generation
        ),
    );
    print_field("sha256", &summary.sha256);
}

fn print_shell_show<T: Transport>(state: &ShellState<T>) {
    print_field("database", &state.db.target().raw);
    print_field("circle", &state.db.target().circle);
    print_field("network", &state.db.target().network);
    print_field("rpc", crate::client::redact_rpc_url(state.db.rpc()));
    print_field("wallet", state.db.caller());
    print_field(
        "access",
        if state.access.is_read_only() {
            "read-only"
        } else {
            "read-write"
        },
    );
    print_field("mode", state.mode.name());
    print_field("headers", if state.headers { "on" } else { "off" });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ClientBuilder, Error as ClientError, ErrorKind, SecretKey};
    use serde_json::Value;

    struct PanicTransport;

    impl Transport for PanicTransport {
        fn call(&self, _rpc: &str, method: &str, _params: Value) -> crate::client::Result<Value> {
            Err(ClientError::with_kind(
                ErrorKind::Transport,
                format!("unexpected RPC {method} in shell test"),
            ))
        }
    }

    #[test]
    fn read_only_shell_blocks_dot_read_and_dot_import_without_rpc() {
        let client = ClientBuilder::new()
            .rpc("mock://rpc")
            .secret_key(SecretKey::from_bytes([1u8; 32]))
            .build_with_transport(PanicTransport)
            .unwrap();
        let db = client
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let err = run_dot_command(
            db.clone(),
            OutputMode::Table,
            true,
            AccessPolicy::ReadOnly,
            None,
            ".read dump.sql",
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(super::super::error_code(&err), "read_only");

        let err = run_dot_command(
            db,
            OutputMode::Table,
            true,
            AccessPolicy::ReadOnly,
            None,
            ".import --csv rows.csv artist",
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(super::super::error_code(&err), "read_only");
    }

    #[test]
    fn repl_recovers_from_bad_dot_args_handles_multiline_and_resets_budget_on_open() {
        let client = ClientBuilder::new()
            .rpc("mock://rpc")
            .secret_key(SecretKey::from_bytes([1u8; 32]))
            .build_with_transport(PanicTransport)
            .unwrap();
        let db = client
            .database("oct://devnet/octABC?read_mode=sealed")
            .unwrap();
        let mut state = ShellState {
            db,
            mode: OutputMode::Table,
            headers: true,
            access: AccessPolicy::ReadWrite,
            output: None,
            write_ou: Some("15000000".to_string()),
            explorer_base: None,
        };
        let mut buffer = String::new();

        assert!(!process_shell_line(&mut state, &mut buffer, ".mode bogus"));
        assert!(buffer.is_empty());

        assert!(!process_shell_line(&mut state, &mut buffer, "select 'hello;"));
        assert!(!buffer.is_empty());

        buffer.clear();
        assert!(!process_shell_line(
            &mut state,
            &mut buffer,
            ".open oct://mainnet/octDEF?read_mode=public"
        ));
        assert_eq!(state.db.target().network, "mainnet");
        assert_eq!(state.db.target().circle, "octDEF");
        assert_eq!(state.write_ou, None);
        assert!(process_shell_line(&mut state, &mut buffer, ".quit"));
    }
}
