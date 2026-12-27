use crate::inbox::{ensure_state_dir, now_ms};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const WAITER_LOCK_FILE: &str = "waiter.lock";
pub const DAEMON_LOCK_FILE: &str = "daemon.lock";
pub const WATERMARK_LOCK_FILE: &str = "watermark.lock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaiterInfo {
    pub pid: u32,
    pub started_at_ms: u64,
}

pub fn daemon_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(DAEMON_LOCK_FILE)
}

fn acquire_exclusive_lock(state_dir: &Path, filename: &str, busy_msg: &str) -> Result<File> {
    ensure_state_dir(state_dir)?;
    let path = state_dir.join(filename);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("failed to open lock {}", path.display()))?;

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            bail!("{busy_msg}");
        }
        return Err(err).with_context(|| format!("flock failed on {}", path.display()));
    }

    let info = WaiterInfo {
        pid: std::process::id(),
        started_at_ms: now_ms(),
    };
    let json = serde_json::to_string(&info)?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{json}")?;
    file.flush()?;

    Ok(file)
}

/// Advisory `flock`-backed waiter lock. The kernel releases the lock immediately
/// on normal exit OR `SIGKILL` (`kill -9`), preventing stale lock files from
/// falsely reporting a dead waiter as alive.
pub struct WaiterLock {
    _file: File,
}

impl WaiterLock {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        let file = acquire_exclusive_lock(
            state_dir,
            WAITER_LOCK_FILE,
            "another oab-client wait process is already active",
        )?;
        Ok(Self { _file: file })
    }
}

/// Advisory `flock`-backed single-instance guard for `oab-client daemon` (R2-F4).
/// Prevents two daemons on the same `state_dir` from minting duplicate offsets.
pub struct DaemonLock {
    _file: File,
}

impl DaemonLock {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        let file = acquire_exclusive_lock(
            state_dir,
            DAEMON_LOCK_FILE,
            "another oab-client daemon is already active on this state_dir",
        )?;
        Ok(Self { _file: file })
    }
}

/// Blocking exclusive `flock` that serializes every watermark update
/// (`oab-client ack` and `forward`'s acks), so a read-check-write cannot
/// interleave with another writer and the shared temp file is never written
/// by two processes at once. Released on drop or process death.
pub struct WatermarkLock {
    _file: File,
}

impl WatermarkLock {
    fn open(state_dir: &Path) -> Result<(File, PathBuf)> {
        ensure_state_dir(state_dir)?;
        let path = state_dir.join(WATERMARK_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("failed to open watermark lock {}", path.display()))?;
        Ok((file, path))
    }

    /// Non-blocking attempt: `Ok(None)` while another process holds it, so an
    /// async caller can keep watching for shutdown between attempts.
    pub fn try_acquire(state_dir: &Path) -> Result<Option<Self>> {
        let (file, path) = Self::open(state_dir)?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Some(Self { _file: file }));
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::WouldBlock => return Ok(None),
                ErrorKind::Interrupted => continue,
                _ => {
                    return Err(err).with_context(|| format!("flock failed on {}", path.display()))
                }
            }
        }
    }

    /// Blocking acquisition, for the one-shot `oab-client ack`.
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        let (file, path) = Self::open(state_dir)?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err).with_context(|| format!("flock failed on {}", path.display()));
            }
        }
    }
}

/// Probe whether an exclusive `flock` is currently held on `filename`,
/// returning its `WaiterInfo` (PID + start timestamp) when alive.
pub fn probe_lock_info(state_dir: &Path, filename: &str) -> Result<Option<WaiterInfo>> {
    let path = state_dir.join(filename);
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to open lock {}", path.display())),
    };

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            let info = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<WaiterInfo>(s.trim()).ok())
                .unwrap_or(WaiterInfo {
                    pid: 0,
                    started_at_ms: 0,
                });
            return Ok(Some(info));
        }
        return Err(err).with_context(|| format!("flock probe failed on {}", path.display()));
    }

    // Acquired and immediately released on drop -> no live holder.
    let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    Ok(None)
}

/// Try to acquire a non-blocking exclusive `flock` on `path`, creating the file
/// with mode `0600` if it does not exist. Returns `Ok(None)` when another holder
/// owns the lock (`EWOULDBLOCK`), retrying on `EINTR`.
pub(crate) fn try_flock_exclusive(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to open lock {}", path.display()))?;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(file));
        }
        let err = std::io::Error::last_os_error();
        match err.kind() {
            ErrorKind::WouldBlock => return Ok(None),
            ErrorKind::Interrupted => continue,
            _ => return Err(err).with_context(|| format!("flock failed on {}", path.display())),
        }
    }
}

/// Probe whether an exclusive `flock` is currently held on `path`.
///
/// When `create` is `false`, a missing lock file returns `false` without
/// creating it (preserving read-only / dry-run semantics).
pub(crate) fn is_flock_held(path: &Path, create: bool) -> bool {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    if create {
        opts.create(true).truncate(false).mode(0o600);
    }
    let Ok(file) = opts.open(path) else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        std::io::Error::last_os_error().kind() == ErrorKind::WouldBlock
    }
}

/// Probe whether an `oab-client wait` process currently holds the `flock`.
pub fn is_waiter_alive(state_dir: &Path) -> Result<bool> {
    Ok(probe_lock_info(state_dir, WAITER_LOCK_FILE)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn is_flock_held_readonly_does_not_create_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tick.lock");
        assert!(!path.exists());
        assert!(!is_flock_held(&path, false));
        assert!(
            !path.exists(),
            "readonly probe must not create missing lock file"
        );

        let guard = try_flock_exclusive(&path).unwrap().expect("should acquire");
        assert!(path.exists());
        assert!(is_flock_held(&path, false));
        assert!(try_flock_exclusive(&path).unwrap().is_none());

        drop(guard);
        assert!(!is_flock_held(&path, false));
    }

    #[test]
    fn waiter_lock_reports_alive_while_held_and_dead_after_drop() {
        let dir = TempDir::new().unwrap();
        assert!(!is_waiter_alive(dir.path()).unwrap());

        let lock = WaiterLock::acquire(dir.path()).unwrap();
        assert!(is_waiter_alive(dir.path()).unwrap());
        assert!(WaiterLock::acquire(dir.path()).is_err());

        drop(lock);
        assert!(!is_waiter_alive(dir.path()).unwrap());
    }

    #[test]
    fn daemon_lock_rejects_second_instance_and_releases_on_drop() {
        let dir = TempDir::new().unwrap();
        let lock1 = DaemonLock::acquire(dir.path()).unwrap();
        assert!(DaemonLock::acquire(dir.path()).is_err());

        drop(lock1);
        assert!(DaemonLock::acquire(dir.path()).is_ok());
    }
}
