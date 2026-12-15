use anyhow::{bail, Context, Result};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use tracing::warn;

/// Maximum accepted token file/fd payload size (8 KiB).
pub const MAX_TOKEN_BYTES: usize = 8 * 1024;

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
    Env {
        var: String,
        allow_insecure: bool,
    },
    /// Fetch the token at startup from an authenticated vending endpoint
    /// (openab #1662). The client key is itself loaded from `key_source`
    /// (fd / 0600 file) via the synchronous loader; the fetch is async and
    /// is performed by `load_token_async`, not `load_token`.
    Vendor {
        url: String,
        key_source: Box<TokenSource>,
        allow_insecure_url: bool,
    },
}

fn read_bounded_utf8<R: Read>(reader: R, label: &str) -> Result<String> {
    let mut buf = Vec::new();
    reader
        .take((MAX_TOKEN_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read token from {label}"))?;
    if buf.len() > MAX_TOKEN_BYTES {
        bail!("token from {label} exceeds maximum size of {MAX_TOKEN_BYTES} bytes");
    }
    String::from_utf8(buf).with_context(|| format!("token from {label} is not valid UTF-8"))
}

/// Read a secret-bearing file (the bot token, a webhook URL or key) with the
/// same checks for every caller: opened with `O_NOFOLLOW | O_NONBLOCK`
/// (symlinks and FIFOs are refused before any read), then, on the opened
/// descriptor, a regular file owned by the effective UID, no group/other
/// permission bits (for example `0600` or `0400`), at most [`MAX_TOKEN_BYTES`], and valid
/// UTF-8. `what` names the file in errors (for example `"token file"`); the
/// path may appear in errors, the content never does.
pub fn read_secret_file(path: &Path, what: &str) -> Result<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW rejects symlinks; O_NONBLOCK avoids hanging on a FIFO before fstat.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("failed to open {what} {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to stat {what} {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("{what} {} must be a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            bail!(
                "{what} {} owner uid {} does not match effective uid {}",
                path.display(),
                meta.uid(),
                euid
            );
        }
        let mode = meta.mode() & 0o777;
        if (mode & 0o077) != 0 {
            bail!(
                "{what} {} has overly permissive mode {:04o}; expected 0600 or 0400",
                path.display(),
                mode
            );
        }
    }
    if meta.len() > MAX_TOKEN_BYTES as u64 {
        bail!(
            "{what} {} exceeds maximum size of {} bytes",
            path.display(),
            MAX_TOKEN_BYTES
        );
    }
    read_bounded_utf8(file, &path.display().to_string())
}

/// Async token load: handles every source, including `Vendor`, whose
/// fetch is network I/O. All other sources delegate to [`load_token`].
pub async fn load_token_async(
    source: &TokenSource,
    proxy_url: Option<&str>,
) -> Result<SecretToken> {
    match source {
        TokenSource::Vendor {
            url,
            key_source,
            allow_insecure_url,
        } => {
            let key = load_token(key_source)?;
            crate::vendor::fetch_token(url, &key, proxy_url, *allow_insecure_url).await
        }
        _ => load_token(source),
    }
}

/// Load the bot token from the configured source.
///
/// - `Fd`: duplicates the caller's open fd with `F_DUPFD_CLOEXEC` (so the
///   caller's fd is never closed prematurely and invalid fds fail cleanly).
/// - `File`: [`read_secret_file`].
/// - `Env`: requires explicit `allow_insecure: true` (`--allow-insecure-token-env`)
///   and logs a warning to stderr.
/// - `Vendor`: rejected here; use `load_token_async`, which fetches the
///   token from the vending endpoint after loading the client key.
pub fn load_token(source: &TokenSource) -> Result<SecretToken> {
    match source {
        TokenSource::Fd(fd) => {
            if *fd < 0 {
                bail!("invalid file descriptor: {fd}");
            }
            // Duplicate with CLOEXEC so we neither close the caller's fd prematurely
            // nor panic/close an unrelated fd on EBADF.
            let dup_fd = unsafe { libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                let err = std::io::Error::last_os_error();
                return Err(err)
                    .with_context(|| format!("failed to dup token file descriptor {fd}"));
            }
            // SAFETY: `dup_fd` is a newly created fd owned exclusively by us.
            let owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
            let file = File::from(owned);
            let raw = read_bounded_utf8(file, &format!("fd {fd}"))?;
            SecretToken::new(raw)
        }
        TokenSource::File(path) => SecretToken::new(read_secret_file(path, "token file")?),
        TokenSource::Env {
            var,
            allow_insecure,
        } => {
            if !*allow_insecure {
                bail!(
                    "--token-env {var} requires --allow-insecure-token-env (env vars are readable by same-UID processes via /proc/<pid>/environ)"
                );
            }
            warn!(
                env_var = %var,
                "loading bot token from environment variable (--allow-insecure-token-env); insecure PoC fallback"
            );
            let val = std::env::var(var)
                .with_context(|| format!("token environment variable {var} is not set"))?;
            SecretToken::new(val)
        }
        TokenSource::Vendor { .. } => {
            bail!("vendor token source requires the async loader (load_token_async)")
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
    fn reject_permissive_token_file_mode_0644() {
        use std::os::unix::fs::PermissionsExt;
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "my-file-token").unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_token(&TokenSource::File(tmp.path().to_path_buf())).unwrap_err();
        assert!(err.to_string().contains("permissive mode"));
    }

    #[test]
    fn reject_oversize_token_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        let big = "a".repeat(MAX_TOKEN_BYTES + 10);
        tmp.write_all(big.as_bytes()).unwrap();
        let err = load_token(&TokenSource::File(tmp.path().to_path_buf())).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum size"));
    }

    #[test]
    fn reject_fifo_token_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let fifo_path = dir.path().join("token.fifo");
        let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0);
        let err = load_token(&TokenSource::File(fifo_path)).unwrap_err();
        assert!(err.to_string().contains("regular file"));
    }

    #[test]
    fn load_token_from_pipe_fd_preserves_caller_fd_and_rejects_invalid_fd() {
        let mut fds = [-1i32; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        let msg = b"fd-secret-token\n";
        let written = unsafe { libc::write(fds[1], msg.as_ptr().cast(), msg.len()) };
        assert_eq!(written as usize, msg.len());
        unsafe { libc::close(fds[1]) };

        let tok = load_token(&TokenSource::Fd(fds[0])).unwrap();
        assert_eq!(tok.as_str(), "fd-secret-token");
        // Caller's fd was dup'd (not closed by load_token), so closing it now succeeds.
        assert_eq!(unsafe { libc::close(fds[0]) }, 0);

        // Invalid fd fails cleanly without panicking or closing unrelated fds.
        assert!(load_token(&TokenSource::Fd(-1)).is_err());
        assert!(load_token(&TokenSource::Fd(999_999)).is_err());
    }

    #[test]
    fn token_env_requires_explicit_insecure_opt_in() {
        let var = "OAB_TEST_TOKEN_ENV_OPT_IN";
        std::env::set_var(var, "env-secret");
        assert!(load_token(&TokenSource::Env {
            var: var.to_string(),
            allow_insecure: false,
        })
        .is_err());
        let tok = load_token(&TokenSource::Env {
            var: var.to_string(),
            allow_insecure: true,
        })
        .unwrap();
        assert_eq!(tok.as_str(), "env-secret");
        std::env::remove_var(var);
    }

    #[test]
    fn read_secret_file_refuses_symlinks_and_names_the_file_kind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join("real");
        std::fs::write(&real, "https://h.example/secret-path\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_secret_file(&real, "webhook URL file").unwrap(),
            "https://h.example/secret-path\n"
        );
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_secret_file(&link, "webhook URL file").is_err());

        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let err = read_secret_file(&real, "webhook URL file")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("webhook URL file "), "{err}");
        assert!(err.contains("permissive mode"), "{err}");
        assert!(!err.contains("secret-path"), "{err}");
    }

    #[test]
    fn empty_token_is_rejected() {
        assert!(SecretToken::new("   \n".to_string()).is_err());
    }
}
