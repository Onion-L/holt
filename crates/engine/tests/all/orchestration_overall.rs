//! On-demand overall check (dynamic-orchestration task 38, §3.5/§3.7):
//! the user RPC and the main agent's restricted tool share the same frozen
//! service. It excludes independent discussions and distinctly reports
//! verified, running, stale, and missing-evidence items; one passing task
//! never claims the combination passed, later file edits stale a prior
//! conclusion, and another task can still report alone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, RecordedRequest, ScriptedProvider, ScriptedReply};
use holt_rpc::orchestration::{ReportVerdict, TimelineRecordKind};
use holt_rpc::{RpcService as _, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ROOT: &str = "chat-1";
const WAIT: Duration = Duration::from_secs(30);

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
        .handle(
            methods::MUTATE,
            json!({ "op": "setChatPermissionMode", "chatId": ROOT, "mode": "full-access" }),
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

fn review_input_from_request(request: &RecordedRequest) -> Option<Value> {
    let system = request.system_prompt.as_deref()?;
    if !system.contains("You are reviewing completed managed work") {
        return None;
    }
    let start = system
        .find("{\n  \"taskId\"")
        .or_else(|| system.find('{'))?;
    let end = system.rfind('}')?;
    serde_json::from_str(&system[start..=end]).ok()
}

fn approve_json(input: &Value) -> String {
    let reference = input["commands"][0]["opId"]
        .as_str()
        .or_else(|| input["changes"][0]["opId"].as_str())
        .unwrap_or("missing");
    json!({
        "verdict": "approve",
        "reason": "Recorded evidence passes.",
        "summary": "Verified with its recorded test.",
        "limits": [],
        "evidenceRefs": [reference],
    })
    .to_string()
}

async fn wait_task<F>(fixture: &Fixture, task_id: &str, ready: F) -> holt_proto::ChatTask
where
    F: Fn(&holt_proto::ChatTask) -> bool,
{
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(task) = common::task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id && ready(task))
        {
            return task;
        }
        assert!(
            Instant::now() < deadline,
            "task {task_id} never matched: {:?}",
            common::task_collection(fixture.data_dir.path(), ROOT).tasks
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn dispatch(
    engine: &holt_engine::LocalEngine,
    fixture: &Fixture,
    ask: &str,
    objective: &str,
) -> String {
    common::run_prompt(engine, ROOT, &fixture.cwd(), ask).await;
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(task) = common::task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .into_iter()
            .find(|task| task.managed && task.title == objective)
        {
            return task.task_id;
        }
        assert!(Instant::now() < deadline, "task {objective} not created");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn overall_check(engine: &holt_engine::LocalEngine, request_id: &str) -> Value {
    common::task_command(engine, ROOT, request_id, json!({ "kind": "overallCheck" }))
        .await
        .unwrap()
}

/// AC-11: a mixed passed / running / environment-missing set is itemized
/// without claiming combination success; a later file edit marks the
/// passed item stale; another task still reports alone; the main tool uses
/// the same service; and a progress question is answered immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_overall_freezes_items_and_distinguishes_verified_running_stale_and_missing()
{
    const ASK_PASS: &str = "安排一个会通过的任务。";
    const PASS_OBJECTIVE: &str = "Passing task";
    const ASK_RUN: &str = "安排一个运行中的任务。";
    const RUN_OBJECTIVE: &str = "Running task";
    const ASK_MISSING: &str = "安排一个没有测试的任务。";
    const MISSING_OBJECTIVE: &str = "Unverified task";
    const ASK_DISCUSSION: &str = "随便讨论一下。";
    const ASK_TOOL: &str = "整体检查一下。";
    const ASK_PROGRESS: &str = "进度如何？";
    let fixture = Fixture::new();
    let pass_file = fixture.project_dir.path().join("pass.txt");
    let missing_file = fixture.project_dir.path().join("missing.txt");
    let run_gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK_PASS,
            vec![
                ScriptedReply::tool_call(
                    "c-pass",
                    "create_task",
                    json!({ "objective": PASS_OBJECTIVE, "acceptanceCriteria": ["test passes"] }),
                ),
                ScriptedReply::text("Dispatched pass."),
            ],
        )
        .with_chat_script(
            ASK_RUN,
            vec![
                ScriptedReply::tool_call(
                    "c-run",
                    "create_task",
                    json!({ "objective": RUN_OBJECTIVE, "acceptanceCriteria": ["finished"] }),
                ),
                ScriptedReply::text("Dispatched run."),
            ],
        )
        .with_chat_script(
            ASK_MISSING,
            vec![
                ScriptedReply::tool_call(
                    "c-missing",
                    "create_task",
                    json!({ "objective": MISSING_OBJECTIVE, "acceptanceCriteria": ["tests pass"] }),
                ),
                ScriptedReply::text("Dispatched missing."),
            ],
        )
        .with_chat_script(
            ASK_DISCUSSION,
            vec![ScriptedReply::text("Just a discussion.")],
        )
        .with_chat_script(
            ASK_PROGRESS,
            vec![ScriptedReply::text("Still running in the background.")],
        )
        .with_chat_script(
            ASK_TOOL,
            vec![
                ScriptedReply::tool_call("o-1", "request_overall_check", json!({})),
                ScriptedReply::text("Checked overall."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(PASS_OBJECTIVE, &["test passes"]),
            vec![
                ScriptedReply::tool_call(
                    "w-pass",
                    "write",
                    json!({ "path": pass_file.display().to_string(), "content": "fixed\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-pass",
                    "bash",
                    json!({ "command": "grep -q fixed pass.txt" }),
                ),
                ScriptedReply::text("Pass task implemented."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(MISSING_OBJECTIVE, &["tests pass"]),
            vec![
                ScriptedReply::tool_call(
                    "w-missing",
                    "write",
                    json!({ "path": missing_file.display().to_string(), "content": "untested\n" }),
                ),
                ScriptedReply::text("Claimed done without tests."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(RUN_OBJECTIVE, &["finished"]),
            vec![ScriptedReply::gated(run_gate.clone(), "running task done")],
        )
        .with_reply_hook(|request, reply| {
            if let Some(input) = review_input_from_request(request) {
                *reply = ScriptedReply::Text(approve_json(&input));
            }
        });
    let engine = boot(&fixture, &provider).await;
    let pass_id = dispatch(&engine, &fixture, ASK_PASS, PASS_OBJECTIVE).await;
    let run_id = dispatch(&engine, &fixture, ASK_RUN, RUN_OBJECTIVE).await;
    let missing_id = dispatch(&engine, &fixture, ASK_MISSING, MISSING_OBJECTIVE).await;
    let discussion = common::create_root_task(&engine, ROOT, "req-discussion", ASK_DISCUSSION)
        .await
        .unwrap();
    let discussion_id = discussion["taskId"].as_str().unwrap().to_owned();
    common::wait_task(fixture.data_dir.path(), ROOT, &discussion_id, |task| {
        task.phase == holt_proto::TaskPhase::Idle
    })
    .await;
    wait_task(&fixture, &pass_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    wait_task(&fixture, &missing_id, |task| {
        task.phase == holt_proto::TaskPhase::PendingCheck
    })
    .await;
    wait_task(&fixture, &run_id, |task| {
        task.phase == holt_proto::TaskPhase::Running
    })
    .await;

    let first = overall_check(&engine, "req-overall-1").await;
    assert_eq!(first["verdict"], "needsUser", "{first}");
    let items = first["overallItems"].as_array().expect("overall items");
    assert_eq!(items.len(), 3, "independent discussion leaked: {items:?}");
    let find = |id: &str| {
        items
            .iter()
            .find(|item| item["taskId"] == id)
            .unwrap_or_else(|| panic!("missing item {id}"))
    };
    let pass_item = find(&pass_id);
    assert_eq!(pass_item["verdict"], "approved", "{pass_item}");
    assert_eq!(pass_item["verified"], true, "{pass_item}");
    assert_eq!(pass_item["stale"], false, "{pass_item}");
    let run_item = find(&run_id);
    assert_eq!(run_item["verdict"], "running", "{run_item}");
    assert_eq!(run_item["verified"], false, "{run_item}");
    let missing_item = find(&missing_id);
    assert_eq!(missing_item["verdict"], "needsUser", "{missing_item}");
    assert!(
        missing_item["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("test") || detail.contains("evidence")),
        "missing environment is not named: {missing_item}"
    );
    assert_eq!(missing_item["verified"], false, "{missing_item}");
    let effect = first["effect"].as_str().unwrap_or_default();
    assert!(
        effect.contains("1 verified") && effect.contains("does not verify the combination"),
        "{effect}"
    );
    assert!(
        items
            .iter()
            .all(|item| item["taskId"] != discussion_id.as_str()),
        "independent discussion entered the overall check"
    );

    // Editing the passed task's file makes that conclusion stale at the
    // next check; the single report still reads standalone.
    std::fs::write(&pass_file, "changed after passing\n").unwrap();
    let second = overall_check(&engine, "req-overall-2").await;
    let second_items = second["overallItems"].as_array().unwrap();
    let pass_stale = second_items
        .iter()
        .find(|item| item["taskId"] == pass_id)
        .unwrap();
    assert_eq!(pass_stale["stale"], true, "{pass_stale}");
    assert_eq!(pass_stale["verified"], false, "{pass_stale}");
    assert!(
        pass_stale["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("changed")),
        "{pass_stale}"
    );

    // Another task's single report is still readable independently while
    // the combined report is stale.
    let single =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .reports_for_task(&pass_id)
            .into_iter()
            .find(|report| report.verdict == ReportVerdict::Approved)
            .expect("single report remains");
    let fetched = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "reportId": single.report_id }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["taskId"], pass_id.as_str());
    assert_eq!(fetched["verdict"], "approved");

    // The main agent's tool uses the same frozen service. The overall
    // record it publishes is absorbed at the next round boundary, so the
    // follow-up request after the tool result carries the report and draws
    // this shared fallback reply.
    provider.push(ScriptedReply::text("Checked overall."));
    common::run_prompt(&engine, ROOT, &fixture.cwd(), ASK_TOOL).await;
    // The opening idle frame can still belong to the preceding Turn.
    // Publishing the report also precedes the model's tool-result round.
    common::wait_for_transcript(&engine, ROOT, "Checked overall.").await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    let deadline = Instant::now() + WAIT;
    loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        let overall: Vec<_> = collection
            .timeline_index()
            .into_iter()
            .filter(|entry| entry.kind == TimelineRecordKind::OverallCheck)
            .collect();
        if overall.len() >= 3 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "main tool overall check never published"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let tool_request = provider
        .requests()
        .into_iter()
        .rfind(|request| {
            request
                .system_prompt
                .as_deref()
                .is_some_and(|system| system.contains("coding agent"))
                && request.messages.iter().any(|message| match message {
                    holt_core::ai::types::Message::ToolResult(result) => result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            holt_core::ai::types::BlockContent::Text(text) => {
                                Some(text.text.clone())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                        .contains("Overall check frozen"),
                    _ => false,
                })
        })
        .expect("the main tool result reached the model");
    let _ = tool_request;
    // A progress question is answered immediately even while the running
    // task remains gated. Let the finished tool Turn's worker release the
    // main channel first so the ordinary send chooses the idle queue path.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let progress = common::call_value(
        &engine,
        methods::SEND_CHAT_MESSAGE,
        json!({
            "chatId": ROOT,
            "requestId": "req-progress",
            "request": {
                "prompt": ASK_PROGRESS,
                "provider": "openai",
                "model": "openai/gpt-5.4",
                "reasoning": null,
                "modelOptions": {},
                "cwd": fixture.cwd(),
                "sandbox": "workspace-write",
            },
        }),
    )
    .await
    .unwrap();
    assert_eq!(progress["destination"], "queue", "{progress}");
    common::wait_for_transcript(&engine, ROOT, "Still running in the background.").await;
    wait_task(&fixture, &run_id, |task| {
        task.phase == holt_proto::TaskPhase::Running
    })
    .await;
    run_gate.notify_one();
}
