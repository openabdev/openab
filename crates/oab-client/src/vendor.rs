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
//! HTTP CONNECT proxy can reach a public vendor endpoint through it, with
//! TLS end-to-end to the vendor.

use anyhow::{bail, Context, Result};
use std::io;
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
    let path = request_path(vendor_url);

    let resolved = proxy::resolve_proxy(vendor_url, proxy_url, &|name| std::env::var(name).ok())
        .context("invalid proxy configuration for vendor URL")?;

    // Boot-time fetch through an egress proxy can hit a transient
    // transport failure (edge closes the tunneled connection before any
    // byte arrives). Retry transport failures a few times; a completed
    // HTTP response — success or refusal — is never retried.
    const MAX_ATTEMPTS: u32 = 4;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let result = if vendor_url.starts_with("https://") {
            match connect_stream(&host, port, resolved.as_ref()).await {
                Ok(stream) => match tls_connect(stream, &host).await {
                    Ok(tls) => http_get(tls, &host, &path, client_key).await,
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        } else {
            // http:// — only reachable with --allow-insecure-vendor-url.
            match connect_stream(&host, port, resolved.as_ref()).await {
                Ok(stream) => http_get(stream, &host, &path, client_key).await,
                Err(e) => Err(e),
            }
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
        None => TcpStream::connect((host, port))
            .await
            .with_context(|| format!("failed to connect to vending endpoint {host}:{port}")),
    }
}

async fn tls_connect(
    stream: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let connector = crate::tls::connector();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| anyhow::anyhow!("invalid TLS server name for vending endpoint host"))?;
    connector
        .connect(server_name, stream)
        .await
        .context("TLS handshake with vending endpoint failed")
}

/// Extract `(host, port)` from an http/https URL (defaults 443 / 80).
/// (`proxy::gateway_host_port` is ws/wss-shaped, so the vendor fetch needs
/// its own scheme defaults.)
fn vendor_host_port(raw: &str) -> Result<(String, u16)> {
    let (scheme, rest) = raw.split_once("://").context("vendor URL missing scheme")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        bail!("vendor URL missing host");
    }
    if let Some(v6) = authority.strip_prefix('[') {
        let (host, tail) = v6
            .split_once(']')
            .context("vendor URL has an unterminated IPv6 host")?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().context("vendor URL has an invalid port")?,
            None => default_port,
        };
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            Ok((host.to_string(), p.parse().unwrap()))
        }
        _ => Ok((authority.to_string(), default_port)),
    }
}

fn request_path(raw: &str) -> String {
    // Strip scheme and authority; keep path + query. The query is sent to the
    // vendor but never logged by this crate.
    let after_scheme = raw.split("://").nth(1).unwrap_or("");
    match after_scheme.find('/') {
        Some(idx) => {
            let p = &after_scheme[idx..];
            if p.is_empty() {
                "/".to_string()
            } else {
                p.to_string()
            }
        }
        None => "/".to_string(),
    }
}

async fn http_get<S>(
    mut stream: S,
    host: &str,
    path: &str,
    client_key: &SecretToken,
) -> Result<SecretToken>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = format!(
        "GET {path} HTTP/1.1\r\nhost: {host}\r\nauthorization: Bearer {}\r\naccept: text/plain\r\nconnection: close\r\n\r\n",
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
    let (header_end, term_len) =
        find_header_end(raw).context("vending endpoint response has no header terminator")?;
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
        decode_chunked(body_bytes)?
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

/// Locate the end of the header block, tolerating both CRLF and bare-LF
/// terminators (minimal stub servers). Returns (offset, terminator length).
fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((i, 4));
    }
    raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2))
}

fn find_line_end(data: &[u8]) -> Option<(usize, usize)> {
    if let Some(i) = data.windows(2).position(|w| w == b"\r\n") {
        return Some((i, 2));
    }
    data.iter().position(|&b| b == b'\n').map(|i| (i, 1))
}

fn decode_chunked(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let (line_end, term_len) =
            find_line_end(rest).context("malformed chunked body from vending endpoint")?;
        let size_str = std::str::from_utf8(&rest[..line_end])
            .context("chunk size is not UTF-8")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid chunk size {size_str:.20}"))?;
        let body_start = line_end + term_len;
        if size == 0 {
            break;
        }
        if rest.len() < body_start + size {
            bail!("chunked body from vending endpoint is truncated");
        }
        out.extend_from_slice(&rest[body_start..body_start + size]);
        if out.len() > MAX_TOKEN_BYTES {
            bail!("vendored token exceeds maximum size of {MAX_TOKEN_BYTES} bytes");
        }
        rest = &rest[body_start + size..];
        // Skip the trailing CRLF after the chunk data.
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        } else if rest.starts_with(b"\n") {
            rest = &rest[1..];
        }
    }
    Ok(out)
}

// Keep `io` referenced for the AsyncRead bound on generic streams in tests.
#[allow(dead_code)]
fn _assert_io(_: io::Error) {}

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
    }

    #[test]
    fn request_path_extraction() {
        assert_eq!(request_path("https://v.example.com/a/b?x=1"), "/a/b?x=1");
        assert_eq!(request_path("https://v.example.com"), "/");
        assert_eq!(request_path("https://v.example.com/"), "/");
    }
}
