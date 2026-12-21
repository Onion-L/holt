//! Managed development opened from the discussion itself, over the real
//! RPC (dynamic-orchestration task 24, REQ-01/02/04/05/08; AC-02, AC-04,
//! AC-05, AC-12): the user says "implement it" in a side chat and the same
//! task — the same conversation — turns into managed development. The
//! request that does it is restricted to the user's own message; discussion
//! material, tool output, and the model's own words start nothing; an
//! ambiguous ask is clarified first; a continued investigation keeps its
//! read-only ceiling; every write waits on the real permission gate;
//! finished work waits for the user's check, which sends it back or
//! accepts it.
//!
//! Development opened, writable tasks share the workspace in a Git Project
//! and in No Project: a change on another segment lands after a re-read,
//! one on the same segment parks its task while an independent task runs
//! on, and a rewind planned before a task wrote is refused whole.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    Fixture, RecordedRequest, ScriptedProvider, ScriptedReply, create_root_task, message_id,
    next_frame, run_prompt, task_collection, task_command, transcript_snapshot,
    transcript_tool_ids, wait_for_chat_status, wait_task, watch_task_messages, watch_tasks,
};
use holt_proto::{
    ReviewVerdict, TaskAccess, TaskOutcome, TaskPhase, TaskReview, TaskSource, TaskWaitReason,
    UndoWriter,
};
use holt_rpc::{RpcError, RpcReply, RpcService, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ROOT: &str = "chat-1";
const MAIN_ASK: &str = "Plan the greeting feature";
const MAIN_REPLY: &str = "The plan: implement greet() in src/greet.rs and add a test.";
const OBJECTIVE: &str = "Implement the sidebar search box";
const DEV_OPENED: &str = "Opening development.";
/// How long a step may take before the test fails instead of hanging.
const WAIT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn path(fixture: &Fixture, relative: &str) -> std::path::PathBuf {
    fixture.project_dir.path().join(relative)
}

fn absolute(fixture: &Fixture, relative: &str) -> String {
    path(fixture, relative).display().to_string()
}

fn text_at(fixture: &Fixture, relative: &str) -> Option<String> {
    std::fs::read_to_string(path(fixture, relative)).ok()
}

fn tool(id: &str, name: &str, arguments: Value) -> ScriptedReply {
    ScriptedReply::tool_call(id, name, arguments)
}

fn write(id: &str, path: &str, content: &str) -> ScriptedReply {
    tool(id, "write", json!({ "path": path, "content": content }))
}

fn read(id: &str, path: &str) -> ScriptedReply {
    tool(id, "read", json!({ "path": path }))
}

/// The development request, with the user's message left for the reply
/// hook to cite — the entry id exists only once the engine opened the
/// turn.
fn request(objective: &str, criteria: &[&str]) -> ScriptedReply {
    tool(
        "d-1",
        "request_development",
        json!({
            "messageId": "",
            "objective": objective,
            "acceptanceCriteria": criteria,
        }),
    )
}

/// Fill a request's `messageId` with the entry id the run's instructions
/// state for the user's latest message — what a model reading its
/// instructions cites.
fn cite_user_message(request: &RecordedRequest, reply: &mut ScriptedReply) {
    let Some(system) = request.system_prompt.as_deref() else {
        return;
    };
    let Some(id) = system
        .split("The user's latest message is entry `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
    else {
        return;
    };
    let calls = match reply {
        ScriptedReply::ToolCalls(calls) | ScriptedReply::ToolCallsWithUsage { calls, .. } => calls,
        _ => return,
    };
    for call in calls.iter_mut() {
        if call.name == "request_development" && call.arguments["messageId"] == "" {
            call.arguments["messageId"] = json!(id);
        }
    }
}

/// The prompt a development run opens with, for the user's message that
/// asked for it — what the scripted run is routed by.
fn development_prompt(user_message: &str) -> String {
    holt_engine::orchestration::development::development_instruction(user_message)
}

/// A Project checkout (Git, when `git`) or a No Project folder.
fn fixture(git: bool) -> Fixture {
    let fixture = Fixture::new();
    if git {
        common::init_repo(fixture.project_dir.path());
    }
    fixture
}

/// The engine on the fixture, the test model pinned, and one root chat in
/// `fixture.cwd()` — in confirm-changes, so a task run's writes wait on the
/// user the way they would for real.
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

/// One main-chat Turn, so a side chat has a conversation to inherit.
async fn run_main_turn(engine: &holt_engine::LocalEngine, fixture: &Fixture) {
    run_prompt(engine, ROOT, &fixture.cwd(), MAIN_ASK).await;
    wait_for_chat_status(engine, ROOT, "idle").await;
}

fn record(fixture: &Fixture, task_id: &str) -> holt_proto::ChatTask {
    task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .expect("the task is registered")
}

fn task_count(fixture: &Fixture) -> usize {
    task_collection(fixture.data_dir.path(), ROOT).tasks.len()
}

/// Send a task its next input, at the record's current revision.
async fn send(
    engine: &holt_engine::LocalEngine,
    fixture: &Fixture,
    request_id: &str,
    task_id: &str,
    payload: &str,
) -> Result<Value, RpcError> {
    task_command(
        engine,
        ROOT,
        request_id,
        json!({
            "kind": "send",
            "taskId": task_id,
            "targetRevision": record(fixture, task_id).revision,
            "payload": payload,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
}

/// Accept the finished work at one revision.
async fn accept(
    engine: &holt_engine::LocalEngine,
    request_id: &str,
    task_id: &str,
    revision: u32,
) -> Result<Value, RpcError> {
    task_command(
        engine,
        ROOT,
        request_id,
        json!({
            "kind": "acceptCheck",
            "taskId": task_id,
            "targetRevision": revision,
        }),
    )
    .await
}

/// The task's tool chip and its gate, off a fresh message watch's first
/// frame; `None` while the call is not in the transcript yet.
async fn gate_of(
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) -> Option<Value> {
    let mut messages = watch_task_messages(engine, ROOT, task_id).await;
    let frame = next_frame(&mut messages).await;
    for entry in frame["reset"].as_array().unwrap_or(&Vec::new()) {
        for part in entry["parts"].as_array().unwrap_or(&Vec::new()) {
            if part["id"] == tool_call_id {
                return Some(part["gate"].clone());
            }
        }
    }
    None
}

/// Wait until the task waits behind the approval of one call, and return
/// that approval's id. The call's own chip is the observable — the
/// record's wait reason may still be the previous approval's when a
/// verdict lands.
async fn pending_approval(
    fixture: &Fixture,
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
            matches!(task.waiting_for, Some(TaskWaitReason::Approval))
        })
        .await;
        if let Some(gate) = gate_of(engine, task_id, tool_call_id).await
            && gate["state"]["kind"] == json!("pending")
        {
            return gate["id"].as_str().unwrap().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the task never asked to run {tool_call_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn verdict(engine: &holt_engine::LocalEngine, approval_id: &str, verdict: Value) {
    engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({ "approvalId": approval_id, "verdict": verdict }),
        )
        .await
        .unwrap();
}

async fn allow(
    fixture: &Fixture,
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) {
    let approval = pending_approval(fixture, engine, task_id, tool_call_id).await;
    verdict(engine, &approval, json!({ "kind": "allow" })).await;
}

async fn at_check(fixture: &Fixture, task_id: &str) -> holt_proto::ChatTask {
    wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.outcome.is_some()
    })
    .await
}

/// The latest task-list frame, once it carries `task_id`.
async fn list_frame(engine: &holt_engine::LocalEngine, task_id: &str) -> Value {
    let mut tasks = watch_tasks(engine, ROOT).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let frame = next_frame(&mut tasks).await;
        if frame["tasks"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["taskId"] == task_id))
        {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "no frame carried the task: {frame}"
        );
    }
}

/// The request whose trailing user message is exactly `prompt` — the
/// model input of that run.
fn request_for(provider: &ScriptedProvider, prompt: &str) -> RecordedRequest {
    provider
        .requests()
        .into_iter()
        .find(|request| trailing_text(request).as_deref() == Some(prompt))
        .unwrap_or_else(|| panic!("no request carried {prompt:?}"))
}

/// The user message a run was opened with — the request's trailing user
/// text.
fn trailing_text(request: &RecordedRequest) -> Option<String> {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            holt_core::ai::types::Message::User(user) => Some(user.content.text()),
            _ => None,
        })
        .map(|text| text.to_string())
}

/// The finished child document id, polled off the parent transcript
/// watch: the spawn chip's stable ref, present once the child settles.
async fn settled_doc_id(engine: &holt_engine::LocalEngine) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = transcript_snapshot(engine, ROOT).await;
        for entry in snapshot["reset"].as_array().unwrap_or(&vec![]) {
            for part in entry["parts"].as_array().unwrap_or(&vec![]) {
                if part["kind"] == "tool"
                    && part["subagentStatus"] == "done"
                    && let Some(doc) = part["subagentRef"].as_str()
                {
                    return doc.to_owned();
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "the spawn chip never settled: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// AC-04: the request is the user's alone
// ---------------------------------------------------------------------------

/// AC-04 (讨论资料不能自行触发写入): the inherited material asks for the
/// implementation outright and the user only asks a question — the run
/// writes nothing. A write is refused by the read-only surface, a
/// development request that cites anything but the user's message is
/// refused, the file never appears, and the one task stays what it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_discussion_material_cannot_start_development() {
    const QUESTION: &str = "What did we decide about greet()?";
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(
            QUESTION,
            vec![
                // A write in a read-only run: refused outright.
                write("w-0", "src/greet.rs", "export function greet() {}\n"),
                // Requests citing the inherited plan and an invented
                // entry: neither is this conversation's current user
                // message.
                tool(
                    "d-1",
                    "request_development",
                    json!({
                        "messageId": "chat-1--sub--1",
                        "objective": "Implement greet()",
                    }),
                ),
                tool(
                    "d-2",
                    "request_development",
                    json!({ "messageId": "made-up-entry", "objective": "Implement greet()" }),
                ),
                ScriptedReply::text("We planned greet() in src/greet.rs; nothing was implemented."),
            ],
        );
    let fixture = fixture(false);
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &fixture).await;

    let side = create_root_task(&engine, ROOT, "req-question", QUESTION)
        .await
        .unwrap();
    let task_id = side["taskId"].as_str().unwrap().to_owned();
    let task = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;

    assert_eq!(
        text_at(&fixture, "src/greet.rs"),
        None,
        "nothing was written"
    );
    assert!(!task.managed, "a question opens no development");
    assert_eq!(task.access, TaskAccess::Investigation);
    assert_eq!(task.revision, 1, "the record never flipped");
    assert_eq!(task_count(&fixture), 1, "one task: the discussion itself");
    assert_eq!(
        task.outcome,
        Some(TaskOutcome::Completed {
            run_id: task.run_id.clone().unwrap()
        }),
        "the read-only turn finished as itself"
    );
    // The run was offered the request — a discussion may ask — and no
    // way to write: what the model was offered is the contract it kept.
    let request = request_for(&provider, QUESTION);
    assert!(
        request
            .tool_names
            .contains(&"request_development".to_string()),
        "{:?}",
        request.tool_names
    );
    for name in ["write", "edit", "bash"] {
        assert!(
            !request.tool_names.iter().any(|mounted| mounted == name),
            "{name} was mounted for a discussion: {:?}",
            request.tool_names
        );
    }
}

/// AC-04 (直接开发; 拒绝后目标文件不变; 只有一个任务; 完成后等用户检查):
/// a direct ask in the first turn opens development — the record flips
/// while the asking run is still open, one task still, and the development
/// run opens in the same conversation behind the real gate, its approvals
/// keyed to its task and run. A denied write leaves its file untouched;
/// the finished work waits for the user's check, goes back once on the
/// user's note, and is accepted at the revision the user saw.
async fn direct_development(git: bool) {
    const ASK: &str = "Implement option 2: the sidebar search box, with a test.";
    const CRITERIA: [&str; 2] = [
        "The box filters the list as you type",
        "A test covers filtering",
    ];
    const REWORK_NOTE: &str = "Also handle an empty query.";
    const SEARCH: &str = "src/search.ts";
    const TEST: &str = "src/search.test.ts";
    const TEST_CONTENT: &str = "test('filters', () => {});\n";
    let fixture = fixture(git);
    // Keep the asking run open until we have observed its marker. The
    // development run clears it as soon as it starts.
    let finish_asking = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("Handled the empty query.")])
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(
            ASK,
            vec![
                request(OBJECTIVE, &CRITERIA),
                ScriptedReply::gated(finish_asking.clone(), DEV_OPENED),
            ],
        )
        .with_chat_script(
            &development_prompt(ASK),
            vec![
                write(
                    "w-1",
                    &absolute(&fixture, SEARCH),
                    "export function search() {}\n",
                ),
                write("w-2", &absolute(&fixture, TEST), TEST_CONTENT),
                ScriptedReply::text("Implemented the sidebar search box with a test."),
            ],
        )
        .with_reply_hook(cite_user_message);
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &fixture).await;

    let side = create_root_task(&engine, ROOT, "req-direct", ASK)
        .await
        .unwrap();
    let task_id = side["taskId"].as_str().unwrap().to_owned();
    let asking = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Running
    })
    .await;
    let asking_run = asking.run_id.clone().expect("the asking run is open");

    // The record flips first, published while the asking run is still
    // open — and it is the same task.
    let flipped = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| task.managed).await;
    assert_eq!(flipped.access, TaskAccess::Development);
    assert_eq!(flipped.objective, OBJECTIVE);
    assert_eq!(flipped.criteria, CRITERIA.map(String::from));
    assert_eq!(flipped.revision, 2, "a new objective is a new revision");
    assert_eq!(
        flipped.development_requested_in_run.as_deref(),
        Some(asking_run.as_str())
    );
    assert_eq!(
        task_count(&fixture),
        1,
        "development opens in the same task"
    );
    finish_asking.notify_one();

    // The development run is another run of the same task, behind the
    // gate: its first write waits on the user, and its approval belongs
    // to exactly this task — a verdict naming another task is refused and
    // leaves this one waiting.
    let approval = pending_approval(&fixture, &engine, &task_id, "w-1").await;
    let developing = record(&fixture, &task_id);
    assert_ne!(
        developing.run_id.as_deref(),
        Some(asking_run.as_str()),
        "the development run is a new run"
    );
    assert_eq!(developing.development_requested_in_run, None);
    let stray = match engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({
                "approvalId": approval,
                "verdict": { "kind": "allow" },
                "taskId": "some-other-task",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a verdict naming another task was accepted"),
    };
    assert!(
        matches!(stray, RpcError::Failed(_)),
        "a verdict for another task is refused: {stray}"
    );
    assert!(matches!(
        record(&fixture, &task_id).waiting_for,
        Some(TaskWaitReason::Approval)
    ));
    verdict(
        &engine,
        &approval,
        json!({ "kind": "deny", "note": "not this file" }),
    )
    .await;
    // The second write waits in turn; the denied one left nothing.
    let _ = pending_approval(&fixture, &engine, &task_id, "w-2").await;
    assert_eq!(
        text_at(&fixture, SEARCH),
        None,
        "a denied write leaves the target file unchanged"
    );
    allow(&fixture, &engine, &task_id, "w-2").await;

    // The finished work waits for the user's check — the managed summary
    // rides the list, and nothing was accepted on the task's behalf.
    let checked = at_check(&fixture, &task_id).await;
    assert_eq!(text_at(&fixture, TEST).as_deref(), Some(TEST_CONTENT));
    assert_eq!(checked.attempt, 0);
    assert_eq!(checked.review, None);
    let frame = list_frame(&engine, &task_id).await;
    let row = frame["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["taskId"] == task_id)
        .cloned()
        .unwrap();
    assert_eq!(row["phase"], "pendingCheck", "{row}");
    assert_eq!(row["managed"], true);
    assert_eq!(row["access"], "development");
    assert_eq!(row["revision"], 2);
    assert_eq!(
        row["managedSummary"],
        json!({ "objective": OBJECTIVE, "criteria": CRITERIA })
    );

    // The check is bound to the revision the user saw.
    let stale = accept(&engine, "req-stale", &task_id, 1).await;
    assert!(
        matches!(stale, Err(RpcError::Coded { ref code, .. }) if *code == holt_rpc::RpcErrorCode::StaleTask),
        "an acceptance at an old revision is refused: {stale:?}"
    );

    // "Keep revising": the note goes in as a supplement and a rework pass
    // runs on the same objective, then the work is back at the check.
    let sent = send(&engine, &fixture, "req-rework", &task_id, REWORK_NOTE)
        .await
        .unwrap();
    // The driver can already have advanced past Reworking by the next read.
    assert_eq!(sent["task"]["phase"], "reworking");
    assert_eq!(sent["task"]["attempt"], 1);
    assert_eq!(sent["task"]["revision"], 2, "the objective stands");
    let again = at_check(&fixture, &task_id).await;
    assert_eq!(again.attempt, 1);
    assert_ne!(again.run_id, checked.run_id, "the pass was its own run");
    assert!(
        provider.requests().iter().any(|request| {
            trailing_text(request)
                .is_some_and(|text| text != REWORK_NOTE && text.contains(REWORK_NOTE))
        }),
        "the rework run read the user's note as a supplement"
    );

    // A lost receipt replayed after the pass must not start another one.
    let replay = send(&engine, &fixture, "req-rework", &task_id, REWORK_NOTE)
        .await
        .unwrap();
    assert_eq!(replay["inputId"], sent["inputId"]);
    assert_eq!(record(&fixture, &task_id), again);

    // "Confirm done": accepted once, at the checked revision.
    accept(&engine, "req-accept", &task_id, 2).await.unwrap();
    let passed = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Passed
    })
    .await;
    assert_eq!(
        passed.review,
        Some(TaskReview {
            revision: 2,
            verdict: ReviewVerdict::Approve,
        })
    );
    assert_eq!(task_count(&fixture), 1);
    assert!(
        accept(&engine, "req-again", &task_id, 2).await.is_err(),
        "a settled check accepts nothing twice"
    );
}

/// AC-04 (含糊时先提问; 讨论转开发): the discussion answers a question and
/// stays read-only; an ambiguous ask is clarified on a question card
/// before anything opens; the user's explicit "implement it" — a later
/// message of the same task — opens development in that task, behind the
/// gate, and the finished work waits for the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_a_discussion_turns_into_development_on_the_users_word() {
    const DISCUSS: &str = "Where should the search box go?";
    const VAGUE: &str = "What about option 2?";
    const QUESTION: &str = "Do you want me to implement option 2?";
    const NO: &str = "No, keep discussing";
    const IMPLEMENT: &str = "Go with option 2 — implement it.";
    const BOX: &str = "src/search.ts";
    const BOX_CONTENT: &str = "export function search() {}\n";
    let fixture = fixture(false);
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(
            DISCUSS,
            vec![ScriptedReply::text("Top-right of the settings header.")],
        )
        .with_chat_script(
            VAGUE,
            vec![tool(
                "q-1",
                "ask_user",
                json!({ "questions": [{
                    "question": QUESTION,
                    "options": ["Yes, implement it", NO],
                }] }),
            )],
        )
        .with_chat_script(
            // The answer arrives as the task's next message.
            &format!("To your question \"{QUESTION}\": {NO}"),
            vec![ScriptedReply::text("Understood — nothing is implemented.")],
        )
        .with_chat_script(
            IMPLEMENT,
            vec![
                request(OBJECTIVE, &["The list filters as you type"]),
                ScriptedReply::text(DEV_OPENED),
            ],
        )
        .with_chat_script(
            &development_prompt(IMPLEMENT),
            vec![
                write("w-1", &absolute(&fixture, BOX), BOX_CONTENT),
                ScriptedReply::text("Implemented the sidebar search box."),
            ],
        )
        .with_reply_hook(cite_user_message);
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &fixture).await;

    let side = create_root_task(&engine, ROOT, "req-discuss", DISCUSS)
        .await
        .unwrap();
    let task_id = side["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(!record(&fixture, &task_id).managed);

    // An ambiguous ask is a question, not a development request.
    send(&engine, &fixture, "req-vague", &task_id, VAGUE)
        .await
        .unwrap();
    let asking = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Question { .. }))
    })
    .await;
    let Some(TaskWaitReason::Question { card_id }) = asking.waiting_for.clone() else {
        unreachable!("parked on its card");
    };
    assert!(!asking.managed, "the ambiguous ask opened nothing");
    engine
        .handle(
            methods::SETTLE_QUESTION,
            json!({
                "chatId": ROOT,
                "cardId": card_id,
                "taskId": task_id,
                "choices": [NO],
            }),
        )
        .await
        .unwrap();
    wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(!record(&fixture, &task_id).managed);
    assert_eq!(text_at(&fixture, BOX), None);

    // The user's word opens development — in this task.
    send(&engine, &fixture, "req-implement", &task_id, IMPLEMENT)
        .await
        .unwrap();
    let flipped = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| task.managed).await;
    assert_eq!(flipped.objective, OBJECTIVE);
    assert_eq!(flipped.revision, 2);
    assert_eq!(task_count(&fixture), 1, "the same task, turned");
    allow(&fixture, &engine, &task_id, "w-1").await;
    at_check(&fixture, &task_id).await;
    assert_eq!(text_at(&fixture, BOX).as_deref(), Some(BOX_CONTENT));
}

/// AC-04 (旧调查只读): a finished investigation's continuation keeps the
/// ceiling of its verified role — no development request is offered, a
/// forged one is refused, and a write is refused outright.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_an_old_investigation_keeps_its_read_only_ceiling() {
    const ASK: &str = "Delegate the investigation";
    const BRIEF: &str = "Investigate the module";
    const FINDINGS: &str = "Child findings: the samples live in the auth module";
    const FIRST_ASK: &str = "Implement the search box now.";
    const BOX: &str = "src/search.ts";
    let provider = ScriptedProvider::new(vec![
        tool(
            "spawn-1",
            "Agent",
            json!({
                "subagent_type": "explorer",
                "description": "Inspect assigned files",
                "prompt": BRIEF,
            }),
        ),
        ScriptedReply::text("Parent done"),
    ])
    .with_chat_script(BRIEF, vec![ScriptedReply::text(FINDINGS)])
    .with_chat_script(
        FIRST_ASK,
        vec![
            write("w-0", BOX, "export function search() {}\n"),
            request(OBJECTIVE, &[]),
            ScriptedReply::text("I can only investigate; nothing was implemented."),
        ],
    )
    .with_reply_hook(cite_user_message);
    let fixture = fixture(false);
    let engine = boot(&fixture, &provider).await;
    run_prompt(&engine, ROOT, &fixture.cwd(), ASK).await;
    wait_for_chat_status(&engine, ROOT, "idle").await;
    let doc = settled_doc_id(&engine).await;

    let created = common::call_value(
        &engine,
        methods::CREATE_CHAT_TASK,
        json!({
            "chatId": ROOT,
            "requestId": "req-legacy",
            "source": { "kind": "legacyChild", "docId": doc },
            "message": FIRST_ASK,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
    .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let task = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;

    assert_eq!(task.source, TaskSource::LegacyChild { doc_id: doc });
    assert_eq!(task.access, TaskAccess::Investigation, "the ceiling stands");
    assert!(!task.managed);
    assert_eq!(task.revision, 1);
    assert_eq!(text_at(&fixture, BOX), None, "nothing was written");
    assert_eq!(task_count(&fixture), 1);
    let request = request_for(&provider, FIRST_ASK);
    assert!(
        !request
            .tool_names
            .contains(&"request_development".to_string()),
        "a continued investigation is offered no way to development: {:?}",
        request.tool_names
    );
    for name in ["write", "edit", "bash"] {
        assert!(!request.tool_names.iter().any(|mounted| mounted == name));
    }
}

// ---------------------------------------------------------------------------
// AC-05 / AC-12: writable tasks on one workspace
// ---------------------------------------------------------------------------

const SETTINGS: &str = "settings.toml";
const ORIGINAL: &str = "port = 8080\ndebug = true\nlog = \"info\"\n";
const WITHOUT_DEBUG: &str = "port = 8080\nlog = \"info\"\n";
const PORT_MOVED: &str = "port = 9090\nlog = \"info\"\n";
const BOTH_KEPT: &str = "port = 9090\ndebug = false\nlog = \"info\"\n";

const KEEPER_ASK: &str = "Keep the debug setting and turn it off.";
const REMOVER_ASK: &str = "Remove the debug setting.";
const PORTER_ASK: &str = "Move the port to 9090.";
const THIRD_ASK: &str = "Write the notes file.";

fn disk(fixture: &Fixture) -> String {
    std::fs::read_to_string(path(fixture, SETTINGS)).expect("the settings read back")
}

/// Open a side chat that asks for development outright: the first turn
/// requests it, the development run follows the script.
fn development_provider(scripts: Vec<(&str, Vec<ScriptedReply>)>) -> ScriptedProvider {
    let mut provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)]);
    for (ask, development) in scripts {
        let title = ask.trim_end_matches('.').to_owned();
        provider = provider
            .with_chat_script(
                ask,
                vec![request(&title, &[]), ScriptedReply::text(DEV_OPENED)],
            )
            .with_chat_script(&development_prompt(ask), development);
    }
    provider.with_reply_hook(cite_user_message)
}

/// AC-05/AC-12 (双任务写入; 同文件不同段重读; 同段互斥暂停; 独立任务仍可推进):
/// in a Git Project and in No Project, three development tasks change one
/// file. A change on another segment than the one that moved is refused
/// stale with nothing recorded and lands after a re-read; a change on the
/// same segment as another task's is refused with the conflict on record
/// and, made again, parks its task with its slot free — while an
/// independent task finishes under a one-run ceiling — until the user's
/// ruling lands it on the current content, once.
async fn two_tasks_share_the_workspace(git: bool) {
    let fixture = fixture(git);
    std::fs::write(path(&fixture, SETTINGS), ORIGINAL).unwrap();
    let settings = absolute(&fixture, SETTINGS);
    let marker = absolute(&fixture, "keeper-marker.txt");
    let notes = absolute(&fixture, "third-notes.txt");
    let provider = development_provider(vec![
        (
            KEEPER_ASK,
            vec![
                read("r-1", &settings),
                write("w-1", &marker, "here\n"),
                tool(
                    "e-1",
                    "edit",
                    json!({ "path": settings, "edits": [{
                            "oldText": "debug = true", "newText": "debug = false"
                        }] }),
                ),
                read("r-2", &settings),
                tool(
                    "e-2",
                    "edit",
                    json!({ "path": settings, "edits": [{
                            "oldText": "log = \"info\"",
                            "newText": "debug = false\nlog = \"info\""
                        }] }),
                ),
                ScriptedReply::text("The setting is kept and off."),
            ],
        ),
        (
            REMOVER_ASK,
            vec![
                read("r-1", &settings),
                tool(
                    "e-1",
                    "edit",
                    json!({ "path": settings, "edits": [{
                            "oldText": "debug = true\n", "newText": ""
                        }] }),
                ),
                ScriptedReply::text("Removed the setting."),
            ],
        ),
        (
            PORTER_ASK,
            vec![
                read("r-1", &settings),
                tool(
                    "e-1",
                    "edit",
                    json!({ "path": settings, "edits": [{
                            "oldText": "port = 8080", "newText": "port = 9090"
                        }] }),
                ),
                read("r-2", &settings),
                tool(
                    "e-2",
                    "edit",
                    json!({ "path": settings, "edits": [{
                            "oldText": "port = 8080", "newText": "port = 9090"
                        }] }),
                ),
                ScriptedReply::text("Moved the port."),
            ],
        ),
        (
            THIRD_ASK,
            vec![
                write("w-1", &notes, "notes\n"),
                ScriptedReply::text("Notes written."),
            ],
        ),
    ]);
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &fixture).await;
    task_command(
        &engine,
        ROOT,
        "req-limit",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();

    // Three tasks read the same version, then each waits behind a gate.
    let keeper = create_root_task(&engine, ROOT, "req-keeper", KEEPER_ASK)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    pending_approval(&fixture, &engine, &keeper, "w-1").await;
    let remover = create_root_task(&engine, ROOT, "req-remover", REMOVER_ASK)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    pending_approval(&fixture, &engine, &remover, "e-1").await;
    let porter = create_root_task(&engine, ROOT, "req-porter", PORTER_ASK)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    pending_approval(&fixture, &engine, &porter, "e-1").await;
    assert_eq!(disk(&fixture), ORIGINAL, "each task only read so far");
    assert_eq!(task_count(&fixture), 3);

    // The removal lands.
    allow(&fixture, &engine, &remover, "e-1").await;
    at_check(&fixture, &remover).await;
    assert_eq!(disk(&fixture), WITHOUT_DEBUG);

    // A change on another segment: refused stale once the file moved,
    // with nothing recorded, and landed after a re-read.
    allow(&fixture, &engine, &porter, "e-1").await;
    pending_approval(&fixture, &engine, &porter, "e-2").await;
    let frame = list_frame(&engine, &porter).await;
    assert!(
        frame["conflicts"]
            .as_array()
            .is_none_or(|cards| cards.iter().all(|card| card["taskId"] != porter)),
        "a change on another segment records no conflict: {}",
        frame["conflicts"]
    );
    allow(&fixture, &engine, &porter, "e-2").await;
    at_check(&fixture, &porter).await;
    assert_eq!(disk(&fixture), PORT_MOVED, "the re-read change landed");

    // The keeper's change from the version it read: refused with the
    // conflict on record; made again after a re-read, it parks the task.
    allow(&fixture, &engine, &keeper, "w-1").await;
    allow(&fixture, &engine, &keeper, "e-1").await;
    pending_approval(&fixture, &engine, &keeper, "e-2").await;
    allow(&fixture, &engine, &keeper, "e-2").await;
    let parked = wait_task(fixture.data_dir.path(), ROOT, &keeper, |task| {
        task.phase == TaskPhase::Waiting
            && matches!(task.waiting_for, Some(TaskWaitReason::Conflict))
    })
    .await;
    assert!(
        std::fs::exists(path(&fixture, "keeper-marker.txt")).unwrap(),
        "the keeper's unrelated write landed"
    );
    assert_eq!(
        disk(&fixture),
        PORT_MOVED,
        "nothing was written over the others"
    );
    let frame = list_frame(&engine, &keeper).await;
    let card = frame["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["taskId"] == keeper)
        .cloned()
        .expect("the keeper's conflict rides the list");
    assert_eq!(card["waiting"], true, "{card}");
    let conflict_id = card["id"].as_str().unwrap().to_owned();

    // While the keeper is parked — its slot given back — an independent
    // task runs to the end under the one-run ceiling.
    let third = create_root_task(&engine, ROOT, "req-third", THIRD_ASK)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    allow(&fixture, &engine, &third, "w-1").await;
    at_check(&fixture, &third).await;
    assert_eq!(
        std::fs::read_to_string(path(&fixture, "third-notes.txt")).unwrap(),
        "notes\n"
    );
    assert_eq!(
        record(&fixture, &keeper).phase,
        TaskPhase::Waiting,
        "the disputed change still waits for the user"
    );

    // The ruling lands it once, on the current content.
    let ruled = task_command(
        &engine,
        ROOT,
        "req-rule",
        json!({
            "kind": "resolveConflict",
            "taskId": keeper,
            "targetRevision": parked.revision,
            "conflictId": conflict_id,
            "ruling": "takeMine",
        }),
    )
    .await
    .unwrap();
    assert_eq!(ruled["ruled"]["applied"], true, "{ruled}");
    at_check(&fixture, &keeper).await;
    assert_eq!(disk(&fixture), BOTH_KEPT, "both requirements stand");
}

/// AC-12 (交叉修改的回退拒绝): a rewind planned before a development task
/// wrote is refused whole at the confirm — nothing partially deleted, and
/// the refusal names the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_a_rewind_after_a_task_wrote_is_refused_whole() {
    const WORK_ASK: &str = "write the two files";
    const TASK_ASK: &str = "Rewrite a.txt with a greeting.";
    let fixture = fixture(true);
    let a = absolute(&fixture, "a.txt");
    let b = absolute(&fixture, "b.txt");
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            WORK_ASK,
            vec![
                write("w-1", &a, "one\n"),
                write("w-2", &b, "two\n"),
                ScriptedReply::text("done"),
            ],
        )
        .with_chat_script(
            TASK_ASK,
            vec![
                request("Rewrite a.txt with a greeting", &[]),
                ScriptedReply::text(DEV_OPENED),
            ],
        )
        .with_chat_script(
            &development_prompt(TASK_ASK),
            vec![
                read("r-1", &a),
                write("w-1", &a, "hello from the task\n"),
                ScriptedReply::text("Rewrote a.txt."),
            ],
        )
        .with_reply_hook(cite_user_message);
    let engine = boot(&fixture, &provider).await;
    // Full access on the root: the task inherits the snapshot and its
    // write needs no approval — the cross change is the point here.
    engine
        .handle(
            methods::MUTATE,
            json!({ "op": "setChatPermissionMode", "chatId": ROOT, "mode": "full-access" }),
        )
        .await
        .unwrap();
    run_prompt(&engine, ROOT, &fixture.cwd(), WORK_ASK).await;
    wait_for_chat_status(&engine, ROOT, "idle").await;
    assert_eq!(text_at(&fixture, "a.txt").as_deref(), Some("one\n"));

    // The plan is clean.
    let RpcReply::Value(plan) = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            json!({ "chatId": ROOT, "messageId": message_id(WORK_ASK) }),
        )
        .await
        .unwrap()
    else {
        panic!("unary reply")
    };
    let plan: holt_proto::RewindReply = serde_json::from_value(plan).unwrap();
    assert!(plan.conflicts.is_empty() && !plan.applied, "{plan:?}");
    assert_eq!(plan.files.len(), 2, "{plan:?}");

    // A development task writes a file the cut would put back.
    let task_id = create_root_task(&engine, ROOT, "req-task", TASK_ASK)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    at_check(&fixture, &task_id).await;
    assert_eq!(
        text_at(&fixture, "a.txt").as_deref(),
        Some("hello from the task\n")
    );
    let task_before = transcript_snapshot(&engine, &task_id).await;

    // The confirm re-checks and refuses: nothing written, nothing cut.
    let RpcReply::Value(refused) = engine
        .handle(
            methods::CONFIRM_REWIND,
            json!({ "chatId": ROOT, "planId": plan.plan_id }),
        )
        .await
        .unwrap()
    else {
        panic!("unary reply")
    };
    let refused: holt_proto::RewindReply = serde_json::from_value(refused).unwrap();
    assert!(!refused.applied, "{refused:?}");
    assert_eq!(
        refused.conflicts,
        vec![holt_proto::RewindConflict {
            path: "a.txt".into(),
            reason: holt_proto::RewindConflictReason::Changed,
            by: Some(UndoWriter::Task {
                task_id: task_id.clone(),
                title: Some("Side conversation".into()),
            }),
        }],
        "{refused:?}"
    );
    assert_eq!(
        text_at(&fixture, "a.txt").as_deref(),
        Some("hello from the task\n")
    );
    assert_eq!(text_at(&fixture, "b.txt").as_deref(), Some("two\n"));
    let main = transcript_snapshot(&engine, ROOT).await;
    let ids = transcript_tool_ids(&main);
    assert!(
        ids.iter().any(|id| id == "w-1") && ids.iter().any(|id| id == "w-2"),
        "the main chat's history is untouched: {ids:?}"
    );
    assert_eq!(
        transcript_snapshot(&engine, &task_id).await,
        task_before,
        "the task's history is untouched"
    );
    assert!(
        !fixture
            .data_dir
            .path()
            .join("checkpoints")
            .join(ROOT)
            .join("rewind.json")
            .exists(),
        "a refused confirm writes no rewind record"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_a_direct_request_opens_managed_development_in_a_project() {
    direct_development(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_a_direct_request_opens_managed_development_without_a_project() {
    direct_development(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_two_development_tasks_share_a_project_workspace() {
    two_tasks_share_the_workspace(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_development_two_development_tasks_share_a_no_project_workspace() {
    two_tasks_share_the_workspace(false).await;
}
