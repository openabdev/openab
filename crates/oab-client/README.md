# oab-client

A Discord Gateway client that turns bot mentions into a local, file-based
inbox for an agent — and lets the agent answer through a sender-gated reply
command. The bot token never has to live on the agent's host: it can be
vended per boot (and per send) by a **Secret Vending Machine**, so the
agent process handles the credential only in RAM, only inside the client,
and never in its own context.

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
  a different author. Every send and every refusal is written to
  `reply_audit.jsonl`.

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
# state dir file — the operator's source of truth
echo '["845835116920307722"]' > <state-dir>/trusted_senders.json
# …or repeatable daemon flags (unioned with the file)
oab-client daemon --trusted-sender 845835116920307722 …
```

- Missing file = empty list. A malformed file fails closed at startup.
- `reply` reads the file only — no flag can widen it at send time.
- With an empty combined list, the gate is off and only the author
  allowlist applies (the pre-existing behaviour).

## Egress proxy

Sandboxed hosts often reach the internet only through an HTTP proxy. The
Gateway connection honours `--proxy-url` or the standard
`HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy` variables
(first non-empty wins), with `NO_PROXY` / `no_proxy` bypass for the
Gateway host. The CONNECT tunnel is set up first; TLS to Discord stays
end-to-end inside it. No proxy configured = direct connection, unchanged.

## Commands

| Command | Purpose |
| --- | --- |
| `daemon` | Gateway loop: filter mentions, append to the inbox, signal waiters over a Unix socket. |
| `wait` | Block until new inbox events arrive (level-triggered; safe to re-arm). |
| `ack` | Advance the read watermark. |
| `hook-check` | Report waiter liveness / in-flight state for supervisor hooks. |
| `typing` | Fire the channel typing indicator for a stored event — the receipt signal. `--sustain-secs N` re-fires every ~7 s until the reply for that offset is recorded as sent. |
| `reply` | Send a reply to a stored event, gated by the trusted-sender list, with an audit trail. |

## State dir

`inbox.jsonl` (append-only events), `watermark`, `notify.sock`,
`daemon.lock`, `trusted_senders.json`, `reply_audit.jsonl`. State is
local files only; the daemon is the single writer of the inbox.
