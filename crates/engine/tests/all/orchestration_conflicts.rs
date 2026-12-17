//! Overlapping changes on one segment over the real RPC
//! (dynamic-orchestration task 22, REQ-05/08; AC-05): two tasks want the
//! same setting — one deletes it, the other read the same version and wants
//! it changed. The second's change is refused with the conflict on record,
//! its re-read does not clear it, and the change made again parks the task
//! with its slot given back while a third task's independent work runs on.
//! The user rules from the task list's card: "take mine" lands the parked
//! change on the current content, "keep theirs" returns the ruling — and
//! the user's note — to the run, and a stop retires the conflict before
//! any ruling can be made on it.
//!
//! The tasks are built from the engine side — a development seed in the
//! root's collection, through the public store — so each one starts at a
//! known revision with a known script, and then run through the real gate,
//! the real write guard, and the real RPC. The path a user takes to a
//! writable task (task 24) has its own suite, `orchestration_development`.

use std::time::{Duration, Instant};

use common::{
    Fixture, ScriptedProvider, ScriptedReply, next_frame, task_command, wait_task,
    watch_task_messages, watch_tasks,
};
use futures::StreamExt;
use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSeed, TaskSource, TaskWaitReason};
use holt_rpc::{RpcError, RpcService, methods};
use serde_json::{Value, json};

use crate::common;

const ROOT: &str = "chat-1";
const WARM: &str = "Warm the chat";
const SETTINGS: &str = "settings.toml";
const ORIGINAL: &str = "port = 8080\ndebug = true\nlog = \"info\"\n";
const WITHOUT: &str = "port = 8080\nlog = \"info\"\n";
const KEPT: &str = "port = 8080\ndebug = false\nlog = \"info\"\n";

/// Each task's ask — its own text, so each has its own script.
const KEEPER_ASK: &str = "Keep the debug setting and turn it off.";
const REMOVER_ASK: &str = "Remove the debug setting.";
const THIRD_ASK: &str = "Write the notes file.";

const KEEPER_TITLE: &str = "Keep the debug setting";
const REMOVER_TITLE: &str = "Remove the debug setting";
const THIRD_TITLE: &str = "Write the notes";

fn settings(fixture: &Fixture) -> String {
    fixture
        .project_dir
        .path()
        .join(SETTINGS)
        .display()
        .to_string()
}

fn settings_path(fixture: &Fixture) -> std::path::PathBuf {
    fixture.project_dir.path().join(SETTINGS)
}

fn disk(fixture: &Fixture) -> String {
    std::fs::read_to_string(settings_path(fixture)).expect("the settings read back")
}

/// The keeper's run: it reads the setting, waits behind a write the test
/// lets go of once the removal landed, tries its change from the version it
/// read (refused, recorded), re-reads, and makes the change again on the
/// current content — which parks it on the conflict.
fn keeper_script(fixture: &Fixture) -> Vec<ScriptedReply> {
    let settings = settings(fixture);
    let marker = fixture
        .project_dir
        .path()
        .join("keeper-marker.txt")
        .display()
        .to_string();
    vec![
        ScriptedReply::tool_call("r-1", "read", json!({ "path": settings })),
        ScriptedReply::tool_call(
            "w-1",
            "write",
            json!({ "path": marker, "content": "here\n" }),
        ),
        ScriptedReply::tool_call(
            "e-1",
            "edit",
            json!({ "path": settings, "edits": [{ "oldText": "debug = true", "newText": "debug = false" }] }),
        ),
        ScriptedReply::tool_call("r-2", "read", json!({ "path": settings })),
        ScriptedReply::tool_call(
            "e-2",
            "edit",
            json!({ "path": settings, "edits": [{ "oldText": "port = 8080\n", "newText": "port = 8080\ndebug = false\n" }] }),
        ),
        ScriptedReply::text("The setting is kept and off."),
    ]
}

fn remover_script(fixture: &Fixture) -> Vec<ScriptedReply> {
    let settings = settings(fixture);
    vec![
        ScriptedReply::tool_call("r-1", "read", json!({ "path": settings })),
        ScriptedReply::tool_call(
            "e-1",
            "edit",
            json!({ "path": settings, "edits": [{ "oldText": "debug = true\n", "newText": "" }] }),
        ),
        ScriptedReply::text("Removed the setting."),
    ]
}

fn third_script(fixture: &Fixture) -> Vec<ScriptedReply> {
    let notes = fixture
        .project_dir
        .path()
        .join("third-notes.txt")
        .display()
        .to_string();
    vec![
        ScriptedReply::tool_call(
            "w-1",
            "write",
            json!({ "path": notes, "content": "notes\n" }),
        ),
        ScriptedReply::text("Notes written."),
    ]
}

/// A Project chat with the test model pinned, in confirm-changes — the
/// mode a task run inherits from its root.
async fn setup_root(engine: &holt_engine::LocalEngine, cwd: &str) {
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
                "chatId": ROOT,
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

fn record(fixture: &Fixture, task_id: &str) -> holt_proto::ChatTask {
    common::task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .expect("the task is registered")
}

/// A development task in the root's collection, built from the engine
/// side: the public store, before the engine opens the collection.
fn development_task(fixture: &Fixture, title: &str) -> String {
    let collection =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap();
    collection
        .create_task(
            TaskSeed {
                title: title.into(),
                source: TaskSource::Root,
                source_revision: 0,
                created_by: TaskCreator::User,
                access: TaskAccess::Development,
                managed: false,
                objective: title.into(),
                criteria: Vec::new(),
                depends_on: Vec::new(),
            },
            b"",
        )
        .unwrap()
        .task_id
}

/// Send a task its next input, at the record's current revision.
async fn send(
    engine: &holt_engine::LocalEngine,
    fixture: &Fixture,
    request_id: &str,
    task_id: &str,
    payload: &str,
) {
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
    .unwrap();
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

/// Wait until the task waits behind the approval of one call, and let it
/// through: the gate opens before the tool runs. The call's own chip is
/// the observable — the record's wait reason may still be the previous
/// approval's when the verdict lands.
async fn approve(
    fixture: &Fixture,
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let approval_id = loop {
        wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
            matches!(task.waiting_for, Some(TaskWaitReason::Approval))
        })
        .await;
        if let Some(gate) = gate_of(engine, task_id, tool_call_id).await
            && gate["state"]["kind"] == json!("pending")
        {
            break gate["id"].as_str().unwrap().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the task never asked to run {tool_call_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({ "approvalId": approval_id, "verdict": { "kind": "allow" } }),
        )
        .await
        .unwrap();
}

/// The next task-list frame that satisfies `ready`.
async fn wait_frame<S>(stream: &mut S, ready: impl Fn(&Value) -> bool) -> Value
where
    S: StreamExt<Item = Value> + Unpin,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let frame = next_frame(stream).await;
        if ready(&frame) {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "no frame satisfied the wait; the last was {frame}"
        );
    }
}

async fn parked_on_conflict(fixture: &Fixture, keeper: &str) -> holt_proto::ChatTask {
    wait_task(fixture.data_dir.path(), ROOT, keeper, |task| {
        task.phase == TaskPhase::Waiting
            && matches!(task.waiting_for, Some(TaskWaitReason::Conflict))
    })
    .await
}

/// Bring the root to the keeper parked on the conflict, with the root at
/// one parallel run: the keeper's read lands behind the marker write's
/// approval, the removal goes through, and the keeper's change is refused,
/// then made again on the current content.
async fn park_on_conflict(
    engine: &holt_engine::LocalEngine,
    fixture: &Fixture,
    keeper: &str,
    remover: &str,
) {
    send(engine, fixture, "req-keeper", keeper, KEEPER_ASK).await;
    wait_task(fixture.data_dir.path(), ROOT, keeper, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    assert_eq!(disk(fixture), ORIGINAL, "the keeper only read so far");

    // The removal goes through while the keeper waits: one slot, and the
    // keeper's is given back for its approval.
    send(engine, fixture, "req-remover", remover, REMOVER_ASK).await;
    wait_task(fixture.data_dir.path(), ROOT, remover, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    approve(fixture, engine, remover, "e-1").await;
    let removed = wait_task(fixture.data_dir.path(), ROOT, remover, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(removed.waiting_for.is_none(), "{removed:?}");
    assert_eq!(disk(fixture), WITHOUT);

    // The keeper's marker lands; its change from the version it read is
    // refused and recorded; after a re-read the same change parks it.
    approve(fixture, engine, keeper, "w-1").await;
    approve(fixture, engine, keeper, "e-1").await;
    assert!(
        fixture
            .project_dir
            .path()
            .join("keeper-marker.txt")
            .exists(),
        "the keeper's unrelated write landed"
    );
    approve(fixture, engine, keeper, "e-2").await;
    parked_on_conflict(fixture, keeper).await;
    assert_eq!(
        disk(fixture),
        WITHOUT,
        "nothing was written over the removal"
    );
}

/// The parked write resumes and the run closes.
async fn keeper_finishes(fixture: &Fixture, keeper: &str) -> holt_proto::ChatTask {
    wait_task(fixture.data_dir.path(), ROOT, keeper, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await
}

async fn rule(
    engine: &holt_engine::LocalEngine,
    fixture: &Fixture,
    request_id: &str,
    keeper: &str,
    conflict_id: &str,
    ruling: &str,
    note: Option<&str>,
) -> Result<Value, RpcError> {
    let mut action = json!({
        "kind": "resolveConflict",
        "taskId": keeper,
        "targetRevision": record(fixture, keeper).revision,
        "conflictId": conflict_id,
        "ruling": ruling,
    });
    if let Some(note) = note {
        action["note"] = json!(note);
    }
    task_command(engine, ROOT, request_id, action).await
}

/// AC-05 (对同一设置同时要求保留和删除时提出冲突，不静默覆盖，不阻塞第三项独立工作): the
/// disputed change parks its task with its slot free — a third task runs to
/// the end under a one-run ceiling — the card rides the task list, and the
/// user's ruling lands the parked change on the current content, once.
async fn disputed_change(git: bool) {
    let provider =
        ScriptedProvider::new(Vec::new()).with_chat_script(WARM, vec![ScriptedReply::text("warm")]);
    let fixture = Fixture::new();
    if git {
        common::init_repo(fixture.project_dir.path());
    }
    std::fs::write(settings_path(&fixture), ORIGINAL).unwrap();
    let provider = provider
        .with_chat_script(KEEPER_ASK, keeper_script(&fixture))
        .with_chat_script(REMOVER_ASK, remover_script(&fixture))
        .with_chat_script(THIRD_ASK, third_script(&fixture));
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), WARM).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    // Before the engine opens the collection: the seeds go in through the
    // public store, and the engine's collection is the only writer after.
    let keeper = development_task(&fixture, KEEPER_TITLE);
    let remover = development_task(&fixture, REMOVER_TITLE);
    let third = development_task(&fixture, THIRD_TITLE);
    task_command(
        &engine,
        ROOT,
        "req-limit",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();

    park_on_conflict(&engine, &fixture, &keeper, &remover).await;
    let parked = record(&fixture, &keeper);
    assert!(
        matches!(
            record(&fixture, &keeper)
                .event
                .as_ref()
                .map(|event| event.kind),
            Some(holt_proto::TaskEventKind::Conflict)
        ),
        "the wait is a reminder of its own: {:?}",
        record(&fixture, &keeper).event
    );

    // The card rides the task list: both sides by title, the disputed
    // place, and the parked write.
    let mut tasks = watch_tasks(&engine, ROOT).await;
    let frame = wait_frame(&mut tasks, |frame| {
        frame["conflicts"]
            .as_array()
            .is_some_and(|conflicts| conflicts.iter().any(|card| card["waiting"] == json!(true)))
    })
    .await;
    assert_eq!(frame["counts"]["conflicts"], json!(1), "{frame}");
    let cards = frame["conflicts"].as_array().unwrap();
    assert_eq!(cards.len(), 1, "one card: {frame}");
    let card = cards[0].clone();
    assert_eq!(card["taskId"], json!(keeper), "{card}");
    assert_eq!(card["mine"]["label"], json!(KEEPER_TITLE), "{card}");
    // The requirement as first refused — not the anchored retry.
    assert_eq!(
        card["mine"]["change"],
        json!("replace \"debug = true\" with \"debug = false\""),
        "{card}"
    );
    assert_eq!(card["theirs"]["label"], json!(REMOVER_TITLE), "{card}");
    assert_eq!(card["theirs"]["change"], json!("- debug = true"), "{card}");
    assert_eq!(card["lines"], json!("after line 1"), "{card}");
    assert!(
        card["path"]
            .as_str()
            .is_some_and(|path| path.ends_with(SETTINGS)),
        "{card}"
    );

    // The third task's independent work goes on under the one-run ceiling:
    // the parked keeper holds no slot.
    send(&engine, &fixture, "req-third", &third, THIRD_ASK).await;
    wait_task(fixture.data_dir.path(), ROOT, &third, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    approve(&fixture, &engine, &third, "w-1").await;
    let done = wait_task(fixture.data_dir.path(), ROOT, &third, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(done.waiting_for.is_none(), "{done:?}");
    assert!(
        fixture.project_dir.path().join("third-notes.txt").exists(),
        "the third task's work landed"
    );
    let still = record(&fixture, &keeper);
    assert_eq!(
        still.waiting_for, parked.waiting_for,
        "the keeper is still parked"
    );

    // A ruling is the task's own: another task's id names no ruling.
    let wrong = rule(
        &engine,
        &fixture,
        "req-wrong",
        &remover,
        card["id"].as_str().unwrap(),
        "takeMine",
        None,
    )
    .await;
    assert!(
        matches!(&wrong, Err(RpcError::Failed(message)) if message.contains("belongs to another task")),
        "{wrong:?}"
    );
    assert_eq!(disk(&fixture), WITHOUT);

    // "Take mine": the parked write lands on the current content.
    let conflict_id = card["id"].as_str().unwrap().to_owned();
    let ruled = rule(
        &engine,
        &fixture,
        "req-rule",
        &keeper,
        &conflict_id,
        "takeMine",
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ruled["ruled"],
        json!({ "conflictId": conflict_id, "ruling": "takeMine", "applied": true }),
        "{ruled}"
    );
    assert_eq!(disk(&fixture), KEPT);
    let finished = keeper_finishes(&fixture, &keeper).await;
    assert!(finished.waiting_for.is_none(), "{finished:?}");

    // The card leaves the list, and the conflict is decided once: the same
    // request replays its outcome, and another answer is refused.
    let frame = wait_frame(&mut tasks, |frame| {
        frame["conflicts"].as_array().is_some_and(Vec::is_empty)
            && frame["counts"]["conflicts"] == json!(0)
    })
    .await;
    assert_eq!(frame["conflicts"], json!([]), "{frame}");
    let replay = rule(
        &engine,
        &fixture,
        "req-rule",
        &keeper,
        &conflict_id,
        "takeMine",
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        replay["ruled"],
        json!({ "conflictId": conflict_id, "ruling": "takeMine", "applied": true })
    );
    let again = rule(
        &engine,
        &fixture,
        "req-rule-2",
        &keeper,
        &conflict_id,
        "takeMine",
        None,
    )
    .await;
    assert!(
        matches!(&again, Err(RpcError::Failed(message)) if message.contains("was already ruled")),
        "{again:?}"
    );
    let flipped = rule(
        &engine,
        &fixture,
        "req-rule",
        &keeper,
        &conflict_id,
        "keepTheirs",
        None,
    )
    .await;
    assert!(
        flipped.is_err(),
        "the same request with another decision is not a replay: {flipped:?}"
    );
    let unknown = rule(
        &engine,
        &fixture,
        "req-rule-3",
        &keeper,
        "conflict-none",
        "keepTheirs",
        None,
    )
    .await;
    assert!(
        matches!(&unknown, Err(RpcError::Failed(message)) if message.contains("is not recorded")),
        "{unknown:?}"
    );
    assert_eq!(disk(&fixture), KEPT);
}

#[tokio::test]
async fn orchestration_conflicts_a_disputed_change_parks_while_independent_work_goes_on() {
    disputed_change(false).await;
}

#[tokio::test]
async fn orchestration_conflicts_a_disputed_change_parks_in_a_checkout_too() {
    disputed_change(true).await;
}

/// "Keep theirs" writes nothing and hands the ruling — with the user's note
/// — back to the parked run, which goes on and closes.
#[tokio::test]
async fn orchestration_conflicts_keeping_the_other_sides_change_returns_the_note_to_the_run() {
    let provider =
        ScriptedProvider::new(Vec::new()).with_chat_script(WARM, vec![ScriptedReply::text("warm")]);
    let fixture = Fixture::new();
    std::fs::write(settings_path(&fixture), ORIGINAL).unwrap();
    let provider = provider
        .with_chat_script(KEEPER_ASK, keeper_script(&fixture))
        .with_chat_script(REMOVER_ASK, remover_script(&fixture));
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), WARM).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    // Before the engine opens the collection: the seeds go in through the
    // public store, and the engine's collection is the only writer after.
    let keeper = development_task(&fixture, KEEPER_TITLE);
    let remover = development_task(&fixture, REMOVER_TITLE);
    task_command(
        &engine,
        ROOT,
        "req-limit",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();
    park_on_conflict(&engine, &fixture, &keeper, &remover).await;

    let mut tasks = watch_tasks(&engine, ROOT).await;
    let frame = wait_frame(&mut tasks, |frame| {
        frame["conflicts"]
            .as_array()
            .is_some_and(|conflicts| conflicts.iter().any(|card| card["waiting"] == json!(true)))
    })
    .await;
    let conflict_id = frame["conflicts"][0]["id"].as_str().unwrap().to_owned();
    let ruled = rule(
        &engine,
        &fixture,
        "req-rule",
        &keeper,
        &conflict_id,
        "keepTheirs",
        Some("the setting goes"),
    )
    .await
    .unwrap();
    assert_eq!(
        ruled["ruled"],
        json!({ "conflictId": conflict_id, "ruling": "keepTheirs", "applied": false }),
        "{ruled}"
    );
    assert_eq!(disk(&fixture), WITHOUT);
    let finished = keeper_finishes(&fixture, &keeper).await;
    assert!(finished.waiting_for.is_none(), "{finished:?}");

    // The run read the ruling and the note: the parked call's result says
    // so, in the task's own transcript.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut messages = watch_task_messages(&engine, ROOT, &keeper).await;
        let frame = next_frame(&mut messages).await;
        let text = serde_json::to_string(&frame).unwrap();
        if text.contains("The user ruled to keep") {
            assert!(text.contains("The user's note: the setting goes"), "{text}");
            assert!(text.contains("The setting is kept and off."), "{text}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the ruling never reached the run: {text}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A stop retires the parked conflict: the card leaves the list, and a
/// ruling that arrives afterwards applies to nothing.
#[tokio::test]
async fn orchestration_conflicts_a_stopped_tasks_conflict_takes_no_ruling() {
    let provider =
        ScriptedProvider::new(Vec::new()).with_chat_script(WARM, vec![ScriptedReply::text("warm")]);
    let fixture = Fixture::new();
    std::fs::write(settings_path(&fixture), ORIGINAL).unwrap();
    let provider = provider
        .with_chat_script(KEEPER_ASK, keeper_script(&fixture))
        .with_chat_script(REMOVER_ASK, remover_script(&fixture));
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    common::run_prompt(&engine, ROOT, &fixture.cwd(), WARM).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    // Before the engine opens the collection: the seeds go in through the
    // public store, and the engine's collection is the only writer after.
    let keeper = development_task(&fixture, KEEPER_TITLE);
    let remover = development_task(&fixture, REMOVER_TITLE);
    task_command(
        &engine,
        ROOT,
        "req-limit",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();
    park_on_conflict(&engine, &fixture, &keeper, &remover).await;

    let mut tasks = watch_tasks(&engine, ROOT).await;
    let frame = wait_frame(&mut tasks, |frame| {
        frame["conflicts"]
            .as_array()
            .is_some_and(|conflicts| conflicts.iter().any(|card| card["waiting"] == json!(true)))
    })
    .await;
    let conflict_id = frame["conflicts"][0]["id"].as_str().unwrap().to_owned();

    let parked = record(&fixture, &keeper);
    let stopped = task_command(
        &engine,
        ROOT,
        "req-stop",
        json!({ "kind": "stop", "taskId": keeper, "targetRevision": parked.revision }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["task"]["phase"], json!("stopped"), "{stopped}");
    let frame = wait_frame(&mut tasks, |frame| {
        frame["conflicts"].as_array().is_some_and(Vec::is_empty)
            && frame["counts"]["conflicts"] == json!(0)
    })
    .await;
    assert_eq!(frame["conflicts"], json!([]), "{frame}");

    let late = rule(
        &engine,
        &fixture,
        "req-rule",
        &keeper,
        &conflict_id,
        "takeMine",
        None,
    )
    .await;
    assert!(
        matches!(&late, Err(RpcError::Failed(message)) if message.contains("was retired when its task stopped")),
        "{late:?}"
    );
    assert_eq!(disk(&fixture), WITHOUT);
}
