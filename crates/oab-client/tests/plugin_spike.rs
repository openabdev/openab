use oab_client::inbox::{read_unread, InboxLimits, InboxWriter, INBOX_FILE};
use oab_client::plugin_spike::{IngressOutcome, SpikePluginHost, PROTOCOL_VERSION};
use std::collections::HashMap;
use std::path::Path;

fn spike_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_oab-adapter-discord-spike"))
}

#[tokio::test]
async fn spike_handshake_ingress_ack_and_trusted_reply() {
    let dir = tempfile::tempdir().unwrap();
    let mut inbox = InboxWriter::open(dir.path()).unwrap();

    let mut plugin_env = HashMap::new();
    plugin_env.insert(
        "OAB_PLUGIN_BOT_TOKEN".to_string(),
        "discord-bot-tok".to_string(),
    );

    let mut host = SpikePluginHost::spawn(spike_bin(), &[], &plugin_env)
        .await
        .unwrap();
    let manifest = host.handshake().await.unwrap();
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION);
    assert_eq!(manifest.platform, "discord");
    assert!(manifest.capabilities.contains(&"ingress".to_string()));
    assert!(manifest.capabilities.contains(&"reply".to_string()));

    let trusted = vec!["user-42".to_string()];
    let outcome = host.handle_next_event(&mut inbox, &trusted).await.unwrap();
    let saved = match outcome {
        IngressOutcome::Appended(ev) => ev,
        other => panic!("expected Appended, got {other:?}"),
    };
    assert_eq!(saved.message_id, "msg-9001");
    assert_eq!(saved.author_id, "user-42");

    // Host enforces trusted_senders fail-closed before forwarding adapter.reply.
    let untrusted = vec!["other-user".to_string()];
    let err = host
        .send_reply(&saved, &untrusted, "should be blocked")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("trusted_senders"));

    // Trusted sender succeeds via JSON-RPC adapter.reply.
    let reply_res = host
        .send_reply(&saved, &trusted, "ack from host")
        .await
        .unwrap();
    assert_eq!(reply_res["delivered"], true);
    assert_eq!(reply_res["channel_id"], "chan-100");

    let shutdown_res = host.shutdown().await.unwrap().unwrap();
    assert_eq!(
        shutdown_res["last_event_response"]["result"]["status"],
        "acked"
    );
}

#[tokio::test]
async fn spike_host_ingress_gate_rejects_untrusted_sender() {
    let dir = tempfile::tempdir().unwrap();
    let mut inbox = InboxWriter::open(dir.path()).unwrap();

    let mut host =
        SpikePluginHost::spawn(spike_bin(), &["--author-id", "other-user"], &HashMap::new())
            .await
            .unwrap();
    let _ = host.handshake().await.unwrap();

    let trusted = vec!["user-42".to_string()];
    let outcome = host.handle_next_event(&mut inbox, &trusted).await.unwrap();
    assert_eq!(outcome, IngressOutcome::RejectedUntrusted);
    assert!(
        read_unread(dir.path(), 0).unwrap().is_empty(),
        "untrusted ingress event must not be appended to inbox"
    );

    let shutdown_res = host.shutdown().await.unwrap().unwrap();
    assert_eq!(shutdown_res["last_event_response"]["error"]["code"], -32002);
}

#[tokio::test]
async fn spike_clean_env_isolates_host_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let mut inbox = InboxWriter::open(dir.path()).unwrap();

    // Simulate a host secret in the parent environment; env_clear() must block it.
    std::env::set_var("OAB_HOST_FORWARD_SECRET", "top-secret-host-only");

    let mut plugin_env = HashMap::new();
    plugin_env.insert(
        "OAB_PLUGIN_BOT_TOKEN".to_string(),
        "plugin-scoped".to_string(),
    );

    let mut host = SpikePluginHost::spawn(spike_bin(), &["--emit-duplicate"], &plugin_env)
        .await
        .unwrap();
    let manifest = host.handshake().await.unwrap();
    let env_check = manifest.env_check.as_ref().expect("env_check present");
    assert_eq!(env_check["host_secret_leaked"], false);
    assert_eq!(env_check["plugin_token_present"], true);

    let first = host.handle_next_event(&mut inbox, &[]).await.unwrap();
    assert!(matches!(first, IngressOutcome::Appended(_)));

    let second = host.handle_next_event(&mut inbox, &[]).await.unwrap();
    assert_eq!(second, IngressOutcome::Duplicate);

    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn spike_inbox_cap_rejects_ack_and_preserves_backpressure() {
    let dir = tempfile::tempdir().unwrap();
    let mut inbox = InboxWriter::open_with_limits(
        dir.path(),
        InboxLimits {
            max_content_bytes: 1024,
            max_inbox_bytes: 1,
            max_inbox_events: 1,
        },
    )
    .unwrap();

    let mut host = SpikePluginHost::spawn(spike_bin(), &[], &HashMap::new())
        .await
        .unwrap();
    let _ = host.handshake().await.unwrap();

    let outcome = host.handle_next_event(&mut inbox, &[]).await.unwrap();
    assert_eq!(outcome, IngressOutcome::DroppedCap);

    let shutdown_res = host.shutdown().await.unwrap().unwrap();
    assert_eq!(shutdown_res["last_event_response"]["error"]["code"], -32001);
}

#[tokio::test]
async fn spike_inbox_io_error_returns_protocol_error_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut inbox = InboxWriter::open(dir.path()).unwrap();

    // Inject an append I/O failure by replacing inbox.jsonl with a directory.
    let inbox_path = dir.path().join(INBOX_FILE);
    let _ = std::fs::remove_file(&inbox_path);
    std::fs::create_dir(&inbox_path).unwrap();

    let mut host = SpikePluginHost::spawn(spike_bin(), &[], &HashMap::new())
        .await
        .unwrap();
    let _ = host.handshake().await.unwrap();

    let outcome = host.handle_next_event(&mut inbox, &[]).await.unwrap();
    assert!(matches!(outcome, IngressOutcome::IoError(_)));

    let shutdown_res = host.shutdown().await.unwrap().unwrap();
    assert_eq!(shutdown_res["last_event_response"]["error"]["code"], -32003);
}

#[tokio::test]
async fn spike_poison_line_is_isolated_without_panicking_host() {
    let dir = tempfile::tempdir().unwrap();
    let mut inbox = InboxWriter::open(dir.path()).unwrap();

    let mut host = SpikePluginHost::spawn(spike_bin(), &["--emit-poison"], &HashMap::new())
        .await
        .unwrap();
    let _ = host.handshake().await.unwrap();

    let err = host.handle_next_event(&mut inbox, &[]).await.unwrap_err();
    assert!(err.to_string().contains("malformed JSON-RPC line"));

    host.shutdown().await.unwrap();
}
