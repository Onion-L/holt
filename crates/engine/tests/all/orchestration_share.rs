//! Sharing a confirmed conclusion (dynamic-orchestration task 16,
//! REQ-03/04/06; AC-03): `CommandChatTask`'s `share` hands the main chat
//! exactly the text the user edited and confirmed — nothing else from the
//! private discussion reaches the main model — as one ordinary message on
//! the main chat's queue (a live Turn queues it the way any send does), at
//! most once per requestId; the task itself is left exactly as it was, and
//! a wrong root, an unknown task, a stale view, or an empty body are
//! refused before anything moves.

use std::time::Duration;

use common::{
    Fixture, ScriptedProvider, ScriptedReply, create_root_task, run_prompt, task_collection,
    task_command, transcript_snapshot, wait_task_phase,
};
use holt_rpc::{RpcError, RpcService, methods};
use serde_json::{Value, json};

use crate::common;

const ROOT: &str = "chat-1";
const OTHER: &str = "chat-2";
const ASK: &str = "Where should the settings search box go?";
const REPLY: &str = "Top-right of the settings header, beside the filter.";
const SECOND_ASK: &str = "And the filter row?";
const SECOND_REPLY: &str = "Under the search box, right-aligned.";
const SIDE_ASK: &str = "What if the search box sat in the sidebar instead?";
/// A token only the private side discussion ever holds.
const MARKER: &str = "MARKER-side-only-9c1e";
const SIDE_REPLY: &str =
    "The sidebar works on narrow screens; MARKER-side-only-9c1e notes the trade-off.";
const FOLLOWUP: &str = "And the trade-off?";
const FOLLOWUP_REPLY: &str = "Navigation loses the top row; acceptable below 900px.";
const CONCLUSION: &str = "Conclusion: put the search box in the sidebar on narrow screens only.";
const WAIT: Duration = Duration::from_secs(30);
/// How long "nothing arrives" waits before passing — the bounded absence
/// window (the terminal-event module's shape).
const NO_EVENT: Duration = Duration::from_millis(300);

/// A Project chat with the test model pinned.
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

async fn settled_root(fixture: &Fixture, provider: &ScriptedProvider) -> holt_engine::LocalEngine {
    let engine = fixture.engine(provider);
    setup_root(&engine, ROOT, &fixture.cwd()).await;
    run_prompt(&engine, ROOT, &fixture.cwd(), ASK).await;
    common::wait_for_requests(provider, 1).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    engine
}

/// The side discussion, settled: its ask and its reply both carry the
/// marker nothing outside the task may repeat. Waits for the side chat's
/// own model request — a fresh task reads `idle` for the instant before
/// its first turn is admitted, so the phase alone proves nothing.
async fn settled_side_task(
    engine: &holt_engine::LocalEngine,
    provider: &ScriptedProvider,
    data_dir: &std::path::Path,
) -> String {
    let requests = provider.requests().len();
    let created = create_root_task(engine, ROOT, "req-side", SIDE_ASK)
        .await
        .expect("the create refused");
    let task_id = created["taskId"].as_str().unwrap().to_owned();
    common::wait_for_requests(provider, requests + 1).await;
    let settled = wait_task_phase(data_dir, ROOT, &task_id, "idle").await;
    // A second exchange: its request carries the first reply, so the
    // marker sits in a recorded SIDE model input — the discussion's own
    // words the main model must never be shown.
    task_command(
        engine,
        ROOT,
        "req-followup",
        json!({
            "kind": "send",
            "taskId": task_id,
            "targetRevision": settled.revision,
            "payload": FOLLOWUP,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
    .unwrap();
    common::wait_for_requests(provider, requests + 2).await;
    wait_task_phase(data_dir, ROOT, &task_id, "idle").await;
    task_id
}

/// The `share` action on one task.
async fn share(
    engine: &holt_engine::LocalEngine,
    chat: &str,
    request_id: &str,
    task_id: &str,
    revision: u64,
    payload: &str,
) -> Result<Value, RpcError> {
    task_command(
        engine,
        chat,
        request_id,
        json!({
            "kind": "share",
            "taskId": task_id,
            "targetRevision": revision,
            "payload": payload,
        }),
    )
    .await
}

/// Every model request so far, each as its summarized messages — the
/// record the marker is searched in.
fn inputs(provider: &ScriptedProvider) -> Vec<Vec<String>> {
    provider
        .requests()
        .iter()
        .map(|request| common::summarize(&request.messages))
        .collect()
}

/// The trailing user message of one request — the Turn's prompt.
fn prompt_of(provider: &ScriptedProvider, index: usize) -> String {
    let request = &provider.requests()[index];
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            holt_core::ai::types::Message::User(user) => Some(user.content.text()),
            _ => None,
        })
        .unwrap_or_default()
}

/// The main chat's user rows, their text only.
async fn user_rows(engine: &holt_engine::LocalEngine, chat: &str) -> Vec<String> {
    let snapshot = transcript_snapshot(engine, chat).await;
    snapshot["reset"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter(|entry| entry["role"] == "user")
        .map(|entry| {
            entry["parts"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect()
}

async fn wait_for_user_rows(
    engine: &holt_engine::LocalEngine,
    chat: &str,
    count: usize,
) -> Vec<String> {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let rows = user_rows(engine, chat).await;
        if rows.len() >= count {
            return rows;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the main chat never reached {count} user rows: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// AC-03: a marker planted in the private discussion never reaches the
/// main model before the share, and after it the main model sees exactly
/// the edited conclusion — none of the discussion's own words.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_share_only_the_confirmed_conclusion_reaches_the_main_model() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text(REPLY),
        ScriptedReply::text(SECOND_REPLY),
        ScriptedReply::text("Noted; I will move the search box."),
    ])
    .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)])
    .with_chat_script(FOLLOWUP, vec![ScriptedReply::text(FOLLOWUP_REPLY)]);
    let engine = settled_root(&fixture, &provider).await;
    let task_id = settled_side_task(&engine, &provider, fixture.data_dir.path()).await;

    // The discussion is private: a further main Turn after it settled
    // still holds no trace of the marker.
    run_prompt(&engine, ROOT, &fixture.cwd(), SECOND_ASK).await;
    common::wait_for_requests(&provider, 4).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    // The queue frame goes idle before the worker releases the channel;
    // wait for the finished Turn's worker to finish its last iteration so
    // this share takes the idle ordinary-send path.
    tokio::time::sleep(NO_EVENT).await;
    assert_eq!(prompt_of(&provider, 0), ASK);
    assert_eq!(
        prompt_of(&provider, 1),
        SIDE_ASK,
        "the side chat asked on its own"
    );
    assert_eq!(prompt_of(&provider, 2), FOLLOWUP);
    assert_eq!(prompt_of(&provider, 3), SECOND_ASK);
    let before = inputs(&provider);
    assert!(
        before[2].iter().any(|message| message.contains(MARKER)),
        "the marker lives in the side discussion's own input: {:?}",
        before[2]
    );
    assert!(
        !before[0]
            .iter()
            .chain(&before[3])
            .any(|message| message.contains(MARKER)),
        "the main chat never saw the discussion: {:?} / {:?}",
        before[0],
        before[3]
    );
    let rows_before = user_rows(&engine, ROOT).await.len();

    // Share: the user edited the conclusion down from the reply.
    let shared = share(&engine, ROOT, "req-share", &task_id, 1, CONCLUSION)
        .await
        .expect("the share refused");
    let message_id = shared["shared"]["messageId"].as_str().unwrap().to_owned();
    assert!(message_id.starts_with("share-"), "{shared}");
    assert_eq!(shared["task"]["taskId"], task_id.as_str(), "{shared}");

    // One more main Turn, carrying exactly the confirmed text.
    common::wait_for_requests(&provider, 5).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    assert_eq!(
        prompt_of(&provider, 4),
        CONCLUSION,
        "the confirmed body, verbatim"
    );
    let after = inputs(&provider);
    let main_after = &after[4];
    assert!(
        main_after
            .iter()
            .any(|message| message.contains(CONCLUSION)),
        "{main_after:?}"
    );
    assert!(
        !main_after.iter().any(|message| message.contains(MARKER)),
        "the discussion's own words never reach the main model: {main_after:?}"
    );
    assert!(
        !main_after
            .iter()
            .any(|message| message.contains("narrow screens; MARKER")),
        "not even the unedited reply: {main_after:?}"
    );
    // The main transcript gained one user row — the conclusion itself,
    // under the share's message id.
    let rows = wait_for_user_rows(&engine, ROOT, rows_before + 1).await;
    assert_eq!(rows.len(), rows_before + 1, "exactly one message: {rows:?}");
    assert!(rows.last().unwrap().contains(CONCLUSION), "{rows:?}");
    assert!(
        rows.iter().all(|row| !row.contains(MARKER)),
        "the main transcript holds no trace of the discussion: {rows:?}"
    );
    let snapshot = transcript_snapshot(&engine, ROOT).await;
    assert!(
        snapshot.to_string().contains(&message_id),
        "the row rides the share's message id: {snapshot}"
    );
}

/// AC-03 (busy semantics, task 33): a share that lands while a main Turn is
/// still running takes the same unified ordinary-send route as any main
/// message — a busy-time reply beside the live Turn, not a queued entry or
/// a Steer; the main Turn stays untouched and the conclusion runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_share_while_a_main_turn_runs_uses_busy_reply() {
    let fixture = Fixture::new();
    let (provider, resume) = ScriptedProvider::new(vec![
        ScriptedReply::text(REPLY),
        ScriptedReply::text(SECOND_REPLY),
        ScriptedReply::text("BUSY-SHARE-ANSWER"),
    ])
    .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)])
    .with_chat_script(FOLLOWUP, vec![ScriptedReply::text(FOLLOWUP_REPLY)])
    // The second main Turn's reply waits: request 3 is that Turn's (0 the
    // first main Turn, 1–2 the side chat's).
    .with_paused_reply(3);
    let engine = settled_root(&fixture, &provider).await;
    let task_id = settled_side_task(&engine, &provider, fixture.data_dir.path()).await;
    let rows_before = user_rows(&engine, ROOT).await.len();

    run_prompt(&engine, ROOT, &fixture.cwd(), SECOND_ASK).await;
    common::wait_for_requests(&provider, 4).await;
    common::wait_for_chat_status(&engine, ROOT, "working").await;

    // The share arrives mid-Turn: busy-time reply, no queue entry and no
    // cancel/steer of the paused Turn.
    let shared = share(&engine, ROOT, "req-share", &task_id, 1, CONCLUSION)
        .await
        .expect("the share refused");
    let message_id = shared["shared"]["messageId"].as_str().unwrap().to_owned();
    assert!(message_id.starts_with("share-"), "{shared}");
    common::wait_for_requests(&provider, 5).await;
    assert_eq!(
        prompt_of(&provider, 4),
        CONCLUSION,
        "the busy reply carried the confirmed conclusion verbatim"
    );
    assert_eq!(
        common::task_collection(fixture.data_dir.path(), ROOT)
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .map(|task| task.revision),
        Some(1),
        "the share changed nothing on the task"
    );
    // The share's confirmed text is not a queue row in the main transcript:
    // the live Turn's own row is still the last.
    let rows = user_rows(&engine, ROOT).await;
    assert_eq!(rows.len(), rows_before + 1, "{rows:?}");
    assert!(rows.last().unwrap().contains(SECOND_ASK), "{rows:?}");
    common::wait_for_chat_status(&engine, ROOT, "working").await;

    // Let the busy reply settle: its timeline record has the answer and
    // the main Turn is still the paused turn, not cancelled. Script a
    // reply for the follow-up main Turn that absorbs the timeline record
    // once the live Turn settles.
    provider.push(ScriptedReply::text("Absorbed the shared conclusion."));
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let collection =
            holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
                .unwrap();
        if let Some(record) = collection
            .timeline_record(&format!("reply-{message_id}"))
            .unwrap()
            && record.status == holt_rpc::orchestration::TimelineRecordStatus::Completed
        {
            assert_eq!(record.prompt.as_deref(), Some(CONCLUSION));
            assert_eq!(record.answer.as_deref(), Some("BUSY-SHARE-ANSWER"));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "busy share reply never settled"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        provider.requests().len(),
        5,
        "the live Turn stayed paused and the share made one request"
    );

    // The paused Turn resumes; the timeline record is absorbed by the next
    // main request without re-sending the conclusion.
    resume.notify_one();
    common::wait_for_requests(&provider, 6).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    assert_eq!(
        provider.requests()[5]
            .messages
            .iter()
            .filter_map(|message| match message {
                holt_core::ai::types::Message::User(user) => Some(user.content.text()),
                _ => None,
            })
            .filter(|text| text.contains(CONCLUSION))
            .count(),
        1,
        "the timeline absorption carries the conclusion once"
    );
    tokio::time::sleep(NO_EVENT).await;
    assert_eq!(
        provider.requests().len(),
        6,
        "the share conclusion was never sent a second time"
    );
}

/// AC-03 (retry): a share retried under its requestId replays the original
/// message and queues nothing twice; the same id with a different body is
/// refused; a deliberate second share rides a new id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_share_a_retry_never_sends_twice_and_a_changed_body_is_refused() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text(REPLY),
        ScriptedReply::text("First conclusion received."),
        ScriptedReply::text("Second conclusion received."),
    ])
    .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)])
    .with_chat_script(FOLLOWUP, vec![ScriptedReply::text(FOLLOWUP_REPLY)]);
    let engine = settled_root(&fixture, &provider).await;
    let task_id = settled_side_task(&engine, &provider, fixture.data_dir.path()).await;
    let rows_before = user_rows(&engine, ROOT).await.len();

    let first = share(&engine, ROOT, "req-share", &task_id, 1, CONCLUSION).await;
    // The retry races the first attempt: whichever lands second reports
    // the same message, and the main chat receives one row.
    let retry = share(&engine, ROOT, "req-share", &task_id, 1, CONCLUSION).await;
    let (first, retry) = (first.unwrap(), retry.unwrap());
    assert_eq!(
        first["shared"]["messageId"], retry["shared"]["messageId"],
        "{first} vs {retry}"
    );
    assert_eq!(retry["task"]["taskId"], task_id.as_str());
    common::wait_for_requests(&provider, 4).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    let rows = wait_for_user_rows(&engine, ROOT, rows_before + 1).await;
    assert_eq!(
        rows.len(),
        rows_before + 1,
        "one conclusion, not two: {rows:?}"
    );
    tokio::time::sleep(NO_EVENT).await;
    assert_eq!(
        provider.requests().len(),
        4,
        "the conclusion reached the model once"
    );

    // The same requestId cannot carry a different body.
    let later = share(
        &engine,
        ROOT,
        "req-share",
        &task_id,
        1,
        "A conclusion the user never confirmed.",
    )
    .await;
    assert!(
        matches!(&later, Err(RpcError::Failed(message)) if message.contains("req-share was already answered")),
        "{later:?}"
    );
    assert_eq!(user_rows(&engine, ROOT).await.len(), rows_before + 1);

    // A deliberate second share is a new request, with its own message.
    let second = share(
        &engine,
        ROOT,
        "req-share-2",
        &task_id,
        1,
        "A later, sharper conclusion.",
    )
    .await
    .unwrap();
    assert_ne!(
        second["shared"]["messageId"], first["shared"]["messageId"],
        "a new request is a new message"
    );
    common::wait_for_requests(&provider, 5).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    let rows = wait_for_user_rows(&engine, ROOT, rows_before + 2).await;
    assert_eq!(rows.len(), rows_before + 2, "{rows:?}");
}

/// AC-03: the share verifies its target — the task must belong to the main
/// chat it is sent under, the caller's view must be current, and the body
/// must exist — and refuses before anything moves. The task's own record
/// is untouched by a share that does land.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_share_refuses_a_wrong_root_a_stale_view_and_an_empty_body() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text(REPLY),
        ScriptedReply::text("Other chat's reply."),
        ScriptedReply::text("Conclusion received."),
    ])
    .with_chat_script(SIDE_ASK, vec![ScriptedReply::text(SIDE_REPLY)])
    .with_chat_script(FOLLOWUP, vec![ScriptedReply::text(FOLLOWUP_REPLY)]);
    let engine = settled_root(&fixture, &provider).await;
    let task_id = settled_side_task(&engine, &provider, fixture.data_dir.path()).await;
    let untouched = task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .unwrap();

    // Another main chat cannot share this task: it is not registered there.
    setup_root(&engine, OTHER, &fixture.cwd()).await;
    run_prompt(&engine, OTHER, &fixture.cwd(), "Unrelated work.").await;
    common::wait_for_requests(&provider, 4).await;
    common::wait_for_chat_status(&engine, OTHER, "idle").await;
    let requests_before = provider.requests().len();
    let wrong_root = share(&engine, OTHER, "req-wrong", &task_id, 1, CONCLUSION).await;
    assert!(
        matches!(&wrong_root, Err(RpcError::Failed(message))
            if message.contains("not registered") && message.contains(OTHER)),
        "{wrong_root:?}"
    );
    // An unknown task and an empty body are refused the same way.
    let unknown = share(
        &engine,
        ROOT,
        "req-unknown",
        "11111111-1111-1111-1111-111111111111",
        1,
        CONCLUSION,
    )
    .await;
    assert!(matches!(&unknown, Err(RpcError::Failed(_))), "{unknown:?}");
    let empty = share(&engine, ROOT, "req-empty", &task_id, 1, "   ").await;
    assert!(matches!(&empty, Err(RpcError::BadParams(_))), "{empty:?}");
    // A command built from an older view of the task is refused with the
    // stale code, before anything moves.
    let stale = share(&engine, ROOT, "req-stale", &task_id, 99, CONCLUSION).await;
    assert!(
        matches!(&stale, Err(RpcError::Coded { code, .. })
            if *code == holt_rpc::RpcErrorCode::StaleTask),
        "{stale:?}"
    );
    tokio::time::sleep(NO_EVENT).await;
    assert_eq!(
        provider.requests().len(),
        requests_before,
        "a refused share runs nothing"
    );
    assert_eq!(
        user_rows(&engine, OTHER).await.len(),
        1,
        "the other chat gained nothing"
    );
    assert_eq!(
        user_rows(&engine, ROOT).await.len(),
        1,
        "the root gained nothing"
    );
    assert!(
        task_collection(fixture.data_dir.path(), OTHER)
            .tasks
            .is_empty(),
        "the other root's collection stays empty"
    );

    // A share that lands leaves the task exactly as it was: same phase,
    // same revision, same inbox, same event, same conversation length.
    let history_len =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .task_history(&task_id)
            .unwrap()
            .len();
    share(&engine, ROOT, "req-share", &task_id, 1, CONCLUSION)
        .await
        .unwrap();
    common::wait_for_requests(&provider, 5).await;
    common::wait_for_chat_status(&engine, ROOT, "idle").await;
    let after = task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .unwrap();
    assert_eq!(after.phase, untouched.phase);
    assert_eq!(after.revision, untouched.revision);
    assert_eq!(
        after.inbox.len(),
        untouched.inbox.len(),
        "no supplement was injected"
    );
    assert_eq!(after.event, untouched.event, "a share is not an answer");
    assert_eq!(after.read_cursor, untouched.read_cursor);
    assert!(
        !after.archived && !after.managed,
        "a share grants no management"
    );
    assert_eq!(
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .task_history(&task_id)
            .unwrap()
            .len(),
        history_len,
        "the private conversation gained nothing"
    );
}
