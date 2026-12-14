use crate::filter::DiscordMessage;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const INBOX_FILE: &str = "inbox.jsonl";
pub const WATERMARK_FILE: &str = "watermark";
pub const IN_FLIGHT_FILE: &str = "in_flight.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxEvent {
    pub offset: u64,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub author_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,
    pub message_id: String,
    pub content: String,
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
    path: PathBuf,
    next_offset: u64,
}

impl InboxWriter {
    pub fn open(state_dir: &Path) -> Result<Self> {
        ensure_state_dir(state_dir)?;
        let path = inbox_path(state_dir);
        let max_offset = scan_max_offset(&path)?;
        Ok(Self {
            path,
            next_offset: max_offset + 1,
        })
    }

    pub fn next_offset(&self) -> u64 {
        self.next_offset
    }

    pub fn append_message(&mut self, msg: &DiscordMessage) -> Result<InboxEvent> {
        let timestamp = if msg.timestamp.is_empty() {
            chrono::Utc::now().to_rfc3339()
        } else {
            msg.timestamp.clone()
        };
        let event = InboxEvent {
            offset: self.next_offset,
            timestamp,
            guild_id: msg.guild_id.clone(),
            channel_id: msg.channel_id.clone(),
            author_id: msg.author.id.clone(),
            author_username: msg.author.username.clone(),
            message_id: msg.id.clone(),
            content: msg.content.clone(),
        };
        self.append_event_raw(&event)?;
        self.next_offset += 1;
        Ok(event)
    }

    fn append_event_raw(&self, event: &InboxEvent) -> Result<()> {
        let mut line = serde_json::to_string(event)?;
        line.push('\n');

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
        Ok(())
    }
}

fn scan_max_offset(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut max_offset = 0u64;
    for line in reader.lines() {
        let line = line?;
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

/// Atomically persist the acked watermark. ONLY `oab-client ack` calls this.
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
    let path = inbox_path(state_dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file =
        fs::File::open(&path).with_context(|| format!("failed to open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines() {
        let line = line?;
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
}
