//! Minimal stdio / NDJSON JSON-RPC 2.0 host spike for out-of-tree `oab-client`
//! northbound adapter plugins (openabdev/openab#1706).
//!
//! This module is a **design-validation spike**, not the final production plugin
//! runtime. It exercises:
//! - Out-of-tree process spawn with clean environment (`env_clear`)
//! - `plugin.handshake` capability and protocol-version negotiation
//! - `adapter.event` ingress -> `InboxWriter::append_event_bounded` (`fsync`) -> ack
//! - Host-enforced `trusted_senders` gate before `adapter.reply` egress RPC
//! - Malformed-line / unexpected-exit isolation

use crate::filter::{DiscordMessage, DiscordUser};
use crate::inbox::{AppendOutcome, InboxEvent, InboxWriter};
use crate::trusted::{is_trusted_sender, reply_allowed};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub const PROTOCOL_VERSION: &str = "0.1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub protocol_version: String,
    pub platform: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub env_check: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngressOutcome {
    Appended(InboxEvent),
    Duplicate,
    DroppedCap,
    RejectedUntrusted,
    IoError(String),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterEventParams {
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub author_id: String,
    #[serde(default)]
    pub author_username: Option<String>,
    pub message_id: String,
    pub content: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcFrame {
    jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

pub struct SpikePluginHost {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    pub manifest: Option<PluginManifest>,
}

impl SpikePluginHost {
    /// Spawns an out-of-tree adapter binary with a cleared environment so host-only
    /// secrets (e.g. forward webhook secret, vendor token) are never inherited.
    pub async fn spawn(
        bin: &Path,
        args: &[&str],
        plugin_env: &HashMap<String, String>,
    ) -> Result<Self> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env_clear()
            .envs(plugin_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn adapter plugin {}", bin.display()))?;
        let stdin = child.stdin.take().context("plugin stdin missing")?;
        let stdout = BufReader::new(child.stdout.take().context("plugin stdout missing")?);

        Ok(Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            manifest: None,
        })
    }

    async fn send_frame(&mut self, frame: &JsonRpcFrame) -> Result<()> {
        let mut line = serde_json::to_string(frame)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn send_result(&mut self, id: Value, result: Value) -> Result<()> {
        self.send_frame(&JsonRpcFrame {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        })
        .await
    }

    async fn send_error(&mut self, id: Value, code: i64, message: impl Into<String>) -> Result<()> {
        self.send_frame(&JsonRpcFrame {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        })
        .await
    }

    async fn read_frame(&mut self) -> Result<Option<JsonRpcFrame>> {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let frame: JsonRpcFrame = serde_json::from_str(line.trim_end())
            .context("malformed JSON-RPC line from adapter plugin")?;
        if frame.jsonrpc != "2.0" {
            bail!("unexpected jsonrpc version: {}", frame.jsonrpc);
        }
        Ok(Some(frame))
    }

    /// Performs `plugin.handshake` and verifies protocol version compatibility.
    pub async fn handshake(&mut self) -> Result<PluginManifest> {
        let req_id = json!(self.next_id);
        self.next_id += 1;
        self.send_frame(&JsonRpcFrame {
            jsonrpc: "2.0".to_string(),
            id: Some(req_id.clone()),
            method: Some("plugin.handshake".to_string()),
            params: Some(json!({ "supported_protocol_versions": [PROTOCOL_VERSION] })),
            result: None,
            error: None,
        })
        .await?;

        let resp = self
            .read_frame()
            .await?
            .context("plugin exited before handshake response")?;
        if resp.id.as_ref() != Some(&req_id) {
            bail!("mismatched handshake response id");
        }
        if let Some(err) = resp.error {
            bail!("handshake rejected ({}): {}", err.code, err.message);
        }
        let manifest: PluginManifest =
            serde_json::from_value(resp.result.context("handshake response missing result")?)?;
        if manifest.protocol_version != PROTOCOL_VERSION {
            bail!(
                "incompatible plugin protocol_version: {}",
                manifest.protocol_version
            );
        }
        self.manifest = Some(manifest.clone());
        Ok(manifest)
    }

    /// Processes a single incoming `adapter.event` request from the plugin:
    /// 1. Enforces the host-side `trusted_senders` ingress gate (when non-empty) before touching the inbox.
    /// 2. Persists via `InboxWriter::append_message_bounded` (`fsync`).
    /// 3. Sends the corresponding JSON-RPC result/error frame back to the plugin across all three
    ///    append outcomes (success ack, `DroppedCap` `-32001`, or I/O error `-32003`) so the plugin
    ///    never hangs waiting for a response.
    pub async fn handle_next_event(
        &mut self,
        inbox: &mut InboxWriter,
        trusted: &[String],
    ) -> Result<IngressOutcome> {
        let req = self
            .read_frame()
            .await?
            .context("plugin closed stdout before emitting event")?;
        if req.method.as_deref() != Some("adapter.event") {
            bail!("expected adapter.event, got {:?}", req.method);
        }
        let req_id = req.id.context("adapter.event must carry an id for ack")?;
        let params: AdapterEventParams =
            serde_json::from_value(req.params.context("adapter.event missing params")?)?;

        if !trusted.is_empty() && !is_trusted_sender(trusted, &params.author_id) {
            self.send_error(
                req_id,
                -32002,
                format!(
                    "untrusted sender {} rejected by host ingress gate",
                    params.author_id
                ),
            )
            .await?;
            return Ok(IngressOutcome::RejectedUntrusted);
        }

        let _platform = self
            .manifest
            .as_ref()
            .map(|m| m.platform.as_str())
            .unwrap_or("discord");

        let msg = DiscordMessage {
            id: params.message_id,
            channel_id: params.channel_id,
            guild_id: params.guild_id,
            author: DiscordUser {
                id: params.author_id,
                username: params.author_username,
                bot: false,
            },
            content: params.content,
            timestamp: params.timestamp,
            mentions: Vec::new(),
            mention_roles: Vec::new(),
        };
        match inbox.append_message_bounded(&msg) {
            Ok(AppendOutcome::Appended(saved)) => {
                self.send_result(req_id, json!({ "status": "acked", "offset": saved.offset }))
                    .await?;
                Ok(IngressOutcome::Appended(saved))
            }
            Ok(AppendOutcome::Duplicate) => {
                self.send_result(req_id, json!({ "status": "duplicate" }))
                    .await?;
                Ok(IngressOutcome::Duplicate)
            }
            Ok(AppendOutcome::DroppedCap) => {
                self.send_error(
                    req_id,
                    -32001,
                    "inbox capacity reached; do not ack upstream",
                )
                .await?;
                Ok(IngressOutcome::DroppedCap)
            }
            Err(err) => {
                let msg = format!("inbox append failed: {err:#}");
                self.send_error(req_id, -32003, &msg).await?;
                Ok(IngressOutcome::IoError(msg))
            }
        }
    }

    /// Sends an `adapter.reply` RPC only if `trusted_senders` authorizes `event.author_id`.
    pub async fn send_reply(
        &mut self,
        event: &InboxEvent,
        trusted: &[String],
        text: &str,
    ) -> Result<Value> {
        if !reply_allowed(event, trusted) {
            bail!(
                "reply denied by trusted_senders for author {}",
                event.author_id
            );
        }
        let req_id = json!(self.next_id);
        self.next_id += 1;
        self.send_frame(&JsonRpcFrame {
            jsonrpc: "2.0".to_string(),
            id: Some(req_id.clone()),
            method: Some("adapter.reply".to_string()),
            params: Some(json!({
                "channel_id": event.channel_id,
                "reply_to_message_id": event.message_id,
                "text": text,
            })),
            result: None,
            error: None,
        })
        .await?;

        let resp = self
            .read_frame()
            .await?
            .context("plugin exited before reply response")?;
        if resp.id.as_ref() != Some(&req_id) {
            bail!("mismatched reply response id");
        }
        if let Some(err) = resp.error {
            bail!("reply failed ({}): {}", err.code, err.message);
        }
        resp.result.context("reply response missing result")
    }

    /// Gracefully shuts down the plugin subprocess and returns its shutdown result.
    pub async fn shutdown(mut self) -> Result<Option<Value>> {
        let req_id = json!(self.next_id);
        self.next_id += 1;
        let _ = self
            .send_frame(&JsonRpcFrame {
                jsonrpc: "2.0".to_string(),
                id: Some(req_id),
                method: Some("plugin.shutdown".to_string()),
                params: Some(json!({})),
                result: None,
                error: None,
            })
            .await;
        let resp = self.read_frame().await.ok().flatten();
        let _ = self.child.wait().await;
        Ok(resp.and_then(|r| r.result))
    }
}
