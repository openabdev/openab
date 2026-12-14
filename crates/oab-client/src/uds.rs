use crate::inbox::ensure_state_dir;
use anyhow::{Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};

pub const NOTIFY_SOCK_FILE: &str = "notify.sock";

pub fn notify_socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join(NOTIFY_SOCK_FILE)
}

pub struct NotifyListener {
    path: PathBuf,
    listener: UnixListener,
}

impl NotifyListener {
    pub fn bind(state_dir: &Path) -> Result<Self> {
        ensure_state_dir(state_dir)?;
        let path = notify_socket_path(state_dir);
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("failed to bind UDS {}", path.display()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 on {}", path.display()))?;
        Ok(Self { path, listener })
    }

    pub async fn wait_signal(&self) -> Result<()> {
        let (_stream, _) = self.listener.accept().await?;
        Ok(())
    }
}

impl Drop for NotifyListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Send a bare 1-byte wake signal over UDS (signal plane only; no payload).
/// If no waiter is currently listening, returns `Ok(())` because `wait`
/// performs a level-triggered inbox pre-check before blocking.
pub async fn send_notify(state_dir: &Path) -> Result<()> {
    let path = notify_socket_path(state_dir);
    match UnixStream::connect(&path).await {
        Ok(mut stream) => {
            let _ = stream.write_all(b"\x01").await;
            let _ = stream.shutdown().await;
            Ok(())
        }
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to notify UDS {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn uds_notify_wakes_listener_and_sets_0600_perms() {
        let dir = TempDir::new().unwrap();
        let listener = NotifyListener::bind(dir.path()).unwrap();

        let meta = fs::metadata(notify_socket_path(dir.path())).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let dir_path = dir.path().to_path_buf();
        let sender = tokio::spawn(async move {
            send_notify(&dir_path).await.unwrap();
        });

        listener.wait_signal().await.unwrap();
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn send_notify_without_listener_is_ok() {
        let dir = TempDir::new().unwrap();
        send_notify(dir.path()).await.unwrap();
    }
}
