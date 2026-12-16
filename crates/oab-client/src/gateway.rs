use crate::filter::{DiscordMessage, MentionFilter};
use crate::inbox::{ensure_state_dir, AppendOutcome, InboxWriter};
use crate::lock::DaemonLock;
use crate::token::SecretToken;
use crate::uds::send_notify;
use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::{interval, sleep, MissedTickBehavior};
use tokio_tungstenite::{
    client_async_tls_with_config, connect_async,
    tungstenite::{protocol::CloseFrame, Message},
    MaybeTlsStream, WebSocketStream,
};
use tracing::{debug, info, warn};

pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
pub const GATEWAY_SESSION_FILE: &str = "gateway_session.json";
const MAX_SESSION_FILE_BYTES: u64 = 64 * 1024;
const SESSION_PERSIST_INTERVAL: Duration = Duration::from_secs(2);
const SESSION_PERSIST_SEQ_STRIDE: u64 = 25;

/// Discord intents: GUILDS (1<<0) | GUILD_MESSAGES (1<<9) | DIRECT_MESSAGES (1<<12) | MESSAGE_CONTENT (1<<15)
pub const DISCORD_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatAction {
    SendHeartbeat(Option<u64>),
    ZombieReconnect,
}

#[derive(Debug, Clone)]
pub struct BackoffConfig {
    pub min_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub invalid_session_jitter_min_ms: u64,
    pub invalid_session_jitter_max_ms: u64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            // Respect Discord's 1 IDENTIFY per 5s limit
            min_backoff_ms: 5_000,
            max_backoff_ms: 300_000,
            // Discord requires 1-5s random delay on op 9 invalid session
            invalid_session_jitter_min_ms: 1_000,
            invalid_session_jitter_max_ms: 5_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGatewaySession {
    pub session_id: String,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_gateway_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_message_ids: Vec<String>,
}

pub fn gateway_session_path(state_dir: &Path) -> PathBuf {
    state_dir.join(GATEWAY_SESSION_FILE)
}

pub fn load_gateway_session(state_dir: &Path) -> Option<PersistedGatewaySession> {
    let path = gateway_session_path(state_dir);
    match fs::metadata(&path) {
        Ok(meta) if meta.len() > MAX_SESSION_FILE_BYTES => {
            warn!(
                path = %path.display(),
                bytes = meta.len(),
                max_bytes = MAX_SESSION_FILE_BYTES,
                "persisted gateway session exceeds size limit; ignoring"
            );
            return None;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to stat persisted gateway session; starting fresh");
            return None;
        }
        Ok(_) => {}
    }
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to read persisted gateway session; starting fresh");
            return None;
        }
    };
    match serde_json::from_str::<PersistedGatewaySession>(&raw) {
        Ok(session) if !session.session_id.is_empty() => Some(session),
        Ok(_) => {
            warn!(path = %path.display(), "persisted gateway session has empty session_id; ignoring");
            None
        }
        Err(err) => {
            warn!(path = %path.display(), error = %err, "corrupt persisted gateway session; ignoring");
            None
        }
    }
}

pub fn save_gateway_session(state_dir: &Path, session: &PersistedGatewaySession) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let path = gateway_session_path(state_dir);
    let tmp_path = state_dir.join("gateway_session.json.tmp");
    let json = serde_json::to_string(session)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| {
                format!("failed to open temp gateway session {}", tmp_path.display())
            })?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, &path).with_context(|| {
        format!(
            "failed to rename {} to {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    if let Ok(dir) = fs::File::open(state_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn clear_gateway_session(state_dir: &Path) {
    let path = gateway_session_path(state_dir);
    if let Err(err) = fs::remove_file(&path) {
        if err.kind() != ErrorKind::NotFound {
            warn!(path = %path.display(), error = %err, "failed to remove persisted gateway session");
        }
    }
}

#[derive(Default)]
struct SessionCheckpoint {
    last_persisted_seq: Option<u64>,
    last_persisted_at: Option<tokio::time::Instant>,
}

impl SessionCheckpoint {
    fn reset(&mut self) {
        self.last_persisted_seq = None;
        self.last_persisted_at = None;
    }

    async fn maybe_persist(
        &mut self,
        state_dir: &Path,
        state: &GatewayState,
        inbox: &InboxWriter,
        force: bool,
    ) {
        let Some(persisted) = state.to_persisted_session(inbox.recent_message_ids()) else {
            return;
        };
        let now = tokio::time::Instant::now();
        let should_flush = force
            || match (self.last_persisted_seq, self.last_persisted_at) {
                (Some(prev_seq), Some(prev_at)) => {
                    persisted.seq.saturating_sub(prev_seq) >= SESSION_PERSIST_SEQ_STRIDE
                        || now.saturating_duration_since(prev_at) >= SESSION_PERSIST_INTERVAL
                }
                _ => true,
            };
        if !should_flush {
            return;
        }
        let seq = persisted.seq;
        let dir = state_dir.to_path_buf();
        match tokio::task::spawn_blocking(move || save_gateway_session(&dir, &persisted)).await {
            Ok(Ok(())) => {
                self.last_persisted_seq = Some(seq);
                self.last_persisted_at = Some(now);
            }
            Ok(Err(err)) => {
                warn!(error = %err, "failed to persist gateway session state");
            }
            Err(err) => {
                warn!(error = %err, "gateway session persist task panicked");
            }
        }
    }

    async fn flush_if_dirty(
        &mut self,
        state_dir: &Path,
        state: &GatewayState,
        inbox: &InboxWriter,
    ) {
        if state.should_resume() && self.last_persisted_seq != state.seq {
            self.maybe_persist(state_dir, state, inbox, true).await;
        }
    }
}

fn is_non_resumable_close(frame: &Option<CloseFrame<'_>>) -> bool {
    matches!(frame.as_ref().map(|f| u16::from(f.code)), Some(4007 | 4009))
}

#[derive(Debug, Clone)]
pub struct GatewayState {
    pub base_url: String,
    pub resume_gateway_url: Option<String>,
    pub session_id: Option<String>,
    pub seq: Option<u64>,
    pub awaiting_heartbeat_ack: bool,
    pub backoff_ms: u64,
    pub config: BackoffConfig,
    pub allow_insecure_ws: bool,
}

impl GatewayState {
    pub fn new(base_url: String, config: BackoffConfig) -> Self {
        Self::new_with_policy(base_url, config, false)
    }

    pub fn new_with_policy(
        base_url: String,
        config: BackoffConfig,
        allow_insecure_ws: bool,
    ) -> Self {
        let backoff_ms = config.min_backoff_ms;
        Self {
            base_url,
            resume_gateway_url: None,
            session_id: None,
            seq: None,
            awaiting_heartbeat_ack: false,
            backoff_ms,
            config,
            allow_insecure_ws,
        }
    }

    pub fn connect_url(&self) -> &str {
        self.resume_gateway_url.as_deref().unwrap_or(&self.base_url)
    }

    pub fn should_resume(&self) -> bool {
        self.session_id.is_some() && self.seq.is_some()
    }

    pub fn on_seq(&mut self, s: Option<u64>) {
        if let Some(n) = s {
            self.seq = Some(n);
        }
    }

    pub fn on_ready(&mut self, session_id: String, resume_url: Option<String>) {
        self.session_id = Some(session_id);
        self.resume_gateway_url = resume_url.and_then(|u| {
            let normalized = normalize_gateway_url(&u);
            match validate_gateway_url(&normalized, self.allow_insecure_ws) {
                Ok(()) => Some(normalized),
                Err(err) => {
                    warn!(
                        resume_url = %u,
                        error = %err,
                        "rejecting untrusted resume_gateway_url; keeping base gateway URL"
                    );
                    None
                }
            }
        });
        self.backoff_ms = self.config.min_backoff_ms;
    }

    pub fn on_resumed(&mut self) {
        self.backoff_ms = self.config.min_backoff_ms;
    }

    pub fn on_heartbeat_tick(&mut self) -> HeartbeatAction {
        if self.awaiting_heartbeat_ack {
            return HeartbeatAction::ZombieReconnect;
        }
        self.awaiting_heartbeat_ack = true;
        HeartbeatAction::SendHeartbeat(self.seq)
    }

    /// Record that an immediate server-requested op 1 heartbeat was sent,
    /// arming zombie detection if op 11 ACK is withheld.
    pub fn on_server_heartbeat_request(&mut self) -> Option<u64> {
        self.awaiting_heartbeat_ack = true;
        self.seq
    }

    pub fn on_heartbeat_ack(&mut self) {
        self.awaiting_heartbeat_ack = false;
    }

    pub fn on_invalid_session(&mut self, resumable: bool) {
        if !resumable {
            self.session_id = None;
            self.seq = None;
        }
    }

    pub fn restore_persisted_session(&mut self, saved: PersistedGatewaySession) {
        self.session_id = Some(saved.session_id);
        self.seq = Some(saved.seq);
        self.resume_gateway_url = saved.resume_gateway_url.and_then(|u| {
            let normalized = normalize_gateway_url(&u);
            match validate_gateway_url(&normalized, self.allow_insecure_ws) {
                Ok(()) => Some(normalized),
                Err(err) => {
                    warn!(
                        resume_url = %u,
                        error = %err,
                        "rejecting untrusted persisted resume_gateway_url; keeping base gateway URL"
                    );
                    None
                }
            }
        });
    }

    pub fn to_persisted_session(
        &self,
        recent_message_ids: Vec<String>,
    ) -> Option<PersistedGatewaySession> {
        let session_id = self.session_id.as_ref()?.clone();
        let seq = self.seq?;
        if session_id.is_empty() {
            return None;
        }
        Some(PersistedGatewaySession {
            session_id,
            seq,
            resume_gateway_url: self.resume_gateway_url.clone(),
            recent_message_ids,
        })
    }

    pub fn next_backoff_ms(&mut self) -> u64 {
        let current = self.backoff_ms;
        self.backoff_ms = (self.backoff_ms.saturating_mul(2)).min(self.config.max_backoff_ms);
        current
    }

    pub fn invalid_session_jitter_ms(&self) -> u64 {
        let min = self.config.invalid_session_jitter_min_ms;
        let max = self.config.invalid_session_jitter_max_ms.max(min);
        rand::thread_rng().gen_range(min..=max)
    }

    pub fn build_auth_payload(&self, token: &SecretToken) -> Value {
        if let (Some(session_id), Some(seq)) = (&self.session_id, self.seq) {
            json!({
                "op": 6,
                "d": {
                    "token": token.as_str(),
                    "session_id": session_id,
                    "seq": seq,
                }
            })
        } else {
            json!({
                "op": 2,
                "d": {
                    "token": token.as_str(),
                    "intents": DISCORD_INTENTS,
                    "properties": {
                        "os": std::env::consts::OS,
                        "browser": "oab-client",
                        "device": "oab-client",
                    }
                }
            })
        }
    }
}

/// Validate a Discord Gateway URL before sending any token-bearing frames.
/// Production mode requires `wss://` and a Discord gateway host (`gateway.discord.gg`
/// or `*.discord.gg`). Plaintext `ws://` and non-Discord hosts are permitted only
/// when `allow_insecure_ws` is explicitly enabled for local mock testing.
pub fn validate_gateway_url(raw: &str, allow_insecure_ws: bool) -> Result<()> {
    let Some((scheme, _)) = raw.split_once("://") else {
        bail!("gateway URL missing scheme (expected wss://)");
    };
    let scheme_lower = scheme.to_ascii_lowercase();
    match scheme_lower.as_str() {
        "wss" => {}
        "ws" if allow_insecure_ws => {}
        "ws" => {
            bail!("plaintext ws:// gateway URL is rejected in production (use wss://)");
        }
        _ => {
            bail!("unsupported gateway URL scheme (expected wss://)");
        }
    }

    let (host, _port) = crate::proxy::gateway_host_port(raw)?;

    if !allow_insecure_ws && !is_allowed_discord_host(&host) {
        bail!("gateway host '{host}' is not in the Discord gateway allowlist");
    }

    Ok(())
}

fn is_allowed_discord_host(host: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "gateway.discord.gg" {
        return true;
    }
    let Some(prefix) = host_lower.strip_suffix(".discord.gg") else {
        return false;
    };
    !prefix.is_empty()
        && !prefix.starts_with('.')
        && !prefix.ends_with('.')
        && !prefix.contains("..")
        && prefix.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

fn normalize_gateway_url(raw: &str) -> String {
    if raw.contains('?') {
        raw.to_string()
    } else if raw.ends_with('/') {
        format!("{raw}?v=10&encoding=json")
    } else {
        format!("{raw}/?v=10&encoding=json")
    }
}

#[derive(Debug, Deserialize)]
struct GatewayPayload {
    op: u8,
    #[serde(default)]
    d: Option<Value>,
    #[serde(default)]
    s: Option<u64>,
    #[serde(default)]
    t: Option<String>,
}

pub struct DaemonConfig {
    pub gateway_url: String,
    pub token: SecretToken,
    pub filter: MentionFilter,
    pub state_dir: PathBuf,
    pub backoff: BackoffConfig,
    pub allow_insecure_ws: bool,
    /// Explicit `--proxy-url`; when `None`, proxy configuration falls back
    /// to the `HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy`
    /// environment variables (see `crate::proxy`).
    pub proxy_url: Option<String>,
    pub omit_proxied_gateway_alpn: bool,
}

enum SessionExit {
    ReconnectImmediately,
    ReconnectWithDelay(Duration),
    Backoff,
}

pub async fn run_daemon(cfg: DaemonConfig) -> Result<()> {
    cfg.filter.validate()?;
    validate_gateway_url(&cfg.gateway_url, cfg.allow_insecure_ws)?;
    let _daemon_lock = DaemonLock::acquire(&cfg.state_dir)?;
    let mut inbox = InboxWriter::open(&cfg.state_dir)?;
    let mut state = GatewayState::new_with_policy(
        cfg.gateway_url.clone(),
        cfg.backoff.clone(),
        cfg.allow_insecure_ws,
    );
    if let Some(saved) = load_gateway_session(&cfg.state_dir) {
        info!(
            session_id = %saved.session_id,
            seq = saved.seq,
            "restored persisted gateway session state"
        );
        inbox.seed_seen_message_ids(&saved.recent_message_ids);
        state.restore_persisted_session(saved);
    }

    let mut checkpoint = SessionCheckpoint {
        last_persisted_seq: if state.should_resume() {
            state.seq
        } else {
            None
        },
        last_persisted_at: if state.should_resume() {
            Some(tokio::time::Instant::now())
        } else {
            None
        },
    };

    loop {
        let url = state.connect_url().to_string();
        info!(url = %url, resuming = state.should_resume(), "connecting to Discord Gateway");

        match run_single_session(&url, &cfg, &mut state, &mut inbox, &mut checkpoint).await {
            Ok(SessionExit::ReconnectImmediately) => {
                state.awaiting_heartbeat_ack = false;
            }
            Ok(SessionExit::ReconnectWithDelay(delay)) => {
                state.awaiting_heartbeat_ack = false;
                sleep(delay).await;
            }
            Ok(SessionExit::Backoff) => {
                state.awaiting_heartbeat_ack = false;
                let wait_ms = state.next_backoff_ms();
                warn!(
                    wait_ms,
                    "gateway session ended; backing off before reconnect"
                );
                sleep(Duration::from_millis(wait_ms)).await;
            }
            Err(err) => {
                state.awaiting_heartbeat_ack = false;
                checkpoint
                    .flush_if_dirty(&cfg.state_dir, &state, &inbox)
                    .await;
                let wait_ms = state.next_backoff_ms();
                warn!(error = %err, wait_ms, "gateway error; backing off before reconnect");
                sleep(Duration::from_millis(wait_ms)).await;
            }
        }
    }
}

/// Connect to the gateway, tunneling through an HTTP CONNECT egress proxy
/// when one is configured (explicit flag or proxy environment variables).
/// Without a proxy this is exactly the previous direct-connect path. With a
/// proxy, TLS still runs end-to-end to the gateway host over the tunnel.
async fn connect_gateway(
    url: &str,
    proxy_url: Option<&str>,
    omit_alpn: bool,
) -> Result<(
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    let proxy = crate::proxy::resolve_proxy(url, proxy_url, &|name| std::env::var(name).ok())
        .with_context(|| format!("invalid proxy configuration for {url}"))?;
    let Some(proxy) = proxy else {
        return connect_async(url)
            .await
            .with_context(|| format!("WebSocket connect failed for {url}"));
    };

    let (host, port) = crate::proxy::gateway_host_port(url)?;
    if omit_alpn {
        info!("--omit-proxied-gateway-alpn enabled for proxied Gateway");
    }
    info!(
        proxy = %proxy.endpoint(),
        target = %crate::proxy::format_host_port(&host, port),
        "connecting to Discord Gateway via HTTP CONNECT proxy"
    );
    // Bound the whole proxied establishment (CONNECT + TLS + WebSocket
    // handshake): a proxy that stalls at any stage must surface as a
    // timeout error in the reconnect path, not pin the daemon forever.
    let establish = async {
        let tunnel = crate::proxy::connect_tunnel(&proxy, &host, port).await?;
        let connector = tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(
            crate::tls::gateway_config(omit_alpn),
        ));
        client_async_tls_with_config(url, tunnel, None, Some(connector))
            .await
            .with_context(|| {
                format!(
                    "WebSocket connect failed for {url} via proxy {}",
                    proxy.endpoint()
                )
            })
    };
    match tokio::time::timeout(std::time::Duration::from_secs(30), establish).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "timed out establishing gateway connection via proxy {}",
            proxy.endpoint()
        ),
    }
}

async fn run_single_session(
    url: &str,
    cfg: &DaemonConfig,
    state: &mut GatewayState,
    inbox: &mut InboxWriter,
    checkpoint: &mut SessionCheckpoint,
) -> Result<SessionExit> {
    validate_gateway_url(url, state.allow_insecure_ws)?;
    let (ws_stream, _) =
        connect_gateway(url, cfg.proxy_url.as_deref(), cfg.omit_proxied_gateway_alpn).await?;
    let (mut write, mut read) = ws_stream.split();

    // Wait for op 10 HELLO
    let hello_interval_ms = loop {
        let msg = read
            .next()
            .await
            .context("stream closed before HELLO")?
            .context("WebSocket read error before HELLO")?;
        match msg {
            Message::Text(txt) => {
                let payload: GatewayPayload = match serde_json::from_str(&txt) {
                    Ok(p) => p,
                    Err(err) => {
                        warn!(error = %err, "ignoring malformed gateway frame before HELLO");
                        continue;
                    }
                };
                if payload.op == 10 {
                    let hb = payload
                        .d
                        .as_ref()
                        .and_then(|d| d.get("heartbeat_interval"))
                        .and_then(|v| v.as_u64())
                        .context("HELLO missing d.heartbeat_interval")?;
                    if hb == 0 {
                        bail!("HELLO d.heartbeat_interval must be > 0");
                    }
                    break hb;
                }
            }
            Message::Close(frame) => {
                info!(?frame, "gateway closed WebSocket before HELLO");
                if is_non_resumable_close(&frame) {
                    warn!("non-resumable gateway close code; clearing persisted session for fresh IDENTIFY");
                    state.on_invalid_session(false);
                    state.resume_gateway_url = None;
                    checkpoint.reset();
                    clear_gateway_session(&cfg.state_dir);
                }
                return Ok(SessionExit::Backoff);
            }
            Message::Ping(data) => {
                write.send(Message::Pong(data)).await?;
            }
            _ => {}
        }
    };

    // Send IDENTIFY or RESUME
    let auth_frame = state.build_auth_payload(&cfg.token);
    write.send(Message::Text(auth_frame.to_string())).await?;

    let mut hb_timer = interval(Duration::from_millis(hello_interval_ms));
    hb_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Consume the immediate first tick so the first heartbeat waits for heartbeat_interval_ms.
    hb_timer.tick().await;

    loop {
        tokio::select! {
            _ = hb_timer.tick() => {
                match state.on_heartbeat_tick() {
                    HeartbeatAction::ZombieReconnect => {
                        warn!("missed Heartbeat ACK (op 11); zombie connection detected, reconnecting");
                        checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                        let _ = write.close().await;
                        return Ok(SessionExit::ReconnectImmediately);
                    }
                    HeartbeatAction::SendHeartbeat(seq) => {
                        let hb = json!({ "op": 1, "d": seq });
                        write.send(Message::Text(hb.to_string())).await?;
                        debug!(seq = ?seq, "sent heartbeat");
                    }
                }
            }
            maybe_msg = read.next() => {
                let Some(msg) = maybe_msg else {
                    checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                    return Ok(SessionExit::Backoff);
                };
                let msg = msg?;
                match msg {
                    Message::Text(txt) => {
                        let payload: GatewayPayload = match serde_json::from_str(&txt) {
                            Ok(p) => p,
                            Err(err) => {
                                warn!(error = %err, "ignoring malformed gateway text frame");
                                continue;
                            }
                        };

                        match payload.op {
                            0 => {
                                // Advance seq ONLY after dispatch & inbox append succeed (F3).
                                let immediate_persist = handle_dispatch(
                                    payload.t.as_deref(),
                                    payload.d,
                                    cfg,
                                    state,
                                    inbox,
                                )
                                .await?;
                                state.on_seq(payload.s);
                                checkpoint
                                    .maybe_persist(&cfg.state_dir, state, inbox, immediate_persist)
                                    .await;
                            }
                            1 => {
                                // Server requested immediate heartbeat; arm ACK expectation (F7).
                                let seq = state.on_server_heartbeat_request();
                                state.on_seq(payload.s);
                                let hb = json!({ "op": 1, "d": seq });
                                write.send(Message::Text(hb.to_string())).await?;
                            }
                            7 => {
                                state.on_seq(payload.s);
                                info!("received op 7 Reconnect; reconnecting");
                                checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                                let _ = write.close().await;
                                return Ok(SessionExit::ReconnectImmediately);
                            }
                            9 => {
                                state.on_seq(payload.s);
                                let resumable = payload.d.as_ref().and_then(|v| v.as_bool()).unwrap_or(false);
                                info!(resumable, "received op 9 Invalid Session");
                                state.on_invalid_session(resumable);
                                if !resumable {
                                    checkpoint.reset();
                                    clear_gateway_session(&cfg.state_dir);
                                } else {
                                    checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                                }
                                let jitter = state.invalid_session_jitter_ms();
                                let _ = write.close().await;
                                return Ok(SessionExit::ReconnectWithDelay(Duration::from_millis(jitter)));
                            }
                            11 => {
                                state.on_seq(payload.s);
                                state.on_heartbeat_ack();
                                debug!("received Heartbeat ACK (op 11)");
                            }
                            other => {
                                state.on_seq(payload.s);
                                debug!(op = other, "ignoring gateway op");
                            }
                        }
                    }
                    Message::Close(frame) => {
                        info!(?frame, "gateway closed WebSocket");
                        if is_non_resumable_close(&frame) {
                            warn!("non-resumable gateway close code; clearing persisted session for fresh IDENTIFY");
                            state.on_invalid_session(false);
                            state.resume_gateway_url = None;
                            checkpoint.reset();
                            clear_gateway_session(&cfg.state_dir);
                        } else {
                            checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                        }
                        return Ok(SessionExit::Backoff);
                    }
                    Message::Ping(data) => {
                        write.send(Message::Pong(data)).await?;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_dispatch(
    event_name: Option<&str>,
    data: Option<Value>,
    cfg: &DaemonConfig,
    state: &mut GatewayState,
    inbox: &mut InboxWriter,
) -> Result<bool> {
    let Some(name) = event_name else {
        return Ok(false);
    };
    let mut immediate_persist = false;
    match name {
        "READY" => {
            if let Some(d) = data {
                let session_id = d
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let resume_url = d
                    .get("resume_gateway_url")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                info!(session_id = %session_id, "gateway READY");
                state.on_ready(session_id, resume_url);
                immediate_persist = true;
            }
        }
        "RESUMED" => {
            info!("gateway RESUMED");
            state.on_resumed();
            immediate_persist = true;
        }
        "MESSAGE_CREATE" => {
            if let Some(d) = data {
                match serde_json::from_value::<DiscordMessage>(d) {
                    Ok(msg) => {
                        if cfg.filter.discarded_by_trust_gate(&msg)
                            && cfg.filter.structurally_mentions_bot(&msg)
                        {
                            info!(author_id = %msg.author.id, message_id = %msg.id, "discarded mention from untrusted sender");
                        }
                        if cfg.filter.matches(&msg) {
                            match inbox.append_message_bounded(&msg)? {
                                AppendOutcome::Appended(ev) => {
                                    info!(offset = ev.offset, message_id = %ev.message_id, "appended mention to inbox");
                                    if let Err(err) = send_notify(&cfg.state_dir).await {
                                        warn!(error = %err, "failed to send UDS notify");
                                    }
                                    immediate_persist = true;
                                }
                                AppendOutcome::Duplicate => {
                                    debug!(message_id = %msg.id, "skipping duplicate replayed message; re-notifying waiter");
                                    // B6 E1: if a prior crash happened after inbox append but before
                                    // send_notify, re-poking UDS on replay wakes any waiting listener.
                                    if let Err(err) = send_notify(&cfg.state_dir).await {
                                        warn!(error = %err, "failed to send UDS notify on duplicate replay");
                                    }
                                }
                                AppendOutcome::DroppedCap => {
                                    // Backpressure already logged by InboxWriter.
                                }
                            }
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "skipping unparseable MESSAGE_CREATE");
                    }
                }
            }
        }
        _ => {}
    }
    Ok(immediate_persist)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_ack_zombie_detection() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_seq(Some(42));

        assert_eq!(
            st.on_heartbeat_tick(),
            HeartbeatAction::SendHeartbeat(Some(42))
        );
        assert!(st.awaiting_heartbeat_ack);

        // ACK received -> next tick sends normal heartbeat
        st.on_heartbeat_ack();
        assert!(!st.awaiting_heartbeat_ack);
        assert_eq!(
            st.on_heartbeat_tick(),
            HeartbeatAction::SendHeartbeat(Some(42))
        );

        // No ACK received before next tick -> zombie reconnect
        assert_eq!(st.on_heartbeat_tick(), HeartbeatAction::ZombieReconnect);
    }

    #[test]
    fn invalid_session_false_clears_session_and_uses_resume_gateway_url() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_ready(
            "sess-123".to_string(),
            Some("wss://gateway-us-east1.discord.gg".to_string()),
        );
        st.on_seq(Some(99));
        assert!(st.should_resume());
        assert_eq!(
            st.connect_url(),
            "wss://gateway-us-east1.discord.gg/?v=10&encoding=json"
        );

        // op 9 with d == false clears session_id & seq, but keeps resume_gateway_url
        st.on_invalid_session(false);
        assert!(!st.should_resume());
        assert_eq!(st.session_id, None);
        assert_eq!(st.seq, None);
        assert_eq!(
            st.connect_url(),
            "wss://gateway-us-east1.discord.gg/?v=10&encoding=json"
        );

        let tok = SecretToken::new("tok".to_string()).unwrap();
        let payload = st.build_auth_payload(&tok);
        assert_eq!(payload["op"], 2);
        assert_eq!(payload["d"]["intents"], DISCORD_INTENTS);
    }

    #[test]
    fn invalid_session_true_preserves_session_for_resume() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_ready("sess-123".to_string(), None);
        st.on_seq(Some(7));

        st.on_invalid_session(true);
        assert!(st.should_resume());

        let tok = SecretToken::new("tok".to_string()).unwrap();
        let payload = st.build_auth_payload(&tok);
        assert_eq!(payload["op"], 6);
        assert_eq!(payload["d"]["session_id"], "sess-123");
        assert_eq!(payload["d"]["seq"], 7);
    }

    #[test]
    fn exponential_backoff_respects_identify_quota_and_resets_on_ready() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        assert_eq!(st.next_backoff_ms(), 5_000);
        assert_eq!(st.next_backoff_ms(), 10_000);
        assert_eq!(st.next_backoff_ms(), 20_000);

        st.on_ready("sess-1".to_string(), None);
        assert_eq!(st.next_backoff_ms(), 5_000);
    }

    #[test]
    fn gateway_url_validation_rejects_ws_and_untrusted_hosts() {
        assert!(
            validate_gateway_url("wss://gateway.discord.gg/?v=10&encoding=json", false).is_ok()
        );
        assert!(validate_gateway_url("wss://gateway-us-east1.discord.gg", false).is_ok());
        assert!(validate_gateway_url("ws://127.0.0.1:9000", false).is_err());
        assert!(validate_gateway_url("wss://evil.example.com", false).is_err());
        assert!(validate_gateway_url("wss://discord.gg.evil.com", false).is_err());
        assert!(validate_gateway_url("http://gateway.discord.gg", false).is_err());

        // Test-only opt-in allows local mock ws://
        assert!(validate_gateway_url("ws://127.0.0.1:9000", true).is_ok());
    }

    #[test]
    fn gateway_url_missing_scheme_does_not_leak_credentials() {
        for bad in [
            "user:topsecret@gateway.discord.gg",
            "user:topsecret@wss://gateway.discord.gg",
        ] {
            let err = validate_gateway_url(bad, false).unwrap_err();
            let alt = format!("{err:#}");
            let dbg = format!("{err:?}");
            assert!(!alt.contains("topsecret"), "{bad:?} -> {alt}");
            assert!(!alt.contains("user:topsecret"), "{bad:?} -> {alt}");
            assert!(!dbg.contains("topsecret"), "{bad:?} -> {dbg}");
            assert!(!dbg.contains("user:topsecret"), "{bad:?} -> {dbg}");
        }
    }

    #[test]
    fn gateway_url_validation_rejects_crlf_and_malformed_authorities() {
        let injected = "wss://gateway.discord.gg:443\r\nX-Injected: yes/?v=10&encoding=json";
        assert!(validate_gateway_url(injected, false).is_err());
        assert!(validate_gateway_url(injected, true).is_err());
        assert!(validate_gateway_url("wss://gateway.discord.gg:abc/?v=10", false).is_err());
        assert!(validate_gateway_url("wss://gateway.discord.gg:/?v=10", false).is_err());
        assert!(validate_gateway_url("wss://::1/?v=10", true).is_err());
        assert!(validate_gateway_url("wss://[::1]x:443/?v=10", true).is_err());
    }

    #[test]
    fn malicious_resume_gateway_url_is_rejected_before_connecting() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_ready(
            "sess-1".to_string(),
            Some("wss://evil.attacker.example".to_string()),
        );
        assert_eq!(st.connect_url(), DEFAULT_GATEWAY_URL);
        assert_eq!(st.resume_gateway_url, None);

        st.on_ready(
            "sess-1".to_string(),
            Some("wss://gateway.discord.gg:443\r\nX-Injected: yes/?v=10&encoding=json".to_string()),
        );
        assert_eq!(st.connect_url(), DEFAULT_GATEWAY_URL);
        assert_eq!(st.resume_gateway_url, None);
    }

    #[test]
    fn server_op1_heartbeat_arms_zombie_detection() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_seq(Some(10));
        assert_eq!(st.on_server_heartbeat_request(), Some(10));
        assert!(st.awaiting_heartbeat_ack);
        // Next tick without op 11 ACK detects zombie without sending a double heartbeat
        assert_eq!(st.on_heartbeat_tick(), HeartbeatAction::ZombieReconnect);
    }

    #[test]
    fn persisted_session_roundtrip_and_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_ready(
            "sess-persist-1".to_string(),
            Some("wss://gateway-us-east1.discord.gg".to_string()),
        );
        st.on_seq(Some(42));

        let persisted = st
            .to_persisted_session(vec!["msg-1".to_string(), "msg-2".to_string()])
            .expect("resumable state should serialize");
        save_gateway_session(dir.path(), &persisted).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(gateway_session_path(dir.path())).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        let loaded = load_gateway_session(dir.path()).expect("should load saved session");
        assert_eq!(loaded, persisted);

        let mut restored =
            GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        restored.restore_persisted_session(loaded);
        assert!(restored.should_resume());
        assert_eq!(restored.session_id.as_deref(), Some("sess-persist-1"));
        assert_eq!(restored.seq, Some(42));
        assert_eq!(
            restored.connect_url(),
            "wss://gateway-us-east1.discord.gg/?v=10&encoding=json"
        );
        let tok = SecretToken::new("tok".to_string()).unwrap();
        let auth = restored.build_auth_payload(&tok);
        assert_eq!(auth["op"], 6);
        assert_eq!(auth["d"]["session_id"], "sess-persist-1");
        assert_eq!(auth["d"]["seq"], 42);
    }

    #[test]
    fn corrupt_or_missing_session_file_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_gateway_session(dir.path()).is_none());

        fs::write(gateway_session_path(dir.path()), b"{not valid json").unwrap();
        assert!(load_gateway_session(dir.path()).is_none());

        fs::write(
            gateway_session_path(dir.path()),
            br#"{"session_id":"","seq":5}"#,
        )
        .unwrap();
        assert!(load_gateway_session(dir.path()).is_none());
    }

    #[test]
    fn restore_persisted_session_rejects_untrusted_resume_url() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.restore_persisted_session(PersistedGatewaySession {
            session_id: "sess-1".to_string(),
            seq: 12,
            resume_gateway_url: Some("wss://evil.attacker.example".to_string()),
            recent_message_ids: vec![],
        });
        assert!(st.should_resume());
        assert_eq!(st.connect_url(), DEFAULT_GATEWAY_URL);
        assert_eq!(st.resume_gateway_url, None);
    }

    #[test]
    fn non_resumable_close_4009_and_4007_clear_persisted_session() {
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        let close_4009 = Some(CloseFrame {
            code: CloseCode::Library(4009),
            reason: "Session timed out".into(),
        });
        let close_4007 = Some(CloseFrame {
            code: CloseCode::Library(4007),
            reason: "Invalid seq".into(),
        });
        let close_1000 = Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "Normal".into(),
        });
        assert!(is_non_resumable_close(&close_4009));
        assert!(is_non_resumable_close(&close_4007));
        assert!(!is_non_resumable_close(&close_1000));
        assert!(!is_non_resumable_close(&None));

        let dir = tempfile::tempdir().unwrap();
        save_gateway_session(
            dir.path(),
            &PersistedGatewaySession {
                session_id: "s1".to_string(),
                seq: 3,
                resume_gateway_url: None,
                recent_message_ids: vec![],
            },
        )
        .unwrap();
        assert!(gateway_session_path(dir.path()).exists());
        clear_gateway_session(dir.path());
        assert!(!gateway_session_path(dir.path()).exists());
    }

    #[test]
    fn duplicate_replayed_message_id_is_deduped_across_restart_and_compaction() {
        use crate::filter::{DiscordMessage, DiscordUser};
        use crate::inbox::{ack_offset, read_unread, read_watermark, InboxLimits};

        let dir = tempfile::tempdir().unwrap();
        let make_msg = |id: &str, content: &str| DiscordMessage {
            id: id.to_string(),
            channel_id: "ch1".to_string(),
            guild_id: None,
            author: DiscordUser {
                id: "u1".to_string(),
                username: Some("alice".to_string()),
                bot: false,
            },
            content: content.to_string(),
            timestamp: "2026-12-16T00:00:00Z".to_string(),
            mentions: vec![],
            mention_roles: vec![],
        };

        let mut writer = InboxWriter::open_with_limits(
            dir.path(),
            InboxLimits {
                max_content_bytes: 1024,
                max_inbox_bytes: 4096,
                max_inbox_events: 1,
            },
        )
        .unwrap();

        let ev1 = match writer
            .append_message_bounded(&make_msg("m100", "hello"))
            .unwrap()
        {
            AppendOutcome::Appended(ev) => ev,
            other => panic!("expected Appended, got {other:?}"),
        };
        assert_eq!(ev1.offset, 1);

        // Replay of m100 while still in inbox.jsonl is deduped.
        assert_eq!(
            writer
                .append_message_bounded(&make_msg("m100", "hello"))
                .unwrap(),
            AppendOutcome::Duplicate
        );

        // Ack offset 1 and append m101 so inbox compaction removes m100 from inbox.jsonl.
        ack_offset(dir.path(), 1).unwrap();
        assert_eq!(read_watermark(dir.path()).unwrap(), 1);
        assert!(matches!(
            writer
                .append_message_bounded(&make_msg("m101", "world"))
                .unwrap(),
            AppendOutcome::Appended(_)
        ));
        let recent = writer.recent_message_ids();

        // Simulate daemon restart: reopen InboxWriter and seed from persisted recent_message_ids.
        let mut reopened = InboxWriter::open(dir.path()).unwrap();
        reopened.seed_seen_message_ids(&recent);

        // Replayed m100 (even though compacted from inbox.jsonl) and m101 must both be deduped.
        assert_eq!(
            reopened
                .append_message_bounded(&make_msg("m100", "hello"))
                .unwrap(),
            AppendOutcome::Duplicate
        );
        assert_eq!(
            reopened
                .append_message_bounded(&make_msg("m101", "world"))
                .unwrap(),
            AppendOutcome::Duplicate
        );
        let unread = read_unread(dir.path(), read_watermark(dir.path()).unwrap()).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].message_id, "m101");
    }
}
