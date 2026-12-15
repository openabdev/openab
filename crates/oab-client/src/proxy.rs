//! HTTP CONNECT egress-proxy support for the Gateway WebSocket.
//!
//! Cloud-hosted agent runtimes (Muse's VM included) often reach the
//! internet only through an HTTP(S) CONNECT proxy configured via the
//! `HTTPS_PROXY` / `https_proxy` environment variables. `tokio-tungstenite`
//! does not read those variables, so without this module the daemon cannot
//! connect at all in such environments.
//!
//! The proxy is used purely as a TCP tunnel: after a successful CONNECT the
//! TLS session is established end-to-end with the Discord gateway host, so
//! the proxy never sees plaintext and never becomes a trust anchor. Proxy
//! credentials (if the proxy URL carries userinfo) are sent only to the
//! proxy itself in the CONNECT request and are never logged.

use anyhow::{bail, Context, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A parsed HTTP proxy endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    /// `Proxy-Authorization` header value (`Basic ...`), if the proxy URL
    /// carried userinfo. Never logged.
    auth_header: Option<String>,
}

impl ProxyConfig {
    /// Parse an `http://[user:pass@]host[:port]` proxy URL.
    /// Only plain `http://` proxies are supported (CONNECT itself is
    /// plaintext; the tunneled WSS traffic stays TLS-encrypted).
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        let Some((scheme, rest)) = raw.split_once("://") else {
            bail!("proxy URL missing scheme: {}", redact_proxy_url(raw));
        };
        if !scheme.eq_ignore_ascii_case("http") {
            bail!(
                "unsupported proxy URL scheme '{scheme}' (only http:// CONNECT proxies are supported)"
            );
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            bail!("proxy URL missing host: {}", redact_proxy_url(raw));
        }

        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((ui, hp)) => (Some(ui), hp),
            None => (None, authority),
        };

        let auth_header = match userinfo {
            Some(ui) if !ui.is_empty() => {
                let decoded = percent_decode(ui);
                Some(format!("Basic {}", base64_encode(decoded.as_bytes())))
            }
            _ => None,
        };

        let (host, port) = parse_host_port(hostport, 8080)?;
        if host.is_empty() {
            bail!("proxy URL missing host: {}", redact_proxy_url(raw));
        }
        Ok(Self {
            host,
            port,
            auth_header,
        })
    }

    /// `host:port` of the proxy itself, safe to log (no credentials).
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn parse_host_port(authority: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal: [::1]:3128
        let Some(end) = rest.find(']') else {
            bail!("invalid IPv6 host in proxy URL");
        };
        let host = &rest[..end];
        let port = match rest[end + 1..].strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .with_context(|| format!("invalid proxy port '{p}'"))?,
            None => default_port,
        };
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            let port = p
                .parse::<u16>()
                .with_context(|| format!("invalid proxy port '{p}'"))?;
            Ok((host.to_string(), port))
        }
        _ => Ok((authority.to_string(), default_port)),
    }
}

/// Minimal standard-alphabet base64 encoder (keeps the crate dependency-free).
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Strip any userinfo from a proxy URL so it is safe to put in error messages.
pub fn redact_proxy_url(raw: &str) -> String {
    match raw.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, tail) = match rest.find(['/', '?', '#']) {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, ""),
            };
            let hostport = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{hostport}{tail}")
        }
        None => raw.to_string(),
    }
}

/// Extract `(host, port)` from a gateway URL (`wss://` default 443, `ws://` 80).
pub fn gateway_host_port(raw: &str) -> Result<(String, u16)> {
    let Some((scheme, rest)) = raw.split_once("://") else {
        bail!("gateway URL missing scheme: {raw}");
    };
    let default_port = if scheme.eq_ignore_ascii_case("wss") {
        443
    } else {
        80
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        bail!("gateway URL missing host: {raw}");
    }
    parse_host_port(authority, default_port)
}

/// Does `NO_PROXY` bypass the proxy for `host`?
/// Entries are comma/space separated; matching is case-insensitive, a
/// leading dot matches subdomains, a bare entry matches the host itself and
/// its subdomains, and `*` matches everything.
pub fn no_proxy_matches(no_proxy: &str, host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    for entry in no_proxy.split([',', ' ']) {
        let entry = entry.trim().trim_end_matches('.').to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        // Strip an optional :port suffix from the entry.
        let entry_host = match entry.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => h.to_string(),
            _ => entry.clone(),
        };
        let entry_host = entry_host.trim_start_matches('.');
        if host == entry_host || host.ends_with(&format!(".{entry_host}")) {
            return true;
        }
    }
    false
}

/// Resolve the effective proxy for a gateway URL.
///
/// Precedence: explicit `--proxy-url` flag > `HTTPS_PROXY` > `https_proxy` >
/// `HTTP_PROXY` > `http_proxy`. Returns `None` when no proxy is configured
/// or when `NO_PROXY` / `no_proxy` bypasses the proxy for the gateway host.
pub fn resolve_proxy(
    gateway_url: &str,
    explicit: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<ProxyConfig>> {
    let raw = match explicit {
        Some(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
            .iter()
            .find_map(|name| env(name))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let (host, _port) = gateway_host_port(gateway_url)?;
    let no_proxy = env("NO_PROXY")
        .or_else(|| env("no_proxy"))
        .unwrap_or_default();
    if no_proxy_matches(&no_proxy, &host) {
        return Ok(None);
    }
    Ok(Some(ProxyConfig::parse(&raw)?))
}

/// Open a TCP tunnel through the proxy to `target_host:target_port` using
/// HTTP CONNECT. On success the returned stream is positioned at the first
/// byte after the proxy's response headers, ready for the TLS handshake.
pub async fn connect_tunnel(
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let target = format!("{target_host}:{target_port}");
    let mut stream = TcpStream::connect(proxy.endpoint())
        .await
        .with_context(|| {
            format!(
                "proxy CONNECT failed: cannot reach proxy at {}",
                proxy.endpoint()
            )
        })?;

    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = &proxy.auth_header {
        request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .context("proxy CONNECT failed: cannot send CONNECT request")?;

    // Read the response header block byte-by-byte so no tunneled bytes are consumed.
    let mut header = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    let read_header = async {
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() > 16 * 1024 {
                bail!("proxy CONNECT failed: response headers too large");
            }
            let n = stream.read(&mut byte).await?;
            if n == 0 {
                bail!("proxy CONNECT failed: proxy closed the connection");
            }
            header.push(byte[0]);
        }
        anyhow::Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(15), read_header).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        Err(_) => bail!("proxy CONNECT failed: timed out waiting for proxy response"),
    }

    let header_text = String::from_utf8_lossy(&header);
    let status_line = header_text.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 200 {
        bail!(
            "proxy CONNECT failed: proxy at {} refused tunnel to {target} (HTTP {status})",
            proxy.endpoint()
        );
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn parse_proxy_url_variants() {
        let p = ProxyConfig::parse("http://127.0.0.1:3128").unwrap();
        assert_eq!(p.endpoint(), "127.0.0.1:3128");
        assert!(p.auth_header.is_none());

        let p = ProxyConfig::parse("http://proxy.example.com").unwrap();
        assert_eq!(p.endpoint(), "proxy.example.com:8080");

        let p = ProxyConfig::parse("http://user:secret@proxy.example.com:3128").unwrap();
        assert_eq!(p.endpoint(), "proxy.example.com:3128");
        assert!(p.auth_header.is_some());
        // Credentials must never appear in the endpoint string.
        assert!(!p.endpoint().contains("secret"));

        assert!(ProxyConfig::parse("socks5://127.0.0.1:1080").is_err());
        assert!(ProxyConfig::parse("127.0.0.1:3128").is_err());
    }

    #[test]
    fn redact_strips_userinfo() {
        assert_eq!(
            redact_proxy_url("http://user:secret@proxy.example.com:3128/path"),
            "http://proxy.example.com:3128/path"
        );
        assert_eq!(
            redact_proxy_url("http://proxy.example.com:3128"),
            "http://proxy.example.com:3128"
        );
    }

    #[test]
    fn no_proxy_matching_rules() {
        assert!(no_proxy_matches("gateway.discord.gg", "gateway.discord.gg"));
        assert!(no_proxy_matches(".discord.gg", "gateway.discord.gg"));
        assert!(no_proxy_matches("discord.gg", "gateway.discord.gg"));
        assert!(no_proxy_matches("*", "anything.example.com"));
        assert!(no_proxy_matches(
            "localhost, gateway.discord.gg:443",
            "gateway.discord.gg"
        ));
        assert!(!no_proxy_matches("example.com", "gateway.discord.gg"));
        assert!(!no_proxy_matches("", "gateway.discord.gg"));
        assert!(!no_proxy_matches(
            "discord.gg.evil.com",
            "gateway.discord.gg"
        ));
    }

    #[test]
    fn resolve_prefers_explicit_then_https_env() {
        let env = env_from(&[
            ("HTTPS_PROXY", "http://env-proxy:3128"),
            ("https_proxy", "http://lower-proxy:3128"),
        ]);
        let p = resolve_proxy(
            "wss://gateway.discord.gg/?v=10",
            Some("http://flag-proxy:9000"),
            &env,
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.endpoint(), "flag-proxy:9000");

        let p = resolve_proxy("wss://gateway.discord.gg/?v=10", None, &env)
            .unwrap()
            .unwrap();
        assert_eq!(p.endpoint(), "env-proxy:3128");
    }

    #[test]
    fn resolve_honors_no_proxy_and_empty_env() {
        let env = env_from(&[
            ("HTTPS_PROXY", "http://env-proxy:3128"),
            ("NO_PROXY", "gateway.discord.gg"),
        ]);
        assert!(resolve_proxy("wss://gateway.discord.gg/?v=10", None, &env)
            .unwrap()
            .is_none());

        let env = env_from(&[]);
        assert!(resolve_proxy("wss://gateway.discord.gg/?v=10", None, &env)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn connect_tunnel_succeeds_against_stub_proxy() {
        // Stub proxy: accept one connection, expect a CONNECT request for the
        // target, reply 200, then echo one byte back through the tunnel.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                buf.push(b[0]);
            }
            let req = String::from_utf8_lossy(&buf).to_string();
            assert!(req.starts_with("CONNECT gateway.discord.gg:443 HTTP/1.1"));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            // Echo one byte to prove the tunnel is a clean byte stream.
            let mut one = [0u8; 1];
            sock.read_exact(&mut one).await.unwrap();
            sock.write_all(&one).await.unwrap();
            req
        });

        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let mut tunnel = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap();
        tunnel.write_all(b"x").await.unwrap();
        let mut out = [0u8; 1];
        tunnel.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"x");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_tunnel_reports_refusal_distinctly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let err = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("proxy CONNECT failed"), "{err}");
    }
}
