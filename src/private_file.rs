use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

pub(crate) fn open_regular_bounded(
    path: &Path,
    max_bytes: u64,
    nofollow: bool,
) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
        if nofollow {
            flags |= libc::O_NOFOLLOW;
        }
        options.custom_flags(flags);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if metadata.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is {} bytes; maximum allowed is {max_bytes} bytes",
                path.display(),
                metadata.len()
            ),
        ));
    }
    Ok(file)
}

pub(crate) fn read_bounded_bytes(
    path: &Path,
    max_bytes: u64,
    nofollow: bool,
) -> io::Result<Vec<u8>> {
    let file = open_regular_bounded(path, max_bytes, nofollow)?;
    let mut buf = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} exceeded maximum allowed size of {max_bytes} bytes while reading",
                path.display()
            ),
        ));
    }
    Ok(buf)
}

pub(crate) fn read_bounded_string(
    path: &Path,
    max_bytes: u64,
    nofollow: bool,
) -> io::Result<String> {
    let bytes = read_bounded_bytes(path, max_bytes, nofollow)?;
    String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid UTF-8", path.display()),
        )
    })
}

pub(crate) fn read_bounded_secret_string(
    path: &Path,
    max_bytes: u64,
) -> io::Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new(read_bounded_bytes(path, max_bytes, true)?);
    let owned = std::mem::take(&mut *bytes);
    match String::from_utf8(owned) {
        Ok(text) => Ok(Zeroizing::new(text)),
        Err(error) => {
            let mut raw = error.into_bytes();
            zeroize::Zeroize::zeroize(&mut raw);
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not valid UTF-8", path.display()),
            ))
        }
    }
}

pub(crate) fn create_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

#[cfg(feature = "cli")]
pub(crate) fn write_new(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = create_new(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    sync_parent(path);
    Ok(())
}

pub(crate) fn create_temporary_near(
    path: &Path,
    fallback_name: &str,
) -> io::Result<(PathBuf, File)> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(fallback_name);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0..100u32 {
        let candidate = path.with_file_name(format!(
            ".{name}.tmp.{}.{nonce}.{attempt}",
            std::process::id()
        ));
        match create_new(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate a temporary file beside {}",
            path.display()
        ),
    ))
}

pub(crate) fn atomic_replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    let (temporary, mut file) = create_temporary_near(path, "octra-sqlite")?;
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temporary, path)?;
        sync_parent(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    // Rust 1.96 already replaces files on Windows via MoveFileExW or
    // FileRenameInfoEx. Never delete the destination to retry a failed rename.
    fs::rename(source, destination)
}

pub(crate) fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(directory) = File::open(parent)
    {
        let _ = directory.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_replacement_leaves_one_complete_file() {
        let root = std::env::temp_dir().join(format!(
            "octra-sqlite-private-file-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("state.json");
        fs::write(&path, b"old").unwrap();
        atomic_replace(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replacement_with_missing_source_preserves_destination() {
        let root = std::env::temp_dir().join(format!(
            "octra-sqlite-private-missing-source-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("missing");
        let destination = root.join("state.json");
        fs::write(&destination, b"old").unwrap();

        let error = replace_file(&source, &destination).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn atomic_replacement_failure_preserves_destination_and_removes_temporary() {
        let root = std::env::temp_dir().join(format!(
            "octra-sqlite-private-failed-replacement-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let destination = root.join("state");
        fs::create_dir_all(&destination).unwrap();
        let existing = destination.join("keep");
        fs::write(&existing, b"old").unwrap();

        assert!(atomic_replace(&destination, b"new").is_err());

        assert_eq!(fs::read(&existing).unwrap(), b"old");
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn replacement_with_locked_source_preserves_both_files() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = std::env::temp_dir().join(format!(
            "octra-sqlite-private-locked-source-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("replacement");
        let destination = root.join("state.json");
        fs::write(&source, b"new").unwrap();
        fs::write(&destination, b"old").unwrap();
        // Deny delete sharing on the source only: removing the destination
        // would succeed, but cannot make the source renamable.
        let locked_source = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&source)
            .unwrap();

        let result = replace_file(&source, &destination);
        drop(locked_source);

        assert!(result.is_err());
        assert_eq!(fs::read(&source).unwrap(), b"new");
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replacement_does_not_follow_destination_symlinks() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!(
            "octra-sqlite-private-symlink-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim");
        let destination = root.join("state");
        fs::write(&victim, b"keep").unwrap();
        symlink(&victim, &destination).unwrap();
        atomic_replace(&destination, b"new").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        assert!(
            !fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_read_rejects_oversized_and_symlink_files() {
        let root = std::env::temp_dir().join(format!(
            "octra-sqlite-private-bounded-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("data.txt");
        fs::write(&file, "1234567890").unwrap();
        assert_eq!(read_bounded_string(&file, 10, true).unwrap(), "1234567890");
        assert!(read_bounded_string(&file, 9, true).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("link.txt");
            symlink(&file, &link).unwrap();
            assert!(read_bounded_string(&link, 10, true).is_err());
            assert_eq!(read_bounded_string(&link, 10, false).unwrap(), "1234567890");
        }
        fs::remove_dir_all(root).unwrap();
    }
}
