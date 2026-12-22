//! Undoing old work in a tree other executors write (dynamic-orchestration
//! task 20, REQ-02/05/06; AC-05, AC-12): a rewind or a Turn restore puts
//! older bytes back into files a task, another chat, or the editor may have
//! changed since. The plan and the confirm read the write records — who
//! else wrote each path, and when — name the writer in the refusal, and
//! refuse whole before anything is written when the cut cannot be made
//! safely. Stopping a task is not a rollback, and a restart brings no old
//! plan back.
//!
//! The "other executor" here is a second main chat's real Turn: the same
//! write guard, the same records, the same evidence a writable task goes
//! through. The development suite (task 24,
//! `orchestration_development`) re-verifies the rewind refusal with a
//! development task as the other writer.

use std::sync::Arc;

use common::{
    Fixture, ScriptedProvider, ScriptedReply, create_root_task, message_id, next_frame, run_prompt,
    task_collection, task_command, transcript_snapshot, transcript_tool_ids, wait_for_chat_status,
    wait_for_requests, wait_task_phase,
};
use holt_proto::{
    RewindConflict, RewindConflictReason, TurnChangeSetPhase, TurnChangeSetReply,
    TurnRestoreOutcome, TurnRestoreRefusal, UndoWriter,
};
use holt_rpc::{RpcError, RpcReply, RpcService, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const MAIN: &str = "chat-1";
const OTHER: &str = "chat-2";
const MAIN_ASK: &str = "write the two files";
const OTHER_ASK: &str = "touch the first file";
const OTHER_UNRELATED_ASK: &str = "add an unrelated file";
const SECOND_ASK: &str = "a second turn to park behind";
const PARKED_ASK: &str = "parked work";
const TASK_ASK: &str = "Look at the first file and tell me what it holds.";
/// How long a step may take before the test fails instead of hanging.
const WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn cwd(fixture: &Fixture) -> String {
    fixture.cwd()
}

fn path(fixture: &Fixture, relative: &str) -> std::path::PathBuf {
    fixture.project_dir.path().join(relative)
}

fn text(fixture: &Fixture, relative: &str) -> String {
    std::fs::read_to_string(path(fixture, relative)).unwrap()
}

fn tool(id: &str, name: &str, arguments: Value) -> ScriptedReply {
    ScriptedReply::tool_call(id, name, arguments)
}

fn write(id: &str, path: &str, content: &str) -> ScriptedReply {
    tool(id, "write", json!({ "path": path, "content": content }))
}

async fn setup_chat(engine: &holt_engine::LocalEngine, chat_id: &str, cwd: &str) {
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
    // Full access: the scripted write and read calls execute instead of
    // parking behind the permission mode.
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "setChatPermissionMode",
                "chatId": chat_id,
                "mode": "full-access",
            }),
        )
        .await
        .unwrap();
}

/// A Git workspace — change sets and restores need a work tree — with the
/// engine and both chats on it.
async fn setup(provider: &ScriptedProvider) -> (Fixture, holt_engine::LocalEngine) {
    let fixture = Fixture::new();
    common::setup_worktree_repo(fixture.project_dir.path());
    let engine = fixture.engine(provider);
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    common::pin_test_model(&engine, true).await;
    setup_chat(&engine, MAIN, &cwd(&fixture)).await;
    setup_chat(&engine, OTHER, &cwd(&fixture)).await;
    (fixture, engine)
}

/// Wait for a Turn to settle the way the change-set suites do: the queue
/// runs empty and nothing is active.
async fn settle(engine: &holt_engine::LocalEngine, chat_id: &str) {
    let RpcReply::Stream(mut queue) = engine
        .handle(methods::WATCH_MESSAGE_QUEUE, json!({ "chatId": chat_id }))
        .await
        .unwrap()
    else {
        panic!("queue watch")
    };
    loop {
        let state = next_frame(&mut queue).await;
        assert_ne!(state["paused"], true, "Turn failed: {state}");
        if state["pending"] == json!([]) && state["activeMessageId"].is_null() {
            break;
        }
    }
}

async fn queue_snapshot(engine: &holt_engine::LocalEngine, chat_id: &str) -> Value {
    let RpcReply::Stream(mut watch) = engine
        .handle(methods::WATCH_MESSAGE_QUEUE, json!({ "chatId": chat_id }))
        .await
        .unwrap()
    else {
        panic!("queue watch")
    };
    next_frame(&mut watch).await
}

/// The main chat's first Turn: two files written by its own tools.
fn main_work() -> Vec<ScriptedReply> {
    vec![
        write("w-1", "a.txt", "one\n"),
        write("w-2", "b.txt", "two\n"),
        ScriptedReply::text("done"),
    ]
}

/// The other chat's Turn over the same tree. In a workspace another
/// conversation already wrote in, the guard makes it read before it
/// writes — so it reads, then changes the main chat's file.
fn other_work() -> Vec<ScriptedReply> {
    vec![
        tool("r-1", "read", json!({ "path": "a.txt" })),
        write("x-1", "a.txt", "theirs\n"),
        ScriptedReply::text("done"),
    ]
}

async fn run_other(engine: &holt_engine::LocalEngine, fixture: &Fixture) {
    run_prompt(engine, OTHER, &cwd(fixture), OTHER_ASK).await;
    settle(engine, OTHER).await;
}

async fn rewind_plan(
    engine: &holt_engine::LocalEngine,
    message_id: &str,
) -> holt_proto::RewindReply {
    let reply = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            json!({ "chatId": MAIN, "messageId": message_id }),
        )
        .await;
    match reply {
        Ok(RpcReply::Value(value)) => serde_json::from_value(value).unwrap(),
        Ok(_) => panic!("unary reply"),
        Err(error) => panic!("the plan succeeds: {error}"),
    }
}

async fn rewind_confirm(
    engine: &holt_engine::LocalEngine,
    plan_id: &str,
) -> Result<holt_proto::RewindReply, RpcError> {
    let reply = engine
        .handle(
            methods::CONFIRM_REWIND,
            json!({ "chatId": MAIN, "planId": plan_id }),
        )
        .await;
    match reply {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("unary reply"),
        Err(error) => Err(error),
    }
}

/// Restore every file of one settled Turn of the main chat. The queue
/// watch can report idle while the driver is still winding down (its flag
/// clears one lock acquisition later), and the engine then answers "restore
/// after it settles" — that answer is retried until the deadline, so the
/// test never leans on the length of that window.
async fn restore(
    engine: &holt_engine::LocalEngine,
    message_id: &str,
) -> holt_proto::TurnRestoreReply {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let reply = engine
            .handle(
                methods::RESTORE_TURN_CHANGES,
                json!({ "chatId": MAIN, "messageId": message_id, "paths": [] }),
            )
            .await;
        match reply {
            Ok(RpcReply::Value(value)) => return serde_json::from_value(value).unwrap(),
            Ok(_) => panic!("RestoreTurnChanges did not return a value"),
            Err(error)
                if error.to_string().contains("restore after it settles")
                    && std::time::Instant::now() < deadline =>
            {
                tokio::task::yield_now().await;
            }
            Err(error) => panic!("RestoreTurnChanges failed: {error}"),
        }
    }
}

async fn change_set(
    engine: &holt_engine::LocalEngine,
    chat_id: &str,
    message_id: &str,
) -> TurnChangeSetReply {
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_TURN_CHANGE_SET,
            json!({ "chatId": chat_id, "messageId": message_id }),
        )
        .await
        .unwrap()
    else {
        panic!("GetTurnChangeSet did not return a value")
    };
    serde_json::from_value(value).unwrap()
}

/// The chat's checkpoint step log — what a rewind is derived from.
fn steps(fixture: &Fixture, chat_id: &str) -> Vec<Value> {
    std::fs::read_to_string(
        fixture
            .data_dir
            .path()
            .join("checkpoints")
            .join(chat_id)
            .join("steps.jsonl"),
    )
    .unwrap_or_default()
    .lines()
    .map(|line| serde_json::from_str(line).unwrap())
    .collect()
}

/// How the replies name the other chat: by the title its first message
/// gave it.
fn other_writer() -> UndoWriter {
    UndoWriter::Chat {
        chat_id: OTHER.into(),
        title: Some(OTHER_ASK.into()),
    }
}

/// AC-05: another executor writes a file of the planned cut after the plan
/// — the confirm refuses whole. Nothing was partially deleted: the files
/// keep both sides' bytes, both conversations keep their history, the
/// queued message stays queued, and the refusal names who changed what.
#[tokio::test]
async fn orchestration_restore_a_write_after_the_plan_refuses_the_confirm_whole() {
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, main_work())
        .with_chat_script(OTHER_ASK, other_work())
        .with_chat_script(
            SECOND_ASK,
            vec![ScriptedReply::gated(gate.clone(), "second done")],
        )
        .with_chat_script(PARKED_ASK, vec![ScriptedReply::text("never runs")]);
    let (fixture, engine) = setup(&provider).await;

    run_prompt(&engine, MAIN, &cwd(&fixture), MAIN_ASK).await;
    settle(&engine, MAIN).await;
    assert_eq!(text(&fixture, "a.txt"), "one\n");
    assert_eq!(text(&fixture, "b.txt"), "two\n");

    // A queued message waits behind the cut (the parked-queue shape: a
    // gated Turn, a send behind it, an interrupt).
    let seen = provider.requests().len();
    run_prompt(&engine, MAIN, &cwd(&fixture), SECOND_ASK).await;
    wait_for_requests(&provider, seen + 1).await;
    run_prompt(&engine, MAIN, &cwd(&fixture), PARKED_ASK).await;
    engine
        .handle(
            methods::QUEUE_COMMAND,
            json!({ "chatId": MAIN, "command": { "kind": "interrupt" } }),
        )
        .await
        .unwrap();
    gate.notify_one();
    wait_for_chat_status(&engine, MAIN, "idle").await;
    let parked = queue_snapshot(&engine, MAIN).await;
    assert_eq!(
        parked["pending"].as_array().map(Vec::len),
        Some(1),
        "{parked}"
    );

    // The plan is clean.
    let plan = rewind_plan(&engine, &message_id(MAIN_ASK)).await;
    assert!(plan.conflicts.is_empty() && !plan.applied, "{plan:?}");
    assert_eq!(plan.pending_count, 1, "{plan:?}");
    assert_eq!(plan.files.len(), 2, "{plan:?}");

    // The other executor writes a file the cut would put back.
    run_other(&engine, &fixture).await;
    assert_eq!(text(&fixture, "a.txt"), "theirs\n");
    let before_other = transcript_snapshot(&engine, OTHER).await;

    // The confirm re-checks and refuses: nothing written, nothing cut.
    let refused = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(!refused.applied, "{refused:?}");
    assert_eq!(
        refused.conflicts,
        vec![RewindConflict {
            path: "a.txt".into(),
            reason: RewindConflictReason::Changed,
            by: Some(other_writer()),
        }],
        "{refused:?}"
    );

    // The files: the other chat's bytes on its file, the main chat's on
    // its own.
    assert_eq!(text(&fixture, "a.txt"), "theirs\n");
    assert_eq!(text(&fixture, "b.txt"), "two\n");
    // Both histories: every chip of both conversations is still there.
    let main_transcript = transcript_snapshot(&engine, MAIN).await;
    let main_ids = transcript_tool_ids(&main_transcript);
    assert!(
        main_ids.iter().any(|id| id == "w-1") && main_ids.iter().any(|id| id == "w-2"),
        "the main chat's history is untouched: {main_ids:?}"
    );
    assert_eq!(
        transcript_snapshot(&engine, OTHER).await,
        before_other,
        "the other chat's history is untouched"
    );
    // The queued message: still queued, nothing swept.
    let after = queue_snapshot(&engine, MAIN).await;
    assert_eq!(after["pending"], parked["pending"], "{after}");
    // The restore points: the step log and the change set survive.
    assert_eq!(steps(&fixture, MAIN).len(), 2);
    let TurnChangeSetReply::Captured(set) = change_set(&engine, MAIN, &message_id(MAIN_ASK)).await
    else {
        panic!("the change set stays recorded")
    };
    assert_eq!(set.phase, TurnChangeSetPhase::Final);
    assert_eq!(set.files.len(), 2, "{set:?}");
    assert!(
        !fixture
            .data_dir
            .path()
            .join("checkpoints")
            .join(MAIN)
            .join("rewind.json")
            .exists(),
        "a refused confirm writes no rewind record"
    );
}

/// AC-05: without a cross change the rewind goes through as before — the
/// files go back, the conversation is cut, the queued message goes with it.
#[tokio::test]
async fn orchestration_restore_without_a_cross_change_the_rewind_applies_as_before() {
    // The other chat works in the same tree — on a file the cut does not
    // touch.
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, main_work())
        .with_chat_script(
            OTHER_UNRELATED_ASK,
            vec![
                write("x-1", "c.txt", "unrelated\n"),
                ScriptedReply::text("done"),
            ],
        );
    let (fixture, engine) = setup(&provider).await;
    run_prompt(&engine, MAIN, &cwd(&fixture), MAIN_ASK).await;
    settle(&engine, MAIN).await;
    run_prompt(&engine, OTHER, &cwd(&fixture), OTHER_UNRELATED_ASK).await;
    settle(&engine, OTHER).await;
    assert_eq!(text(&fixture, "c.txt"), "unrelated\n");

    let plan = rewind_plan(&engine, &message_id(MAIN_ASK)).await;
    assert!(plan.conflicts.is_empty(), "{plan:?}");
    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied, "{done:?}");
    assert!(!path(&fixture, "a.txt").exists());
    assert!(!path(&fixture, "b.txt").exists());
    assert_eq!(
        text(&fixture, "c.txt"),
        "unrelated\n",
        "the other chat's file stays"
    );
    let snapshot = transcript_snapshot(&engine, MAIN).await;
    assert!(
        snapshot["reset"].as_array().unwrap().is_empty(),
        "the Turn leaves the conversation"
    );
    assert_eq!(steps(&fixture, MAIN), Vec::<Value>::new());
}

/// A change another executor landed while the Turn ran is inside what the
/// Turn recorded: the disk still hashes to the record's new side, and the
/// content check alone would write the before side back over it. The
/// restore refuses that file as mixed, naming the writer — and still does
/// after a restart, from the evidence on disk.
#[tokio::test]
async fn orchestration_restore_a_change_inside_the_turn_refuses_that_file_and_survives_a_restart() {
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(
            MAIN_ASK,
            vec![
                write("w-1", "a.txt", "one\n"),
                ScriptedReply::gated(gate.clone(), "done"),
            ],
        )
        .with_chat_script(OTHER_ASK, other_work());
    let (fixture, engine) = setup(&provider).await;

    // The main chat's Turn is live, past its write.
    run_prompt(&engine, MAIN, &cwd(&fixture), MAIN_ASK).await;
    wait_for_requests(&provider, 2).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !path(&fixture, "a.txt").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the main chat's write executed");

    // The other executor changes the file under the live Turn; the Turn
    // then settles on top of its bytes.
    run_other(&engine, &fixture).await;
    gate.notify_one();
    settle(&engine, MAIN).await;
    assert_eq!(text(&fixture, "a.txt"), "theirs\n");
    let TurnChangeSetReply::Captured(set) = change_set(&engine, MAIN, &message_id(MAIN_ASK)).await
    else {
        panic!("the Turn is recorded")
    };
    assert_eq!(set.files.len(), 1, "{set:?}");

    let expected = holt_proto::TurnRestoreFile {
        path: "a.txt".into(),
        outcome: TurnRestoreOutcome::Refused {
            reason: TurnRestoreRefusal::MixedWrites { by: other_writer() },
        },
        by: None,
    };
    let refused = restore(&engine, &message_id(MAIN_ASK)).await;
    assert_eq!(refused.files, vec![expected.clone()], "{refused:?}");
    assert_eq!(text(&fixture, "a.txt"), "theirs\n", "nothing was written");

    // A restart: the plan record is gone, the protection is not — it reads
    // the evidence the writes left on disk.
    drop(engine);
    let provider = ScriptedProvider::new(Vec::new());
    let engine = fixture.engine(&provider);
    let after_restart = restore(&engine, &message_id(MAIN_ASK)).await;
    assert_eq!(after_restart.files, vec![expected], "{after_restart:?}");
    assert_eq!(text(&fixture, "a.txt"), "theirs\n", "nothing was written");
}

/// AC-12: stopping a task is not a rollback. The task's stop touches
/// neither the workspace nor the main chat's restore points: the file the
/// main chat wrote is as it was, and the rewind of that Turn still puts it
/// back.
#[tokio::test]
async fn orchestration_restore_a_stopped_task_rolls_nothing_back() {
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(MAIN_ASK, main_work())
        // The task's turn parks on a reply that never comes — what the
        // stop interrupts.
        .with_chat_script(TASK_ASK, vec![ScriptedReply::Silent]);
    let (fixture, engine) = setup(&provider).await;
    run_prompt(&engine, MAIN, &cwd(&fixture), MAIN_ASK).await;
    settle(&engine, MAIN).await;

    // A side task of the same root runs, then is stopped mid-run.
    let created = create_root_task(&engine, MAIN, "req-task", TASK_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let running = wait_task_phase(fixture.data_dir.path(), MAIN, &task_id, "running").await;
    // The stop: the cancel reaches the parked turn, the settle closes the
    // stop, and the reply shows the closed record.
    let stopped = tokio::time::timeout(
        WAIT,
        task_command(
            &engine,
            MAIN,
            "req-stop",
            json!({ "kind": "stop", "taskId": task_id, "targetRevision": running.revision }),
        ),
    )
    .await
    .expect("the stop settles")
    .unwrap();
    assert_eq!(stopped["task"]["phase"], "stopped", "{stopped}");

    // No rollback: the workspace and the restore points are as the main
    // chat's Turn left them.
    assert_eq!(text(&fixture, "a.txt"), "one\n");
    assert_eq!(text(&fixture, "b.txt"), "two\n");
    assert_eq!(steps(&fixture, MAIN).len(), 2);
    assert!(
        matches!(
            change_set(&engine, MAIN, &message_id(MAIN_ASK)).await,
            TurnChangeSetReply::Captured(set) if set.files.len() == 2
        ),
        "the change set stays recorded"
    );

    // And the rewind is untouched by the task's lifecycle.
    let plan = rewind_plan(&engine, &message_id(MAIN_ASK)).await;
    assert!(plan.conflicts.is_empty(), "{plan:?}");
    let done = rewind_confirm(&engine, &plan.plan_id).await.unwrap();
    assert!(done.applied, "{done:?}");
    assert!(!path(&fixture, "a.txt").exists() && !path(&fixture, "b.txt").exists());
    let stopped = task_collection(fixture.data_dir.path(), MAIN)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .expect("the task record stays");
    assert_eq!(
        serde_json::to_value(stopped.phase).unwrap(),
        json!("stopped"),
        "the rewind leaves the task record alone"
    );
}

/// AC-12: a restart brings no old record back. A plan staged before the
/// restart confirms nothing afterwards — the files and the conversation
/// are as they were, and a fresh plan is needed.
#[tokio::test]
async fn orchestration_restore_a_plan_does_not_survive_a_restart() {
    let provider = ScriptedProvider::new(Vec::new()).with_chat_script(MAIN_ASK, main_work());
    let (fixture, engine) = setup(&provider).await;
    run_prompt(&engine, MAIN, &cwd(&fixture), MAIN_ASK).await;
    settle(&engine, MAIN).await;
    let plan = rewind_plan(&engine, &message_id(MAIN_ASK)).await;
    assert!(
        plan.conflicts.is_empty() && !plan.plan_id.is_empty(),
        "{plan:?}"
    );
    let before = transcript_snapshot(&engine, MAIN).await;

    drop(engine);
    let provider = ScriptedProvider::new(Vec::new());
    let engine = fixture.engine(&provider);
    let Err(RpcError::Failed(message)) = rewind_confirm(&engine, &plan.plan_id).await else {
        panic!("a plan from before the restart cannot be confirmed")
    };
    assert_eq!(message, "no rewind is waiting to be confirmed");
    assert_eq!(text(&fixture, "a.txt"), "one\n");
    assert_eq!(text(&fixture, "b.txt"), "two\n");
    assert_eq!(transcript_snapshot(&engine, MAIN).await, before);
    assert_eq!(steps(&fixture, MAIN).len(), 2);
}

#[tokio::test]
async fn orchestration_restore_editor_save_survives_process_restart() {
    // Reassembling LocalEngine alone would reuse the process-wide coordinator.
    let check = |reply: holt_proto::TurnRestoreReply| {
        assert!(
            matches!(
                reply.files.as_slice(),
                [holt_proto::TurnRestoreFile {
                    outcome: TurnRestoreOutcome::Refused {
                        reason: TurnRestoreRefusal::MixedWrites {
                            by: UndoWriter::Editor
                        }
                    },
                    ..
                }]
            ),
            "{reply:?}"
        );
    };
    if let Some(dir) = std::env::var_os("HOLT_TEST_EDITOR_REOPEN_DIR") {
        let provider = ScriptedProvider::new(vec![]);
        let engine = holt_engine::LocalEngine::assemble(&holt_engine::EngineConfig {
            data_dir: dir.into(),
            personal_skills_dir: None,
            stream_fn: Some(provider.stream_fn()),
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        let after = restore(&engine, &message_id(MAIN_ASK)).await;
        check(after);
        return;
    }
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(Vec::new()).with_chat_script(
        MAIN_ASK,
        vec![
            write("w-1", "a.txt", "one\n"),
            ScriptedReply::gated(gate.clone(), "done"),
        ],
    );
    let (fixture, engine) = setup(&provider).await;
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createSpace", "spaceId": "space-1",
                "deviceId": engine.engine_info().device_id, "path": fixture.cwd(),
            }),
        )
        .await
        .unwrap();
    run_prompt(&engine, MAIN, &cwd(&fixture), MAIN_ASK).await;
    wait_for_requests(&provider, 2).await;
    let file = path(&fixture, "a.txt");
    assert_eq!(text(&fixture, "a.txt"), "one\n");
    let read = common::call_value(
        &engine,
        methods::READ_WORKSPACE_FILE,
        json!({"spaceId":"space-1","path":file}),
    )
    .await
    .unwrap();
    let save = common::call_value(
        &engine,
        methods::SAVE_WORKSPACE_FILE,
        json!({
            "spaceId": "space-1", "path": file, "text": "editor change\n",
            "version": read["version"], "bom": false,
        }),
    )
    .await
    .unwrap();
    assert_eq!(save["status"], "saved");
    gate.notify_one();
    settle(&engine, MAIN).await;
    assert_eq!(text(&fixture, "a.txt"), "editor change\n");
    let before = restore(&engine, &message_id(MAIN_ASK)).await;
    check(before);
    assert_eq!(text(&fixture, "a.txt"), "editor change\n");
    drop(engine);
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "orchestration_restore::orchestration_restore_editor_save_survives_process_restart",
        ])
        .env("HOLT_TEST_EDITOR_REOPEN_DIR", fixture.data_dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        file.exists(),
        "restore DELETED the file after process restart"
    );
    assert_eq!(text(&fixture, "a.txt"), "editor change\n");
}
