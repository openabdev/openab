//! Shared rustls client configuration.
//!
//! Roots = the webpki root set PLUS the host's native (system) roots.
//! The native half matters on hosts whose egress goes through a
//! TLS-intercepting proxy with its own CA installed in the system store
//! (corporate proxies; the Muse sandbox egress CA that fronts
//! discord.com is one). A client anchored only in webpki roots fails
//! such a handshake with UnknownIssuer even though the host OS trusts
//! the chain. Native roots are loaded best-effort: individual bad
//! entries are skipped, and a host with no readable store simply falls
//! back to the webpki set.

use std::sync::Arc;

pub fn client_config() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        tracing::warn!(error = %e, "error while loading a native root certificate; skipping it");
    }
    let mut added = 0usize;
    for cert in native.certs {
        if roots.add(cert).is_ok() {
            added += 1;
        }
    }
    tracing::debug!(added, "loaded native root certificates");
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

pub fn connector() -> tokio_rustls::TlsConnector {
    tokio_rustls::TlsConnector::from(Arc::new(client_config()))
}
