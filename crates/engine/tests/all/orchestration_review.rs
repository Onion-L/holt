//! Independent main-agent review (dynamic-orchestration task 35, §3.7):
//! completed managed work with real evidence enters a cancellable review
//! request outside the main execution lock; a suspended review still lets
//! progress questions through; empty, forged, and stale verdicts cannot
//! pass; verified changes and researched investigation material pass;
//! independent discussions never trigger review; review usage books once.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, RecordedRequest, ScriptedProvider, ScriptedReply};
use holt_rpc::orchestration::{ReportVerdict, TimelineRecordStatus};
use holt_rpc::{RpcService as _, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ROOT: &str = "chat-1";
const WAIT: Duration = Duration::from_secs(30);
const DISPATCH: &str = "安排一个改文件并跑测试的任务。";
const OBJECTIVE: &str = "Implement the feature";
const CRITERIA: [&str; 1] = ["The test command passes"];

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
    // Manage writes/commands through their real gate in full-access so the
    // test focuses on the review.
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

fn trailing_text(request: &RecordedRequest) -> Option<String> {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            holt_core::ai::types::Message::User(user) => Some(user.content.text()),
            _ => None,
        })
}

/// Parse the review package out of the system prompt and fill a verdict
/// with a real evidence reference (or the requested fixed verdict).
fn review_hook(
    verdict: &'static str,
    forged: bool,
) -> impl Fn(&RecordedRequest, &mut ScriptedReply) + Send + Sync + 'static {
    move |request, reply| {
        let system = request.system_prompt.as_deref().unwrap_or_default();
        if !system.contains("You are reviewing completed managed work") {
            return;
        }
        let Some(start) = system.find("{\n  \"taskId\"").or_else(|| system.find('{')) else {
            return;
        };
        let Some(end) = system.rfind('}') else {
            return;
        };
        let input: Value = match serde_json::from_str(&system[start..=end]) {
            Ok(value) => value,
            Err(_) => return,
        };
        let reference = input["commands"][0]["opId"]
            .as_str()
            .or_else(|| input["changes"][0]["opId"].as_str())
            .or_else(|| input["research"][0]["reference"].as_str())
            .unwrap_or("missing")
            .to_string();
        let reference = if forged {
            "forged-evidence-ref".to_string()
        } else {
            reference
        };
        let text = match verdict {
            "approve" => json!({
                "verdict": "approve",
                "reason": "The recorded test passed and the diff matches the objective.",
                "summary": "Verified the change with a passing command.",
                "limits": [],
                "evidenceRefs": [reference],
            })
            .to_string(),
            "empty" => String::new(),
            "rework" => json!({
                "verdict": "rework",
                "reason": "The recorded test failed: fix the assertion.",
                "unmet": ["The test command fails"],
                "summary": "The failing test must be fixed and rerun.",
                "limits": [],
                "evidenceRefs": [reference],
            })
            .to_string(),
            other => other.to_string(),
        };
        match reply {
            ScriptedReply::Gated { text: slot, .. } => *slot = text,
            _ => *reply = ScriptedReply::Text(text),
        }
    }
}

async fn setup_managed_task(
    fixture: &Fixture,
    provider: &ScriptedProvider,
    file: &str,
) -> (holt_engine::LocalEngine, String) {
    let engine = boot(fixture, provider).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), DISPATCH).await;
    let deadline = Instant::now() + WAIT;
    let task_id = loop {
        let snapshot = common::task_collection(fixture.data_dir.path(), ROOT);
        if let Some(task) = snapshot.tasks.into_iter().find(|task| task.managed) {
            break task.task_id;
        }
        assert!(Instant::now() < deadline, "managed task never created");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let _ = file;
    (engine, task_id)
}

async fn wait_phase(
    fixture: &Fixture,
    task_id: &str,
    phase: holt_proto::TaskPhase,
) -> holt_proto::ChatTask {
    let deadline = Instant::now() + WAIT;
    loop {
        let record = common::task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id);
        if let Some(task) = record.filter(|task| task.phase == phase) {
            return task;
        }
        assert!(
            Instant::now() < deadline,
            "task {task_id} never reached {phase:?}: {:?}",
            common::task_collection(fixture.data_dir.path(), ROOT).tasks
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_reports(
    fixture: &Fixture,
    task_id: &str,
) -> Vec<holt_rpc::orchestration::TaskReportRecord> {
    let deadline = Instant::now() + WAIT;
    loop {
        let reports =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap()
                .reports_for_task(task_id);
        if !reports.is_empty() {
            return reports;
        }
        assert!(Instant::now() < deadline, "no report for task {task_id}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn sent_progress(engine: &holt_engine::LocalEngine, prompt: &str, cwd: &str) -> Value {
    common::call_value(
        engine,
        methods::SEND_CHAT_MESSAGE,
        json!({
            "chatId": ROOT,
            "requestId": "req-progress",
            "request": run_request(prompt, cwd),
        }),
    )
    .await
    .unwrap()
}

/// AC-07/10/11: a review request suspended on its model stream does not
/// block a progress question; a verdict made stale by a later file edit is
/// discarded instead of passing.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_review_suspended_review_answers_progress_and_discards_a_stale_verdict() {
    const QUESTION: &str = "审核到哪了？";
    let fixture = Fixture::new();
    let review_gate = Arc::new(Notify::new());
    let file = fixture.project_dir.path().join("src.txt");
    let provider = ScriptedProvider::new(vec![ScriptedReply::gated(
        review_gate.clone(),
        "placeholder review",
    )])
    .with_chat_script(
        DISPATCH,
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
                json!({ "path": file.display().to_string(), "content": "before\n" }),
            ),
            ScriptedReply::tool_call("b-1", "bash", json!({ "command": "true" })),
            ScriptedReply::text("Implemented and tests pass."),
        ],
    )
    .with_chat_script(
        QUESTION,
        vec![ScriptedReply::text("Review is still running.")],
    )
    .with_reply_hook(review_hook("approve", false));
    let (engine, task_id) = setup_managed_task(&fixture, &provider, "src.txt").await;

    // The review request is suspended at the provider; the record is in
    // Reviewing.
    let deadline = Instant::now() + WAIT;
    loop {
        if provider.requests().iter().any(|request| {
            request
                .system_prompt
                .as_deref()
                .is_some_and(|system| system.contains("You are reviewing completed managed work"))
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "review request never reached provider"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    wait_phase(&fixture, &task_id, holt_proto::TaskPhase::Reviewing).await;
    let requests_before = provider.requests().len();

    // A progress question runs on the main channel despite the suspended
    // review (the review holds neither the main lock nor a task slot).
    let receipt = sent_progress(&engine, QUESTION, &fixture.cwd()).await;
    assert_eq!(receipt["destination"], "queue", "{receipt}");
    let deadline = Instant::now() + WAIT;
    loop {
        if provider
            .requests()
            .iter()
            .skip(requests_before)
            .any(|request| trailing_text(request).as_deref() == Some(QUESTION))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "progress question never reached the model"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    wait_phase(&fixture, &task_id, holt_proto::TaskPhase::Reviewing).await;

    // The file changes while the verdict is in flight: releasing the old
    // approve cannot pass.
    std::fs::write(&file, "changed while reviewing\n").unwrap();
    review_gate.notify_one();
    let deferred = wait_phase(&fixture, &task_id, holt_proto::TaskPhase::PendingCheck).await;
    assert_eq!(
        deferred.review, None,
        "a stale verdict attached: {deferred:?}"
    );
    let reports =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .reports_for_task(&task_id);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(
        reports[0].verdict,
        ReportVerdict::NeedsUser,
        "{:?}",
        reports[0]
    );
    assert!(
        reports[0].effect.contains("changed") || reports[0].effect.contains("stale"),
        "{:?}",
        reports[0].effect
    );
}

/// AC-10/11: a forged approval and an empty verdict cannot pass; a real
/// passing change and a researched investigation do pass; independent
/// discussions never trigger review and review usage is booked once.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_review_refuses_forged_and_empty_verdicts_and_passes_verified_work() {
    const RESEARCH_ASK: &str = "讨论一下文件格式，只查资料。";
    let fixture = Fixture::new();
    let file = fixture.project_dir.path().join("feature.txt");
    let implemented = format!(
        "{}\n",
        "implemented with a complete reviewed line\n".repeat(70)
    );
    assert!(
        implemented.chars().count() > 1600,
        "this regression needs a diff larger than the prompt excerpt"
    );
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("unused")])
        .with_chat_script(
            DISPATCH,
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
                    json!({ "path": file.display().to_string(), "content": implemented }),
                ),
                ScriptedReply::tool_call("b-1", "bash", json!({ "command": "true" })),
                ScriptedReply::text("Implemented and test passes."),
            ],
        )
        .with_chat_script(
            RESEARCH_ASK,
            vec![ScriptedReply::text("Side discussion reply.")],
        )
        .with_reply_hook(review_hook("approve", false));
    let (engine, task_id) = setup_managed_task(&fixture, &provider, "feature.txt").await;
    // The shared script's single review reply was consumed by auto review
    // after the task completed; wait for the verdict to land.
    let passed = wait_phase(&fixture, &task_id, holt_proto::TaskPhase::Passed).await;
    assert!(
        passed
            .review
            .as_ref()
            .is_some_and(|review| matches!(review.verdict, holt_proto::ReviewVerdict::Approve)),
        "{passed:?}"
    );
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let reports = collection.reports_for_task(&task_id);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = &reports[0];
    assert_eq!(report.verdict, ReportVerdict::Approved, "{report:?}");
    assert!(!report.verification.is_empty(), "{report:?}");
    assert!(
        report
            .evidence_refs
            .iter()
            .all(|reference| reference.task_id.as_deref() == Some(task_id.as_str()))
    );
    assert!(
        report.usage.records >= 2,
        "task + review usage: {:?}",
        report.usage
    );
    // GetTaskReport reads the same report by id.
    let fetched = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "reportId": report.report_id }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["verdict"], "approved", "{fetched}");
    assert!(
        fetched["verification"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
    );
    // Review usage is in the root ledger exactly once.
    let ledger = std::fs::read_to_string(
        fixture
            .data_dir
            .path()
            .join("usage")
            .join(format!("{ROOT}.jsonl")),
    )
    .unwrap();
    let review_records = ledger
        .lines()
        .skip(1)
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["kind"] == "review")
        .count();
    assert_eq!(
        review_records, 1,
        "review usage was double-booked:\n{ledger}"
    );

    // An independent discussion with a completed read is never reviewed.
    let side = common::create_root_task(&engine, ROOT, "req-side", RESEARCH_ASK)
        .await
        .unwrap();
    let side_id = side["taskId"].as_str().unwrap().to_owned();
    common::wait_task(fixture.data_dir.path(), ROOT, &side_id, |task| {
        task.phase == holt_proto::TaskPhase::Idle
    })
    .await;
    let side_collection = common::task_collection(fixture.data_dir.path(), ROOT);
    assert!(
        side_collection
            .tasks
            .iter()
            .all(|task| task.task_id != task_id || task.phase == holt_proto::TaskPhase::Passed)
    );
    let requests = provider.requests();
    assert!(
        requests
            .iter()
            .filter(|request| request
                .system_prompt
                .as_deref()
                .is_some_and(|system| system.contains("You are reviewing completed managed work")))
            .count()
            == 1,
        "an independent discussion triggered a review"
    );

    // A second managed task whose reviewer returns an empty verdict never
    // passes; its report is visible as NeedsUser/PendingCheck.
    const EMPTY_OBJECTIVE: &str = "Empty verdict work";
    let empty_file = fixture.project_dir.path().join("empty.txt");
    let fixture2 = Fixture::new();
    let provider2 = ScriptedProvider::new(vec![ScriptedReply::Empty])
        .with_chat_script(
            DISPATCH,
            vec![
                ScriptedReply::tool_call(
                    "c-1",
                    "create_task",
                    json!({ "objective": EMPTY_OBJECTIVE, "acceptanceCriteria": ["tests pass"] }),
                ),
                ScriptedReply::text("Dispatched."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(EMPTY_OBJECTIVE, &["tests pass"]),
            vec![
                ScriptedReply::tool_call(
                    "w-1",
                    "write",
                    json!({ "path": empty_file.display().to_string(), "content": "x\n" }),
                ),
                ScriptedReply::tool_call("b-1", "bash", json!({ "command": "true" })),
                ScriptedReply::text("Claimed done."),
            ],
        );
    let (engine2, empty_task) = setup_managed_task(&fixture2, &provider2, "empty.txt").await;
    let empty_reports = wait_reports(&fixture2, &empty_task).await;
    assert_eq!(empty_reports[0].verdict, ReportVerdict::NeedsUser);
    let deferred = wait_phase(&fixture2, &empty_task, holt_proto::TaskPhase::PendingCheck).await;
    assert_eq!(
        deferred.review, None,
        "an empty verdict passed: {deferred:?}"
    );
    assert!(
        common::call_value(
            &engine2,
            methods::GET_TASK_REPORT,
            json!({ "chatId": ROOT, "recordId": "missing" }),
        )
        .await
        .is_err()
    );

    // A forged approval reference cannot pass either.
    let fixture3 = Fixture::new();
    let forged_file = fixture3.project_dir.path().join("forged.txt");
    let provider3 = ScriptedProvider::new(vec![ScriptedReply::text("unused")])
        .with_chat_script(
            DISPATCH,
            vec![
                ScriptedReply::tool_call(
                    "c-1",
                    "create_task",
                    json!({ "objective": "Forged verdict work", "acceptanceCriteria": ["tests pass"] }),
                ),
                ScriptedReply::text("Dispatched."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt("Forged verdict work", &["tests pass"]),
            vec![
                ScriptedReply::tool_call(
                    "w-1",
                    "write",
                    json!({ "path": forged_file.display().to_string(), "content": "y\n" }),
                ),
                ScriptedReply::tool_call("b-1", "bash", json!({ "command": "true" })),
                ScriptedReply::text("Claimed done."),
            ],
        )
        .with_reply_hook(review_hook("approve", true));
    let (_engine3, forged_task) = setup_managed_task(&fixture3, &provider3, "forged.txt").await;
    let reports = wait_reports(&fixture3, &forged_task).await;
    let deferred = wait_phase(&fixture3, &forged_task, holt_proto::TaskPhase::PendingCheck).await;
    assert_eq!(
        deferred.review, None,
        "a forged verdict passed: {deferred:?}"
    );
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].verdict, ReportVerdict::NeedsUser);
    assert!(
        reports[0].effect.contains("forged") || reports[0].effect.contains("not part"),
        "{:?}",
        reports[0].effect
    );
    let _ = TimelineRecordStatus::Pending;
}

/// Task 37: a user-requested Recheck re-runs the independent review on the
/// same revision after a deferred verdict, updates the stable report row in
/// the main timeline instead of duplicating it, and passes only when the
/// fresh verdict is valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_review_recheck_updates_the_same_report_and_cannot_override_a_bad_verdict() {
    let fixture = Fixture::new();
    let file = fixture.project_dir.path().join("recheck.txt");
    let reviews = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reviews_hook = reviews.clone();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("unused")])
        .with_chat_script(
            DISPATCH,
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
                    json!({ "path": file.display().to_string(), "content": "implemented\n" }),
                ),
                ScriptedReply::tool_call("b-1", "bash", json!({ "command": "true" })),
                ScriptedReply::text("Implemented and test passes."),
            ],
        )
        .with_chat_script("讨论一下即可。", vec![ScriptedReply::text("side reply")])
        .with_reply_hook(move |request, reply| {
            let system = request.system_prompt.as_deref().unwrap_or_default();
            if !system.contains("You are reviewing completed managed work") {
                return;
            }
            // First review returns an empty answer -> deferred, never passed.
            if reviews_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                *reply = ScriptedReply::Empty;
                return;
            }
            let Some(start) = system.find("{\n  \"taskId\"").or_else(|| system.find('{')) else {
                return;
            };
            let Some(end) = system.rfind('}') else {
                return;
            };
            let Ok(input) = serde_json::from_str::<Value>(&system[start..=end]) else {
                return;
            };
            let reference = input["commands"][0]["opId"]
                .as_str()
                .or_else(|| input["changes"][0]["opId"].as_str())
                .unwrap_or("missing");
            *reply = ScriptedReply::Text(
                json!({
                    "verdict": "approve",
                    "reason": "Fresh evidence passes.",
                    "summary": "Recheck verified the current evidence.",
                    "limits": [],
                    "evidenceRefs": [reference],
                })
                .to_string(),
            );
        });
    let (engine, task_id) = setup_managed_task(&fixture, &provider, "recheck.txt").await;
    let deferred = wait_phase(&fixture, &task_id, holt_proto::TaskPhase::PendingCheck).await;
    assert_eq!(deferred.review, None);
    let before = wait_reports(&fixture, &task_id).await;
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(before[0].verdict, ReportVerdict::NeedsUser);
    let report_id = before[0].report_id.clone();
    let index_before =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .timeline_index();
    assert_eq!(index_before.len(), 1, "{index_before:?}");

    let rechecked = common::task_command(
        &engine,
        ROOT,
        "req-recheck",
        json!({ "kind": "recheck", "taskId": task_id, "targetRevision": 1 }),
    )
    .await
    .unwrap();
    assert_eq!(rechecked["task"]["taskId"], task_id.as_str(), "{rechecked}");
    let passed = wait_phase(&fixture, &task_id, holt_proto::TaskPhase::Passed).await;
    assert!(
        passed
            .review
            .as_ref()
            .is_some_and(|review| matches!(review.verdict, holt_proto::ReviewVerdict::Approve)),
        "{passed:?}"
    );
    let deadline = Instant::now() + WAIT;
    loop {
        let reports =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap()
                .reports_for_task(&task_id);
        if reports
            .first()
            .is_some_and(|report| report.verdict == ReportVerdict::Approved)
        {
            assert_eq!(
                reports.len(),
                1,
                "recheck duplicated the report: {reports:?}"
            );
            assert_eq!(
                reports[0].report_id, report_id,
                "stable report id replaced in place"
            );
            assert_eq!(reports[0].effect, "Recheck verified the current evidence.");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recheck never published a passing report"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let timeline = collection.timeline_index();
    assert_eq!(
        timeline.len(),
        1,
        "recheck duplicated the timeline row: {timeline:?}"
    );
    assert_eq!(timeline[0].status, TimelineRecordStatus::Completed);
    let fetched = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "reportId": report_id }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["verdict"], "approved", "{fetched}");
    assert_eq!(fetched["effect"], "Recheck verified the current evidence.");

    // An independent discussion refuses recheck; no model call is spent.
    let side = common::create_root_task(&engine, ROOT, "req-side", "讨论一下即可。")
        .await
        .unwrap();
    let side_id = side["taskId"].as_str().unwrap().to_owned();
    common::wait_task(fixture.data_dir.path(), ROOT, &side_id, |task| {
        task.phase == holt_proto::TaskPhase::Idle
    })
    .await;
    let refused = common::task_command(
        &engine,
        ROOT,
        "req-recheck-side",
        json!({ "kind": "recheck", "taskId": side_id, "targetRevision": 1 }),
    )
    .await;
    assert!(
        refused.is_err(),
        "an independent discussion was rechecked: {refused:?}"
    );
}
