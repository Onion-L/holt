//! A side chat opened from the main chat (dynamic-orchestration task 13,
//! REQ-03/04/06; AC-03, AC-06): `CreateChatTask` with the `root` source
//! inherits the main chat's effective History as its immutable starting
//! background and runs in the main chat's own working directory — a
//! Project directory, a No Project chat's own folder, or a session
//! worktree prepared at most once however many first uses race. The three
//! refusals stay distinct (the source is gone, it holds no conversation
//! yet, the directory could not be prepared), a main tool still in flight
//! contributes no dangling call and never blocks the creation, and the
//! ordinary chat list gains nothing.

use std::time::Duration;

use common::{
    Fixture, ScriptedProvider, ScriptedReply, create_root_task, next_frame, setup_chat,
    task_collection, wait_task_phase, watch_tasks,
};
use holt_rpc::{RpcError, RpcService, methods};
use serde_json::json;

use crate::common;

const ROOT: &str = "chat-1";
const ASK: &str = "Where should the settings search box go?";
const REPLY: &str = "Top-right of the settings header, beside the filter.";
const SIDE_ASK: &str = "What if the search box sat in the sidebar instead?";
const SIDE_REPLY: &str = "The sidebar works, but it competes with navigation.";
const WAIT: Duration = Duration::from_secs(30);
/// How long "nothing arrives" waits before passing — the bounded absence
/// window (the terminal-event module's shape).
const NO_EVENT: Duration = Duration::from_millis(300);

/// A Project chat: `createChat` with the fixture's directory as its cwd
/// and the test model pinned.
async fn setup_project_chat(engine: &holt_engine::LocalEngine, chat_id: &str, cwd: &str) {
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    common::pin_test_model(engine, true).await;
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

/// Run one two-request main Turn (ask → text reply) and wait for it to
/// settle, so the History the side chat inherits is the engine's own.
async fn run_main_turn(engine: &holt_engine::LocalEngine, provider: &ScriptedProvider, cwd: &str) {
    common::run_prompt(engine, ROOT, cwd, ASK).await;
    common::wait_for_requests(provider, 1).await;
    common::wait_for_chat_status(engine, ROOT, "idle").await;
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

/// The request the side chat's first turn made: the system prompt's
/// working directory and the summarized message list.
struct SideRequest {
    cwd_in_prompt: Option<String>,
    summarized: Vec<String>,
}

fn side_request(provider: &ScriptedProvider, index: usize) -> SideRequest {
    let request = &provider.requests()[index];
    let system = request.system_prompt.clone().unwrap_or_default();
    // The executor prompt opens `…working in <cwd>. You have <tools>…`.
    let cwd_in_prompt = system
        .split("working in ")
        .nth(1)
        .and_then(|rest| rest.split(". You have ").next())
        .map(str::to_owned);
    SideRequest {
        cwd_in_prompt,
        summarized: common::summarize(&request.messages),
    }
}

/// The directory the side chat's executor reports working in, for the
/// request whose trailing user message is `ask` — whichever index it
/// landed at once the main Turn's requests are counted.
fn request_index_for(provider: &ScriptedProvider, ask: &str, from: usize) -> usize {
    provider
        .requests()
        .iter()
        .enumerate()
        .skip(from)
        .find_map(|(index, request)| {
            let trailing = request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    holt_core::ai::types::Message::User(user) => Some(user.content.text()),
                    _ => None,
                });
            (trailing.as_deref() == Some(ask)).then_some(index)
        })
        .unwrap_or_else(|| panic!("no request carried {ask:?}"))
}

/// AC-03/AC-06 (Project): a side chat of a Project chat inherits the main
/// chat's finished exchange ahead of its own ask, runs in the project
/// directory, stays out of the ordinary chat list, and one requestId
/// mints exactly one task — concurrent duplicates included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_root_source_project_side_chat_inherits_context_and_runs_in_the_root_directory()
 {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = fixture.engine(&provider);
    setup_project_chat(&engine, ROOT, &fixture.cwd()).await;
    run_main_turn(&engine, &provider, &fixture.cwd()).await;
    let chats_before = chat_ids(&engine).await;

    // Two creates race under ONE requestId: the request-level lock lets
    // exactly one mint the task; the other replays its receipt.
    let (first, second) = tokio::join!(
        create_root_task(&engine, ROOT, "req-side", SIDE_ASK),
        create_root_task(&engine, ROOT, "req-side", SIDE_ASK),
    );
    let first = first.expect("the first create refused");
    let second = second.expect("the second create refused");
    assert_eq!(first["taskId"], second["taskId"], "one task per requestId");
    assert_eq!(
        [first["created"].as_bool(), second["created"].as_bool()]
            .iter()
            .filter(|created| **created == Some(true))
            .count(),
        1,
        "exactly one call created the task: {first} vs {second}"
    );
    assert_eq!(first["revision"], 1);
    assert_eq!(first["sourceBoundary"]["source"]["kind"], "root");
    assert!(
        first["sourceBoundary"]["sourceMessages"].as_u64().unwrap() >= 2,
        "the boundary reports the main chat's message count: {}",
        first["sourceBoundary"]
    );
    let task_id = first["taskId"].as_str().unwrap().to_owned();

    // The first turn reached the model exactly once, in the project
    // directory, with the main chat's exchange ahead of the side ask.
    common::wait_for_requests(&provider, 2).await;
    let index = request_index_for(&provider, SIDE_ASK, 1);
    let request = side_request(&provider, index);
    assert_eq!(
        request.cwd_in_prompt.as_deref(),
        Some(fixture.cwd().as_str()),
        "the side chat runs in the main chat's directory"
    );
    let ask_position = request
        .summarized
        .iter()
        .position(|message| message.contains(SIDE_ASK))
        .expect("the side ask reached the model");
    let reply_position = request
        .summarized
        .iter()
        .position(|message| message.contains(REPLY))
        .expect("the main chat's reply reached the model as background");
    assert!(
        reply_position < ask_position,
        "the inherited context must precede the side ask: {:?}",
        request.summarized
    );
    assert!(
        request
            .summarized
            .iter()
            .any(|message| message.contains(ASK)),
        "the main chat's ask is part of the inherited context: {:?}",
        request.summarized
    );
    assert_eq!(index, 1, "exactly one model request for the side chat");
    let settled = wait_task_phase(fixture.data_dir.path(), ROOT, &task_id, "idle").await;
    assert_eq!(settled.inbox.len(), 1);
    assert_eq!(settled.source, holt_proto::TaskSource::Root);
    assert_eq!(settled.created_by, holt_proto::TaskCreator::User);
    assert_eq!(settled.access, holt_proto::TaskAccess::Investigation);
    assert!(!settled.managed, "a manual side chat starts independent");

    // One task in the collection, one ordinary chat in the list.
    assert_eq!(
        task_collection(fixture.data_dir.path(), ROOT).tasks.len(),
        1
    );
    assert_eq!(chat_ids(&engine).await, chats_before);
    assert_eq!(chats_before, vec![ROOT.to_owned()]);

    // A later retry of the same send replays the same task: nothing new
    // runs, nothing new is minted.
    let before = provider.requests().len();
    let replay = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    assert_eq!(replay["taskId"], task_id.as_str());
    assert_eq!(replay["created"], false);
    assert_eq!(replay["sourceBoundary"], first["sourceBoundary"]);
    // The same id with a different first message is refused.
    let refused = create_root_task(&engine, ROOT, "req-side", "something else entirely").await;
    assert!(
        matches!(&refused, Err(RpcError::Failed(message)) if message.contains("already answered")),
        "{refused:?}"
    );
    assert_eq!(
        task_collection(fixture.data_dir.path(), ROOT).tasks.len(),
        1
    );
    // The bounded absence window: no request may join the ones already
    // seen (the replay ran nothing).
    tokio::time::sleep(NO_EVENT).await;
    assert_eq!(
        provider.requests().len(),
        before,
        "a replayed create must not run the model again"
    );
}

/// AC-03 (No Project): a project-less chat's side chat runs in the chat's
/// OWN folder, never the Home space's shared one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_root_source_no_project_side_chat_runs_in_the_chats_own_folder() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = fixture.engine(&provider);
    // No cwd, no space: a "No project" chat with a folder of its own.
    setup_chat(&engine, ROOT).await;
    let own = fixture
        .data_dir
        .path()
        .join("workspace")
        .join(ROOT)
        .display()
        .to_string();
    run_main_turn(&engine, &provider, &own).await;

    let created = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    assert_eq!(created["created"], true, "{created}");
    common::wait_for_requests(&provider, 2).await;
    let index = request_index_for(&provider, SIDE_ASK, 1);
    let request = side_request(&provider, index);
    assert_eq!(
        request.cwd_in_prompt.as_deref(),
        Some(own.as_str()),
        "a No Project side chat runs in the chat's own folder"
    );
    assert!(
        !request
            .cwd_in_prompt
            .as_deref()
            .is_some_and(|cwd| cwd.ends_with("workspace/default")),
        "the Home space's shared folder is never the side chat's directory"
    );
    wait_task_phase(
        fixture.data_dir.path(),
        ROOT,
        created["taskId"].as_str().unwrap(),
        "idle",
    )
    .await;
    assert_eq!(chat_ids(&engine).await, vec![ROOT.to_owned()]);
}

/// AC-06 (session worktree): the side chat and a main Turn race for the
/// chat's FIRST use of its worktree (the intent is stamped on a chat that
/// already has a conversation); the worktree is prepared once, both run in
/// it, and the chat row records the same directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_root_source_session_worktree_is_prepared_once_for_the_side_chat_and_the_main_turn()
 {
    let fixture = Fixture::new();
    let repo = tempfile::tempdir().unwrap();
    common::setup_worktree_repo(repo.path());
    let repo_path = repo.path().display().to_string();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text(REPLY),
        ScriptedReply::text("Main done in the worktree"),
    ])
    .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = fixture.engine(&provider);
    setup_project_chat(&engine, ROOT, &repo_path).await;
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
    // A conversation in the main checkout first, so the side chat has a
    // context to inherit — the race below is about the directory only.
    run_main_turn(&engine, &provider, &repo_path).await;

    // The race: a main send that stamps the worktree intent (materialized
    // at its admission) and the side-chat create go out together.
    let (queued, created) = tokio::join!(
        engine.handle(
            methods::QUEUE_COMMAND,
            json!({
                "chatId": ROOT,
                "command": {"kind": "run", "messageId": "m-main", "request": {
                    "prompt": ASK, "provider": "openai", "model": "openai/gpt-5.4",
                    "reasoning": null, "modelOptions": {}, "cwd": repo_path,
                    "sandbox": "workspace-write",
                    "worktree": {"repoPath": repo_path, "base": "main"}
                }}
            }),
        ),
        create_root_task(&engine, ROOT, "req-side", SIDE_ASK),
    );
    queued.expect("the main send was accepted");
    let created = created.expect("the side chat's creation refused");
    assert_eq!(created["created"], true, "{created}");
    common::wait_for_requests(&provider, 3).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    wait_task_phase(fixture.data_dir.path(), ROOT, &task_id, "idle").await;

    // Exactly one worktree, and every request after the race — the main
    // Turn's and the side chat's — ran inside it.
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
    let requests = provider.requests();
    assert_eq!(requests.len(), 3, "main, main, side");
    let side_index = request_index_for(&provider, SIDE_ASK, 1);
    let side = side_request(&provider, side_index);
    assert_eq!(
        side.cwd_in_prompt.as_deref(),
        Some(worktree.as_str()),
        "the side chat ran in the prepared worktree"
    );
    // The chat row records the prepared directory — what the main
    // admission resolved to as well.
    let holt_rpc::RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    let rows: Vec<holt_proto::Chat> = serde_json::from_value(next_frame(&mut chats).await).unwrap();
    let row = rows.into_iter().find(|row| row.id == ROOT).unwrap();
    assert_eq!(row.cwd.as_deref(), Some(worktree.as_str()));
    assert_eq!(row.space_id.as_deref(), Some(format!("wt-{ROOT}").as_str()));
}

/// AC-06: a main tool still waiting when the side chat opens. The creation
/// succeeds, the completed results ahead of the wait are inherited, the
/// unanswered call is replaced by a state note (nothing dangling, nothing
/// replayed), and the main Turn carries on untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_root_source_a_side_chat_opens_while_a_main_tool_waits() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.project_dir.path().join("notes.txt"),
        "placement notes\n",
    )
    .unwrap();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("read-1", "read", json!({ "path": "notes.txt" })),
        ScriptedReply::tool_call(
            "write-1",
            "write",
            json!({ "path": "layout.txt", "content": "header" }),
        ),
        ScriptedReply::text(REPLY),
    ])
    .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = fixture.engine(&provider);
    // The default confirm-changes gate parks the write behind an approval.
    setup_project_chat(&engine, ROOT, &fixture.cwd()).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), ASK).await;
    let approval_id = common::wait_for_gate(&engine, ROOT, "write-1", "pending").await;
    assert_eq!(provider.requests().len(), 2, "the read completed first");

    // The side chat opens while the write waits.
    let created = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .expect("the creation must not wait for the main tool");
    assert_eq!(created["created"], true, "{created}");
    common::wait_for_requests(&provider, 3).await;
    let index = request_index_for(&provider, SIDE_ASK, 2);
    let request = side_request(&provider, index);
    assert_eq!(
        request.cwd_in_prompt.as_deref(),
        Some(fixture.cwd().as_str())
    );
    assert!(
        request
            .summarized
            .iter()
            .any(|message| message.starts_with("toolresult:read-1:") && message.contains("notes")),
        "the completed read result is inherited: {:?}",
        request.summarized
    );
    assert!(
        !request
            .summarized
            .iter()
            .any(|message| message.contains("toolcall:write-1")),
        "the unanswered write call must not be inherited as a call: {:?}",
        request.summarized
    );
    assert!(
        request.summarized.iter().any(|message| message
            .contains("cut off while its \"write\" tool call was still open")
            && message.contains("Nothing here re-runs")),
        "the suspended call is described as a state note: {:?}",
        request.summarized
    );
    assert!(
        request
            .summarized
            .iter()
            .any(|message| message.contains("Inherited context")),
        "the background is marked as inherited reference material: {:?}",
        request.summarized
    );
    // No side-chat tool call replays the write: the file does not exist.
    assert!(
        !fixture.project_dir.path().join("layout.txt").exists(),
        "nothing was written while the main write waited"
    );

    // The main Turn resumes exactly where it was and completes.
    common::resolve_approval(&engine, &approval_id, json!({ "kind": "allow" })).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    assert!(
        fixture.project_dir.path().join("layout.txt").exists(),
        "the main write executed after its approval"
    );
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    wait_task_phase(fixture.data_dir.path(), ROOT, &task_id, "idle").await;
    assert_eq!(chat_ids(&engine).await, vec![ROOT.to_owned()]);
}

/// The refusals stay distinct: a source that is gone, a source with no
/// conversation yet, and a directory that could not be prepared each name
/// their own reason — and none of them mints a task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_root_source_refusals_name_their_own_reason() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = fixture.engine(&provider);

    // A source that is not registered (never created, or deleted).
    let gone = create_root_task(&engine, "chat-nope", "req-gone", SIDE_ASK).await;
    assert!(
        matches!(&gone, Err(RpcError::Failed(message)) if message.contains("not registered")),
        "{gone:?}"
    );

    // A registered chat with no conversation yet: there is nothing to
    // inherit, and a blank task must not start silently.
    setup_project_chat(&engine, ROOT, &fixture.cwd()).await;
    let empty = create_root_task(&engine, ROOT, "req-empty", SIDE_ASK).await;
    assert!(
        matches!(&empty, Err(RpcError::Failed(message))
            if message.contains("holds no conversation to inherit yet")),
        "{empty:?}"
    );
    assert!(
        task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .is_empty(),
        "no task was minted"
    );
    assert!(provider.requests().is_empty(), "no model request was made");

    // A preparation failure: a worktree intent whose repository does not
    // exist. The preparation runs before the context capture, so the
    // reason names the worktree — not the (also true) empty history.
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat",
                "chatId": "chat-wt",
                "cwd": fixture.cwd(),
                "worktree": {
                    "repoPath": fixture.data_dir.path().join("no-such-repo"),
                    "base": "main"
                },
                "config": {"provider": "openai", "model": "openai/gpt-5.4", "reasoning": null},
            }),
        )
        .await
        .unwrap();
    let unprepared = create_root_task(&engine, "chat-wt", "req-wt", SIDE_ASK).await;
    assert!(
        matches!(&unprepared, Err(RpcError::Failed(message))
            if message.contains("Session worktree could not be prepared")),
        "{unprepared:?}"
    );
    assert!(
        task_collection(fixture.data_dir.path(), "chat-wt")
            .tasks
            .is_empty(),
        "a preparation failure mints no task"
    );
}

/// The task-list frame carries the side chat as an ordinary row: source
/// `root`, unarchived, with the root's parallel limit beside it — the list
/// the UI's task entry renders from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_root_source_the_side_chat_rides_the_task_list_frame() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)]);
    let engine = fixture.engine(&provider);
    setup_project_chat(&engine, ROOT, &fixture.cwd()).await;
    run_main_turn(&engine, &provider, &fixture.cwd()).await;

    let mut tasks = watch_tasks(&engine, ROOT).await;
    let opening = next_frame(&mut tasks).await;
    assert_eq!(opening["tasks"], json!([]), "{opening}");

    let created = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let deadline = std::time::Instant::now() + WAIT;
    let row = loop {
        let frame = next_frame(&mut tasks).await;
        if let Some(row) = frame["tasks"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["taskId"] == task_id.as_str()))
            .and_then(|row| (row["phase"] == "idle").then_some(row.clone()))
        {
            break row;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the side chat never settled into the list: {frame}"
        );
    };
    assert_eq!(row["source"]["kind"], "root", "{row}");
    assert_eq!(row["managed"], false);
    assert_eq!(row["archived"], false);
    assert_eq!(row["inbox"]["processed"], 1, "{row}");
    assert_eq!(row["usage"]["records"], 1, "{row}");
    let _ = &fixture;
}
