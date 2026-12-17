//! Full dynamic-orchestration scenario (task 39, PRD §5/§7): one main chat
//! dispatches managed work, one task needs a review-driven rework and the
//! other passes first, progress questions stay answered, per-task reports
//! and an on-demand overall check publish, and a restart/reopen keeps the
//! same task identities, reports, timeline, and usage without re-running or
//! duplicating anything — in a Git project and a No Project folder.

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
const ASK: &str = "把设置页和搜索都做了，搜索要支持拼音。";
const PROGRESS: &str = "现在做到哪了？";
const PROGRESS_REPLY: &str = "设置页已完成，搜索正在补齐拼音测试。";
const AFTER_REOPEN: &str = "重开后继续。";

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
    // A manual title disables the one-shot automatic Title request, so the
    // ledger count below covers only the scenario's own deterministic calls.
    engine
        .handle(
            methods::MUTATE,
            json!({ "op": "renameChat", "chatId": ROOT, "title": "Scenario chat" }),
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

fn ref_of(input: &Value) -> String {
    input["commands"][0]["opId"]
        .as_str()
        .or_else(|| input["changes"][0]["opId"].as_str())
        .unwrap_or("missing")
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

async fn run_scenario(git: bool) {
    const SETTINGS_OBJECTIVE: &str = "Build the settings page";
    const SEARCH_OBJECTIVE: &str = "Build search with pinyin";
    let fixture = Fixture::new();
    if git {
        common::init_repo(fixture.project_dir.path());
    }
    let settings_file = fixture.project_dir.path().join("settings.txt");
    let search_file = fixture.project_dir.path().join("search.txt");
    let search_file_hook = search_file.clone();
    let settings_review_gate = Arc::new(Notify::new());
    let settings_review_gate_hook = settings_review_gate.clone();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            ASK,
            vec![
                ScriptedReply::ToolCalls(vec![
                    common::tool_call(
                        "c-settings",
                        "create_task",
                        json!({
                            "objective": SETTINGS_OBJECTIVE,
                            "acceptanceCriteria": ["settings test passes"],
                        }),
                    ),
                    common::tool_call(
                        "c-search",
                        "create_task",
                        json!({
                            "objective": SEARCH_OBJECTIVE,
                            "acceptanceCriteria": ["pinyin search test passes"],
                        }),
                    ),
                ]),
                ScriptedReply::text("Dispatched both tasks."),
            ],
        )
        .with_chat_script(PROGRESS, vec![ScriptedReply::text(PROGRESS_REPLY)])
        .with_chat_script("聊天讨论一下。", vec![ScriptedReply::text("Side chat reply.")])
        .with_chat_script(
            &dispatch_prompt(SETTINGS_OBJECTIVE, &["settings test passes"]),
            vec![
                ScriptedReply::tool_call(
                    "w-settings",
                    "write",
                    json!({ "path": settings_file.display().to_string(), "content": "fixed settings\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-settings",
                    "bash",
                    json!({ "command": format!("grep -q fixed {}", settings_file.display()) }),
                ),
                ScriptedReply::text("Settings implemented and verified."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(SEARCH_OBJECTIVE, &["pinyin search test passes"]),
            vec![
                ScriptedReply::tool_call(
                    "w-search",
                    "write",
                    json!({ "path": search_file.display().to_string(), "content": "broken search\n" }),
                ),
                ScriptedReply::tool_call(
                    "b-search",
                    "bash",
                    json!({ "command": format!("grep -q fixed {}", search_file_hook.display()) }),
                ),
                ScriptedReply::text("Search claimed done."),
            ],
        )
        .with_reply_hook(move |request, reply| {
            if let Some(input) = review_input_from_request(request) {
                let failed = input["failedTests"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty());
                let is_settings = input["objective"] == json!(SETTINGS_OBJECTIVE);
                let text = if failed {
                    json!({
                        "verdict": "rework",
                        "reason": "The pinyin/search test failed; fix it and rerun.",
                        "unmet": ["Search test fails"],
                        "summary": "Search must be fixed and retested.",
                        "limits": [],
                        "evidenceRefs": [ref_of(&input)],
                    })
                    .to_string()
                } else {
                    json!({
                        "verdict": "approve",
                        "reason": "Current tests pass and match the current diff.",
                        "summary": "Verified with passing evidence.",
                        "limits": ["manual visual check remains"],
                        "evidenceRefs": [ref_of(&input)],
                    })
                    .to_string()
                };
                if is_settings && input["supplements"].as_array().is_some_and(|s| s.is_empty()) {
                    *reply = ScriptedReply::Gated {
                        gate: settings_review_gate_hook.clone(),
                        text,
                    };
                } else {
                    *reply = ScriptedReply::Text(text);
                }
                return;
            }
            let system = request.system_prompt.as_deref().unwrap_or_default();
            let trailing = trailing_text(request);
            if system.contains("executor for the task")
                && trailing.contains("independent review found defects")
            {
                let results = tool_results_after_last_user(request);
                if results == 0 {
                    *reply = ScriptedReply::tool_call(
                        "w-search-fix",
                        "write",
                        json!({ "path": search_file_hook.display().to_string(), "content": "fixed search pinyin\n" }),
                    );
                } else if results == 1 {
                    *reply = ScriptedReply::tool_call(
                        "b-search-fix",
                        "bash",
                        json!({ "command": format!("grep -q fixed {}", search_file_hook.display()) }),
                    );
                } else {
                    *reply = ScriptedReply::text("Pinyin search fixed and verified.");
                }
            }
        });
    let engine = boot(&fixture, &provider).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), ASK).await;
    let deadline = Instant::now() + WAIT;
    let tasks = loop {
        let snapshot = common::task_collection(fixture.data_dir.path(), ROOT);
        let managed: Vec<_> = snapshot
            .tasks
            .into_iter()
            .filter(|task| task.managed)
            .collect();
        if managed.len() == 2 {
            break managed;
        }
        assert!(Instant::now() < deadline, "two managed tasks never created");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let settings_id = tasks
        .iter()
        .find(|task| task.title == SETTINGS_OBJECTIVE)
        .unwrap()
        .task_id
        .clone();
    let search_id = tasks
        .iter()
        .find(|task| task.title == SEARCH_OBJECTIVE)
        .unwrap()
        .task_id
        .clone();

    // Hold the settings review until the search task has already entered
    // rework: the settings report may arrive first, the search pass only
    // after its fix is verified.
    let deadline = Instant::now() + WAIT;
    while !provider.requests().iter().any(|request| {
        review_input_from_request(request)
            .is_some_and(|input| input["objective"] == json!(SEARCH_OBJECTIVE))
    }) {
        assert!(Instant::now() < deadline, "search review never requested");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // A progress question is answered while background tasks run.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), PROGRESS).await;
    common::wait_for_transcript(&engine, ROOT, PROGRESS_REPLY).await;
    settings_review_gate.notify_one();
    let settings = wait_task(&fixture, &settings_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    let search = wait_task(&fixture, &search_id, |task| {
        task.phase == holt_proto::TaskPhase::Passed
    })
    .await;
    assert_eq!(settings.task_id, settings_id);
    assert_eq!(
        search.attempt, 1,
        "the search task reworked once: {search:?}"
    );
    assert_eq!(
        search.task_id, search_id,
        "rework kept the same task identity"
    );
    assert_eq!(
        std::fs::read_to_string(&settings_file).unwrap(),
        "fixed settings\n"
    );
    assert_eq!(
        std::fs::read_to_string(&search_file).unwrap(),
        "fixed search pinyin\n"
    );

    // An independent discussion coexists and never enters the reports /
    // overall check.
    let discussion = common::create_root_task(&engine, ROOT, "req-side", "聊天讨论一下。")
        .await
        .unwrap();
    let discussion_id = discussion["taskId"].as_str().unwrap().to_owned();
    common::wait_task(fixture.data_dir.path(), ROOT, &discussion_id, |task| {
        task.phase == holt_proto::TaskPhase::Idle
    })
    .await;

    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    let settings_reports = collection.reports_for_task(&settings_id);
    let search_reports = collection.reports_for_task(&search_id);
    assert!(
        settings_reports
            .iter()
            .any(|report| report.verdict == ReportVerdict::Approved)
    );
    assert!(
        search_reports
            .iter()
            .any(|report| report.verdict == ReportVerdict::Approved)
    );
    assert!(
        search_reports
            .iter()
            .any(|report| report.verdict == ReportVerdict::Rework)
    );
    let report_count = settings_reports.len() + search_reports.len();
    let index: Vec<_> = collection
        .timeline_index()
        .into_iter()
        .filter(|entry| entry.kind == TimelineRecordKind::TaskReport)
        .collect();
    assert_eq!(
        index.len(),
        report_count,
        "every verdict has one report index row"
    );
    let overall = common::task_command(
        &engine,
        ROOT,
        "req-overall",
        json!({ "kind": "overallCheck" }),
    )
    .await
    .unwrap();
    assert_eq!(overall["verdict"], "approved", "{overall}");
    assert_eq!(
        overall["overallItems"].as_array().map(Vec::len),
        Some(2),
        "{overall}"
    );
    let fetched = common::call_value(
        &engine,
        methods::GET_TASK_REPORT,
        json!({ "chatId": ROOT, "reportId": overall["reportId"] }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["reportId"], overall["reportId"]);
    let ledger_before: Vec<Value> = std::fs::read_to_string(
        fixture
            .data_dir
            .path()
            .join("usage")
            .join(format!("{ROOT}.jsonl")),
    )
    .unwrap()
    .lines()
    .skip(1)
    .map(|line| serde_json::from_str(line).unwrap())
    .collect();

    // Quit and reopen against the same data: task identity, reports,
    // timeline, and ledger survive; nothing re-executes on boot.
    drop(engine);
    let provider2 = ScriptedProvider::new(Vec::new()).with_chat_script(
        AFTER_REOPEN,
        vec![ScriptedReply::text("Back after reopen.")],
    );
    let engine = boot(&fixture, &provider2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        provider2.requests().len(),
        0,
        "a restart re-executed work or re-requested a model"
    );
    let reopened = common::task_collection(fixture.data_dir.path(), ROOT);
    for id in [&settings_id, &search_id] {
        let task = reopened
            .tasks
            .iter()
            .find(|task| task.task_id == *id)
            .unwrap_or_else(|| panic!("task {id} lost across restart"));
        assert_eq!(task.phase, holt_proto::TaskPhase::Passed);
    }
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    assert_eq!(
        collection.reports_for_task(&settings_id).len(),
        settings_reports.len()
    );
    assert_eq!(
        collection.reports_for_task(&search_id).len(),
        search_reports.len()
    );
    let overall_index = collection
        .timeline_index()
        .into_iter()
        .filter(|entry| entry.kind == TimelineRecordKind::OverallCheck)
        .count();
    assert_eq!(overall_index, 1, "overall check duplicated on reopen");
    let ledger_after: Vec<Value> = std::fs::read_to_string(
        fixture
            .data_dir
            .path()
            .join("usage")
            .join(format!("{ROOT}.jsonl")),
    )
    .unwrap()
    .lines()
    .skip(1)
    .map(|line| serde_json::from_str(line).unwrap())
    .collect();
    assert_eq!(
        ledger_after.len(),
        ledger_before.len(),
        "reopen changed the usage ledger"
    );
    // Ordinary chat continues after the restart.
    common::run_prompt(&engine, ROOT, &fixture.cwd(), AFTER_REOPEN).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    let reply = provider2
        .requests()
        .into_iter()
        .find(|request| trailing_text(request) == AFTER_REOPEN)
        .expect("post-restart chat request");
    let summarized = common::summarize(&reply.messages);
    assert!(
        summarized
            .iter()
            .any(|message| message.contains("Verified with passing evidence.")),
        "the reopened main chat lost its task report history: {summarized:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_scenario_project_full_flow_and_restart() {
    run_scenario(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn orchestration_scenario_no_project_full_flow_and_restart() {
    run_scenario(false).await;
}
