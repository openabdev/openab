use crate::inbox::{ensure_state_dir, now_ms};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const WAITER_LOCK_FILE: &str = "waiter.lock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaiterInfo {
    pub pid: u32,
    pub started_at_ms: u64,
}

pub fn waiter_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(WAITER_LOCK_FILE)
}

/// Advisory `flock`-backed waiter lock. The kernel releases the lock immediately
/// on normal exit OR `SIGKILL` (`kill -9`), preventing stale lock files from
/// falsely reporting a dead waiter as alive.
pub struct WaiterLock {
    _file: File,
}

impl WaiterLock {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        ensure_state_dir(state_dir)?;
        let path = waiter_lock_path(state_dir);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("failed to open waiter lock {}", path.display()))?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::WouldBlock {
                bail!("another oab-client wait process is already active");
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

        Ok(Self { _file: file })
    }
}

/// Probe whether an `oab-client wait` process currently holds the `flock`.
pub fn is_waiter_alive(state_dir: &Path) -> Result<bool> {
    let path = waiter_lock_path(state_dir);
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e).with_context(|| format!("failed to open waiter lock {}", path.display()))
        }
    };

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            return Ok(true);
        }
        return Err(err).with_context(|| format!("flock probe failed on {}", path.display()));
    }

    // Acquired and immediately released on drop -> no live waiter.
    let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
}
