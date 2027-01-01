use crate::adapter::{AdapterRouter, ChannelRef, ChatAdapter, SenderContext};
use crate::config::CronJobConfig;
use crate::format;
use chrono::{Timelike, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::process::Command;
use tokio::sync::Mutex;
use toml_edit::{value, DocumentMut};
use tracing::{debug, error, info, warn};

/// Parse a 5-field POSIX cron expression into a `Schedule`.
///
/// The `cron` crate expects a 6-field expression (with seconds), so we prepend "0".
///
/// POSIX numeric day-of-week values (0..=7, where 0 or 7 = Sunday) are translated
/// to the `cron` crate's 1-based form (1..=7, where 1 = Sunday) before being handed
/// to the underlying parser. Without this, numeric day-of-week values are off by one
/// — e.g. `1-5` (Mon-Fri in POSIX) would be evaluated as Sun-Thu. See the
/// [`translate_posix_dow_field`] doc comment for details.
///
/// Name-based day-of-week tokens (`Mon`, `Sun`, `Mon-Fri`, ...) are passed through
/// unchanged — the `cron` crate's internal name-to-ordinal map is consistent.
pub fn parse_cron_expr(expr: &str) -> Result<Schedule, String> {
    let translated = translate_posix_cron_expr(expr)?;
    let six_field = format!("0 {}", translated);
    Schedule::from_str(&six_field).map_err(|e| e.to_string())
}

/// Translate a 5-field POSIX cron expression so the day-of-week field uses the
/// numeric convention of the `cron` crate.
///
/// Only the 5th field (day-of-week) is rewritten; the other four fields pass
/// through unchanged.
fn translate_posix_cron_expr(expr: &str) -> Result<String, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "expected 5 whitespace-separated cron fields, got {}: {:?}",
            fields.len(),
            expr
        ));
    }
    let translated_dow = translate_posix_dow_field(fields[4])?;
    Ok(format!(
        "{} {} {} {} {}",
        fields[0], fields[1], fields[2], fields[3], translated_dow
    ))
}

/// Translate a POSIX day-of-week field to the `cron` crate's numeric form.
///
/// # Background
///
/// POSIX cron (and Linux crontab, Kubernetes CronJob, GitHub Actions) uses
/// `0..=7` where `0` or `7` = Sunday, `1` = Monday, ..., `6` = Saturday.
///
/// The `cron` crate uses `1..=7` where `1` = Sunday, `2` = Monday, ..., `7` = Saturday
/// (it matches via chrono's `Weekday::number_from_sunday()`). Without translation,
/// every numeric day-of-week value fires one day early:
///
/// | POSIX intent  | Without translation (cron crate reads as) |
/// |---------------|-------------------------------------------|
/// | `0`, `7` (Sun) | out-of-range / Sat                       |
/// | `1` (Mon)     | Sun                                        |
/// | `5` (Fri)     | Thu                                        |
/// | `1-5` (Mon-Fri) | Sun-Thu                                  |
///
/// # Algorithm
///
/// 1. If the field contains any ASCII letter (e.g. `Mon-Fri`), pass it through —
///    the cron crate's name-to-ordinal map is internally consistent.
/// 2. Otherwise, expand each comma-separated component into the set of POSIX
///    day values it represents. Ranges (`a-b`) and step values (`a/s`, `a-b/s`,
///    `*/s`) are expanded here. `7` is normalized to `0` (both = Sunday) to
///    avoid duplication.
/// 3. If the resulting set covers all 7 days, emit `*` for brevity.
/// 4. Otherwise, shift each value by `+1` (POSIX `{0..=6}` → cron crate
///    `{1..=7}`) and emit as a comma-separated list, compacting contiguous
///    runs into ranges for readability.
///
/// # Mixed numeric and name notation
///
/// Mixing numeric and name tokens in the same field (e.g. `1,Mon`) is not
/// supported and will return an error. Use either all numeric (POSIX) or all
/// name-based notation.
fn translate_posix_dow_field(field: &str) -> Result<String, String> {
    use std::collections::BTreeSet;

    // Name-based notation is internally consistent in the cron crate — pass through.
    // But reject mixed numeric+name notation (e.g. "1,Mon") which would leave the
    // numeric part untranslated and silently wrong.
    let has_alpha = field.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = field.chars().any(|c| c.is_ascii_digit());
    if has_alpha && has_digit {
        return Err(format!(
            "mixed numeric and name notation is not supported in day-of-week field: {:?}",
            field
        ));
    }
    if has_alpha {
        return Ok(field.to_string());
    }

    if field.is_empty() {
        return Err("empty day-of-week field".to_string());
    }

    let mut days: BTreeSet<u32> = BTreeSet::new();

    for part in field.split(',') {
        if part.is_empty() {
            return Err(format!("empty component in day-of-week field: {:?}", field));
        }

        // Split off optional step: `a/s`, `a-b/s`, `*/s`.
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step_n: u32 = s
                    .parse()
                    .map_err(|_| format!("invalid step value in {:?}", part))?;
                if step_n == 0 {
                    return Err(format!("step value cannot be zero in {:?}", part));
                }
                (r, step_n)
            }
            None => (part, 1u32),
        };

        // Expand range_part to the list of POSIX day values it represents.
        // Values may include 7 (Sunday alias for 0); normalization happens below.
        let raw_values: Vec<u32> = if range_part == "*" {
            (0..=6).collect()
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a_n: u32 = a
                .parse()
                .map_err(|_| format!("invalid range start in {:?}", part))?;
            let b_n: u32 = b
                .parse()
                .map_err(|_| format!("invalid range end in {:?}", part))?;
            if a_n > 7 || b_n > 7 {
                return Err(format!(
                    "day-of-week value out of range (0-7) in {:?}",
                    part
                ));
            }
            if a_n > b_n {
                return Err(format!("invalid range {:?}: start > end", part));
            }
            (a_n..=b_n).collect()
        } else {
            let n: u32 = range_part
                .parse()
                .map_err(|_| format!("invalid number in {:?}", part))?;
            if n > 7 {
                return Err(format!("day-of-week value out of range (0-7): {}", n));
            }
            if step > 1 {
                // n/step means "from n through end-of-domain, stepping by step"
                // Normalize 7 (Sunday alias) to 0 before expansion.
                let start = if n == 7 { 0 } else { n };
                (start..=6).collect()
            } else {
                vec![n]
            }
        };

        // Apply step filter, normalize 7 → 0, collect into the set.
        for (i, &v) in raw_values.iter().enumerate() {
            if (i as u32).is_multiple_of(step) {
                let normalized = if v == 7 { 0 } else { v };
                days.insert(normalized);
            }
        }
    }

    if days.is_empty() {
        return Err(format!("empty day-of-week field: {:?}", field));
    }

    // All 7 days → emit `*` for brevity.
    if days.len() == 7 {
        return Ok("*".to_string());
    }

    // Shift POSIX {0..=6} → cron crate {1..=7} and emit, compacting contiguous runs.
    let shifted: Vec<u32> = days.iter().map(|d| d + 1).collect();
    Ok(compact_ordinal_set(&shifted))
}

/// Compact a sorted list of ordinals into cron-style comma-list with ranges,
/// e.g. `[2,3,4,5,6]` → `"2-6"`, `[1,3,5]` → `"1,3,5"`, `[1,2,4,5]` → `"1-2,4-5"`.
fn compact_ordinal_set(sorted: &[u32]) -> String {
    if sorted.is_empty() {
        return String::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];
    for &v in &sorted[1..] {
        if v == end + 1 {
            end = v;
        } else {
            out.push(render_run(start, end));
            start = v;
            end = v;
        }
    }
    out.push(render_run(start, end));
    out.join(",")
}

fn render_run(start: u32, end: u32) -> String {
    if start == end {
        format!("{}", start)
    } else {
        format!("{}-{}", start, end)
    }
}

/// Check whether a cron schedule should fire right now.
/// Truncates the current time to the minute boundary and checks if the
/// schedule has an event at exactly that minute.
pub fn should_fire(schedule: &Schedule, tz: Tz) -> bool {
    let now = Utc::now().with_timezone(&tz);
    let minute_start = now.with_second(0).unwrap().with_nanosecond(0).unwrap();
    let query_from = minute_start - chrono::Duration::seconds(1);
    schedule
        .after(&query_from)
        .next()
        .map(|next| next == minute_start)
        .unwrap_or(false)
}

/// Known platforms that have adapter support.
const VALID_PLATFORMS: &[&str] = &["discord", "slack", "telegram", "lineworks"];

/// Cron platforms that must NOT get a synthetic thread: LINE WORKS has no
/// thread/topic API (its reply dispatch ignores topic creation), so a synthetic
/// thread would silently deliver to the flat channel instead.
const CRON_THREADLESS_PLATFORMS: &[&str] = &["lineworks"];

fn should_create_cron_thread(job: &CronJobConfig) -> bool {
    job.thread_id.is_none() && !CRON_THREADLESS_PLATFORMS.contains(&job.platform.as_str())
}

fn cron_sender_thread_id(channel: &ChannelRef) -> Option<String> {
    channel
        .thread_id
        .clone()
        .or_else(|| channel.parent_id.as_ref().map(|_| channel.channel_id.clone()))
}

/// Validate all cronjob configs (fail-fast on bad cron expressions or timezones).
pub fn validate_cronjobs(
    cronjobs: &[CronJobConfig],
    configured_platforms: &[&str],
) -> anyhow::Result<()> {
    for (i, job) in cronjobs.iter().enumerate() {
        if !job.enabled {
            continue;
        }
        parse_cron_expr(&job.schedule).map_err(|e| {
            anyhow::anyhow!(
                "cronjobs[{i}]: invalid cron expression {:?}: {e}",
                job.schedule
            )
        })?;
        job.timezone.parse::<Tz>().map_err(|e| {
            anyhow::anyhow!("cronjobs[{i}]: invalid timezone {:?}: {e}", job.timezone)
        })?;
        if !VALID_PLATFORMS.contains(&job.platform.as_str()) {
            anyhow::bail!(
                "cronjobs[{i}]: unknown platform {:?} (expected one of: {VALID_PLATFORMS:?})",
                job.platform
            );
        }
        if !configured_platforms.contains(&job.platform.as_str()) {
            anyhow::bail!(
                "cronjobs[{i}]: platform {:?} is not configured — add [{}] to config.toml",
                job.platform,
                job.platform
            );
        }
        if job.disable_on_success.is_some() {
            anyhow::bail!(
                "cronjobs[{i}]: disable_on_success is only supported in usercron [[jobs]], not baseline [[cron.jobs]]"
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Usercron hot-reload
// ---------------------------------------------------------------------------

/// Wrapper for deserializing cronjob.toml which contains `[[jobs]]`.
#[derive(serde::Deserialize)]
struct UsercronFile {
    #[serde(default)]
    jobs: Vec<CronJobConfig>,
}

#[derive(Debug)]
enum UsercronLoadOutcome {
    Valid(Vec<CronJobConfig>),
    Missing,
    ReadError(String),
    Invalid(String),
}

/// Load and validate cronjobs from an external TOML file, preserving whether
/// an empty result means an intentional empty file or an unloadable file.
fn load_usercron_file_outcome(path: &Path, configured_platforms: &[&str]) -> UsercronLoadOutcome {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return UsercronLoadOutcome::Missing;
        }
        Err(e) => return UsercronLoadOutcome::ReadError(e.to_string()),
    };
    let parsed: UsercronFile = match toml::from_str(&content) {
        Ok(f) => f,
        Err(e) => return UsercronLoadOutcome::Invalid(e.to_string()),
    };
    // Validate each entry individually — keep valid ones, skip bad ones.
    // Writeback (`update_usercron_job`) targets the first raw TOML entry whose
    // trimmed `id` matches, so the invariant the loader must enforce is: the
    // first entry in file order with a given trimmed id owns that id, even if it
    // is invalid or disabled. Reserve the id BEFORE any other validation so a
    // cron-invalid/bad-timezone/disabled first entry still claims it; otherwise
    // a later same-id entry would load, run, and write back onto the first raw
    // entry — the cross-job write this guard exists to prevent. Do not move this
    // check below the validations.
    let mut seen_ids: HashSet<String> = HashSet::new();
    let validated = parsed.jobs.into_iter().enumerate().filter(move |(i, job)| {
        if let Some(id) = non_empty_opt(job.id.as_deref()) {
            if !seen_ids.insert(id.to_owned()) {
                warn!(index = i, id, "usercron: duplicate id (compared after trimming), skipping");
                return false;
            }
        }
        if let Err(e) = parse_cron_expr(&job.schedule) {
            warn!(index = i, schedule = %job.schedule, error = %e, "usercron: invalid cron expression, skipping");
            return false;
        }
        if job.timezone.parse::<Tz>().is_err() {
            warn!(index = i, timezone = %job.timezone, "usercron: invalid timezone, skipping");
            return false;
        }
        if !VALID_PLATFORMS.contains(&job.platform.as_str()) {
            warn!(index = i, platform = %job.platform, "usercron: unknown platform, skipping");
            return false;
        }
        if !configured_platforms.contains(&job.platform.as_str()) {
            warn!(index = i, platform = %job.platform, "usercron: platform not configured, skipping");
            return false;
        }
        if job.disable_on_success.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            if job.id.as_deref().is_none_or(|s| s.trim().is_empty()) {
                warn!(index = i, "usercron: disable_on_success requires id, skipping");
                return false;
            }
            if job
                .disable_on_success_match
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                warn!(index = i, "usercron: disable_on_success requires disable_on_success_match, skipping");
                return false;
            }
        }
        true
    }).map(|(_, job)| job).collect();
    UsercronLoadOutcome::Valid(validated)
}

/// Load and validate cronjobs from an external TOML file.
/// Returns an empty vec if the file doesn't exist or cannot be loaded.
/// Logs and skips individual invalid entries rather than failing entirely.
pub fn load_usercron_file(path: &Path, configured_platforms: &[&str]) -> Vec<CronJobConfig> {
    match load_usercron_file_outcome(path, configured_platforms) {
        UsercronLoadOutcome::Valid(jobs) => jobs,
        UsercronLoadOutcome::Missing => vec![],
        UsercronLoadOutcome::ReadError(error) => {
            warn!(path = %path.display(), error = %error, "failed to read usercron file");
            vec![]
        }
        UsercronLoadOutcome::Invalid(error) => {
            warn!(
                path = %path.display(),
                error = %error,
                "failed to parse usercron file, skipping all entries"
            );
            vec![]
        }
    }
}

/// Get file mtime, returns None if file doesn't exist or metadata fails.
fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

#[derive(Debug)]
enum UsercronApplyResult {
    Replaced {
        loaded_count: usize,
        parsed_count: usize,
    },
    ClearedMissing,
    PreservedInvalid {
        error: String,
        lkg_count: usize,
    },
    PreservedReadError {
        error: String,
        lkg_count: usize,
    },
}

fn usercron_load_applied(result: &UsercronApplyResult) -> bool {
    matches!(
        result,
        UsercronApplyResult::Replaced { .. } | UsercronApplyResult::ClearedMissing
    )
}

fn apply_usercron_load_outcome(
    outcome: UsercronLoadOutcome,
    path: &Path,
    current_jobs: &mut Vec<ParsedJob>,
) -> UsercronApplyResult {
    match outcome {
        UsercronLoadOutcome::Valid(configs) => {
            let loaded_count = configs.len();
            let parsed = parse_job_list(&configs, "cronjob.toml", Some(path));
            let parsed_count = parsed.len();
            *current_jobs = parsed;
            UsercronApplyResult::Replaced {
                loaded_count,
                parsed_count,
            }
        }
        UsercronLoadOutcome::Missing => {
            current_jobs.clear();
            UsercronApplyResult::ClearedMissing
        }
        UsercronLoadOutcome::Invalid(error) => {
            let lkg_count = current_jobs.len();
            UsercronApplyResult::PreservedInvalid { error, lkg_count }
        }
        UsercronLoadOutcome::ReadError(error) => {
            let lkg_count = current_jobs.len();
            UsercronApplyResult::PreservedReadError { error, lkg_count }
        }
    }
}

fn reload_usercron_jobs(
    path: &Path,
    configured_platforms: &[&str],
    current_jobs: &mut Vec<ParsedJob>,
) -> UsercronApplyResult {
    let outcome = load_usercron_file_outcome(path, configured_platforms);
    apply_usercron_load_outcome(outcome, path, current_jobs)
}

/// A parsed, ready-to-evaluate cron job.
struct ParsedJob {
    schedule: Schedule,
    tz: Tz,
    config: CronJobConfig,
    usercron_path: Option<PathBuf>,
}

/// Parse a list of CronJobConfig into ParsedJob, filtering out disabled/invalid entries.
fn parse_job_list(
    configs: &[CronJobConfig],
    source: &str,
    usercron_path: Option<&Path>,
) -> Vec<ParsedJob> {
    configs.iter().filter(|job| {
        if !job.enabled {
            info!(schedule = %job.schedule, channel = %job.channel, source, "cronjob disabled, skipping");
        }
        job.enabled
    }).filter_map(|job| {
        let schedule = match parse_cron_expr(&job.schedule) {
            Ok(s) => s,
            Err(e) => {
                error!(schedule = %job.schedule, error = %e, source, "invalid cron expression, skipping");
                return None;
            }
        };
        let tz: Tz = match job.timezone.parse() {
            Ok(t) => t,
            Err(e) => {
                error!(timezone = %job.timezone, error = %e, source, "invalid timezone, skipping");
                return None;
            }
        };
        info!(
            schedule = %job.schedule, timezone = %job.timezone,
            channel = %job.channel, platform = %job.platform,
            message = %job.message, source,
            "cronjob registered"
        );
        Some(ParsedJob {
            schedule,
            tz,
            config: normalize_job_config(job),
            usercron_path: usercron_path.map(Path::to_path_buf),
        })
    }).collect()
}

/// Canonicalize optional identifiers so blank values behave like omitted ones.
///
/// `thread_id = ""` would otherwise deserialize to `Some("")`, skip thread
/// creation, and fail the send. Both fields also have surrounding whitespace
/// trimmed: a padded `thread_id` never matches a real platform thread ID, and
/// trimming `id` keeps writeback lookups consistent with `update_usercron_job`,
/// which also compares trimmed values.
fn normalize_job_config(job: &CronJobConfig) -> CronJobConfig {
    let mut config = job.clone();
    config.thread_id = non_empty_opt(job.thread_id.as_deref()).map(str::to_owned);
    config.id = non_empty_opt(job.id.as_deref()).map(str::to_owned);
    config
}

/// Run the internal cron scheduler. Evaluates cron expressions once per minute.
/// `usercron_path` enables hot-reload of an external cronjob.toml file.
pub async fn run_scheduler(
    cronjobs: Vec<CronJobConfig>,
    usercron_path: Option<PathBuf>,
    configured_platforms: Vec<String>,
    router: Arc<AdapterRouter>,
    adapters: HashMap<String, Arc<dyn ChatAdapter>>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let platform_refs: Vec<&str> = configured_platforms.iter().map(|s| s.as_str()).collect();

    // Parse baseline jobs from config.toml
    let baseline_jobs = parse_job_list(&cronjobs, "config.toml", None);

    // Load initial usercron jobs. At startup there is no last-known-good set,
    // so an unloadable file simply starts with no dynamic jobs.
    let mut usercron_jobs = Vec::new();
    let mut last_usercron_mtime: Option<SystemTime> = None;
    if let Some(ref path) = usercron_path {
        let result = reload_usercron_jobs(path, &platform_refs, &mut usercron_jobs);
        if usercron_load_applied(&result) {
            last_usercron_mtime = file_mtime(path);
        }
        match result {
            UsercronApplyResult::Replaced {
                loaded_count,
                parsed_count,
            } if loaded_count > 0 => {
                info!(
                    count = loaded_count,
                    active = parsed_count,
                    path = %path.display(),
                    "loaded usercron jobs"
                );
            }
            UsercronApplyResult::PreservedInvalid { error, .. } => {
                error!(
                    path = %path.display(),
                    error = %error,
                    "initial usercron file is invalid; no last-known-good jobs available"
                );
            }
            UsercronApplyResult::PreservedReadError { error, .. } => {
                error!(
                    path = %path.display(),
                    error = %error,
                    "initial usercron file is unreadable; no last-known-good jobs available"
                );
            }
            _ => {}
        }
    }

    if baseline_jobs.is_empty() && usercron_jobs.is_empty() {
        if usercron_path.is_some() {
            info!(
                "no cronjobs yet, but usercron_path is set — scheduler will watch for cronjob.toml"
            );
        } else {
            debug!("no cronjobs configured, scheduler not started");
            return;
        }
    }

    let total = baseline_jobs.len() + usercron_jobs.len();
    info!(
        baseline = baseline_jobs.len(),
        usercron = usercron_jobs.len(),
        total,
        "cron scheduler started"
    );

    let in_flight: Arc<Mutex<HashSet<usize>>> = Arc::new(Mutex::new(HashSet::new()));
    // Serialize usercron read-modify-write updates so concurrent jobs do not
    // overwrite each other's enabled/thread_id changes.
    let usercron_write_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));

    // Align to next minute boundary
    let now = Utc::now();
    let secs_into_minute = now.timestamp() % 60;
    let align_delay = if secs_into_minute == 0 {
        0
    } else {
        60 - secs_into_minute as u64
    };
    if align_delay > 0 {
        debug!(align_secs = align_delay, "aligning to next minute boundary");
        tokio::time::sleep(std::time::Duration::from_secs(align_delay)).await;
    }
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                // Hot-reload usercron file if mtime changed
                if let Some(ref path) = usercron_path {
                    let current_mtime = file_mtime(path);
                    if current_mtime != last_usercron_mtime {
                        // Keep in-flight indices across reload. A scheduler writeback
                        // (thread_id or enabled=false) changes mtime deterministically;
                        // clearing usercron indices here would allow the same job to
                        // overlap on the next tick while its previous run is still active.
                        let result = reload_usercron_jobs(path, &platform_refs, &mut usercron_jobs);
                        let advance_mtime = usercron_load_applied(&result);
                        match result {
                            UsercronApplyResult::Replaced {
                                loaded_count,
                                parsed_count,
                            } => {
                                info!(
                                    count = loaded_count,
                                    active = parsed_count,
                                    path = %path.display(),
                                    "usercron file changed, reloading"
                                );
                            }
                            UsercronApplyResult::ClearedMissing => {
                                info!(path = %path.display(), "usercron file missing, clearing dynamic jobs");
                            }
                            UsercronApplyResult::PreservedInvalid { error, lkg_count } => {
                                warn!(
                                    path = %path.display(),
                                    error = %error,
                                    lkg_count,
                                    "usercron parse failed; preserving last-known-good jobs"
                                );
                            }
                            UsercronApplyResult::PreservedReadError { error, lkg_count } => {
                                warn!(
                                    path = %path.display(),
                                    error = %error,
                                    lkg_count,
                                    "usercron read failed; preserving last-known-good jobs"
                                );
                            }
                        }
                        // Treat the mtime marker as the last successfully applied file
                        // state. Failed loads are retried on later ticks even if the
                        // mtime does not change again; valid loads and deletion are
                        // applied states and advance the marker.
                        if advance_mtime {
                            last_usercron_mtime = current_mtime;
                        }
                    }
                }

                // Evaluate all jobs: baseline first, then usercron
                let all_jobs = baseline_jobs.iter().chain(usercron_jobs.iter());
                for (idx, job) in all_jobs.enumerate() {
                    if !should_fire(&job.schedule, job.tz) {
                        continue;
                    }
                    {
                        let running = in_flight.lock().await;
                        if running.contains(&idx) {
                            warn!(schedule = %job.config.schedule, channel = %job.config.channel, "skipping cronjob, previous execution still running");
                            continue;
                        }
                    }
                    info!(
                        schedule = %job.config.schedule,
                        channel = %job.config.channel,
                        platform = %job.config.platform,
                        message = %job.config.message,
                        sender = %job.config.sender_name,
                        "🔔 cronjob fired"
                    );
                    in_flight.lock().await.insert(idx);

                    let config = job.config.clone();
                    let usercron_path = job.usercron_path.clone();
                    let router = router.clone();
                    let adapters = adapters.clone();
                    let in_flight = in_flight.clone();
                    let usercron_write_lock = usercron_write_lock.clone();
                    tasks.spawn(async move {
                        fire_cronjob(
                            idx,
                            &config,
                            usercron_path,
                            &router,
                            &adapters,
                            in_flight,
                            usercron_write_lock,
                        )
                        .await;
                    });
                }
                while tasks.try_join_next().is_some() {}
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("cron scheduler shutting down, waiting for in-flight tasks");
                    let drain = async { while tasks.join_next().await.is_some() {} };
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(30), drain).await;
                    return;
                }
            }
        }
    }
}

/// RAII guard that removes a job index from the in-flight set on drop.
struct InFlightGuard {
    idx: usize,
    set: Arc<Mutex<HashSet<usize>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let idx = self.idx;
        let set = self.set.clone();
        tokio::spawn(async move {
            set.lock().await.remove(&idx);
        });
    }
}

async fn fire_cronjob(
    idx: usize,
    job: &CronJobConfig,
    usercron_path: Option<PathBuf>,
    router: &Arc<AdapterRouter>,
    adapters: &HashMap<String, Arc<dyn ChatAdapter>>,
    in_flight: Arc<Mutex<HashSet<usize>>>,
    usercron_write_lock: Arc<Mutex<()>>,
) {
    let _guard = InFlightGuard {
        idx,
        set: in_flight,
    };

    let adapter = match adapters.get(&job.platform) {
        Some(a) => a.clone(),
        None => {
            error!(platform = %job.platform, "no adapter for platform, skipping cronjob");
            return;
        }
    };

    if let Some(command) = non_empty_opt(job.disable_on_success.as_deref()) {
        let marker = match non_empty_opt(job.disable_on_success_match.as_deref()) {
            Some(marker) => marker,
            None => {
                warn!(
                    id = job.id.as_deref().unwrap_or(""),
                    "disable_on_success configured without disable_on_success_match, treating as not achieved"
                );
                ""
            }
        };
        if !marker.is_empty() {
            match check_disable_on_success(job, command, marker).await {
                DisableOnSuccessResult::Achieved => {
                    let channel = ChannelRef {
                        platform: job.platform.clone(),
                        channel_id: job.channel.clone(),
                        thread_id: job.thread_id.clone(),
                        parent_id: None,
                        origin_event_id: None,
                    };
                    if let Err(e) = adapter
                        .send_message(
                            &channel,
                            &format!(
                                "✅ Goal achieved: `{}` matched `{}`. Disabling cronjob.",
                                command, marker
                            ),
                        )
                        .await
                    {
                        error!(channel = %job.channel, error = %e, "failed to send goal achieved message");
                    }

                    if let (Some(path), Some(id)) =
                        (usercron_path.as_deref(), non_empty_opt(job.id.as_deref()))
                    {
                        let _write_guard = usercron_write_lock.lock().await;
                        if let Err(e) = update_usercron_job(path, id, Some(false), None) {
                            error!(path = %path.display(), id, error = %e, "failed to disable completed usercron job");
                        }
                    } else {
                        warn!("completed disable_on_success job has no usercron path or id, cannot write enabled=false");
                    }
                    return;
                }
                DisableOnSuccessResult::NotAchieved(reason) => {
                    info!(
                        id = job.id.as_deref().unwrap_or(""),
                        reason,
                        "disable_on_success not achieved, firing cronjob normally"
                    );
                }
            }
        }
    }

    let thread_channel = ChannelRef {
        platform: job.platform.clone(),
        channel_id: job.channel.clone(),
        thread_id: job.thread_id.clone(),
        parent_id: None,
        origin_event_id: None,
    };

    let trigger_msg = match adapter
        .send_message(
            &thread_channel,
            &format!("🕐 [{}]: {}", job.sender_name, job.message),
        )
        .await
    {
        Ok(msg) => msg,
        Err(e) => {
            error!(channel = %job.channel, error = %e, "failed to send cron message");
            return;
        }
    };

    let reply_channel = if should_create_cron_thread(job) {
        let thread_name = format::shorten_thread_name(&job.message);
        match adapter
            .create_thread(&thread_channel, &trigger_msg, &thread_name)
            .await
        {
            Ok(ch) => {
                if let (Some(path), Some(id), Some(thread_id)) = (
                    usercron_path.as_deref(),
                    non_empty_opt(job.id.as_deref()),
                    ch.thread_id.as_deref().or(Some(ch.channel_id.as_str())),
                ) {
                    let _write_guard = usercron_write_lock.lock().await;
                    if let Err(e) = update_usercron_job(path, id, None, Some(thread_id)) {
                        warn!(path = %path.display(), id, error = %e, "failed to persist usercron thread_id");
                    }
                }
                ch
            }
            Err(e) => {
                error!(channel = %job.channel, error = %e, "failed to create cron thread");
                let _ = adapter
                    .send_message(
                        &thread_channel,
                        &format!("⚠️ cronjob: failed to create thread: {e}"),
                    )
                    .await;
                return;
            }
        }
    } else {
        thread_channel.clone()
    };

    let sender = SenderContext {
        schema: "openab.sender.v1".into(),
        sender_id: "openab-cron".into(),
        sender_name: job.sender_name.clone(),
        display_name: job.sender_name.clone(),
        channel: job.platform.clone(),
        channel_id: reply_channel
            .parent_id
            .as_deref()
            .unwrap_or(&reply_channel.channel_id)
            .to_string(),
        thread_id: cron_sender_thread_id(&reply_channel),
        is_bot: true,
        timestamp: Some(Utc::now().to_rfc3339()),
        message_id: None, // cron jobs don't originate from a message
        receiver_id: None, // cron jobs are self-triggered, no external receiver
    };
    let sender_json = match serde_json::to_string(&sender) {
        Ok(j) => j,
        Err(e) => {
            warn!(error = %e, "failed to serialize cron sender context, skipping");
            return;
        }
    };

    if let Err(e) = router
        .handle_message(
            &adapter,
            crate::adapter::MessageContext {
                thread_channel: reply_channel.clone(),
                sender_json,
                prompt: job.message.clone(),
                extra_blocks: vec![],
                trigger_msg,
                other_bot_present: false,
            },
        )
        .await
    {
        error!("cron handle_message error: {e}");
        let _ = adapter
            .send_message(&reply_channel, &format!("⚠️ cronjob error: {e}"))
            .await;
    }
}

enum DisableOnSuccessResult {
    Achieved,
    NotAchieved(&'static str),
}

fn non_empty_opt(value: Option<&str>) -> Option<&str> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

async fn check_disable_on_success(
    job: &CronJobConfig,
    command: &str,
    marker: &str,
) -> DisableOnSuccessResult {
    let timeout_secs = job.disable_on_success_timeout_secs.max(1);
    let mut cmd = shell_command(command);
    if let Some(dir) = non_empty_opt(job.disable_on_success_working_dir.as_deref()) {
        cmd.current_dir(dir);
    }
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            warn!(
                id = job.id.as_deref().unwrap_or(""),
                command,
                error = %e,
                "disable_on_success command failed to start"
            );
            return DisableOnSuccessResult::NotAchieved("command failed to start");
        }
    };

    // Take stdout/stderr handles and drain them concurrently to prevent pipe buffer deadlock.
    let stdout_handle = child.stdout.take();
    let stderr_handle = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_handle {
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut out, &mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_handle {
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut err, &mut buf).await;
        }
        buf
    });

    let deadline = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs));
    tokio::pin!(deadline);

    tokio::select! {
        status = child.wait() => {
            let status = match status {
                Ok(s) => s,
                Err(e) => {
                    warn!(
                        id = job.id.as_deref().unwrap_or(""),
                        command,
                        error = %e,
                        "disable_on_success command wait failed"
                    );
                    stdout_task.abort();
                    stderr_task.abort();
                    return DisableOnSuccessResult::NotAchieved("command wait failed");
                }
            };
            if !status.success() {
                stdout_task.abort();
                stderr_task.abort();
                return DisableOnSuccessResult::NotAchieved("command exited non-zero");
            }
            let stdout_buf = stdout_task.await.unwrap_or_default();
            let stderr_buf = stderr_task.await.unwrap_or_default();
            let stdout = String::from_utf8_lossy(&stdout_buf);
            let stderr = String::from_utf8_lossy(&stderr_buf);
            if stdout.contains(marker) || stderr.contains(marker) {
                DisableOnSuccessResult::Achieved
            } else {
                DisableOnSuccessResult::NotAchieved("success marker not found")
            }
        }
        _ = &mut deadline => {
            // Timeout — kill the child to avoid orphan processes.
            let _ = child.kill().await;
            stdout_task.abort();
            stderr_task.abort();
            warn!(
                id = job.id.as_deref().unwrap_or(""),
                command,
                timeout_secs,
                "disable_on_success command timed out"
            );
            DisableOnSuccessResult::NotAchieved("command timed out")
        }
    }
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut child = Command::new("cmd");
        child.arg("/C").arg(command);
        child
    }
    #[cfg(not(windows))]
    {
        let mut child = Command::new("sh");
        child.arg("-c").arg(command);
        child
    }
}

fn update_usercron_job(
    path: &Path,
    id: &str,
    enabled: Option<bool>,
    thread_id: Option<&str>,
) -> anyhow::Result<()> {
    let content = std::fs::read_to_string(path)?;
    let mut doc = content.parse::<DocumentMut>()?;
    let jobs = doc
        .get_mut("jobs")
        .and_then(|item| item.as_array_of_tables_mut())
        .ok_or_else(|| anyhow::anyhow!("usercron file has no [[jobs]] array"))?;

    let mut found = false;
    for table in jobs.iter_mut() {
        // Trim the file side too: callers pass a trimmed id, so a padded
        // `id = " x "` would otherwise never match and writeback would fail.
        if table
            .get("id")
            .and_then(|item| item.as_str())
            .map(str::trim)
            != Some(id.trim())
        {
            continue;
        }
        if let Some(enabled) = enabled {
            table["enabled"] = value(enabled);
        }
        if let Some(thread_id) = thread_id {
            table["thread_id"] = value(thread_id);
        }
        found = true;
        break;
    }

    if !found {
        anyhow::bail!("usercron job id {:?} not found", id);
    }

    write_atomic(path, doc.to_string().as_bytes())
}

/// Replace `path` with `contents` atomically.
///
/// The temp file gets a random name and is created with `O_EXCL`
/// (`tempfile::Builder`), so a file or symlink planted next to `path` can't
/// redirect or capture the write. `path` must already exist: its permissions
/// are copied to the new file, which would otherwise be created with mode
/// 0600, and a failure to read them is returned as an error. If any step
/// fails, the temp file is removed when it is dropped. After the rename the
/// parent directory is fsynced (best-effort, unix only) so the rename is
/// durable. If `path` is itself a symlink, the link is replaced by a regular
/// file and its target is left untouched.
///
/// Non-goals:
/// - No locking: concurrent `update_usercron_job` calls are still
///   last-writer-wins (read-modify-write race), unchanged from before.
/// - Only the mode is copied; owner, group, ACLs, and xattrs are not.
/// - This is defense-in-depth. `docs/cronjob.md` already requires that the
///   usercron directory is not writable by the agent, and a writer of that
///   directory can replace `cronjob.toml` directly.
fn write_atomic(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::io::Write;

    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let prefix = format!(
        ".{}.",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "usercron".to_string())
    );
    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(contents)?;
    // `path` must already exist (the caller just read it). Propagate any
    // metadata error instead of silently persisting with tempfile's 0600 mode.
    let perms = std::fs::metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?
        .permissions();
    tmp.as_file().set_permissions(perms)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // fsync the parent dir so the rename itself is durable (best-effort,
    // matching openab-mcp's auth.rs).
    #[cfg(unix)]
    if let Ok(dir_handle) = std::fs::File::open(dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    // --- POSIX day-of-week translator ---

    #[test]
    fn translate_dow_star_passes_through() {
        assert_eq!(translate_posix_dow_field("*").unwrap(), "*");
    }

    #[test]
    fn translate_dow_single_sunday_zero() {
        assert_eq!(translate_posix_dow_field("0").unwrap(), "1");
    }

    #[test]
    fn translate_dow_single_sunday_seven() {
        assert_eq!(translate_posix_dow_field("7").unwrap(), "1");
    }

    #[test]
    fn translate_dow_single_monday() {
        assert_eq!(translate_posix_dow_field("1").unwrap(), "2");
    }

    #[test]
    fn translate_dow_single_saturday() {
        assert_eq!(translate_posix_dow_field("6").unwrap(), "7");
    }

    #[test]
    fn translate_dow_weekday_range() {
        // POSIX 1-5 (Mon-Fri) -> cron crate 2-6
        assert_eq!(translate_posix_dow_field("1-5").unwrap(), "2-6");
    }

    #[test]
    fn translate_dow_all_days_zero_to_six() {
        assert_eq!(translate_posix_dow_field("0-6").unwrap(), "*");
    }

    #[test]
    fn translate_dow_all_days_zero_to_seven() {
        // POSIX `0-7` is a quirky but valid "all days" expression.
        assert_eq!(translate_posix_dow_field("0-7").unwrap(), "*");
    }

    #[test]
    fn translate_dow_all_days_one_to_seven() {
        // POSIX `1-7` covers Mon..Sun = all 7 days.
        assert_eq!(translate_posix_dow_field("1-7").unwrap(), "*");
    }

    #[test]
    fn translate_dow_range_three_to_five() {
        // POSIX 3-5 (Wed-Fri) -> cron crate 4-6
        assert_eq!(translate_posix_dow_field("3-5").unwrap(), "4-6");
    }

    #[test]
    fn translate_dow_list_dedupes_zero_and_seven() {
        // Both 0 and 7 = Sunday; output is a single value.
        assert_eq!(translate_posix_dow_field("0,7").unwrap(), "1");
    }

    #[test]
    fn translate_dow_list_non_contiguous() {
        // POSIX 1,3,5 (Mon,Wed,Fri) -> cron crate 2,4,6
        assert_eq!(translate_posix_dow_field("1,3,5").unwrap(), "2,4,6");
    }

    #[test]
    fn translate_dow_list_compacts_contiguous_runs() {
        // POSIX 1,2,4,5 -> cron crate 2,3,5,6 -> "2-3,5-6"
        assert_eq!(translate_posix_dow_field("1,2,4,5").unwrap(), "2-3,5-6");
    }

    #[test]
    fn translate_dow_step_from_star() {
        // POSIX */2 = 0,2,4,6 = Sun,Tue,Thu,Sat -> cron crate 1,3,5,7
        assert_eq!(translate_posix_dow_field("*/2").unwrap(), "1,3,5,7");
    }

    #[test]
    fn translate_dow_step_from_range() {
        // POSIX 1-5/2 = 1,3,5 = Mon,Wed,Fri -> cron crate 2,4,6
        assert_eq!(translate_posix_dow_field("1-5/2").unwrap(), "2,4,6");
    }

    #[test]
    fn translate_dow_names_pass_through() {
        assert_eq!(translate_posix_dow_field("Mon-Fri").unwrap(), "Mon-Fri");
        assert_eq!(
            translate_posix_dow_field("Mon,Wed,Fri").unwrap(),
            "Mon,Wed,Fri"
        );
        assert_eq!(translate_posix_dow_field("Sun").unwrap(), "Sun");
    }

    #[test]
    fn translate_dow_step_from_singleton() {
        // POSIX 1/2 = from Mon through Sat, step 2 = {1,3,5} = Mon,Wed,Fri -> cron crate 2,4,6
        assert_eq!(translate_posix_dow_field("1/2").unwrap(), "2,4,6");
    }

    #[test]
    fn translate_dow_step_from_singleton_sunday() {
        // POSIX 0/3 = from Sun through Sat, step 3 = {0,3,6} = Sun,Wed,Sat -> cron crate 1,4,7
        assert_eq!(translate_posix_dow_field("0/3").unwrap(), "1,4,7");
    }

    #[test]
    fn translate_dow_step_from_singleton_seven() {
        // POSIX 7/2 = Sunday alias, same as 0/2 = {0,2,4,6} = Sun,Tue,Thu,Sat -> cron crate 1,3,5,7
        assert_eq!(translate_posix_dow_field("7/2").unwrap(), "1,3,5,7");
    }

    #[test]
    fn translate_dow_rejects_mixed_notation() {
        assert!(translate_posix_dow_field("1,Mon").is_err());
        assert!(translate_posix_dow_field("Mon,1").is_err());
        assert!(translate_posix_dow_field("1-Fri").is_err());
    }

    #[test]
    fn translate_dow_rejects_out_of_range() {
        assert!(translate_posix_dow_field("8").is_err());
        assert!(translate_posix_dow_field("0-8").is_err());
    }

    #[test]
    fn translate_dow_rejects_reversed_range() {
        assert!(translate_posix_dow_field("5-3").is_err());
    }

    #[test]
    fn translate_dow_rejects_empty() {
        assert!(translate_posix_dow_field("").is_err());
        assert!(translate_posix_dow_field(",1").is_err());
        assert!(translate_posix_dow_field("1,").is_err());
    }

    #[test]
    fn translate_dow_rejects_zero_step() {
        assert!(translate_posix_dow_field("*/0").is_err());
    }

    // --- parse_cron_expr rejects wrong number of fields ---

    #[test]
    fn parse_rejects_too_few_fields() {
        assert!(parse_cron_expr("* * * *").is_err());
    }

    // --- POSIX-semantic Schedule behavior (regression for #784) ---

    #[test]
    fn weekday_schedule_does_not_fire_on_sunday() {
        use chrono::TimeZone;
        // Regression for the reported bug: "0 7 * * 1-5" with timezone Asia/Taipei
        // was firing on Sunday 2026-05-10 because the cron crate's `1-5` means
        // Sun-Thu without translation.
        let schedule = parse_cron_expr("0 7 * * 1-5").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        let sunday = tz.with_ymd_and_hms(2026, 5, 10, 7, 0, 0).unwrap();
        let before = sunday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_ne!(
            next,
            Some(sunday),
            "POSIX 1-5 must not fire on Sunday (got next = {:?})",
            next
        );
    }

    #[test]
    fn weekday_schedule_fires_on_monday() {
        use chrono::TimeZone;
        let schedule = parse_cron_expr("0 7 * * 1-5").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        let monday = tz.with_ymd_and_hms(2026, 5, 11, 7, 0, 0).unwrap();
        let before = monday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_eq!(next, Some(monday), "POSIX 1-5 must fire on Monday");
    }

    #[test]
    fn weekday_schedule_fires_on_friday_not_saturday() {
        use chrono::TimeZone;
        let schedule = parse_cron_expr("0 7 * * 1-5").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        // 2026-05-15 is Friday
        let friday = tz.with_ymd_and_hms(2026, 5, 15, 7, 0, 0).unwrap();
        let before = friday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_eq!(next, Some(friday), "POSIX 1-5 must fire on Friday");

        // 2026-05-16 is Saturday - should not fire
        let saturday = tz.with_ymd_and_hms(2026, 5, 16, 7, 0, 0).unwrap();
        let before = saturday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_ne!(next, Some(saturday), "POSIX 1-5 must not fire on Saturday");
    }

    #[test]
    fn sunday_schedule_fires_on_sunday_via_zero() {
        use chrono::TimeZone;
        let schedule = parse_cron_expr("0 7 * * 0").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        let sunday = tz.with_ymd_and_hms(2026, 5, 10, 7, 0, 0).unwrap();
        let before = sunday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_eq!(next, Some(sunday), "POSIX `0` must fire on Sunday");
    }

    #[test]
    fn sunday_schedule_fires_on_sunday_via_seven() {
        use chrono::TimeZone;
        let schedule = parse_cron_expr("0 7 * * 7").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        let sunday = tz.with_ymd_and_hms(2026, 5, 10, 7, 0, 0).unwrap();
        let before = sunday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_eq!(next, Some(sunday), "POSIX `7` must also fire on Sunday");
    }

    #[test]
    fn saturday_schedule_fires_on_saturday_via_six() {
        use chrono::TimeZone;
        let schedule = parse_cron_expr("0 7 * * 6").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        // 2026-05-16 is Saturday
        let saturday = tz.with_ymd_and_hms(2026, 5, 16, 7, 0, 0).unwrap();
        let before = saturday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_eq!(next, Some(saturday), "POSIX `6` must fire on Saturday");
    }

    #[test]
    fn name_based_weekday_still_works() {
        use chrono::TimeZone;
        // Name-based notation should be unaffected by the translation.
        let schedule = parse_cron_expr("0 7 * * Mon-Fri").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        let monday = tz.with_ymd_and_hms(2026, 5, 11, 7, 0, 0).unwrap();
        let before = monday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_eq!(next, Some(monday));

        let sunday = tz.with_ymd_and_hms(2026, 5, 10, 7, 0, 0).unwrap();
        let before = sunday - chrono::Duration::seconds(1);
        let next = schedule.after(&before).next();
        assert_ne!(next, Some(sunday));
    }

    #[test]
    fn parse_valid_cron_expression() {
        let schedule = parse_cron_expr("0 9 * * 1-5").unwrap();
        let next = schedule.upcoming(chrono_tz::UTC).next();
        assert!(next.is_some());
    }

    #[test]
    fn parse_every_minute_cron() {
        let schedule = parse_cron_expr("* * * * *").unwrap();
        let next = schedule.upcoming(chrono_tz::UTC).next();
        assert!(next.is_some());
    }

    #[test]
    fn parse_invalid_cron_expression() {
        assert!(parse_cron_expr("not a cron").is_err());
    }

    #[test]
    fn parse_invalid_cron_too_many_fields() {
        assert!(parse_cron_expr("0 0 9 * * 1-5").is_err());
    }

    #[test]
    fn valid_timezone_parses() {
        assert!("Asia/Taipei".parse::<Tz>().is_ok());
    }

    #[test]
    fn invalid_timezone_fails() {
        assert!("Mars/Olympus".parse::<Tz>().is_err());
    }

    #[test]
    fn utc_timezone_parses() {
        assert!("UTC".parse::<Tz>().is_ok());
    }

    #[test]
    fn should_fire_every_minute_returns_true() {
        let schedule = parse_cron_expr("* * * * *").unwrap();
        assert!(should_fire(&schedule, chrono_tz::UTC));
    }

    #[test]
    fn should_fire_returns_false_for_distant_schedule() {
        let schedule = parse_cron_expr("0 0 1 1 *").unwrap();
        let now = chrono::Utc::now();
        if now.month() != 1 || now.day() != 1 || now.hour() != 0 {
            assert!(!should_fire(&schedule, chrono_tz::UTC));
        }
    }

    #[test]
    fn should_fire_respects_timezone() {
        let schedule = parse_cron_expr("* * * * *").unwrap();
        let tz: Tz = "Asia/Taipei".parse().unwrap();
        assert!(should_fire(&schedule, tz));
    }

    #[test]
    fn cronjob_config_defaults() {
        let toml_str = r#"
[[jobs]]
schedule = "0 9 * * 1-5"
channel = "123"
message = "hello"
"#;
        let cfg: UsercronFile = toml::from_str(toml_str).unwrap();
        let job = &cfg.jobs[0];
        assert_eq!(job.enabled, true);
        assert_eq!(job.platform, "discord");
        assert_eq!(job.sender_name, "openab-cron");
        assert_eq!(job.timezone, "UTC");
        assert!(job.thread_id.is_none());
        assert!(job.id.is_none());
        assert!(job.disable_on_success.is_none());
        assert!(job.disable_on_success_match.is_none());
        assert_eq!(job.disable_on_success_timeout_secs, 60);
        assert!(job.disable_on_success_working_dir.is_none());
    }

    #[test]
    fn cronjob_config_disabled() {
        let toml_str = r#"
[[jobs]]
enabled = false
schedule = "0 9 * * 1-5"
channel = "123"
message = "hello"
"#;
        let cfg: UsercronFile = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.jobs[0].enabled, false);
    }

    #[test]
    fn cronjob_config_custom_values() {
        let toml_str = r#"
[[jobs]]
schedule = "0 18 * * 1-5"
channel = "456"
message = "report"
platform = "slack"
sender_name = "DailyOps"
timezone = "Asia/Taipei"
thread_id = "789"
id = "daily-report"
disable_on_success = "npm test"
disable_on_success_match = "SUCCESS"
disable_on_success_timeout_secs = 30
disable_on_success_working_dir = "/tmp/project"
"#;
        let cfg: UsercronFile = toml::from_str(toml_str).unwrap();
        let job = &cfg.jobs[0];
        assert_eq!(job.platform, "slack");
        assert_eq!(job.sender_name, "DailyOps");
        assert_eq!(job.timezone, "Asia/Taipei");
        assert_eq!(job.thread_id.as_deref(), Some("789"));
        assert_eq!(job.id.as_deref(), Some("daily-report"));
        assert_eq!(job.disable_on_success.as_deref(), Some("npm test"));
        assert_eq!(job.disable_on_success_match.as_deref(), Some("SUCCESS"));
        assert_eq!(job.disable_on_success_timeout_secs, 30);
        assert_eq!(
            job.disable_on_success_working_dir.as_deref(),
            Some("/tmp/project")
        );
    }

    #[test]
    fn load_usercron_nonexistent_returns_empty() {
        let jobs = load_usercron_file(Path::new("/tmp/nonexistent-usercron.toml"), &["discord"]);
        assert!(jobs.is_empty());
    }

    #[test]
    fn load_usercron_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
schedule = "* * * * *"
channel = "123"
message = "ping"
"#,
        )
        .unwrap();
        let jobs = load_usercron_file(&path, &["discord"]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message, "ping");
    }

    #[test]
    fn load_usercron_invalid_toml_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(&path, "not valid toml {{{").unwrap();
        let jobs = load_usercron_file(&path, &["discord"]);
        assert!(jobs.is_empty());
    }

    fn write_valid_usercron(path: &Path, id: &str, message: &str) {
        std::fs::write(
            path,
            format!(
                r#"[[jobs]]
id = "{id}"
schedule = "* * * * *"
channel = "123"
message = "{message}"
"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn usercron_load_outcome_distinguishes_missing_empty_valid_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");

        assert!(matches!(
            load_usercron_file_outcome(&path, &["discord"]),
            UsercronLoadOutcome::Missing
        ));

        std::fs::write(&path, "").unwrap();
        match load_usercron_file_outcome(&path, &["discord"]) {
            UsercronLoadOutcome::Valid(jobs) => assert!(jobs.is_empty()),
            other => panic!("empty valid TOML must be Valid, got {other:?}"),
        }

        write_valid_usercron(&path, "valid-job", "hello");
        match load_usercron_file_outcome(&path, &["discord"]) {
            UsercronLoadOutcome::Valid(jobs) => {
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].id.as_deref(), Some("valid-job"));
            }
            other => panic!("valid usercron must be Valid, got {other:?}"),
        }

        std::fs::write(&path, "not valid toml {{{").unwrap();
        assert!(matches!(
            load_usercron_file_outcome(&path, &["discord"]),
            UsercronLoadOutcome::Invalid(_)
        ));

        std::fs::write(&path, "[[jobs]]\nschedule = 1\n").unwrap();
        assert!(
            matches!(
                load_usercron_file_outcome(&path, &["discord"]),
                UsercronLoadOutcome::Invalid(_)
            ),
            "schema/deserialization failure must be Invalid rather than an empty valid load"
        );
    }

    #[test]
    fn hot_reload_invalid_toml_preserves_last_known_good_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        let mut current = Vec::new();

        std::fs::write(
            &path,
            r#"[[jobs]]
id = "lkg-job"
schedule = "* * * * *"
channel = "123"
message = "before incident"

[[jobs]]
id = "lkg-job-2"
schedule = "* * * * *"
channel = "123"
message = "second before incident"
"#,
        )
        .unwrap();
        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(matches!(
            result,
            UsercronApplyResult::Replaced {
                loaded_count: 2,
                parsed_count: 2,
            }
        ));
        let lkg_ids: Vec<_> = current.iter().map(|job| job.config.id.clone()).collect();
        assert_eq!(lkg_ids.len(), 2);

        std::fs::write(&path, "not valid toml {{{").unwrap();
        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(matches!(
            result,
            UsercronApplyResult::PreservedInvalid { lkg_count: 2, .. }
        ));
        assert!(!usercron_load_applied(&result));
        assert_eq!(current.len(), 2);
        assert_eq!(
            current
                .iter()
                .map(|job| job.config.id.clone())
                .collect::<Vec<_>>(),
            lkg_ids
        );
        assert_eq!(current[0].config.id.as_deref(), Some("lkg-job"));
        assert_eq!(current[1].config.id.as_deref(), Some("lkg-job-2"));
    }

    #[test]
    fn hot_reload_valid_empty_toml_still_clears_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        let mut current = Vec::new();

        write_valid_usercron(&path, "temporary", "temporary");
        reload_usercron_jobs(&path, &["discord"], &mut current);
        assert_eq!(current.len(), 1);

        std::fs::write(&path, "").unwrap();
        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(matches!(
            result,
            UsercronApplyResult::Replaced {
                loaded_count: 0,
                parsed_count: 0,
            }
        ));
        assert!(usercron_load_applied(&result));
        assert!(current.is_empty());
    }

    #[test]
    fn missing_usercron_keeps_documented_delete_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        let mut current = Vec::new();

        write_valid_usercron(&path, "delete-me", "delete me");
        reload_usercron_jobs(&path, &["discord"], &mut current);
        assert_eq!(current.len(), 1);
        std::fs::remove_file(&path).unwrap();

        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(matches!(result, UsercronApplyResult::ClearedMissing));
        assert!(usercron_load_applied(&result));
        assert!(current.is_empty());
    }

    #[test]
    fn hot_reload_bad_then_good_replaces_with_new_good_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        let mut current = Vec::new();

        write_valid_usercron(&path, "old-lkg", "old");
        reload_usercron_jobs(&path, &["discord"], &mut current);
        std::fs::write(&path, "not valid toml {{{").unwrap();
        reload_usercron_jobs(&path, &["discord"], &mut current);
        assert_eq!(current[0].config.id.as_deref(), Some("old-lkg"));

        write_valid_usercron(&path, "new-good", "new");
        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(matches!(
            result,
            UsercronApplyResult::Replaced {
                loaded_count: 1,
                parsed_count: 1,
            }
        ));
        assert!(usercron_load_applied(&result));
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].config.id.as_deref(), Some("new-good"));
    }

    #[test]
    fn initial_invalid_usercron_has_no_last_known_good_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        let mut current = Vec::new();
        std::fs::write(&path, "not valid toml {{{").unwrap();

        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(matches!(
            result,
            UsercronApplyResult::PreservedInvalid { lkg_count: 0, .. }
        ));
        assert!(!usercron_load_applied(&result));
        assert!(current.is_empty());
    }

    #[test]
    fn hot_reload_non_notfound_read_error_preserves_last_known_good() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        let mut current = Vec::new();

        write_valid_usercron(&path, "read-error-lkg", "keep me");
        reload_usercron_jobs(&path, &["discord"], &mut current);
        assert_eq!(current.len(), 1);

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let result = reload_usercron_jobs(&path, &["discord"], &mut current);
        assert!(
            matches!(
                result,
                UsercronApplyResult::PreservedReadError { lkg_count: 1, .. }
            ),
            "directory-shaped usercron path must surface as a read error, got {result:?}"
        );
        assert!(!usercron_load_applied(&result));
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].config.id.as_deref(), Some("read-error-lkg"));
    }

    #[test]
    fn usercron_mtime_advances_only_after_applied_loads() {
        assert!(usercron_load_applied(&UsercronApplyResult::Replaced {
            loaded_count: 0,
            parsed_count: 0,
        }));
        assert!(usercron_load_applied(&UsercronApplyResult::ClearedMissing));
        assert!(!usercron_load_applied(
            &UsercronApplyResult::PreservedInvalid {
                error: "invalid".into(),
                lkg_count: 1,
            }
        ));
        assert!(!usercron_load_applied(
            &UsercronApplyResult::PreservedReadError {
                error: "read".into(),
                lkg_count: 1,
            }
        ));
    }

    #[test]
    fn load_usercron_skips_invalid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
schedule = "* * * * *"
channel = "123"
message = "good"

[[jobs]]
schedule = "bad cron"
channel = "456"
message = "bad"
"#,
        )
        .unwrap();
        let jobs = load_usercron_file(&path, &["discord"]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message, "good");
    }

    #[test]
    fn load_usercron_skips_unconfigured_platform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
schedule = "* * * * *"
channel = "123"
message = "discord job"

[[jobs]]
schedule = "* * * * *"
channel = "456"
message = "slack job"
platform = "slack"
"#,
        )
        .unwrap();
        // Only discord configured
        let jobs = load_usercron_file(&path, &["discord"]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message, "discord job");
    }

    #[test]
    fn load_usercron_skips_disable_on_success_without_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
schedule = "* * * * *"
channel = "123"
message = "missing id"
disable_on_success = "echo SUCCESS"
disable_on_success_match = "SUCCESS"
"#,
        )
        .unwrap();
        let jobs = load_usercron_file(&path, &["discord"]);
        assert!(jobs.is_empty());
    }

    #[test]
    fn load_usercron_skips_disable_on_success_without_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "goal"
schedule = "* * * * *"
channel = "123"
message = "missing marker"
disable_on_success = "echo SUCCESS"
"#,
        )
        .unwrap();
        let jobs = load_usercron_file(&path, &["discord"]);
        assert!(jobs.is_empty());
    }

    #[test]
    fn validate_cronjobs_rejects_baseline_disable_on_success() {
        let jobs = vec![CronJobConfig {
            id: Some("baseline-goal".into()),
            enabled: true,
            schedule: "* * * * *".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: Some("echo SUCCESS".into()),
            disable_on_success_match: Some("SUCCESS".into()),
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        let err = validate_cronjobs(&jobs, &["discord"]).unwrap_err();
        assert!(err.to_string().contains("only supported in usercron"));
    }

    #[test]
    fn update_usercron_job_sets_enabled_and_thread_id_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "goal-a"
enabled = true
schedule = "* * * * *"
channel = "123"
message = "a"

[[jobs]]
id = "goal-b"
enabled = true
schedule = "* * * * *"
channel = "456"
message = "b"
"#,
        )
        .unwrap();

        update_usercron_job(&path, "goal-b", Some(false), Some("thread-456")).unwrap();

        let updated = std::fs::read_to_string(&path).unwrap();
        let doc = updated.parse::<DocumentMut>().unwrap();
        let jobs = doc["jobs"].as_array_of_tables().unwrap();
        let job_a = jobs.iter().next().unwrap();
        let job_b = jobs.iter().nth(1).unwrap();
        assert_eq!(job_a["id"].as_str(), Some("goal-a"));
        assert_eq!(job_a["enabled"].as_bool(), Some(true));
        assert!(job_a.get("thread_id").is_none());
        assert_eq!(job_b["id"].as_str(), Some("goal-b"));
        assert_eq!(job_b["enabled"].as_bool(), Some(false));
        assert_eq!(job_b["thread_id"].as_str(), Some("thread-456"));
    }

    const WRITEBACK_FIXTURE: &str = r#"
[[jobs]]
id = "goal"
enabled = true
schedule = "* * * * *"
channel = "123"
message = "m"
"#;

    #[cfg(unix)]
    #[test]
    fn test_update_usercron_job_planted_tmp_symlink_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(&path, WRITEBACK_FIXTURE).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "original").unwrap();
        let planted = dir.path().join("cronjob.toml.tmp");
        std::os::unix::fs::symlink(&victim, &planted).unwrap();

        update_usercron_job(&path, "goal", Some(false), None).unwrap();

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
        assert!(!std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["jobs"][0]["enabled"].as_bool(), Some(false));
        assert!(std::fs::symlink_metadata(&planted)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn test_update_usercron_job_planted_tmp_file_is_untouched_and_no_temp_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(&path, WRITEBACK_FIXTURE).unwrap();
        let planted = dir.path().join("cronjob.toml.tmp");
        std::fs::write(&planted, "planted").unwrap();

        update_usercron_job(&path, "goal", None, Some("thread-1")).unwrap();

        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "planted");
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["cronjob.toml", "cronjob.toml.tmp"]);
    }

    #[cfg(unix)]
    #[test]
    fn test_update_usercron_job_symlinked_destination_is_replaced_and_target_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.toml");
        std::fs::write(&target, WRITEBACK_FIXTURE).unwrap();
        let path = dir.path().join("cronjob.toml");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        update_usercron_job(&path, "goal", Some(false), None).unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), WRITEBACK_FIXTURE);
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_file());
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["jobs"][0]["enabled"].as_bool(), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn test_update_usercron_job_preserves_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(&path, WRITEBACK_FIXTURE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        update_usercron_job(&path, "goal", Some(false), None).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn test_write_atomic_errors_when_destination_missing_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");

        let err = write_atomic(&path, b"x").unwrap_err();

        assert!(err.to_string().contains("failed to stat"), "{err:#}");
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn update_usercron_job_errors_for_missing_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "goal-a"
schedule = "* * * * *"
channel = "123"
message = "a"
"#,
        )
        .unwrap();
        let err = update_usercron_job(&path, "missing", Some(false), None).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    /// Parse one job through `parse_job_list` and return the stored config.
    fn parsed_config(job: CronJobConfig, usercron_path: Option<&Path>) -> CronJobConfig {
        let parsed = parse_job_list(&[job], "test", usercron_path);
        assert_eq!(parsed.len(), 1);
        parsed[0].config.clone()
    }

    #[test]
    fn parse_job_list_normalizes_thread_id_on_baseline_and_usercron() {
        let usercron = Path::new("/tmp/cronjob.toml");
        let cases: [(Option<&str>, Option<&str>); 5] = [
            (None, None),
            (Some(""), None),
            (Some("   "), None),
            (Some(" 1556488188002959532 "), Some("1556488188002959532")),
            (Some("1556488188002959532"), Some("1556488188002959532")),
        ];
        for path in [None, Some(usercron)] {
            for (input, expected) in cases {
                let mut job = test_cron_job();
                job.thread_id = input.map(str::to_owned);
                let config = parsed_config(job, path);
                assert_eq!(
                    config.thread_id.as_deref(),
                    expected,
                    "thread_id {input:?} (usercron_path {path:?})"
                );
                // Blank thread_id must take the create-thread path, not send to "".
                assert_eq!(should_create_cron_thread(&config), expected.is_none());
            }
        }
    }

    #[test]
    fn parse_job_list_trims_and_drops_blank_id() {
        let cases: [(Option<&str>, Option<&str>); 4] = [
            (None, None),
            (Some(""), None),
            (Some("  "), None),
            (Some(" daily-news "), Some("daily-news")),
        ];
        for (input, expected) in cases {
            let mut job = test_cron_job();
            job.id = input.map(str::to_owned);
            assert_eq!(
                parsed_config(job, None).id.as_deref(),
                expected,
                "id {input:?}"
            );
        }
    }

    #[test]
    fn update_usercron_job_matches_padded_id_in_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = " padded "
schedule = "* * * * *"
channel = "123"
message = "a"
"#,
        )
        .unwrap();
        update_usercron_job(&path, "padded", None, Some("thread-789")).unwrap();
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let job = doc["jobs"].as_array_of_tables().unwrap().get(0).unwrap();
        assert_eq!(job["thread_id"].as_str(), Some("thread-789"));
    }

    #[test]
    fn load_usercron_file_skips_ids_that_collide_after_trimming() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "x"
schedule = "* * * * *"
channel = "123"
message = "first"

[[jobs]]
id = " x "
schedule = "* * * * *"
channel = "123"
message = "second"
"#,
        )
        .unwrap();
        // Both ids trim to "x" and would share one writeback target, so only the
        // first survives; the padded duplicate is skipped.
        let jobs = load_usercron_file(&path, &["discord"]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message, "first");
    }

    #[test]
    fn load_usercron_file_skips_exact_duplicate_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "x"
schedule = "* * * * *"
channel = "123"
message = "first"

[[jobs]]
id = "x"
schedule = "* * * * *"
channel = "123"
message = "second"
"#,
        )
        .unwrap();
        // Exact duplicates also share one writeback target (behavior change from
        // main, where both used to load and run): only the first survives.
        let jobs = load_usercron_file(&path, &["discord"]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message, "first");
    }

    #[test]
    fn load_usercron_file_first_entry_owns_id_even_when_invalid() {
        // The first file-order entry with a given trimmed id owns that id, even
        // if it is itself skipped. A later valid same-id entry must not load,
        // because its writeback would land on the first raw entry.
        let dir = tempfile::tempdir().unwrap();
        let configured = &["discord"];

        // (a) first entry has an invalid cron expression
        let path = dir.path().join("invalid_cron.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "x"
schedule = "not a cron"
channel = "123"
message = "first"

[[jobs]]
id = " x "
schedule = "* * * * *"
channel = "123"
message = "second"
"#,
        )
        .unwrap();
        assert!(load_usercron_file(&path, configured).is_empty());

        // (b) first entry has an invalid timezone
        let path = dir.path().join("invalid_tz.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "x"
schedule = "* * * * *"
timezone = "Not/AZone"
channel = "123"
message = "first"

[[jobs]]
id = " x "
schedule = "* * * * *"
channel = "123"
message = "second"
"#,
        )
        .unwrap();
        assert!(load_usercron_file(&path, configured).is_empty());

        // (c) first entry is disabled
        let path = dir.path().join("disabled.toml");
        std::fs::write(
            &path,
            r#"
[[jobs]]
id = "x"
schedule = "* * * * *"
enabled = false
channel = "123"
message = "first"

[[jobs]]
id = " x "
schedule = "* * * * *"
channel = "123"
message = "second"
"#,
        )
        .unwrap();
        // `enabled = false` entries are kept by the loader (parse_job_list drops
        // them later), but they still claim the id, so the later entry is
        // skipped and only the disabled first entry remains.
        let jobs = load_usercron_file(&path, configured);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message, "first");
        assert!(!jobs[0].enabled);
    }

    #[tokio::test]
    async fn disable_on_success_requires_exit_zero_and_marker() {
        let mut job = test_cron_job();
        job.disable_on_success_timeout_secs = 5;

        assert!(matches!(
            check_disable_on_success(&job, "printf SUCCESS", "SUCCESS").await,
            DisableOnSuccessResult::Achieved
        ));
        assert!(matches!(
            check_disable_on_success(&job, "printf DONE", "SUCCESS").await,
            DisableOnSuccessResult::NotAchieved("success marker not found")
        ));
        assert!(matches!(
            check_disable_on_success(&job, "printf SUCCESS; exit 1", "SUCCESS").await,
            DisableOnSuccessResult::NotAchieved("command exited non-zero")
        ));
    }

    #[tokio::test]
    async fn disable_on_success_kills_child_on_timeout() {
        let mut job = test_cron_job();
        job.disable_on_success_timeout_secs = 1;

        let result = check_disable_on_success(&job, "sleep 999", "SUCCESS").await;
        assert!(matches!(
            result,
            DisableOnSuccessResult::NotAchieved("command timed out")
        ));
    }

    fn test_cron_job() -> CronJobConfig {
        CronJobConfig {
            id: Some("goal".into()),
            enabled: true,
            schedule: "* * * * *".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: Some("echo SUCCESS".into()),
            disable_on_success_match: Some("SUCCESS".into()),
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }
    }

    #[test]
    fn lineworks_cron_never_requests_synthetic_thread() {
        // LINE WORKS has no thread API — a synthetic cron thread would be
        // silently ignored by reply dispatch (flat-channel delivery).
        let mut job = test_cron_job();
        job.platform = "lineworks".into();

        assert!(!should_create_cron_thread(&job));

        job.thread_id = Some("explicit-thread".into());
        assert!(!should_create_cron_thread(&job));
    }

    #[test]
    fn thread_capable_cron_platform_creates_thread_when_unspecified() {
        let job = test_cron_job();

        assert!(should_create_cron_thread(&job));
    }

    #[test]
    fn cron_sender_preserves_explicit_thread_id() {
        let channel = ChannelRef {
            platform: "lineworks".into(),
            channel_id: "channel-1".into(),
            thread_id: Some("thread-1".into()),
            parent_id: None,
            origin_event_id: None,
        };

        assert_eq!(
            cron_sender_thread_id(&channel).as_deref(),
            Some("thread-1")
        );
    }

    #[test]
    fn cron_sender_uses_child_channel_id_for_thread_platforms() {
        let channel = ChannelRef {
            platform: "discord".into(),
            channel_id: "thread-456".into(),
            thread_id: None,
            parent_id: Some("channel-123".into()),
            origin_event_id: None,
        };

        assert_eq!(cron_sender_thread_id(&channel).as_deref(), Some("thread-456"));
    }

    // --- validate_cronjobs tests ---

    #[test]
    fn validate_cronjobs_valid_passes() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: true,
            schedule: "0 9 * * 1-5".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        assert!(validate_cronjobs(&jobs, &["discord"]).is_ok());
    }

    #[test]
    fn validate_cronjobs_invalid_cron_fails() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: true,
            schedule: "bad".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        let err = validate_cronjobs(&jobs, &["discord"]).unwrap_err();
        assert!(err.to_string().contains("invalid cron expression"));
    }

    #[test]
    fn validate_cronjobs_invalid_timezone_fails() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: true,
            schedule: "* * * * *".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "Mars/Olympus".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        let err = validate_cronjobs(&jobs, &["discord"]).unwrap_err();
        assert!(err.to_string().contains("invalid timezone"));
    }

    #[test]
    fn validate_cronjobs_unknown_platform_fails() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: true,
            schedule: "* * * * *".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "matrix".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        let err = validate_cronjobs(&jobs, &["discord"]).unwrap_err();
        assert!(err.to_string().contains("unknown platform"));
    }

    #[test]
    fn validate_cronjobs_unconfigured_platform_fails() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: true,
            schedule: "* * * * *".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "slack".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        let err = validate_cronjobs(&jobs, &["discord"]).unwrap_err();
        assert!(err.to_string().contains("not configured"));
    }

    #[test]
    fn validate_cronjobs_disabled_with_invalid_cron_passes() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: false,
            schedule: "bad".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        assert!(validate_cronjobs(&jobs, &["discord"]).is_ok());
    }

    #[test]
    fn validate_cronjobs_enabled_with_invalid_cron_still_fails() {
        let jobs = vec![CronJobConfig {
            id: None,
            enabled: true,
            schedule: "bad".into(),
            channel: "123".into(),
            message: "hi".into(),
            platform: "discord".into(),
            sender_name: "test".into(),
            thread_id: None,
            timezone: "UTC".into(),
            disable_on_success: None,
            disable_on_success_match: None,
            disable_on_success_timeout_secs: 60,
            disable_on_success_working_dir: None,
        }];
        assert!(validate_cronjobs(&jobs, &["discord"]).is_err());
    }

    // --- file_mtime tests ---

    #[test]
    fn file_mtime_detects_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.toml");
        assert!(file_mtime(&path).is_none()); // doesn't exist yet
        std::fs::write(&path, "v1").unwrap();
        let m1 = file_mtime(&path);
        assert!(m1.is_some());
        // Sleep briefly to ensure mtime differs
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&path, "v2").unwrap();
        let m2 = file_mtime(&path);
        assert!(m2.is_some());
        assert!(m2 != m1);
    }

    // --- CronConfig TOML deserialization ---

    #[test]
    fn cron_config_toml_parses() {
        use crate::config::Config;
        let toml_str = r#"
[agent]
command = "echo"

[cron]
usercron_enabled = true
usercron_path = "cronjob.toml"

[[cron.jobs]]
schedule = "0 9 * * 1-5"
channel = "123"
message = "hello"

[[cron.jobs]]
schedule = "*/30 * * * *"
channel = "456"
message = "ping"
platform = "slack"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert!(cfg.cron.usercron_enabled);
        assert_eq!(cfg.cron.usercron_path.as_deref(), Some("cronjob.toml"));
        assert_eq!(cfg.cron.jobs.len(), 2);
        assert_eq!(cfg.cron.jobs[0].message, "hello");
        assert_eq!(cfg.cron.jobs[1].platform, "slack");
    }

    #[test]
    fn cron_config_defaults_when_omitted() {
        use crate::config::Config;
        let toml_str = r#"
[agent]
command = "echo"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert!(!cfg.cron.usercron_enabled);
        assert!(cfg.cron.usercron_path.is_none());
        assert!(cfg.cron.jobs.is_empty());
    }

    // --- load_usercron empty file ---

    #[test]
    fn load_usercron_empty_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cronjob.toml");
        std::fs::write(&path, "").unwrap();
        let jobs = load_usercron_file(&path, &["discord"]);
        assert!(jobs.is_empty());
    }
}
