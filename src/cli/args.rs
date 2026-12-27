use super::CLI_SCHEMA;
use super::error::{CliError, CliResult, coded_error};
use crate::{client::RpcTraceMode, protocol::target::ReadMode};
use serde_json::{Value, json};
use std::path::PathBuf;

pub(super) struct CommandSpec {
    pub(super) name: &'static str,
    pub(super) usage: &'static str,
    pub(super) summary: &'static str,
    pub(super) flags: &'static [(&'static str, &'static str)],
}

pub(super) const COMMAND_SPECS: &[CommandSpec] = &[
    CommandSpec {
        name: "sql",
        usage: "octra-sqlite [sql] [DATABASE] [SQL...]",
        summary: "Open an interactive SQLite shell or run SQL/dot-commands against a database.",
        flags: &[
            ("--file PATH", "Read SQL from file (- for stdin)"),
            ("--read-only", "Refuse state-changing SQL and write dot-commands"),
            ("--ou OU", "OU budget for owner-signed SQL writes"),
            ("--trace-rpc-json FILE", "Write read JSON-RPC envelopes to JSONL"),
            ("--trace-rpc-json-mode MODE", "full, summary, request_only, response_meta"),
            ("--wallet PATH", "Wallet JSON path"),
            ("--rpc URL", "Octra RPC URL override"),
            ("--caller ADDR", "Caller wallet address override"),
            ("--json", "Emit machine-readable JSON"),
        ],
    },
    CommandSpec {
        name: "new",
        usage: "octra-sqlite new [NAME] [SQL...] | octra-sqlite new --resume URI",
        summary: "Create a new SQLite Circle database or resume an interrupted sealed WASM install.",
        flags: &[
            ("--resume URI", "Install bundled WASM onto an existing empty owned Circle"),
            ("--read-mode MODE", "Circle read mode: sealed (default) or public"),
            ("--create-ou OU", "OU budget for Circle creation / WASM installation"),
            ("--ou OU", "OU budget for initializer SQL writes (or --resume install)"),
            ("--file PATH", "Schema/initializer SQL file (- for stdin)"),
            ("--manifest PATH", "Write deployment manifest JSON"),
            ("--network NAME", "Octra network name (devnet, mainnet, custom)"),
            ("--no-wait", "Do not wait for single-step creation confirmation"),
            ("--no-name", "Do not save a local database name"),
            ("--default", "Make the new database the default database"),
            ("--yes", "Skip non-mainnet confirmation prompt"),
            ("--wallet PATH", "Wallet JSON path"),
            ("--rpc URL", "Octra RPC URL override"),
            ("--caller ADDR", "Caller wallet address override"),
            ("--json", "Emit machine-readable JSON"),
        ],
    },
    CommandSpec {
        name: "restore",
        usage: "octra-sqlite restore [DATABASE] [--dry-run] [--file PATH]",
        summary: "Validate (--dry-run) or execute chunked SQL batches into a database.",
        flags: &[
            ("--dry-run", "Validate script plan and limits offline without writing"),
            ("--file PATH", "SQL dump/script file (- or omit for stdin)"),
            ("--ou OU", "OU budget per owner-signed restore batch"),
            ("--bootstrap-owner", "Use saved bootstrap metadata for first write when cache is empty"),
            ("--verbose-sql", "Include full SQL text in batch errors"),
            ("--json", "Emit full machine-readable JSON"),
            ("--json-summary", "Emit compact machine-readable JSON summary"),
            ("--wallet PATH", "Wallet JSON path"),
            ("--rpc URL", "Octra RPC URL override"),
            ("--caller ADDR", "Caller wallet address override"),
        ],
    },
    CommandSpec {
        name: "status",
        usage: "octra-sqlite status [DATABASE]",
        summary: "Inspect local config, wallet, limits, and live database health/verification.",
        flags: &[
            ("--ready", "Exit nonzero unless live read/query readiness passes"),
            ("--verify", "Verify code hash, typed SQL values, and schema"),
            ("--integrity", "Back up to private temp SQLite file and run integrity_check"),
            ("--write-smoke", "Run an owner-signed create+insert/read/drop smoke check"),
            ("--write-ou OU", "OU budget for --write-smoke"),
            ("--expected-hash HASH", "Expected deployed WASM SHA-256"),
            ("--local", "Check local config, wallet, and bundled WASM without RPC"),
            ("--limits", "Print static engine limits and capabilities without RPC"),
            ("--wallet PATH", "Wallet JSON path"),
            ("--rpc URL", "Octra RPC URL override"),
            ("--caller ADDR", "Caller wallet address override"),
            ("--json", "Emit machine-readable JSON"),
        ],
    },
    CommandSpec {
        name: "receipt",
        usage: "octra-sqlite receipt TX_HASH [DATABASE]",
        summary: "Wait for and verify a submitted Circle transaction receipt.",
        flags: &[
            ("--wallet PATH", "Wallet JSON path"),
            ("--rpc URL", "Octra RPC URL override"),
            ("--caller ADDR", "Caller wallet address override"),
            ("--json", "Emit machine-readable JSON"),
        ],
    },
    CommandSpec {
        name: "upgrade",
        usage: "octra-sqlite upgrade DATABASE | octra-sqlite upgrade --rollback BUNDLE",
        summary: "Safely upgrade an existing Circle to the bundled SQLite engine, or roll back.",
        flags: &[
            ("--rollback BUNDLE", "Roll back a Circle using an upgrade bundle directory"),
            ("--dry-run", "Run preflight and print the upgrade/rollback plan without writing"),
            ("--backup-dir DIR", "Directory where the upgrade bundle is written"),
            ("--skip-backup", "Skip local SQLite backup before upgrade"),
            ("--require-integrity", "Fail if local sqlite3 integrity_check cannot run"),
            ("--write-smoke", "Run owner-signed post-upgrade write smoke"),
            ("--write-ou OU", "OU budget for --write-smoke"),
            ("--previous-wasm PATH", "Previous base or personalized WASM for rollback bundle"),
            ("--unsafe-no-rollback", "Continue even if previous WASM cannot be recovered"),
            ("--force-after-writes", "Allow rollback after post-upgrade writes"),
            ("--ou OU", "OU budget for Circle program update"),
            ("--yes", "Skip interactive confirmation (never bypasses >1 OCT mainnet guard)"),
            ("--wallet PATH", "Wallet JSON path"),
            ("--rpc URL", "Octra RPC URL override"),
            ("--caller ADDR", "Caller wallet address override"),
            ("--json", "Emit machine-readable JSON"),
        ],
    },
    CommandSpec {
        name: "config",
        usage: "octra-sqlite config [FLAGS]",
        summary: "Inspect or update local wallet, network profile, and saved database names.",
        flags: &[
            ("--wallet PATH", "Attach an existing plaintext wallet JSON file"),
            ("--import-wallet [PATH]", "Import wallet JSON or private key from stdin (--stdin)"),
            ("--stdin", "Read private key from stdin for --import-wallet"),
            ("--output PATH", "Destination wallet path for --import-wallet"),
            ("--no-use", "Do not activate imported wallet in config"),
            ("--force", "Overwrite existing destination file on --import-wallet"),
            ("--network NAME", "Set active network name"),
            ("--rpc URL", "Set RPC URL for the active network"),
            ("--explorer URL", "Set explorer base URL for the active network"),
            ("--chain-id ID", "Pin expected chain_id for the active network"),
            ("--signing-domain DOMAIN", "Pin expected tx signing domain for the active network"),
            ("--save NAME URI", "Save a local database alias for an oct:// URI"),
            ("--default NAME", "Set the default saved database name"),
            ("--remove NAME", "Remove a saved database name"),
            ("--json", "Emit machine-readable JSON"),
        ],
    },
];

const REMOVED_COMMANDS: &[(&str, &str)] = &[
    ("setup", "use `octra-sqlite config --wallet PATH --network devnet` (or `--import-wallet --stdin`)"),
    ("deploy", "use `octra-sqlite new --resume URI` for empty sealed Circles or `octra-sqlite upgrade DATABASE` for upgrades"),
    ("verify", "use `octra-sqlite status DATABASE --verify`"),
    ("check", "use `octra-sqlite restore --dry-run [--file PATH]`"),
    ("limits", "use `octra-sqlite status --limits`"),
    ("commands", "use `octra-sqlite --help --json`"),
    ("database", "use `octra-sqlite config --save NAME URI`, `--default NAME`, `--remove NAME`, or `octra-sqlite config`"),
    ("wallet", "use `octra-sqlite config --wallet PATH`, `--import-wallet --stdin`, or `octra-sqlite status --local`"),
    ("open", "pass the database directly: `octra-sqlite DATABASE [SQL...]`"),
];

#[derive(Clone, Default, Debug)]
pub(super) struct TargetArgs {
    pub(super) target: Option<String>,
    pub(super) wallet: Option<PathBuf>,
    pub(super) rpc: Option<String>,
    pub(super) caller: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TraceRpcJsonMode {
    Full,
    Summary,
    RequestOnly,
    ResponseMeta,
}

impl From<TraceRpcJsonMode> for RpcTraceMode {
    fn from(value: TraceRpcJsonMode) -> Self {
        match value {
            TraceRpcJsonMode::Full => RpcTraceMode::Full,
            TraceRpcJsonMode::Summary => RpcTraceMode::Summary,
            TraceRpcJsonMode::RequestOnly => RpcTraceMode::RequestOnly,
            TraceRpcJsonMode::ResponseMeta => RpcTraceMode::ResponseMeta,
        }
    }
}

#[derive(Debug)]
pub(super) enum Command {
    Help { json: bool, topic: Option<&'static str> },
    Version,
    Sql(SqlArgs),
    New(NewArgs),
    Restore(RestoreArgs),
    Status(StatusArgs),
    Receipt(ReceiptArgs),
    Upgrade(UpgradeArgs),
    Config(ConfigArgs),
}

#[derive(Debug)]
pub(super) struct SqlArgs {
    pub(super) target: TargetArgs,
    pub(super) json: bool,
    pub(super) trace_rpc_json: Option<PathBuf>,
    pub(super) trace_rpc_json_mode: TraceRpcJsonMode,
    pub(super) file: Option<PathBuf>,
    pub(super) read_only: bool,
    pub(super) ou: Option<String>,
    pub(super) sql: Vec<String>,
}

#[derive(Debug)]
pub(super) struct NewArgs {
    pub(super) name: Option<String>,
    pub(super) resume: Option<String>,
    pub(super) create_ou: Option<String>,
    pub(super) ou: Option<String>,
    pub(super) rpc: Option<String>,
    pub(super) network: Option<String>,
    pub(super) read_mode: ReadMode,
    pub(super) no_wait: bool,
    pub(super) no_name: bool,
    pub(super) default: bool,
    pub(super) yes: bool,
    pub(super) file: Option<PathBuf>,
    pub(super) manifest: Option<PathBuf>,
    pub(super) json: bool,
    pub(super) wallet: Option<PathBuf>,
    pub(super) caller: Option<String>,
    pub(super) sql_args: Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct RestoreArgs {
    pub(super) target: TargetArgs,
    pub(super) dry_run: bool,
    pub(super) file: Option<PathBuf>,
    pub(super) json: bool,
    pub(super) json_summary: bool,
    pub(super) bootstrap_owner: bool,
    pub(super) verbose_sql: bool,
    pub(super) ou: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct StatusArgs {
    pub(super) target: TargetArgs,
    pub(super) expected_hash: Option<String>,
    pub(super) local: bool,
    pub(super) limits: bool,
    pub(super) ready: bool,
    pub(super) verify: bool,
    pub(super) integrity: bool,
    pub(super) write_smoke: bool,
    pub(super) write_ou: Option<String>,
    pub(super) json: bool,
}

#[derive(Debug)]
pub(super) struct ReceiptArgs {
    pub(super) tx_hash: String,
    pub(super) target: TargetArgs,
    pub(super) json: bool,
}

#[derive(Debug, Default)]
pub(super) struct UpgradeArgs {
    pub(super) target: Option<String>,
    pub(super) rollback: Option<PathBuf>,
    pub(super) dry_run: bool,
    pub(super) backup_dir: Option<PathBuf>,
    pub(super) skip_backup: bool,
    pub(super) require_integrity: bool,
    pub(super) write_smoke: bool,
    pub(super) write_ou: Option<String>,
    pub(super) unsafe_no_rollback: bool,
    pub(super) previous_wasm: Option<PathBuf>,
    pub(super) force_after_writes: bool,
    pub(super) ou: Option<String>,
    pub(super) yes: bool,
    pub(super) json: bool,
    pub(super) wallet: Option<PathBuf>,
    pub(super) rpc: Option<String>,
    pub(super) caller: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct ConfigArgs {
    pub(super) wallet: Option<PathBuf>,
    pub(super) import_wallet: Option<Option<PathBuf>>,
    pub(super) stdin: bool,
    pub(super) output: Option<PathBuf>,
    pub(super) no_use: bool,
    pub(super) force: bool,
    pub(super) network: Option<String>,
    pub(super) rpc: Option<String>,
    pub(super) explorer: Option<String>,
    pub(super) chain_id: Option<String>,
    pub(super) signing_domain: Option<String>,
    pub(super) save: Option<(String, String)>,
    pub(super) default_name: Option<String>,
    pub(super) remove_name: Option<String>,
    pub(super) json: bool,
}

pub(super) fn parse_args(argv: &[String]) -> CliResult<Command> {
    let raw = argv.get(1..).unwrap_or(&[]);
    if raw.is_empty() {
        return Ok(Command::Help { json: false, topic: None });
    }
    if raw.iter().all(|a| matches!(a.as_str(), "-V" | "--version")) {
        return Ok(Command::Version);
    }
    if matches!(raw[0].as_str(), "-h" | "--help" | "help") {
        let json = raw[1..].iter().any(|arg| arg == "--json");
        if let Some(name) = raw[1..].iter().find(|a| !a.starts_with('-')).map(String::as_str) {
            let spec = COMMAND_SPECS
                .iter()
                .find(|s| s.name == name)
                .ok_or_else(|| invalid_arg(format!("unknown help topic '{name}'")))?;
            return Ok(Command::Help { json, topic: Some(spec.name) });
        }
        return Ok(Command::Help { json, topic: None });
    }
    if !raw[0].starts_with('-')
        && let Some((removed, replacement)) =
            REMOVED_COMMANDS.iter().find(|(verb, _)| *verb == raw[0])
    {
        return Err(invalid_arg(format!(
            "`octra-sqlite {removed}` was removed in v0.7.0; {replacement} (pass `-- {removed}` if you meant a saved database named '{removed}')"
        )));
    }
    match raw[0].as_str() {
        "sql" => parse_sql(&raw[1..]),
        "new" => parse_new(&raw[1..]),
        "restore" => parse_restore(&raw[1..]),
        "status" => parse_status(&raw[1..]),
        "receipt" => parse_receipt(&raw[1..]),
        "upgrade" => parse_upgrade(&raw[1..]),
        "config" => parse_config(&raw[1..]),
        _ => parse_sql(raw),
    }
}

fn check_help(args: &[String], topic: &'static str) -> Option<Command> {
    let mut wants_help = false;
    let mut json = false;
    for arg in args.iter().take_while(|a| a.as_str() != "--") {
        wants_help |= arg == "-h" || arg == "--help";
        json |= arg == "--json";
    }
    wants_help.then_some(Command::Help { json, topic: Some(topic) })
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> CliResult<&'a str> {
    *i += 1;
    let value = args
        .get(*i)
        .map(String::as_str)
        .ok_or_else(|| invalid_arg(format!("{flag} requires a value")))?;
    if value == "--" || (value.starts_with('-') && value != "-") {
        return Err(invalid_arg(format!("{flag} requires a value")));
    }
    Ok(value)
}

fn reject_flag(flag: &str) -> CliResult<()> {
    let name = flag.split('=').next().unwrap_or(flag);
    match name {
        "--private-key-b64" | "--public-key-b64" => Err(invalid_arg(format!(
            "{name} is not accepted on the command line (secrets in argv leak to process lists); use OCTRA_PRIVATE_KEY_B64 or `octra-sqlite config --import-wallet --stdin`"
        ))),
        "--allow-unconfigured" => Err(invalid_arg(
            "--allow-unconfigured was removed; Circle writes require OSW1 owner personalization",
        )),
        _ => Err(invalid_arg(format!("unknown option '{name}'"))),
    }
}

/// Shared flag loop handling `--`, `--json`, `--wallet`, `--rpc`, `--caller`, and unknown flags.
fn scan_common_flags(
    args: &[String],
    target: &mut TargetArgs,
    json: &mut bool,
    mut handle: impl FnMut(&str, &[String], &mut usize) -> CliResult<bool>,
) -> CliResult<Vec<String>> {
    let mut positionals = Vec::new();
    let mut i = 0;
    let mut literal = false;
    while i < args.len() {
        let arg = &args[i];
        if !literal && arg == "--" {
            literal = true;
            i += 1;
            continue;
        }
        if !literal && arg.starts_with('-') && arg != "-" {
            match arg.as_str() {
                "--json" => *json = true,
                "--wallet" => target.wallet = Some(PathBuf::from(next_val(args, &mut i, "--wallet")?)),
                "--rpc" => target.rpc = Some(next_val(args, &mut i, "--rpc")?.to_string()),
                "--caller" => target.caller = Some(next_val(args, &mut i, "--caller")?.to_string()),
                flag => {
                    if !handle(flag, args, &mut i)? {
                        reject_flag(flag)?;
                    }
                }
            }
        } else {
            positionals.push(arg.clone());
        }
        i += 1;
    }
    Ok(positionals)
}

fn parse_sql(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "sql") {
        return Ok(help);
    }
    let mut out = SqlArgs {
        target: TargetArgs::default(),
        json: false,
        trace_rpc_json: None,
        trace_rpc_json_mode: TraceRpcJsonMode::Full,
        file: None,
        read_only: false,
        ou: None,
        sql: Vec::new(),
    };
    let pos = scan_common_flags(args, &mut out.target, &mut out.json, |flag, a, i| {
        match flag {
            "--read-only" => out.read_only = true,
            "--ou" => out.ou = Some(next_val(a, i, "--ou")?.to_string()),
            "--file" => out.file = Some(PathBuf::from(next_val(a, i, "--file")?)),
            "--trace-rpc-json" => {
                out.trace_rpc_json = Some(PathBuf::from(next_val(a, i, "--trace-rpc-json")?))
            }
            "--trace-rpc-json-mode" => {
                out.trace_rpc_json_mode = match next_val(a, i, "--trace-rpc-json-mode")? {
                    "full" => TraceRpcJsonMode::Full,
                    "summary" => TraceRpcJsonMode::Summary,
                    "request_only" => TraceRpcJsonMode::RequestOnly,
                    "response_meta" => TraceRpcJsonMode::ResponseMeta,
                    m => {
                        return Err(invalid_arg(format!(
                            "invalid --trace-rpc-json-mode '{m}'; expected full, summary, request_only, or response_meta"
                        )));
                    }
                };
            }
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if let Some((first, rest)) = pos.split_first() {
        out.target.target = Some(first.clone());
        out.sql = rest.to_vec();
    }
    Ok(Command::Sql(out))
}

fn parse_new(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "new") {
        return Ok(help);
    }
    let mut target = TargetArgs::default();
    let mut out = NewArgs {
        name: None,
        resume: None,
        create_ou: None,
        ou: None,
        rpc: None,
        network: None,
        read_mode: ReadMode::Sealed,
        no_wait: false,
        no_name: false,
        default: false,
        yes: false,
        file: None,
        manifest: None,
        json: false,
        wallet: None,
        caller: None,
        sql_args: Vec::new(),
    };
    let pos = scan_common_flags(args, &mut target, &mut out.json, |flag, a, i| {
        match flag {
            "--resume" => out.resume = Some(next_val(a, i, "--resume")?.to_string()),
            "--create-ou" => out.create_ou = Some(next_val(a, i, "--create-ou")?.to_string()),
            "--ou" => out.ou = Some(next_val(a, i, "--ou")?.to_string()),
            "--network" => out.network = Some(next_val(a, i, "--network")?.to_string()),
            "--read-mode" => {
                out.read_mode = match next_val(a, i, "--read-mode")? {
                    "sealed" => ReadMode::Sealed,
                    "public" => ReadMode::Public,
                    v => {
                        return Err(invalid_arg(format!(
                            "invalid --read-mode '{v}'; expected sealed or public"
                        )));
                    }
                };
            }
            "--no-wait" => out.no_wait = true,
            "--no-name" => out.no_name = true,
            "--default" => out.default = true,
            "--yes" => out.yes = true,
            "--file" => out.file = Some(PathBuf::from(next_val(a, i, "--file")?)),
            "--manifest" => out.manifest = Some(PathBuf::from(next_val(a, i, "--manifest")?)),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    out.wallet = target.wallet;
    out.rpc = target.rpc;
    out.caller = target.caller;
    if let Some((first, rest)) = pos.split_first() {
        out.name = Some(first.clone());
        out.sql_args = rest.to_vec();
    }
    Ok(Command::New(out))
}

fn parse_restore(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "restore") {
        return Ok(help);
    }
    let mut out = RestoreArgs::default();
    let pos = scan_common_flags(args, &mut out.target, &mut out.json, |flag, a, i| {
        match flag {
            "--dry-run" => out.dry_run = true,
            "--file" => out.file = Some(PathBuf::from(next_val(a, i, "--file")?)),
            "--json-summary" => out.json_summary = true,
            "--bootstrap-owner" => out.bootstrap_owner = true,
            "--verbose-sql" => out.verbose_sql = true,
            "--ou" => out.ou = Some(next_val(a, i, "--ou")?.to_string()),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if pos.len() > 1 {
        return Err(invalid_arg(format!(
            "restore accepts at most one DATABASE argument; unexpected '{}'",
            pos[1]
        )));
    }
    out.target.target = pos.into_iter().next();
    Ok(Command::Restore(out))
}

fn parse_status(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "status") {
        return Ok(help);
    }
    let mut out = StatusArgs::default();
    let pos = scan_common_flags(args, &mut out.target, &mut out.json, |flag, a, i| {
        match flag {
            "--expected-hash" => out.expected_hash = Some(next_val(a, i, "--expected-hash")?.to_string()),
            "--local" => out.local = true,
            "--limits" => out.limits = true,
            "--ready" => out.ready = true,
            "--verify" => out.verify = true,
            "--integrity" => out.integrity = true,
            "--write-smoke" => out.write_smoke = true,
            "--write-ou" => out.write_ou = Some(next_val(a, i, "--write-ou")?.to_string()),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if pos.len() > 1 {
        return Err(invalid_arg(format!(
            "status accepts at most one DATABASE argument; unexpected '{}'",
            pos[1]
        )));
    }
    out.target.target = pos.into_iter().next();
    Ok(Command::Status(out))
}

fn parse_receipt(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "receipt") {
        return Ok(help);
    }
    let mut target = TargetArgs::default();
    let mut json = false;
    let pos = scan_common_flags(args, &mut target, &mut json, |_, _, _| Ok(false))?;
    if pos.is_empty() || pos.len() > 2 {
        return Err(invalid_arg("usage: octra-sqlite receipt TX_HASH [DATABASE]"));
    }
    target.target = pos.get(1).cloned();
    Ok(Command::Receipt(ReceiptArgs {
        tx_hash: pos[0].clone(),
        target,
        json,
    }))
}

fn parse_upgrade(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "upgrade") {
        return Ok(help);
    }
    let mut target = TargetArgs::default();
    let mut out = UpgradeArgs::default();
    let pos = scan_common_flags(args, &mut target, &mut out.json, |flag, a, i| {
        match flag {
            "--rollback" => out.rollback = Some(PathBuf::from(next_val(a, i, "--rollback")?)),
            "--dry-run" => out.dry_run = true,
            "--backup-dir" => out.backup_dir = Some(PathBuf::from(next_val(a, i, "--backup-dir")?)),
            "--skip-backup" => out.skip_backup = true,
            "--require-integrity" => out.require_integrity = true,
            "--write-smoke" => out.write_smoke = true,
            "--write-ou" => out.write_ou = Some(next_val(a, i, "--write-ou")?.to_string()),
            "--unsafe-no-rollback" => out.unsafe_no_rollback = true,
            "--previous-wasm" => {
                out.previous_wasm = Some(PathBuf::from(next_val(a, i, "--previous-wasm")?))
            }
            "--force-after-writes" => out.force_after_writes = true,
            "--ou" => out.ou = Some(next_val(a, i, "--ou")?.to_string()),
            "--yes" => out.yes = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    out.wallet = target.wallet;
    out.rpc = target.rpc;
    out.caller = target.caller;
    if pos.first().map(String::as_str) == Some("rollback") && out.rollback.is_none() {
        return Err(invalid_arg(
            "`upgrade rollback BUNDLE` moved to `octra-sqlite upgrade --rollback BUNDLE`",
        ));
    }
    if out.rollback.is_some() && !pos.is_empty() {
        return Err(invalid_arg(
            "upgrade --rollback BUNDLE does not take an additional positional argument",
        ));
    }
    if pos.len() > 1 {
        return Err(invalid_arg(format!(
            "upgrade accepts one DATABASE argument; unexpected '{}'",
            pos[1]
        )));
    }
    out.target = pos.into_iter().next();
    Ok(Command::Upgrade(out))
}

fn parse_config(args: &[String]) -> CliResult<Command> {
    if let Some(help) = check_help(args, "config") {
        return Ok(help);
    }
    let mut out = ConfigArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--wallet" => out.wallet = Some(PathBuf::from(next_val(args, &mut i, "--wallet")?)),
            "--import-wallet" => {
                if let Some(next) = args.get(i + 1)
                    && (!next.starts_with('-') || next == "-")
                {
                    i += 1;
                    out.import_wallet = Some(Some(PathBuf::from(next)));
                } else {
                    out.import_wallet = Some(None);
                }
            }
            "--stdin" => out.stdin = true,
            "--output" => out.output = Some(PathBuf::from(next_val(args, &mut i, "--output")?)),
            "--no-use" => out.no_use = true,
            "--force" => out.force = true,
            "--network" => out.network = Some(next_val(args, &mut i, "--network")?.to_string()),
            "--rpc" => out.rpc = Some(next_val(args, &mut i, "--rpc")?.to_string()),
            "--explorer" => out.explorer = Some(next_val(args, &mut i, "--explorer")?.to_string()),
            "--chain-id" => out.chain_id = Some(next_val(args, &mut i, "--chain-id")?.to_string()),
            "--signing-domain" => {
                out.signing_domain = Some(next_val(args, &mut i, "--signing-domain")?.to_string())
            }
            "--save" => {
                let name = next_val(args, &mut i, "--save")?.to_string();
                let uri = next_val(args, &mut i, "--save")?.to_string();
                out.save = Some((name, uri));
            }
            "--default" => out.default_name = Some(next_val(args, &mut i, "--default")?.to_string()),
            "--remove" => out.remove_name = Some(next_val(args, &mut i, "--remove")?.to_string()),
            "--json" => out.json = true,
            other if other.starts_with('-') => reject_flag(other)?,
            other => {
                return Err(invalid_arg(format!(
                    "config does not take positional argument '{other}'"
                )));
            }
        }
        i += 1;
    }
    Ok(Command::Config(out))
}

fn invalid_arg(message: impl Into<String>) -> CliError {
    coded_error("invalid_arguments", message)
}

pub(super) fn render_help_text(topic: Option<&str>) -> String {
    if let Some(name) = topic
        && let Some(spec) = COMMAND_SPECS.iter().find(|s| s.name == name)
    {
        let mut out = format!("{}\n\n{}\n\nOptions:\n", spec.usage, spec.summary);
        for (flag, desc) in spec.flags {
            out.push_str(&format!("  {flag:<28} {desc}\n"));
        }
        return out;
    }
    let mut out = format!(
        "octra-sqlite {} — Real SQLite inside an Octra Circle\n\n\
         Usage:\n  octra-sqlite [DATABASE] [SQL...]\n  octra-sqlite <COMMAND> [OPTIONS]\n\n\
         Commands:\n",
        env!("CARGO_PKG_VERSION")
    );
    for spec in COMMAND_SPECS {
        out.push_str(&format!("  {:<10} {}\n", spec.name, spec.summary));
    }
    out.push_str(
        "\nExamples:\n  \
         octra-sqlite config --wallet ~/wallet.json --network devnet\n  \
         octra-sqlite new art < examples/artists.sql\n  \
         octra-sqlite art \"select * from artist;\"\n  \
         octra-sqlite status art --ready --verify\n  \
         octra-sqlite restore art --dry-run < dump.sql\n  \
         octra-sqlite upgrade art --dry-run\n\
         \nRun `octra-sqlite <COMMAND> --help` or `octra-sqlite --help --json` for machine-readable discovery.\n",
    );
    out
}

pub(super) fn render_help_json(topic: Option<&str>) -> Value {
    let commands: Vec<Value> = COMMAND_SPECS
        .iter()
        .filter(|spec| topic.is_none_or(|t| t == spec.name))
        .map(|spec| {
            json!({
                "name": spec.name,
                "usage": spec.usage,
                "summary": spec.summary,
                "flags": spec
                    .flags
                    .iter()
                    .map(|(flag, desc)| json!({"flag": flag, "description": desc}))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "ok": true,
        "type": "help",
        "schema": CLI_SCHEMA,
        "version": env!("CARGO_PKG_VERSION"),
        "commands": commands,
    })
}
