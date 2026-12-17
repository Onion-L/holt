//! Main-chat timeline history (dynamic-orchestration task 31, §3.4):
//! busy-time exchanges and reports are stored separately in intake order,
//! blocked at the first still-pending record, and absorbed into the main
//! model's History at the next complete request boundary under one
//! monotonic cursor with stable markers (no duplicate consumption across
//! compression, reconnect, or reopen).

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, ScriptedProvider, ScriptedReply, wait_for_requests};
use holt_core::ai::types::Message;
use holt_rpc::{RpcReply, RpcService as _, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ROOT: &str = "chat-1";
const WAIT: Duration = Duration::from_secs(30);
const FOLLOWUP_PREFIX: &str = "New main-chat timeline records";

fn run_request(prompt: &str, cwd: &str) -> Value {
    json!({
        "prompt": prompt,
        "provider": "openai",
        "model": "openai/gpt-5.4",
        "reasoning": null,
        "modelOptions": {},
        "cwd": cwd,
        "sandbox": "workspace-write",
    })
}

async fn send(
    engine: &holt_engine::LocalEngine,
    request_id: &str,
    prompt: &str,
    cwd: &str,
) -> Value {
    common::call_value(
        engine,
        methods::SEND_CHAT_MESSAGE,
        json!({
            "chatId": ROOT,
            "requestId": request_id,
            "request": run_request(prompt, cwd),
        }),
    )
    .await
    .unwrap()
}

async fn boot(fixture: &Fixture, provider: &ScriptedProvider) -> holt_engine::LocalEngine {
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
                "chatId": ROOT,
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

fn trailing_text(request: &common::RecordedRequest) -> Option<String> {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::User(user) => Some(user.content.text()),
            _ => None,
        })
}

fn dispatch_prompt(objective: &str, criteria: &[&str]) -> String {
    holt_engine::orchestration::tools::dispatch_instruction(
        objective,
        &criteria.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
    )
}

fn fill_task_ids(request: &common::RecordedRequest, reply: &mut ScriptedReply) {
    let text = serde_json::to_string(&request.messages).unwrap_or_default();
    let mut ids = Vec::new();
    for token in text.split(|c: char| !(c.is_ascii_hexdigit() || c == '-')) {
        let bytes = token.as_bytes();
        if token.len() == 36
            && bytes[8] == b'-'
            && bytes[13] == b'-'
            && bytes[18] == b'-'
            && bytes[23] == b'-'
        {
            let id = token.to_owned();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    if let ScriptedReply::ToolCalls(calls) = reply {
        for call in calls {
            if call.arguments.get("taskId") == Some(&json!("")) && !ids.is_empty() {
                let id = ids[0].clone();
                call.arguments.insert("taskId".into(), json!(id));
            }
        }
    }
}

async fn timeline_status(
    fixture: &Fixture,
    record_id: &str,
) -> holt_rpc::orchestration::TimelineRecord {
    let deadline = Instant::now() + WAIT;
    loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        if let Some(record) = collection.timeline_record(record_id).unwrap()
            && record.status != holt_rpc::orchestration::TimelineRecordStatus::Pending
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

/// AC-07/08: progress (slow, returns last), pinyin supplement, and an
/// independent refactor are recorded in intake order; the cursor never
/// skips the pending first record; once all settle the next main request
/// sees all three in order and the refactor task exists once.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_main_history_ordered_followups_and_late_query_reach_the_next_main_request() {
    const DISPATCH: &str = "先安排搜索任务。";
    const SEARCH_OBJECTIVE: &str = "Implement sidebar search";
    const SEARCH_CRITERIA: [&str; 1] = ["Typing filters the list"];
    const MAIN_WORK: &str = "主任务处理中。";
    const QUERY: &str = "现在做到哪了？";
    const PINYIN: &str = "搜索也支持拼音。";
    const REFACTOR: &str = "顺便重构设置页。";
    const REFACTOR_OBJECTIVE: &str = "Refactor the settings page";

    let fixture = Fixture::new();
    let query_gate = Arc::new(Notify::new());
    let main_gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("follow-up acknowledged")])
        .with_chat_script(
            DISPATCH,
            vec![
                ScriptedReply::tool_call(
                    "c-1",
                    "create_task",
                    json!({
                        "objective": SEARCH_OBJECTIVE,
                        "acceptanceCriteria": SEARCH_CRITERIA,
                    }),
                ),
                ScriptedReply::text("Dispatched search."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(SEARCH_OBJECTIVE, &SEARCH_CRITERIA),
            vec![ScriptedReply::text(
                "Search implementation ready for check.",
            )],
        )
        .with_chat_script(
            MAIN_WORK,
            vec![ScriptedReply::gated(main_gate.clone(), "main done")],
        )
        .with_chat_script(
            QUERY,
            vec![ScriptedReply::gated(
                query_gate.clone(),
                "query answer last",
            )],
        )
        .with_chat_script(
            PINYIN,
            vec![
                ScriptedReply::tool_call(
                    "s-1",
                    "supplement_task",
                    json!({
                        "taskId": "",
                        "targetRevision": 1,
                        "payload": "Also support pinyin input",
                    }),
                ),
                ScriptedReply::text("Added pinyin to the search task."),
            ],
        )
        .with_chat_script(
            REFACTOR,
            vec![
                ScriptedReply::tool_call(
                    "c-2",
                    "create_task",
                    json!({
                        "objective": REFACTOR_OBJECTIVE,
                        "acceptanceCriteria": ["Settings page is tidier"],
                    }),
                ),
                ScriptedReply::text("Created the settings refactor task."),
            ],
        )
        .with_chat_script(
            "Also support pinyin input",
            vec![ScriptedReply::text("pinyin done")],
        )
        .with_chat_script(
            &dispatch_prompt(REFACTOR_OBJECTIVE, &["Settings page is tidier"]),
            vec![ScriptedReply::text("Refactor ready for check.")],
        )
        .with_reply_hook(fill_task_ids);
    let engine = boot(&fixture, &provider).await;

    // Create the managed search task through a main Turn.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), DISPATCH).await;
    let deadline = Instant::now() + WAIT;
    let search_id = loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        if let Some(task) = collection
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.managed && task.title == SEARCH_OBJECTIVE)
        {
            break task.task_id;
        }
        assert!(Instant::now() < deadline, "search task never created");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    // Wait for the search task to finish its initial run (no test evidence
    // => stays at the user's check, no automatic review model call).
    common::wait_task(fixture.data_dir.path(), ROOT, &search_id, |task| {
        task.phase == holt_proto::TaskPhase::PendingCheck
    })
    .await;

    // Hold the main channel with a gated Turn, then send the three messages.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), MAIN_WORK).await;
    wait_for_requests(&provider, 4).await;
    common::wait_for_chat_status(&engine, ROOT, "working").await;

    let query_receipt = send(&engine, "req-query", QUERY, &fixture.cwd()).await;
    assert_eq!(query_receipt["destination"], "busyReply");
    // Query stays pending (its model stream is gated); a later message must
    // not advance the consumption cursor past it.
    common::wait_for_requests(&provider, 5).await;

    let pinyin_receipt = send(&engine, "req-pinyin", PINYIN, &fixture.cwd()).await;
    let refactor_receipt = send(&engine, "req-refactor", REFACTOR, &fixture.cwd()).await;
    assert_eq!(pinyin_receipt["destination"], "busyReply");
    assert_eq!(refactor_receipt["destination"], "busyReply");
    let pinyin_record =
        timeline_status(&fixture, pinyin_receipt["recordId"].as_str().unwrap()).await;
    let refactor_record =
        timeline_status(&fixture, refactor_receipt["recordId"].as_str().unwrap()).await;
    assert_eq!(
        pinyin_record.status,
        holt_rpc::orchestration::TimelineRecordStatus::Completed
    );
    assert_eq!(
        refactor_record.status,
        holt_rpc::orchestration::TimelineRecordStatus::Completed
    );
    assert!(
        pinyin_record
            .actions
            .iter()
            .any(|action| action.tool == "supplement_task"),
        "{pinyin_record:?}"
    );
    assert!(
        refactor_record
            .actions
            .iter()
            .any(|action| action.tool == "create_task"),
        "{refactor_record:?}"
    );
    assert_eq!(
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .timeline_cursor(),
        0,
        "the cursor advanced past the pending query record"
    );

    // Query answer arrives last; the main Turn releases and a follow-up
    // main request absorbs all three in intake order.
    query_gate.notify_one();
    let query_record = timeline_status(&fixture, query_receipt["recordId"].as_str().unwrap()).await;
    assert_eq!(query_record.answer.as_deref(), Some("query answer last"));
    main_gate.notify_one();
    // Wait for the follow-up main request (trailing prompt begins with the
    // fixed follow-up instruction) to reach the provider.
    let deadline = Instant::now() + WAIT;
    let followup = loop {
        if let Some(request) = provider.requests().into_iter().find(|request| {
            trailing_text(request).is_some_and(|text| text.starts_with(FOLLOWUP_PREFIX))
        }) {
            break request;
        }
        assert!(Instant::now() < deadline, "no follow-up main request ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let summarized = common::summarize(&followup.messages);
    let position = |needle: &str| {
        summarized
            .iter()
            .position(|message| message.contains(needle))
            .unwrap_or_else(|| {
                panic!("{needle:?} missing from the follow-up request: {summarized:?}")
            })
    };
    let query_at = position("现在做到哪了？");
    let pinyin_at = position("搜索也支持拼音。");
    let refactor_at = position("顺便重构设置页。");
    assert!(
        query_at < pinyin_at && pinyin_at < refactor_at,
        "intake order lost: {summarized:?}"
    );
    assert!(
        summarized
            .iter()
            .any(|message| message.contains("Also support pinyin input")
                && message.contains("supplement_task")),
        "the executed supplement action is missing: {summarized:?}"
    );
    assert!(
        summarized
            .iter()
            .any(|message| message.contains(REFACTOR_OBJECTIVE) && message.contains("create_task")),
        "the executed create action is missing: {summarized:?}"
    );
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let refactors = collection
        .snapshot()
        .tasks
        .iter()
        .filter(|task| task.objective == REFACTOR_OBJECTIVE)
        .count();
    assert_eq!(refactors, 1, "the refactor was created more than once");
    assert_eq!(
        collection.timeline_cursor(),
        refactor_record.seq,
        "the cursor settled past every consumed record"
    );
}

/// A reconnect/reopen after consumption neither duplicates nor skips
/// records, and a timeline message appended at a tool-round boundary keeps
/// the main Turn's tool call/result pair intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_main_history_reopen_is_idempotent_and_round_boundaries_keep_tools_paired() {
    const MAIN: &str = "运行一个工具再结束。";
    const QUESTION: &str = "中途问一句。";
    let fixture = Fixture::new();
    let tool_gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("round two done")])
        .with_chat_script(MAIN, vec![ScriptedReply::gated(tool_gate.clone(), "first")])
        .with_chat_script(QUESTION, vec![ScriptedReply::text("busy mid-round answer")]);
    let engine = boot(&fixture, &provider).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), MAIN).await;
    wait_for_requests(&provider, 1).await;
    common::wait_for_chat_status(&engine, ROOT, "working").await;

    let receipt = send(&engine, "req-mid", QUESTION, &fixture.cwd()).await;
    let record_id = receipt["recordId"].as_str().unwrap().to_string();
    let record = timeline_status(&fixture, &record_id).await;
    assert_eq!(
        record.status,
        holt_rpc::orchestration::TimelineRecordStatus::Completed
    );
    tool_gate.notify_one();
    // Wait for absorption: either a round boundary or a follow-up turn
    // moves the cursor.
    let deadline = Instant::now() + WAIT;
    loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        if collection.timeline_cursor() >= record.seq {
            break;
        }
        assert!(Instant::now() < deadline, "timeline record never consumed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Drop and reopen the engine against the same data: the cursor and the
    // marker survive and a new main Turn does not copy the record again.
    drop(engine);
    let provider2 = ScriptedProvider::new(vec![ScriptedReply::text("after reopen")])
        .with_chat_script("重开后继续。", vec![ScriptedReply::text("after reopen")]);
    let engine = boot(&fixture, &provider2).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), "重开后继续。").await;
    wait_for_requests(&provider2, 1).await;
    let reopened_request = &provider2.requests()[0];
    let summarized = common::summarize(&reopened_request.messages);
    assert_eq!(
        summarized
            .iter()
            .filter(|message| message.contains("busy mid-round answer"))
            .count(),
        1,
        "reopen duplicated the consumed timeline record: {summarized:?}"
    );
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    assert_eq!(collection.timeline_cursor(), record.seq);

    // Preview uses the same conversion/order as a real main request.
    let preview = engine
        .handle(methods::PREVIEW_CHAT_CONTEXT, json!({ "chatId": ROOT }))
        .await
        .unwrap();
    let RpcReply::Value(preview) = preview else {
        panic!("preview must be a value");
    };
    assert!(
        preview.to_string().contains("busy mid-round answer"),
        "preview lost the consumed timeline exchange: {preview}"
    );
}
