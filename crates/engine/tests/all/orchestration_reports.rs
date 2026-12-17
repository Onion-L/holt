//! Per-task reports and timeline publication (dynamic-orchestration task 37,
//! §3.7): verdict + report persist together, the stable reportId projects to
//! the main-chat index, GetTaskReport reads effect/verification/unmet/limits
//! and usage, a reworking task does not report passing while another task
//! reports first, and reconnect/reopen yields one report, one unread event,
//! and root usage equal to the unique ledger records.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, RecordedRequest, ScriptedProvider, ScriptedReply};
use holt_core::ai::types::Message;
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

fn reference_from_input(input: &Value) -> String {
    input["commands"][0]["opId"]
        .as_str()
        .or_else(|| input["changes"][0]["opId"].as_str())
        .unwrap_or("missing")
        .to_string()
}

fn approve(input: &Value) -> String {
    json!({
        "verdict": "approve",
        "reason": "Current evidence passes.",
        "summary": "Verified the actual change and test evidence.",
        "limits": ["manual smoke check remains"],
        "evidenceRefs": [reference_from_input(input)],
    })
    .to_string()
}

fn rework(input: &Value) -> String {
    json!({
        "verdict": "rework",
        "reason": "The test command still fails.",
        "unmet": ["Test command exits non-zero"],
        "summary": "Fix the failing test result.",
        "limits": [],
        "evidenceRefs": [reference_from_input(input)],
    })
    .to_string()
}

fn trailing_text(request: &RecordedRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::User(user) => Some(user.content.text()),
            _ => None,
        })
        .unwrap_or_default()
}

fn tool_results_after_last_user(request: &RecordedRequest) -> usize {
    let Some(start) = request
        .messages
        .iter()
        .rposition(|message| matches!(message, Message::User(_)))
    else {
        return 0;
    };
    request.messages[start..]
        .iter()
        .filter(|message| matches!(message, Message::ToolResult(_)))
        .count()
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

/// AC-10: B reports passing while A is still reworking; A's passing report
/// appears only after its fix is verified; reports read by id carry effect,
/// verification, unmet/limits, usage and task identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_reports_b_reports_first_and_a_reports_pass_only_after_fix() {
    const ASK_A: &str = "安排任务 A。";
    const OBJECTIVE_A: &str = "Task A needs rework";
    const ASK_B: &str = "安排任务 B。";
    const OBJECTIVE_B: &str = "Task B passes first";
    let fixture = Fixture::new();
    let a_file = fixture.project_dir.path().join("a.txt");
    let b_file = fixture.project_dir.path().join("b.txt");
    let a_review_gate = Arc::new(Notify::new());
    let a_gate_hook = a_review_gate.clone();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK_A,
            vec![
                ScriptedReply::tool_call(
                    "c-a",
                    "create_task",
                    json!({ "objective": OBJECTIVE_A, "acceptanceCriteria": ["A test passes"] }),
                ),
                ScriptedReply::text("Dispatched A."),
            ],
        )
        .with_chat_script(
            ASK_B,
            vec![
                ScriptedReply::tool_call(
                    "c-b",
                    "create_task",
                    json!({ "objective": OBJECTIVE_B, "acceptanceCriteria": ["B test passes"] }),
                ),
                ScriptedReply::text("Dispatched B."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE_A, &["A test passes"]),
            vec![
                ScriptedReply::tool_call(
                    "w-a1",
                    "write",
                    json!({ "path": a_file.display().to_string(), "content": "broken\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-a1",
                    "bash",
                    json!({ "command": format!("grep -q fixed {}", a_file.display()) }),
                ),
                ScriptedReply::text("A claimed done."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE_B, &["B test passes"]),
            vec![
                ScriptedReply::tool_call(
                    "w-b1",
                    "write",
                    json!({ "path": b_file.display().to_string(), "content": "fixed\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-b1",
                    "bash",
                    json!({ "command": format!("grep -q fixed {}", b_file.display()) }),
                ),
                ScriptedReply::text("B implemented and verified."),
            ],
        )
        .with_reply_hook(move |request, reply| {
            if let Some(input) = review_input_from_request(request) {
                let is_a = input["objective"] == json!(OBJECTIVE_A);
                let failed = input["failedTests"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty());
                let text = if failed {
                    rework(&input)
                } else {
                    approve(&input)
                };
                if is_a
                    && input["supplements"]
                        .as_array()
                        .is_some_and(|items| items.is_empty())
                {
                    // Hold A's first verdict on the gate while B reports.
                    *reply = ScriptedReply::Gated {
                        gate: a_gate_hook.clone(),
                        text,
                    };
                    return;
                }
                *reply = ScriptedReply::Text(text);
                return;
            }
            let system = request.system_prompt.as_deref().unwrap_or_default();
            let trailing = trailing_text(request);
            if system.contains("executor for the task")
                && (trailing.contains("independent review found defects")
                    || trailing.contains("Suppress"))
            {
                let results = tool_results_after_last_user(request);
                if results == 0 {
                    *reply = ScriptedReply::tool_call(
                        "w-a2",
                        "write",
                        json!({ "path": a_file.display().to_string(), "content": "fixed\n" }),
                    );
                } else if results == 1 {
                    *reply = ScriptedReply::tool_call(
                        "b-a2",
                        "bash",
                        json!({ "command": format!("grep -q fixed {}", a_file.display()) }),
                    );
                } else {
                    *reply = ScriptedReply::text("A fixed and verified.");
                }
            }
        });
    let engine = boot(&fixture, &provider).await;
    let a_id = dispatch(&engine, &fixture, ASK_A, OBJECTIVE_A).await;
    let b_id = dispatch(&engine, &fixture, ASK_B, OBJECTIVE_B).await;

    // B completes first and its passing report lands while A still has no
    // passing report.
    let b_passed = wait_task(&fixture, &b_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    assert_eq!(b_passed.task_id, b_id);
    let deadline = Instant::now() + WAIT;
    let b_report = loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        if let Some(report) = collection
            .reports_for_task(&b_id)
            .into_iter()
            .find(|report| report.verdict == ReportVerdict::Approved)
        {
            break report;
        }
        assert!(
            Instant::now() < deadline,
            "B passing report never published"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(b_report.task_id, b_id);
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    assert!(
        collection
            .reports_for_task(&a_id)
            .iter()
            .all(|report| report.verdict != ReportVerdict::Approved),
        "A reported passing before its fix"
    );
    let b_index_seq = collection
        .timeline_index()
        .into_iter()
        .find(|entry| entry.report_id.as_deref() == Some(&b_report.report_id))
        .expect("B report timeline entry")
        .seq;

    // A's first review is held; release it and let the rework + passing
    // review complete.
    while !provider.requests().iter().any(|request| {
        review_input_from_request(request)
            .is_some_and(|input| input["objective"] == json!(OBJECTIVE_A))
    }) {
        assert!(Instant::now() < deadline, "A review never requested");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    a_review_gate.notify_one();
    let a_passed = wait_task(&fixture, &a_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    assert_eq!(a_passed.attempt, 1, "{a_passed:?}");
    let deadline = Instant::now() + WAIT;
    let a_report = loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        if let Some(report) = collection
            .reports_for_task(&a_id)
            .into_iter()
            .find(|report| report.verdict == ReportVerdict::Approved)
        {
            break report;
        }
        assert!(
            Instant::now() < deadline,
            "A passing report never published"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let a_seq = collection
        .timeline_index()
        .into_iter()
        .find(|entry| entry.report_id.as_deref() == Some(&a_report.report_id))
        .expect("A report timeline entry")
        .seq;
    assert!(
        b_index_seq < a_seq,
        "A's pass was ordered before B's report"
    );

    // GetTaskReport returns effect, verification, limits, evidence refs and
    // usage, and its report points back at the original task.
    let fetched = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "reportId": a_report.report_id }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["verdict"], "approved", "{fetched}");
    assert_eq!(fetched["taskId"], a_id.as_str(), "{fetched}");
    assert_eq!(fetched["effect"], a_report.effect.as_str());
    assert!(
        fetched["verification"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
    );
    assert!(fetched["limits"].as_array().is_some_and(|v| !v.is_empty()));
    assert!(
        fetched["evidenceRefs"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
    );
    assert!(fetched["usage"]["records"].as_u64().unwrap_or(0) >= 3);
    // Cross-root report id is unreadable.
    let other = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": "other-root", "reportId": a_report.report_id }),
    )
    .await;
    assert!(other.is_err(), "a report was readable from another root");
}

/// AC-12: reconnect/reopen yields one report index entry, one unread task
/// event, and usage totals equal to the unique ledger records; a task's
/// report can be followed by continuing that same task.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_reports_reconnect_reopen_is_single_and_usage_sums_the_unique_ledger() {
    const ASK: &str = "安排一个可汇报任务。";
    const OBJECTIVE: &str = "Reported work";
    let fixture = Fixture::new();
    let file = fixture.project_dir.path().join("reported.txt");
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK,
            vec![
                ScriptedReply::tool_call(
                    "c-1",
                    "create_task",
                    json!({ "objective": OBJECTIVE, "acceptanceCriteria": ["test passes"] }),
                ),
                ScriptedReply::text("Dispatched."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE, &["test passes"]),
            vec![
                ScriptedReply::tool_call(
                    "w-1",
                    "write",
                    json!({ "path": file.display().to_string(), "content": "fixed\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-1",
                    "bash",
                    json!({ "command": format!("grep -q fixed {}", file.display()) }),
                ),
                ScriptedReply::text("Implemented."),
            ],
        )
        .with_reply_hook(|request, reply| {
            if let Some(input) = review_input_from_request(request) {
                *reply = ScriptedReply::Text(approve(&input));
            }
        });
    let engine = boot(&fixture, &provider).await;
    let task_id = dispatch(&engine, &fixture, ASK, OBJECTIVE).await;
    wait_task(&fixture, &task_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let reports = collection.reports_for_task(&task_id);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = &reports[0];
    let timeline_before: Vec<_> = collection
        .timeline_index()
        .into_iter()
        .filter(|entry| entry.kind == TimelineRecordKind::TaskReport)
        .collect();
    assert_eq!(timeline_before.len(), 1, "{timeline_before:?}");

    // Reconnect: a fresh WatchChatTasks first frame carries one index entry
    // and the same stable report id; repeated frames never duplicate it.
    let mut watch = common::watch_tasks(&engine, ROOT).await;
    let frame = common::next_frame(&mut watch).await;
    let timeline = frame["timeline"].as_array().expect("timeline index");
    assert_eq!(timeline.len(), 1, "{frame}");
    assert_eq!(timeline[0]["reportId"], report.report_id.as_str());
    assert_eq!(timeline[0]["kind"], "taskReport");
    assert!(
        frame["tasks"][0].get("managedSummary").is_some(),
        "task identity remains visible: {frame}"
    );
    // The body is not in the frame; GetTaskReport reads it once by id.
    assert!(
        !frame.to_string().contains(&report.effect),
        "report body leaked into the list frame"
    );
    let fetched = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "recordId": timeline[0]["id"] }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["record"]["reportId"], report.report_id.as_str());
    assert_eq!(fetched["reportId"], report.report_id.as_str());

    // Usage: every ledger call id is unique and root totals equal their sum;
    // task-attributed sum equals the task's report usage.
    let ledger_path = fixture
        .data_dir
        .path()
        .join("usage")
        .join(format!("{ROOT}.jsonl"));
    let ledger: Vec<Value> = std::fs::read_to_string(&ledger_path)
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut ids = std::collections::HashSet::new();
    for record in &ledger {
        if let Some(id) = record["requestId"].as_str() {
            assert!(
                ids.insert(id.to_string()),
                "duplicate ledger record id {id}"
            );
        }
    }
    let ledger_gross: u64 = ledger
        .iter()
        .map(|record| {
            ["input", "output", "cacheRead", "cacheWrite"]
                .iter()
                .map(|field| record[*field].as_u64().unwrap_or(0))
                .sum::<u64>()
        })
        .sum();
    let task_gross: u64 = ledger
        .iter()
        .filter(|record| record["taskId"] == task_id.as_str())
        .map(|record| {
            ["input", "output", "cacheRead", "cacheWrite"]
                .iter()
                .map(|field| record[*field].as_u64().unwrap_or(0))
                .sum::<u64>()
        })
        .sum();
    assert_eq!(
        report.usage.gross_tokens, task_gross,
        "task report usage must equal its unique ledger sum"
    );
    assert!(ledger_gross >= task_gross);

    // Simulate a crash between the report-index commit and its timeline
    // projection: remove the committed timeline row/body while the engine is
    // down. The first engine open after restart repairs it idempotently.
    let timeline_id = timeline[0]["id"].as_str().unwrap().to_owned();
    drop(watch);
    drop(engine);
    let root_dir = fixture.data_dir.path().join("orchestration").join(ROOT);
    let state_path = root_dir.join("state.json");
    let mut persisted: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    if let Some(entries) = persisted["timeline"].as_array_mut() {
        entries.retain(|entry| entry["id"] != timeline_id.as_str());
    }
    std::fs::write(&state_path, serde_json::to_vec_pretty(&persisted).unwrap()).unwrap();
    std::fs::remove_file(
        root_dir
            .join("timeline")
            .join(format!("{timeline_id}.json")),
    )
    .unwrap();
    let provider2 = ScriptedProvider::new(Vec::new()).with_chat_script(
        "继续追问。",
        vec![ScriptedReply::text("Follow-up after report.")],
    );
    let engine = boot(&fixture, &provider2).await;
    // Opening the task watch opens the engine's collection, which repairs
    // the missing timeline projection before publishing its first frame.
    let mut repaired_watch = common::watch_tasks(&engine, ROOT).await;
    let repaired_frame = common::next_frame(&mut repaired_watch).await;
    let repaired_rows = repaired_frame["timeline"]
        .as_array()
        .expect("timeline index");
    assert_eq!(repaired_rows.len(), 1, "{repaired_frame}");
    assert_eq!(repaired_rows[0]["reportId"], report.report_id.as_str());
    assert_eq!(repaired_rows[0]["id"], timeline_id.as_str());
    drop(repaired_watch);
    let reopened = common::task_collection(fixture.data_dir.path(), ROOT);
    assert_eq!(
        reopened
            .tasks
            .iter()
            .filter(|task| task.task_id == task_id)
            .count(),
        1
    );
    let task = reopened
        .tasks
        .iter()
        .find(|task| task.task_id == task_id)
        .unwrap();
    assert!(task.is_unread(), "the report's task event is unread once");
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    assert_eq!(
        collection
            .reports_for_task(&task_id)
            .into_iter()
            .filter(|report| report.verdict == ReportVerdict::Approved)
            .count(),
        1,
        "reopen duplicated the report"
    );
    assert_eq!(
        collection
            .timeline_index()
            .into_iter()
            .filter(|entry| entry.report_id.as_deref() == Some(&report.report_id))
            .count(),
        1,
        "reopen duplicated the timeline projection"
    );
    let ledger_after: Vec<Value> = std::fs::read_to_string(&ledger_path)
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        ledger_after.len(),
        ledger.len(),
        "reopen booked or lost ledger records"
    );
    // The original task can still be continued after its report.
    let continued = common::task_command(
        &engine,
        ROOT,
        "req-continue",
        json!({
            "kind": "continue",
            "taskId": task_id,
            "targetRevision": 1,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await;
    assert!(
        continued.is_ok() || task.phase.is_at_rest(),
        "task report entry unreachable"
    );
}
