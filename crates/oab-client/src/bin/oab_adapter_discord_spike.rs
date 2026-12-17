//! Reference out-of-tree Discord adapter spike binary for openabdev/openab#1706.
//!
//! Deliberately uses only `std::io` and `serde_json` (no internal `oab_client`
//! imports) to prove the out-of-tree stdio/NDJSON JSON-RPC 2.0 boundary.

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

fn write_line(val: &Value) {
    let mut out = io::stdout().lock();
    let line = serde_json::to_string(val).expect("serialize JSON-RPC frame");
    writeln!(out, "{line}").expect("write stdout");
    out.flush().expect("flush stdout");
}

fn read_line(lines: &mut io::Lines<io::BufReader<io::StdinLock<'_>>>) -> Option<Value> {
    let raw = lines.next()?.ok()?;
    serde_json::from_str(raw.trim_end()).ok()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let emit_poison = args.iter().any(|a| a == "--emit-poison");
    let emit_duplicate = args.iter().any(|a| a == "--emit-duplicate");
    let author_id = args
        .windows(2)
        .find(|w| w[0] == "--author-id")
        .map(|w| w[1].as_str())
        .unwrap_or("user-42");

    let stdin = io::stdin();
    let mut lines = io::BufReader::new(stdin.lock()).lines();

    // 1. Wait for plugin.handshake from host.
    let Some(hs) = read_line(&mut lines) else {
        return;
    };
    let hs_id = hs.get("id").cloned().unwrap_or(json!(1));
    let host_secret_leaked = std::env::var_os("OAB_HOST_FORWARD_SECRET").is_some();
    let plugin_token_present = std::env::var_os("OAB_PLUGIN_BOT_TOKEN").is_some();

    write_line(&json!({
        "jsonrpc": "2.0",
        "id": hs_id,
        "result": {
            "name": "oab-adapter-discord-spike",
            "version": "0.1.0-spike",
            "protocol_version": "0.1",
            "platform": "discord",
            "capabilities": ["ingress", "reply"],
            "env_check": {
                "host_secret_leaked": host_secret_leaked,
                "plugin_token_present": plugin_token_present
            }
        }
    }));

    if emit_poison {
        let mut out = io::stdout().lock();
        writeln!(out, "{{not-valid-json").expect("write poison");
        out.flush().expect("flush poison");
        return;
    }

    // 2. Emit a simulated inbound mention event and wait for host fsync ack.
    let ev_count = if emit_duplicate { 2 } else { 1 };
    let mut last_event_response: Value = Value::Null;
    for i in 0..ev_count {
        write_line(&json!({
            "jsonrpc": "2.0",
            "id": format!("ev-{i}"),
            "method": "adapter.event",
            "params": {
                "channel_id": "chan-100",
                "guild_id": "guild-1",
                "author_id": author_id,
                "author_username": "pahud",
                "message_id": "msg-9001",
                "content": "hello from out-of-tree discord spike",
                "timestamp": "2026-12-17T18:15:00Z"
            }
        }));
        // Wait for ack/error from host before continuing.
        last_event_response = read_line(&mut lines).unwrap_or(Value::Null);
    }

    // 3. Process host -> plugin RPCs (adapter.reply, plugin.shutdown).
    while let Some(frame) = read_line(&mut lines) {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        match frame.get("method").and_then(|m| m.as_str()) {
            Some("adapter.reply") => {
                let channel = frame
                    .pointer("/params/channel_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let text = frame
                    .pointer("/params/text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                write_line(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "delivered": true,
                        "channel_id": channel,
                        "echo_len": text.len()
                    }
                }));
            }
            Some("plugin.shutdown") => {
                write_line(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "ok": true,
                        "last_event_response": last_event_response
                    }
                }));
                break;
            }
            _ => {
                write_line(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "method not found" }
                }));
            }
        }
    }
}
