//! Credential files: plaintext at 0600, replaced by atomic rename (temp
//! file + fsync + rename + directory fsync), with read-modify-write
//! serialized across processes by an exclusive lock on a sidecar
//! `<file>.lock` that is never renamed or deleted. Readers need no lock:
//! they see either the old or the new complete file.

use std::path::{Path, PathBuf};

/// Guard for the sidecar lock; unlocks on drop. `file` is `None` where the
/// filesystem has no locking (saves stay atomic, not exclusive).
pub struct FileLock {
    file: Option<std::fs::File>,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

/// `rename` over an existing file. Windows can refuse while another
/// process has the target open without delete sharing: retry briefly.
fn rename_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    for attempt in 1..=5u64 {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt));
            }
            other => return other,
        }
    }
    std::fs::rename(from, to)
}

fn secret_options() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// One credential file on disk.
#[derive(Clone, Debug)]
pub struct SecretFile {
    path: PathBuf,
}

impl SecretFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Contents, or `None` when the file does not exist.
    pub fn read(&self) -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::read(&self.path) {
            Ok(raw) => Ok(Some(raw)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The sidecar lock file. Never renamed or deleted: the data file is
    /// replaced by rename, so a lock on it would not exclude anything.
    pub fn lock_path(&self) -> PathBuf {
        let mut name = self
            .path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "credentials.json".into());
        name.push(".lock");
        self.path.with_file_name(name)
    }

    fn open_lock_file(&self) -> std::io::Result<std::fs::File> {
        let path = self.lock_path();
        if let Some(parent) = path.parent() {
            create_private_dir(parent)?;
        }
        secret_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
    }

    /// Network filesystems without flock: still atomic, not exclusive.
    fn unlocked_fallback(&self) -> FileLock {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                path = %self.lock_path().display(),
                "file locking unsupported; credential saves are atomic but not exclusive"
            )
        });
        FileLock { file: None }
    }

    /// Exclusive cross-process lock (blocking). Hold it only around a
    /// read-modify-write.
    pub fn lock_exclusive(&self) -> std::io::Result<FileLock> {
        let file = self.open_lock_file()?;
        match file.lock() {
            Ok(()) => Ok(FileLock { file: Some(file) }),
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => Ok(self.unlocked_fallback()),
            Err(e) => Err(e),
        }
    }

    /// The same lock for holding across an OAuth refresh (one network round
    /// trip), so only one process spends a rotating refresh token. Polls
    /// without blocking the runtime; gives up after `wait` with a clear
    /// error instead of hanging behind a stuck process.
    pub async fn lock_for_refresh(&self, wait: std::time::Duration) -> std::io::Result<FileLock> {
        let file = self.open_lock_file()?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(FileLock { file: Some(file) }),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(e))
                    if e.kind() == std::io::ErrorKind::Unsupported =>
                {
                    return Ok(self.unlocked_fallback())
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "timed out after {}s waiting for {} (another rness process is refreshing a token)",
                        wait.as_secs(),
                        self.lock_path().display()
                    ),
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// The file a write must replace: a symlinked credentials file
    /// (dotfile managers) keeps its link; the target is rewritten.
    fn resolved(&self) -> PathBuf {
        if let Ok(path) = std::fs::canonicalize(&self.path) {
            return path;
        }
        match std::fs::read_link(&self.path) {
            // Dangling link: write where it points.
            Ok(link) => match self.path.parent() {
                Some(parent) => parent.join(link),
                None => link,
            },
            Err(_) => self.path.clone(),
        }
    }

    /// Copy the current (corrupt) file to `<file>.corrupt-<unix-ts>` at 0600.
    pub fn quarantine(&self) -> std::io::Result<PathBuf> {
        use std::io::Write as _;
        let raw = std::fs::read(&self.path)?;
        let target = self.resolved();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        for n in 0u32.. {
            let mut name = target.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".corrupt-{ts}"));
            if n > 0 {
                name.push(format!("-{n}"));
            }
            let backup = target.with_file_name(name);
            match secret_options().write(true).create_new(true).open(&backup) {
                Ok(mut f) => {
                    f.write_all(&raw)?;
                    f.sync_all()?;
                    return Ok(backup);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!("unbounded backup name search")
    }

    /// Write a temp file next to the target (0600 from creation), fsync,
    /// rename over the target, fsync the directory. Never truncates in
    /// place; the temp file is removed on any failure. A mode the user
    /// chose for an existing file (e.g. 0640) is kept.
    pub fn write_atomic(&self, raw: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let target = self.resolved();
        let dir = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        create_private_dir(&dir)?;
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            ".tmp.{}.{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let tmp = dir.join(name);
        let result = (|| -> std::io::Result<()> {
            let mut f = secret_options().write(true).create_new(true).open(&tmp)?;
            #[cfg(unix)]
            if let Ok(meta) = std::fs::metadata(&target) {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o7777;
                if mode != 0o600 {
                    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
                }
            }
            f.write_all(raw)?;
            f.sync_all()?;
            drop(f);
            rename_replace(&tmp, &target)?;
            #[cfg(unix)]
            if let Ok(d) = std::fs::File::open(&dir) {
                let _ = d.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

/// `create_dir_all`, with directories it creates at 0700 on Unix. Existing
/// directories keep their mode.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn creates_private_file_lock_and_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = SecretFile::new(dir.path().join("nested").join("creds.json"));
        let _lock = file.lock_exclusive().unwrap();
        file.write_atomic(b"{}").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(file.path()), 0o600);
        assert_eq!(mode(&file.lock_path()), 0o600);
        assert_eq!(mode(&dir.path().join("nested")), 0o700);
        assert_eq!(file.read().unwrap().unwrap(), b"{}");
    }

    #[test]
    fn missing_file_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SecretFile::new(dir.path().join("x.json"))
            .read()
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn refresh_lock_is_exclusive_and_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let a = SecretFile::new(dir.path().join("c.json"));
        let b = SecretFile::new(dir.path().join("c.json"));
        let held = a
            .lock_for_refresh(std::time::Duration::from_secs(1))
            .await
            .unwrap();
        let err = b
            .lock_for_refresh(std::time::Duration::from_millis(30))
            .await
            .err()
            .expect("exclusive");
        assert!(err.to_string().contains("timed out"), "{err}");
        drop(held);
        b.lock_for_refresh(std::time::Duration::from_millis(30))
            .await
            .unwrap();
    }
}
