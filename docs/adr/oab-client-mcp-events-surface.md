# ADR: `oab-client` MCP Events Southbound Surface

- **Status**: Proposed
- **Issue**: [#1665](https://github.com/openabdev/openab/issues/1665)
- **Related**: [#1650](https://github.com/openabdev/openab/issues/1650), [#1652](https://github.com/openabdev/openab/pull/1652), [#1664](https://github.com/openabdev/openab/issues/1664)

## Context

`oab-client` currently exposes two southbound inbox consumption surfaces:
1. **`wait` + `ack`**: UDS-signaled local file consumption (`inbox.jsonl` + `watermark`), used by polling/hook-based runtimes such as Muse.
2. **`forward`** (`#1652`): Generic ordered, at-least-once HTTPS webhook delivery for webhook-woken runtimes.

Runtimes such as **ChatGPT / Dots** natively implement the **official MCP Events protocol** (`events/list`, `events/subscribe`, `events/unsubscribe` + Standard Webhooks HMAC-SHA256 signed POST delivery). ChatGPT's integration supports neither polling nor SSE streaming (though the broader MCP Events draft includes poll and push modes).

## Decision

Add an **`mcp-events`** southbound surface to `oab-client` implementing the **official MCP Events wire contract**:
1. Expose an **authenticated Streamable HTTP** MCP JSON-RPC endpoint advertising `capabilities.events`, implementing `events/list`, `events/subscribe`, and `events/unsubscribe`.
2. Perform the signed **verification challenge** on `events/subscribe` before activating a subscription (`-32015 CallbackEndpointError` on failure).
3. Deliver matched `inbox.jsonl` events using the official envelope (`eventId`, `name`, `timestamp`, `data`, `cursor`) signed with each subscription's `delivery.secret` (Standard Webhooks `whsec_<base64>`).
4. Track **per-subscription durable cursors** so multiple subscriptions never block or lose each other's events, while keeping `forward` as the generic webhook path and **MCP Tasks** (used by Duet per field reports) as a separate future `mcp-tasks` surface.

---

## Southbound Wake Surface Comparison

| Runtime | Wake / Receive Mechanism | `oab-client` Surface |
| --- | --- | --- |
| Muse | Local UDS wakeup / poller | `wait` + `ack` |
| Grok Bot / generic webhook | Generic HTTPS webhook push | `forward` |
| ChatGPT / Dots | Official MCP Events (`events/list`, `events/subscribe`, `events/unsubscribe`) + Standard Webhooks HMAC POST | **`mcp-events`** *(this ADR)* |
| Duet | MCP Tasks (long-running MCP task as a wait) | Separate future `mcp-tasks` adapter *(not scheduled)* |

---

## Transport, Authentication & Principal Isolation

- **Endpoint**: `oab-client mcp-events` runs a Streamable HTTP JSON-RPC listener (bound to loopback by default, fronted by the operator's TLS/Tailscale/OAuth/Access reverse proxy, or protected by a configured bearer token).
- **Principal binding**: Every authenticated request resolves a `principal` string. Subscriptions are scoped to `(principal, subscriptionId)` — `events/unsubscribe` and subscription refresh/secret rotation require a matching `principal` (refused with an auth error otherwise).

---

## Official MCP Events Wire Contract

### 1. Capability Advertisement & `events/list`
- `initialize` advertises `capabilities.events` (push delivery).
- `events/list` returns the catalog containing `message.created` with its JSON schema.
- Payload `data` maps `InboxEvent` (`offset`, `timestamp`, `guild_id`, `channel_id`, `author_id`, `author_username`, `message_id`, `content` — plus optional `platform`/`thread_ts` once `#1664` lands).

### 2. `events/subscribe` & Verification Challenge
- **Request params**: `{ "name": "message.created", "arguments": { ... }, "delivery": { "url": "https://...", "secret": "whsec_..." }, "cursor": null | "<offset>" }`.
- **Verification challenge**: Before persisting or activating the subscription, send a signed, single-use, short-lived verification challenge POST to `delivery.url`. If verification fails (non-2xx, timeout, SSRF check failure, or challenge mismatch), return JSON-RPC **`-32015 CallbackEndpointError`** without persisting anything.
- **Response**: `{ "subscriptionId": "<id>", "refreshBefore": "<iso8601>", "expiresAt": "<iso8601>" }`.
- **Cursor semantics**: `cursor: null` (or omitted) starts from the **current inbox tip** (future events only). An explicit numeric `cursor` replays `offset > cursor` from `inbox.jsonl` (within retained history).

### 3. `events/unsubscribe`
- **Request params**: `{ "subscriptionId": "<id>" }`.
- Verifies `principal` ownership, removes the subscription from disk, and stops delivery.

### 4. Signed Webhook Delivery (Standard Webhooks)
- **Headers**:
  - `content-type: application/json`
  - `webhook-id: oab_<offset>_<subscriptionId>`
  - `webhook-timestamp: <unix_seconds>`
  - `webhook-signature: v1,<base64(HMAC-SHA256(decoded_key, "{webhook-id}.{webhook-timestamp}.{raw_body}"))>`
    where `decoded_key` is the base64-decoded 24–64 byte key after the `whsec_` prefix.
- **Body envelope**:
  ```json
  {
    "eventId": "oab_<offset>_<subscriptionId>",
    "name": "message.created",
    "timestamp": "<iso8601>",
    "data": { "...": "InboxEvent fields" },
    "cursor": "<offset>"
  }
  ```
  (Top-level `type` is reserved for protocol control and is not used.)

---

## Per-Subscription Cursors, Locks & Failure Semantics

- **Per-subscription cursor isolation**: Each subscription persists its own `cursor` (last `2xx`-acked `offset`) in `mcp_events_cursors.json` (`0600`). Subscription A (`2xx`) and Subscription B (`503`) advance independently — B's failures neither block A nor lose B's events.
- **Locks & compaction**:
  - `waiter.lock` enforces consumer mutual exclusion with `wait` and `forward` (note: `WatermarkLock` serializes `watermark` writes; `InFlightState` in `in_flight.json` is written by the active consumer, not `daemon`).
  - `mcp-events` advances the global `watermark` (under `WatermarkLock`) only to `min(cursor)` across active subscriptions so `daemon` capacity compaction never deletes events still pending for an active subscription.
- **Retry vs. terminal failure**:
  - **Retry** (bounded exponential backoff): transient transport errors, `408`, `429` (honouring `Retry-After`), and `5xx`.
  - **Terminal failure** (stop retrying for that subscription, do not advance cursor, mark subscription failed/paused): `4xx` other than `408`/`429`, invalid `whsec_` key, or HTTP redirects (`301`/`302`/`307`/`308`).

---

## Secret Custody, SSRF & Persistence Hardening

1. **Per-subscription secret custody**: `delivery.secret` (`whsec_...`) is stored in a `0600` secret store (`mcp_events_secrets.json`, separate from `mcp_events_subscriptions.json` or encrypted/external store) so persisted subscriptions remain signable across restarts. Secrets are held in `SecretToken` in RAM, never logged, and never returned over MCP.
2. **SSRF & URL redaction**:
   - Note: `forward.rs` uses a direct `reqwest` client (not `proxy.rs`/`tls.rs`). Callback delivery in `mcp-events` explicitly specifies no-redirect, `https://`-only, no `userinfo`/fragments, host canonicalization (case/trailing-dot/IDNA) against `--allowed-callback-host`, and **delivery-time DNS resolution** rejecting private/loopback/link-local/ULA/IPv4-mapped IPv6 addresses (`127.0.0.0/8`, `169.254.0.0/16`, `::1`, `fc00::/7`, etc.) on **both** verification-challenge and delivery paths. (Any intentional internal callback requires an explicit operator opt-in flag.)
   - Callback URLs are wrapped in a `WebhookUrl`-style redactor (`scheme + host/port` only; never log query strings or full URLs).
3. **Persistence & corruption**: All writes to `mcp_events_subscriptions.json`, `mcp_events_secrets.json`, and `mcp_events_cursors.json` are serialized under an internal mutex/lock and written atomically (`temp` + `fsync` + `rename`, `0600`). On startup, malformed, truncated, or unknown-version files **fail closed** (quarantine a copy and refuse startup — never silently zero subscriptions).

---

## Migration Path

1. **Phase 1 (Authenticated Streamable HTTP + Control Surface)**: Add `oab-client mcp-events` listener with principal auth, `capabilities.events`, `events/list`, `events/subscribe` (with verification challenge + `-32015`), `events/unsubscribe`, and fail-closed `0600` persistence.
2. **Phase 2 (Per-subscription Signed Delivery)**: Add `whsec_` base64 HMAC-SHA256 signer, SSRF-hardened delivery loop, per-subscription cursors, `waiter.lock`, and `min(cursor)` `WatermarkLock` advancement.
3. **Phase 3 (Deferred — Duet MCP Tasks)**: Keep `mcp-tasks` separate; evaluate only if/when Duet publishes official MCP Tasks specifications.

## Out of Scope

- Replacing `forward` or `wait`/`ack`.
- Implementing Duet's MCP Tasks wake primitive inside `mcp-events`.
- Polling or SSE streaming delivery inside `mcp-events` (unsupported by ChatGPT's MCP Events integration).
