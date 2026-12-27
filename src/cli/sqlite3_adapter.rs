//! Hardened adapter for invoking the host `sqlite3` CLI on exported snapshots.
//!
//! Every host `sqlite3` execution in `octra-sqlite` passes through this module
//! so credential environment variables are stripped, `~/.sqliterc` is disabled
//! (`-init /dev/null` / `-init NUL`), read-only inspection enforces
//! `-batch -bail -safe -readonly`, `.dump` selectors cannot smuggle CLI flags,
//! and temporary snapshot files live inside private `0700` directories.

use super::error::{CliError, CliResult, ResultExt};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const STRIPPED_ENV_VARS: &[&str] = &[
    "OCTRA_PRIVATE_KEY_B64",
    "OCTRA_PUBLIC_KEY_B64",
    "OCTRA_WALLET",
    "OCTRA_CALLER",
    "OCTRA_SQLITE_CONFIG",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Private temporary directory (`0700` on Unix) holding one exported SQLite snapshot.
pub(super) struct PrivateSnapshotPath {
    dir: PathBuf,
    file: PathBuf,
}

impl PrivateSnapshotPath {
    /// Allocate a fresh `0700` directory and snapshot file path inside `std::env::temp_dir()`.
    pub(super) fn create(label: &str) -> CliResult<Self> {
        let clean_label = label
            .trim_start_matches('.')
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
            .collect::<String>();
        let clean_label = if clean_label.is_empty() {
            "snapshot".to_string()
        } else {
            clean_label
        };
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "octra-sqlite-{clean_label}-{}-{nanos}-{seq}",
            std::process::id(),
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder
            .create(&dir)
            .with_context(|| format!("creating private snapshot directory {}", dir.display()))?;
        let file = dir.join("snapshot.sqlite");
        Ok(Self { dir, file })
    }

    pub(super) fn path(&self) -> &Path {
        &self.file
    }
}

impl Drop for PrivateSnapshotPath {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(unix)]
const NULL_INIT_FILE: &str = "/dev/null";
#[cfg(windows)]
const NULL_INIT_FILE: &str = "NUL";

/// Strip wallet and signing credential environment variables before spawning a child process.
pub(super) fn strip_credential_env(cmd: &mut ProcessCommand) {
    for key in STRIPPED_ENV_VARS {
        cmd.env_remove(key);
    }
}

fn base_command() -> ProcessCommand {
    let mut cmd = ProcessCommand::new("sqlite3");
    strip_credential_env(&mut cmd);
    cmd
}

/// Parse the `(major, minor)` SQLite version prefix from `sqlite3 -version` output.
pub(super) fn parse_sqlite3_major_minor(version: &str) -> Option<(u32, u32)> {
    let token = version.split_whitespace().next()?;
    let mut parts = token.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor))
}

/// Availability of host `sqlite3` with `-safe` support (`>= 3.37.0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HostSqlite3Status {
    Ready(String),
    NotFound,
    Unsupported(String),
}

/// Probe host `sqlite3`, distinguishing a missing binary from an installed version older than `3.37.0`.
pub(super) fn probe_sqlite3_safe_mode() -> HostSqlite3Status {
    let output = match base_command()
        .arg("-init")
        .arg(NULL_INIT_FILE)
        .arg("-version")
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return HostSqlite3Status::NotFound;
        }
        Err(error) => {
            return HostSqlite3Status::Unsupported(format!(
                "running host sqlite3 -version: {error}"
            ));
        }
    };
    if !output.status.success() {
        return HostSqlite3Status::Unsupported(format!(
            "sqlite3 -version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if version.is_empty() {
        return HostSqlite3Status::Unsupported("sqlite3 -version returned empty output".to_string());
    }
    match parse_sqlite3_major_minor(&version) {
        Some((major, minor)) if (major, minor) >= (3, 37) => HostSqlite3Status::Ready(version),
        Some(_) => HostSqlite3Status::Unsupported(format!(
            "host sqlite3 ({version}) is older than 3.37.0; sqlite3 >= 3.37.0 is required for -safe mode"
        )),
        None => HostSqlite3Status::Unsupported(format!(
            "could not parse host sqlite3 version string: {version}"
        )),
    }
}

fn readonly_command() -> CliResult<(ProcessCommand, String)> {
    let version = match probe_sqlite3_safe_mode() {
        HostSqlite3Status::Ready(version) => version,
        HostSqlite3Status::NotFound => {
            return Err(CliError::msg("sqlite3 CLI was not found on PATH"));
        }
        HostSqlite3Status::Unsupported(message) => return Err(CliError::msg(message)),
    };
    let mut cmd = base_command();
    cmd.arg("-init")
        .arg(NULL_INIT_FILE)
        .arg("-batch")
        .arg("-bail")
        .arg("-safe")
        .arg("-readonly");
    Ok((cmd, version))
}

/// Guard against relative filenames starting with `-` being parsed as sqlite3 flags.
fn safe_sqlite_path_arg(path: &Path) -> PathBuf {
    if path.is_relative()
        && path
            .to_str()
            .is_some_and(|text| text.starts_with('-'))
    {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Run `PRAGMA integrity_check;` read-only against a local SQLite snapshot file.
pub(super) fn run_integrity_check(path: &Path) -> CliResult<String> {
    let (mut cmd, version) = readonly_command()?;
    let safe_path = safe_sqlite_path_arg(path);
    let output = cmd
        .arg(&safe_path)
        .arg("pragma integrity_check;")
        .output()
        .context("running sqlite3 integrity_check")?;
    if !output.status.success() {
        return Err(CliError::msg(format!(
            "sqlite3 ({version}) integrity_check failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout != "ok" {
        return Err(CliError::msg(format!(
            "sqlite3 integrity_check returned {stdout}"
        )));
    }
    Ok(stdout)
}

/// Run a read-only dot-command (`.dump` or `.fullschema`) against an exported snapshot.
pub(super) fn run_readonly_dot_command(
    path: &Path,
    command: &str,
    objects: &[String],
) -> CliResult<String> {
    if !matches!(command, ".dump" | ".fullschema") {
        return Err(CliError::msg(format!(
            "unsupported sqlite3 snapshot dot-command {command}"
        )));
    }
    let mut dot_command = command.to_string();
    for object in objects {
        dot_command.push(' ');
        dot_command.push_str(&validate_dump_selector(object)?);
    }
    let (mut cmd, version) = readonly_command()?;
    let safe_path = safe_sqlite_path_arg(path);
    let output = cmd
        .arg(&safe_path)
        .arg(&dot_command)
        .output()
        .with_context(|| format!("running sqlite3 {command} against exported backup"))?;
    if !output.status.success() {
        return Err(CliError::msg(format!(
            "sqlite3 ({version}) {command} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Validate and format one `.dump` object selector, rejecting flags, pipes, quotes, and control chars.
pub(super) fn validate_dump_selector(value: &str) -> CliResult<String> {
    if value.is_empty() {
        return Err(CliError::msg("sqlite object names for .dump cannot be empty"));
    }
    if value.starts_with('-') {
        return Err(CliError::msg(format!(
            "sqlite object names for .dump cannot start with '-' (flag-like selector {value:?} rejected)"
        )));
    }
    if value.starts_with('|') {
        return Err(CliError::msg(
            "sqlite object names for .dump cannot start with '|'",
        ));
    }
    if value.contains(['\0', '\n', '\r', '\'', '"']) {
        return Err(CliError::msg(
            "sqlite object names for .dump cannot contain quotes or control characters",
        ));
    }
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        Ok(value.to_string())
    } else {
        Ok(format!("'{value}'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn dump_selector_rejects_hyphen_flags_pipes_quotes_and_control_chars() {
        assert_eq!(validate_dump_selector("artist").unwrap(), "artist");
        assert_eq!(validate_dump_selector("my table").unwrap(), "'my table'");
        assert!(validate_dump_selector("").is_err());
        assert!(validate_dump_selector("--preserve-rowids").is_err());
        assert!(validate_dump_selector("-cmd").is_err());
        assert!(validate_dump_selector("|sh").is_err());
        assert!(validate_dump_selector("a'b").is_err());
        assert!(validate_dump_selector("a\"b").is_err());
        assert!(validate_dump_selector("a\nb").is_err());
        assert!(validate_dump_selector("a\0b").is_err());
    }

    #[test]
    fn private_snapshot_path_uses_0700_dir_and_cleans_up_on_drop() {
        let dir;
        {
            let snap = PrivateSnapshotPath::create(".dump").unwrap();
            dir = snap.dir.clone();
            assert!(dir.exists());
            #[cfg(unix)]
            {
                let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700);
            }
            fs::write(snap.path(), b"test").unwrap();
            assert!(snap.path().exists());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn sqlite3_version_parser_enforces_safe_mode_floor() {
        assert_eq!(parse_sqlite3_major_minor("3.51.0 2025-06-12"), Some((3, 51)));
        assert_eq!(parse_sqlite3_major_minor("3.37.0"), Some((3, 37)));
        assert!(parse_sqlite3_major_minor("3.36.0").unwrap() < (3, 37));
        assert!(parse_sqlite3_major_minor("3.37.0").unwrap() >= (3, 37));
        assert_eq!(parse_sqlite3_major_minor("bad"), None);
    }

    #[test]
    fn safe_sqlite_path_arg_neutralizes_leading_dash_filenames() {
        assert_eq!(safe_sqlite_path_arg(Path::new("-cmd")), PathBuf::from("./-cmd"));
        assert_eq!(
            safe_sqlite_path_arg(Path::new("normal.sqlite")),
            PathBuf::from("normal.sqlite")
        );
        assert_eq!(
            safe_sqlite_path_arg(Path::new("/tmp/-cmd")),
            PathBuf::from("/tmp/-cmd")
        );
    }
}
