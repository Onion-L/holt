//! Handle-seam tests for the provider-retry watch: a Turn's provider
//! requests carry the engine retry budget (`max_retries`) and an `on_retry`
//! callback, and each scheduled retry fans out as a typed
//! `TurnRetryNotice` over `WatchTurnRetry` while the Turn is still live.
//! Live-only: no synthetic initial frame, no replay across restart.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use common::{Fixture, ScriptedProvider, ScriptedReply};
use futures::StreamExt as _;
use holt_core::agent::types::StreamFn;
use holt_rpc::{RpcReply, RpcService as _, methods};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

async fn subscribe_notices(
    engine: &holt_engine::LocalEngine,
) -> futures::stream::BoxStream<'static, Value> {
    let RpcReply::Stream(notices) = engine
        .handle(methods::WATCH_TURN_RETRY, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchTurnRetry did not return a stream");
    };
    notices
}

fn unary(reply: RpcReply) -> Value {
    match reply {
        RpcReply::Value(value) => value,
        RpcReply::Stream(_) => panic!("expected a unary reply"),
    }
}

/// The id the next notice gives its backoff — what a Retry now click
/// carries back.
async fn notice_id(notices: &mut futures::stream::BoxStream<'static, Value>) -> u64 {
    common::next_frame(notices).await["retryId"]
        .as_u64()
        .expect("the notice names its backoff")
}

async fn queue_run(engine: &holt_engine::LocalEngine, chat_id: &str, cwd: &str, prompt: &str) {
    engine
        .handle(
            methods::QUEUE_COMMAND,
            json!({
                "chatId": chat_id,
                "command": {
                    "kind": "run",
                    "messageId": "m-1",
                    "request": {
                        "prompt": prompt,
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": cwd,
                        "sandbox": "workspace-write"
                    }
                }
            }),
        )
        .await
        .unwrap();
}

/// Wrap the scripted transport so every Turn request first asserts the
/// engine's retry budget, then simulates two transient provider failures by
/// firing the `on_retry` callback the engine mounted.
fn retrying_transport(provider: &ScriptedProvider) -> (StreamFn, Arc<AtomicU32>) {
    let inner = provider.stream_fn();
    let fired = Arc::new(AtomicU32::new(0));
    let transport_fired = Arc::clone(&fired);
    let stream_fn: StreamFn = Arc::new(move |model, context, options| {
        assert_eq!(
            options.and_then(|options| options.base.base.max_retries),
            Some(10),
            "the Turn's provider requests must carry the engine retry budget"
        );
        // One transport call, two simulated transient failures: the request
        // is sent once and the retry layer re-dials it invisibly to the loop.
        if transport_fired.fetch_add(1, Ordering::SeqCst) == 0 {
            let on_retry = options
                .and_then(|options| options.base.base.on_retry.clone())
                .expect("the engine mounted an on_retry callback");
            drop(on_retry(1, 5, 250, "connection reset by peer"));
            drop(on_retry(2, 5, 500, "connection reset by peer"));
        }
        inner(model, context, options)
    });
    (stream_fn, fired)
}

#[tokio::test]
async fn a_turns_provider_retries_fan_out_as_live_notices() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("answer after retries")]);
    let (stream_fn, fired) = retrying_transport(&provider);
    let engine = holt_engine::LocalEngine::assemble(&holt_engine::EngineConfig {
        data_dir: fixture.data_dir.path().to_path_buf(),
        personal_skills_dir: Some(fixture.personal_dir.path().to_path_buf()),
        stream_fn: Some(stream_fn),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap();
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    let mut notices = subscribe_notices(&engine).await;

    // No synthetic initial notice on subscribe.
    tokio::time::timeout(std::time::Duration::from_millis(300), notices.next())
        .await
        .expect_err("WatchTurnRetry must open silent");

    queue_run(&engine, "chat-1", &fixture.cwd(), "A").await;

    let first = common::next_frame(&mut notices).await;
    assert_eq!(first["chatId"], "chat-1");
    assert_eq!(first["attempt"], 1);
    assert_eq!(first["maxRetries"], 5);
    assert_eq!(first["delayMs"], 250);
    assert_eq!(first["error"], "connection reset by peer");
    let second = common::next_frame(&mut notices).await;
    assert_eq!(second["attempt"], 2);
    // Each notice names its own backoff: the id is what a click carries
    // back, so two scheduled sleeps in one Turn never share one.
    let (first_id, second_id) = (
        first["retryId"]
            .as_u64()
            .expect("the notice names its backoff"),
        second["retryId"]
            .as_u64()
            .expect("the notice names its backoff"),
    );
    assert!(first_id < second_id, "ids ascend and are never reused");

    // The Turn still settles normally once the simulated transport stops
    // firing: the retry layer is invisible to the loop and the transcript.
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    let transcript = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(transcript.to_string().contains("answer after retries"));
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    tokio::time::timeout(std::time::Duration::from_millis(300), notices.next())
        .await
        .expect_err("no further notices after the Turn settled");
}

/// A click wakes the backoff its notice announced and no other. The case
/// that needs the id: a banner shows backoff one, the click is drawn, and
/// before it lands that sleep ends and the next failure arms backoff two —
/// a chat-scoped wake would cut short a wait the user never asked to skip.
#[tokio::test]
async fn retry_turn_now_wakes_only_the_live_backoff() {
    let fixture = Fixture::new();
    let finish = Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![ScriptedReply::Gated {
        gate: finish.clone(),
        text: "answer".into(),
    }]);
    let inner = provider.stream_fn();
    let fired = Arc::new(AtomicU32::new(0));
    let transport_fired = Arc::clone(&fired);
    let wake = Arc::new(std::sync::Mutex::new(Vec::new()));
    let transport_wake = Arc::clone(&wake);
    let stream_fn: StreamFn = Arc::new(move |model, context, options| {
        if transport_fired.fetch_add(1, Ordering::SeqCst) == 0 {
            let on_retry = options
                .and_then(|options| options.base.base.on_retry.clone())
                .expect("the engine mounted an on_retry callback");
            // Two backoffs armed back to back, as a fast second failure
            // arms the next while the first banner's click is on its way.
            for attempt in [1, 2] {
                let token = on_retry(attempt, 10, 60_000, "connection reset by peer")
                    .expect("the engine armed this backoff");
                transport_wake.lock().unwrap().push(token);
            }
        }
        inner(model, context, options)
    });
    let engine = holt_engine::LocalEngine::assemble(&holt_engine::EngineConfig {
        data_dir: fixture.data_dir.path().to_path_buf(),
        personal_skills_dir: Some(fixture.personal_dir.path().to_path_buf()),
        stream_fn: Some(stream_fn),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap();
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    let mut notices = subscribe_notices(&engine).await;
    queue_run(&engine, "chat-1", &fixture.cwd(), "A").await;

    let waiting_wake = Arc::clone(&wake);
    let (first, second): (Arc<CancellationToken>, Arc<CancellationToken>) =
        tokio::time::timeout(std::time::Duration::from_secs(1), async move {
            loop {
                let armed = waiting_wake.lock().unwrap().clone();
                if let [first, second] = armed.as_slice() {
                    break (first.clone(), second.clone());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the transport armed both retry backoffs");
    let (first_id, second_id) = (notice_id(&mut notices).await, notice_id(&mut notices).await);

    // A request without the id is not a wake at all: nothing could say
    // which backoff it was drawn for.
    let refused = engine
        .handle(methods::RETRY_TURN_NOW, json!({ "chatId": "chat-1" }))
        .await;
    assert!(
        matches!(refused, Err(holt_rpc::RpcError::BadParams(_))),
        "a chat-scoped wake is refused: a BadParams reply, not an acceptance"
    );

    // The click drawn for the first backoff, landing after the second was
    // armed: it reaches nothing, and the second keeps its whole wait.
    let stale = unary(
        engine
            .handle(
                methods::RETRY_TURN_NOW,
                json!({ "chatId": "chat-1", "retryId": first_id }),
            )
            .await
            .unwrap(),
    );
    assert_eq!(stale["accepted"], false);
    assert!(
        !second.is_cancelled(),
        "the next backoff is not woken by the last one's click"
    );
    assert!(!first.is_cancelled());

    // The click for the backoff on screen wakes exactly that one.
    let accepted = unary(
        engine
            .handle(
                methods::RETRY_TURN_NOW,
                json!({ "chatId": "chat-1", "retryId": second_id }),
            )
            .await
            .unwrap(),
    );
    assert_eq!(accepted["accepted"], true);
    assert!(second.is_cancelled());
    assert!(
        !first.is_cancelled(),
        "one backoff's click never wakes another"
    );
    // Repeating the same click is harmless while that sleep settles.
    let repeated = unary(
        engine
            .handle(
                methods::RETRY_TURN_NOW,
                json!({ "chatId": "chat-1", "retryId": second_id }),
            )
            .await
            .unwrap(),
    );
    assert_eq!(repeated["accepted"], true);

    // Once the retry loop drops the strong token, a late click cannot reach
    // the next retry (or manufacture work after this Turn has settled).
    drop(second);
    wake.lock().unwrap().clear();
    let accepted_after_sleep = unary(
        engine
            .handle(
                methods::RETRY_TURN_NOW,
                json!({ "chatId": "chat-1", "retryId": second_id }),
            )
            .await
            .unwrap(),
    );
    assert_eq!(accepted_after_sleep["accepted"], false);
    finish.notify_one();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
}
