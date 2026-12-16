//! TLS configurations for HTTPS and proxied Gateway connections.
//!
//! For vendor and Discord REST requests, [`client_config`] trusts WebPKI
//! roots plus the host's native roots. Native roots allow HTTPS through
//! TLS-intercepting proxies whose CA is in the system store. Invalid
//! entries are skipped. If the store is unavailable, only WebPKI roots
//! remain.
//!
//! For the proxied Gateway WebSocket, `gateway_config` trusts only
//! WebPKI roots, matching tokio-tungstenite's configured trust store.
//! Direct Gateway connections use tokio-tungstenite's default connector.

use std::sync::Arc;

fn webpki_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

// Match tokio-tungstenite's rustls-tls-webpki-roots trust store.
pub(crate) fn gateway_config(omit_alpn: bool) -> rustls::ClientConfig {
    let mut config = http1_config(webpki_roots());
    if omit_alpn {
        config.alpn_protocols.clear();
    }
    config
}

pub fn client_config() -> rustls::ClientConfig {
    let mut roots = webpki_roots();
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
    http1_config(roots)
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
    fn https_and_default_gateway_offer_http11_only_opt_in_omits_alpn() {
        for (config, omit) in [
            (client_config(), false),
            (gateway_config(false), false),
            (gateway_config(true), true),
        ] {
            let mut client =
                rustls::ClientConnection::new(Arc::new(config), "test.invalid".try_into().unwrap())
                    .unwrap();
            let mut wire = Vec::new();
            client.write_tls(&mut wire).unwrap();
            let mut server = rustls::server::Acceptor::default();
            server.read_tls(&mut wire.as_slice()).unwrap();
            let accepted = server.accept().unwrap().unwrap();
            let hello = accepted.client_hello();
            if omit {
                assert!(hello.alpn().is_none());
                continue;
            }
            let protocols: Vec<_> = hello.alpn().expect("missing ALPN").collect();
            assert_eq!(protocols, [b"http/1.1".as_slice()]);
        }
    }
}
