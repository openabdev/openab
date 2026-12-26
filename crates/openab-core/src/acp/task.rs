//! One task transaction, called inside SessionPool's exclusive connection borrow.
use super::connection::{verify_config_option_applied, AcpConnection};
use super::protocol::ConfigOption;
use crate::directives::TaskOptions;
use anyhow::{anyhow, ensure, Result};
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

pub(crate) fn tag(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

pub(crate) struct Task {
    pub correlation: String,
    pub options: TaskOptions,
}

#[derive(Default, Debug, PartialEq)]
pub(crate) enum Completion {
    #[default]
    Unknown,
    Stopped,
    Cancelled,
    Failed,
}

impl Completion {
    pub fn response(error: bool, reason: Option<&str>) -> Self {
        match (error, reason) {
            (true, _) => Self::Failed,
            (_, Some("cancelled")) => Self::Cancelled,
            (_, Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal")) => Self::Stopped,
            _ => Self::Unknown,
        }
    }
}

fn option<'a>(options: &'a [ConfigOption], category: &str) -> Result<&'a ConfigOption> {
    let mut matching = options
        .iter()
        .filter(|o| o.category.as_deref() == Some(category));
    let o = matching
        .next()
        .ok_or_else(|| anyhow!("missing task option"))?;
    ensure!(
        matching.next().is_none()
            && !o.id.is_empty()
            && options.iter().filter(|v| v.id == o.id).count() == 1,
        "ambiguous task option"
    );
    Ok(o)
}

fn offered(o: &ConfigOption, value: &str) -> bool {
    !value.trim().is_empty() && o.options.iter().any(|v| v.value == value)
}

#[derive(Debug, PartialEq)]
struct Settings {
    model: String,
    effort: String,
}

impl Settings {
    fn read(options: &[ConfigOption]) -> Result<Self> {
        let model = option(options, "model")?;
        let effort = option(options, "thought_level")?;
        ensure!(
            offered(model, &model.current_value) && offered(effort, &effort.current_value),
            "unconfirmed task settings"
        );
        Ok(Self {
            model: model.current_value.clone(),
            effort: effort.current_value.clone(),
        })
    }

    async fn apply(&self, conn: &mut AcpConnection, model_id: &str) -> Result<()> {
        // The model reply replaces the entire list, including effort ID and choices.
        strict(conn, model_id, &self.model).await?;
        let model = option(&conn.config_options, "model")?;
        ensure!(model.current_value == self.model, "model mismatch");
        let effort = option(&conn.config_options, "thought_level")?;
        ensure!(offered(effort, &self.effort), "unsupported effort");
        let id = effort.id.clone();
        strict(conn, &id, &self.effort).await?;
        ensure!(
            Settings::read(&conn.config_options)? == *self,
            "effective settings mismatch"
        );
        Ok(())
    }
}

async fn strict(conn: &mut AcpConnection, id: &str, value: &str) -> Result<()> {
    let report = conn.set_config_option_reported(id, value).await?;
    verify_config_option_applied(&report, id, value).map_err(|_| anyhow!("setting not confirmed"))
}

#[derive(Debug)]
pub(crate) struct FenceError {
    pub marker: String,
    pub reason: &'static str,
}

impl FenceError {
    pub(super) fn new(path: &Path, reason: &'static str) -> Self {
        Self {
            marker: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            reason,
        }
    }
}

impl std::fmt::Display for FenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Task session blocked (reason={}, marker={}). \
             Requires one pool owner and a persistent mapping directory. \
             Stop the worker, confirm the old session terminated and was reset or discarded, \
             then remove only this marker. Restart alone is unsafe.",
            self.reason, self.marker
        )
    }
}

impl std::error::Error for FenceError {}

/// Created before the first setter. Drop leaves the marker for manual recovery.
/// Requires one pool owner and a persistent mapping directory. This covers
/// process restarts only, not power loss (the directory is not synced).
/// Stop the worker, confirm the old session terminated and was reset or
/// discarded, then remove only this marker. A restart alone is insufficient.
struct Fence {
    path: PathBuf,
    correlation: String,
    armed: bool,
}
impl Drop for Fence {
    fn drop(&mut self) {
        if self.armed {
            warn!(correlation=%self.correlation, marker=%self.path.file_name().unwrap_or_default().to_string_lossy(), outcome="quarantine", "task transaction");
        }
    }
}

pub(crate) async fn run<F>(
    conn: &mut AcpConnection,
    task: Option<Task>,
    path: PathBuf,
    execute: F,
) -> Result<()>
where
    F: for<'a> FnOnce(&'a mut AcpConnection, &'a mut Completion) -> BoxFuture<'a, Result<()>>,
{
    let mut terminal = Completion::Unknown;
    let Some(Task {
        correlation,
        options,
    }) = task
    else {
        return execute(conn, &mut terminal).await;
    };
    info!(%correlation, model=?options.model.as_deref().map(tag), effort=?options.effort.as_deref().map(tag), stage="requested","task transaction");
    ensure!(
        conn.reported_config && conn.alive(),
        "no authoritative task baseline"
    );
    let baseline = Settings::read(&conn.config_options)?;
    let model = option(&conn.config_options, "model")?;
    let model_id = model.id.clone();
    let effort_id = option(&conn.config_options, "thought_level")?.id.clone();
    ensure!(
        options.model.is_some() || options.effort.is_some(),
        "empty task"
    );
    // Omitted settings cannot silently inherit a different model's defaults.
    let requested = Settings {
        model: options.model.unwrap_or_else(|| baseline.model.clone()),
        effort: options.effort.unwrap_or_else(|| baseline.effort.clone()),
    };
    ensure!(offered(model, &requested.model), "unsupported model");
    if requested.model == baseline.model {
        ensure!(
            offered(
                option(&conn.config_options, "thought_level")?,
                &requested.effort
            ),
            "unsupported effort"
        );
    }

    let mut file = std::fs::File::create_new(&path)
        .map_err(|_| FenceError::new(&path, "marker_create_failed"))?;
    let mut fence = Fence {
        path,
        correlation: correlation.clone(),
        armed: true,
    };
    let blocked = |reason| FenceError::new(&fence.path, reason);
    writeln!(
        file,
        "correlation={correlation} created_at={}",
        chrono::Utc::now().to_rfc3339()
    )
    .and_then(|_| file.sync_all())
    .map_err(|_| blocked("marker_write_failed"))?;
    drop(file);
    // Confirm both values via a no-change strict write. A synthesized cache
    // or a partial response must never be treated as an authoritative snapshot.
    strict(conn, &effort_id, &baseline.effort)
        .await
        .map_err(|_| blocked("baseline_unconfirmed"))?;
    ensure!(
        Settings::read(&conn.config_options).ok().as_ref() == Some(&baseline),
        blocked("baseline_changed")
    );
    info!(%correlation,stage="baseline_verified","task transaction");
    let outcome = match requested.apply(conn, &model_id).await {
        Ok(()) => {
            info!(%correlation,model=%tag(&requested.model),effort=%tag(&requested.effort),apply="verified","task transaction");
            let result = execute(conn, &mut terminal).await;
            info!(%correlation,execute=?terminal,delivered=result.is_ok(),"task transaction");
            ensure!(
                terminal != Completion::Unknown && conn.alive(),
                blocked("termination_unconfirmed")
            );
            result
        }
        Err(error) => {
            warn!(%correlation,apply="failed",execute="skipped","task transaction");
            ensure!(
                conn.reported_config || error.is::<super::connection::RpcRejection>(),
                blocked("setter_unconfirmed")
            );
            Err(anyhow!("task configuration rejected"))
        }
    };
    ensure!(conn.alive(), blocked("connection_lost"));
    if baseline.apply(conn, &model_id).await.is_err() || !conn.alive() {
        warn!(%correlation,restore="failed","task transaction");
        return Err(blocked("restore_failed").into());
    }
    std::fs::remove_file(&fence.path).map_err(|_| blocked("marker_remove_failed"))?;
    fence.armed = false;
    info!(%correlation,restore="verified","task transaction");
    outcome?;
    ensure!(terminal == Completion::Stopped, "task failed or cancelled");
    Ok(())
}
