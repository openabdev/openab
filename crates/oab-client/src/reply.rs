//! `oab-client reply` — the gated send path (openab #1663).
//!
//! The agent may only *propose* a reply: it names an inbox offset and the
//! text. This command reads the target event from the daemon-written
//! inbox, takes the author from that record (never from caller input),
//! and sends only if the author is on the trusted-sender list
//! (`trusted_senders.json` in the state dir). Untrusted events are
//! refused before any network call and written to the audit log.
//!
//! The bot token comes from the token source the *daemon* recorded in
//! `client_config.json` (see `client_config`): this command accepts no
//! token-source or proxy flags, so a caller cannot redirect the token
//! fetch — or the vending client key — through the command's own
//! interface. (The guarantee is scoped to the operator's recorded
//! state; `client_config` states the provenance scope plainly.)
//! Every attempt — sent, refused, or lost in transport — appends one
//! line to `reply_audit.jsonl`.

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::client_config::load_client_config;
use crate::gateway::{
    clear_daemon_degraded_reason, record_daemon_degraded_reason, DEGRADED_REASON_VENDOR_AUTH,
};
use crate::inbox::{inbox_path, now_ms, InboxEvent};
use crate::proxy;
use crate::token::{load_token_async, SecretToken, TokenSource};
use crate::trusted::{load_trusted_senders_strict, reply_allowed};

pub const REPLY_AUDIT_FILE: &str = "reply_audit.jsonl";
/// Discord's per-message content cap (chars).
const MAX_CONTENT_CHARS: usize = 2000;
/// Hard cap on the Discord REST response we are willing to read.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

pub const EXIT_SENT: i32 = 0;
pub const EXIT_DENIED: i32 = 2;

/// Find an event by offset in the inbox file. The inbox is append-only
/// JSONL written by the daemon; offsets are stable identities for events.
pub fn find_event(state_dir: &Path, offset: u64) -> Result<Option<InboxEvent>> {
    let path = inbox_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let ev: InboxEvent = serde_json::from_str(line)
            .with_context(|| format!("corrupt inbox line in {}", path.display()))?;
        if ev.offset == offset {
            return Ok(Some(ev));
        }
    }
    Ok(None)
}

fn append_audit(state_dir: &Path, entry: serde_json::Value) -> Result<()> {
    let path = state_dir.join(REPLY_AUDIT_FILE);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    use std::io::Write;
    writeln!(f, "{entry}").with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Audit an attempt outcome on a best-effort basis: used on failure
/// paths, where the original error must reach the caller even if the
/// audit write itself fails (the failure is still logged to stderr).
fn audit_best_effort(
    state_dir: &Path,
    event: &InboxEvent,
    outcome: &str,
    http_status: Option<u32>,
    error: Option<&anyhow::Error>,
) {
    let mut entry = json!({
        "ts_ms": now_ms(),
        "offset": event.offset,
        "message_id": event.message_id,
        "author_id": event.author_id,
        "outcome": outcome,
    });
    if let Some(status) = http_status {
        entry["http_status"] = json!(status);
    }
    if let Some(e) = error {
        entry["error"] = json!(format!("{e:#}"));
    }
    if let Err(ae) = append_audit(state_dir, entry) {
        tracing::warn!(error = %ae, outcome, "failed to write reply audit entry");
    }
}

pub async fn run_reply(state_dir: &Path, offset: u64, content: &str) -> Result<i32> {
    if content.trim().is_empty() {
        bail!("reply content must not be empty");
    }
    if content.chars().count() > MAX_CONTENT_CHARS {
        bail!("reply content exceeds Discord's {MAX_CONTENT_CHARS}-character limit");
    }
    let event = find_event(state_dir, offset)?
        .with_context(|| format!("no inbox event at offset {offset}"))?;

    // The gate: author comes from the stored event; the list comes from
    // the operator-written file, read with secret-file discipline.
    // Neither is caller-controlled.
    let trusted = load_trusted_senders_strict(state_dir)?;
    if !reply_allowed(&event, &trusted) {
        append_audit(
            state_dir,
            json!({
                "ts_ms": now_ms(),
                "offset": event.offset,
                "message_id": event.message_id,
                "author_id": event.author_id,
                "outcome": "denied_untrusted",
            }),
        )?;
        println!(
            "{}",
            json!({
                "status": "denied",
                "reason": "author_not_trusted",
                "offset": event.offset,
                "author_id": event.author_id,
            })
        );
        return Ok(EXIT_DENIED);
    }

    // Past the gate, every failure is audited before the error returns:
    // a send attempt must never escape the audit log (review F4).
    let (cfg, source) = match load_client_config(state_dir)
        .and_then(|c| c.token_source.to_source().map(|s| (c, s)))
    {
        Ok(pair) => pair,
        Err(e) => {
            audit_best_effort(state_dir, &event, "token_fetch_failed", None, Some(&e));
            return Err(e);
        }
    };
    let proxy_url = cfg.proxy_url.as_deref();
    let token = match load_token_with_degraded_tracking(state_dir, &source, proxy_url).await {
        Ok(t) => t,
        Err(e) => {
            audit_best_effort(state_dir, &event, "token_fetch_failed", None, Some(&e));
            return Err(e);
        }
    };
    match post_reply(&token, &event, content, proxy_url).await {
        Ok(PostOutcome::Sent(sent_id)) => {
            append_audit(
                state_dir,
                json!({
                    "ts_ms": now_ms(),
                    "offset": event.offset,
                    "message_id": event.message_id,
                    "author_id": event.author_id,
                    "outcome": "sent",
                    "sent_message_id": sent_id,
                }),
            )?;
            println!(
                "{}",
                json!({
                    "status": "sent",
                    "offset": event.offset,
                    "message_id": sent_id,
                })
            );
            Ok(EXIT_SENT)
        }
        Ok(PostOutcome::Refused(status)) => {
            audit_best_effort(state_dir, &event, "send_failed", Some(status), None);
            bail!("Discord refused the reply (HTTP {status})");
        }
        Err(e) => {
            // Transport died around the send: Discord may or may not have
            // accepted the reply. Audit it as an unknown result so a
            // retry decision is made with that ambiguity on record.
            audit_best_effort(state_dir, &event, "unknown_result", None, Some(&e));
            Err(e)
        }
    }
}

/// `oab-client typing` — fire the channel typing indicator for a stored
/// event. This is the agent's receipt signal: the first thing it does on
/// waking, so the sender sees "typing…" instead of silence while the
/// agent works. No content is sent, so there is no trust decision here —
/// but the channel still comes from the stored event, and the token from
/// the configured source, exactly like `reply`. Discord shows the
/// indicator for ~10s; callers re-fire while work continues.
async fn load_token_with_degraded_tracking(
    state_dir: &Path,
    source: &TokenSource,
    proxy_url: Option<&str>,
) -> Result<SecretToken> {
    match load_token_async(source, proxy_url).await {
        Ok(tok) => {
            if matches!(source, TokenSource::Vendor { .. }) {
                let _ = clear_daemon_degraded_reason(state_dir, DEGRADED_REASON_VENDOR_AUTH);
            }
            Ok(tok)
        }
        Err(err) => {
            if matches!(source, TokenSource::Vendor { .. }) {
                let _ = record_daemon_degraded_reason(
                    state_dir,
                    DEGRADED_REASON_VENDOR_AUTH,
                    now_ms() / 1000,
                );
            }
            Err(err)
        }
    }
}

pub async fn run_typing(state_dir: &Path, offset: u64, sustain_secs: Option<u64>) -> Result<i32> {
    let event = find_event(state_dir, offset)?
        .with_context(|| format!("no inbox event at offset {offset}"))?;
    let cfg = load_client_config(state_dir)?;
    let source = cfg.token_source.to_source()?;
    let proxy_url = cfg.proxy_url.as_deref();
    let token = load_token_with_degraded_tracking(state_dir, &source, proxy_url).await?;
    post_typing(&token, &event, proxy_url).await?;
    println!(
        "{}",
        json!({
            "status": "typing",
            "offset": event.offset,
            "channel_id": event.channel_id,
        })
    );
    if let Some(total) = sustain_secs {
        // Discord's typing indicator lives ~10s; re-fire every 7s until
        // the budget runs out or a reply for this offset lands in the
        // audit log (the natural stop: the answer has been sent). A
        // transient failure mid-loop is tolerated — sustain exists to
        // ride out exactly that latency.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(total);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(7)).await;
            if audit_shows_sent(state_dir, offset) {
                println!(
                    "{}",
                    json!({ "status": "typing_sustain_stopped", "reason": "reply_sent", "offset": offset })
                );
                break;
            }
            if std::time::Instant::now() >= deadline {
                println!(
                    "{}",
                    json!({ "status": "typing_sustain_stopped", "reason": "budget_exhausted", "offset": offset })
                );
                break;
            }
            if let Err(e) = post_typing(&token, &event, proxy_url).await {
                tracing::warn!(error = %e, "typing sustain re-fire failed; continuing");
            }
        }
    }
    Ok(EXIT_SENT)
}

/// Has a reply for `offset` been recorded as sent in the audit log?
pub fn audit_shows_sent(state_dir: &Path, offset: u64) -> bool {
    let path = state_dir.join(REPLY_AUDIT_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    raw.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| {
            v.get("offset").and_then(|o| o.as_u64()) == Some(offset)
                && v.get("outcome").and_then(|o| o.as_str()) == Some("sent")
        })
    })
}

/// Base URL for Discord REST. In release builds this is fixed to
/// Discord: an environment override would let any caller redirect the
/// bot token to an arbitrary origin, so the `OAB_CLIENT_DISCORD_API_BASE`
/// seam exists only in test builds (where it points at a loopback stub).
#[cfg(not(test))]
fn discord_api_base() -> String {
    "https://discord.com/api/v10".to_string()
}

#[cfg(test)]
fn discord_api_base() -> String {
    std::env::var("OAB_CLIENT_DISCORD_API_BASE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://discord.com/api/v10".to_string())
}

/// POST /channels/{id}/typing — expects 204 No Content.
async fn post_typing(
    token: &SecretToken,
    event: &InboxEvent,
    proxy_url: Option<&str>,
) -> Result<()> {
    let url = format!(
        "{}/channels/{}/typing",
        discord_api_base(),
        event.channel_id
    );
    let raw = discord_post(token, &url, None, proxy_url).await?;
    let status = response_status(&raw)?;
    if status != 204 {
        bail!("Discord refused the typing indicator (HTTP {status})");
    }
    Ok(())
}

/// Extract the HTTP status code from a raw response head.
fn response_status(raw: &[u8]) -> Result<u32> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .context("Discord response has no header terminator")?;
    let head = std::str::from_utf8(&raw[..head_end]).context("Discord response head not UTF-8")?;
    head.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("Discord response has a malformed status line")
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Shared HTTPS POST to the Discord REST base through the egress proxy
/// (if any), returning the raw response bytes. `body: None` sends an
/// empty body with no content-type (the typing endpoint takes none).
/// Every stage is time-bounded, like the crate's other transports.
/// Plain http is accepted only for loopback hosts — the local test seam
/// behind `OAB_CLIENT_DISCORD_API_BASE`.
async fn discord_post(
    token: &SecretToken,
    url: &str,
    body: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<Vec<u8>> {
    discord_request("POST", token, url, body, proxy_url, MAX_RESPONSE_BYTES).await
}

pub(crate) async fn discord_request(
    method: &str,
    token: &SecretToken,
    url: &str,
    body: Option<&str>,
    proxy_url: Option<&str>,
    max_response_bytes: usize,
) -> Result<Vec<u8>> {
    let https = url.starts_with("https://");
    let (host, port) = proxy::url_host_port(url)?;
    if !https && !is_loopback_host(&host) {
        bail!("Discord API base must be https:// (http is a loopback-only test seam)");
    }
    let resolved = proxy::resolve_proxy(url, proxy_url, &|name| std::env::var(name).ok())
        .context("invalid proxy configuration for Discord REST")?;
    let stream = match &resolved {
        Some(p) => proxy::connect_tunnel(p, &host, port).await?,
        None => match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        {
            Ok(r) => r.with_context(|| format!("failed to connect to {host}:{port}"))?,
            Err(_) => bail!("timed out connecting to {host}:{port}"),
        },
    };

    // Request path = the URL past its authority.
    let after_scheme = url.split("://").nth(1).unwrap_or("");
    let path = match after_scheme.find('/') {
        Some(idx) => after_scheme[idx..].to_string(),
        None => "/".to_string(),
    };
    if path.chars().any(|c| c.is_ascii_control() || c == ' ') {
        bail!("Discord REST path contains control characters");
    }
    let authority = proxy::format_host_port(&host, port);
    let (content_headers, payload) = match body {
        Some(b) => (
            format!(
                "content-type: application/json\r\ncontent-length: {}\r\n",
                b.len()
            ),
            b,
        ),
        None if method.eq_ignore_ascii_case("POST") => ("content-length: 0\r\n".to_string(), ""),
        None => (String::new(), ""),
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nhost: {authority}\r\nauthorization: Bot {}\r\n{}user-agent: oab-client (https://github.com/openabdev/openab)\r\nconnection: close\r\n\r\n{}",
        token.as_str(),
        content_headers,
        payload
    );

    let exchange = async {
        if https {
            let connector = crate::tls::connector();
            let server_name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|_| anyhow::anyhow!("invalid TLS server name for Discord REST host"))?;
            let mut tls = match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                connector.connect(server_name, stream),
            )
            .await
            {
                Ok(r) => r.context("TLS handshake with Discord failed")?,
                Err(_) => bail!("timed out during TLS handshake with Discord"),
            };
            exchange_on(&mut tls, &request, max_response_bytes).await
        } else {
            let mut plain = stream;
            exchange_on(&mut plain, &request, max_response_bytes).await
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(30), exchange).await {
        Ok(r) => r,
        Err(_) => bail!("timed out during Discord REST exchange with {authority}"),
    }
}

/// Write the request and read the capped response on an open stream.
async fn exchange_on<S>(stream: &mut S, request: &str, max_response_bytes: usize) -> Result<Vec<u8>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    stream
        .write_all(request.as_bytes())
        .await
        .context("failed to send request to Discord")?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > max_response_bytes {
                    bail!("Discord response exceeds {max_response_bytes} bytes");
                }
            }
            Err(e) => {
                if raw.is_empty() {
                    return Err(e).context("failed to read Discord response");
                }
                break;
            }
        }
    }
    Ok(raw)
}

/// Outcome of a reply POST that reached Discord: either the created
/// message's ID, or a definitive HTTP refusal. Transport failures return
/// `Err` instead — their result is genuinely unknown.
enum PostOutcome {
    Sent(String),
    Refused(u32),
}

/// POST the reply to Discord REST as a message_reference reply to the
/// stored event.
async fn post_reply(
    token: &SecretToken,
    event: &InboxEvent,
    content: &str,
    proxy_url: Option<&str>,
) -> Result<PostOutcome> {
    let url = format!(
        "{}/channels/{}/messages",
        discord_api_base(),
        event.channel_id
    );
    let mut reference = json!({
        "message_id": event.message_id,
        "channel_id": event.channel_id,
        "fail_if_not_exists": false,
    });
    if let Some(gid) = &event.guild_id {
        reference["guild_id"] = json!(gid);
    }
    let body = json!({ "content": content, "message_reference": reference }).to_string();
    let raw = discord_post(token, &url, Some(&body), proxy_url).await?;
    let status = response_status(&raw)?;
    if status == 200 || status == 201 {
        Ok(PostOutcome::Sent(parse_post_response(&raw)?))
    } else {
        Ok(PostOutcome::Refused(status))
    }
}

/// Parse the REST response: 200/201 + a JSON body with an `id` is success;
/// anything else is an error that names the HTTP status only (the body may
/// carry API detail but never token material). The body may be framed by
/// Content-Length or chunked transfer-encoding (Discord's edge uses both).
pub(crate) fn decode_http_response(
    raw: &[u8],
    max_bytes: usize,
    label: &str,
) -> Result<(u32, Vec<u8>)> {
    let (head_end, term_len) =
        crate::http1::find_header_end(raw).context("Discord response has no header terminator")?;
    let head = std::str::from_utf8(&raw[..head_end]).context("Discord response head not UTF-8")?;
    let mut lines = head.split('\n').map(|l| l.trim_end_matches('\r'));
    let status: u32 = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("Discord response has a malformed status line")?;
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
    let body_bytes = &raw[head_end + term_len..];
    let body_vec = if chunked {
        crate::http1::decode_chunked(body_bytes, max_bytes, label)?
    } else if let Some(len) = content_length {
        if body_bytes.len() < len {
            bail!("{label} body is truncated");
        }
        body_bytes[..len].to_vec()
    } else {
        body_bytes.to_vec()
    };
    Ok((status, body_vec))
}

pub fn parse_post_response(raw: &[u8]) -> Result<String> {
    let (status, body_vec) =
        decode_http_response(raw, MAX_RESPONSE_BYTES, "Discord reply response")?;
    if status != 200 && status != 201 {
        bail!("Discord refused the reply (HTTP {status})");
    }
    let body: serde_json::Value =
        serde_json::from_slice(&body_vec).context("Discord reply response body is not JSON")?;
    body.get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .context("Discord reply response has no message id")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn audit_shows_sent_matches_offset_and_outcome() {
        let dir =
            std::env::temp_dir().join(format!("oab-client-audit-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(REPLY_AUDIT_FILE),
            "{\"offset\":3,\"outcome\":\"denied_untrusted\"}\n{\"offset\":4,\"outcome\":\"sent\"}\n",
        )
        .unwrap();
        assert!(audit_shows_sent(&dir, 4));
        assert!(!audit_shows_sent(&dir, 3));
        assert!(!audit_shows_sent(&dir, 9));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn response_status_parses_204() {
        assert_eq!(
            response_status(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap(),
            204
        );
        assert_eq!(
            response_status(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n").unwrap(),
            401
        );
    }

    #[test]
    fn parses_created_message_id() {
        let raw = b"HTTP/1.1 201 Created\r\ncontent-type: application/json\r\n\r\n{\"id\":\"123456\",\"content\":\"hi\"}";
        assert_eq!(parse_post_response(raw).unwrap(), "123456");
    }

    #[test]
    fn parses_chunked_created_response() {
        let raw = b"HTTP/1.1 201 Created\r\ntransfer-encoding: chunked\r\n\r\n1b\r\n{\"id\":\"777\",\"content\":\"hi\"}\r\n0\r\n\r\n";
        assert_eq!(parse_post_response(raw).unwrap(), "777");
    }

    #[test]
    fn refuses_error_status() {
        let raw = b"HTTP/1.1 403 Forbidden\r\n\r\n{\"message\":\"Missing Access\"}";
        let err = parse_post_response(raw).unwrap_err();
        assert!(format!("{err}").contains("HTTP 403"), "{err}");
    }

    // ---- Gated-send integration tests (review F6) ----
    //
    // A loopback stub plays both the vending endpoint and the Discord
    // REST base, so the tests prove the *command path* ordering: the
    // trust gate decides before any token fetch or network activity, an
    // empty trusted list refuses, and a failed send is audited.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    const OWNER_ID: &str = "845835116920307722";

    /// Spawn a stub HTTP server. `messages_status` decides the reply
    /// POST outcome (201 = created, anything else = refusal).
    async fn spawn_stub(messages_status: u16) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let hits_conn = hits_task.clone();
                tokio::spawn(async move {
                    hits_conn.fetch_add(1, Ordering::SeqCst);
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    // Read headers, then any content-length body.
                    let mut need = 0usize;
                    loop {
                        match sock.read(&mut chunk).await {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if need == 0 {
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                                        for line in head.lines() {
                                            if let Some((n, v)) = line.split_once(':') {
                                                if n.trim().eq_ignore_ascii_case("content-length") {
                                                    need = pos
                                                        + 4
                                                        + v.trim().parse::<usize>().unwrap_or(0);
                                                }
                                            }
                                        }
                                        if need == 0 {
                                            need = pos + 4;
                                        }
                                    }
                                }
                                if need > 0 && buf.len() >= need {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    let response = if req.contains("/dispense") {
                        "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 13\r\nconnection: close\r\n\r\nstub-bot-token"
                            .to_string()
                    } else if req.contains("/messages") {
                        if messages_status == 201 {
                            "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: 12\r\nconnection: close\r\n\r\n{\"id\":\"999\"}"
                                .to_string()
                        } else {
                            format!(
                                "HTTP/1.1 {messages_status} Error\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                            )
                        }
                    } else if req.contains("/typing") {
                        "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_string()
                    };
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), hits)
    }

    fn write_private(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// Build a state dir with one inbox event by `author`, an optional
    /// trusted file, and a recorded client config whose vendor + REST
    /// base both point at the stub.
    fn gated_state(
        tag: &str,
        author: &str,
        trusted: Option<&[&str]>,
        stub_base: &str,
    ) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oab-client-gated-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ev = InboxEvent {
            offset: 7,
            timestamp: "2026-12-15T00:00:00Z".to_string(),
            kind: None,
            guild_id: Some("g1".to_string()),
            channel_id: "c1".to_string(),
            author_id: author.to_string(),
            author_username: Some("someone".to_string()),
            message_id: "m7".to_string(),
            content: "ping".to_string(),
            reconciled: false,
            emoji_name: None,
            emoji_id: None,
        };
        std::fs::write(
            inbox_path(&dir),
            format!("{}\n", serde_json::to_string(&ev).unwrap()),
        )
        .unwrap();
        if let Some(list) = trusted {
            write_private(
                &crate::trusted::trusted_senders_path(&dir),
                &serde_json::to_string(&list).unwrap(),
            );
        }
        let key_file = dir.join("vendor-key.txt");
        write_private(&key_file, "stub-client-key");
        let source = crate::token::TokenSource::Vendor {
            url: format!("{stub_base}/dispense"),
            key_source: Box::new(crate::token::TokenSource::File(key_file)),
            allow_insecure_url: true,
        };
        crate::client_config::record_client_config_with_daemon(&dir, &source, None, None).unwrap();
        dir
    }

    fn audit_text(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(REPLY_AUDIT_FILE)).unwrap_or_default()
    }

    fn point_rest_at_stub(stub_base: &str) {
        std::env::set_var(
            "OAB_CLIENT_DISCORD_API_BASE",
            format!("{stub_base}/api/v10"),
        );
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }

    #[tokio::test]
    async fn untrusted_reply_exits_before_any_network() {
        let _guard = ENV_LOCK.lock().await;
        let (base, hits) = spawn_stub(201).await;
        point_rest_at_stub(&base);
        let dir = gated_state("untrusted", "999999999999999999", Some(&[OWNER_ID]), &base);
        let code = run_reply(&dir, 7, "hello").await.unwrap();
        assert_eq!(code, EXIT_DENIED);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "gate must precede network");
        assert!(audit_text(&dir).contains("denied_untrusted"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_trusted_list_refuses_through_command_path() {
        let _guard = ENV_LOCK.lock().await;
        let (base, hits) = spawn_stub(201).await;
        point_rest_at_stub(&base);
        let dir = gated_state("empty", OWNER_ID, None, &base);
        let code = run_reply(&dir, 7, "hello").await.unwrap();
        assert_eq!(code, EXIT_DENIED);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn trusted_reply_sends_and_audits() {
        let _guard = ENV_LOCK.lock().await;
        let (base, hits) = spawn_stub(201).await;
        point_rest_at_stub(&base);
        let dir = gated_state("trusted", OWNER_ID, Some(&[OWNER_ID]), &base);
        let code = run_reply(&dir, 7, "hello back").await.unwrap();
        assert_eq!(code, EXIT_SENT);
        assert!(hits.load(Ordering::SeqCst) >= 2, "vendor fetch + REST post");
        let audit = audit_text(&dir);
        assert!(audit.contains("\"outcome\":\"sent\""), "{audit}");
        assert!(audit.contains("\"sent_message_id\":\"999\""), "{audit}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refused_send_is_audited() {
        let _guard = ENV_LOCK.lock().await;
        let (base, _hits) = spawn_stub(500).await;
        point_rest_at_stub(&base);
        let dir = gated_state("refused", OWNER_ID, Some(&[OWNER_ID]), &base);
        let err = run_reply(&dir, 7, "hello").await.unwrap_err();
        assert!(format!("{err}").contains("HTTP 500"), "{err}");
        let audit = audit_text(&dir);
        assert!(audit.contains("\"outcome\":\"send_failed\""), "{audit}");
        assert!(audit.contains("\"http_status\":500"), "{audit}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_event_reads_stored_record() {
        let dir =
            std::env::temp_dir().join(format!("oab-client-reply-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ev = InboxEvent {
            offset: 7,
            timestamp: "2026-12-15T00:00:00Z".to_string(),
            kind: None,
            guild_id: Some("g1".to_string()),
            channel_id: "c1".to_string(),
            author_id: "845835116920307722".to_string(),
            author_username: Some("owner".to_string()),
            message_id: "m7".to_string(),
            content: "ping".to_string(),
            reconciled: false,
            emoji_name: None,
            emoji_id: None,
        };
        std::fs::write(
            inbox_path(&dir),
            format!("{}\n", serde_json::to_string(&ev).unwrap()),
        )
        .unwrap();
        let found = find_event(&dir, 7).unwrap().unwrap();
        assert_eq!(found.author_id, "845835116920307722");
        assert!(find_event(&dir, 8).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn vendor_token_tracking_records_5xx_and_clears_on_200() {
        use crate::gateway::{read_daemon_status, write_daemon_status, DaemonStatus};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::TempDir::new().unwrap();
        write_daemon_status(
            dir.path(),
            &DaemonStatus {
                status: "ready".to_string(),
                pid: std::process::id(),
                pid_start_time: crate::process::process_start_time(std::process::id()),
                session_id: Some("sess-1".to_string()),
                auth_mode: Some("identify".to_string()),
                ready_at: Some("2026-12-20T00:00:00Z".to_string()),
                updated_at: "2026-12-20T00:00:00Z".to_string(),
                degraded_since: None,
                degraded_last_failure_at: None,
                degraded_failure_count: 0,
                degraded_reasons: Vec::new(),
                degraded_reason_states: std::collections::BTreeMap::new(),
            },
        )
        .unwrap();

        let key_path = dir.path().join("vendor.key");
        std::fs::write(&key_path, "test-vendor-key\n").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fail_mode = Arc::new(AtomicBool::new(true));
        let fail_srv = Arc::clone(&fail_mode);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp = if fail_srv.load(Ordering::SeqCst) {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\nfake-bot-token-1"
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let source = TokenSource::Vendor {
            url: format!("http://{addr}/token"),
            key_source: Box::new(TokenSource::File(key_path)),
            allow_insecure_url: true,
        };

        // First 503 records vendor_auth, degraded_since, and count=1.
        assert!(load_token_with_degraded_tracking(dir.path(), &source, None)
            .await
            .is_err());
        let st1 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st1.degraded_reasons, vec!["vendor_auth".to_string()]);
        assert!(st1.degraded_since.is_some());
        assert_eq!(st1.degraded_failure_count, 1);

        // Second 503 preserves degraded_since and increments count=2.
        assert!(load_token_with_degraded_tracking(dir.path(), &source, None)
            .await
            .is_err());
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st2.degraded_since, st1.degraded_since);
        assert_eq!(st2.degraded_failure_count, 2);

        // Subsequent 200 clears degraded state completely.
        fail_mode.store(false, Ordering::SeqCst);
        let tok = load_token_with_degraded_tracking(dir.path(), &source, None)
            .await
            .unwrap();
        assert_eq!(tok.as_str(), "fake-bot-token-1");
        let st3 = read_daemon_status(dir.path()).unwrap();
        assert!(st3.degraded_reasons.is_empty());
        assert_eq!(st3.degraded_since, None);
        assert_eq!(st3.degraded_last_failure_at, None);
        assert_eq!(st3.degraded_failure_count, 0);

        server.abort();
    }

    #[tokio::test]
    async fn run_reply_routes_vendor_degraded_record_and_clear() {
        use crate::client_config::record_client_config_with_daemon;
        use crate::gateway::{read_daemon_status, write_daemon_status, DaemonStatus};
        use crate::trusted::TRUSTED_SENDERS_FILE;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::TempDir::new().unwrap();
        write_daemon_status(
            dir.path(),
            &DaemonStatus {
                status: "ready".to_string(),
                pid: std::process::id(),
                pid_start_time: crate::process::process_start_time(std::process::id()),
                session_id: Some("sess-1".to_string()),
                auth_mode: Some("identify".to_string()),
                ready_at: Some("2026-12-20T00:00:00Z".to_string()),
                updated_at: "2026-12-20T00:00:00Z".to_string(),
                degraded_since: None,
                degraded_last_failure_at: None,
                degraded_failure_count: 0,
                degraded_reasons: Vec::new(),
                degraded_reason_states: std::collections::BTreeMap::new(),
            },
        )
        .unwrap();

        let ev = InboxEvent {
            offset: 1,
            timestamp: "2026-12-20T00:00:00Z".to_string(),
            kind: None,
            guild_id: Some("g1".to_string()),
            channel_id: "c1".to_string(),
            author_id: "845835116920307722".to_string(),
            author_username: Some("owner".to_string()),
            message_id: "m1".to_string(),
            content: "ping".to_string(),
            reconciled: false,
            emoji_name: None,
            emoji_id: None,
        };
        std::fs::write(
            inbox_path(dir.path()),
            format!("{}\n", serde_json::to_string(&ev).unwrap()),
        )
        .unwrap();

        let trusted_path = dir.path().join(TRUSTED_SENDERS_FILE);
        std::fs::write(&trusted_path, r#"["845835116920307722"]"#).unwrap();
        std::fs::set_permissions(&trusted_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let key_path = dir.path().join("vendor.key");
        std::fs::write(&key_path, "test-vendor-key\n").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let fail_mode = Arc::new(AtomicBool::new(true));
        let fail_srv = Arc::clone(&fail_mode);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp = if fail_srv.load(Ordering::SeqCst) {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\nfake-bot-token-1"
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let source = TokenSource::Vendor {
            url: format!("http://{addr}/token"),
            key_source: Box::new(TokenSource::File(key_path)),
            allow_insecure_url: true,
        };
        record_client_config_with_daemon(dir.path(), &source, None, None).unwrap();

        // Through full run_reply path: 503 -> vendor_auth recorded in daemon_status.json.
        assert!(run_reply(dir.path(), 1, "hello").await.is_err());
        let st1 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st1.degraded_reasons, vec!["vendor_auth".to_string()]);
        assert_eq!(
            st1.degraded_reason_states
                .get("vendor_auth")
                .map(|s| s.failure_count),
            Some(1)
        );

        // Through full run_reply path: vendor 200 clears vendor_auth immediately
        // (even if the downstream Discord REST call fails in this offline unit test).
        fail_mode.store(false, Ordering::SeqCst);
        let _ = run_reply(dir.path(), 1, "hello").await;
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert!(st2.degraded_reasons.is_empty());
        assert!(st2.degraded_reason_states.is_empty());
        assert_eq!(st2.degraded_since, None);

        server.abort();
    }
}
