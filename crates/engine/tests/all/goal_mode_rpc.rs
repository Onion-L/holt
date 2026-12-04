//! Goal mode end-to-end (ADR-goal-mode-verified-loop-at-turn-settle): a real engine on a temp data dir with
//! the scripted provider as the model, driven through the `RpcService`
//! trait. Continuations are ordinary queue rows; the verifier is one more
//! scripted request per settled Turn (the chat's own transport), judged
//! from the History tail and the frozen change set.

use crate::common;

use std::{sync::Arc, time::Duration};

use common::{ScriptedProvider, ScriptedReply};
use holt_engine::LocalEngine;
use holt_rpc::{RpcError, RpcErrorCode, RpcReply, RpcService, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

const CHAT: &str = "chat-1";

async fn value_call(engine: &LocalEngine, method: &str, params: Value) -> Result<Value, RpcError> {
    match engine.handle(method, params).await? {
        RpcReply::Value(value) => Ok(value),
        _ => panic!("{method} did not return a value"),
    }
}

fn start_params(text: &str, cwd: &str) -> Value {
    json!({
        "chatId": CHAT,
        "text": text,
        "request": {
            "prompt": "the create operation owns the first prompt",
            "provider": "openai",
            "model": "openai/gpt-5.4",
            "reasoning": null,
            "cwd": cwd,
        },
    })
}

async fn start_goal(engine: &LocalEngine, text: &str, cwd: &str) -> Value {
    value_call(engine, methods::CREATE_GOAL, start_params(text, cwd))
        .await
        .unwrap()
}

async fn set_goal_paused(engine: &LocalEngine, paused: bool) -> Result<Value, RpcError> {
    value_call(
        engine,
        methods::SET_GOAL_PAUSED,
        json!({ "chatId": CHAT, "paused": paused }),
    )
    .await
}

/// The chat row's `goal` field as a WatchChats frame carries it (`null`
/// once cleared).
async fn watched_goal(engine: &holt_engine::LocalEngine, chat_id: &str) -> serde_json::Value {
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    let frame = common::next_frame(&mut chats).await;
    frame
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == chat_id)
        .unwrap_or_else(|| panic!("chat {chat_id} missing from the watch"))["goal"]
        .clone()
}

async fn queue_snapshot(engine: &holt_engine::LocalEngine, chat_id: &str) -> serde_json::Value {
    common::next_frame(&mut watch_queue(engine, chat_id).await).await
}

async fn watch_queue(
    engine: &LocalEngine,
    chat_id: &str,
) -> impl futures::Stream<Item = Value> + Unpin + use<> {
    let RpcReply::Stream(queue) = engine
        .handle(
            methods::WATCH_MESSAGE_QUEUE,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchMessageQueue did not return a stream");
    };
    queue
}

async fn wait_for_queue(engine: &LocalEngine, reached: impl Fn(&Value) -> bool) -> Value {
    let mut queue = watch_queue(engine, CHAT).await;
    loop {
        let snapshot = common::next_frame(&mut queue).await;
        if reached(&snapshot) {
            return snapshot;
        }
    }
}

fn goal_phase(snapshot: &Value) -> &Value {
    &snapshot["goalActivity"]["phase"]
}

async fn interrupt_queue(engine: &LocalEngine) {
    value_call(
        engine,
        methods::QUEUE_COMMAND,
        json!({ "chatId": CHAT, "command": { "kind": "interrupt" } }),
    )
    .await
    .unwrap();
}

async fn continue_queue(engine: &LocalEngine) {
    value_call(
        engine,
        methods::CONTINUE_MESSAGE_QUEUE,
        json!({ "chatId": CHAT }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn goal_queued_behind_an_ordinary_turn_only_verifies_its_own_turn() {
    let fixture = common::Fixture::new();
    let ordinary = Arc::new(Notify::new());
    let work = Arc::new(Notify::new());
    let check = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::gated(ordinary.clone(), "ordinary turn finished"),
        ScriptedReply::gated(work.clone(), "goal turn finished"),
        ScriptedReply::gated(check.clone(), "COMPLETE: found the requested evidence"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;

    common::run_prompt(&engine, CHAT, &fixture.cwd(), "an ordinary turn").await;
    common::wait_for_requests(&provider, 1).await;
    let params = json!({
        "chatId": CHAT,
        "text": "finish the migration",
        "messageId": "first-goal-run",
    });
    let goal = value_call(&engine, methods::CREATE_GOAL, params.clone())
        .await
        .unwrap();
    assert_eq!(
        value_call(&engine, methods::CREATE_GOAL, params)
            .await
            .unwrap(),
        goal
    );
    assert_eq!(goal["status"], "active");
    assert!(goal["generation"].is_string(), "{goal}");
    let queued = queue_snapshot(&engine, CHAT).await;
    assert_eq!(goal_phase(&queued), "queued", "{queued}");
    assert_eq!(
        queued["activeMessageId"],
        common::message_id("an ordinary turn")
    );
    let pending = queued["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "{queued}");
    assert_eq!(pending[0]["goalGeneration"], goal["generation"], "{queued}");
    let first_prompt = pending[0]["request"]["prompt"].as_str().unwrap();
    assert!(
        first_prompt.starts_with("finish the migration"),
        "{first_prompt:?}"
    );
    assert!(
        first_prompt.contains(holt_proto::GOAL_BLOCK_HEADER),
        "{first_prompt:?}"
    );

    let mut admission = watch_queue(&engine, CHAT).await;
    assert_eq!(
        goal_phase(&common::next_frame(&mut admission).await),
        "queued"
    );
    ordinary.notify_one();
    let starting = loop {
        let frame = common::next_frame(&mut admission).await;
        if goal_phase(&frame) == "starting" {
            break frame;
        }
    };
    assert!(starting["activeMessageId"].is_null(), "{starting}");
    assert_eq!(starting["pending"][0]["messageId"], pending[0]["messageId"]);
    assert_eq!(
        provider.requests().len(),
        1,
        "Starting precedes the opening Goal request"
    );
    common::wait_for_requests(&provider, 2).await;
    let requests = provider.requests();
    let second = &requests[1];
    let messages = common::summarize(&second.messages);
    assert!(
        second.tools > 0,
        "the ordinary Turn triggered a verifier: {messages:?}"
    );
    assert_eq!(messages.last().unwrap(), &format!("user:{first_prompt}"));
    let working = loop {
        let frame = common::next_frame(&mut admission).await;
        if goal_phase(&frame) == "working" {
            break frame;
        }
    };
    assert_eq!(working["activeMessageId"], pending[0]["messageId"]);
    assert_eq!(working["pending"], json!([]));

    work.notify_one();
    common::wait_for_requests(&provider, 3).await;
    let checking = queue_snapshot(&engine, CHAT).await;
    assert_eq!(goal_phase(&checking), "checking", "{checking}");
    assert!(checking["activeMessageId"].is_null(), "{checking}");
    let requests = provider.requests();
    assert_eq!(requests[2].tools, 0);
    assert!(common::summarize(&requests[2].messages)[0].contains("finish the migration"));
    check.notify_one();
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    assert!(watched_goal(&engine, CHAT).await.is_null());
}

#[tokio::test]
async fn first_goal_run_cannot_be_edited_but_an_ordinary_latest_message_can() {
    let fixture = common::Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![ScriptedReply::Cancelling {
        observed: observed.clone(),
        finish: finish.clone(),
    }]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let mut params = start_params("original objective", &fixture.cwd());
    params["messageId"] = json!("first-goal-run");
    let goal = value_call(&engine, methods::CREATE_GOAL, params)
        .await
        .unwrap();
    common::wait_for_requests(&provider, 1).await;
    assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "working");

    let error = {
        let mut edit = std::pin::pin!(value_call(
            &engine,
            methods::EDIT_LAST_MESSAGE,
            json!({
                "chatId": CHAT,
                "messageId": "first-goal-run",
                "prompt": "edited prompt that must not diverge from the objective",
            }),
        ));
        tokio::select! {
            reply = &mut edit => reply.expect_err("a first Goal Run is not an ordinary edit target"),
            _ = observed.notified() => {
                finish.notify_one();
                (&mut edit).await.expect_err("a first Goal Run is not an ordinary edit target")
            }
        }
    };
    assert!(error.to_string().contains("stop the goal"), "{error}");
    assert_eq!(watched_goal(&engine, CHAT).await, goal);
    let unchanged = queue_snapshot(&engine, CHAT).await;
    assert_eq!(unchanged["activeMessageId"], "first-goal-run");
    assert_eq!(goal_phase(&unchanged), "working");
    assert_eq!(provider.requests().len(), 1);
    let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
    assert!(doc.contains("original objective"), "{doc}");
    assert!(
        !doc.contains("edited prompt that must not diverge"),
        "{doc}"
    );

    value_call(
        &engine,
        methods::CLEAR_GOAL,
        json!({ "chatId": CHAT, "expectedGeneration": goal["generation"] }),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), observed.notified())
        .await
        .expect("ClearGoal cancelled the opening Turn");
    finish.notify_one();
    wait_for_queue(&engine, |queue| {
        goal_phase(queue).is_null() && queue["activeMessageId"].is_null()
    })
    .await;
    drop(engine);

    // The creation identity is durable too: clearing and restarting does
    // not turn the old opening Run into an ordinary editable message.
    let engine = fixture.engine(&provider);
    let error = value_call(
        &engine,
        methods::EDIT_LAST_MESSAGE,
        json!({
            "chatId": CHAT,
            "messageId": "first-goal-run",
            "prompt": "still not the objective",
        }),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("stop the goal"), "{error}");
    assert_eq!(provider.requests().len(), 1);

    // The refusal is message-specific, not a chat-wide edit ban.
    provider.push(ScriptedReply::text("ordinary initial answer"));
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    common::run_prompt(&engine, CHAT, &fixture.cwd(), "ordinary draft").await;
    common::wait_for_transcript_text(&mut transcript, "ordinary initial answer").await;
    provider.push(ScriptedReply::text("ordinary edited answer"));
    value_call(
        &engine,
        methods::EDIT_LAST_MESSAGE,
        json!({
            "chatId": CHAT,
            "messageId": common::message_id("ordinary draft"),
            "prompt": "ordinary edited prompt",
        }),
    )
    .await
    .unwrap();
    common::wait_for_transcript_text(&mut transcript, "ordinary edited answer").await;
    let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
    assert!(doc.contains("ordinary edited prompt"), "{doc}");
    assert!(doc.contains("original objective"), "{doc}");
    assert!(!doc.contains("ordinary draft\""), "{doc}");
}

#[tokio::test]
async fn a_paused_goal_runs_only_after_explicit_resume() {
    let fixture = common::Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let work = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        },
        ScriptedReply::text("ordinary work done"),
        ScriptedReply::gated(work.clone(), "resumed work done"),
        ScriptedReply::text("COMPLETE: migration verified"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, CHAT).await;
    let started = start_goal(&engine, "finish the migration", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 1).await;
    let saved = set_goal_paused(&engine, true).await.unwrap();
    assert_eq!(saved["status"], "paused");
    assert_ne!(saved["generation"], started["generation"]);
    tokio::time::timeout(Duration::from_secs(5), observed.notified())
        .await
        .expect("the opening Goal Turn was not cancelled");
    finish.notify_one();
    continue_queue(&engine).await;
    let paused = wait_for_queue(&engine, |queue| {
        goal_phase(queue) == "paused" && queue["activeMessageId"].is_null()
    })
    .await;
    assert_eq!(paused["pending"], json!([]));
    assert_eq!(provider.requests().len(), 1);

    common::run_prompt(&engine, CHAT, &fixture.cwd(), "ordinary work").await;
    common::wait_for_transcript_text(&mut transcript, "ordinary work done").await;
    common::wait_for_session_status(&mut sessions, CHAT, "idle").await;
    assert_eq!(watched_goal(&engine, CHAT).await, saved);
    assert_eq!(provider.requests().len(), 2);

    let resumed = set_goal_paused(&engine, false).await.unwrap();
    assert_eq!(resumed["status"], "active");
    assert_ne!(resumed["generation"], saved["generation"]);
    assert_eq!(resumed["iteration"], 0);
    assert_eq!(resumed["noProgress"], 0);
    assert_eq!(resumed["evalFailures"], 0);
    common::wait_for_requests(&provider, 3).await;
    let requests = provider.requests();
    let messages = common::summarize(&requests[2].messages);
    assert!(
        messages.last().unwrap().contains("finish the migration"),
        "{messages:?}"
    );
    assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "working");
    work.notify_one();
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
    assert!(doc.contains(r#""round":{"kind":"resume"}"#), "{doc}");
}

#[tokio::test]
async fn a_goal_waits_for_a_real_question_answer_before_verifying() {
    let fixture = common::Fixture::new();
    let answer = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "goal-question",
            "ask_user",
            json!({ "questions": [{ "question": "Which branch?", "options": ["main", "dev"] }] }),
        ),
        ScriptedReply::text("asked which branch to use"),
        ScriptedReply::gated(answer.clone(), "worked on the selected branch"),
        ScriptedReply::text("COMPLETE: the selected branch is verified"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    let goal = start_goal(&engine, "check the selected branch", &fixture.cwd()).await;
    let waiting = wait_for_queue(&engine, |queue| goal_phase(queue) == "awaitingAnswer").await;
    assert_eq!(waiting["goalActivity"]["generation"], goal["generation"]);
    assert!(waiting["activeMessageId"].is_null(), "{waiting}");
    assert_eq!(waiting["pending"], json!([]), "{waiting}");
    assert_eq!(provider.requests().len(), 2);

    let snapshot = common::transcript_snapshot(&engine, CHAT).await;
    let card_id = snapshot["reset"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["parts"].as_array().unwrap())
        .find(|part| part["questions"].is_array())
        .and_then(|part| part["id"].as_str())
        .expect("the verifier is waiting on a transcript question");
    value_call(
        &engine,
        methods::SETTLE_QUESTION,
        json!({ "chatId": CHAT, "cardId": card_id, "choices": ["main"] }),
    )
    .await
    .unwrap();
    common::wait_for_requests(&provider, 3).await;
    let working = queue_snapshot(&engine, CHAT).await;
    assert_eq!(goal_phase(&working), "working", "{working}");
    assert_eq!(working["goalActivity"]["generation"], goal["generation"]);
    answer.notify_one();
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    assert_eq!(provider.requests().len(), 4);
}

#[tokio::test]
async fn a_paused_queue_refuses_goal_start_without_changing_parked_work() {
    let fixture = common::Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        },
        ScriptedReply::text("queued user work ran"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;

    common::run_prompt(&engine, CHAT, &fixture.cwd(), "first ordinary turn").await;
    common::wait_for_requests(&provider, 1).await;
    common::run_prompt(&engine, CHAT, &fixture.cwd(), "park this user work").await;
    interrupt_queue(&engine).await;
    tokio::time::timeout(Duration::from_secs(5), observed.notified())
        .await
        .expect("the ordinary Turn was not cancelled");
    finish.notify_one();
    let parked = wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;
    assert_eq!(parked["paused"], true, "{parked}");
    assert_eq!(
        parked["pending"][0]["request"]["prompt"],
        "park this user work"
    );

    let error = value_call(
        &engine,
        methods::CREATE_GOAL,
        start_params("finish it", &fixture.cwd()),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Some(RpcErrorCode::QueuePaused));
    assert!(watched_goal(&engine, CHAT).await.is_null());
    assert_eq!(queue_snapshot(&engine, CHAT).await, parked);
    assert_eq!(provider.requests().len(), 1);

    continue_queue(&engine).await;
    common::wait_for_transcript_text(&mut transcript, "queued user work ran").await;
    assert!(watched_goal(&engine, CHAT).await.is_null());
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn a_blocked_goal_ignores_ordinary_work_and_resume_refuses_a_paused_queue() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("first attempt"),
        ScriptedReply::text("BLOCKED: waiting for access"),
        ScriptedReply::text("ordinary follow-up answered"),
        ScriptedReply::text("resumed after receiving access"),
        ScriptedReply::text("COMPLETE: access restored and verified"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    start_goal(&engine, "renew access", &fixture.cwd()).await;
    common::wait_for_transcript_text(&mut transcript, "Goal blocked").await;
    let blocked = watched_goal(&engine, CHAT).await;
    assert_eq!(blocked["status"], "blocked");

    common::run_prompt(&engine, CHAT, &fixture.cwd(), "ordinary follow-up").await;
    common::wait_for_transcript_text(&mut transcript, "ordinary follow-up answered").await;
    wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;
    assert_eq!(watched_goal(&engine, CHAT).await, blocked);
    interrupt_queue(&engine).await;
    let parked = queue_snapshot(&engine, CHAT).await;
    assert_eq!(parked["paused"], true, "{parked}");
    let error = set_goal_paused(&engine, false).await.unwrap_err();
    assert_eq!(error.code(), Some(RpcErrorCode::QueuePaused));
    assert_eq!(watched_goal(&engine, CHAT).await, blocked);
    assert_eq!(queue_snapshot(&engine, CHAT).await, parked);
    assert_eq!(provider.requests().len(), 3);

    continue_queue(&engine).await;
    let resumed = set_goal_paused(&engine, false).await.unwrap();
    assert_ne!(resumed["generation"], blocked["generation"]);
    assert_eq!(resumed["status"], "active");
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    assert_eq!(provider.requests().len(), 5);
}

#[tokio::test]
async fn goal_start_and_resume_leave_durable_state_unchanged_when_queue_write_fails() {
    let fixture = common::Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("seeded chat configuration"),
        ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        },
        ScriptedReply::text("resumed goal work"),
        ScriptedReply::text("COMPLETE: verified after recovery"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    common::run_prompt(&engine, CHAT, &fixture.cwd(), "seed config").await;
    common::wait_for_transcript_text(&mut transcript, "seeded chat configuration").await;
    wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;

    let queue_path = fixture
        .data_dir
        .path()
        .join("queues")
        .join(format!("{CHAT}.json"));
    let original_path = queue_path.with_extension("saved");
    std::fs::rename(&queue_path, &original_path).unwrap();
    std::fs::create_dir(&queue_path).unwrap();
    let error = value_call(
        &engine,
        methods::CREATE_GOAL,
        start_params("finish it", &fixture.cwd()),
    )
    .await
    .unwrap_err();
    assert!(!matches!(error, RpcError::BadParams(_)), "{error}");
    assert!(watched_goal(&engine, CHAT).await.is_null());
    assert_eq!(queue_snapshot(&engine, CHAT).await["pending"], json!([]));
    std::fs::remove_dir(&queue_path).unwrap();
    std::fs::rename(&original_path, &queue_path).unwrap();

    start_goal(&engine, "finish it", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 2).await;
    let saved = set_goal_paused(&engine, true).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), observed.notified())
        .await
        .expect("the opening Goal Turn was not cancelled");
    finish.notify_one();
    continue_queue(&engine).await;
    wait_for_queue(&engine, |queue| {
        goal_phase(queue) == "paused" && queue["activeMessageId"].is_null()
    })
    .await;
    std::fs::rename(&queue_path, &original_path).unwrap();
    std::fs::create_dir(&queue_path).unwrap();
    assert!(set_goal_paused(&engine, false).await.is_err());
    assert_eq!(watched_goal(&engine, CHAT).await, saved);
    assert_eq!(queue_snapshot(&engine, CHAT).await["pending"], json!([]));
    assert_eq!(provider.requests().len(), 2);
    std::fs::remove_dir(&queue_path).unwrap();
    std::fs::rename(&original_path, &queue_path).unwrap();
    drop(engine);

    let engine = fixture.engine(&provider);
    assert_eq!(watched_goal(&engine, CHAT).await, saved);
    assert_eq!(queue_snapshot(&engine, CHAT).await["pending"], json!([]));
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    assert_eq!(
        set_goal_paused(&engine, false).await.unwrap()["status"],
        "active"
    );
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    assert_eq!(provider.requests().len(), 4);
}

#[tokio::test]
async fn clearing_a_goal_discards_late_verdicts() {
    for verdict in [
        "COMPLETE: old evidence proves it",
        "CONTINUE: old work should continue",
        "BLOCKED: old round is blocked",
    ] {
        let fixture = common::Fixture::new();
        let check = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("first Turn done"),
            ScriptedReply::text(
                "CONTINUE: more verification\nNAME: Old title\nSTEPS:\n- [x] old step",
            ),
            ScriptedReply::text("second Turn done"),
            ScriptedReply::text("not a valid verdict"),
            ScriptedReply::text("third Turn done"),
            ScriptedReply::gated(
                check.clone(),
                format!("{verdict}\nNAME: Late name\nSTEPS:\n- [x] late step"),
            ),
            ScriptedReply::text("ordinary barrier Turn done"),
        ]);
        let engine = fixture.engine(&provider);
        common::setup_chat(&engine, CHAT).await;
        let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
        start_goal(&engine, "old objective", &fixture.cwd()).await;
        common::wait_for_requests(&provider, 6).await;
        let checking = queue_snapshot(&engine, CHAT).await;
        assert_eq!(goal_phase(&checking), "checking", "{verdict}: {checking}");
        let old = watched_goal(&engine, CHAT).await;
        assert_eq!(old["name"], "Old title", "{verdict}: {old}");
        assert_eq!(old["steps"][0]["text"], "old step", "{verdict}: {old}");

        value_call(
            &engine,
            methods::CLEAR_GOAL,
            json!({ "chatId": CHAT, "expectedGeneration": old["generation"] }),
        )
        .await
        .unwrap();
        assert!(watched_goal(&engine, CHAT).await.is_null(), "{verdict}");

        // The next ordinary Turn is a barrier because the queue driver
        // lets its predecessor's verifier exit before admitting new work.
        check.notify_one();
        common::run_prompt(&engine, CHAT, &fixture.cwd(), "ordinary barrier").await;
        common::wait_for_transcript_text(&mut transcript, "ordinary barrier Turn done").await;
        wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;
        assert!(watched_goal(&engine, CHAT).await.is_null(), "{verdict}");
        assert_eq!(
            queue_snapshot(&engine, CHAT).await["pending"],
            json!([]),
            "{verdict}"
        );
        assert_eq!(provider.requests().len(), 7, "{verdict}");
        let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
        assert!(doc.contains("third Turn done"), "{verdict}: {doc}");
        assert!(
            !doc.contains("Goal achieved") && !doc.contains("Goal blocked"),
            "{verdict}: {doc}"
        );
    }
}

#[tokio::test]
async fn a_stopped_goals_late_verdict_cannot_touch_a_different_new_goal() {
    for verdict in [
        "COMPLETE: stale evidence must not clear the new goal",
        "CONTINUE: stale work must not join the new goal",
        "BLOCKED: stale state must not block the new goal",
    ] {
        let fixture = common::Fixture::new();
        let old_check = Arc::new(Notify::new());
        let new_work = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("old Turn done"),
            ScriptedReply::gated(
                old_check.clone(),
                format!("{verdict}\nNAME: Stale old name\nSTEPS:\n- [x] stale old step"),
            ),
            ScriptedReply::gated(new_work.clone(), "new Turn done"),
            ScriptedReply::text("BLOCKED: the new goal's own verdict"),
        ]);
        let engine = fixture.engine(&provider);
        common::setup_chat(&engine, CHAT).await;
        let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
        let old = start_goal(&engine, "old objective", &fixture.cwd()).await;
        common::wait_for_requests(&provider, 2).await;
        assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "checking");
        value_call(
            &engine,
            methods::CLEAR_GOAL,
            json!({ "chatId": CHAT, "expectedGeneration": old["generation"] }),
        )
        .await
        .unwrap();
        let cleared = wait_for_queue(&engine, |queue| {
            goal_phase(queue).is_null() && queue["activeMessageId"].is_null()
        })
        .await;
        assert_eq!(cleared["pending"], json!([]), "{verdict}: {cleared}");
        if cleared["paused"] == true {
            continue_queue(&engine).await;
        }

        let mut params = start_params("different new objective", &fixture.cwd());
        params["messageId"] = json!("new-goal-run");
        let new = value_call(&engine, methods::CREATE_GOAL, params)
            .await
            .unwrap();
        assert_ne!(new["generation"], old["generation"]);
        common::wait_for_requests(&provider, 3).await;
        let working = queue_snapshot(&engine, CHAT).await;
        assert_eq!(working["activeMessageId"], "new-goal-run");
        assert_eq!(working["pending"], json!([]), "{verdict}: {working}");

        // Release the old transport only after the replacement generation
        // owns the chat. The new Goal's own BLOCKED verdict is the barrier.
        old_check.notify_one();
        new_work.notify_one();
        common::wait_for_transcript_text(&mut transcript, "Goal blocked").await;
        let current = watched_goal(&engine, CHAT).await;
        assert_eq!(current["text"], "different new objective", "{verdict}");
        assert_eq!(current["generation"], new["generation"], "{verdict}");
        assert_eq!(current["status"], "blocked", "{verdict}: {current}");
        assert_eq!(
            current["lastReason"], "the new goal's own verdict",
            "{verdict}: {current}"
        );
        assert!(current["name"].is_null(), "{verdict}: {current}");
        assert_eq!(
            queue_snapshot(&engine, CHAT).await["pending"],
            json!([]),
            "{verdict}"
        );
        assert_eq!(provider.requests().len(), 4, "{verdict}");
        let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
        assert!(!doc.contains("Stale old name"), "{verdict}: {doc}");
        assert!(
            !doc.contains("stale work must not join"),
            "{verdict}: {doc}"
        );
    }
}

#[tokio::test]
async fn goal_pause_and_clear_remain_stopping_until_the_interrupted_turn_settles() {
    for clear in [false, true] {
        let fixture = common::Fixture::new();
        let observed = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        }]);
        let engine = fixture.engine(&provider);
        common::setup_chat(&engine, CHAT).await;
        let initial = start_goal(&engine, "stop this goal", &fixture.cwd()).await;
        common::wait_for_requests(&provider, 1).await;
        let active = queue_snapshot(&engine, CHAT).await;
        assert_eq!(goal_phase(&active), "working");

        let stopped = if clear {
            let reply = value_call(&engine, methods::CLEAR_GOAL, json!({ "chatId": CHAT }))
                .await
                .unwrap();
            assert_eq!(reply, json!({ "cleared": true }));
            Value::Null
        } else {
            set_goal_paused(&engine, true).await.unwrap()
        };
        tokio::time::timeout(Duration::from_secs(5), observed.notified())
            .await
            .expect("the Goal's Turn was not cancelled");
        if !clear {
            assert_eq!(stopped["status"], "paused", "{stopped}");
            assert_ne!(stopped["generation"], initial["generation"]);
        }
        let stopping = queue_snapshot(&engine, CHAT).await;
        assert_eq!(goal_phase(&stopping), "stopping", "{stopping}");
        assert_eq!(stopping["activeMessageId"], active["activeMessageId"]);

        // If the ordinary queue is allowed to continue, cleanup still
        // blocks a new goal generation from reusing this Turn.
        continue_queue(&engine).await;
        assert!(set_goal_paused(&engine, false).await.is_err());
        assert_eq!(watched_goal(&engine, CHAT).await, stopped);
        assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "stopping");
        finish.notify_one();
        let phase_after_settle = if clear { Value::Null } else { json!("paused") };
        let settled = wait_for_queue(&engine, |queue| {
            goal_phase(queue) == &phase_after_settle && queue["activeMessageId"].is_null()
        })
        .await;
        assert_eq!(settled["pending"], json!([]));
        assert_eq!(watched_goal(&engine, CHAT).await, stopped);
        assert_eq!(provider.requests().len(), 1);
        let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
        assert!(
            doc.contains("stop this goal") && doc.contains("aborted"),
            "{doc}"
        );
    }
}

#[tokio::test]
async fn pausing_a_gated_verifier_blocks_resume_until_cleanup_and_drops_its_late_verdict() {
    let fixture = common::Fixture::new();
    let late = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("opening Turn done"),
        ScriptedReply::gated(
            late.clone(),
            "CONTINUE: stale next step\nNAME: Stale name\nSTEPS:\n- [x] stale step",
        ),
        ScriptedReply::text("ordinary barrier done"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    start_goal(&engine, "pause during verification", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 2).await;
    assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "checking");

    let paused = set_goal_paused(&engine, true).await.unwrap();
    assert_eq!(paused["status"], "paused");
    let stopping = queue_snapshot(&engine, CHAT).await;
    assert_eq!(goal_phase(&stopping), "stopping", "{stopping}");
    let error = set_goal_paused(&engine, false).await.unwrap_err();
    assert!(error.to_string().contains("previous goal round"), "{error}");
    assert_eq!(watched_goal(&engine, CHAT).await, paused);

    let settled = wait_for_queue(&engine, |queue| {
        goal_phase(queue) == "paused" && queue["activeMessageId"].is_null()
    })
    .await;
    assert_eq!(settled["pending"], json!([]));
    assert_eq!(provider.requests().len(), 2);
    if settled["paused"] == true {
        continue_queue(&engine).await;
    }

    // The cancelled transport may still deliver its buffered verdict. An
    // ordinary Turn is the barrier proving that it cannot apply or enqueue.
    late.notify_one();
    common::run_prompt(&engine, CHAT, &fixture.cwd(), "ordinary barrier").await;
    common::wait_for_transcript_text(&mut transcript, "ordinary barrier done").await;
    let queue = wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;
    assert_eq!(queue["pending"], json!([]));
    assert_eq!(goal_phase(&queue), "paused");
    assert_eq!(watched_goal(&engine, CHAT).await, paused);
    assert_eq!(provider.requests().len(), 3);
    let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
    assert!(!doc.contains("Stale name"), "{doc}");
    assert!(!doc.contains("stale next step"), "{doc}");
}

#[tokio::test]
async fn deleting_a_queued_goal_continuation_stops_that_generation() {
    let fixture = common::Fixture::new();
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let ordinary = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::Cancelling {
            observed: observed.clone(),
            finish: finish.clone(),
        },
        ScriptedReply::gated(ordinary.clone(), "ordinary turn finished"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    start_goal(&engine, "goal for later", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 1).await;
    let saved = set_goal_paused(&engine, true).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), observed.notified())
        .await
        .expect("the opening Goal Turn was not cancelled");
    finish.notify_one();
    continue_queue(&engine).await;
    wait_for_queue(&engine, |queue| {
        goal_phase(queue) == "paused" && queue["activeMessageId"].is_null()
    })
    .await;

    common::run_prompt(&engine, CHAT, &fixture.cwd(), "ordinary turn").await;
    common::wait_for_requests(&provider, 2).await;
    let resumed = set_goal_paused(&engine, false).await.unwrap();
    assert_ne!(resumed["generation"], saved["generation"]);
    let queue = queue_snapshot(&engine, CHAT).await;
    assert_eq!(goal_phase(&queue), "queued", "{queue}");
    assert_eq!(queue["pending"][0]["goalContinuation"], true);
    value_call(
        &engine,
        methods::DELETE_QUEUED_MESSAGE,
        json!({ "chatId": CHAT, "messageId": queue["pending"][0]["messageId"] }),
    )
    .await
    .unwrap();
    assert_eq!(watched_goal(&engine, CHAT).await["status"], "paused");
    assert_eq!(queue_snapshot(&engine, CHAT).await["pending"], json!([]));
    ordinary.notify_one();
    common::wait_for_transcript_text(&mut transcript, "ordinary turn finished").await;
    wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn goal_generation_after_pause_does_not_readmit_a_stale_turn_on_restart() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    let old = start_goal(&engine, "old objective", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 1).await;
    let paused = set_goal_paused(&engine, true).await.unwrap();
    assert_ne!(paused["generation"], old["generation"]);
    assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "stopping");
    drop(engine);

    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("resumed work completed"),
        ScriptedReply::text("COMPLETE: the objective is verified"),
    ]);
    let engine = fixture.engine(&provider);
    assert_eq!(watched_goal(&engine, CHAT).await, paused);
    let queue = queue_snapshot(&engine, CHAT).await;
    assert!(queue["activeMessageId"].is_null(), "{queue}");
    assert_eq!(queue["pending"], json!([]), "{queue}");
    assert!(provider.requests().is_empty());
    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    if queue["paused"] == true {
        continue_queue(&engine).await;
    }
    assert_eq!(
        set_goal_paused(&engine, false).await.unwrap()["status"],
        "active"
    );
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        common::summarize(&requests[0].messages)
            .last()
            .unwrap()
            .contains("old objective")
    );
}

#[tokio::test]
async fn the_loop_runs_until_the_verifier_is_satisfied() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("wrote the feature"),
        ScriptedReply::text("CONTINUE: the tests are still missing"),
        ScriptedReply::text("added the tests"),
        ScriptedReply::text("COMPLETE: cargo test passes"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    let goal = start_goal(&engine, "ship the login page", &fixture.cwd()).await;
    assert_eq!(goal["status"], "active");
    assert_eq!(goal["iteration"], 0);

    // The Turn settles, the verifier says CONTINUE, the continuation runs,
    // the verifier says COMPLETE: the loop ends with a Notice and the row
    // cleared.
    let end_notice = loop {
        let frame = common::next_frame(&mut transcript).await;
        if frame.to_string().contains("Goal achieved ·") {
            break frame.to_string();
        }
    };
    // The end row is the one-line status: rounds, wall time, and the
    // goal's gross tokens — never the verifier's evidence paragraph.
    assert!(end_notice.contains("1 round"), "rounds: {end_notice}");
    assert!(end_notice.contains("tokens"), "tokens: {end_notice}");
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    common::wait_for_requests(&provider, 4).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    // The verifier rides the chat's transport with no tools and the
    // evidence protocol.
    let verifier = &requests[1];
    assert!(
        verifier
            .system_prompt
            .as_deref()
            .is_some_and(|prompt| prompt.contains("goal verifier")),
        "unexpected verifier system prompt: {:?}",
        verifier.system_prompt
    );
    assert_eq!(verifier.tools, 0);
    let verifier_prompt = common::summarize(&requests[1].messages);
    assert!(
        verifier_prompt
            .iter()
            .any(|line| line.contains("ship the login page")),
        "verifier prompt lacks the goal: {verifier_prompt:?}"
    );
    // The continuation carries the verdict's reason into the next Turn.
    let continuation_prompt = common::summarize(&requests[2].messages);
    assert!(
        continuation_prompt
            .iter()
            .any(|line| line.contains("the tests are still missing")),
        "continuation prompt lacks the reason: {continuation_prompt:?}"
    );
    // The opening Turn already stated the objective. The continuation can
    // point back to it, and its round rides the transcript entry as data.
    let last_user = continuation_prompt
        .iter()
        .rev()
        .find(|line| line.starts_with("user:"))
        .expect("the continuation is a user message");
    assert!(!last_user.contains("ship the login page"), "{last_user}");
    assert!(!last_user.contains("Goal loop"), "{last_user}");
    let doc = common::transcript_snapshot(&engine, "chat-1")
        .await
        .to_string();
    assert!(
        doc.contains(r#""kind":"goalRound""#)
            && doc.contains(r#""round":{"kind":"continue","n":1}"#),
        "the continuation entry carries its round as data: {doc}"
    );
    assert!(
        doc.contains(r#""goal":"achieved""#),
        "the end notice carries its transition as data: {doc}"
    );

    assert_eq!(
        watched_goal(&engine, "chat-1").await,
        serde_json::Value::Null
    );
}

#[tokio::test]
async fn the_verifier_names_the_goal_and_maintains_its_steps() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("reproduced the 401"),
        ScriptedReply::text(
            "CONTINUE: the rotated token still 401s\n\
             NAME: Fix login tokens\n\
             STEPS:\n\
             - [x] reproduce the 401\n\
             - [ ] rotate the token",
        ),
        ScriptedReply::text("rotated the token; the API still rejects it"),
        ScriptedReply::text(
            "BLOCKED: no access to the token service\n\
             NAME: Fix login tokens\n\
             STEPS:\n\
             - [x] reproduce the 401\n\
             - [x] rotate the token\n\
             - [ ] get access to the token service",
        ),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    start_goal(&engine, "make login stop 401ing", &fixture.cwd()).await;

    // The first pass names the goal and opens the plan; the second flips a
    // step and parks the loop BLOCKED — the row stays, carrying the card
    // state the UI renders.
    common::wait_for_transcript_text(&mut transcript, "Goal blocked").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    common::wait_for_requests(&provider, 4).await;

    let goal = watched_goal(&engine, "chat-1").await;
    assert_eq!(goal["status"], "blocked");
    assert_eq!(goal["name"], "Fix login tokens");
    assert_eq!(
        goal["steps"],
        serde_json::json!([
            { "text": "reproduce the 401", "done": true },
            { "text": "rotate the token", "done": true },
            { "text": "get access to the token service", "done": false },
        ])
    );

    // The second pass read its own card state back, so the plan carries
    // forward instead of being reinvented.
    let requests = provider.requests();
    let second_check = common::summarize(&requests[3].messages);
    assert!(
        second_check
            .iter()
            .any(|line| line.contains("NAME: Fix login tokens")
                && line.contains("- [x] reproduce the 401")
                && line.contains("- [ ] rotate the token")),
        "the verifier prompt lacks the current card state: {second_check:?}"
    );
}

#[tokio::test]
async fn three_empty_turns_pause_the_loop() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("nothing yet"),
        ScriptedReply::text("CONTINUE: nothing happened"),
        ScriptedReply::text("still nothing"),
        ScriptedReply::text("CONTINUE: nothing happened"),
        ScriptedReply::text("and again"),
        ScriptedReply::text("CONTINUE: nothing happened"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    start_goal(&engine, "do something real", &fixture.cwd()).await;

    // Text-only Turns never call a tool and never touch the (non-Git)
    // workspace: the no-progress counter trips at three.
    common::wait_for_transcript_text(&mut transcript, "no progress").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    common::wait_for_requests(&provider, 6).await;
    assert_eq!(provider.requests().len(), 6);
    assert_eq!(watched_goal(&engine, "chat-1").await["status"], "paused");
}

#[tokio::test]
async fn a_paused_queue_pauses_the_goal_and_refuses_resume() {
    let fixture = common::Fixture::new();
    let gate = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("seeded the config"),
        ScriptedReply::text("did some work"),
        ScriptedReply::gated(gate.clone(), "CONTINUE: more to do"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    // One plain Turn so the chat captures its model settings; no goal yet,
    // so no verifier follows it.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "seed").await;
    common::wait_for_transcript_text(&mut transcript, "seeded the config").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    start_goal(&engine, "finish the migration", &fixture.cwd()).await;
    common::wait_for_transcript_text(&mut transcript, "did some work").await;
    // The verifier is now in flight, blocked on the gate. Stop pauses the
    // queue and cannot reach the check (its token is not the Turn's).
    common::wait_for_requests(&provider, 3).await;
    engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({ "chatId": "chat-1", "command": { "kind": "interrupt" } }),
        )
        .await
        .unwrap();
    gate.notify_one();

    // The queue's pause wins even though the verifier says to continue.
    common::wait_for_transcript_text(&mut transcript, "The message queue is paused").await;
    let goal = watched_goal(&engine, "chat-1").await;
    assert_eq!(goal["status"], "paused");
    let snapshot = queue_snapshot(&engine, "chat-1").await;
    assert_eq!(snapshot["paused"], true);
    assert_eq!(snapshot["pending"], json!([]));
    let error = set_goal_paused(&engine, false).await.unwrap_err();
    assert_eq!(error.code(), Some(RpcErrorCode::QueuePaused));
    assert_eq!(watched_goal(&engine, "chat-1").await, goal);
    assert_eq!(queue_snapshot(&engine, "chat-1").await, snapshot);
    // The continuation never ran: seed Turn, work Turn, one verifier pass.
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn a_failing_verifier_keeps_the_loop_until_three_strikes() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("work one"),
        ScriptedReply::text("I cannot decide"), // not a verdict
        ScriptedReply::text("work two"),
        ScriptedReply::text("COMPLETE"), // no evidence: not a verdict
        ScriptedReply::text("work three"),
        ScriptedReply::text("huh?"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    start_goal(&engine, "keep at it", &fixture.cwd()).await;

    // Each failed check queues the next step instead of stalling active;
    // the third consecutive failure pauses the loop.
    common::wait_for_transcript_text(&mut transcript, "the verifier failed 3 times").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    common::wait_for_requests(&provider, 6).await;
    assert_eq!(provider.requests().len(), 6);
    let goal = watched_goal(&engine, "chat-1").await;
    assert_eq!(goal["status"], "paused");
    assert_eq!(goal["evalFailures"], 3);
}

/// Save the goal-verifier settings through the typed RPC (the General
/// page's model picker).
async fn save_goal_settings(
    engine: &holt_engine::LocalEngine,
    model_id: Option<&str>,
) -> serde_json::Value {
    let RpcReply::Value(value) = engine
        .handle(
            methods::SAVE_GOAL_SETTINGS,
            serde_json::json!({ "modelId": model_id }),
        )
        .await
        .unwrap()
    else {
        panic!("SaveGoalSettings did not return a value");
    };
    value
}

#[tokio::test]
async fn the_verifier_rides_the_configured_model_at_minimal_reasoning() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("seeded"),
        ScriptedReply::text("did the work"),
        ScriptedReply::text("COMPLETE: the tests pass"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    // A separate judge on the same provider (a different model) — the
    // General page's Goal verifier picker.
    let state = save_goal_settings(&engine, Some("openai/gpt-5.4-mini")).await;
    assert_eq!(state["settings"]["modelId"], "openai/gpt-5.4-mini");
    assert_eq!(state["warning"], serde_json::Value::Null);

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "seed").await;
    common::wait_for_transcript_text(&mut transcript, "seeded").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    start_goal(&engine, "ship it", &fixture.cwd()).await;
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    common::wait_for_requests(&provider, 3).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    // The chat's Turns keep their own model; only the verification pass
    // rides the configured judge — at the pinned lowest reasoning level.
    assert_eq!(requests[0].model, "gpt-5.4");
    assert_eq!(requests[1].model, "gpt-5.4");
    let verifier = &requests[2];
    assert_eq!(verifier.model, "gpt-5.4-mini");
    assert_eq!(verifier.reasoning.as_deref(), Some("Minimal"));
    assert_eq!(verifier.tools, 0);

    // Clearing the picker restores the zero-config default.
    let state = save_goal_settings(&engine, None).await;
    assert_eq!(state["settings"]["modelId"], serde_json::Value::Null);
}

#[tokio::test]
async fn a_verifier_without_credentials_falls_back_to_the_chats_model() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("seeded"),
        ScriptedReply::text("did the work"),
        ScriptedReply::text("COMPLETE: done"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    // anthropic resolves in the catalog but has no saved key: the loop
    // never stalls on settings drift — the verifier falls back — and the
    // read-side view carries the warning the General page shows.
    let state = save_goal_settings(&engine, Some("anthropic/claude-haiku-4-5")).await;
    assert!(state["warning"].as_str().unwrap().contains("anthropic"));

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "seed").await;
    common::wait_for_transcript_text(&mut transcript, "seeded").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    start_goal(&engine, "ship it", &fixture.cwd()).await;
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    common::wait_for_requests(&provider, 3).await;

    let requests = provider.requests();
    // Every request rode the chat's own model.
    assert!(requests.iter().all(|request| request.model == "gpt-5.4"));
}

#[tokio::test]
async fn save_goal_settings_rejects_models_it_cannot_serve() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;

    let bare = engine
        .handle(
            methods::SAVE_GOAL_SETTINGS,
            serde_json::json!({ "modelId": "gpt-5.4" }),
        )
        .await;
    assert!(bare.is_err());
    let unknown = engine
        .handle(
            methods::SAVE_GOAL_SETTINGS,
            serde_json::json!({ "modelId": "acme/nobody" }),
        )
        .await;
    assert!(unknown.is_err());
    // Whitespace trims to the default, not an error.
    let state = save_goal_settings(&engine, Some("   ")).await;
    assert_eq!(state["settings"]["modelId"], serde_json::Value::Null);
}

#[tokio::test]
async fn create_goal_rejects_empty_or_long_text_and_incompatible_modes() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;

    for text in ["   ".to_string(), "文".repeat(4_001)] {
        let error = value_call(
            &engine,
            methods::CREATE_GOAL,
            start_params(&text, &fixture.cwd()),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, RpcError::BadParams(_)), "{error}");
    }
    assert!(watched_goal(&engine, CHAT).await.is_null());
    assert_eq!(queue_snapshot(&engine, CHAT).await["pending"], json!([]));

    engine
        .handle(
            methods::ENTER_PLAN_MODE,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap();
    let params = json!({ "chatId": CHAT, "text": "conflicting" });
    let planning = value_call(&engine, methods::CREATE_GOAL, params.clone())
        .await
        .unwrap_err();
    assert!(planning.to_string().contains("Plan Mode"), "{planning}");
    assert!(set_goal_paused(&engine, true).await.is_err());

    value_call(&engine, methods::EXIT_PLAN_MODE, json!({ "chatId": CHAT }))
        .await
        .unwrap();
    value_call(
        &engine,
        methods::ENTER_PROVIDER_MODE,
        json!({ "chatId": CHAT }),
    )
    .await
    .unwrap();
    let provider_mode = value_call(&engine, methods::CREATE_GOAL, params)
        .await
        .unwrap_err();
    assert!(
        provider_mode.to_string().contains("Provider Mode"),
        "{provider_mode}"
    );
    value_call(
        &engine,
        methods::EXIT_PROVIDER_MODE,
        json!({ "chatId": CHAT }),
    )
    .await
    .unwrap();

    let at_cap = "文".repeat(4_000);
    assert_eq!(
        start_goal(&engine, &format!("  {at_cap}  "), &fixture.cwd()).await["text"],
        at_cap
    );
    for method in [methods::ENTER_PLAN_MODE, methods::ENTER_PROVIDER_MODE] {
        let error = value_call(&engine, method, json!({ "chatId": CHAT }))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("goal"), "{method}: {error}");
    }
}

#[tokio::test]
async fn a_routine_run_rejects_creating_a_goal() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    value_call(
        &engine,
        methods::MUTATE,
        json!({
            "op": "createSpace",
            "spaceId": "routine-space",
            "deviceId": engine.engine_info().device_id,
            "path": fixture.cwd(),
        }),
    )
    .await
    .unwrap();
    let routine = value_call(
        &engine,
        methods::CREATE_ROUTINE,
        json!({
            "name": "Daily digest",
            "spaceId": "routine-space",
            "prompt": "routine work",
            "cron": "0 9 * * *",
            "timeZone": "UTC",
            "config": { "provider": "openai", "model": "openai/gpt-5.4" },
        }),
    )
    .await
    .unwrap();
    let run = value_call(
        &engine,
        methods::RUN_ROUTINE_NOW,
        json!({ "routineId": routine["id"] }),
    )
    .await
    .unwrap();
    let chat_id = run["chatId"].as_str().unwrap();
    let error = value_call(
        &engine,
        methods::CREATE_GOAL,
        json!({ "chatId": chat_id, "text": "work" }),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("routine"), "{error}");
    assert!(watched_goal(&engine, chat_id).await.is_null());
}

/// A verifier pass that never answers is bounded by the wall-clock cap:
/// the timeout counts as one evaluation failure (the reason lands on the
/// row), the loop keeps moving with a Retry round, and the following pass
/// can still finish the goal. Paused time makes the 120s cap fire at once.
#[tokio::test(start_paused = true)]
async fn a_hanging_verifier_times_out_and_keeps_the_loop_moving() {
    let fixture = common::Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("did the work"),
        ScriptedReply::Silent, // the verifier never answers
        // The retry round's Turn is held on the gate so the row's mid-loop
        // state is stable to read.
        ScriptedReply::gated(gate.clone(), "tried again"),
        ScriptedReply::text("COMPLETE: the tests pass"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    start_goal(&engine, "ship it", &fixture.cwd()).await;

    // The pass times out, the failure lands on the row, and the Retry
    // round starts (request 3 is its Turn, held on the gate).
    common::wait_for_requests(&provider, 3).await;
    let goal = watched_goal(&engine, "chat-1").await;
    assert_eq!(goal["status"], "active", "{goal}");
    assert_eq!(goal["evalFailures"], 1, "{goal}");
    assert!(
        goal["lastReason"]
            .as_str()
            .is_some_and(|reason| reason.contains("did not answer")),
        "{goal}"
    );

    // The retry round settles, the next pass completes, the loop ends.
    gate.notify_one();
    common::wait_for_transcript_text(&mut transcript, "Goal achieved").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    common::wait_for_requests(&provider, 4).await;
    assert_eq!(
        watched_goal(&engine, "chat-1").await,
        serde_json::Value::Null
    );
}

/// A legacy paused goal without captured settings returns a retryable
/// failure and preserves the goal exactly.
#[tokio::test]
async fn a_resume_without_model_settings_preserves_the_goal() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    drop(engine);
    let path = fixture.data_dir.path().join("chats.json");
    let mut rows: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    rows[0]["goal"] = json!({
        "text": "ship it", "status": "paused", "iteration": 0,
        "noProgress": 0, "evalFailures": 0,
        "startedAt": "2026-10-10T00:00:00Z"
    });
    std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();

    let engine = fixture.engine(&provider);
    let paused = watched_goal(&engine, CHAT).await;
    assert_eq!(paused["status"], "paused");
    assert!(paused["generation"].is_string(), "{paused}");
    let error = set_goal_paused(&engine, false).await.unwrap_err();
    assert!(error.to_string().contains("settings"), "{error}");
    assert_eq!(watched_goal(&engine, CHAT).await, paused);
    let snapshot = queue_snapshot(&engine, "chat-1").await;
    assert!(snapshot["pending"].as_array().unwrap().is_empty());
    // Nothing ever reached the model.
    assert_eq!(provider.requests().len(), 0);
}

/// Continuations point back at the first visible Run that stated the
/// objective, until a compaction may have folded it away.
#[tokio::test]
async fn later_continuations_point_back_at_the_stated_objective() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("wrote the feature"),
        ScriptedReply::text("CONTINUE: the tests are still missing"),
        ScriptedReply::text("added the tests"),
        ScriptedReply::text("CONTINUE: the docs are still missing"),
        ScriptedReply::text("wrote the docs"),
        ScriptedReply::text("COMPLETE: docs and tests landed"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    start_goal(&engine, "ship the login page", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 6).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let requests = provider.requests();
    let last_user = |ix: usize| {
        common::summarize(&requests[ix].messages)
            .into_iter()
            .rev()
            .find(|line| line.starts_with("user:"))
            .unwrap()
    };
    let first = last_user(0);
    let continuation = last_user(2);
    let second = last_user(4);
    assert!(first.contains("ship the login page"), "{first}");
    assert!(first.contains(holt_proto::GOAL_BLOCK_HEADER), "{first}");
    assert!(
        !continuation.contains("ship the login page"),
        "{continuation}"
    );
    assert!(
        continuation.contains("the tests are still missing"),
        "{continuation}"
    );
    assert!(
        !second.contains("ship the login page"),
        "the second continuation repeats the objective: {second}"
    );
    assert!(second.contains("the docs are still missing"), "{second}");
}

/// A verifier belongs to the process that started it. Restarting while it
/// is gated leaves no durable work to resume and no late report to replay.
#[tokio::test]
async fn restarting_during_a_verifier_does_not_revive_its_verdict_or_continuation() {
    let fixture = common::Fixture::new();
    let late = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("old Turn done"),
        ScriptedReply::gated(
            late.clone(),
            "CONTINUE: stale continuation\nNAME: Stale restart name\nSTEPS:\n- [x] stale restart step",
        ),
        ScriptedReply::text("post-restart barrier done"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, CHAT).await;
    start_goal(&engine, "survive restart without replay", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 2).await;
    assert_eq!(goal_phase(&queue_snapshot(&engine, CHAT).await), "checking");
    drop(engine);

    let engine = fixture.engine(&provider);
    let paused = watched_goal(&engine, CHAT).await;
    assert_eq!(paused["status"], "paused", "{paused}");
    assert_eq!(paused["text"], "survive restart without replay");
    assert!(paused["name"].is_null(), "{paused}");
    let restored = queue_snapshot(&engine, CHAT).await;
    assert!(restored["activeMessageId"].is_null(), "{restored}");
    assert_eq!(restored["pending"], json!([]), "{restored}");
    assert_eq!(goal_phase(&restored), "paused");
    assert_eq!(provider.requests().len(), 2);
    if restored["paused"] == true {
        continue_queue(&engine).await;
    }

    let (mut transcript, _) = common::subscribe(&engine, CHAT).await;
    late.notify_one();
    common::run_prompt(&engine, CHAT, &fixture.cwd(), "post-restart barrier").await;
    common::wait_for_transcript_text(&mut transcript, "post-restart barrier done").await;
    let queue = wait_for_queue(&engine, |queue| queue["activeMessageId"].is_null()).await;
    assert_eq!(queue["pending"], json!([]));
    assert_eq!(goal_phase(&queue), "paused");
    assert_eq!(watched_goal(&engine, CHAT).await, paused);
    assert_eq!(provider.requests().len(), 3);
    let doc = common::transcript_snapshot(&engine, CHAT).await.to_string();
    assert!(!doc.contains("Stale restart name"), "{doc}");
    assert!(!doc.contains("stale continuation"), "{doc}");
}

/// ADR-turns-resume-from-an-intent-journal: a goal Turn a restart cut off
/// resumes at launch, the goal stays active through the restart, and the
/// resumed Turn's settle feeds the verifier like any other.
#[tokio::test]
async fn a_goal_turn_cut_off_by_a_restart_resumes_and_the_loop_carries_on() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::Silent,
        ScriptedReply::text("wrote the feature after the restart"),
        ScriptedReply::text("COMPLETE: the feature is written"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    start_goal(&engine, "ship the login page", &fixture.cwd()).await;
    common::wait_for_requests(&provider, 1).await;
    drop(engine);

    let engine = fixture.engine(&provider);
    let (mut transcript, _) = common::subscribe(&engine, "chat-1").await;
    loop {
        let frame = common::next_frame(&mut transcript).await;
        if frame.to_string().contains("Goal achieved ·") {
            break;
        }
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let original = common::summarize(&requests[0].messages);
    assert_eq!(common::summarize(&requests[1].messages), original);
    assert_eq!(original.len(), 1);
    assert!(
        original[0].starts_with("user:ship the login page"),
        "{original:?}"
    );
    assert!(
        original[0].contains(holt_proto::GOAL_BLOCK_HEADER),
        "{original:?}"
    );
    assert_eq!(
        watched_goal(&engine, "chat-1").await,
        serde_json::Value::Null
    );
}
