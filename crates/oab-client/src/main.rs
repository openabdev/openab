use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use oab_client::client_config::{record_client_config_with_daemon, DaemonLaunchConfig};
use oab_client::filter::MentionFilter;
use oab_client::forward::{run_forward, ForwardConfig, ForwardExit, Shutdown, WebhookUrl};
use oab_client::gateway::{
    read_daemon_status, run_daemon, BackoffConfig, DaemonConfig, DEFAULT_GATEWAY_URL,
};
use oab_client::inbox::{
    ack_offset, inbox_path, now_ms, read_unread, read_watermark, set_in_flight,
};
use oab_client::lock::{
    probe_lock_info, WaiterLock, WatermarkLock, DAEMON_LOCK_FILE, WAITER_LOCK_FILE,
};
use oab_client::supervision::{
    evaluate_combined_hook_with_waiter_option, DEFAULT_DEGRADED_THRESHOLD_SECS,
    DEFAULT_TICK_CADENCE_SECS,
};
use oab_client::token::{load_token, load_token_async, read_secret_file, TokenSource};
use oab_client::uds::NotifyListener;
use serde_json::json;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "oab-client",
    version,
    about = "Per-agent chat-platform client (Discord x Muse PoC)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the Discord Gateway daemon, writing matched mentions to the JSONL inbox
    /// and sending bare UDS wake signals.
    Daemon(Box<DaemonArgs>),
    /// Acquire waiter flock, pre-check inbox, and block on UDS until new events arrive.
    Wait(WaitArgs),
    /// Reply to a stored inbox event, gated by the trusted-sender list (#1663).
    Reply(ReplyArgs),
    /// Fire the typing indicator for a stored inbox event (receipt signal).
    Typing(TypingArgs),
    /// Advance the persistent watermark to <offset> and clear/update in_flight state.
    Ack(AckArgs),
    /// Run the combined daemon-supervision and wake-chain hook tick.
    HookCheck(HookCheckArgs),
    /// Report daemon + waiter liveness, Gateway readiness, and inbox unread status.
    Status(StatusArgs),
    /// Deliver inbox events, in order, to a runtime's inbound HTTP webhook and
    /// ack each one after a 2xx. Exclusive with `wait` on the same state dir.
    Forward(ForwardArgs),
}

fn default_state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("OAB_CLIENT_STATE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/state/oab-client");
    }
    PathBuf::from(".oab-client")
}

#[derive(Args, Debug)]
struct TokenArgs {
    /// Read bot token from an open file descriptor (surrogate/memfd/pipe).
    #[arg(long, group = "token_source")]
    token_fd: Option<RawFd>,

    /// Read bot token from a 0600 regular file (e.g. tmpfs secret file; use --token-fd for open descriptors).
    #[arg(long, group = "token_source")]
    token_file: Option<PathBuf>,

    /// [PoC-only fallback] Read bot token from an environment variable.
    /// Requires `--allow-insecure-token-env`.
    #[arg(long, group = "token_source")]
    token_env: Option<String>,

    /// Explicitly opt in to reading `--token-env` (insecure: readable via /proc/<pid>/environ).
    #[arg(long, default_value_t = false)]
    allow_insecure_token_env: bool,

    /// Fetch the bot token from an authenticated vending endpoint (#1662)
    /// instead of holding it locally. Requires `--token-vendor-key-fd` or
    /// `--token-vendor-key-file` for the per-workload client key.
    #[arg(long, group = "token_source")]
    token_vendor_url: Option<String>,

    /// Read the vending client key from an open file descriptor.
    #[arg(long)]
    token_vendor_key_fd: Option<RawFd>,

    /// Read the vending client key from a 0600 regular file.
    #[arg(long)]
    token_vendor_key_file: Option<PathBuf>,

    /// Allow a plain http:// vending URL (local stub testing only).
    #[arg(long, default_value_t = false)]
    allow_insecure_vendor_url: bool,
}

impl TokenArgs {
    fn to_source(&self) -> Result<TokenSource> {
        if let Some(url) = &self.token_vendor_url {
            if self.token_fd.is_some() || self.token_file.is_some() || self.token_env.is_some() {
                anyhow::bail!(
                    "--token-vendor-url cannot be combined with --token-fd/--token-file/--token-env"
                );
            }
            let key_source = if let Some(fd) = self.token_vendor_key_fd {
                TokenSource::Fd(fd)
            } else if let Some(path) = &self.token_vendor_key_file {
                TokenSource::File(path.clone())
            } else {
                anyhow::bail!(
                    "--token-vendor-url requires --token-vendor-key-fd or --token-vendor-key-file"
                );
            };
            return Ok(TokenSource::Vendor {
                url: url.clone(),
                key_source: Box::new(key_source),
                allow_insecure_url: self.allow_insecure_vendor_url,
            });
        }
        if self.token_vendor_key_fd.is_some() || self.token_vendor_key_file.is_some() {
            anyhow::bail!("--token-vendor-key-* requires --token-vendor-url");
        }
        if let Some(fd) = self.token_fd {
            Ok(TokenSource::Fd(fd))
        } else if let Some(path) = &self.token_file {
            Ok(TokenSource::File(path.clone()))
        } else if let Some(var) = &self.token_env {
            Ok(TokenSource::Env {
                var: var.clone(),
                allow_insecure: self.allow_insecure_token_env,
            })
        } else {
            anyhow::bail!(
                "one of --token-fd, --token-file, --token-env, or --token-vendor-url is required"
            )
        }
    }
}

/// Wrapper for `--proxy-url` whose `Debug` and `Display` implementations
/// redact embedded userinfo so raw credentials cannot leak via `{:?}` logging.
#[derive(Clone)]
struct RedactedProxyUrl(String);

impl RedactedProxyUrl {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for RedactedProxyUrl {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

impl std::fmt::Debug for RedactedProxyUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RedactedProxyUrl")
            .field(&oab_client::proxy::redact_proxy_url(&self.0))
            .finish()
    }
}

impl std::fmt::Display for RedactedProxyUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&oab_client::proxy::redact_proxy_url(&self.0))
    }
}

#[derive(Args, Debug)]
struct DaemonArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// Bot user ID used for mention matching and self-message filtering.
    #[arg(long)]
    bot_id: String,

    /// Optional guild ID allowlist.
    #[arg(long)]
    guild_id: Option<String>,

    /// Optional channel ID allowlist.
    #[arg(long)]
    channel_id: Option<String>,

    /// Optional role ID allowlist for role mentions.
    #[arg(long)]
    role_id: Option<String>,

    /// Allow direct messages (guild_id == null).
    #[arg(long, default_value_t = false)]
    allow_dm: bool,

    /// Explicitly allow running without --guild-id / --channel-id scope restrictions.
    #[arg(long, default_value_t = false)]
    allow_all_scopes: bool,

    /// Explicitly allow any non-bot human author without --allowed-author (fail-closed by default).
    #[arg(long, default_value_t = false)]
    allow_all_authors: bool,

    /// Optional human author ID allowlist (repeatable). When set, only listed humans trigger.
    #[arg(long = "allowed-author")]
    allowed_authors: Vec<String>,

    /// Optional trusted bot user ID allowlist (repeatable). Untrusted bots are always rejected.
    #[arg(long = "trusted-bot")]
    trusted_bots: Vec<String>,

    /// Trusted human sender user IDs (repeatable, #1663). Unioned with
    /// `<state-dir>/trusted_senders.json`. When the combined list is
    /// non-empty, mentions from any other human are discarded before
    /// they reach the inbox.
    #[arg(long = "trusted-sender")]
    trusted_senders: Vec<String>,

    /// Discord Gateway WSS URL.
    #[arg(long, default_value = DEFAULT_GATEWAY_URL)]
    gateway_url: String,

    /// HTTP CONNECT egress proxy for the Gateway connection
    /// (e.g. http://proxy.example.com:3128). Overrides the HTTPS_PROXY /
    /// https_proxy / HTTP_PROXY / http_proxy environment variables, which
    /// are used when this flag is absent. TLS runs to Discord inside the
    /// tunnel using WebPKI plus the host's native root store (so an
    /// intercepting proxy with a locally installed CA can inspect traffic;
    /// otherwise it never sees plaintext).
    /// For env-derived proxies, NO_PROXY / no_proxy bypasses the proxy for
    /// the Gateway host (and the bypass is logged; CIDR entries are not
    /// supported); an explicit --proxy-url is never bypassed. Warning:
    /// credentials embedded in a proxy URL are visible in the process list,
    /// and proxy auth over http:// is sent to the proxy in cleartext — prefer
    /// credential-free proxy URLs.
    #[arg(long)]
    proxy_url: Option<RedactedProxyUrl>,

    /// [Test-only] Allow plaintext ws:// or non-Discord gateway URLs (for local mock servers).
    #[arg(long, default_value_t = false, hide = true)]
    allow_insecure_gateway_url: bool,

    #[command(flatten)]
    token: TokenArgs,

    /// Minimum reconnect backoff in milliseconds (default 5000ms for IDENTIFY quota).
    #[arg(long, default_value_t = 5_000)]
    min_backoff_ms: u64,

    /// Maximum reconnect backoff in milliseconds.
    #[arg(long, default_value_t = 300_000)]
    max_backoff_ms: u64,

    /// Minimum op 9 invalid-session jitter in milliseconds.
    #[arg(long, default_value_t = 1_000)]
    jitter_min_ms: u64,

    /// Maximum op 9 invalid-session jitter in milliseconds.
    #[arg(long, default_value_t = 5_000)]
    jitter_max_ms: u64,
}

#[derive(Args, Debug)]
struct WaitArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// Optional timeout in seconds. Exits with code 124 on timeout.
    #[arg(long)]
    timeout_secs: Option<u64>,
}

#[derive(Args, Debug)]
struct AckArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// Highest processed inbox offset to acknowledge.
    offset: u64,
}

#[derive(Args, Debug)]
struct ReplyArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// Inbox offset of the event to reply to. The author is read from the
    /// stored event and checked against `<state-dir>/trusted_senders.json`;
    /// there is deliberately no flag to supply or widen the trusted list.
    #[arg(long)]
    offset: u64,

    /// Reply text (max 2000 characters).
    #[arg(long)]
    content: String,
    // Deliberately NO token-source or proxy flags: the send commands read
    // the token source the daemon recorded in client_config.json, so a
    // caller cannot redirect the token fetch (or the vending client key)
    // to an endpoint of its choosing.
}

#[derive(Args, Debug)]
struct TypingArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// Inbox offset of the event whose channel gets the typing indicator.
    /// The channel is read from the stored event.
    #[arg(long)]
    offset: u64,

    /// Keep re-firing the indicator (every ~7s) for this many seconds,
    /// stopping early once a reply for the offset is recorded as sent.
    #[arg(long)]
    sustain_secs: Option<u64>,
    // No token-source or proxy flags either — see ReplyArgs.
}

#[derive(Args, Debug)]
struct HookCheckArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// Grace window in seconds for an in-flight batch before hook re-delivers.
    #[arg(long, default_value_t = 120)]
    grace_secs: u64,

    /// Check and emit verdict only; no launches and no state mutations.
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// Bounded wait in milliseconds for post-relaunch daemon READY check.
    #[arg(long, default_value_t = 3000)]
    repair_wait_ms: u64,

    /// Tick cadence in seconds used to scale the relaunch circuit-breaker window.
    #[arg(long, default_value_t = DEFAULT_TICK_CADENCE_SECS)]
    tick_cadence_secs: u64,

    /// Sustained degradation duration in seconds before reporting `daemon_degraded`.
    #[arg(long, default_value_t = DEFAULT_DEGRADED_THRESHOLD_SECS)]
    degraded_threshold_secs: u64,

    /// Opt-in: relaunch detached `oab-client wait` when `WakeRearm` fires and no waiter
    /// or `oab-client-supervise-waiter.sh` owns the state dir.
    ///
    /// Mutually exclusive with `oab-client-supervise-waiter.sh` / `oab-client-guard.sh`
    /// deployments and `forward` — do not combine them. The relaunched waiter's wake
    /// output is currently written only to `<state_dir>/logs/waiter.log` with no
    /// consumer or callback, so this opt-in path does not deliver notifications.
    #[arg(long, default_value_t = false)]
    relaunch_waiter: bool,
}

#[derive(Args, Debug)]
struct StatusArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,
}

#[derive(Args, Debug)]
struct ForwardArgs {
    /// Directory for inbox.jsonl, watermark, notify.sock, and lock state.
    #[arg(long, default_value_os_t = default_state_dir())]
    state_dir: PathBuf,

    /// File holding the webhook URL. The path and query may carry a
    /// credential, so only scheme and host are ever logged. Checked like the
    /// key file: a regular file (not a symlink) owned by you, with no group
    /// or other permission bits (e.g. 0600 or 0400), at most 8 KiB.
    #[arg(long)]
    webhook_url_file: PathBuf,

    /// Read the webhook bearer key from an open file descriptor.
    #[arg(long, group = "webhook_key")]
    webhook_key_fd: Option<RawFd>,

    /// Read the webhook bearer key from a file path (same checks as
    /// --webhook-url-file).
    #[arg(long, group = "webhook_key")]
    webhook_key_file: Option<PathBuf>,

    /// Per-request timeout in seconds (at least 1).
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,

    /// While the inbox is drained, re-check it this often in case a notify
    /// was lost (at least 1). An interval, not a delivery deadline.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    recheck_secs: u64,

    /// Minimum retry backoff in milliseconds (at least 1).
    #[arg(long, default_value_t = 1_000, value_parser = clap::value_parser!(u64).range(1..))]
    min_backoff_ms: u64,

    /// Maximum retry backoff in milliseconds (at least --min-backoff-ms).
    #[arg(long, default_value_t = 300_000, value_parser = clap::value_parser!(u64).range(1..))]
    max_backoff_ms: u64,

    /// Allow a plain-http webhook URL on a loopback host (tests only).
    #[arg(long, default_value_t = false, hide = true)]
    allow_insecure_loopback_http: bool,
}

/// Exit code when `forward` stops on a non-retryable answer.
const EXIT_FORWARD_STOPPED: i32 = 3;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Daemon(args) => {
            let trusted_senders =
                oab_client::trusted::load_trusted_senders(&args.state_dir, &args.trusted_senders)?;
            let daemon_launch_cfg = DaemonLaunchConfig {
                bot_id: args.bot_id.clone(),
                guild_id: args.guild_id.clone(),
                channel_id: args.channel_id.clone(),
                role_id: args.role_id.clone(),
                allow_dm: args.allow_dm,
                allow_all_scopes: args.allow_all_scopes,
                allow_all_authors: args.allow_all_authors,
                allowed_authors: args.allowed_authors.clone(),
                trusted_bots: args.trusted_bots.clone(),
                trusted_senders: args.trusted_senders.clone(),
                gateway_url: if args.gateway_url == DEFAULT_GATEWAY_URL {
                    None
                } else {
                    Some(args.gateway_url.clone())
                },
                allow_insecure_gateway_url: args.allow_insecure_gateway_url,
            };
            let filter = MentionFilter {
                bot_id: args.bot_id,
                guild_id: args.guild_id,
                channel_id: args.channel_id,
                role_id: args.role_id,
                allow_dm: args.allow_dm,
                allow_all_scopes: args.allow_all_scopes,
                allow_all_authors: args.allow_all_authors,
                allowed_authors: args.allowed_authors,
                trusted_bots: args.trusted_bots,
                trusted_senders,
            };
            filter.validate()?;
            oab_client::gateway::validate_gateway_url(
                &args.gateway_url,
                args.allow_insecure_gateway_url,
            )?;
            let source = args.token.to_source()?;
            let token =
                load_token_async(&source, args.proxy_url.as_ref().map(|u| u.as_str())).await?;
            // Record the token-source shape for the send commands:
            // reply/typing read client_config.json and take no token
            // flags of their own (by design — see client_config.rs).
            if let Err(e) = record_client_config_with_daemon(
                &args.state_dir,
                &source,
                args.proxy_url.as_ref().map(|u| u.as_str()),
                Some(daemon_launch_cfg),
            ) {
                eprintln!("warning: failed to record client config for reply/typing: {e:#}");
            }
            let cfg = DaemonConfig {
                gateway_url: args.gateway_url,
                token,
                filter,
                state_dir: args.state_dir,
                backoff: BackoffConfig {
                    min_backoff_ms: args.min_backoff_ms,
                    max_backoff_ms: args.max_backoff_ms,
                    invalid_session_jitter_min_ms: args.jitter_min_ms,
                    invalid_session_jitter_max_ms: args.jitter_max_ms,
                },
                allow_insecure_ws: args.allow_insecure_gateway_url,
                proxy_url: args.proxy_url.map(|u| u.as_str().to_string()),
                discord_api_base: None,
            };
            install_daemon_panic_hook();
            if let Err(err) = run_daemon(cfg).await {
                tracing::error!(
                    pid = std::process::id(),
                    error = %err,
                    "oab-client daemon exited with error"
                );
                return Err(err);
            }
            tracing::info!(pid = std::process::id(), "oab-client daemon exited");
        }
        Commands::Wait(args) => {
            let code = run_wait(args).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Ack(args) => {
            // Serialized with `forward`'s acks; blocks while one is in progress.
            let _guard = WatermarkLock::acquire(&args.state_dir)?;
            let res = ack_offset(&args.state_dir, args.offset)?;
            println!(
                "{}",
                json!({
                    "status": "acked",
                    "watermark": res.watermark,
                    "requested": res.requested,
                    "max_offset": res.max_offset,
                    "clamped": res.clamped,
                })
            );
        }
        Commands::Reply(args) => {
            let code =
                oab_client::reply::run_reply(&args.state_dir, args.offset, &args.content).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Typing(args) => {
            let code =
                oab_client::reply::run_typing(&args.state_dir, args.offset, args.sustain_secs)
                    .await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::HookCheck(args) => {
            let verdict = evaluate_combined_hook_with_waiter_option(
                &args.state_dir,
                args.grace_secs,
                args.dry_run,
                args.repair_wait_ms,
                args.tick_cadence_secs,
                args.degraded_threshold_secs,
                args.relaunch_waiter,
            )?;
            println!("{}", serde_json::to_string(&verdict)?);
            if verdict.exit_code != 0 {
                std::process::exit(verdict.exit_code);
            }
        }
        Commands::Status(args) => {
            let daemon_info = probe_lock_info(&args.state_dir, DAEMON_LOCK_FILE)?;
            let waiter_info = probe_lock_info(&args.state_dir, WAITER_LOCK_FILE)?;
            let daemon_alive = daemon_info.is_some();
            let waiter_alive = waiter_info.is_some();
            let daemon_status = read_daemon_status(&args.state_dir);
            let gateway_ready =
                daemon_alive && daemon_status.as_ref().is_some_and(|s| s.status == "ready");
            let watermark = read_watermark(&args.state_dir)?;
            let unread = read_unread(&args.state_dir, watermark)?;
            println!(
                "{}",
                json!({
                    "daemon_alive": daemon_alive,
                    "daemon_pid": daemon_info.map(|i| i.pid),
                    "waiter_alive": waiter_alive,
                    "waiter_pid": waiter_info.map(|i| i.pid),
                    "gateway_ready": gateway_ready,
                    "daemon_status": daemon_status,
                    "watermark": watermark,
                    "unread_count": unread.len(),
                })
            );
        }
        Commands::Forward(args) => {
            let code = run_forward_cmd(args).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
    }
    Ok(())
}

fn install_daemon_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        tracing::error!(
            pid = std::process::id(),
            location = %location,
            payload = %payload,
            "oab-client daemon panicked"
        );
        prev(info);
    }));
}

async fn run_forward_cmd(args: ForwardArgs) -> Result<i32> {
    if args.max_backoff_ms < args.min_backoff_ms {
        anyhow::bail!("--max-backoff-ms must be at least --min-backoff-ms");
    }
    // Armed before anything else so a signal is never lost mid-request.
    let shutdown = Shutdown::install()?;
    // Same checks as the key file: the URL can carry the receiver credential.
    let raw_url = read_secret_file(&args.webhook_url_file, "webhook URL file")?;
    let url = WebhookUrl::parse(&raw_url, args.allow_insecure_loopback_http)?;
    drop(raw_url);
    let key = match (args.webhook_key_fd, &args.webhook_key_file) {
        (Some(fd), _) => Some(load_token(&TokenSource::Fd(fd)).context("webhook key")?),
        (None, Some(path)) => {
            Some(load_token(&TokenSource::File(path.clone())).context("webhook key")?)
        }
        (None, None) => None,
    };
    let cfg = ForwardConfig {
        state_dir: args.state_dir,
        url,
        key,
        request_timeout: Duration::from_secs(args.timeout_secs),
        recheck: Duration::from_secs(args.recheck_secs),
        min_backoff: Duration::from_millis(args.min_backoff_ms),
        max_backoff: Duration::from_millis(args.max_backoff_ms),
    };
    match run_forward(cfg, shutdown).await? {
        ForwardExit::Interrupted => Ok(130),
        ForwardExit::Stopped {
            offset,
            http_status,
        } => {
            println!(
                "{}",
                json!({ "status": "stopped", "offset": offset, "http_status": http_status })
            );
            Ok(EXIT_FORWARD_STOPPED)
        }
    }
}

async fn run_wait(args: WaitArgs) -> Result<i32> {
    let _lock = WaiterLock::acquire(&args.state_dir)?;
    // Bind UDS BEFORE level-triggered inbox pre-check so no notify between
    // pre-check and accept() can be missed.
    let listener = NotifyListener::bind(&args.state_dir)?;

    if let Some(summary) = check_and_mark_unread(&args.state_dir)? {
        println!("{summary}");
        return Ok(0);
    }

    let deadline = args
        .timeout_secs
        .map(|s| tokio::time::Instant::now() + Duration::from_secs(s));

    loop {
        let wait_fut = listener.wait_signal();
        tokio::select! {
            res = wait_fut => {
                res?;
                if let Some(summary) = check_and_mark_unread(&args.state_dir)? {
                    println!("{summary}");
                    return Ok(0);
                }
            }
            _ = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                println!("{}", json!({ "status": "timeout" }));
                return Ok(124);
            }
            _ = tokio::signal::ctrl_c() => {
                return Ok(130);
            }
        }
    }
}

fn check_and_mark_unread(state_dir: &std::path::Path) -> Result<Option<String>> {
    let watermark = read_watermark(state_dir)?;
    let unread = read_unread(state_dir, watermark)?;
    let (Some(first), Some(last)) = (unread.first(), unread.last()) else {
        return Ok(None);
    };

    // Mark batch in-flight for hook grace protection, but NEVER advance watermark here.
    set_in_flight(state_dir, first.offset, last.offset, now_ms())?;

    let summary = json!({
        "status": "unread",
        "count": unread.len(),
        "from_offset": first.offset,
        "to_offset": last.offset,
        "inbox": inbox_path(state_dir),
    });
    Ok(Some(summary.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_args_debug_redacts_proxy_credentials() {
        let cli = Cli::try_parse_from([
            "oab-client",
            "daemon",
            "--bot-id",
            "123",
            "--allow-all-scopes",
            "--allow-all-authors",
            "--token-file",
            "/dev/null",
            "--proxy-url",
            "http://user:topsecret@proxy.example.com:3128",
        ])
        .unwrap();
        let dbg = format!("{cli:?}");
        assert!(!dbg.contains("topsecret"), "{dbg}");
        assert!(dbg.contains("proxy.example.com:3128"), "{dbg}");
        let Commands::Daemon(daemon_args) = cli.command else {
            panic!("expected Daemon")
        };
        let disp = format!("{}", daemon_args.proxy_url.unwrap());
        assert!(!disp.contains("topsecret"), "{disp}");
        assert!(disp.contains("proxy.example.com:3128"), "{disp}");
    }
}
