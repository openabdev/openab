use crate::filter::{DiscordMessage, MentionFilter};
use crate::inbox::InboxWriter;
use crate::token::SecretToken;
use crate::uds::send_notify;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::{interval, sleep, MissedTickBehavior};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";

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

#[derive(Debug, Clone)]
pub struct GatewayState {
    pub base_url: String,
    pub resume_gateway_url: Option<String>,
    pub session_id: Option<String>,
    pub seq: Option<u64>,
    pub awaiting_heartbeat_ack: bool,
    pub backoff_ms: u64,
    pub config: BackoffConfig,
}

impl GatewayState {
    pub fn new(base_url: String, config: BackoffConfig) -> Self {
        let backoff_ms = config.min_backoff_ms;
        Self {
            base_url,
            resume_gateway_url: None,
            session_id: None,
            seq: None,
            awaiting_heartbeat_ack: false,
            backoff_ms,
            config,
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
        self.resume_gateway_url = resume_url.map(|u| normalize_gateway_url(&u));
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

    pub fn on_heartbeat_ack(&mut self) {
        self.awaiting_heartbeat_ack = false;
    }

    pub fn on_invalid_session(&mut self, resumable: bool) {
        if !resumable {
            self.session_id = None;
            self.seq = None;
        }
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
}

enum SessionExit {
    ReconnectImmediately,
    ReconnectWithDelay(Duration),
    Backoff,
}

pub async fn run_daemon(cfg: DaemonConfig) -> Result<()> {
    let mut inbox = InboxWriter::open(&cfg.state_dir)?;
    let mut state = GatewayState::new(cfg.gateway_url.clone(), cfg.backoff.clone());

    loop {
        let url = state.connect_url().to_string();
        info!(url = %url, resuming = state.should_resume(), "connecting to Discord Gateway");

        match run_single_session(&url, &cfg, &mut state, &mut inbox).await {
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
                let wait_ms = state.next_backoff_ms();
                warn!(error = %err, wait_ms, "gateway error; backing off before reconnect");
                sleep(Duration::from_millis(wait_ms)).await;
            }
        }
    }
}

async fn run_single_session(
    url: &str,
    cfg: &DaemonConfig,
    state: &mut GatewayState,
    inbox: &mut InboxWriter,
) -> Result<SessionExit> {
    let (ws_stream, _) = connect_async(url)
        .await
        .with_context(|| format!("WebSocket connect failed for {url}"))?;
    let (mut write, mut read) = ws_stream.split();

    // Wait for op 10 HELLO
    let hello_interval_ms = loop {
        let msg = read
            .next()
            .await
            .context("stream closed before HELLO")?
            .context("WebSocket read error before HELLO")?;
        if let Message::Text(txt) = msg {
            let payload: GatewayPayload = serde_json::from_str(&txt)?;
            if payload.op == 10 {
                let hb = payload
                    .d
                    .as_ref()
                    .and_then(|d| d.get("heartbeat_interval"))
                    .and_then(|v| v.as_u64())
                    .context("HELLO missing d.heartbeat_interval")?;
                break hb;
            }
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
                    return Ok(SessionExit::Backoff);
                };
                let msg = msg?;
                match msg {
                    Message::Text(txt) => {
                        let payload: GatewayPayload = serde_json::from_str(&txt)?;
                        state.on_seq(payload.s);

                        match payload.op {
                            0 => {
                                handle_dispatch(
                                    payload.t.as_deref(),
                                    payload.d,
                                    cfg,
                                    state,
                                    inbox,
                                ).await?;
                            }
                            1 => {
                                // Server requested immediate heartbeat
                                let hb = json!({ "op": 1, "d": state.seq });
                                write.send(Message::Text(hb.to_string())).await?;
                            }
                            7 => {
                                info!("received op 7 Reconnect; reconnecting");
                                let _ = write.close().await;
                                return Ok(SessionExit::ReconnectImmediately);
                            }
                            9 => {
                                let resumable = payload.d.as_ref().and_then(|v| v.as_bool()).unwrap_or(false);
                                info!(resumable, "received op 9 Invalid Session");
                                state.on_invalid_session(resumable);
                                let jitter = state.invalid_session_jitter_ms();
                                let _ = write.close().await;
                                return Ok(SessionExit::ReconnectWithDelay(Duration::from_millis(jitter)));
                            }
                            11 => {
                                state.on_heartbeat_ack();
                                debug!("received Heartbeat ACK (op 11)");
                            }
                            other => {
                                debug!(op = other, "ignoring gateway op");
                            }
                        }
                    }
                    Message::Close(frame) => {
                        info!(?frame, "gateway closed WebSocket");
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
) -> Result<()> {
    let Some(name) = event_name else {
        return Ok(());
    };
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
            }
        }
        "RESUMED" => {
            info!("gateway RESUMED");
            state.on_resumed();
        }
        "MESSAGE_CREATE" => {
            if let Some(d) = data {
                match serde_json::from_value::<DiscordMessage>(d) {
                    Ok(msg) => {
                        if cfg.filter.matches(&msg) {
                            let ev = inbox.append_message(&msg)?;
                            info!(offset = ev.offset, message_id = %ev.message_id, "appended mention to inbox");
                            if let Err(err) = send_notify(&cfg.state_dir).await {
                                warn!(error = %err, "failed to send UDS notify");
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
    Ok(())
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
}
