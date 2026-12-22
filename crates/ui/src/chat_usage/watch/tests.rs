//! Watch and preview tests: the selected chat's frames across switches and
//! version skew, preview de-duplication, the late-reply order, and the real
//! engine's totals and snapshots.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::{StreamExt, channel::mpsc};
use gpui::{Entity, TestAppContext};
use holt_rpc::{RpcReply, RpcService, memory_client};
use serde_json::{Value, json};

use super::*;
use crate::chat_usage::tests::common::{frame, rich_snapshot};

#[derive(Default)]
struct FakeEngine {
    watches: Mutex<Vec<(String, mpsc::UnboundedSender<Value>)>>,
}

#[async_trait::async_trait]
impl RpcService for FakeEngine {
    async fn handle(&self, method: &str, params: Value) -> Result<RpcReply, RpcError> {
        if method == methods::WATCH_CHAT_USAGE {
            let id = params["chatId"].as_str().unwrap().to_string();
            if id == "old-engine" {
                return Err(RpcError::UnknownMethod(method.into()));
            }
            let (tx, rx) = mpsc::unbounded();
            tx.unbounded_send(frame(412000, Some(1000000), true))
                .unwrap();
            self.watches.lock().unwrap().push((id, tx));
            return Ok(RpcReply::Stream(rx.boxed()));
        }
        Ok(RpcReply::Stream(futures::stream::pending().boxed()))
    }
}

fn pump(runtime: &tokio::runtime::Runtime, cx: &TestAppContext) {
    for _ in 0..20 {
        runtime.block_on(async { tokio::task::yield_now().await });
        cx.run_until_parked();
    }
}

fn displayed_occupancy(state: &Entity<AppState>, cx: &TestAppContext) -> Option<Occupancy> {
    cx.read(|cx| state.read(cx).chat_usage.as_ref().map(occupancy_of))
}

#[gpui::test]
fn selected_usage_updates_switches_and_hides_on_version_skew(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let engine = Arc::new(FakeEngine::default());
    let client = {
        let _enter = runtime.enter();
        memory_client(engine.clone())
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.attach_test_engine(client, cx);
        state.select_chat(Some("a".into()), cx);
    });
    pump(&runtime, cx);
    let first = displayed_occupancy(&state, cx).unwrap();
    assert_eq!(first.tokens, 40_000);
    assert_eq!(first.window, Some(1_000_000));
    assert!(first.estimated);
    engine.watches.lock().unwrap()[0]
        .1
        .unbounded_send(frame(824000, None, false))
        .unwrap();
    pump(&runtime, cx);
    // The unknown window drops the percentage and the ring's arc with it.
    let unknown = displayed_occupancy(&state, cx).unwrap();
    assert_eq!(unknown.window, None);
    assert!(!unknown.estimated);
    assert_eq!(unknown.fraction(), 0.0);

    state.update(cx, |state, cx| state.select_chat(Some("b".into()), cx));
    assert!(displayed_occupancy(&state, cx).is_none());
    pump(&runtime, cx);
    assert!(engine.watches.lock().unwrap()[0].1.is_closed());
    assert_eq!(engine.watches.lock().unwrap()[1].0, "b");
    let next = displayed_occupancy(&state, cx).unwrap();
    assert_eq!(next.tokens, 40_000);
    assert_eq!(next.window, Some(1_000_000));
    assert!(next.estimated);

    state.update(cx, |state, cx| {
        state.select_chat(Some("old-engine".into()), cx)
    });
    pump(&runtime, cx);
    assert!(displayed_occupancy(&state, cx).is_none());
    state.update(cx, |state, cx| state.select_chat(None, cx));
    pump(&runtime, cx);
    assert!(displayed_occupancy(&state, cx).is_none());
}

/// `WATCH_CHAT_USAGE` serves frames without a context (the sender stays
/// alive so the stream does not close); the preview blocks until the test
/// releases it, recording one channel per call.
#[derive(Default)]
struct GateEngine {
    watches: Mutex<Vec<mpsc::UnboundedSender<Value>>>,
    previews: Mutex<Vec<tokio::sync::oneshot::Sender<Value>>>,
}

#[async_trait::async_trait]
impl RpcService for GateEngine {
    async fn handle(&self, method: &str, _: Value) -> Result<RpcReply, RpcError> {
        if method == methods::WATCH_CHAT_USAGE {
            let (tx, rx) = mpsc::unbounded();
            tx.unbounded_send(frame(412000, Some(1000000), true))
                .unwrap();
            self.watches.lock().unwrap().push(tx);
            return Ok(RpcReply::Stream(rx.boxed()));
        }
        if method == methods::PREVIEW_CHAT_CONTEXT {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.previews.lock().unwrap().push(tx);
            let reply = rx
                .await
                .map_err(|_| RpcError::Failed("preview gate dropped".into()))?;
            return Ok(RpcReply::Value(reply));
        }
        Ok(RpcReply::Stream(futures::stream::pending().boxed()))
    }
}

/// One surface's ask for a preview, spawned the way the popover and the
/// report tab spawn it.
fn ask(state: &Entity<AppState>, cx: &mut TestAppContext) {
    state.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| request_context_preview(this, cx).await)
            .detach();
    });
}

/// The two report surfaces — the usage popover and the right-pane tab —
/// can both ask for a next-request preview while the first is still
/// building. One request per chat at a time; and the unary reply doubles
/// as the watch's fallback, landing the snapshot when the frame stream
/// never carried it.
#[gpui::test]
fn preview_requests_dedup_per_chat_and_the_reply_lands_when_the_watch_did_not(
    cx: &mut TestAppContext,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let engine = Arc::new(GateEngine::default());
    let client = {
        let _enter = runtime.enter();
        memory_client(engine.clone())
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.attach_test_engine(client, cx);
        state.select_chat(Some("a".into()), cx);
    });
    pump(&runtime, cx);

    // The popover's ask: one preview starts and parks on the gate.
    ask(&state, cx);
    pump(&runtime, cx);
    assert_eq!(engine.previews.lock().unwrap().len(), 1);
    assert_eq!(
        cx.read(|cx| state.read(cx).context_preview_pending.clone()),
        Some("a".to_string())
    );

    // The report tab's ask while the first is still in flight: deduped
    // by the pending marker — no second build.
    ask(&state, cx);
    pump(&runtime, cx);
    assert_eq!(
        engine.previews.lock().unwrap().len(),
        1,
        "an in-flight preview absorbs the second surface's ask"
    );

    // The reply lands even though the watch's frames never carried a
    // context: the graft is the stream's fallback.
    let gate = engine.previews.lock().unwrap().remove(0);
    gate.send(json!({
        "model": "gpt-gated",
        "preview": true,
        "entries": [],
        "loadingMcpServers": [],
    }))
    .unwrap();
    pump(&runtime, cx);
    cx.read(|cx| {
        let state = state.read(cx);
        assert_eq!(state.context_preview_pending, None);
        let usage = state.chat_usage.as_ref().unwrap();
        let snapshot = usage.context.as_ref().unwrap();
        assert_eq!(snapshot.model, "gpt-gated");
        assert!(snapshot.preview);
    });

    // A landed snapshot answers the next ask: still no second build (the
    // one recorded call was already consumed above).
    ask(&state, cx);
    pump(&runtime, cx);
    assert!(
        engine.previews.lock().unwrap().is_empty(),
        "a landed snapshot answers the next ask without a new build"
    );
}

/// The other order: the preview is still building when the watch lands
/// the chat's actual snapshot. The landed frame frees the pending marker
/// at once, and the late reply — a preview of its own — changes nothing:
/// it only ever fills a missing snapshot, never replaces one.
#[gpui::test]
fn a_late_preview_reply_leaves_the_actual_snapshot_that_landed_first(cx: &mut TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let engine = Arc::new(GateEngine::default());
    let client = {
        let _enter = runtime.enter();
        memory_client(engine.clone())
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.attach_test_engine(client, cx);
        state.select_chat(Some("a".into()), cx);
    });
    pump(&runtime, cx);

    // The ask parks on the gate, the preview in flight. `handled` turns
    // true only once the request has processed its reply.
    let handled = Arc::new(AtomicBool::new(false));
    state.update(cx, |_, cx| {
        let handled = handled.clone();
        cx.spawn(async move |this, cx| {
            request_context_preview(this, cx).await;
            handled.store(true, Ordering::SeqCst);
        })
        .detach();
    });
    pump(&runtime, cx);
    assert_eq!(engine.previews.lock().unwrap().len(), 1);
    assert_eq!(
        cx.read(|cx| state.read(cx).context_preview_pending.clone()),
        Some("a".to_string())
    );

    // Meanwhile the watch lands the actual snapshot — recognizable by a
    // model name of its own — and the frame frees the pending marker.
    let mut actual = rich_snapshot();
    actual.model = "gpt-actual".into();
    let mut landed = frame(412000, Some(1000000), false);
    landed["context"] = serde_json::to_value(&actual).unwrap();
    engine.watches.lock().unwrap()[0]
        .unbounded_send(landed)
        .unwrap();
    pump(&runtime, cx);
    cx.read(|cx| {
        let state = state.read(cx);
        assert_eq!(state.context_preview_pending, None);
        let usage = state.chat_usage.as_ref().unwrap();
        assert_eq!(usage.context.as_ref().unwrap().model, "gpt-actual");
        assert!(!usage.context.as_ref().unwrap().preview);
    });
    assert!(
        !handled.load(Ordering::SeqCst),
        "the preview is still in flight"
    );

    // The late preview replies with content of its own.
    let gate = engine.previews.lock().unwrap().remove(0);
    gate.send(json!({
        "model": "gpt-late",
        "preview": true,
        "entries": [],
        "loadingMcpServers": [],
    }))
    .unwrap();
    pump(&runtime, cx);
    assert!(
        handled.load(Ordering::SeqCst),
        "the reply was processed before the assertions below"
    );
    cx.read(|cx| {
        let state = state.read(cx);
        assert_eq!(state.context_preview_pending, None);
        let usage = state.chat_usage.as_ref().unwrap();
        let snapshot = usage.context.as_ref().unwrap();
        assert!(!snapshot.preview, "the actual snapshot stays");
        assert_eq!(snapshot.model, "gpt-actual");
    });
}

#[gpui::test]
fn scripted_engine_totals_reach_the_selected_ring(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    use crate::engine_fixture::{self, Fixture, ScriptedProvider, ScriptedReply};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("done")]).with_usage(
        holt_core::ai::types::Usage {
            input: 700,
            output: 70,
            cache_read: 7,
            cache_write: 3,
            total_tokens: 780,
            ..Default::default()
        },
    );
    let engine = Arc::new(fixture.engine(&provider));
    runtime.block_on(engine_fixture::setup_chat(&engine, "chat-1"));
    let client = {
        let _enter = runtime.enter();
        memory_client(engine.clone())
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    pump(&runtime, cx);
    state.update(cx, |state, cx| state.select_chat(Some("chat-1".into()), cx));
    pump(&runtime, cx);
    runtime.block_on(async {
        let RpcReply::Stream(mut events) = engine
            .handle(methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
            .await
            .unwrap()
        else {
            panic!("missing events")
        };
        engine_fixture::run_prompt(&engine, "chat-1", &fixture.cwd(), "hello").await;
        engine_fixture::next_frame(&mut events).await;
    });
    pump(&runtime, cx);
    let snapshot = runtime.block_on(async {
        let RpcReply::Stream(mut stream) = engine
            .handle(methods::WATCH_CHAT_USAGE, json!({"chatId":"chat-1"}))
            .await
            .unwrap()
        else {
            panic!("missing usage watch")
        };
        engine_fixture::next_frame(&mut stream).await
    });
    pump(&runtime, cx);
    cx.read(|cx| {
        let usage = state.read(cx).chat_usage.as_ref().unwrap();
        // The UI holds exactly the engine's frame — it must not
        // recalculate occupancy from totals or the model picker — and
        // prints it with no re-derivation of its own.
        let engine_frame: ChatUsage = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(usage, &engine_frame);
        // Pinned end to end: gross 700 + 70 + 7 + 3 with one record, and
        // the occupancy the main run's own request input plus both cache
        // fields (700 + 7 + 3).
        assert_eq!(usage.gross, 780);
        assert_eq!(usage.record_count, 1);
        let occupancy = occupancy_of(usage);
        assert_eq!(occupancy.tokens, 710);
        assert!(!occupancy.estimated);
        // Prompt 700 + 7 read + 3 written; only the reads hit.
        let turn = &usage.by_kind["turn"];
        assert_eq!(turn.input + turn.cache_read + turn.cache_write, 710);
        assert_eq!(turn.cache_read, 7);
        assert_eq!(turn.cache_write, 3);
        // Run acceptance stores the request's model on the chat, so a
        // settled queue divides by that model's catalog window — 272k for
        // this one. The UI's job is to print what the frame carries; the
        // catalog number itself is the engine's to know.
        let window = occupancy.window.unwrap();
        assert!(window > 0);
        assert!((occupancy.fraction() - 710.0 / window as f32).abs() < 1e-6);
    });
}

/// After an explicit Workflow Turn settles with an empty queue, the UI
/// keeps the actual request snapshot rather than replacing it with a
/// next-request preview. The following ordinary Turn replaces it with a
/// new actual snapshot whose tool set no longer contains Workflow.
#[gpui::test]
fn actual_workflow_snapshot_is_not_replaced_by_an_empty_queue_preview(cx: &mut TestAppContext) {
    fn has_workflow(snapshot: &holt_proto::ChatContextSnapshot) -> bool {
        snapshot.entries.iter().any(|entry| {
            entry
                .children
                .iter()
                .any(|tool| tool.name.as_deref() == Some("Workflow"))
        })
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = crate::engine_fixture::Fixture::new();
    let provider = crate::engine_fixture::ScriptedProvider::new(vec![
        crate::engine_fixture::ScriptedReply::text("workflow done"),
        crate::engine_fixture::ScriptedReply::text("ordinary done"),
    ]);
    let engine = Arc::new(fixture.engine(&provider));
    runtime.block_on(crate::engine_fixture::setup_chat(&engine, "chat-1"));
    let client = {
        let _enter = runtime.enter();
        memory_client(engine.clone())
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.attach_test_engine(client, cx);
        state.select_chat(Some("chat-1".into()), cx);
    });
    pump(&runtime, cx);

    let mut events = runtime.block_on(async {
        let RpcReply::Stream(events) = engine
            .handle(methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
            .await
            .unwrap()
        else {
            panic!("missing terminal events");
        };
        events
    });
    runtime.block_on(crate::engine_fixture::run_workflow_prompt(
        &engine,
        "chat-1",
        &fixture.cwd(),
        "audit the repo",
    ));
    runtime.block_on(crate::engine_fixture::next_frame(&mut events));
    pump(&runtime, cx);
    cx.read(|cx| {
        let snapshot = state
            .read(cx)
            .chat_usage
            .as_ref()
            .and_then(|usage| usage.context.clone())
            .expect("actual Workflow snapshot");
        assert!(!snapshot.preview);
        assert!(has_workflow(&snapshot));
    });

    // The queue is empty now. Asking for a preview must not replace the
    // retained actual report; PreviewChatContext is only for no snapshot.
    state.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| request_context_preview(this, cx).await)
            .detach();
    });
    pump(&runtime, cx);
    cx.read(|cx| {
        let state = state.read(cx);
        let snapshot = state
            .chat_usage
            .as_ref()
            .and_then(|usage| usage.context.clone())
            .expect("retained actual Workflow snapshot");
        assert!(!snapshot.preview);
        assert!(has_workflow(&snapshot));
        assert_eq!(state.context_preview_pending, None);
    });

    runtime.block_on(crate::engine_fixture::run_prompt(
        &engine,
        "chat-1",
        &fixture.cwd(),
        "ordinary follow-up",
    ));
    runtime.block_on(crate::engine_fixture::next_frame(&mut events));
    pump(&runtime, cx);
    cx.read(|cx| {
        let snapshot = state
            .read(cx)
            .chat_usage
            .as_ref()
            .and_then(|usage| usage.context.clone())
            .expect("actual ordinary snapshot");
        assert!(!snapshot.preview);
        assert!(!has_workflow(&snapshot));
    });
}
