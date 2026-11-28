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
    let wake = Arc::new(std::sync::Mutex::new(None));
    let transport_wake = Arc::clone(&wake);
    let stream_fn: StreamFn = Arc::new(move |model, context, options| {
        if transport_fired.fetch_add(1, Ordering::SeqCst) == 0 {
            let on_retry = options
                .and_then(|options| options.base.base.on_retry.clone())
                .expect("the engine mounted an on_retry callback");
            let token = on_retry(1, 10, 60_000, "connection reset by peer")
                .expect("the engine armed this backoff");
            *transport_wake.lock().unwrap() = Some(token);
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
    queue_run(&engine, "chat-1", &fixture.cwd(), "A").await;

    let waiting_wake = Arc::clone(&wake);
    let token: Arc<CancellationToken> =
        tokio::time::timeout(std::time::Duration::from_secs(1), async move {
            loop {
                if let Some(token) = waiting_wake.lock().unwrap().clone() {
                    break token;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the transport armed its retry backoff");

    let accepted = unary(
        engine
            .handle(methods::RETRY_TURN_NOW, json!({ "chatId": "chat-1" }))
            .await
            .unwrap(),
    );
    assert_eq!(accepted["accepted"], true);
    assert!(token.is_cancelled());
    // Repeating the same click is harmless while that sleep settles.
    let repeated = unary(
        engine
            .handle(methods::RETRY_TURN_NOW, json!({ "chatId": "chat-1" }))
            .await
            .unwrap(),
    );
    assert_eq!(repeated["accepted"], true);

    // Once the retry loop drops the strong token, a late click cannot reach
    // the next retry (or manufacture work after this Turn has settled).
    drop(token);
    wake.lock().unwrap().take();
    let accepted_after_sleep = unary(
        engine
            .handle(methods::RETRY_TURN_NOW, json!({ "chatId": "chat-1" }))
            .await
            .unwrap(),
    );
    assert_eq!(accepted_after_sleep["accepted"], false);
    finish.notify_one();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
}
