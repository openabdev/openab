//! Daemon-supervision tick for `oab-client hook-check` (#1725 / #1726).

use crate::client_config::{assemble_daemon_args, load_client_config};
use crate::gateway::read_daemon_status;
use crate::hook::{evaluate_hook_at, HookDecision};
use crate::inbox::{ensure_state_dir, now_ms};
use crate::lock::{daemon_lock_path, probe_lock_info, DAEMON_LOCK_FILE};
use crate::process::{is_pid_alive_with_start_time, process_start_time};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const SUPERVISOR_STATUS_FILE: &str = "supervisor_status.json";
pub const SPAWN_RING_LOG_FILE: &str = "daemon_spawn_log.jsonl";
pub const BREAKER_STATE_FILE: &str = "supervision_breaker.json";
pub const HOOK_CHECK_LOCK_FILE: &str = "hook_check.lock";
pub const SUPERVISOR_LOCK_FILE: &str = "supervisor-daemon.lock";

pub const WINDOW_SECS: u64 = 600;
pub const SUPERVISOR_HEARTBEAT_MAX_AGE_SECS: u64 = 30;
pub const MAX_RELAUNCHES_PER_WINDOW: usize = 3;
pub const CHURN_MIN_DISTINCT_PIDS: usize = 3;
pub const CHURN_MEDIAN_LIFETIME_MAX_SECS: u64 = 60;
pub const CHURN_MAX_NON_READY_SECS: u64 = 300;
pub const SPAWN_RING_MAX_ENTRIES: usize = 128;

const MAX_SUPERVISION_FILE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisionVerdict {
    Healthy,
    Supervised,
    Repaired,
    RepairFailed,
    BreakerOpen,
    EscalatedChurn,
}

impl SupervisionVerdict {
    pub fn exit_code(self) -> i32 {
        match self {
            SupervisionVerdict::Healthy | SupervisionVerdict::Supervised => 0,
            SupervisionVerdict::Repaired => 1,
            SupervisionVerdict::RepairFailed => 2,
            SupervisionVerdict::BreakerOpen => 3,
            SupervisionVerdict::EscalatedChurn => 4,
        }
    }

    /// Severity rank per D1:
    /// `breaker_open` / `escalated_churn` > `repair_failed` > `repaired` > `healthy` / `supervised`.
    pub fn severity(self) -> u8 {
        match self {
            SupervisionVerdict::Healthy | SupervisionVerdict::Supervised => 0,
            SupervisionVerdict::Repaired => 1,
            SupervisionVerdict::RepairFailed => 2,
            SupervisionVerdict::BreakerOpen | SupervisionVerdict::EscalatedChurn => 3,
        }
    }

    pub fn max_by_severity(self, other: Self) -> Self {
        if other.severity() > self.severity() {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorStatus {
    pub ready: bool,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_time: Option<u64>,
    pub heartbeat_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnLogEntry {
    pub pid: u32,
    pub start_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_ts: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakerState {
    #[serde(default)]
    pub attempts: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_breaker_escalation_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_churn_escalation_ts: Option<u64>,
}

impl BreakerState {
    pub fn prune(&mut self, now_secs: u64) {
        self.attempts
            .retain(|&ts| now_secs.saturating_sub(ts) < WINDOW_SECS);
        if self
            .last_breaker_escalation_ts
            .is_some_and(|ts| now_secs.saturating_sub(ts) >= WINDOW_SECS)
        {
            self.last_breaker_escalation_ts = None;
        }
        if self
            .last_churn_escalation_ts
            .is_some_and(|ts| now_secs.saturating_sub(ts) >= WINDOW_SECS)
        {
            self.last_churn_escalation_ts = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionDetail {
    pub verdict: SupervisionVerdict,
    pub daemon_healthy: bool,
    pub supervisor_alive: bool,
    pub breaker_open: bool,
    pub attempts_in_window: usize,
    pub churn_detected: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedHookVerdict {
    pub verdict: SupervisionVerdict,
    pub exit_code: i32,
    pub escalate: bool,
    pub supervision: SupervisionDetail,
    pub wake: HookDecision,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub concurrent_tick: bool,
}

pub fn supervisor_status_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SUPERVISOR_STATUS_FILE)
}

pub fn spawn_ring_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SPAWN_RING_LOG_FILE)
}

pub fn breaker_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(BREAKER_STATE_FILE)
}

fn write_json_0600_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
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
    f.write_all(b"\n")?;
    f.sync_all()?;
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

pub fn write_supervisor_status(state_dir: &Path, status: &SupervisorStatus) -> Result<()> {
    ensure_state_dir(state_dir)?;
    write_json_0600_atomic(&supervisor_status_path(state_dir), status)
}

pub fn read_supervisor_status(state_dir: &Path) -> Option<SupervisorStatus> {
    let path = supervisor_status_path(state_dir);
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > MAX_SUPERVISION_FILE_BYTES {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn read_breaker_state(state_dir: &Path) -> BreakerState {
    let path = breaker_state_path(state_dir);
    let Ok(meta) = std::fs::metadata(&path) else {
        return BreakerState::default();
    };
    if meta.len() > MAX_SUPERVISION_FILE_BYTES {
        return BreakerState::default();
    }
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return BreakerState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn write_breaker_state(state_dir: &Path, state: &BreakerState) -> Result<()> {
    ensure_state_dir(state_dir)?;
    write_json_0600_atomic(&breaker_state_path(state_dir), state)
}

pub fn read_spawn_ring_log(state_dir: &Path) -> Vec<SpawnLogEntry> {
    let path = spawn_ring_log_path(state_dir);
    let Ok(file) = File::open(&path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<SpawnLogEntry>(trimmed) {
            entries.push(entry);
        }
    }
    entries
}

pub fn write_spawn_ring_log(state_dir: &Path, entries: &[SpawnLogEntry]) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let path = spawn_ring_log_path(state_dir);
    let tmp_path = path.with_extension(format!("jsonl.tmp.{}", std::process::id()));
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)
        .with_context(|| format!("failed to open temp file {}", tmp_path.display()))?;
    let start = entries.len().saturating_sub(SPAWN_RING_MAX_ENTRIES);
    for entry in &entries[start..] {
        let line = serde_json::to_string(entry)?;
        writeln!(f, "{line}")?;
    }
    f.sync_all()?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

/// Daemon is healthy iff `daemon_status.json` has `status == "ready"`,
/// its pid is alive with matching process start time, and if `daemon.lock`
/// exists on disk, it is currently held.
pub fn is_daemon_healthy(state_dir: &Path) -> bool {
    let Some(st) = read_daemon_status(state_dir) else {
        return false;
    };
    if st.status != "ready" {
        return false;
    }
    if !is_pid_alive_with_start_time(st.pid, st.pid_start_time) {
        return false;
    }
    if daemon_lock_path(state_dir).exists() {
        match probe_lock_info(state_dir, DAEMON_LOCK_FILE) {
            Ok(Some(_)) => {}
            _ => return false,
        }
    }
    true
}

/// Supervisor is alive iff `supervisor_status.json` has `ready == true`,
/// fresh heartbeat (<= 30 s), pid alive, and matching process start time.
pub fn is_supervisor_alive(state_dir: &Path, now_secs: u64) -> bool {
    let Some(sup) = read_supervisor_status(state_dir) else {
        return false;
    };
    if !sup.ready {
        return false;
    }
    if now_secs.saturating_sub(sup.heartbeat_ts) > SUPERVISOR_HEARTBEAT_MAX_AGE_SECS {
        return false;
    }
    is_pid_alive_with_start_time(sup.pid, sup.pid_start_time)
}

/// Detect daemon churn within the rolling 600 s window:
/// >= 3 distinct daemon pids AND (median lifetime < 60 s OR non-ready time > 300 s).
pub fn detect_churn(entries: &[SpawnLogEntry], now_secs: u64) -> bool {
    let window_start = now_secs.saturating_sub(WINDOW_SECS);
    let mut pids = BTreeSet::new();
    let mut lifetimes = Vec::new();
    let mut intervals: Vec<(u64, u64)> = Vec::new();

    for e in entries {
        if e.start_ts > now_secs {
            continue;
        }
        if let Some(exit) = e.exit_ts {
            if exit < window_start {
                continue;
            }
        }
        pids.insert(e.pid);
        let end_ts = e.exit_ts.unwrap_or(now_secs);
        lifetimes.push(end_ts.saturating_sub(e.start_ts));
        let clamped_start = e.start_ts.max(window_start);
        let clamped_end = end_ts.min(now_secs);
        if clamped_end > clamped_start {
            intervals.push((clamped_start, clamped_end));
        }
    }

    if pids.len() < CHURN_MIN_DISTINCT_PIDS {
        return false;
    }

    lifetimes.sort_unstable();
    let median_lifetime = if lifetimes.len() % 2 == 1 {
        lifetimes[lifetimes.len() / 2]
    } else {
        let mid = lifetimes.len() / 2;
        (lifetimes[mid - 1] + lifetimes[mid]) / 2
    };

    if median_lifetime < CHURN_MEDIAN_LIFETIME_MAX_SECS {
        return true;
    }

    // Merge overlapping uptime intervals to compute total covered uptime in the window.
    intervals.sort_unstable();
    let mut uptime_secs: u64 = 0;
    let mut cur: Option<(u64, u64)> = None;
    for (s, e) in intervals {
        match cur {
            None => cur = Some((s, e)),
            Some((cs, ce)) => {
                if s <= ce {
                    cur = Some((cs, ce.max(e)));
                } else {
                    uptime_secs += ce - cs;
                    cur = Some((s, e));
                }
            }
        }
    }
    if let Some((cs, ce)) = cur {
        uptime_secs += ce - cs;
    }

    let non_ready_secs = WINDOW_SECS.saturating_sub(uptime_secs);
    non_ready_secs > CHURN_MAX_NON_READY_SECS
}

struct TickLockGuard {
    _file: File,
}

impl TickLockGuard {
    fn try_acquire(state_dir: &Path) -> Result<Option<Self>> {
        ensure_state_dir(state_dir)?;
        let path = state_dir.join(HOOK_CHECK_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("failed to open tick lock {}", path.display()))?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Some(Self { _file: file }));
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::WouldBlock => return Ok(None),
                ErrorKind::Interrupted => continue,
                _ => {
                    return Err(err).with_context(|| format!("flock failed on {}", path.display()))
                }
            }
        }
    }
}

fn is_tick_lock_held_readonly(state_dir: &Path) -> bool {
    let path = state_dir.join(HOOK_CHECK_LOCK_FILE);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        std::io::Error::last_os_error().kind() == ErrorKind::WouldBlock
    }
}

/// Spawn `oab-client supervise-daemon --state-dir <state_dir>` detached in its
/// own session (`setsid`) with stdio redirected to `/dev/null`.
pub fn spawn_supervisor_detached(state_dir: &Path) -> Result<()> {
    let cfg = load_client_config(state_dir)?;
    // Validate config-assembled daemon args before spawning (fail closed on corrupt config).
    let _ = assemble_daemon_args(state_dir, &cfg)?;

    let exe = std::env::current_exe().context("failed to resolve current_exe")?;
    let mut cmd = Command::new(exe);
    cmd.args([
        "supervise-daemon",
        "--state-dir",
        &state_dir.to_string_lossy(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    // Start a new session so the supervisor is detached from any controlling tty.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn()
        .context("failed to spawn detached supervise-daemon")?;
    Ok(())
}

pub fn evaluate_combined_hook(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
) -> Result<CombinedHookVerdict> {
    let current_ms = now_ms();
    evaluate_combined_hook_with_launcher(
        state_dir,
        grace_secs,
        dry_run,
        repair_wait_ms,
        current_ms,
        spawn_supervisor_detached,
    )
}

pub fn evaluate_combined_hook_with_launcher<F>(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
    current_ms: u64,
    launcher: F,
) -> Result<CombinedHookVerdict>
where
    F: FnOnce(&Path) -> Result<()>,
{
    let now_secs = current_ms / 1000;

    // Scope 6: non-blocking tick lock. Dry-run never mutates state (including creating lock files).
    let (_tick_guard, concurrent_tick) = if dry_run {
        (None, is_tick_lock_held_readonly(state_dir))
    } else {
        match TickLockGuard::try_acquire(state_dir)? {
            Some(guard) => (Some(guard), false),
            None => (None, true),
        }
    };

    let read_only = dry_run || concurrent_tick;

    // Phase 1: Wake-chain check (always runs, never masked).
    let wake = evaluate_hook_at(state_dir, grace_secs, current_ms)?;

    // Phase 2: Daemon-supervision pass.
    let daemon_healthy = is_daemon_healthy(state_dir);
    let supervisor_alive = is_supervisor_alive(state_dir, now_secs);
    let spawn_entries = read_spawn_ring_log(state_dir);
    let churn_detected = supervisor_alive && detect_churn(&spawn_entries, now_secs);

    let mut breaker = read_breaker_state(state_dir);
    breaker.prune(now_secs);
    let attempts_in_window = breaker.attempts.len();
    let breaker_open = attempts_in_window >= MAX_RELAUNCHES_PER_WINDOW;

    let mut escalate = false;
    let (verdict, reason) = if supervisor_alive {
        if churn_detected {
            if breaker.last_churn_escalation_ts.is_none() {
                escalate = true;
                if !read_only {
                    breaker.last_churn_escalation_ts = Some(now_secs);
                    write_breaker_state(state_dir, &breaker)?;
                }
            }
            (
                SupervisionVerdict::EscalatedChurn,
                "daemon_churn_detected".to_string(),
            )
        } else if daemon_healthy {
            // AC2: daemon ready -> healthy takes precedence over supervised.
            (SupervisionVerdict::Healthy, "daemon_ready".to_string())
        } else {
            // AC2: supervisor verified alive and daemon not ready -> hands off.
            (
                SupervisionVerdict::Supervised,
                "supervisor_alive_daemon_not_ready".to_string(),
            )
        }
    } else if daemon_healthy {
        // AC1: daemon ready + pid alive + start-time match -> healthy, zero state writes.
        (SupervisionVerdict::Healthy, "daemon_ready".to_string())
    } else if breaker_open {
        // AC5: 4th would-be relaunch inside window -> breaker_open, escalate once per window.
        if breaker.last_breaker_escalation_ts.is_none() {
            escalate = true;
            if !read_only {
                breaker.last_breaker_escalation_ts = Some(now_secs);
                write_breaker_state(state_dir, &breaker)?;
            }
        }
        (SupervisionVerdict::BreakerOpen, "breaker_open".to_string())
    } else if read_only {
        let reason = if concurrent_tick {
            "concurrent_tick_read_only"
        } else {
            "dry_run_relaunch_skipped"
        };
        (SupervisionVerdict::RepairFailed, reason.to_string())
    } else {
        // Scope 3: record attempt BEFORE launching.
        breaker.attempts.push(now_secs);
        breaker.prune(now_secs);
        write_breaker_state(state_dir, &breaker)?;

        match launcher(state_dir) {
            Ok(()) => {
                let deadline = Instant::now() + Duration::from_millis(repair_wait_ms);
                let mut became_healthy = is_daemon_healthy(state_dir);
                while !became_healthy && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                    became_healthy = is_daemon_healthy(state_dir);
                }
                if became_healthy {
                    (
                        SupervisionVerdict::Repaired,
                        "supervisor_relaunched_daemon_ready".to_string(),
                    )
                } else {
                    (
                        SupervisionVerdict::RepairFailed,
                        "supervisor_relaunched_daemon_not_ready".to_string(),
                    )
                }
            }
            Err(err) => (
                SupervisionVerdict::RepairFailed,
                format!("relaunch_failed: {err:#}"),
            ),
        }
    };

    let attempts_after = breaker.attempts.len();
    let exit_code = verdict.exit_code();

    let final_daemon_healthy = daemon_healthy || verdict == SupervisionVerdict::Repaired;
    Ok(CombinedHookVerdict {
        verdict,
        exit_code,
        escalate,
        supervision: SupervisionDetail {
            verdict,
            daemon_healthy: final_daemon_healthy,
            supervisor_alive,
            breaker_open: attempts_after >= MAX_RELAUNCHES_PER_WINDOW,
            attempts_in_window: attempts_after,
            churn_detected,
            reason,
        },
        wake,
        dry_run,
        concurrent_tick,
    })
}

/// In-VM supervisor loop for `oab-client daemon`, launched detached by `hook-check`.
pub fn run_supervise_daemon(state_dir: &Path) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let lock_path = state_dir.join(SUPERVISOR_LOCK_FILE);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("failed to open supervisor lock {}", lock_path.display()))?;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            return Ok(());
        }
        return Err(err).with_context(|| format!("flock failed on {}", lock_path.display()));
    }

    let cfg = load_client_config(state_dir)?;
    let daemon_args = assemble_daemon_args(state_dir, &cfg)?;
    let exe = std::env::current_exe().context("failed to resolve current_exe")?;

    let sup_pid = std::process::id();
    let sup_start_time = process_start_time(sup_pid);
    write_supervisor_status(
        state_dir,
        &SupervisorStatus {
            ready: true,
            pid: sup_pid,
            pid_start_time: sup_start_time,
            heartbeat_ts: now_ms() / 1000,
        },
    )?;

    loop {
        let start_ts = now_ms() / 1000;
        let mut child = Command::new(&exe)
            .args(&daemon_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to spawn oab-client daemon")?;

        let child_pid = child.id();
        let mut entries = read_spawn_ring_log(state_dir);
        entries.push(SpawnLogEntry {
            pid: child_pid,
            start_ts,
            exit_ts: None,
        });
        let _ = write_spawn_ring_log(state_dir, &entries);

        loop {
            let _ = write_supervisor_status(
                state_dir,
                &SupervisorStatus {
                    ready: true,
                    pid: sup_pid,
                    pid_start_time: sup_start_time,
                    heartbeat_ts: now_ms() / 1000,
                },
            );
            match child.try_wait()? {
                Some(_) => break,
                None => std::thread::sleep(Duration::from_secs(5)),
            }
        }

        let exit_ts = now_ms() / 1000;
        let mut entries = read_spawn_ring_log(state_dir);
        if let Some(last) = entries
            .iter_mut()
            .rev()
            .find(|e| e.pid == child_pid && e.exit_ts.is_none())
        {
            last.exit_ts = Some(exit_ts);
        }
        let _ = write_spawn_ring_log(state_dir, &entries);
        std::thread::sleep(Duration::from_secs(5));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{DiscordMessage, DiscordUser};
    use crate::gateway::{write_daemon_status, DaemonStatus};
    use crate::inbox::InboxWriter;
    use crate::lock::WaiterLock;
    use std::cell::Cell;
    use tempfile::TempDir;

    fn write_ready_daemon(dir: &Path, pid: u32, start_time: Option<u64>) {
        write_daemon_status(
            dir,
            &DaemonStatus {
                status: "ready".to_string(),
                pid,
                pid_start_time: start_time,
                session_id: Some("sess-1".to_string()),
                auth_mode: Some("identify".to_string()),
                ready_at: Some("2026-12-18T00:00:00Z".to_string()),
                updated_at: "2026-12-18T00:00:00Z".to_string(),
            },
        )
        .unwrap();
    }

    fn write_live_supervisor(dir: &Path, ready: bool, heartbeat_ts: u64, start_time: Option<u64>) {
        write_supervisor_status(
            dir,
            &SupervisorStatus {
                ready,
                pid: std::process::id(),
                pid_start_time: start_time,
                heartbeat_ts,
            },
        )
        .unwrap();
    }

    fn sample_msg(id: &str) -> DiscordMessage {
        DiscordMessage {
            id: id.to_string(),
            channel_id: "c1".to_string(),
            guild_id: Some("g1".to_string()),
            author: DiscordUser {
                id: "u1".to_string(),
                username: None,
                bot: false,
            },
            content: "ping".to_string(),
            timestamp: "2026-12-18T00:00:00Z".to_string(),
            mentions: vec![],
            mention_roles: vec![],
        }
    }

    #[test]
    fn ac1_daemon_ready_with_matching_start_time_is_healthy_zero_writes() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_ready_daemon(dir.path(), pid, start);
        let _waiter = WaiterLock::acquire(dir.path()).unwrap();

        let launched = Cell::new(false);
        let res = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            |_| {
                launched.set(true);
                Ok(())
            },
        )
        .unwrap();

        assert!(!launched.get());
        assert_eq!(res.verdict, SupervisionVerdict::Healthy);
        assert_eq!(res.exit_code, 0);
        assert!(!res.escalate);
        assert!(!breaker_state_path(dir.path()).exists());
    }

    #[test]
    fn ac2_verified_supervisor_hands_off_and_daemon_ready_takes_precedence() {
        let dir = TempDir::new().unwrap();
        let now_secs = 1_700_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_live_supervisor(dir.path(), true, now_secs - 10, start);

        // Daemon not ready -> supervised (exit 0), no launch, no breaker write
        let launched = Cell::new(false);
        let res = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            now_secs * 1000,
            |_| {
                launched.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!launched.get());
        assert_eq!(res.verdict, SupervisionVerdict::Supervised);
        assert_eq!(res.exit_code, 0);
        assert!(!res.escalate);
        assert!(res.supervision.supervisor_alive);
        assert!(!breaker_state_path(dir.path()).exists());

        // Daemon ready under live supervisor -> healthy takes precedence
        write_ready_daemon(dir.path(), pid, start);
        let res_ready = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            now_secs * 1000,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(res_ready.verdict, SupervisionVerdict::Healthy);
        assert_eq!(res_ready.exit_code, 0);

        // Stale heartbeat (> 30s) or ready=false is NOT supervisor_alive
        write_live_supervisor(dir.path(), true, now_secs - 31, start);
        assert!(!is_supervisor_alive(dir.path(), now_secs));
        write_live_supervisor(dir.path(), false, now_secs, start);
        assert!(!is_supervisor_alive(dir.path(), now_secs));
    }

    #[test]
    fn ac3_churn_detection_uptime_weighted_and_escalates_once_per_window() {
        let dir = TempDir::new().unwrap();
        let now_secs = 1_700_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_live_supervisor(dir.path(), true, now_secs, start);

        // 3 distinct pids in 600s, short-lived (10s, 15s, 20s) -> churn!
        write_spawn_ring_log(
            dir.path(),
            &[
                SpawnLogEntry {
                    pid: 101,
                    start_ts: now_secs - 200,
                    exit_ts: Some(now_secs - 190),
                },
                SpawnLogEntry {
                    pid: 102,
                    start_ts: now_secs - 150,
                    exit_ts: Some(now_secs - 135),
                },
                SpawnLogEntry {
                    pid: 103,
                    start_ts: now_secs - 20,
                    exit_ts: None,
                },
            ],
        )
        .unwrap();

        let launched = Cell::new(false);
        let first = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            now_secs * 1000,
            |_| {
                launched.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!launched.get());
        assert_eq!(first.verdict, SupervisionVerdict::EscalatedChurn);
        assert_eq!(first.exit_code, 4);
        assert!(first.escalate);

        // Second tick in same window -> escalated_churn with escalate=false
        let second = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            (now_secs + 10) * 1000,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(second.verdict, SupervisionVerdict::EscalatedChurn);
        assert_eq!(second.exit_code, 4);
        assert!(!second.escalate);

        // Single fall + stable recovery (or long-lived incarnations covering >300s) stays silent
        let stable = vec![
            SpawnLogEntry {
                pid: 201,
                start_ts: now_secs - 580,
                exit_ts: Some(now_secs - 200),
            },
            SpawnLogEntry {
                pid: 202,
                start_ts: now_secs - 195,
                exit_ts: Some(now_secs - 95),
            },
            SpawnLogEntry {
                pid: 203,
                start_ts: now_secs - 90,
                exit_ts: None,
            },
        ];
        assert!(!detect_churn(&stable, now_secs));

        // 3 pids with median >= 60s BUT majority non-ready (>300s down) -> churn!
        let majority_down = vec![
            SpawnLogEntry {
                pid: 301,
                start_ts: now_secs - 580,
                exit_ts: Some(now_secs - 510), // 70s
            },
            SpawnLogEntry {
                pid: 302,
                start_ts: now_secs - 300,
                exit_ts: Some(now_secs - 230), // 70s
            },
            SpawnLogEntry {
                pid: 303,
                start_ts: now_secs - 80,
                exit_ts: None, // 80s -> total uptime 220s, non-ready 380s > 300s
            },
        ];
        assert!(detect_churn(&majority_down, now_secs));
    }

    #[test]
    fn ac4_ac5_ac6_ac8_relaunch_breaker_open_window_expiry_and_pruning() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);

        // Attempt 1: launcher brings daemon READY -> Repaired (exit 1)
        let res1 =
            evaluate_combined_hook_with_launcher(dir.path(), 120, false, 0, t0 * 1000, |d| {
                write_ready_daemon(d, pid, start);
                Ok(())
            })
            .unwrap();
        assert_eq!(res1.verdict, SupervisionVerdict::Repaired);
        assert_eq!(res1.exit_code, 1);
        assert!(!res1.escalate);
        assert_eq!(res1.supervision.attempts_in_window, 1);

        // Daemon dies again; Attempts 2 & 3 fail to bring daemon READY -> RepairFailed (exit 2)
        std::fs::remove_file(crate::gateway::daemon_status_path(dir.path())).unwrap();
        let res2 = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            (t0 + 10) * 1000,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(res2.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res2.exit_code, 2);
        assert_eq!(res2.supervision.attempts_in_window, 2);

        let res3 = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            (t0 + 20) * 1000,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(res3.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res3.exit_code, 2);
        assert_eq!(res3.supervision.attempts_in_window, 3);

        // AC5: 4th would-be relaunch inside 600s -> BreakerOpen (exit 3), no launch, escalate=true once
        let launched4 = Cell::new(false);
        let res4 = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            (t0 + 30) * 1000,
            |_| {
                launched4.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!launched4.get());
        assert_eq!(res4.verdict, SupervisionVerdict::BreakerOpen);
        assert_eq!(res4.exit_code, 3);
        assert!(res4.escalate);

        // Later tick in same window -> BreakerOpen with escalate=false
        let res5 = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            (t0 + 40) * 1000,
            |_| {
                launched4.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!launched4.get());
        assert_eq!(res5.verdict, SupervisionVerdict::BreakerOpen);
        assert_eq!(res5.exit_code, 3);
        assert!(!res5.escalate);

        // AC6 + AC8: After 600s window expires, old attempts are pruned and relaunch resumes
        let res6 = evaluate_combined_hook_with_launcher(
            dir.path(),
            120,
            false,
            0,
            (t0 + 601) * 1000,
            |d| {
                write_ready_daemon(d, pid, start);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(res6.verdict, SupervisionVerdict::Repaired);
        assert_eq!(res6.exit_code, 1);
        assert_eq!(res6.supervision.attempts_in_window, 3); // t0+10, t0+20, t0+601 (t0 pruned!)
    }

    #[test]
    fn ac7_dry_run_preserves_state_byte_identical_and_matches_shape() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;

        // Pre-populate breaker with 3 attempts so we test AC5 dry-run
        write_breaker_state(
            dir.path(),
            &BreakerState {
                attempts: vec![t0 - 30, t0 - 20, t0 - 10],
                last_breaker_escalation_ts: None,
                last_churn_escalation_ts: None,
            },
        )
        .unwrap();
        let before = std::fs::read(breaker_state_path(dir.path())).unwrap();

        let launched = Cell::new(false);
        let dry = evaluate_combined_hook_with_launcher(dir.path(), 120, true, 0, t0 * 1000, |_| {
            launched.set(true);
            Ok(())
        })
        .unwrap();
        assert!(!launched.get());
        assert_eq!(dry.verdict, SupervisionVerdict::BreakerOpen);
        assert_eq!(dry.exit_code, 3);
        assert!(dry.escalate);
        assert!(dry.dry_run);
        assert!(!dir.path().join(HOOK_CHECK_LOCK_FILE).exists());
        let after = std::fs::read(breaker_state_path(dir.path())).unwrap();
        assert_eq!(before, after, "dry-run must leave state byte-identical");
    }

    #[test]
    fn ac9_concurrent_tick_is_readonly_and_start_time_mismatch_is_not_alive() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let pid = std::process::id();
        let actual_start = process_start_time(pid).unwrap();

        // Status file with live PID but mismatched start time -> NOT alive
        write_ready_daemon(dir.path(), pid, Some(actual_start.wrapping_add(42)));
        assert!(!is_daemon_healthy(dir.path()));

        // Hold tick lock -> concurrent tick must be read-only with concurrent_tick=true
        let _guard = TickLockGuard::try_acquire(dir.path()).unwrap().unwrap();
        let launched = Cell::new(false);
        let res =
            evaluate_combined_hook_with_launcher(dir.path(), 120, false, 0, t0 * 1000, |_| {
                launched.set(true);
                Ok(())
            })
            .unwrap();
        assert!(!launched.get());
        assert!(res.concurrent_tick);
        assert!(!breaker_state_path(dir.path()).exists());
    }

    #[test]
    fn ac10_combined_json_preserves_wake_signal_when_daemon_healthy_or_repaired() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);

        // Unread message in inbox + waiter absent -> WakeDelivery
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        writer.append_message(&sample_msg("m1")).unwrap();
        write_ready_daemon(dir.path(), pid, start);

        let res =
            evaluate_combined_hook_with_launcher(dir.path(), 120, false, 0, t0 * 1000, |_| Ok(()))
                .unwrap();
        assert_eq!(res.verdict, SupervisionVerdict::Healthy);
        assert!(!res.escalate);
        assert_eq!(
            res.wake,
            HookDecision::WakeDelivery {
                count: 1,
                from_offset: 1,
                to_offset: 1,
            }
        );

        let json: serde_json::Value = serde_json::to_value(&res).unwrap();
        assert!(json.get("supervision").is_some());
        assert!(json.get("wake").is_some());
        assert_eq!(json.get("escalate"), Some(&serde_json::Value::Bool(false)));
    }

    #[test]
    fn severity_order_matches_d1() {
        use SupervisionVerdict::*;
        assert!(BreakerOpen.severity() > RepairFailed.severity());
        assert!(EscalatedChurn.severity() > RepairFailed.severity());
        assert!(RepairFailed.severity() > Repaired.severity());
        assert!(Repaired.severity() > Healthy.severity());
        assert_eq!(Healthy.severity(), Supervised.severity());
        assert_eq!(Healthy.max_by_severity(Repaired), Repaired);
        assert_eq!(Repaired.max_by_severity(BreakerOpen), BreakerOpen);
    }
}
