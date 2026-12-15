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

fn webpki_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

// Match tokio-tungstenite's rustls-tls-webpki-roots trust store.
pub(crate) fn gateway_config() -> rustls::ClientConfig {
    http1_config(webpki_roots())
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
}
