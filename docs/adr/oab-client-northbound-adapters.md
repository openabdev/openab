# ADR: `oab-client` Northbound Adapters (Slack and Telegram)

- **Status**: Proposed
- **Issue**: [#1664](https://github.com/openabdev/openab/issues/1664)
- **Related**: [#1650](https://github.com/openabdev/openab/issues/1650), [#1651](https://github.com/openabdev/openab/pull/1651), [#1652](https://github.com/openabdev/openab/pull/1652), [#1665](https://github.com/openabdev/openab/issues/1665)

## Context

`oab-client` shipped its first northbound adapter — Discord Gateway WSS — in `v0.1.0`, along with local `wait`/`ack`, `forward` webhook delivery (`v0.2.0`), HTTP `CONNECT` egress proxy support (`v0.2.0`), token vending, and trusted-sender-gated `reply`/`typing` (`v0.2.0`).

Operators running agents in sandboxed VMs also need to receive mentions from **Slack** (first) and **Telegram** without opening inbound ports or exposing platform credentials to the agent context.

## Decision

1. **No upfront generic platform trait.** Following the `#1650` precedent, implement Slack as a concrete second northbound adapter alongside Discord (`crates/oab-client/src/gateway.rs`), and extract only genuinely shared primitives (e.g., token custody, proxy/TLS dialer, `InboxWriter` append, pre-inbox trusted-sender filter) after the second concrete adapter proves the common shape.
2. **Outbound-only transports.** Both adapters must operate strictly over outbound connections (honouring `--proxy-url` / `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY`) so sandboxed VMs require no public ingress:
   - **Slack**: **Socket Mode** (`POST /api/apps.connections.open` + WebSocket).
   - **Telegram**: **Bot API `getUpdates` long polling** (`POST /bot<token>/getUpdates`).
3. **Unchanged inbox and surface contract.** Both adapters write into the same `inbox.jsonl` / `watermark` / `notify.sock` contract via `InboxWriter`, so `wait`, `ack`, `hook-check`, `forward`, and future surfaces (such as `mcp-events`, `#1665`) work identically regardless of platform.

---

## Shared Inbox Schema Evolution

`InboxEvent` (`crates/oab-client/src/inbox.rs`) remains backwards-compatible with existing Discord `inbox.jsonl` files by adding optional fields with `#[serde(default, skip_serializing_if = "Option::is_none")]`:

```rust
pub struct InboxEvent {
    pub offset: u64,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>, // None => "discord" for legacy lines; "slack" | "telegram"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>, // Discord guild_id or Slack team_id; None for Telegram
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_ts: Option<String>, // Slack thread_ts (when event is inside a thread)
    pub author_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,
    pub message_id: String,
    pub content: String,
}
```

### Platform-to-`InboxEvent` Field Mapping

| Field | Discord | Slack | Telegram |
| --- | --- | --- | --- |
| `platform` | `None` or `"discord"` | `Some("slack")` | `Some("telegram")` |
| `guild_id` | `guild_id` | `team_id` (workspace ID) | `None` |
| `channel_id` | `channel_id` | `channel` (`C...` / `G...` / `D...`) | `chat.id` (decimal string, e.g. `"-100123456"`) |
| `thread_ts` | `None` | `event.thread_ts` (if present) | `None` (or `message_thread_id` if forum topic) |
| `author_id` | `author.id` | `event.user` (`U...`) | `from.id` (decimal string) |
| `author_username` | `author.username` | Optional display/user handle if resolved | `from.username` |
| `message_id` | `id` | `event.ts` (e.g. `"1700000000.000100"`) | `message_id` (decimal string) |
| `content` | `content` | `event.text` | `text` (or `caption`) |

---

## Adapter 1: Slack (Socket Mode)

### Transport & Lifecycle
- **Why Socket Mode over Events API**: Events API requires a public HTTPS webhook endpoint; Socket Mode opens an outbound WSS tunnel via `POST https://slack.com/api/apps.connections.open` using an App-Level Token (`xapp-...`) and acknowledges envelopes (`{"envelope_id": "..."}`) over the WebSocket.
- **Proxy & TLS**: Reuses `crates/oab-client/src/proxy.rs` and `tls.rs` (HTTP `CONNECT` + `http/1.1` ALPN) for both the `apps.connections.open` HTTPS call and the returned `wss://` Socket Mode connection.
- **Reconnect / Disconnect**: Slack Socket Mode sends `disconnect` frames (`reason: "refresh_requested"`, etc.) before closing; the adapter reconnects by calling `apps.connections.open` again with bounded backoff.

### Credentials & Custody
Slack Socket Mode requires **two** credentials:
1. **App-Level Token** (`xapp-...`, scope `connections:write`) — for `apps.connections.open`.
2. **Bot Token** (`xoxb-...`, scopes `app_mentions:read`, `channels:history`, `groups:history`, `im:history`, `chat:write`) — for `auth.test` (resolving `bot_user_id` at startup if `--bot-id` is omitted) and `reply` (`chat.postMessage`).

Custody rules (identical to Discord):
- Tokens are held in `SecretToken` (RAM-only, `Debug` redacted), supplied via `--token-fd` / `--token-file` (`0600`) / `--token-vendor-url` (with `--app-token-fd` / `--app-token-file` or a structured vending payload for Socket Mode).
- Never written to `inbox.jsonl`, `client_config.json`, or logs; never forwarded to the agent.

### Mention Filtering & Pre-Inbox Gate
- **Inbound events**: Handle `events_api` envelopes wrapping `app_mention` (channels) and `message` (DMs when `--allow-dm` is enabled, or channel messages containing `<@BOT_USER_ID>`). Ignore `bot_id` / self-messages unless `--trusted-bot` is configured.
- **Scope filters**: `--guild-id` matches Slack `team_id`, `--channel-id` matches `channel`, `--allowed-author` matches `user`, and `trusted_senders.json` / `--trusted-sender` applies the pre-inbox trusted gate when non-empty.
- **Reply path (`oab-client reply`)**: Calls `POST https://slack.com/api/chat.postMessage` with `channel` and `thread_ts` (defaulting to `event.thread_ts.unwrap_or(event.message_id)`), gated by `trusted_senders.json` (file-only, fail-closed) and audited to `reply_audit.jsonl`.

---

## Adapter 2: Telegram (Bot API `getUpdates`)

### Transport & Lifecycle
- **Why `getUpdates` long polling over Webhook**: Webhooks require an inbound HTTPS listener; `POST https://api.telegram.org/bot<token>/getUpdates` (`timeout=25`) is outbound-only and works through the existing HTTP `CONNECT` proxy.
- **Cursor discipline**: The polling loop tracks `next_offset = max(update_id) + 1` in RAM and passes `offset` on each `getUpdates` call so Telegram's server-side queue advances only after `InboxWriter::append` (`fsync`) succeeds.
- **Token redaction invariant**: Because Telegram's Bot API embeds `<token>` in the URL path (`/bot<token>/getUpdates`), **all** error chains, tracing fields, and `ProxyConfig` / HTTP client logs must redact the URL path before formatting (same zero-leak discipline as `RedactedProxyUrl`).

### Credentials & Custody
- Single **Bot Token** (`<bot_id>:<secret>`), supplied via `--token-fd`, `--token-file` (`0600`), or `--token-vendor-url` into `SecretToken`.

### Mention Filtering & Pre-Inbox Gate
- **Inbound events**: Inspect `Update.message` (and optionally `Update.edited_message`? No — ignore edits to match Discord `MESSAGE_CREATE`-only semantics).
  - In group/supergroup chats: match `message.entities` of type `mention` (`@<bot_username>`) or `bot_command` (`/<cmd>@<bot_username>`).
  - In private chats (`chat.type == "private"`): accept when `--allow-dm` is enabled.
- **Scope filters**: `--channel-id` matches `chat.id`, `--allowed-author` matches `from.id`, and `trusted_senders.json` applies the pre-inbox gate when non-empty. (`--guild-id` is not applicable on Telegram; fail startup if `--guild-id` is passed with `--platform telegram` rather than silently ignoring it.)

---

## Migration Path

1. **Phase 1 (Schema)**: Add `platform: Option<String>` and `thread_ts: Option<String>` to `InboxEvent` with backwards-compatible serde defaults.
2. **Phase 2 (Slack)**: Add `--platform discord|slack` (default `discord`) and `src/slack.rs` implementing Socket Mode + `chat.postMessage` reply, reusing `InboxWriter`, `proxy`, `tls`, `token`, `vendor`, and `trusted`.
3. **Phase 3 (Extract common helpers)**: Refactor only the proven-shared pieces (`ScopeFilter`, `InboxAppend`, `SecretToken` redaction) into shared helpers once Discord + Slack are both working.
4. **Phase 4 (Telegram)**: Add `--platform telegram` and `src/telegram.rs` implementing `getUpdates` long polling with URL-path token redaction.

## Out of Scope

- A generic `NorthboundAdapter` trait designed before Slack is implemented.
- Slack Events API / Telegram Webhook inbound HTTP servers.
- Changing southbound surfaces (`wait`, `ack`, `hook-check`, `forward`, or `mcp-events`).
