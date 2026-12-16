# ADR: `oab-client` Northbound Adapters (Slack and Telegram)

- **Status**: Proposed
- **Issue**: [#1664](https://github.com/openabdev/openab/issues/1664)
- **Related**: [#1650](https://github.com/openabdev/openab/issues/1650), [#1651](https://github.com/openabdev/openab/pull/1651), [#1652](https://github.com/openabdev/openab/pull/1652), [#1665](https://github.com/openabdev/openab/issues/1665)

## Context

`oab-client` shipped its first northbound adapter — Discord Gateway WSS — in `v0.1.0`, along with local `wait`/`ack`, `forward` webhook delivery (`v0.2.0`), HTTP `CONNECT` egress proxy support (`v0.2.0`), token vending, and trusted-sender-gated `reply` (`v0.2.0`).

Operators running agents in sandboxed VMs also need to receive mentions from **Slack** (first) and **Telegram** without opening inbound ports or exposing platform credentials to the agent context.

## Decision

1. **No upfront generic platform trait.** Following the `#1650` precedent, implement Slack as a concrete second northbound adapter alongside Discord (`crates/oab-client/src/gateway.rs`), and extract only genuinely shared primitives (token custody, proxy/TLS dialer, `InboxWriter::append_event_bounded`, platform-namespaced `trusted_senders` check) after the second concrete adapter proves the common shape.
2. **Outbound-only transports.** Both adapters operate strictly over outbound connections (honouring `--proxy-url` / `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` and `tls.rs` trust policy: `webpki-roots` + host native root store) so sandboxed VMs require no public ingress:
   - **Slack**: **Socket Mode** (`POST /api/apps.connections.open` + WebSocket).
   - **Telegram**: **Bot API `getUpdates` long polling** (`POST /bot<token>/getUpdates`).
3. **Platform-scoped identity, idempotency, and inbox contract.** Both adapters write into the same `inbox.jsonl` / `watermark` / `notify.sock` contract via `InboxWriter::append_event_bounded`, while namespacing `trusted_senders` and `forward` `Idempotency-Key` by platform so numeric IDs or per-channel/per-chat message IDs never collide across platforms.

---

## Shared Inbox, Trust, and Idempotency Contracts

### 1. Backwards-compatible `InboxEvent` extension

`InboxEvent` (`crates/oab-client/src/inbox.rs`) remains backwards-compatible with existing Discord `inbox.jsonl` lines by adding optional fields with `#[serde(default, skip_serializing_if = "Option::is_none")]`:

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
    pub thread_ts: Option<String>, // Slack thread_ts only; None for Discord and Telegram
    pub author_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,
    pub message_id: String,
    pub content: String,
}
```

> Note: `InboxWriter::append_event_bounded(&mut self, event: InboxEvent)` is introduced as the generic append entry point shared by `append_message_bounded(&DiscordMessage)` and the Slack/Telegram adapters.

### 2. Platform-to-`InboxEvent` Field Mapping

| Field | Discord | Slack | Telegram |
| --- | --- | --- | --- |
| `platform` | `None` or `"discord"` | `Some("slack")` | `Some("telegram")` |
| `guild_id` | `guild_id` | `team_id` (workspace ID; `scope_id` alias in future phases) | `None` |
| `channel_id` | `channel_id` | `channel` (`C...` / `G...` / `D...`) | `chat.id` (decimal string, e.g. `"-100123456"`) |
| `thread_ts` | `None` | `event.thread_ts` (if present) | `None` (forum `message_thread_id`, if added later, uses a separate `topic_id` field) |
| `author_id` | `author.id` | `event.user` (`U...`), or `event.bot_id` (`B...`) for `bot_message` subtype | `from.id` (decimal string) |
| `author_username` | `author.username` | Optional display/user handle if resolved | `from.username` |
| `message_id` | `id` | `event.ts` (e.g. `"1700000000.000100"`) | `message_id` (decimal string) |
| `content` | `content` | `event.text` | `text` (or `caption`) |

### 3. Platform-namespaced `trusted_senders.json` & `reply_allowed`

Because Telegram `from.id` is a decimal integer in the same syntactic shape as a Discord snowflake, a flat `author_id` list would allow a Telegram ID to authorize a Discord sender (or vice versa).

- `trusted_senders.json` entries are platform-namespaced: `discord:<id>`, `slack:<user_id>`, `telegram:<user_id>`.
- **Legacy bare IDs** (no `:` prefix) match **only** `platform = None | Some("discord")` so existing Discord `trusted_senders.json` files remain valid without migration.
- `reply_allowed(event, trusted)` matches both `(effective_platform(event), event.author_id)`.

### 4. Platform-scoped `forward` `Idempotency-Key`

`forward::idempotency_key` (`crates/oab-client/src/forward.rs`) must be globally unique across platforms:
- **Discord** (`platform = None | Some("discord")`): `discord:<message_id>` (unchanged for existing Discord receivers).
- **Slack** (`platform = Some("slack")`): `slack:<channel_id>:<ts>` (since Slack `ts` is only channel-unique).
- **Telegram** (`platform = Some("telegram")`): `telegram:<chat_id>:<message_id>` (since Telegram `message_id` is only chat-unique).

### 5. Secret-bearing URL Redaction

`proxy::RedactedProxyUrl` strips only `userinfo` and preserves path/query — which would leak Telegram's `/bot<token>/getUpdates` path or Slack Socket Mode's `?ticket=<secret>` query string.

Instead, all secret-bearing endpoint URLs must use a `SecretUrl` type modeled on `forward::WebhookUrl` (whose `Debug` / `Display` / error formatting exposes **only** scheme + host/port, or uses `without_url()` on HTTP client errors). Verification requirement: drive a canary token/ticket through success, DNS/connect/TLS failure, HTTP 401, malformed JSON, and proxy-error paths, asserting no log line or `{err:#}`/`{err:?}` chain contains the secret.

---

## Delivery, Reconnect, Loss, and Duplicate Semantics

### Slack (Socket Mode)
- **Envelope ack ordering**:
  1. Filtered/ignored envelopes (non-whitelisted subtype, failed scope/trust gate) → send Socket Mode `{"envelope_id": "..."}` ack immediately.
  2. Accepted mention envelopes → **`InboxWriter::append_event_bounded` (`fsync`) MUST succeed before sending the Socket Mode envelope ack**.
  3. On `AppendOutcome::DroppedCap` or append I/O error → **do not ack** the envelope (Socket Mode will re-deliver within its retry window; if capacity remains exhausted, the event is lost to this inbox).
- **Double-fire deduplication**: Slack can emit both `app_mention` and `message` (in DMs or overlapping subscriptions) for the same `(channel_id, ts)`. Maintain a bounded in-memory recent-seen set keyed by `(channel_id, ts)` before `append_event_bounded` so a single mention is appended once.
- **Reconnect / loss window**: Socket Mode has no server-side replay buffer. Mentions sent between Socket Mode disconnect and the next `apps.connections.open` WSS `hello` are lost to this inbox.

### Telegram (Bot API `getUpdates`)
- **Offset confirmation ordering**: Telegram confirms updates only on the **next** `getUpdates` request carrying `offset = max(processed_update_id) + 1`.
  - Process a `getUpdates` batch in ascending `update_id` order, calling `append_event_bounded` (`fsync`) for each matched event, and advance `next_offset` only past `fsync`ed updates.
  - On partial batch failure (I/O error or `DroppedCap`), stop advancing `next_offset` at the last `fsync`ed `update_id` so remaining updates are re-fetched on the next poll (relying on `Idempotency-Key = telegram:<chat_id>:<message_id>` for downstream deduplication).
  - Unparseable/poison updates are logged (with `SecretUrl` redaction) and skipped past `next_offset` so one malformed update cannot wedge the queue.
- **Retention & mutual exclusion**: Telegram retains unconfirmed updates for **24 hours**. `getUpdates` is mutually exclusive with an active Telegram webhook (`409 Conflict` if a webhook is set).

---

## Adapter 1: Slack (Socket Mode)

### Transport, Custody & Scopes
- **Transport**: `POST https://slack.com/api/apps.connections.open` (with App-Level Token) → connect to returned `wss://` URL (handled via `SecretUrl`, never logged with `?ticket=`), using `proxy.rs` (`CONNECT`) and `tls.rs` (`webpki-roots` + native roots, `http/1.1` ALPN).
- **Dual-token custody (Phase 2)**: Because `vendor::fetch_token` currently returns a single plain-text `SecretToken`, Phase 2 supplies the App-Level Token (`xapp-...`) via `--app-token-fd N` or `--app-token-file PATH` (`0600`/`0400`, mutually exclusive; `--token-env` is not supported for app tokens), while the Bot Token (`xoxb-...`) uses `--token-fd`, `--token-file`, or `--token-vendor-url` (PoC `--token-env` remains discouraged). `client_config.json` records only the Bot Token source shape (`reply` uses only the Bot Token).
- **Least-privilege Slack scopes**:
  - App-Level Token: `connections:write`.
  - Bot Token: `app_mentions:read` (channel `@mentions`), `im:history` (only when `--allow-dm` is enabled), and `chat:write` (only when `reply` is enabled). `channels:history` / `groups:history` are not required for mention intake.

### Subtype Whitelist, Mention Filtering & Reply
- **Subtype whitelist**: Accept only `subtype: None` (standard user message) and `subtype: Some("bot_message")` (matched against `--trusted-bot` using `bot_id`, recorded in `author_id` when `user` is absent). Ignore `message_changed`, `message_deleted`, `channel_join`, etc.
- **Scope & gate**: `--guild-id` matches `team_id`, `--channel-id` matches `channel`, and `trusted_senders.json` enforces `slack:<user_id>` pre-inbox when non-empty.
- **Reply & typing**: `oab-client reply` calls `POST https://slack.com/api/chat.postMessage` (`channel`, `thread_ts = event.thread_ts.unwrap_or(event.message_id)`, `text`), gated by `trusted_senders.json` (`slack:<user_id>`, file-only, fail-closed) and audited to `reply_audit.jsonl`. `typing` is not applicable on Slack (Slack has no bot typing REST endpoint for standard apps; if `typing` is invoked on a Slack event, fail with a clear unsupported error).

---

## Adapter 2: Telegram (Bot API `getUpdates`)

- **Transport & custody**: Single Bot Token (`<bot_id>:<secret>`) via `--token-fd`, `--token-file` (`0600`/`0400`), or `--token-vendor-url`, wrapped in `SecretToken` and `SecretUrl`.
- **Group privacy mode**: Bots with default Telegram Group Privacy enabled do **not** receive plain `@botname` mentions in groups. Operators must either disable privacy mode via BotFather (`/setprivacy` → `Disable`) or grant the bot group admin visibility.
- **Filtering**: Match `Update.message` (ignore `edited_message`). In groups/supergroups, match `mention` (`@<bot_username>`) or `bot_command` (`/<cmd>@<bot_username>`) entities; in private chats (`chat.type == "private"`), accept when `--allow-dm` is enabled (default `false`). Reject `--guild-id` at startup when `--platform telegram` is selected.
- **Reply / typing**: Telegram `reply` / `typing` (`sendMessage` with 4096-char splitting and `sendChatAction`) is **deferred to a Phase 4b follow-up**; Phase 4 covers northbound intake only.

---

## Migration Path

1. **Phase 1 (Schema, Trust & Idempotency)**: Add `platform` and `thread_ts` to `InboxEvent`, add `InboxWriter::append_event_bounded`, namespace `trusted_senders` (`discord:`/`slack:`/`telegram:` with bare legacy IDs bound to Discord), update `forward::idempotency_key`, and add `SecretUrl`.
2. **Phase 2 (Slack)**: Add `--platform discord|slack` (default `discord`), `--app-token-fd`/`--app-token-file`, `src/slack.rs` (Socket Mode + `chat.postMessage` reply + `(channel_id, ts)` dedupe).
3. **Phase 3 (Extract common helpers)**: Extract proven-shared `ScopeFilter` and `TokenCustody` helpers once Discord + Slack are both working.
4. **Phase 4 (Telegram)**: Add `--platform telegram` and `src/telegram.rs` (`getUpdates` long polling with `SecretUrl` redaction).

## Out of Scope

- A generic `NorthboundAdapter` trait designed before Slack is implemented.
- Slack Events API / Telegram Webhook inbound HTTP servers.
- Telegram `reply`/`typing` (`sendMessage` / `sendChatAction`, deferred to Phase 4b).
