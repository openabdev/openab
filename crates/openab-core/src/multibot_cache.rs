//! Persistent disk cache for multibot thread detection.
//!
//! Once a thread is identified as multi-bot (irreversible), it is stored in
//! `~/.openab/cache/threads.json` so the detection survives restarts and
//! in-memory TTL expiry.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

const SLACK_MULTIBOT_CLEANUP_MARKER: &str = ".slack_thread_key_v2_cleaned";

/// Returns true when `key` is a legacy unscoped Slack thread timestamp
/// (`<digits>.<digits>`), which lacks `channel_id`.
/// Channel-scoped Slack keys (`<channel_id>:<thread_ts>`) and Discord numeric
/// channel IDs (no `.`) return false and are preserved.
fn is_legacy_bare_slack_ts(key: &str) -> bool {
    if key.contains(':') {
        return false;
    }
    let Some((secs, micros)) = key.split_once('.') else {
        return false;
    };
    !secs.is_empty()
        && !micros.is_empty()
        && secs.bytes().all(|b| b.is_ascii_digit())
        && micros.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    detected_at: DateTime<Utc>,
}

/// Shared multibot thread cache with file persistence.
#[derive(Clone)]
pub struct MultibotCache {
    threads: Arc<Mutex<HashMap<String, Entry>>>,
    path: PathBuf,
}

impl MultibotCache {
    /// Load or create the cache from `~/.openab/cache/threads.json`.
    ///
    /// Performs a one-time, one-way upgrade cleanup of legacy bare `<thread_ts>`
    /// Slack entries (`.slack_thread_key_v2_cleaned` marker). Note: if a host
    /// downgrades to an older binary that writes bare `<thread_ts>` keys and
    /// later re-upgrades, remove the marker file so cleanup re-runs.
    pub fn load(path: PathBuf) -> Self {
        let mut threads: HashMap<String, Entry> = match std::fs::read_to_string(&path) {
            Ok(data) => serde_json::from_str(&data).unwrap_or_else(|e| {
                warn!(error = %e, "failed to parse threads.json, starting empty");
                HashMap::new()
            }),
            Err(_) => HashMap::new(),
        };
        cleanup_legacy_slack_entries(&path, &mut threads);
        info!(count = threads.len(), path = %path.display(), "loaded multibot cache");
        Self {
            threads: Arc::new(Mutex::new(threads)),
            path,
        }
    }

    /// Check if a thread is known to be multi-bot.
    pub fn is_multibot(&self, thread_id: &str) -> bool {
        self.threads.lock().unwrap().contains_key(thread_id)
    }

    /// Mark a thread as multi-bot and persist to disk (non-blocking).
    pub async fn mark_multibot(&self, thread_id: &str) {
        let snapshot = {
            let mut threads = self.threads.lock().unwrap();
            if threads.contains_key(thread_id) {
                return;
            }
            threads.insert(
                thread_id.to_string(),
                Entry {
                    detected_at: Utc::now(),
                },
            );
            threads.clone()
        };
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || persist(&path, &snapshot)).await.ok();
    }
}

fn cleanup_legacy_slack_entries(path: &PathBuf, threads: &mut HashMap<String, Entry>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if parent.as_os_str().is_empty() || path == std::path::Path::new("/dev/null") {
        return;
    }
    let marker_path = parent.join(SLACK_MULTIBOT_CLEANUP_MARKER);
    if marker_path.is_file() {
        return;
    }

    let dropped: Vec<String> = threads
        .keys()
        .filter(|k| is_legacy_bare_slack_ts(k))
        .cloned()
        .collect();
    for k in &dropped {
        threads.remove(k);
    }

    if !dropped.is_empty() && !persist_atomic(path, threads) {
        warn!(
            path = %path.display(),
            "failed to persist cleaned threads.json; skipping marker so cleanup retries on next load"
        );
        return;
    }
    if !dropped.is_empty() {
        info!(count = dropped.len(), "dropped legacy bare-ts Slack entries from multibot cache");
    }

    if let Err(e) = std::fs::create_dir_all(parent) {
        warn!(error = %e, "failed to create cache directory for cleanup marker");
        return;
    }
    let marker_tmp = parent.join(format!("{SLACK_MULTIBOT_CLEANUP_MARKER}.tmp"));
    if let Err(e) = std::fs::write(&marker_tmp, b"1\n").and_then(|_| std::fs::rename(&marker_tmp, &marker_path)) {
        warn!(path = %marker_path.display(), error = %e, "failed to write multibot cleanup marker");
    }
}

fn persist_atomic(path: &PathBuf, threads: &HashMap<String, Entry>) -> bool {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!(error = %e, "failed to create cache directory");
            return false;
        }
    }
    match serde_json::to_string_pretty(threads) {
        Ok(data) => {
            let tmp = path.with_extension("json.tmp");
            if let Err(e) = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path)) {
                warn!(error = %e, "failed to persist threads.json");
                return false;
            }
            true
        }
        Err(e) => {
            warn!(error = %e, "failed to serialize multibot cache");
            false
        }
    }
}

fn persist(path: &PathBuf, threads: &HashMap<String, Entry>) {
    let _ = persist_atomic(path, threads);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_cleans_legacy_bare_ts_and_preserves_scoped_and_discord_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("threads.json");
        let now = Utc::now();
        let seeded = HashMap::from([
            ("1700000000.123456".to_string(), Entry { detected_at: now }),
            ("C123:1700000000.123456".to_string(), Entry { detected_at: now }),
            ("9876543210".to_string(), Entry { detected_at: now }),
        ]);
        std::fs::write(&path, serde_json::to_string_pretty(&seeded).unwrap()).unwrap();

        let cache = MultibotCache::load(path.clone());
        assert!(!cache.is_multibot("1700000000.123456"));
        assert!(cache.is_multibot("C123:1700000000.123456"));
        assert!(cache.is_multibot("9876543210"));
        assert!(dir.path().join(SLACK_MULTIBOT_CLEANUP_MARKER).is_file());
    }
}
