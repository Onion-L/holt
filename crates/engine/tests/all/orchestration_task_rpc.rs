//! The orchestration task RPC surface (dynamic-orchestration §3.8): real
//! RPC drives `CreateChatTask`, `CommandChatTask`, `WatchChatTasks`, and
//! `WatchTaskMessages` against a scripted engine. The suite pins the
//! continuation contract — one task per finished child document, first
//! sends deduplicated by requestId, the inherited background on the
//! executor's first request only — the watch contracts (full snapshot
//! first, latest state on reconnect, the legacy prefix stitched ahead of
//! the task's own messages, the parent doc watch untouched), and the
//! refusal kinds (wrong root, expired target revision, unsupported
//! actions).

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use holt_doc::TranscriptFrame;
use holt_engine::LocalEngine;
use holt_rpc::{RpcError, RpcErrorCode, RpcReply, RpcService, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use common::{Fixture, ScriptedProvider, ScriptedReply, next_frame, setup_chat, wait_for_requests};

use crate::common;

const ROOT: &str = "chat-1";
const OTHER: &str = "chat-2";
const ASK: &str = "Delegate the investigation";
const BRIEF: &str = "Investigate the module";
const FINDINGS: &str = "Child findings: the samples live in the auth module";
const FIRST_ASK: &str = "Which samples did the investigation use?";
const SUPPLEMENT: &str = "Also cover the pinyin input variant, please.";
const WAIT: Duration = Duration::from_secs(30);
/// How long "nothing arrives" waits before passing — the bounded absence
/// window (the terminal-event module's shape).
const NO_EVENT: Duration = Duration::from_millis(300);

/// The engine plus a real parent Turn that spawns one ordinary explorer
/// child and settles it: the records a continuation verifies are the ones
/// the engine itself wrote. Request shape: warmup-free — parent round 1
/// (the spawn), the child's round (routed by its brief), parent round 2.
/// `first_ask_replies` answer the continuation's first turn, whose
/// trailing user message is exactly `FIRST_ASK`.
async fn engine_with_settled_child(
    fixture: &Fixture,
    first_ask_replies: Vec<ScriptedReply>,
) -> (LocalEngine, Arc<ScriptedProvider>, String) {
    let provider = Arc::new(
        ScriptedProvider::new(vec![
            ScriptedReply::tool_call(
                "spawn-1",
                "Agent",
                json!({
                    "subagent_type": "explorer",
                    "description": "Inspect assigned files",
                    "prompt": BRIEF
                }),
            ),
            ScriptedReply::text("Parent done"),
        ])
        .with_chat_script(BRIEF, vec![ScriptedReply::text(FINDINGS)])
        .with_chat_script(FIRST_ASK, first_ask_replies),
    );
    let engine = fixture.engine(&provider);
    setup_chat(&engine, ROOT).await;
    // Session heartbeats keep arriving even when the child stalls.
    common::run_prompt_to_completion(&engine, ROOT, &fixture.cwd(), ASK).await;
    let doc = settled_doc_id(&engine).await;
    (engine, provider, doc)
}

/// The finished child document id, polled off the parent transcript
/// watch: the spawn chip's stable ref, present once the child settles.
async fn settled_doc_id(engine: &LocalEngine) -> String {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let snapshot = common::transcript_snapshot(engine, ROOT).await;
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
            std::time::Instant::now() < deadline,
            "the spawn chip never settled: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The collection's committed frame, opened read-only beside the engine's
/// writer — the assertions' view of the task records.
fn collection(
    fixture: &Fixture,
    chat: &str,
) -> holt_engine::orchestration::store::CollectionSnapshot {
    holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), chat)
        .unwrap()
        .snapshot()
}

/// Poll the collection until its committed frame moved past `beyond` —
/// the version is the publish counter, so this replaces fixed delays.
async fn wait_collection_version(
    fixture: &Fixture,
    chat: &str,
    beyond: u64,
) -> holt_engine::orchestration::store::CollectionSnapshot {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let snapshot = collection(fixture, chat);
        if snapshot.version > beyond {
            return snapshot;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the collection frame never moved past {beyond}: {:?}",
            snapshot
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn create_params(chat: &str, doc: &str, request_id: &str, message: &str) -> Value {
    json!({
        "chatId": chat,
        "requestId": request_id,
        "source": {"kind": "legacyChild", "docId": doc},
        "message": message,
        "provider": "openai",
        "model": "openai/gpt-5.4"
    })
}

/// One unary call, the reply value unwrapped — the shape every
/// request/reply helper below reads.
async fn call(engine: &LocalEngine, method: &str, params: Value) -> Result<Value, RpcError> {
    match engine.handle(method, params).await? {
        RpcReply::Value(value) => Ok(value),
        RpcReply::Stream(_) => panic!("{method} returned a stream where a reply was expected"),
    }
}

async fn create_task(
    engine: &LocalEngine,
    chat: &str,
    doc: &str,
    request_id: &str,
    message: &str,
) -> Result<Value, RpcError> {
    call(
        engine,
        methods::CREATE_CHAT_TASK,
        create_params(chat, doc, request_id, message),
    )
    .await
}

/// One command call — the action's tagged fields ride flat beside
/// `chatId`/`requestId`, the shape `ChatTaskCommandRequest` flattens.
async fn command(engine: &LocalEngine, request_id: &str, action: Value) -> Result<Value, RpcError> {
    let mut params = json!({"chatId": ROOT, "requestId": request_id});
    let object = params.as_object_mut().unwrap();
    if let Value::Object(action) = action {
        object.extend(action);
    }
    call(engine, methods::COMMAND_CHAT_TASK, params).await
}

async fn watch_tasks(engine: &LocalEngine, chat: &str) -> impl StreamExt<Item = Value> + Unpin {
    let RpcReply::Stream(stream) = engine
        .handle(methods::WATCH_CHAT_TASKS, json!({"chatId": chat}))
        .await
        .unwrap()
    else {
        panic!("WatchChatTasks did not return a stream");
    };
    stream
}

async fn watch_task_messages(
    engine: &LocalEngine,
    chat: &str,
    task_id: &str,
) -> impl StreamExt<Item = Value> + Unpin {
    let RpcReply::Stream(stream) = engine
        .handle(
            methods::WATCH_TASK_MESSAGES,
            json!({"chatId": chat, "taskId": task_id}),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTaskMessages did not return a stream");
    };
    stream
}

/// The bounded absence window: no frame may arrive while this runs.
async fn assert_no_frame_within<S>(stream: &mut S)
where
    S: StreamExt<Item = Value> + Unpin,
{
    let arrived = tokio::time::timeout(NO_EVENT, stream.next()).await;
    assert!(
        arrived.is_err(),
        "a frame arrived inside the quiet window: {arrived:?}"
    );
}

/// The bounded absence window over model requests: nothing may join the
/// `count` already seen.
async fn assert_no_new_requests(provider: &ScriptedProvider, count: usize) {
    let deadline = tokio::time::Instant::now() + NO_EVENT;
    while tokio::time::Instant::now() < deadline {
        assert_eq!(
            provider.requests().len(),
            count,
            "an unexpected model request joined the {count} already seen"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// AC-01: two concurrent first continuations of the same finished record,
/// over real RPC with one requestId, land on ONE task with the first
/// message delivered exactly once — and the original child record is
/// untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_concurrent_first_continuations_land_on_one_task() {
    let fixture = Fixture::new();
    let (engine, provider, doc) = engine_with_settled_child(
        &fixture,
        vec![ScriptedReply::text("I used the auth samples")],
    )
    .await;
    let result_file = fixture
        .data_dir
        .path()
        .join("subagents")
        .join(ROOT)
        .join("results")
        .join(format!("{doc}.txt"));
    let original_result = std::fs::read(&result_file).expect("the child's result file");
    let baseline = provider.requests().len();

    // Two first creates race for the same document, same requestId.
    let (first, second) = tokio::join!(
        create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK),
        create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK),
    );
    let first = first.expect("the first continuation refused");
    let second = second.expect("the second continuation refused");
    assert_eq!(first["taskId"], second["taskId"], "one task per document");
    let created = [
        first["created"].as_bool().unwrap(),
        second["created"].as_bool().unwrap(),
    ];
    assert_eq!(
        created.iter().filter(|created| **created).count(),
        1,
        "exactly one call created the task: {created:?}"
    );
    assert_eq!(first["revision"], 1, "{first}");
    let task_id = first["taskId"].as_str().unwrap().to_owned();
    assert_eq!(first["sourceBoundary"]["source"]["kind"], "legacyChild");
    assert!(first["sourceBoundary"]["capturedAt"].as_i64().is_some());
    // Both receipts report the SAME cut — the cut the task's storage
    // holds. The found call (created=false) must not report a boundary
    // from a fresh capture nothing stored.
    assert_eq!(
        first["sourceBoundary"], second["sourceBoundary"],
        "a repeat query moved the boundary: {first} vs {second}"
    );

    // The first message reached the model exactly once, with the
    // inherited background spliced ahead of the task's own ask.
    wait_for_requests(&provider, baseline + 1).await;
    let request = &provider.requests()[baseline];
    let summarized = common::summarize(&request.messages);
    let background = summarized
        .iter()
        .position(|message| message.contains(FINDINGS))
        .expect("the inherited background never reached the model");
    let ask = summarized
        .iter()
        .position(|message| message.contains(FIRST_ASK))
        .expect("the first ask never reached the model");
    assert!(
        background < ask,
        "the background must precede the task's own ask: {summarized:?}"
    );
    assert_no_new_requests(&provider, baseline + 1).await;

    // The record: one task, one inbox entry, absorbed by the run that
    // carried it.
    let snapshot = wait_collection_version(&fixture, ROOT, 0).await;
    assert_eq!(snapshot.tasks.len(), 1, "{:?}", snapshot.tasks);
    let task = &snapshot.tasks[0];
    assert_eq!(task.task_id, task_id);
    assert_eq!(task.inbox.len(), 1, "{task:?}");
    let digest = task.summary().inbox;
    assert_eq!(
        (digest.pending, digest.delivered, digest.processed),
        (0, 0, 1),
        "{task:?}"
    );

    // The original child record is untouched.
    assert_eq!(
        std::fs::read(&result_file).unwrap(),
        original_result,
        "the continuation rewrote the finished child's result"
    );

    // The replaying call wrote no second payload: the loser's bytes are
    // cleaned up, one supplement document stands.
    let inputs = fixture
        .data_dir
        .path()
        .join("orchestration")
        .join(ROOT)
        .join("tasks")
        .join(&task_id)
        .join("inputs");
    let payloads = std::fs::read_dir(&inputs)
        .expect("the inputs directory exists")
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        payloads.len(),
        1,
        "an orphan payload survived the replay: {payloads:?}"
    );
}

/// A document already bound to a task stands on the index: once the task
/// exists, the entry point returns to it even when the finished child's
/// own records have since moved — the eligibility check gates CREATION,
/// not the repeat query (§3.1: 再点原入口回到同一任务). The reply reports
/// the boundary the task's storage already holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_a_bound_continuation_stands_on_the_index_when_its_records_move() {
    let fixture = Fixture::new();
    let (engine, provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;
    let first = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = first["taskId"].as_str().unwrap().to_owned();
    wait_collection_version(&fixture, ROOT, 0).await;

    // The finished child's own records go away: its transcript, its
    // History, its result file. A fresh continuation would now be refused
    // as unprovable.
    let child_dir = fixture.data_dir.path().join("subagents").join(ROOT);
    std::fs::remove_file(child_dir.join("transcripts").join(format!("{doc}.jsonl"))).unwrap();
    std::fs::remove_file(child_dir.join("history").join(format!("{doc}.jsonl"))).unwrap();
    std::fs::remove_file(child_dir.join("results").join(format!("{doc}.txt"))).unwrap();

    // The re-clicked entry still lands on the SAME task, no second task
    // is minted, and the receipt reports the boundary the storage holds —
    // the original cut, not a fresh capture nothing stored.
    let again = create_task(
        &engine,
        ROOT,
        &doc,
        "req-again",
        "One more follow-up, please.",
    )
    .await
    .unwrap();
    assert_eq!(again["created"], false, "{again}");
    assert_eq!(again["taskId"], first["taskId"]);
    assert_eq!(
        again["sourceBoundary"], first["sourceBoundary"],
        "the found path moved the boundary: {again} vs {first}"
    );

    // The new message reached the model as a follow-up on the same
    // conversation: exactly one more request, and one more inbox entry.
    provider.push(ScriptedReply::text("carried forward"));
    wait_for_requests(&provider, 5).await;
    let snapshot = wait_collection_version(&fixture, ROOT, 0).await;
    assert_eq!(snapshot.tasks.len(), 1, "{:?}", snapshot.tasks);
    assert_eq!(snapshot.tasks[0].task_id, task_id);
    assert_eq!(snapshot.tasks[0].inbox.len(), 2, "{:?}", snapshot.tasks[0]);
}

/// The task list frame: the finished child is offered with its proven
/// role and ceiling before any continuation, and bound to its task after
/// one — references only, never the old message bodies — and the row's
/// usage arrives from the ledger once the run books it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_the_tasks_frame_offers_the_ended_child_then_its_bound_task() {
    let fixture = Fixture::new();
    let (engine, provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;

    let mut tasks = watch_tasks(&engine, ROOT).await;
    let opening = next_frame(&mut tasks).await;
    assert_eq!(opening["chatId"], ROOT);
    assert_eq!(opening["seq"], 0);
    assert_eq!(opening["collectionVersion"], 0);
    assert_eq!(opening["parallelRuns"], 3);
    assert_eq!(
        opening["continuable"],
        json!([{"docId": doc, "role": "explorer", "access": "investigation"}]),
        "{opening}"
    );
    assert_eq!(opening["tasks"], json!([]), "{opening}");
    // References only: the frame names the document, never its content.
    assert!(
        !opening.to_string().contains(FINDINGS),
        "the frame leaked the old message body: {opening}"
    );

    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let settled = wait_collection_version(&fixture, ROOT, 0).await;
    assert_eq!(settled.tasks.len(), 1);

    // The refresh binds the entry to its task, and the settled run's
    // usage lands on the row from the root ledger.
    let deadline = std::time::Instant::now() + WAIT;
    let bound = loop {
        let frame = next_frame(&mut tasks).await;
        let rows = frame["tasks"].as_array().cloned().unwrap_or_default();
        let Some(row) = rows.iter().find(|row| row["taskId"] == task_id.as_str()) else {
            continue;
        };
        // Usage is booked before the settlement publishes the idle phase.
        if row["phase"] == "idle" && row["usage"]["grossTokens"].as_u64().unwrap_or(0) > 0 {
            break (frame, row.clone());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the bound task never settled with usage: {frame}"
        );
    };
    let (frame, row) = bound;
    assert_eq!(frame["continuable"][0]["docId"], doc);
    assert_eq!(frame["continuable"][0]["taskId"], task_id.as_str());
    assert_eq!(frame["continuable"][0]["access"], "investigation");
    assert!(
        frame["continuable"][0].get("role").is_none(),
        "a bound entry carries the binding, not a re-verified role: {frame}"
    );
    assert_eq!(row["usage"]["records"], 1, "{row}");
    assert_no_new_requests(&provider, 4).await;
}

/// AC-02: a subscription dropped and reopened sees the latest state in
/// its first frames — the task list's snapshot and the message watch's
/// reset (with the legacy child's finished document stitched ahead as the
/// read-only prefix).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_a_reopened_subscription_carries_the_latest_state() {
    let fixture = Fixture::new();
    let (engine, provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;
    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let settled = wait_collection_version(&fixture, ROOT, 0).await;

    // Subscribe, read the opening frame, drop.
    let mut tasks = watch_tasks(&engine, ROOT).await;
    let opening = next_frame(&mut tasks).await;
    assert_eq!(opening["tasks"][0]["taskId"], task_id.as_str());
    drop(tasks);

    // Away from the watch, a supplement is sent and its follow-up turn
    // runs to completion.
    provider.push(ScriptedReply::text("supplement handled"));
    let sent = command(
        &engine,
        "req-supplement",
        json!({
            "kind": "send",
            "taskId": task_id,
            "targetRevision": created["revision"],
            "payload": SUPPLEMENT,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap();
    let input_id = sent["inputId"].as_str().unwrap().to_owned();
    wait_for_requests(&provider, 5).await;
    wait_collection_version(&fixture, ROOT, settled.version).await;

    // The reopened task-list subscription's FIRST frame holds everything
    // that happened meanwhile; its stream then catches the settle of the
    // supplement's follow-up run — the usage books at the settle, so the
    // settled frame is the one the assertions read.
    let before = settled.tasks[0].inbox.len() as u64;
    let mut reopened = watch_tasks(&engine, ROOT).await;
    let mut frame = next_frame(&mut reopened).await;
    assert_eq!(
        frame["seq"], 0,
        "a fresh subscription opens at its own zero"
    );
    assert!(
        frame["collectionVersion"].as_u64().unwrap() > settled.version,
        "{frame}"
    );
    let deadline = std::time::Instant::now() + WAIT;
    let row = loop {
        let rows = frame["tasks"].as_array().cloned().unwrap_or_default();
        let Some(row) = rows.iter().find(|row| row["taskId"] == task_id.as_str()) else {
            unreachable!("the task stood in the snapshot it was created from: {frame}");
        };
        let digest = &row["inbox"];
        let total = digest["pending"].as_u64().unwrap()
            + digest["delivered"].as_u64().unwrap()
            + digest["processed"].as_u64().unwrap();
        // The settled frame, not an in-flight one: the run's inbox
        // recording and the usage booking land before the settle commit,
        // so only `idle` proves the frame is past the whole run.
        if total == before + 1
            && row["usage"]["records"].as_u64().unwrap() == 2
            && row["phase"] == "idle"
        {
            break row.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the reopen never caught up with the supplement: {frame}"
        );
        frame = next_frame(&mut reopened).await;
    };
    // The spend covers both runs: the first turn and the supplement's
    // follow-up, each at the fixture's fixed usage.
    assert_eq!(row["usage"]["grossTokens"].as_u64().unwrap(), 244, "{row}");

    // The reopened message subscription's first reset carries the whole
    // merged view: the legacy child's finished document as the read-only
    // prefix, then the task's own messages — old brief and findings
    // ahead, the task's asks and the supplement behind.
    let mut messages = watch_task_messages(&engine, ROOT, &task_id).await;
    let reset = next_frame(&mut messages).await;
    let text = reset.to_string();
    assert!(
        text.contains("\"reset\""),
        "the first frame is a reset: {text}"
    );
    for expected in [BRIEF, FINDINGS, FIRST_ASK, SUPPLEMENT] {
        assert!(
            text.contains(expected),
            "the reset lost {expected:?}: {text}"
        );
    }
    // The prefix precedes the task's own messages: the child's brief
    // entry sits before the task's first ask entry.
    let entries = reset["reset"].as_array().unwrap();
    let brief_position = entries
        .iter()
        .position(|entry| entry.to_string().contains(BRIEF))
        .unwrap();
    let ask_position = entries
        .iter()
        .position(|entry| entry.to_string().contains(FIRST_ASK))
        .unwrap();
    assert!(
        brief_position < ask_position,
        "the legacy prefix must precede the task's own messages"
    );
    // The supplement rode its own turn: its text arrived as a user row
    // and its receipt names the input the record absorbed.
    assert!(
        entries
            .iter()
            .any(|entry| entry["role"] == "user" && entry.to_string().contains(SUPPLEMENT)),
        "the supplement's turn lost its row: {text}"
    );
    assert_eq!(
        input_id.len(),
        36,
        "the send's receipt must name a UUID input: {input_id}"
    );

    // And a live delta still follows: nothing new runs here, so the
    // stream stays quiet after the reset.
    assert_no_frame_within(&mut messages).await;
}

/// Refusals: a subscription or command naming another chat's task is
/// refused, a command built from an expired revision carries the stale
/// code, and refused commands never run the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_wrong_root_subscriptions_and_stale_commands_are_refused() {
    let fixture = Fixture::new();
    let (engine, provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;
    setup_chat(&engine, OTHER).await;
    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    // The create's first turn runs to its own completion before the
    // baseline: the refusals below must not race it.
    wait_for_requests(&provider, 4).await;
    let baseline = provider.requests().len();

    // Wrong-root subscriptions.
    let error = call(
        &engine,
        methods::WATCH_CHAT_TASKS,
        json!({"chatId": "nope"}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not registered"), "{error}");
    let error = call(
        &engine,
        methods::WATCH_TASK_MESSAGES,
        json!({"chatId": OTHER, "taskId": task_id}),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("not registered"),
        "another chat's task id must be refused: {error}"
    );

    // Wrong-root continuation: the finished record belongs to chat-1.
    let error = create_task(&engine, OTHER, &doc, "req-other", FIRST_ASK)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("belongs to chat"), "{error}");

    // Expired target revisions carry the stale code, before anything
    // moves.
    let error = command(
        &engine,
        "req-stale-stop",
        json!({"kind": "stop", "taskId": task_id, "targetRevision": 99}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Some(RpcErrorCode::StaleTask), "{error}");
    let error = command(
        &engine,
        "req-stale-send",
        json!({
            "kind": "send",
            "taskId": task_id,
            "targetRevision": 99,
            "payload": SUPPLEMENT,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Some(RpcErrorCode::StaleTask), "{error}");

    // An unknown task id under the right chat is a plain refusal.
    let error = command(
        &engine,
        "req-unknown",
        json!({"kind": "stop", "taskId": "task-nope", "targetRevision": 1}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not registered"), "{error}");

    // None of the refusals touched the model or the record: the inbox
    // still holds only the create's own first message.
    assert_no_new_requests(&provider, baseline).await;
    let snapshot = collection(&fixture, ROOT);
    assert_eq!(snapshot.tasks.len(), 1);
    assert_eq!(snapshot.tasks[0].inbox.len(), 1, "{:?}", snapshot.tasks[0]);
    assert_eq!(
        snapshot.tasks[0].summary().inbox,
        holt_proto::TaskInboxDigest {
            pending: 0,
            delivered: 0,
            processed: 1
        },
        "{:?}",
        snapshot.tasks[0]
    );
}

/// The parent chat's own document watch keeps serving only the parent's
/// transcript while a task turn runs: task traffic never leaks into it,
/// and the task's message watch carries it instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_the_parent_doc_watch_stays_unaffected_by_task_traffic() {
    let fixture = Fixture::new();
    let (engine, _provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;

    let RpcReply::Stream(mut parent) = engine
        .handle(methods::WATCH_DOC_MESSAGES, json!({"chatId": ROOT}))
        .await
        .unwrap()
    else {
        panic!("WatchDocMessages did not return a stream");
    };
    let parent_reset = next_frame(&mut parent).await;
    assert!(
        !parent_reset.to_string().contains(FIRST_ASK),
        "the parent reset leaked task content: {parent_reset}"
    );

    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();

    // The task's messages stream carries the first ask; the parent's
    // stream stays silent through the whole task turn.
    let mut task = watch_task_messages(&engine, ROOT, &task_id).await;
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let frame = tokio::time::timeout(WAIT, task.next())
            .await
            .expect("the task message watch stalled")
            .expect("the task message watch ended");
        if frame.to_string().contains(FIRST_ASK) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the task's first ask never streamed: {frame}"
        );
    }
    assert_no_frame_within(&mut parent).await;
    wait_collection_version(&fixture, ROOT, 0).await;
    assert_no_frame_within(&mut parent).await;
}

/// Stop and continue run through the command surface: a stop lands the
/// flag and closes over the cancelled turn, and the explicit continue
/// reopens the same record with a fresh run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_stop_and_continue_run_through_the_command_surface() {
    let fixture = Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let (engine, provider, doc) = engine_with_settled_child(
        &fixture,
        vec![ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        }],
    )
    .await;
    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    wait_for_requests(&provider, 4).await;

    // The stop: the cancel reaches the parked turn, the settle closes the
    // stop, and the reply shows the closed record.
    let stop_call = command(
        &engine,
        "req-stop",
        json!({"kind": "stop", "taskId": task_id, "targetRevision": 1}),
    );
    let (stopped, _) = tokio::join!(stop_call, async {
        tokio::time::timeout(WAIT, observed.notified())
            .await
            .expect("the stop's cancel never reached the parked turn");
    });
    let stopped = stopped.unwrap();
    assert_eq!(stopped["task"]["phase"], "stopped", "{stopped}");
    assert_eq!(stopped["task"]["outcome"]["kind"], "stopped", "{stopped}");
    assert_no_new_requests(&provider, 4).await;

    // The explicit continue reopens the same record; the fresh run's ask
    // is the continuation prompt, and the record settles back to idle.
    provider.push(ScriptedReply::text("picked back up"));
    let reopened = command(
        &engine,
        "req-continue",
        json!({
            "kind": "continue",
            "taskId": task_id,
            "targetRevision": 1,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap();
    assert_eq!(reopened["task"]["phase"], "waiting", "{reopened}");
    wait_for_requests(&provider, 5).await;
    let tail = common::summarize(&provider.requests()[4].messages);
    let last = tail.last().cloned().unwrap_or_default();
    assert!(
        last.contains("reopened"),
        "the continuation must reopen the conversation, got: {last}"
    );
    // The settled record, polled: the reopened run's settle is the last
    // commit, and the phase is the observable.
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let snapshot = collection(&fixture, ROOT);
        if snapshot.tasks[0].phase == holt_proto::TaskPhase::Idle {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the reopened run never settled: {:?}",
            snapshot.tasks[0]
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A send is deduplicated by its requestId over real RPC: a replay gets
/// the original receipt back, one inbox entry stands, and the follow-up
/// turn runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_a_replayed_send_is_delivered_once() {
    let fixture = Fixture::new();
    let (engine, provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;
    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    let settled = wait_collection_version(&fixture, ROOT, 0).await;
    provider.push(ScriptedReply::text("supplement handled"));

    let send_request = json!({
        "kind": "send",
        "taskId": task_id,
        "targetRevision": created["revision"],
        "payload": SUPPLEMENT,
        "provider": "openai",
        "model": "openai/gpt-5.4"
    });
    let first = command(&engine, "req-sup", send_request.clone())
        .await
        .unwrap();
    let replay = command(&engine, "req-sup", send_request).await.unwrap();
    assert_eq!(
        first["inputId"], replay["inputId"],
        "a replayed send must acknowledge the original input: {first} vs {replay}"
    );
    wait_for_requests(&provider, 5).await;
    wait_collection_version(&fixture, ROOT, settled.version).await;
    assert_no_new_requests(&provider, 5).await;
    let snapshot = collection(&fixture, ROOT);
    // Exactly one entry beyond the create's own first message: the
    // replay's send added nothing.
    let expected = settled.tasks[0].inbox.len() + 1;
    assert_eq!(
        snapshot.tasks[0].inbox.len(),
        expected,
        "{:?}",
        snapshot.tasks[0]
    );
    assert_eq!(
        snapshot.tasks[0].summary().inbox.processed,
        expected as u32,
        "{:?}",
        snapshot.tasks[0]
    );
    // And no duplicate payload document: one file per inbox entry.
    let inputs = fixture
        .data_dir
        .path()
        .join("orchestration")
        .join(ROOT)
        .join("tasks")
        .join(&task_id)
        .join("inputs");
    let payloads = std::fs::read_dir(&inputs)
        .expect("the inputs directory exists")
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        payloads.len(),
        expected,
        "an orphan payload survived the replay"
    );
}

/// The one collection command no slice serves yet is refused with the
/// unsupported code, not half-served; a root side chat on a chat with no
/// conversation yet is a plain refusal that names the empty source (task 13
/// — the root source is served), a task source naming a task this root does
/// not hold is a plain refusal too (task 25 — the source is served; an
/// unknown task is not "unsupported", it is not here), and so is a
/// task-level command naming a task this root does not hold (the list's
/// archive and read cursor ride the same ownership check, task 15).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_unsupported_sources_and_collection_commands_are_refused() {
    let fixture = Fixture::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let engine = fixture.engine(&provider);
    setup_chat(&engine, ROOT).await;

    let error = call(
        &engine,
        methods::CREATE_CHAT_TASK,
        json!({
            "chatId": ROOT,
            "requestId": "req-root",
            "source": {"kind": "root"},
            "message": "start a side chat",
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.code(),
        None,
        "an empty source is a plain failure: {error}"
    );
    assert!(
        error
            .to_string()
            .contains("holds no conversation to inherit yet"),
        "{error}"
    );

    let error = call(
        &engine,
        methods::CREATE_CHAT_TASK,
        json!({
            "chatId": ROOT,
            "requestId": "req-task-source",
            "source": {"kind": "task", "taskId": "11111111-1111-1111-1111-111111111111"},
            "message": "open a peer task",
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.code(),
        None,
        "a source task this root does not hold is a plain failure: {error}"
    );
    assert!(error.to_string().contains("not registered"), "{error}");

    // overallCheck is served now (task 38): an empty collection publishes
    // one frozen needsUser report scoped to this root.
    let overall = command(&engine, "req-collection", json!({"kind": "overallCheck"}))
        .await
        .unwrap();
    assert_eq!(overall["reportId"], "overall-req-collection", "{overall}");
    assert_eq!(overall["verdict"], "needsUser", "{overall}");
    assert_eq!(overall["overallItems"], json!([]), "{overall}");

    // The root's own limit is served here (task 15) — and only this root's:
    // a command naming a task the collection does not hold is a plain
    // failure, never a half-applied change.
    let limit = command(
        &engine,
        "req-runs",
        json!({"kind": "setParallelRuns", "runs": 5}),
    )
    .await
    .unwrap();
    assert_eq!(limit, json!({ "parallelRuns": 5 }), "{limit}");
    for action in [
        json!({"kind": "archive", "taskId": "11111111-1111-1111-1111-111111111111", "targetRevision": 1}),
        json!({"kind": "unarchive", "taskId": "11111111-1111-1111-1111-111111111111", "targetRevision": 1}),
        json!({"kind": "markRead", "taskId": "11111111-1111-1111-1111-111111111111", "eventId": "e1"}),
    ] {
        let error = command(&engine, "req-unknown", action).await.unwrap_err();
        assert_eq!(
            error.code(),
            None,
            "an unknown task is a plain failure: {error}"
        );
        assert!(error.to_string().contains("not registered"), "{error}");
    }
    assert_no_new_requests(&provider, 0).await;
}

/// The transcript watch frames reuse the reset/delta contract: a fresh
/// subscription's opening reset is the merged view, and a change that
/// touches few entries streams as a delta — the shared differ's own
/// fallback (a delta carrying most of the transcript serializes as a
/// reset) applies here too, so the watched change runs against a
/// transcript long enough that its delta stays small.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_task_rpc_task_message_frames_follow_the_reset_then_delta_contract() {
    let fixture = Fixture::new();
    let (engine, provider, doc) =
        engine_with_settled_child(&fixture, vec![ScriptedReply::text("answered")]).await;
    let created = create_task(&engine, ROOT, &doc, "req-create", FIRST_ASK)
        .await
        .unwrap();
    let task_id = created["taskId"].as_str().unwrap().to_owned();

    // Two supplements run before the watched one, so the watched turn's
    // delta touches a minority of the merged view.
    async fn send(
        engine: &LocalEngine,
        request_id: &str,
        task_id: &str,
        revision: &Value,
        payload: &str,
    ) -> Result<Value, RpcError> {
        command(
            engine,
            request_id,
            json!({
                "kind": "send",
                "taskId": task_id,
                "targetRevision": revision,
                "payload": payload,
                "provider": "openai",
                "model": "openai/gpt-5.4"
            }),
        )
        .await
    }
    for (request_id, payload, reply) in [
        ("req-sup-1", SUPPLEMENT, "supplement handled"),
        (
            "req-sup-2",
            "And keep the sidebar entry reachable.",
            "second handled",
        ),
    ] {
        provider.push(ScriptedReply::text(reply));
        send(&engine, request_id, &task_id, &created["revision"], payload)
            .await
            .unwrap();
    }
    // The two deliveries may share one drain turn (the turn carries every
    // supplement still unprocessed), so the observable is the record:
    // every supplement absorbed and the task back at rest.
    {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let snapshot = collection(&fixture, ROOT);
            let task = &snapshot.tasks[0];
            if task.inbox.len() == 3 && task.phase == holt_proto::TaskPhase::Idle {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the setup supplements never settled: {:?}",
                task
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // Open mid-life: the reset carries everything so far — the legacy
    // prefix stitched ahead of the task's own messages.
    let mut messages = watch_task_messages(&engine, ROOT, &task_id).await;
    let opening = next_frame(&mut messages).await;
    let opening_frame: TranscriptFrame = serde_json::from_value(opening.clone()).unwrap();
    let entries = match &opening_frame {
        TranscriptFrame::Reset { reset } => reset.len(),
        TranscriptFrame::Delta { .. } => {
            panic!("the opening frame must be a reset: {opening}")
        }
    };
    assert!(
        entries >= 6,
        "the opening reset must carry the prefix and the runs: {opening}"
    );

    // The watched turn: a new message lands and streams as a delta.
    const THIRD: &str = "And the settings entry point, please.";
    provider.push(ScriptedReply::text("third handled"));
    send(&engine, "req-sup-3", &task_id, &created["revision"], THIRD)
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let frame = next_frame(&mut messages).await;
        let parsed: TranscriptFrame = serde_json::from_value(frame.clone()).unwrap();
        match parsed {
            TranscriptFrame::Reset { .. } => {
                panic!("a small change must not serialize as a reset: {frame}")
            }
            TranscriptFrame::Delta { .. } if frame.to_string().contains(THIRD) => break,
            TranscriptFrame::Delta { .. } => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the third supplement never streamed as a delta: {frame}"
        );
    }
}
