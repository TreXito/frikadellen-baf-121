//! Crash-safe file writes shared by config.toml and the JSON state files.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Replace `path` with `bytes` in one step: write a temp file next to it, then
/// rename it over the original. A reader, a crash or a full disk sees the old
/// file or the new one, never an empty or half-written one.
///
/// An existing file keeps its permissions; a new one is readable by its owner
/// only. `durable` also flushes the data to disk before the rename, so the file
/// survives a power loss. That can block for a while on a busy disk: don't use
/// it on an async worker without `block_in_place`.
pub fn write_atomic(path: &Path, bytes: &[u8], durable: bool) -> std::io::Result<()> {
    // Each write gets its own temp file: two tasks saving the same file must
    // not write into one temp file.
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    // Follow a symlink, so the rename replaces its target and not the link.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let permissions = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp{}", NEXT_TMP.fetch_add(1, Ordering::Relaxed)));
    let tmp = target.with_file_name(name);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write = || -> std::io::Result<()> {
        let mut file = options.open(&tmp)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(bytes)?;
        if durable {
            file.sync_all()?;
        }
        drop(file);
        std::fs::rename(&tmp, &target)
    };
    let result = write();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::write_atomic;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("baf-files-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn replaces_the_file_and_leaves_no_temp_file() {
        let dir = temp_dir("replace");
        let path = dir.join("state.json");
        write_atomic(&path, b"one", false).expect("first write");
        write_atomic(&path, b"two", true).expect("second write");
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_reports_an_error_and_cleans_up() {
        let dir = temp_dir("fail");
        // A directory can't be replaced by a file.
        let path = dir.join("taken");
        std::fs::create_dir_all(&path).unwrap();
        assert!(write_atomic(&path, b"x", false).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_permissions_and_makes_new_files_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let path = dir.join("state.json");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        write_atomic(&path, b"one", false).unwrap();
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&path, b"two", false).unwrap();
        assert_eq!(mode(&path), 0o640);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
