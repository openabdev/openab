//! `oab-client reply` — the gated send path (openab #1663).
//!
//! The agent may only *propose* a reply: it names an inbox offset and the
//! text. This command reads the target event from the daemon-written
//! inbox, takes the author from that record (never from caller input),
//! and sends only if the author is on the trusted-sender list
//! (`trusted_senders.json` in the state dir). Untrusted events are
//! refused before any network call and written to the audit log.
//!
//! The bot token comes from the ordinary token sources (fd / file /
//! vendor, #1662) and is used only inside this process. Every attempt —
//! sent or denied — appends one line to `reply_audit.jsonl`.

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::inbox::{inbox_path, now_ms, InboxEvent};
use crate::proxy;
use crate::token::{load_token_async, SecretToken, TokenSource};
use crate::trusted::{load_trusted_senders, reply_allowed};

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

pub async fn run_reply(
    state_dir: &Path,
    offset: u64,
    content: &str,
    source: &TokenSource,
    proxy_url: Option<&str>,
) -> Result<i32> {
    if content.trim().is_empty() {
        bail!("reply content must not be empty");
    }
    if content.chars().count() > MAX_CONTENT_CHARS {
        bail!("reply content exceeds Discord's {MAX_CONTENT_CHARS}-character limit");
    }
    let event = find_event(state_dir, offset)?
        .with_context(|| format!("no inbox event at offset {offset}"))?;

    // The gate: author comes from the stored event; the list comes from
    // the operator-written file. Neither is caller-controlled.
    let trusted = load_trusted_senders(state_dir, &[])?;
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

    let token = load_token_async(source, proxy_url).await?;
    let sent_id = post_reply(&token, &event, content, proxy_url).await?;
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

/// `oab-client typing` — fire the channel typing indicator for a stored
/// event. This is the agent's receipt signal: the first thing it does on
/// waking, so the sender sees "typing…" instead of silence while the
/// agent works. No content is sent, so there is no trust decision here —
/// but the channel still comes from the stored event, and the token from
/// the configured source, exactly like `reply`. Discord shows the
/// indicator for ~10s; callers re-fire while work continues.
pub async fn run_typing(
    state_dir: &Path,
    offset: u64,
    source: &TokenSource,
    proxy_url: Option<&str>,
    sustain_secs: Option<u64>,
) -> Result<i32> {
    let event = find_event(state_dir, offset)?
        .with_context(|| format!("no inbox event at offset {offset}"))?;
    let token = load_token_async(source, proxy_url).await?;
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
        // audit log (the natural stop: the answer has been sent).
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
            post_typing(&token, &event, proxy_url).await?;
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

/// POST /channels/{id}/typing — expects 204 No Content.
async fn post_typing(
    token: &SecretToken,
    event: &InboxEvent,
    proxy_url: Option<&str>,
) -> Result<()> {
    let url = format!(
        "https://discord.com/api/v10/channels/{}/typing",
        event.channel_id
    );
    let raw = discord_post(token, &url, &event.channel_id, None, proxy_url).await?;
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

/// Shared HTTPS POST to discord.com through the egress proxy (if any),
/// returning the raw response bytes. `body: None` sends an empty body
/// with no content-type (the typing endpoint takes none).
async fn discord_post(
    token: &SecretToken,
    url: &str,
    channel_id: &str,
    body: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<Vec<u8>> {
    let resolved = proxy::resolve_proxy(url, proxy_url, &|name| std::env::var(name).ok())
        .context("invalid proxy configuration for Discord REST")?;
    let stream = match &resolved {
        Some(p) => proxy::connect_tunnel(p, "discord.com", 443).await?,
        None => TcpStream::connect(("discord.com", 443))
            .await
            .context("failed to connect to discord.com:443")?,
    };
    let connector = crate::tls::connector();
    let server_name = rustls::pki_types::ServerName::try_from("discord.com".to_string())
        .map_err(|_| anyhow::anyhow!("invalid TLS server name for discord.com"))?;
    let mut tls = connector
        .connect(server_name, stream)
        .await
        .context("TLS handshake with discord.com failed")?;

    let path = url
        .strip_prefix("https://discord.com")
        .unwrap_or("/api/v10/");
    let (content_headers, payload) = match body {
        Some(b) => (
            format!(
                "content-type: application/json\r\ncontent-length: {}\r\n",
                b.len()
            ),
            b,
        ),
        None => ("content-length: 0\r\n".to_string(), ""),
    };
    let _ = channel_id;
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: discord.com\r\nauthorization: Bot {}\r\n{}user-agent: oab-client (https://github.com/openabdev/openab)\r\nconnection: close\r\n\r\n{}",
        token.as_str(),
        content_headers,
        payload
    );
    tls.write_all(request.as_bytes())
        .await
        .context("failed to send request to Discord")?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match tls.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    bail!("Discord response exceeds {MAX_RESPONSE_BYTES} bytes");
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

/// POST the reply to Discord REST as a message_reference reply to the
/// stored event. Returns the new message's ID.
async fn post_reply(
    token: &SecretToken,
    event: &InboxEvent,
    content: &str,
    proxy_url: Option<&str>,
) -> Result<String> {
    let url = format!(
        "https://discord.com/api/v10/channels/{}/messages",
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
    let raw = discord_post(token, &url, &event.channel_id, Some(&body), proxy_url).await?;
    parse_post_response(&raw)
}

/// Parse the REST response: 200/201 + a JSON body with an `id` is success;
/// anything else is an error that names the HTTP status only (the body may
/// carry API detail but never token material). The body may be framed by
/// Content-Length or chunked transfer-encoding (Discord's edge uses both).
pub fn parse_post_response(raw: &[u8]) -> Result<String> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("Discord response has no header terminator")?;
    let head = std::str::from_utf8(&raw[..head_end]).context("Discord response head not UTF-8")?;
    let mut lines = head.split('\n').map(|l| l.trim_end_matches('\r'));
    let status: u32 = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("Discord response has a malformed status line")?;
    if status != 200 && status != 201 {
        bail!("Discord refused the reply (HTTP {status})");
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
    let body_bytes = &raw[head_end + 4..];
    let body_vec = if chunked {
        decode_chunked(body_bytes)?
    } else if let Some(len) = content_length {
        if body_bytes.len() < len {
            bail!("Discord reply response body is truncated");
        }
        body_bytes[..len].to_vec()
    } else {
        body_bytes.to_vec()
    };
    let body: serde_json::Value =
        serde_json::from_slice(&body_vec).context("Discord reply response body is not JSON")?;
    body.get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .context("Discord reply response has no message id")
}

fn decode_chunked(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let (line_end, term_len) = find_line_end(rest).context("malformed chunked body")?;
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
            bail!("chunked body is truncated");
        }
        out.extend_from_slice(&rest[body_start..body_start + size]);
        if out.len() > MAX_RESPONSE_BYTES {
            bail!("Discord reply response exceeds {MAX_RESPONSE_BYTES} bytes");
        }
        rest = &rest[body_start + size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        } else if rest.starts_with(b"\n") {
            rest = &rest[1..];
        }
    }
    Ok(out)
}

fn find_line_end(data: &[u8]) -> Option<(usize, usize)> {
    if let Some(i) = data.windows(2).position(|w| w == b"\r\n") {
        return Some((i, 2));
    }
    data.iter().position(|&b| b == b'\n').map(|i| (i, 1))
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn find_event_reads_stored_record() {
        let dir =
            std::env::temp_dir().join(format!("oab-client-reply-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ev = InboxEvent {
            offset: 7,
            timestamp: "2026-12-15T00:00:00Z".to_string(),
            guild_id: Some("g1".to_string()),
            channel_id: "c1".to_string(),
            author_id: "845835116920307722".to_string(),
            author_username: Some("owner".to_string()),
            message_id: "m7".to_string(),
            content: "ping".to_string(),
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
}
