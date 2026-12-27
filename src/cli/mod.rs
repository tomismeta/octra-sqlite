//! SQLite-shaped CLI orchestration for humans and automation.
//!
//! [`run`] and [`run_with_exit_code`] execute the command-line interface.
//! [`error_code`] returns the stable automation code for a returned error.

mod args;
mod context;
mod error;
mod inspect;
mod lifecycle;
mod output;
mod portability;
mod shell;
mod sql;
mod sqlite3_adapter;

use args::{Command, parse_args, render_help_json, render_help_text};
use context::CliContext;
use inspect::{cmd_config, cmd_receipt, cmd_status};
use lifecycle::{cmd_new, cmd_upgrade};
use output::{format_field, print_json};
use sql::{cmd_restore, cmd_sql};
use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    client::{Config, raw::resolve_database_target as client_resolve_database_target},
    protocol::{
        budget::{
            DEFAULT_CIRCLE_DEPLOY_MIN_OU, MAINNET_DEPLOY_MINIMUM_CAP_OU, Ou,
            required_code_deploy_ou,
        },
        target::{DatabaseTarget as Target, ReadMode, parse_database_target},
        tx::NetworkPin,
    },
};

pub use error::{
    CliError, error_code, error_details, error_hint, error_next_action, exit_code,
};
use error::CliResult;

/// Stable CLI JSON envelope schema identifier for v0.7.0+.
pub const CLI_SCHEMA: &str = "octra-sqlite.cli.v2";

include!(concat!(env!("OUT_DIR"), "/embedded_manifest.rs"));
const DEFAULT_WASM_REL: &str = "circle/wasm/octra_sqlite_circle.wasm";
const EMBEDDED_WASM_DEFLATE: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/octra_sqlite_circle.wasm.deflate"));
const OWNER_PUBKEY_PLACEHOLDER: &[u8; 32] = b"OSQL_OWNER_PUBKEY_V1_PLACEHOLDER";
const DB_ID_PLACEHOLDER: &[u8; 32] = b"OSQL_DATABASE_ID_V1_PLACEHOLDER0";
const EXPECTED_WASM_SHA256: &str =
    "fa119457948f830149ae9085903d0c2c8f181074c30cead1a8e634fbf4e87c7a";
const EXPECTED_WASM_BYTES: usize = 542_326;
const SQLITE_VERSION: &str = "3.55.0";
const LEGACY_WRITE_OU_ENV: &str = "OCTRA_SQLITE_WRITE_OU";
const LEGACY_VERIFY_WRITE_OU_ENV: &str = "OCTRA_SQLITE_VERIFY_WRITE_OU";
const MAX_RESULT_ROWS: usize = 512;
const MAX_RESPONSE_BYTES: usize = 65_526;
const MAX_DB_PAGES: usize = 8_069;
const SQLITE_PAGE_BYTES: usize = 4_096;
const MAX_DB_FILE_BYTES: usize = 33_050_624;
const STABLE_STORAGE_LIMIT_BYTES: usize = 33_554_432;
const MAX_DIRTY_PAGES_PER_EXEC: usize = 1_024;
const MAX_BACKUP_CHUNK_PAGES: u64 = 32;
const LEGACY_BACKUP_CHUNK_PAGES: u64 = 8;
const MAX_SQLITE_CTES: usize = 128;
const MAX_QUERY_VDBE_STEPS: usize = 5_000_000;
const MAX_EXEC_VDBE_STEPS: usize = 25_000_000;
const UPGRADE_BUNDLE_SCHEMA: &str = "octra-sqlite.upgrade.bundle.v1";

struct BackupSummary {
    path: PathBuf,
    bytes: u64,
    pages: u64,
    generation: u64,
    sha256: String,
}

pub(super) fn embedded_wasm_bytes() -> CliResult<&'static [u8]> {
    static CACHE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    if let Some(bytes) = CACHE.get() {
        return Ok(bytes.as_slice());
    }
    let bytes = miniz_oxide::inflate::decompress_to_vec(EMBEDDED_WASM_DEFLATE).map_err(|err| {
        CliError::msg(format!("decompressing embedded Circle WASM failed: {err:?}"))
    })?;
    let hash = sha256_hex(&bytes);
    if bytes.len() != EXPECTED_WASM_BYTES || hash != EXPECTED_WASM_SHA256 {
        return Err(CliError::msg(format!(
            "embedded release WASM failed integrity check: {hash}, {} bytes; expected {EXPECTED_WASM_SHA256}, {EXPECTED_WASM_BYTES} bytes",
            bytes.len()
        )));
    }
    let _ = CACHE.set(bytes);
    Ok(CACHE.get().expect("embedded WASM cache initialized").as_slice())
}

/// Parse process arguments and run one CLI command.
pub fn run() -> CliResult<()> {
    let code = run_with_exit_code()?;
    if code == 0 {
        Ok(())
    } else {
        Err(CliError::msg(format!("command exited with status {code}")))
    }
}

/// Parse process arguments, run one command, and return its requested exit code.
pub fn run_with_exit_code() -> CliResult<i32> {
    let argv: Vec<String> = env::args_os()
        .map(|arg| {
            arg.into_string().map_err(|_| {
                error::coded_error(
                    "invalid_arguments",
                    "command-line arguments must be valid UTF-8",
                )
            })
        })
        .collect::<CliResult<Vec<_>>>()?;
    let command = parse_args(&argv)?;
    let ctx = CliContext::http();
    match command {
        Command::Help { json: true, topic } => {
            print_json(&render_help_json(topic))?;
            Ok(0)
        }
        Command::Help { json: false, topic } => {
            print!("{}", render_help_text(topic));
            Ok(0)
        }
        Command::Version => {
            println!("octra-sqlite {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Command::Sql(args) => cmd_sql(&ctx, args).map(|_| 0),
        Command::New(args) => cmd_new(&ctx, args).map(|_| 0),
        Command::Restore(args) => cmd_restore(&ctx, args).map(|_| 0),
        Command::Status(args) => cmd_status(&ctx, args),
        Command::Receipt(args) => cmd_receipt(&ctx, args),
        Command::Upgrade(args) => cmd_upgrade(&ctx, args).map(|_| 0),
        Command::Config(args) => cmd_config(args).map(|_| 0),
    }
}

pub(super) fn print_field(label: &str, detail: impl AsRef<str>) {
    print!("{}", format_field(label, detail));
}

pub(super) fn default_write_ou_for_pin(pin: Option<&NetworkPin>) -> Ou {
    match pin {
        Some(p) if p.is_mainnet() => Ou::DEFAULT_MAINNET,
        Some(p) if p.chain_id() == NetworkPin::devnet().chain_id() => Ou::DEFAULT_DEVNET,
        _ => Ou::DEFAULT_CUSTOM,
    }
}

pub(super) fn format_ou_as_oct(ou: u64) -> String {
    format!("{}.{:06} OCT", ou / 1_000_000, ou % 1_000_000)
}

/// Upstream `lite_node` (`rule_graph.ml::scalar_work_activation_for_chain`) activates
/// `scalar_work` code-load pricing on devnet only (`None` on `octra-mainnet`, where
/// `circle_metadata` charges signed `tx.ou` with a `200,000` OU floor).
pub(super) fn scalar_work_active_for_pin(pin: &NetworkPin) -> bool {
    pin.chain_id() == NetworkPin::devnet().chain_id()
}

pub(super) fn resolve_shell_deploy_ou(
    pin: &NetworkPin,
    network_minimum: Option<u64>,
) -> CliResult<Ou> {
    if pin.is_mainnet()
        && let Some(reported) = network_minimum
        && reported > MAINNET_DEPLOY_MINIMUM_CAP_OU
    {
        return Err(error::coded_error(
            "budget_error",
            format!(
                "RPC reported deploy_circle minimum {reported} OU ({}) above pinned mainnet base ceiling {MAINNET_DEPLOY_MINIMUM_CAP_OU} OU ({}); verify the RPC node",
                format_ou_as_oct(reported),
                format_ou_as_oct(MAINNET_DEPLOY_MINIMUM_CAP_OU),
            ),
        ));
    }
    let raw = network_minimum
        .unwrap_or(DEFAULT_CIRCLE_DEPLOY_MIN_OU)
        .max(DEFAULT_CIRCLE_DEPLOY_MIN_OU);
    Ou::new(raw).ok_or_else(|| error::coded_error("budget_error", "shell deploy OU must be > 0"))
}

pub(super) fn compute_required_code_deploy_ou(
    pin: &NetworkPin,
    wasm_bytes: usize,
    network_minimum: Option<u64>,
) -> CliResult<Ou> {
    if pin.is_mainnet()
        && let Some(reported) = network_minimum
        && reported > MAINNET_DEPLOY_MINIMUM_CAP_OU
    {
        return Err(error::coded_error(
            "budget_error",
            format!(
                "RPC reported code deploy minimum {reported} OU ({}) above pinned mainnet base ceiling {MAINNET_DEPLOY_MINIMUM_CAP_OU} OU ({}); verify the RPC node",
                format_ou_as_oct(reported),
                format_ou_as_oct(MAINNET_DEPLOY_MINIMUM_CAP_OU),
            ),
        ));
    }
    let floor = network_minimum.unwrap_or(DEFAULT_CIRCLE_DEPLOY_MIN_OU);
    required_code_deploy_ou(wasm_bytes as u64, floor, scalar_work_active_for_pin(pin)).ok_or_else(
        || error::coded_error("budget_error", "WASM byte size overflows OU budget calculation"),
    )
}

pub(super) fn resolve_code_deploy_ou(
    explicit: Option<&str>,
    flag: &str,
    pin: &NetworkPin,
    network_label: &str,
    wasm_bytes: usize,
    network_minimum: Option<u64>,
    explicit_spend_confirmed: bool,
) -> CliResult<Ou> {
    let required = compute_required_code_deploy_ou(pin, wasm_bytes, network_minimum)?;
    if let Some(raw) = explicit {
        let requested = Ou::parse(raw).map_err(|reason| {
            error::coded_error("budget_error", format!("invalid {flag} value '{raw}': {reason}"))
        })?;
        if requested.get() < required.get() {
            return Err(error::coded_error(
                "budget_below_minimum",
                format!(
                    "{flag} {} OU ({}) is below the required {} OU ({}) for this {wasm_bytes}-byte WASM on {network_label}; refusing to escalate silently",
                    requested.get(),
                    format_ou_as_oct(requested.get()),
                    required.get(),
                    format_ou_as_oct(required.get()),
                ),
            ));
        }
        return Ok(requested);
    }
    if pin.is_mainnet()
        && required.get() > MAINNET_DEPLOY_MINIMUM_CAP_OU
        && !explicit_spend_confirmed
    {
        return Err(error::coded_error(
            "budget_error",
            format!(
                "mainnet WASM deployment requires {} OU ({}) for this {wasm_bytes}-byte artifact under scalar_work; pass {flag} {} explicitly to authorize this spend",
                required.get(),
                format_ou_as_oct(required.get()),
                required.get(),
            ),
        ));
    }
    Ok(required)
}

pub(super) fn resolve_write_ou_for_network(
    explicit: Option<&str>,
    network: &str,
    pin: Option<&NetworkPin>,
) -> CliResult<Ou> {
    let scoped = scoped_ou_env_name(network, "WRITE_OU");
    resolve_write_ou_from(
        explicit,
        "--ou",
        &scoped,
        None,
        LEGACY_WRITE_OU_ENV,
        default_write_ou_for_pin(pin),
    )
}

pub(super) fn resolve_verify_write_ou_for_network(
    explicit: Option<&str>,
    network: &str,
    pin: Option<&NetworkPin>,
) -> CliResult<Ou> {
    let primary = scoped_ou_env_name(network, "VERIFY_WRITE_OU");
    let fallback = scoped_ou_env_name(network, "WRITE_OU");
    resolve_write_ou_from(
        explicit,
        "--write-ou",
        &primary,
        Some(&fallback),
        LEGACY_VERIFY_WRITE_OU_ENV,
        default_write_ou_for_pin(pin),
    )
}

fn scoped_ou_env_name(network: &str, suffix: &str) -> String {
    let normalized: String = network
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("OCTRA_SQLITE_{normalized}_{suffix}")
}

fn resolve_write_ou_from(
    explicit: Option<&str>,
    explicit_label: &str,
    primary_env: &str,
    fallback_env: Option<&str>,
    legacy_env: &str,
    default: Ou,
) -> CliResult<Ou> {
    if let Some(value) = explicit {
        return parse_ou_arg(explicit_label, value);
    }
    if env::var_os(legacy_env).is_some()
        || (legacy_env != LEGACY_WRITE_OU_ENV && env::var_os(LEGACY_WRITE_OU_ENV).is_some())
    {
        let active_legacy = if env::var_os(legacy_env).is_some() {
            legacy_env
        } else {
            LEGACY_WRITE_OU_ENV
        };
        return Err(error::coded_error(
            "budget_error",
            format!(
                "{active_legacy} is no longer supported because devnet and mainnet use different OU scales; set {primary_env} (e.g. OCTRA_SQLITE_DEVNET_WRITE_OU / OCTRA_SQLITE_MAINNET_WRITE_OU) or pass {explicit_label} explicitly"
            ),
        ));
    }
    if let Some(value) = env_write_ou(primary_env)? {
        return Ok(value);
    }
    if let Some(fallback_env) = fallback_env
        && let Some(value) = env_write_ou(fallback_env)?
    {
        return Ok(value);
    }
    Ok(default)
}

fn env_write_ou(name: &str) -> CliResult<Option<Ou>> {
    match env::var(name) {
        Ok(value) => parse_ou_arg(name, &value).map(Some),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(CliError::msg(format!("{name} must be valid UTF-8")))
        }
    }
}

pub(super) fn parse_ou_arg(label: &str, value: &str) -> CliResult<Ou> {
    Ou::parse(value).map_err(|_| {
        error::coded_error(
            "budget_error",
            format!("{label} must be a positive decimal integer"),
        )
    })
}

pub(super) fn prompt_yes_no(label: &str, default: bool) -> CliResult<bool> {
    if !io::stdin().is_terminal() {
        return Err(error::coded_error(
            "invalid_arguments",
            "confirmation requires an interactive terminal; pass --yes",
        ));
    }
    let default_text = if default { "Y/n" } else { "y/N" };
    print!("{label} [{default_text}]: ");
    io::stdout().flush()?;
    let mut value = String::new();
    let read = io::stdin().read_line(&mut value)?;
    if read == 0 {
        return Err(error::coded_error(
            "invalid_arguments",
            "confirmation aborted on EOF; pass --yes for non-interactive runs",
        ));
    }
    let trimmed = value.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(default);
    }
    match trimmed.as_str() {
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        _ => Err(CliError::msg("answer yes or no")),
    }
}

pub(super) fn resolve_target(value: &str, config: &Config) -> CliResult<Target> {
    Ok(client_resolve_database_target(value, config)?)
}

pub(super) fn parse_target_uri(value: &str, config: &Config) -> CliResult<Target> {
    let mut target = parse_database_target(value, config.network.as_deref(), None)
        .map_err(|e| error::target_error(e.to_string()))?;
    if target.rpc.is_empty() {
        target.rpc = config.rpc_for_network(&target.network).unwrap_or_default();
    }
    if target.read_mode == ReadMode::Auto
        && let Some(metadata) = config.metadata_for_target(value, &target)
    {
        target.read_mode = metadata.read_mode;
    }
    Ok(target)
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    crate::crypto::sha256_hex(bytes)
}

pub(super) fn now_timestamp() -> f64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    duration.as_secs() as f64 + f64::from(duration.subsec_millis()) / 1000.0
}

#[cfg(test)]
mod tests;
