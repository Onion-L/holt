//! A new task opened from another task of the same main chat
//! (dynamic-orchestration task 25, REQ-04/06; AC-06): `CreateChatTask` with
//! the `task` source inherits the source task's OWN conversation — a
//! running source contributes everything it completed and none of what is
//! still open — and never the background that source inherited, so
//! snapshots do not nest. The new task is a peer: a fresh identity and
//! cancel token, user-created and read-only by default, with the source's
//! requirements version as its lineage. The user may pick any task of the
//! root as a source (an independent discussion is shared by that choice
//! alone); the model cannot read one at all. A source that is not this
//! root's is refused before anything is read, a retried create returns the
//! task its first attempt minted, and only a fresh requestId mints another
//! peer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{
    Fixture, RecordedRequest, ScriptedProvider, ScriptedReply, call_value, create_root_task,
    next_frame, run_prompt, task_collection, task_command, wait_for_chat_status, wait_task,
    watch_tasks,
};
use holt_proto::{TaskAccess, TaskCreator, TaskOutcome, TaskPhase, TaskSource, TaskWaitReason};
use holt_rpc::{RpcError, RpcService, methods};
use serde_json::{Value, json};

use crate::common;

const ROOT: &str = "chat-1";
const OTHER: &str = "chat-2";
const MAIN_ASK: &str = "Plan the greeting feature";
const MAIN_REPLY: &str = "The plan: implement greet() in src/greet.rs and add a test.";
const OTHER_ASK: &str = "Where does the app start?";
const DEV_OPENED: &str = "Opening development.";
/// How long a step may take before the test fails instead of hanging.
const WAIT: Duration = Duration::from_secs(30);
/// How long "nothing arrives" waits before passing — the bounded absence
/// window (the terminal-event module's shape).
const NO_EVENT: Duration = Duration::from_millis(300);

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
/// state for the user's latest message, and a `read_chat` call's
/// placeholder link with the one the test queued for its id.
fn fill_from_the_request(
    links: &Arc<Mutex<HashMap<String, String>>>,
) -> impl Fn(&RecordedRequest, &mut ScriptedReply) + Send + Sync + 'static {
    let links = Arc::clone(links);
    move |request: &RecordedRequest, reply: &mut ScriptedReply| {
        let instruction_id = request.system_prompt.as_deref().and_then(|system| {
            system
                .split("The user's latest message is entry `")
                .nth(1)
                .and_then(|rest| rest.split('`').next())
                .map(str::to_owned)
        });
        let calls = match reply {
            ScriptedReply::ToolCalls(calls) | ScriptedReply::ToolCallsWithUsage { calls, .. } => {
                calls
            }
            _ => return,
        };
        for call in calls.iter_mut() {
            if call.name == "request_development"
                && call.arguments["messageId"] == ""
                && let Some(id) = &instruction_id
            {
                call.arguments["messageId"] = json!(id);
            }
            if call.name == "read_chat"
                && call.arguments["url"] == "placeholder"
                && let Some(url) = links.lock().unwrap().get(&call.id)
            {
                call.arguments["url"] = json!(url);
            }
        }
    }
}

/// The prompt a development run opens with, for the user's message that
/// asked for it — what a scripted run is routed by.
fn development_prompt(user_message: &str) -> String {
    holt_engine::orchestration::development::development_instruction(user_message)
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
    project_chat(&engine, ROOT, &fixture.cwd()).await;
    engine
}

/// A second Project chat beside the first, in the same fixture directory.
async fn project_chat(engine: &holt_engine::LocalEngine, chat_id: &str, cwd: &str) {
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat",
                "chatId": chat_id,
                "cwd": cwd,
                "config": {
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                },
            }),
        )
        .await
        .unwrap();
}

/// One main-chat Turn: the send, then the Turn's own requests — the
/// precondition for anything that reads the chat — then its settle.
async fn run_main_turn(
    engine: &holt_engine::LocalEngine,
    provider: &ScriptedProvider,
    fixture: &Fixture,
    ask: &str,
    requests: usize,
) {
    run_prompt(engine, ROOT, &fixture.cwd(), ask).await;
    wait_requests_for(provider, ask, requests).await;
    wait_for_chat_status(engine, ROOT, "idle").await;
}

fn record(fixture: &Fixture, root: &str, task_id: &str) -> holt_proto::ChatTask {
    task_collection(fixture.data_dir.path(), root)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .expect("the task is registered")
}

/// `CreateChatTask` with a `task` source — a new task from `source`.
async fn create_peer(
    engine: &holt_engine::LocalEngine,
    chat: &str,
    request_id: &str,
    source: &str,
    message: &str,
    title: &str,
) -> Result<Value, RpcError> {
    call_value(
        engine,
        methods::CREATE_CHAT_TASK,
        json!({
            "chatId": chat,
            "requestId": request_id,
            "source": {"kind": "task", "taskId": source},
            "message": message,
            "title": title,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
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

/// Every request so far whose run opened with `prompt`, in arrival order.
fn requests_for(provider: &ScriptedProvider, prompt: &str) -> Vec<RecordedRequest> {
    provider
        .requests()
        .into_iter()
        .filter(|request| trailing_text(request).as_deref() == Some(prompt))
        .collect()
}

/// Wait until the run `prompt` opened has reached the model at least
/// `count` times, and return its requests.
async fn wait_requests_for(provider: &ScriptedProvider, prompt: &str, count: usize) {
    let deadline = Instant::now() + WAIT;
    while requests_for(provider, prompt).len() < count {
        assert!(
            Instant::now() < deadline,
            "the run {prompt:?} never reached the model {count} time(s); saw {} requests",
            provider.requests().len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The directory the executor reports working in — the system prompt opens
/// `…working in <cwd>. You have <tools>…`.
fn cwd_in_prompt(request: &RecordedRequest) -> Option<String> {
    request
        .system_prompt
        .clone()
        .unwrap_or_default()
        .split("working in ")
        .nth(1)
        .and_then(|rest| rest.split(". You have ").next())
        .map(str::to_owned)
}

/// The request's message list as comparable strings.
fn summarized(request: &RecordedRequest) -> Vec<String> {
    common::summarize(&request.messages)
}

/// The chat rows the UI's chat list renders — the "no new ordinary chat"
/// observable.
async fn chat_ids(engine: &holt_engine::LocalEngine) -> Vec<String> {
    let holt_rpc::RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    let frame = next_frame(&mut chats).await;
    frame
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The chats the ordinary Session list holds rows for.
async fn session_chat_ids(engine: &holt_engine::LocalEngine) -> Vec<String> {
    let holt_rpc::RpcReply::Stream(mut sessions) = engine
        .handle(methods::WATCH_SESSIONS, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchSessions did not return a stream");
    };
    let frame = next_frame(&mut sessions).await;
    let mut ids: Vec<String> = frame
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["chatId"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

/// Wait until the task waits behind the approval of one call, and return
/// that approval's id.
async fn pending_approval(
    fixture: &Fixture,
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) -> String {
    wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    let deadline = Instant::now() + WAIT;
    loop {
        let mut messages = common::watch_task_messages(engine, ROOT, task_id).await;
        let frame = next_frame(&mut messages).await;
        for entry in frame["reset"].as_array().unwrap_or(&Vec::new()) {
            for part in entry["parts"].as_array().unwrap_or(&Vec::new()) {
                if part["id"] == tool_call_id && part["gate"]["state"]["kind"] == json!("pending") {
                    return part["gate"]["id"].as_str().unwrap().to_owned();
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "the task never asked to run {tool_call_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------
// AC-06: a running source
// ---------------------------------------------------------------------------

/// AC-06 (the user's operation; REQ-06 继承已有信息): the source has just
/// read a constraint and its next tool is still waiting when the new task
/// opens. The new task cites the constraint, the open call rides as a state
/// note and is never replayed, the new task runs in the root's directory
/// and outlives a stop of its source, and the source's own tool never ran
/// twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_a_running_sources_findings_are_inherited_its_open_tool_is_never_replayed_and_the_new_task_outlives_its_stop()
 {
    const ASK: &str = "Implement option 2: the sidebar search box, with a test.";
    const CRITERIA: [&str; 1] = ["The box filters the list as you type"];
    const OBJECTIVE: &str = "Implement the sidebar search box";
    const NOTES: &str = "constraints.txt";
    const CONSTRAINT: &str = "UNIQUE-CONSTRAINT config keys are lowercase";
    const SEARCH: &str = "search.ts";
    const PEER_ASK: &str = "Add a compatibility test for the old config.";
    const PEER_TITLE: &str = "Compatibility tests";

    let release = Arc::new(tokio::sync::Notify::new());
    let links = Arc::new(Mutex::new(HashMap::new()));
    let fixture = Fixture::new();
    std::fs::write(path(&fixture, NOTES), format!("{CONSTRAINT}\n")).unwrap();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(
            ASK,
            vec![
                request(OBJECTIVE, &CRITERIA),
                ScriptedReply::text(DEV_OPENED),
            ],
        )
        .with_chat_script(
            &development_prompt(ASK),
            vec![
                read("a-read", &absolute(&fixture, NOTES)),
                // The write parks behind the confirm-changes gate: the
                // source's next tool, still open when the new task opens.
                write(
                    "a-write",
                    &absolute(&fixture, SEARCH),
                    "export function search() {}\n",
                ),
                ScriptedReply::text("Implemented the sidebar search box."),
            ],
        )
        .with_chat_script(
            PEER_ASK,
            // Held back until the test releases it: the new task is still
            // running when its source is stopped.
            vec![ScriptedReply::gated(
                Arc::clone(&release),
                "The compatibility test is mapped out.",
            )],
        )
        .with_reply_hook(fill_from_the_request(&links));
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &provider, &fixture, MAIN_ASK, 1).await;

    // The source: a discussion that turns into managed development.
    let side = create_root_task(&engine, ROOT, "req-a", ASK).await.unwrap();
    let source_id = side["taskId"].as_str().unwrap().to_owned();
    let approval = pending_approval(&fixture, &engine, &source_id, "a-write").await;
    let source = record(&fixture, ROOT, &source_id);
    assert_eq!(source.phase, TaskPhase::Waiting);
    assert!(source.managed, "the source is managed development");
    let source_title = source.title.clone();
    let source_revision = source.revision;
    let requests_before = provider.requests().len();

    // The new task opens while the source's write waits.
    let created = create_peer(&engine, ROOT, "req-c", &source_id, PEER_ASK, PEER_TITLE)
        .await
        .expect("a running source is no reason to refuse");
    assert_eq!(created["created"], true, "{created}");
    assert_eq!(created["revision"], 1);
    assert_eq!(
        created["sourceBoundary"]["source"],
        json!({"kind": "task", "taskId": source_id}),
        "{created}"
    );
    assert!(
        created["sourceBoundary"]["capturedAt"].as_i64().is_some(),
        "{created}"
    );
    assert!(
        created["sourceBoundary"]["sourceMessages"]
            .as_u64()
            .unwrap()
            >= 5,
        "the boundary counts the source's own History: {}",
        created["sourceBoundary"]
    );
    // The one thing the capture found open is reported by kind.
    assert_eq!(
        created["sourceBoundary"]["notices"],
        json!([{"kind": "suspended", "calls": 1}]),
        "{created}"
    );
    let peer_id = created["taskId"].as_str().unwrap().to_owned();
    assert_ne!(peer_id, source_id, "a new task, not the source");

    // The new task's first request: the source's findings and its contract,
    // the open call as a state note, nothing dangling, and the root's
    // directory — with the read-only surface alone.
    wait_requests_for(&provider, PEER_ASK, 1).await;
    let request = requests_for(&provider, PEER_ASK).remove(0);
    let messages = summarized(&request);
    let all = messages.join("\n");
    assert_eq!(
        cwd_in_prompt(&request).as_deref(),
        Some(fixture.cwd().as_str())
    );
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.starts_with("toolresult:a-read:"))
            .count(),
        1,
        "the read result rode exactly once: {all}"
    );
    assert!(
        all.contains(CONSTRAINT),
        "the constraint is inherited: {all}"
    );
    assert!(
        !messages
            .iter()
            .any(|message| message.contains("toolcall:a-write")),
        "the open write must not be inherited as a call: {all}"
    );
    assert!(
        messages.iter().any(|message| message
            .contains("cut off while its \"write\" tool call was still open")
            && message.contains("Nothing here re-runs")),
        "the open call is described as a state note: {all}"
    );
    assert!(
        all.contains(&format!("About the source task \"{source_title}\""))
            && all.contains("a managed task of the same main chat")
            && all.contains("waiting when this was captured")
            && all.contains(&format!("objective: {OBJECTIVE}"))
            && all.contains(&format!("- {}", CRITERIA[0])),
        "the source card names what the source published: {all}"
    );
    assert!(
        all.contains("Inherited context")
            && all.contains(&format!(
                "first recorded in task {source_id} of the same main chat"
            )),
        "the background is marked as the source task's own material: {all}"
    );
    assert!(
        !all.contains(MAIN_REPLY),
        "the source's own inherited background does not nest: {all}"
    );
    for name in ["write", "edit", "bash"] {
        assert!(
            !request.tool_names.iter().any(|mounted| mounted == name),
            "{name} was mounted for the new task: {:?}",
            request.tool_names
        );
    }
    // The turn's one standing read of its source (按需提供最新主任务和受管
    // 进展): the source's wait as it is now, and the main chat's state.
    let system = request.system_prompt.as_deref().unwrap_or_default();
    assert!(
        system.contains(&format!(
            "This task was opened from “{source_title}”, a managed task of the same main chat. \
             At the start of this turn that task was waiting for an approval and the main chat \
             itself was not running."
        )),
        "the prompt states where the source stands: {system}"
    );

    // The record: a user-created, unmanaged, read-only peer of its source,
    // with the source's requirements version as its lineage.
    let peer = wait_task(fixture.data_dir.path(), ROOT, &peer_id, |task| {
        task.phase == TaskPhase::Running
    })
    .await;
    assert_eq!(
        peer.source,
        TaskSource::Task {
            task_id: source_id.clone()
        }
    );
    assert_eq!(peer.source_revision, source_revision);
    assert_eq!(peer.title, PEER_TITLE);
    assert_eq!(peer.created_by, TaskCreator::User);
    assert_eq!(peer.access, TaskAccess::Investigation);
    assert!(
        !peer.managed,
        "a new task from a managed source starts independent"
    );

    // The source is stopped mid-write. Its open tool is retired with it —
    // the file never appears, and a late verdict finds no approval.
    let stopped = task_command(
        &engine,
        ROOT,
        "req-stop-a",
        json!({"kind": "stop", "taskId": source_id, "targetRevision": source_revision}),
    )
    .await
    .unwrap();
    assert_eq!(stopped["task"]["phase"], "stopped", "{stopped}");
    assert_eq!(
        text_at(&fixture, SEARCH),
        None,
        "the source's write never ran"
    );
    let late = match engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({ "approvalId": approval, "verdict": { "kind": "allow" } }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a stopped source kept its approval"),
    };
    assert!(
        late.to_string().contains("not found") || late.to_string().contains("unknown"),
        "the approval is gone with the stop: {late}"
    );

    // The new task was running through the stop and is running still: the
    // source's cancel reached nothing of its own.
    assert_eq!(
        record(&fixture, ROOT, &peer_id).phase,
        TaskPhase::Running,
        "stopping the source does not stop the new task"
    );

    // Released, it finishes as itself.
    release.notify_one();
    let finished = wait_task(fixture.data_dir.path(), ROOT, &peer_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert_eq!(
        finished.outcome,
        Some(TaskOutcome::Completed {
            run_id: finished.run_id.clone().unwrap()
        })
    );
    assert_eq!(record(&fixture, ROOT, &source_id).phase, TaskPhase::Stopped);
    assert_eq!(
        text_at(&fixture, SEARCH),
        None,
        "nothing replayed the write"
    );
    let tasks = task_collection(fixture.data_dir.path(), ROOT).tasks;
    assert_eq!(tasks.len(), 2, "the source and its peer, nothing else");
    assert_eq!(chat_ids(&engine).await, vec![ROOT.to_owned()]);
    assert!(
        provider.requests().len() > requests_before,
        "the new task reached the model"
    );
}

// ---------------------------------------------------------------------------
// What is shared, and by whom
// ---------------------------------------------------------------------------

/// AC-03/AC-06 (模型偷读独立讨论被拒绝): a settled discussion is shared
/// only by the user's own choice of it as a source. The main chat's model
/// cannot read it — a `read_chat` on the task answers "not found" and its
/// text never reaches a main request — and neither can another task's
/// model; when the USER opens a new task from it, its conversation rides,
/// the source's own inherited background does not, and no task joins the
/// ordinary chat or Session lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_a_settled_discussion_is_shared_by_the_users_choice_alone_never_by_a_models_read()
 {
    const A_ASK: &str = "What did we decide about greet()?";
    const A_REPLY: &str = "A-REPLY-MARKER greet() returns a greeting.";
    const B_ASK: &str = "And what about the sidebar?";
    const B_REPLY: &str = "B-REPLY-MARKER the sidebar stays as it is.";
    const STEAL_ASK: &str = "Read the chat I linked and summarize it.";
    const PEER_ASK: &str = "Draft the greet() test from what we decided.";
    const PEER_TITLE: &str = "Greet tests";
    const A_LATER_ASK: &str = "And what about farewell()?";
    const A_LATER_REPLY: &str = "A-LATER-MARKER farewell() returns a farewell.";
    const PEER_FOLLOWUP: &str = "Draft the farewell() test the same way.";

    let later_gate = Arc::new(tokio::sync::Notify::new());
    let links = Arc::new(Mutex::new(HashMap::new()));
    let links_for_hook = Arc::clone(&links);
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(A_ASK, vec![ScriptedReply::text(A_REPLY)])
        .with_chat_script(B_ASK, vec![ScriptedReply::text(B_REPLY)])
        .with_chat_script(
            STEAL_ASK,
            vec![
                // The main chat's model reaches for the discussion.
                tool("steal-1", "read_chat", json!({ "url": "placeholder" })),
                ScriptedReply::text("The linked chat could not be read."),
            ],
        )
        .with_chat_script(
            PEER_ASK,
            vec![
                // The new task's model reaches for the other discussion.
                tool("rc-1", "read_chat", json!({ "url": "placeholder" })),
                ScriptedReply::text("The test is drafted from the decision."),
            ],
        )
        .with_chat_script(
            A_LATER_ASK,
            // Held back: the source is working when the new task's next
            // turn starts.
            vec![ScriptedReply::gated(Arc::clone(&later_gate), A_LATER_REPLY)],
        )
        .with_chat_script(
            PEER_FOLLOWUP,
            vec![ScriptedReply::text("The farewell() test is drafted.")],
        )
        .with_reply_hook(fill_from_the_request(&links_for_hook));
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &provider, &fixture, MAIN_ASK, 1).await;

    // Two independent discussions.
    let a = create_root_task(&engine, ROOT, "req-a", A_ASK)
        .await
        .unwrap();
    let a_id = a["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &a_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    let b = create_root_task(&engine, ROOT, "req-b", B_ASK)
        .await
        .unwrap();
    let b_id = b["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &b_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    let a_title = record(&fixture, ROOT, &a_id).title.clone();

    // A task is no Chat: its own id spells a link the chat tool refuses.
    let workspace = holt_proto::workspace_locator(
        Some(engine.engine_info().workspace_scope),
        None,
        Some(&engine.engine_info().device_id),
    )
    .unwrap();
    links.lock().unwrap().extend([
        (
            "steal-1".to_string(),
            holt_proto::holt_chat_link(&a_id, &workspace),
        ),
        (
            "rc-1".to_string(),
            holt_proto::holt_chat_link(&b_id, &workspace),
        ),
    ]);

    // The main chat's model tries to read the discussion.
    run_main_turn(&engine, &provider, &fixture, STEAL_ASK, 2).await;
    let steal = requests_for(&provider, STEAL_ASK);
    assert_eq!(steal.len(), 2, "the call round and the text round");
    // The second request carries the first round's call and its result.
    let after = summarized(&steal[1]).join("\n");
    assert!(
        after.contains("toolcall:steal-1"),
        "the model asked for the discussion: {after}"
    );
    assert!(after.contains("not found"), "the read is refused: {after}");

    // The USER opens a new task from the discussion: the choice shares it.
    let mut tasks = watch_tasks(&engine, ROOT).await;
    let created = create_peer(&engine, ROOT, "req-c", &a_id, PEER_ASK, PEER_TITLE)
        .await
        .unwrap();
    assert_eq!(created["created"], true, "{created}");
    assert_eq!(created["sourceBoundary"]["source"]["taskId"], a_id.as_str());
    assert!(
        created["sourceBoundary"].get("notices").is_none(),
        "a settled source with nothing open reports nothing: {created}"
    );
    let peer_id = created["taskId"].as_str().unwrap().to_owned();
    wait_requests_for(&provider, PEER_ASK, 2).await;
    let peer = requests_for(&provider, PEER_ASK);
    let first = summarized(&peer[0]).join("\n");
    assert_eq!(
        cwd_in_prompt(&peer[0]).as_deref(),
        Some(fixture.cwd().as_str()),
        "the new task runs in the root's directory"
    );
    assert!(
        first.contains(A_ASK) && first.contains(A_REPLY),
        "the user's choice shares the discussion: {first}"
    );
    assert!(
        first.contains(&format!("About the source task \"{a_title}\""))
            && first.contains(
                "an independent discussion of the same main chat, idle when this was captured"
            ),
        "the source card names the discussion: {first}"
    );
    assert!(
        !first.contains("objective"),
        "a discussion publishes no contract: {first}"
    );
    assert!(
        !first.contains(MAIN_REPLY),
        "the discussion's own inherited background does not nest: {first}"
    );
    let system = peer[0].system_prompt.as_deref().unwrap_or_default();
    assert!(
        system.contains(&format!(
            "This task was opened from “{a_title}”, an independent discussion of the same main \
             chat. At the start of this turn that task was idle and the main chat itself was not \
             running."
        )),
        "the prompt states where the source stands: {system}"
    );
    // The new task's own model reaches for the OTHER discussion.
    let second = summarized(&peer[1]).join("\n");
    assert!(
        second.contains("not found"),
        "the read is refused: {second}"
    );

    // Nobody's model read a discussion it was not given.
    for (marker, own_ask) in [(A_REPLY, A_ASK), (B_REPLY, B_ASK)] {
        for request in provider.requests() {
            let given = match trailing_text(&request).as_deref() {
                Some(PEER_ASK) => marker == A_REPLY,
                Some(ask) => ask == own_ask,
                None => false,
            };
            assert!(
                given
                    || !common::summarize(&request.messages)
                        .join("\n")
                        .contains(marker),
                "{marker} reached a model that was not given it: {:?}",
                trailing_text(&request)
            );
        }
    }

    // The list carries the new task with its lineage; the ordinary chat and
    // Session lists gain nothing.
    let deadline = Instant::now() + WAIT;
    let row = loop {
        let frame = next_frame(&mut tasks).await;
        if let Some(row) = frame["tasks"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["taskId"] == peer_id.as_str()))
            .and_then(|row| (row["phase"] == "idle").then_some(row.clone()))
        {
            break row;
        }
        assert!(
            Instant::now() < deadline,
            "the new task never settled into the list: {frame}"
        );
    };
    assert_eq!(
        row["source"],
        json!({"kind": "task", "taskId": a_id}),
        "{row}"
    );
    assert_eq!(row["title"], PEER_TITLE);
    assert_eq!(row["managed"], false);
    assert_eq!(chat_ids(&engine).await, vec![ROOT.to_owned()]);
    assert_eq!(session_chat_ids(&engine).await, vec![ROOT.to_owned()]);

    // The standing is read again each turn, and nothing else is: the source
    // goes on working, the new task's next turn is told so — and hears
    // nothing of what the source was asked since (不订阅整段后续聊天).
    task_command(
        &engine,
        ROOT,
        "req-a-later",
        json!({
            "kind": "send",
            "taskId": a_id,
            "targetRevision": record(&fixture, ROOT, &a_id).revision,
            "payload": A_LATER_ASK,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap();
    wait_requests_for(&provider, A_LATER_ASK, 1).await;
    assert_eq!(record(&fixture, ROOT, &a_id).phase, TaskPhase::Running);

    task_command(
        &engine,
        ROOT,
        "req-c-later",
        json!({
            "kind": "send",
            "taskId": peer_id,
            "targetRevision": record(&fixture, ROOT, &peer_id).revision,
            "payload": PEER_FOLLOWUP,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap();
    wait_requests_for(&provider, PEER_FOLLOWUP, 1).await;
    let followup = requests_for(&provider, PEER_FOLLOWUP).remove(0);
    let system = followup.system_prompt.as_deref().unwrap_or_default();
    assert!(
        system.contains(&format!(
            "This task was opened from “{a_title}”, an independent discussion of the same main \
             chat. At the start of this turn that task was running and the main chat itself was \
             not running."
        )),
        "the next turn reads the source's standing afresh: {system}"
    );
    let heard = summarized(&followup).join("\n");
    assert!(
        !heard.contains(A_LATER_ASK) && !heard.contains(A_LATER_REPLY),
        "the source's later conversation is not subscribed to: {heard}"
    );

    later_gate.notify_one();
    for id in [&a_id, &peer_id] {
        wait_task(fixture.data_dir.path(), ROOT, id, |task| {
            task.phase == TaskPhase::Idle && task.outcome.is_some()
        })
        .await;
    }
}

// ---------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------

/// AC-06 (跨根、伪造来源均被拒绝): a source another root holds, a made-up
/// id, a path-shaped id, and an empty one are refused before anything is
/// read — the reason names the source, no task is minted on either root, no
/// path escapes, and no model is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_cross_root_and_forged_sources_are_refused_before_anything_is_read()
 {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(OTHER_ASK, vec![ScriptedReply::text("In src/app.rs.")])
        .with_chat_script(
            "Where is greet() used?",
            vec![ScriptedReply::text("In src/app.rs.")],
        );
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &provider, &fixture, MAIN_ASK, 1).await;
    project_chat(&engine, OTHER, &fixture.cwd()).await;
    run_prompt(&engine, OTHER, &fixture.cwd(), OTHER_ASK).await;
    wait_requests_for(&provider, OTHER_ASK, 1).await;
    wait_for_chat_status(&engine, OTHER, "idle").await;
    // A task of the OTHER root — the cross-root shape.
    let foreign = create_root_task(&engine, OTHER, "req-foreign", "Where is greet() used?")
        .await
        .unwrap();
    let foreign_id = foreign["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), OTHER, &foreign_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    let requests_before = provider.requests().len();

    let forged = [
        ("another root's task", foreign_id.clone()),
        (
            "a made-up id",
            "11111111-1111-1111-1111-111111111111".to_owned(),
        ),
        ("a path-shaped id", "../../escape".to_owned()),
        ("an empty id", String::new()),
    ];
    for (what, source) in &forged {
        let refused = create_peer(&engine, ROOT, "req-forged", source, "open a peer", "Nope").await;
        match &refused {
            Err(RpcError::Failed(message)) => {
                assert!(message.contains("not registered"), "{what}: {message}")
            }
            other => panic!("{what} was not refused: {other:?}"),
        }
    }
    assert!(
        task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .is_empty(),
        "a refused source mints nothing on this root"
    );
    assert_eq!(
        task_collection(fixture.data_dir.path(), OTHER).tasks.len(),
        1,
        "and nothing on the other root either"
    );
    assert_eq!(
        provider.requests().len(),
        requests_before,
        "no model was asked"
    );
    for escape in [
        "escape",
        "orchestration/escape",
        "orchestration/ROOT/escape",
    ] {
        assert!(
            !fixture.data_dir.path().join(escape).exists(),
            "no path was built from a forged id: {escape}"
        );
    }

    // A root the engine does not hold refuses the same way, before the
    // source is even looked up.
    let gone = create_peer(
        &engine,
        "chat-nope",
        "req-gone",
        &foreign_id,
        "open a peer",
        "Nope",
    )
    .await;
    assert!(
        matches!(&gone, Err(RpcError::Failed(message)) if message.contains("not registered")),
        "{gone:?}"
    );
}

/// A source whose record cannot be replayed refuses with its own reason —
/// the unreadable record, not an empty source — and mints nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_an_unreadable_source_refuses_with_its_own_reason() {
    const A_ASK: &str = "What did we decide about greet()?";
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(A_ASK, vec![ScriptedReply::text("It returns a greeting.")]);
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &provider, &fixture, MAIN_ASK, 1).await;
    let a = create_root_task(&engine, ROOT, "req-a", A_ASK)
        .await
        .unwrap();
    let a_id = a["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &a_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    let requests_before = provider.requests().len();

    // Damage the source's own record: a header no replay can read.
    let history = fixture
        .data_dir
        .path()
        .join("orchestration")
        .join(ROOT)
        .join("tasks")
        .join(&a_id)
        .join("history")
        .join(format!("{a_id}.jsonl"));
    std::fs::write(&history, "not a history header\n").unwrap();
    let refused = create_peer(&engine, ROOT, "req-c", &a_id, "open a peer", "Nope").await;
    match &refused {
        Err(RpcError::Failed(message)) => {
            assert!(
                message.contains("task history could not be replayed"),
                "{message}"
            );
            assert!(
                message.contains("unreadable history header"),
                "the reason is the record's: {message}"
            );
        }
        other => panic!("an unreadable source was not refused: {other:?}"),
    }
    assert_eq!(
        task_collection(fixture.data_dir.path(), ROOT).tasks.len(),
        1
    );
    assert_eq!(provider.requests().len(), requests_before);
}

// ---------------------------------------------------------------------------
// Retry against a fresh request
// ---------------------------------------------------------------------------

/// REQ-06 (区分同一请求重试和再次新建; AC-12's no-duplicate rule): the
/// same requestId lands on one task however many times it arrives —
/// concurrently or after a lost reply — and the same id with another
/// message is refused; only a fresh requestId mints another peer. The
/// request is the user's: no field of it can mint a main-agent task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_a_retried_create_returns_the_same_task_and_only_a_fresh_request_mints_another_peer()
 {
    const A_ASK: &str = "What did we decide about greet()?";
    const PEER_ASK: &str = "Draft the greet() test from what we decided.";
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(A_ASK, vec![ScriptedReply::text("It returns a greeting.")])
        .with_chat_script(PEER_ASK, vec![ScriptedReply::text("The test is drafted.")]);
    let engine = boot(&fixture, &provider).await;
    run_main_turn(&engine, &provider, &fixture, MAIN_ASK, 1).await;
    let a = create_root_task(&engine, ROOT, "req-a", A_ASK)
        .await
        .unwrap();
    let a_id = a["taskId"].as_str().unwrap().to_owned();
    let source = wait_task(fixture.data_dir.path(), ROOT, &a_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;

    // Two arrivals of ONE request race: one task, minted once.
    let (first, second) = tokio::join!(
        create_peer(&engine, ROOT, "req-c", &a_id, PEER_ASK, "Greet tests"),
        create_peer(&engine, ROOT, "req-c", &a_id, PEER_ASK, "Greet tests"),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first["taskId"], second["taskId"], "one task per requestId");
    assert_eq!(
        [first["created"].as_bool(), second["created"].as_bool()]
            .iter()
            .filter(|created| **created == Some(true))
            .count(),
        1,
        "exactly one call created the task: {first} vs {second}"
    );
    let peer_id = first["taskId"].as_str().unwrap().to_owned();
    // The peer's own turn reaches the model once and settles.
    wait_requests_for(&provider, PEER_ASK, 1).await;
    wait_task(fixture.data_dir.path(), ROOT, &peer_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;

    // A retry after the fact replays the same task and the same cut — and
    // runs nothing again.
    let before = provider.requests().len();
    let replay = create_peer(&engine, ROOT, "req-c", &a_id, PEER_ASK, "Greet tests")
        .await
        .unwrap();
    assert_eq!(replay["taskId"], peer_id.as_str());
    assert_eq!(replay["created"], false);
    assert_eq!(replay["sourceBoundary"], first["sourceBoundary"]);
    tokio::time::sleep(NO_EVENT).await;
    assert_eq!(
        provider.requests().len(),
        before,
        "a replayed create must not run the model again"
    );

    // The same id with another first message is refused: the original
    // receipt stands.
    let conflict = create_peer(
        &engine,
        ROOT,
        "req-c",
        &a_id,
        "something else entirely",
        "Nope",
    )
    .await;
    assert!(
        matches!(&conflict, Err(RpcError::Failed(message)) if message.contains("already answered")),
        "{conflict:?}"
    );
    assert_eq!(
        task_collection(fixture.data_dir.path(), ROOT).tasks.len(),
        2
    );

    // A fresh request — the user asking for another task from the same
    // source — is another peer with a new id and its own cut.
    let again = create_peer(
        &engine,
        ROOT,
        "req-c2",
        &a_id,
        PEER_ASK,
        "Greet tests, again",
    )
    .await
    .unwrap();
    assert_eq!(again["created"], true, "{again}");
    let again_id = again["taskId"].as_str().unwrap().to_owned();
    assert_ne!(again_id, peer_id);
    assert!(
        again["sourceBoundary"]["capturedAt"].as_i64()
            >= first["sourceBoundary"]["capturedAt"].as_i64(),
        "{again}"
    );
    let tasks = task_collection(fixture.data_dir.path(), ROOT).tasks;
    assert_eq!(tasks.len(), 3, "the source and two peers");
    for task in tasks.iter().filter(|task| task.task_id != a_id) {
        assert_eq!(
            task.source,
            TaskSource::Task {
                task_id: a_id.clone()
            }
        );
        assert_eq!(
            task.source_revision, source.revision,
            "the lineage names the source's revision"
        );
        assert_eq!(task.created_by, TaskCreator::User);
        assert!(!task.managed);
    }
    wait_requests_for(&provider, PEER_ASK, 2).await;

    // The request is the user's: a field claiming the main agent created
    // it is not one the wire carries, and the record stays the user's.
    let claimed = call_value(
        &engine,
        methods::CREATE_CHAT_TASK,
        json!({
            "chatId": ROOT,
            "requestId": "req-c3",
            "source": {"kind": "task", "taskId": a_id},
            "message": PEER_ASK,
            "title": "Claimed by the agent",
            "createdBy": "mainAgent",
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap();
    let claimed_id = claimed["taskId"].as_str().unwrap().to_owned();
    assert_eq!(
        record(&fixture, ROOT, &claimed_id).created_by,
        TaskCreator::User
    );
    assert_eq!(chat_ids(&engine).await, vec![ROOT.to_owned()]);
}

// ---------------------------------------------------------------------------
// Where the new task runs
// ---------------------------------------------------------------------------

/// REQ-06 (沿用第二阶段的创建入口): the new task runs where the root's
/// tasks run. A No Project chat's task-source peer works in the chat's OWN
/// folder, never the Home space's shared one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_a_no_project_peer_runs_in_the_chats_own_folder() {
    const A_ASK: &str = "What did we decide about greet()?";
    const PEER_ASK: &str = "Draft the greet() test from what we decided.";
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(A_ASK, vec![ScriptedReply::text("It returns a greeting.")])
        .with_chat_script(PEER_ASK, vec![ScriptedReply::text("The test is drafted.")]);
    let engine = fixture.engine(&provider);
    // No cwd, no space: a "No project" chat with a folder of its own.
    common::setup_chat(&engine, ROOT).await;
    let own = fixture
        .data_dir
        .path()
        .join("workspace")
        .join(ROOT)
        .display()
        .to_string();
    run_prompt(&engine, ROOT, &own, MAIN_ASK).await;
    wait_requests_for(&provider, MAIN_ASK, 1).await;
    wait_for_chat_status(&engine, ROOT, "idle").await;
    let a = create_root_task(&engine, ROOT, "req-a", A_ASK)
        .await
        .unwrap();
    let a_id = a["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &a_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;

    create_peer(&engine, ROOT, "req-c", &a_id, PEER_ASK, "Greet tests")
        .await
        .unwrap();
    wait_requests_for(&provider, PEER_ASK, 1).await;
    let request = requests_for(&provider, PEER_ASK).remove(0);
    assert_eq!(
        cwd_in_prompt(&request).as_deref(),
        Some(own.as_str()),
        "a No Project peer runs in the chat's own folder"
    );
    assert!(
        !cwd_in_prompt(&request)
            .as_deref()
            .is_some_and(|cwd| cwd.ends_with("workspace/default")),
        "the Home space's shared folder is never the peer's directory"
    );
}

/// REQ-06: on a chat with a session worktree the new task runs in the
/// prepared worktree — the same once-only preparation a side chat's first
/// send rides.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_source_a_peer_runs_in_the_chats_session_worktree() {
    const A_ASK: &str = "What did we decide about greet()?";
    const PEER_ASK: &str = "Draft the greet() test from what we decided.";
    let fixture = Fixture::new();
    let repo = tempfile::tempdir().unwrap();
    common::setup_worktree_repo(repo.path());
    let repo_path = repo.path().display().to_string();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, vec![ScriptedReply::text(MAIN_REPLY)])
        .with_chat_script(A_ASK, vec![ScriptedReply::text("It returns a greeting.")])
        .with_chat_script(PEER_ASK, vec![ScriptedReply::text("The test is drafted.")]);
    let engine = fixture.engine(&provider);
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
                "cwd": repo_path,
                "worktree": { "repoPath": repo_path, "base": "main" },
                "config": {
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                },
            }),
        )
        .await
        .unwrap();
    let worktree = fixture
        .data_dir
        .path()
        .join("worktrees")
        .join(ROOT)
        .display()
        .to_string();
    assert!(
        !std::path::Path::new(&worktree).exists(),
        "the worktree is materialized on first use, not at creation"
    );
    run_prompt(&engine, ROOT, &repo_path, MAIN_ASK).await;
    wait_requests_for(&provider, MAIN_ASK, 1).await;
    wait_for_chat_status(&engine, ROOT, "idle").await;
    let a = create_root_task(&engine, ROOT, "req-a", A_ASK)
        .await
        .unwrap();
    let a_id = a["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &a_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;

    create_peer(&engine, ROOT, "req-c", &a_id, PEER_ASK, "Greet tests")
        .await
        .unwrap();
    wait_requests_for(&provider, PEER_ASK, 1).await;
    let request = requests_for(&provider, PEER_ASK).remove(0);
    assert_eq!(
        cwd_in_prompt(&request).as_deref(),
        Some(worktree.as_str()),
        "the peer ran in the prepared worktree"
    );
    // Exactly one worktree, prepared once for the side chat and reused.
    let worktrees: Vec<_> = std::fs::read_dir(fixture.data_dir.path().join("worktrees"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        worktrees,
        vec![ROOT.to_owned()],
        "one worktree for the chat"
    );
    assert!(std::path::Path::new(&worktree).join("README.md").exists());
}
