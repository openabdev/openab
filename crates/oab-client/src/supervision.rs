//! Daemon-supervision tick for `oab-client hook-check` (#1725 / #1726).

use crate::client_config::{assemble_daemon_args, load_client_config};
use crate::gateway::{read_daemon_status, write_json_0600_atomic, DEGRADED_REASON_PROXY_AUTH};
use crate::hook::{evaluate_hook_at, HookDecision};
use crate::inbox::{ensure_state_dir, now_ms};
use crate::lock::{
    daemon_lock_path, is_flock_held, probe_lock_info, try_flock_exclusive, DAEMON_LOCK_FILE,
};
use crate::process::{is_pid_alive_with_start_time, process_start_time};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const SPAWN_RING_LOG_FILE: &str = "daemon_spawn_log.jsonl";
pub const BREAKER_STATE_FILE: &str = "supervision_breaker.json";
pub const HOOK_CHECK_LOCK_FILE: &str = "hook_check.lock";
pub const WAITER_LOG_DIR: &str = "logs";
pub const WAITER_LOG_FILE: &str = "waiter.log";
/// Lock held by `contrib/supervision/oab-client-supervise-waiter.sh`.
pub const SUPERVISOR_WAITER_LOCK_FILE: &str = "supervisor-waiter.lock";

pub const WINDOW_SECS: u64 = 600;
pub const DEFAULT_TICK_CADENCE_SECS: u64 = 60;
pub const DEFAULT_DEGRADED_THRESHOLD_SECS: u64 = 300;
pub const MAX_RELAUNCHES_PER_WINDOW: usize = 3;

/// Compute the effective breaker window so it always spans at least
/// `MAX_RELAUNCHES_PER_WINDOW` relaunches plus the evaluating tick and a
/// full-cadence jitter margin under strict `<` retention
/// (`(MAX_RELAUNCHES_PER_WINDOW + 1) * cadence + 1`).
///
/// Preserves `base_window_secs` (600s) at the default 60s cadence and scales
/// cleanly for slower cadences (e.g. 1201s at 300s cadence so a 4th tick
/// delayed by a full 300s cadence at `t0 + 1200` still retains `t0`).
pub fn effective_breaker_window_secs(base_window_secs: u64, tick_cadence_secs: u64) -> u64 {
    let min_for_cadence = (MAX_RELAUNCHES_PER_WINDOW as u64 + 1)
        .saturating_mul(tick_cadence_secs)
        .saturating_add(1);
    base_window_secs.max(min_for_cadence)
}
/// Bounded startup grace window (seconds) during which a recently spawned
/// daemon that is still alive (matching pid + start time) is treated as
/// `starting` rather than failed/relaunchable. Covers slow token vending (~123s).
pub const STARTUP_GRACE_SECS: u64 = 150;
pub const CHURN_MIN_DISTINCT_PIDS: usize = 3;
pub const SPAWN_RING_MAX_ENTRIES: usize = 128;

const MAX_SUPERVISION_FILE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisionVerdict {
    Healthy,
    Repaired,
    RepairFailed,
    BreakerOpen,
    EscalatedChurn,
}

impl SupervisionVerdict {
    pub fn exit_code(self) -> i32 {
        match self {
            SupervisionVerdict::Healthy => 0,
            SupervisionVerdict::Repaired => 1,
            SupervisionVerdict::RepairFailed => 2,
            SupervisionVerdict::BreakerOpen => 3,
            SupervisionVerdict::EscalatedChurn => 4,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnLogEntry {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_time: Option<u64>,
    pub start_ts: u64,
    /// Legacy field; no longer written in hook-only mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_ts: Option<u64>,
    /// Legacy field; no longer written in hook-only mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Legacy field; no longer written in hook-only mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakerState {
    #[serde(default)]
    pub attempts: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_breaker_escalation_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_churn_escalation_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_timeout_escalation_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_timeout_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_timeout_pid_start_time: Option<u64>,
    /// Legacy global episode key kept for backward-compatible deserialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_degraded_escalation_since: Option<u64>,
    /// Per-reason episode keys (`reason -> since`) for which `daemon_degraded` escalation
    /// was already emitted. Deliberately not pruned by `WINDOW_SECS` so long outages escalate
    /// once per reason episode without suppressing new reasons or re-firing on partial clears.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub degraded_escalations: BTreeMap<String, u64>,
}

impl BreakerState {
    pub fn prune_with_window(&mut self, now_secs: u64, window_secs: u64) {
        self.attempts
            .retain(|&ts| now_secs.saturating_sub(ts) < window_secs);
        if self
            .last_breaker_escalation_ts
            .is_some_and(|ts| now_secs.saturating_sub(ts) >= window_secs)
        {
            self.last_breaker_escalation_ts = None;
        }
        // Churn-escalation dedupe always uses fixed WINDOW_SECS (600s)
        // regardless of breaker window cadence scaling.
        if self
            .last_churn_escalation_ts
            .is_some_and(|ts| now_secs.saturating_sub(ts) >= WINDOW_SECS)
        {
            self.last_churn_escalation_ts = None;
        }
        // Start-timeout escalation dedupe uses fixed WINDOW_SECS (600s)
        // and also re-arms if the stuck (pid, pid_start_time) changes.
        if self
            .last_start_timeout_escalation_ts
            .is_some_and(|ts| now_secs.saturating_sub(ts) >= WINDOW_SECS)
        {
            self.last_start_timeout_escalation_ts = None;
            self.last_start_timeout_pid = None;
            self.last_start_timeout_pid_start_time = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionDetail {
    pub verdict: SupervisionVerdict,
    pub daemon_healthy: bool,
    pub breaker_open: bool,
    pub attempts_in_window: usize,
    pub churn_detected: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub degraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded_reasons: Vec<String>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiter_relaunched: bool,
}

pub fn spawn_ring_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SPAWN_RING_LOG_FILE)
}

pub fn breaker_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(BREAKER_STATE_FILE)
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

/// Startup state of the most recently spawned daemon PID (when not yet `ready`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnStartupState {
    /// No live spawned process matches the last `(pid, pid_start_time)`.
    NotRunning,
    /// Exact `(pid, pid_start_time)` is alive within `STARTUP_GRACE_SECS`.
    Starting,
    /// Exact `(pid, pid_start_time)` is still alive past `STARTUP_GRACE_SECS`
    /// (e.g. stuck retrying Gateway while holding `daemon.lock`).
    StartTimeout,
}

/// Classify the most recently spawned daemon entry by exact `(pid, pid_start_time)`
/// liveness and `STARTUP_GRACE_SECS` age.
pub fn last_spawn_startup_state(entries: &[SpawnLogEntry], now_secs: u64) -> SpawnStartupState {
    let Some(last) = entries.last() else {
        return SpawnStartupState::NotRunning;
    };
    if last.start_ts > now_secs {
        return SpawnStartupState::NotRunning;
    }
    if !is_pid_alive_with_start_time(last.pid, last.pid_start_time) {
        return SpawnStartupState::NotRunning;
    }
    if now_secs.saturating_sub(last.start_ts) < STARTUP_GRACE_SECS {
        SpawnStartupState::Starting
    } else {
        SpawnStartupState::StartTimeout
    }
}

/// Detect daemon churn by counting distinct PIDs started (`start_ts`) within
/// the cadence-scaled window (`effective_breaker_window_secs`): returns true
/// when `>= CHURN_MIN_DISTINCT_PIDS` (3) distinct PIDs were started inside
/// `window_secs` (strict `<` retention, matching `BreakerState::prune_with_window`).
///
/// Detached `hook-only` spawning no longer records `exit_ts` or `stderr_tail`,
/// so churn is derived solely from spawn entries written by `spawn_daemon_detached`.
pub fn detect_churn_with_window(
    entries: &[SpawnLogEntry],
    now_secs: u64,
    window_secs: u64,
) -> bool {
    let mut pids = BTreeSet::new();
    for e in entries {
        if e.start_ts > now_secs {
            continue;
        }
        if now_secs.saturating_sub(e.start_ts) < window_secs {
            pids.insert(e.pid);
        }
    }
    pids.len() >= CHURN_MIN_DISTINCT_PIDS
}

struct TickLockGuard {
    _file: File,
}

impl TickLockGuard {
    fn try_acquire(state_dir: &Path) -> Result<Option<Self>> {
        ensure_state_dir(state_dir)?;
        let path = state_dir.join(HOOK_CHECK_LOCK_FILE);
        Ok(try_flock_exclusive(&path)?.map(|file| Self { _file: file }))
    }
}

fn is_tick_lock_held_readonly(state_dir: &Path) -> bool {
    is_flock_held(&state_dir.join(HOOK_CHECK_LOCK_FILE), false)
}

/// Spawn `oab-client daemon ...` detached in its own session (`setsid`) with
/// stdio redirected to `/dev/null`, freshly re-reading `client_config.json` on
/// every relaunch and recording the spawned PID in `daemon_spawn_log.jsonl`.
pub fn spawn_daemon_detached(state_dir: &Path) -> Result<()> {
    let cfg = load_client_config(state_dir)?;
    let daemon_args = assemble_daemon_args(state_dir, &cfg)?;

    let exe = std::env::current_exe().context("failed to resolve current_exe")?;
    let mut cmd = Command::new(exe);
    cmd.args(&daemon_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Start a new session so the daemon is detached from any controlling tty.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd.spawn().context("failed to spawn detached daemon")?;
    let pid = child.id();
    let pid_start_time = process_start_time(pid);
    let mut entries = read_spawn_ring_log(state_dir);
    entries.push(SpawnLogEntry {
        pid,
        pid_start_time,
        start_ts: now_ms() / 1000,
        ..Default::default()
    });
    let _ = write_spawn_ring_log(state_dir, &entries);
    Ok(())
}

pub fn waiter_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join(WAITER_LOG_DIR).join(WAITER_LOG_FILE)
}

fn open_waiter_log(state_dir: &Path) -> Result<File> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    ensure_state_dir(state_dir)?;
    let log_dir = state_dir.join(WAITER_LOG_DIR);
    if !log_dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&log_dir)
            .with_context(|| format!("failed to create waiter log dir {}", log_dir.display()))?;
    }
    std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to chmod 0700 on {}", log_dir.display()))?;
    let path = log_dir.join(WAITER_LOG_FILE);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("failed to open waiter log {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod 0600 on {}", path.display()))?;
    Ok(file)
}

/// Spawn `oab-client wait --state-dir <state_dir>` detached in its own session
/// (`setsid`) with stdout/stderr appended to `<state_dir>/logs/waiter.log`
/// (`0600`) so wake notifications are recorded rather than discarded (#1866).
/// `WaiterLock` inside `oab-client wait` guarantees single-instance safety.
pub fn spawn_waiter_detached(state_dir: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current_exe")?;
    let stdout_log = open_waiter_log(state_dir)?;
    let stderr_log = stdout_log
        .try_clone()
        .context("failed to clone waiter log fd")?;

    let mut cmd = Command::new(exe);
    cmd.args(["wait", "--state-dir"])
        .arg(state_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log));

    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn().context("failed to spawn detached waiter")?;
    Ok(())
}

/// Default `hook-check` entry point. Does **not** auto-spawn raw `wait` so
/// deployments using `forward` or `oab-client-supervise-waiter.sh` are never
/// raced for `waiter.lock`. Use [`evaluate_combined_hook_with_waiter_option`]
/// with `relaunch_waiter = true` (CLI: `--relaunch-waiter`) to opt in.
pub fn evaluate_combined_hook_with_options(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
    tick_cadence_secs: u64,
    degraded_threshold_secs: u64,
) -> Result<CombinedHookVerdict> {
    evaluate_combined_hook_with_waiter_option(
        state_dir,
        grace_secs,
        dry_run,
        repair_wait_ms,
        tick_cadence_secs,
        degraded_threshold_secs,
        false,
    )
}

/// Same as [`evaluate_combined_hook_with_options`], with explicit opt-in
/// control over detached waiter relaunch on `WakeRearm`.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_combined_hook_with_waiter_option(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
    tick_cadence_secs: u64,
    degraded_threshold_secs: u64,
    relaunch_waiter: bool,
) -> Result<CombinedHookVerdict> {
    let current_ms = now_ms();
    let waiter_launcher = relaunch_waiter.then_some(spawn_waiter_detached);
    evaluate_combined_hook_with_opt_waiter_launcher(
        state_dir,
        grace_secs,
        dry_run,
        repair_wait_ms,
        current_ms,
        tick_cadence_secs,
        degraded_threshold_secs,
        spawn_daemon_detached,
        waiter_launcher,
    )
}

/// Check whether `daemon_status.json` records a non-retriable `proxy_auth`
/// degraded state (e.g. after the daemon exited on HTTP CONNECT 407).
///
/// Returns `(is_proxy_auth, proxy_auth_since, all_reasons)` where `all_reasons`
/// is a deduplicated, sorted union of all degraded reasons present in
/// `daemon_status.json` alongside `proxy_auth`.
///
/// Two-path semantics: unlike `evaluate_degraded_status` (the healthy path,
/// which gates reasons on `failure_count >= 2` and the duration threshold),
/// this unhealthy `proxy_auth` overlay intentionally includes every uncleared
/// reason in `degraded_reason_states` and legacy `degraded_reasons` (including
/// single-failure / unqualified reasons) so operators see the full degraded
/// picture during a `proxy_auth` exit.
fn read_proxy_auth_degraded(state_dir: &Path) -> (bool, Option<u64>, Vec<String>) {
    let Some(st) = read_daemon_status(state_dir) else {
        return (false, None, Vec::new());
    };
    let proxy_auth_state = st.degraded_reason_states.get(DEGRADED_REASON_PROXY_AUTH);
    let has_proxy_auth_legacy = st
        .degraded_reasons
        .iter()
        .any(|r| r == DEGRADED_REASON_PROXY_AUTH);
    if proxy_auth_state.is_none() && !has_proxy_auth_legacy {
        return (false, None, Vec::new());
    }
    let since = if let Some(rs) = proxy_auth_state {
        if rs.since > 0 {
            Some(rs.since)
        } else {
            st.degraded_since
        }
    } else {
        st.degraded_since
    };
    let mut reasons: BTreeSet<String> = st.degraded_reason_states.keys().cloned().collect();
    reasons.extend(st.degraded_reasons);
    reasons.insert(DEGRADED_REASON_PROXY_AUTH.to_string());
    (true, since, reasons.into_iter().collect())
}

/// Evaluate whether a healthy daemon has sustained, repeated degradation
/// spanning at least `degraded_threshold_secs`.
///
/// Evaluates continuity **per reason** when `degraded_reason_states` is present
/// so two unrelated single-failure spikes on different subsystems never combine
/// to trigger an escalation. Falls back to top-level summary fields only for
/// legacy PR 1 `daemon_status.json` files without `degraded_reason_states`.
fn evaluate_degraded_status(
    state_dir: &Path,
    now_secs: u64,
    degraded_threshold_secs: u64,
) -> (bool, Option<u64>, Vec<String>, BTreeMap<String, u64>) {
    let Some(st) = read_daemon_status(state_dir) else {
        return (false, None, Vec::new(), BTreeMap::new());
    };
    if !st.degraded_reason_states.is_empty() {
        let mut earliest_since: Option<u64> = None;
        let mut qualifying_reasons = Vec::new();
        let mut qualifying_map = BTreeMap::new();
        for (reason, rs) in &st.degraded_reason_states {
            if rs.since > 0
                && rs.failure_count >= 2
                && rs.since <= now_secs
                && rs.last_failure_at >= rs.since
                && rs.last_failure_at.saturating_sub(rs.since) >= degraded_threshold_secs
            {
                earliest_since = Some(match earliest_since {
                    Some(prev) => prev.min(rs.since),
                    None => rs.since,
                });
                qualifying_reasons.push(reason.clone());
                qualifying_map.insert(reason.clone(), rs.since);
            }
        }
        return if let Some(since) = earliest_since {
            (true, Some(since), qualifying_reasons, qualifying_map)
        } else {
            (false, None, Vec::new(), BTreeMap::new())
        };
    }

    let (Some(since), Some(last_failure_at)) = (st.degraded_since, st.degraded_last_failure_at)
    else {
        return (false, None, Vec::new(), BTreeMap::new());
    };
    if since == 0
        || st.degraded_reasons.is_empty()
        || st.degraded_failure_count < 2
        || since > now_secs
        || last_failure_at < since
    {
        return (false, None, Vec::new(), BTreeMap::new());
    }
    if last_failure_at.saturating_sub(since) >= degraded_threshold_secs {
        let qualifying_map = st
            .degraded_reasons
            .iter()
            .map(|r| (r.clone(), since))
            .collect();
        (true, Some(since), st.degraded_reasons, qualifying_map)
    } else {
        (false, None, Vec::new(), BTreeMap::new())
    }
}

/// Backwards-compatible wrapper that **does not** relaunch the waiter.
/// Use [`evaluate_combined_hook_with_launchers_and_options`] to opt in.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_combined_hook_with_launcher_and_options<F>(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
    current_ms: u64,
    tick_cadence_secs: u64,
    degraded_threshold_secs: u64,
    launcher: F,
) -> Result<CombinedHookVerdict>
where
    F: FnOnce(&Path) -> Result<()>,
{
    evaluate_combined_hook_with_opt_waiter_launcher(
        state_dir,
        grace_secs,
        dry_run,
        repair_wait_ms,
        current_ms,
        tick_cadence_secs,
        degraded_threshold_secs,
        launcher,
        None::<fn(&Path) -> Result<()>>,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_combined_hook_with_launchers_and_options<F, W>(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
    current_ms: u64,
    tick_cadence_secs: u64,
    degraded_threshold_secs: u64,
    launcher: F,
    waiter_launcher: W,
) -> Result<CombinedHookVerdict>
where
    F: FnOnce(&Path) -> Result<()>,
    W: FnOnce(&Path) -> Result<()>,
{
    evaluate_combined_hook_with_opt_waiter_launcher(
        state_dir,
        grace_secs,
        dry_run,
        repair_wait_ms,
        current_ms,
        tick_cadence_secs,
        degraded_threshold_secs,
        launcher,
        Some(waiter_launcher),
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_combined_hook_with_opt_waiter_launcher<F, W>(
    state_dir: &Path,
    grace_secs: u64,
    dry_run: bool,
    repair_wait_ms: u64,
    current_ms: u64,
    tick_cadence_secs: u64,
    degraded_threshold_secs: u64,
    launcher: F,
    waiter_launcher: Option<W>,
) -> Result<CombinedHookVerdict>
where
    F: FnOnce(&Path) -> Result<()>,
    W: FnOnce(&Path) -> Result<()>,
{
    let now_secs = current_ms / 1000;
    let breaker_window_secs = effective_breaker_window_secs(WINDOW_SECS, tick_cadence_secs);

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

    // Phase 1: Hook-only daemon-supervision pass.
    let daemon_healthy = is_daemon_healthy(state_dir);
    let spawn_entries = read_spawn_ring_log(state_dir);
    let startup_state = if daemon_healthy {
        SpawnStartupState::NotRunning
    } else {
        last_spawn_startup_state(&spawn_entries, now_secs)
    };
    let churn_detected = detect_churn_with_window(&spawn_entries, now_secs, breaker_window_secs);

    let mut breaker = read_breaker_state(state_dir);
    breaker.prune_with_window(now_secs, breaker_window_secs);
    let attempts_in_window = breaker.attempts.len();
    let breaker_open = attempts_in_window >= MAX_RELAUNCHES_PER_WINDOW;

    let mut escalate = false;
    let mut degraded = false;
    let mut degraded_since: Option<u64> = None;
    let mut degraded_reasons: Vec<String> = Vec::new();
    let (verdict, reason) = if daemon_healthy {
        // AC1: daemon ready + pid alive + start-time match (+ held lock) -> healthy, zero state writes.
        // Checked before churn so a genuinely healthy daemon is never masked.
        // Ready-but-degraded (#1743) is evaluated only here so it never masks unhealthy verdicts.
        let (is_deg, deg_since, deg_reasons, deg_map) =
            evaluate_degraded_status(state_dir, now_secs, degraded_threshold_secs);
        if is_deg {
            degraded = true;
            degraded_since = deg_since;
            degraded_reasons = deg_reasons;
            // Per-reason episode dedupe: each qualifying reason escalates strictly once
            // per continuous episode without suppressing newly qualifying reasons or
            // re-firing when another overlapping reason clears.
            // Only an authoritative tick (`!read_only`, holding `hook_check.lock`) may
            // claim and emit `escalate: true`.
            let has_new = deg_map
                .iter()
                .any(|(reason, since)| breaker.degraded_escalations.get(reason) != Some(since));
            let changed = breaker.degraded_escalations != deg_map;
            if !read_only && changed {
                if has_new {
                    escalate = true;
                }
                breaker.degraded_escalations = deg_map;
                breaker.last_degraded_escalation_since = degraded_since;
                write_breaker_state(state_dir, &breaker)?;
            }
            (SupervisionVerdict::Healthy, "daemon_degraded".to_string())
        } else {
            // Clear stale escalation markers once fully recovered (zero-write when already clean).
            if !read_only && !breaker.degraded_escalations.is_empty() {
                breaker.degraded_escalations.clear();
                breaker.last_degraded_escalation_since = None;
                write_breaker_state(state_dir, &breaker)?;
            }
            (SupervisionVerdict::Healthy, "daemon_ready".to_string())
        }
    } else if startup_state == SpawnStartupState::Starting {
        // Bounded startup ownership: last spawned PID is still alive within STARTUP_GRACE_SECS.
        // Do NOT spawn a duplicate daemon and do NOT burn breaker budget.
        (SupervisionVerdict::Healthy, "daemon_starting".to_string())
    } else if churn_detected {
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
    } else if startup_state == SpawnStartupState::StartTimeout {
        // B11: past STARTUP_GRACE_SECS, the original exact (pid, pid_start_time) is STILL alive
        // (e.g. stuck in Gateway retry while holding daemon.lock). Do NOT spawn a duplicate that
        // would fetch a second vendor token, burn breaker budget, and reset the quiet period.
        // Dedupe escalation once per WINDOW_SECS (600s), re-arming if the stuck PID changes.
        let last_spawn = spawn_entries.last();
        let last_pid = last_spawn.map(|e| e.pid);
        let last_pid_start = last_spawn.and_then(|e| e.pid_start_time);
        let same_stuck_pid = breaker.last_start_timeout_pid == last_pid
            && breaker.last_start_timeout_pid_start_time == last_pid_start;
        if breaker.last_start_timeout_escalation_ts.is_none() || !same_stuck_pid {
            escalate = true;
            if !read_only {
                breaker.last_start_timeout_escalation_ts = Some(now_secs);
                breaker.last_start_timeout_pid = last_pid;
                breaker.last_start_timeout_pid_start_time = last_pid_start;
                write_breaker_state(state_dir, &breaker)?;
            }
        }
        (
            SupervisionVerdict::RepairFailed,
            "daemon_start_timeout".to_string(),
        )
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
        breaker.prune_with_window(now_secs, breaker_window_secs);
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
                        "daemon_relaunched_ready".to_string(),
                    )
                } else {
                    (
                        SupervisionVerdict::RepairFailed,
                        "daemon_relaunched_not_ready".to_string(),
                    )
                }
            }
            Err(err) => (
                SupervisionVerdict::RepairFailed,
                format!("relaunch_failed: {err:#}"),
            ),
        }
    };

    // Phase 2: Wake-chain check (runs after supervision/repair so wake reflects post-repair state).
    let wake = evaluate_hook_at(state_dir, grace_secs, current_ms)?;
    // Re-arm detached waiter when none is alive and the inbox is empty (#1866).
    // Never spawn during in_flight_grace or WakeDelivery so grace windows and
    // un-acked delivery notifications are never reset or swallowed.
    let supervisor_waiter_active =
        is_flock_held(&state_dir.join(SUPERVISOR_WAITER_LOCK_FILE), false);
    let waiter_relaunched = if !read_only
        && !supervisor_waiter_active
        && matches!(wake, HookDecision::WakeRearm { .. })
    {
        match waiter_launcher.map(|launch| launch(state_dir)) {
            Some(Ok(())) => true,
            Some(Err(err)) => {
                tracing::warn!(error = %err, "failed to relaunch detached waiter");
                false
            }
            None => false,
        }
    } else {
        false
    };

    let attempts_after = breaker.attempts.len();
    let exit_code = verdict.exit_code();

    let final_daemon_healthy = daemon_healthy || verdict == SupervisionVerdict::Repaired;
    if !final_daemon_healthy {
        let (is_proxy_auth, pa_since, st_reasons) = read_proxy_auth_degraded(state_dir);
        if is_proxy_auth {
            degraded = true;
            degraded_since = match (degraded_since, pa_since) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, b) => b,
            };
            let mut union: BTreeSet<String> = degraded_reasons.into_iter().collect();
            union.extend(st_reasons);
            union.insert(DEGRADED_REASON_PROXY_AUTH.to_string());
            degraded_reasons = union.into_iter().collect();
        }
    }
    Ok(CombinedHookVerdict {
        verdict,
        exit_code,
        escalate,
        supervision: SupervisionDetail {
            verdict,
            daemon_healthy: final_daemon_healthy,
            breaker_open: attempts_after >= MAX_RELAUNCHES_PER_WINDOW,
            attempts_in_window: attempts_after,
            churn_detected,
            degraded,
            degraded_since,
            degraded_reasons,
            reason,
        },
        wake,
        dry_run,
        concurrent_tick,
        waiter_relaunched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{DiscordMessage, DiscordUser};
    use crate::gateway::{write_daemon_status, DaemonStatus};
    use crate::inbox::InboxWriter;
    use crate::lock::WaiterLock;
    use crate::process::process_start_time;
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
                degraded_since: None,
                degraded_last_failure_at: None,
                degraded_failure_count: 0,
                degraded_reasons: Vec::new(),
                degraded_reason_states: std::collections::BTreeMap::new(),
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
        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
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
    fn direct_relaunch_rereads_client_config_on_every_attempt() {
        use crate::client_config::{record_client_config_with_daemon, DaemonLaunchConfig};
        use crate::token::TokenSource;
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let token_path = dir.path().join("bot.token");
        std::fs::write(&token_path, "test-token\n").unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let make_cfg = |bot_id: &str| DaemonLaunchConfig {
            bot_id: bot_id.to_string(),
            guild_id: Some("g1".to_string()),
            channel_id: Some("c1".to_string()),
            role_id: None,
            allow_dm: false,
            allow_all_scopes: false,
            allow_all_authors: true,
            allowed_authors: vec![],
            trusted_bots: vec![],
            trusted_senders: vec![],
            gateway_url: Some("ws://127.0.0.1:9/?v=10&encoding=json".to_string()),
            allow_insecure_gateway_url: true,
        };

        // First config is invalid (empty bot_id) -> spawn_daemon_detached fails closed.
        record_client_config_with_daemon(
            dir.path(),
            &TokenSource::File(token_path.clone()),
            None,
            Some(make_cfg("")),
        )
        .unwrap();
        let res_bad = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            spawn_daemon_detached,
        )
        .unwrap();
        assert_eq!(res_bad.verdict, SupervisionVerdict::RepairFailed);
        assert!(res_bad.supervision.reason.contains("relaunch_failed"));
        assert!(read_spawn_ring_log(dir.path()).is_empty());

        // Update client_config.json with a valid bot_id -> next tick freshly reads it and spawns.
        record_client_config_with_daemon(
            dir.path(),
            &TokenSource::File(token_path),
            None,
            Some(make_cfg("bot-reread")),
        )
        .unwrap();
        let seen_bot_id = std::cell::RefCell::new(String::new());
        let res_ok = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_010_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |d| {
                let cfg = load_client_config(d)?;
                *seen_bot_id.borrow_mut() = cfg.daemon.unwrap().bot_id;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen_bot_id.into_inner(), "bot-reread");
        assert_eq!(res_ok.supervision.attempts_in_window, 2);
    }

    #[test]
    fn ac3_churn_detection_uptime_weighted_and_escalates_once_per_window() {
        let dir = TempDir::new().unwrap();
        let now_secs = 1_700_000_000u64;
        // 3 distinct pids in 600s, short-lived (10s, 15s, 20s) -> churn (no supervisor gating)!
        write_spawn_ring_log(
            dir.path(),
            &[
                SpawnLogEntry {
                    pid: 101,
                    start_ts: now_secs - 200,
                    exit_ts: Some(now_secs - 190),
                    ..Default::default()
                },
                SpawnLogEntry {
                    pid: 102,
                    start_ts: now_secs - 150,
                    exit_ts: Some(now_secs - 135),
                    ..Default::default()
                },
                SpawnLogEntry {
                    pid: 103,
                    start_ts: now_secs - 20,
                    exit_ts: None,
                    ..Default::default()
                },
            ],
        )
        .unwrap();

        let launched = Cell::new(false);
        let first = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            now_secs * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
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
        let second = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (now_secs + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(second.verdict, SupervisionVerdict::EscalatedChurn);
        assert_eq!(second.exit_code, 4);
        assert!(!second.escalate);

        // Only 2 distinct PIDs started inside the window stays silent.
        let two_pids = vec![
            SpawnLogEntry {
                pid: 201,
                start_ts: now_secs - 580,
                ..Default::default()
            },
            SpawnLogEntry {
                pid: 202,
                start_ts: now_secs - 195,
                ..Default::default()
            },
        ];
        assert!(!detect_churn_with_window(&two_pids, now_secs, WINDOW_SECS));

        // 3 entries with the same PID (deduplicated) stays silent.
        let duplicate_pid = vec![
            SpawnLogEntry {
                pid: 201,
                start_ts: now_secs - 500,
                ..Default::default()
            },
            SpawnLogEntry {
                pid: 201,
                start_ts: now_secs - 300,
                ..Default::default()
            },
            SpawnLogEntry {
                pid: 202,
                start_ts: now_secs - 100,
                ..Default::default()
            },
        ];
        assert!(!detect_churn_with_window(
            &duplicate_pid,
            now_secs,
            WINDOW_SECS
        ));

        // Old spawn outside WINDOW_SECS is ignored -> only 2 distinct PIDs in window.
        let outside_window = vec![
            SpawnLogEntry {
                pid: 301,
                start_ts: now_secs - WINDOW_SECS,
                ..Default::default()
            },
            SpawnLogEntry {
                pid: 302,
                start_ts: now_secs - 300,
                ..Default::default()
            },
            SpawnLogEntry {
                pid: 303,
                start_ts: now_secs - 80,
                ..Default::default()
            },
        ];
        assert!(!detect_churn_with_window(
            &outside_window,
            now_secs,
            WINDOW_SECS
        ));
        // Under a scaled 300s-cadence window (1201s), all 3 PIDs count as churn.
        let scaled_window = effective_breaker_window_secs(WINDOW_SECS, 300);
        assert!(detect_churn_with_window(
            &outside_window,
            now_secs,
            scaled_window
        ));
    }

    #[test]
    fn round2_detect_churn_from_spawn_daemon_detached_entries_only() {
        use crate::client_config::{record_client_config_with_daemon, DaemonLaunchConfig};
        use crate::token::TokenSource;
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let token_path = dir.path().join("bot.token");
        std::fs::write(&token_path, "test-token\n").unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        record_client_config_with_daemon(
            dir.path(),
            &TokenSource::File(token_path),
            None,
            Some(DaemonLaunchConfig {
                bot_id: "bot-churn".to_string(),
                guild_id: Some("g1".to_string()),
                channel_id: Some("c1".to_string()),
                role_id: None,
                allow_dm: false,
                allow_all_scopes: false,
                allow_all_authors: true,
                allowed_authors: vec![],
                trusted_bots: vec![],
                trusted_senders: vec![],
                gateway_url: Some("ws://127.0.0.1:9/?v=10&encoding=json".to_string()),
                allow_insecure_gateway_url: true,
            }),
        )
        .unwrap();

        // Spawn 3 real detached processes strictly via spawn_daemon_detached (no exit_ts).
        let mut spawned_pids = Vec::new();
        for i in 0..3 {
            spawn_daemon_detached(dir.path()).unwrap();
            let entries = read_spawn_ring_log(dir.path());
            assert_eq!(entries.len(), i + 1);
            assert!(
                entries[i].exit_ts.is_none(),
                "spawn_daemon_detached must not write exit_ts"
            );
            assert!(
                entries[i].stderr_tail.is_none(),
                "spawn_daemon_detached must not write stderr_tail"
            );
            assert!(
                entries[i].pid_start_time.is_some(),
                "spawn_daemon_detached must record pid_start_time"
            );
            spawned_pids.push(entries[i].pid);
            if i < 2 {
                assert!(!detect_churn_with_window(
                    &entries,
                    now_ms() / 1000,
                    WINDOW_SECS
                ));
            }
        }

        let entries = read_spawn_ring_log(dir.path());
        assert_eq!(entries.len(), 3);
        let now_secs = now_ms() / 1000;
        assert!(
            detect_churn_with_window(&entries, now_secs, WINDOW_SECS),
            "3 distinct PIDs from spawn_daemon_detached inside window must detect churn"
        );
        // After window expires, those entries no longer trigger churn.
        assert!(!detect_churn_with_window(
            &entries,
            now_secs + WINDOW_SECS,
            WINDOW_SECS
        ));

        // Clean up any spawned child processes that may still be exiting.
        for pid in spawned_pids {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    }

    #[test]
    fn round2_startup_grace_suppresses_duplicate_spawn_and_healthy_beats_churn() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        let t0 = 1_700_000_000u64;

        // Spawn log shows current live process launched 10s ago (within STARTUP_GRACE_SECS),
        // daemon_status.json NOT ready yet.
        write_spawn_ring_log(
            dir.path(),
            &[SpawnLogEntry {
                pid,
                pid_start_time: start,
                start_ts: t0 - 10,
                ..Default::default()
            }],
        )
        .unwrap();

        let launched = Cell::new(false);
        let starting = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!launched.get(), "starting daemon must not be respawned");
        assert_eq!(starting.verdict, SupervisionVerdict::Healthy);
        assert_eq!(starting.exit_code, 0);
        assert_eq!(starting.supervision.reason, "daemon_starting");
        assert!(!starting.supervision.daemon_healthy);
        assert_eq!(starting.supervision.attempts_in_window, 0);
        assert!(!breaker_state_path(dir.path()).exists());

        // Past STARTUP_GRACE_SECS, if the exact (pid, pid_start_time) is STILL alive,
        // B11 option (a): do NOT spawn a duplicate; escalate as daemon_start_timeout.
        let launched_late = Cell::new(false);
        let late = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 - 10 + STARTUP_GRACE_SECS) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched_late.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !launched_late.get(),
            "past-grace live PID must NOT trigger a duplicate spawn"
        );
        assert_eq!(late.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(late.exit_code, 2);
        assert!(late.escalate);
        assert_eq!(late.supervision.reason, "daemon_start_timeout");
        assert_eq!(late.supervision.attempts_in_window, 0);

        // Second tick inside 600s for the same stuck PID stays RepairFailed but dedupes escalate.
        let late_dup = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 - 10 + STARTUP_GRACE_SECS + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while stuck PID is alive"),
        )
        .unwrap();
        assert_eq!(late_dup.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(late_dup.supervision.reason, "daemon_start_timeout");
        assert!(
            !late_dup.escalate,
            "start timeout escalation must be deduped within 600s for the same stuck PID"
        );

        // After WINDOW_SECS (600s), escalation re-arms for the still-stuck PID.
        let late_rearm = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 - 10 + STARTUP_GRACE_SECS + WINDOW_SECS) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while stuck PID is alive"),
        )
        .unwrap();
        assert_eq!(late_rearm.supervision.reason, "daemon_start_timeout");
        assert!(
            late_rearm.escalate,
            "start timeout escalation must re-arm after 600s window expiry"
        );

        // A new stuck PID (simulated via changed recorded pid_start_time matched in state)
        // or direct state mismatch re-arms immediately inside the 600s window.
        let mut brk = read_breaker_state(dir.path());
        brk.last_start_timeout_pid = Some(pid.wrapping_add(1));
        write_breaker_state(dir.path(), &brk).unwrap();
        let late_new_pid = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 - 10 + STARTUP_GRACE_SECS + WINDOW_SECS + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while stuck PID is alive"),
        )
        .unwrap();
        assert_eq!(late_new_pid.supervision.reason, "daemon_start_timeout");
        assert!(
            late_new_pid.escalate,
            "start timeout escalation must re-arm when the stuck PID changes"
        );

        // Once the prior process is gone (dead / mismatched start_time), relaunch proceeds.
        write_spawn_ring_log(
            dir.path(),
            &[SpawnLogEntry {
                pid,
                pid_start_time: start.map(|s| s.wrapping_add(1)),
                start_ts: t0 - 10 + STARTUP_GRACE_SECS - 5,
                ..Default::default()
            }],
        )
        .unwrap();
        let launched_dead = Cell::new(false);
        let dead = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 - 10 + STARTUP_GRACE_SECS) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched_dead.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(launched_dead.get(), "dead/mismatched PID must relaunch");
        assert_eq!(dead.supervision.attempts_in_window, 1);

        // If 3 distinct PIDs exist in the window BUT daemon is now READY/healthy,
        // healthy MUST NOT be masked by churn.
        write_spawn_ring_log(
            dir.path(),
            &[
                SpawnLogEntry {
                    pid: 101,
                    start_ts: t0 - 100,
                    ..Default::default()
                },
                SpawnLogEntry {
                    pid: 102,
                    start_ts: t0 - 50,
                    ..Default::default()
                },
                SpawnLogEntry {
                    pid,
                    pid_start_time: start,
                    start_ts: t0 - 10,
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        write_ready_daemon(dir.path(), pid, start);
        let healthy = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch when healthy"),
        )
        .unwrap();
        assert_eq!(healthy.verdict, SupervisionVerdict::Healthy);
        assert_eq!(healthy.supervision.reason, "daemon_ready");
        assert!(healthy.supervision.daemon_healthy);
        assert!(healthy.supervision.churn_detected);
        assert!(!healthy.escalate);
    }

    #[test]
    fn ac4_ac5_ac6_ac8_relaunch_breaker_open_window_expiry_and_pruning() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);

        // Attempt 1: launcher brings daemon READY -> Repaired (exit 1)
        let res1 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |d| {
                write_ready_daemon(d, pid, start);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(res1.verdict, SupervisionVerdict::Repaired);
        assert_eq!(res1.exit_code, 1);
        assert!(!res1.escalate);
        assert_eq!(res1.supervision.attempts_in_window, 1);

        // Daemon dies again; Attempts 2 & 3 fail to bring daemon READY -> RepairFailed (exit 2)
        std::fs::remove_file(crate::gateway::daemon_status_path(dir.path())).unwrap();
        let res2 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(res2.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res2.exit_code, 2);
        assert_eq!(res2.supervision.attempts_in_window, 2);

        let res3 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 20) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(res3.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res3.exit_code, 2);
        assert_eq!(res3.supervision.attempts_in_window, 3);

        // AC5: 4th would-be relaunch inside 600s -> BreakerOpen (exit 3), no launch, escalate=true once
        let launched4 = Cell::new(false);
        let res4 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 30) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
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
        let res5 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 40) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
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
        let res6 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 601) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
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
                ..Default::default()
            },
        )
        .unwrap();
        let before = std::fs::read(breaker_state_path(dir.path())).unwrap();

        let launched = Cell::new(false);
        let dry = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            true,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched.set(true);
                Ok(())
            },
        )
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
        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched.set(true);
                Ok(())
            },
        )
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

        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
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
    fn f2_repaired_path_evaluates_wake_against_post_repair_state() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);

        // Pre-repair: daemon absent, inbox empty, waiter absent (pre-repair wake would be WakeRearm).
        // Repair launcher brings daemon ready AND starts a waiter.
        let _waiter_holder: std::cell::RefCell<Option<WaiterLock>> = std::cell::RefCell::new(None);
        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |d| {
                write_ready_daemon(d, pid, start);
                *_waiter_holder.borrow_mut() = Some(WaiterLock::acquire(d).unwrap());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(res.verdict, SupervisionVerdict::Repaired);
        assert_eq!(
            res.wake,
            HookDecision::Silent {
                reason: "waiter_alive".to_string(),
            }
        );

        // Also verify post-repair WakeDelivery when repair brings daemon ready and an unread message arrives.
        drop(_waiter_holder);
        let dir2 = TempDir::new().unwrap();
        let res2 = evaluate_combined_hook_with_launcher_and_options(
            dir2.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |d| {
                write_ready_daemon(d, pid, start);
                let mut writer = InboxWriter::open(d).unwrap();
                writer.append_message(&sample_msg("m-post-repair")).unwrap();
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(res2.verdict, SupervisionVerdict::Repaired);
        assert_eq!(
            res2.wake,
            HookDecision::WakeDelivery {
                count: 1,
                from_offset: 1,
                to_offset: 1,
            }
        );
    }

    #[test]
    fn t1_effective_breaker_window_scales_with_cadence() {
        assert_eq!(effective_breaker_window_secs(WINDOW_SECS, 0), 600);
        assert_eq!(effective_breaker_window_secs(WINDOW_SECS, 60), 600);
        assert_eq!(effective_breaker_window_secs(WINDOW_SECS, 199), 797);
        assert_eq!(effective_breaker_window_secs(WINDOW_SECS, 200), 801);
        assert_eq!(effective_breaker_window_secs(WINDOW_SECS, 300), 1201);
    }

    #[test]
    fn t1_300s_cadence_consecutive_relaunches_trigger_breaker_open() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let cadence = 300u64;

        // Ticks 1..=3 at t0, t0+300, t0+600 all fail to bring daemon ready.
        for (i, offset) in [0u64, 300, 600].into_iter().enumerate() {
            let res = evaluate_combined_hook_with_launcher_and_options(
                dir.path(),
                120,
                false,
                0,
                (t0 + offset) * 1000,
                cadence,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(res.verdict, SupervisionVerdict::RepairFailed);
            assert_eq!(res.supervision.attempts_in_window, i + 1);
        }

        // Tick 4 at t0+900 (plus 15s jitter -> t0+915) MUST still trip BreakerOpen.
        let launched4 = Cell::new(false);
        let res4 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 915) * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched4.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !launched4.get(),
            "breaker must block 4th relaunch at 300s cadence"
        );
        assert_eq!(res4.verdict, SupervisionVerdict::BreakerOpen);
        assert_eq!(res4.exit_code, 3);
        assert!(res4.escalate);

        // At t0+1201, the scaled 1201s window has expired for t0 (1201 < 1201 is false).
        let launched5 = Cell::new(false);
        let res5 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 1201) * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched5.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(
            launched5.get(),
            "relaunch must resume after scaled window expires"
        );
        assert_eq!(res5.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res5.supervision.attempts_in_window, 3);
    }

    #[test]
    fn t1_60s_cadence_regression_preserves_600s_window() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let cadence = 60u64;

        for (i, offset) in [0u64, 60, 120].into_iter().enumerate() {
            let res = evaluate_combined_hook_with_launcher_and_options(
                dir.path(),
                120,
                false,
                0,
                (t0 + offset) * 1000,
                cadence,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(res.verdict, SupervisionVerdict::RepairFailed);
            assert_eq!(res.supervision.attempts_in_window, i + 1);
        }

        let launched4 = Cell::new(false);
        let res4 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 180) * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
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

        // At t0+601, default 600s window has expired for t0.
        let launched5 = Cell::new(false);
        let res5 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 601) * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched5.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(launched5.get());
        assert_eq!(res5.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res5.supervision.attempts_in_window, 3);
    }

    #[test]
    fn f1_300s_cadence_churn_escalation_uses_fixed_600s_window() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let cadence = 300u64;
        let write_churn_at = |now: u64| {
            write_spawn_ring_log(
                dir.path(),
                &[
                    SpawnLogEntry {
                        pid: 201,
                        start_ts: now - 200,
                        exit_ts: Some(now - 190),
                        ..Default::default()
                    },
                    SpawnLogEntry {
                        pid: 202,
                        start_ts: now - 150,
                        exit_ts: Some(now - 135),
                        ..Default::default()
                    },
                    SpawnLogEntry {
                        pid: 203,
                        start_ts: now - 20,
                        exit_ts: None,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        };

        // First churn tick escalates.
        write_churn_at(t0);
        let first = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(first.verdict, SupervisionVerdict::EscalatedChurn);
        assert!(first.escalate);

        // Within fixed 600s window (t0 + 599), churn MUST NOT re-escalate.
        let t_within = t0 + WINDOW_SECS - 1;
        write_churn_at(t_within);
        let within = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t_within * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(within.verdict, SupervisionVerdict::EscalatedChurn);
        assert!(
            !within.escalate,
            "churn must stay deduped within fixed 600s window"
        );

        // At t0 + 600, churn MUST re-escalate even though breaker window is 1201s.
        let t_after = t0 + WINDOW_SECS;
        write_churn_at(t_after);
        let after = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t_after * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(after.verdict, SupervisionVerdict::EscalatedChurn);
        assert!(
            after.escalate,
            "churn must re-escalate at fixed 600s even under 300s cadence"
        );
    }

    #[test]
    fn f2_300s_cadence_full_cadence_jitter_boundary_trips_breaker_open() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let cadence = 300u64;

        // Ticks 1..=3 at t0, t0+300, t0+600.
        for (i, offset) in [0u64, 300, 600].into_iter().enumerate() {
            let res = evaluate_combined_hook_with_launcher_and_options(
                dir.path(),
                120,
                false,
                0,
                (t0 + offset) * 1000,
                cadence,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(res.verdict, SupervisionVerdict::RepairFailed);
            assert_eq!(res.supervision.attempts_in_window, i + 1);
        }

        // Tick 4 delayed by one full cadence (nominal t0+900 + 300 jitter = t0+1200)
        // MUST retain t0 under strict `<` retention (1200 < 1201) and trip BreakerOpen.
        let launched4 = Cell::new(false);
        let res4 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 1200) * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched4.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !launched4.get(),
            "breaker must block 4th relaunch at exact full-cadence jitter boundary t0+1200"
        );
        assert_eq!(res4.verdict, SupervisionVerdict::BreakerOpen);
        assert_eq!(res4.exit_code, 3);
        assert!(res4.escalate);

        // One second past the boundary (t0+1201), t0 is pruned and relaunch resumes.
        let launched5 = Cell::new(false);
        let res5 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 1201) * 1000,
            cadence,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| {
                launched5.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(
            launched5.get(),
            "relaunch must resume at t0+1201 once scaled window expires"
        );
        assert_eq!(res5.verdict, SupervisionVerdict::RepairFailed);
        assert_eq!(res5.supervision.attempts_in_window, 3);
    }

    #[test]
    fn degraded_verdict_threshold_episode_dedupe_and_recovery() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        let t0 = 1_700_000_000u64;
        write_ready_daemon(dir.path(), pid, start);
        let _waiter = WaiterLock::acquire(dir.path()).unwrap();

        // Single transient vendor_auth failure at t0 followed by >= 300s of silence:
        // must NOT escalate (no continuity evidence).
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0,
        )
        .unwrap();
        let single_spike = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 60) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while healthy"),
        )
        .unwrap();
        assert_eq!(single_spike.verdict, SupervisionVerdict::Healthy);
        assert_eq!(single_spike.exit_code, 0);
        assert_eq!(single_spike.supervision.reason, "daemon_ready");
        assert!(!single_spike.supervision.degraded);
        assert!(!single_spike.escalate);
        assert!(!breaker_state_path(dir.path()).exists());

        // Second failure still below threshold (< 300s span): stays healthy / daemon_ready, zero write.
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0 + DEFAULT_DEGRADED_THRESHOLD_SECS - 1,
        )
        .unwrap();
        let early = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while healthy"),
        )
        .unwrap();
        assert_eq!(early.verdict, SupervisionVerdict::Healthy);
        assert_eq!(early.exit_code, 0);
        assert_eq!(early.supervision.reason, "daemon_ready");
        assert!(!early.supervision.degraded);
        assert!(!early.escalate);
        assert!(!breaker_state_path(dir.path()).exists());

        // Failure spanning >= threshold (t0 + 300s): concurrent read-only tick reports degraded
        // but suppresses escalate=true and performs zero breaker write.
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0 + DEFAULT_DEGRADED_THRESHOLD_SECS,
        )
        .unwrap();
        {
            let _held = TickLockGuard::try_acquire(dir.path()).unwrap().unwrap();
            let concurrent = evaluate_combined_hook_with_launcher_and_options(
                dir.path(),
                120,
                false,
                0,
                (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS) * 1000,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| panic!("must not launch while degraded-ready"),
            )
            .unwrap();
            assert!(concurrent.concurrent_tick);
            assert!(concurrent.supervision.degraded);
            assert_eq!(concurrent.supervision.reason, "daemon_degraded");
            assert!(!concurrent.escalate);
            assert!(!breaker_state_path(dir.path()).exists());
        }

        // Authoritative tick at threshold (>= 300s span): verdict healthy, exit 0, degraded=true, escalate=true once.
        let crossed = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while degraded-ready"),
        )
        .unwrap();
        assert_eq!(crossed.verdict, SupervisionVerdict::Healthy);
        assert_eq!(crossed.exit_code, 0);
        assert_eq!(crossed.supervision.reason, "daemon_degraded");
        assert!(crossed.supervision.degraded);
        assert_eq!(crossed.supervision.degraded_since, Some(t0));
        assert_eq!(
            crossed.supervision.degraded_reasons,
            vec!["vendor_auth".to_string()]
        );
        assert!(crossed.escalate);
        let breaker_after_first = std::fs::read(breaker_state_path(dir.path())).unwrap();
        let b1 = read_breaker_state(dir.path());
        assert_eq!(b1.last_degraded_escalation_since, Some(t0));
        assert_eq!(b1.degraded_escalations.get("vendor_auth"), Some(&t0));

        // Subsequent tick far later (even past WINDOW_SECS) in SAME episode: stays degraded=true,
        // escalate=false, zero extra breaker write.
        let later = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 45_000) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while degraded-ready"),
        )
        .unwrap();
        assert_eq!(later.verdict, SupervisionVerdict::Healthy);
        assert_eq!(later.exit_code, 0);
        assert_eq!(later.supervision.reason, "daemon_degraded");
        assert!(later.supervision.degraded);
        assert!(!later.escalate);
        assert_eq!(
            std::fs::read(breaker_state_path(dir.path())).unwrap(),
            breaker_after_first
        );

        // Recovery clears degraded state; new episode starting at t1 escalates again once.
        crate::gateway::clear_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
        )
        .unwrap();
        let recovered = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 46_000) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while healthy"),
        )
        .unwrap();
        assert!(!recovered.supervision.degraded);
        assert_eq!(recovered.supervision.reason, "daemon_ready");
        assert!(!recovered.escalate);

        let t1 = t0 + 50_000;
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t1,
        )
        .unwrap();
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t1 + 60,
        )
        .unwrap();
        let new_episode = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t1 + 60) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            60, // custom threshold via CLI option
            |_| panic!("must not launch while degraded-ready"),
        )
        .unwrap();
        assert!(new_episode.supervision.degraded);
        assert_eq!(new_episode.supervision.degraded_since, Some(t1));
        assert!(new_episode.escalate);
        assert_eq!(
            read_breaker_state(dir.path()).last_degraded_escalation_since,
            Some(t1)
        );
    }

    #[test]
    fn degraded_flag_never_masks_unhealthy_verdicts() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        // Dead PID with stale ready + degraded status -> repair_failed, degraded=false.
        write_ready_daemon(dir.path(), 999_999, Some(1));
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0 - 1000,
        )
        .unwrap();
        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            true,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(res.verdict, SupervisionVerdict::RepairFailed);
        assert!(!res.supervision.degraded);
        assert_ne!(res.supervision.reason, "daemon_degraded");

        // Record a second failure spanning the threshold so stale status truly qualifies as degraded.
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0 - 100,
        )
        .unwrap();

        // BreakerOpen with stale degraded status -> BreakerOpen (exit 3), never masked.
        write_breaker_state(
            dir.path(),
            &BreakerState {
                attempts: vec![t0 - 30, t0 - 20, t0 - 10],
                ..Default::default()
            },
        )
        .unwrap();
        let breaker_res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            true,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(breaker_res.verdict, SupervisionVerdict::BreakerOpen);
        assert_eq!(breaker_res.exit_code, 3);
        assert!(!breaker_res.supervision.degraded);
        assert_eq!(breaker_res.supervision.reason, "breaker_open");

        // EscalatedChurn with stale degraded status -> EscalatedChurn (exit 4), never masked.
        write_spawn_ring_log(
            dir.path(),
            &[
                SpawnLogEntry {
                    pid: 101,
                    start_ts: t0 - 120,
                    ..Default::default()
                },
                SpawnLogEntry {
                    pid: 102,
                    start_ts: t0 - 90,
                    ..Default::default()
                },
                SpawnLogEntry {
                    pid: 103,
                    start_ts: t0 - 60,
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        let churn_res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            true,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(churn_res.verdict, SupervisionVerdict::EscalatedChurn);
        assert_eq!(churn_res.exit_code, 4);
        assert!(!churn_res.supervision.degraded);
        assert_eq!(churn_res.supervision.reason, "daemon_churn_detected");
    }

    #[test]
    fn degraded_per_reason_isolation_never_combines_unrelated_spikes() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        let t0 = 1_700_000_000u64;
        write_ready_daemon(dir.path(), pid, start);
        let _waiter = WaiterLock::acquire(dir.path()).unwrap();

        // Reason A fails once at t0; Reason B fails once at t0 + 301.
        // Neither reason has count >= 2 spanning 300s -> MUST NOT escalate!
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
            t0,
        )
        .unwrap();
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_DISPATCH,
            t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 1,
        )
        .unwrap();

        let no_esc = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while healthy"),
        )
        .unwrap();
        assert_eq!(no_esc.verdict, SupervisionVerdict::Healthy);
        assert_eq!(no_esc.exit_code, 0);
        assert_eq!(no_esc.supervision.reason, "daemon_ready");
        assert!(!no_esc.supervision.degraded);
        assert!(!no_esc.escalate);
        assert!(!breaker_state_path(dir.path()).exists());

        // Now Reason A fails again at t0 + 301 -> ONLY Reason A qualifies and escalates.
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
            t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 1,
        )
        .unwrap();
        let esc = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 10) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while degraded-ready"),
        )
        .unwrap();
        assert_eq!(esc.verdict, SupervisionVerdict::Healthy);
        assert_eq!(esc.exit_code, 0);
        assert_eq!(esc.supervision.reason, "daemon_degraded");
        assert!(esc.supervision.degraded);
        assert_eq!(esc.supervision.degraded_since, Some(t0));
        assert_eq!(
            esc.supervision.degraded_reasons,
            vec!["gateway_heartbeat".to_string()]
        );
        assert!(esc.escalate);

        // Clearing Reason B independently leaves Reason A degraded without re-escalating.
        crate::gateway::clear_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_DISPATCH,
        )
        .unwrap();
        let after_clear_b = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS + 20) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch while degraded-ready"),
        )
        .unwrap();
        assert!(after_clear_b.supervision.degraded);
        assert_eq!(
            after_clear_b.supervision.degraded_reasons,
            vec!["gateway_heartbeat".to_string()]
        );
        assert!(!after_clear_b.escalate);
    }

    #[test]
    fn degraded_overlapping_reasons_and_partial_clear_dedupe() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        let t0 = 1_700_000_000u64;
        write_ready_daemon(dir.path(), pid, start);
        let _waiter = WaiterLock::acquire(dir.path()).unwrap();

        // Reason A qualifies at [t0, t0+300] -> escalates once.
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0,
        )
        .unwrap();
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
            t0 + DEFAULT_DEGRADED_THRESHOLD_SECS,
        )
        .unwrap();
        let r1 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + DEFAULT_DEGRADED_THRESHOLD_SECS) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch"),
        )
        .unwrap();
        assert!(r1.supervision.degraded);
        assert!(r1.escalate);
        assert_eq!(r1.supervision.degraded_reasons, vec!["vendor_auth"]);

        // Reason B later qualifies at [t0+100, t0+400] while A stays active -> MUST escalate for B.
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
            t0 + 100,
        )
        .unwrap();
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
            t0 + 400,
        )
        .unwrap();
        let r2 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 400) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch"),
        )
        .unwrap();
        assert!(r2.supervision.degraded);
        assert!(
            r2.escalate,
            "newly qualifying overlapping reason B must escalate"
        );
        assert_eq!(
            r2.supervision.degraded_reasons,
            vec!["gateway_heartbeat", "vendor_auth"]
        );

        // Partial clear: A clears while B stays active -> B MUST NOT re-escalate.
        crate::gateway::clear_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_VENDOR_AUTH,
        )
        .unwrap();
        let r3 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 410) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch"),
        )
        .unwrap();
        assert!(r3.supervision.degraded);
        assert!(
            !r3.escalate,
            "partial clear of A must not re-escalate still-active reason B"
        );
        assert_eq!(r3.supervision.degraded_reasons, vec!["gateway_heartbeat"]);

        // Full recovery clears escalation marker; later recurrence of B escalates once.
        crate::gateway::clear_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
        )
        .unwrap();
        let r4 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 420) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch"),
        )
        .unwrap();
        assert!(!r4.supervision.degraded);
        assert!(!r4.escalate);
        assert!(read_breaker_state(dir.path())
            .degraded_escalations
            .is_empty());

        let t2 = t0 + 1000;
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
            t2,
        )
        .unwrap();
        crate::gateway::record_daemon_degraded_reason(
            dir.path(),
            crate::gateway::DEGRADED_REASON_GATEWAY_HEARTBEAT,
            t2 + 300,
        )
        .unwrap();
        let r5 = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t2 + 300) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch"),
        )
        .unwrap();
        assert!(r5.supervision.degraded);
        assert!(r5.escalate, "new episode of B after recovery must escalate");
    }

    #[test]
    fn degraded_since_zero_never_qualifies_or_escalates() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        let t0 = 1_700_000_000u64;
        write_ready_daemon(dir.path(), pid, start);
        let _waiter = WaiterLock::acquire(dir.path()).unwrap();

        let mut st = read_daemon_status(dir.path()).unwrap();
        st.degraded_reason_states.insert(
            crate::gateway::DEGRADED_REASON_INBOX_WRITE.to_string(),
            crate::gateway::DegradedReasonState {
                since: 0,
                last_failure_at: t0,
                failure_count: 5,
            },
        );
        st.degraded_since = Some(0);
        st.degraded_last_failure_at = Some(t0);
        st.degraded_failure_count = 5;
        st.degraded_reasons = vec![crate::gateway::DEGRADED_REASON_INBOX_WRITE.to_string()];
        write_daemon_status(dir.path(), &st).unwrap();

        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            t0 * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("must not launch"),
        )
        .unwrap();
        assert_eq!(res.verdict, SupervisionVerdict::Healthy);
        assert_eq!(res.exit_code, 0);
        assert!(!res.supervision.degraded);
        assert!(!res.escalate);
        assert!(!breaker_state_path(dir.path()).exists());
    }

    #[test]
    fn proxy_auth_degraded_unions_coexisting_reasons() {
        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        let mut states = BTreeMap::new();
        states.insert(
            DEGRADED_REASON_PROXY_AUTH.to_string(),
            crate::gateway::DegradedReasonState {
                since: t0,
                last_failure_at: t0 + 10,
                failure_count: 2,
            },
        );
        states.insert(
            crate::gateway::DEGRADED_REASON_INBOX_WRITE.to_string(),
            crate::gateway::DegradedReasonState {
                since: t0 + 5,
                last_failure_at: t0 + 20,
                failure_count: 3,
            },
        );
        let st = crate::gateway::DaemonStatus {
            status: "stopped".to_string(),
            pid: 42_424,
            pid_start_time: Some(111),
            session_id: Some("sess-union".to_string()),
            auth_mode: None,
            ready_at: None,
            updated_at: "2026-12-21T00:00:00Z".to_string(),
            degraded_since: Some(t0),
            degraded_last_failure_at: Some(t0 + 20),
            degraded_failure_count: 5,
            degraded_reasons: vec![
                crate::gateway::DEGRADED_REASON_VENDOR_AUTH.to_string(),
                DEGRADED_REASON_PROXY_AUTH.to_string(),
                crate::gateway::DEGRADED_REASON_INBOX_WRITE.to_string(),
            ],
            degraded_reason_states: states,
        };
        write_daemon_status(dir.path(), &st).unwrap();

        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            true,
            0,
            (t0 + 30) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("dry-run must not launch"),
        )
        .unwrap();
        assert!(!res.supervision.daemon_healthy);
        assert!(res.supervision.degraded);
        assert_eq!(res.supervision.degraded_since, Some(t0));
        assert_eq!(
            res.supervision.degraded_reasons,
            vec![
                crate::gateway::DEGRADED_REASON_INBOX_WRITE.to_string(),
                DEGRADED_REASON_PROXY_AUTH.to_string(),
                crate::gateway::DEGRADED_REASON_VENDOR_AUTH.to_string(),
            ]
        );
    }

    #[test]
    fn proxy_auth_simulated_relaunch_hook_check_and_breaker_escalation() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let dir = TempDir::new().unwrap();
        let t0 = 1_700_000_000u64;
        // Simulate initial daemon exit on CONNECT 407 from PID 1000.
        let initial_status = crate::gateway::DaemonStatus {
            status: "stopped".to_string(),
            pid: 1000,
            pid_start_time: Some(100),
            session_id: Some("sess-live-407".to_string()),
            auth_mode: None,
            ready_at: None,
            updated_at: "2026-12-21T00:00:00Z".to_string(),
            degraded_since: None,
            degraded_last_failure_at: None,
            degraded_failure_count: 0,
            degraded_reasons: Vec::new(),
            degraded_reason_states: BTreeMap::new(),
        };
        crate::gateway::record_daemon_status_with_degraded_reason_for_test(
            dir.path(),
            &initial_status,
            DEGRADED_REASON_PROXY_AUTH,
            t0,
        )
        .unwrap();

        let next_pid = Arc::new(AtomicU32::new(2000));
        let mut last_verdict = None;
        for i in 0..MAX_RELAUNCHES_PER_WINDOW {
            let tick_secs = t0 + 60 * (i as u64 + 1);
            let dir_for_launch = dir.path().to_path_buf();
            let pid_seq = Arc::clone(&next_pid);
            let res = evaluate_combined_hook_with_launcher_and_options(
                dir.path(),
                120,
                false,
                0,
                tick_secs * 1000,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                move |_| {
                    // Simulate stale-env respawn exiting immediately on 407 with a new PID.
                    let pid = pid_seq.fetch_add(1, Ordering::SeqCst);
                    let st = crate::gateway::DaemonStatus {
                        status: "stopped".to_string(),
                        pid,
                        pid_start_time: Some(pid as u64),
                        session_id: Some("sess-live-407".to_string()),
                        auth_mode: None,
                        ready_at: None,
                        updated_at: "2026-12-21T00:01:00Z".to_string(),
                        degraded_since: None,
                        degraded_last_failure_at: None,
                        degraded_failure_count: 0,
                        degraded_reasons: Vec::new(),
                        degraded_reason_states: BTreeMap::new(),
                    };
                    crate::gateway::record_daemon_status_with_degraded_reason_for_test(
                        &dir_for_launch,
                        &st,
                        DEGRADED_REASON_PROXY_AUTH,
                        tick_secs,
                    )?;
                    Ok(())
                },
            )
            .unwrap();
            assert!(!res.supervision.daemon_healthy);
            assert!(res.supervision.degraded);
            assert_eq!(res.supervision.degraded_since, Some(t0));
            assert_eq!(
                res.supervision.degraded_reasons,
                vec![DEGRADED_REASON_PROXY_AUTH.to_string()]
            );
            last_verdict = Some(res);
        }

        // Next live tick must trip breaker_open while keeping proxy_auth degraded & original since.
        let escalated = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            (t0 + 60 * (MAX_RELAUNCHES_PER_WINDOW as u64 + 1)) * 1000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| panic!("breaker_open must not launch another stale daemon"),
        )
        .unwrap();
        assert_eq!(escalated.verdict, SupervisionVerdict::BreakerOpen);
        assert!(escalated.escalate);
        assert!(!escalated.supervision.daemon_healthy);
        assert!(escalated.supervision.breaker_open);
        assert!(escalated.supervision.degraded);
        assert_eq!(escalated.supervision.degraded_since, Some(t0));
        assert_eq!(
            escalated.supervision.degraded_reasons,
            vec![DEGRADED_REASON_PROXY_AUTH.to_string()]
        );
        assert_eq!(
            last_verdict.unwrap().verdict,
            SupervisionVerdict::RepairFailed
        );

        let st = read_daemon_status(dir.path()).unwrap();
        let pa = st
            .degraded_reason_states
            .get(DEGRADED_REASON_PROXY_AUTH)
            .expect("proxy_auth state must remain recorded");
        assert_eq!(pa.since, t0, "original since must persist across PIDs");
        assert_eq!(
            pa.failure_count,
            MAX_RELAUNCHES_PER_WINDOW as u64 + 1,
            "each consecutive 407 exit must increment failure_count"
        );
    }

    #[test]
    fn waiter_relaunches_on_wake_rearm_and_sets_json_flag() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_ready_daemon(dir.path(), pid, start);

        let waiter_launched = Cell::new(false);
        let res = evaluate_combined_hook_with_launchers_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
            |_| {
                waiter_launched.set(true);
                Ok(())
            },
        )
        .unwrap();

        assert!(waiter_launched.get(), "WakeRearm must relaunch waiter");
        assert!(res.waiter_relaunched);
        assert_eq!(
            res.wake,
            HookDecision::WakeRearm {
                reason: "waiter_gone_empty_inbox".to_string()
            }
        );
        let json: serde_json::Value = serde_json::to_value(&res).unwrap();
        assert_eq!(
            json.get("waiter_relaunched"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn waiter_not_relaunched_when_alive_in_flight_grace_or_wake_delivery() {
        let t0_ms = 1_700_000_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);

        // Case 1: waiter alive
        {
            let dir = TempDir::new().unwrap();
            write_ready_daemon(dir.path(), pid, start);
            let _lock = WaiterLock::acquire(dir.path()).unwrap();
            let launched = Cell::new(false);
            let res = evaluate_combined_hook_with_launchers_and_options(
                dir.path(),
                120,
                false,
                0,
                t0_ms,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
                |_| {
                    launched.set(true);
                    Ok(())
                },
            )
            .unwrap();
            assert!(!launched.get());
            assert!(!res.waiter_relaunched);
            let json: serde_json::Value = serde_json::to_value(&res).unwrap();
            assert!(json.get("waiter_relaunched").is_none());
        }

        // Case 2: in_flight_grace
        {
            let dir = TempDir::new().unwrap();
            write_ready_daemon(dir.path(), pid, start);
            let mut writer = InboxWriter::open(dir.path()).unwrap();
            writer.append_message(&sample_msg("m1")).unwrap();
            crate::inbox::set_in_flight(dir.path(), 1, 1, t0_ms - 10_000).unwrap();
            let launched = Cell::new(false);
            let res = evaluate_combined_hook_with_launchers_and_options(
                dir.path(),
                120,
                false,
                0,
                t0_ms,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
                |_| {
                    launched.set(true);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                res.wake,
                HookDecision::Silent {
                    reason: "in_flight_grace".to_string()
                }
            );
            assert!(!launched.get());
            assert!(!res.waiter_relaunched);
        }

        // Case 3: WakeDelivery (unread events, no waiter)
        {
            let dir = TempDir::new().unwrap();
            write_ready_daemon(dir.path(), pid, start);
            let mut writer = InboxWriter::open(dir.path()).unwrap();
            writer.append_message(&sample_msg("m1")).unwrap();
            let launched = Cell::new(false);
            let res = evaluate_combined_hook_with_launchers_and_options(
                dir.path(),
                120,
                false,
                0,
                t0_ms,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
                |_| {
                    launched.set(true);
                    Ok(())
                },
            )
            .unwrap();
            assert!(matches!(res.wake, HookDecision::WakeDelivery { .. }));
            assert!(!launched.get());
            assert!(!res.waiter_relaunched);
        }
    }

    #[test]
    fn waiter_not_relaunched_in_dry_run_or_concurrent_tick() {
        let t0_ms = 1_700_000_000_000u64;
        let pid = std::process::id();
        let start = process_start_time(pid);

        // dry_run
        {
            let dir = TempDir::new().unwrap();
            write_ready_daemon(dir.path(), pid, start);
            let launched = Cell::new(false);
            let res = evaluate_combined_hook_with_launchers_and_options(
                dir.path(),
                120,
                true,
                0,
                t0_ms,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
                |_| {
                    launched.set(true);
                    Ok(())
                },
            )
            .unwrap();
            assert!(res.dry_run);
            assert!(!launched.get());
            assert!(!res.waiter_relaunched);
        }

        // concurrent_tick
        {
            let dir = TempDir::new().unwrap();
            write_ready_daemon(dir.path(), pid, start);
            let _guard = TickLockGuard::try_acquire(dir.path()).unwrap().unwrap();
            let launched = Cell::new(false);
            let res = evaluate_combined_hook_with_launchers_and_options(
                dir.path(),
                120,
                false,
                0,
                t0_ms,
                DEFAULT_TICK_CADENCE_SECS,
                DEFAULT_DEGRADED_THRESHOLD_SECS,
                |_| Ok(()),
                |_| {
                    launched.set(true);
                    Ok(())
                },
            )
            .unwrap();
            assert!(res.concurrent_tick);
            assert!(!launched.get());
            assert!(!res.waiter_relaunched);
        }
    }

    #[test]
    fn waiter_relaunch_failure_is_non_fatal() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_ready_daemon(dir.path(), pid, start);

        let res = evaluate_combined_hook_with_launchers_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
            |_| anyhow::bail!("simulated spawn error"),
        )
        .unwrap();

        assert_eq!(res.verdict, SupervisionVerdict::Healthy);
        assert!(!res.waiter_relaunched);
    }

    #[test]
    fn open_waiter_log_creates_private_dir_and_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let _file = open_waiter_log(dir.path()).unwrap();
        let log_dir_mode = std::fs::metadata(dir.path().join(WAITER_LOG_DIR))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let log_file_mode = std::fs::metadata(waiter_log_path(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(log_dir_mode, 0o700, "logs dir must have exact mode 0700");
        assert_eq!(log_file_mode, 0o600, "waiter.log must have exact mode 0600");

        // Existing overly-permissive dir/file are tightened to 0700/0600 on reopen.
        std::fs::set_permissions(
            dir.path().join(WAITER_LOG_DIR),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            waiter_log_path(dir.path()),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let _file2 = open_waiter_log(dir.path()).unwrap();
        assert_eq!(
            std::fs::metadata(dir.path().join(WAITER_LOG_DIR))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(waiter_log_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn waiter_not_relaunched_when_supervisor_waiter_lock_held() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_ready_daemon(dir.path(), pid, start);
        let _sup_lock = try_flock_exclusive(&dir.path().join(SUPERVISOR_WAITER_LOCK_FILE))
            .unwrap()
            .expect("should acquire supervisor waiter lock");

        let launched = Cell::new(false);
        let res = evaluate_combined_hook_with_launchers_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
            |_| {
                launched.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!launched.get(), "must not steal lock from supervise-waiter");
        assert!(!res.waiter_relaunched);
    }

    #[test]
    fn legacy_wrapper_does_not_relaunch_waiter_or_set_flag() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = process_start_time(pid);
        write_ready_daemon(dir.path(), pid, start);
        let res = evaluate_combined_hook_with_launcher_and_options(
            dir.path(),
            120,
            false,
            0,
            1_700_000_000_000,
            DEFAULT_TICK_CADENCE_SECS,
            DEFAULT_DEGRADED_THRESHOLD_SECS,
            |_| Ok(()),
        )
        .unwrap();
        assert!(!res.waiter_relaunched);
        let json: serde_json::Value = serde_json::to_value(&res).unwrap();
        assert!(json.get("waiter_relaunched").is_none());
    }

    #[test]
    fn combined_hook_verdict_waiter_relaunched_serde_backcompat() {
        let legacy_json = r#"{"verdict":"healthy","exit_code":0,"escalate":false,"supervision":{"verdict":"healthy","daemon_healthy":true,"breaker_open":false,"attempts_in_window":0,"churn_detected":false,"reason":"daemon_ready"},"wake":{"action":"wake_rearm","reason":"waiter_gone_empty_inbox"}}"#;
        let decoded: CombinedHookVerdict = serde_json::from_str(legacy_json).unwrap();
        assert!(!decoded.waiter_relaunched);
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert_eq!(
            reencoded, legacy_json,
            "false waiter_relaunched must be omitted to keep JSON byte-compatible"
        );
    }
}
