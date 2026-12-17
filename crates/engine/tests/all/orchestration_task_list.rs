//! The managed task list (dynamic-orchestration task 15, REQ-02/03/08;
//! AC-02/AC-03): the root's list keeps changing while no task tab is open,
//! a reconnected subscriber's first frame counts the stored read cursor
//! rather than its own stream of events, an archived conversation hides
//! from the counts and comes back with its history intact, and the root's
//! parallel limit defaults to 3, never kills a running task when lowered,
//! refuses out-of-range values, and stays this root's alone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    Fixture, ScriptedProvider, ScriptedReply, create_root_task, next_frame, run_prompt,
    task_collection, task_command, wait_task_phase, watch_task_messages, watch_tasks,
};
use holt_rpc::{RpcError, RpcService, methods};
use serde_json::{Value, json};

use crate::common;

const ROOT: &str = "chat-1";
const OTHER: &str = "chat-2";
const ASK: &str = "Where should the settings search box go?";
const REPLY: &str = "Top-right of the settings header, beside the filter.";
const WAIT: Duration = Duration::from_secs(30);
/// How long "nothing arrives" waits before passing — the bounded absence
/// window (the terminal-event module's shape).
const NO_EVENT: Duration = Duration::from_millis(300);

/// A Project chat with the test model pinned — the root a side chat
/// inherits from.
async fn setup_root(engine: &holt_engine::LocalEngine, chat_id: &str, cwd: &str) {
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

/// A root whose main chat already holds one finished exchange, so a side
/// chat has a conversation to inherit.
async fn settled_root(fixture: &Fixture, provider: &ScriptedProvider) -> holt_engine::LocalEngine {
    let engine = fixture.engine(provider);
    setup_root(&engine, ROOT, &fixture.cwd()).await;
    run_prompt(&engine, ROOT, &fixture.cwd(), ASK).await;
    common::wait_for_requests(provider, 1).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    engine
}

/// Read frames until `ready` accepts one — the stream's own publish is the
/// counter, so this replaces fixed delays.
async fn wait_frame<S>(stream: &mut S, ready: impl Fn(&Value) -> bool) -> Value
where
    S: futures::StreamExt<Item = Value> + Unpin,
{
    let deadline = Instant::now() + WAIT;
    loop {
        let frame = next_frame(stream).await;
        if ready(&frame) {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "no frame satisfied the wait; the last one was {frame}"
        );
    }
}

/// The one row a frame carries for `task_id`.
fn row<'a>(frame: &'a Value, task_id: &str) -> &'a Value {
    row_opt(frame, task_id).unwrap_or_else(|| panic!("no row for {task_id} in {frame}"))
}

fn row_opt<'a>(frame: &'a Value, task_id: &str) -> Option<&'a Value> {
    frame["tasks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["taskId"] == task_id))
}

/// `markRead` on one task's event — the reply's task summary.
async fn mark_read(
    engine: &holt_engine::LocalEngine,
    request_id: &str,
    task_id: &str,
    event_id: &str,
) -> Value {
    task_command(
        engine,
        ROOT,
        request_id,
        json!({ "kind": "markRead", "taskId": task_id, "eventId": event_id }),
    )
    .await
    .unwrap()
}

/// The stored `state.json` of a root's collection, as JSON — `None` for a
/// collection nothing has written yet.
fn stored_frame(fixture: &Fixture, chat: &str) -> Option<Value> {
    let bytes = std::fs::read(
        fixture
            .data_dir
            .path()
            .join("orchestration")
            .join(chat)
            .join("state.json"),
    )
    .ok()?;
    Some(serde_json::from_slice(&bytes).expect("the state.json parses"))
}

/// A task whose latest exchange finished and was processed: at rest with
/// nothing unhandled (a fresh task reads `idle` for the instant before its
/// first turn is admitted).
fn settled(frame: &Value, task_id: &str) -> bool {
    let row = row(frame, task_id);
    row["phase"] == "idle"
        && row["inbox"]["processed"]
            .as_u64()
            .is_some_and(|processed| processed >= 1)
}

/// AC-02: the list is the root's, not a tab's — with the task's message
/// watch closed (the last tab gone), the row keeps moving through the
/// frames and the task itself keeps running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_list_the_list_keeps_changing_after_the_last_message_watch_closes() {
    let fixture = Fixture::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    const SIDE_ASK: &str = "Where does the search land?";
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)]).with_chat_script(
        SIDE_ASK,
        vec![ScriptedReply::gated(
            Arc::clone(&gate),
            "Top right, as before.",
        )],
    );
    let engine = settled_root(&fixture, &provider).await;

    let mut tasks = watch_tasks(&engine, ROOT).await;
    let opening = next_frame(&mut tasks).await;
    assert_eq!(opening["seq"], 0, "{opening}");
    assert_eq!(
        opening["counts"],
        json!({ "running": 0, "waiting": 0, "queued": 0, "failed": 0, "unread": 0, "conflicts": 0 })
    );

    let created = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();

    // The task's tab: open its messages, see the reset, then close it.
    let mut messages = watch_task_messages(&engine, ROOT, &task_id).await;
    let reset = next_frame(&mut messages).await;
    assert!(
        reset["reset"].is_array(),
        "the transcript opens with a reset: {reset}"
    );
    wait_task_phase(fixture.data_dir.path(), ROOT, &task_id, "running").await;
    let running = wait_frame(&mut tasks, |frame| {
        row(frame, &task_id)["phase"] == "running"
    })
    .await;
    assert_eq!(running["counts"]["running"], 1, "{running}");
    drop(messages);

    // With the last tab gone the row keeps moving: the run settles and the
    // list reports it, unread.
    common::wait_for_requests(&provider, 2).await;
    gate.notify_one();
    let frame = wait_frame(&mut tasks, |frame| settled(frame, &task_id)).await;
    let row = row(&frame, &task_id);
    assert_eq!(row["event"]["kind"], "answered", "{row}");
    assert_eq!(frame["counts"]["unread"], 1, "{frame}");
    assert_eq!(frame["counts"]["running"], 0, "{frame}");
    assert!(
        row["readCursor"].is_null(),
        "nothing has read it yet: {row}"
    );
}

/// AC-02: unread is the stored cursor against the row's current event, not
/// a subscriber's own tally — a reconnect's first frame counts what the
/// one before it did, and an id from an older frame is a no-op.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_list_a_reconnected_first_frame_counts_the_cursor_not_its_own_events() {
    let fixture = Fixture::new();
    const SIDE_ASK: &str = "What if the search box sat in the sidebar?";
    const FOLLOWUP: &str = "And the filter row?";
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text("The sidebar works.")])
        .with_chat_script(FOLLOWUP, vec![ScriptedReply::text("Beside the header.")]);
    let engine = settled_root(&fixture, &provider).await;

    let mut first = watch_tasks(&engine, ROOT).await;
    let created = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let frame = wait_frame(&mut first, |frame| settled(frame, &task_id)).await;
    assert_eq!(frame["counts"]["unread"], 1, "{frame}");
    let event = row(&frame, &task_id)["event"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(event, "e1", "the first settled exchange is the first event");

    // A fresh subscriber before the read: the same single unread — the
    // reconnect re-counts the rows, it does not replay the event.
    let mut second = watch_tasks(&engine, ROOT).await;
    let reopened = next_frame(&mut second).await;
    assert_eq!(reopened["seq"], 0, "{reopened}");
    assert_eq!(reopened["counts"]["unread"], 1, "{reopened}");

    // Read it: the subscriber sees the cursor move, and a reconnect after
    // the read opens on zero.
    mark_read(&engine, "req-read-1", &task_id, &event).await;
    let read = wait_frame(&mut first, |frame| frame["counts"]["unread"] == 0).await;
    assert_eq!(row(&read, &task_id)["readCursor"], event.as_str(), "{read}");
    let mut third = watch_tasks(&engine, ROOT).await;
    let after_read = next_frame(&mut third).await;
    assert_eq!(after_read["counts"]["unread"], 0, "{after_read}");
    assert_eq!(
        row(&after_read, &task_id)["readCursor"],
        event.as_str(),
        "{after_read}"
    );

    // A second exchange mints the next event; the old id is then a stale
    // view and marks nothing.
    let revision = row(&read, &task_id)["revision"].as_u64().unwrap();
    task_command(
        &engine,
        ROOT,
        "req-followup",
        json!({
            "kind": "send",
            "taskId": task_id,
            "targetRevision": revision,
            "payload": FOLLOWUP,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
    .unwrap();
    let next = wait_frame(&mut first, |frame| {
        settled(frame, &task_id) && row(frame, &task_id)["event"]["id"] == "e2"
    })
    .await;
    assert_eq!(
        next["counts"]["unread"], 1,
        "the new answer is news again: {next}"
    );
    let stale = mark_read(&engine, "req-read-stale", &task_id, "e1").await;
    assert_eq!(
        stale["task"]["event"]["id"], "e2",
        "the stale id moved nothing: {stale}"
    );
    // Nothing changed, so no frame arrives at all: the cursor already sat
    // on e1 and the current event is still e2.
    tokio::time::sleep(NO_EVENT).await;
    let stored = task_collection(fixture.data_dir.path(), ROOT);
    let task = stored
        .tasks
        .iter()
        .find(|task| task.task_id == task_id)
        .unwrap();
    assert_eq!(task.read_cursor.as_deref(), Some("e1"));
    assert_eq!(
        task.event.as_ref().map(|event| event.id.as_str()),
        Some("e2")
    );
    assert!(
        task.is_unread(),
        "an id from an older frame must not clear the newer event"
    );
    // Reading the current event clears it.
    mark_read(&engine, "req-read-2", &task_id, "e2").await;
    let read_again = wait_frame(&mut first, |frame| frame["counts"]["unread"] == 0).await;
    assert_eq!(row(&read_again, &task_id)["readCursor"], "e2");
}

/// AC-03: archiving is open only to a stopped conversation with nothing
/// undecided; it hides the row from the counts, keeps its history, and is
/// undone by one command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_list_an_archived_task_hides_from_the_counts_and_comes_back() {
    let fixture = Fixture::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    const SIDE_ASK: &str = "Which color should the badge use?";
    const RUNNING_ASK: &str = "Which color should the banner use?";
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(SIDE_ASK, vec![ScriptedReply::text("The accent color.")])
        .with_chat_script(
            RUNNING_ASK,
            vec![ScriptedReply::gated(Arc::clone(&gate), "The same accent.")],
        );
    let engine = settled_root(&fixture, &provider).await;
    let mut tasks = watch_tasks(&engine, ROOT).await;
    next_frame(&mut tasks).await;

    let created = create_root_task(&engine, ROOT, "req-side", SIDE_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let revision = created["revision"].as_u64().unwrap();
    let settled = wait_frame(&mut tasks, |frame| settled(frame, &task_id)).await;
    assert_eq!(settled["counts"]["unread"], 1, "{settled}");

    // A command built from an older view is refused before anything moves.
    let stale = task_command(
        &engine,
        ROOT,
        "req-archive-stale",
        json!({ "kind": "archive", "taskId": task_id, "targetRevision": revision + 1 }),
    )
    .await;
    assert!(
        matches!(&stale, Err(RpcError::Coded { code, .. }) if *code == holt_rpc::RpcErrorCode::StaleTask),
        "{stale:?}"
    );

    // A running conversation cannot be archived: the refusal names why.
    let running = create_root_task(&engine, ROOT, "req-running", RUNNING_ASK)
        .await
        .unwrap();
    let running_id = running["taskId"].as_str().unwrap().to_owned();
    wait_task_phase(fixture.data_dir.path(), ROOT, &running_id, "running").await;
    let running_revision = task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == running_id)
        .unwrap()
        .revision;
    let refused = task_command(
        &engine,
        ROOT,
        "req-archive-running",
        json!({ "kind": "archive", "taskId": running_id, "targetRevision": running_revision }),
    )
    .await;
    assert!(
        matches!(&refused, Err(RpcError::Failed(message)) if message.contains("still running")),
        "{refused:?}"
    );
    let still = task_collection(fixture.data_dir.path(), ROOT);
    assert!(
        !still.tasks.iter().any(|task| task.archived),
        "{:?}",
        still.tasks
    );

    // Archive the settled one: the row stays in the frame, flagged, and the
    // counts look past it.
    let archived = task_command(
        &engine,
        ROOT,
        "req-archive",
        json!({ "kind": "archive", "taskId": task_id, "targetRevision": revision }),
    )
    .await
    .unwrap();
    assert_eq!(archived["task"]["archived"], true, "{archived}");
    let frame = wait_frame(&mut tasks, |frame| row(frame, &task_id)["archived"] == true).await;
    assert_eq!(
        frame["counts"]["unread"], 0,
        "an archived row is not counted: {frame}"
    );
    assert_eq!(
        row(&frame, &task_id)["event"]["kind"],
        "answered",
        "the event survives"
    );
    // History intact: the message watch still serves the conversation, and
    // the stored record is the same minus the flag.
    let mut messages = watch_task_messages(&engine, ROOT, &task_id).await;
    let reset = next_frame(&mut messages).await;
    assert!(
        reset["reset"]
            .as_array()
            .is_some_and(|entries| entries.len() >= 2),
        "the archived conversation still opens in full: {reset}"
    );
    let stored = task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .unwrap();
    assert!(stored.archived, "the flag is the only change");
    assert_eq!(stored.inbox.len(), 1, "archiving deletes nothing");
    assert_eq!(
        stored.event.as_ref().map(|event| event.id.as_str()),
        Some("e1"),
        "the read state survives too"
    );
    assert!(
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .task_history(&task_id)
            .unwrap()
            .len()
            >= 2,
        "the archived conversation replays in full"
    );

    // Unarchive: one command, the row is back and its unread answer with
    // it.
    let restored = task_command(
        &engine,
        ROOT,
        "req-unarchive",
        json!({ "kind": "unarchive", "taskId": task_id, "targetRevision": revision }),
    )
    .await
    .unwrap();
    assert_eq!(restored["task"]["archived"], false, "{restored}");
    let frame = wait_frame(&mut tasks, |frame| {
        row(frame, &task_id)["archived"] == false
    })
    .await;
    assert_eq!(
        frame["counts"]["unread"], 1,
        "the unread answer is news again: {frame}"
    );
    gate.notify_one();
    wait_task_phase(fixture.data_dir.path(), ROOT, &running_id, "idle").await;
}

/// AC-03: the root's parallel limit defaults to 3, lands in the collection
/// (so a table opened later follows it), and refuses out-of-range values
/// with nothing changed; it is this root's alone — another chat's list
/// reports its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_list_parallel_runs_default_bounds_and_ownership() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)]);
    let engine = settled_root(&fixture, &provider).await;
    setup_root(&engine, OTHER, &fixture.cwd()).await;

    let mut root_tasks = watch_tasks(&engine, ROOT).await;
    let mut other_tasks = watch_tasks(&engine, OTHER).await;
    let opening = next_frame(&mut root_tasks).await;
    assert_eq!(
        opening["parallelRuns"], 3,
        "the default is three: {opening}"
    );
    assert_eq!(next_frame(&mut other_tasks).await["parallelRuns"], 3);
    assert!(
        stored_frame(&fixture, ROOT).is_none(),
        "no setting is stored until a user sets one"
    );

    // Out of range: refused, nothing changed.
    for runs in [0usize, 9, 100] {
        let refused = task_command(
            &engine,
            OTHER,
            "req-runs-bad",
            json!({ "kind": "setParallelRuns", "runs": runs }),
        )
        .await;
        assert!(
            matches!(&refused, Err(RpcError::BadParams(_))),
            "{runs}: {refused:?}"
        );
    }
    let mut other_again = watch_tasks(&engine, OTHER).await;
    let after_refusals = next_frame(&mut other_again).await;
    assert_eq!(
        after_refusals["parallelRuns"], 3,
        "a refused change lands nowhere: {after_refusals}"
    );
    assert!(
        stored_frame(&fixture, OTHER).is_none(),
        "a refused change lands nowhere on disk either"
    );

    // In range: each root holds its own setting, both edges accepted.
    let edges = task_command(
        &engine,
        OTHER,
        "req-runs-edge-low",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();
    assert_eq!(edges, json!({ "parallelRuns": 1 }), "{edges}");
    let edges = task_command(
        &engine,
        OTHER,
        "req-runs-edge-high",
        json!({ "kind": "setParallelRuns", "runs": 8 }),
    )
    .await
    .unwrap();
    assert_eq!(edges, json!({ "parallelRuns": 8 }), "{edges}");
    for (chat, runs) in [(ROOT, 6), (OTHER, 2)] {
        let reply = task_command(
            &engine,
            chat,
            &format!("req-runs-{chat}"),
            json!({ "kind": "setParallelRuns", "runs": runs }),
        )
        .await
        .unwrap();
        assert_eq!(reply, json!({ "parallelRuns": runs }), "{reply}");
    }
    let root_frame = wait_frame(&mut root_tasks, |frame| frame["parallelRuns"] == 6).await;
    let other_frame = wait_frame(&mut other_tasks, |frame| frame["parallelRuns"] == 2).await;
    assert_ne!(root_frame["chatId"], other_frame["chatId"]);
    assert_eq!(
        root_frame["counts"], other_frame["counts"],
        "two empty roots count alike"
    );

    // The limit is stored with the collection — a table opened after a
    // restart follows it — and each collection stores its own.
    assert_eq!(
        stored_frame(&fixture, ROOT).expect("the root's collection")["parallelRuns"],
        6
    );
    assert_eq!(
        stored_frame(&fixture, OTHER).expect("the other collection")["parallelRuns"],
        2
    );
}

/// AC-03: lowering the limit never kills a task that is already running —
/// the admitted turns keep their permits and settle on their own; the new
/// limit holds for what queues afterwards (a task left without a slot
/// waits on the system, counted as queued, and starts when one frees).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_list_lowering_the_limit_never_kills_a_running_task() {
    let fixture = Fixture::new();
    let gate_a = Arc::new(tokio::sync::Notify::new());
    let gate_b = Arc::new(tokio::sync::Notify::new());
    let gate_c = Arc::new(tokio::sync::Notify::new());
    let gate_d = Arc::new(tokio::sync::Notify::new());
    const ASK_A: &str = "A: where should the search box go?";
    const ASK_B: &str = "B: where should the filter row go?";
    const ASK_C: &str = "C: where should the sort control go?";
    const ASK_D: &str = "D: where should the paging control go?";
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(
            ASK_A,
            vec![ScriptedReply::gated(Arc::clone(&gate_a), "A settles.")],
        )
        .with_chat_script(
            ASK_B,
            vec![ScriptedReply::gated(Arc::clone(&gate_b), "B settles.")],
        )
        .with_chat_script(
            ASK_C,
            vec![ScriptedReply::gated(Arc::clone(&gate_c), "C settles.")],
        )
        .with_chat_script(
            ASK_D,
            vec![ScriptedReply::gated(Arc::clone(&gate_d), "D settles.")],
        );
    let engine = settled_root(&fixture, &provider).await;
    let mut tasks = watch_tasks(&engine, ROOT).await;
    next_frame(&mut tasks).await;

    let a = create_root_task(&engine, ROOT, "req-a", ASK_A)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let b = create_root_task(&engine, ROOT, "req-b", ASK_B)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_task_phase(fixture.data_dir.path(), ROOT, &a, "running").await;
    wait_task_phase(fixture.data_dir.path(), ROOT, &b, "running").await;
    let both = wait_frame(&mut tasks, |frame| frame["counts"]["running"] == 2).await;
    assert_eq!(both["parallelRuns"], 3, "{both}");

    // Lower the limit under the running count: both keep running, and the
    // bounded absence window proves nothing was stopped on their behalf.
    let lowered = task_command(
        &engine,
        ROOT,
        "req-runs-lower",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();
    assert_eq!(lowered, json!({ "parallelRuns": 1 }), "{lowered}");
    tokio::time::sleep(NO_EVENT).await;
    let held = task_collection(fixture.data_dir.path(), ROOT);
    for task_id in [&a, &b] {
        let task = held
            .tasks
            .iter()
            .find(|task| task.task_id == *task_id)
            .unwrap();
        assert_eq!(
            task.phase,
            holt_proto::TaskPhase::Running,
            "{task_id} kept its permit"
        );
    }
    let frame = wait_frame(&mut tasks, |frame| frame["parallelRuns"] == 1).await;
    assert_eq!(
        frame["counts"]["running"], 2,
        "the admitted turns outlive the change: {frame}"
    );

    // Both settle on their own terms.
    gate_a.notify_one();
    gate_b.notify_one();
    wait_task_phase(fixture.data_dir.path(), ROOT, &a, "idle").await;
    wait_task_phase(fixture.data_dir.path(), ROOT, &b, "idle").await;

    // The lowered limit holds for what queues next: C takes the one slot,
    // D waits on the system — "not enough slots" is a queued row, not a
    // failure and not a wait on the user.
    let c = create_root_task(&engine, ROOT, "req-c", ASK_C)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let d = create_root_task(&engine, ROOT, "req-d", ASK_D)
        .await
        .unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_task_phase(fixture.data_dir.path(), ROOT, &c, "running").await;
    let queued = wait_frame(&mut tasks, |frame| {
        row(frame, &d)["waitingFor"]["kind"] == "slot"
    })
    .await;
    assert_eq!(queued["counts"]["running"], 1, "{queued}");
    assert_eq!(queued["counts"]["queued"], 1, "{queued}");
    assert_eq!(queued["counts"]["failed"], 0, "{queued}");
    assert_eq!(
        queued["counts"]["waiting"], 0,
        "a slot is not the user's to give: {queued}"
    );
    assert!(
        row(&queued, &d)["event"].is_null(),
        "a slot wait raises no reminder: {}",
        row(&queued, &d)
    );

    // Freeing the slot admits D.
    gate_c.notify_one();
    wait_task_phase(fixture.data_dir.path(), ROOT, &c, "idle").await;
    wait_task_phase(fixture.data_dir.path(), ROOT, &d, "running").await;
    gate_d.notify_one();
    wait_task_phase(fixture.data_dir.path(), ROOT, &d, "idle").await;
}

/// The counts classify what the rows hold, and a failure carries the kind
/// the UI prints: a model failure is a failed row with its own event, not
/// a wait and not queued work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_list_the_counts_classify_running_failed_and_unread_rows() {
    let fixture = Fixture::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    const RUNNING_ASK: &str = "Running: where should the search box go?";
    const FAILING_ASK: &str = "Failing: where should the filter row go?";
    const DONE_ASK: &str = "Done: where should the sort control go?";
    let provider = ScriptedProvider::new(vec![ScriptedReply::text(REPLY)])
        .with_chat_script(
            RUNNING_ASK,
            vec![ScriptedReply::gated(Arc::clone(&gate), "Running settles.")],
        )
        .with_chat_script(
            FAILING_ASK,
            vec![ScriptedReply::Failed(
                "the provider dropped the stream".into(),
            )],
        )
        .with_chat_script(DONE_ASK, vec![ScriptedReply::text("Done settles.")]);
    let engine = settled_root(&fixture, &provider).await;
    let mut tasks = watch_tasks(&engine, ROOT).await;
    next_frame(&mut tasks).await;

    let id_of = |reply: Value| reply["taskId"].as_str().unwrap().to_owned();
    let running = id_of(
        create_root_task(&engine, ROOT, "req-running", RUNNING_ASK)
            .await
            .unwrap(),
    );
    let failing = id_of(
        create_root_task(&engine, ROOT, "req-failing", FAILING_ASK)
            .await
            .unwrap(),
    );
    let done = id_of(
        create_root_task(&engine, ROOT, "req-done", DONE_ASK)
            .await
            .unwrap(),
    );

    // Three rows in three classes at once: one running, one failed, one
    // settled and unread.
    let frame = wait_frame(&mut tasks, |frame| {
        row(frame, &failing)["phase"] == "failed"
            && row(frame, &failing)["outcome"]["failure"] == "model"
            && settled(frame, &done)
    })
    .await;
    assert_eq!(row(&frame, &running)["phase"], "running", "{frame}");
    assert_eq!(
        frame["counts"],
        json!({ "running": 1, "waiting": 0, "queued": 0, "failed": 1, "unread": 2, "conflicts": 0 }),
        "{frame}"
    );
    let failed = row(&frame, &failing);
    assert_eq!(failed["outcome"]["kind"], "failed", "{failed}");
    assert_eq!(
        failed["outcome"]["failure"], "model",
        "the UI prints the failure's kind: {failed}"
    );
    assert_eq!(failed["event"]["kind"], "failed", "{failed}");
    assert_eq!(row(&frame, &done)["event"]["kind"], "answered", "{frame}");

    // A failed conversation is at rest: archiving is open to it, and it is
    // found again under the archived rows.
    let failed_revision = failed["revision"].as_u64().unwrap();
    let archived = task_command(
        &engine,
        ROOT,
        "req-archive-failed",
        json!({ "kind": "archive", "taskId": failing, "targetRevision": failed_revision }),
    )
    .await
    .unwrap();
    assert_eq!(archived["task"]["archived"], true, "{archived}");
    let frame = wait_frame(&mut tasks, |frame| frame["counts"]["failed"] == 0).await;
    assert_eq!(row(&frame, &failing)["archived"], true, "{frame}");
    assert_eq!(
        frame["counts"]["unread"], 1,
        "the settled row's answer stays news: {frame}"
    );
    assert_eq!(
        frame["usage"]["records"].as_u64().unwrap(),
        frame["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["usage"]["records"].as_u64().unwrap())
            .sum::<u64>(),
        "the root's spend is the rows' sum: {frame}"
    );
    assert!(
        frame["usage"]["grossTokens"].as_u64().unwrap() > 0,
        "{frame}"
    );

    gate.notify_one();
    wait_task_phase(fixture.data_dir.path(), ROOT, &running, "idle").await;
}
