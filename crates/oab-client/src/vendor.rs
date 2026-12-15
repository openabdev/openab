//! Authenticated secret-vending token source (openab #1662).
//!
//! Instead of holding the Discord bot token on the runtime host, the daemon
//! fetches it at startup from a *vending machine*: an HTTPS endpoint (a
//! Cloudflare Worker in the reference deployment, an sb sibling service in
//! the self-hosted one) that dispenses the token only to a holder of a
//! per-workload client key. The client key itself is loaded through the
//! ordinary token-source machinery (fd / 0600 file), is scoped to this one
//! secret, and is revocable at the vendor — unlike the bot token, it is
//! worthless anywhere else.
//!
//! The fetched token lives only in memory (`SecretToken`), is never logged,
//! and is never written to disk. The vendor URL is never logged with its
//! query string, and the client key appears only in the `Authorization`
//! header of the TLS-protected request.
//!
//! The fetch honors the same egress-proxy resolution as the Gateway
//! connection (`proxy::resolve_proxy`): runtimes whose only egress is an
//! HTTP CONNECT proxy can reach a public vendor endpoint through it.
//! TLS runs to the vendor, but the client trusts the system root store in
//! addition to webpki roots (see `tls.rs`), so in TLS-intercepting egress
//! environments the proxy operator is inside the trust base for this
//! traffic — an explicit, documented property of those deployments.

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::info;

use crate::proxy;
use crate::token::{SecretToken, MAX_TOKEN_BYTES};

/// Hard cap on the whole vendor HTTP response (headers + body).
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Validate a vendor URL: `https` only unless the caller explicitly opted in
/// to insecure `http` (local stub testing). Rejects embedded credentials,
/// which would leak the client key into a URL-shaped string.
pub fn validate_vendor_url(raw: &str, allow_insecure: bool) -> Result<()> {
    let rest = if let Some(rest) = raw.strip_prefix("https://") {
        rest
    } else if allow_insecure {
        raw.strip_prefix("http://").context(
            "vendor URL must start with https:// (or http:// with --allow-insecure-vendor-url)",
        )?
    } else {
        bail!("vendor URL must start with https:// (got a non-HTTPS URL; --allow-insecure-vendor-url overrides for local testing)");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        bail!("vendor URL has no host");
    }
    if authority.contains('@') {
        bail!("vendor URL must not embed credentials");
    }
    Ok(())
}

/// Fetch the bot token from the vending endpoint.
///
/// `client_key` is sent as `Authorization: Bearer <key>`. The vendor must
/// answer `200` with the token as the plain-text body. Any other status, an
/// oversized body, or a body with interior whitespace fails closed.
pub async fn fetch_token(
    vendor_url: &str,
    client_key: &SecretToken,
    proxy_url: Option<&str>,
    allow_insecure: bool,
) -> Result<SecretToken> {
    validate_vendor_url(vendor_url, allow_insecure)?;
    let (host, port) = vendor_host_port(vendor_url)?;
    let path = request_path(vendor_url)?;
    let authority = proxy::format_host_port(&host, port);

    let resolved = proxy::resolve_proxy(vendor_url, proxy_url, &|name| std::env::var(name).ok())
        .context("invalid proxy configuration for vendor URL")?;

    // Boot-time fetch through an egress proxy can hit a transient
    // transport failure (edge closes the tunneled connection before any
    // byte arrives). Retry transport failures a few times; a completed
    // HTTP response — success or refusal — is never retried. Every attempt
    // is bounded end-to-end (30s): a stalling vendor edge must surface as
    // an error, never hang daemon startup.
    const MAX_ATTEMPTS: u32 = 4;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let exchange = async {
            let stream = connect_stream(&host, port, resolved.as_ref()).await?;
            if vendor_url.starts_with("https://") {
                let tls = tls_connect(stream, &host).await?;
                http_get(tls, &authority, &path, client_key).await
            } else {
                // http:// — only reachable with --allow-insecure-vendor-url.
                http_get(stream, &authority, &path, client_key).await
            }
        };
        let result = match tokio::time::timeout(std::time::Duration::from_secs(30), exchange).await
        {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!(
                "timed out fetching token from vending endpoint {authority}"
            )),
        };
        match result {
            Ok(token) => {
                info!(vendor_host = %host, attempt, "fetched bot token from vending endpoint");
                return Ok(token);
            }
            Err(e) => {
                if attempt < MAX_ATTEMPTS && is_transient_transport(&e) {
                    tracing::warn!(attempt, error = %e, "vending fetch hit a transient transport failure; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(500 * u64::from(attempt)))
                        .await;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// Heuristic for "the connection died before a usable HTTP response":
/// connect/TLS/read failures surface with these messages, while a parsed
/// HTTP refusal (e.g. 401 from a wrong key) must fail immediately.
fn is_transient_transport(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("close_notify")
        || msg.contains("failed to read response")
        || msg.contains("failed to connect")
        || msg.contains("TLS handshake")
        || msg.contains("timed out")
        || msg.contains("failed to send request")
}

async fn connect_stream(
    host: &str,
    port: u16,
    proxy: Option<&proxy::ProxyConfig>,
) -> Result<TcpStream> {
    match proxy {
        Some(p) => {
            info!(proxy = %p.endpoint(), target = %format!("{host}:{port}"), "connecting to vending endpoint via HTTP CONNECT proxy");
            proxy::connect_tunnel(p, host, port).await
        }
        None => {
            match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                TcpStream::connect((host, port)),
            )
            .await
            {
                Ok(r) => r.with_context(|| {
                    format!("failed to connect to vending endpoint {host}:{port}")
                }),
                Err(_) => Err(anyhow::anyhow!(
                    "timed out connecting to vending endpoint {host}:{port}"
                )),
            }
        }
    }
}

async fn tls_connect(
    stream: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let connector = crate::tls::connector();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| anyhow::anyhow!("invalid TLS server name for vending endpoint host"))?;
    match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        connector.connect(server_name, stream),
    )
    .await
    {
        Ok(r) => r.context("TLS handshake with vending endpoint failed"),
        Err(_) => Err(anyhow::anyhow!(
            "timed out during TLS handshake with vending endpoint"
        )),
    }
}

/// Extract `(host, port)` from an http/https URL (defaults 443 / 80).
/// (`proxy::gateway_host_port` is ws/wss-shaped, so the vendor fetch needs
/// its own scheme defaults.)
fn vendor_host_port(raw: &str) -> Result<(String, u16)> {
    // Authority parsing delegates to the hardened `proxy::parse_host_port`
    // (rejects control characters, empty/non-numeric/out-of-range ports,
    // and unbracketed IPv6) — the vendor client must not run a looser
    // second copy of that logic.
    let (scheme, rest) = raw.split_once("://").context("vendor URL missing scheme")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        bail!("unsupported vendor URL scheme '{scheme}'");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        bail!("vendor URL missing host");
    }
    crate::proxy::parse_host_port(authority, default_port)
}

fn request_path(raw: &str) -> Result<String> {
    // Strip scheme and authority; keep path + query, drop any fragment.
    // The query is sent to the vendor but never logged by this crate.
    // Control characters are rejected: the path goes verbatim into the
    // request line, so CR/LF here would be request injection.
    let after_scheme = raw.split("://").nth(1).unwrap_or("");
    let path = match after_scheme.find(['/', '?']) {
        Some(idx) if after_scheme.as_bytes()[idx] == b'?' => {
            format!("/{}", &after_scheme[idx..])
        }
        Some(idx) => after_scheme[idx..].to_string(),
        None => "/".to_string(),
    };
    let path = path.split('#').next().unwrap_or("/").to_string();
    if path.chars().any(|c| c.is_ascii_control() || c == ' ') {
        bail!("vendor URL path contains control characters");
    }
    Ok(if path.is_empty() {
        "/".to_string()
    } else {
        path
    })
}

async fn http_get<S>(
    mut stream: S,
    authority: &str,
    path: &str,
    client_key: &SecretToken,
) -> Result<SecretToken>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = format!(
        "GET {path} HTTP/1.1\r\nhost: {authority}\r\nauthorization: Bearer {}\r\naccept: text/plain\r\nconnection: close\r\n\r\n",
        client_key.as_str()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .context("failed to send request to vending endpoint")?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    bail!("vending endpoint response exceeds {MAX_RESPONSE_BYTES} bytes");
                }
            }
            Err(e) => {
                // Some servers close TLS without close_notify right after
                // the response; if we already hold bytes, let the parser
                // judge them instead of failing on the transport error.
                if raw.is_empty() {
                    return Err(e).context("failed to read response from vending endpoint");
                }
                break;
            }
        }
    }
    parse_response(&raw)
}

/// Parse a complete HTTP/1.1 response (status line, headers, body framed by
/// Content-Length, chunked transfer-encoding, or connection close) and
/// extract the token. Pure function over bytes so it is unit-testable
/// without a network.
pub fn parse_response(raw: &[u8]) -> Result<SecretToken> {
    let (header_end, term_len) = crate::http1::find_header_end(raw)
        .context("vending endpoint response has no header terminator")?;
    let head = std::str::from_utf8(&raw[..header_end])
        .context("vending endpoint response headers are not valid UTF-8")?;
    let mut lines = head.split('\n').map(|l| l.trim_end_matches('\r'));
    let status_line = lines.next().unwrap_or("");
    let status: u32 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .with_context(|| {
            format!("vending endpoint returned a malformed status line: {status_line:.60}")
        })?;
    if status != 200 {
        bail!("vending endpoint refused the request (HTTP {status}); check the client key and vendor configuration");
    }
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.parse().ok(),
                "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                    chunked = true;
                }
                _ => {}
            }
        }
    }
    let body_bytes = &raw[header_end + term_len..];
    let body = if chunked {
        crate::http1::decode_chunked(body_bytes, MAX_TOKEN_BYTES, "vending endpoint")?
    } else if let Some(len) = content_length {
        if body_bytes.len() < len {
            bail!("vending endpoint response body is truncated");
        }
        body_bytes[..len].to_vec()
    } else {
        body_bytes.to_vec()
    };
    if body.len() > MAX_TOKEN_BYTES {
        bail!("vendored token exceeds maximum size of {MAX_TOKEN_BYTES} bytes");
    }
    let text = String::from_utf8(body).context("vendored token is not valid UTF-8")?;
    let token = SecretToken::new(text).context("vendored token failed validation")?;
    if token.as_str().chars().any(char::is_whitespace) {
        bail!("vendored token contains whitespace; refusing to use it");
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u32, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn parses_ok_response_and_trims() {
        let tok = parse_response(&resp(200, "  abc.def.ghi\n")).unwrap();
        assert_eq!(tok.as_str(), "abc.def.ghi");
    }

    #[test]
    fn refuses_non_200() {
        let err = parse_response(&resp(401, "nope")).unwrap_err();
        assert!(format!("{err}").contains("HTTP 401"), "{err}");
    }

    #[test]
    fn refuses_whitespace_inside_token() {
        let err = parse_response(&resp(200, "abc def")).unwrap_err();
        assert!(format!("{err}").contains("whitespace"), "{err}");
    }

    #[test]
    fn parses_chunked_body() {
        let raw = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n-world\r\n0\r\n\r\n";
        let tok = parse_response(raw).unwrap();
        assert_eq!(tok.as_str(), "hello-world");
    }

    #[test]
    fn refuses_oversized_body() {
        let big = "a".repeat(MAX_TOKEN_BYTES + 1);
        let err = parse_response(&resp(200, &big)).unwrap_err();
        assert!(format!("{err}").contains("maximum size"), "{err}");
    }

    #[test]
    fn validates_urls() {
        assert!(validate_vendor_url("https://vendor.example.com/dispense", false).is_ok());
        assert!(validate_vendor_url("http://vendor.example.com/", false).is_err());
        assert!(validate_vendor_url("http://127.0.0.1:8787/", true).is_ok());
        assert!(validate_vendor_url("https://user:pass@vendor.example.com/", false).is_err());
        assert!(validate_vendor_url("https://", false).is_err());
    }

    #[test]
    fn host_port_extraction() {
        assert_eq!(
            vendor_host_port("https://v.example.com/dispense").unwrap(),
            ("v.example.com".to_string(), 443)
        );
        assert_eq!(
            vendor_host_port("http://127.0.0.1:8787/x").unwrap(),
            ("127.0.0.1".to_string(), 8787)
        );
        assert_eq!(
            vendor_host_port("https://v.example.com:8443/").unwrap(),
            ("v.example.com".to_string(), 8443)
        );
        assert_eq!(
            vendor_host_port("https://[2001:db8::1]/").unwrap(),
            ("2001:db8::1".to_string(), 443)
        );
        // Out-of-range ports and loose authorities are refused by the
        // shared parser — never a panic, never a pass-through.
        assert!(vendor_host_port("https://v.example.com:99999/").is_err());
        assert!(vendor_host_port("https://v.example.com:abc/").is_err());
        assert!(vendor_host_port("https://2001:db8::1/").is_err());
        assert!(vendor_host_port("https://v example.com/").is_err());
    }

    #[test]
    fn request_path_extraction() {
        assert_eq!(
            request_path("https://v.example.com/a/b?x=1").unwrap(),
            "/a/b?x=1"
        );
        assert_eq!(request_path("https://v.example.com").unwrap(), "/");
        assert_eq!(request_path("https://v.example.com/").unwrap(), "/");
        assert_eq!(request_path("https://v.example.com?x=1").unwrap(), "/?x=1");
        assert_eq!(request_path("https://v.example.com/a#frag").unwrap(), "/a");
        assert!(request_path("https://v.example.com/a\r\nInjected: 1").is_err());
    }
}
