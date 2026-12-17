# ADR: `oab-client` Out-of-Tree Adapter Plugin Mechanism (Spike & Architecture Proposal)

- **Status**: Proposed (Spike validated; awaiting architecture sign-off before full implementation)
- **Issue**: [#1706](https://github.com/openabdev/openab/issues/1706)
- **Related**: [#1664](https://github.com/openabdev/openab/issues/1664) (`docs/adr/oab-client-northbound-adapters.md`), [#1705](https://github.com/openabdev/openab/issues/1705) (Room Adapter — future candidate), [#1702](https://github.com/openabdev/openab/issues/1702)

---

## Context

`oab-client` currently bundles northbound platform adapters in-tree (`crates/oab-client/src/gateway.rs`, `reply.rs`, `filter.rs`), and [docs/adr/oab-client-northbound-adapters.md](./oab-client-northbound-adapters.md) plans additional in-tree adapters (Slack, Telegram). As new deployments request niche or deployment-specific transports (such as the Room Adapter in `#1705` or custom listener glue in `#1702`), keeping every adapter in mainline increases review, release, and maintenance coupling.

Before committing to a full plugin subsystem, we built a runnable spike (`crates/oab-client/src/plugin_spike.rs`, `crates/oab-client/src/bin/oab_adapter_discord_spike.rs`, `crates/oab-client/tests/plugin_spike.rs`) to validate the out-of-tree boundary with real OS pipes and subprocess isolation.

---

## Decision (Proposed)

### 1. Execution & Communication Model: Out-of-Tree Binary via `stdio` / NDJSON JSON-RPC 2.0

Each plugin runs as a child process spawned by `oab-client`, communicating over `stdin`/`stdout` using newline-delimited JSON-RPC 2.0 (`\n`-terminated frames; in the spike `stderr` is suppressed via `Stdio::null()`, and in full implementation `stderr` is reserved for plugin diagnostics).

**Spike evidence (`plugin_spike.rs` + `tests/plugin_spike.rs`):**
- `SpikePluginHost` spawns `oab-adapter-discord-spike` (which has zero `oab-client` internal crate imports, using only `std::io` + `serde_json`) over `Stdio::piped()`.
- Host drives `plugin.handshake`, enforces the `trusted_senders` ingress gate before touching the inbox (`-32002` JSON-RPC error on untrusted sender `author_id="other-user"`, `spike_host_ingress_gate_rejects_untrusted_sender`), and persists accepted events via `InboxWriter::append_message_bounded` (`fsync`) with three explicit response branches:
  1. **Success / Duplicate**: sends JSON-RPC result ack *only after* `fsync` succeeds (`spike_handshake_ingress_ack_and_trusted_reply`, `spike_clean_env_isolates_host_secrets`).
  2. **Capacity exhausted (`AppendOutcome::DroppedCap`)**: sends JSON-RPC error `-32001` so the plugin does not ack upstream (`spike_inbox_cap_rejects_ack_and_preserves_backpressure`).
  3. **Append / `fsync` I/O failure (`Err`)**: sends JSON-RPC error `-32003` so the plugin does not hang waiting for a response (`spike_inbox_io_error_returns_protocol_error_frame`).
- Malformed JSON-RPC lines on `stdout` are isolated cleanly as errors without panicking the host (`spike_poison_line_is_isolated_without_panicking_host`).

**Why alternatives are rejected (architectural reasoning, not benchmarked in the spike):**
- **In-process Rust trait / dynamic `.so`/`.dylib`**: Rust has no stable ABI; plugins would have to be compiled with the exact `rustc` version and crate graph, defeating independent release cadences and isolation.
- **HTTP / gRPC sidecar**: Requires port/socket binding, lifecycle/health-check coordination, and extra auth between `oab-client` and the sidecar; `stdio` pipes inherit OS process-group lifetime and require zero network listeners inside sandboxed VMs.
- **WASM / WASI**: WASI HTTP/WebSocket ecosystems and TLS/proxy parity (`proxy.rs` `CONNECT` + `tls.rs` `webpki-roots` + native roots) add runtime weight and friction for plugins that simply want to speak HTTPS/WSS or wrap an existing SDK.

### 2. Target Scope Boundary: `oab-client` Northbound Adapters

- **In scope**: `oab-client` northbound ingress (`adapter.event` -> `inbox.jsonl` / `watermark` / `notify.sock` / `forward`) and egress (`adapter.reply` gated by host `trusted_senders`).
- **Out of scope**: `openab-gateway` / `openab-core` / `openab-cp` server-side platform adapters. `oab-client` is the per-agent edge daemon where deployments actually need custom northbound transports without modifying core.

**Reference extraction sample selection:**
- **Selected sample**: **Discord** (`gateway.rs` / `reply.rs`), simulated in `oab_adapter_discord_spike.rs`. Discord is the only currently-shipped northbound adapter in `oab-client` (Slack and Telegram in `oab-client-northbound-adapters.md` are still proposed), so extracting Discord's wire shape proves backward compatibility with `InboxEvent`, `forward` `Idempotency-Key`, and `trusted_senders`-gated `reply`.
- **Future candidate**: `#1705` (Room Adapter) is the motivating first out-of-tree production plugin once this ADR is approved, but was intentionally not used for the spike.

### 3. Manifest, Versioning, Trust & Secrets Boundary

- **Manifest & protocol negotiation (`plugin.handshake`)**:
  - Host sends `supported_protocol_versions: ["0.1"]`.
  - Plugin replies with `PluginManifest { name, version, protocol_version, platform, capabilities }` (`capabilities` e.g. `["ingress", "reply"]`).
  - Host fails closed if `protocol_version` is incompatible or handshake fails (`SpikePluginHost::handshake`).
  - In full implementation, config-declared plugins (`client_config.json` / CLI `--plugin <path>`) will declare explicit `platform` namespacing (`<platform>:<author_id>` in `trusted_senders.json` and `<platform>:<channel>:<message_id>` in `forward` `Idempotency-Key`, matching `oab-client-northbound-adapters.md`).
- **Secrets custody (`env_clear()` isolation)**:
  - Host spawns the plugin with `Command::env_clear()`, passing **only** plugin-scoped env/FD handles (never `oab-client`'s own `forward` webhook secret or `vendor` token).
  - Verified in `spike_clean_env_isolates_host_secrets`: `OAB_HOST_FORWARD_SECRET` set in the parent process is invisible (`host_secret_leaked == false`) to the child plugin, while `OAB_PLUGIN_BOT_TOKEN` is delivered (`plugin_token_present == true`).
- **Host-enforced trust boundary**:
  - Plugins **never** evaluate `trusted_senders.json` themselves. The host enforces `is_trusted_sender` on `adapter.event` ingress (`spike_host_ingress_gate_rejects_untrusted_sender`) and `reply_allowed(event, trusted)` fail-closed before issuing `adapter.reply` (`spike_handshake_ingress_ack_and_trusted_reply`).

---

## Spike Limitations

The runnable spike validates the core process boundary and RPC contracts under controlled test conditions, with the following intentional limitations:

1. **No full-duplex interleaving**: The spike exercises turn-based sequential RPCs (`handshake` → `adapter.event` → `adapter.reply` → `shutdown`), not concurrent interleaved ingress/egress frames.
2. **No frame-size caps, RPC timeouts, or hung-plugin handling**: Oversized stdout lines, stalled RPC responses, and `SIGKILL` escalation on hung plugins are not implemented or tested in the spike.
3. **Exact-equality version negotiation**: `SpikePluginHost::handshake` checks `manifest.protocol_version == "0.1"` rather than multi-version capability/range negotiation.
4. **Simplified Discord payload in spike binary**: `oab_adapter_discord_spike` emits synthetic `AdapterEventParams` and the host leaves `mentions` and `mention_roles` empty (`Vec::new()`) rather than wiring Discord mention parsing.
5. **Alternative transport comparison is reasoning-only**: Rejection of HTTP/gRPC sidecars and WASM/WASI is based on architectural trade-off analysis, not comparative benchmarks.

---

## Next Steps (If Approved)

1. Promote `InboxWriter::append_event_bounded` (from `oab-client-northbound-adapters.md`) with `platform` namespacing so non-Discord plugins do not reuse `DiscordMessage`.
2. Add full-duplex JSON-RPC frame demultiplexing, frame-size caps, RPC timeouts, and `SIGKILL`-on-shutdown / restart backoff supervision.
3. Add config/CLI plugin registration (`--plugin-bin`, `--plugin-config`) and hostile-plugin containment (rlimits / seccomp / sandboxed env & fd custody).
4. Implement `#1705` (Room Adapter) as the first production out-of-tree plugin against protocol `0.1`.
