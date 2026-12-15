//! Operator-recorded send configuration (openab #1663, review F1).
//!
//! The agent-facing send commands (`reply`, `typing`) deliberately take
//! NO token-source or proxy flags: whoever can invoke them could
//! otherwise point `--token-vendor-url` at an attacker endpoint and have
//! the vending client key sent there as a Bearer credential. Instead,
//! the daemon — launched by the operator with the full token flags —
//! records the *shape* of its token source (never a secret value) in
//! `<state-dir>/client_config.json`, and the send commands read that
//! file. The agent-facing surface is exactly `reply --offset --content`.
//!
//! The file is written 0600 and read back with the secret-file
//! discipline (owner, mode, no symlinks/FIFOs), like the other trust
//! anchors in the state dir. A source that only exists inside the
//! daemon process (an inherited fd) is recorded as unavailable: the
//! send commands then refuse with an explanation instead of guessing.
//!
//! Scope, stated plainly: removing the flags means the send commands
//! carry no credential configuration *of their own* — the documented
//! agent workflow cannot redirect the fetch through the commands'
//! interface. The state files' provenance is a deployment property,
//! not something this CLI can prove: under a same-UID (or root) agent,
//! a fabricated state dir is indistinguishable from the operator's, so
//! the gate's guarantee is scoped to the operator's recorded state —
//! exactly as the PR's Accepted Residual Risks state. A hard
//! provenance boundary requires a separate-UID mediator (the platform
//! follow-up tracked on #1662), not another flag shape.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::token::{read_secret_file, TokenSource};

pub const CLIENT_CONFIG_FILE: &str = "client_config.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    pub token_source: SourceSpec,
    pub proxy_url: Option<String>,
}

/// Serializable shape of a `TokenSource` — kinds and locations only,
/// never secret material.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceSpec {
    File {
        path: PathBuf,
    },
    Env {
        var: String,
        allow_insecure: bool,
    },
    Vendor {
        url: String,
        key_file: PathBuf,
        allow_insecure_url: bool,
    },
    /// The daemon's source cannot be reconstructed by a later process
    /// (an inherited fd — for the token itself or for the vendor key).
    Unavailable {
        reason: String,
    },
}

impl SourceSpec {
    pub fn describe(source: &TokenSource) -> Self {
        match source {
            TokenSource::Fd(_) => SourceSpec::Unavailable {
                reason: "the daemon's token source is an inherited file descriptor, \
                         which a separate reply/typing process cannot reuse; \
                         relaunch the daemon with --token-file or --token-vendor-url"
                    .to_string(),
            },
            TokenSource::File(path) => SourceSpec::File { path: path.clone() },
            TokenSource::Env {
                var,
                allow_insecure,
            } => SourceSpec::Env {
                var: var.clone(),
                allow_insecure: *allow_insecure,
            },
            TokenSource::Vendor {
                url,
                key_source,
                allow_insecure_url,
            } => match key_source.as_ref() {
                TokenSource::File(path) => SourceSpec::Vendor {
                    url: url.clone(),
                    key_file: path.clone(),
                    allow_insecure_url: *allow_insecure_url,
                },
                _ => SourceSpec::Unavailable {
                    reason: "the daemon's vending client key comes from an inherited \
                             file descriptor, which a separate reply/typing process \
                             cannot reuse; relaunch the daemon with \
                             --token-vendor-key-file"
                        .to_string(),
                },
            },
        }
    }

    pub fn to_source(&self) -> Result<TokenSource> {
        match self {
            SourceSpec::File { path } => Ok(TokenSource::File(path.clone())),
            SourceSpec::Env {
                var,
                allow_insecure,
            } => Ok(TokenSource::Env {
                var: var.clone(),
                allow_insecure: *allow_insecure,
            }),
            SourceSpec::Vendor {
                url,
                key_file,
                allow_insecure_url,
            } => Ok(TokenSource::Vendor {
                url: url.clone(),
                key_source: Box::new(TokenSource::File(key_file.clone())),
                allow_insecure_url: *allow_insecure_url,
            }),
            SourceSpec::Unavailable { reason } => {
                bail!("token source recorded by the daemon is not reusable: {reason}")
            }
        }
    }
}

pub fn client_config_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CLIENT_CONFIG_FILE)
}

/// Record the daemon's token-source shape for the send commands. Called
/// once at daemon startup, after the token has loaded successfully.
pub fn record_client_config(
    state_dir: &Path,
    source: &TokenSource,
    proxy_url: Option<&str>,
) -> Result<()> {
    // The recorded proxy URL never carries credentials: proxy userinfo
    // is a secret, and this file's contract is "shapes, never secrets".
    // A credentialed proxy is recorded in its redacted (userinfo-free)
    // form, with a loud warning — the send path then uses the proxy
    // without credentials, which the operator must know about.
    let recorded_proxy = proxy_url.map(|raw| {
        let redacted = crate::proxy::redact_proxy_url(raw);
        if redacted != raw {
            tracing::warn!(
                "proxy URL contains credentials; recording it in client_config.json \
                 WITHOUT userinfo — reply/typing will use the proxy unauthenticated"
            );
        }
        redacted
    });
    let cfg = ClientConfig {
        token_source: SourceSpec::describe(source),
        proxy_url: recorded_proxy,
    };
    let raw = serde_json::to_string_pretty(&cfg)?;
    let path = client_config_path(state_dir);
    write_private_file(&path, &raw)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Load the recorded configuration with secret-file discipline. A
/// missing file is a clear operator error, not a fallback to flags.
pub fn load_client_config(state_dir: &Path) -> Result<ClientConfig> {
    let path = client_config_path(state_dir);
    if !path.exists() {
        bail!(
            "no send configuration recorded in {} — start the daemon once with the \
             operator's token flags; it records the token source for reply/typing \
             (those commands take no token flags by design)",
            state_dir.display()
        );
    }
    let raw = read_secret_file(&path, "client config file")?;
    serde_json::from_str(&raw)
        .with_context(|| format!("{} is not a valid client config", path.display()))
}

#[cfg(unix)]
fn write_private_file(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(content.as_bytes())?;
    // Tighten a pre-existing file that was created with a wider mode.
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_state(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oab-client-config-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn vendor_file_key_round_trips() {
        let dir = tmp_state("vendor");
        let source = TokenSource::Vendor {
            url: "https://vendor.example/dispense".to_string(),
            key_source: Box::new(TokenSource::File(PathBuf::from("/run/secrets/key"))),
            allow_insecure_url: false,
        };
        record_client_config(&dir, &source, Some("http://127.0.0.1:3128")).unwrap();
        let cfg = load_client_config(&dir).unwrap();
        assert_eq!(cfg.proxy_url.as_deref(), Some("http://127.0.0.1:3128"));
        match cfg.token_source.to_source().unwrap() {
            TokenSource::Vendor {
                url, key_source, ..
            } => {
                assert_eq!(url, "https://vendor.example/dispense");
                assert!(matches!(*key_source, TokenSource::File(_)));
            }
            _ => panic!("expected vendor source"),
        }
    }

    #[test]
    fn fd_source_records_unavailable() {
        let dir = tmp_state("fd");
        record_client_config(&dir, &TokenSource::Fd(9), None).unwrap();
        let cfg = load_client_config(&dir).unwrap();
        assert!(cfg.token_source.to_source().is_err());
    }

    #[test]
    fn proxy_credentials_are_never_recorded() {
        let dir = tmp_state("proxyredact");
        record_client_config(
            &dir,
            &TokenSource::File(PathBuf::from("/run/secrets/token")),
            Some("http://user:hunter2@127.0.0.1:3128"),
        )
        .unwrap();
        let cfg = load_client_config(&dir).unwrap();
        assert_eq!(cfg.proxy_url.as_deref(), Some("http://127.0.0.1:3128"));
        let raw = std::fs::read_to_string(client_config_path(&dir)).unwrap();
        assert!(!raw.contains("hunter2"), "credentials must not persist");
    }

    #[test]
    fn missing_config_is_a_clear_error() {
        let dir = tmp_state("missing");
        let err = format!("{:#}", load_client_config(&dir).unwrap_err());
        assert!(err.contains("no send configuration recorded"), "{err}");
    }
}
