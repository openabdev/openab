//! Process-level tests for `oab-client forward` against a loopback mock
//! webhook. The inbox is written with the crate's own `InboxWriter`, so these
//! tests exercise the real binary's consumer side end to end.

use oab_client::filter::{DiscordMessage, DiscordUser};
use oab_client::inbox::{read_watermark, write_watermark, InboxWriter};
use oab_client::lock::{is_waiter_alive, WatermarkLock};
use oab_client::uds::{notify_socket_path, send_notify};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const KEY: &str = "mock-webhook-key";
const URL_SECRET_PATH: &str = "/v1/trig_SECRETPATH/fire";

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_oab-client")
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
    fn pid(&mut self) -> i32 {
        self.child().id() as i32
    }
    /// Wait without blocking the test's Tokio runtime (the mock webhook runs
    /// on it).
    async fn wait_output(mut self, timeout: Duration) -> Output {
        let mut child = self.0.take().unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("process did not exit within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// One scripted answer from the mock webhook.
#[derive(Clone)]
enum Reply {
    Status(u16, Vec<(&'static str, &'static str)>),
    /// Read the request, report it, then never answer (connection held).
    Hang,
    /// Read the request, report it, then answer with this status only
    /// after the test releases the gate.
    Gated(Arc<tokio::sync::Notify>, u16),
}

#[derive(Debug, Clone)]
struct Received {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Minimal HTTP/1.1 server: one request per connection, scripted replies in
/// order (the last one repeats).
async fn mock_webhook(script: Vec<Reply>) -> (String, mpsc::UnboundedReceiver<Received>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let script = Arc::new(Mutex::new((script, 0usize)));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let tx = tx.clone();
            let script = script.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = head.split("\r\n");
                let request_line = lines.next().unwrap_or_default().to_string();
                let path = request_line
                    .split(' ')
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .collect();
                let len: usize = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body: Value = serde_json::from_slice(&buf[header_end..header_end + len])
                    .unwrap_or(Value::Null);
                let reply = {
                    let mut g = script.lock().unwrap();
                    let idx = g.1.min(g.0.len() - 1);
                    g.1 += 1;
                    g.0[idx].clone()
                };
                let _ = tx.send(Received {
                    path,
                    headers,
                    body,
                });
                let reply = match reply {
                    Reply::Gated(gate, code) => {
                        gate.notified().await;
                        Reply::Status(code, vec![])
                    }
                    other => other,
                };
                match reply {
                    Reply::Gated(..) => unreachable!(),
                    Reply::Hang => {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                    }
                    Reply::Status(code, extra) => {
                        let mut resp = format!(
                            "HTTP/1.1 {code} X\r\ncontent-length: 2\r\nconnection: close\r\n"
                        );
                        for (k, v) in extra {
                            resp.push_str(&format!("{k}: {v}\r\n"));
                        }
                        resp.push_str("\r\nok");
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                }
            });
        }
    });
    (format!("http://{addr}{URL_SECRET_PATH}"), rx)
}

fn append_mention(state_dir: &Path, id: &str, content: &str) {
    let mut w = InboxWriter::open(state_dir).unwrap();
    w.append_message(&DiscordMessage {
        id: id.to_string(),
        channel_id: "chan-1".to_string(),
        guild_id: Some("guild-1".to_string()),
        author: DiscordUser {
            id: "user-42".to_string(),
            username: Some("alice".to_string()),
            bot: false,
        },
        content: content.to_string(),
        timestamp: "2026-12-14T00:00:00Z".to_string(),
        mentions: vec![],
        mention_roles: vec![],
    })
    .unwrap();
}

fn spawn_forward(state_dir: &Path, url: &str, recheck_secs: u64) -> ChildGuard {
    spawn_forward_with(state_dir, url, recheck_secs, &[])
}

/// How the spawned `forward` gets its webhook bearer key.
#[derive(Clone, Copy, PartialEq)]
enum KeyVia {
    File,
    /// Inherited as fd 3 (`--webhook-key-fd 3`).
    Fd,
    /// No key option at all: requests carry no `Authorization` header.
    None,
}

fn spawn_forward_with(
    state_dir: &Path,
    url: &str,
    recheck_secs: u64,
    extra: &[&str],
) -> ChildGuard {
    spawn_forward_key(state_dir, url, recheck_secs, extra, KeyVia::File)
}

fn spawn_forward_key(
    state_dir: &Path,
    url: &str,
    recheck_secs: u64,
    extra: &[&str],
    key_via: KeyVia,
) -> ChildGuard {
    let url_file = state_dir.join("webhook.url");
    let key_file = state_dir.join("webhook.key");
    fs::write(&url_file, format!("{url}\n")).unwrap();
    fs::write(&key_file, format!("{KEY}\n")).unwrap();
    // Both secret files are refused when readable by group or others.
    fs::set_permissions(&url_file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
    let mut cmd = Command::new(bin_path());
    cmd.args(["forward", "--state-dir"])
        .arg(state_dir)
        .arg("--webhook-url-file")
        .arg(&url_file);
    // Kept open until after spawn so the pre_exec hook can dup it.
    let mut key_src: Option<fs::File> = None;
    match key_via {
        KeyVia::File => {
            cmd.arg("--webhook-key-file").arg(&key_file);
        }
        KeyVia::Fd => {
            let key = fs::File::open(&key_file).unwrap();
            let src = key.as_raw_fd();
            cmd.args(["--webhook-key-fd", "3"]);
            // SAFETY: dup2/fcntl are async-signal-safe; `key` stays open
            // until after spawn. dup2(3, 3) would keep FD_CLOEXEC, so that
            // case clears the flag instead.
            unsafe {
                cmd.pre_exec(move || {
                    let rc = if src == 3 {
                        libc::fcntl(3, libc::F_SETFD, 0)
                    } else {
                        libc::dup2(src, 3)
                    };
                    if rc < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            key_src = Some(key);
        }
        KeyVia::None => {}
    }
    let child = cmd
        .args([
            "--recheck-secs",
            &recheck_secs.to_string(),
            "--allow-insecure-loopback-http",
        ])
        .args(if extra.contains(&"--timeout-secs") {
            &[][..]
        } else {
            &["--timeout-secs", "5"][..]
        })
        .args(if extra.contains(&"--min-backoff-ms") {
            &[][..]
        } else {
            &["--min-backoff-ms", "50", "--max-backoff-ms", "200"][..]
        })
        .args(extra)
        // Debug logs from this crate only: the tests use them as barriers.
        .env("RUST_LOG", "oab_client=debug")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(key_src);
    ChildGuard(Some(child))
}

async fn recv(rx: &mut mpsc::UnboundedReceiver<Received>) -> Received {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("webhook request not received in time")
        .expect("mock closed")
}

/// `forward` holds the consumer lock and has bound its notify socket.
async fn wait_ready(state_dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(is_waiter_alive(state_dir).unwrap() && notify_socket_path(state_dir).exists()) {
        assert!(Instant::now() < deadline, "forward never became ready");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Stream the child's stderr lines (its logs) to the test.
fn stderr_lines(fwd: &mut ChildGuard) -> std::sync::mpsc::Receiver<String> {
    let stderr = fwd.child().stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Wait for a log line containing `needle`; earlier lines are consumed.
async fn wait_line(rx: &std::sync::mpsc::Receiver<String>, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        while let Ok(line) = rx.try_recv() {
            if line.contains(needle) {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "log line {needle:?} never appeared"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Like `wait_line`, but return every line seen so far (for leak checks).
async fn collect_until(rx: &std::sync::mpsc::Receiver<String>, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    loop {
        while let Ok(line) = rx.try_recv() {
            let hit = line.contains(needle);
            seen.push_str(&line);
            seen.push('\n');
            if hit {
                return seen;
            }
        }
        assert!(
            Instant::now() < deadline,
            "log line {needle:?} never appeared: {seen}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const IDLE: &str = "inbox drained; idle";

fn signal(fwd: &mut ChildGuard, sig: i32) {
    let rc = unsafe { libc::kill(fwd.pid(), sig) };
    assert_eq!(rc, 0);
}

/// After a shutdown: lock released, socket removed, nothing acked.
fn assert_clean_shutdown(state_dir: &Path, out: &Output, watermark: u64) {
    assert_eq!(
        out.status.code(),
        Some(130),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!is_waiter_alive(state_dir).unwrap());
    assert!(!notify_socket_path(state_dir).exists());
    assert_eq!(read_watermark(state_dir).unwrap(), watermark);
}

async fn wait_watermark(state_dir: &Path, want: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_watermark(state_dir).unwrap() != want {
        assert!(
            Instant::now() < deadline,
            "watermark stuck at {}, want {want}",
            read_watermark(state_dir).unwrap()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn delivers_in_order_with_auth_and_idempotency_key_then_acks() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "<@bot> first");
    append_mention(dir.path(), "m-2", "<@bot> second");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let _fwd = spawn_forward(dir.path(), &url, 30);

    let r1 = recv(&mut rx).await;
    let r2 = recv(&mut rx).await;
    assert_eq!(r1.path, URL_SECRET_PATH);
    assert_eq!(r1.header("authorization"), Some("Bearer mock-webhook-key"));
    assert_eq!(r1.header("content-type"), Some("application/json"));
    assert_eq!(r1.header("idempotency-key"), Some("discord:m-1"));
    assert_eq!(r1.body["message_id"], "m-1");
    assert_eq!(r1.body["offset"], 1);
    assert_eq!(r1.body["channel_id"], "chan-1");
    assert_eq!(r1.body["author_id"], "user-42");
    assert_eq!(r1.body["content"], "<@bot> first");
    assert_eq!(r2.header("idempotency-key"), Some("discord:m-2"));
    assert_eq!(r2.body["offset"], 2);
    wait_watermark(dir.path(), 2).await;
}

#[tokio::test]
async fn retries_429_with_retry_after_then_acks_same_event() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![
        Reply::Status(429, vec![("retry-after", "0")]),
        Reply::Status(503, vec![]),
        Reply::Status(204, vec![]),
    ])
    .await;
    let _fwd = spawn_forward(dir.path(), &url, 30);

    for _ in 0..3 {
        let r = recv(&mut rx).await;
        assert_eq!(r.header("idempotency-key"), Some("discord:m-1"));
    }
    wait_watermark(dir.path(), 1).await;
}

#[tokio::test]
async fn stops_on_401_without_ack_and_never_logs_url_or_key() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    append_mention(dir.path(), "m-2", "hi again");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(401, vec![])]).await;
    let fwd = spawn_forward(dir.path(), &url, 30);

    let r = recv(&mut rx).await;
    assert_eq!(r.body["message_id"], "m-1");
    let out = fwd.wait_output(Duration::from_secs(10)).await;
    assert_eq!(out.status.code(), Some(3));
    let stdout: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stdout["status"], "stopped");
    assert_eq!(stdout["offset"], 1);
    assert_eq!(stdout["http_status"], 401);
    assert_eq!(read_watermark(dir.path()).unwrap(), 0);
    // The second event was never attempted.
    assert!(rx.try_recv().is_err());

    let logs = String::from_utf8_lossy(&out.stderr);
    assert!(!logs.contains("SECRETPATH"), "URL path leaked: {logs}");
    assert!(!logs.contains(KEY), "key leaked: {logs}");
}

#[tokio::test]
async fn redirect_is_not_followed_and_stops() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(
        307,
        vec![("location", "http://127.0.0.1:9/x")],
    )])
    .await;
    let fwd = spawn_forward(dir.path(), &url, 30);
    recv(&mut rx).await;
    let out = fwd.wait_output(Duration::from_secs(10)).await;
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(read_watermark(dir.path()).unwrap(), 0);
}

#[tokio::test]
async fn event_appended_after_drain_is_delivered_on_notify() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-0", "seed");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    // One-hour recheck: only the notify path (or the post-ack re-read) can
    // deliver within the test timeout.
    let mut fwd = spawn_forward(dir.path(), &url, 3600);
    let logs = stderr_lines(&mut fwd);
    assert_eq!(recv(&mut rx).await.body["message_id"], "m-0");
    wait_watermark(dir.path(), 1).await;
    // Barrier: forward re-scanned after the seed and is now blocked in the
    // idle wait, so only the notify can wake it.
    wait_line(&logs, IDLE).await;

    append_mention(dir.path(), "m-1", "hi");
    send_notify(dir.path()).await.unwrap();
    let r = recv(&mut rx).await;
    assert_eq!(r.body["message_id"], "m-1");
    wait_watermark(dir.path(), 2).await;
}

#[tokio::test]
async fn lost_notify_is_recovered_by_periodic_recheck() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-0", "seed");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let mut fwd = spawn_forward(dir.path(), &url, 1);
    let logs = stderr_lines(&mut fwd);
    assert_eq!(recv(&mut rx).await.body["message_id"], "m-0");
    wait_watermark(dir.path(), 1).await;
    // Barrier: idle, so only the periodic recheck can find the next event.
    wait_line(&logs, IDLE).await;

    // Appended with no notify at all.
    append_mention(dir.path(), "m-1", "hi");
    let r = recv(&mut rx).await;
    assert_eq!(r.body["message_id"], "m-1");
    wait_watermark(dir.path(), 2).await;
}

#[tokio::test]
async fn wait_is_refused_while_forward_holds_the_state_dir() {
    let dir = TempDir::new().unwrap();
    let (url, _rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let _fwd = spawn_forward(dir.path(), &url, 30);
    wait_ready(dir.path()).await;

    let out = Command::new(bin_path())
        .args(["wait", "--timeout-secs", "1", "--state-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_ne!(out.status.code(), Some(124), "wait got the lock");

    // hook-check sees an active consumer.
    let out = Command::new(bin_path())
        .args(["hook-check", "--dry-run", "--state-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    let decision: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(decision["wake"]["action"], "silent");
    assert_eq!(decision["wake"]["reason"], "waiter_alive");
}

#[tokio::test]
async fn crash_after_send_before_ack_redelivers_same_event() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Hang, Reply::Status(200, vec![])]).await;

    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let first = recv(&mut rx).await;
    assert_eq!(first.header("idempotency-key"), Some("discord:m-1"));
    // SIGKILL while the request is in flight.
    fwd.child().kill().unwrap();
    let _ = fwd.child().wait();
    drop(fwd);
    assert_eq!(read_watermark(dir.path()).unwrap(), 0);

    let _fwd2 = spawn_forward(dir.path(), &url, 30);
    let second = recv(&mut rx).await;
    assert_eq!(second.header("idempotency-key"), Some("discord:m-1"));
    wait_watermark(dir.path(), 1).await;
}

#[tokio::test]
async fn operator_ack_skips_events_and_watermark_never_moves_back() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "skip me");
    append_mention(dir.path(), "m-2", "deliver me");
    write_watermark(dir.path(), 1).unwrap();
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let _fwd = spawn_forward(dir.path(), &url, 30);

    let r = recv(&mut rx).await;
    assert_eq!(r.body["message_id"], "m-2");
    wait_watermark(dir.path(), 2).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn sigterm_during_hanging_request_exits_cleanly_without_ack() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Hang]).await;
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    recv(&mut rx).await;
    signal(&mut fwd, libc::SIGTERM);
    let out = fwd.wait_output(Duration::from_secs(5)).await;
    assert_clean_shutdown(dir.path(), &out, 0);
}

#[tokio::test]
async fn sigint_while_idle_exits_cleanly() {
    let dir = TempDir::new().unwrap();
    let (url, _rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let mut fwd = spawn_forward(dir.path(), &url, 3600);
    wait_ready(dir.path()).await;
    signal(&mut fwd, libc::SIGINT);
    let out = fwd.wait_output(Duration::from_secs(5)).await;
    assert_clean_shutdown(dir.path(), &out, 0);
}

#[tokio::test]
async fn sigterm_during_retry_wait_exits_cleanly_without_ack() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(429, vec![("retry-after", "3600")])]).await;
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let logs = stderr_lines(&mut fwd);
    recv(&mut rx).await;
    wait_line(&logs, "retrying").await;
    signal(&mut fwd, libc::SIGTERM);
    let out = fwd.wait_output(Duration::from_secs(5)).await;
    assert_clean_shutdown(dir.path(), &out, 0);
    // The one-hour Retry-After was honoured: no second attempt.
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn sigterm_after_sustained_success_keeps_acked_progress() {
    let dir = TempDir::new().unwrap();
    for i in 1..=40 {
        append_mention(dir.path(), &format!("m-{i}"), "hi");
    }
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let mut fwd = spawn_forward(dir.path(), &url, 3600);
    for _ in 0..5 {
        recv(&mut rx).await;
    }
    signal(&mut fwd, libc::SIGTERM);
    let out = fwd.wait_output(Duration::from_secs(5)).await;
    assert_eq!(out.status.code(), Some(130));
    assert!(!is_waiter_alive(dir.path()).unwrap());
    // Everything acked was received, and nothing past the last request.
    let mut received = 5u64;
    while rx.try_recv().is_ok() {
        received += 1;
    }
    let w = read_watermark(dir.path()).unwrap();
    assert!(
        w <= received && w + 1 >= received,
        "watermark {w}, received {received}"
    );
}

#[tokio::test]
async fn retry_after_zero_does_not_spin() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(429, vec![("retry-after", "0")])]).await;
    // Backoff floor 200 ms: at most ~6 attempts in one second.
    let mut fwd = spawn_forward_with(
        dir.path(),
        &url,
        30,
        &["--min-backoff-ms", "200", "--max-backoff-ms", "400"],
    );
    recv(&mut rx).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    signal(&mut fwd, libc::SIGTERM);
    let _ = fwd.wait_output(Duration::from_secs(5)).await;
    let mut attempts = 1;
    while rx.try_recv().is_ok() {
        attempts += 1;
    }
    assert!(
        attempts <= 7,
        "{attempts} attempts in ~1 s: backoff floor ignored"
    );
    assert_eq!(read_watermark(dir.path()).unwrap(), 0);
}

#[tokio::test]
async fn positive_retry_after_is_not_cut_short() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![
        Reply::Status(503, vec![("retry-after", "2")]),
        Reply::Status(200, vec![]),
    ])
    .await;
    let _fwd = spawn_forward(dir.path(), &url, 30);
    recv(&mut rx).await;
    let first = Instant::now();
    recv(&mut rx).await;
    assert!(
        first.elapsed() >= Duration::from_millis(1900),
        "retried after {:?}",
        first.elapsed()
    );
    wait_watermark(dir.path(), 1).await;
}

#[tokio::test]
async fn transport_errors_retry_and_never_log_url_or_key() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    // A port with nothing listening: every attempt is a connect error.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let url = format!("http://127.0.0.1:{port}{URL_SECRET_PATH}?token=QUERYSECRET");
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let lines = stderr_lines(&mut fwd);
    // Two failed attempts on the same event, each logged as a retry.
    let mut logs = collect_until(&lines, "attempt=1").await;
    logs.push_str(&collect_until(&lines, "attempt=2").await);
    signal(&mut fwd, libc::SIGTERM);
    let out = fwd.wait_output(Duration::from_secs(5)).await;
    assert_clean_shutdown(dir.path(), &out, 0);
    while let Ok(line) = lines.try_recv() {
        logs.push_str(&line);
        logs.push('\n');
    }
    assert!(
        logs.contains("connect") && logs.contains("retrying"),
        "expected connect retries in logs: {logs}"
    );
    for secret in ["SECRETPATH", "QUERYSECRET", KEY] {
        assert!(!logs.contains(secret), "{secret} leaked: {logs}");
    }
}

#[tokio::test]
async fn sigterm_while_waiting_for_watermark_lock_exits_without_ack() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    // Another writer (an operator `ack`) holds the watermark lock.
    let held = WatermarkLock::acquire(dir.path()).unwrap();
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let logs = stderr_lines(&mut fwd);
    recv(&mut rx).await;
    // The receiver accepted; forward now waits for the lock to ack.
    wait_line(&logs, "watermark lock busy").await;
    signal(&mut fwd, libc::SIGTERM);
    let out = fwd.wait_output(Duration::from_secs(5)).await;
    drop(held);
    assert_clean_shutdown(dir.path(), &out, 0);
}

#[tokio::test]
async fn request_timeout_retries_the_same_event() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    // First request never gets an answer; the second succeeds.
    let (url, mut rx) = mock_webhook(vec![Reply::Hang, Reply::Status(200, vec![])]).await;
    let mut fwd = spawn_forward_with(dir.path(), &url, 30, &["--timeout-secs", "1"]);
    let logs = stderr_lines(&mut fwd);
    let first = recv(&mut rx).await;
    wait_line(&logs, "timeout").await;
    let second = recv(&mut rx).await;
    assert_eq!(first.header("idempotency-key"), Some("discord:m-1"));
    assert_eq!(second.header("idempotency-key"), Some("discord:m-1"));
    wait_watermark(dir.path(), 1).await;
}

#[tokio::test]
async fn second_event_waits_for_the_first_response() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "first");
    append_mention(dir.path(), "m-2", "second");
    let gate = Arc::new(tokio::sync::Notify::new());
    let (url, mut rx) = mock_webhook(vec![
        Reply::Gated(gate.clone(), 200),
        Reply::Status(200, vec![]),
    ])
    .await;
    let _fwd = spawn_forward(dir.path(), &url, 30);
    let first = recv(&mut rx).await;
    assert_eq!(first.body["message_id"], "m-1");
    // While m-1's response is held, m-2 must not be sent.
    assert!(
        tokio::time::timeout(Duration::from_millis(400), rx.recv())
            .await
            .is_err(),
        "m-2 was sent before m-1 was answered"
    );
    gate.notify_one();
    let second = recv(&mut rx).await;
    assert_eq!(second.body["message_id"], "m-2");
    wait_watermark(dir.path(), 2).await;
}

#[tokio::test]
async fn operator_ack_while_forward_retries_is_respected() {
    let dir = TempDir::new().unwrap();
    for id in ["m-1", "m-2", "m-3"] {
        append_mention(dir.path(), id, "hi");
    }
    // m-1 gets a 503 with a 2 s Retry-After; everything after succeeds.
    let (url, mut rx) = mock_webhook(vec![
        Reply::Status(503, vec![("retry-after", "2")]),
        Reply::Status(200, vec![]),
    ])
    .await;
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let logs = stderr_lines(&mut fwd);
    assert_eq!(recv(&mut rx).await.body["message_id"], "m-1");
    wait_line(&logs, "retrying").await;

    // The operator skips m-2 with the real `ack` command while forward waits.
    let out = Command::new(bin_path())
        .args(["ack", "--state-dir"])
        .arg(dir.path())
        .arg("2")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read_watermark(dir.path()).unwrap(), 2);

    // forward finishes m-1 (already in flight), keeps the operator's
    // watermark, and continues with m-3; m-2 is never sent.
    assert_eq!(recv(&mut rx).await.body["message_id"], "m-1");
    assert_eq!(recv(&mut rx).await.body["message_id"], "m-3");
    wait_watermark(dir.path(), 3).await;
    wait_line(&logs, IDLE).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn standalone_ack_waits_for_the_watermark_lock() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    append_mention(dir.path(), "m-2", "hi");
    // Another writer (e.g. forward acking) holds the watermark lock.
    let held = WatermarkLock::acquire(dir.path()).unwrap();
    let mut ack = Command::new(bin_path())
        .args(["ack", "--state-dir"])
        .arg(dir.path())
        .arg("2")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        ack.try_wait().unwrap().is_none(),
        "ack did not wait for the lock"
    );
    assert_eq!(read_watermark(dir.path()).unwrap(), 0);
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = ack.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "ack never finished after release"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(status.success());
    assert_eq!(read_watermark(dir.path()).unwrap(), 2);
}

#[tokio::test]
async fn key_from_inherited_fd_is_sent_as_bearer() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let _fwd = spawn_forward_key(dir.path(), &url, 30, &[], KeyVia::Fd);
    let r = recv(&mut rx).await;
    assert_eq!(
        r.header("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    wait_watermark(dir.path(), 1).await;
}

#[tokio::test]
async fn no_key_configured_sends_no_authorization_header() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) = mock_webhook(vec![Reply::Status(200, vec![])]).await;
    let _fwd = spawn_forward_key(dir.path(), &url, 30, &[], KeyVia::None);
    let r = recv(&mut rx).await;
    assert_eq!(r.header("authorization"), None);
    assert_eq!(r.header("idempotency-key"), Some("discord:m-1"));
    wait_watermark(dir.path(), 1).await;
}

#[tokio::test]
async fn request_timeout_408_retries_then_acks_same_event() {
    let dir = TempDir::new().unwrap();
    append_mention(dir.path(), "m-1", "hi");
    let (url, mut rx) =
        mock_webhook(vec![Reply::Status(408, vec![]), Reply::Status(200, vec![])]).await;
    let _fwd = spawn_forward(dir.path(), &url, 30);
    let first = recv(&mut rx).await;
    let second = recv(&mut rx).await;
    assert_eq!(first.header("idempotency-key"), Some("discord:m-1"));
    assert_eq!(second.header("idempotency-key"), Some("discord:m-1"));
    wait_watermark(dir.path(), 1).await;
}

#[test]
fn zero_or_inverted_timing_flags_are_rejected() {
    let dir = TempDir::new().unwrap();
    let url_file = dir.path().join("webhook.url");
    fs::write(&url_file, "https://example.invalid/hook\n").unwrap();
    fs::set_permissions(&url_file, fs::Permissions::from_mode(0o600)).unwrap();
    for bad in [
        &["--timeout-secs", "0"][..],
        &["--recheck-secs", "0"][..],
        &["--min-backoff-ms", "0"][..],
        &["--max-backoff-ms", "0"][..],
        &["--min-backoff-ms", "500", "--max-backoff-ms", "100"][..],
    ] {
        let out = Command::new(bin_path())
            .args(["forward", "--state-dir"])
            .arg(dir.path())
            .arg("--webhook-url-file")
            .arg(&url_file)
            .args(bad)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{bad:?} was accepted");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("invalid value") || stderr.contains("must be at least"),
            "{bad:?}: no validation diagnostic in {stderr}"
        );
        // Rejected before `forward` ever opened the consumer lock.
        assert!(
            !dir.path().join("waiter.lock").exists(),
            "{bad:?}: waiter.lock was created"
        );
    }
}

#[test]
fn webhook_url_file_readable_by_others_is_refused() {
    let dir = TempDir::new().unwrap();
    let url_file = dir.path().join("webhook.url");
    let secret = "https://h.example/hooks/secret-path-123?sig=secret-query-456";
    fs::write(&url_file, format!("{secret}\n")).unwrap();
    // Set explicitly so a restrictive umask cannot weaken the test.
    fs::set_permissions(&url_file, fs::Permissions::from_mode(0o644)).unwrap();
    let mut child = Command::new(bin_path())
        .args(["forward", "--state-dir"])
        .arg(dir.path())
        .arg("--webhook-url-file")
        .arg(&url_file)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refused file ends the process at once; one that is accepted would
    // leave `forward` idling, so fail on a deadline instead of hanging.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("forward accepted a URL file readable by others");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.contains("webhook URL file") && stderr.contains("overly permissive mode 0644"),
        "{stderr}"
    );
    for leak in ["secret-path-123", "secret-query-456", "h.example"] {
        assert!(!stderr.contains(leak), "stderr leaks {leak}: {stderr}");
    }
    assert!(!dir.path().join("waiter.lock").exists());
}

#[tokio::test]
async fn operator_rewind_during_in_flight_post_is_replayed() {
    let dir = TempDir::new().unwrap();
    for id in ["m-1", "m-2", "m-3", "m-4", "m-5"] {
        append_mention(dir.path(), id, "hi");
    }
    // m-1..m-4 were delivered earlier.
    write_watermark(dir.path(), 4).unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    let (url, mut rx) = mock_webhook(vec![
        Reply::Gated(gate.clone(), 200),
        Reply::Status(200, vec![]),
    ])
    .await;
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let logs = stderr_lines(&mut fwd);
    let first = recv(&mut rx).await;
    assert_eq!(first.body["message_id"], "m-5");

    // While m-5's POST is held, the operator asks for a replay from m-2.
    run_ack(dir.path(), 1);
    assert_eq!(read_watermark(dir.path()).unwrap(), 1);
    gate.notify_one();

    // The 2xx for m-5 must not erase the rewind: m-2..m-5 are sent again.
    wait_line(&logs, "operator moved the watermark back").await;
    for id in ["m-2", "m-3", "m-4", "m-5"] {
        let r = recv(&mut rx).await;
        assert_eq!(r.body["message_id"], id);
        assert_eq!(
            r.header("idempotency-key"),
            Some(format!("discord:{id}").as_str())
        );
    }
    assert_eq!(
        first.header("idempotency-key"),
        Some("discord:m-5"),
        "both deliveries of m-5 carry the same key"
    );
    wait_watermark(dir.path(), 5).await;
    wait_line(&logs, IDLE).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn operator_rewind_while_waiting_to_retry_is_replayed() {
    let dir = TempDir::new().unwrap();
    for id in ["m-1", "m-2", "m-3"] {
        append_mention(dir.path(), id, "hi");
    }
    write_watermark(dir.path(), 2).unwrap();
    // m-3 gets a 503 with a long Retry-After; everything after succeeds.
    let (url, mut rx) = mock_webhook(vec![
        Reply::Status(503, vec![("retry-after", "2")]),
        Reply::Status(200, vec![]),
    ])
    .await;
    let mut fwd = spawn_forward(dir.path(), &url, 30);
    let logs = stderr_lines(&mut fwd);
    assert_eq!(recv(&mut rx).await.body["message_id"], "m-3");
    wait_line(&logs, "retrying").await;

    run_ack(dir.path(), 1);
    // After the current retry wait (not after m-3 finally succeeds), forward
    // abandons m-3 and replays from m-2; m-3 keeps its key.
    wait_line(&logs, "operator moved the watermark back").await;
    for id in ["m-2", "m-3"] {
        let r = recv(&mut rx).await;
        assert_eq!(r.body["message_id"], id);
        assert_eq!(
            r.header("idempotency-key"),
            Some(format!("discord:{id}").as_str())
        );
    }
    wait_watermark(dir.path(), 3).await;
    wait_line(&logs, IDLE).await;
    assert!(rx.try_recv().is_err());
}

/// Run the real `oab-client ack` binary.
fn run_ack(state_dir: &Path, offset: u64) {
    let out = Command::new(bin_path())
        .args(["ack", "--state-dir"])
        .arg(state_dir)
        .arg(offset.to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
