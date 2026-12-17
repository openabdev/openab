use crate::filter::{DiscordMessage, DiscordReactionAdd};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

pub const INBOX_FILE: &str = "inbox.jsonl";
pub const WATERMARK_FILE: &str = "watermark";
pub const IN_FLIGHT_FILE: &str = "in_flight.json";

/// Maximum serialized content length for a single inbox event (32 KiB).
/// Larger message contents are truncated on a UTF-8 boundary with a marker.
pub const DEFAULT_MAX_CONTENT_BYTES: usize = 32 * 1024;
/// Maximum total inbox file size in bytes before compaction/backpressure (4 MiB).
pub const DEFAULT_MAX_INBOX_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of events retained in inbox.jsonl before compaction/backpressure.
pub const DEFAULT_MAX_INBOX_EVENTS: usize = 2_000;
/// Maximum number of unread events returned by a single bounded `read_unread` call.
pub const DEFAULT_READ_UNREAD_LIMIT: usize = 1_000;

#[derive(Debug, Clone, Copy)]
pub struct InboxLimits {
    pub max_content_bytes: usize,
    pub max_inbox_bytes: u64,
    pub max_inbox_events: usize,
}

impl Default for InboxLimits {
    fn default() -> Self {
        Self {
            max_content_bytes: DEFAULT_MAX_CONTENT_BYTES,
            max_inbox_bytes: DEFAULT_MAX_INBOX_BYTES,
            max_inbox_events: DEFAULT_MAX_INBOX_EVENTS,
        }
    }
}

/// Maximum number of recent Discord message IDs retained in memory and persisted
/// for resume-path deduplication across daemon restarts.
pub const MAX_RECENT_MESSAGE_IDS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppendOutcome {
    Appended(Box<InboxEvent>),
    /// Dropped because unread events reached the configured inbox cap.
    DroppedCap,
    /// Skipped because this Discord message_id was already recorded.
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AckResult {
    pub watermark: u64,
    pub requested: u64,
    pub max_offset: u64,
    pub clamped: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Compare two Discord snowflake IDs (or numeric strings) chronologically.
/// Returns `true` if `candidate` is strictly newer than `current`.
pub fn is_newer_snowflake(candidate: &str, current: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    if current.is_empty() {
        return true;
    }
    match (candidate.parse::<u64>(), current.parse::<u64>()) {
        (Ok(c), Ok(cur)) => c > cur,
        _ => (candidate.len(), candidate) > (current.len(), current),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxEvent {
    pub offset: u64,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub author_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,
    pub message_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reconciled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InFlightState {
    pub started_at_ms: u64,
    pub from_offset: u64,
    pub to_offset: u64,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn inbox_path(state_dir: &Path) -> PathBuf {
    state_dir.join(INBOX_FILE)
}

pub fn watermark_path(state_dir: &Path) -> PathBuf {
    state_dir.join(WATERMARK_FILE)
}

pub fn in_flight_path(state_dir: &Path) -> PathBuf {
    state_dir.join(IN_FLIGHT_FILE)
}

pub fn ensure_state_dir(state_dir: &Path) -> Result<()> {
    if !state_dir.exists() {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("failed to create state dir {}", state_dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Durable append-only JSONL inbox writer.
pub struct InboxWriter {
    state_dir: PathBuf,
    path: PathBuf,
    next_offset: u64,
    event_count: usize,
    file_bytes: u64,
    limits: InboxLimits,
    recent_ids: VecDeque<String>,
    recent_id_set: HashSet<String>,
    last_event_timestamp: Option<String>,
    channel_max_ids: BTreeMap<String, String>,
}

impl InboxWriter {
    pub fn open(state_dir: &Path) -> Result<Self> {
        Self::open_with_limits(state_dir, InboxLimits::default())
    }

    pub fn open_with_limits(state_dir: &Path, limits: InboxLimits) -> Result<Self> {
        ensure_state_dir(state_dir)?;
        let path = inbox_path(state_dir);
        let max_offset = recover_and_scan_max_offset(&path)?;
        let watermark = read_watermark(state_dir)?;
        let (file_bytes, event_count) = inbox_stats(&path)?;
        let mut writer = Self {
            state_dir: state_dir.to_path_buf(),
            path: path.clone(),
            // Seed above both the file max and persisted watermark so compaction-to-empty
            // followed by restart never rewinds next_offset <= watermark (R2-F1).
            next_offset: max_offset.max(watermark) + 1,
            event_count,
            file_bytes,
            limits,
            recent_ids: VecDeque::new(),
            recent_id_set: HashSet::new(),
            last_event_timestamp: None,
            channel_max_ids: BTreeMap::new(),
        };
        if let Ok(existing) = read_inbox_events(&path, 0, None) {
            for ev in existing {
                writer.last_event_timestamp = Some(ev.timestamp);
                writer.record_channel_max_id(&ev.channel_id, &ev.message_id);
                writer.record_seen_id(ev.message_id);
            }
        }
        Ok(writer)
    }

    /// Seed deduplication state with older persisted Discord message IDs
    /// (e.g., from `gateway_session.json` covering compacted events) without
    /// evicting newer IDs already loaded from `inbox.jsonl` (#1667 R2).
    pub fn seed_seen_message_ids(&mut self, older_ids: &[String]) {
        for id in older_ids.iter().rev() {
            if self.recent_ids.len() >= MAX_RECENT_MESSAGE_IDS {
                break;
            }
            if id.is_empty() || self.recent_id_set.contains(id) {
                continue;
            }
            self.recent_id_set.insert(id.clone());
            self.recent_ids.push_front(id.clone());
        }
    }

    /// Return the bounded list of recently recorded Discord message IDs.
    pub fn recent_message_ids(&self) -> Vec<String> {
        self.recent_ids.iter().cloned().collect()
    }

    fn record_seen_id(&mut self, id: String) {
        if id.is_empty() || self.recent_id_set.contains(&id) {
            return;
        }
        while self.recent_ids.len() >= MAX_RECENT_MESSAGE_IDS {
            if let Some(oldest) = self.recent_ids.pop_front() {
                self.recent_id_set.remove(&oldest);
            }
        }
        self.recent_id_set.insert(id.clone());
        self.recent_ids.push_back(id);
    }

    pub fn next_offset(&self) -> u64 {
        self.next_offset
    }

    pub fn last_event_timestamp(&self) -> Option<&str> {
        self.last_event_timestamp.as_deref()
    }

    pub fn known_channel_max_ids(&self) -> &BTreeMap<String, String> {
        &self.channel_max_ids
    }

    fn record_channel_max_id(&mut self, channel_id: &str, message_id: &str) {
        if channel_id.is_empty() || message_id.is_empty() {
            return;
        }
        match self.channel_max_ids.get(channel_id) {
            Some(cur) if !is_newer_snowflake(message_id, cur) => {}
            _ => {
                self.channel_max_ids
                    .insert(channel_id.to_string(), message_id.to_string());
            }
        }
    }

    /// Append a matched message to the inbox. Returns `AppendOutcome::DroppedCap`
    /// if dropped due to inbox capacity backpressure after attempting acked-event compaction,
    /// or `AppendOutcome::Duplicate` if `msg.id` was already recorded.
    pub fn append_message_bounded(&mut self, msg: &DiscordMessage) -> Result<AppendOutcome> {
        self.append_message_bounded_with_reconciled(msg, false)
    }

    /// Append a matched message to the inbox with an explicit `reconciled` flag.
    pub fn append_message_bounded_with_reconciled(
        &mut self,
        msg: &DiscordMessage,
        reconciled: bool,
    ) -> Result<AppendOutcome> {
        if !msg.id.is_empty() && self.recent_id_set.contains(&msg.id) {
            return Ok(AppendOutcome::Duplicate);
        }
        let timestamp = if msg.timestamp.is_empty() {
            chrono::Utc::now().to_rfc3339()
        } else {
            msg.timestamp.clone()
        };
        let content = truncate_utf8(&msg.content, self.limits.max_content_bytes);
        let event = InboxEvent {
            offset: self.next_offset,
            timestamp,
            kind: None,
            guild_id: msg.guild_id.clone(),
            channel_id: msg.channel_id.clone(),
            author_id: msg.author.id.clone(),
            author_username: msg.author.username.clone(),
            message_id: msg.id.clone(),
            content,
            reconciled,
            emoji_name: None,
            emoji_id: None,
        };
        self.append_event_bounded(event)
    }

    /// Append a matched reaction event to the inbox (#1680).
    pub fn append_reaction_bounded(
        &mut self,
        reaction: &DiscordReactionAdd,
    ) -> Result<AppendOutcome> {
        let content = truncate_utf8(&reaction.emoji.display(), self.limits.max_content_bytes);
        let event = InboxEvent {
            offset: self.next_offset,
            timestamp: chrono::Utc::now().to_rfc3339(),
            kind: Some("reaction".to_string()),
            guild_id: reaction.guild_id.clone(),
            channel_id: reaction.channel_id.clone(),
            author_id: reaction.user_id.clone(),
            author_username: reaction.username().map(str::to_string),
            message_id: reaction.message_id.clone(),
            content,
            reconciled: false,
            emoji_name: reaction.emoji.name.clone(),
            emoji_id: reaction.emoji.id.clone(),
        };
        self.append_event_bounded(event)
    }

    fn append_event_bounded(&mut self, event: InboxEvent) -> Result<AppendOutcome> {
        if self.event_count >= self.limits.max_inbox_events
            || self.file_bytes >= self.limits.max_inbox_bytes
        {
            self.enforce_cap_if_needed()?;
        }

        if self.event_count >= self.limits.max_inbox_events
            || self.file_bytes >= self.limits.max_inbox_bytes
        {
            warn!(
                event_count = self.event_count,
                file_bytes = self.file_bytes,
                max_events = self.limits.max_inbox_events,
                max_bytes = self.limits.max_inbox_bytes,
                message_id = %event.message_id,
                "inbox capacity reached with unread events; dropping new event (backpressure)"
            );
            return Ok(AppendOutcome::DroppedCap);
        }

        let mut line = serde_json::to_string(&event)?;
        line.push('\n');
        if self.file_bytes + line.len() as u64 > self.limits.max_inbox_bytes {
            self.enforce_cap_if_needed()?;
            if self.file_bytes + line.len() as u64 > self.limits.max_inbox_bytes {
                warn!(
                    event_count = self.event_count,
                    file_bytes = self.file_bytes,
                    max_bytes = self.limits.max_inbox_bytes,
                    message_id = %event.message_id,
                    "inbox byte cap reached with unread events; dropping new event (backpressure)"
                );
                return Ok(AppendOutcome::DroppedCap);
            }
        }
        let written_bytes = self.append_line_raw(&line)?;
        self.last_event_timestamp = Some(event.timestamp.clone());
        if event.kind.as_deref() != Some("reaction") {
            self.record_channel_max_id(&event.channel_id, &event.message_id);
            self.record_seen_id(event.message_id.clone());
        }
        self.next_offset += 1;
        self.event_count += 1;
        self.file_bytes += written_bytes;
        Ok(AppendOutcome::Appended(Box::new(event)))
    }

    pub fn append_message(&mut self, msg: &DiscordMessage) -> Result<InboxEvent> {
        match self.append_message_bounded(msg)? {
            AppendOutcome::Appended(ev) => Ok(*ev),
            AppendOutcome::DroppedCap => {
                bail!("inbox capacity reached; cannot append message {}", msg.id)
            }
            AppendOutcome::Duplicate => {
                bail!("duplicate message {}", msg.id)
            }
        }
    }

    fn enforce_cap_if_needed(&mut self) -> Result<()> {
        let _wm_guard = crate::lock::WatermarkLock::acquire(&self.state_dir)?;
        let watermark = read_watermark(&self.state_dir)?;
        if watermark == 0 {
            return Ok(());
        }
        let unread = read_inbox_events(&self.path, watermark, None)?;
        let tmp_path = self.state_dir.join("inbox.jsonl.tmp");
        let mut new_bytes = 0u64;
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)
                .with_context(|| format!("failed to open temp inbox {}", tmp_path.display()))?;
            for ev in &unread {
                let mut line = serde_json::to_string(ev)?;
                line.push('\n');
                f.write_all(line.as_bytes())?;
                new_bytes += line.len() as u64;
            }
            f.sync_all()?;
        }
        fs::rename(&tmp_path, &self.path)?;
        self.event_count = unread.len();
        self.file_bytes = new_bytes;
        Ok(())
    }

    fn append_line_raw(&self, line: &str) -> Result<u64> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .with_context(|| format!("failed to open inbox {}", self.path.display()))?;

        file.write_all(line.as_bytes())
            .with_context(|| format!("failed to append to inbox {}", self.path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to fsync inbox {}", self.path.display()))?;
        Ok(line.len() as u64)
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let marker = "...[truncated]";
    let budget = max_bytes.saturating_sub(marker.len());
    let mut end = budget.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &s[..end], marker)
}

fn inbox_stats(path: &Path) -> Result<(u64, usize)> {
    if !path.exists() {
        return Ok((0, 0));
    }
    let meta = fs::metadata(path)?;
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut count = 0usize;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.ends_with(b"\n") && !buf.trim_ascii().is_empty() {
            count += 1;
        }
    }
    Ok((meta.len(), count))
}

/// Scan `inbox.jsonl` for the maximum offset. If the final line is incomplete
/// (does not end in `\n`, e.g. torn write from SIGKILL), truncate the file back
/// to the last newline so subsequent `O_APPEND` writes remain valid JSONL.
fn recover_and_scan_max_offset(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut valid_bytes = 0u64;
    let mut torn_bytes = 0usize;
    let mut max_offset = 0u64;

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if !buf.ends_with(b"\n") {
            torn_bytes = n;
            break;
        }
        valid_bytes += n as u64;
        let line = std::str::from_utf8(&buf)
            .with_context(|| format!("non-UTF8 line in {}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: InboxEvent = serde_json::from_str(trimmed)
            .with_context(|| format!("corrupt JSONL line in {}", path.display()))?;
        if ev.offset > max_offset {
            max_offset = ev.offset;
        }
    }

    if torn_bytes > 0 {
        warn!(
            path = %path.display(),
            torn_bytes,
            valid_bytes,
            "truncating torn incomplete final line in inbox"
        );
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_len(valid_bytes)?;
        f.sync_all()?;
    }

    Ok(max_offset)
}

fn scan_max_offset(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut max_offset = 0u64;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if !buf.ends_with(b"\n") {
            warn!(
                path = %path.display(),
                torn_bytes = n,
                "ignoring torn incomplete final line while scanning inbox"
            );
            break;
        }
        let line = std::str::from_utf8(&buf)
            .with_context(|| format!("non-UTF8 line in {}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: InboxEvent = serde_json::from_str(trimmed)
            .with_context(|| format!("corrupt JSONL line in {}", path.display()))?;
        if ev.offset > max_offset {
            max_offset = ev.offset;
        }
    }
    Ok(max_offset)
}

pub fn read_watermark(state_dir: &Path) -> Result<u64> {
    let path = watermark_path(state_dir);
    if !path.exists() {
        return Ok(0);
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read watermark {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    trimmed
        .parse::<u64>()
        .with_context(|| format!("invalid watermark value in {}", path.display()))
}

/// Atomically persist the acked watermark, clamping to the current max inbox
/// offset so an out-of-range `ack` can never cause silent permanent message loss.
/// Backward `ack` (< current watermark) is intentionally permitted as a
/// redelivery tool. ONLY `oab-client ack` calls this.
pub fn ack_offset(state_dir: &Path, requested: u64) -> Result<AckResult> {
    let file_max = scan_max_offset(&inbox_path(state_dir))?;
    let current_watermark = read_watermark(state_dir)?;
    let max_offset = file_max.max(current_watermark);
    let clamped = requested > max_offset;
    let effective = requested.min(max_offset);
    if clamped {
        warn!(
            requested,
            max_offset,
            effective,
            "requested ack offset exceeds max inbox offset; clamping to max_offset"
        );
    }
    write_watermark(state_dir, effective)?;
    clear_or_advance_in_flight(state_dir, effective)?;
    Ok(AckResult {
        watermark: effective,
        requested,
        max_offset,
        clamped,
    })
}

/// Atomically persist the acked watermark. Callers must hold
/// [`crate::lock::WatermarkLock`]: `oab-client ack` (via [`ack_offset`]),
/// `oab-client forward`'s forward-only ack, and [`InboxWriter::enforce_cap_if_needed`]
/// all serialize on it.
pub fn write_watermark(state_dir: &Path, offset: u64) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let path = watermark_path(state_dir);
    let tmp_path = state_dir.join("watermark.tmp");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp watermark {}", tmp_path.display()))?;
        writeln!(f, "{offset}")?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, &path).with_context(|| {
        format!(
            "failed to rename {} to {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

pub fn read_unread(state_dir: &Path, watermark: u64) -> Result<Vec<InboxEvent>> {
    read_inbox_events(
        &inbox_path(state_dir),
        watermark,
        Some(DEFAULT_READ_UNREAD_LIMIT),
    )
}

pub fn read_unread_bounded(
    state_dir: &Path,
    watermark: u64,
    limit: usize,
) -> Result<Vec<InboxEvent>> {
    read_inbox_events(&inbox_path(state_dir), watermark, Some(limit))
}

/// Read unread events strictly after `after_offset` (up to `limit`), allowing
/// `hook-check` to detect new events beyond `DEFAULT_READ_UNREAD_LIMIT` (R2-F3).
pub fn read_unread_after(
    state_dir: &Path,
    after_offset: u64,
    limit: usize,
) -> Result<Vec<InboxEvent>> {
    read_inbox_events(&inbox_path(state_dir), after_offset, Some(limit))
}

fn read_inbox_events(path: &Path, watermark: u64, limit: Option<usize>) -> Result<Vec<InboxEvent>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut events = Vec::new();
    loop {
        if let Some(max) = limit {
            if events.len() >= max {
                break;
            }
        }
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if !buf.ends_with(b"\n") {
            warn!(
                path = %path.display(),
                torn_bytes = n,
                "ignoring torn incomplete final line while reading unread inbox"
            );
            break;
        }
        let line = std::str::from_utf8(&buf)
            .with_context(|| format!("non-UTF8 line in {}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: InboxEvent = serde_json::from_str(trimmed)
            .with_context(|| format!("corrupt JSONL line in {}", path.display()))?;
        if ev.offset > watermark {
            events.push(ev);
        }
    }
    Ok(events)
}

pub fn read_in_flight(state_dir: &Path) -> Result<Option<InFlightState>> {
    let path = in_flight_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let state: InFlightState = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    Ok(Some(state))
}

pub fn set_in_flight(
    state_dir: &Path,
    from_offset: u64,
    to_offset: u64,
    started_at_ms: u64,
) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let path = in_flight_path(state_dir);
    let tmp_path = state_dir.join("in_flight.json.tmp");
    let state = InFlightState {
        started_at_ms,
        from_offset,
        to_offset,
    };
    let payload = serde_json::to_string(&state)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(payload.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, &path)?;
    Ok(())
}

pub fn clear_or_advance_in_flight(state_dir: &Path, acked_offset: u64) -> Result<()> {
    let Some(mut state) = read_in_flight(state_dir)? else {
        return Ok(());
    };
    if acked_offset >= state.to_offset {
        let path = in_flight_path(state_dir);
        if path.exists() {
            fs::remove_file(&path)?;
        }
    } else if acked_offset >= state.from_offset {
        state.from_offset = acked_offset + 1;
        set_in_flight(
            state_dir,
            state.from_offset,
            state.to_offset,
            state.started_at_ms,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::DiscordUser;
    use tempfile::TempDir;

    fn msg(id: &str, content: &str) -> DiscordMessage {
        DiscordMessage {
            id: id.to_string(),
            channel_id: "c1".to_string(),
            guild_id: Some("g1".to_string()),
            author: DiscordUser {
                id: "u1".to_string(),
                username: Some("alice".to_string()),
                bot: false,
            },
            content: content.to_string(),
            timestamp: "2026-12-14T00:00:00Z".to_string(),
            mentions: vec![],
            mention_roles: vec![],
        }
    }

    #[test]
    fn append_persists_monotonic_offsets_across_reopen() {
        let dir = TempDir::new().unwrap();
        {
            let mut writer = InboxWriter::open(dir.path()).unwrap();
            let e1 = writer.append_message(&msg("m1", "one")).unwrap();
            let e2 = writer.append_message(&msg("m2", "two")).unwrap();
            assert_eq!(e1.offset, 1);
            assert_eq!(e2.offset, 2);
        }
        {
            let mut writer = InboxWriter::open(dir.path()).unwrap();
            let e3 = writer.append_message(&msg("m3", "three")).unwrap();
            assert_eq!(e3.offset, 3);
        }

        let unread = read_unread(dir.path(), 0).unwrap();
        assert_eq!(unread.len(), 3);
        assert_eq!(unread[2].content, "three");
    }

    #[test]
    fn watermark_only_advances_on_ack() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        writer.append_message(&msg("m1", "one")).unwrap();
        writer.append_message(&msg("m2", "two")).unwrap();

        assert_eq!(read_watermark(dir.path()).unwrap(), 0);
        // Reading unread does not advance watermark
        assert_eq!(read_unread(dir.path(), 0).unwrap().len(), 2);
        assert_eq!(read_watermark(dir.path()).unwrap(), 0);

        // Ack offset 1 leaves offset 2 unread
        write_watermark(dir.path(), 1).unwrap();
        assert_eq!(read_watermark(dir.path()).unwrap(), 1);
        let unread = read_unread(dir.path(), 1).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].offset, 2);

        // Ack offset 2 clears unread
        write_watermark(dir.path(), 2).unwrap();
        assert!(read_unread(dir.path(), 2).unwrap().is_empty());
    }

    #[test]
    fn ack_clamps_above_max_offset_and_allows_backward_redelivery() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        writer.append_message(&msg("m1", "one")).unwrap();
        writer.append_message(&msg("m2", "two")).unwrap();

        // F2 / B6 E1: ack 50 clamps to max_offset=2
        let res = ack_offset(dir.path(), 50).unwrap();
        assert_eq!(res.watermark, 2);
        assert_eq!(res.max_offset, 2);
        assert!(res.clamped);
        assert_eq!(read_watermark(dir.path()).unwrap(), 2);

        // Next appended message (offset 3) must surface as unread
        let e3 = writer.append_message(&msg("m3", "three")).unwrap();
        assert_eq!(e3.offset, 3);
        let unread = read_unread(dir.path(), read_watermark(dir.path()).unwrap()).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].offset, 3);

        // Backward ack (1 < 2) is kept as intentional redelivery tool
        let back = ack_offset(dir.path(), 1).unwrap();
        assert_eq!(back.watermark, 1);
        assert!(!back.clamped);
        let redeliver = read_unread(dir.path(), 1).unwrap();
        assert_eq!(redeliver.len(), 2);
        assert_eq!(redeliver[0].offset, 2);
        assert_eq!(redeliver[1].offset, 3);
    }

    #[test]
    fn torn_tail_recovery_truncates_incomplete_line_and_continues() {
        let dir = TempDir::new().unwrap();
        {
            let mut writer = InboxWriter::open(dir.path()).unwrap();
            writer.append_message(&msg("m1", "one")).unwrap();
        }
        // Append a torn line without trailing '\n' (simulating SIGKILL mid-write)
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(inbox_path(dir.path()))
                .unwrap();
            f.write_all(br#"{"offset":2,"timestamp":"2026-12-14"#)
                .unwrap();
        }

        // read_unread ignores the torn tail without erroring
        let unread_before = read_unread(dir.path(), 0).unwrap();
        assert_eq!(unread_before.len(), 1);
        assert_eq!(unread_before[0].offset, 1);

        // Reopening InboxWriter truncates the torn tail and assigns offset 2 cleanly
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        let e2 = writer.append_message(&msg("m2", "two")).unwrap();
        assert_eq!(e2.offset, 2);

        let unread_after = read_unread(dir.path(), 0).unwrap();
        assert_eq!(unread_after.len(), 2);
        assert_eq!(unread_after[1].content, "two");
    }

    #[test]
    fn burst_10k_mentions_stays_bounded_and_responsive() {
        let dir = TempDir::new().unwrap();
        let limits = InboxLimits {
            max_content_bytes: 512,
            max_inbox_bytes: 256 * 1024,
            max_inbox_events: 500,
        };
        let mut writer = InboxWriter::open_with_limits(dir.path(), limits).unwrap();
        let mut appended = 0usize;
        let mut dropped = 0usize;
        for i in 0..10_000 {
            let m = msg(&format!("m-{i}"), &"x".repeat(1000));
            match writer.append_message_bounded(&m).unwrap() {
                AppendOutcome::Appended(ev) => {
                    assert!(ev.content.len() <= 512);
                    appended += 1;
                }
                AppendOutcome::DroppedCap => dropped += 1,
                AppendOutcome::Duplicate => panic!("unexpected duplicate in capacity test"),
            }
        }
        assert!(appended > 0 && appended <= limits.max_inbox_events);
        assert_eq!(appended + dropped, 10_000);
        let meta = fs::metadata(inbox_path(dir.path())).unwrap();
        assert!(meta.len() <= limits.max_inbox_bytes);

        let bounded = read_unread_bounded(dir.path(), 0, 100).unwrap();
        assert_eq!(bounded.len(), 100);
    }

    #[test]
    fn in_flight_clears_when_acked_past_to_offset() {
        let dir = TempDir::new().unwrap();
        set_in_flight(dir.path(), 1, 3, 1000).unwrap();
        assert_eq!(
            read_in_flight(dir.path()).unwrap(),
            Some(InFlightState {
                started_at_ms: 1000,
                from_offset: 1,
                to_offset: 3,
            })
        );

        clear_or_advance_in_flight(dir.path(), 1).unwrap();
        assert_eq!(read_in_flight(dir.path()).unwrap().unwrap().from_offset, 2);

        clear_or_advance_in_flight(dir.path(), 3).unwrap();
        assert_eq!(read_in_flight(dir.path()).unwrap(), None);
    }

    #[test]
    fn compaction_executes_when_watermark_set_and_retains_only_unacked() {
        let dir = TempDir::new().unwrap();
        let limits = InboxLimits {
            max_content_bytes: 1024,
            max_inbox_bytes: 1024 * 1024,
            max_inbox_events: 3,
        };
        let mut writer = InboxWriter::open_with_limits(dir.path(), limits).unwrap();
        writer.append_message(&msg("m1", "one")).unwrap();
        writer.append_message(&msg("m2", "two")).unwrap();
        writer.append_message(&msg("m3", "three")).unwrap();
        let size_before = fs::metadata(inbox_path(dir.path())).unwrap().len();

        // Ack all 3 -> watermark = 3
        ack_offset(dir.path(), 3).unwrap();

        // Appending 4th message triggers compaction of acked 1..=3, retaining only offset 4
        let ev4 = match writer.append_message_bounded(&msg("m4", "four")).unwrap() {
            AppendOutcome::Appended(ev) => ev,
            AppendOutcome::DroppedCap => panic!("expected compaction to free space for offset 4"),
            AppendOutcome::Duplicate => panic!("unexpected duplicate for m4"),
        };
        assert_eq!(ev4.offset, 4);
        let size_after = fs::metadata(inbox_path(dir.path())).unwrap().len();
        assert!(size_after < size_before);

        let all = read_unread(dir.path(), 0).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].offset, 4);
    }

    #[test]
    fn compaction_to_empty_then_restart_preserves_monotonic_next_offset_above_watermark() {
        let dir = TempDir::new().unwrap();
        let limits = InboxLimits {
            max_content_bytes: 1024,
            max_inbox_bytes: 1024 * 1024,
            max_inbox_events: 3,
        };
        {
            let mut writer = InboxWriter::open_with_limits(dir.path(), limits).unwrap();
            writer.append_message(&msg("m1", "one")).unwrap();
            writer.append_message(&msg("m2", "two")).unwrap();
            ack_offset(dir.path(), 2).unwrap();
            // Compact inbox to empty (simulating all events acked + compacted)
            writer.enforce_cap_if_needed().unwrap();
            assert_eq!(fs::metadata(inbox_path(dir.path())).unwrap().len(), 0);
        }

        // Restart writer on empty inbox.jsonl with watermark=2 -> next_offset MUST be 3 (> 2)
        let mut writer2 = InboxWriter::open_with_limits(dir.path(), limits).unwrap();
        assert_eq!(writer2.next_offset(), 3);
        let ev3 = writer2.append_message(&msg("m3", "three")).unwrap();
        assert_eq!(ev3.offset, 3);

        let unread = read_unread(dir.path(), read_watermark(dir.path()).unwrap()).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].offset, 3);
        assert_eq!(unread[0].content, "three");
    }

    #[test]
    fn multibyte_utf8_content_truncates_on_char_boundary_with_marker() {
        let dir = TempDir::new().unwrap();
        let limits = InboxLimits {
            max_content_bytes: 24,
            max_inbox_bytes: 1024 * 1024,
            max_inbox_events: 100,
        };
        let mut writer = InboxWriter::open_with_limits(dir.path(), limits).unwrap();
        // 4-byte emojis + 3-byte CJK chars exceeding 24 bytes
        let multibyte = "🦀🔥🚀你好世界測試";
        let ev = writer.append_message(&msg("m-utf8", multibyte)).unwrap();
        assert!(ev.content.len() <= 24);
        assert!(ev.content.ends_with("...[truncated]"));
        assert!(std::str::from_utf8(ev.content.as_bytes()).is_ok());
    }

    #[test]
    fn seed_older_persisted_ids_never_evicts_newer_inbox_ids_at_512_cap() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        // Fill inbox with 512 newer IDs (m-new-0 .. m-new-511).
        for i in 0..MAX_RECENT_MESSAGE_IDS {
            let outcome = writer
                .append_message_bounded(&msg(&format!("m-new-{i}"), "hi"))
                .unwrap();
            assert!(matches!(outcome, AppendOutcome::Appended(_)));
        }
        // Reopen (loads 512 newer IDs from inbox.jsonl) and seed 512 older persisted IDs.
        let mut reopened = InboxWriter::open(dir.path()).unwrap();
        let older: Vec<String> = (0..MAX_RECENT_MESSAGE_IDS)
            .map(|i| format!("m-old-{i}"))
            .collect();
        reopened.seed_seen_message_ids(&older);

        // Every newer inbox ID must still be retained and deduped (none evicted by older IDs).
        for i in 0..MAX_RECENT_MESSAGE_IDS {
            assert_eq!(
                reopened
                    .append_message_bounded(&msg(&format!("m-new-{i}"), "hi"))
                    .unwrap(),
                AppendOutcome::Duplicate
            );
        }
        assert_eq!(reopened.recent_message_ids().len(), MAX_RECENT_MESSAGE_IDS);
    }

    #[test]
    fn compaction_waits_for_watermark_lock_and_preserves_rewound_events() {
        let dir = TempDir::new().unwrap();
        let state_dir = dir.path().to_path_buf();
        let limits = InboxLimits {
            max_content_bytes: 1024,
            max_inbox_bytes: 1024 * 1024,
            max_inbox_events: 4,
        };
        let mut writer = InboxWriter::open_with_limits(&state_dir, limits).unwrap();
        for i in 1..=4 {
            writer
                .append_message(&msg(&format!("m{i}"), &format!("msg {i}")))
                .unwrap();
        }
        ack_offset(&state_dir, 4).unwrap();

        // Hold WatermarkLock as an operator rewind in progress.
        let guard = crate::lock::WatermarkLock::acquire(&state_dir).unwrap();
        let handle = std::thread::spawn(move || {
            writer.enforce_cap_if_needed().unwrap();
        });

        // Give the compaction thread a moment to reach WatermarkLock::acquire;
        // because it must wait on the lock, all 4 events remain intact until we
        // finish rewinding and release the guard.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(read_unread(&state_dir, 0).unwrap().len(), 4);

        // Rewind watermark to 1 while holding WatermarkLock, then release.
        write_watermark(&state_dir, 1).unwrap();
        drop(guard);

        handle.join().unwrap();

        let remaining = read_unread(&state_dir, 1).unwrap();
        let offsets: Vec<u64> = remaining.into_iter().map(|e| e.offset).collect();
        assert_eq!(offsets, vec![2, 3, 4]);
    }

    #[test]
    fn append_reaction_records_kind_emoji_and_target_message() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        let reaction = DiscordReactionAdd {
            user_id: "owner-1".to_string(),
            channel_id: "chan-1".to_string(),
            message_id: "msg-77".to_string(),
            guild_id: Some("guild-1".to_string()),
            member: None,
            emoji: crate::filter::DiscordEmoji {
                id: None,
                name: Some("✅".to_string()),
            },
        };
        let AppendOutcome::Appended(ev) = writer.append_reaction_bounded(&reaction).unwrap() else {
            panic!("expected reaction to append");
        };
        assert_eq!(ev.kind.as_deref(), Some("reaction"));
        assert_eq!(ev.message_id, "msg-77");
        assert_eq!(ev.author_id, "owner-1");
        assert_eq!(ev.emoji_name.as_deref(), Some("✅"));
        assert_eq!(ev.emoji_id, None);
        assert_eq!(ev.content, "✅");

        let unread = read_unread(dir.path(), 0).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].kind.as_deref(), Some("reaction"));
        assert_eq!(unread[0].message_id, "msg-77");
    }
}
