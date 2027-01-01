//! HTTP CONNECT egress-proxy support for the Gateway WebSocket.
//!
//! Cloud-hosted agent runtimes (Muse's VM included) often reach the
//! internet only through an HTTP(S) CONNECT proxy configured via the
//! `HTTPS_PROXY` / `https_proxy` environment variables. `tokio-tungstenite`
//! does not read those variables, so without this module the daemon cannot
//! connect at all in such environments.
//!
//! The proxy is used as a TCP tunnel: after a successful CONNECT, TLS is
//! established to the Discord gateway host inside it using WebPKI roots plus
//! the host's native root store (see `crate::tls`). When a TLS-intercepting
//! proxy presents a CA installed in the host's native store, that proxy is
//! inside the trust base and can inspect traffic; otherwise it never sees
//! plaintext. Proxy
//! credentials (if the proxy URL carries userinfo) are sent only to the
//! proxy itself in the CONNECT request and are never logged.

use anyhow::{bail, Context, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A parsed HTTP proxy endpoint.
///
/// `Debug` is implemented manually: the struct holds the proxy credential
/// (`auth_header`), and no formatting of this type may ever print it.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    /// `Proxy-Authorization` header value (`Basic ...`), if the proxy URL
    /// carried userinfo. Never logged.
    auth_header: Option<String>,
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "auth_header",
                &self.auth_header.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl ProxyConfig {
    /// Parse an `http://[user:pass@]host[:port]` proxy URL.
    /// Only plain `http://` proxies are supported (CONNECT itself is
    /// plaintext; the tunneled WSS traffic stays TLS-encrypted).
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        let Some((scheme, rest)) = split_valid_scheme(raw) else {
            if raw.contains("://") {
                bail!("unsupported proxy URL scheme (only http:// CONNECT proxies are supported)");
            }
            bail!("proxy URL missing scheme (expected http://host[:port])");
        };
        if !scheme.eq_ignore_ascii_case("http") {
            bail!("unsupported proxy URL scheme (only http:// CONNECT proxies are supported)");
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            bail!("proxy URL missing host");
        }

        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((ui, hp)) => (Some(ui), hp),
            None => (None, authority),
        };

        let auth_header = match userinfo {
            Some(ui) if !ui.is_empty() => {
                if ui
                    .chars()
                    .any(|c| c.is_ascii_control() || c.is_whitespace())
                {
                    bail!("proxy URL userinfo contains control or whitespace characters");
                }
                let decoded = percent_decode(ui);
                Some(format!("Basic {}", base64_encode(decoded.as_bytes())))
            }
            _ => None,
        };

        let (host, port) = parse_host_port(hostport, 8080)?;
        if host.is_empty() {
            bail!("proxy URL missing host");
        }
        Ok(Self {
            host,
            port,
            auth_header,
        })
    }

    /// `host:port` of the proxy itself, safe to log (no credentials).
    /// IPv6 literal hosts are bracketed so the result stays dialable.
    pub fn endpoint(&self) -> String {
        format_host_port(&self.host, self.port)
    }
}

/// Format `host:port`, bracketing IPv6 literals (`[::1]:3128`).
pub fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn is_valid_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn split_valid_scheme(raw: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = raw.split_once("://")?;
    is_valid_scheme(scheme).then_some((scheme, rest))
}

fn parse_port_str(p: &str) -> Result<u16> {
    if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
        bail!("invalid port in authority");
    }
    p.parse::<u16>().context("invalid port in authority")
}

/// Strictly parse an authority (`host[:port]` or `[ipv6][:port]`).
/// Rejects ASCII control characters, whitespace, unbracketed IPv6 literals,
/// trailing characters after a closing bracket, and empty or non-numeric ports.
pub(crate) fn parse_host_port(authority: &str, default_port: u16) -> Result<(String, u16)> {
    if authority.is_empty() {
        bail!("authority missing host");
    }
    if authority
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        bail!("authority contains control or whitespace characters");
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            bail!("invalid IPv6 host in authority");
        };
        let host = &rest[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            bail!("invalid IPv6 host in authority");
        }
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            default_port
        } else if let Some(p) = after.strip_prefix(':') {
            parse_port_str(p)?
        } else {
            bail!("unexpected trailing characters after IPv6 host");
        };
        return Ok((host.to_string(), port));
    }
    if authority.contains('[') || authority.contains(']') {
        bail!("unexpected bracket in host");
    }
    if let Some((host, p)) = authority.split_once(':') {
        if host.is_empty() {
            bail!("authority missing host");
        }
        let port = parse_port_str(p)?;
        return Ok((host.to_string(), port));
    }
    Ok((authority.to_string(), default_port))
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
/// Handles scheme-less input too (`user:secret@host:3128`): the authority is
/// everything up to the first `/`, `?` or `#`, with or without a scheme.
pub fn redact_proxy_url(raw: &str) -> String {
    let (prefix, rest) = match split_valid_scheme(raw) {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), raw),
    };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || tail.contains('@') {
        return format!("{prefix}<redacted>");
    }
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    format!("{prefix}{hostport}{tail}")
}

/// Extract `(host, port)` from a gateway URL (`wss://` default 443, `ws://` 80).
pub fn gateway_host_port(raw: &str) -> Result<(String, u16)> {
    let Some((scheme, rest)) = split_valid_scheme(raw) else {
        bail!("gateway URL missing or invalid scheme");
    };
    let default_port = if scheme.eq_ignore_ascii_case("wss") {
        443
    } else if scheme.eq_ignore_ascii_case("ws") {
        80
    } else {
        bail!("unsupported gateway URL scheme '{scheme}' (expected wss://)");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        bail!("gateway URL missing host or contains userinfo");
    }
    parse_host_port(authority, default_port)
}

/// Extract `(host, port)` from an http/https URL (defaults 443 / 80).
/// The non-Gateway HTTPS clients (vending fetch, Discord REST) resolve
/// their proxy through `resolve_proxy`, which needs the target authority
/// for `NO_PROXY` evaluation on https URLs too.
pub fn url_host_port(raw: &str) -> Result<(String, u16)> {
    let Some((scheme, rest)) = raw.split_once("://") else {
        bail!("URL missing scheme");
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        bail!("unsupported URL scheme '{scheme}' (expected http/https)");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        bail!("URL missing host or contains userinfo");
    }
    parse_host_port(authority, default_port)
}

/// Host/port of any URL this crate dials, for `NO_PROXY` evaluation:
/// ws/wss URLs go through the Gateway parser, http/https through
/// `url_host_port`.
fn target_host_port(raw: &str) -> Result<(String, u16)> {
    let scheme = raw.split("://").next().unwrap_or("");
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        url_host_port(raw)
    } else {
        gateway_host_port(raw)
    }
}

fn parse_no_proxy_entry(entry: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = entry.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let after = &rest[end + 1..];
        if after.is_empty() {
            return Some((host, None));
        }
        let p = after.strip_prefix(':')?;
        let port = parse_port_str(p).ok()?;
        return Some((host, Some(port)));
    }
    if entry.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some((entry, None));
    }
    if let Some((host, p)) = entry.split_once(':') {
        if host.is_empty() {
            return None;
        }
        let port = parse_port_str(p).ok()?;
        return Some((host, Some(port)));
    }
    Some((entry, None))
}

/// Does `NO_PROXY` bypass the proxy for `(host, port)`?
/// Entries are comma/space separated; matching is case-insensitive, a
/// leading dot matches subdomains, a bare entry matches the host itself and
/// its subdomains, a `:port` suffix scopes the match to that port, IPv6
/// literals (bracketed or bare) are matched as literals, and `*` matches
/// everything. CIDR entries are not supported.
pub fn no_proxy_matches(no_proxy: &str, host: &str, port: u16) -> bool {
    let target_host = host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host.trim())
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let target_ipv6 = target_host.parse::<std::net::Ipv6Addr>().ok();

    for entry in no_proxy.split([',', ' ']) {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let Some((entry_host, entry_port)) = parse_no_proxy_entry(&entry) else {
            continue;
        };
        if let Some(ep) = entry_port {
            if ep != port {
                continue;
            }
        }
        if let Ok(entry_ip) = entry_host.parse::<std::net::Ipv6Addr>() {
            if target_ipv6 == Some(entry_ip) {
                return true;
            }
            continue;
        }
        if target_ipv6.is_some() {
            continue;
        }
        let entry_host = entry_host.trim_start_matches('.').trim_end_matches('.');
        if entry_host.is_empty() {
            continue;
        }
        if target_host == entry_host || target_host.ends_with(&format!(".{entry_host}")) {
            return true;
        }
    }
    false
}

/// Look up an env var, treating present-but-empty (or whitespace-only)
/// values as unset. Sandboxes commonly export empty proxy variables; an
/// empty value must never block fall-through to the next variable.
fn env_nonempty(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolve the effective proxy for a gateway URL.
///
/// Precedence: explicit `--proxy-url` flag > `HTTPS_PROXY` > `https_proxy` >
/// `HTTP_PROXY` > `http_proxy`; empty values count as unset at every step.
/// Returns `None` when no proxy is configured, or when `NO_PROXY` /
/// `no_proxy` bypasses the proxy for the gateway host. An explicit
/// `--proxy-url` is the operator's direct instruction and is **not**
/// bypassed by ambient `NO_PROXY`; an env-derived proxy that is bypassed
/// is logged, so the egress choice is never silent.
pub fn resolve_proxy(
    gateway_url: &str,
    explicit: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<ProxyConfig>> {
    let (raw, from_flag) = match explicit {
        Some(v) if !v.trim().is_empty() => (Some(v.trim().to_string()), true),
        _ => (
            ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
                .iter()
                .find_map(|name| env_nonempty(env, name)),
            false,
        ),
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    if !from_flag {
        let (host, port) = target_host_port(gateway_url)?;
        let no_proxy = env_nonempty(env, "NO_PROXY")
            .or_else(|| env_nonempty(env, "no_proxy"))
            .unwrap_or_default();
        if no_proxy_matches(&no_proxy, &host, port) {
            tracing::info!(
                gateway_host = %host,
                "NO_PROXY bypasses the environment proxy for this gateway; connecting directly"
            );
            return Ok(None);
        }
    }
    Ok(Some(ProxyConfig::parse(&raw)?))
}

/// Typed error returned when an HTTP CONNECT proxy explicitly rejects the
/// tunnel request with `407 Proxy Authentication Required`.
///
/// Unlike transient transport failures or a silent CONNECT close/EOF, a 407
/// indicates the proxy credential held in this process's environment (or
/// `--proxy-url`) is stale or rejected. Long-lived processes cannot refresh
/// inherited environment variables in-process, so callers should surface this
/// as a non-retriable proxy-auth condition and exit for fresh-environment
/// respawn while preserving `gateway_session.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAuthError {
    pub proxy_endpoint: String,
    pub target: String,
    pub status: u16,
}

impl std::fmt::Display for ProxyAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "proxy CONNECT failed: proxy at {} refused tunnel to {} (HTTP {} Proxy Authentication Required)",
            self.proxy_endpoint, self.target, self.status
        )
    }
}

impl std::error::Error for ProxyAuthError {}

/// Default bound for each stage of tunnel establishment (TCP connect,
/// CONNECT write, CONNECT response). The caller additionally bounds the
/// whole establishment (tunnel + TLS + WebSocket handshake) end-to-end.
const CONNECT_STAGE_TIMEOUT: Duration = Duration::from_secs(15);

/// Open a TCP tunnel through the proxy to `target_host:target_port` using
/// HTTP CONNECT. On success the returned stream is positioned at the first
/// byte after the proxy's final response headers, ready for the TLS
/// handshake.
pub async fn connect_tunnel(
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    connect_tunnel_with_timeout(proxy, target_host, target_port, CONNECT_STAGE_TIMEOUT).await
}

async fn connect_tunnel_with_timeout(
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
    stage_timeout: Duration,
) -> Result<TcpStream> {
    let target = format_host_port(target_host, target_port);
    let mut stream =
        match tokio::time::timeout(stage_timeout, TcpStream::connect(proxy.endpoint())).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                return Err(err).with_context(|| {
                    format!(
                        "proxy CONNECT failed: cannot reach proxy at {}",
                        proxy.endpoint()
                    )
                })
            }
            Err(_) => bail!(
                "proxy CONNECT failed: timed out connecting to proxy at {}",
                proxy.endpoint()
            ),
        };

    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = &proxy.auth_header {
        request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    request.push_str("\r\n");
    match tokio::time::timeout(stage_timeout, stream.write_all(request.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            return Err(err).context("proxy CONNECT failed: cannot send CONNECT request")
        }
        Err(_) => bail!("proxy CONNECT failed: timed out sending CONNECT request"),
    }

    // Read response header blocks byte-by-byte so no tunneled bytes are
    // consumed. Informational (1xx) blocks precede the final response and
    // are consumed and discarded (RFC 9110 §15.2); any 2xx final response
    // switches to tunnel mode (RFC 9110 §9.3.6). The whole exchange shares
    // one deadline and one header budget across all blocks.
    let mut header: Vec<u8> = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    let mut total_read: usize = 0;
    let read_responses = async {
        loop {
            header.clear();
            while !header.ends_with(b"\r\n\r\n") {
                total_read += 1;
                if total_read > 32 * 1024 {
                    bail!("proxy CONNECT failed: response headers too large");
                }
                let n = stream.read(&mut byte).await.map_err(|err| {
                    anyhow::Error::new(err).context(format!(
                        "proxy CONNECT failed: error reading response from proxy at {}",
                        proxy.endpoint()
                    ))
                })?;
                if n == 0 {
                    bail!("proxy CONNECT failed: proxy closed the connection");
                }
                header.push(byte[0]);
            }
            let header_text = String::from_utf8_lossy(&header);
            let status_line = header_text.lines().next().unwrap_or("").to_string();
            let status: u16 = {
                let mut parts = status_line.split_whitespace();
                let version = parts.next().unwrap_or("");
                let status_tok = parts.next().unwrap_or("");
                if version.starts_with("HTTP/")
                    && status_tok.len() == 3
                    && status_tok.bytes().all(|b| b.is_ascii_digit())
                {
                    status_tok.parse().unwrap_or(0)
                } else {
                    0
                }
            };
            match status {
                100..=199 => continue,
                200..=299 => return anyhow::Ok(()),
                407 => {
                    return Err(ProxyAuthError {
                        proxy_endpoint: proxy.endpoint(),
                        target: target.clone(),
                        status,
                    }
                    .into());
                }
                _ => bail!(
                    "proxy CONNECT failed: proxy at {} refused tunnel to {target} (HTTP {status})",
                    proxy.endpoint()
                ),
            }
        }
    };
    match tokio::time::timeout(stage_timeout, read_responses).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        Err(_) => bail!("proxy CONNECT failed: timed out waiting for proxy response"),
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
        // F3: malformed proxy authorities must fail at parse time.
        assert!(ProxyConfig::parse("http://proxy.example:abc").is_err());
        assert!(ProxyConfig::parse("http://proxy.example:").is_err());
        assert!(ProxyConfig::parse("http://[::1]x:3128").is_err());
        assert!(ProxyConfig::parse("http://[::1]:abc").is_err());
        assert!(ProxyConfig::parse("http://::1").is_err());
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
        assert!(no_proxy_matches(
            "gateway.discord.gg",
            "gateway.discord.gg",
            443
        ));
        assert!(no_proxy_matches(".discord.gg", "gateway.discord.gg", 443));
        assert!(no_proxy_matches("discord.gg", "gateway.discord.gg", 443));
        assert!(no_proxy_matches("*", "anything.example.com", 443));
        assert!(no_proxy_matches(
            "localhost, gateway.discord.gg:443",
            "gateway.discord.gg",
            443
        ));
        assert!(!no_proxy_matches(
            "gateway.discord.gg:8443",
            "gateway.discord.gg",
            443
        ));
        assert!(!no_proxy_matches("example.com", "gateway.discord.gg", 443));
        assert!(!no_proxy_matches("", "gateway.discord.gg", 443));
        assert!(!no_proxy_matches(
            "discord.gg.evil.com",
            "gateway.discord.gg",
            443
        ));
        // IPv6 literals (bracketed and bare) and port-scoped IPv6.
        assert!(no_proxy_matches("::1", "::1", 443));
        assert!(no_proxy_matches("[::1]", "::1", 443));
        assert!(no_proxy_matches("[::1]:443", "::1", 443));
        assert!(!no_proxy_matches("[::1]:8443", "::1", 443));
        assert!(no_proxy_matches("2001:db8::1", "2001:db8::1", 443));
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

    #[test]
    fn debug_and_errors_never_leak_credentials() {
        let p = ProxyConfig::parse("http://user:topsecret@proxy.example.com:3128").unwrap();
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("topsecret"), "{dbg}");
        assert!(!dbg.contains("Basic"), "{dbg}");
        // Scheme-less and malformed inputs must not leak credentials across
        // either the error chain or redact_proxy_url.
        for bad in [
            "user:topsecret@proxy.example.com:3128",
            "//user:topsecret@proxy.example.com:3128",
            "http:///user:topsecret@proxy.example.com:3128",
            "user:topsecret@evil://proxy",
        ] {
            let redacted = redact_proxy_url(bad);
            assert!(
                !redacted.contains("topsecret"),
                "redact_proxy_url({bad:?}) leaked: {redacted}"
            );
            let err = ProxyConfig::parse(bad).unwrap_err();
            let alt = format!("{err:#}");
            let dbg = format!("{err:?}");
            assert!(!alt.contains("topsecret"), "{bad:?} -> {alt}");
            assert!(!dbg.contains("topsecret"), "{bad:?} -> {dbg}");
        }
    }

    #[test]
    fn userinfo_rejects_control_chars_and_whitespace_and_accepts_valid_userinfo() {
        for bad in [
            "http://user:pass\r\nX-Injected: yes@proxy.example.com:3128",
            "http://user:pass\n@proxy.example.com:3128",
            "http://user:pa ss@proxy.example.com:3128",
            "http://us\ter:pass@proxy.example.com:3128",
        ] {
            assert!(ProxyConfig::parse(bad).is_err(), "expected err for {bad:?}");
        }

        let valid = ProxyConfig::parse("http://alice:s3cr3t_!@proxy.example.com:3128").unwrap();
        assert_eq!(valid.endpoint(), "proxy.example.com:3128");
        assert_eq!(
            valid.auth_header.as_deref(),
            Some("Basic YWxpY2U6czNjcjN0XyE=")
        );
    }

    #[test]
    fn gateway_host_port_rejects_control_chars_and_malformed_authorities() {
        for bad in [
            "wss://gateway.discord.gg:443\r\nX-Injected: yes/?v=10&encoding=json",
            "wss://gateway.discord.gg\n/?v=10",
            "wss://gateway.discord.gg /?v=10",
            "wss://gateway.discord.gg:/?v=10",
            "wss://gateway.discord.gg:abc/?v=10",
            "wss://::1/?v=10",
            "wss://[::1]x:443/?v=10",
        ] {
            assert!(gateway_host_port(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn redact_strips_schemeless_userinfo() {
        assert_eq!(
            redact_proxy_url("user:secret@proxy.example.com:3128"),
            "proxy.example.com:3128"
        );
    }

    #[test]
    fn ipv6_endpoint_is_bracketed() {
        let p = ProxyConfig::parse("http://[::1]:3128").unwrap();
        assert_eq!(p.endpoint(), "[::1]:3128");
        assert_eq!(format_host_port("::1", 443), "[::1]:443");
        assert_eq!(format_host_port("example.com", 443), "example.com:443");
    }

    #[test]
    fn resolve_empty_env_values_fall_through() {
        // Empty HTTPS_PROXY must not shadow a valid http_proxy.
        let env = env_from(&[
            ("HTTPS_PROXY", ""),
            ("http_proxy", "http://lower-proxy:3128"),
        ]);
        let p = resolve_proxy("wss://gateway.discord.gg/?v=10", None, &env)
            .unwrap()
            .unwrap();
        assert_eq!(p.endpoint(), "lower-proxy:3128");

        // Empty NO_PROXY must not shadow a valid no_proxy.
        let env = env_from(&[
            ("HTTPS_PROXY", "http://env-proxy:3128"),
            ("NO_PROXY", ""),
            ("no_proxy", "gateway.discord.gg"),
        ]);
        assert!(resolve_proxy("wss://gateway.discord.gg/?v=10", None, &env)
            .unwrap()
            .is_none());
    }

    #[test]
    fn resolve_explicit_proxy_ignores_no_proxy() {
        let env = env_from(&[("NO_PROXY", "gateway.discord.gg")]);
        let p = resolve_proxy(
            "wss://gateway.discord.gg/?v=10",
            Some("http://flag-proxy:9000"),
            &env,
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.endpoint(), "flag-proxy:9000");
    }

    #[tokio::test]
    async fn connect_tunnel_consumes_interim_100_then_200() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(
                b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 Connection Established\r\n\r\n",
            )
            .await
            .unwrap();
            let mut one = [0u8; 1];
            sock.read_exact(&mut one).await.unwrap();
            sock.write_all(&one).await.unwrap();
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let mut tunnel = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap();
        tunnel.write_all(b"y").await.unwrap();
        let mut out = [0u8; 1];
        tunnel.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"y");
    }

    #[tokio::test]
    async fn connect_tunnel_accepts_204_and_preserves_tunnel_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            // 204 + the first tunnel byte sent in the same flush: the byte
            // belongs to the tunnel stream and must reach the caller.
            sock.write_all(b"HTTP/1.1 204 No Content\r\n\r\nZ")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let mut tunnel = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap();
        let mut out = [0u8; 1];
        tunnel.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"Z");
    }

    #[tokio::test]
    async fn connect_tunnel_stalled_proxy_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            // Hold the connection open without ever answering CONNECT.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let err = connect_tunnel_with_timeout(
            &proxy,
            "gateway.discord.gg",
            443,
            Duration::from_millis(300),
        )
        .await
        .unwrap_err();
        assert!(format!("{err}").contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn connect_tunnel_reset_mid_response_keeps_proxy_context() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Read only one byte of the CONNECT request, then drop the
            // socket: closing with unread data in the receive buffer makes
            // the kernel answer RST, so the client's pending read fails
            // with ConnectionReset instead of a clean EOF.
            let mut one = [0u8; 1];
            sock.read_exact(&mut one).await.unwrap();
            drop(sock);
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let err = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("proxy CONNECT failed"), "{msg}");
        assert!(msg.contains(&proxy.endpoint()), "{msg}");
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

    #[tokio::test]
    async fn connect_tunnel_classifies_407_as_typed_proxy_auth_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = ProxyConfig::parse(&format!("http://stale:cred@{proxy_addr}")).unwrap();
        let err = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap_err();
        let auth_err = err
            .downcast_ref::<ProxyAuthError>()
            .expect("HTTP 407 must return typed ProxyAuthError");
        assert_eq!(auth_err.status, 407);
        assert_eq!(auth_err.proxy_endpoint, proxy.endpoint());
        assert_eq!(auth_err.target, "gateway.discord.gg:443");
        let msg = format!("{err}");
        let dbg = format!("{err:?}");
        let b64_auth = base64_encode(b"stale:cred");
        assert!(msg.contains("407"), "{msg}");
        assert!(msg.contains("Proxy Authentication Required"), "{msg}");
        for rendered in [msg.as_str(), dbg.as_str()] {
            assert!(
                !rendered.contains("stale"),
                "must never leak proxy username: {rendered}"
            );
            assert!(
                !rendered.contains("cred"),
                "must never leak proxy password: {rendered}"
            );
            assert!(
                !rendered.contains(&b64_auth),
                "must never leak base64 Proxy-Authorization material: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn connect_tunnel_silent_eof_is_not_proxy_auth_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            // Close without sending HTTP response headers (silent recycle/EOF).
            drop(sock);
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let err = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<ProxyAuthError>().is_none(),
            "silent CONNECT EOF must not be classified as ProxyAuthError: {err}"
        );
        assert!(
            format!("{err}").contains("proxy closed the connection"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn connect_tunnel_rejects_malformed_0407_status_without_proxy_auth_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 0407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let err = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<ProxyAuthError>().is_none(),
            "malformed HTTP/1.1 0407 must not be classified as ProxyAuthError: {err}"
        );
    }

    #[tokio::test]
    async fn connect_tunnel_rejects_bogus_version_407_without_proxy_auth_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"BOGUS 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = ProxyConfig::parse(&format!("http://{proxy_addr}")).unwrap();
        let err = connect_tunnel(&proxy, "gateway.discord.gg", 443)
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<ProxyAuthError>().is_none(),
            "malformed BOGUS 407 must not be classified as ProxyAuthError: {err}"
        );
    }
}
