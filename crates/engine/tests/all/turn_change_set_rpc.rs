//! Handle-seam tests for Turn change sets (ADR-turn-change-sets-and-review, tickets 01+02): a real
//! engine on a temp data dir, a real fixture repository built with git2,
//! driven through `RpcService` exactly as the UI drives it. The change set
//! is the net Git change between a Turn's admission baseline and its live
//! or final working tree — separate from the checkout-diff scopes. Ticket 02
//! freezes settled Turns durably: the summary and the immutable per-file
//! before/after content persist under the data dir, survive a restart, and
//! never move with later workspace edits.

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{ScriptedProvider, ScriptedReply, next_frame, run_prompt, wait_for_requests};
use futures::StreamExt;
use git2::Repository;
use holt_engine::{EngineConfig, LocalEngine};
use holt_proto::{
    CheckoutFileDiffText, TurnChangeSet, TurnChangeSetPhase, TurnChangeSetReply,
    TurnFileChangeStatus,
};
use holt_rpc::{RpcError, RpcReply, RpcService, methods};
use tempfile::TempDir;
use tokio::sync::Notify;

/// Body of the fixture's movable file — large enough for git's rename
/// similarity signatures to pair a rename reliably (tiny files fall under
/// the detection threshold).
fn movable_body() -> String {
    let mut body = String::new();
    for line in 0..50 {
        body.push_str(&format!("shared movable content line {line}\n"));
    }
    body
}

struct Fixture {
    /// Where the repository's working tree lives.
    repo_dir: TempDir,
    /// The engine's own data dir.
    data_dir: TempDir,
    /// The personal skill root override — pinned empty so the system prompt
    /// stays fixture-driven, not machine-driven.
    personal_dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let repo_dir = TempDir::new().unwrap();
        let repo = common::init_repo(repo_dir.path());
        repo.set_head("refs/heads/main").unwrap();
        let movable: &'static str = Box::leak(movable_body().into_boxed_str());
        commit_on(
            &repo,
            "refs/heads/main",
            None,
            &[("README.md", "hello\n"), ("movable.txt", movable)],
            "initial",
        );
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        repo.checkout_head(Some(&mut checkout)).unwrap();
        drop(repo);
        Self {
            repo_dir,
            data_dir: TempDir::new().unwrap(),
            personal_dir: TempDir::new().unwrap(),
        }
    }

    fn engine(&self, provider: &ScriptedProvider) -> LocalEngine {
        LocalEngine::assemble(&EngineConfig {
            data_dir: self.data_dir.path().to_path_buf(),
            personal_skills_dir: Some(self.personal_dir.path().to_path_buf()),
            stream_fn: Some(provider.stream_fn()),
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap()
    }

    fn repo_path(&self) -> String {
        self.repo_dir.path().display().to_string()
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.repo_dir.path().join(relative)
    }

    /// Commit extra files into main's tree and materialize them.
    fn commit_files(&self, entries: &[(&str, &str)]) {
        let repo = Repository::open(self.repo_dir.path()).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        commit_on(&repo, "refs/heads/main", Some(head.id()), entries, "extra");
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        repo.checkout_head(Some(&mut checkout)).unwrap();
    }
}

fn signature() -> git2::Signature<'static> {
    git2::Signature::now("Holt Test", "holt-test@example.com").unwrap()
}

/// Commit `entries` (path → content) on top of `parent` onto `update_ref`,
/// without touching the working tree.
fn commit_on(
    repo: &Repository,
    update_ref: &str,
    parent: Option<git2::Oid>,
    entries: &[(&str, &str)],
    message: &str,
) -> git2::Oid {
    let mut builder = match parent {
        Some(parent) => {
            let parent_commit = repo.find_commit(parent).unwrap();
            repo.treebuilder(Some(&parent_commit.tree().unwrap()))
                .unwrap()
        }
        None => repo.treebuilder(None).unwrap(),
    };
    for (path, content) in entries {
        let blob = repo.blob(content.as_bytes()).unwrap();
        builder.insert(*path, blob, 0o100644).unwrap();
    }
    let tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let parent = parent.map(|oid| repo.find_commit(oid).unwrap());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(
        Some(update_ref),
        &signature(),
        &signature(),
        message,
        &tree,
        &parents,
    )
    .unwrap()
}

async fn register_space(engine: &LocalEngine, path: &str, space_id: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createSpace",
                "spaceId": space_id,
                "deviceId": engine.engine_info().device_id,
                "path": path,
                "gitDetected": true,
            }),
        )
        .await
        .unwrap();
}

async fn create_chat(engine: &LocalEngine, chat_id: &str, space_id: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createChat",
                "chatId": chat_id,
                "spaceId": space_id,
            }),
        )
        .await
        .unwrap();
}

async fn save_key(engine: &LocalEngine) {
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "openai", "key": "test-only" }),
        )
        .await
        .unwrap();
}

async fn get_change_set(
    engine: &LocalEngine,
    chat_id: &str,
) -> Result<TurnChangeSetReply, RpcError> {
    match engine
        .handle(
            methods::GET_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("GetTurnChangeSet did not return a value"),
        Err(error) => Err(error),
    }
}

/// The `captured` half, or a panic naming the unexpected reply.
async fn captured(engine: &LocalEngine, chat_id: &str) -> TurnChangeSet {
    match get_change_set(engine, chat_id).await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => change_set,
        TurnChangeSetReply::Unsupported { reason } => {
            panic!("expected a change set, got unsupported: {reason}")
        }
    }
}

/// Wait for the queue to settle, asserting it did not pause on an error.
async fn settle_queue(engine: &LocalEngine, chat_id: &str, expect_clean: bool) {
    let RpcReply::Stream(mut queue) = engine
        .handle(
            methods::WATCH_MESSAGE_QUEUE,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
        .unwrap()
    else {
        panic!("queue watch")
    };
    loop {
        let state = next_frame(&mut queue).await;
        if expect_clean {
            assert_ne!(state["paused"], true, "Turn failed: {state}");
        }
        if state["pending"] == serde_json::json!([]) && state["activeMessageId"].is_null() {
            break;
        }
    }
}

/// The watch's frame waits ride fs-event debounce plus, under a parallel
/// test suite, real CPU contention — an order of magnitude past the idle
/// path's pace, so the loops do not share the 10s request WAIT. The frame
/// reader mirrors `common::next_frame` with this longer budget: FSEvent
/// stream registration itself (an RPC to the system's fseventsd) has been
/// observed to stall tens of seconds when watchers are created rapidly.
const WATCH_FRAME_WAIT: Duration = Duration::from_secs(30);

async fn watch_frame<S>(stream: &mut S) -> serde_json::Value
where
    S: StreamExt<Item = serde_json::Value> + Unpin,
{
    tokio::time::timeout(WATCH_FRAME_WAIT, stream.next())
        .await
        .expect("timed out waiting for a watch frame")
        .expect("watch stream ended")
}

fn done_provider() -> ScriptedProvider {
    ScriptedProvider::new((0..8).map(|_| ScriptedReply::text("done")).collect())
}

/// A provider whose first round executes one `write` tool call and whose
/// second round is held back behind a gate: the write has
/// executed (round one is done), but the Turn is still live — the
/// deterministic "mid-Turn, after the agent's write" primitive.
fn gated_write_provider(path: &str, content: &str) -> (ScriptedProvider, Arc<Notify>) {
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        tool_write(path, content),
        ScriptedReply::gated(gate.clone(), "done"),
    ]);
    (provider, gate)
}

fn tool_write(path: &str, content: &str) -> ScriptedReply {
    ScriptedReply::tool_call(
        "w-1",
        "write",
        serde_json::json!({ "path": path, "content": content }),
    )
}

fn tool_bash(id: &str, command: &str) -> ScriptedReply {
    ScriptedReply::tool_call(id, "bash", serde_json::json!({ "command": command }))
}

/// Lift the approval gate so scripted write/bash calls execute instead of
/// parking behind the permission mode.
async fn grant_full_access(engine: &LocalEngine, chat_id: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "setChatPermissionMode",
                "chatId": chat_id,
                "mode": "full-access",
            }),
        )
        .await
        .unwrap();
}

/// A provider whose single reply is held back until the gate opens — the
/// deterministic "mid-Turn" primitive.
fn gated_provider() -> (ScriptedProvider, Arc<Notify>) {
    let gate = Arc::new(Notify::new());
    (
        ScriptedProvider::new(vec![ScriptedReply::gated(gate.clone(), "done")]),
        gate,
    )
}
/// Register a git space + chat and configure the provider key.
async fn setup(fixture: &Fixture, engine: &LocalEngine) {
    register_space(engine, &fixture.repo_path(), "space-1").await;
    create_chat(engine, "chat-1", "space-1").await;
    save_key(engine).await;
}

/// Queue a `run` command with an explicit message id — the identity the
/// persisted change-set record and the terminal event are keyed by.
async fn queue_run(engine: &LocalEngine, chat_id: &str, cwd: &str, message_id: &str, prompt: &str) {
    queue_run_with(
        engine,
        chat_id,
        cwd,
        message_id,
        prompt,
        serde_json::Value::Null,
    )
    .await;
}

/// `queue_run` with a worktree spec riding the request.
#[allow(clippy::too_many_arguments)]
async fn queue_run_with(
    engine: &LocalEngine,
    chat_id: &str,
    cwd: &str,
    message_id: &str,
    prompt: &str,
    worktree: serde_json::Value,
) {
    queue_run_result(engine, chat_id, cwd, message_id, prompt, worktree)
        .await
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn queue_run_result(
    engine: &LocalEngine,
    chat_id: &str,
    cwd: &str,
    message_id: &str,
    prompt: &str,
    worktree: serde_json::Value,
) -> Result<RpcReply, RpcError> {
    engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({
                "chatId": chat_id,
                "command": {
                    "kind": "run",
                    "messageId": message_id,
                    "request": {
                        "prompt": prompt,
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": cwd,
                        "sandbox": "workspace-write",
                        "worktree": worktree
                    }
                }
            }),
        )
        .await
}

/// The queue's current state, off a fresh watch's opening frame.
async fn queue_snapshot(engine: &LocalEngine, chat_id: &str) -> serde_json::Value {
    let RpcReply::Stream(mut watch) = engine
        .handle(
            methods::WATCH_MESSAGE_QUEUE,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
        .unwrap()
    else {
        panic!("queue watch")
    };
    next_frame(&mut watch).await
}

/// Park the queue the way a Stop during a run leaves it — two sends still
/// pending, paused, nothing active — and assert that state before the
/// caller goes on.
///
/// The one parked shape no attended-send grant can lift
/// (ADR-attended-sends-run-through-a-paused-queue). An interrupt on an
/// idle queue parks nothing: once its driver is quiet, the next send is an
/// attended send that runs through the pause by design, and whether the
/// driver is quiet yet is a scheduling race — a test that parks that way
/// passes only on the timings where it is not. So a second Turn runs here,
/// gated on `gate` (its reply is the last of `provider`'s script), the two
/// sends queue behind it, and the interrupt stops the run.
async fn park_two_sends_behind_a_stop(
    fixture: &Fixture,
    engine: &LocalEngine,
    provider: &ScriptedProvider,
    gate: &Notify,
) {
    let seen = provider.requests().len();
    run_prompt(engine, "chat-1", &fixture.repo_path(), "second turn").await;
    wait_for_requests(provider, seen + 1).await;
    queue_run(
        engine,
        "chat-1",
        &fixture.repo_path(),
        "parked-1",
        "parked work",
    )
    .await;
    queue_run(
        engine,
        "chat-1",
        &fixture.repo_path(),
        "parked-2",
        "more parked work",
    )
    .await;
    engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({"chatId": "chat-1", "command": {"kind": "interrupt"}}),
        )
        .await
        .unwrap();
    // The gated transport does not observe cancellation on its own; release
    // it so the Turn ends and the pause settles.
    gate.notify_one();
    common::wait_for_chat_status(engine, "chat-1", "idle").await;
    let parked = queue_snapshot(engine, "chat-1").await;
    assert_eq!(
        parked["pending"].as_array().map(Vec::len),
        Some(2),
        "{parked}"
    );
    assert_eq!(parked["paused"], serde_json::json!(true), "{parked}");
    assert!(parked["activeMessageId"].is_null(), "{parked}");
}

/// The change set of one specific Turn by message id.
async fn captured_message(
    engine: &LocalEngine,
    chat_id: &str,
    message_id: &str,
) -> Result<TurnChangeSetReply, RpcError> {
    match engine
        .handle(
            methods::GET_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": chat_id, "messageId": message_id }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("GetTurnChangeSet did not return a value"),
        Err(error) => Err(error),
    }
}

/// The turn-scope per-file diff text, addressed by Turn identity.
async fn file_diff_text(
    engine: &LocalEngine,
    chat_id: &str,
    message_id: &str,
    path: &str,
    cwd: &str,
) -> Result<CheckoutFileDiffText, RpcError> {
    match engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::json!({
                "checkoutId": "",
                "cwd": cwd,
                "path": path,
                "mode": "turn",
                "chatId": chat_id,
                "messageId": message_id,
                "diffChecksum": "",
            }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("GetCheckoutFileDiffText did not return a value"),
        Err(error) => Err(error),
    }
}

async fn subscribe_events(
    engine: &LocalEngine,
) -> futures::stream::BoxStream<'static, serde_json::Value> {
    let RpcReply::Stream(events) = engine
        .handle(methods::WATCH_TURN_TERMINAL_EVENTS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchTurnTerminalEvents did not return a stream");
    };
    events
}

// ---------------------------------------------------------------------------
// Unsupported and missing-Turn contract
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_non_git_workspace_reports_unsupported_not_an_empty_change_set() {
    let fixture = Fixture::new();
    let plain = TempDir::new().unwrap();
    let engine = fixture.engine(&done_provider());
    register_space(&engine, &plain.path().display().to_string(), "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;

    match get_change_set(&engine, "chat-1").await.unwrap() {
        TurnChangeSetReply::Unsupported { reason } => {
            assert!(!reason.trim().is_empty(), "unsupported carries a reason");
        }
        TurnChangeSetReply::Captured(change_set) => {
            panic!("a non-Git workspace must never look like an empty change set: {change_set:?}")
        }
    }
}

#[tokio::test]
async fn a_chat_without_a_recorded_turn_is_an_explicit_error() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&done_provider());
    register_space(&engine, &fixture.repo_path(), "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;

    let error = get_change_set(&engine, "chat-1")
        .await
        .expect_err("no Turn recorded must be an error");
    assert!(
        error.to_string().contains("no turn recorded"),
        "the UI soft-matches this phrase: {error}"
    );
}

// ---------------------------------------------------------------------------
// Baseline timing and live/final delivery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_running_turn_reports_a_live_change_set_and_settles_to_final() {
    let fixture = Fixture::new();
    // Round one writes through the real tool (attributed), round two is
    // held back so the Turn is still live with the write already in it.
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "edit the file").await;
    // Round one served AND its tool executed; round two is parked at the
    // provider, holding the Turn live.
    wait_for_requests(&provider, 2).await;

    // The write is in the live set: it is the Turn's own tool write.
    let live = captured(&engine, "chat-1").await;
    assert_eq!(live.phase, TurnChangeSetPhase::Live);
    assert_eq!(live.files.len(), 1, "{live:?}");
    assert_eq!(live.files[0].path, "README.md");
    assert_eq!(live.files[0].status, TurnFileChangeStatus::Modified);
    assert_eq!(live.additions, 1);
    assert_eq!(live.deletions, 0);

    gate.notify_one();
    settle_queue(&engine, "chat-1", true).await;

    let final_set = captured(&engine, "chat-1").await;
    assert_eq!(final_set.phase, TurnChangeSetPhase::Final);
    assert_eq!(final_set.files, live.files, "the final set is frozen");

    // Later edits — the user's own, outside any tool — do not move the
    // frozen result.
    std::fs::write(fixture.path("README.md"), "hello\nagent edit\nlater\n").unwrap();
    let again = captured(&engine, "chat-1").await;
    assert_eq!(again.files, final_set.files, "final is immutable");
}

// ---------------------------------------------------------------------------
// Dirty start, net changes, renames, binaries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_dirty_start_excludes_untouched_and_net_zero_files() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        tool_write("edited.txt", "user base\nagent touched\n"),
        // Edited then reverted to the exact turn-start bytes: net zero.
        tool_write("reverted.txt", "revert base\nagent\n"),
        tool_write("reverted.txt", "revert base\n"),
        ScriptedReply::text("done"),
    ]));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    // Pre-Turn dirt: a file the Turn never touches, one it edits, one it
    // edits and reverts to the exact turn-start bytes. External writes
    // here — they are the baseline the Turn starts from.
    std::fs::write(fixture.path("untouched.txt"), "user was here\n").unwrap();
    std::fs::write(fixture.path("edited.txt"), "user base\n").unwrap();
    std::fs::write(fixture.path("reverted.txt"), "revert base\n").unwrap();

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "touch files").await;
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
    let paths: Vec<&str> = change_set
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(paths, ["edited.txt"], "{change_set:?}");
}

#[tokio::test]
async fn renames_are_paired_and_unpairable_moves_fall_back_to_delete_plus_add() {
    let fixture = Fixture::new();
    // A changed move: the content is rewritten, so Git cannot pair it and
    // the fallback reports a separate delete and add.
    fixture.commit_files(&[("tiny.txt", "alpha beta gamma delta epsilon\n")]);
    // The moves ride bash tool calls: the commands' windows attribute their
    // deltas (rename source+destination, deletion, creation).
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        ScriptedReply::ToolCalls(vec![
            common::tool_call("b-1", "bash", serde_json::json!({ "command": "mv movable.txt moved-away.txt" })),
            common::tool_call("b-2", "bash", serde_json::json!({ "command": "rm tiny.txt" })),
            common::tool_call(
                "b-3",
                "bash",
                serde_json::json!({ "command": "printf 'nothing like the original remains here\\n' > tiny-elsewhere.txt" }),
            ),
        ]),
        ScriptedReply::text("done"),
    ]));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "move files").await;
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    let moved = change_set
        .files
        .iter()
        .find(|file| file.path == "moved-away.txt")
        .expect("the rename destination");
    assert_eq!(moved.status, TurnFileChangeStatus::Renamed);
    assert_eq!(moved.old_path.as_deref(), Some("movable.txt"));

    let fallback: Vec<(&str, TurnFileChangeStatus)> = change_set
        .files
        .iter()
        .filter(|file| file.path.starts_with("tiny"))
        .map(|file| (file.path.as_str(), file.status))
        .collect();
    assert_eq!(
        fallback,
        vec![
            ("tiny-elsewhere.txt", TurnFileChangeStatus::Added),
            ("tiny.txt", TurnFileChangeStatus::Deleted),
        ],
        "an unpairable move is a delete plus an add: {change_set:?}"
    );
    let paths: Vec<&str> = change_set
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(
        paths,
        ["moved-away.txt", "tiny-elsewhere.txt", "tiny.txt"],
        "sorted by path"
    );
}

#[tokio::test]
async fn binary_changes_keep_their_status_without_line_counts() {
    let fixture = Fixture::new();
    // A NUL byte in the content makes the file binary to Git.
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        tool_bash("b-1", "printf 'binary\\000content' > image.bin"),
        ScriptedReply::text("done"),
    ]));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "add a binary").await;
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    let entry = change_set
        .files
        .iter()
        .find(|file| file.path == "image.bin")
        .expect("the binary file");
    assert_eq!(entry.status, TurnFileChangeStatus::Added);
    assert!(entry.binary, "binary is flagged: {entry:?}");
    assert_eq!((entry.additions, entry.deletions), (0, 0));
}

#[tokio::test]
async fn a_new_file_and_a_deleted_file_carry_their_statuses() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        tool_write("created.txt", "made by the turn\n"),
        tool_bash("b-1", "rm movable.txt"),
        ScriptedReply::text("done"),
    ]));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "add and delete").await;
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    let status_of = |path: &str| {
        change_set
            .files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.status)
    };
    assert_eq!(status_of("created.txt"), Some(TurnFileChangeStatus::Added));
    assert_eq!(
        status_of("movable.txt"),
        Some(TurnFileChangeStatus::Deleted)
    );
    assert_eq!(change_set.additions, 1);
    assert_eq!(change_set.deletions, 50);
}

// ---------------------------------------------------------------------------
// Failed and interrupted Turns keep their changes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_failed_turn_keeps_its_changes_as_final() {
    let fixture = Fixture::new();
    // Round one writes through the tool; round two fails the provider.
    let provider = ScriptedProvider::new(vec![
        tool_write("partial.txt", "half done\n"),
        ScriptedReply::Failed("provider exploded".into()),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "work then fail").await;
    settle_queue(&engine, "chat-1", false).await;

    let change_set = captured(&engine, "chat-1").await;
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
    assert!(
        change_set
            .files
            .iter()
            .any(|file| file.path == "partial.txt"),
        "a failed Turn keeps its partial work: {change_set:?}"
    );
}

#[tokio::test]
async fn an_interrupted_turn_keeps_its_changes_as_final() {
    let fixture = Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        tool_write("partial.txt", "half done\n"),
        ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        },
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "work then stop").await;
    wait_for_requests(&provider, 2).await;

    engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({
                "chatId": "chat-1",
                "command": { "kind": "interrupt" },
            }),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), observed.notified())
        .await
        .expect("the transport observed the cancellation");
    finish.notify_one();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let change_set = captured(&engine, "chat-1").await;
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
    assert!(
        change_set
            .files
            .iter()
            .any(|file| file.path == "partial.txt"),
        "an interrupted Turn keeps its partial work: {change_set:?}"
    );
}

// ---------------------------------------------------------------------------
// Subagent edits belong to the parent Turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_subagent_edit_lands_in_the_parent_turn_change_set() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        // The parent delegates to a worker.
        ScriptedReply::tool_call(
            "spawn-1",
            "Agent",
            serde_json::json!({
                "subagent_type": "worker",
                "description": "Write the assigned file",
                "prompt": "Write the assigned file",
            }),
        ),
        // The worker writes into the shared working directory (full access,
        // so no approval gate parks it).
        ScriptedReply::tool_call(
            "w-1",
            "write",
            serde_json::json!({ "path": "child.txt", "content": "written by the child\n" }),
        ),
        ScriptedReply::text("child done"),
        ScriptedReply::text("parent done"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "setChatPermissionMode",
                "chatId": "chat-1",
                "mode": "full-access",
            }),
        )
        .await
        .unwrap();

    run_prompt(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "delegate the write",
    )
    .await;
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
    let child = change_set
        .files
        .iter()
        .find(|file| file.path == "child.txt")
        .expect("the child's write is part of the parent's change set");
    assert_eq!(child.status, TurnFileChangeStatus::Added);
}

// ---------------------------------------------------------------------------
// Attribution: only the Turn's own tools enter its change set
// ---------------------------------------------------------------------------

#[tokio::test]
async fn another_chats_concurrent_writes_never_land_in_this_turns_change_set() {
    // The reported scenario: two chats share one working tree; chat-1
    // writes files while chat-2 runs a plain turn. Chat-2's change set
    // must stay empty — the write belongs to chat-1's Turn, not to
    // everyone whose baseline predates it.
    let fixture = Fixture::new();
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![])
        .with_chat_script(
            "write the file",
            vec![
                tool_write("from-chat-1.txt", "chat one was here\n"),
                ScriptedReply::gated(gate.clone(), "still working"),
            ],
        )
        .with_chat_script("just chat", vec![ScriptedReply::text("done")]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    create_chat(&engine, "chat-2", "space-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "write the file").await;
    // Wait for the write itself, not just the reply: the tool must have
    // executed so the file is in the shared tree when chat-2 runs.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.path("from-chat-1.txt").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("chat-1's write executed");

    // Chat-2's whole turn runs while chat-1's write sits in the tree.
    run_prompt(&engine, "chat-2", &fixture.repo_path(), "just chat").await;
    settle_queue(&engine, "chat-2", true).await;

    let idle = captured(&engine, "chat-2").await;
    assert_eq!(idle.phase, TurnChangeSetPhase::Final);
    assert!(
        idle.files.is_empty(),
        "another chat's write is not this Turn's change: {idle:?}"
    );

    // And the write still belongs to the chat that made it.
    let live = captured(&engine, "chat-1").await;
    assert_eq!(live.phase, TurnChangeSetPhase::Live);
    assert_eq!(
        live.files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        vec!["from-chat-1.txt"],
        "{live:?}"
    );

    gate.notify_one();
    settle_queue(&engine, "chat-1", true).await;
    let final_set = captured(&engine, "chat-1").await;
    assert_eq!(final_set.phase, TurnChangeSetPhase::Final);
    assert_eq!(final_set.files.len(), 1, "{final_set:?}");
}

#[tokio::test]
async fn an_external_edit_during_the_turn_never_enters_the_change_set() {
    let fixture = Fixture::new();
    let (provider, gate) = gated_provider();
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "think a while").await;
    wait_for_requests(&provider, 1).await;
    // The user (or any other process) edits a tracked file mid-Turn —
    // outside the Turn's tools, so it is not the Turn's change.
    std::fs::write(fixture.path("README.md"), "hello\nsomeone else\n").unwrap();

    gate.notify_one();
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
    assert!(
        change_set.files.is_empty(),
        "an external edit is not the Turn's: {change_set:?}"
    );
}

#[tokio::test]
async fn a_bash_write_is_attributed_to_the_turn() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        tool_bash("b-1", "printf 'made by a command\\n' > via-bash.txt"),
        ScriptedReply::text("done"),
    ]));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "run a command").await;
    settle_queue(&engine, "chat-1", true).await;

    let change_set = captured(&engine, "chat-1").await;
    let entry = change_set
        .files
        .iter()
        .find(|file| file.path == "via-bash.txt")
        .expect("the command's write is the Turn's change");
    assert_eq!(entry.status, TurnFileChangeStatus::Added);
}

// ---------------------------------------------------------------------------
// Live stream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_watch_streams_live_frames_then_a_final_frame() {
    let fixture = Fixture::new();
    // Round one writes through the tool; round two parks, keeping the Turn
    // live while the watch streams.
    let (provider, gate) = gated_write_provider("README.md", "hello\nlive edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    let RpcReply::Stream(mut stream) = engine
        .handle(
            methods::WATCH_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTurnChangeSet did not return a stream");
    };
    // The opening frame is the current state (no Turn yet): nothing to
    // report, so the first frame arrives once the Turn exists.
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "edit live").await;
    wait_for_requests(&provider, 2).await;

    let live = tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.phase == TurnChangeSetPhase::Live
                && change_set.files.iter().any(|file| file.path == "README.md")
            {
                return change_set.clone();
            }
        }
    })
    .await
    .expect("a live frame arrives");
    assert_eq!(live.files[0].status, TurnFileChangeStatus::Modified);

    gate.notify_one();
    let final_frame = tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.phase == TurnChangeSetPhase::Final
            {
                return change_set.clone();
            }
        }
    })
    .await
    .expect("a final frame arrives");
    assert_eq!(final_frame.files, live.files);
}

#[tokio::test]
async fn the_final_frame_survives_an_auto_advanced_next_turn() {
    // Two queued Turns: releasing the first settles it while the second is
    // already admitted, so the final frame must be read by the settled
    // message id — the chat's "current Turn" is already the next one.
    let fixture = Fixture::new();
    let first = Arc::new(Notify::new());
    let second = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        // The first Turn writes through the tool, then parks: the write is
        // already in the tree when the settle happens.
        tool_write("README.md", "hello\nfirst turn edit\n"),
        ScriptedReply::gated(first.clone(), "first done"),
        ScriptedReply::gated(second.clone(), "second done"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;

    let RpcReply::Stream(mut stream) = engine
        .handle(
            methods::WATCH_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTurnChangeSet did not return a stream");
    };

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "first turn").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "second turn").await;
    wait_for_requests(&provider, 2).await;
    first.notify_one();
    // The second Turn is admitted (and replaces the current record) before
    // the final frame is read.
    wait_for_requests(&provider, 2).await;

    let final_frame = tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.phase == TurnChangeSetPhase::Final
                && change_set.files.iter().any(|file| file.path == "README.md")
            {
                return change_set.clone();
            }
        }
    })
    .await
    .expect("the settled Turn's final frame still arrives");
    assert_eq!(final_frame.additions, 1);
    second.notify_one();
}

#[tokio::test]
async fn the_watch_reports_unsupported_and_ends_on_a_non_git_root() {
    let fixture = Fixture::new();
    let plain = TempDir::new().unwrap();
    let engine = fixture.engine(&done_provider());
    register_space(&engine, &plain.path().display().to_string(), "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;

    let RpcReply::Stream(mut stream) = engine
        .handle(
            methods::WATCH_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTurnChangeSet did not return a stream");
    };
    let first: TurnChangeSetReply = serde_json::from_value(next_frame(&mut stream).await).unwrap();
    assert!(
        matches!(first, TurnChangeSetReply::Unsupported { .. }),
        "non-Git is explicit on the stream too"
    );
    let end = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("the non-Git stream ends promptly");
    assert!(end.is_none(), "the stream ends after its one frame");
}

// ---------------------------------------------------------------------------
// Persistence (ticket 02): settled Turns freeze durably, survive a restart,
// and never move with later workspace edits.
// ---------------------------------------------------------------------------

/// The barrier every persistence assertion waits on: the Turn terminal
/// event publishes only after queue completion AND the change-set record
/// are durable, while the queue watch alone can settle one await earlier.
async fn await_settled(
    engine: &LocalEngine,
    events: &mut futures::stream::BoxStream<'static, serde_json::Value>,
) -> serde_json::Value {
    settle_queue(engine, "chat-1", true).await;
    next_frame(events).await
}

#[tokio::test]
async fn a_settled_turn_change_set_is_restored_by_message_id_after_a_restart() {
    let fixture = Fixture::new();
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "edit the file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();
    let settled = await_settled(&engine, &mut events).await;
    assert_eq!(settled["messageId"], "m-1");

    let before = captured(&engine, "chat-1").await;
    assert_eq!(before.phase, TurnChangeSetPhase::Final);
    assert_eq!(before.message_id, "m-1");
    drop(engine);

    // A fresh engine on the same data dir: the settled Turn's summary comes
    // back from the persisted record, not from any live baseline.
    let engine = fixture.engine(&provider);
    match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => {
            assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
            assert_eq!(change_set.message_id, "m-1");
            assert_eq!(change_set.files, before.files, "the frozen files survive");
            assert_eq!(change_set.additions, before.additions);
            assert_eq!(change_set.deletions, before.deletions);
        }
        TurnChangeSetReply::Unsupported { reason } => {
            panic!("expected a restored change set, got unsupported: {reason}")
        }
    }

    // An unknown message id stays an explicit error, not an empty set.
    let error = captured_message(&engine, "chat-1", "never-ran")
        .await
        .expect_err("no record for that Turn");
    assert!(
        error.to_string().contains("no turn recorded"),
        "the UI soft-matches this phrase: {error}"
    );
}

#[tokio::test]
async fn the_persisted_file_diff_is_immutable_under_later_edits_and_restarts() {
    let fixture = Fixture::new();
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "edit the file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();
    await_settled(&engine, &mut events).await;
    drop(engine);

    // Later workspace edits must not pollute the settled Turn's history:
    // the persisted before/after pair is the answer, not the live tree.
    std::fs::write(
        fixture.path("README.md"),
        "hello\nuser rewrote everything\n",
    )
    .unwrap();

    let engine = fixture.engine(&provider);
    let text = file_diff_text(&engine, "chat-1", "m-1", "README.md", &fixture.repo_path())
        .await
        .unwrap();
    assert_eq!(text.old_text.as_deref(), Some("hello\n"));
    assert_eq!(text.new_text.as_deref(), Some("hello\nagent edit\n"));
    assert!(!text.stale, "an immutable pair is never stale");
    assert!(!text.binary);

    // And the same answer after a second restart, with the file changed
    // again: history does not move.
    std::fs::write(fixture.path("README.md"), "hello\nand again\n").unwrap();
    drop(engine);
    let engine = fixture.engine(&provider);
    let again = file_diff_text(&engine, "chat-1", "m-1", "README.md", &fixture.repo_path())
        .await
        .unwrap();
    assert_eq!(again.new_text, text.new_text);
}

#[tokio::test]
async fn a_deleted_file_stays_reviewable_from_the_persisted_record() {
    let fixture = Fixture::new();
    // The deletion rides a bash tool call: its window attributes it.
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        tool_bash("b-1", "rm movable.txt"),
        ScriptedReply::gated(gate.clone(), "done"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "delete a file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();
    await_settled(&engine, &mut events).await;
    drop(engine);

    let engine = fixture.engine(&provider);
    let change_set = match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => change_set,
        TurnChangeSetReply::Unsupported { reason } => panic!("unsupported: {reason}"),
    };
    assert_eq!(
        change_set
            .files
            .iter()
            .find(|file| file.path == "movable.txt")
            .map(|file| file.status),
        Some(TurnFileChangeStatus::Deleted)
    );
    let text = file_diff_text(
        &engine,
        "chat-1",
        "m-1",
        "movable.txt",
        &fixture.repo_path(),
    )
    .await
    .unwrap();
    assert_eq!(text.old_text.as_deref(), Some(movable_body().as_str()));
    assert_eq!(text.new_text, None, "the file is gone on the new side");
}

#[tokio::test]
async fn a_rename_persists_its_pre_move_old_side() {
    let fixture = Fixture::new();
    // An unmodified move Git pairs as a rename, via a bash tool call.
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        tool_bash("b-1", "mv movable.txt moved-away.txt"),
        ScriptedReply::gated(gate.clone(), "done"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "move a file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();
    await_settled(&engine, &mut events).await;
    drop(engine);

    let engine = fixture.engine(&provider);
    let change_set = match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => change_set,
        TurnChangeSetReply::Unsupported { reason } => panic!("unsupported: {reason}"),
    };
    let moved = change_set
        .files
        .iter()
        .find(|file| file.path == "moved-away.txt")
        .expect("the rename destination");
    assert_eq!(moved.status, TurnFileChangeStatus::Renamed);
    assert_eq!(moved.old_path.as_deref(), Some("movable.txt"));

    // The old side is the pre-move content, not an invented empty file.
    let text = file_diff_text(
        &engine,
        "chat-1",
        "m-1",
        "moved-away.txt",
        &fixture.repo_path(),
    )
    .await
    .unwrap();
    assert_eq!(text.old_text.as_deref(), Some(movable_body().as_str()));
    assert_eq!(text.new_text.as_deref(), Some(movable_body().as_str()));
}

#[tokio::test]
async fn history_outlives_the_repository_disappearing() {
    let fixture = Fixture::new();
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "edit the file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();
    let settled = await_settled(&engine, &mut events).await;
    let frozen_files = settled["changeSet"]["files"].clone();
    assert!(frozen_files.is_array(), "{settled}");
    drop(engine);

    // The working directory stops being a Git work tree entirely: the
    // persisted bytes still answer — history never depended on the repo
    // surviving.
    std::fs::remove_dir_all(fixture.repo_dir.path().join(".git")).unwrap();
    let engine = fixture.engine(&provider);
    let change_set = match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => change_set,
        TurnChangeSetReply::Unsupported { reason } => {
            panic!("a persisted record outranks the non-Git answer: {reason}")
        }
    };
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
    assert_eq!(
        serde_json::to_value(&change_set.files).unwrap(),
        frozen_files,
        "the frozen files survive the repository"
    );
    let text = file_diff_text(&engine, "chat-1", "m-1", "README.md", &fixture.repo_path())
        .await
        .unwrap();
    assert_eq!(text.new_text.as_deref(), Some("hello\nagent edit\n"));
}

#[tokio::test]
async fn the_terminal_event_carries_the_final_change_set_after_persistence() {
    let fixture = Fixture::new();
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "edit the file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();

    let event = await_settled(&engine, &mut events).await;
    assert_eq!(event["messageId"], "m-1");
    let change_set = &event["changeSet"];
    assert!(
        change_set.is_object(),
        "the event carries the final set: {event}"
    );
    assert_eq!(change_set["messageId"], "m-1");
    assert_eq!(change_set["phase"], "final");
    assert_eq!(change_set["files"][0]["path"], "README.md", "{change_set}");

    // The payload implies durability: the record was on disk before the
    // event was published.
    assert!(
        fixture
            .data_dir
            .path()
            .join("turn-changes/chat-1/m-1.json")
            .exists(),
        "the persisted record exists by the time the event arrives"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_change_set_persistence_failure_never_fails_the_turn_or_the_event() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "edit the file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    // Break the turn-changes directory so the durable write cannot land.
    let records = fixture.data_dir.path().join("turn-changes");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o500)).unwrap();
    gate.notify_one();

    // The Turn still settles cleanly and its event still publishes — the
    // change set is history, never Turn correctness — but the event carries
    // no payload it could not durably back.
    settle_queue(&engine, "chat-1", true).await;
    let event = next_frame(&mut events).await;
    assert_eq!(event["messageId"], "m-1");
    assert!(
        event.get("changeSet").is_none(),
        "no payload without a durable record: {event}"
    );
    let change_set = captured(&engine, "chat-1").await;
    assert_eq!(change_set.phase, TurnChangeSetPhase::Final);

    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn deleting_the_chat_removes_its_persisted_change_sets() {
    let fixture = Fixture::new();
    let (provider, gate) = gated_write_provider("README.md", "hello\nagent edit\n");
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "edit the file",
    )
    .await;
    wait_for_requests(&provider, 2).await;
    gate.notify_one();
    await_settled(&engine, &mut events).await;
    assert!(
        fixture
            .data_dir
            .path()
            .join("turn-changes/chat-1/m-1.json")
            .exists()
    );
    assert_eq!(steps(&fixture).len(), 1);

    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({ "op": "deleteChat", "chatId": "chat-1" }),
        )
        .await
        .unwrap();
    assert!(
        !fixture.data_dir.path().join("turn-changes/chat-1").exists(),
        "chat deletion reclaims the chat's change-set history"
    );
    assert!(
        !fixture.data_dir.path().join("checkpoints/chat-1").exists(),
        "and its step checkpoints"
    );
}

#[tokio::test]
async fn editing_a_settled_turn_retracts_its_change_set() {
    let fixture = Fixture::new();
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        // Turn one writes a file and completes. The replacement Turn parks
        // on the gate so its admission is observable before it can settle.
        tool_write("created.txt", "turn one\n"),
        ScriptedReply::text("done"),
        ScriptedReply::gated(gate.clone(), "fresh answer"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    let RpcReply::Stream(mut stream) = engine
        .handle(
            methods::WATCH_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTurnChangeSet did not return a stream");
    };

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "first draft",
    )
    .await;
    await_settled(&engine, &mut events).await;

    // The settled Turn's change set is captured and durable.
    let settled = match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => change_set,
        reply => panic!("expected the settled change set, got {reply:?}"),
    };
    assert_eq!(settled.phase, TurnChangeSetPhase::Final);
    assert!(settled.files.iter().any(|file| file.path == "created.txt"));
    let record = fixture.data_dir.path().join("turn-changes/chat-1/m-1.json");
    assert!(record.exists(), "the settled Turn persisted its record");

    // The watch replayed the settled final before the edit.
    tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.phase == TurnChangeSetPhase::Final
                && change_set
                    .files
                    .iter()
                    .any(|file| file.path == "created.txt")
            {
                return;
            }
        }
    })
    .await
    .expect("the settled final frame arrives");

    // The edit prunes the Turn and reruns under the same message id.
    engine
        .handle(
            methods::EDIT_LAST_MESSAGE,
            serde_json::json!({
                "chatId": "chat-1",
                "messageId": "m-1",
                "prompt": "edited prompt",
            }),
        )
        .await
        .expect("edit accepted");

    // The retraction frame closes the pruned Turn's history: same id, no
    // files — what the UI retires the card on.
    tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.message_id == "m-1"
                && change_set.phase == TurnChangeSetPhase::Final
                && change_set.files.is_empty()
            {
                return;
            }
        }
    })
    .await
    .expect("the retraction frame arrives");
    assert!(
        !record.exists(),
        "the pruned Turn's persisted record is retracted"
    );

    // The replacement Turn admitted under the same id reports its own live
    // set — empty (its baseline includes created.txt), never the pruned
    // Turn's stale files.
    wait_for_requests(&provider, 3).await;
    match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => {
            assert_eq!(change_set.phase, TurnChangeSetPhase::Live);
            assert!(
                change_set.files.is_empty(),
                "the replacement Turn starts from a fresh baseline: {change_set:?}"
            );
        }
        reply => panic!("expected the replacement Turn's live set, got {reply:?}"),
    }

    // The replacement settles net-zero: no stale card can come back.
    gate.notify_one();
    await_settled(&engine, &mut events).await;
    match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => {
            assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
            assert!(change_set.files.is_empty());
        }
        reply => panic!("expected the replacement Turn's final set, got {reply:?}"),
    }
}

#[tokio::test]
async fn editing_a_live_turn_retracts_its_change_set() {
    let fixture = Fixture::new();
    // Turn one executes its write, then parks on round two — live, with
    // changes on disk. The replacement parks too, so the record checks
    // below cannot race its settlement.
    let turn_one_gate = Arc::new(Notify::new());
    let replacement_gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        tool_write("live.txt", "turn one\n"),
        ScriptedReply::gated(turn_one_gate, "done"),
        ScriptedReply::gated(replacement_gate.clone(), "fresh answer"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    let mut events = subscribe_events(&engine).await;

    let RpcReply::Stream(mut stream) = engine
        .handle(
            methods::WATCH_TURN_CHANGE_SET,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTurnChangeSet did not return a stream");
    };

    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "m-1",
        "first draft",
    )
    .await;
    wait_for_requests(&provider, 2).await;

    // The Turn is live mid-run: its card shows the write it already made.
    tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.phase == TurnChangeSetPhase::Live
                && change_set.files.iter().any(|file| file.path == "live.txt")
            {
                return;
            }
        }
    })
    .await
    .expect("the live frame arrives");

    // Editing cancels the Turn mid-run. Its cleanup freezes and persists
    // the interrupted Turn's record (ADR-turn-change-sets-and-review retains partial work) before
    // the edit path retracts it — the wait on the execution lock orders
    // that cleanup ahead of the delete, so no record may survive the edit.
    engine
        .handle(
            methods::EDIT_LAST_MESSAGE,
            serde_json::json!({
                "chatId": "chat-1",
                "messageId": "m-1",
                "prompt": "edited prompt",
            }),
        )
        .await
        .expect("edit accepted");

    tokio::time::timeout(WATCH_FRAME_WAIT, async {
        loop {
            let frame: TurnChangeSetReply =
                serde_json::from_value(watch_frame(&mut stream).await).unwrap();
            if let TurnChangeSetReply::Captured(change_set) = &frame
                && change_set.message_id == "m-1"
                && change_set.phase == TurnChangeSetPhase::Final
                && change_set.files.is_empty()
            {
                return;
            }
        }
    })
    .await
    .expect("the retraction frame arrives");
    let record = fixture.data_dir.path().join("turn-changes/chat-1/m-1.json");
    assert!(
        !record.exists(),
        "the interrupted Turn's cleanup-persisted record is retracted with it"
    );

    // The replacement runs under the same id from a fresh baseline that
    // already contains the retained write, so it reports nothing.
    wait_for_requests(&provider, 3).await;
    match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => {
            assert_eq!(change_set.phase, TurnChangeSetPhase::Live);
            assert!(
                change_set.files.is_empty(),
                "the replacement starts from a fresh baseline: {change_set:?}"
            );
        }
        reply => panic!("expected the replacement Turn's live set, got {reply:?}"),
    }
    replacement_gate.notify_one();
    await_settled(&engine, &mut events).await;
    match captured_message(&engine, "chat-1", "m-1").await.unwrap() {
        TurnChangeSetReply::Captured(change_set) => {
            assert_eq!(change_set.phase, TurnChangeSetPhase::Final);
            assert!(change_set.files.is_empty());
        }
        reply => panic!("expected the replacement Turn's final set, got {reply:?}"),
    }
}

// ---------------------------------------------------------------------------
// Step checkpoints (ADR-step-checkpoints-in-a-chat-owned-object-store)
// ---------------------------------------------------------------------------

/// The chat's recorded steps, oldest first.
fn steps(fixture: &Fixture) -> Vec<serde_json::Value> {
    let path = fixture
        .data_dir
        .path()
        .join("checkpoints/chat-1/steps.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// One side's bytes from the chat's store; `None` for an absent file.
fn side_bytes(fixture: &Fixture, side: &serde_json::Value) -> Option<Vec<u8>> {
    match side["kind"].as_str().unwrap() {
        "absent" => None,
        "blob" => {
            let store =
                Repository::open_bare(fixture.data_dir.path().join("checkpoints/chat-1/objects"))
                    .unwrap();
            let oid = git2::Oid::from_str(side["id"].as_str().unwrap()).unwrap();
            Some(store.find_blob(oid).unwrap().content().to_vec())
        }
        other => panic!("unexpected side {other}"),
    }
}

/// `(path, before, after)`.
type StepFile = (String, Option<Vec<u8>>, Option<Vec<u8>>);

/// One step's files.
fn step_files(fixture: &Fixture, step: &serde_json::Value) -> Vec<StepFile> {
    step["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            (
                file["path"].as_str().unwrap().to_string(),
                side_bytes(fixture, &file["before"]),
                side_bytes(fixture, &file["after"]),
            )
        })
        .collect()
}

#[tokio::test]
async fn each_changing_call_records_exact_before_and_after_bytes() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        tool_write("new.txt", "fresh\n"),
        ScriptedReply::tool_call(
            "e-1",
            "edit",
            serde_json::json!({
                "path": "README.md",
                "edits": [{ "oldText": "hello", "newText": "hi" }],
            }),
        ),
        tool_bash("b-1", "printf 'by bash' > dirty.txt && rm movable.txt"),
        // Changes nothing: no step.
        tool_bash("b-2", "true"),
        ScriptedReply::text("done"),
    ]));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    // Pre-Turn dirt whose bytes no patch text round-trips: CRLF, and no
    // final newline.
    std::fs::write(fixture.path("dirty.txt"), "user\r\nno newline").unwrap();

    run_prompt(&engine, "chat-1", &fixture.repo_path(), "touch files").await;
    settle_queue(&engine, "chat-1", true).await;

    let steps = steps(&fixture);
    let calls: Vec<&str> = steps
        .iter()
        .map(|step| step["toolCallId"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ["w-1", "e-1", "b-1"]);
    assert_eq!(
        step_files(&fixture, &steps[0]),
        [("new.txt".into(), None, Some(b"fresh\n".to_vec()))]
    );
    assert_eq!(
        step_files(&fixture, &steps[1]),
        [(
            "README.md".into(),
            Some(b"hello\n".to_vec()),
            Some(b"hi\n".to_vec())
        )]
    );
    let mut bash = step_files(&fixture, &steps[2]);
    bash.sort();
    assert_eq!(
        bash,
        [
            (
                "dirty.txt".into(),
                Some(b"user\r\nno newline".to_vec()),
                Some(b"by bash".to_vec())
            ),
            (
                "movable.txt".into(),
                Some(movable_body().into_bytes()),
                None
            ),
        ]
    );
    assert_eq!(steps[2]["toolName"], "bash");
}

#[tokio::test]
async fn a_non_git_workspace_records_no_steps() {
    let fixture = Fixture::new();
    let plain = TempDir::new().unwrap();
    let engine = fixture.engine(&ScriptedProvider::new(vec![
        tool_write("note.txt", "plain\n"),
        ScriptedReply::text("done"),
    ]));
    register_space(&engine, &plain.path().display().to_string(), "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;
    save_key(&engine).await;
    grant_full_access(&engine, "chat-1").await;

    run_prompt(
        &engine,
        "chat-1",
        &plain.path().display().to_string(),
        "write",
    )
    .await;
    settle_queue(&engine, "chat-1", true).await;

    assert_eq!(
        std::fs::read_to_string(plain.path().join("note.txt")).unwrap(),
        "plain\n"
    );
    assert!(!fixture.data_dir.path().join("checkpoints").exists());
}

/// Wait for `path` to exist (a running call's visible effect).
async fn wait_for_file(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "{path:?} never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Remove a worktree file a just-dropped engine was reading. The queue
/// driver's settle captures the final change set past the queue-idle
/// frame this suite waits on, and Windows reports a lingering sharing
/// violation (OS error 32) for a moment after those handles close — so a
/// removal right after `drop(engine)` races the release there and only
/// there. The wait is bounded: a holder that never lets go is a finding,
/// not something to wait out.
async fn remove_after_settle_releases(path: impl AsRef<std::path::Path>) {
    let path = path.as_ref();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(error)
                if error.raw_os_error() == Some(32) && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("removing {path:?}: {error}"),
        }
    }
}

#[tokio::test]
async fn a_call_a_crash_cut_off_tells_the_resumed_model_what_it_changed() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        tool_bash(
            "b-1",
            "printf partial > half.txt && rm movable.txt && sleep 30",
        ),
        ScriptedReply::text("resumed"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "long command").await;

    // The command is mid-run: its start is on disk. A hard kill runs no
    // destructor, so keep a copy to put back after the drop.
    let running = fixture
        .data_dir
        .path()
        .join("checkpoints/chat-1/running/b-1.json");
    wait_for_file(&running).await;
    wait_for_file(&fixture.path("half.txt")).await;
    while fixture.path("movable.txt").exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let start = std::fs::read(&running).unwrap();
    drop(engine);
    std::fs::write(&running, start).unwrap();

    let engine = fixture.engine(&provider);
    common::wait_for_transcript(&engine, "chat-1", "resumed").await;

    let requests = provider.requests();
    let result = common::summarize(&requests[1].messages)
        .into_iter()
        .find(|line| line.starts_with("toolresult:b-1:"))
        .unwrap();
    assert!(result.contains("may have partly run"), "{result}");
    assert!(
        result.contains(
            "Since it started, these files in the working tree changed: \
             half.txt (created), movable.txt (deleted)."
        ),
        "{result}"
    );
    assert!(!running.exists());
    let steps = steps(&fixture);
    let interrupted = steps
        .iter()
        .find(|step| step["toolCallId"] == "b-1")
        .unwrap();
    assert_eq!(interrupted["interrupted"], true);
    let mut files = step_files(&fixture, interrupted);
    files.sort();
    assert_eq!(
        files,
        [
            ("half.txt".into(), None, Some(b"partial".to_vec())),
            (
                "movable.txt".into(),
                Some(movable_body().into_bytes()),
                None
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Rewind to a message (RewindToMessage / ConfirmRewind)
// ---------------------------------------------------------------------------

/// Plan a rewind of the chat to `message_id`: the engine itself
/// interrupts a Turn that is still running and waits out its settle, so
/// one call is the whole orchestration.
async fn rewind_plan(engine: &LocalEngine, message_id: &str) -> holt_proto::RewindReply {
    rewind_plan_result(engine, message_id)
        .await
        .expect("the plan succeeds")
}

/// Plan a rewind, keeping the refusal.
async fn rewind_plan_result(
    engine: &LocalEngine,
    message_id: &str,
) -> Result<holt_proto::RewindReply, RpcError> {
    let reply = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            serde_json::json!({ "chatId": "chat-1", "messageId": message_id }),
        )
        .await;
    match reply {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Err(error) => Err(error),
        Ok(_) => panic!("unary reply"),
    }
}

/// Confirm the staged rewind.
async fn rewind_confirm(
    engine: &LocalEngine,
    plan_id: &str,
) -> Result<holt_proto::RewindReply, RpcError> {
    let reply = engine
        .handle(
            methods::CONFIRM_REWIND,
            serde_json::json!({ "chatId": "chat-1", "planId": plan_id }),
        )
        .await;
    match reply {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Err(error) => Err(error),
        Ok(_) => panic!("unary reply"),
    }
}

/// A Turn of three steps: write a.txt, then one bash that rewrites it,
/// creates b.txt and deletes README.md.
fn three_step_provider(after: Vec<ScriptedReply>) -> ScriptedProvider {
    let mut replies = vec![
        ScriptedReply::tool_call(
            "w-1",
            "write",
            serde_json::json!({ "path": "a.txt", "content": "one\n" }),
        ),
        tool_bash(
            "b-1",
            "printf 'two\\n' > a.txt && printf 'x' > b.txt && rm README.md",
        ),
        ScriptedReply::text("done"),
    ];
    replies.extend(after);
    ScriptedProvider::new(replies)
}

/// A second Turn's script: one write of c.txt, then a closing text.
fn later_work_provider() -> Vec<ScriptedReply> {
    vec![
        ScriptedReply::tool_call(
            "c-1",
            "write",
            serde_json::json!({ "path": "c.txt", "content": "see\n" }),
        ),
        ScriptedReply::text("done more"),
    ]
}

#[tokio::test]
async fn a_rewind_puts_the_files_back_and_cuts_the_conversation_before_the_message() {
    use holt_proto::{RewindAction, RewindFile};
    let fixture = Fixture::new();
    let provider = three_step_provider(vec![ScriptedReply::text("after the rewind")]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    assert!(fixture.path("b.txt").exists());

    let plan = rewind_plan(&engine, &common::message_id("three steps")).await;
    let mut files = plan.files.clone();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        files,
        [
            RewindFile {
                path: "README.md".into(),
                action: RewindAction::Restore
            },
            RewindFile {
                path: "a.txt".into(),
                action: RewindAction::Delete
            },
            RewindFile {
                path: "b.txt".into(),
                action: RewindAction::Delete
            },
        ]
    );
    assert!(plan.conflicts.is_empty() && !plan.applied);
    assert!(fixture.path("b.txt").exists(), "a plan writes nothing");

    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied);
    // The Turn found a.txt and b.txt absent and README.md clean.
    assert!(!fixture.path("a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.path("README.md")).unwrap(),
        "hello\n"
    );
    assert!(!fixture.path("b.txt").exists());
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        snapshot["reset"].as_array().unwrap().is_empty(),
        "the message and its Turn leave the conversation"
    );
    assert_eq!(
        common::transcript_tool_ids(&snapshot),
        Vec::<String>::new(),
        "the undone steps leave the conversation"
    );
    assert_eq!(
        steps(&fixture),
        Vec::<serde_json::Value>::new(),
        "the undone steps leave the log"
    );
    let records = std::fs::read_dir(fixture.data_dir.path().join("turn-changes/chat-1"))
        .map(|dir| dir.count())
        .unwrap_or(0);
    assert_eq!(records, 0, "the cut Turn's change set is retracted");

    // The next Turn's model starts over: nothing of the rewound Turn
    // remains in the request.
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "go another way").await;
    settle_queue(&engine, "chat-1", true).await;
    let requests = provider.requests();
    assert_eq!(
        common::summarize(&requests.last().unwrap().messages),
        ["user:go another way"],
    );
}

#[tokio::test]
async fn a_rewind_to_a_middle_message_keeps_the_earlier_turns() {
    let fixture = Fixture::new();
    let provider = three_step_provider(later_work_provider());
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "later work").await;
    settle_queue(&engine, "chat-1", true).await;
    assert!(fixture.path("c.txt").exists());

    // The first Turn's file state is not the rewind's business: only the
    // second Turn's changes go back.
    let plan = rewind_plan(&engine, &common::message_id("later work")).await;
    assert!(plan.conflicts.is_empty() && !plan.applied);
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].path, "c.txt");

    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied);
    assert!(!fixture.path("c.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.path("a.txt")).unwrap(),
        "two\n"
    );
    assert!(
        !fixture.path("README.md").exists(),
        "the kept Turn keeps its work"
    );
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert_eq!(
        common::transcript_tool_ids(&snapshot),
        ["w-1", "b-1"],
        "the kept Turn stays in the conversation"
    );
    let calls: Vec<String> = steps(&fixture)
        .iter()
        .map(|step| step["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(calls, ["w-1", "b-1"], "the kept Turn keeps its steps");
    let records = std::fs::read_dir(fixture.data_dir.path().join("turn-changes/chat-1"))
        .map(|dir| dir.count())
        .unwrap_or(0);
    assert_eq!(records, 1, "only the cut Turn's change set is retracted");

    // The next Turn's model sees the conversation through the kept Turn.
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "go another way").await;
    settle_queue(&engine, "chat-1", true).await;
    let requests = provider.requests();
    let shown = common::summarize(&requests.last().unwrap().messages);
    assert_eq!(shown.last().unwrap(), "user:go another way");
    assert_eq!(shown[shown.len() - 2], "assistant:text:done", "{shown:?}");
    assert!(
        shown.iter().any(|line| line.starts_with("toolresult:b-1:")),
        "{shown:?}"
    );
}

#[tokio::test]
async fn a_file_that_moved_on_refuses_the_whole_rewind() {
    use holt_proto::{RewindConflict, RewindConflictReason};
    let fixture = Fixture::new();
    let engine = fixture.engine(&three_step_provider(Vec::new()));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    // The user edits a file the rewind would put back.
    std::fs::write(fixture.path("a.txt"), "mine\n").unwrap();

    let reply = rewind_plan(&engine, &common::message_id("three steps")).await;
    assert!(!reply.applied);
    assert_eq!(
        reply.conflicts,
        [RewindConflict {
            path: "a.txt".into(),
            reason: RewindConflictReason::Changed
        }]
    );
    // A plan a conflict refused is never staged, so it cannot be
    // confirmed.
    let Err(RpcError::Failed(message)) = rewind_confirm(&engine, &reply.plan_id).await else {
        panic!("expected the confirm to refuse")
    };
    assert_eq!(message, "no rewind is waiting to be confirmed");
    assert!(fixture.path("b.txt").exists(), "nothing was written");
    assert!(!fixture.path("README.md").exists());
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    let shown = common::transcript_tool_ids(&snapshot);
    assert!(
        shown.iter().any(|id| id == "b-1"),
        "the conversation is untouched: {shown:?}"
    );
    assert_eq!(steps(&fixture).len(), 2);
}

#[tokio::test]
async fn a_confirm_without_a_staged_plan_refuses() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&three_step_provider(Vec::new()));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;

    let refused = engine
        .handle(
            methods::CONFIRM_REWIND,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await;
    let Err(RpcError::Failed(message)) = refused else {
        panic!("expected a refusal")
    };
    assert_eq!(message, "no rewind is waiting to be confirmed");
    assert!(fixture.path("b.txt").exists(), "nothing was written");
    assert_eq!(steps(&fixture).len(), 2);
}

#[tokio::test]
async fn a_stale_plan_id_cannot_confirm_any_rewind() {
    let fixture = Fixture::new();
    let provider = three_step_provider(later_work_provider());
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "later work").await;
    settle_queue(&engine, "chat-1", true).await;
    let stale = rewind_plan(&engine, &common::message_id("three steps")).await;
    let current = rewind_plan(&engine, &common::message_id("later work")).await;
    assert_ne!(stale.plan_id, current.plan_id);

    let Err(error) = rewind_confirm(&engine, &stale.plan_id).await else {
        panic!("a replaced plan cannot be confirmed")
    };
    assert!(error.to_string().contains("plan was replaced"), "{error}");
    assert!(fixture.path("a.txt").exists());
    assert!(fixture.path("c.txt").exists());
    let transcript = common::transcript_snapshot(&engine, "chat-1").await;
    assert_eq!(
        common::transcript_tool_ids(&transcript),
        ["w-1", "b-1", "c-1"]
    );
}

/// A confirm re-plans what moved on since the dialog opened and applies
/// the fresh plan, anchored on the message the user confirmed: the later
/// Turn's work joins the undo instead of refusing.
#[tokio::test]
async fn a_confirm_replans_what_moved_on_and_applies_it() {
    let fixture = Fixture::new();
    let provider = three_step_provider(later_work_provider());
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    let plan = rewind_plan(&engine, &common::message_id("three steps")).await;
    assert!(plan.conflicts.is_empty() && !plan.applied);
    assert_eq!(plan.pending_count, 0, "nothing is queued at plan time");
    assert!(!plan.will_stop_turn);

    // The chat moves on after the plan: a second Turn changes c.txt.
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "later work").await;
    settle_queue(&engine, "chat-1", true).await;
    assert!(fixture.path("c.txt").exists());

    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied);
    assert!(!fixture.path("a.txt").exists());
    assert!(!fixture.path("b.txt").exists());
    assert!(
        !fixture.path("c.txt").exists(),
        "the later Turn joins the undo"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.path("README.md")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        steps(&fixture),
        Vec::<serde_json::Value>::new(),
        "every undone step leaves the log"
    );
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        snapshot["reset"].as_array().unwrap().is_empty(),
        "both Turns leave the conversation"
    );
}

#[tokio::test]
async fn a_conversation_only_rewind_cuts_without_touching_files() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("just words")]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "no tools").await;
    settle_queue(&engine, "chat-1", true).await;

    let plan = rewind_plan(&engine, &common::message_id("no tools")).await;
    assert!(plan.files.is_empty() && plan.conflicts.is_empty() && !plan.applied);
    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied);
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(snapshot["reset"].as_array().unwrap().is_empty());
    assert!(
        fixture.path("README.md").exists(),
        "the work tree is untouched"
    );
    assert_eq!(steps(&fixture), Vec::<serde_json::Value>::new());
}

#[tokio::test]
async fn a_rewind_record_failure_keeps_the_queue_and_conversation() {
    let fixture = Fixture::new();
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("just words"),
        ScriptedReply::gated(gate.clone(), "later"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "no tools").await;
    settle_queue(&engine, "chat-1", true).await;
    park_two_sends_behind_a_stop(&fixture, &engine, &provider, &gate).await;

    let plan = rewind_plan(&engine, &common::message_id("no tools")).await;

    let checkpoint_dir = fixture.data_dir.path().join("checkpoints/chat-1");
    if checkpoint_dir.is_dir() {
        std::fs::remove_dir_all(&checkpoint_dir).unwrap();
    }
    std::fs::create_dir_all(checkpoint_dir.parent().unwrap()).unwrap();
    std::fs::write(&checkpoint_dir, "not a directory").unwrap();
    let Err(error) = rewind_confirm(&engine, &plan.plan_id).await else {
        panic!("the unwritable record refuses the apply")
    };
    assert!(error.to_string().contains("record the rewind"), "{error}");

    let queue = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(
        queue["pending"].as_array().map(Vec::len),
        Some(2),
        "{queue}"
    );
    assert!(queue["paused"].as_bool().unwrap());
    let transcript = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(!transcript["reset"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_rewind_apply_fences_new_work_until_recovery() {
    let fixture = Fixture::new();
    let provider = three_step_provider(Vec::new());
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    let plan = rewind_plan(&engine, &common::message_id("three steps")).await;

    let history = fixture.data_dir.path().join("history/chat-1.jsonl");
    let backup = fixture.data_dir.path().join("history/chat-1.backup");
    std::fs::rename(&history, &backup).unwrap();
    std::fs::create_dir(&history).unwrap();
    let Err(error) = rewind_confirm(&engine, &plan.plan_id).await else {
        panic!("the History rewrite failure interrupts the apply")
    };
    assert!(error.to_string().contains("rewind"), "{error}");
    let requests = provider.requests().len();
    let refused = queue_run_result(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "after-failure",
        "must not run before recovery",
        serde_json::Value::Null,
    )
    .await;
    assert!(refused.is_err(), "a pending rewind fences admission");
    assert_eq!(provider.requests().len(), requests);

    std::fs::remove_dir_all(&history).unwrap();
    std::fs::rename(&backup, &history).unwrap();
    drop(engine);
    let engine = fixture.engine(&provider);
    let queue = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(queue["pending"], serde_json::json!([]), "{queue}");
    assert!(queue["error"].is_null(), "{queue}");
    let transcript = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(transcript["reset"].as_array().unwrap().is_empty());
    assert!(!fixture.path("a.txt").exists());
    assert!(!fixture.path("b.txt").exists());
    assert_eq!(provider.requests().len(), requests);
}

#[tokio::test]
async fn a_rewind_a_crash_cut_off_is_finished_by_the_next_load() {
    let fixture = Fixture::new();
    let gate = Arc::new(Notify::new());
    let provider = three_step_provider(vec![ScriptedReply::gated(gate.clone(), "later")]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    park_two_sends_behind_a_stop(&fixture, &engine, &provider, &gate).await;
    // Let the settled Turn release the chat before the "crash".
    rewind_plan(&engine, &common::message_id("three steps")).await;
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    let entries = snapshot["reset"].as_array().unwrap();
    let target = entries
        .iter()
        .position(|entry| entry["role"] == "user")
        .unwrap();
    let entry = &entries[target];
    let message_id = entry["id"].as_str().unwrap().to_string();
    let created_at = entry["createdAt"].as_i64().unwrap();
    // The cut takes every user Turn from the target on — the stopped
    // second Turn included.
    let cut_turns: Vec<&str> = entries[target..]
        .iter()
        .filter(|entry| entry["role"] == "user")
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    drop(engine);

    // The rewind was written down, then the process died before any of it
    // ran — except one file write that landed. The writes are the two
    // steps' net change: each path back to its first before side.
    let mut writes: Vec<serde_json::Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for step in steps(&fixture) {
        for file in step["files"].as_array().unwrap() {
            let path = file["path"].as_str().unwrap().to_string();
            if seen.insert(path.clone()) {
                writes.push(serde_json::json!({
                    "path": path,
                    "target": file["before"],
                }));
            }
        }
    }
    let workdir = std::fs::canonicalize(fixture.repo_dir.path()).unwrap();
    std::fs::write(
        fixture
            .data_dir
            .path()
            .join("checkpoints/chat-1/rewind.json"),
        serde_json::to_vec(&serde_json::json!({
            "messageId": message_id,
            "createdAt": created_at,
            "cutTurns": cut_turns,
            "workdir": workdir,
            "writes": writes,
            "undone": ["w-1", "b-1"],
        }))
        .unwrap(),
    )
    .unwrap();
    remove_after_settle_releases(fixture.path("a.txt")).await;

    let engine = fixture.engine(&provider);
    let queue = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(queue["pending"], serde_json::json!([]), "{queue}");
    assert!(!queue["paused"].as_bool().unwrap(), "{queue}");
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        snapshot["reset"].as_array().unwrap().is_empty(),
        "the rewind cut the conversation before the message"
    );
    assert!(!fixture.path("a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.path("README.md")).unwrap(),
        "hello\n"
    );
    assert!(!fixture.path("b.txt").exists());
    assert_eq!(self::steps(&fixture).len(), 0);
    assert!(
        !fixture
            .data_dir
            .path()
            .join("checkpoints/chat-1/rewind.json")
            .exists()
    );
}

#[tokio::test]
async fn a_message_older_than_the_kept_checkpoints_cannot_be_rewound_to() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&three_step_provider(Vec::new()));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    rewind_plan(&engine, &common::message_id("three steps")).await;
    // The limits dropped steps newer than the rewind point.
    std::fs::write(
        fixture
            .data_dir
            .path()
            .join("checkpoints/chat-1/dropped.json"),
        serde_json::to_vec(&serde_json::json!({ "until": i64::MAX })).unwrap(),
    )
    .unwrap();

    let refused = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            serde_json::json!({
                "chatId": "chat-1",
                "messageId": common::message_id("three steps"),
            }),
        )
        .await;
    let Err(RpcError::Failed(message)) = refused else {
        panic!("expected a refusal")
    };
    assert!(message.contains("older than the checkpoints"), "{message}");
    assert!(fixture.path("b.txt").exists());
}

/// A rewind asked while a Turn is still running interrupts it and waits
/// out its settle instead of refusing: the plan lands on the chat the
/// interrupted Turn leaves behind, and the apply puts its partial work
/// back with the rest of the cut.
#[tokio::test]
async fn a_rewind_while_a_turn_runs_interrupts_it_and_waits_out_the_settle() {
    let fixture = Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        tool_write("a.txt", "one\n"),
        ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        },
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "work then stop").await;
    wait_for_requests(&provider, 2).await;
    assert!(fixture.path("a.txt").exists());

    // A file the running Turn already wrote moves underneath the plan:
    // the verdict is provisional while the run holds the file, and the
    // confirm stops the run and re-derives — the plan must not dead-end
    // on a race the stop resolves.
    std::fs::write(fixture.path("a.txt"), "external\n").unwrap();
    // The plan is read-only: the Turn keeps running while the dialog is
    // open — canceling the dialog must leave the run untouched — and the
    // plan says the confirm will stop it instead of stopping it here.
    let plan = rewind_plan(&engine, &common::message_id("work then stop")).await;
    assert!(plan.will_stop_turn, "the plan reports the live run");
    assert_eq!(plan.turns, 1, "the interrupted Turn is the cut");
    assert_eq!(plan.steps, 1);
    assert!(
        plan.conflicts.is_empty(),
        "a live Turn's in-flight writes are not a verdict: {plan:?}"
    );
    // Back to the step's recorded after side, so the post-stop
    // re-derivation finds the honest state.
    std::fs::write(fixture.path("a.txt"), "one\n").unwrap();

    // The confirm is the stop: its interrupt reaches the transport; the
    // test releases its terminal event so the Turn settles while the
    // confirm is waiting.
    let release = tokio::spawn(async move {
        observed.notified().await;
        finish.notify_one();
    });
    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    release.await.unwrap();
    assert!(done.applied);
    assert!(
        !fixture.path("a.txt").exists(),
        "the partial write goes back"
    );
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        snapshot["reset"].as_array().unwrap().is_empty(),
        "the interrupted Turn leaves the conversation"
    );
    assert_eq!(steps(&fixture), Vec::<serde_json::Value>::new());
}

/// A record the retired step-cut build wrote (keyed by `toolCallId`) is
/// finished by the chat's next load under that build's own cut.
#[tokio::test]
async fn an_old_format_rewind_record_is_finished_by_the_next_load() {
    let fixture = Fixture::new();
    let provider = three_step_provider(Vec::new());
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    drop(engine);

    // The step-cut build's record: cut after the results of the assistant
    // message that made `w-1`, undo `b-1`'s files.
    let bash = steps(&fixture)
        .into_iter()
        .find(|step| step["toolCallId"] == "b-1")
        .unwrap();
    let writes: Vec<serde_json::Value> = bash["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| serde_json::json!({ "path": file["path"], "target": file["before"] }))
        .collect();
    let workdir = std::fs::canonicalize(fixture.repo_dir.path()).unwrap();
    std::fs::write(
        fixture
            .data_dir
            .path()
            .join("checkpoints/chat-1/rewind.json"),
        serde_json::to_vec(&serde_json::json!({
            "toolCallId": "w-1",
            "workdir": workdir,
            "writes": writes,
            "undone": ["b-1"],
        }))
        .unwrap(),
    )
    .unwrap();

    let engine = fixture.engine(&provider);
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert_eq!(
        common::transcript_tool_ids(&snapshot),
        ["w-1"],
        "the old record's own cut is honored"
    );
    assert!(!fixture.path("b.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.path("README.md")).unwrap(),
        "hello\n"
    );
    assert_eq!(steps(&fixture).len(), 1);
    assert!(
        !fixture
            .data_dir
            .path()
            .join("checkpoints/chat-1/rewind.json")
            .exists(),
        "the finished record is cleaned up"
    );
}

/// Steps exist but the work tree can no longer be discovered: the refusal
/// carries the house-stable non-Git phrase, not git2's raw message.
#[tokio::test]
async fn a_rewind_in_a_working_tree_that_disappeared_refuses_with_the_stable_reason() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&three_step_provider(Vec::new()));
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    std::fs::remove_dir_all(fixture.repo_dir.path().join(".git")).unwrap();

    let refused = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            serde_json::json!({
                "chatId": "chat-1",
                "messageId": common::message_id("three steps"),
            }),
        )
        .await;
    let Err(RpcError::Failed(message)) = refused else {
        panic!("expected a refusal")
    };
    assert_eq!(
        message, "the chat's working directory is not a Git work tree",
        "the refusal is the house-stable phrase, not git2's raw message"
    );
    assert!(fixture.path("b.txt").exists(), "nothing was written");
}

/// Queued prompts point at a conversation the cut is about to remove: the
/// confirm sweeps them with it, and the pause the Stop parked lifts
/// with the last deletion — the queue comes back clean, not parked.
#[tokio::test]
async fn a_confirm_sweeps_queued_items_and_lifts_the_pause() {
    let fixture = Fixture::new();
    let gate = Arc::new(Notify::new());
    let provider = three_step_provider(vec![ScriptedReply::gated(gate.clone(), "later")]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    park_two_sends_behind_a_stop(&fixture, &engine, &provider, &gate).await;

    let plan = rewind_plan(&engine, &common::message_id("three steps")).await;
    assert!(plan.conflicts.is_empty() && !plan.applied);
    assert_eq!(
        plan.pending_count, 2,
        "the plan reports what the sweep deletes"
    );
    assert!(!plan.will_stop_turn, "nothing is running");

    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied);
    // The queue comes back clean, not parked: empty, unpaused, nothing
    // active — asserted on the state itself, not just the watch going
    // quiet.
    settle_queue(&engine, "chat-1", true).await;
    let snapshot = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(snapshot["pending"], serde_json::json!([]), "{snapshot}");
    assert_eq!(snapshot["paused"], serde_json::json!(false), "{snapshot}");
    assert!(snapshot["activeMessageId"].is_null(), "{snapshot}");
    let plan_after = rewind_plan_result(&engine, &common::message_id("three steps")).await;
    let Err(RpcError::Failed(message)) = plan_after else {
        panic!("the rewound message is gone from the conversation")
    };
    assert_eq!(
        message,
        "that message is no longer in the conversation (compacted or rewound)"
    );
    assert!(!fixture.path("a.txt").exists(), "the rewind itself applied");
}

/// A confirm the re-derivation refuses must not eat the queue: the sweep
/// dies with the apply, never with a refusal. The user's own pause stands
/// (parked the way a Stop during a run leaves it — see
/// `park_two_sends_behind_a_stop`).
#[tokio::test]
async fn a_confirm_refused_by_new_conflicts_keeps_the_queue() {
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = three_step_provider(vec![ScriptedReply::gated(gate.clone(), "later")]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    park_two_sends_behind_a_stop(&fixture, &engine, &provider, &gate).await;

    let plan = rewind_plan(&engine, &common::message_id("three steps")).await;
    std::fs::write(fixture.path("b.txt"), "moved on\n").unwrap();

    let refused = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(!refused.applied, "the conflict refuses");
    assert!(!refused.conflicts.is_empty(), "the refusal carries its why");
    let snapshot = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(
        snapshot["pending"].as_array().map(Vec::len),
        Some(2),
        "the queued prompts survive the refusal: {snapshot}"
    );
    assert_eq!(
        snapshot["paused"],
        serde_json::json!(true),
        "the user's own pause stands: {snapshot}"
    );
    assert!(snapshot["activeMessageId"].is_null());
    assert_eq!(
        std::fs::read_to_string(fixture.path("b.txt")).unwrap(),
        "moved on\n",
        "nothing was written"
    );
    assert!(fixture.path("a.txt").exists());
    let transcript = common::transcript_snapshot(&engine, "chat-1").await;
    assert_eq!(
        common::transcript_tool_ids(&transcript),
        ["w-1", "b-1"],
        "the conversation is untouched"
    );
}

#[tokio::test]
async fn a_refused_confirm_preserves_a_pause_chosen_while_it_waits() {
    let fixture = Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = three_step_provider(vec![ScriptedReply::Cancelling {
        observed: observed.clone(),
        finish: finish.clone(),
    }]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "second turn").await;
    wait_for_requests(&provider, 4).await;
    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "parked-1",
        "parked work",
    )
    .await;
    queue_run(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "parked-2",
        "more parked work",
    )
    .await;
    let plan = rewind_plan(&engine, &common::message_id("three steps")).await;
    std::fs::write(fixture.path("b.txt"), "moved on\n").unwrap();

    let confirm = rewind_confirm(&engine, &plan.plan_id);
    let pause_while_waiting = async {
        observed.notified().await;
        engine
            .handle(
                methods::QUEUE_COMMAND,
                serde_json::json!({"chatId": "chat-1", "command": {"kind": "interrupt"}}),
            )
            .await
            .unwrap();
        finish.notify_one();
    };
    let (refused, ()) = tokio::join!(confirm, pause_while_waiting);
    let refused = refused.unwrap();
    assert!(!refused.applied && !refused.conflicts.is_empty());
    let queue = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(
        queue["pending"].as_array().map(Vec::len),
        Some(2),
        "{queue}"
    );
    assert!(queue["paused"].as_bool().unwrap(), "{queue}");
}

/// A message whose Turn never ran (a preparation failure wrote the
/// transcript entry and nothing else — no History entry, no steps) still
/// rewinds: the History keeps its prefix exactly, and the cut removes the
/// bubble and its error row from the conversation.
#[tokio::test]
async fn a_never_ran_message_rewinds_conversation_only() {
    let fixture = Fixture::new();
    let provider = three_step_provider(Vec::new());
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "three steps").await;
    settle_queue(&engine, "chat-1", true).await;

    // A session-worktree run on a base that does not exist fails loudly in
    // preparation: the transcript holds the user bubble and a system error,
    // the History holds nothing, and the provider is never called.
    let repo_path = fixture.repo_path();
    queue_run_with(
        &engine,
        "chat-1",
        &repo_path,
        "m-nowt",
        "never runs",
        serde_json::json!({ "repoPath": repo_path, "base": "no-such-base" }),
    )
    .await;
    common::wait_for_transcript(&engine, "chat-1", "Session worktree could not be prepared").await;
    let requests_before = provider.requests().len();

    let plan = rewind_plan(&engine, "m-nowt").await;
    assert!(plan.conflicts.is_empty() && !plan.applied);
    assert_eq!(plan.turns, 1, "the cut covers only the never-ran bubble");
    assert_eq!(plan.steps, 0, "nothing of it ever recorded a step");

    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied);
    assert_eq!(
        provider.requests().len(),
        requests_before,
        "the never-ran message never reached the provider"
    );
    let transcript = common::transcript_snapshot(&engine, "chat-1").await;
    assert_eq!(
        common::transcript_tool_ids(&transcript),
        ["w-1", "b-1"],
        "the earlier Turn stays in the conversation"
    );
    assert!(!transcript.to_string().contains("could not be prepared"));
    assert!(
        fixture.path("a.txt").exists(),
        "the earlier Turn's files stay"
    );
    assert_eq!(steps(&fixture).len(), 2, "its steps stay in the log");
}

/// A message a compaction summarized away still renders in the transcript,
/// but the replayed History no longer holds it verbatim — the rewind
/// refuses with its own reason instead of cutting blind.
#[tokio::test]
async fn a_compacted_message_refuses_with_its_own_reason() {
    let fixture = Fixture::new();
    let mut long = String::new();
    while long.len() < 120_000 {
        long.push_str("manual compaction conversation body ");
    }
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text(long),
        ScriptedReply::text("the manual summary"),
    ]);
    let engine = fixture.engine(&provider);
    setup(&fixture, &engine).await;
    grant_full_access(&engine, "chat-1").await;
    run_prompt(
        &engine,
        "chat-1",
        &fixture.repo_path(),
        "a long conversation",
    )
    .await;
    settle_queue(&engine, "chat-1", true).await;

    engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({
                "chatId": "chat-1",
                "command": {
                    "kind": "compact",
                    "messageId": "compact-1",
                    "request": {
                        "prompt": "",
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": fixture.repo_path(),
                        "sandbox": "workspace-write"
                    }
                }
            }),
        )
        .await
        .unwrap();
    settle_queue(&engine, "chat-1", true).await;

    // The transcript still shows the bubble; the History answers with the
    // summary instead. The refusal lands at PLAN time even while another
    // Turn is live — a running Turn must not buy a confirmable dialog that
    // only errors at the confirm.
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(snapshot.to_string().contains("a long conversation"));
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    provider.push(ScriptedReply::gated(gate.clone(), "a later turn"));
    run_prompt(&engine, "chat-1", &fixture.repo_path(), "still running").await;
    common::wait_for_requests(&provider, 3).await;
    let refused = rewind_plan_result(&engine, &common::message_id("a long conversation")).await;
    let Err(RpcError::Failed(message)) = refused else {
        panic!("expected the compacted target to refuse")
    };
    assert_eq!(
        message,
        "that message was compacted away — the summary no longer holds it verbatim"
    );
    gate.notify_one();
    settle_queue(&engine, "chat-1", true).await;
}
