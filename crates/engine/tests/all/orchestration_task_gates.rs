//! A task run's asks of the user (dynamic-orchestration task 21,
//! REQ-02/04/08; AC-02, AC-04, AC-09): two tasks can each ask a question
//! or wait on an approval, and an answer reaches exactly the task that
//! asked. A question parks its task with its slot given back — the answer
//! goes to the task's own inbox, never the root chat's queue; a stop
//! retires what was open; and an approval waits behind the real permission
//! gate with the run's slot released for the wait.
//!
//! No user-facing path opens development access before task 24, so the
//! approval cases build their task from the engine side — a development
//! seed in the root's collection, through the public store — and then use
//! the real gate and the real RPC verdicts, checking the actual files and
//! the task record.

use common::{
    Fixture, ScriptedProvider, ScriptedReply, create_root_task, next_frame, task_collection,
    task_command, wait_task, watch_task_messages,
};
use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSeed, TaskSource, TaskWaitReason};
use holt_rpc::{RpcError, RpcReply, RpcService, methods};
use serde_json::{Value, json};

use crate::common;

const ROOT: &str = "chat-1";
/// The root chat's own Turn — a root-source task inherits a conversation,
/// so the chat holds one first.
const WARM: &str = "Warm the chat";
/// The two asks. Each task gets its own text — a scripted provider serves
/// one script per prompt — and both ask the user the same question.
const ASK_A: &str = "Ask the user where the settings search box goes.";
const ASK_B: &str = "Ask the user again where the settings search box goes.";
/// The question both tasks ask, word for word the same.
const QUESTION: &str = "Top-right or sidebar?";
/// The card id `ask_user` derives from its call — the same in both tasks'
/// own documents.
const CARD: &str = "q-1-card";
const NEIGHBOR_ASK: &str = "Summarize the README";
/// The development run's asks: one text per send, the same write each time.
const DEV_ASK: &str = "Create the made file.";
const DEV_ASK_AGAIN: &str = "Create the made file once more.";
const DEV_ASK_OTHER: &str = "Create the made file in your own task.";
const MADE: &str = "made.txt";

fn answer(answer: &str) -> String {
    format!("To your question \"{QUESTION}\": {answer}")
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

/// A Turn that asks the question and stops for the answer.
fn asking() -> Vec<ScriptedReply> {
    vec![
        ScriptedReply::tool_call(
            "q-1",
            "ask_user",
            json!({ "questions": [{ "question": QUESTION, "options": ["Top-right", "Sidebar"] }] }),
        ),
        ScriptedReply::text("Asked the user."),
    ]
}

/// Warm the root chat with one settled Turn.
async fn warm(engine: &holt_engine::LocalEngine, fixture: &Fixture) {
    common::run_prompt(engine, ROOT, &fixture.cwd(), WARM).await;
    common::wait_for_chat_status(engine, ROOT, "idle").await;
}

fn task_id(created: &Value) -> String {
    created["taskId"].as_str().unwrap().to_owned()
}

fn record(fixture: &Fixture, task_id: &str) -> holt_proto::ChatTask {
    task_collection(fixture.data_dir.path(), ROOT)
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .expect("the task is registered")
}

/// Wait until the task is parked on its question card.
async fn parked_on_question(fixture: &Fixture, task_id: &str) -> holt_proto::ChatTask {
    wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
        matches!(
            &task.waiting_for,
            Some(TaskWaitReason::Question { card_id }) if card_id == CARD
        )
    })
    .await
}

/// Answer a task's question card through the RPC.
async fn settle(
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    card_id: &str,
    choices: &[&str],
) -> Result<Value, RpcError> {
    match engine
        .handle(
            methods::SETTLE_QUESTION,
            json!({
                "chatId": ROOT,
                "taskId": task_id,
                "cardId": card_id,
                "choices": choices,
            }),
        )
        .await?
    {
        RpcReply::Value(value) => Ok(value),
        _ => panic!("SettleQuestion did not return a value"),
    }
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
/// frame.
async fn gate_of(engine: &holt_engine::LocalEngine, task_id: &str, tool_call_id: &str) -> Value {
    let mut messages = watch_task_messages(engine, ROOT, task_id).await;
    let frame = next_frame(&mut messages).await;
    for entry in frame["reset"].as_array().unwrap_or(&Vec::new()) {
        for part in entry["parts"].as_array().unwrap_or(&Vec::new()) {
            if part["id"] == tool_call_id {
                return part["gate"].clone();
            }
        }
    }
    panic!("tool {tool_call_id} not in the task's messages: {frame}")
}

async fn wait_pending_approval(
    fixture: &Fixture,
    engine: &holt_engine::LocalEngine,
    task_id: &str,
) -> String {
    wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    let gate = gate_of(engine, task_id, "w-1").await;
    assert_eq!(gate["state"]["kind"], json!("pending"), "{gate}");
    gate["id"].as_str().unwrap().to_owned()
}

async fn resolve(
    engine: &holt_engine::LocalEngine,
    approval_id: &str,
    verdict: Value,
) -> Result<(), RpcError> {
    engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({ "approvalId": approval_id, "verdict": verdict }),
        )
        .await
        .map(|_| ())
}

/// Where the development run's write would land.
fn made(fixture: &Fixture) -> std::path::PathBuf {
    fixture.project_dir.path().join(MADE)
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

/// A development run that tries one write, then closes with text.
fn writing() -> Vec<ScriptedReply> {
    vec![
        ScriptedReply::tool_call("w-1", "write", json!({ "path": MADE, "content": "made\n" })),
        ScriptedReply::text("Tried the write."),
    ]
}

/// AC-09: A and B ask the same question at the same time. Answering A
/// wakes A alone — with A's answer as its next turn — and B stays parked
/// on its own card until its own answer comes.
#[tokio::test]
async fn orchestration_task_gates_answering_one_of_two_identical_questions_wakes_only_that_task() {
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text("warm")])
        .with_chat_script(ASK_A, asking())
        .with_chat_script(ASK_B, asking())
        .with_chat_script(&answer("Alpha"), vec![ScriptedReply::text("alpha done")])
        .with_chat_script(&answer("Beta"), vec![ScriptedReply::text("beta done")]);
    let fixture = Fixture::new();
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    warm(&engine, &fixture).await;

    let a = task_id(
        &create_root_task(&engine, ROOT, "req-a", ASK_A)
            .await
            .unwrap(),
    );
    let b = task_id(
        &create_root_task(&engine, ROOT, "req-b", ASK_B)
            .await
            .unwrap(),
    );
    let parked_a = parked_on_question(&fixture, &a).await;
    let parked_b = parked_on_question(&fixture, &b).await;
    assert_eq!(
        parked_a.waiting_for, parked_b.waiting_for,
        "the same card, twice"
    );
    let seen = provider.requests().len();

    // A's answer reaches A: its card settles and its next turn runs.
    let settled = settle(&engine, &a, CARD, &["Alpha"]).await.unwrap();
    assert_eq!(settled["answers"], json!(["Alpha"]), "{settled}");
    assert!(settled["inputId"].as_str().is_some_and(|id| !id.is_empty()));
    let done_a = wait_task(fixture.data_dir.path(), ROOT, &a, |task| {
        task.phase == TaskPhase::Idle
    })
    .await;
    assert_eq!(done_a.waiting_for, None, "{done_a:?}");
    assert_eq!(provider.requests().len(), seen + 1, "exactly A ran again");
    let history =
        holt_engine::orchestration::store::TaskCollection::open(fixture.data_dir.path(), ROOT)
            .unwrap()
            .task_history(&a)
            .unwrap();
    assert!(
        history.iter().any(|message| matches!(message,
            holt_core::agent::types::AgentMessage::User(user)
                if matches!(&user.content,
                    holt_core::ai::types::UserContent::Text(text) if *text == answer("Alpha")))),
        "A's answer is A's next turn, verbatim: {history:?}"
    );

    // B is untouched: still parked on the same card, no request of its own.
    let still_b = record(&fixture, &b);
    assert_eq!(still_b.waiting_for, parked_b.waiting_for, "{still_b:?}");
    assert_eq!(provider.requests().len(), seen + 1);

    // A's card is settled: a second answer reaches no run.
    let again = settle(&engine, &a, CARD, &["Beta"]).await;
    assert!(again.is_err(), "a settled card takes no second answer");

    // B wakes on B's answer — and reads Beta, not Alpha.
    settle(&engine, &b, CARD, &["Beta"]).await.unwrap();
    wait_task(fixture.data_dir.path(), ROOT, &b, |task| {
        task.phase == TaskPhase::Idle
    })
    .await;
    assert_eq!(provider.requests().len(), seen + 2);
    let requests = provider.requests();
    let last = requests.last().unwrap();
    let shown = common::summarize(&last.messages);
    assert!(
        shown
            .iter()
            .any(|line| line == &format!("user:{}", answer("Beta"))),
        "{shown:?}"
    );
    assert!(
        !shown.iter().any(|line| line.contains("Alpha")),
        "A's answer never reaches B: {shown:?}"
    );
}

/// AC-09: a stopped task's question is retired with it. The answer that
/// arrives afterwards is refused before anything is stamped — it consumes
/// nothing and wakes nothing.
#[tokio::test]
async fn orchestration_task_gates_a_stopped_tasks_question_takes_no_answer() {
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text("warm")])
        .with_chat_script(ASK_A, asking())
        .with_chat_script(&answer("Alpha"), vec![ScriptedReply::text("never runs")]);
    let fixture = Fixture::new();
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    warm(&engine, &fixture).await;
    let a = task_id(
        &create_root_task(&engine, ROOT, "req-a", ASK_A)
            .await
            .unwrap(),
    );
    let parked = parked_on_question(&fixture, &a).await;
    let seen = provider.requests().len();

    let stopped = task_command(
        &engine,
        ROOT,
        "req-stop",
        json!({ "kind": "stop", "taskId": a, "targetRevision": parked.revision }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["task"]["phase"], json!("stopped"), "{stopped}");

    let late = settle(&engine, &a, CARD, &["Alpha"]).await;
    assert!(
        matches!(&late, Err(RpcError::Failed(message)) if message.contains("not waiting on question")),
        "{late:?}"
    );
    let after = record(&fixture, &a);
    assert_eq!(after.phase, TaskPhase::Stopped, "{after:?}");
    assert!(
        after
            .inbox
            .iter()
            .all(|input| input.state == holt_proto::TaskInputState::Processed),
        "the stale answer entered nothing: {after:?}"
    );
    assert_eq!(provider.requests().len(), seen, "nothing woke");

    // The card itself is retired: the task's document offers nothing to
    // answer.
    let mut messages = watch_task_messages(&engine, ROOT, &a).await;
    let frame = next_frame(&mut messages).await;
    let cards: Vec<&Value> = frame["reset"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["parts"].as_array().unwrap().iter())
        .filter(|part| part["id"] == CARD)
        .collect();
    assert_eq!(cards.len(), 1, "{frame}");
    assert_eq!(cards[0]["state"], json!("superseded"), "{}", cards[0]);
}

/// AC-09: a task waiting on its question holds no slot. With the root at
/// one parallel run, a neighbor's send runs while the question is open,
/// and the answer takes a slot again when it resumes the asking task.
#[tokio::test]
async fn orchestration_task_gates_a_question_wait_frees_the_slot_and_the_answer_takes_one_again() {
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text("warm")])
        .with_chat_script(ASK_A, asking())
        .with_chat_script(NEIGHBOR_ASK, vec![ScriptedReply::text("neighbor done")])
        .with_chat_script(&answer("Alpha"), vec![ScriptedReply::text("alpha done")]);
    let fixture = Fixture::new();
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    warm(&engine, &fixture).await;
    task_command(
        &engine,
        ROOT,
        "req-limit",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();

    let a = task_id(
        &create_root_task(&engine, ROOT, "req-a", ASK_A)
            .await
            .unwrap(),
    );
    parked_on_question(&fixture, &a).await;

    // The neighbor runs to completion while A's question is open.
    let b = task_id(
        &create_root_task(&engine, ROOT, "req-b", NEIGHBOR_ASK)
            .await
            .unwrap(),
    );
    let done_b = wait_task(fixture.data_dir.path(), ROOT, &b, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(done_b.waiting_for.is_none(), "{done_b:?}");
    assert!(
        matches!(
            record(&fixture, &a).waiting_for,
            Some(TaskWaitReason::Question { .. })
        ),
        "A is still parked"
    );

    // The answer resumes A under the same ceiling.
    settle(&engine, &a, CARD, &["Alpha"]).await.unwrap();
    wait_task(fixture.data_dir.path(), ROOT, &a, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
}

/// AC-02/AC-04: a development run's write waits on the real permission
/// gate. A denial leaves the file untouched and the run closes; the run's
/// slot is free while it waits; a verdict naming another task is refused
/// without consuming the approval; and the right verdict lands the write.
#[tokio::test]
async fn orchestration_task_gates_a_task_approval_denies_changes_nothing_and_allow_lands_the_write()
{
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text("warm")])
        .with_chat_script(DEV_ASK, writing())
        .with_chat_script(DEV_ASK_AGAIN, writing())
        .with_chat_script(NEIGHBOR_ASK, vec![ScriptedReply::text("neighbor done")]);
    let fixture = Fixture::new();
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    warm(&engine, &fixture).await;
    let dev = development_task(&fixture, "Make the file");
    task_command(
        &engine,
        ROOT,
        "req-limit",
        json!({ "kind": "setParallelRuns", "runs": 1 }),
    )
    .await
    .unwrap();

    // The write parks behind the approval…
    send(&engine, &fixture, "req-dev-1", &dev, DEV_ASK).await;
    let parked = wait_task(fixture.data_dir.path(), ROOT, &dev, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    let approval_id = gate_of(&engine, &dev, "w-1").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!made(&fixture).exists(), "nothing was written yet");
    let run_id = parked.run_id.clone().expect("the run is recorded");

    // …with its slot free: a neighbor runs to completion meanwhile.
    let neighbor = task_id(
        &create_root_task(&engine, ROOT, "req-n", NEIGHBOR_ASK)
            .await
            .unwrap(),
    );
    wait_task(fixture.data_dir.path(), ROOT, &neighbor, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(matches!(
        record(&fixture, &dev).waiting_for,
        Some(TaskWaitReason::Approval)
    ));

    // A verdict for another task is refused and leaves the approval open.
    let wrong = engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({
                "approvalId": approval_id,
                "verdict": { "kind": "allow" },
                "taskId": neighbor,
            }),
        )
        .await
        .map(|_| ());
    assert!(
        matches!(&wrong, Err(RpcError::Failed(message)) if message.contains("another task run")),
        "{wrong:?}"
    );
    assert!(matches!(
        record(&fixture, &dev).waiting_for,
        Some(TaskWaitReason::Approval)
    ));
    let wrong_run = engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({
                "approvalId": approval_id,
                "verdict": { "kind": "allow" },
                "runId": "run-of-another-turn",
            }),
        )
        .await
        .map(|_| ());
    assert!(wrong_run.is_err(), "{wrong_run:?}");

    // The denial, keyed to the right task and run: no file changes.
    resolve(
        &engine,
        &approval_id,
        json!({ "kind": "deny", "note": "not yet", "taskId": dev, "runId": run_id }),
    )
    .await
    .unwrap();
    let denied = wait_task(fixture.data_dir.path(), ROOT, &dev, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(denied.waiting_for.is_none(), "{denied:?}");
    assert!(!made(&fixture).exists(), "a denied write changes nothing");

    // Asked again, the same write approved lands.
    send(&engine, &fixture, "req-dev-2", &dev, DEV_ASK_AGAIN).await;
    let approval_id = wait_pending_approval(&fixture, &engine, &dev).await;
    let run_id = record(&fixture, &dev).run_id.expect("the run is recorded");
    resolve(
        &engine,
        &approval_id,
        json!({ "kind": "allow", "taskId": dev, "runId": run_id }),
    )
    .await
    .unwrap();
    wait_task(fixture.data_dir.path(), ROOT, &dev, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(made(&fixture)).unwrap(),
        "made\n",
        "the approved write landed"
    );
}

/// AC-02: a stop ends the approval with the run. The verdict that comes
/// afterwards finds nothing to resolve and no file changes — and a restart
/// keeps no approval either: the record is marked interrupted, never left
/// waiting on one.
#[tokio::test]
async fn orchestration_task_gates_a_stopped_or_restarted_task_keeps_no_approval() {
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text("warm")])
        .with_chat_script(DEV_ASK, writing())
        .with_chat_script(DEV_ASK_OTHER, writing());
    let fixture = Fixture::new();
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    warm(&engine, &fixture).await;
    let stopped_task = development_task(&fixture, "Make the file");
    let restarted_task = development_task(&fixture, "Make the file again");

    // The stop: the run is cancelled inside its wait.
    send(&engine, &fixture, "req-dev-1", &stopped_task, DEV_ASK).await;
    let parked = wait_task(fixture.data_dir.path(), ROOT, &stopped_task, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    let approval_id = gate_of(&engine, &stopped_task, "w-1").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let stopped = task_command(
        &engine,
        ROOT,
        "req-stop",
        json!({
            "kind": "stop",
            "taskId": stopped_task,
            "targetRevision": parked.revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["task"]["phase"], json!("stopped"), "{stopped}");
    let late = resolve(&engine, &approval_id, json!({ "kind": "allow" })).await;
    assert!(
        matches!(&late, Err(RpcError::Failed(message)) if message.contains("unknown or already-resolved")),
        "{late:?}"
    );
    assert!(!made(&fixture).exists());

    // A second task parks on its own approval, and the engine restarts
    // under it: the registry is gone with the old process.
    send(
        &engine,
        &fixture,
        "req-dev-2",
        &restarted_task,
        DEV_ASK_OTHER,
    )
    .await;
    wait_task(fixture.data_dir.path(), ROOT, &restarted_task, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;
    let before_restart = gate_of(&engine, &restarted_task, "w-1").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(engine);
    let engine = fixture.engine(&ScriptedProvider::new(Vec::new()));
    let after_restart = resolve(&engine, &before_restart, json!({ "kind": "allow" })).await;
    assert!(
        matches!(&after_restart, Err(RpcError::Failed(message)) if message.contains("unknown or already-resolved")),
        "{after_restart:?}"
    );
    assert!(!made(&fixture).exists(), "a restart approves nothing");

    // The engine's first open recovers the record: a run parked on an
    // approval nobody can give is marked interrupted, never left waiting.
    let mut tasks = common::watch_tasks(&engine, ROOT).await;
    next_frame(&mut tasks).await;
    let recovered = wait_task(fixture.data_dir.path(), ROOT, &restarted_task, |task| {
        task.phase != TaskPhase::Waiting
    })
    .await;
    assert_eq!(recovered.phase, TaskPhase::Interrupted, "{recovered:?}");
    assert!(recovered.waiting_for.is_none(), "{recovered:?}");
}

/// A failed answer consumes nothing. The card is stamped when the answer
/// is taken and put back to pending when its delivery fails — so the task
/// is still parked on the same card, nothing entered its inbox, and the
/// answer is retried on that card and reaches the run exactly once.
#[tokio::test]
async fn orchestration_task_gates_a_failed_answer_leaves_the_question_open() {
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text("warm")])
        .with_chat_script(ASK_A, asking())
        .with_chat_script(&answer("Alpha"), vec![ScriptedReply::text("alpha done")]);
    let fixture = Fixture::new();
    let engine = fixture.engine(&provider);
    setup_root(&engine, &fixture.cwd()).await;
    warm(&engine, &fixture).await;
    let a = task_id(
        &create_root_task(&engine, ROOT, "req-a", ASK_A)
            .await
            .unwrap(),
    );
    let parked = parked_on_question(&fixture, &a).await;
    let seen = provider.requests().len();

    // The answer's payload cannot land: the task's input directory is
    // replaced by a plain file, so every write under it fails.
    let inputs = fixture
        .data_dir
        .path()
        .join("orchestration")
        .join(ROOT)
        .join("tasks")
        .join(&a)
        .join("inputs");
    std::fs::remove_dir_all(&inputs).unwrap();
    std::fs::write(&inputs, "not a directory").unwrap();
    let failed = settle(&engine, &a, CARD, &["Alpha"]).await;
    assert!(
        matches!(&failed, Err(RpcError::Failed(message)) if message.contains("os error")),
        "{failed:?}"
    );
    let after = record(&fixture, &a);
    assert_eq!(after.phase, TaskPhase::Waiting, "{after:?}");
    assert_eq!(after.waiting_for, parked.waiting_for, "{after:?}");
    assert!(
        after
            .inbox
            .iter()
            .all(|input| input.state == holt_proto::TaskInputState::Processed),
        "the failed answer entered no inbox: {after:?}"
    );
    assert_eq!(provider.requests().len(), seen, "nothing woke");

    // The card is still open: with the directory back, the same answer
    // settles it and the run reads it once.
    std::fs::remove_file(&inputs).unwrap();
    std::fs::create_dir_all(&inputs).unwrap();
    settle(&engine, &a, CARD, &["Alpha"]).await.unwrap();
    wait_task(fixture.data_dir.path(), ROOT, &a, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    let requests = provider.requests();
    let shown = common::summarize(&requests.last().unwrap().messages);
    let delivered = shown
        .iter()
        .filter(|line| *line == &format!("user:{}", answer("Alpha")))
        .count();
    assert_eq!(delivered, 1, "{shown:?}");
}
