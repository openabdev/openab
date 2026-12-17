//! `oab-client forward`: a southbound surface for agent runtimes whose native
//! trigger is an inbound HTTP webhook (first verified receiver: a Grok Bot
//! routine webhook).
//!
//! Contract with the rest of the crate:
//!
//! * It is the single consumer of a state dir. It holds the same waiter
//!   `flock` as `oab-client wait`, so the two can never consume the same inbox
//!   at once, and `hook-check` reports `waiter_alive` while it runs.
//! * The signal plane is unchanged: it binds the notify socket before the
//!   level-triggered inbox check, and also re-checks the inbox every
//!   `recheck` interval so a lost notify only delays delivery.
//! * The data plane differs from `wait` on purpose: a remote runtime cannot
//!   read the local inbox, so each event travels in the webhook body.
//! * Events are delivered in offset order, one at a time. `forward` advances
//!   the watermark past an event only after the receiver answered `2xx`, and
//!   never moves it backwards. An operator may still move it with
//!   `oab-client ack` (to skip an event, or to replay); `forward` re-reads it
//!   before every event. If the operator moves it back below the value the
//!   current event was selected from, while that event is in flight or
//!   waiting to retry, `forward` does not ack the event and restarts from the
//!   operator's watermark, so the rewound range (that event included) is
//!   delivered again, as far as its records are still in the inbox: the
//!   daemon's capacity compaction holds [`WatermarkLock`] while reading the
//!   watermark and compacting events at or below it, so a concurrent rewind
//!   cannot race with compaction (only history already compacted before the
//!   rewind cannot be replayed).
//!   All watermark writes and compactions are serialized by
//!   [`WatermarkLock`]. Any answer that is neither success nor retryable stops
//!   the process without an ack, so a misconfiguration never silently drops
//!   events.
//! * SIGINT and SIGTERM are handled from startup: an in-flight request, a
//!   retry wait or an idle wait is cancelled, nothing is acked, the notify
//!   socket is removed and the process exits 130.
//!
//! Delivery is at-least-once. A crash or shutdown after the receiver accepted
//! an event but before the watermark was written re-sends that event; the
//! `Idempotency-Key` header lets a receiver that deduplicates drop it.

use crate::inbox::{
    clear_or_advance_in_flight, read_unread_bounded, read_watermark, write_watermark, InboxEvent,
};
use crate::lock::{WaiterLock, WatermarkLock};
use crate::token::SecretToken;
use crate::uds::NotifyListener;
use anyhow::{bail, Context, Result};
use rand::Rng;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use reqwest::{StatusCode, Url};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Longest wait honoured from a `Retry-After` header.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

/// Webhook URL whose path and query may carry a credential. Only the scheme
/// and authority are ever displayed.
#[derive(Clone)]
pub struct WebhookUrl(Url);

impl WebhookUrl {
    /// Parse and validate. `https` is required; plain `http` is accepted only
    /// for a loopback host when `allow_insecure_loopback_http` is set (tests).
    pub fn parse(raw: &str, allow_insecure_loopback_http: bool) -> Result<Self> {
        let url = Url::parse(raw.trim())
            .map_err(|_| anyhow::anyhow!("webhook URL is not a valid URL"))?;
        match url.scheme() {
            "https" => {}
            "http" if allow_insecure_loopback_http && is_loopback(&url) => {}
            "http" => bail!(
                "webhook URL must use https (plain http is only allowed for a loopback host with --allow-insecure-loopback-http)"
            ),
            _ => bail!("webhook URL must use https"),
        }
        if url.host_str().is_none() {
            bail!("webhook URL has no host");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("webhook URL must not embed credentials; use --webhook-key-file");
        }
        Ok(Self(url))
    }

    /// `scheme://host[:port]`, safe to log.
    pub fn redacted(&self) -> String {
        redact_url(&self.0)
    }

    pub fn url(&self) -> &Url {
        &self.0
    }
}

impl fmt::Debug for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WebhookUrl({}/<redacted>)", self.redacted())
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

pub fn redact_url(url: &Url) -> String {
    let host = url.host_str().unwrap_or("?");
    match url.port() {
        Some(p) => format!("{}://{}:{}", url.scheme(), host, p),
        None => format!("{}://{}", url.scheme(), host),
    }
}

#[derive(Debug, Clone)]
pub struct ForwardConfig {
    pub state_dir: PathBuf,
    pub url: WebhookUrl,
    pub key: Option<SecretToken>,
    pub request_timeout: Duration,
    pub recheck: Duration,
    pub min_backoff: Duration,
    pub max_backoff: Duration,
}

/// What to do with the event after one HTTP attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Receiver accepted the event: advance the watermark past it.
    Ack,
    /// Transient failure: retry the same event after the given delay, or
    /// after the computed backoff when `None`.
    Retry(Option<Duration>),
    /// Not retryable and not success: stop without acknowledging.
    Stop,
}

/// Classify an HTTP status. 2xx acks; 408, 429 and 5xx retry; everything
/// else (redirects, which are never followed, and other 4xx) stops.
pub fn classify(status: StatusCode, retry_after: Option<&str>, now: SystemTime) -> Outcome {
    if status.is_success() {
        return Outcome::Ack;
    }
    let retryable = status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error();
    if retryable {
        return Outcome::Retry(retry_after.and_then(|v| parse_retry_after(v, now)));
    }
    Outcome::Stop
}

/// Parse `Retry-After` as delay-seconds or an HTTP-date (RFC 9110 §10.2.3;
/// IMF-fixdate, RFC 850 and asctime forms). Malformed values, including
/// signed numbers, yield `None`. Oversized delays saturate, and the result is
/// capped at [`MAX_RETRY_AFTER`].
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let v = value.trim();
    let delay = if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        Duration::from_secs(v.parse::<u64>().unwrap_or(u64::MAX))
    } else {
        let target = httpdate::parse_http_date(v).ok()?;
        target.duration_since(now).unwrap_or(Duration::ZERO)
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

/// Delay before the next attempt: the local jittered backoff, raised to the
/// server's `Retry-After` when that is longer. `Retry-After` never shortens
/// the backoff, so `Retry-After: 0` cannot cause a tight retry loop.
pub fn retry_delay(
    retry_after: Option<Duration>,
    attempt: u32,
    min: Duration,
    max: Duration,
) -> Duration {
    let backoff = backoff_delay(attempt, min, max);
    match retry_after {
        Some(server) => backoff.max(server),
        None => backoff,
    }
}

/// Process-wide shutdown signal, armed once before any work starts so that a
/// SIGINT or SIGTERM is never lost while a request is in flight.
#[derive(Clone)]
pub struct Shutdown(tokio::sync::watch::Receiver<bool>);

impl Shutdown {
    pub fn install() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        let mut int = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
        let mut term = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
        let (tx, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
            let _ = tx.send(true);
        });
        Ok(Self(rx))
    }

    pub fn requested(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn wait(&self) {
        let mut rx = self.0.clone();
        let _ = rx.wait_for(|v| *v).await;
    }
}

/// Exponential backoff with full jitter: uniform in `[min, min * 2^attempt]`,
/// capped at `max`.
pub fn backoff_delay(attempt: u32, min: Duration, max: Duration) -> Duration {
    let ceiling = min
        .checked_mul(1u32.checked_shl(attempt.min(20)).unwrap_or(u32::MAX))
        .unwrap_or(max)
        .min(max);
    if ceiling <= min {
        return min;
    }
    let ms = rand::thread_rng().gen_range(min.as_millis()..=ceiling.as_millis());
    Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
}

/// Result of delivering one event.
#[derive(Debug)]
pub enum Delivery {
    Acked,
    Stopped {
        http_status: u16,
    },
    /// An operator moved the watermark back below the value this event was
    /// selected from while it was waiting to retry; the event is abandoned
    /// and selection restarts from disk.
    Rewound {
        watermark: u64,
    },
}

/// What the forward-only ack did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    /// The watermark now points at the delivered event.
    Advanced,
    /// An operator had already acked at or past the event; left unchanged.
    AlreadyPast,
    /// An operator moved the watermark below the value the event was
    /// selected from; left unchanged so the rewound range is replayed.
    Rewound { watermark: u64 },
}

/// Why `run_forward` returned.
#[derive(Debug)]
pub enum ForwardExit {
    /// SIGINT or SIGTERM.
    Interrupted,
    /// A non-retryable answer; the event at `offset` was not acknowledged.
    Stopped { offset: u64, http_status: u16 },
}

pub fn build_client(cfg: &ForwardConfig) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(cfg.request_timeout)
        .user_agent(concat!("oab-client/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed to build HTTP client")
}

/// Send one event once. Transport errors (timeout, connect, TLS) are
/// reported as retryable with the URL stripped from the message.
pub async fn post_once(
    client: &reqwest::Client,
    cfg: &ForwardConfig,
    event: &InboxEvent,
) -> (Outcome, Option<u16>, String) {
    let body = match serde_json::to_vec(event) {
        Ok(b) => b,
        Err(e) => return (Outcome::Stop, None, format!("serialize: {e}")),
    };
    let mut req = client
        .post(cfg.url.url().clone())
        .header(CONTENT_TYPE, "application/json")
        .header(
            USER_AGENT,
            concat!("oab-client/", env!("CARGO_PKG_VERSION")),
        )
        .header("Idempotency-Key", idempotency_key(event))
        .body(body);
    if let Some(key) = &cfg.key {
        match HeaderValue::from_str(&format!("Bearer {}", key.as_str())) {
            Ok(mut v) => {
                v.set_sensitive(true);
                req = req.header(AUTHORIZATION, v);
            }
            Err(_) => {
                return (
                    Outcome::Stop,
                    None,
                    "webhook key is not a valid header value".into(),
                )
            }
        }
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let retry_after = resp
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            // Response bodies are never read or logged.
            drop(resp);
            let outcome = classify(status, retry_after.as_deref(), SystemTime::now());
            (
                outcome,
                Some(status.as_u16()),
                format!("http {}", status.as_u16()),
            )
        }
        Err(e) => (Outcome::Retry(None), None, transport_error_kind(e)),
    }
}

/// Discord message IDs are globally unique, so they key the event across
/// re-sends and across inbox rebuilds.
pub fn idempotency_key(event: &InboxEvent) -> String {
    if event.kind.as_deref() == Some("reaction") {
        let emoji = event
            .emoji_id
            .as_deref()
            .or(event.emoji_name.as_deref())
            .unwrap_or(event.content.as_str());
        format!(
            "discord:reaction:{}:{}:{}",
            event.message_id, event.author_id, emoji
        )
    } else {
        format!("discord:{}", event.message_id)
    }
}

fn transport_error_kind(e: reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_request() {
        "request"
    } else {
        "transport"
    };
    // `without_url` drops the URL, which may carry a credential.
    format!("{kind}: {}", e.without_url())
}

/// Deliver one event, retrying transient failures until it is acked or
/// stopped. Returns `None` on shutdown (during the request or a retry wait).
/// POST `event` until it is accepted, rejected, rewound or interrupted
/// (`Ok(None)`). `selected_from` is the watermark `event` was selected from.
async fn deliver(
    client: &reqwest::Client,
    cfg: &ForwardConfig,
    event: &InboxEvent,
    selected_from: u64,
    shutdown: &Shutdown,
) -> Result<Option<Delivery>> {
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let (outcome, status, detail) = tokio::select! {
            r = post_once(client, cfg, event) => r,
            _ = shutdown.wait() => return Ok(None),
        };
        match outcome {
            Outcome::Ack => {
                tracing::info!(offset = event.offset, attempt, target = %cfg.url.redacted(), "{detail}: delivered");
                return Ok(Some(Delivery::Acked));
            }
            Outcome::Stop => {
                tracing::error!(offset = event.offset, attempt, target = %cfg.url.redacted(), "{detail}: not retryable, stopping without ack");
                return Ok(Some(Delivery::Stopped {
                    http_status: status.unwrap_or(0),
                }));
            }
            Outcome::Retry(after) => {
                let delay = retry_delay(after, attempt - 1, cfg.min_backoff, cfg.max_backoff);
                tracing::warn!(offset = event.offset, attempt, delay_ms = delay.as_millis() as u64, target = %cfg.url.redacted(), "{detail}: retrying");
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = shutdown.wait() => return Ok(None),
                }
                // Checked after each retry wait, so an operator rewind is
                // replayed after the current wait instead of only once this
                // event finally succeeds. Moving the watermark forward does
                // not cancel the in-flight event.
                let watermark = read_watermark(&cfg.state_dir)?;
                if watermark < selected_from {
                    return Ok(Some(Delivery::Rewound { watermark }));
                }
            }
        }
    }
}

/// Advance the watermark to `offset`, the event delivered after selecting it
/// from watermark `selected_from`. An operator may run `oab-client ack`
/// concurrently: the watermark is left alone if it is already at or past
/// `offset`, or if it was moved back below `selected_from` (a replay request
/// that must not be overwritten). The read-check-write runs under
/// [`WatermarkLock`].
pub fn ack_forward(state_dir: &Path, selected_from: u64, offset: u64) -> Result<AckOutcome> {
    let guard = WatermarkLock::acquire(state_dir)?;
    ack_under_lock(&guard, state_dir, selected_from, offset)
}

/// Like [`ack_forward`], but waits for the lock without blocking the runtime
/// and gives up if shutdown is requested first (`Ok(None)`: not acked, the
/// event is re-sent on the next run).
pub async fn ack_forward_cancellable(
    state_dir: &Path,
    selected_from: u64,
    offset: u64,
    shutdown: &Shutdown,
) -> Result<Option<AckOutcome>> {
    let mut logged = false;
    loop {
        if shutdown.requested() {
            return Ok(None);
        }
        if let Some(guard) = WatermarkLock::try_acquire(state_dir)? {
            return ack_under_lock(&guard, state_dir, selected_from, offset).map(Some);
        }
        if !logged {
            tracing::debug!(offset, "watermark lock busy; waiting");
            logged = true;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            _ = shutdown.wait() => return Ok(None),
        }
    }
}

fn ack_under_lock(
    _guard: &WatermarkLock,
    state_dir: &Path,
    selected_from: u64,
    offset: u64,
) -> Result<AckOutcome> {
    let current = read_watermark(state_dir)?;
    if current < selected_from {
        return Ok(AckOutcome::Rewound { watermark: current });
    }
    if offset <= current {
        return Ok(AckOutcome::AlreadyPast);
    }
    // selected_from <= current < offset: `offset` is the first event after
    // `selected_from`, so no event lies between `current` and `offset`.
    write_watermark(state_dir, offset)?;
    clear_or_advance_in_flight(state_dir, offset)?;
    Ok(AckOutcome::Advanced)
}

fn log_rewind(offset: u64, watermark: u64) {
    tracing::warn!(
        offset,
        watermark,
        "operator moved the watermark back during delivery; not acking, replaying from it"
    );
}

/// Deliver every unread event in offset order. Returns `Some(exit)` when the
/// process must end.
async fn drain(
    client: &reqwest::Client,
    cfg: &ForwardConfig,
    shutdown: &Shutdown,
) -> Result<Option<ForwardExit>> {
    loop {
        if shutdown.requested() {
            return Ok(Some(ForwardExit::Interrupted));
        }
        // Re-read every time: an operator `ack` may have moved the watermark.
        let watermark = read_watermark(&cfg.state_dir)?;
        // Only the next event is needed: deliveries are strictly one at a time.
        let unread = read_unread_bounded(&cfg.state_dir, watermark, 1)?;
        let Some(event) = unread.into_iter().next() else {
            return Ok(None);
        };
        match deliver(client, cfg, &event, watermark, shutdown).await? {
            None => return Ok(Some(ForwardExit::Interrupted)),
            Some(Delivery::Rewound { watermark: now }) => log_rewind(event.offset, now),
            Some(Delivery::Acked) => {
                match ack_forward_cancellable(&cfg.state_dir, watermark, event.offset, shutdown)
                    .await?
                {
                    None => return Ok(Some(ForwardExit::Interrupted)),
                    Some(AckOutcome::Rewound { watermark: now }) => log_rewind(event.offset, now),
                    Some(AckOutcome::Advanced | AckOutcome::AlreadyPast) => {}
                }
            }
            Some(Delivery::Stopped { http_status }) => {
                return Ok(Some(ForwardExit::Stopped {
                    offset: event.offset,
                    http_status,
                }));
            }
        }
    }
}

pub async fn run_forward(cfg: ForwardConfig, shutdown: Shutdown) -> Result<ForwardExit> {
    let _lock = WaiterLock::acquire(&cfg.state_dir)
        .context("cannot become the consumer of this state dir (is `oab-client wait` or another `forward` running?)")?;
    // Bind before the first inbox check so no notify is missed in between.
    let listener = NotifyListener::bind(&cfg.state_dir)?;
    let client = build_client(&cfg)?;
    tracing::info!(target = %cfg.url.redacted(), state_dir = %cfg.state_dir.display(), "forwarding inbox events");

    loop {
        if let Some(exit) = drain(&client, &cfg, &shutdown).await? {
            return Ok(exit);
        }
        tracing::debug!("inbox drained; idle");
        tokio::select! {
            res = listener.wait_signal() => { res?; }
            _ = tokio::time::sleep(cfg.recheck) => {}
            _ = shutdown.wait() => return Ok(ForwardExit::Interrupted),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn classify_statuses() {
        let now = at(0);
        assert_eq!(classify(StatusCode::OK, None, now), Outcome::Ack);
        assert_eq!(classify(StatusCode::ACCEPTED, None, now), Outcome::Ack);
        assert_eq!(classify(StatusCode::NO_CONTENT, None, now), Outcome::Ack);
        assert_eq!(
            classify(StatusCode::REQUEST_TIMEOUT, None, now),
            Outcome::Retry(None)
        );
        assert_eq!(
            classify(StatusCode::TOO_MANY_REQUESTS, Some("7"), now),
            Outcome::Retry(Some(Duration::from_secs(7)))
        );
        assert_eq!(
            classify(StatusCode::BAD_GATEWAY, None, now),
            Outcome::Retry(None)
        );
        assert_eq!(
            classify(StatusCode::SERVICE_UNAVAILABLE, Some("junk"), now),
            Outcome::Retry(None)
        );
        for s in [
            301u16, 302, 307, 308, 400, 401, 403, 404, 405, 409, 410, 422,
        ] {
            assert_eq!(
                classify(StatusCode::from_u16(s).unwrap(), None, now),
                Outcome::Stop,
                "{s}"
            );
        }
    }

    #[test]
    fn retry_after_seconds_date_and_cap() {
        // 1994-11-06 08:49:37 UTC = 784111777
        let now = at(784_111_777 - 30);
        // IMF-fixdate, RFC 850 and asctime forms (RFC 9110 §5.6.7).
        for date in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(
                parse_retry_after(date, now),
                Some(Duration::from_secs(30)),
                "{date}"
            );
        }
        assert_eq!(
            parse_retry_after("99999999999999999999999999", now),
            Some(MAX_RETRY_AFTER)
        );
        assert_eq!(parse_retry_after("+5", now), None);
        assert_eq!(parse_retry_after("1.5", now), None);
        // Date in the past -> retry now.
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", at(784_111_777 + 5)),
            Some(Duration::ZERO)
        );
        assert_eq!(
            parse_retry_after(" 12 ", now),
            Some(Duration::from_secs(12))
        );
        assert_eq!(parse_retry_after("999999", now), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after("-1", now), None);
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("", now), None);
    }

    #[test]
    fn backoff_stays_within_bounds() {
        let min = Duration::from_millis(100);
        let max = Duration::from_secs(5);
        for attempt in 0..40 {
            let d = backoff_delay(attempt, min, max);
            assert!(d >= min && d <= max, "attempt {attempt}: {d:?}");
        }
        assert_eq!(backoff_delay(0, min, max), min);
    }

    #[test]
    fn url_validation_and_redaction() {
        let u =
            WebhookUrl::parse("https://hooks.example.com/v1/trig_SECRET?token=abc", false).unwrap();
        assert_eq!(u.redacted(), "https://hooks.example.com");
        assert!(!format!("{u:?}").contains("SECRET"));
        assert!(!format!("{u:?}").contains("abc"));

        let p = WebhookUrl::parse("https://hooks.example.com:8443/x", false).unwrap();
        assert_eq!(p.redacted(), "https://hooks.example.com:8443");

        assert!(WebhookUrl::parse("http://hooks.example.com/x", false).is_err());
        assert!(WebhookUrl::parse("http://hooks.example.com/x", true).is_err());
        assert!(WebhookUrl::parse("http://127.0.0.1:9/x", false).is_err());
        assert!(WebhookUrl::parse("http://127.0.0.1:9/x", true).is_ok());
        assert!(WebhookUrl::parse("http://[::1]:9/x", true).is_ok());
        assert!(WebhookUrl::parse("ftp://example.com/x", true).is_err());
        assert!(WebhookUrl::parse("https://user:pw@example.com/x", false).is_err());
        let err = WebhookUrl::parse("not a url with SECRET", false).unwrap_err();
        assert!(!err.to_string().contains("SECRET"));
    }

    #[test]
    fn retry_after_raises_but_never_shortens_backoff() {
        let min = Duration::from_millis(200);
        let max = Duration::from_secs(5);
        for attempt in 0..10 {
            assert!(retry_delay(Some(Duration::ZERO), attempt, min, max) >= min);
            assert!(retry_delay(None, attempt, min, max) >= min);
            assert!(
                retry_delay(Some(Duration::from_secs(30)), attempt, min, max)
                    >= Duration::from_secs(30)
            );
        }
    }

    #[test]
    fn concurrent_acks_never_move_the_watermark_back() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_path_buf();
        let off = |t: u64, i: u64| 1 + (i * 8 + t) % 400;
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..50u64 {
                        ack_forward(&path, 0, off(t, i)).unwrap();
                        let w = read_watermark(&path).unwrap();
                        assert!(w >= off(t, i), "watermark {w} behind ack {}", off(t, i));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let max = (0..8u64)
            .flat_map(|t| (0..50u64).map(move |i| off(t, i)))
            .max()
            .unwrap();
        assert_eq!(read_watermark(&path).unwrap(), max);
    }

    #[test]
    fn ack_forward_only_moves_forward() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(ack_forward(dir.path(), 0, 3).unwrap(), AckOutcome::Advanced);
        assert_eq!(read_watermark(dir.path()).unwrap(), 3);
        // An operator acked further meanwhile: do not move it back.
        write_watermark(dir.path(), 7).unwrap();
        assert_eq!(
            ack_forward(dir.path(), 3, 5).unwrap(),
            AckOutcome::AlreadyPast
        );
        assert_eq!(read_watermark(dir.path()).unwrap(), 7);
    }

    #[test]
    fn ack_forward_keeps_an_operator_rewind() {
        let dir = tempfile::TempDir::new().unwrap();
        // Event 5 was selected from watermark 4; the operator then rewound to 1.
        write_watermark(dir.path(), 1).unwrap();
        assert_eq!(
            ack_forward(dir.path(), 4, 5).unwrap(),
            AckOutcome::Rewound { watermark: 1 }
        );
        assert_eq!(read_watermark(dir.path()).unwrap(), 1);
        // A watermark between the selection point and the event still advances.
        write_watermark(dir.path(), 4).unwrap();
        assert_eq!(ack_forward(dir.path(), 4, 5).unwrap(), AckOutcome::Advanced);
        assert_eq!(read_watermark(dir.path()).unwrap(), 5);
    }

    #[test]
    fn idempotency_key_uses_message_id() {
        let ev = InboxEvent {
            offset: 1,
            timestamp: "t".into(),
            kind: None,
            guild_id: None,
            channel_id: "c".into(),
            author_id: "a".into(),
            author_username: None,
            message_id: "1234".into(),
            content: "x".into(),
            reconciled: false,
            emoji_name: None,
            emoji_id: None,
        };
        assert_eq!(idempotency_key(&ev), "discord:1234");
    }

    #[test]
    fn reaction_idempotency_key_is_stable_across_offsets() {
        let base = InboxEvent {
            offset: 1,
            timestamp: "t".into(),
            kind: Some("reaction".into()),
            guild_id: None,
            channel_id: "c".into(),
            author_id: "u1".into(),
            author_username: None,
            message_id: "m99".into(),
            content: "✅".into(),
            reconciled: false,
            emoji_name: Some("✅".into()),
            emoji_id: None,
        };
        let replayed = InboxEvent {
            offset: 42,
            ..base.clone()
        };
        assert_eq!(idempotency_key(&base), "discord:reaction:m99:u1:✅");
        assert_eq!(idempotency_key(&base), idempotency_key(&replayed));

        let custom = InboxEvent {
            emoji_id: Some("998877".into()),
            emoji_name: Some("shipit".into()),
            ..base
        };
        assert_eq!(idempotency_key(&custom), "discord:reaction:m99:u1:998877");
    }
}
