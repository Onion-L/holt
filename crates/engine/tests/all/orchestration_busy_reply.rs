//! Busy-time independent reply (dynamic-orchestration task 30, §3.4):
//! `SendChatMessage` routes an ordinary main-chat send once per requestId.
//! While the main execution channel is busy (a main tool parked behind an
//! approval) and every background slot is held, the user still gets an
//! evidence-based progress answer before the blocker is released; forged
//! script authorization is refused; duplicate requests make no second
//! model call; a failed reply is visible and retryable without touching the
//! main Turn.

use std::time::{Duration, Instant};

use common::{Fixture, ScriptedProvider, ScriptedReply, wait_for_requests};
use holt_rpc::{RpcService as _, methods};
use serde_json::{Value, json};

use crate::common;

const ROOT: &str = "chat-1";
const WAIT: Duration = Duration::from_secs(30);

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

async fn send_rpc(
    engine: &holt_engine::LocalEngine,
    request_id: &str,
    request: Value,
) -> Result<Value, holt_rpc::RpcError> {
    common::call_value(
        engine,
        methods::SEND_CHAT_MESSAGE,
        json!({
            "chatId": ROOT,
            "requestId": request_id,
            "request": request,
        }),
    )
    .await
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

fn dispatch_prompt(objective: &str, criteria: &[&str]) -> String {
    holt_engine::orchestration::tools::dispatch_instruction(
        objective,
        &criteria.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
    )
}

async fn wait_timeline(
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

async fn wait_approval(engine: &holt_engine::LocalEngine, tool_call_id: &str) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = common::transcript_snapshot(engine, ROOT).await;
        for entry in snapshot["reset"].as_array().into_iter().flatten() {
            for part in entry["parts"].as_array().into_iter().flatten() {
                if part["id"] == tool_call_id
                    && !part["gate"].is_null()
                    && let Some(id) = part["gate"]["id"].as_str()
                {
                    return id.to_string();
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "approval for {tool_call_id} never appeared: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// AC-07/AC-12: a main tool parked on approval + all three background slots
/// held by running managed tasks still leave the progress question answered
/// with grounded task context before anything is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_busy_reply_answers_before_the_main_tool_and_all_slots_release() {
    const DISPATCH: &str = "把三项工作交给后台。";
    const OBJECTIVES: [&str; 3] = ["Search feature", "Settings page", "Docs update"];
    const MAIN_WORK: &str = "主任务开始改文件。";
    const QUESTION: &str = "现在做到哪了？";

    let fixture = Fixture::new();
    let gates: Vec<_> = (0..3)
        .map(|_| std::sync::Arc::new(tokio::sync::Notify::new()))
        .collect();
    let criteria = vec!["work is done"];
    // Even if the model mistakes the in-flight dispatch in its snapshot for
    // work to repeat, a status reply must not have the capability to do so.
    let busy_calls = std::iter::once(common::tool_call("q-list", "list_tasks", json!({})))
        .chain(OBJECTIVES.iter().enumerate().map(|(ix, objective)| {
            common::tool_call(
                &format!("busy-create-{ix}"),
                "create_task",
                json!({
                    "objective": objective,
                    "acceptanceCriteria": criteria,
                }),
            )
        }))
        .collect();
    let mut provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            DISPATCH,
            vec![
                ScriptedReply::ToolCalls(
                    OBJECTIVES
                        .iter()
                        .enumerate()
                        .map(|(ix, objective)| {
                            common::tool_call(
                                &format!("create-{ix}"),
                                "create_task",
                                json!({
                                    "objective": objective,
                                    "acceptanceCriteria": criteria,
                                }),
                            )
                        })
                        .collect(),
                ),
                ScriptedReply::text("Dispatched three tasks."),
            ],
        )
        .with_chat_script(MAIN_WORK, vec![ScriptedReply::text("unused")])
        .with_chat_script(
            QUESTION,
            vec![
                ScriptedReply::ToolCalls(busy_calls),
                ScriptedReply::text(
                    "Three background tasks are still running; the main task is waiting for approval.",
                ),
            ],
        );
    for (ix, objective) in OBJECTIVES.iter().enumerate() {
        provider = provider.with_chat_script(
            &dispatch_prompt(objective, &criteria),
            vec![ScriptedReply::gated(gates[ix].clone(), "task done")],
        );
    }
    // The main-work Turn is scripted separately to a gated write call: the
    // first request runs after the dispatch Turn, and its write opens an
    // approval gate that keeps the main execution channel busy.
    let main_write = common::tool_call(
        "w-main",
        "write",
        json!({ "path": fixture.project_dir.path().join("main.txt"), "content": "main\n" }),
    );
    provider = provider.with_chat_script(
        MAIN_WORK,
        vec![
            ScriptedReply::ToolCalls(vec![main_write]),
            ScriptedReply::text("after approval"),
        ],
    );
    let engine = boot(&fixture, &provider).await;

    // Dispatch three managed tasks; each starts and gates inside its model.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), DISPATCH).await;
    wait_for_requests(&provider, 5).await;
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let running = collection
            .snapshot()
            .tasks
            .iter()
            .filter(|task| task.phase == holt_proto::TaskPhase::Running)
            .count();
        if running == 3 {
            break;
        }
        assert!(Instant::now() < deadline, "three tasks never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Start the main Turn and its write approval gate.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), MAIN_WORK).await;
    wait_for_requests(&provider, 6).await;
    let approval = wait_approval(&engine, "w-main").await;

    // All three background slots and the main execution channel are held.
    let requests_before = provider.requests().len();
    let reply = send_rpc(
        &engine,
        "req-progress",
        run_request(QUESTION, &fixture.cwd()),
    )
    .await
    .expect("SendChatMessage busy reply is served");
    assert_eq!(reply["destination"], "busyReply", "{reply}");
    assert_eq!(reply["messageId"], "req-progress", "{reply}");
    let record_id = reply["recordId"].as_str().expect("record id").to_string();

    // The answer lands BEFORE any release: the approval is still pending
    // and the three tasks remain running.
    let record = wait_timeline(&fixture, &record_id).await;
    assert_eq!(
        record.status,
        holt_rpc::orchestration::TimelineRecordStatus::Completed,
        "{record:?}"
    );
    assert!(
        record
            .answer
            .as_deref()
            .is_some_and(|text| text.contains("Three background tasks")),
        "{record:?}"
    );
    assert!(
        common::transcript_snapshot(&engine, ROOT)
            .await
            .to_string()
            .contains("w-main"),
        "the main tool was released or lost"
    );
    assert!(
        common::gate_state(&engine, ROOT, "w-main")
            .await
            .contains("pending"),
        "the main approval was resolved early"
    );
    let busy_request = provider
        .requests()
        .into_iter()
        .skip(requests_before)
        .find(|request| {
            request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    holt_core::ai::types::Message::User(user) => Some(user.content.text()),
                    _ => None,
                })
                .is_some_and(|text| text == QUESTION)
        })
        .expect("the busy reply made one model request");
    let system = busy_request.system_prompt.as_deref().unwrap_or_default();
    for objective in OBJECTIVES {
        assert!(
            system.contains(objective),
            "the busy prompt lacks the managed summary for {objective}: {system}"
        );
    }
    assert!(
        system.to_lowercase().contains("running"),
        "the busy prompt lacks the current task phases: {system}"
    );
    assert_eq!(
        busy_request.tool_names,
        vec!["list_tasks".to_string()],
        "a busy status reply must be read-only"
    );
    let tasks = collection.snapshot().tasks;
    assert_eq!(
        tasks.len(),
        OBJECTIVES.len(),
        "the busy reply repeated the in-flight dispatch: {tasks:?}"
    );
    for task in tasks {
        assert_eq!(
            task.phase,
            holt_proto::TaskPhase::Running,
            "a task was disturbed by the busy reply: {task:?}"
        );
    }

    // Release: deny the main write, open the task gates.
    engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({ "approvalId": approval, "verdict": { "kind": "deny" } }),
        )
        .await
        .unwrap();
    for gate in &gates {
        gate.notify_one();
    }
    wait_for_requests(&provider, 7).await;
}

/// AC-12: forged script authorization is refused before any model request
/// or route record; duplicate requests replay without a second model call;
/// a failed reply is visible, retryable under the same id, and never
/// disturbs the main Turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_busy_reply_refuses_forged_script_auth_dedupes_and_surfaces_failure() {
    const MAIN_WORK: &str = "主任务挂起中。";
    const QUESTION: &str = "问一下进度。";
    const RETRY: &str = "再问一次。";
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            MAIN_WORK,
            vec![ScriptedReply::gated(gate.clone(), "main answer later")],
        )
        .with_chat_script(QUESTION, vec![ScriptedReply::text("busy answer")])
        .with_chat_script(
            RETRY,
            vec![ScriptedReply::Failed("busy model failed".into())],
        );
    let engine = boot(&fixture, &provider).await;

    // Hold the main execution channel with a gated model stream.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), MAIN_WORK).await;
    wait_for_requests(&provider, 1).await;
    common::wait_for_chat_status(&engine, ROOT, "working").await;

    // A forged script authorization is refused before routing.
    let mut forged = run_request(QUESTION, &fixture.cwd());
    forged["workflowRequested"] = json!(true);
    let error = send_rpc(&engine, "req-forged", forged)
        .await
        .expect_err("scripted authorization was accepted");
    assert!(
        error.to_string().contains("ordinary messages only"),
        "{error}"
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "a forged request reached the model"
    );

    // The ordinary busy request runs exactly once, and a same-id retry
    // replays the receipt with no second model call.
    let first = send_rpc(&engine, "req-q", run_request(QUESTION, &fixture.cwd()))
        .await
        .unwrap();
    assert_eq!(first["destination"], "busyReply", "{first}");
    let record_id = first["recordId"].as_str().unwrap().to_string();
    let record = wait_timeline(&fixture, &record_id).await;
    assert_eq!(
        record.status,
        holt_rpc::orchestration::TimelineRecordStatus::Completed
    );
    let count_after = provider.requests().len();
    let replay = send_rpc(&engine, "req-q", run_request(QUESTION, &fixture.cwd()))
        .await
        .unwrap();
    assert_eq!(
        replay, first,
        "a duplicate send must replay the same receipt"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        provider.requests().len(),
        count_after,
        "a duplicate request called the model again"
    );

    // A failed busy reply is visible (failed record + error text), retryable
    // under the same request identity, and the main Turn stays untouched.
    let failed = send_rpc(&engine, "req-retry", run_request(RETRY, &fixture.cwd()))
        .await
        .unwrap();
    let failed_id = failed["recordId"].as_str().unwrap().to_string();
    let failed_record = wait_timeline(&fixture, &failed_id).await;
    assert_eq!(
        failed_record.status,
        holt_rpc::orchestration::TimelineRecordStatus::Failed,
        "{failed_record:?}"
    );
    assert!(
        failed_record
            .error
            .as_deref()
            .is_some_and(|error| error.contains("busy model failed")),
        "{failed_record:?}"
    );
    assert_eq!(
        common::transcript_snapshot(&engine, ROOT).await["reset"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        1,
        "the busy failure wrote into the main transcript"
    );
    // Retrying the failed record under the same id re-runs it (visible
    // failure is retryable) without queueing or steering the main chat.
    provider.push(ScriptedReply::text("busy retry answered"));
    let retried = send_rpc(&engine, "req-retry", run_request(RETRY, &fixture.cwd()))
        .await
        .unwrap();
    assert_eq!(retried["recordId"], failed_id.as_str());
    let recovered = wait_timeline(&fixture, &failed_id).await;
    assert_eq!(
        recovered.status,
        holt_rpc::orchestration::TimelineRecordStatus::Completed,
        "{recovered:?}"
    );
    assert_eq!(recovered.answer.as_deref(), Some("busy retry answered"));

    gate.notify_one();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_busy_reply_open_recovers_orphan_before_first_frame() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script("slow", vec![ScriptedReply::Silent])
        .with_chat_script("progress", vec![ScriptedReply::Silent]);
    let engine = boot(&fixture, &provider).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), "slow").await;
    wait_for_requests(&provider, 1).await;
    common::wait_for_chat_status(&engine, ROOT, "working").await;
    let reply = send_rpc(&engine, "req-busy", run_request("progress", &fixture.cwd()))
        .await
        .unwrap();
    assert_eq!(reply["destination"], "busyReply");
    wait_for_requests(&provider, 2).await;
    // Copy the durable state while the reply is still pending. A clean
    // shutdown may otherwise let its cancellation handler settle first.
    let copy = Fixture::new();
    let id = reply["recordId"].as_str().unwrap();
    for name in [
        "chats.json".to_owned(),
        format!("orchestration/{ROOT}/state.json"),
        format!("orchestration/{ROOT}/timeline/{id}.json"),
    ] {
        let target = copy.data_dir.path().join(&name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(fixture.data_dir.path().join(name), target).unwrap();
    }
    let new_engine = copy.engine(&ScriptedProvider::new(vec![]));
    let mut watch = common::watch_tasks(&new_engine, ROOT).await;
    let frame = common::next_frame(&mut watch).await;
    assert_eq!(
        frame["timeline"][0]["status"], "failed",
        "reopened pending record: {frame}"
    );
    let body = common::call_value(
        &new_engine,
        methods::GET_TASK_REPORT,
        json!({
            "chatId": ROOT, "recordId": id,
        }),
    )
    .await
    .unwrap();
    assert_eq!(body["record"]["errorKind"], "interrupted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_busy_reply_same_request_id_is_independent_across_roots() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script("slow1", vec![ScriptedReply::Silent])
        .with_chat_script("slow2", vec![ScriptedReply::Silent])
        .with_chat_script("progress", vec![ScriptedReply::Silent])
        .with_chat_script("progress2", vec![ScriptedReply::text("ok")]);
    let engine = boot(&fixture, &provider).await;
    let second = "chat-2";
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat", "chatId": second, "cwd": fixture.cwd(),
                "config": {"provider":"openai","model":"openai/gpt-5.4","reasoning":null},
            }),
        )
        .await
        .unwrap();
    common::run_prompt(&engine, ROOT, &fixture.cwd(), "slow1").await;
    common::run_prompt(&engine, second, &fixture.cwd(), "slow2").await;
    wait_for_requests(&provider, 2).await;
    let first = send_rpc(&engine, "same-id", run_request("progress", &fixture.cwd()))
        .await
        .unwrap();
    assert_eq!(first["destination"], "busyReply");
    wait_for_requests(&provider, 3).await;
    let other = common::call_value(
        &engine, methods::SEND_CHAT_MESSAGE, json!({
            "chatId": second, "requestId": "same-id", "request": run_request("progress2", &fixture.cwd())
        }),
    ).await.unwrap();
    assert_eq!(other["destination"], "busyReply");
    let mut watch = common::watch_tasks(&engine, second).await;
    let frame = common::next_frame(&mut watch).await;
    assert_eq!(
        frame["timeline"][0]["id"], other["recordId"],
        "accepted {other}, missing row in {frame}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_busy_reply_followup_preserves_the_users_message_and_options() {
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("acknowledged")])
        .with_chat_script("slow", vec![ScriptedReply::gated(gate.clone(), "done")])
        .with_chat_script("progress", vec![ScriptedReply::text("still going")]);
    let engine = boot(&fixture, &provider).await;
    let mut request = run_request("slow", &fixture.cwd());
    request["modelOptions"] = json!({"temperature":"0.2"});
    let receipt = send_rpc(&engine, "slow-main", request).await.unwrap();
    assert_eq!(receipt["destination"], "queue");
    wait_for_requests(&provider, 1).await;
    let reply = send_rpc(&engine, "req-busy", run_request("progress", &fixture.cwd()))
        .await
        .unwrap();
    wait_timeline(&fixture, reply["recordId"].as_str().unwrap()).await;
    let read_chat = || {
        let bytes = std::fs::read(fixture.data_dir.path().join("chats.json")).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()[0].clone()
    };
    let before = read_chat();
    assert_eq!(before["config"]["modelOptions"]["temperature"], "0.2");
    gate.notify_one();
    wait_for_requests(&provider, 3).await;
    let transcript = common::transcript_snapshot(&engine, ROOT).await;
    let after = read_chat();
    assert_eq!(after["config"], before["config"]);
    assert_eq!(after["lastMessagePreview"], before["lastMessagePreview"]);
    assert_eq!(after["lastMessageAt"], before["lastMessageAt"]);
    assert!(
        !transcript
            .to_string()
            .contains("New main-chat timeline records"),
        "synthetic user instruction: {transcript}"
    );
}
