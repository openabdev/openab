# oab-client

A Discord Gateway client that turns bot mentions into a local, file-based
inbox for an agent — and lets the agent answer through a sender-gated reply
command. The bot token never has to live on the agent's host: it can be
vended per boot (and per send) by a **Secret Vending Machine**, so the
agent process handles the credential only in RAM, only inside the client,
and never in its own context.

![oab-client wake chain: how a Discord mention bubbles up to the agent](docs/bubble-up.gif)

*The wake chain: the daemon files mentions into a local inbox and knocks the
waiter's socket; a five-second runtime hook supervises the whole chain, and
the woken agent re-arms the next wait.*

```mermaid
flowchart TB
    Operator(["Trusted sender<br/>(operator)"])
    Stranger(["Anyone else"])

    subgraph Discord["Discord"]
        GW["Gateway · WSS"]
        REST["REST API"]
    end

    subgraph Cloudflare["Cloudflare"]
        Worker["Secret Vending Machine<br/>Worker · GET /dispense"]
        Secret[("Bot token<br/>Worker Secret binding")]
        Pending[("Pending request<br/>Durable Object")]
        Worker --- Secret
        Worker --- Pending
    end

    subgraph Host["Agent host (sandboxed VM, home machine, …)"]
        Daemon["oab-client daemon"]
        Inbox[("inbox.jsonl")]
        Agent["Agent session"]
        Reply["oab-client reply / typing"]
        Audit[("reply_audit.jsonl")]
        List[("trusted_senders.json")]
    end

    Operator -->|"mention, or reply with ping"| GW
    Stranger -->|"mention"| GW
    GW -->|"MESSAGE_CREATE"| Daemon
    Daemon -->|"1 · request token at boot<br/>Bearer client key"| Worker
    Worker -.->|"notify: approval request"| Operator
    Operator -.->|"one-time explicit approval<br/>(behind Cloudflare Access)"| Worker
    Daemon -->|"author on the trusted list"| Inbox
    Daemon -.->|"author not listed: discard<br/>before the inbox"| Drop(["dropped — never<br/>wakes the agent"])
    Inbox -->|"2 · wait wakes on UDS signal"| Agent
    Agent -->|"3 · reply --offset N --content …"| Reply
    Reply -->|"author re-checked<br/>against the list"| List
    Reply -->|"fetch token (per send)"| Worker
    Reply -->|"4 · POST reply"| REST
    Reply --> Audit
    REST -->|"reply appears in channel"| Operator
```

## Version ↔ feature matrix

Pick the release that matches your host and workflow requirements before deploying. Each row states what the release supports and where to **stop and upgrade** rather than improvising workarounds. (`v0.2.0` is superseded by `v0.2.1`.)

| Release | Proxy support | Vendor token source | Trusted-sender / reply | Inbox consumption / delivery | Explicit stopping point |
| --- | --- | --- | --- | --- | --- |
| [`oab-client-v0.1.0`](https://github.com/openabdev/openab/releases/tag/oab-client-v0.1.0) | None (direct Gateway WSS only) | None (`--token-fd`, `--token-file`, `--token-env` only) | None (`daemon`, `wait`, `ack`, `hook-check` only) | Local file inbox (`inbox.jsonl`) + UDS `wait`/`ack` only (`forward` requires `v0.2.0+`) | **Stop here** only if you have direct egress, an operator-supplied token, and UDS `wait`/`ack` intake. If you need an HTTP `CONNECT` egress proxy, a token vending endpoint, `forward` webhook delivery, or sender-gated `reply`/`typing` → **upgrade to `v0.2.1`** instead of writing custom wrappers. |
| [`oab-client-v0.2.0`](https://github.com/openabdev/openab/releases/tag/oab-client-v0.2.0) *(superseded by `v0.2.1`)* | HTTP `CONNECT` (`--proxy-url`, `HTTPS_PROXY`/`HTTP_PROXY`, `NO_PROXY`) | `--token-vendor-url` + `--token-vendor-key-fd` / `--token-vendor-key-file` | `--trusted-sender` / `trusted_senders.json` gate + `reply`, `typing`, `reply_audit.jsonl` | Local file inbox + UDS `wait`/`ack`, plus `forward` HTTPS webhook delivery (ordered, at-least-once, mutually exclusive with `wait`) | **Superseded by `v0.2.1`.** Known issue: TLS handshakes behind `CONNECT` proxies or vending endpoints may time out without `http/1.1` ALPN (fixed in `v0.2.1`) — upgrade to `v0.2.1` rather than disabling TLS verification. Shares the `v0.2.x` boundaries below (vending consumer only; no initiation; inherited FD sources non-reusable across `reply`/`typing`). |
| [`oab-client-v0.2.1`](https://github.com/openabdev/openab/releases/tag/oab-client-v0.2.1) *(latest released)* | HTTP `CONNECT` + explicit `http/1.1` ALPN on HTTPS and proxied Gateway TLS | Same as `v0.2.0` (with ALPN fix on vendor HTTPS) | Same as `v0.2.0` | Same as `v0.2.0` (`wait`/`ack` or `forward` webhook delivery) | **Stop here** if your workflow requires **initiating** new Discord threads or outbound bot-to-bot dispatch (`oab-client` only receives mentions and replies to existing events, though reply content itself can contain mention markup — initiation uses a separate Discord REST path). Also, inherited `--token-fd` and `--token-vendor-key-fd` sources cannot be reused by later `reply`/`typing` invocations; pair `--token-vendor-url` with `--token-vendor-key-file` (or use `--token-file`) when `reply`/`typing` is needed. |
| `oab-client-v0.3.0` *(unreleased)* | Same as `v0.2.1` | Same as `v0.2.1` | Same as `v0.2.1` | Same as `v0.2.1`; hook-only supervision via `oab-client hook-check` (removes `supervise-daemon`, `supervisor_status.json`, `supervised` verdict, `supervision.supervisor_alive`) | **Breaking change from `v0.2.x`:** follow [Upgrading from v0.2.x](#upgrading-from-v02x-supervisor-removal). Detached `hook-only` spawning no longer captures per-exit `stderr_tail` / `exit_code`. |

## Quickstart on a fresh Muse VM (`v0.2.1`)

Follow these four steps in order. **Never** ask for or paste a Discord bot token or client key in chat.

### 1. Credential-free preflight (verify binary before touching secrets)

Download the release archive and `SHA256SUMS` from [`oab-client-v0.2.1`](https://github.com/openabdev/openab/releases/tag/oab-client-v0.2.1) (replace `<platform>` with `linux-amd64`, `linux-arm64`, or `darwin-arm64`):

```sh
# Linux:
curl -fsSLO https://github.com/openabdev/openab/releases/download/oab-client-v0.2.1/oab-client-0.2.1-<platform>.tar.gz &&
curl -fsSLO https://github.com/openabdev/openab/releases/download/oab-client-v0.2.1/SHA256SUMS &&
sha256sum -c --ignore-missing SHA256SUMS &&
tar -xzf oab-client-0.2.1-<platform>.tar.gz &&
./oab-client --version &&
./oab-client --help &&
./oab-client daemon --help

# macOS (darwin-arm64; native `shasum` instead of `sha256sum`):
curl -fsSLO https://github.com/openabdev/openab/releases/download/oab-client-v0.2.1/oab-client-0.2.1-darwin-arm64.tar.gz &&
curl -fsSLO https://github.com/openabdev/openab/releases/download/oab-client-v0.2.1/SHA256SUMS &&
grep 'oab-client-0.2.1-darwin-arm64.tar.gz' SHA256SUMS | shasum -a 256 -c - &&
tar -xzf oab-client-0.2.1-darwin-arm64.tar.gz &&
./oab-client --version &&
./oab-client --help &&
./oab-client daemon --help
```

**Explicit stopping point:** If the download fails or the SHA-256 check does not match, **stop immediately and remove the downloaded archive** (`rm -f oab-client-0.2.1-<platform>.tar.gz`). Confirm `--version` prints `oab-client 0.2.1`, top-level `./oab-client --help` lists the `reply` subcommand, and `daemon --help` lists `--token-vendor-url`, `--token-vendor-key-file`, and `--proxy-url`. If any prerequisite is missing, **stop here and upgrade** rather than falling back to environment-variable tokens or asking for the bot token in chat.

### 2. First client-key enrollment & state dir setup

The operator provisions a per-VM `<client-key>` out-of-band (see [Minimal Worker deployment contract](#minimal-worker-deployment-contract) and [Client-key lifecycle](#client-key-lifecycle)) and places it on the VM as a `0600` file owned by the daemon user:

```sh
install -d -m 0700 /var/lib/oab-client
# Operator delivers <client-key> out-of-band into vendor.key (never via agent chat):
chmod 0600 /var/lib/oab-client/vendor.key
# Operator seeds the trusted-sender allowlist (required for `oab-client reply`):
printf '["<TRUSTED_HUMAN_USER_ID>"]\n' > /var/lib/oab-client/trusted_senders.json
chmod 0600 /var/lib/oab-client/trusted_senders.json
```

### 3. Scoped daemon launch & `READY` verification

Start `oab-client daemon` with explicit guild, channel, human-author, and optional bot allowlists (use `--proxy-url http://<proxy-host>:3128` or `HTTPS_PROXY` if the VM egresses through an HTTP `CONNECT` proxy):

```sh
oab-client daemon \
  --state-dir /var/lib/oab-client \
  --bot-id <BOT_USER_ID> \
  --guild-id <GUILD_ID> \
  --channel-id <CHANNEL_ID> \
  --allowed-author <TRUSTED_HUMAN_USER_ID> \
  --trusted-bot <TRUSTED_BOT_USER_ID> \
  --trusted-sender <TRUSTED_HUMAN_USER_ID> \
  --token-vendor-url https://<worker-host>.example/dispense \
  --token-vendor-key-file /var/lib/oab-client/vendor.key
```

Checkpoint before continuing:
- Confirm the daemon logs `READY` (indicating Gateway `IDENTIFY` succeeded; the dispensed bot token stays in RAM only).
- Confirm `/var/lib/oab-client/client_config.json` (`0600`) was written with the vendor source so later `reply`/`typing` calls can fetch the token.

### 4. Hand off inbox events to Muse (`wait` / `reply` / `ack`)

In `wait` mode (mutually exclusive with `forward`), the agent supervisor blocks on `wait`, reads new events from `/var/lib/oab-client/inbox.jsonl` (each line includes `offset`), optionally sends a sender-gated reply, advances the watermark with `ack`, and re-arms `wait`:

```sh
# 1) Block until one or more unread events arrive (exits 0 on wake, 124 on --timeout-secs)
oab-client wait --state-dir /var/lib/oab-client --timeout-secs 60

# 2) (Optional) Reply to a trusted-sender event at <OFFSET>
oab-client reply --state-dir /var/lib/oab-client --offset <OFFSET> --content "Ack, working on it."

# 3) Advance watermark only after processing <OFFSET> (positional <OFFSET> argument)
oab-client ack --state-dir /var/lib/oab-client <OFFSET>
```

## Why it is shaped this way

- **The token is a payload secret, not a header secret.** Discord Gateway
  authentication happens inside the WebSocket IDENTIFY frame, so
  header-injecting secret proxies cannot deliver it. The vending machine
  exists for exactly this gap: the client authenticates with its own
  low-value client key and receives the bot token over TLS, into RAM only.
- **Attention is not authority.** The daemon's author allowlist
  (`--allowed-author`) decides whose mentions are worth waking for. The
  trusted-sender list (`--trusted-sender` / `trusted_senders.json`) is a
  separate, stronger gate: when it is non-empty, mentions from anyone not
  on it are **discarded by the daemon before the inbox** — they never wake
  the agent, so untrusted content never enters the agent's context at all.
- **Replies are tool-gated, not agent-asserted.** `oab-client reply` reads
  the target event from the daemon-written inbox, binds the author from
  that record, and refuses to send if the author is not trusted. The agent
  supplies only an offset and the text; it cannot widen the list or claim
  a different author. Every attempt — sent, refused, or lost in
  transport — is written to `reply_audit.jsonl`.
- **Send commands take no credential configuration.** `reply` / `typing`
  accept no token-source or proxy flags at all: they read the token
  source the daemon recorded in `client_config.json` at startup, so the
  commands' own interface offers no way to redirect the token fetch —
  or the vending client key — to an endpoint of the caller's choosing.
  The guarantee is scoped to the operator's recorded state: the state
  files' provenance is a deployment property (the operator's wrapper
  pins the state dir), and under a same-UID/root agent a fabricated
  state dir is indistinguishable from the real one — see the PR's
  Accepted Residual Risks. A hard provenance boundary needs a
  separate-UID mediator, not another flag shape.

## Capability boundary: Receive vs Reply vs Initiate

Before building an automation around `oab-client`, identify which of the three modes your workflow needs. `oab-client` covers **Receive** and **Reply** only (`v0.2.0+` for `forward`, `reply`, and `typing`; `v0.1.0` covers Receive via `daemon` + `wait`/`ack` only — see the `Version ↔ feature matrix` above / in `crates/oab-client/README.md`); **Initiate** belongs to a separate Discord REST path.

| Mode | What it does | Component | Gate / Policy | Credentials required |
| --- | --- | --- | --- | --- |
| **Receive** | Intake `@mention` events and wake the agent session or deliver via webhook | `oab-client daemon` + `wait` / `ack`, or `forward` (`v0.2.0+`) | `--allowed-author` + union of `trusted_senders.json` and `--trusted-sender` flags; **empty trusted list = gate off** (falls back to `--allowed-author`) | Bot token for Gateway `IDENTIFY` (`--token-vendor-url`, `--token-file`, `--token-fd`, or `--token-env` + `--allow-insecure-token-env`) |
| **Typing** | Send typing indicator for an **existing** inbox event (`v0.2.0+`) | `oab-client typing` | Target channel bound from `inbox.jsonl`; **not** trusted-sender gated and **not** written to `reply_audit.jsonl` | Same bot-token source recorded by `daemon` in `client_config.json` (inherited `--token-fd` and `--token-vendor-key-fd` cannot be reused by later processes) |
| **Reply** | Send a reply to an **existing** inbox event (`v0.2.0+`) | `oab-client reply` | `trusted_senders.json` **file-only** (`0600` or `0400`; **empty/missing file = fail-closed**); target channel/message bound from `inbox.jsonl`; audited to `reply_audit.jsonl` | Same bot-token source recorded by `daemon` in `client_config.json` (inherited `--token-fd` and `--token-vendor-key-fd` cannot be reused by later processes) |
| **Initiate** | Proactively post a channel message, open a new thread, and `@mention` another bot | **Separate Discord REST path** (not `oab-client`) | Operator-governed REST / proxy policy (independent of `oab-client`) | `Authorization: Bot <token>` over HTTPS (`https://discord.com/api/v10`), e.g. via a header-injecting egress secret proxy |

- **Receive**: `daemon` listens on Discord Gateway WSS, filters `MESSAGE_CREATE` events by `--allowed-author` and the combined trusted list (`trusted_senders.json` ∪ `--trusted-sender`, gate off when empty), writes accepted events to `inbox.jsonl`, and either signals `wait` over `notify.sock` or delivers ordered, at-least-once webhooks via `forward`.
- **Typing & Reply**: `typing` is inbox-bound (targets an event in `inbox.jsonl`) but intentionally **not** trusted-sender gated and **not** audited. `reply` is strictly gated by `trusted_senders.json` alone (`0600`/`0400`, fail-closed when empty/missing) and writes every attempt to `reply_audit.jsonl`. In `reply`, target channel and message are bound from `inbox.jsonl`, while the reply content itself is caller-supplied.
- **Initiate (outside `oab-client`)**: Opening a new thread and mentioning another bot to dispatch work is intentionally **not** an `oab-client` capability. Use a separate Discord REST client/proxy against `https://discord.com/api/v10`:
  - **Endpoints**:
    - `POST /channels/{channel.id}/messages` — post a top-level message in a channel, or post inside an existing thread by passing the **thread ID** as `{channel.id}`. A single-bot `@mention` in `content` does not require `MENTION_EVERYONE`.
    - `POST /channels/{channel.id}/messages/{message.id}/threads` — start a public/announcement thread from an existing message (text/announcement channels; does not apply to forum/media channels).
    - `POST /channels/{channel.id}/threads` — start a thread without a parent message. Note: in text channels this defaults to a **private thread** (`type: 12`) unless `type: 11` (`PUBLIC_THREAD`) is specified; for private threads, the target bot must be added via `PUT /channels/{thread.id}/thread-members/{user.id}` or it will never see the mention. In forum/media channels, this endpoint embeds the initial `message` object directly and ignores `Create Public Threads`.
  - **Required Discord Bot Permissions** (on the target channel/guild):
    - `View Channel` (baseline)
    - `Send Messages`
    - `Create Public Threads` (and/or `Create Private Threads` when creating private threads; forum/media posts use `Send Messages`)
    - `Send Messages in Threads`
    - `Read Message History` (when referencing prior messages)
  - **Credential shape**: Because Discord REST authenticates via the `Authorization: Bot <token>` HTTP header (unlike Gateway `IDENTIFY`), a header-injecting secret proxy can supply the token without exposing it to the agent.

## Token sources (exactly one)

| Source | Flags | Notes |
| --- | --- | --- |
| File descriptor | `--token-fd N` | Token arrives via pipe/memfd; nothing on disk. |
| File | `--token-file PATH` | Must be a `0600` regular file. |
| Vending endpoint | `--token-vendor-url URL` + `--token-vendor-key-fd N` or `--token-vendor-key-file PATH` | The client key is per-workload and revocable; the bot token is fetched over HTTPS (through the egress proxy when configured) and held in RAM only. Transient transport failures are retried with backoff; an HTTP refusal is final. |
| Environment | `--token-env VAR` + `--allow-insecure-token-env` | PoC fallback only; env is readable via `/proc/<pid>/environ`. |

## The vending machine

Any HTTPS endpoint that answers `GET` with the token as the body, given a
`Authorization: Bearer <client-key>` header, works. The reference
deployment is a Cloudflare Worker:

- the bot token is stored as a Worker **secret binding** (write-only);
- the Worker stores only the **SHA-256 hash** of each client key and
  compares in constant time — a leaked config reveals no usable key;
- responses carry `cache-control: no-store`;
- keys are per-workload and individually revocable, and every dispense can
  be logged on the Worker side.

### Minimal Worker deployment contract

Use placeholders only; each deployer provisions their own Worker and keys (the `oab-client` release ships the client binary only, with no embedded keys or hosted vendor).

| Component | Contract |
| --- | --- |
| **Route** | `GET https://<worker-host>.example/dispense` (HTTPS required; `--allow-insecure-vendor-url` is for local stub testing only; embedded `userinfo@` in the URL is rejected). |
| **Request header** | `Authorization: Bearer <client-key>` |
| **Success response** | `200 OK`, `cache-control: no-store` (advisory for HTTP intermediaries; not enforced by `oab-client`), plain-text body containing the raw bot token (no interior whitespace, token body ≤ **8 KiB**; whole HTTP response including headers ≤ **64 KiB**). |
| **Refusal response** | Any non-`200` HTTP status (e.g. `401`, `403`, `429`) is treated by `oab-client` as a **final refusal** and is never retried (only transient transport failures before a completed HTTP response are retried). |
| **Worker bindings** | `BOT_TOKEN` (write-only **Secret binding** holding the Discord bot token) + `CLIENT_KEY_HASHES` (storing **only SHA-256 digests** of active client keys, compared in constant time). For immediate revocation, use strongly consistent storage (e.g. Durable Objects or D1); if using Cloudflare KV, expect eventual consistency (up to ~60 s propagation). |
| **Client custody** | `oab-client` holds the dispensed bot token in RAM only (`SecretToken`), never writes it to disk, and never logs the full vendor URL (only `vendor_host` on success), query strings, client key, or bot token. |

### Client-key lifecycle

1. **Provision**: Generate a fresh per-workload `<client-key>` with **≥ 128 bits of entropy** (256 bits / 32 random bytes recommended), encoded in a Bearer-safe character set with no interior whitespace (e.g. `base64url` or `hex`, ≤ 8 KiB). Compute its SHA-256 digest and register `{ workload_id, key_sha256 }` in the Worker's active key-hash store.
2. **Deliver to a fresh VM**: Deliver the `<client-key>` out-of-band to the VM as a `0600` (or `0400`) regular file owned by the daemon user (`--token-vendor-key-file PATH`), or via an inherited FD (`--token-vendor-key-fd N`, which cannot be reused by later `reply`/`typing` invocations). Checkpoint: start `oab-client daemon`, confirm `client_config.json` (`0600`) records the vendor source, and verify `READY`.
3. **Rotate**: Register the **new** key's SHA-256 digest on the Worker first (overlap window), deliver the new key file to the VM, restart `daemon` and verify `READY` on the new key, then remove the **old** key's digest from the Worker and verify the old key is rejected (`401`/`403`) after store propagation. **Invariants:** never remove the old key hash before the new key is verified `READY` on the VM, and never reuse an old key after rotation.
4. **Revoke**: Remove the target key's SHA-256 digest from the Worker (and wait for propagation if using eventually consistent KV; confirm `401`/`403` at a cutover verification checkpoint). **Blast radius:** revoking a client key blocks **new** `/dispense` calls (daemon boot, `reply`, `typing`); an **already-running `daemon`** holding the bot token in RAM continues running until restarted or until the bot token itself is rotated on Discord.
5. **VM replacement**: Issue a **new** client key for the replacement VM and **revoke** the retired VM's key (see [VM replacement & recovery](#vm-replacement--recovery)).

### Explicit approval (designed)

Key presentation alone does not have to complete a dispense. In the
approval-gated design, a dispense request only creates a **pending
request** (held in a Durable Object with a short TTL); the Worker notifies
the operator, and the token is released exactly once after the operator's
one-time approval. The approval page sits behind **Cloudflare Access** —
identity is verified at the edge, for the operator's account only, before
any Worker code runs — so the approval link by itself authorizes nothing.

With the gate on, the client key degrades from a fetch capability to a
*request* capability: a leaked key can ring the doorbell (rate-limited,
one pending request at a time, every attempt notified with context) but
cannot obtain the token. The approval page also offers "deny and revoke
this key" for unrecognized requests. The cost is availability: every
daemon restart waits for a human tap. An optional, explicit re-dispense
window after an approval (e.g. 24 h) trades a bounded bearer window for
fewer prompts; it is an operator setting, never a silent default.

Status: the reference spike currently dispenses on key presentation
alone; the approval gate is the designed standard hardening for
non-spike deployments (design record: openab #1662).

A self-hosted variant on openab-sb (dispensing to provisioned session
clients under the relay's native identity) is the high-assurance option;
the wire protocol is the same.

## Trusted senders

```sh
# state dir file — the operator's source of truth (must be mode 0600 or 0400)
echo '["845835116920307722"]' > <state-dir>/trusted_senders.json
chmod 0600 <state-dir>/trusted_senders.json
# …or repeatable daemon flags (unioned with the file)
oab-client daemon --trusted-sender 845835116920307722 …
```

- Missing file = empty list. A malformed file fails closed at startup.
- `reply` reads the file only — no flag can widen it at send time — and
  reads it with secret-file discipline (owner must match, mode 0600,
  symlinks/FIFOs refused): the file is the send path's trust anchor.
- The daemon records its token-source shape (never a secret value) in
  `client_config.json` (0600) at startup; `reply` / `typing` reuse it.
  An inherited-fd source cannot be reused by a later process and is
  recorded as unavailable — the send commands then refuse with an
  explanation.
- With an empty combined list, the gate is off and only the author
  allowlist applies (the pre-existing behaviour).

## Egress proxy

Sandboxed hosts often reach the internet only through an HTTP proxy. The
Gateway connection honours `--proxy-url` or the standard
`HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy` variables
(first non-empty wins), with `NO_PROXY` / `no_proxy` bypass for the
target host. The vending fetch and the Discord REST sends honour the
same resolution. The CONNECT tunnel is set up first; TLS then runs to
the target inside it. One documented caveat: both the proxied Gateway
WebSocket and the hand-rolled HTTPS clients share the same trust store
(WebPKI roots plus the host's native root store, so TLS-intercepting
egress proxies with a locally installed CA work) — in such an
environment the proxy operator is inside the trust base for
token-bearing traffic. Direct (non-proxied) Gateway connections remain
WebPKI-only (unchanged).

### Proxy credential rotation and recovery contract (`HTTP 407`)

In environments where the egress proxy credential rotates (supplied via
`HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy`), a long-lived
`oab-client daemon` retains its spawn-time environment and cannot refresh
inherited proxy credentials in-process. When the proxy explicitly rejects a
CONNECT request with `HTTP 407 Proxy Authentication Required`:

- The daemon classifies `407` as a typed, non-retriable `ProxyAuthError` and
  exits immediately instead of retrying in-process indefinitely.
- `gateway_session.json` is **preserved** (unlike Discord terminal close codes)
  so the next fresh-environment daemon can `RESUME` cleanly.
- `daemon_status.json` is updated to `status: "stopped"` (clearing `"ready"`)
  and records `"proxy_auth"` in `degraded_reasons` / `degraded_reason_states`
  (cleared on the next `READY` or `RESUMED`).
- `oab-client hook-check` detects and surfaces `"proxy_auth"` in
  `supervision.degraded_reasons` while `supervision.daemon_healthy` is `false`.
- A single silent CONNECT close/EOF (no HTTP status headers) is **not** treated
  as a terminal `407` and continues to use normal reconnect backoff.

**Recovery contract under hook-only supervision:**

1. **Fresh-environment respawn is required** to recover from stale proxy
   credentials.
2. **Child-only restart and self re-exec are insufficient** because they
   inherit or preserve the frozen spawn-time proxy environment.
3. **If the hook tick itself carries a stale proxy environment**, respawning
   from that tick fails identically with `407` and must **escalate visibly**
   (bounded by the circuit breaker / churn detector, surfacing `"proxy_auth"`
   in `supervision.degraded_reasons`) rather than looping silently.

## Commands

| Command | Purpose |
| --- | --- |
| `daemon` | Gateway loop: filter mentions, append to the inbox, signal waiters over a Unix socket. |
| `wait` | Block until new inbox events arrive (level-triggered; safe to re-arm). |
| `ack` | Advance the read watermark. |
| `hook-check` | Combined wake-chain check and local daemon-supervision tick (JSON verdict + exit code). |
| `status` | Report daemon + waiter `flock` liveness, Gateway `READY` status, watermark, and unread count. |
| `forward` | Ordered, at-least-once HTTPS webhook delivery of inbox events (mutually exclusive with `wait`; `v0.2.0+`). |
| `typing` | Fire the channel typing indicator for a stored event — the receipt signal. `--sustain-secs N` re-fires every ~7 s until the reply for that offset is recorded as sent. |
| `reply` | Send a reply to a stored event, gated by the trusted-sender list, with an audit trail. |

### `hook-check` supervision tick

`oab-client hook-check --state-dir "$STATE_DIR" [--grace-secs 120] [--dry-run] [--repair-wait-ms 3000] [--relaunch-waiter]` is the sole supervision entry point (hook-only supervision; there is no in-product supervisor daemon or `supervisor_status.json`). Each stateless tick runs both the local daemon check and the wake-chain check, emitting JSON with `verdict`, `exit_code`, `escalate` (`true` once per window on `breaker_open` / once per 600 s on `escalated_churn` / once per 600 s per stuck PID on `daemon_start_timeout`), `supervision`, and `wake` (never masked by the supervision headline). Exit codes: `healthy` = 0, `repaired` = 1, `repair_failed` = 2, `breaker_open` = 3, `escalated_churn` = 4. When the daemon is unhealthy (`daemon_status.json` not `ready`, PID/start-time mismatch, or `daemon.lock` unheld), `hook-check` directly relaunches `oab-client daemon` detached, freshly re-reading `client_config.json` on every relaunch (max 3 attempts per effective window, recorded in `daemon_spawn_log.jsonl`). `--dry-run` and concurrent ticks (`concurrent_tick: true`) are strictly read-only. Messages arriving during a repair window are recovered by the daemon's reconnect backfill (`last_seen_ids.json`). Deployments running `oab-client hook-check` on a non-60 s interval should pass `--tick-cadence-secs <interval>` matching their actual tick cadence so the circuit-breaker window (`max(600, 4 * cadence + 1)`) scales accordingly.

> **Note on `--relaunch-waiter` (opt-in, default off):**
> - **Mutual exclusion:** `--relaunch-waiter` is mutually exclusive with `oab-client-supervise-waiter.sh` / `oab-client-guard.sh` deployments (and `forward`) and must not be combined with them. The supervisor lock check is best-effort and cannot distinguish a supervisor that is starting up from one that does not exist.
> - **Logged only (no notification delivery):** The relaunched waiter's wake output is currently written only to `<state_dir>/logs/waiter.log` with no consumer or callback, so this opt-in path does not deliver notifications.

## State dir

`inbox.jsonl` (append-only events), `watermark`, `gateway_session.json` (`0600` persisted Gateway resume state), `last_seen_ids.json` (`0600` per-channel snowflake cursors for backfill), `daemon_status.json` (`0600` Gateway readiness state), `notify.sock`,
`daemon.lock`, `waiter.lock`, `trusted_senders.json`, `reply_audit.jsonl`,
`client_config.json`. State is local files only; the daemon is the
single writer of the inbox.


## Supervision & Self-Healing

Running `oab-client daemon` as an ad-hoc background process does not survive process death or host/VM replacement. `oab-client` uses **hook-only supervision** (there is no in-product `supervise-daemon`, no `supervisor_status.json`, and no systemd daemon unit):

- Schedule `oab-client hook-check --state-dir "$STATE_DIR" [--tick-cadence-secs <interval>]` on a runtime-managed periodic tick (e.g. every 60 s or 300 s).
- Each tick is short-lived and stateless. If the daemon is unhealthy (`daemon_status.json` not `ready`, PID/start-time mismatch, or `daemon.lock` unheld), `hook-check` checks the most recently spawned PID `(pid, pid_start_time)`:
  - Alive within `STARTUP_GRACE_SECS` (150 s, covering slow token vending): returns `healthy` with `reason: "daemon_starting"` without spawning a duplicate or burning breaker budget.
  - Alive **past** `STARTUP_GRACE_SECS` (e.g. stuck retrying Gateway while holding `daemon.lock`): does **not** spawn a duplicate or re-fetch a vendor token; returns `repair_failed` (exit 2) with `reason: "daemon_start_timeout"` and `escalate: true` (deduped once per 600 s, re-arming when the window expires or the stuck PID changes).
  - Otherwise (not running): freshly reads `client_config.json` and directly relaunches `oab-client daemon` detached (guarded by `hook_check.lock` and `daemon.lock`, bounded by the cadence-scaled circuit breaker).
- **Escalation severity & dedupe windows**: `breaker_open` (exit 3) and `escalated_churn` (exit 4) share severity rank 3 (`max_by_severity`), and `escalated_churn` (exit 4) takes precedence over `breaker_open` (exit 3). At larger cadences, `breaker_open` dedupes over the cadence-scaled `effective_breaker_window_secs` (`max(600, 4 * cadence + 1)`), while `escalated_churn` always dedupes over fixed `WINDOW_SECS` (600 s).
- Every relaunch records `(pid, pid_start_time, start_ts)` in `daemon_spawn_log.jsonl` for startup ownership and churn detection (`>= 3` distinct PIDs started inside the cadence-scaled window while unhealthy; a genuinely healthy daemon is never masked by churn).
- **Diagnostics trade-off**: detached `hook-only` spawning **reduces** per-exit diagnostics compared to the removed in-product supervisor — `stderr_tail` and `exit_code` are no longer captured in `daemon_spawn_log.jsonl`.
- Reference waiter/guard helper templates remain in `crates/oab-client/contrib/supervision/`. `oab-client-supervise-waiter.sh` supervises the `oab-client wait` wake path (invoked by `oab-client-guard.sh` and the waiter systemd unit; `oab-client hook-check` is also available on v0.3.0+). `oab-client-guard.sh` forwards `--tick-cadence-secs` (via arg or `TICK_CADENCE_SECS`) and preserves `oab-client hook-check` JSON stdout.

### Upgrading from v0.2.x (supervisor removal)

1. Stop, disable, and remove the `oab-client-daemon.service` systemd unit (if installed):
   ```bash
   systemctl --user disable --now oab-client-daemon.service 2>/dev/null || true
   rm -f ~/.config/systemd/user/oab-client-daemon.service
   systemctl --user daemon-reload
   ```
2. Stop any running legacy supervisor process on non-systemd deployments (deleting the script file leaves the in-memory loop respawning every 5 s against the new binary, bypassing the cadence breaker, and unlinking the lock file does not release the `flock` on its inode):
   ```bash
   pgrep -af 'supervise-daemon' || true
   pkill -f 'supervise-daemon' 2>/dev/null || true
   ```
3. Remove any old `oab-client-supervise-daemon.sh` script copies and stale supervisor files from `$STATE_DIR`:
   ```bash
   rm -f "$STATE_DIR/supervisor-daemon.lock" "$STATE_DIR/supervisor_status.json"
   ```
4. Install the `oab-client` `0.3.0` binary and redeploy `contrib/supervision/oab-client-guard.sh` (pass `--tick-cadence-secs <interval>` or set `TICK_CADENCE_SECS` if running on a non-60 s cadence).
5. Verify the hook-only supervision path with a read-only check:
   ```bash
   oab-client hook-check --state-dir "$STATE_DIR" --dry-run
   ```
6. Run one live (non-dry-run) tick to confirm the real supervision path works (optionally kill the daemon once on a test host and confirm `hook-check` returns `repaired` with a new entry in `$STATE_DIR/daemon_spawn_log.jsonl`):
   ```bash
   oab-client hook-check --state-dir "$STATE_DIR"
   ```

### Status and manual tick

```bash
# Check health (daemon flock, waiter flock, Gateway READY, unread count)
oab-client status --state-dir "$STATE_DIR"

# Run a single supervision + wake-chain tick (dry-run is strictly read-only)
oab-client hook-check --state-dir "$STATE_DIR" --dry-run
oab-client hook-check --state-dir "$STATE_DIR"
```

## VM replacement & recovery

When a sandboxed VM running `oab-client` is replaced or rebuilt, treat the VM as ephemeral and use the checkpoints below to recover cleanly.

### What survives vs. what must be re-provisioned

| Item | Survives VM replacement? | Recovery action |
| --- | --- | --- |
| Discord bot & channel history | Yes (on Discord) | No action needed on Discord; existing server/channel memberships remain intact. |
| Secret Vending Machine & bot token binding | Yes (external Worker) | Bot token remains in the Worker secret binding. Issue a **new** per-workload client key for the replacement VM and **revoke** the retired VM's key. |
| `oab-client` binary | No | Pick the target release from [Version ↔ feature matrix](#version--feature-matrix) (`oab-client-v<version>` tag), download `oab-client-<version>-<platform>.tar.gz`, and verify its SHA-256 against `SHA256SUMS`. |
| Launch command, allowlists & proxy config | No (unless stored externally) | Capture and reuse the exact original `oab-client daemon` command and environment: `--bot-id`, `--guild-id`, `--channel-id`, `--allowed-author`, `--trusted-sender` / `trusted_senders.json`, `--token-vendor-url`, `--state-dir` / `OAB_CLIENT_STATE_DIR`, any `--allow-all-scopes` / `--allow-all-authors` / `--trusted-bot` / `--role-id` / `--allow-dm` flags in use, consumer settings (e.g. `--webhook-url-file` for `forward`), and egress proxy settings (see [Egress proxy](#egress-proxy)). When the `reply` path is needed, supply the new client key via `--token-vendor-key-file` (or use `--token-file`) — an inherited `--token-vendor-key-fd` or `--token-fd` is recorded as unavailable in `client_config.json` and silently breaks `reply`/`typing` after recovery. |
| State dir (`inbox.jsonl`, `watermark`, `reply_audit.jsonl`, `trusted_senders.json`) | No (local files only) | Optional: back up `inbox.jsonl`, `watermark`, `reply_audit.jsonl`, and `trusted_senders.json` *after* stopping the old daemon, and restore them into the new state dir before starting the new `daemon`. **Do not restore** `client_config.json` (rewritten by the new daemon at startup), `daemon.lock`, `notify.sock`, `in_flight.json`, `waiter.lock`, or `watermark.lock`. Events not in `inbox.jsonl` cannot be targeted by `oab-client reply`. |
| Gateway `session_id` / `seq` / `resume_gateway_url` | Persisted locally (`gateway_session.json`) | On the same host, `daemon` checkpoints `session_id`, `seq`, `resume_gateway_url`, and recent message IDs in `gateway_session.json` (`0600`) and attempts `RESUME` on restart (falling back to `IDENTIFY` on `op 9` / `4007` / `4009`). A close that Discord marks as not reconnectable (`4004` authentication failed, `4010`–`4014` shard, API version or intent errors) deletes the file and stops the daemon with an error naming the code, so a supervisor sees it instead of the daemon retrying forever. **Do not copy** `gateway_session.json` across distinct VMs unless intentionally migrating the session. |

### Capture before retiring the old VM

1. Process and reply to any unread events in `inbox.jsonl`, then `ack` only the processed offsets (**never** `ack` unprocessed events).
2. Stop the old `daemon` before taking the final backup so no in-flight append is missed.
3. Record the exact `oab-client daemon` launch flags and environment variables (plus `forward` flags such as `--webhook-url-file` if used), and back up `inbox.jsonl`, `watermark`, `reply_audit.jsonl`, and `trusted_senders.json` if continuity is needed.
4. Revoke the retired VM's client key on the vending Worker.

### Post-restore acceptance on the replacement VM

1. Provision the verified binary, new client key (`--token-vendor-key-file` if `reply`/`typing` is needed), state dir (`0700`), and sensitive files (`0600` or `0400`, including `trusted_senders.json`), all owned by the `daemon` user. Do not copy `client_config.json`, `daemon.lock`, `notify.sock`, `in_flight.json`, `waiter.lock`, or `watermark.lock`.
2. Start `oab-client daemon` with the captured flags and environment — it fetches the bot token from the vending endpoint (note: the approval gate in [Explicit approval (designed)](#explicit-approval-designed) is designed, not implemented; the current client treats any non-200 vending response as a final refusal), rewrites `client_config.json`, connects via fresh `IDENTIFY`, and logs `READY`.
3. Verify `client_config.json` is readable (`0600`, owned by the `daemon` user, and shows a reusable token source if `reply`/`typing` is required) and confirm the `READY` log line.
4. Arm the configured consumer (mutually exclusive):
   - **`wait` mode**: the agent/supervisor loop arms `oab-client wait` (one-shot per wake; must be re-armed after each wake) and verifies liveness with `oab-client hook-check`.
   - **`forward` mode**: start `oab-client forward` with `--webhook-url-file` (and its required flags) instead of `wait`.

### Message-loss window & backfill reconciliation

Discord Gateway is a **live push stream**, so `oab-client` pairs Gateway `RESUME` with a REST history backfill on `READY`:

- **Short disconnects**: `daemon` persists `gateway_session.json` and attempts Gateway `RESUME` (`op 6`), which replays missed events seamlessly.
- **Fresh `IDENTIFY` / post-restart recovery**: `daemon` persists per-channel `last_seen_id` snowflakes in `last_seen_ids.json` (and seeds from `inbox.jsonl` if upgrading). Whenever `READY` is reached after a non-resumed session, `daemon` fetches channel history `after=<last_seen_id>` for every known/watched channel, filters for trusted bot mentions, deduplicates by `message_id` against `inbox.jsonl`, appends survivors with `reconciled: true` (preserving original Discord timestamps), updates `last_seen_ids.json`, and wakes `wait` via `notify.sock`.
- **Residual window**: Only if `state_dir` itself (`inbox.jsonl` and `last_seen_ids.json`) is lost, or if more than 1,000 messages arrive in a single channel during an outage, can older messages fall outside the bounded backfill window.
