//! TLS configurations for HTTPS and proxied Gateway connections.
//!
//! Both [`client_config`] (used for vendor and Discord REST requests) and
//! `gateway_config` (used for the proxied Gateway WebSocket) share the same
//! root store via `root_store()`: WebPKI roots plus the host's native roots.
//! Native roots allow both HTTPS and proxied Gateway connections through
//! TLS-intercepting proxies whose CA is in the system store. Invalid entries
//! are skipped with a warning. If the native store is unavailable, only WebPKI
//! roots remain.
//!
//! Direct Gateway connections use tokio-tungstenite's default connector.

use std::sync::Arc;

fn webpki_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

fn build_root_store<E: std::fmt::Display>(
    native_certs: impl IntoIterator<Item = rustls::pki_types::CertificateDer<'static>>,
    native_errors: &[E],
) -> rustls::RootCertStore {
    let mut roots = webpki_roots();
    for e in native_errors {
        tracing::warn!(error = %e, "error while loading a native root certificate; skipping it");
    }
    let mut added = 0usize;
    for cert in native_certs {
        match roots.add(cert) {
            Ok(()) => added += 1,
            Err(e) => {
                tracing::warn!(error = %e, "invalid native root certificate; skipping it");
            }
        }
    }
    tracing::debug!(added, "loaded native root certificates");
    roots
}

fn root_store() -> rustls::RootCertStore {
    let native = rustls_native_certs::load_native_certs();
    build_root_store(native.certs, &native.errors)
}

pub(crate) fn gateway_config() -> rustls::ClientConfig {
    http1_config(root_store())
}

pub fn client_config() -> rustls::ClientConfig {
    http1_config(root_store())
}

fn http1_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Some CONNECT proxies stall without ALPN. Both our HTTP requests
    // and the WebSocket Upgrade use HTTP/1.1 exclusively.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

pub fn connector() -> tokio_rustls::TlsConnector {
    tokio_rustls::TlsConnector::from(Arc::new(client_config()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_and_proxied_gateway_offer_only_http11() {
        for config in [client_config(), gateway_config()] {
            let mut client =
                rustls::ClientConnection::new(Arc::new(config), "test.invalid".try_into().unwrap())
                    .unwrap();
            let mut wire = Vec::new();
            client.write_tls(&mut wire).unwrap();
            let mut server = rustls::server::Acceptor::default();
            server.read_tls(&mut wire.as_slice()).unwrap();
            let accepted = server.accept().unwrap().unwrap();
            let hello = accepted.client_hello();
            let protocols: Vec<_> = hello.alpn().expect("missing ALPN").collect();
            assert_eq!(protocols, [b"http/1.1".as_slice()]);
        }
    }

    #[test]
    fn build_root_store_skips_invalid_entries_and_errors_and_keeps_webpki() {
        let base_len = webpki_roots().len();
        let invalid_cert = rustls::pki_types::CertificateDer::from(vec![0xde, 0xad, 0xbe, 0xef]);
        let errors = vec!["simulated native store error"];

        let roots = build_root_store([invalid_cert], &errors);
        assert_eq!(roots.len(), base_len);
    }

    #[test]
    fn root_store_includes_webpki_and_any_valid_native_roots() {
        let base_len = webpki_roots().len();
        let roots = root_store();
        assert!(roots.len() >= base_len);
    }
}
