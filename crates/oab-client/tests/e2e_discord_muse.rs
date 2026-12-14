use futures_util::{SinkExt, StreamExt};
use oab_client::gateway::DISCORD_INTENTS;
use oab_client::hook::HookDecision;
use oab_client::inbox::{read_in_flight, read_unread, read_watermark};
use oab_client::uds::notify_socket_path;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_oab-client")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn e2e_discord_gateway_to_wait_ack_and_sigkill_hook_check() {
    let state_dir = TempDir::new().unwrap();
    let token_file = state_dir.path().join("bot.token");
    {
        let mut f = fs::File::create(&token_file).unwrap();
        writeln!(f, "mock-secret-discord-token").unwrap();
    }

    // Bind mock Discord Gateway WS server
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway_url = format!("ws://{addr}/?v=10&encoding=json");

    let (send_mention_tx, send_mention_rx) = tokio::sync::oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();

        // 1. Send op 10 HELLO
        ws.send(Message::Text(
            json!({
                "op": 10,
                "d": { "heartbeat_interval": 30000 }
            })
            .to_string(),
        ))
        .await
        .unwrap();

        // 2. Expect op 2 IDENTIFY
        let identify_msg = ws.next().await.unwrap().unwrap();
        let identify: Value = serde_json::from_str(identify_msg.to_text().unwrap()).unwrap();
        assert_eq!(identify["op"], 2);
        assert_eq!(identify["d"]["token"], "mock-secret-discord-token");
        assert_eq!(identify["d"]["intents"], DISCORD_INTENTS);

        // 3. Send READY
        ws.send(Message::Text(
            json!({
                "op": 0,
                "s": 1,
                "t": "READY",
                "d": {
                    "session_id": "mock-session-1",
                    "resume_gateway_url": format!("ws://{addr}")
                }
            })
            .to_string(),
        ))
        .await
        .unwrap();

        // Wait until the waiter process is armed on UDS
        send_mention_rx.await.unwrap();

        // 4. Send a non-matching message (wrong channel) -> should be filtered out
        ws.send(Message::Text(
            json!({
                "op": 0,
                "s": 2,
                "t": "MESSAGE_CREATE",
                "d": {
                    "id": "msg-ignored",
                    "channel_id": "chan-other",
                    "guild_id": "guild-1",
                    "author": { "id": "user-1", "username": "bob" },
                    "content": "hello <@bot-123>",
                    "timestamp": "2026-12-14T00:00:00Z",
                    "mentions": [{ "id": "bot-123", "username": "muse" }],
                    "mention_roles": []
                }
            })
            .to_string(),
        ))
        .await
        .unwrap();

        // 5. Send a matching mention in allowed guild + channel
        ws.send(Message::Text(
            json!({
                "op": 0,
                "s": 3,
                "t": "MESSAGE_CREATE",
                "d": {
                    "id": "msg-match-1",
                    "channel_id": "chan-1",
                    "guild_id": "guild-1",
                    "author": { "id": "user-42", "username": "alice" },
                    "content": "ping <@bot-123> please check",
                    "timestamp": "2026-12-14T00:00:01Z",
                    "mentions": [{ "id": "bot-123", "username": "muse" }],
                    "mention_roles": []
                }
            })
            .to_string(),
        ))
        .await
        .unwrap();

        // Keep WS open until test finishes
        tokio::time::sleep(Duration::from_secs(10)).await;
    });

    // Spawn oab-client daemon
    let _daemon = ChildGuard(
        Command::new(bin_path())
            .args([
                "daemon",
                "--state-dir",
                state_dir.path().to_str().unwrap(),
                "--bot-id",
                "bot-123",
                "--guild-id",
                "guild-1",
                "--channel-id",
                "chan-1",
                "--gateway-url",
                &gateway_url,
                "--token-file",
                token_file.to_str().unwrap(),
                "--min-backoff-ms",
                "50",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Spawn oab-client wait BEFORE sending the mention
    let wait_child = Command::new(bin_path())
        .args([
            "wait",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--timeout-secs",
            "10",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait for notify.sock to be bound by oab-client wait
    let sock = notify_socket_path(state_dir.path());
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(sock.exists(), "notify.sock should be bound by waiter");

    // Signal mock gateway to send the mention
    send_mention_tx.send(()).unwrap();

    // Wait for oab-client wait to wake up and exit 0
    let wait_out = tokio::task::spawn_blocking(move || wait_child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        wait_out.status.success(),
        "wait exited with {:?}, stderr: {}",
        wait_out.status,
        String::from_utf8_lossy(&wait_out.stderr)
    );
    let wait_json: Value = serde_json::from_slice(&wait_out.stdout).unwrap();
    assert_eq!(wait_json["status"], "unread");
    assert_eq!(wait_json["count"], 1);
    assert_eq!(wait_json["from_offset"], 1);
    assert_eq!(wait_json["to_offset"], 1);

    // Watermark must NOT have advanced on wait
    assert_eq!(read_watermark(state_dir.path()).unwrap(), 0);
    let unread = read_unread(state_dir.path(), 0).unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].message_id, "msg-match-1");
    assert_eq!(unread[0].content, "ping <@bot-123> please check");

    // hook-check while in_flight within grace MUST be silent (no duplicate delivery)
    let hook_out = Command::new(bin_path())
        .args([
            "hook-check",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--grace-secs",
            "120",
        ])
        .output()
        .unwrap();
    assert!(hook_out.status.success());
    let dec: HookDecision = serde_json::from_slice(&hook_out.stdout).unwrap();
    assert_eq!(
        dec,
        HookDecision::Silent {
            reason: "in_flight_grace".to_string()
        }
    );

    // Ack offset 1 -> advances watermark and clears in_flight
    let ack_out = Command::new(bin_path())
        .args([
            "ack",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "1",
        ])
        .output()
        .unwrap();
    assert!(ack_out.status.success());
    assert_eq!(read_watermark(state_dir.path()).unwrap(), 1);
    assert_eq!(read_in_flight(state_dir.path()).unwrap(), None);

    // Spawn a second waiter (inbox is empty -> blocks on UDS)
    let mut wait2 = Command::new(bin_path())
        .args([
            "wait",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--timeout-secs",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // While waiter 2 is alive -> hook-check is silent ("waiter_alive")
    let hook_alive = Command::new(bin_path())
        .args([
            "hook-check",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let dec_alive: HookDecision = serde_json::from_slice(&hook_alive.stdout).unwrap();
    assert_eq!(
        dec_alive,
        HookDecision::Silent {
            reason: "waiter_alive".to_string()
        }
    );

    // SIGKILL (kill -9) waiter 2 -> stale waiter.lock remains, but kernel releases flock
    wait2.kill().unwrap();
    wait2.wait().unwrap();

    let hook_dead = Command::new(bin_path())
        .args([
            "hook-check",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let dec_dead: HookDecision = serde_json::from_slice(&hook_dead.stdout).unwrap();
    assert_eq!(
        dec_dead,
        HookDecision::WakeRearm {
            reason: "waiter_gone_empty_inbox".to_string()
        }
    );

    server_task.abort();
}

#[tokio::test]
async fn e2e_wait_level_triggered_precheck_catches_existing_unread() {
    let state_dir = TempDir::new().unwrap();
    let mut writer = oab_client::inbox::InboxWriter::open(state_dir.path()).unwrap();
    writer
        .append_message(&oab_client::filter::DiscordMessage {
            id: "pre-1".to_string(),
            channel_id: "chan-1".to_string(),
            guild_id: Some("guild-1".to_string()),
            author: oab_client::filter::DiscordUser {
                id: "u1".to_string(),
                username: None,
            },
            content: "arrived during re-arm gap".to_string(),
            timestamp: "2026-12-14T00:00:00Z".to_string(),
            mentions: vec![],
            mention_roles: vec![],
        })
        .unwrap();

    // Start wait AFTER event was already written -> pre-check must return immediately
    let out = Command::new(bin_path())
        .args([
            "wait",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--timeout-secs",
            "5",
        ])
        .output()
        .unwrap();

    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "unread");
    assert_eq!(v["count"], 1);
    assert_eq!(v["from_offset"], 1);
    assert_eq!(v["to_offset"], 1);
    assert_eq!(read_watermark(state_dir.path()).unwrap(), 0);
}
