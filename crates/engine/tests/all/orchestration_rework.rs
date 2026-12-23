//! Review-driven rework and user takeover (dynamic-orchestration task 36,
//! §3.7): defects return to the SAME task as one deduplicated input; two
//! automatic reworks per revision then pause; a stop/extra requirement
//! outranks a late verdict; continue verifies the latest requirements
//! before waking dependents.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Fixture, RecordedRequest, ScriptedProvider, ScriptedReply};
use holt_core::ai::types::{AssistantContent, Message};
use holt_rpc::orchestration::ReportVerdict;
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

fn trailing_user_index(request: &RecordedRequest) -> Option<usize> {
    request
        .messages
        .iter()
        .rposition(|message| matches!(message, Message::User(_)))
}

fn tool_results_after_last_user(request: &RecordedRequest) -> usize {
    let Some(start) = trailing_user_index(request) else {
        return 0;
    };
    request.messages[start..]
        .iter()
        .filter(|message| matches!(message, Message::ToolResult(_)))
        .count()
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
        .or_else(|| input["research"][0]["reference"].as_str())
        .unwrap_or("missing")
        .to_string()
}

fn approve_json(input: &Value) -> String {
    json!({
        "verdict": "approve",
        "reason": "Latest recorded tests pass and match the current diff.",
        "summary": "Verified with the latest passing command.",
        "limits": [],
        "evidenceRefs": [reference_from_input(input)],
    })
    .to_string()
}

fn rework_json(input: &Value) -> String {
    json!({
        "verdict": "rework",
        "reason": "The recorded test failed; fix the failing case and rerun it.",
        "unmet": ["The test command fails"],
        "summary": "Fix the defect and supply passing evidence in the same task.",
        "limits": [],
        "evidenceRefs": [reference_from_input(input)],
    })
    .to_string()
}

async fn wait_record<F>(fixture: &Fixture, task_id: &str, ready: F) -> holt_proto::ChatTask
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

async fn dispatch_managed(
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
        assert!(Instant::now() < deadline, "task {objective} never created");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// AC-09/10: a failed test is returned to the SAME task as one deduplicated
/// rework input; after fixing and rerunning the test passes under the same
/// taskId; repeated failures pause after two automatic reworks.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_rework_failure_returns_to_the_same_task_and_two_failures_pause() {
    const ASK: &str = "做一个带测试的改动。";
    const OBJECTIVE: &str = "Fix the failing feature";
    const CRITERIA: [&str; 1] = ["The test command passes"];
    let fixture = Fixture::new();
    let file = fixture.project_dir.path().join("fix.txt");
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK,
            vec![
                ScriptedReply::tool_call(
                    "c-1",
                    "create_task",
                    json!({ "objective": OBJECTIVE, "acceptanceCriteria": CRITERIA }),
                ),
                ScriptedReply::text("Dispatched."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE, &CRITERIA),
            vec![
                ScriptedReply::tool_call(
                    "w-1",
                    "write",
                    json!({ "path": file.display().to_string(), "content": "broken\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-1",
                    "bash",
                    json!({ "command": "grep -q fixed fix.txt" }),
                ),
                ScriptedReply::text("Claimed done, tests pass."),
            ],
        )
        .with_reply_hook(move |request, reply| {
            if let Some(input) = review_input_from_request(request) {
                *reply = ScriptedReply::Text(
                    if input["failedTests"]
                        .as_array()
                        .is_some_and(|failed| !failed.is_empty())
                    {
                        rework_json(&input)
                    } else {
                        approve_json(&input)
                    },
                );
                return;
            }
            let system = request.system_prompt.as_deref().unwrap_or_default();
            let trailing = request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::User(user) => Some(user.content.text()),
                    _ => None,
                })
                .unwrap_or_default();
            if system.contains("executor for the task")
                && trailing.contains("independent review found defects")
            {
                let base = trailing_user_index(request).unwrap_or(0);
                let after = &request.messages[base + 1..];
                let calls = after
                    .iter()
                    .filter_map(|message| match message {
                        Message::Assistant(assistant) => Some(
                            assistant
                                .content
                                .iter()
                                .filter(|block| matches!(block, AssistantContent::ToolCall(_)))
                                .count(),
                        ),
                        _ => None,
                    })
                    .sum::<usize>();
                if calls == 0 {
                    *reply = ScriptedReply::tool_call(
                        "w-fix",
                        "write",
                        json!({
                            "path": file.display().to_string(),
                            // The follow-up review must tolerate a normal
                            // file larger than one prompt excerpt.
                            "content": format!("fixed\n{}", "complete rework evidence\n".repeat(100))
                        }),
                    );
                } else if calls == 1 {
                    *reply = ScriptedReply::tool_call(
                        "b-fix",
                        "bash",
                        json!({ "command": "grep -q fixed fix.txt" }),
                    );
                } else {
                    *reply = ScriptedReply::text("Fixed the defect and reran the test.");
                }
            }
        });
    let engine = boot(&fixture, &provider).await;
    let task_id = dispatch_managed(&engine, &fixture, ASK, OBJECTIVE).await;
    let passed = wait_record(&fixture, &task_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    assert_eq!(passed.task_id, task_id);
    assert_eq!(passed.attempt, 1, "one rework pass: {passed:?}");
    assert!(matches!(
        passed.review,
        Some(holt_proto::TaskReview {
            verdict: holt_proto::ReviewVerdict::Approve,
            ..
        })
    ));
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let snapshot = collection.snapshot();
    assert_eq!(
        snapshot
            .tasks
            .iter()
            .filter(|task| task.task_id == task_id)
            .count(),
        1,
        "rework reused the original task identity"
    );
    let rework_inputs: Vec<_> = snapshot.tasks[0]
        .inbox
        .iter()
        .filter(|input| input.input_id.starts_with("rework-"))
        .collect();
    assert_eq!(rework_inputs.len(), 1, "{:?}", snapshot.tasks[0].inbox);
    let reports = collection.reports_for_task(&task_id);
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(
        reports
            .iter()
            .any(|report| report.verdict == ReportVerdict::Approved)
    );
    assert!(
        reports
            .iter()
            .any(|report| report.verdict == ReportVerdict::Rework)
    );
    // The rework run received the defect note as a supplement in the same
    // task's own history (never a new task).
    assert!(provider.requests().iter().any(|request| {
        request
            .system_prompt
            .as_deref()
            .is_some_and(|system| system.contains(OBJECTIVE))
            && request.messages.iter().any(|message| match message {
                Message::User(user) => user
                    .content
                    .text()
                    .contains("independent review found defects"),
                _ => false,
            })
    }));

    // Two automatic reworks then pause for the user.
    const ASK2: &str = "再做一个总是失败的任务。";
    const OBJECTIVE2: &str = "Never passes";
    let fixture2 = Fixture::new();
    let file2 = fixture2.project_dir.path().join("never.txt");
    let provider2 = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK2,
            vec![
                ScriptedReply::tool_call(
                    "c-1",
                    "create_task",
                    json!({ "objective": OBJECTIVE2, "acceptanceCriteria": ["tests pass"] }),
                ),
                ScriptedReply::text("Dispatched."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE2, &["tests pass"]),
            vec![
                ScriptedReply::tool_call(
                    "w-1",
                    "write",
                    json!({ "path": file2.display().to_string(), "content": "bad\n" }),
                ),
                ScriptedReply::tool_call("b-1", "bash", json!({ "command": "exit 1" })),
                ScriptedReply::text("Always claimed done."),
            ],
        )
        .with_reply_hook(move |request, reply| {
            if let Some(input) = review_input_from_request(request) {
                *reply = ScriptedReply::Text(rework_json(&input));
                return;
            }
            let system = request.system_prompt.as_deref().unwrap_or_default();
            let trailing = request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::User(user) => Some(user.content.text()),
                    _ => None,
                })
                .unwrap_or_default();
            if system.contains("executor for the task")
                && trailing.contains("independent review found defects")
            {
                let results = tool_results_after_last_user(request);
                // One failing command per rework run, then a text reply.
                if results.is_multiple_of(2) {
                    *reply =
                        ScriptedReply::tool_call("b-fail", "bash", json!({ "command": "exit 1" }));
                } else {
                    *reply = ScriptedReply::text("Still failing.");
                }
            }
        });
    let engine2 = boot(&fixture2, &provider2).await;
    let task_id2 = dispatch_managed(&engine2, &fixture2, ASK2, OBJECTIVE2).await;
    let paused = wait_record(&fixture2, &task_id2, |task| {
        task.phase == holt_proto::TaskPhase::Waiting
            && matches!(task.waiting_for, Some(holt_proto::TaskWaitReason::User))
    })
    .await;
    assert_eq!(
        paused.attempt, 2,
        "two automatic reworks were spent: {paused:?}"
    );
    let runs = provider2
        .requests()
        .iter()
        .filter(|request| {
            request
                .system_prompt
                .as_deref()
                .is_some_and(|system| system.contains(OBJECTIVE2))
        })
        .filter(|request| {
            request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::User(user) => Some(user.content.text()),
                    _ => None,
                })
                .is_some_and(|text| {
                    text.contains("executor for the task")
                        || text.contains(OBJECTIVE2)
                        || text.contains("independent review")
                })
        })
        .count();
    assert!(runs >= 3, "expected initial + two rework runs, saw {runs}");
}

/// AC-09: a supplement during review and a stop invalidate both the late
/// pass and any queued rework; the explicit continue runs under the newest
/// requirement and passes only after fresh evidence, then wakes the
/// dependent task.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_rework_stop_outranks_late_verdict_and_continue_wakes_dependents() {
    const ASK_A: &str = "安排前置任务 A。";
    const OBJECTIVE_A: &str = "Prerequisite task";
    const ASK_B: &str = "安排依赖任务 B。";
    const OBJECTIVE_B: &str = "Dependent task";
    const SUPPLEMENT: &str = "补充要求：还要处理空结果。";
    let fixture = Fixture::new();
    let file_a = fixture.project_dir.path().join("a.txt");
    let review_gate = Arc::new(Notify::new());
    let rework_gate = Arc::new(Notify::new());
    let b_gate = Arc::new(Notify::new());
    let a_id_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let review_gate_hook = review_gate.clone();
    let rework_gate_hook = rework_gate.clone();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK_A,
            vec![
                ScriptedReply::tool_call(
                    "c-a",
                    "create_task",
                    json!({
                        "objective": OBJECTIVE_A,
                        "acceptanceCriteria": ["A tests pass"],
                    }),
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
                    json!({
                        "objective": OBJECTIVE_B,
                        "acceptanceCriteria": ["B completes"],
                        "dependsOn": [""],
                    }),
                ),
                ScriptedReply::text("Dispatched B."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE_B, &["B completes"]),
            vec![ScriptedReply::gated(b_gate.clone(), "B done")],
        )
        .with_chat_script(
            &dispatch_prompt(OBJECTIVE_A, &["A tests pass"]),
            vec![
                ScriptedReply::tool_call(
                    "w-a",
                    "write",
                    json!({ "path": file_a.display().to_string(), "content": "a\n" }),
                ),
                ScriptedReply::tool_call("b-a", "bash", json!({ "command": "true" })),
                ScriptedReply::text("A implemented."),
            ],
        )
        .with_reply_hook({
            let a_id_cell = a_id_cell.clone();
            move |request, reply| {
                if let Some(input) = review_input_from_request(request) {
                    let approved = input["failedTests"]
                        .as_array()
                        .is_some_and(|failed| failed.is_empty());
                    let text = if approved {
                        approve_json(&input)
                    } else {
                        rework_json(&input)
                    };
                    // The initial review stays suspended on the gate; the
                    // post-continue review answers immediately.
                    let extra = serde_json::to_string(&input["supplements"])
                        .unwrap_or_default()
                        .contains("补充要求");
                    if extra {
                        *reply = ScriptedReply::Text(text);
                    } else {
                        *reply = ScriptedReply::Gated {
                            gate: review_gate_hook.clone(),
                            text,
                        };
                    }
                    return;
                }
                // Fill B's dependency on A once A's id is known.
                if let ScriptedReply::ToolCalls(calls) = reply {
                    let a_id = a_id_cell.lock().unwrap().clone();
                    for call in calls {
                        if card_depends_placeholder(call)
                            && let Some(a_id) = &a_id
                            && let Some(depends) = call.arguments.get_mut("dependsOn")
                        {
                            *depends = json!([a_id]);
                        }
                    }
                }
                let system = request.system_prompt.as_deref().unwrap_or_default();
                let trailing = request
                    .messages
                    .iter()
                    .rev()
                    .find_map(|message| match message {
                        Message::User(user) => Some(user.content.text()),
                        _ => None,
                    })
                    .unwrap_or_default();
                if system.contains("executor for the task")
                    && (trailing.contains("independent review found defects")
                        || trailing.contains("补充要求"))
                {
                    let extra = trailing.contains(SUPPLEMENT) || trailing.contains("补充要求");
                    if !extra {
                        *reply = ScriptedReply::Gated {
                            gate: rework_gate_hook.clone(),
                            text: "late rework".into(),
                        };
                        return;
                    }
                    let results = tool_results_after_last_user(request);
                    if results == 0 {
                        *reply = ScriptedReply::tool_call(
                            "w-af",
                            "write",
                            json!({ "path": file_a.display().to_string(), "content": "a fixed\n" }),
                        );
                    } else if results == 1 {
                        *reply =
                            ScriptedReply::tool_call("b-af", "bash", json!({ "command": "true" }));
                    } else {
                        *reply = ScriptedReply::text("Handled the supplement and tests pass.");
                    }
                }
            }
        });
    let engine = boot(&fixture, &provider).await;
    let a_id = dispatch_managed(&engine, &fixture, ASK_A, OBJECTIVE_A).await;
    *a_id_cell.lock().unwrap() = Some(a_id.clone());
    let b_id = dispatch_managed(&engine, &fixture, ASK_B, OBJECTIVE_B).await;
    let _ = &b_gate;

    // A reached the suspended review; B is parked on its prerequisite.
    wait_record(&fixture, &a_id, |task| {
        task.phase == holt_proto::TaskPhase::Reviewing
    })
    .await;
    let b_waiting = wait_record(&fixture, &b_id, |task| {
        task.phase == holt_proto::TaskPhase::Waiting
            && matches!(
                task.waiting_for,
                Some(holt_proto::TaskWaitReason::Prerequisite { .. })
            )
    })
    .await;
    assert!(
        b_waiting.depends_on.iter().any(|edge| edge == &a_id),
        "B did not depend on A: {b_waiting:?}"
    );

    // Append a requirement during review, then stop A.
    common::task_command(
        &engine,
        ROOT,
        "req-append",
        json!({
            "kind": "send",
            "taskId": a_id,
            "targetRevision": 1,
            "payload": SUPPLEMENT,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
    .unwrap();
    let stopped = common::task_command(
        &engine,
        ROOT,
        "req-stop",
        json!({
            "kind": "stop",
            "taskId": a_id,
            "targetRevision": 1,
        }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["task"]["phase"], "stopped", "{stopped}");

    // Release the late review and rework gates: neither may mark A passed
    // or wake B.
    review_gate.notify_one();
    rework_gate.notify_one();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let still_stopped = common::task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == a_id)
        .unwrap();
    assert_eq!(
        still_stopped.phase,
        holt_proto::TaskPhase::Stopped,
        "{still_stopped:?}"
    );
    assert_eq!(
        common::task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .into_iter()
            .find(|task| task.task_id == b_id)
            .unwrap()
            .phase,
        holt_proto::TaskPhase::Waiting,
        "a late verdict woke the dependent task"
    );

    // Explicit continue carries the new requirement; once A passes with
    // fresh evidence, B wakes and runs.
    common::task_command(
        &engine,
        ROOT,
        "req-continue",
        json!({
            "kind": "continue",
            "taskId": a_id,
            "targetRevision": 1,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
    .unwrap();
    let passed = wait_record(&fixture, &a_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    assert_eq!(
        passed.revision, 1,
        "supplement keeps the revision, and fresh review passed it"
    );
    assert!(
        provider
            .requests()
            .iter()
            .any(
                |request| request.messages.iter().any(|message| match message {
                    Message::User(user) => user.content.text().contains(SUPPLEMENT),
                    _ => false,
                })
            ),
        "the continued run never saw the new requirement"
    );
    // B was woken: it leaves the prerequisite wait and reaches its model.
    let deadline = Instant::now() + WAIT;
    loop {
        let b = common::task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .into_iter()
            .find(|task| task.task_id == b_id)
            .unwrap();
        if b.phase != holt_proto::TaskPhase::Waiting {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dependent task was never woken: {b:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    b_gate.notify_one();
}

fn card_depends_placeholder(call: &holt_core::ai::types::ToolCall) -> bool {
    call.name == "create_task"
        && call
            .arguments
            .get("dependsOn")
            .and_then(Value::as_array)
            .is_some_and(|items| items.len() == 1 && items[0] == json!(""))
}
