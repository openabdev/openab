# ADR: `oab-client` MCP Events Southbound Surface

- **Status**: Proposed
- **Issue**: [#1665](https://github.com/openabdev/openab/issues/1665)
- **Related**: [#1650](https://github.com/openabdev/openab/issues/1650), [#1652](https://github.com/openabdev/openab/pull/1652), [#1664](https://github.com/openabdev/openab/issues/1664)

## Context

`oab-client` currently exposes two southbound inbox consumption surfaces:
1. **`wait` + `ack`**: UDS-signaled local file consumption (`inbox.jsonl` + `watermark`), used by polling/hook-based runtimes such as Muse.
2. **`forward`** (`#1652`): Generic ordered, at-least-once HTTPS webhook delivery for webhook-woken runtimes.

Runtimes that natively implement **MCP Events** (ChatGPT, Dots) discover subscribable event types via MCP (`events/list`), register a callback URL via `events/subscribe`, and expect delivery as a **Standard Webhooks HMAC-signed POST** rather than polling or streaming.

## Decision

Add an **`mcp-events`** southbound surface to `oab-client` that:
1. Implements the MCP Events JSON-RPC control methods (`events/list`, `events/subscribe`, `events/unsubscribe`).
2. Delivers matched `inbox.jsonl` events as **Standard Webhooks** (`webhook-id`, `webhook-timestamp`, `webhook-signature`) signed HTTPS POSTs to the subscribed callback URL.
3. Reuses the existing `forward` delivery invariants: ordered, **at-least-once** delivery where `watermark` advances **only** after the receiver returns a `2xx` HTTP response, and mutual exclusion with `wait` and `forward` via `waiter.lock`.
4. Keeps `forward` as the generic webhook path for runtimes without MCP Events, and models **MCP Tasks** (used by Duet per field reports) as a separate future surface rather than overloading `mcp-events`.

---

## Southbound Wake Surface Comparison

| Runtime | Wake / Receive Mechanism | `oab-client` Surface |
| --- | --- | --- |
| Muse | Local UDS wakeup / poller | `wait` + `ack` |
| Grok Bot / generic webhook | Generic HTTPS webhook push | `forward` |
| ChatGPT / Dots | MCP Events (`events/list`, `events/subscribe`, `events/unsubscribe`) + Standard Webhooks HMAC POST | **`mcp-events`** *(this ADR)* |
| Duet | MCP Tasks (long-running MCP task as a wait) | Separate future `mcp-tasks` adapter *(not scheduled)* |

---

## Interface & Protocol Contract

### 1. Event Catalog (`events/list`)

Initial event type exposed from `inbox.jsonl`:
- **`message.created`**: Emitted for each accepted `InboxEvent` written by `oab-client daemon` (regardless of northbound platform — Discord, Slack, or Telegram).
  - Payload schema maps `InboxEvent` (`offset`, `timestamp`, `platform`, `guild_id`, `channel_id`, `thread_ts`, `author_id`, `author_username`, `message_id`, `content`).

Future event types (e.g., `approval.requested`, `reaction.added`) can be appended to the catalog without breaking existing `message.created` subscribers.

### 2. Subscription Lifecycle (`events/subscribe` / `events/unsubscribe`)

- **`events/subscribe`**:
  - Inputs: `event_types` (non-empty subset of catalog, e.g. `["message.created"]`), `callback_url` (HTTPS URL).
  - Validation:
    - `callback_url` must be `https://` (no plaintext `http://`), must not contain embedded `userinfo` credentials, and must pass the operator's callback allowlist (`--allowed-callback-host` / prefix) to prevent SSRF / arbitrary egress redirection.
    - Reject malformed URLs with redacted error messages (never echo raw URLs or secrets).
  - Persistence: Persist active subscription metadata (`subscription_id`, `event_types`, `callback_url`, `created_at`) to `<state-dir>/mcp_events_subscriptions.json` (`0600`, atomic write-and-rename). **Never** persist the signing secret in this file.
  - Returns: `{ "subscription_id": "<uuid-or-opaque-id>" }`.
- **`events/unsubscribe`**:
  - Inputs: `subscription_id`.
  - Removes the subscription from `mcp_events_subscriptions.json` and stops delivery for that subscription.

### 3. Signed Webhook Delivery (Standard Webhooks HMAC)

For each unread `InboxEvent` at `offset > watermark` matching an active subscription:

- **Headers**:
  - `content-type: application/json`
  - `webhook-id: oab_<offset>_<subscription_id>` (deterministic per `(subscription_id, offset)` so retries are idempotent for the receiver)
  - `webhook-timestamp: <unix_seconds>`
  - `webhook-signature: v1,<base64(HMAC-SHA256(signing_secret, "{webhook-id}.{webhook-timestamp}.{raw_body}"))>`
- **Body**: JSON envelope containing `type` (`"message.created"`), `id` (`webhook-id`), `timestamp`, and `data` (`InboxEvent`).
- **Transport**: Uses `crates/oab-client/src/proxy.rs` and `tls.rs` (HTTP `CONNECT` egress proxy + `http/1.1` ALPN, respecting `NO_PROXY`).

---

## Secret Custody & Security Invariants

1. **Out-of-band signing secret**: Provisioned via `--signing-secret-fd N` or `--signing-secret-file PATH` (`0600` regular file, owner-checked, symlink/FIFO refused), held in RAM-only `SecretToken`. Never logged, never written to `client_config.json` or `mcp_events_subscriptions.json`, and never returned over MCP (`events/list` / `events/subscribe`).
2. **Callback URL governance**: Operators pin allowed callback hosts/prefixes at process startup (`--allowed-callback-host` / `--allowed-callback-prefix`) so an MCP caller cannot redirect inbox events to an unapproved host.
3. **Consumer mutual exclusion**: `mcp-events` acquires `waiter.lock` (same lock discipline as `wait` and `forward`) so two consumers never advance `watermark` concurrently or split events.

---

## Delivery & Watermark Semantics

- **Ordered, at-least-once**: Events are delivered in strictly ascending `offset` order (`crates/oab-client/src/forward.rs` pattern).
- **Watermark advancement**: `watermark` advances to `event.offset` **only** after the callback endpoint returns a `2xx` status code. Transient transport errors or `5xx`/`429` responses retry with bounded exponential backoff without advancing `watermark`.
- **In-flight tracking**: Reuses `InFlightState` (`in_flight.json`) so supervisor `hook-check` / restart recovery sees whether a delivery was interrupted mid-flight.

---

## Migration Path

1. **Phase 1 (MCP control surface)**: Add `oab-client mcp-events` subcommand (or `mcp-events` mode) implementing `events/list`, `events/subscribe`, `events/unsubscribe` and `mcp_events_subscriptions.json` (`0600`) with callback URL allowlist validation.
2. **Phase 2 (Signed delivery loop)**: Add Standard Webhooks HMAC-SHA256 signer (`--signing-secret-fd` / `--signing-secret-file`) and delivery loop sharing `InboxWriter` watermark/ack, `waiter.lock`, `proxy.rs`, and `tls.rs`.
3. **Phase 3 (Deferred — Duet MCP Tasks)**: Keep `mcp-tasks` separate; evaluate only if/when Duet publishes official MCP Tasks specifications.

## Out of Scope

- Replacing `forward` (remains the generic webhook path) or `wait`/`ack`.
- Implementing Duet's MCP Tasks wake primitive inside `mcp-events`.
- Polling or SSE streaming delivery inside `mcp-events` (explicitly unsupported by MCP Events).
