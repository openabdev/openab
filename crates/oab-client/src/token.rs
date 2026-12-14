use anyhow::{bail, Context, Result};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

/// Wrapper for the Discord bot token that redacts its value in Debug/Display
/// so it can never be accidentally logged or serialized.
#[derive(Clone)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(raw: String) -> Result<Self> {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            bail!("bot token is empty");
        }
        Ok(Self(trimmed))
    }

    /// Expose the raw token ONLY for constructing the Discord Gateway IDENTIFY frame.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken([REDACTED])")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone)]
pub enum TokenSource {
    Fd(RawFd),
    File(PathBuf),
    Env(String),
}

/// Load the bot token from the configured source.
///
/// - `Fd`: reads from an open file descriptor (e.g. surrogate/memfd/pipe).
/// - `File`: reads from a file path (e.g. `/dev/fd/N`, FIFO, or tmpfs secret file).
/// - `Env`: PoC-only fallback; note that environment variables are readable by
///   same-UID processes via `/proc/<pid>/environ` on Linux.
pub fn load_token(source: &TokenSource) -> Result<SecretToken> {
    match source {
        TokenSource::Fd(fd) => {
            if *fd < 0 {
                bail!("invalid file descriptor: {fd}");
            }
            // SAFETY: caller explicitly passed this open fd via `--token-fd`.
            // Wrapping in OwnedFd ensures it is closed after reading.
            let owned = unsafe { OwnedFd::from_raw_fd(*fd) };
            let mut file = File::from(owned);
            let mut buf = String::new();
            file.read_to_string(&mut buf)
                .with_context(|| format!("failed to read token from fd {fd}"))?;
            SecretToken::new(buf)
        }
        TokenSource::File(path) => {
            let mut file = File::open(path)
                .with_context(|| format!("failed to open token file {}", path.display()))?;
            let mut buf = String::new();
            file.read_to_string(&mut buf)
                .with_context(|| format!("failed to read token file {}", path.display()))?;
            SecretToken::new(buf)
        }
        TokenSource::Env(var) => {
            let val = std::env::var(var)
                .with_context(|| format!("token environment variable {var} is not set"))?;
            SecretToken::new(val)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn secret_token_redacts_debug_and_display() {
        let tok = SecretToken::new("super-secret-bot-token\n".to_string()).unwrap();
        assert_eq!(tok.as_str(), "super-secret-bot-token");
        assert_eq!(format!("{tok}"), "[REDACTED]");
        assert_eq!(format!("{tok:?}"), "SecretToken([REDACTED])");
    }

    #[test]
    fn load_token_from_file_trims_newline() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "  my-file-token  ").unwrap();
        let tok = load_token(&TokenSource::File(tmp.path().to_path_buf())).unwrap();
        assert_eq!(tok.as_str(), "my-file-token");
    }

    #[test]
    fn load_token_from_pipe_fd() {
        let mut fds = [-1i32; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        let msg = b"fd-secret-token\n";
        let written = unsafe { libc::write(fds[1], msg.as_ptr().cast(), msg.len()) };
        assert_eq!(written as usize, msg.len());
        unsafe { libc::close(fds[1]) };

        let tok = load_token(&TokenSource::Fd(fds[0])).unwrap();
        assert_eq!(tok.as_str(), "fd-secret-token");
    }

    #[test]
    fn empty_token_is_rejected() {
        assert!(SecretToken::new("   \n".to_string()).is_err());
    }
}
