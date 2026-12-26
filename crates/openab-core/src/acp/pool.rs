use crate::acp::connection::{AcpConnection, SessionActivity};
use crate::acp::protocol::ConfigOption;
use crate::config::AgentConfig;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;
use tracing::{info, warn};

/// Error substrings produced by `AcpConnection::send_request` that indicate a
/// transient failure worth preserving the session ID for retry, as opposed to
/// a permanent agent-side rejection.
const TRANSIENT_LOAD_ERRORS: &[&str] = &["timeout waiting for", "channel closed"];

/// Combined state protected by a single lock to prevent deadlocks.
/// Lock ordering: never await a per-connection mutex while holding `state`.
struct PoolState {
    /// Active connections: thread_key → AcpConnection handle.
    active: HashMap<String, Arc<Mutex<AcpConnection>>>,
    /// Lock-free cancel handles: thread_key → (stdin, session_id).
    /// Stored separately so cancel can work without locking the connection.
    cancel_handles: HashMap<String, CancelHandle>,
    /// Lock-free facade tokens: thread_key → the exact `OPENAB_SESSION_TOKEN` minted for the
    /// connection currently under that key. Stored here, not just inside the connection, so hung
    /// eviction can revoke the exact token **synchronously** — the `AcpConnection` DropGuard that
    /// normally revokes it cannot fire while a hung streaming task still holds an Arc of the
    /// connection, and `AcpTunnelSource` authorizes by channel alone, so an un-revoked predecessor
    /// token would keep reaching whatever tunnel a successor registers for that channel (F3).
    #[cfg(feature = "acp-mcp")]
    facade_tokens: HashMap<String, String>,
    /// Lock-free activity handles for hung-session detection without the connection mutex.
    activity: HashMap<String, Arc<SessionActivity>>,
    /// Child process-group ids, captured at insert time so hung eviction can
    /// kill the agent process without ever locking the connection.
    pgids: HashMap<String, i32>,
    /// Suspended sessions: thread_key → ACP sessionId.
    /// Used at runtime to decide which thread can be resumed via `session/load`
    /// because it no longer has a live in-memory connection.
    suspended: HashMap<String, String>,
    /// Persisted resumable sessions: thread_key → ACP sessionId.
    /// Includes both suspended sessions and active sessions so a process restart
    /// can recover any live thread via `session/load`.
    persisted: HashMap<String, String>,
    /// Serializes create/resume work per thread so rapid same-thread requests
    /// cannot race each other into duplicate `session/load` attempts.
    creating: HashMap<String, Arc<Mutex<()>>>,
    /// Per-thread `[[ws:...]]` workspace: thread_key → canonical workspace path.
    /// It belongs to the thread, not to one ACP session: it survives suspend/resume and hung or
    /// idle eviction (ADR control-directives §3.1), and outranks a new `[[ws:...]]` in
    /// `get_or_create`. Only [`SessionPool::reset_session`] (`/reset`) forgets it.
    session_workdirs: HashMap<String, String>,
}

pub struct SessionPool {
    state: RwLock<PoolState>,
    config: AgentConfig,
    max_sessions: usize,
    /// Force-evict sessions stuck in-flight longer than this threshold
    /// (`prompt_hard_timeout_secs + hung_grace_secs`, wired in main.rs).
    hung_threshold_secs: u64,
    mapping_path: PathBuf,
    meta_path: PathBuf,
    default_config_options: HashMap<String, String>,
    /// Fail session creation when a default config option is not applied.
    strict_default_config_options: bool,
    #[cfg(feature = "acp-mcp")]
    session_registrar: Option<Arc<dyn crate::acp_mcp::SessionTokenRegistrar>>,
    #[cfg(feature = "acp-mcp")]
    facade_url: Option<String>,
}

type CancelHandle = (Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>, String);
type ActiveSnapshot = Vec<(String, Arc<Mutex<AcpConnection>>)>;
type EvictionCandidate = (String, Arc<Mutex<AcpConnection>>, Instant, Option<String>);

fn remove_if_same_handle<T>(
    map: &mut HashMap<String, Arc<Mutex<T>>>,
    key: &str,
    expected: &Arc<Mutex<T>>,
) -> Option<Arc<Mutex<T>>> {
    let should_remove = map
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, expected));
    if should_remove {
        map.remove(key)
    } else {
        None
    }
}

fn get_or_insert_gate(map: &mut HashMap<String, Arc<Mutex<()>>>, key: &str) -> Arc<Mutex<()>> {
    map.entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Returns true when a session should be treated as stale during idle cleanup.
fn classify_idle(last_active: Instant, alive: bool, cutoff: Instant) -> bool {
    last_active < cutoff || !alive
}

/// Returns true when a locked, in-flight session has exceeded the hung threshold.
fn classify_hung(
    in_flight: bool,
    last_active_age: std::time::Duration,
    threshold: std::time::Duration,
) -> bool {
    in_flight && last_active_age > threshold
}

/// Emit the force-evict warning with **both** ids redacted.
///
/// `key` is a pool key `<platform>:<channel_id>` (`acp_<uuid>`) and `session_id` is `sess_<uuid>`;
/// either resumes the session, so both are credentials. Extracted from the loop in `cleanup_idle`
/// so the redaction can be exercised by a test for real — R1 redacted the sites it enumerated and
/// this force-evict site was outside that list, logging both ids raw.
fn warn_force_evicting_hung(key: &str, session_id: Option<&str>, age_secs: u64, threshold_secs: u64) {
    warn!(
        thread_id = %crate::redact::redact_session_ids(key),
        session_id = %session_id.map(crate::redact::redact_session_ids).unwrap_or_default(),
        age_secs,
        threshold_secs,
        "force-evicting hung session"
    );
}

/// Name of the env var that tells an agent process which thread (pool key) it serves.
const THREAD_KEY_ENV: &str = "OPENAB_THREAD_KEY";

/// openab's own variables for a newly spawned agent process: [`THREAD_KEY_ENV`] set to the pool
/// key the process serves. `AcpConnection::spawn` applies them after `[agent].env` and
/// `inherit_env`, so a configured value cannot override them, and leaves them out of its
/// operator-env warning.
///
/// Invariant: a process is inserted into `active` only under the key it was spawned for and is
/// never re-keyed, so one process serves exactly one conversation and a value fixed at spawn
/// time stays correct. If the pool ever multiplexes conversations onto one process, this must
/// move to a per-prompt mechanism.
///
/// Tools the agent launches (for example a per-chat memory MCP server) can scope themselves to
/// the conversation from it, instead of trusting a thread id supplied by the model.
///
/// The value is the raw pool key, and `docs/config-reference.md` commits to that: the value for a
/// given pool key will not change form. For ACP conversations the key embeds the session's
/// `acp_<uuid>` channel id, which is enough to resume the session (see [`crate::redact`]), so the
/// docs tell consumers to store a hash of it rather than the raw value.
fn agent_runtime_env(thread_id: &str) -> HashMap<String, String> {
    HashMap::from([(THREAD_KEY_ENV.to_string(), thread_id.to_string())])
}

/// Returns true when `candidate_last_active` is a better eviction target than `current_oldest`.
fn better_candidate(current_oldest: Option<Instant>, candidate_last_active: Instant) -> bool {
    match current_oldest {
        Some(oldest) => candidate_last_active < oldest,
        None => true,
    }
}

/// Prepare facade browser capabilities for one session: write the agent's facade MCP entry, and
/// mint its session token **only if that write succeeded**.
///
/// The token is useless without the config. The file carries
/// `Authorization: Bearer ${OPENAB_SESSION_TOKEN}`, and it is the artifact the OPERATOR wires in
/// — since D-15 openab writes only `.openab/mcp-facade.json`, which no agent reads on its own, so
/// the import or `--mcp-config` flag is what actually points the agent at the facade. The ordering
/// still holds for a narrower reason: if openab cannot even author that file, the session has no
/// path to the facade it could be wired to, and minting regardless would register a live
/// credential for a session that cannot use it and leave it valid until eviction, while the
/// failure showed up only as a warning. Returning `None` keeps the session running without
/// browser capabilities, which is the honest description of what actually happened.
#[cfg(feature = "acp-mcp")]
async fn setup_facade_session(
    workdir: &str,
    facade_url: &str,
    channel_id: &str,
    registrar: &Arc<dyn crate::acp_mcp::SessionTokenRegistrar>,
) -> Option<String> {
    match crate::acp_mcp::write_facade_mcp_config(workdir, facade_url).await {
        Ok(()) => Some(registrar.mint(channel_id)),
        Err(e) => {
            tracing::error!(
                workdir, error = %e,
                "facade mcp config write failed — starting this session WITHOUT browser \
                 capabilities and not minting a session token that could never be presented"
            );
            None
        }
    }
}

/// Remove every non-`active` pool entry for `key`, except its creating gate and its workspace.
///
/// The single implementation for hung eviction, [`SessionPool::discard_session`] and (through
/// [`purge_for_reset`]) [`SessionPool::reset_session`]; the latter two remove `active` themselves.
/// It used to be a second copy of the same list, which is how reset and eviction could drift — and
/// the lines most likely to be lost from a copy are the ones below, because they say *not* to
/// remove something.
///
/// Hung eviction must NOT leave the session resumable: the old streaming task still holds an Arc
/// clone of the connection, so the agent process may be alive and mid-turn. If the session id
/// stayed in `suspended`/`persisted`, the next message would `session/load` the same session while
/// the old process still owns an in-flight turn.
fn purge_session_entries(state: &mut PoolState, key: &str) {
    state.cancel_handles.remove(key);
    state.activity.remove(key);
    state.pgids.remove(key);
    state.suspended.remove(key);
    state.persisted.remove(key);
    // Do NOT remove the creating gate: it is concurrency control, not session
    // state. Removing it while a holder still owns the old gate Arc would let
    // a concurrent get_or_create mint a fresh gate and run two creations for
    // the same key.
    //
    // Do NOT remove `session_workdirs` either: the workspace belongs to the thread (see the field
    // doc). Without it the replacement session starts in the default `working_dir`.
}

/// [`purge_session_entries`], plus the thread's workspace: the `/reset` path.
fn purge_for_reset(state: &mut PoolState, key: &str) {
    purge_session_entries(state, key);
    state.session_workdirs.remove(key);
}

/// Escalating kill for a hung agent's process group: wait 10s after the
/// session/cancel attempt, SIGTERM, wait 2s, SIGKILL. Mirrors
/// `AcpConnection::kill_process_group`, which cannot run here because the
/// hung task never drops its connection Arc.
async fn kill_pgid_after_grace(pgid: Option<i32>) {
    let Some(pgid) = pgid.filter(|p| *p > 0) else {
        return;
    };
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        // No process-group kill on non-unix; rely on AcpConnection::Drop's
        // Windows handling if/when the hung task eventually unwinds.
        let _ = pgid;
    }
}

/// Remove a hung session from all pool maps. Returns true if the exact
/// connection captured at classification time was still registered; when a
/// fresh replacement exists for the key, nothing is touched.
fn apply_hung_eviction(
    state: &mut PoolState,
    key: &str,
    expected: &Arc<Mutex<AcpConnection>>,
) -> bool {
    if remove_if_same_handle(&mut state.active, key, expected).is_none() {
        return false;
    }
    purge_session_entries(state, key);
    true
}

/// Record `token` as the facade token for `key`, revoking whatever token it supersedes.
///
/// A superseded token belongs to a predecessor connection under the same key. Its `AcpConnection`
/// DropGuard normally revokes it, but if that predecessor is hung (a stuck streaming task still
/// holds an Arc) the guard never fires — so revoking the superseded token here is what stops it
/// staying valid for the channel after a successor takes over (F3). Revocation is by exact token
/// and idempotent, so overlapping with the guard on a clean replacement is harmless.
#[cfg(feature = "acp-mcp")]
fn install_facade_token(
    state: &mut PoolState,
    key: &str,
    token: String,
    registrar: Option<&Arc<dyn crate::acp_mcp::SessionTokenRegistrar>>,
) {
    if let Some(superseded) = state.facade_tokens.insert(key.to_string(), token) {
        if let Some(registrar) = registrar {
            registrar.revoke(&superseded);
        }
    }
}

/// Revoke and forget the facade token recorded for `key`, if any.
///
/// Called from every path that removes a connection from `active` (hung eviction, idle eviction,
/// reset, suspend). On the clean paths the connection also drops and its guard revokes the same
/// token — idempotent — but the hung path is the one that needs this: the guard cannot fire while
/// the hung task holds an Arc, so without a synchronous revoke here the token outlives the eviction
/// and `AcpTunnelSource` (channel-only authorization) would let the hung predecessor reach a
/// successor's tunnel (F3). `purge_session_entries` deliberately does NOT touch `facade_tokens`, so
/// this can run *after* `apply_hung_eviction` and still find the token to revoke.
#[cfg(feature = "acp-mcp")]
fn revoke_facade_token_for_key(
    state: &mut PoolState,
    key: &str,
    registrar: Option<&Arc<dyn crate::acp_mcp::SessionTokenRegistrar>>,
) {
    if let Some(token) = state.facade_tokens.remove(key) {
        if let Some(registrar) = registrar {
            registrar.revoke(&token);
        }
    }
}

impl SessionPool {
    pub fn new(
        config: AgentConfig,
        max_sessions: usize,
        hung_threshold_secs: u64,
        default_config_options: HashMap<String, String>,
    ) -> Self {
        let openab_dir = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp"))
            .join(".openab");
        Self::new_in(
            config,
            max_sessions,
            hung_threshold_secs,
            default_config_options,
            openab_dir,
        )
    }

    /// [`Self::new`] with the `thread_map.json` / `session_meta.json` directory given explicitly.
    pub(crate) fn new_in(
        config: AgentConfig,
        max_sessions: usize,
        hung_threshold_secs: u64,
        default_config_options: HashMap<String, String>,
        openab_dir: PathBuf,
    ) -> Self {
        let _ = std::fs::create_dir_all(&openab_dir);
        let mapping_path = openab_dir.join("thread_map.json");
        let meta_path = openab_dir.join("session_meta.json");
        let mut suspended = Self::load_mapping(&mapping_path);
        let mut session_workdirs = Self::load_mapping(&meta_path);
        cleanup_legacy_telegram_mappings(
            &openab_dir,
            &mapping_path,
            &meta_path,
            &mut suspended,
            &mut session_workdirs,
        );
        cleanup_legacy_slack_mappings(
            &openab_dir,
            &mapping_path,
            &meta_path,
            &mut suspended,
            &mut session_workdirs,
        );
        Self {
            state: RwLock::new(PoolState {
                active: HashMap::new(),
                cancel_handles: HashMap::new(),
                #[cfg(feature = "acp-mcp")]
                facade_tokens: HashMap::new(),
                activity: HashMap::new(),
                pgids: HashMap::new(),
                persisted: suspended.clone(),
                suspended,
                creating: HashMap::new(),
                session_workdirs,
            }),
            config,
            max_sessions,
            hung_threshold_secs,
            mapping_path,
            meta_path,
            default_config_options,
            strict_default_config_options: false,
            #[cfg(feature = "acp-mcp")]
            session_registrar: None,
            #[cfg(feature = "acp-mcp")]
            facade_url: None,
        }
    }

    /// Verify `default_config_options` after `session/set_config_option`
    /// (`[pool] strict_default_config_options`). Default: off.
    pub fn with_strict_default_config_options(mut self, strict: bool) -> Self {
        self.strict_default_config_options = strict;
        self
    }

    /// True when `[agent].session_new_meta` enables Kiro workflows.
    pub fn workflows_enabled(&self) -> bool {
        crate::config::meta_enables_workflows(self.config.session_new_meta.as_ref())
    }

    /// Wire the facade session-token registrar + facade URL, set by the root
    /// when `[mcp]` is running. With both present the pool does its half: mints
    /// one token per session, injects it as `OPENAB_SESSION_TOKEN` in the agent
    /// process env, and writes the static facade MCP entry once per workdir.
    ///
    /// That is necessary but NOT sufficient for browser capabilities to route
    /// through the facade. The operator must still put the written entry in front
    /// of the agent, and a `type:acp` server must actually attach over `/acp` —
    /// admission is that transport auth, not a config allowlist (D-29 removed
    /// `[[mcp.acp_servers]]`, reversing D-20).
    #[cfg(feature = "acp-mcp")]
    pub fn with_facade_sessions(
        mut self,
        registrar: Option<Arc<dyn crate::acp_mcp::SessionTokenRegistrar>>,
        facade_url: Option<String>,
    ) -> Self {
        self.session_registrar = registrar;
        self.facade_url = facade_url;
        self
    }

    fn load_mapping(path: &Path) -> HashMap<String, String> {
        match std::fs::read_to_string(path) {
            Ok(data) => serde_json::from_str(&data).unwrap_or_else(|e| {
                warn!(path = %path.display(), error = %e, "corrupt mapping file, starting fresh");
                HashMap::new()
            }),
            Err(_) => HashMap::new(),
        }
    }

    fn save_mapping(&self, persisted: &HashMap<String, String>) {
        write_json_map(&self.mapping_path, persisted, "thread mapping");
    }

    fn save_meta(&self, workdirs: &HashMap<String, String>) {
        write_json_map(&self.meta_path, workdirs, "session metadata");
    }

    /// Check if session state exists for this thread (active, suspended, or persisted).
    #[allow(dead_code)]
    pub async fn has_active_session(&self, thread_id: &str) -> bool {
        let state = self.state.read().await;
        // Any of these means the thread already has session state.
        if state.suspended.contains_key(thread_id) || state.persisted.contains_key(thread_id) {
            return true;
        }
        if let Some(conn) = state.active.get(thread_id) {
            match conn.try_lock() {
                Ok(c) => return c.alive(),
                Err(_) => return true, // lock held = connection busy streaming = alive
            }
        }
        false
    }

    fn task_marker(&self, key: &str) -> PathBuf {
        self.mapping_path
            .with_file_name(format!("task-{}.pending", super::task::tag(key)))
    }

    fn check_task_fence(&self, key: &str) -> Result<()> {
        let marker = self.task_marker(key);
        if marker
            .try_exists()
            .map_err(|_| super::task::FenceError::new(&marker, "marker_check_failed"))?
        {
            return Err(super::task::FenceError::new(&marker, "pending_recovery").into());
        }
        Ok(())
    }

    pub async fn get_or_create(
        &self,
        thread_id: &str,
        working_dir_override: Option<&str>,
    ) -> Result<bool> {
        let create_gate = {
            let mut state = self.state.write().await;
            get_or_insert_gate(&mut state.creating, thread_id)
        };
        let _create_guard = create_gate.lock().await;

        let (existing, saved_session_id) = {
            let state = self.state.read().await;
            (
                state.active.get(thread_id).cloned(),
                state.suspended.get(thread_id).cloned(),
            )
        };

        let had_existing = existing.is_some();
        let mut saved_session_id = saved_session_id;
        if let Some(conn) = existing.clone() {
            // Never await the existing connection's mutex here: we hold the
            // per-thread creating gate, so blocking on a hung connection would
            // permanently jam ALL future messages for this thread_id (F1).
            // Lock held = busy streaming = alive (same convention as
            // has_active_session); cleanup_idle owns hung recovery.
            let Ok(conn) = conn.try_lock() else {
                return Ok(false);
            };
            self.check_task_fence(thread_id)?;
            if conn.alive() {
                return Ok(false);
            }
            if saved_session_id.is_none() {
                saved_session_id = conn.acp_session_id.clone();
            }
        }

        self.check_task_fence(thread_id)?;

        // Snapshot active handles so we can inspect them outside the state lock.
        let snapshot: Vec<(String, Arc<Mutex<AcpConnection>>)> = {
            let state = self.state.read().await;
            state
                .active
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };

        let mut eviction_candidate: Option<EvictionCandidate> = None;
        let mut skipped_locked_candidates = 0usize;
        for (key, conn) in snapshot {
            if key == thread_id {
                continue;
            }
            let conn_handle = Arc::clone(&conn);
            let Ok(conn) = conn.try_lock() else {
                skipped_locked_candidates += 1;
                continue;
            };
            let candidate = (
                key,
                conn_handle,
                conn.last_active,
                conn.acp_session_id.clone(),
            );
            if better_candidate(
                eviction_candidate.as_ref().map(|(_, _, t, _)| *t),
                candidate.2,
            ) {
                eviction_candidate = Some(candidate);
            }
        }

        // Resolve effective working directory: stored per-session > explicit override > global config.
        // Stored value has highest priority to enforce immutability (ADR §4.5).
        let stored_workdir = {
            let state = self.state.read().await;
            state.session_workdirs.get(thread_id).cloned()
        };

        let effective_workdir = if let Some(stored) = stored_workdir {
            if working_dir_override.is_some_and(|wd| wd != stored) {
                // A fresh session after an eviction rebuild: the thread already has a workspace.
                warn!(
                    thread_id = %crate::redact::redact_session_ids(thread_id),
                    "ignoring [[ws:]] directive: the thread keeps its stored workspace until /reset"
                );
            }
            stored
        } else if let Some(wd) = working_dir_override {
            wd.to_string()
        } else {
            self.config.working_dir.clone()
        };

        // Browser capabilities for an `acp:` session come from the OAB MCP Facade and nowhere
        // else: mint a per-session token (it rides the agent spawn below as OPENAB_SESSION_TOKEN)
        // and write the static facade entry before the agent boots. The returned guard revokes
        // that token when this connection is dropped, on any evict path.
        //
        // There is no transport fallback. Without `[mcp]` the root wires no registrar, and the
        // session simply starts without browser capabilities — which is the honest outcome and is
        // reported once at startup rather than being silently substituted per session.
        #[cfg(feature = "acp-mcp")]
        let mut session_token: Option<String> = None;
        #[cfg(feature = "acp-mcp")]
        let facade_token_guard: Option<tokio_util::sync::DropGuard> = match (
            thread_id.strip_prefix("acp:"),
            self.session_registrar.as_ref(),
            self.facade_url.as_ref(),
        ) {
            (Some(channel_id), Some(registrar), Some(facade_url)) => {
                match setup_facade_session(&effective_workdir, facade_url, channel_id, registrar)
                    .await
                {
                    Some(token) => {
                        session_token = Some(token.clone());
                        info!(thread_id = %crate::redact::redact_session_ids(thread_id), "session token minted for facade browser capabilities");
                        // The guard carries the TOKEN it minted, not the channel. A replaced
                        // session's teardown runs after its successor has already re-minted for
                        // the same channel, so revoking by channel would strip the live token and
                        // silently cut the new agent off from the facade; revoking this exact
                        // token is a no-op by then (R1).
                        let ct = tokio_util::sync::CancellationToken::new();
                        let child = ct.child_token();
                        let registrar = registrar.clone();
                        tokio::spawn(async move {
                            child.cancelled().await;
                            registrar.revoke(&token);
                        });
                        Some(ct.drop_guard())
                    }
                    // No config, so no token and no revoke guard to arm. The session still
                    // starts — it simply has no browser capabilities.
                    None => None,
                }
            }
            _ => None,
        };

        // Build the replacement connection outside the state lock so one stuck
        // initialization does not block all unrelated sessions.
        #[cfg_attr(not(feature = "acp-mcp"), allow(unused_mut))]
        let mut runtime_env = agent_runtime_env(thread_id);
        #[cfg(feature = "acp-mcp")]
        if let Some(tok) = &session_token {
            // The static facade MCP entry references ${OPENAB_SESSION_TOKEN};
            // the value lives only in this agent process's environment.
            runtime_env.insert("OPENAB_SESSION_TOKEN".to_string(), tok.clone());
        }
        let mut new_conn = AcpConnection::spawn(
            &self.config.command,
            &self.config.args,
            &effective_workdir,
            &self.config.env,
            &self.config.inherit_env,
            &runtime_env,
        )
        .await?;

        new_conn.initialize().await?;

        let mut resumed = false;
        let mut load_failed: Option<&str> = None;
        if let Some(ref sid) = saved_session_id {
            if new_conn.supports_load_session {
                match new_conn.session_load(sid, &effective_workdir).await {
                    Ok(()) => {
                        info!(thread_id = %crate::redact::redact_session_ids(thread_id), session_id = %crate::redact::redact_session_ids(sid), "session resumed via session/load");
                        resumed = true;
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        let is_transient =
                            TRANSIENT_LOAD_ERRORS.iter().any(|s| err_str.contains(s));
                        if is_transient {
                            warn!(thread_id = %crate::redact::redact_session_ids(thread_id), session_id = %crate::redact::redact_session_ids(sid), error = %e,
                                "session/load failed transiently, preserving session ID for retry");
                            load_failed = Some(if err_str.contains("timeout waiting for") {
                                "timeout"
                            } else {
                                "connection lost"
                            });
                        } else {
                            warn!(thread_id = %crate::redact::redact_session_ids(thread_id), session_id = %crate::redact::redact_session_ids(sid), error = %e,
                                "session/load failed, creating new session");
                        }
                    }
                }
            }
        }

        if let Some(reason) = load_failed {
            // session/load failed transiently. The original session ID is already
            // in state.persisted (we haven't touched it), so the next message will
            // retry session/load automatically. Return an error so the current message
            // is not processed against a context-free session.
            return Err(anyhow!(
                "session load {reason}: could not restore previous session"
            ));
        }

        if !resumed {
            new_conn
                .session_new_with_meta(&effective_workdir, self.config.session_new_meta.as_ref())
                .await?;

            // Apply default config options (e.g. mode=bypass, model=swe-1-6)
            for (config_id, value) in &self.default_config_options {
                let result = if self.strict_default_config_options {
                    // No slash-command fallback: only a value the agent
                    // reports counts as applied.
                    new_conn.set_config_option_reported(config_id, value).await
                } else {
                    new_conn.set_config_option(config_id, value).await
                };
                match result {
                    Ok(opts) => {
                        if self.strict_default_config_options {
                            // Returning drops `new_conn`, which kills the agent process group.
                            super::connection::verify_config_option_applied(
                                &opts, config_id, value,
                            )
                            .map_err(|msg| anyhow!(msg))?;
                        }
                    }
                    Err(e) => {
                        if self.strict_default_config_options {
                            return Err(anyhow!(
                                "failed to set default config option `{config_id}`: {e}"
                            ));
                        }
                        warn!(config_id, value, error = %e, "failed to set default config option");
                    }
                }
            }

            // Surface the reset banner both for restored sessions and for stale
            // live entries that died before we could recover a resumable
            // session id. In both cases the caller is continuing after an
            // unexpected session loss.
            if had_existing || saved_session_id.is_some() {
                new_conn.session_reset = true;
            }
        }

        let cancel_handle = new_conn.cancel_handle();
        let activity_handle = new_conn.activity_handle();
        let child_pgid = new_conn.child_pgid();
        let cancel_session_id = new_conn.acp_session_id.clone().unwrap_or_default();
        #[cfg(feature = "acp-mcp")]
        new_conn.set_facade_token_guard(facade_token_guard);
        let new_conn = Arc::new(Mutex::new(new_conn));

        let mut state = self.state.write().await;

        // Another task may have created a healthy connection while we were
        // initializing this one.
        if let Some(existing) = state.active.get(thread_id).cloned() {
            let Ok(existing) = existing.try_lock() else {
                return Ok(false);
            };
            if existing.alive() {
                return Ok(false);
            }
            warn!(thread_id = %crate::redact::redact_session_ids(thread_id), "stale connection, rebuilding");
            drop(existing);
            state.active.remove(thread_id);
            state.cancel_handles.remove(thread_id);
            state.activity.remove(thread_id);
            state.pgids.remove(thread_id);
        }

        if state.active.len() >= self.max_sessions {
            if let Some((key, expected_conn, _, sid)) = eviction_candidate {
                if remove_if_same_handle(&mut state.active, &key, &expected_conn).is_some() {
                    state.cancel_handles.remove(&key);
                    state.activity.remove(&key);
                    state.pgids.remove(&key);
                    #[cfg(feature = "acp-mcp")]
                    revoke_facade_token_for_key(&mut state, &key, self.session_registrar.as_ref());
                    info!(evicted = %crate::redact::redact_session_ids(&key), "pool full, suspending oldest idle session");
                    if let Some(sid) = sid {
                        state.persisted.insert(key.clone(), sid.clone());
                        state.suspended.insert(key, sid);
                    } else {
                        state.persisted.remove(&key);
                    }
                } else {
                    warn!(evicted = %crate::redact::redact_session_ids(&key), "pool full but eviction candidate changed before removal");
                }
            } else if skipped_locked_candidates > 0 {
                warn!(
                    max_sessions = self.max_sessions,
                    skipped_locked_candidates,
                    "pool full but all other sessions were busy during eviction scan"
                );
            }
        }

        if state.active.len() >= self.max_sessions {
            return Err(anyhow!("pool exhausted ({} sessions)", self.max_sessions));
        }

        if cancel_session_id.is_empty() {
            state.persisted.remove(thread_id);
        } else {
            state
                .persisted
                .insert(thread_id.to_string(), cancel_session_id.clone());
        }
        state.suspended.remove(thread_id);
        state.active.insert(thread_id.to_string(), new_conn);
        state
            .activity
            .insert(thread_id.to_string(), activity_handle);
        if let Some(pgid) = child_pgid {
            state.pgids.insert(thread_id.to_string(), pgid);
        }
        if !cancel_session_id.is_empty() {
            state
                .cancel_handles
                .insert(thread_id.to_string(), (cancel_handle, cancel_session_id));
        }
        // Record this connection's exact token lock-free, revoking any predecessor token it
        // supersedes under the same key (its guard cannot fire if that predecessor is hung). F3.
        #[cfg(feature = "acp-mcp")]
        if let Some(token) = session_token {
            install_facade_token(&mut state, thread_id, token, self.session_registrar.as_ref());
        }
        self.save_mapping(&state.persisted);

        // Persist workspace override only after session spawn succeeded (口渡 F2).
        if working_dir_override.is_some() {
            state
                .session_workdirs
                .entry(thread_id.to_string())
                .or_insert_with(|| effective_workdir.clone());
            self.save_meta(&state.session_workdirs);
        }

        // Return true only for genuinely new sessions — not resumed or reconnected ones.
        // A session with prior state (saved_session_id or had_existing) is a resume,
        // even if we had to spawn a new ACP process. ADR §2.2: directives are first-message-only.
        let is_fresh = !had_existing && saved_session_id.is_none();
        Ok(is_fresh)
    }

    /// Get mutable access to a connection. Caller must have called get_or_create first.
    ///
    /// Only the per-connection `Mutex` is held during `f`; the pool-level
    /// `RwLock` is acquired briefly (read-only) to look up the `Arc` and then
    /// released, so other connections can be used concurrently.
    pub async fn with_connection<F, R>(&self, thread_id: &str, f: F) -> Result<R>
    where
        F: for<'a> FnOnce(
            &'a mut AcpConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<R>> + Send + 'a>,
        >,
    {
        let conn = {
            let state = self.state.read().await;
            state
                .active
                .get(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("no connection for thread {}", crate::redact::redact_session_ids(thread_id)))?
        };

        let mut guard = conn.lock().await;
        // A waiter may outlive reset or eviction. Never use a detached handle.
        if !self
            .state
            .read()
            .await
            .active
            .get(thread_id)
            .is_some_and(|c| Arc::ptr_eq(c, &conn))
        {
            return Err(anyhow!("session replaced while waiting"));
        }
        self.check_task_fence(thread_id)?;
        f(&mut guard).await
    }

    pub(crate) async fn with_turn<F>(
        &self,
        key: &str,
        task: Option<super::task::Task>,
        execute: F,
    ) -> Result<()>
    where
        F: for<'a> FnOnce(
                &'a mut AcpConnection,
                &'a mut super::task::Completion,
            ) -> futures_util::future::BoxFuture<'a, Result<()>>
            + Send
            + 'static,
    {
        // Kiro can send end_turn before its workflow finishes (see workflow_tail).
        // Refuse the override before fencing or mutating this session.
        if let Some(task) = task.as_ref().filter(|_| self.workflows_enabled()) {
            warn!(correlation=%task.correlation, reason="workflows_enabled", "scoped task rejected");
            return Err(anyhow!(
                "scoped tasks are unavailable with Kiro workflows enabled"
            ));
        }
        let marker = self.task_marker(key);
        self.with_connection(key, move |conn| {
            Box::pin(super::task::run(conn, task, marker, execute))
        })
        .await
    }

    /// Discord interactions have a short acknowledgement deadline. Never
    /// queue a menu behind a turn or expose its temporary configuration.
    #[cfg(feature = "discord")]
    async fn try_menu_connection(
        &self,
        thread_id: &str,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<AcpConnection>>> {
        let state = self.state.read().await;
        let Some(conn) = state.active.get(thread_id) else {
            return Ok(None);
        };
        let guard = conn
            .clone()
            .try_lock_owned()
            .map_err(|_| anyhow!("Session busy. Reopen the menu after this turn."))?;
        self.check_task_fence(thread_id)?;
        Ok(Some(guard))
    }

    #[cfg(feature = "discord")]
    pub(crate) async fn try_menu_options(&self, thread_id: &str) -> Result<Vec<ConfigOption>> {
        Ok(self
            .try_menu_connection(thread_id)
            .await?
            .map(|conn| conn.config_options.clone())
            .unwrap_or_default())
    }

    #[cfg(feature = "discord")]
    pub(crate) async fn select_menu_option(
        &self,
        thread_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<ConfigOption>> {
        let mut conn = self
            .try_menu_connection(thread_id)
            .await?
            .ok_or_else(|| anyhow!("Session unavailable. Reopen the menu."))?;
        // A previously rendered menu may refer to another model. Revalidate
        // and write under the same lock, without re-entering the pool.
        if !conn.config_options.iter().any(|option| {
            option.id == config_id && option.options.iter().any(|item| item.value == value)
        }) {
            return Err(anyhow!("Selection no longer available. Reopen the menu."));
        }
        conn.set_config_option(config_id, value).await
    }

    /// Get cached configOptions for a session (e.g. available models).
    pub async fn get_config_options(&self, thread_id: &str) -> Vec<ConfigOption> {
        let state = self.state.read().await;
        let conn = match state.active.get(thread_id) {
            Some(c) => c.clone(),
            None => return Vec::new(),
        };
        drop(state);
        let conn = conn.lock().await;
        // Hide temporary choices from menus while making the block visible to operators.
        if let Err(error) = self.check_task_fence(thread_id) {
            warn!(%error, "session options withheld");
            return Vec::new();
        }
        conn.config_options.clone()
    }

    /// Set a config option (e.g. model) via ACP and return updated options.
    pub async fn set_config_option(
        &self,
        thread_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<ConfigOption>> {
        let conn = {
            let state = self.state.read().await;
            state
                .active
                .get(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("no connection for thread {}", crate::redact::redact_session_ids(thread_id)))?
        };
        let mut conn = conn.lock().await;
        self.check_task_fence(thread_id)?;
        conn.set_config_option(config_id, value).await
    }

    /// Query account-level usage/billing from the backend agent for a session
    /// (kiro-cli extension). Fails when there is no active session for the
    /// thread or the backend does not support usage queries.
    pub async fn get_usage(&self, thread_id: &str) -> Result<crate::acp::protocol::UsageReport> {
        let conn = {
            let state = self.state.read().await;
            state
                .active
                .get(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("no connection for thread {}", crate::redact::redact_session_ids(thread_id)))?
        };
        let mut conn = conn.lock().await;
        self.check_task_fence(thread_id)?;
        conn.get_usage().await
    }

    /// Cancel the current in-flight operation for a session.
    /// Recovery exception: cancellation stays available even while fenced.
    /// Uses pre-stored cancel handles to avoid locking the connection (which is held during streaming).
    pub async fn cancel_session(&self, thread_id: &str) -> Result<()> {
        let (stdin, session_id) = {
            let state = self.state.read().await;
            state
                .cancel_handles
                .get(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("no session for thread {}", crate::redact::redact_session_ids(thread_id)))?
        };
        let data = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": session_id}
        }))?;
        tracing::info!(session_id = %crate::redact::redact_session_ids(&session_id), "sending session/cancel");
        use tokio::io::AsyncWriteExt;
        let mut w = stdin.lock().await;
        w.write_all(data.as_bytes()).await?;
        w.write_all(b"\n").await?;
        w.flush().await?;
        Ok(())
    }

    /// Reset a session: cancel any in-flight operation, remove the active connection,
    /// and clear all suspended state and the thread's workspace. The ACP process will be
    /// killed once the last Arc reference is dropped (after streaming finishes). The next
    /// message will trigger a fresh `get_or_create` with a new ACP session.
    pub async fn reset_session(&self, thread_id: &str) -> Result<()> {
        if self.tear_down(thread_id, "reset", purge_for_reset).await? {
            info!(thread_id = %crate::redact::redact_session_ids(thread_id), "session reset");
            Ok(())
        } else {
            Err(anyhow!("no session for thread {}", crate::redact::redact_session_ids(thread_id)))
        }
    }

    /// Tear down a session the current turn just created, for the directive rollback in
    /// `dispatch_batch`. Unlike [`Self::reset_session`] it keeps the thread's workspace: on that
    /// path `get_or_create` got no override, so any stored workspace predates this turn.
    pub async fn discard_session(&self, thread_id: &str) -> Result<()> {
        self.tear_down(thread_id, "discard", purge_session_entries)
            .await?;
        Ok(())
    }

    /// Cancel any in-flight turn, drop the active connection, `purge` the rest, and persist.
    /// `op` names the caller in the log. Returns whether the thread had anything to tear down: a
    /// connection, a resumable session id, or a workspace.
    async fn tear_down(
        &self,
        thread_id: &str,
        op: &'static str,
        purge: fn(&mut PoolState, &str),
    ) -> Result<bool> {
        // Send session/cancel via the lock-free stdin handle first.
        // This stops in-flight streaming even while with_connection() holds the
        // connection mutex, so the old process finishes promptly.
        if let Some((stdin, session_id)) = {
            let state = self.state.read().await;
            state.cancel_handles.get(thread_id).cloned()
        } {
            let data = serde_json::to_string(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": session_id}
            }))?;
            tracing::info!(session_id = %crate::redact::redact_session_ids(&session_id), "{op}: sending session/cancel");
            use tokio::io::AsyncWriteExt;
            let mut w = stdin.lock().await;
            let _ = w.write_all(data.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
        }

        let mut state = self.state.write().await;
        // Read before `purge`: a thread with no connection can still hold a resumable session id
        // or a workspace (all that is left after a hung eviction), and clearing those is a reset.
        let had_state = state.active.contains_key(thread_id)
            || state.suspended.contains_key(thread_id)
            || state.persisted.contains_key(thread_id)
            || state.session_workdirs.contains_key(thread_id);
        state.active.remove(thread_id);
        // `purge` is `purge_session_entries` or a wrapper around it, never a second copy of the
        // list: the copies are what let reset and hung eviction drift, and the creating-gate rule
        // is precisely the kind of line that gets dropped from a duplicate without anyone noticing.
        purge(&mut state, thread_id);
        // Tearing down a hung session drops the map's Arc but not the one the stuck task holds, so
        // the guard cannot revoke — do it synchronously here too (F3).
        #[cfg(feature = "acp-mcp")]
        revoke_facade_token_for_key(&mut state, thread_id, self.session_registrar.as_ref());
        self.save_mapping(&state.persisted);
        self.save_meta(&state.session_workdirs);
        Ok(had_state)
    }

    pub async fn cleanup_idle(&self, ttl_secs: u64) {
        let cutoff = Instant::now() - std::time::Duration::from_secs(ttl_secs);
        let hung_threshold = std::time::Duration::from_secs(self.hung_threshold_secs);

        let (snapshot, activity_map, cancel_map, pgid_map) = {
            let state = self.state.read().await;
            let snapshot: ActiveSnapshot = state
                .active
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            (
                snapshot,
                state.activity.clone(),
                state.cancel_handles.clone(),
                state.pgids.clone(),
            )
        };

        let mut stale = Vec::new();
        let mut hung: Vec<(String, Arc<Mutex<AcpConnection>>)> = Vec::new();
        for (key, conn) in snapshot {
            // Skip active sessions for this cleanup round instead of waiting on
            // their per-connection mutex. A busy session is not idle unless hung.
            let conn_handle = Arc::clone(&conn);
            let Ok(conn) = conn.try_lock() else {
                if let Some(activity) = activity_map.get(&key) {
                    if classify_hung(activity.in_flight(), activity.age(), hung_threshold) {
                        let session_id = cancel_map.get(&key).map(|(_, sid)| sid.clone());
                        warn_force_evicting_hung(
                            &key,
                            session_id.as_deref(),
                            activity.age().as_secs(),
                            self.hung_threshold_secs,
                        );
                        // Best-effort session/cancel via the lock-free stdin
                        // handle, detached so a wedged stdin can never block
                        // cleanup (and never while holding `state`). The hung
                        // task never unwinds, so AcpConnection::Drop never
                        // fires; after the cancel attempt, kill the child
                        // process group directly or the agent leaks forever (F4).
                        let stdin_handle = cancel_map.get(&key).map(|(stdin, _)| Arc::clone(stdin));
                        let pgid = pgid_map.get(&key).copied();
                        tokio::spawn(async move {
                            if let (Some(stdin), Some(session_id)) = (stdin_handle, session_id) {
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    async move {
                                        if let Ok(data) =
                                            serde_json::to_string(&serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "method": "session/cancel",
                                                "params": {"sessionId": session_id}
                                            }))
                                        {
                                            use tokio::io::AsyncWriteExt;
                                            let mut w = stdin.lock().await;
                                            let _ = w.write_all(data.as_bytes()).await;
                                            let _ = w.write_all(b"\n").await;
                                            let _ = w.flush().await;
                                        }
                                    },
                                )
                                .await;
                            }
                            kill_pgid_after_grace(pgid).await;
                        });
                        hung.push((key, conn_handle));
                    }
                }
                continue;
            };
            // try_lock success means no turn is streaming under
            // with_connection, so a true in_flight flag is stale (the turn
            // aborted without prompt_done). Self-heal it so the session can
            // never be falsely classified as hung later.
            if let Some(activity) = activity_map.get(&key) {
                if activity.in_flight() {
                    activity.set_in_flight(false);
                    activity.touch();
                }
            }
            if classify_idle(conn.last_active, conn.alive(), cutoff) {
                stale.push((key, conn_handle, conn.acp_session_id.clone()));
            }
        }

        if stale.is_empty() && hung.is_empty() {
            return;
        }

        let mut state = self.state.write().await;
        for (key, expected_conn, sid) in stale {
            if remove_if_same_handle(&mut state.active, &key, &expected_conn).is_some() {
                info!(thread_id = %crate::redact::redact_session_ids(&key), "cleaning up idle session");
                state.cancel_handles.remove(&key);
                state.activity.remove(&key);
                state.pgids.remove(&key);
                #[cfg(feature = "acp-mcp")]
                revoke_facade_token_for_key(&mut state, &key, self.session_registrar.as_ref());
                if let Some(sid) = sid {
                    state.persisted.insert(key.clone(), sid.clone());
                    state.suspended.insert(key, sid);
                } else {
                    // Not resumable, but the workspace stays with the thread.
                    state.persisted.remove(&key);
                }
            }
        }
        for (key, expected_conn) in hung {
            if apply_hung_eviction(&mut state, &key, &expected_conn) {
                // The DropGuard cannot fire — the hung streaming task still holds an Arc, so the
                // connection never drops. Revoke the exact token synchronously, or it keeps
                // resolving to the channel and a successor's tunnel becomes reachable by the hung
                // predecessor (F3). Safe after `apply_hung_eviction`: its `purge_session_entries`
                // leaves `facade_tokens` alone.
                #[cfg(feature = "acp-mcp")]
                revoke_facade_token_for_key(&mut state, &key, self.session_registrar.as_ref());
            } else {
                warn!(thread_id = %crate::redact::redact_session_ids(&key), "hung session was replaced before eviction; maps untouched");
            }
        }
        self.save_mapping(&state.persisted);
        self.save_meta(&state.session_workdirs);
    }

    pub async fn shutdown(&self) {
        // Snapshot active handles, then drop state lock before awaiting
        // per-connection mutexes (lock ordering: never hold state while
        // awaiting a connection lock).
        let snapshot: Vec<(String, Arc<Mutex<AcpConnection>>)> = {
            let state = self.state.read().await;
            state
                .active
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };

        let mut session_ids: Vec<(String, String)> = Vec::new();
        for (key, conn) in snapshot {
            let conn = conn.lock().await;
            if let Some(sid) = conn.acp_session_id.clone() {
                session_ids.push((key, sid));
            }
        }

        let mut state = self.state.write().await;
        for (key, sid) in session_ids {
            state.persisted.insert(key.clone(), sid.clone());
            state.suspended.insert(key, sid);
        }
        self.save_mapping(&state.persisted);
        let count = state.active.len();
        state.active.clear();
        state.cancel_handles.clear();
        state.activity.clear();
        state.pgids.clear();
        info!(count, "pool shutdown complete");
    }
}

/// Marker file written after the one-time cleanup of legacy `telegram:<thread_id>`
/// entries so post-upgrade Telegram DM keys (`telegram:<user_id>`) are never dropped
/// on subsequent restarts.
const TELEGRAM_THREAD_CLEANUP_MARKER: &str = ".telegram_thread_key_v2_cleaned";
const SLACK_THREAD_CLEANUP_MARKER: &str = ".slack_thread_key_v2_cleaned";

/// Returns true when `key` is a legacy single-segment positive Telegram id
/// (`telegram:<positive_integer>`), which matches pre-fix Telegram thread keys
/// (`telegram:<message_thread_id>`) that omitted `chat_id`.
///
/// Negative Telegram chat IDs (`telegram:-100...` — groups/supergroups/channels
/// without threads), new two-part thread keys (`telegram:<chat_id>:<thread_id>`),
/// and all non-Telegram keys return false and are preserved.
fn is_legacy_telegram_thread_candidate(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("telegram:") else {
        return false;
    };
    if rest.is_empty() || rest.contains(':') || rest.starts_with('-') {
        return false;
    }
    rest.bytes().all(|b| b.is_ascii_digit()) && rest.parse::<u64>().is_ok_and(|n| n > 0)
}

/// Returns true when `key` is a legacy single-segment Slack thread timestamp
/// (`slack:<digits>.<digits>`), which matches pre-fix Slack thread keys
/// (`slack:<thread_ts>`) that omitted `channel_id`.
///
/// Non-thread Slack channels (`slack:C...` / `slack:G...` / `slack:D...`),
/// new two-part thread keys (`slack:<channel_id>:<thread_ts>`), and all
/// non-Slack keys return false and are preserved.
fn is_legacy_slack_thread_candidate(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("slack:") else {
        return false;
    };
    if rest.is_empty() || rest.contains(':') {
        return false;
    }
    let Some((secs, micros)) = rest.split_once('.') else {
        return false;
    };
    !secs.is_empty()
        && !micros.is_empty()
        && secs.bytes().all(|b| b.is_ascii_digit())
        && micros.bytes().all(|b| b.is_ascii_digit())
}

fn write_json_map(path: &Path, map: &HashMap<String, String>, label: &str) -> bool {
    let data = match serde_json::to_string_pretty(map) {
        Ok(d) => d,
        Err(e) => {
            warn!(error = %e, "failed to serialize {label}");
            return false;
        }
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, path)) {
        warn!(path = %path.display(), error = %e, "failed to persist {label}");
        return false;
    }
    true
}

/// Shared one-time upgrade cleanup helper for legacy unscoped thread mappings.
#[allow(clippy::too_many_arguments)]
fn cleanup_legacy_mappings(
    openab_dir: &Path,
    mapping_path: &Path,
    meta_path: &Path,
    suspended: &mut HashMap<String, String>,
    session_workdirs: &mut HashMap<String, String>,
    marker_name: &str,
    platform_label: &str,
    predicate: fn(&str) -> bool,
) {
    let marker_path = openab_dir.join(marker_name);
    if marker_path.is_file() {
        return;
    }

    let mut dropped_mapping: Vec<String> = suspended
        .keys()
        .filter(|k| predicate(k))
        .cloned()
        .collect();
    for key in &dropped_mapping {
        suspended.remove(key);
    }

    let mut dropped_meta: Vec<String> = session_workdirs
        .keys()
        .filter(|k| predicate(k))
        .cloned()
        .collect();
    for key in &dropped_meta {
        session_workdirs.remove(key);
    }

    let map_ok = if !dropped_mapping.is_empty() {
        write_json_map(mapping_path, suspended, "thread mapping")
    } else {
        true
    };
    let meta_ok = if !dropped_meta.is_empty() {
        write_json_map(meta_path, session_workdirs, "session metadata")
    } else {
        true
    };

    if !(map_ok && meta_ok) {
        tracing::error!(
            mapping_ok = map_ok,
            meta_ok = meta_ok,
            platform = platform_label,
            "failed to persist cleaned mappings during legacy upgrade cleanup; skipping marker so cleanup retries on next startup"
        );
        return;
    }

    if !dropped_mapping.is_empty() || !dropped_meta.is_empty() {
        dropped_mapping.append(&mut dropped_meta);
        dropped_mapping.sort();
        dropped_mapping.dedup();
        let redacted: Vec<String> = dropped_mapping
            .iter()
            .map(|k| crate::redact::redact_session_ids(k))
            .collect();
        info!(
            count = redacted.len(),
            platform = platform_label,
            dropped_keys = ?redacted,
            "dropped legacy {platform_label} thread mappings during one-time upgrade cleanup"
        );
    }

    let marker_tmp = openab_dir.join(format!("{marker_name}.tmp"));
    if let Err(e) = std::fs::write(&marker_tmp, b"1\n").and_then(|_| std::fs::rename(&marker_tmp, &marker_path)) {
        tracing::error!(
            path = %marker_path.display(),
            error = %e,
            platform = platform_label,
            "legacy cleanup marker write failed — cleanup is not durable and will retry on next startup"
        );
    }
}

/// One-time upgrade cleanup of legacy `telegram:<message_thread_id>` mappings.
fn cleanup_legacy_telegram_mappings(
    openab_dir: &Path,
    mapping_path: &Path,
    meta_path: &Path,
    suspended: &mut HashMap<String, String>,
    session_workdirs: &mut HashMap<String, String>,
) {
    cleanup_legacy_mappings(
        openab_dir,
        mapping_path,
        meta_path,
        suspended,
        session_workdirs,
        TELEGRAM_THREAD_CLEANUP_MARKER,
        "telegram",
        is_legacy_telegram_thread_candidate,
    );
}

/// One-time, one-way upgrade cleanup of legacy `slack:<thread_ts>` mappings.
/// Note: if a host downgrades to an older binary that writes `slack:<thread_ts>`
/// keys and later re-upgrades, remove `.slack_thread_key_v2_cleaned` so cleanup re-runs.
fn cleanup_legacy_slack_mappings(
    openab_dir: &Path,
    mapping_path: &Path,
    meta_path: &Path,
    suspended: &mut HashMap<String, String>,
    session_workdirs: &mut HashMap<String, String>,
) {
    cleanup_legacy_mappings(
        openab_dir,
        mapping_path,
        meta_path,
        suspended,
        session_workdirs,
        SLACK_THREAD_CLEANUP_MARKER,
        "slack",
        is_legacy_slack_thread_candidate,
    );
}

#[cfg(test)]
mod tests {
    use super::{
        agent_runtime_env, better_candidate, classify_hung, classify_idle, get_or_insert_gate,
        purge_session_entries, remove_if_same_handle, PoolState, THREAD_KEY_ENV,
    };
    use crate::acp::connection::SessionActivity;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tokio::time::Instant;

    #[test]
    fn agent_runtime_env_is_only_the_thread_key() {
        let env = agent_runtime_env("discord:42");
        assert_eq!(
            env,
            HashMap::from([(THREAD_KEY_ENV.to_string(), "discord:42".to_string())])
        );
    }

    /// Registrar double that records every mint, so a test can assert one never happened.
    #[cfg(feature = "acp-mcp")]
    #[derive(Default)]
    struct CountingRegistrar {
        minted: std::sync::Mutex<Vec<String>>,
        revoked: std::sync::Mutex<Vec<String>>,
    }

    #[cfg(feature = "acp-mcp")]
    impl CountingRegistrar {
        fn revoked(&self) -> Vec<String> {
            self.revoked.lock().unwrap().clone()
        }
    }

    #[cfg(feature = "acp-mcp")]
    impl crate::acp_mcp::SessionTokenRegistrar for CountingRegistrar {
        fn mint(&self, channel_id: &str) -> String {
            self.minted.lock().unwrap().push(channel_id.to_string());
            "token-xyz".to_string()
        }
        fn revoke(&self, token: &str) {
            self.revoked.lock().unwrap().push(token.to_string());
        }
    }

    /// Build an empty `PoolState` for a helper-level test.
    #[cfg(feature = "acp-mcp")]
    fn empty_pool_state() -> super::PoolState {
        super::PoolState {
            active: HashMap::new(),
            cancel_handles: HashMap::new(),
            facade_tokens: HashMap::new(),
            activity: HashMap::new(),
            pgids: HashMap::new(),
            suspended: HashMap::new(),
            persisted: HashMap::new(),
            creating: HashMap::new(),
            session_workdirs: HashMap::new(),
        }
    }

    /// F3: replacing a hung predecessor's token revokes the predecessor's EXACT token and leaves
    /// the successor's standing. Without the revoke the predecessor token keeps resolving to the
    /// channel and — since `AcpTunnelSource` authorizes by channel — could reach the successor's
    /// tunnel. Exercises the production `install_facade_token`.
    #[cfg(feature = "acp-mcp")]
    #[test]
    fn installing_a_successor_token_revokes_only_the_superseded_predecessor() {
        let reg = Arc::new(CountingRegistrar::default());
        let registrar: Arc<dyn crate::acp_mcp::SessionTokenRegistrar> = reg.clone();
        let mut state = empty_pool_state();

        // Predecessor registers, then a successor takes over the SAME key.
        super::install_facade_token(&mut state, "discord:acp_x", "T_pred".into(), Some(&registrar));
        assert!(reg.revoked().is_empty(), "nothing to revoke on the first install");
        super::install_facade_token(&mut state, "discord:acp_x", "T_succ".into(), Some(&registrar));

        assert_eq!(reg.revoked(), vec!["T_pred"], "the predecessor token must be revoked");
        assert_eq!(
            state.facade_tokens.get("discord:acp_x").map(String::as_str),
            Some("T_succ"),
            "the successor's token stands"
        );
    }

    /// F3: hung eviction revokes the exact facade token synchronously (the DropGuard cannot fire
    /// while the hung task holds an Arc). Exercises the production `revoke_facade_token_for_key`,
    /// which the hung-eviction loop calls after `apply_hung_eviction`.
    #[cfg(feature = "acp-mcp")]
    #[test]
    fn hung_eviction_revokes_the_exact_facade_token_and_forgets_it() {
        let reg = Arc::new(CountingRegistrar::default());
        let registrar: Arc<dyn crate::acp_mcp::SessionTokenRegistrar> = reg.clone();
        let mut state = empty_pool_state();
        state.facade_tokens.insert("discord:acp_x".into(), "T_hung".into());
        // A different session's token must be untouched.
        state.facade_tokens.insert("discord:acp_y".into(), "T_other".into());

        super::revoke_facade_token_for_key(&mut state, "discord:acp_x", Some(&registrar));

        assert_eq!(reg.revoked(), vec!["T_hung"], "only the evicted session's token is revoked");
        assert!(!state.facade_tokens.contains_key("discord:acp_x"), "and it is forgotten");
        assert_eq!(
            state.facade_tokens.get("discord:acp_y").map(String::as_str),
            Some("T_other"),
            "an unrelated session's token is untouched"
        );
    }

    /// A failed facade config write must not mint a token. The agent has no `openab` entry, so it
    /// can never present one; minting anyway would leave a live credential registered for a
    /// session that cannot use it until eviction.
    #[cfg(feature = "acp-mcp")]
    #[tokio::test]
    async fn no_token_is_minted_when_the_facade_config_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        // Make `<workdir>/.openab` a FILE, so `create_dir_all` inside the writer fails.
        //
        // This used to block on `.cursor`, which openab no longer creates: since D-15 it authors
        // only `.openab/mcp-facade.json` and never touches a vendor directory. Left pointing at
        // `.cursor` the write would SUCCEED, the test would fail, and — worse if it had been
        // written the other way round — a test asserting "no mint on failure" would have been
        // passing against a call that never failed.
        std::fs::write(dir.path().join(".openab"), b"not a directory").unwrap();

        let counting = Arc::new(CountingRegistrar::default());
        let registrar: Arc<dyn crate::acp_mcp::SessionTokenRegistrar> = counting.clone();
        let token = super::setup_facade_session(
            dir.path().to_str().unwrap(),
            "http://127.0.0.1:8848/mcp",
            "acp_x",
            &registrar,
        )
        .await;

        assert!(token.is_none(), "a failed config write must yield no token");
        assert!(
            counting.minted.lock().unwrap().is_empty(),
            "the registrar must never be asked to mint when the config could not be written"
        );
    }

    /// The happy path still mints exactly once, for the right channel.
    #[cfg(feature = "acp-mcp")]
    #[tokio::test]
    async fn a_successful_facade_config_write_mints_one_token() {
        let dir = tempfile::tempdir().unwrap();
        let counting = Arc::new(CountingRegistrar::default());
        let registrar: Arc<dyn crate::acp_mcp::SessionTokenRegistrar> = counting.clone();
        let token = super::setup_facade_session(
            dir.path().to_str().unwrap(),
            "http://127.0.0.1:8848/mcp",
            "acp_x",
            &registrar,
        )
        .await;

        assert_eq!(token.as_deref(), Some("token-xyz"));
        assert_eq!(counting.minted.lock().unwrap().as_slice(), ["acp_x"]);
    }

    #[test]
    fn remove_if_same_handle_removes_matching_entry() {
        let expected = Arc::new(Mutex::new(1_u8));
        let mut map = HashMap::from([("thread".to_string(), Arc::clone(&expected))]);

        let removed = remove_if_same_handle(&mut map, "thread", &expected);

        assert!(removed.is_some());
        assert!(map.is_empty());
    }

    #[test]
    fn remove_if_same_handle_keeps_replaced_entry() {
        let stale = Arc::new(Mutex::new(1_u8));
        let fresh = Arc::new(Mutex::new(2_u8));
        let mut map = HashMap::from([("thread".to_string(), Arc::clone(&fresh))]);

        let removed = remove_if_same_handle(&mut map, "thread", &stale);

        assert!(removed.is_none());
        let current = map.get("thread").expect("entry should remain");
        assert!(Arc::ptr_eq(current, &fresh));
    }

    #[test]
    fn get_or_insert_gate_reuses_gate_for_same_thread() {
        let mut map = HashMap::new();

        let first = get_or_insert_gate(&mut map, "thread");
        let second = get_or_insert_gate(&mut map, "thread");

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn classify_idle_marks_stale_by_time() {
        let now = Instant::now();
        let cutoff = now - std::time::Duration::from_secs(60);
        let last_active = now - std::time::Duration::from_secs(120);
        assert!(classify_idle(last_active, true, cutoff));
    }

    #[test]
    fn classify_idle_marks_stale_by_death() {
        let now = Instant::now();
        let cutoff = now - std::time::Duration::from_secs(60);
        assert!(classify_idle(now, false, cutoff));
    }

    #[test]
    fn classify_idle_keeps_fresh_alive_sessions() {
        let now = Instant::now();
        let cutoff = now - std::time::Duration::from_secs(60);
        assert!(!classify_idle(now, true, cutoff));
    }

    #[test]
    fn better_candidate_prefers_empty_current() {
        assert!(better_candidate(None, Instant::now()));
    }

    #[test]
    fn better_candidate_prefers_older_last_active() {
        let older = Instant::now() - std::time::Duration::from_secs(120);
        let newer = Instant::now() - std::time::Duration::from_secs(30);
        assert!(better_candidate(Some(newer), older));
    }

    #[test]
    fn better_candidate_rejects_newer_last_active() {
        let older = Instant::now() - std::time::Duration::from_secs(120);
        let newer = Instant::now() - std::time::Duration::from_secs(30);
        assert!(!better_candidate(Some(older), newer));
    }

    #[test]
    fn classify_hung_detects_in_flight_session_past_threshold() {
        assert!(classify_hung(
            true,
            std::time::Duration::from_secs(200),
            std::time::Duration::from_secs(120),
        ));
    }

    #[test]
    fn classify_hung_ignores_in_flight_session_within_threshold() {
        assert!(!classify_hung(
            true,
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(120),
        ));
    }

    #[test]
    fn classify_hung_never_marks_idle_sessions() {
        assert!(!classify_hung(
            false,
            std::time::Duration::from_secs(200),
            std::time::Duration::from_secs(120),
        ));
    }

    #[test]
    fn better_candidate_keeps_existing_on_equal_last_active() {
        let ts = Instant::now() - std::time::Duration::from_secs(60);
        assert!(!better_candidate(Some(ts), ts));
    }

    /// The force-evict warning must log NEITHER id raw — both the `acp_<uuid>` channel (inside the
    /// `<platform>:<channel_id>` pool key) and the `sess_<uuid>` session id resume the session. A
    /// capture subscriber exercises the real `warn!` macro, so a revert to raw fields fails here
    /// rather than silently shipping a credential to the logs (F6 / round 6).
    #[test]
    fn force_evict_warning_redacts_both_ids() {
        use std::io::Write;
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        #[derive(Clone)]
        struct Cap(StdArc<StdMutex<Vec<u8>>>);
        impl Write for Cap {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let uuid = "00000000-0000-0000-0000-000000000000";
        let buf = StdArc::new(StdMutex::new(Vec::new()));
        let cap = Cap(buf.clone());
        let sub = tracing_subscriber::fmt()
            .with_writer(move || cap.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(sub, || {
            super::warn_force_evicting_hung(
                &format!("discord:acp_{uuid}"),
                Some(&format!("sess_{uuid}")),
                999,
                600,
            );
        });

        let out = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(out.contains("force-evicting hung session"), "the warning must fire: {out}");
        assert!(!out.contains(uuid), "no raw uuid may reach the log: {out}");
        assert!(!out.contains("acp_") && !out.contains("sess_"), "no raw id prefix either: {out}");
        assert!(out.contains('#'), "the redaction tag must be present: {out}");
        assert!(out.contains("discord"), "the readable platform half must survive: {out}");
    }

    #[test]
    fn purge_session_entries_drops_resumable_state_for_evicted_key_only() {
        let mut state = PoolState {
            active: HashMap::new(),
            cancel_handles: HashMap::new(),
            #[cfg(feature = "acp-mcp")]
            facade_tokens: HashMap::new(),
            activity: HashMap::from([
                ("hung".to_string(), Arc::new(SessionActivity::new())),
                ("other".to_string(), Arc::new(SessionActivity::new())),
            ]),
            pgids: HashMap::from([("hung".to_string(), 1234), ("other".to_string(), 5678)]),
            suspended: HashMap::from([
                ("hung".to_string(), "session-hung".to_string()),
                ("other".to_string(), "session-other".to_string()),
            ]),
            persisted: HashMap::from([
                ("hung".to_string(), "session-hung".to_string()),
                ("other".to_string(), "session-other".to_string()),
            ]),
            creating: HashMap::from([("hung".to_string(), Arc::new(Mutex::new(())))]),
            session_workdirs: HashMap::from([("hung".to_string(), "/tmp/ws".to_string())]),
        };

        purge_session_entries(&mut state, "hung");

        // Evicted key must not be resumable: no suspended/persisted entry left.
        assert!(!state.activity.contains_key("hung"));
        assert!(!state.cancel_handles.contains_key("hung"));
        assert!(!state.pgids.contains_key("hung"));
        assert!(!state.suspended.contains_key("hung"));
        assert!(!state.persisted.contains_key("hung"));
        // The workspace belongs to the thread, not the evicted session: the replacement session
        // must land back in it (#1556).
        assert_eq!(
            state.session_workdirs.get("hung").map(String::as_str),
            Some("/tmp/ws")
        );
        // The creating gate is concurrency control, not session state: it must
        // survive so an in-flight get_or_create holder stays serialized.
        assert!(state.creating.contains_key("hung"));
        assert_eq!(state.pgids.get("other"), Some(&5678));
        // Other keys survive untouched.
        assert_eq!(
            state.persisted.get("other"),
            Some(&"session-other".to_string())
        );
        assert_eq!(
            state.suspended.get("other"),
            Some(&"session-other".to_string())
        );
        assert!(state.activity.contains_key("other"));
    }

    /// A pool whose `thread_map.json` / `session_meta.json` live in `dir`, with these
    /// `(thread, workspace)` pairs already stored and no session for any of them.
    async fn pool_with_workspaces(
        dir: &std::path::Path,
        workspaces: &[(&str, &str)],
    ) -> super::SessionPool {
        let pool = super::SessionPool::new_in(
            crate::config::AgentConfig::default(),
            1,
            60,
            HashMap::new(),
            dir.to_path_buf(),
        );
        pool.state.write().await.session_workdirs = workspaces
            .iter()
            .map(|(thread, ws)| (thread.to_string(), ws.to_string()))
            .collect();
        pool
    }

    fn workspaces_on_disk(dir: &std::path::Path) -> HashMap<String, String> {
        serde_json::from_str(&std::fs::read_to_string(dir.join("session_meta.json")).unwrap())
            .unwrap()
    }

    /// After a hung eviction the thread keeps its workspace but has no session, so the next
    /// message builds a fresh one. If that message carries a `[[ws:...]]` that fails to resolve,
    /// `dispatch_batch` rolls the fresh session back. The rollback must not take the thread's
    /// workspace with it, or every later message lands in the default `working_dir` again.
    #[tokio::test]
    async fn discard_session_keeps_the_thread_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let pool =
            pool_with_workspaces(dir.path(), &[("thread", "/ws"), ("other", "/other")]).await;

        let _ = pool.discard_session("thread").await;

        let expected = HashMap::from([
            ("thread".to_string(), "/ws".to_string()),
            ("other".to_string(), "/other".to_string()),
        ]);
        assert_eq!(pool.state.read().await.session_workdirs, expected);
        assert_eq!(workspaces_on_disk(dir.path()), expected);
    }

    /// `/reset` is how a thread gets a different workspace: a stored workspace outranks a new
    /// `[[ws:...]]`, so reset must forget it — for the reset thread only.
    #[tokio::test]
    async fn reset_session_forgets_the_workspace_of_the_reset_thread_only() {
        let dir = tempfile::tempdir().unwrap();
        let pool =
            pool_with_workspaces(dir.path(), &[("thread", "/ws"), ("other", "/other")]).await;

        // "thread" has only a workspace, as it does after a hung eviction. The reset clears it, so
        // it must not come back as "no session": the `/reset` handlers turn that into
        // "No active session to reset" on the very step `docs/workspaces.md` tells the user to take.
        assert!(pool.reset_session("thread").await.is_ok());

        let expected = HashMap::from([("other".to_string(), "/other".to_string())]);
        assert_eq!(pool.state.read().await.session_workdirs, expected);
        assert_eq!(workspaces_on_disk(dir.path()), expected);
    }

    /// An idle-evicted thread has no connection either, only a resumable session id. `/reset`
    /// clears that id, so it is a successful reset too.
    #[tokio::test]
    async fn reset_session_succeeds_for_a_thread_that_only_has_a_resumable_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool_with_workspaces(dir.path(), &[]).await;
        {
            let mut state = pool.state.write().await;
            state
                .suspended
                .insert("suspended".to_string(), "session-1".to_string());
            state
                .persisted
                .insert("persisted".to_string(), "session-2".to_string());
        }

        assert!(pool.reset_session("suspended").await.is_ok());
        assert!(pool.reset_session("persisted").await.is_ok());
    }

    /// A thread the pool holds nothing for has nothing to reset, and the `/reset` handlers rely
    /// on the error to say so.
    #[tokio::test]
    async fn reset_session_fails_for_a_thread_with_no_state() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool_with_workspaces(dir.path(), &[("other", "/other")]).await;

        assert!(pool.reset_session("thread").await.is_err());
    }

    #[test]
    fn persisted_mapping_can_include_active_and_suspended_sessions() {
        let persisted = HashMap::from([
            ("active-thread".to_string(), "session-active".to_string()),
            (
                "suspended-thread".to_string(),
                "session-suspended".to_string(),
            ),
        ]);

        let serialized =
            serde_json::to_string_pretty(&persisted).expect("serialize persisted mapping");
        let roundtrip: HashMap<String, String> =
            serde_json::from_str(&serialized).expect("deserialize persisted mapping");

        assert_eq!(
            roundtrip.get("active-thread"),
            Some(&"session-active".to_string())
        );
        assert_eq!(
            roundtrip.get("suspended-thread"),
            Some(&"session-suspended".to_string())
        );
    }
}

#[cfg(all(test, unix))]
mod config_option_tests {
    use super::SessionPool;
    use crate::acp::connection::mock_agent;
    use crate::config::AgentConfig;
    use std::collections::HashMap;

    fn pool(
        dir: &std::path::Path,
        set_cfg_reply: &str,
        require_meta: bool,
        meta: Option<serde_json::Value>,
        strict: bool,
    ) -> SessionPool {
        pool_with_prompt(dir, set_cfg_reply, require_meta, meta, strict, false)
    }

    fn pool_with_prompt(
        dir: &std::path::Path,
        set_cfg_reply: &str,
        require_meta: bool,
        meta: Option<serde_json::Value>,
        strict: bool,
        prompt_ok: bool,
    ) -> SessionPool {
        let agent = AgentConfig {
            command: "sh".into(),
            args: mock_agent::args(mock_agent::script_with_prompt(
                set_cfg_reply,
                require_meta,
                prompt_ok,
            )),
            working_dir: "/tmp".into(),
            env: HashMap::new(),
            inherit_env: vec![],
            command_explicit: true,
            session_new_meta: meta,
        };
        SessionPool::new_in(
            agent,
            1,
            60,
            HashMap::from([("mode".to_string(), "e2e".to_string())]),
            dir.to_path_buf(),
        )
        .with_strict_default_config_options(strict)
    }

    #[tokio::test]
    #[cfg(feature = "discord")]
    async fn session_lock_isolates_turns_menus_and_cancellation() {
        use futures_util::poll;
        use std::time::Duration;
        use tokio::time::timeout;

        let dir = tempfile::tempdir().unwrap();
        let mut p = pool(
            dir.path(),
            &mock_agent::mode_reply("e2e"),
            false,
            None,
            true,
        );
        p.max_sessions = 2;
        let key = "discord:shared";
        p.get_or_create(key, None).await.unwrap();
        p.get_or_create("discord:other", None).await.unwrap();

        // Simulate the PR4 transaction using the same exclusive borrow as streaming.
        let (release, wait) = tokio::sync::oneshot::channel();
        let mut active = Box::pin(p.with_connection(key, |conn| {
            Box::pin(async move {
                let baseline = conn.config_options.clone();
                conn.config_options[0].current_value = "temporary".into();
                wait.await.unwrap();
                conn.config_options = baseline;
                Ok(())
            })
        }));
        assert!(poll!(&mut active).is_pending());
        let next = || {
            p.with_connection(key, |conn| {
                Box::pin(async move { Ok(conn.config_options[0].current_value.clone()) })
            })
        };
        let mut ordinary = Box::pin(next());
        let mut task = Box::pin(next());
        assert!(poll!(&mut ordinary).is_pending());
        assert!(poll!(&mut task).is_pending());
        assert!(p.try_menu_options(key).await.is_err());
        let err = p.select_menu_option(key, "mode", "vibe").await.unwrap_err();
        assert!(err.to_string().contains("busy"));
        timeout(Duration::from_secs(2), async {
            p.with_connection("discord:other", |_| Box::pin(async { Ok(()) }))
                .await
                .unwrap();
            p.cancel_session(key).await.unwrap();
        })
        .await
        .unwrap();

        release.send(()).unwrap();
        active.await.unwrap();
        assert_eq!(ordinary.await.unwrap(), "e2e");
        assert_eq!(task.await.unwrap(), "e2e");
        let menu = p.try_menu_options(key).await.unwrap();
        assert_eq!(menu[0].current_value, "e2e");
        let err = p
            .select_menu_option(key, "mode", "temporary")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no longer available"));
    }

    #[tokio::test]
    async fn mismatch_is_ignored_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = pool(
            dir.path(),
            &mock_agent::mode_reply("vibe"),
            false,
            None,
            false,
        );
        assert!(p.get_or_create("t", None).await.is_ok());
    }

    #[tokio::test]
    async fn strict_mismatch_fails_session_creation() {
        let dir = tempfile::tempdir().unwrap();
        let p = pool(
            dir.path(),
            &mock_agent::mode_reply("vibe"),
            false,
            None,
            true,
        );
        let err = p.get_or_create("t", None).await.unwrap_err().to_string();
        assert!(err.contains("was not applied"), "{err}");
        assert!(err.contains("`e2e`") && err.contains("`vibe`"), "{err}");
        assert!(p.state.read().await.active.is_empty());
    }

    #[tokio::test]
    async fn strict_match_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let p = pool(
            dir.path(),
            &mock_agent::mode_reply("e2e"),
            false,
            None,
            true,
        );
        assert!(p.get_or_create("t", None).await.is_ok());
    }

    #[tokio::test]
    async fn strict_response_without_options_fails_session_creation() {
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;
        let p = pool(dir.path(), reply, false, None, true);
        let err = p.get_or_create("t", None).await.unwrap_err().to_string();
        assert!(err.contains("did not report the `mode` option"), "{err}");
        assert!(p.state.read().await.active.is_empty());
    }

    #[tokio::test]
    async fn strict_response_lacking_the_requested_option_fails_session_creation() {
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"type":"select","id":"model","name":"Model","currentValue":"x","options":[]}]}}"#;
        let p = pool(dir.path(), reply, false, None, true);
        let err = p.get_or_create("t", None).await.unwrap_err().to_string();
        assert!(err.contains("did not report the `mode` option"), "{err}");
    }

    #[tokio::test]
    async fn non_strict_response_without_options_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;
        let p = pool(dir.path(), reply, false, None, false);
        assert!(p.get_or_create("t", None).await.is_ok());
    }

    #[tokio::test]
    async fn strict_error_response_fails_session_creation() {
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad"}}"#;
        let p = pool(dir.path(), reply, false, None, true);
        let err = p.get_or_create("t", None).await.unwrap_err().to_string();
        assert!(err.contains("failed to set default config option"), "{err}");
    }

    #[tokio::test]
    async fn non_strict_error_response_is_only_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad"}}"#;
        let p = pool(dir.path(), reply, false, None, false);
        assert!(p.get_or_create("t", None).await.is_ok());
    }

    #[tokio::test]
    async fn session_new_meta_is_sent_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let meta = serde_json::json!({"kiro": {"settings": {"workflows": {"enabled": true}}}});
        let reply = mock_agent::mode_reply("e2e");
        // The mock refuses session/new without the meta.
        let with = pool(dir.path(), &reply, true, Some(meta), true);
        assert!(with.workflows_enabled());
        assert!(with.get_or_create("t", None).await.is_ok());
        let dir2 = tempfile::tempdir().unwrap();
        let without = pool(dir2.path(), &reply, true, None, true);
        assert!(!without.workflows_enabled());
        assert!(without.get_or_create("t", None).await.is_err());
    }

    #[tokio::test]
    async fn strict_error_is_not_masked_by_a_successful_slash_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad"}}"#;
        // The fallback prompt (id 4) succeeds, yet strict mode must still fail.
        let strict = pool_with_prompt(dir.path(), reply, false, None, true, true);
        let err = strict
            .get_or_create("t", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to set default config option"), "{err}");
        // Non-strict keeps the legacy fallback behaviour.
        let dir2 = tempfile::tempdir().unwrap();
        let lenient = pool_with_prompt(dir2.path(), reply, false, None, false, true);
        assert!(lenient.get_or_create("t", None).await.is_ok());
    }

    /// The spawned agent process itself sees `OPENAB_THREAD_KEY`, set to its pool key, even when
    /// `[agent].env` tries to set it. This goes through `get_or_create`, so it covers the real
    /// spawn path under whichever features the build has: CI runs `acp::pool::` both with default
    /// features and with `acp-mcp`.
    #[tokio::test]
    async fn spawned_agent_sees_its_thread_key() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("thread_key");
        // Record the variable before the mock agent starts answering ACP.
        let script = format!(
            "printf '%s' \"$OPENAB_THREAD_KEY\" > '{}'\n{}",
            seen.display(),
            mock_agent::script("", false)
        );
        let agent = AgentConfig {
            command: "sh".into(),
            args: mock_agent::args(script),
            working_dir: "/tmp".into(),
            env: HashMap::from([(super::THREAD_KEY_ENV.to_string(), "spoofed".to_string())]),
            inherit_env: vec![],
            command_explicit: true,
            session_new_meta: None,
        };
        let p = SessionPool::new_in(agent, 1, 60, HashMap::new(), dir.path().join("state"));
        p.get_or_create("discord:42", None).await.unwrap();
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "discord:42");
    }
}

#[cfg(test)]
mod telegram_upgrade_cleanup_tests {
    use super::{is_legacy_telegram_thread_candidate, SessionPool, TELEGRAM_THREAD_CLEANUP_MARKER};
    use crate::config::AgentConfig;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    struct VecMakeWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for VecMakeWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Serialize tests that hit `cleanup_legacy_mappings`'s tracing callsites.
    ///
    /// In `tracing-core` 0.1.36 (`src/callsite.rs`), `Dispatchers::rebuilder`
    /// uses an unlocked `Rebuilder::JustOne` fast path when at most one scoped
    /// dispatcher is registered. If another test thread with no subscriber (e.g.
    /// `cleanup_legacy_slack_mappings_drops_bare_ts_and_preserves_scoped_keys`
    /// or the retry `SessionPool::new_in` in
    /// `upgrade_skips_marker_and_logs_error_when_map_persist_fails`) registers
    /// the shared `info!` callsite while a sibling test has installed a
    /// thread-local subscriber via `set_default`, the callsite's interest is
    /// cached as `Interest::never()` and the log event is silently dropped.
    static CLEANUP_LOG_LOCK: Mutex<()> = Mutex::new(());

    fn lock_cleanup_logs() -> std::sync::MutexGuard<'static, ()> {
        CLEANUP_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn with_captured_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
        let _lock = lock_cleanup_logs();
        let log_buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer({
                    let log_buf = log_buf.clone();
                    move || VecMakeWriter(log_buf.clone())
                }),
        );
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let res = f();
        let logs = String::from_utf8(log_buf.lock().unwrap().clone()).unwrap();
        (res, logs)
    }

    #[test]
    fn candidate_classifier_distinguishes_legacy_thread_from_group_new_thread_and_other_platforms() {
        // Legacy Telegram thread keys (single positive int) match.
        assert!(is_legacy_telegram_thread_candidate("telegram:2"));
        assert!(is_legacy_telegram_thread_candidate("telegram:42"));
        assert!(is_legacy_telegram_thread_candidate("telegram:123456"));

        // Non-thread Telegram groups/supergroups/channels (negative chat_id) do NOT match.
        assert!(!is_legacy_telegram_thread_candidate("telegram:-1001234567890"));
        assert!(!is_legacy_telegram_thread_candidate("telegram:-412345678"));

        // New-format Telegram thread keys (<chat_id>:<thread_id>) do NOT match.
        assert!(!is_legacy_telegram_thread_candidate("telegram:-1001234567890:42"));
        assert!(!is_legacy_telegram_thread_candidate("telegram:5123456789:42"));

        // Other platforms and malformed keys do NOT match.
        assert!(!is_legacy_telegram_thread_candidate("discord:42"));
        assert!(!is_legacy_telegram_thread_candidate("slack:1700000000.123456"));
        assert!(!is_legacy_telegram_thread_candidate("feishu:om_root"));
        assert!(!is_legacy_telegram_thread_candidate("telegram:"));
        assert!(!is_legacy_telegram_thread_candidate("telegram:0"));
        assert!(!is_legacy_telegram_thread_candidate("telegram:+42"));
        assert!(!is_legacy_telegram_thread_candidate("telegram:abc"));
    }

    #[tokio::test]
    async fn upgrade_drops_only_legacy_telegram_thread_entries_logs_drop_and_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("openab");
        std::fs::create_dir_all(&state_dir).unwrap();

        let seeded_mappings = HashMap::from([
            // Old-format Telegram thread entries -> MUST be dropped
            ("telegram:2".to_string(), "sess_old_topic_2".to_string()),
            ("telegram:42".to_string(), "sess_old_topic_42".to_string()),
            // Non-thread Telegram group/supergroup -> MUST be preserved
            (
                "telegram:-1001234567890".to_string(),
                "sess_tg_supergroup".to_string(),
            ),
            (
                "telegram:-412345678".to_string(),
                "sess_tg_group".to_string(),
            ),
            // New-format Telegram thread -> MUST be preserved
            (
                "telegram:-1001234567890:42".to_string(),
                "sess_tg_new_topic".to_string(),
            ),
            // Other platforms -> MUST be preserved
            ("discord:999888777".to_string(), "sess_discord".to_string()),
            (
                "slack:C123:1700000000.123456".to_string(),
                "sess_slack".to_string(),
            ),
            ("feishu:om_root123".to_string(), "sess_feishu".to_string()),
            (
                "acp:acp_00000000-0000-0000-0000-000000000000".to_string(),
                "sess_00000000-0000-0000-0000-000000000000".to_string(),
            ),
        ]);
        let seeded_meta = HashMap::from([
            ("telegram:42".to_string(), "/ws/old-topic".to_string()),
            (
                "telegram:-1001234567890".to_string(),
                "/ws/tg-group".to_string(),
            ),
            ("discord:999888777".to_string(), "/ws/discord".to_string()),
        ]);

        std::fs::write(
            state_dir.join("thread_map.json"),
            serde_json::to_string_pretty(&seeded_mappings).unwrap(),
        )
        .unwrap();
        std::fs::write(
            state_dir.join("session_meta.json"),
            serde_json::to_string_pretty(&seeded_meta).unwrap(),
        )
        .unwrap();

        let (pool, logs) = with_captured_logs(|| {
            SessionPool::new_in(
                AgentConfig::default(),
                4,
                60,
                HashMap::new(),
                state_dir.clone(),
            )
        });
        assert!(
            logs.contains("dropped legacy telegram thread mappings during one-time upgrade cleanup"),
            "expected drop log, got: {logs}"
        );
        assert!(logs.contains("telegram:2"), "expected dropped key in log: {logs}");
        assert!(logs.contains("telegram:42"), "expected dropped key in log: {logs}");

        {
            let state = pool.state.read().await;
            assert!(!state.persisted.contains_key("telegram:2"));
            assert!(!state.persisted.contains_key("telegram:42"));
            assert!(!state.suspended.contains_key("telegram:2"));
            assert!(!state.suspended.contains_key("telegram:42"));
            assert!(!state.session_workdirs.contains_key("telegram:42"));

            assert_eq!(
                state.persisted.get("telegram:-1001234567890").map(String::as_str),
                Some("sess_tg_supergroup")
            );
            assert_eq!(
                state.persisted.get("telegram:-412345678").map(String::as_str),
                Some("sess_tg_group")
            );
            assert_eq!(
                state.persisted.get("telegram:-1001234567890:42").map(String::as_str),
                Some("sess_tg_new_topic")
            );
            assert_eq!(
                state.persisted.get("discord:999888777").map(String::as_str),
                Some("sess_discord")
            );
            assert_eq!(
                state.persisted.get("slack:C123:1700000000.123456").map(String::as_str),
                Some("sess_slack")
            );
            assert_eq!(
                state.persisted.get("feishu:om_root123").map(String::as_str),
                Some("sess_feishu")
            );
            assert_eq!(
                state
                    .persisted
                    .get("acp:acp_00000000-0000-0000-0000-000000000000")
                    .map(String::as_str),
                Some("sess_00000000-0000-0000-0000-000000000000")
            );
            assert_eq!(
                state.session_workdirs.get("telegram:-1001234567890").map(String::as_str),
                Some("/ws/tg-group")
            );
            assert_eq!(
                state.session_workdirs.get("discord:999888777").map(String::as_str),
                Some("/ws/discord")
            );
        }

        // Verify disk files were updated and marker was created.
        assert!(state_dir.join(TELEGRAM_THREAD_CLEANUP_MARKER).exists());
        let on_disk_map: HashMap<String, String> = serde_json::from_str(
            &std::fs::read_to_string(state_dir.join("thread_map.json")).unwrap(),
        )
        .unwrap();
        assert!(!on_disk_map.contains_key("telegram:2"));
        assert!(!on_disk_map.contains_key("telegram:42"));
        assert!(on_disk_map.contains_key("telegram:-1001234567890"));
        assert!(on_disk_map.contains_key("telegram:-1001234567890:42"));

        // Simulate post-upgrade Telegram DM saved on disk and restarted: marker prevents re-drop.
        let mut post_upgrade_map = on_disk_map;
        post_upgrade_map.insert("telegram:5123456789".to_string(), "sess_tg_dm".to_string());
        std::fs::write(
            state_dir.join("thread_map.json"),
            serde_json::to_string_pretty(&post_upgrade_map).unwrap(),
        )
        .unwrap();

        let pool_after_restart = {
            let _lock = lock_cleanup_logs();
            SessionPool::new_in(
                AgentConfig::default(),
                4,
                60,
                HashMap::new(),
                state_dir.clone(),
            )
        };
        let state2 = pool_after_restart.state.read().await;
        assert_eq!(
            state2.persisted.get("telegram:5123456789").map(String::as_str),
            Some("sess_tg_dm"),
            "post-upgrade Telegram DM sessions must survive subsequent restarts"
        );
    }

    #[tokio::test]
    async fn upgrade_skips_marker_and_logs_error_when_map_persist_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("openab");
        std::fs::create_dir_all(&state_dir).unwrap();

        let seeded = HashMap::from([
            ("telegram:42".to_string(), "sess_old_topic_42".to_string()),
            (
                "telegram:-1001234567890".to_string(),
                "sess_tg_supergroup".to_string(),
            ),
        ]);
        std::fs::write(
            state_dir.join("thread_map.json"),
            serde_json::to_string_pretty(&seeded).unwrap(),
        )
        .unwrap();

        // Pre-create thread_map.json.tmp as a directory so write_json_map fails with EISDIR.
        std::fs::create_dir_all(state_dir.join("thread_map.json.tmp")).unwrap();

        let (pool, logs) = with_captured_logs(|| {
            SessionPool::new_in(
                AgentConfig::default(),
                4,
                60,
                HashMap::new(),
                state_dir.clone(),
            )
        });
        assert!(
            logs.contains("skipping marker so cleanup retries on next startup"),
            "expected error log when map persist fails, got: {logs}"
        );
        assert!(
            !state_dir.join(TELEGRAM_THREAD_CLEANUP_MARKER).exists(),
            "marker must NOT be written when persisting cleaned map failed"
        );
        // In-memory state for this run still dropped the legacy key.
        assert!(!pool.state.read().await.persisted.contains_key("telegram:42"));

        // Once the transient write obstruction is removed, the next startup retries and succeeds.
        std::fs::remove_dir(state_dir.join("thread_map.json.tmp")).unwrap();
        let _pool_retry = {
            let _lock = lock_cleanup_logs();
            SessionPool::new_in(
                AgentConfig::default(),
                4,
                60,
                HashMap::new(),
                state_dir.clone(),
            )
        };
        assert!(state_dir.join(TELEGRAM_THREAD_CLEANUP_MARKER).is_file());
        let on_disk_map: HashMap<String, String> = serde_json::from_str(
            &std::fs::read_to_string(state_dir.join("thread_map.json")).unwrap(),
        )
        .unwrap();
        assert!(!on_disk_map.contains_key("telegram:42"));
        assert!(on_disk_map.contains_key("telegram:-1001234567890"));
    }

    #[tokio::test]
    async fn upgrade_logs_error_when_marker_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("openab");
        std::fs::create_dir_all(&state_dir).unwrap();

        // Pre-create marker temp path as a directory so atomic marker write fails.
        std::fs::create_dir_all(state_dir.join(format!("{TELEGRAM_THREAD_CLEANUP_MARKER}.tmp")))
            .unwrap();

        let (_pool, logs) = with_captured_logs(|| {
            SessionPool::new_in(
                AgentConfig::default(),
                4,
                60,
                HashMap::new(),
                state_dir.clone(),
            )
        });
        assert!(
            logs.contains("legacy cleanup marker write failed")
                && logs.contains("platform=\"telegram\""),
            "expected error log when marker write fails, got: {logs}"
        );
        assert!(!state_dir.join(TELEGRAM_THREAD_CLEANUP_MARKER).is_file());
    }

    #[test]
    fn legacy_slack_candidate_matches_only_bare_ts_keys() {
        use super::is_legacy_slack_thread_candidate;
        assert!(is_legacy_slack_thread_candidate("slack:1700000000.123456"));
        assert!(!is_legacy_slack_thread_candidate("slack:C123:1700000000.123456"));
        assert!(!is_legacy_slack_thread_candidate("slack:C123"));
        assert!(!is_legacy_slack_thread_candidate("slack:"));
        assert!(!is_legacy_slack_thread_candidate("slack:1700000000"));
        assert!(!is_legacy_slack_thread_candidate("telegram:42"));
    }

    #[tokio::test]
    async fn cleanup_legacy_slack_mappings_drops_bare_ts_and_preserves_scoped_keys() {
        use super::SLACK_THREAD_CLEANUP_MARKER;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let seeded_mappings = HashMap::from([
            ("slack:1700000000.123456".to_string(), "sess_old_slack".to_string()),
            ("slack:C123:1700000000.123456".to_string(), "sess_new_slack".to_string()),
            ("slack:C999".to_string(), "sess_slack_channel".to_string()),
        ]);
        std::fs::write(
            state_dir.join("thread_map.json"),
            serde_json::to_string_pretty(&seeded_mappings).unwrap(),
        )
        .unwrap();

        let pool = {
            let _lock = lock_cleanup_logs();
            SessionPool::new_in(
                AgentConfig::default(),
                4,
                60,
                HashMap::new(),
                state_dir.clone(),
            )
        };
        let state = pool.state.read().await;
        assert!(!state.persisted.contains_key("slack:1700000000.123456"));
        assert_eq!(
            state.persisted.get("slack:C123:1700000000.123456").map(String::as_str),
            Some("sess_new_slack")
        );
        assert_eq!(
            state.persisted.get("slack:C999").map(String::as_str),
            Some("sess_slack_channel")
        );
        assert!(state_dir.join(SLACK_THREAD_CLEANUP_MARKER).is_file());
    }
}
