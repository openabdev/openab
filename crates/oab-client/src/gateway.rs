use crate::filter::{DiscordMessage, DiscordReactionAdd, MentionFilter};
use crate::inbox::{ensure_state_dir, is_newer_snowflake, AppendOutcome, InboxWriter};
use crate::lock::DaemonLock;
use crate::reply::{decode_http_response, discord_request};
use crate::token::SecretToken;
use crate::uds::send_notify;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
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
use tracing::{debug, error, info, warn};

pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
pub const GATEWAY_SESSION_FILE: &str = "gateway_session.json";
const MAX_SESSION_FILE_BYTES: u64 = 64 * 1024;
const SESSION_PERSIST_INTERVAL: Duration = Duration::from_secs(2);
const SESSION_PERSIST_SEQ_STRIDE: u64 = 25;
const DEFAULT_HELLO_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub const LAST_SEEN_IDS_FILE: &str = "last_seen_ids.json";
pub const DAEMON_STATUS_FILE: &str = "daemon_status.json";
const RECONCILE_LOOKBACK_SECS: i64 = 60 * 60;
const RECONCILE_MESSAGE_LIMIT: usize = 50;
const RECONCILE_PAGE_LIMIT: usize = 100;
const MAX_RECONCILE_PAGES: usize = 10;
const MAX_RECONCILE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Discord intents: GUILDS (1<<0) | GUILD_MESSAGES (1<<9) | GUILD_MESSAGE_REACTIONS (1<<10) | DIRECT_MESSAGES (1<<12) | DIRECT_MESSAGE_REACTIONS (1<<13) | MESSAGE_CONTENT (1<<15)
pub const DISCORD_INTENTS: u64 =
    (1 << 0) | (1 << 9) | (1 << 10) | (1 << 12) | (1 << 13) | (1 << 15);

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<String>,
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

#[derive(Debug, Clone, Default)]
pub struct LastSeenIds {
    channels: BTreeMap<String, String>,
    dirty: bool,
}

pub fn last_seen_ids_path(state_dir: &Path) -> PathBuf {
    state_dir.join(LAST_SEEN_IDS_FILE)
}

pub fn daemon_status_path(state_dir: &Path) -> PathBuf {
    state_dir.join(DAEMON_STATUS_FILE)
}

/// Subsystem name recorded in `daemon_status.json` when vendor token auth fails.
pub const DEGRADED_REASON_VENDOR_AUTH: &str = "vendor_auth";
/// Subsystem name recorded in `daemon_status.json` when a Gateway heartbeat ACK (op 11) is missed.
pub const DEGRADED_REASON_GATEWAY_HEARTBEAT: &str = "gateway_heartbeat";
/// Subsystem name recorded in `daemon_status.json` on Gateway dispatch/frame/parse failures.
pub const DEGRADED_REASON_GATEWAY_DISPATCH: &str = "gateway_dispatch";
/// Subsystem name recorded in `daemon_status.json` on inbox append/write/backpressure failures.
pub const DEGRADED_REASON_INBOX_WRITE: &str = "inbox_write";
/// Subsystem name recorded in `daemon_status.json` when an egress proxy rejects CONNECT with HTTP 407.
pub const DEGRADED_REASON_PROXY_AUTH: &str = "proxy_auth";
/// Advisory flock file serializing read-modify-write updates to `daemon_status.json`.
pub const DAEMON_STATUS_LOCK_FILE: &str = "daemon_status.lock";

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Per-reason degraded continuity tracking so unrelated single-failure spikes
/// across different subsystems never combine to trigger an escalation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegradedReasonState {
    #[serde(default)]
    pub since: u64,
    #[serde(default)]
    pub last_failure_at: u64,
    #[serde(default)]
    pub failure_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub status: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<String>,
    pub updated_at: String,
    /// Epoch seconds when the current continuous degraded episode began (earliest active reason `since`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_since: Option<u64>,
    /// Epoch seconds of the most recent failure across active degraded reasons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_last_failure_at: Option<u64>,
    /// Total number of degraded failures observed across active degraded reasons.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub degraded_failure_count: u64,
    /// Named subsystem(s) currently causing degradation (sorted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded_reasons: Vec<String>,
    /// Per-reason continuity state keyed by subsystem reason name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub degraded_reason_states: BTreeMap<String, DegradedReasonState>,
}

struct DaemonStatusLockGuard {
    _file: std::fs::File,
}

impl DaemonStatusLockGuard {
    fn acquire(state_dir: &Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        ensure_state_dir(state_dir)?;
        let path = state_dir.join(DAEMON_STATUS_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("failed to open status lock {}", path.display()))?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).with_context(|| format!("flock failed on {}", path.display()));
        }
    }
}

pub(crate) fn write_json_0600_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(value)?;
    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)
        .with_context(|| format!("failed to open temp file {}", tmp_path.display()))?;
    f.write_all(json.as_bytes())?;
    f.write_all(
        b"
",
    )?;
    f.sync_all()?;
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

/// Inner helper for callers that already hold `DaemonStatusLockGuard`.
/// Avoids flock re-entrancy when read-modify-write paths persist their update.
fn write_daemon_status_locked(state_dir: &Path, status: &DaemonStatus) -> Result<()> {
    write_json_0600_atomic(&daemon_status_path(state_dir), status)
}

/// Atomically write `daemon_status.json` under `DaemonStatusLockGuard` so full-file
/// writers (including shutdown and terminal-close paths) are serialized with all
/// read-modify-write paths and never race on the per-PID temp file.
pub fn write_daemon_status(state_dir: &Path, status: &DaemonStatus) -> Result<()> {
    let _lock = DaemonStatusLockGuard::acquire(state_dir)?;
    write_daemon_status_locked(state_dir, status)
}

/// Migrate legacy PR 1 top-level degraded fields (written before `degraded_reason_states`
/// existed) into per-reason state before mutating, so upgrading never silently resets
/// or drops existing `vendor_auth` continuity.
fn migrate_legacy_degraded_fields(st: &mut DaemonStatus) {
    if !st.degraded_reason_states.is_empty() {
        return;
    }
    let Some(since) = st.degraded_since else {
        return;
    };
    if st.degraded_reasons.is_empty() {
        return;
    }
    let last_failure_at = st.degraded_last_failure_at.unwrap_or(since).max(since);
    let failure_count = st.degraded_failure_count.max(1);
    for reason in &st.degraded_reasons {
        st.degraded_reason_states.insert(
            reason.clone(),
            DegradedReasonState {
                since,
                last_failure_at,
                failure_count,
            },
        );
    }
}

/// Recompute the backward-compatible top-level summary fields from `degraded_reason_states`.
fn recompute_degraded_summary(st: &mut DaemonStatus) {
    st.degraded_reasons = st.degraded_reason_states.keys().cloned().collect();
    st.degraded_since = st.degraded_reason_states.values().map(|s| s.since).min();
    st.degraded_last_failure_at = st
        .degraded_reason_states
        .values()
        .map(|s| s.last_failure_at)
        .max();
    st.degraded_failure_count = st
        .degraded_reason_states
        .values()
        .map(|s| s.failure_count)
        .fold(0u64, u64::saturating_add);
}

/// Write `status` atomically while preserving prior degraded episode fields
/// if the existing `daemon_status.json` belongs to the same daemon identity
/// `(pid, pid_start_time)` and `status` carries none of its own.
/// Serialized with `daemon_status.lock` across all read-modify-write paths.
fn write_daemon_status_preserving_degraded(state_dir: &Path, status: &DaemonStatus) -> Result<()> {
    let _lock = DaemonStatusLockGuard::acquire(state_dir)?;
    let mut next = status.clone();
    if next.degraded_since.is_none()
        && next.degraded_reasons.is_empty()
        && next.degraded_reason_states.is_empty()
    {
        if let Some(prev) = read_daemon_status(state_dir) {
            if prev.pid == next.pid && prev.pid_start_time == next.pid_start_time {
                next.degraded_since = prev.degraded_since;
                next.degraded_last_failure_at = prev.degraded_last_failure_at;
                next.degraded_failure_count = prev.degraded_failure_count;
                next.degraded_reasons = prev.degraded_reasons;
                next.degraded_reason_states = prev.degraded_reason_states;
            }
        }
    }
    write_daemon_status_locked(state_dir, &next)
}

/// Atomically write `status` while preserving all uncleared degraded episode
/// fields (including across PID changes, until explicitly cleared on recovery)
/// and recording `reason` under a single `daemon_status.lock` hold.
fn write_daemon_status_with_degraded_reason(
    state_dir: &Path,
    status: &DaemonStatus,
    reason: &str,
    now_secs: u64,
) -> Result<()> {
    let _lock = DaemonStatusLockGuard::acquire(state_dir)?;
    let mut next = status.clone();
    if next.degraded_since.is_none()
        && next.degraded_reasons.is_empty()
        && next.degraded_reason_states.is_empty()
    {
        if let Some(mut prev) = read_daemon_status(state_dir) {
            // Preserve all uncleared degraded reasons across both same-PID and
            // cross-PID writes until explicitly cleared by recovery (READY,
            // RESUMED, SIGTERM, or terminal close). Migrating legacy fields
            // ensures older status files without `degraded_reason_states` are
            // carried forward intact too.
            migrate_legacy_degraded_fields(&mut prev);
            next.degraded_since = prev.degraded_since;
            next.degraded_last_failure_at = prev.degraded_last_failure_at;
            next.degraded_failure_count = prev.degraded_failure_count;
            next.degraded_reasons = prev.degraded_reasons;
            next.degraded_reason_states = prev.degraded_reason_states;
        }
    }
    migrate_legacy_degraded_fields(&mut next);
    next.degraded_reason_states
        .entry(reason.to_string())
        .and_modify(|s| {
            s.last_failure_at = s.last_failure_at.max(now_secs);
            s.failure_count = s.failure_count.saturating_add(1);
        })
        .or_insert(DegradedReasonState {
            since: now_secs,
            last_failure_at: now_secs,
            failure_count: 1,
        });
    recompute_degraded_summary(&mut next);
    write_daemon_status_locked(state_dir, &next)
}

#[cfg(test)]
pub(crate) fn record_daemon_status_with_degraded_reason_for_test(
    state_dir: &Path,
    status: &DaemonStatus,
    reason: &str,
    now_secs: u64,
) -> Result<()> {
    write_daemon_status_with_degraded_reason(state_dir, status, reason, now_secs)
}

/// Record a named degraded subsystem failure in `daemon_status.json`.
///
/// - No-op if `daemon_status.json` does not exist (never fabricates a status file).
/// - Serialized with `daemon_status.lock` across all read-modify-write paths.
/// - Tracks continuity per reason in `degraded_reason_states` and derives
///   backward-compatible summary fields (`degraded_since`, `degraded_reasons`,
///   `degraded_last_failure_at`, `degraded_failure_count`).
pub fn record_daemon_degraded_reason(state_dir: &Path, reason: &str, now_secs: u64) -> Result<()> {
    let _lock = DaemonStatusLockGuard::acquire(state_dir)?;
    let Some(mut st) = read_daemon_status(state_dir) else {
        return Ok(());
    };
    migrate_legacy_degraded_fields(&mut st);
    let entry = st
        .degraded_reason_states
        .entry(reason.to_string())
        .or_insert(DegradedReasonState {
            since: now_secs,
            last_failure_at: now_secs,
            failure_count: 0,
        });
    entry.last_failure_at = now_secs.max(entry.last_failure_at);
    entry.failure_count = entry.failure_count.saturating_add(1);
    recompute_degraded_summary(&mut st);
    write_daemon_status_locked(state_dir, &st)
}

/// Clear a named degraded subsystem reason from `daemon_status.json`.
///
/// - Serialized with `daemon_status.lock` across all read-modify-write paths.
/// - No-op (zero write) if `daemon_status.json` is absent or does not contain `reason`.
/// - Recomputes summary fields from remaining reasons, clearing all degraded
///   fields when the last reason is removed.
pub fn clear_daemon_degraded_reason(state_dir: &Path, reason: &str) -> Result<()> {
    let _lock = DaemonStatusLockGuard::acquire(state_dir)?;
    let Some(mut st) = read_daemon_status(state_dir) else {
        return Ok(());
    };
    migrate_legacy_degraded_fields(&mut st);
    let removed_state = st.degraded_reason_states.remove(reason).is_some();
    let before = st.degraded_reasons.len();
    st.degraded_reasons.retain(|r| r != reason);
    let removed_legacy = st.degraded_reasons.len() != before;
    if !removed_state && !removed_legacy {
        return Ok(());
    }
    if !st.degraded_reason_states.is_empty() || removed_state {
        recompute_degraded_summary(&mut st);
    } else if st.degraded_reasons.is_empty() {
        st.degraded_since = None;
        st.degraded_last_failure_at = None;
        st.degraded_failure_count = 0;
    }
    write_daemon_status_locked(state_dir, &st)
}

pub fn read_daemon_status(state_dir: &Path) -> Option<DaemonStatus> {
    let path = daemon_status_path(state_dir);
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > MAX_SESSION_FILE_BYTES {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

impl LastSeenIds {
    pub fn load(state_dir: &Path, inbox: &InboxWriter) -> Self {
        let mut channels = BTreeMap::new();
        let path = last_seen_ids_path(state_dir);
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() <= MAX_SESSION_FILE_BYTES {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Ok(parsed) = serde_json::from_str::<BTreeMap<String, String>>(&raw) {
                        for (ch, id) in parsed {
                            if !ch.is_empty() && !id.is_empty() {
                                channels.insert(ch, id);
                            }
                        }
                    }
                }
            }
        }
        let mut dirty = false;
        for (ch, id) in inbox.known_channel_max_ids() {
            match channels.get(ch) {
                Some(cur) if !is_newer_snowflake(id, cur) => {}
                _ => {
                    channels.insert(ch.clone(), id.clone());
                    dirty = true;
                }
            }
        }
        Self { channels, dirty }
    }

    pub fn is_empty(&self) -> bool {
        self.channels.is_empty()
    }

    pub fn contains(&self, channel_id: &str) -> bool {
        self.channels.contains_key(channel_id)
    }

    pub fn get(&self, channel_id: &str) -> Option<&str> {
        self.channels.get(channel_id).map(|s| s.as_str())
    }

    pub fn observe(&mut self, channel_id: &str, message_id: &str) -> bool {
        if channel_id.is_empty() || message_id.is_empty() {
            return false;
        }
        match self.channels.get(channel_id) {
            Some(cur) if !is_newer_snowflake(message_id, cur) => false,
            _ => {
                self.channels
                    .insert(channel_id.to_string(), message_id.to_string());
                self.dirty = true;
                true
            }
        }
    }

    pub fn target_channels(&self, configured_channel: Option<&str>) -> Vec<String> {
        let mut set: BTreeSet<String> = self.channels.keys().cloned().collect();
        if let Some(ch) = configured_channel {
            if !ch.is_empty() {
                set.insert(ch.to_string());
            }
        }
        set.into_iter().collect()
    }

    pub fn flush_if_dirty(&mut self, state_dir: &Path) {
        if !self.dirty {
            return;
        }
        if let Err(err) = ensure_state_dir(state_dir)
            .and_then(|()| write_json_0600_atomic(&last_seen_ids_path(state_dir), &self.channels))
        {
            warn!(error = %err, "failed to persist last_seen_ids.json");
            return;
        }
        self.dirty = false;
    }
}

/// A gateway close that Discord's close-code table marks Reconnect=false.
/// Retrying cannot succeed until the operator fixes the token, intents or
/// configuration, so the daemon exits with this error instead of backing off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalGatewayClose {
    pub code: u16,
    pub meaning: &'static str,
}

impl std::fmt::Display for TerminalGatewayClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Discord Gateway closed with code {} ({}); Discord does not allow a reconnect after it",
            self.code, self.meaning
        )
    }
}

impl std::error::Error for TerminalGatewayClose {}

/// The close's reason text comes from the server, so only the code and a
/// fixed meaning are kept.
fn terminal_close(frame: &Option<CloseFrame<'_>>) -> Option<TerminalGatewayClose> {
    let code = u16::from(frame.as_ref()?.code);
    let meaning = match code {
        4004 => "authentication failed",
        4010 => "invalid shard",
        4011 => "sharding required",
        4012 => "invalid API version",
        4013 => "invalid intent(s)",
        4014 => "disallowed intent(s)",
        _ => return None,
    };
    Some(TerminalGatewayClose { code, meaning })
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
    pub has_prior_session: bool,
    pub last_event_at: Option<DateTime<Utc>>,
    pub disconnected_at: Option<tokio::time::Instant>,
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
            has_prior_session: false,
            last_event_at: None,
            disconnected_at: None,
        }
    }

    pub fn mark_disconnected(&mut self) {
        if self.has_prior_session && self.disconnected_at.is_none() {
            self.disconnected_at = Some(tokio::time::Instant::now());
        }
    }

    pub fn gap_duration_ms(&self, now_utc: DateTime<Utc>) -> u64 {
        if let Some(disc) = self.disconnected_at {
            return disc.elapsed().as_millis() as u64;
        }
        if self.has_prior_session {
            if let Some(last) = self.last_event_at {
                return (now_utc - last).num_milliseconds().max(0) as u64;
            }
        }
        0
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
        self.has_prior_session = true;
        self.disconnected_at = None;
        self.last_event_at = Some(Utc::now());
    }

    pub fn on_resumed(&mut self) {
        self.backoff_ms = self.config.min_backoff_ms;
        self.has_prior_session = true;
        self.disconnected_at = None;
        self.last_event_at = Some(Utc::now());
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
            self.resume_gateway_url = None;
        }
    }

    pub fn restore_persisted_session(&mut self, saved: PersistedGatewaySession) {
        self.session_id = Some(saved.session_id);
        self.seq = Some(saved.seq);
        self.has_prior_session = true;
        self.last_event_at = saved
            .last_event_at
            .as_deref()
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.with_timezone(&Utc));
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
            last_event_at: self.last_event_at.map(|dt| dt.to_rfc3339()),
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
    /// Optional Discord REST API base URL override for tests (defaults to `https://discord.com/api/v10`).
    pub discord_api_base: Option<String>,
}

enum SessionExit {
    ReconnectImmediately,
    ReconnectWithDelay(Duration),
    Backoff { established: bool },
    BackpressureBackoff,
}

enum DispatchOutcome {
    Continue {
        immediate_persist: bool,
        established: bool,
        user_event_succeeded: bool,
    },
    BackpressureReconnect,
}

#[cfg(test)]
#[derive(Clone, Default)]
struct DaemonTestHooks {
    tls_connector: Option<tokio_tungstenite::Connector>,
    hello_timeout: Option<Duration>,
    inbox_limits: Option<crate::inbox::InboxLimits>,
}

#[cfg(test)]
tokio::task_local! {
    static TEST_HOOKS: DaemonTestHooks;
}

fn test_tls_connector() -> Option<tokio_tungstenite::Connector> {
    #[cfg(test)]
    {
        TEST_HOOKS
            .try_with(|h| h.tls_connector.clone())
            .ok()
            .flatten()
    }
    #[cfg(not(test))]
    {
        None
    }
}

fn hello_timeout() -> Duration {
    #[cfg(test)]
    {
        TEST_HOOKS
            .try_with(|h| h.hello_timeout)
            .ok()
            .flatten()
            .unwrap_or(DEFAULT_HELLO_TIMEOUT)
    }
    #[cfg(not(test))]
    {
        DEFAULT_HELLO_TIMEOUT
    }
}

fn open_daemon_inbox(state_dir: &Path) -> Result<InboxWriter> {
    #[cfg(test)]
    {
        if let Ok(Some(limits)) = TEST_HOOKS.try_with(|h| h.inbox_limits) {
            return InboxWriter::open_with_limits(state_dir, limits);
        }
    }
    InboxWriter::open(state_dir)
}

fn record_session_failure(consecutive_errors: &mut u32, state: &mut GatewayState) {
    *consecutive_errors = consecutive_errors.saturating_add(1);
    if *consecutive_errors >= 3 && state.resume_gateway_url.is_some() {
        warn!(
            consecutive_errors = *consecutive_errors,
            "repeated gateway errors on resume_gateway_url; falling back to base gateway URL"
        );
        state.resume_gateway_url = None;
    }
}

#[derive(Clone)]
pub(crate) struct DaemonShutdown {
    rx: tokio::sync::watch::Receiver<Option<&'static str>>,
}

impl DaemonShutdown {
    pub fn install() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigint = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
        let mut sigterm = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
        let mut sighup = signal(SignalKind::hangup()).context("install SIGHUP handler")?;
        let (tx, rx) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            let sig_name = tokio::select! {
                _ = sigint.recv() => "SIGINT",
                _ = sigterm.recv() => "SIGTERM",
                _ = sighup.recv() => "SIGHUP",
            };
            let _ = tx.send(Some(sig_name));
        });
        Ok(Self { rx })
    }

    #[cfg(test)]
    pub fn from_channel() -> (tokio::sync::watch::Sender<Option<&'static str>>, Self) {
        let (tx, rx) = tokio::sync::watch::channel(None);
        (tx, Self { rx })
    }

    pub async fn wait(&mut self) -> &'static str {
        let _ = self.rx.wait_for(|v| v.is_some()).await;
        self.rx.borrow().unwrap_or("UNKNOWN")
    }
}

pub async fn run_daemon(cfg: DaemonConfig) -> Result<()> {
    let shutdown = DaemonShutdown::install()?;
    run_daemon_inner(cfg, shutdown).await
}

pub(crate) async fn run_daemon_inner(
    cfg: DaemonConfig,
    mut shutdown: DaemonShutdown,
) -> Result<()> {
    cfg.filter.validate()?;
    validate_gateway_url(&cfg.gateway_url, cfg.allow_insecure_ws)?;
    let _daemon_lock = DaemonLock::acquire(&cfg.state_dir)?;
    let mut inbox = open_daemon_inbox(&cfg.state_dir)?;
    info!(
        pid = std::process::id(),
        state_dir = %cfg.state_dir.display(),
        "oab-client daemon started"
    );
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
        if state.last_event_at.is_none() {
            state.last_event_at = inbox
                .last_event_timestamp()
                .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                .map(|dt| dt.with_timezone(&Utc));
        }
    }

    let mut last_seen = LastSeenIds::load(&cfg.state_dir, &inbox);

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

    let mut consecutive_errors: u32 = 0;

    loop {
        let url = state.connect_url().to_string();
        let auth_mode = if state.should_resume() {
            "resume"
        } else {
            "identify"
        };
        info!(
            url = %url,
            resuming = state.should_resume(),
            auth_mode,
            has_prior_session = state.has_prior_session,
            "connecting to Discord Gateway"
        );

        let session_result = tokio::select! {
            sig = shutdown.wait() => {
                warn!(
                    pid = std::process::id(),
                    signal = sig,
                    "oab-client daemon received termination signal; flushing session and exiting"
                );
                checkpoint
                    .flush_if_dirty(&cfg.state_dir, &state, &inbox)
                    .await;
                last_seen.flush_if_dirty(&cfg.state_dir);
                let _ = write_daemon_status(
                    &cfg.state_dir,
                    &DaemonStatus {
                        status: "stopped".to_string(),
                        pid: std::process::id(),
                        pid_start_time: crate::process::process_start_time(std::process::id()),
                        session_id: state.session_id.clone(),
                        auth_mode: None,
                        ready_at: None,
                        updated_at: Utc::now().to_rfc3339(),
                        degraded_since: None,
                        degraded_last_failure_at: None,
                        degraded_failure_count: 0,
                        degraded_reasons: Vec::new(),
                        degraded_reason_states: BTreeMap::new(),
                    },
                );
                return Ok(());
            }
            res = run_single_session(
                &url,
                &cfg,
                &mut state,
                &mut inbox,
                &mut last_seen,
                &mut checkpoint,
            ) => res,
        };

        let delay_to_sleep = match session_result {
            Ok(SessionExit::ReconnectImmediately) => {
                consecutive_errors = 0;
                state.awaiting_heartbeat_ack = false;
                state.mark_disconnected();
                None
            }
            Ok(SessionExit::ReconnectWithDelay(delay)) => {
                consecutive_errors = 0;
                state.awaiting_heartbeat_ack = false;
                state.mark_disconnected();
                Some(delay)
            }
            Ok(SessionExit::BackpressureBackoff) => {
                consecutive_errors = 0;
                state.awaiting_heartbeat_ack = false;
                state.mark_disconnected();
                let wait_ms = state.next_backoff_ms();
                warn!(
                    wait_ms,
                    gap_duration_ms = state.gap_duration_ms(Utc::now()),
                    "inbox capacity backpressure; backing off before reconnect"
                );
                Some(Duration::from_millis(wait_ms))
            }
            Ok(SessionExit::Backoff { established }) => {
                if established {
                    consecutive_errors = 0;
                } else {
                    record_session_failure(&mut consecutive_errors, &mut state);
                }
                state.awaiting_heartbeat_ack = false;
                state.mark_disconnected();
                let wait_ms = state.next_backoff_ms();
                warn!(
                    wait_ms,
                    established,
                    gap_duration_ms = state.gap_duration_ms(Utc::now()),
                    "gateway session ended; backing off before reconnect"
                );
                Some(Duration::from_millis(wait_ms))
            }
            Err(err) if err.downcast_ref::<crate::proxy::ProxyAuthError>().is_some() => {
                error!(
                    error = %err,
                    "egress proxy rejected CONNECT with HTTP 407; preserving persisted gateway session and exiting for fresh-environment respawn"
                );
                // Preserve gateway_session.json so a fresh-environment respawn can RESUME.
                state.awaiting_heartbeat_ack = false;
                state.mark_disconnected();
                checkpoint
                    .flush_if_dirty(&cfg.state_dir, &state, &inbox)
                    .await;
                last_seen.flush_if_dirty(&cfg.state_dir);
                let now_secs = Utc::now().timestamp().max(0) as u64;
                let _ = write_daemon_status_with_degraded_reason(
                    &cfg.state_dir,
                    &DaemonStatus {
                        status: "stopped".to_string(),
                        pid: std::process::id(),
                        pid_start_time: crate::process::process_start_time(std::process::id()),
                        session_id: state.session_id.clone(),
                        auth_mode: None,
                        ready_at: None,
                        updated_at: Utc::now().to_rfc3339(),
                        degraded_since: None,
                        degraded_last_failure_at: None,
                        degraded_failure_count: 0,
                        degraded_reasons: Vec::new(),
                        degraded_reason_states: BTreeMap::new(),
                    },
                    DEGRADED_REASON_PROXY_AUTH,
                    now_secs,
                );
                return Err(err);
            }
            Err(err) if err.is::<TerminalGatewayClose>() => {
                error!(
                    error = %err,
                    "clearing persisted gateway session and exiting instead of reconnecting"
                );
                state.on_invalid_session(false);
                state.resume_gateway_url = None;
                checkpoint.reset();
                clear_gateway_session(&cfg.state_dir);
                last_seen.flush_if_dirty(&cfg.state_dir);
                let _ = write_daemon_status(
                    &cfg.state_dir,
                    &DaemonStatus {
                        status: "stopped".to_string(),
                        pid: std::process::id(),
                        pid_start_time: crate::process::process_start_time(std::process::id()),
                        session_id: None,
                        auth_mode: None,
                        ready_at: None,
                        updated_at: Utc::now().to_rfc3339(),
                        degraded_since: None,
                        degraded_last_failure_at: None,
                        degraded_failure_count: 0,
                        degraded_reasons: Vec::new(),
                        degraded_reason_states: BTreeMap::new(),
                    },
                );
                return Err(err);
            }
            Err(err) => {
                state.awaiting_heartbeat_ack = false;
                state.mark_disconnected();
                checkpoint
                    .flush_if_dirty(&cfg.state_dir, &state, &inbox)
                    .await;
                record_session_failure(&mut consecutive_errors, &mut state);
                let wait_ms = state.next_backoff_ms();
                warn!(
                    error = %err,
                    wait_ms,
                    gap_duration_ms = state.gap_duration_ms(Utc::now()),
                    "gateway error; backing off before reconnect"
                );
                Some(Duration::from_millis(wait_ms))
            }
        };

        if let Some(delay) = delay_to_sleep {
            tokio::select! {
                sig = shutdown.wait() => {
                    warn!(
                        pid = std::process::id(),
                        signal = sig,
                        "oab-client daemon received termination signal during backoff; flushing session and exiting"
                    );
                    checkpoint
                        .flush_if_dirty(&cfg.state_dir, &state, &inbox)
                        .await;
                    return Ok(());
                }
                _ = sleep(delay) => {}
            }
        }
    }
}

/// Connect to the gateway, tunneling through an HTTP CONNECT egress proxy
/// when one is configured (explicit flag or proxy environment variables).
/// Without a proxy this is bounded-timeout direct connect. With a proxy,
/// TLS still runs end-to-end to the gateway host over the tunnel.
async fn connect_gateway(
    url: &str,
    proxy_url: Option<&str>,
) -> Result<(
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    let tls_connector = test_tls_connector();
    let proxy = crate::proxy::resolve_proxy(url, proxy_url, &|name| std::env::var(name).ok())
        .with_context(|| format!("invalid proxy configuration for {url}"))?;
    let Some(proxy) = proxy else {
        let establish = async {
            match tls_connector {
                Some(connector) => tokio_tungstenite::connect_async_tls_with_config(
                    url,
                    None,
                    false,
                    Some(connector),
                )
                .await
                .with_context(|| format!("WebSocket connect failed for {url}")),
                None => connect_async(url)
                    .await
                    .with_context(|| format!("WebSocket connect failed for {url}")),
            }
        };
        return match tokio::time::timeout(std::time::Duration::from_secs(30), establish).await {
            Ok(result) => result,
            Err(_) => anyhow::bail!("timed out establishing gateway connection to {url}"),
        };
    };

    let (host, port) = crate::proxy::gateway_host_port(url)?;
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
        let connector = tls_connector.unwrap_or_else(|| {
            tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(crate::tls::gateway_config()))
        });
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
    last_seen: &mut LastSeenIds,
    checkpoint: &mut SessionCheckpoint,
) -> Result<SessionExit> {
    validate_gateway_url(url, state.allow_insecure_ws)?;
    let (ws_stream, _) = connect_gateway(url, cfg.proxy_url.as_deref()).await?;
    let (mut write, mut read) = ws_stream.split();
    let mut established = false;

    // Wait for op 10 HELLO within an explicit deadline so a silent/stalled
    // gateway or proxy cannot pin the session forever after WS upgrade.
    let hello_deadline = hello_timeout();
    let hello_interval_ms = match tokio::time::timeout(hello_deadline, async {
        loop {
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
                        return Ok::<u64, anyhow::Error>(hb);
                    }
                }
                Message::Close(frame) => {
                    info!(?frame, "gateway closed WebSocket before HELLO");
                    if let Some(terminal) = terminal_close(&frame) {
                        return Err(terminal.into());
                    }
                    if is_non_resumable_close(&frame) {
                        warn!("non-resumable gateway close code; clearing persisted session for fresh IDENTIFY");
                        state.on_invalid_session(false);
                        checkpoint.reset();
                        clear_gateway_session(&cfg.state_dir);
                    }
                    return Ok(0);
                }
                Message::Ping(data) => {
                    tokio::time::timeout(DEFAULT_WRITE_TIMEOUT, write.send(Message::Pong(data)))
                        .await
                        .context("timed out sending Pong before HELLO")??;
                }
                _ => {}
            }
        }
    })
    .await
    {
        Ok(Ok(0)) => return Ok(SessionExit::Backoff { established: false }),
        Ok(Ok(hb)) => hb,
        Ok(Err(err)) => return Err(err),
        Err(_) => bail!("timed out waiting for gateway op 10 HELLO"),
    };

    // Send IDENTIFY or RESUME (bounded write timeout)
    let attempted_resume = state.should_resume();
    let post_gap_identify = !attempted_resume && state.has_prior_session;
    let auth_frame = state.build_auth_payload(&cfg.token);
    info!(
        auth_mode = if attempted_resume {
            "resume"
        } else {
            "identify"
        },
        post_gap_identify,
        gap_duration_ms = state.gap_duration_ms(Utc::now()),
        "sending gateway auth frame"
    );
    tokio::time::timeout(
        DEFAULT_WRITE_TIMEOUT,
        write.send(Message::Text(auth_frame.to_string())),
    )
    .await
    .context("timed out sending gateway IDENTIFY/RESUME")??;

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
                        let _ = record_daemon_degraded_reason(
                            &cfg.state_dir,
                            DEGRADED_REASON_GATEWAY_HEARTBEAT,
                            crate::inbox::now_ms() / 1000,
                        );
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
                    return Ok(SessionExit::Backoff { established });
                };
                let msg = msg?;
                match msg {
                    Message::Text(txt) => {
                        let payload: GatewayPayload = match serde_json::from_str(&txt) {
                            Ok(p) => p,
                            Err(err) => {
                                warn!(error = %err, "ignoring malformed gateway text frame");
                                let _ = record_daemon_degraded_reason(
                                    &cfg.state_dir,
                                    DEGRADED_REASON_GATEWAY_DISPATCH,
                                    crate::inbox::now_ms() / 1000,
                                );
                                continue;
                            }
                        };

                        match payload.op {
                            0 => {
                                // Advance seq ONLY after dispatch & inbox append succeed (F3).
                                let dispatch_res = handle_dispatch(
                                    payload.t.as_deref(),
                                    payload.d,
                                    cfg,
                                    state,
                                    inbox,
                                    last_seen,
                                    post_gap_identify,
                                )
                                .await;
                                let outcome = match dispatch_res {
                                    Ok(o) => o,
                                    Err(err) => {
                                        // The only fallible operations in `handle_dispatch` are
                                        // inbox appends; attribute them to `inbox_write`.
                                        let _ = record_daemon_degraded_reason(
                                            &cfg.state_dir,
                                            DEGRADED_REASON_INBOX_WRITE,
                                            crate::inbox::now_ms() / 1000,
                                        );
                                        return Err(err);
                                    }
                                };
                                match outcome
                                {
                                    DispatchOutcome::Continue {
                                        immediate_persist,
                                        established: dispatch_established,
                                        user_event_succeeded,
                                    } => {
                                        // Only a successfully handled user-event dispatch
                                        // proves dispatch recovery; READY/RESUMED must NOT
                                        // clear session-fatal `gateway_dispatch` continuity.
                                        if user_event_succeeded {
                                            let _ = clear_daemon_degraded_reason(
                                                &cfg.state_dir,
                                                DEGRADED_REASON_GATEWAY_DISPATCH,
                                            );
                                        }
                                        if dispatch_established {
                                            established = true;
                                        }
                                        state.on_seq(payload.s);
                                        checkpoint
                                            .maybe_persist(
                                                &cfg.state_dir,
                                                state,
                                                inbox,
                                                immediate_persist,
                                            )
                                            .await;
                                    }
                                    DispatchOutcome::BackpressureReconnect => {
                                        // Backpressure originates from inbox capacity; `handle_dispatch`
                                        // records `DEGRADED_REASON_INBOX_WRITE` (never `gateway_dispatch`).
                                        checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                                last_seen.flush_if_dirty(&cfg.state_dir);
                                        let _ = tokio::time::timeout(
                                            DEFAULT_WRITE_TIMEOUT,
                                            write.close(),
                                        )
                                        .await;
                                        return Ok(SessionExit::BackpressureBackoff);
                                    }
                                }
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
                                state.mark_disconnected();
                                let resumable = payload.d.as_ref().and_then(|v| v.as_bool()).unwrap_or(false);
                                let gap_duration_ms = state.gap_duration_ms(Utc::now());
                                if !resumable && attempted_resume {
                                    warn!(
                                        resumable,
                                        gap_duration_ms,
                                        "gateway RESUME rejected (op 9 Invalid Session); falling back to fresh IDENTIFY"
                                    );
                                } else {
                                    info!(resumable, attempted_resume, gap_duration_ms, "received op 9 Invalid Session");
                                }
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
                                let _ = clear_daemon_degraded_reason(
                                    &cfg.state_dir,
                                    DEGRADED_REASON_GATEWAY_HEARTBEAT,
                                );
                                debug!("received Heartbeat ACK (op 11)");
                            }
                            other => {
                                state.on_seq(payload.s);
                                debug!(op = other, "ignoring gateway op");
                            }
                        }
                    }
                    Message::Close(frame) => {
                        state.mark_disconnected();
                        let gap_duration_ms = state.gap_duration_ms(Utc::now());
                        info!(?frame, attempted_resume, gap_duration_ms, "gateway closed WebSocket");
                        if let Some(terminal) = terminal_close(&frame) {
                            return Err(terminal.into());
                        }
                        if is_non_resumable_close(&frame) {
                            warn!(
                                ?frame,
                                attempted_resume,
                                gap_duration_ms,
                                "non-resumable gateway close code; clearing persisted session for fresh IDENTIFY"
                            );
                            state.on_invalid_session(false);
                            checkpoint.reset();
                            clear_gateway_session(&cfg.state_dir);
                        } else {
                            checkpoint.flush_if_dirty(&cfg.state_dir, state, inbox).await;
                        }
                        return Ok(SessionExit::Backoff { established });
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
    last_seen: &mut LastSeenIds,
    post_gap_identify: bool,
) -> Result<DispatchOutcome> {
    let Some(name) = event_name else {
        return Ok(DispatchOutcome::Continue {
            immediate_persist: false,
            established: false,
            user_event_succeeded: false,
        });
    };
    let mut immediate_persist = false;
    let mut established = false;
    let mut user_event_succeeded = false;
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
                let ready_at = Utc::now();
                let gap_duration_ms = state.gap_duration_ms(ready_at);
                let lookback_from = state.last_event_at;
                info!(
                    session_id = %session_id,
                    auth_mode = "identify",
                    post_gap = post_gap_identify,
                    gap_duration_ms,
                    "gateway READY"
                );
                state.on_ready(session_id.clone(), resume_url);
                if let Err(err) = write_daemon_status_preserving_degraded(
                    &cfg.state_dir,
                    &DaemonStatus {
                        status: "ready".to_string(),
                        pid: std::process::id(),
                        pid_start_time: crate::process::process_start_time(std::process::id()),
                        session_id: Some(session_id),
                        auth_mode: Some("identify".to_string()),
                        ready_at: Some(ready_at.to_rfc3339()),
                        updated_at: ready_at.to_rfc3339(),
                        degraded_since: None,
                        degraded_last_failure_at: None,
                        degraded_failure_count: 0,
                        degraded_reasons: Vec::new(),
                        degraded_reason_states: BTreeMap::new(),
                    },
                ) {
                    warn!(error = %err, "failed to write daemon_status.json on READY");
                }
                let _ = clear_daemon_degraded_reason(&cfg.state_dir, DEGRADED_REASON_PROXY_AUTH);
                if post_gap_identify || !last_seen.is_empty() {
                    reconcile_missed_mentions(
                        cfg,
                        inbox,
                        last_seen,
                        lookback_from,
                        ready_at,
                        gap_duration_ms,
                        post_gap_identify,
                    )
                    .await;
                }
                immediate_persist = true;
                established = true;
            }
        }
        "RESUMED" => {
            let gap_duration_ms = state.gap_duration_ms(Utc::now());
            info!(
                session_id = ?state.session_id,
                auth_mode = "resume",
                outcome = "resumed",
                gap_duration_ms,
                "gateway RESUMED"
            );
            let resumed_at = Utc::now();
            state.on_resumed();
            if let Err(err) = write_daemon_status_preserving_degraded(
                &cfg.state_dir,
                &DaemonStatus {
                    status: "ready".to_string(),
                    pid: std::process::id(),
                    pid_start_time: crate::process::process_start_time(std::process::id()),
                    session_id: state.session_id.clone(),
                    auth_mode: Some("resume".to_string()),
                    ready_at: Some(resumed_at.to_rfc3339()),
                    updated_at: resumed_at.to_rfc3339(),
                    degraded_since: None,
                    degraded_last_failure_at: None,
                    degraded_failure_count: 0,
                    degraded_reasons: Vec::new(),
                    degraded_reason_states: BTreeMap::new(),
                },
            ) {
                warn!(error = %err, "failed to write daemon_status.json on RESUMED");
            }
            let _ = clear_daemon_degraded_reason(&cfg.state_dir, DEGRADED_REASON_PROXY_AUTH);
            immediate_persist = true;
            established = true;
        }
        "MESSAGE_CREATE" => {
            state.last_event_at = Some(Utc::now());
            if let Some(d) = data {
                match serde_json::from_value::<DiscordMessage>(d) {
                    Ok(msg) => {
                        user_event_succeeded = true;
                        let track_channel = cfg
                            .filter
                            .channel_id
                            .as_deref()
                            .is_none_or(|c| c == msg.channel_id)
                            || last_seen.contains(&msg.channel_id);
                        if track_channel {
                            last_seen.observe(&msg.channel_id, &msg.id);
                        }
                        if cfg.filter.discarded_by_trust_gate(&msg)
                            && cfg.filter.structurally_mentions_bot(&msg)
                        {
                            info!(author_id = %msg.author.id, message_id = %msg.id, "discarded mention from untrusted sender");
                        }
                        if cfg.filter.matches(&msg) {
                            match inbox.append_message_bounded(&msg)? {
                                AppendOutcome::Appended(ev) => {
                                    let _ = clear_daemon_degraded_reason(
                                        &cfg.state_dir,
                                        DEGRADED_REASON_INBOX_WRITE,
                                    );
                                    last_seen.observe(&msg.channel_id, &msg.id);
                                    last_seen.flush_if_dirty(&cfg.state_dir);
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
                                    warn!(
                                        message_id = %msg.id,
                                        "inbox capacity reached; pausing consumption and reconnecting without advancing seq"
                                    );
                                    let _ = record_daemon_degraded_reason(
                                        &cfg.state_dir,
                                        DEGRADED_REASON_INBOX_WRITE,
                                        crate::inbox::now_ms() / 1000,
                                    );
                                    return Ok(DispatchOutcome::BackpressureReconnect);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "skipping unparseable MESSAGE_CREATE");
                        let _ = record_daemon_degraded_reason(
                            &cfg.state_dir,
                            DEGRADED_REASON_GATEWAY_DISPATCH,
                            crate::inbox::now_ms() / 1000,
                        );
                    }
                }
            }
        }
        "MESSAGE_REACTION_ADD" => {
            if let Some(d) = data {
                match serde_json::from_value::<DiscordReactionAdd>(d) {
                    Ok(reaction) => {
                        if cfg.filter.matches_reaction(&reaction) {
                            match inbox.append_reaction_bounded(&reaction)? {
                                AppendOutcome::Appended(ev) => {
                                    user_event_succeeded = true;
                                    let _ = clear_daemon_degraded_reason(
                                        &cfg.state_dir,
                                        DEGRADED_REASON_INBOX_WRITE,
                                    );
                                    info!(
                                        offset = ev.offset,
                                        message_id = %ev.message_id,
                                        reactor = %ev.author_id,
                                        emoji = %ev.content,
                                        "appended reaction to inbox"
                                    );
                                    if let Err(err) = send_notify(&cfg.state_dir).await {
                                        warn!(error = %err, "failed to send UDS notify");
                                    }
                                }
                                AppendOutcome::DroppedCap => {
                                    // Reaction dropped due to inbox cap: record `inbox_write` and
                                    // do NOT mark `user_event_succeeded` so neither reason clears.
                                    let _ = record_daemon_degraded_reason(
                                        &cfg.state_dir,
                                        DEGRADED_REASON_INBOX_WRITE,
                                        crate::inbox::now_ms() / 1000,
                                    );
                                }
                                AppendOutcome::Duplicate => {
                                    // Reactions do not deduplicate by message_id.
                                    user_event_succeeded = true;
                                }
                            }
                        } else {
                            user_event_succeeded = true;
                            debug!(user_id = %reaction.user_id, message_id = %reaction.message_id, "discarded reaction outside trust/scope gate");
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "skipping unparseable MESSAGE_REACTION_ADD");
                        let _ = record_daemon_degraded_reason(
                            &cfg.state_dir,
                            DEGRADED_REASON_GATEWAY_DISPATCH,
                            crate::inbox::now_ms() / 1000,
                        );
                    }
                }
            }
        }
        _ => {}
    }
    Ok(DispatchOutcome::Continue {
        immediate_persist,
        established,
        user_event_succeeded,
    })
}

async fn fetch_channel_messages_page(
    cfg: &DaemonConfig,
    channel_id: &str,
    after_id: Option<&str>,
    limit: usize,
    gap_duration_ms: u64,
) -> Option<Vec<DiscordMessage>> {
    let base = cfg
        .discord_api_base
        .as_deref()
        .unwrap_or("https://discord.com/api/v10")
        .trim_end_matches('/');
    let url = match after_id {
        Some(after) => format!("{base}/channels/{channel_id}/messages?after={after}&limit={limit}"),
        None => format!("{base}/channels/{channel_id}/messages?limit={limit}"),
    };

    let raw = match discord_request(
        "GET",
        &cfg.token,
        &url,
        None,
        cfg.proxy_url.as_deref(),
        MAX_RECONCILE_RESPONSE_BYTES,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(
                channel_id = %channel_id,
                gap_duration_ms,
                error = %err,
                "post-gap reconciliation REST fetch failed; continuing"
            );
            return None;
        }
    };

    let (status, body) = match decode_http_response(
        &raw,
        MAX_RECONCILE_RESPONSE_BYTES,
        "Discord reconcile messages response",
    ) {
        Ok(res) => res,
        Err(err) => {
            warn!(
                channel_id = %channel_id,
                gap_duration_ms,
                error = %err,
                "post-gap reconciliation HTTP decode failed; continuing"
            );
            return None;
        }
    };
    if status != 200 {
        warn!(
            channel_id = %channel_id,
            gap_duration_ms,
            http_status = status,
            "post-gap reconciliation REST endpoint returned non-200; continuing"
        );
        return None;
    }

    match serde_json::from_slice::<Vec<DiscordMessage>>(&body) {
        Ok(msgs) => Some(msgs),
        Err(err) => {
            warn!(
                channel_id = %channel_id,
                gap_duration_ms,
                error = %err,
                "post-gap reconciliation JSON parse failed; continuing"
            );
            None
        }
    }
}

async fn reconcile_missed_mentions(
    cfg: &DaemonConfig,
    inbox: &mut InboxWriter,
    last_seen: &mut LastSeenIds,
    lookback_from: Option<DateTime<Utc>>,
    ready_at: DateTime<Utc>,
    gap_duration_ms: u64,
    post_gap_identify: bool,
) {
    let channels = last_seen.target_channels(cfg.filter.channel_id.as_deref());
    if channels.is_empty() {
        info!(
            gap_duration_ms,
            "post-gap reconciliation skipped: no known or watched channel_id configured"
        );
        return;
    }
    if cfg.filter.trusted_senders.is_empty() {
        info!(
            gap_duration_ms,
            "post-gap reconciliation skipped: no trusted senders configured"
        );
        return;
    }

    let max_start = ready_at - chrono::Duration::seconds(RECONCILE_LOOKBACK_SECS);
    let fallback_from = lookback_from.or_else(|| {
        inbox
            .last_event_timestamp()
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.with_timezone(&Utc))
    });
    let window_start = fallback_from.map(|t| t.max(max_start)).unwrap_or(max_start);

    for channel_id in channels {
        let initial_after = last_seen.get(&channel_id).map(|s| s.to_string());
        let mut all_msgs: Vec<DiscordMessage> = Vec::new();
        let mut use_time_window = false;

        if let Some(mut cursor) = initial_after.filter(|id| id.parse::<u64>().is_ok()) {
            for _page in 0..MAX_RECONCILE_PAGES {
                let Some(page) = fetch_channel_messages_page(
                    cfg,
                    &channel_id,
                    Some(&cursor),
                    RECONCILE_PAGE_LIMIT,
                    gap_duration_ms,
                )
                .await
                else {
                    break;
                };
                if page.is_empty() {
                    break;
                }
                let page_len = page.len();
                let mut newest_in_page = cursor.clone();
                for m in page {
                    if is_newer_snowflake(&m.id, &newest_in_page) {
                        newest_in_page = m.id.clone();
                    }
                    all_msgs.push(m);
                }
                if page_len < RECONCILE_PAGE_LIMIT || newest_in_page == cursor {
                    break;
                }
                cursor = newest_in_page;
            }
        } else if post_gap_identify {
            use_time_window = true;
            if let Some(page) = fetch_channel_messages_page(
                cfg,
                &channel_id,
                None,
                RECONCILE_MESSAGE_LIMIT,
                gap_duration_ms,
            )
            .await
            {
                all_msgs.extend(page);
            }
        } else {
            continue;
        }

        let scanned = all_msgs.len();
        // Sort chronologically (oldest snowflake / timestamp first) for inbox ordering.
        all_msgs.sort_by(|a, b| match (a.id.parse::<u64>(), b.id.parse::<u64>()) {
            (Ok(ai), Ok(bi)) => ai.cmp(&bi),
            _ => a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)),
        });

        let mut synthesized = 0usize;
        let mut duplicates = 0usize;
        let mut dropped = 0usize;

        for mut msg in all_msgs {
            if msg.guild_id.is_none() {
                msg.guild_id = cfg.filter.guild_id.clone();
            }
            last_seen.observe(&channel_id, &msg.id);
            if use_time_window {
                let Some(ts) = DateTime::parse_from_rfc3339(&msg.timestamp)
                    .ok()
                    .map(|dt| dt.with_timezone(&Utc))
                else {
                    continue;
                };
                if ts < window_start {
                    continue;
                }
            }
            let is_trusted_human = !msg.author.bot
                && cfg
                    .filter
                    .trusted_senders
                    .iter()
                    .any(|id| id == &msg.author.id);
            if !is_trusted_human || !cfg.filter.matches(&msg) {
                continue;
            }
            match inbox.append_message_bounded_with_reconciled(&msg, true) {
                Ok(AppendOutcome::Appended(ev)) => {
                    synthesized += 1;
                    info!(
                        offset = ev.offset,
                        message_id = %ev.message_id,
                        author_id = %ev.author_id,
                        reconciled = true,
                        "synthesized reconciled mention into inbox"
                    );
                    if let Err(err) = send_notify(&cfg.state_dir).await {
                        warn!(error = %err, "failed to send UDS notify for reconciled mention");
                    }
                }
                Ok(AppendOutcome::Duplicate) => {
                    duplicates += 1;
                }
                Ok(AppendOutcome::DroppedCap) => {
                    dropped += 1;
                }
                Err(err) => {
                    warn!(
                        message_id = %msg.id,
                        error = %err,
                        "failed to append reconciled mention to inbox"
                    );
                }
            }
        }

        info!(
            channel_id = %channel_id,
            ready_at = %ready_at.to_rfc3339(),
            gap_duration_ms,
            scanned,
            synthesized,
            duplicates,
            dropped,
            "post-gap reconciliation complete"
        );
    }

    last_seen.flush_if_dirty(&cfg.state_dir);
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
    fn invalid_session_false_clears_session_and_resume_gateway_url() {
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

        // op 9 with d == false clears session_id, seq, and resume_gateway_url for fresh IDENTIFY
        st.on_invalid_session(false);
        assert!(!st.should_resume());
        assert_eq!(st.session_id, None);
        assert_eq!(st.seq, None);
        assert_eq!(st.resume_gateway_url, None);
        assert_eq!(st.connect_url(), DEFAULT_GATEWAY_URL);

        let tok = SecretToken::new("tok".to_string()).unwrap();
        let payload = st.build_auth_payload(&tok);
        assert_eq!(payload["op"], 2);
        assert_eq!(payload["d"]["intents"], DISCORD_INTENTS);
    }

    #[test]
    fn invalid_session_true_preserves_session_for_resume() {
        let mut st = GatewayState::new(DEFAULT_GATEWAY_URL.to_string(), BackoffConfig::default());
        st.on_ready(
            "sess-123".to_string(),
            Some("wss://gateway-us-east1.discord.gg".to_string()),
        );
        st.on_seq(Some(7));

        st.on_invalid_session(true);
        assert!(st.should_resume());
        assert_eq!(
            st.connect_url(),
            "wss://gateway-us-east1.discord.gg/?v=10&encoding=json"
        );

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
            last_event_at: None,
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
                last_event_at: None,
            },
        )
        .unwrap();
        assert!(gateway_session_path(dir.path()).exists());
        clear_gateway_session(dir.path());
        assert!(!gateway_session_path(dir.path()).exists());
    }

    #[test]
    fn close_codes_map_to_exit_identify_or_resume() {
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        #[derive(Debug, PartialEq)]
        enum After {
            /// Reconnect=false: clear the session and exit non-zero.
            Exit(&'static str),
            /// Clear the session and reconnect with a fresh IDENTIFY.
            Identify,
            /// Keep the session and reconnect, resuming if it can.
            Resume,
        }

        let after = |code: u16| {
            let frame = Some(CloseFrame {
                code: CloseCode::from(code),
                reason: "reason from the server".into(),
            });
            match (terminal_close(&frame), is_non_resumable_close(&frame)) {
                (Some(close), false) => {
                    assert_eq!(close.code, code);
                    After::Exit(close.meaning)
                }
                (None, true) => After::Identify,
                (None, false) => After::Resume,
                (Some(_), true) => panic!("close {code} is both terminal and re-identify"),
            }
        };

        // Discord's Gateway close-code table, plus the plain WebSocket closes 1000 and 1001.
        let table = [
            (1000, After::Resume),
            (1001, After::Resume),
            (4000, After::Resume),
            (4001, After::Resume),
            (4002, After::Resume),
            (4003, After::Resume),
            (4004, After::Exit("authentication failed")),
            (4005, After::Resume),
            (4007, After::Identify),
            (4008, After::Resume),
            (4009, After::Identify),
            (4010, After::Exit("invalid shard")),
            (4011, After::Exit("sharding required")),
            (4012, After::Exit("invalid API version")),
            (4013, After::Exit("invalid intent(s)")),
            (4014, After::Exit("disallowed intent(s)")),
        ];
        for (code, expected) in table {
            assert_eq!(after(code), expected, "close {code}");
        }
        assert_eq!(terminal_close(&None), None);
        assert!(!is_non_resumable_close(&None));
    }

    #[test]
    fn terminal_close_message_names_the_code_but_not_the_server_reason() {
        let message = TerminalGatewayClose {
            code: 4004,
            meaning: "authentication failed",
        }
        .to_string();
        assert!(message.contains("4004"));
        assert!(message.contains("authentication failed"));
        assert!(!message.contains('\n'));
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

    #[tokio::test]
    async fn tls_unexpected_eof_triggers_backoff_reconnect_and_resume() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::accept_async;

        const CERT_DER: &[u8] = &[
            0x30, 0x82, 0x01, 0x6a, 0x30, 0x82, 0x01, 0x0f, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02,
            0x14, 0x69, 0x0e, 0x52, 0xa6, 0xb9, 0x38, 0xc3, 0x98, 0x16, 0x0c, 0xc9, 0xe6, 0xff,
            0x79, 0xbd, 0x52, 0x59, 0xf1, 0x01, 0xce, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x04, 0x03, 0x02, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55,
            0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30,
            0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x31, 0x36, 0x31, 0x35, 0x34, 0x30, 0x30,
            0x36, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x31, 0x32, 0x32, 0x31, 0x35,
            0x34, 0x30, 0x30, 0x36, 0x5a, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55,
            0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30,
            0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
            0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xe8, 0x3f,
            0xf7, 0x9d, 0x6a, 0xa3, 0xe2, 0x18, 0xa3, 0xd3, 0x49, 0x42, 0xaa, 0xa3, 0xa4, 0x32,
            0xa3, 0x86, 0xf5, 0x7a, 0x60, 0xa8, 0xf5, 0x4a, 0x3f, 0x9f, 0x6c, 0xf7, 0x97, 0x2b,
            0x00, 0xc0, 0xfb, 0x6f, 0x21, 0x5b, 0x1a, 0x99, 0x16, 0xfc, 0xff, 0x3d, 0x51, 0xd0,
            0x43, 0x60, 0x18, 0x31, 0x91, 0x2d, 0x11, 0xbc, 0x18, 0xf1, 0x7b, 0xa0, 0x3f, 0xc5,
            0x9a, 0x47, 0x85, 0x23, 0x1f, 0xf9, 0xa3, 0x3d, 0x30, 0x3b, 0x30, 0x1a, 0x06, 0x03,
            0x55, 0x1d, 0x11, 0x04, 0x13, 0x30, 0x11, 0x82, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c,
            0x68, 0x6f, 0x73, 0x74, 0x87, 0x04, 0x7f, 0x00, 0x00, 0x01, 0x30, 0x1d, 0x06, 0x03,
            0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0xb8, 0x2d, 0xaa, 0x4c, 0x87, 0x04, 0x6b,
            0xec, 0x85, 0xdd, 0xd9, 0xbe, 0x6a, 0xca, 0x6a, 0xe1, 0x69, 0x4a, 0xfd, 0x78, 0x30,
            0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x49, 0x00,
            0x30, 0x46, 0x02, 0x21, 0x00, 0x9e, 0xae, 0x51, 0x2e, 0x2b, 0x09, 0x6b, 0xfa, 0xc9,
            0x93, 0x9d, 0x5e, 0xb4, 0x35, 0x42, 0x02, 0x80, 0x9d, 0x54, 0x3d, 0xf3, 0xcf, 0xd3,
            0xdd, 0x5c, 0x05, 0xdc, 0x86, 0x15, 0x5c, 0xcc, 0x73, 0x02, 0x21, 0x00, 0xb3, 0x12,
            0x5d, 0x6b, 0x5a, 0xc1, 0x14, 0xb8, 0x94, 0x2e, 0xb0, 0x17, 0x60, 0x68, 0x19, 0xb0,
            0x3f, 0xba, 0x1e, 0xb1, 0x8d, 0x7e, 0x2d, 0x1d, 0x26, 0xa8, 0x9d, 0x32, 0x02, 0x6b,
            0x6e, 0xfb,
        ];
        const KEY_DER: &[u8] = &[
            0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce,
            0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04,
            0x6d, 0x30, 0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0x57, 0xfd, 0x5e, 0xed, 0x3a, 0x98,
            0x00, 0x80, 0x1a, 0xf5, 0x94, 0xef, 0x8d, 0x26, 0xe7, 0x69, 0x88, 0x48, 0x6d, 0x1c,
            0x16, 0x3b, 0xac, 0x97, 0xd6, 0x94, 0xb5, 0x80, 0x3e, 0xde, 0x97, 0xf6, 0xa1, 0x44,
            0x03, 0x42, 0x00, 0x04, 0xe8, 0x3f, 0xf7, 0x9d, 0x6a, 0xa3, 0xe2, 0x18, 0xa3, 0xd3,
            0x49, 0x42, 0xaa, 0xa3, 0xa4, 0x32, 0xa3, 0x86, 0xf5, 0x7a, 0x60, 0xa8, 0xf5, 0x4a,
            0x3f, 0x9f, 0x6c, 0xf7, 0x97, 0x2b, 0x00, 0xc0, 0xfb, 0x6f, 0x21, 0x5b, 0x1a, 0x99,
            0x16, 0xfc, 0xff, 0x3d, 0x51, 0xd0, 0x43, 0x60, 0x18, 0x31, 0x91, 0x2d, 0x11, 0xbc,
            0x18, 0xf1, 0x7b, 0xa0, 0x3f, 0xc5, 0x9a, 0x47, 0x85, 0x23, 0x1f, 0xf9,
        ];

        let cert = CertificateDer::from(CERT_DER.to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY_DER.to_vec()));

        let server_cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .expect("valid test server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("add test root cert");
        let client_cfg = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_tungstenite::Connector::Rustls(Arc::new(client_cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            // Connection 1: IDENTIFY -> READY -> MESSAGE_CREATE -> abrupt TCP drop (no TLS close_notify)
            let (tcp1, _) = listener.accept().await.unwrap();
            let tls1 = acceptor.accept(tcp1).await.unwrap();
            let mut ws1 = accept_async(tls1).await.unwrap();
            ws1.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let auth1_txt = match ws1.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected IDENTIFY text, got {other:?}"),
            };
            let auth1: Value = serde_json::from_str(&auth1_txt).unwrap();
            assert_eq!(auth1["op"], 2, "first connection must send op 2 IDENTIFY");

            ws1.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {"session_id": "tls-eof-sess-1"}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws1.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 2,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "id": "msg-before-eof",
                        "channel_id": "ch1",
                        "guild_id": "g1",
                        "author": {"id": "u1", "username": "alice", "bot": false},
                        "content": "<@999> before tls eof",
                        "timestamp": "2026-12-16T00:00:00Z",
                        "mentions": [{"id": "999"}],
                        "mention_roles": []
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();

            // Wait briefly for client to process MESSAGE_CREATE, then drop TCP/TLS without close_notify.
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(ws1);

            // Connection 2: must reconnect and send op 6 RESUME with session_id + seq=2
            let (tcp2, _) = listener.accept().await.unwrap();
            let tls2 = acceptor.accept(tcp2).await.unwrap();
            let mut ws2 = accept_async(tls2).await.unwrap();
            ws2.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let auth2_txt = match ws2.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected RESUME text, got {other:?}"),
            };
            let auth2: Value = serde_json::from_str(&auth2_txt).unwrap();
            assert_eq!(
                auth2["op"], 6,
                "reconnect after TLS EOF must send op 6 RESUME"
            );
            assert_eq!(auth2["d"]["session_id"], "tls-eof-sess-1");
            assert_eq!(auth2["d"]["seq"], 2);

            ws2.send(Message::Text(
                json!({"op": 0, "s": 3, "t": "RESUMED", "d": {}}).to_string(),
            ))
            .await
            .unwrap();
            ws2.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 4,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "id": "msg-after-eof",
                        "channel_id": "ch1",
                        "guild_id": "g1",
                        "author": {"id": "u1", "username": "alice", "bot": false},
                        "content": "<@999> after tls eof",
                        "timestamp": "2026-12-16T00:00:05Z",
                        "mentions": [{"id": "999"}],
                        "mention_roles": []
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            gateway_url: format!("wss://127.0.0.1:{}/?v=10&encoding=json", addr.port()),
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("ch1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir: dir.path().to_path_buf(),
            backoff: BackoffConfig {
                min_backoff_ms: 50,
                max_backoff_ms: 200,
                invalid_session_jitter_min_ms: 10,
                invalid_session_jitter_max_ms: 20,
            },
            allow_insecure_ws: true,
            proxy_url: None,
            discord_api_base: None,
        };

        let (shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let daemon_task = tokio::spawn(TEST_HOOKS.scope(
            DaemonTestHooks {
                tls_connector: Some(connector),
                ..Default::default()
            },
            run_daemon_inner(cfg, shutdown),
        ));

        // Wait until both messages appear in inbox.jsonl
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let unread = crate::inbox::read_unread(dir.path(), 0).unwrap_or_default();
            if unread.len() >= 2 {
                assert_eq!(unread[0].message_id, "msg-before-eof");
                assert_eq!(unread[1].message_id, "msg-after-eof");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for reconnect/resume after TLS unexpected-EOF; unread={unread:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let _ = shutdown_tx.send(Some("TEST_DONE"));
        daemon_task.await.unwrap().unwrap();
        server_task.await.unwrap();
    }

    fn make_test_daemon_config(gateway_url: String, state_dir: PathBuf) -> DaemonConfig {
        DaemonConfig {
            gateway_url,
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("ch1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir,
            backoff: BackoffConfig {
                min_backoff_ms: 30,
                max_backoff_ms: 80,
                invalid_session_jitter_min_ms: 10,
                invalid_session_jitter_max_ms: 20,
            },
            allow_insecure_ws: true,
            proxy_url: None,
            discord_api_base: None,
        }
    }

    fn make_test_mention_payload(seq: u64, msg_id: &str, content: &str) -> String {
        json!({
            "op": 0,
            "s": seq,
            "t": "MESSAGE_CREATE",
            "d": {
                "id": msg_id,
                "channel_id": "ch1",
                "guild_id": "g1",
                "author": {"id": "u1", "username": "alice", "bot": false},
                "content": format!("<@999> {content}"),
                "timestamp": "2026-12-16T00:00:00Z",
                "mentions": [{"id": "999"}],
                "mention_roles": []
            }
        })
        .to_string()
    }

    #[tokio::test]
    async fn dropped_cap_does_not_advance_seq_and_resumes_after_drain() {
        use crate::inbox::{ack_offset, read_unread, InboxLimits};
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state_dir_for_server = dir.path().to_path_buf();

        let server_task = tokio::spawn(async move {
            // Connection 1: IDENTIFY -> READY(s=1) -> msg-1(s=2, fits) -> msg-2(s=3, DroppedCap)
            let (tcp1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_async(tcp1).await.unwrap();
            ws1.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let _auth1 = ws1.next().await.unwrap().unwrap();
            ws1.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {"session_id": "cap-sess-1"}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws1.send(Message::Text(make_test_mention_payload(
                2,
                "msg-cap-1",
                "first",
            )))
            .await
            .unwrap();
            ws1.send(Message::Text(make_test_mention_payload(
                3,
                "msg-cap-2",
                "second-dropped",
            )))
            .await
            .unwrap();

            // Wait for client to close on backpressure.
            while let Some(Ok(frame)) = ws1.next().await {
                if matches!(frame, Message::Close(_)) {
                    break;
                }
            }

            // Simulate consumer draining offset 1 before replay arrives.
            ack_offset(&state_dir_for_server, 1).unwrap();

            // Connection 2: must RESUME with seq=2 (NOT seq=3!), then receive replayed msg-cap-2.
            let (tcp2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(tcp2).await.unwrap();
            ws2.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let auth2_txt = match ws2.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected RESUME text, got {other:?}"),
            };
            let auth2: Value = serde_json::from_str(&auth2_txt).unwrap();
            assert_eq!(auth2["op"], 6, "expected op 6 RESUME after DroppedCap");
            assert_eq!(auth2["d"]["session_id"], "cap-sess-1");
            assert_eq!(
                auth2["d"]["seq"], 2,
                "seq must remain at last durable append (2) after DroppedCap"
            );

            ws2.send(Message::Text(
                json!({"op": 0, "s": 2, "t": "RESUMED", "d": {}}).to_string(),
            ))
            .await
            .unwrap();
            ws2.send(Message::Text(make_test_mention_payload(
                3,
                "msg-cap-2",
                "second-replayed",
            )))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        });

        let cfg = make_test_daemon_config(
            format!("ws://127.0.0.1:{}/?v=10&encoding=json", addr.port()),
            dir.path().to_path_buf(),
        );
        let (shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let daemon_task = tokio::spawn(TEST_HOOKS.scope(
            DaemonTestHooks {
                inbox_limits: Some(InboxLimits {
                    max_content_bytes: 1024,
                    max_inbox_bytes: 4096,
                    max_inbox_events: 1,
                }),
                ..Default::default()
            },
            run_daemon_inner(cfg, shutdown),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let unread = read_unread(dir.path(), 1).unwrap_or_default();
            if unread.iter().any(|ev| ev.message_id == "msg-cap-2") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for replayed msg-cap-2 after drain; unread={unread:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = shutdown_tx.send(Some("TEST_DONE"));
        daemon_task.await.unwrap().unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn hello_timeout_triggers_backoff_and_reconnect() {
        use crate::inbox::read_unread;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            // Connection 1: upgrade WebSocket, never send op 10 HELLO.
            let (tcp1, _) = listener.accept().await.unwrap();
            let _ws1 = accept_async(tcp1).await.unwrap();

            // Connection 2: send op 10 HELLO, accept IDENTIFY, deliver a mention.
            let (tcp2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(tcp2).await.unwrap();
            ws2.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let auth2_txt = match ws2.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected IDENTIFY text, got {other:?}"),
            };
            let auth2: Value = serde_json::from_str(&auth2_txt).unwrap();
            assert_eq!(auth2["op"], 2);

            ws2.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {"session_id": "hello-to-sess-1"}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws2.send(Message::Text(make_test_mention_payload(
                2,
                "msg-after-hello-timeout",
                "recovered",
            )))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = make_test_daemon_config(
            format!("ws://127.0.0.1:{}/?v=10&encoding=json", addr.port()),
            dir.path().to_path_buf(),
        );
        let (shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let daemon_task = tokio::spawn(TEST_HOOKS.scope(
            DaemonTestHooks {
                hello_timeout: Some(Duration::from_millis(100)),
                ..Default::default()
            },
            run_daemon_inner(cfg, shutdown),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let unread = read_unread(dir.path(), 0).unwrap_or_default();
            if unread
                .iter()
                .any(|ev| ev.message_id == "msg-after-hello-timeout")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for reconnect after HELLO timeout; unread={unread:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = shutdown_tx.send(Some("TEST_DONE"));
        daemon_task.await.unwrap().unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn resume_gateway_url_falls_back_to_base_after_three_failures() {
        use crate::inbox::read_unread;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let base_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_addr = base_listener.local_addr().unwrap();
        let resume_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resume_addr = resume_listener.local_addr().unwrap();
        let resume_url = format!("ws://127.0.0.1:{}/?v=10&encoding=json", resume_addr.port());

        let server_task = tokio::spawn(async move {
            // Connection 1 (base URL): IDENTIFY -> READY(resume_gateway_url) -> MESSAGE_CREATE(s=2) -> op 7 Reconnect
            let (tcp1, _) = base_listener.accept().await.unwrap();
            let mut ws1 = accept_async(tcp1).await.unwrap();
            ws1.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let _auth1 = ws1.next().await.unwrap().unwrap();
            ws1.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {
                        "session_id": "fallback-sess-1",
                        "resume_gateway_url": resume_url
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws1.send(Message::Text(make_test_mention_payload(
                2,
                "msg-before-fallback",
                "before",
            )))
            .await
            .unwrap();
            ws1.send(Message::Text(json!({"op": 7}).to_string()))
                .await
                .unwrap();
            drop(ws1);

            // 3 consecutive failures on resume_gateway_url (mix of abrupt drop + pre-RESUMED Close)
            for strike in 0..3 {
                let (tcp_r, _) = resume_listener.accept().await.unwrap();
                if strike == 1 {
                    // Strike 2: polite WS Close before HELLO (must still count toward 3 strikes)
                    let mut ws_r = accept_async(tcp_r).await.unwrap();
                    let _ = ws_r.close(None).await;
                } else {
                    drop(tcp_r);
                }
            }

            // 4th connection after READY must fall back to base URL and send op 6 RESUME with same session_id + seq=2.
            let (tcp_fb, _) = base_listener.accept().await.unwrap();
            let mut ws_fb = accept_async(tcp_fb).await.unwrap();
            ws_fb
                .send(Message::Text(
                    json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
                ))
                .await
                .unwrap();
            let auth_fb_txt = match ws_fb.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected RESUME text on fallback, got {other:?}"),
            };
            let auth_fb: Value = serde_json::from_str(&auth_fb_txt).unwrap();
            assert_eq!(auth_fb["op"], 6, "4th connection must send op 6 RESUME");
            assert_eq!(auth_fb["d"]["session_id"], "fallback-sess-1");
            assert_eq!(auth_fb["d"]["seq"], 2);

            ws_fb
                .send(Message::Text(
                    json!({"op": 0, "s": 3, "t": "RESUMED", "d": {}}).to_string(),
                ))
                .await
                .unwrap();
            ws_fb
                .send(Message::Text(make_test_mention_payload(
                    4,
                    "msg-after-fallback",
                    "after",
                )))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = make_test_daemon_config(
            format!("ws://127.0.0.1:{}/?v=10&encoding=json", base_addr.port()),
            dir.path().to_path_buf(),
        );
        let (shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let daemon_task = tokio::spawn(run_daemon_inner(cfg, shutdown));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let unread = read_unread(dir.path(), 0).unwrap_or_default();
            if unread.len() >= 2 {
                assert_eq!(unread[0].message_id, "msg-before-fallback");
                assert_eq!(unread[1].message_id, "msg-after-fallback");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for 3-strike fallback delivery; unread={unread:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = shutdown_tx.send(Some("TEST_DONE"));
        daemon_task.await.unwrap().unwrap();
        server_task.await.unwrap();
    }

    #[test]
    fn last_seen_ids_seeds_from_inbox_advances_monotonically_and_persists_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let mut inbox = InboxWriter::open(dir.path()).unwrap();
        let msg1 = DiscordMessage {
            id: "100".to_string(),
            channel_id: "ch-1".to_string(),
            guild_id: Some("g1".to_string()),
            author: crate::filter::DiscordUser {
                id: "u1".to_string(),
                username: None,
                bot: false,
            },
            content: "<@bot> hi".to_string(),
            timestamp: "2026-12-17T16:00:00Z".to_string(),
            mentions: vec![],
            mention_roles: vec![],
        };
        inbox.append_message(&msg1).unwrap();

        let mut last_seen = LastSeenIds::load(dir.path(), &inbox);
        assert_eq!(last_seen.get("ch-1"), Some("100"));
        assert!(!last_seen.observe("ch-1", "99"));
        assert!(last_seen.observe("ch-1", "200"));
        assert!(last_seen.observe("ch-2", "50"));
        last_seen.flush_if_dirty(dir.path());

        let meta = fs::metadata(last_seen_ids_path(dir.path())).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let reloaded = LastSeenIds::load(dir.path(), &inbox);
        assert_eq!(reloaded.get("ch-1"), Some("200"));
        assert_eq!(reloaded.get("ch-2"), Some("50"));
        let targets = reloaded.target_channels(Some("ch-3"));
        assert_eq!(targets, vec!["ch-1", "ch-2", "ch-3"]);
    }

    #[test]
    fn daemon_status_writes_0600_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let st = DaemonStatus {
            status: "ready".to_string(),
            pid: 4242,
            pid_start_time: Some(123456),
            session_id: Some("sess-42".to_string()),
            auth_mode: Some("identify".to_string()),
            ready_at: Some("2026-12-17T16:00:00Z".to_string()),
            updated_at: "2026-12-17T16:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        write_daemon_status(dir.path(), &st).unwrap();
        let meta = fs::metadata(daemon_status_path(dir.path())).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let loaded = read_daemon_status(dir.path()).unwrap();
        assert_eq!(loaded, st);
    }

    /// Runs the daemon against one connection that closes with `code`, before
    /// HELLO or after IDENTIFY/RESUME, and returns the daemon's result.
    async fn run_until_close(code: u16, before_hello: bool, state_dir: &Path) -> Result<()> {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            if !before_hello {
                ws.send(Message::Text(
                    json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
                ))
                .await
                .unwrap();
                let _auth = ws.next().await.unwrap().unwrap();
            }
            ws.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(code),
                reason: "closed by test".into(),
            })))
            .await
            .unwrap();
            // A daemon that retried would connect again here.
            let reconnected = tokio::time::timeout(Duration::from_millis(1500), listener.accept())
                .await
                .is_ok();
            assert!(!reconnected, "daemon reconnected after close {code}");
        });

        let cfg = make_test_daemon_config(
            format!("ws://127.0.0.1:{}/?v=10&encoding=json", addr.port()),
            state_dir.to_path_buf(),
        );
        let (_shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let result = tokio::time::timeout(Duration::from_secs(5), run_daemon_inner(cfg, shutdown))
            .await
            .expect("daemon kept running after a terminal close");
        server_task.await.unwrap();
        result
    }

    #[tokio::test]
    async fn terminal_close_after_identify_clears_session_and_exits() {
        let dir = tempfile::tempdir().unwrap();
        save_gateway_session(
            dir.path(),
            &PersistedGatewaySession {
                session_id: "s1".to_string(),
                seq: 3,
                resume_gateway_url: None,
                recent_message_ids: vec![],
                last_event_at: None,
            },
        )
        .unwrap();

        let err = run_until_close(4014, false, dir.path()).await.unwrap_err();

        assert_eq!(
            err.downcast_ref::<TerminalGatewayClose>().map(|c| c.code),
            Some(4014)
        );
        assert!(!gateway_session_path(dir.path()).exists());
        assert_eq!(
            read_daemon_status(dir.path()).map(|s| s.status).as_deref(),
            Some("stopped")
        );
    }

    #[tokio::test]
    async fn terminal_close_before_hello_exits() {
        let dir = tempfile::tempdir().unwrap();

        let err = run_until_close(4004, true, dir.path()).await.unwrap_err();

        assert_eq!(
            err.downcast_ref::<TerminalGatewayClose>().map(|c| c.code),
            Some(4004)
        );
        assert!(!gateway_session_path(dir.path()).exists());
        assert_eq!(
            read_daemon_status(dir.path()).map(|s| s.status).as_deref(),
            Some("stopped")
        );
    }

    #[test]
    fn daemon_status_backward_compat_without_degraded_fields() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = r#"{
  "status": "ready",
  "pid": 4242,
  "pid_start_time": 123456,
  "session_id": "sess-42",
  "auth_mode": "identify",
  "ready_at": "2026-12-17T16:00:00Z",
  "updated_at": "2026-12-17T16:00:00Z"
}"#;
        fs::write(daemon_status_path(dir.path()), legacy).unwrap();
        let loaded = read_daemon_status(dir.path()).unwrap();
        assert_eq!(loaded.degraded_since, None);
        assert_eq!(loaded.degraded_last_failure_at, None);
        assert_eq!(loaded.degraded_failure_count, 0);
        assert!(loaded.degraded_reasons.is_empty());
    }

    #[test]
    fn vendor_auth_degraded_lifecycle_preserves_since_and_clears_on_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = DaemonStatus {
            status: "ready".to_string(),
            pid: 4242,
            pid_start_time: Some(123456),
            session_id: Some("sess-42".to_string()),
            auth_mode: Some("identify".to_string()),
            ready_at: Some("2026-12-17T16:00:00Z".to_string()),
            updated_at: "2026-12-17T16:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        write_daemon_status(dir.path(), &base).unwrap();

        // First failure sets degraded_since, continuity fields, and vendor_auth.
        record_daemon_degraded_reason(dir.path(), DEGRADED_REASON_VENDOR_AUTH, 1000).unwrap();
        let st1 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st1.degraded_since, Some(1000));
        assert_eq!(st1.degraded_last_failure_at, Some(1000));
        assert_eq!(st1.degraded_failure_count, 1);
        assert_eq!(st1.degraded_reasons, vec!["vendor_auth".to_string()]);

        // Repeated failure preserves original degraded_since and advances continuity evidence.
        record_daemon_degraded_reason(dir.path(), DEGRADED_REASON_VENDOR_AUTH, 1250).unwrap();
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st2.degraded_since, Some(1000));
        assert_eq!(st2.degraded_last_failure_at, Some(1250));
        assert_eq!(st2.degraded_failure_count, 2);
        assert_eq!(st2.degraded_reasons, vec!["vendor_auth".to_string()]);

        // Refreshing READY/RESUMED status for same daemon identity preserves all degraded fields.
        write_daemon_status_preserving_degraded(
            dir.path(),
            &DaemonStatus {
                updated_at: "2026-12-17T16:05:00Z".to_string(),
                ..base.clone()
            },
        )
        .unwrap();
        let st3 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st3.degraded_since, Some(1000));
        assert_eq!(st3.degraded_last_failure_at, Some(1250));
        assert_eq!(st3.degraded_failure_count, 2);
        assert_eq!(st3.degraded_reasons, vec!["vendor_auth".to_string()]);

        // Recovery clears reasons, degraded_since, and continuity fields.
        clear_daemon_degraded_reason(dir.path(), DEGRADED_REASON_VENDOR_AUTH).unwrap();
        let st4 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st4.degraded_since, None);
        assert_eq!(st4.degraded_last_failure_at, None);
        assert_eq!(st4.degraded_failure_count, 0);
        assert!(st4.degraded_reasons.is_empty());
    }

    #[test]
    fn gateway_heartbeat_and_dispatch_reasons_clear_independently() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = DaemonStatus {
            status: "ready".to_string(),
            pid: 4242,
            pid_start_time: Some(123456),
            session_id: Some("sess-42".to_string()),
            auth_mode: Some("identify".to_string()),
            ready_at: Some("2026-12-17T16:00:00Z".to_string()),
            updated_at: "2026-12-17T16:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        write_daemon_status(dir.path(), &base).unwrap();

        record_daemon_degraded_reason(dir.path(), DEGRADED_REASON_GATEWAY_HEARTBEAT, 1000).unwrap();
        record_daemon_degraded_reason(dir.path(), DEGRADED_REASON_GATEWAY_DISPATCH, 1050).unwrap();
        record_daemon_degraded_reason(dir.path(), DEGRADED_REASON_GATEWAY_HEARTBEAT, 1400).unwrap();

        let st = read_daemon_status(dir.path()).unwrap();
        assert_eq!(
            st.degraded_reasons,
            vec![
                "gateway_dispatch".to_string(),
                "gateway_heartbeat".to_string()
            ]
        );
        assert_eq!(
            st.degraded_reason_states
                .get(DEGRADED_REASON_GATEWAY_HEARTBEAT),
            Some(&DegradedReasonState {
                since: 1000,
                last_failure_at: 1400,
                failure_count: 2,
            })
        );
        assert_eq!(
            st.degraded_reason_states
                .get(DEGRADED_REASON_GATEWAY_DISPATCH),
            Some(&DegradedReasonState {
                since: 1050,
                last_failure_at: 1050,
                failure_count: 1,
            })
        );

        // Clearing gateway_dispatch must not touch gateway_heartbeat state.
        clear_daemon_degraded_reason(dir.path(), DEGRADED_REASON_GATEWAY_DISPATCH).unwrap();
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st2.degraded_reasons, vec!["gateway_heartbeat".to_string()]);
        assert_eq!(st2.degraded_since, Some(1000));
        assert_eq!(st2.degraded_last_failure_at, Some(1400));
        assert_eq!(st2.degraded_failure_count, 2);

        // Clearing gateway_heartbeat clears everything.
        clear_daemon_degraded_reason(dir.path(), DEGRADED_REASON_GATEWAY_HEARTBEAT).unwrap();
        let st3 = read_daemon_status(dir.path()).unwrap();
        assert!(st3.degraded_reasons.is_empty());
        assert!(st3.degraded_reason_states.is_empty());
        assert_eq!(st3.degraded_since, None);
        assert_eq!(st3.degraded_last_failure_at, None);
        assert_eq!(st3.degraded_failure_count, 0);
    }

    #[test]
    fn legacy_pr1_fields_migrate_before_recording_new_reason() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = r#"{
  "status": "ready",
  "pid": 4242,
  "pid_start_time": 123456,
  "session_id": "sess-42",
  "auth_mode": "identify",
  "ready_at": "2026-12-17T16:00:00Z",
  "updated_at": "2026-12-17T16:00:00Z",
  "degraded_since": 1000,
  "degraded_last_failure_at": 1200,
  "degraded_failure_count": 2,
  "degraded_reasons": ["vendor_auth"]
}"#;
        fs::write(daemon_status_path(dir.path()), legacy).unwrap();

        // Record a different reason on top of legacy PR 1 file: vendor_auth must migrate cleanly.
        record_daemon_degraded_reason(dir.path(), DEGRADED_REASON_GATEWAY_HEARTBEAT, 1300).unwrap();
        let st = read_daemon_status(dir.path()).unwrap();
        assert_eq!(
            st.degraded_reason_states.get(DEGRADED_REASON_VENDOR_AUTH),
            Some(&DegradedReasonState {
                since: 1000,
                last_failure_at: 1200,
                failure_count: 2,
            })
        );
        assert_eq!(
            st.degraded_reason_states
                .get(DEGRADED_REASON_GATEWAY_HEARTBEAT),
            Some(&DegradedReasonState {
                since: 1300,
                last_failure_at: 1300,
                failure_count: 1,
            })
        );
        assert_eq!(
            st.degraded_reasons,
            vec!["gateway_heartbeat".to_string(), "vendor_auth".to_string()]
        );
    }

    #[test]
    fn degraded_reason_state_defaults_missing_fields() {
        let partial: DegradedReasonState = serde_json::from_str("{}").unwrap();
        assert_eq!(
            partial,
            DegradedReasonState {
                since: 0,
                last_failure_at: 0,
                failure_count: 0,
            }
        );
    }

    #[tokio::test]
    async fn ws_heartbeat_zombie_reconnect_records_and_ack_clears() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let status_dir = dir.path().to_path_buf();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<bool>();

        let server = tokio::spawn(async move {
            // Connection 1: send HELLO (fast 100ms hb), READY, swallow op 1 heartbeats (no op 11 ACK)
            // so daemon triggers ZombieReconnect and records gateway_heartbeat.
            let (tcp1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_async(tcp1).await.unwrap();
            ws1.send(Message::Text(
                json!({ "op": 10, "d": { "heartbeat_interval": 100 } }).to_string(),
            ))
            .await
            .unwrap();
            let _ = ws1.next().await; // IDENTIFY
            ws1.send(Message::Text(
                json!({
                    "op": 0,
                    "t": "READY",
                    "s": 1,
                    "d": { "session_id": "s1", "resume_gateway_url": null }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let saw_zombie = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if read_daemon_status(&status_dir).is_some_and(|st| {
                        st.degraded_reason_states
                            .contains_key(DEGRADED_REASON_GATEWAY_HEARTBEAT)
                    }) {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or(false);
            assert!(
                saw_zombie,
                "expected gateway_heartbeat to be recorded on ZombieReconnect"
            );
            let _ = ws1.close(None).await;

            // Connection 2: send HELLO, RESUMED, then op 11 ACK -> must clear gateway_heartbeat.
            let (tcp2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(tcp2).await.unwrap();
            ws2.send(Message::Text(
                json!({ "op": 10, "d": { "heartbeat_interval": 100 } }).to_string(),
            ))
            .await
            .unwrap();
            let _ = ws2.next().await; // RESUME/IDENTIFY
            ws2.send(Message::Text(
                json!({
                    "op": 0,
                    "t": "RESUMED",
                    "s": 2,
                    "d": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws2.send(Message::Text(json!({ "op": 11 }).to_string()))
                .await
                .unwrap();

            let cleared = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if read_daemon_status(&status_dir).is_some_and(|st| {
                        !st.degraded_reason_states
                            .contains_key(DEGRADED_REASON_GATEWAY_HEARTBEAT)
                    }) {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or(false);
            let _ = done_tx.send(cleared);
            let _ = ws2.close(None).await;
        });

        let cfg = DaemonConfig {
            gateway_url: format!("ws://127.0.0.1:{}/?v=10&encoding=json", addr.port()),
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir: dir.path().to_path_buf(),
            backoff: BackoffConfig {
                min_backoff_ms: 20,
                max_backoff_ms: 50,
                invalid_session_jitter_min_ms: 10,
                invalid_session_jitter_max_ms: 20,
            },
            allow_insecure_ws: true,
            proxy_url: None,
            discord_api_base: None,
        };

        let daemon = tokio::spawn(async move { run_daemon(cfg).await });
        let cleared = tokio::time::timeout(Duration::from_secs(6), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(cleared, "expected op 11 ACK to clear gateway_heartbeat");
        daemon.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn ws_dispatch_malformed_records_ready_keeps_and_message_create_clears() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let status_dir = dir.path().to_path_buf();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<(bool, bool)>();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                json!({ "op": 10, "d": { "heartbeat_interval": 30_000 } }).to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await; // IDENTIFY
            ws.send(Message::Text(
                json!({
                    "op": 0,
                    "t": "READY",
                    "s": 1,
                    "d": { "session_id": "s1", "resume_gateway_url": null }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            // Wait until daemon writes ready status before sending malformed frame.
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if read_daemon_status(&status_dir).is_some_and(|st| st.status == "ready") {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();

            // Send malformed gateway text frame -> must record gateway_dispatch.
            ws.send(Message::Text("{not-json".to_string()))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if read_daemon_status(&status_dir).is_some_and(|st| {
                        st.degraded_reason_states
                            .contains_key(DEGRADED_REASON_GATEWAY_DISPATCH)
                    }) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();

            // Lifecycle READY/RESUMED must NOT clear gateway_dispatch.
            ws.send(Message::Text(
                json!({
                    "op": 0,
                    "t": "RESUMED",
                    "s": 2,
                    "d": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
            let still_degraded_after_resumed = read_daemon_status(&status_dir).is_some_and(|st| {
                st.degraded_reason_states
                    .contains_key(DEGRADED_REASON_GATEWAY_DISPATCH)
            });

            // Real parsed MESSAGE_CREATE user-event dispatch MUST clear gateway_dispatch.
            ws.send(Message::Text(
                json!({
                    "op": 0,
                    "t": "MESSAGE_CREATE",
                    "s": 3,
                    "d": {
                        "id": "1001",
                        "channel_id": "c1",
                        "guild_id": "g1",
                        "author": { "id": "u1", "username": "alice", "bot": false },
                        "content": "hello",
                        "timestamp": "2026-12-20T00:00:00Z",
                        "mentions": [],
                        "mention_roles": []
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let cleared_after_msg = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if read_daemon_status(&status_dir).is_some_and(|st| {
                        !st.degraded_reason_states
                            .contains_key(DEGRADED_REASON_GATEWAY_DISPATCH)
                    }) {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or(false);

            let _ = done_tx.send((still_degraded_after_resumed, cleared_after_msg));
            let _ = ws.close(None).await;
        });

        let cfg = DaemonConfig {
            gateway_url: format!("ws://127.0.0.1:{}/?v=10&encoding=json", addr.port()),
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir: dir.path().to_path_buf(),
            backoff: BackoffConfig {
                min_backoff_ms: 20,
                max_backoff_ms: 50,
                invalid_session_jitter_min_ms: 10,
                invalid_session_jitter_max_ms: 20,
            },
            allow_insecure_ws: true,
            proxy_url: None,
            discord_api_base: None,
        };

        let daemon = tokio::spawn(async move { run_daemon(cfg).await });
        let (still_degraded, cleared) = tokio::time::timeout(Duration::from_secs(6), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            still_degraded,
            "RESUMED lifecycle dispatch must not clear gateway_dispatch"
        );
        assert!(
            cleared,
            "valid MESSAGE_CREATE dispatch must clear gateway_dispatch"
        );
        daemon.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn handle_dispatch_parse_failures_record_gateway_dispatch() {
        let dir = tempfile::TempDir::new().unwrap();
        write_daemon_status(
            dir.path(),
            &DaemonStatus {
                status: "ready".to_string(),
                pid: std::process::id(),
                pid_start_time: crate::process::process_start_time(std::process::id()),
                session_id: Some("s1".to_string()),
                auth_mode: Some("identify".to_string()),
                ready_at: Some("2026-12-20T00:00:00Z".to_string()),
                updated_at: "2026-12-20T00:00:00Z".to_string(),
                degraded_since: None,
                degraded_last_failure_at: None,
                degraded_failure_count: 0,
                degraded_reasons: Vec::new(),
                degraded_reason_states: BTreeMap::new(),
            },
        )
        .unwrap();
        let cfg = DaemonConfig {
            gateway_url: "ws://127.0.0.1:9/?v=10&encoding=json".to_string(),
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir: dir.path().to_path_buf(),
            backoff: BackoffConfig::default(),
            allow_insecure_ws: true,
            proxy_url: None,
            discord_api_base: None,
        };
        let mut state = GatewayState::new(cfg.gateway_url.clone(), BackoffConfig::default());
        let mut inbox = InboxWriter::open(dir.path()).unwrap();
        let mut last_seen = LastSeenIds::default();

        // Malformed MESSAGE_CREATE records gateway_dispatch (not inbox_write) and does not succeed.
        let out_msg = handle_dispatch(
            Some("MESSAGE_CREATE"),
            Some(json!({ "not_a_message": true })),
            &cfg,
            &mut state,
            &mut inbox,
            &mut last_seen,
            false,
        )
        .await
        .ok()
        .unwrap();
        assert!(matches!(
            out_msg,
            DispatchOutcome::Continue {
                user_event_succeeded: false,
                ..
            }
        ));
        let st1 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(
            st1.degraded_reason_states
                .get(DEGRADED_REASON_GATEWAY_DISPATCH)
                .map(|s| s.failure_count),
            Some(1)
        );
        assert!(!st1
            .degraded_reason_states
            .contains_key(DEGRADED_REASON_INBOX_WRITE));

        // Malformed MESSAGE_REACTION_ADD also records gateway_dispatch.
        let out_react = handle_dispatch(
            Some("MESSAGE_REACTION_ADD"),
            Some(json!({ "not_a_reaction": true })),
            &cfg,
            &mut state,
            &mut inbox,
            &mut last_seen,
            false,
        )
        .await
        .ok()
        .unwrap();
        assert!(matches!(
            out_react,
            DispatchOutcome::Continue {
                user_event_succeeded: false,
                ..
            }
        ));
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(
            st2.degraded_reason_states
                .get(DEGRADED_REASON_GATEWAY_DISPATCH)
                .map(|s| s.failure_count),
            Some(2)
        );
    }

    #[tokio::test]
    async fn inbox_write_backpressure_and_reaction_cap_separation() {
        let dir = tempfile::TempDir::new().unwrap();
        write_daemon_status(
            dir.path(),
            &DaemonStatus {
                status: "ready".to_string(),
                pid: std::process::id(),
                pid_start_time: crate::process::process_start_time(std::process::id()),
                session_id: Some("s1".to_string()),
                auth_mode: Some("identify".to_string()),
                ready_at: Some("2026-12-20T00:00:00Z".to_string()),
                updated_at: "2026-12-20T00:00:00Z".to_string(),
                degraded_since: None,
                degraded_last_failure_at: None,
                degraded_failure_count: 0,
                degraded_reasons: Vec::new(),
                degraded_reason_states: BTreeMap::new(),
            },
        )
        .unwrap();
        let cfg = DaemonConfig {
            gateway_url: "ws://127.0.0.1:9/?v=10&encoding=json".to_string(),
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec!["u1".to_string()],
            },
            state_dir: dir.path().to_path_buf(),
            backoff: BackoffConfig::default(),
            allow_insecure_ws: true,
            proxy_url: None,
            discord_api_base: None,
        };
        let mut state = GatewayState::new(cfg.gateway_url.clone(), BackoffConfig::default());
        // Tiny capacity inbox (max_unread=1) so the 2nd mention and reaction hit DroppedCap.
        let mut inbox = InboxWriter::open_with_limits(
            dir.path(),
            crate::inbox::InboxLimits {
                max_inbox_events: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let mut last_seen = LastSeenIds::default();

        // Fill the single unread slot.
        let msg1 = json!({
            "id": "1001",
            "channel_id": "c1",
            "guild_id": "g1",
            "author": { "id": "u1", "username": "alice", "bot": false },
            "content": "<@999> first",
            "timestamp": "2026-12-20T00:00:00Z",
            "mentions": [{ "id": "999", "username": "bot", "bot": true }],
            "mention_roles": []
        });
        let _ = handle_dispatch(
            Some("MESSAGE_CREATE"),
            Some(msg1),
            &cfg,
            &mut state,
            &mut inbox,
            &mut last_seen,
            false,
        )
        .await
        .ok()
        .unwrap();

        // Second mention hits DroppedCap -> records inbox_write (NOT gateway_dispatch).
        let msg2 = json!({
            "id": "1002",
            "channel_id": "c1",
            "guild_id": "g1",
            "author": { "id": "u1", "username": "alice", "bot": false },
            "content": "<@999> second",
            "timestamp": "2026-12-20T00:00:01Z",
            "mentions": [{ "id": "999", "username": "bot", "bot": true }],
            "mention_roles": []
        });
        let out_cap = handle_dispatch(
            Some("MESSAGE_CREATE"),
            Some(msg2),
            &cfg,
            &mut state,
            &mut inbox,
            &mut last_seen,
            false,
        )
        .await
        .ok()
        .unwrap();
        assert!(matches!(out_cap, DispatchOutcome::BackpressureReconnect));
        let st1 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(
            st1.degraded_reason_states
                .get(DEGRADED_REASON_INBOX_WRITE)
                .map(|s| s.failure_count),
            Some(1)
        );
        assert!(
            !st1.degraded_reason_states
                .contains_key(DEGRADED_REASON_GATEWAY_DISPATCH),
            "inbox backpressure must not be attributed to gateway_dispatch"
        );

        // Reaction hitting DroppedCap records inbox_write and returns user_event_succeeded=false.
        let reaction = json!({
            "user_id": "u1",
            "channel_id": "c1",
            "message_id": "1001",
            "guild_id": "g1",
            "emoji": { "name": "👍", "id": null }
        });
        let out_react_cap = handle_dispatch(
            Some("MESSAGE_REACTION_ADD"),
            Some(reaction),
            &cfg,
            &mut state,
            &mut inbox,
            &mut last_seen,
            false,
        )
        .await
        .ok()
        .unwrap();
        assert!(matches!(
            out_react_cap,
            DispatchOutcome::Continue {
                user_event_succeeded: false,
                ..
            }
        ));
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(
            st2.degraded_reason_states
                .get(DEGRADED_REASON_INBOX_WRITE)
                .map(|s| s.failure_count),
            Some(2)
        );

        // After acking to free capacity, a real inbox append clears inbox_write.
        crate::inbox::ack_offset(dir.path(), 1).unwrap();
        let msg3 = json!({
            "id": "1003",
            "channel_id": "c1",
            "guild_id": "g1",
            "author": { "id": "u1", "username": "alice", "bot": false },
            "content": "<@999> recovered",
            "timestamp": "2026-12-20T00:00:02Z",
            "mentions": [{ "id": "999", "username": "bot", "bot": true }],
            "mention_roles": []
        });
        let out_ok = handle_dispatch(
            Some("MESSAGE_CREATE"),
            Some(msg3),
            &cfg,
            &mut state,
            &mut inbox,
            &mut last_seen,
            false,
        )
        .await
        .ok()
        .unwrap();
        assert!(matches!(
            out_ok,
            DispatchOutcome::Continue {
                user_event_succeeded: true,
                ..
            }
        ));
        let st3 = read_daemon_status(dir.path()).unwrap();
        assert!(
            !st3.degraded_reason_states
                .contains_key(DEGRADED_REASON_INBOX_WRITE),
            "successful inbox append must clear inbox_write"
        );
    }

    #[tokio::test]
    async fn daemon_exits_on_proxy_407_preserves_session_records_degraded_and_hook_surfaces_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        use tokio_tungstenite::accept_async;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();

        // Mock upstream WS gateway server (behind our mock HTTP CONNECT proxy).
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_url = format!("ws://127.0.0.1:{}/?v=10&encoding=json", gw_addr.port());
        let status_dir = state_dir.clone();
        let gw_url_for_server = gw_url.clone();
        let gw_task = tokio::spawn(async move {
            let (tcp, _) = gw_listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await.unwrap().unwrap(); // IDENTIFY
            ws.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {
                        "session_id": "sess-rotate-1",
                        "resume_gateway_url": gw_url_for_server,
                        "user": {"id": "999", "username": "bot", "bot": true}
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            // Wait until daemon writes READY status and persists gateway_session.json.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let ready = read_daemon_status(&status_dir).is_some_and(|st| st.status == "ready");
                let saved = load_gateway_session(&status_dir)
                    .is_some_and(|s| s.session_id == "sess-rotate-1");
                if ready && saved {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Drop connection to force reconnect through the rotated proxy credential.
            drop(ws);
        });

        // Mock HTTP CONNECT proxy: attempt 1 -> 200 tunnel, attempt 2 -> 407.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let proxy_task = tokio::spawn(async move {
            loop {
                let Ok((mut client_sock, _)) = proxy_listener.accept().await else {
                    break;
                };
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let mut req_buf = Vec::new();
                let mut b = [0u8; 1];
                while !req_buf.ends_with(b"\r\n\r\n") {
                    if client_sock.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    req_buf.push(b[0]);
                }
                if n == 1 {
                    let mut upstream = TcpStream::connect(gw_addr).await.unwrap();
                    client_sock
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client_sock, &mut upstream).await;
                } else {
                    client_sock
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                        .await
                        .unwrap();
                    drop(client_sock);
                    break;
                }
            }
        });

        let cfg = DaemonConfig {
            gateway_url: gw_url,
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir: state_dir.clone(),
            backoff: BackoffConfig {
                min_backoff_ms: 20,
                max_backoff_ms: 50,
                invalid_session_jitter_min_ms: 10,
                invalid_session_jitter_max_ms: 20,
            },
            allow_insecure_ws: true,
            proxy_url: Some(format!("http://stale:cred@{proxy_addr}")),
            discord_api_base: None,
        };
        let (_shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let err = tokio::time::timeout(Duration::from_secs(5), run_daemon_inner(cfg, shutdown))
            .await
            .expect("daemon must exit promptly on CONNECT 407 instead of retrying forever")
            .expect_err("CONNECT 407 must return an error");

        assert!(
            err.downcast_ref::<crate::proxy::ProxyAuthError>().is_some(),
            "expected typed ProxyAuthError, got: {err:#}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "daemon must not retry after receiving HTTP 407"
        );

        let saved = load_gateway_session(&state_dir)
            .expect("gateway_session.json must be preserved on CONNECT 407 for RESUME");
        assert_eq!(saved.session_id, "sess-rotate-1");

        let st = read_daemon_status(&state_dir).expect("daemon_status.json must exist");
        assert_eq!(st.status, "stopped", "ready status must be cleared on 407");
        assert!(
            st.degraded_reasons
                .contains(&DEGRADED_REASON_PROXY_AUTH.to_string()),
            "expected proxy_auth in degraded_reasons, got {:?}",
            st.degraded_reasons
        );
        assert!(
            st.degraded_reason_states
                .get(DEGRADED_REASON_PROXY_AUTH)
                .is_some_and(|rs| rs.failure_count >= 1),
            "expected proxy_auth entry in degraded_reason_states"
        );

        let hook_verdict = crate::supervision::evaluate_combined_hook_with_launcher_and_options(
            &state_dir,
            120,
            true,
            0,
            (Utc::now().timestamp().max(0) as u64) * 1000,
            60,
            300,
            |_| Ok(()),
        )
        .unwrap();
        assert!(!hook_verdict.supervision.daemon_healthy);
        assert!(hook_verdict.supervision.degraded);
        assert_eq!(
            hook_verdict.supervision.degraded_reasons,
            vec![DEGRADED_REASON_PROXY_AUTH.to_string()]
        );

        let _ = gw_task.await;
        let _ = proxy_task.await;
    }

    #[tokio::test]
    async fn daemon_does_not_exit_on_single_silent_connect_eof() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        use tokio_tungstenite::accept_async;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_url = format!("ws://127.0.0.1:{}/?v=10&encoding=json", gw_addr.port());
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let gw_url_for_server = gw_url.clone();
        let gw_task = tokio::spawn(async move {
            let (tcp, _) = gw_listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}}).to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await.unwrap().unwrap(); // IDENTIFY
            ws.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {
                        "session_id": "sess-after-eof",
                        "resume_gateway_url": gw_url_for_server,
                        "user": {"id": "999", "username": "bot", "bot": true}
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _ = ready_tx.send(());
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        // Mock HTTP CONNECT proxy: attempt 1 -> silent EOF, attempt 2 -> 200 tunnel.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let proxy_task = tokio::spawn(async move {
            loop {
                let Ok((mut client_sock, _)) = proxy_listener.accept().await else {
                    break;
                };
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let mut req_buf = Vec::new();
                let mut b = [0u8; 1];
                while !req_buf.ends_with(b"\r\n\r\n") {
                    if client_sock.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    req_buf.push(b[0]);
                }
                if n == 1 {
                    // Single silent CONNECT close/EOF (no HTTP headers).
                    drop(client_sock);
                } else {
                    let mut upstream = TcpStream::connect(gw_addr).await.unwrap();
                    client_sock
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client_sock, &mut upstream).await;
                    break;
                }
            }
        });

        let cfg = DaemonConfig {
            gateway_url: gw_url,
            token: SecretToken::new("test-bot-token".to_string()).unwrap(),
            filter: MentionFilter {
                bot_id: "999".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
            },
            state_dir: state_dir.clone(),
            backoff: BackoffConfig {
                min_backoff_ms: 20,
                max_backoff_ms: 50,
                invalid_session_jitter_min_ms: 10,
                invalid_session_jitter_max_ms: 20,
            },
            allow_insecure_ws: true,
            proxy_url: Some(format!("http://{proxy_addr}")),
            discord_api_base: None,
        };
        let (shutdown_tx, shutdown) = DaemonShutdown::from_channel();
        let daemon_task = tokio::spawn(run_daemon_inner(cfg, shutdown));

        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("daemon must retry after single silent CONNECT EOF and reach READY")
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let _ = shutdown_tx.send(Some("SIGTERM"));
        daemon_task
            .await
            .unwrap()
            .expect("clean shutdown after READY");

        let _ = gw_task.await;
        let _ = proxy_task.await;
    }

    #[test]
    fn proxy_auth_preserves_since_across_pid_restarts_and_clears_on_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = 1_700_000_000u64;
        let t1 = t0 + 90;
        let t2 = t1 + 120;

        let pid1 = DaemonStatus {
            status: "stopped".to_string(),
            pid: 1001,
            pid_start_time: Some(10),
            session_id: Some("sess-pid1".to_string()),
            auth_mode: None,
            ready_at: None,
            updated_at: "2026-12-21T00:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        write_daemon_status_with_degraded_reason(dir.path(), &pid1, DEGRADED_REASON_PROXY_AUTH, t0)
            .unwrap();

        let pid2 = DaemonStatus {
            pid: 2002,
            pid_start_time: Some(20),
            session_id: Some("sess-pid1".to_string()),
            ..pid1.clone()
        };
        write_daemon_status_with_degraded_reason(dir.path(), &pid2, DEGRADED_REASON_PROXY_AUTH, t1)
            .unwrap();

        let st = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st.pid, 2002);
        let pa = st
            .degraded_reason_states
            .get(DEGRADED_REASON_PROXY_AUTH)
            .expect("proxy_auth state must exist");
        assert_eq!(pa.since, t0, "since must be preserved across PID restart");
        assert_eq!(pa.last_failure_at, t1);
        assert_eq!(pa.failure_count, 2);
        assert_eq!(st.degraded_since, Some(t0));

        // After READY/RESUMED clears proxy_auth, a later 407 starts a fresh episode.
        clear_daemon_degraded_reason(dir.path(), DEGRADED_REASON_PROXY_AUTH).unwrap();
        let pid3 = DaemonStatus {
            pid: 3003,
            pid_start_time: Some(30),
            session_id: Some("sess-pid3".to_string()),
            ..pid1
        };
        write_daemon_status_with_degraded_reason(dir.path(), &pid3, DEGRADED_REASON_PROXY_AUTH, t2)
            .unwrap();
        let st_after = read_daemon_status(dir.path()).unwrap();
        let pa_after = st_after
            .degraded_reason_states
            .get(DEGRADED_REASON_PROXY_AUTH)
            .unwrap();
        assert_eq!(pa_after.since, t2);
        assert_eq!(pa_after.failure_count, 1);
    }

    #[test]
    fn proxy_auth_cross_pid_preserves_coexisting_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = 1_700_000_000u64;
        let t1 = t0 + 60;
        let t2 = t1 + 60;

        // Seed PID 1000 with proxy_auth, inbox_write, and vendor_auth.
        let mut initial_states = BTreeMap::new();
        initial_states.insert(
            DEGRADED_REASON_PROXY_AUTH.to_string(),
            DegradedReasonState {
                since: t0,
                last_failure_at: t0,
                failure_count: 1,
            },
        );
        initial_states.insert(
            DEGRADED_REASON_INBOX_WRITE.to_string(),
            DegradedReasonState {
                since: t0 + 5,
                last_failure_at: t0 + 10,
                failure_count: 2,
            },
        );
        initial_states.insert(
            DEGRADED_REASON_VENDOR_AUTH.to_string(),
            DegradedReasonState {
                since: t0 + 7,
                last_failure_at: t0 + 12,
                failure_count: 1,
            },
        );
        let pid1 = DaemonStatus {
            status: "stopped".to_string(),
            pid: 1000,
            pid_start_time: Some(100),
            session_id: Some("sess-cross-pid".to_string()),
            auth_mode: None,
            ready_at: None,
            updated_at: "2026-12-21T00:00:00Z".to_string(),
            degraded_since: Some(t0),
            degraded_last_failure_at: Some(t0 + 12),
            degraded_failure_count: 4,
            degraded_reasons: vec![
                DEGRADED_REASON_INBOX_WRITE.to_string(),
                DEGRADED_REASON_PROXY_AUTH.to_string(),
                DEGRADED_REASON_VENDOR_AUTH.to_string(),
            ],
            degraded_reason_states: initial_states,
        };
        write_daemon_status(dir.path(), &pid1).unwrap();

        let empty_status = |pid: u32, start: u64| DaemonStatus {
            status: "stopped".to_string(),
            pid,
            pid_start_time: Some(start),
            session_id: Some("sess-cross-pid".to_string()),
            auth_mode: None,
            ready_at: None,
            updated_at: "2026-12-21T00:01:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };

        // Variant 1: PID 2000 writes proxy_auth -> coexisting inbox_write & vendor_auth must survive.
        write_daemon_status_with_degraded_reason(
            dir.path(),
            &empty_status(2000, 200),
            DEGRADED_REASON_PROXY_AUTH,
            t1,
        )
        .unwrap();
        let st1 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st1.pid, 2000);
        assert_eq!(
            st1.degraded_reasons,
            vec![
                DEGRADED_REASON_INBOX_WRITE.to_string(),
                DEGRADED_REASON_PROXY_AUTH.to_string(),
                DEGRADED_REASON_VENDOR_AUTH.to_string(),
            ]
        );
        let pa1 = st1
            .degraded_reason_states
            .get(DEGRADED_REASON_PROXY_AUTH)
            .unwrap();
        assert_eq!(pa1.since, t0);
        assert_eq!(pa1.last_failure_at, t1);
        assert_eq!(pa1.failure_count, 2);
        let iw1 = st1
            .degraded_reason_states
            .get(DEGRADED_REASON_INBOX_WRITE)
            .unwrap();
        assert_eq!(iw1.since, t0 + 5);
        assert_eq!(iw1.failure_count, 2);
        assert!(
            st1.degraded_reason_states
                .contains_key(DEGRADED_REASON_VENDOR_AUTH),
            "legacy vendor_auth must survive cross-PID proxy_auth write"
        );

        // Variant 2: PID 3000 writes a non-proxy_auth reason (inbox_write) ->
        // existing proxy_auth and vendor_auth must survive alongside updated inbox_write.
        write_daemon_status_with_degraded_reason(
            dir.path(),
            &empty_status(3000, 300),
            DEGRADED_REASON_INBOX_WRITE,
            t2,
        )
        .unwrap();
        let st2 = read_daemon_status(dir.path()).unwrap();
        assert_eq!(st2.pid, 3000);
        assert_eq!(
            st2.degraded_reasons,
            vec![
                DEGRADED_REASON_INBOX_WRITE.to_string(),
                DEGRADED_REASON_PROXY_AUTH.to_string(),
                DEGRADED_REASON_VENDOR_AUTH.to_string(),
            ]
        );
        let pa2 = st2
            .degraded_reason_states
            .get(DEGRADED_REASON_PROXY_AUTH)
            .unwrap();
        assert_eq!(pa2.since, t0);
        assert_eq!(pa2.failure_count, 2);
        let iw2 = st2
            .degraded_reason_states
            .get(DEGRADED_REASON_INBOX_WRITE)
            .unwrap();
        assert_eq!(iw2.since, t0 + 5);
        assert_eq!(iw2.last_failure_at, t2);
        assert_eq!(iw2.failure_count, 3);
        assert!(
            st2.degraded_reason_states
                .contains_key(DEGRADED_REASON_VENDOR_AUTH),
            "vendor_auth must survive cross-PID non-proxy_auth write"
        );
    }

    #[test]
    fn write_daemon_status_serializes_with_daemon_status_lock() {
        use std::sync::mpsc;

        let dir = tempfile::TempDir::new().unwrap();
        let state_dir = dir.path().to_path_buf();
        let base = DaemonStatus {
            status: "ready".to_string(),
            pid: 5001,
            pid_start_time: Some(500),
            session_id: Some("sess-5001".to_string()),
            auth_mode: Some("identify".to_string()),
            ready_at: Some("2026-12-22T00:00:00Z".to_string()),
            updated_at: "2026-12-22T00:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        write_daemon_status(&state_dir, &base).unwrap();

        // Hold the lock while simulating an in-progress vendor_auth update and spawn
        // a full-file write (like shutdown / terminal-close). It must block until the
        // lock is released.
        let lock = DaemonStatusLockGuard::acquire(&state_dir).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let writer_dir = state_dir.clone();
        let shutdown_status = DaemonStatus {
            status: "stopped".to_string(),
            ..base.clone()
        };
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            write_daemon_status(&writer_dir, &shutdown_status).unwrap();
            done_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "write_daemon_status must block while DaemonStatusLockGuard is held"
        );

        // Complete the locked RMW update before releasing the lock.
        let mut st = read_daemon_status(&state_dir).unwrap();
        st.degraded_reason_states.insert(
            DEGRADED_REASON_VENDOR_AUTH.to_string(),
            DegradedReasonState {
                since: 1000,
                last_failure_at: 1000,
                failure_count: 1,
            },
        );
        recompute_degraded_summary(&mut st);
        write_daemon_status_locked(&state_dir, &st).unwrap();
        assert_eq!(
            read_daemon_status(&state_dir).unwrap().degraded_reasons,
            vec![DEGRADED_REASON_VENDOR_AUTH.to_string()]
        );

        drop(lock);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();

        let after = read_daemon_status(&state_dir).unwrap();
        assert_eq!(after.status, "stopped");
    }

    #[test]
    fn concurrent_status_writes_never_corrupt_or_lose_degraded_reasons() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::TempDir::new().unwrap();
        let state_dir = dir.path().to_path_buf();
        let base = DaemonStatus {
            status: "ready".to_string(),
            pid: 6001,
            pid_start_time: Some(600),
            session_id: Some("sess-6001".to_string()),
            auth_mode: Some("identify".to_string()),
            ready_at: Some("2026-12-22T00:00:00Z".to_string()),
            updated_at: "2026-12-22T00:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        write_daemon_status(&state_dir, &base).unwrap();

        // Phase 1: concurrent full-file writes, preserving writes, and degraded-reason
        // writes must never corrupt daemon_status.json or race on the temp file.
        let rounds = 40;
        let barrier = Arc::new(Barrier::new(5));
        let mut handles = Vec::new();

        {
            let d = state_dir.clone();
            let b = barrier.clone();
            let base = base.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..rounds {
                    let st = DaemonStatus {
                        status: if i % 2 == 0 { "stopped" } else { "ready" }.to_string(),
                        updated_at: format!("2026-12-22T00:00:{:02}Z", i % 60),
                        ..base.clone()
                    };
                    write_daemon_status(&d, &st).unwrap();
                }
            }));
        }
        {
            let d = state_dir.clone();
            let b = barrier.clone();
            let base = base.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..rounds {
                    let st = DaemonStatus {
                        updated_at: format!("2026-12-22T00:01:{:02}Z", i % 60),
                        ..base.clone()
                    };
                    write_daemon_status_preserving_degraded(&d, &st).unwrap();
                }
            }));
        }
        for (idx, reason) in [
            DEGRADED_REASON_VENDOR_AUTH,
            DEGRADED_REASON_GATEWAY_HEARTBEAT,
        ]
        .into_iter()
        .enumerate()
        {
            let d = state_dir.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..rounds {
                    record_daemon_degraded_reason(&d, reason, 1000 + (idx as u64) * 100 + i as u64)
                        .unwrap();
                }
            }));
        }
        {
            let d = state_dir.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for _ in 0..(rounds * 4) {
                    let st = read_daemon_status(&d);
                    assert!(
                        st.is_some(),
                        "daemon_status.json must remain valid JSON under concurrent writes"
                    );
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(read_daemon_status(&state_dir).is_some());

        // Phase 2: concurrent degraded-reason writers interleaved with preserving
        // status refreshes must never lose any reason or failure count.
        write_daemon_status(&state_dir, &base).unwrap();
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for reason in [
            DEGRADED_REASON_VENDOR_AUTH,
            DEGRADED_REASON_GATEWAY_HEARTBEAT,
            DEGRADED_REASON_GATEWAY_DISPATCH,
        ] {
            let d = state_dir.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..rounds {
                    record_daemon_degraded_reason(&d, reason, 2000 + i as u64).unwrap();
                }
            }));
        }
        {
            let d = state_dir.clone();
            let b = barrier.clone();
            let base = base.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..rounds {
                    let st = DaemonStatus {
                        updated_at: format!("2026-12-22T00:02:{:02}Z", i % 60),
                        ..base.clone()
                    };
                    write_daemon_status_preserving_degraded(&d, &st).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let final_st = read_daemon_status(&state_dir).unwrap();
        for reason in [
            DEGRADED_REASON_VENDOR_AUTH,
            DEGRADED_REASON_GATEWAY_HEARTBEAT,
            DEGRADED_REASON_GATEWAY_DISPATCH,
        ] {
            let entry = final_st
                .degraded_reason_states
                .get(reason)
                .unwrap_or_else(|| panic!("missing degraded reason {reason}"));
            assert_eq!(entry.failure_count, rounds as u64);
        }
        assert_eq!(final_st.degraded_failure_count, (rounds * 3) as u64);
    }
}
