//! Exercise the real dispatcher target, pool, strict setters and stream reader.
//! Only the envelope fixture captures its synthetic prompt in a temporary directory.
use super::*;
use crate::acp::SessionPool;
use crate::config::AgentConfig;
use serde_json::{json, Value};
use std::path::Path;

fn report(model: &str, effort: &str) -> Value {
    let (id, alternate) = if model == "base" {
        ("old-level", "medium")
    } else {
        ("new-level", "high")
    };
    json!({"configOptions":[
        {"id":"model","category":"model","name":"Model","type":"select","currentValue":model,"options":[{"name":"base","value":"base"},{"name":"next","value":"next"}]},
        {"id":id,"category":"thought_level","name":"Level","type":"select","currentValue":effort,"options":[{"name":"low","value":"low"},{"name":alternate,"value":alternate}]}
    ]})
}

fn router(dir: &Path, fault: &str) -> AdapterRouter {
    let mut baseline = report("base", "medium");
    baseline["sessionId"] = json!("mock");
    if fault == "missing" {
        baseline["configOptions"] = json!([]);
    }
    let script = format!(
        r#"
fault='{fault}'
id=2
while IFS= read -r line; do
 case "$line" in
 *'"method":"initialize"'*) echo '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'; continue;;
 *'"method":"session/new"'*) echo '{{"jsonrpc":"2.0","id":2,"result":{baseline}}}'; continue;;
 *'"method":"session/cancel"'*) continue;;
 *'"method":"session/prompt"'*) op=prompt; result='{{"stopReason":"end_turn"}}';;
 *'"method":"session/set_config_option"'*'"sessionId":"mock"'*)
   case "$line" in
    *'"configId":"model"'*'"value":"next"'*) op=apply; result='{next}';;
    *'"configId":"new-level"'*'"value":"high"'*) op=effort; result='{high}';;
    *'"configId":"model"'*'"value":"base"'*) op=restore; result='{reset}';;
    *'"configId":"old-level"'*'"value":"medium"'*) op=baseline; result='{baseline}';;
    *) op=unexpected; result='{{}}';;
   esac
   if [ "$fault" = envelope ]; then
     printf '%s\n' "$line" >> synthetic-setters.jsonl
   fi;;
 *) op=unexpected; result='{{}}';;
 esac
 if [ "$fault:$op" = "envelope:prompt" ]; then
   printf '%s' "$line" > synthetic-request.json
 fi
 echo "$op" >> operations
 id=$((id + 1))
 case "$fault:$op" in
 no_report:baseline) result='{{}}';;
 mismatch:effort) result='{next}';;
 drift:effort) result='{baseline}';;
 failed_restore:restore) result='{next}';;
 error:prompt) echo '{{"jsonrpc":"2.0","id":6,"error":{{"code":-32000,"message":"failed"}}}}'; continue;;
 cancelled:prompt) result='{{"stopReason":"cancelled"}}';;
 lost:prompt) exit 1;;
 timeout:prompt) continue;;
 workflow:prompt)
   echo '{{"jsonrpc":"2.0","method":"_kiro/workflow/run_start","params":{{"workflowId":"wf","parentSessionId":"mock"}}}}'
   printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
   sleep 0.05
   echo '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"mock","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"late"}}}}}}}}'
   echo '{{"jsonrpc":"2.0","method":"_kiro/workflow/run_complete","params":{{"workflowId":"wf","status":"completed"}}}}'
   continue;;
 esac
 printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done
"#,
        next = report("next", "low"),
        high = report("next", "high"),
        reset = report("base", "low")
    );
    let cfg = AgentConfig {
        command: "sh".into(),
        args: vec!["-c".into(), script],
        working_dir: dir.display().to_string(),
        env: HashMap::new(),
        inherit_env: vec![],
        command_explicit: true,
        session_new_meta: (fault == "workflow")
            .then(|| json!({"kiro":{"settings":{"workflows":{"enabled":true}}}})),
    };
    let pool = SessionPool::new_in(cfg, 1, 60, HashMap::new(), dir.to_owned());
    AdapterRouter::new(
        Arc::new(pool),
        ReactionsConfig::default(),
        crate::markdown::TableMode::Off,
        1,
        1,
        HashMap::new(),
        dir.to_owned(),
    )
}

async fn turn(router: &AdapterRouter, model: &str, effort: &str) -> Result<()> {
    let mut msg = make_msg("test", 1);
    msg.task_options = Some(crate::directives::TaskOptions {
        model: Some(model.into()),
        effort: Some(effort.into()),
    });
    let adapter: Arc<dyn ChatAdapter> = Arc::new(MockChatAdapter);
    router
        .dispatch_task("mock:T", &make_channel("T"), &adapter, msg)
        .await
}

fn marker(dir: &Path) -> std::path::PathBuf {
    dir.join(format!("task-{}.pending", crate::acp::task::tag("mock:T")))
}

fn operations(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("operations"))
        .unwrap_or_default()
        .lines()
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn strict_preflight_never_prompts_with_an_unverified_baseline() {
    for fault in ["missing", "unsupported", "no_report", "synthetic"] {
        let dir = tempfile::tempdir().unwrap();
        let r = router(dir.path(), fault);
        if fault == "synthetic" {
            r.pool().get_or_create("mock:T", None).await.unwrap();
            r.pool()
                .with_connection("mock:T", |c| {
                    Box::pin(async move {
                        c.reported_config = false;
                        Ok(())
                    })
                })
                .await
                .unwrap();
        }
        let model = if fault == "unsupported" {
            "unknown"
        } else {
            "next"
        };
        assert!(turn(&r, model, "high").await.is_err());
        assert_eq!(
            operations(dir.path()),
            if fault == "no_report" { "baseline" } else { "" },
            "{fault}"
        );
    }
}

#[tokio::test]
async fn refreshed_effort_and_partial_failure_restore_without_prompt() {
    for fault in ["unsupported_effort", "mismatch", "drift"] {
        let dir = tempfile::tempdir().unwrap();
        let r = router(dir.path(), fault);
        let invalid = fault == "unsupported_effort";
        assert!(turn(&r, "next", if invalid { "medium" } else { "high" })
            .await
            .is_err());
        assert_eq!(
            operations(dir.path()),
            if invalid {
                "baseline apply restore baseline"
            } else {
                "baseline apply effort restore baseline"
            },
            "{fault}"
        );
        assert_eq!(
            r.pool().get_config_options("mock:T").await[1].current_value,
            "medium"
        );
    }
}

#[tokio::test]
async fn one_prompt_then_verified_restore_even_on_terminal_error_or_cancel() {
    for fault in ["success", "error", "cancelled"] {
        let dir = tempfile::tempdir().unwrap();
        let r = router(dir.path(), fault);
        let result = turn(&r, "next", "high").await;
        assert_eq!(result.is_ok(), fault == "success", "{fault}: {result:?}");
        assert_eq!(
            operations(dir.path()),
            "baseline apply effort prompt restore baseline"
        );
        assert!(!marker(dir.path()).try_exists().unwrap(), "{fault}");
        let options = r.pool().get_config_options("mock:T").await;
        assert_eq!(options[0].current_value, "base");
        assert_eq!(options[1].current_value, "medium");
    }
}

#[tokio::test]
async fn uncertain_or_failed_restore_blocks_queued_and_restarted_sessions() {
    for fault in ["lost", "timeout", "failed_restore"] {
        let dir = tempfile::tempdir().unwrap();
        let r = router(dir.path(), fault);
        let error = turn(&r, "next", "high").await.unwrap_err();
        let fence = error
            .downcast_ref::<crate::acp::task::FenceError>()
            .unwrap();
        let path = marker(dir.path());
        assert_eq!(path.file_name().unwrap(), fence.marker.as_str());
        if fault == "failed_restore" {
            assert_eq!(fence.reason, "restore_failed");
        }
        let record = std::fs::read_to_string(&path).unwrap();
        let (id, time) = record.trim().split_once(" created_at=").unwrap();
        assert_eq!(
            id,
            format!("correlation={}", crate::acp::task::tag("m-test"))
        );
        chrono::DateTime::parse_from_rfc3339(time).unwrap();
        let before = operations(dir.path());
        assert_eq!(before.matches("prompt").count(), 1);
        assert!(r
            .pool()
            .with_connection("mock:T", |_| Box::pin(async { Ok(()) }))
            .await
            .is_err());
        assert!(r.pool().get_config_options("mock:T").await.is_empty());
        drop(r);
        let r = router(dir.path(), "success");
        let error = turn(&r, "next", "high").await.unwrap_err().to_string();
        assert!(error.contains("pending_recovery"));
        assert!(error.contains(&fence.marker));
        assert!(error.contains("reset or discarded"));
        assert_eq!(operations(dir.path()), before);
    }
}

#[tokio::test]
async fn dropped_turn_fences_an_already_waiting_borrower() {
    let dir = tempfile::tempdir().unwrap();
    let r = router(dir.path(), "timeout");
    let mut active = Box::pin(turn(&r, "next", "high"));
    tokio::select! {
        result = &mut active => panic!("unexpected completion {result:?}"),
        _ = async {
            while !operations(dir.path()).contains("prompt") {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        } => {}
    }
    let pool = r.pool();
    let mut waiter = Box::pin(pool.with_connection("mock:T", |_| Box::pin(async { Ok(()) })));
    assert!(futures_util::poll!(&mut waiter).is_pending());
    let mut usage = Box::pin(pool.get_usage("mock:T"));
    assert!(futures_util::poll!(&mut usage).is_pending());
    drop(active);
    assert!(waiter.await.is_err());
    let error = usage.await.err().expect("usage must be fenced");
    assert_eq!(
        error
            .downcast_ref::<crate::acp::task::FenceError>()
            .unwrap()
            .reason,
        "pending_recovery"
    );
}

#[tokio::test]
async fn workflows_reject_scoped_turn_before_any_setter_or_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let r = router(dir.path(), "workflow");
    let error = turn(&r, "next", "high").await.unwrap_err();
    assert!(error.to_string().contains("Kiro workflows enabled"));
    assert_eq!(operations(dir.path()), "");
    assert!(!marker(dir.path()).try_exists().unwrap());

    // Only the next, ordinary borrower starts a workflow. Its first request
    // follows initialize and session/new and receives its own late frames.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        r.pool().with_turn("mock:T", None, |conn, _| {
            Box::pin(async move {
                let (mut rx, id) = conn
                    .session_prompt(vec![ContentBlock::Text {
                        text: "ordinary".into(),
                    }])
                    .await?;
                assert_eq!(id, 3);
                assert_eq!(
                    rx.recv().await.unwrap().method.as_deref(),
                    Some("_kiro/workflow/run_start")
                );
                let reply = rx.recv().await.unwrap();
                assert_eq!(reply.id.as_ref().and_then(|i| i.as_u64()), Some(id));
                assert_eq!(reply.result.unwrap()["stopReason"], "end_turn");
                let late = rx.recv().await.unwrap();
                assert_eq!(late.params.unwrap()["update"]["content"]["text"], "late");
                assert_eq!(
                    rx.recv().await.unwrap().method.as_deref(),
                    Some("_kiro/workflow/run_complete")
                );
                conn.prompt_done().await;
                Ok(())
            })
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(operations(dir.path()), "prompt");
}

#[tokio::test]
async fn stripped_task_reaches_acp_once_with_correlated_audit() {
    let dir = tempfile::tempdir().unwrap();
    let r = router(dir.path(), "envelope");
    let file = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(file.reopen().unwrap()))
        .finish();
    use tracing::instrument::WithSubscriber;

    let (body, options) = crate::directives::task_ingress(
        "[[scope:task]][[model:next]][[effort:high]] fixture-body [[model:literal]]".into(),
        true,
    )
    .unwrap();
    let mut msg = make_msg(&body, 1);
    msg.task_options = options;
    let correlation = crate::acp::task::tag(&msg.trigger_msg.message_id);
    let adapter: Arc<dyn ChatAdapter> = Arc::new(MockChatAdapter);
    r.dispatch_task("mock:T", &make_channel("T"), &adapter, msg)
        .with_subscriber(subscriber)
        .await
        .unwrap();
    assert_eq!(
        operations(dir.path()),
        "baseline apply effort prompt restore baseline"
    );
    let setters = std::fs::read_to_string(dir.path().join("synthetic-setters.jsonl")).unwrap();
    let expected_setters = [
        ("old-level", "medium"),
        ("model", "next"),
        ("new-level", "high"),
        ("model", "base"),
        ("old-level", "medium"),
    ];
    assert_eq!(setters.lines().count(), expected_setters.len());
    for (line, (key, value)) in setters.lines().zip(expected_setters) {
        let request: Value = serde_json::from_str(line).unwrap();
        assert_eq!(request["method"], "session/set_config_option");
        assert_eq!(request["params"]["sessionId"], "mock");
        assert_eq!(request["params"]["configId"], key);
        assert_eq!(request["params"]["value"], value);
    }
    let expected = json!([
        {"type":"text","text":format!("<sender_context>\n{}\n</sender_context>", make_msg("", 1).sender_json)},
        {"type":"text","text":"fixture-body [[model:literal]]"}
    ]);
    let request: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("synthetic-request.json")).unwrap())
            .unwrap();
    assert_eq!(request["params"]["prompt"], expected);
    let logs = std::fs::read_to_string(file.path()).unwrap();
    let events: Vec<_> = logs
        .lines()
        .filter(|l| l.contains("task transaction"))
        .collect();
    for stage in [
        "baseline_verified",
        "apply=\"verified\"",
        "execute=Stopped",
        "restore=\"verified\"",
    ] {
        assert!(
            events
                .iter()
                .any(|l| l.contains(stage) && l.contains(&correlation)),
            "missing {stage}"
        );
    }
    assert!(events.iter().any(|l| l.contains("execute=Stopped")
        && l.contains("delivered=true")
        && l.contains(&correlation)));
    let model = crate::acp::task::tag("next");
    let effort = crate::acp::task::tag("high");
    assert!(events.iter().any(|l| l.contains("apply=\"verified\"")
        && l.contains(&format!("model={model}"))
        && l.contains(&format!("effort={effort}"))));
    for raw in ["fixture-body", "[[model:", "next", "high"] {
        assert!(events.iter().all(|l| !l.contains(raw)));
    }
}
