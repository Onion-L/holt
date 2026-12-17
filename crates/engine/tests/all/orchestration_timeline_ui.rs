//! Main-chat timeline UI transport (dynamic-orchestration task 32, §3.4):
//! `WatchChatTasks` carries metadata-only timeline rows (busy-time Q&A and
//! task reports), `GetTaskReport` reads each body by stable id under its
//! root, hidden independent discussions never enter the root index, and a
//! cross-root id is refused.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, ScriptedProvider, ScriptedReply, create_root_task};
use holt_rpc::orchestration::{TimelineRecordKind, TimelineRecordStatus};
use holt_rpc::{RpcService as _, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ROOT: &str = "chat-1";
const OTHER: &str = "chat-2";
const WAIT: Duration = Duration::from_secs(30);
const SLOW: &str = "主任务慢慢来。";
const QUESTION: &str = "现在做到哪了？";
const ANSWER: &str = "BUSY-ANSWER-main-is-still-running";
const SIDE_ASK: &str = "PRIVATE-DISCUSSION-secret-ask";
const SIDE_REPLY: &str = "PRIVATE-DISCUSSION-secret-reply";

fn run_request(prompt: &str, cwd: &str) -> Value {
    json!({
        "prompt": prompt,
        "provider": "openai",
        "model": "openai/gpt-5.4",
        "reasoning": null,
        "modelOptions": { "temperature": "0.2" },
        "cwd": cwd,
        "sandbox": "workspace-write",
    })
}

async fn boot(
    fixture: &Fixture,
    provider: &ScriptedProvider,
    chat_id: &str,
) -> holt_engine::LocalEngine {
    let engine = fixture.engine(provider);
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    common::pin_test_model(&engine, true).await;
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat",
                "chatId": chat_id,
                "cwd": fixture.cwd(),
                "config": {
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                },
            }),
        )
        .await
        .unwrap();
    engine
}

async fn wait_timeline(
    fixture: &Fixture,
    root: &str,
    record_id: &str,
    ready: impl Fn(&holt_rpc::orchestration::TimelineRecord) -> bool,
) -> holt_rpc::orchestration::TimelineRecord {
    let deadline = Instant::now() + WAIT;
    loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), root)
                .unwrap();
        if let Some(record) = collection.timeline_record(record_id).unwrap()
            && ready(&record)
        {
            return record;
        }
        assert!(
            Instant::now() < deadline,
            "timeline record {record_id} never settled"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// AC-07/AC-12: pending and completed timeline bodies stay out of list
/// frames, `GetTaskReport` reads the body by id with the original request,
/// a cross-root read is refused, and an independent discussion never enters
/// the root's timeline index.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_timeline_ui_reads_bodies_by_id_and_hides_private_discussion() {
    let fixture = Fixture::new();
    let main_gate = Arc::new(Notify::new());
    let reply_gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            SLOW,
            vec![ScriptedReply::gated(main_gate.clone(), "main finally done")],
        )
        .with_chat_script(
            QUESTION,
            vec![ScriptedReply::gated(reply_gate.clone(), ANSWER)],
        )
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = boot(&fixture, &provider, ROOT).await;
    // A second root exists so the cross-root read is refused by record
    // ownership, not by an unknown chat.
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat",
                "chatId": OTHER,
                "cwd": fixture.cwd(),
                "config": {
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                },
            }),
        )
        .await
        .unwrap();

    // Hold a main Turn open so the ordinary send routes to the busy reply.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), SLOW).await;
    common::wait_for_requests(&provider, 1).await;
    common::wait_for_chat_status(&engine, ROOT, "working").await;

    let reply = common::call_value(
        &engine,
        methods::SEND_CHAT_MESSAGE,
        json!({
            "chatId": ROOT,
            "requestId": "req-busy",
            "request": run_request(QUESTION, &fixture.cwd()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(reply["destination"], "busyReply", "{reply}");
    assert_eq!(reply["messageId"], "req-busy", "{reply}");
    let record_id = reply["recordId"].as_str().expect("record id").to_string();
    common::wait_for_requests(&provider, 2).await;

    // While the busy reply is still pending, the watch frame carries only
    // metadata — never the prompt or answer.
    let mut watch = common::watch_tasks(&engine, ROOT).await;
    let pending_frame = common::next_frame(&mut watch).await;
    assert_eq!(
        pending_frame["timeline"].as_array().map(Vec::len),
        Some(1),
        "{pending_frame}"
    );
    let entry = &pending_frame["timeline"][0];
    assert_eq!(entry["id"], record_id.as_str());
    assert_eq!(entry["kind"], "busyReply");
    assert_eq!(entry["status"], "pending");
    assert_eq!(entry["requestId"], "req-busy");
    let pending_text = pending_frame.to_string();
    assert!(
        !pending_text.contains(QUESTION),
        "prompt leaked: {pending_text}"
    );
    assert!(
        !pending_text.contains(ANSWER),
        "answer leaked: {pending_text}"
    );

    let pending_body = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "recordId": record_id }),
    )
    .await
    .unwrap();
    assert_eq!(pending_body["record"]["prompt"], QUESTION, "{pending_body}");
    assert_eq!(
        pending_body["record"]["request"]["modelOptions"]["temperature"], "0.2",
        "the original request rides the record for identity-preserving retry: {pending_body}"
    );
    assert!(pending_body.get("reportId").is_none(), "{pending_body}");

    reply_gate.notify_one();
    let completed = wait_timeline(&fixture, ROOT, &record_id, |record| {
        record.status == TimelineRecordStatus::Completed
    })
    .await;
    assert_eq!(completed.answer.as_deref(), Some(ANSWER));

    // Reconnect: one stable index row, still without its body.
    drop(watch);
    let mut reopened = common::watch_tasks(&engine, ROOT).await;
    let frame = common::next_frame(&mut reopened).await;
    let timeline = frame["timeline"].as_array().expect("timeline index");
    assert_eq!(timeline.len(), 1, "{frame}");
    assert_eq!(timeline[0]["id"], record_id.as_str());
    assert_eq!(timeline[0]["status"], "completed");
    assert!(
        !frame.to_string().contains(ANSWER),
        "body leaked into frame: {frame}"
    );

    let body = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "recordId": record_id }),
    )
    .await
    .unwrap();
    assert_eq!(body["record"]["kind"], "busyReply");
    assert_eq!(body["record"]["answer"], ANSWER);
    assert_eq!(body["record"]["prompt"], QUESTION);
    assert_eq!(body["record"]["seq"], 1);

    // Cross-root: the same record id is unreadable from another root, and
    // that root's own timeline index is empty.
    let cross = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": OTHER, "recordId": record_id }),
    )
    .await;
    assert!(cross.is_err(), "a root read another root's timeline record");
    let mut other_watch = common::watch_tasks(&engine, OTHER).await;
    let other_frame = common::next_frame(&mut other_watch).await;
    assert_eq!(
        other_frame["timeline"].as_array().map(Vec::len),
        Some(0),
        "{other_frame}"
    );

    // Independent discussion material never enters the root timeline index
    // or the list frame; its own task document keeps the private text.
    let side = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    let side_id = side["taskId"].as_str().unwrap().to_owned();
    common::wait_task(fixture.data_dir.path(), ROOT, &side_id, |task| {
        task.phase == holt_proto::TaskPhase::Idle
    })
    .await;
    let mut after_side = common::watch_tasks(&engine, ROOT).await;
    let side_frame = common::next_frame(&mut after_side).await;
    assert_eq!(
        side_frame["timeline"].as_array().map(Vec::len),
        Some(1),
        "{side_frame}"
    );
    let frame_text = side_frame.to_string();
    assert!(
        !frame_text.contains(SIDE_ASK),
        "private ask leaked: {frame_text}"
    );
    assert!(
        !frame_text.contains(SIDE_REPLY),
        "private reply leaked: {frame_text}"
    );

    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    assert_eq!(collection.timeline_index().len(), 1);
    assert_eq!(
        collection.timeline_index()[0].kind,
        TimelineRecordKind::BusyReply
    );

    main_gate.notify_one();
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
}
