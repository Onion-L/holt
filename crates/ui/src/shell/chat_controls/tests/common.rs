//! Constructors and drivers shared by more than one test group in this
//! module. Single-group fixtures stay beside their tests.

use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{Render, Subscription, size};
use holt_doc::{
    MessagePart, MessageRole, MessageStatus, SessionMessageEntry, TodoCardItem, TodoItemStatus,
};
use holt_proto::{ChatGoalState, GoalStatus};

use super::*;
use crate::state::AppState;

pub(crate) struct ControlsView {
    pub(crate) shell: gpui::Entity<Shell>,
    pub(crate) _observe: Subscription,
}

impl Render for ControlsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let viewport = window.viewport_size();
        let (titlebar, controls) = self.shell.update(cx, |shell, cx| {
            shell.viewport_width = f32::from(viewport.width);
            let on_canvas = shell.session_title_bits(cx).3;
            let titlebar = matches!(shell.route, Route::Chat)
                .then(|| shell.render_session_title_trailing(on_canvas, &theme, cx));
            let controls = shell.render_chat_controls(&theme, viewport, cx);
            (titlebar, controls)
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(Theme::TITLEBAR_HEIGHT))
                    .w_full()
                    .children(titlebar),
            )
            .child(div().flex_1().children(controls))
    }
}

pub(crate) fn plain_chat(id: &str) -> Chat {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "deviceId": "test-device",
        "archived": false,
        "cwd": "/tmp",
        "createdAt": "2026-10-10T00:00:00Z"
    }))
    .expect("valid Chat fixture")
}

pub(crate) fn goal(status: GoalStatus, generation: &str) -> ChatGoalState {
    ChatGoalState {
        text: "ship the compaction slice and prove it holds".into(),
        generation: Some(generation.into()),
        name: Some("Ship compaction".into()),
        steps: vec![
            holt_proto::GoalStep {
                text: "Freeze the change set".into(),
                done: true,
            },
            holt_proto::GoalStep {
                text: "Wire the verifier".into(),
                done: false,
            },
        ],
        status,
        iteration: 3,
        no_progress: 0,
        eval_failures: 0,
        started_at: chrono::Utc::now(),
        last_reason: Some("The regression check is still missing".into()),
        objective_stated_at: None,
    }
}

pub(crate) fn user_entry(id: &str) -> SessionMessageEntry {
    SessionMessageEntry {
        id: id.into(),
        role: MessageRole::User,
        parts: vec![MessagePart::Text {
            id: "t0".into(),
            text: "track this work".into(),
        }],
        created_at: 0,
        device_id: "dev".into(),
        status: None,
        continuation_of: None,
    }
}

pub(crate) fn todo_transcript(items: Vec<TodoCardItem>) -> Vec<SessionMessageEntry> {
    vec![
        user_entry("u1"),
        SessionMessageEntry {
            id: "r1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::TodoCard {
                id: "todo-card".into(),
                items,
            }],
            created_at: 1,
            device_id: "dev".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        },
    ]
}

pub(crate) fn long_todos() -> Vec<TodoCardItem> {
    (0..12)
        .map(|index| TodoCardItem {
            title: format!("task {index}"),
            status: match index {
                0 => TodoItemStatus::Done,
                1 => TodoItemStatus::Cancelled,
                2 => TodoItemStatus::Unknown,
                9 => TodoItemStatus::InProgress,
                _ => TodoItemStatus::Pending,
            },
        })
        .collect()
}

/// A `Shell` on the Chat route with the sidebar collapsed (the only state
/// Chat Controls render in) and the given chats and transcript selected.
pub(crate) fn make_shell(
    cx: &mut gpui::TestAppContext,
    chats: Vec<Chat>,
    transcript: Vec<SessionMessageEntry>,
    expanded: bool,
) -> (gpui::Entity<Shell>, gpui::Entity<AppState>) {
    cx.update(|cx| cx.set_global(Theme::dark()));
    let state = cx.new(|_| {
        let mut state = AppState::new();
        state.selected_chat = chats.first().map(|chat| chat.id.clone());
        state.chats = chats;
        state.transcript = transcript;
        state
    });
    let shell = cx.new(|cx| {
        let mut shell = Shell::new(
            state.clone(),
            crate::state::EngineBootConfig {
                data_dir: std::env::temp_dir(),
            },
            cx,
        );
        shell.route = Route::Chat;
        // Chat Controls are offered only with the sidebar collapsed.
        shell.settings.sidebar_collapsed = true;
        shell.settings.state_card_expanded = expanded;
        shell
    });
    (shell, state)
}

pub(crate) fn set_phase(state: &mut AppState, generation: &str, phase: LoopPhase) {
    state.message_queue = Some(holt_proto::MessageQueue {
        goal_activity: Some(holt_proto::GoalActivity {
            generation: Some(generation.into()),
            phase,
        }),
        ..Default::default()
    });
}

pub(crate) fn pump(visual: &mut gpui::VisualTestContext, runtime: &tokio::runtime::Runtime) {
    for _ in 0..8 {
        runtime.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
}

#[derive(Default)]
pub(crate) struct RecordingEngine {
    pub(crate) calls: Mutex<Vec<(String, serde_json::Value)>>,
}

#[async_trait::async_trait]
impl holt_rpc::RpcService for RecordingEngine {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
        if [
            methods::SET_GOAL_PAUSED,
            methods::CLEAR_GOAL,
            methods::EXIT_PLAN_MODE,
            methods::EXIT_PROVIDER_MODE,
        ]
        .contains(&method)
        {
            self.calls
                .lock()
                .expect("recorded RPC lock")
                .push((method.to_string(), params));
            return holt_rpc::RpcReply::value(&serde_json::json!({}));
        }
        Err(holt_rpc::RpcError::UnknownMethod(method.to_string()))
    }
}

// ---- Changes ----

/// A git-detected space row. `git` maps to `git_detected`, stamped live
/// by the engine's `WatchWorkspaceGitStatus` — the summary's gate.
pub(crate) fn space_row(id: &str, path: &str, git: bool) -> holt_proto::Space {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "deviceId": "test-device",
        "path": path,
        "gitDetected": git,
        "createdAt": "2026-10-10T00:00:00Z"
    }))
    .expect("valid Space fixture")
}

/// A created chat bound to `space_id`, optionally stamped with the
/// checkout identity the engine pins at creation.
pub(crate) fn git_chat_row(id: &str, space_id: &str, checkout: Option<&str>, cwd: &str) -> Chat {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "deviceId": "test-device",
        "archived": false,
        "cwd": cwd,
        "checkoutId": checkout,
        "spaceId": space_id,
        "createdAt": "2026-10-10T00:00:00Z"
    }))
    .expect("valid Chat fixture")
}

/// One `CheckoutDiff` wire frame. `branch`/`headSha` mirror the engine's
/// mapping: `None`+`Some` is detached, `None`+`None` is unborn. Stats
/// default to one modified file, +1 −0, not truncated — override them
/// with `with_stats` where the test reads them.
pub(crate) fn diff_frame(
    checkout: &str,
    cwd: &str,
    patch: &str,
    branch: Option<&str>,
    head_sha: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "checkoutId": checkout,
        "deviceId": "test-device",
        "cwd": cwd,
        "patch": patch,
        "files": [
            { "path": "file0.txt", "status": "modified", "additions": 1, "deletions": 1 }
        ],
        "additions": 1,
        "deletions": 0,
        "truncated": false,
        "branch": branch,
        "headSha": head_sha,
        "checksum": format!("sum-{checkout}-{}", patch.len()),
        "updatedAt": "2026-10-10T00:00:00Z",
    })
}

pub(crate) fn snapshot_list(frames: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::Value::Array(frames)
}

/// The engine behind the summary tests: EVERY incoming call is recorded
/// before dispatch — including the ones it rejects — so a test can prove
/// the summary never attempted a provider or Turn method. The two
/// whitelisted methods answer in-memory; everything else is
/// UnknownMethod. `WATCH_CHECKOUT_DIFFS` streams WITHOUT a pre-sent
/// opening frame: the test pushes the snapshot when it wants, which is
/// what makes the Loading state assertable.
#[derive(Default)]
pub(crate) struct ChangesEngine {
    calls: Mutex<Vec<(String, serde_json::Value)>>,
    /// One sender per subscriber, beside a weak handle on the token its
    /// stream owns: a subscriber counts only while its stream lives, so
    /// a dropped subscription shows without waiting for a frame.
    diff_txs: Mutex<
        Vec<(
            mpsc::UnboundedSender<serde_json::Value>,
            std::sync::Weak<()>,
        )>,
    >,
}

impl ChangesEngine {
    /// Fan one frame out to every live subscriber (the summary's watch
    /// and any open Changes tab each hold one); a dead one's sender goes
    /// with the push that found it.
    pub(crate) fn push_diff_frame(&self, value: serde_json::Value) {
        let mut txs = self.diff_txs.lock().expect("diff txs lock");
        txs.retain(|(tx, _)| tx.unbounded_send(value.clone()).is_ok());
    }

    pub(crate) fn recorded(&self) -> Vec<(String, serde_json::Value)> {
        self.calls.lock().expect("recorded RPC lock").clone()
    }

    pub(crate) fn clear_calls(&self) {
        self.calls.lock().expect("recorded RPC lock").clear();
    }

    /// Live WATCH_CHECKOUT_DIFFS subscribers — a push is only
    /// deterministic once the subscription under test has registered,
    /// and a count of zero says the stream is really gone.
    pub(crate) fn subscribers(&self) -> usize {
        self.diff_txs
            .lock()
            .expect("diff txs lock")
            .iter()
            .filter(|(_, token)| token.strong_count() > 0)
            .count()
    }
}

#[async_trait::async_trait]
impl holt_rpc::RpcService for ChangesEngine {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
        self.calls
            .lock()
            .expect("recorded RPC lock")
            .push((method.to_string(), params.clone()));
        match method {
            methods::WATCH_CHECKOUT_DIFFS => {
                let (tx, rx) = mpsc::unbounded();
                let token = Arc::new(());
                self.diff_txs
                    .lock()
                    .expect("diff txs lock")
                    .push((tx, Arc::downgrade(&token)));
                Ok(holt_rpc::RpcReply::Stream(
                    rx.boxed()
                        .map(move |value| {
                            // The stream owns the token: it dies with
                            // the stream.
                            let _ = &token;
                            value
                        })
                        .boxed(),
                ))
            }
            methods::LIST_BRANCHES => holt_rpc::RpcReply::value(&serde_json::json!(["main"])),
            _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
        }
    }
}

pub(crate) fn make_changes_shell(
    cx: &mut gpui::TestAppContext,
    chats: Vec<Chat>,
    spaces: Vec<holt_proto::Space>,
    expanded: bool,
) -> (gpui::Entity<Shell>, gpui::Entity<AppState>) {
    cx.update(|cx| cx.set_global(Theme::dark()));
    let state = cx.new(|_| {
        let mut state = AppState::new();
        state.selected_chat = chats.first().map(|chat| chat.id.clone());
        state.chats = chats;
        state.spaces = spaces;
        state
    });
    let shell = cx.new(|cx| {
        let mut shell = Shell::new(
            state.clone(),
            crate::state::EngineBootConfig {
                data_dir: std::env::temp_dir(),
            },
            cx,
        );
        shell.route = Route::Chat;
        // Chat Controls are offered only with the sidebar collapsed.
        shell.settings.sidebar_collapsed = true;
        shell.settings.state_card_expanded = expanded;
        shell
    });
    (shell, state)
}

pub(crate) fn attach_changes_engine(
    state: &gpui::Entity<AppState>,
    engine: Arc<ChangesEngine>,
    runtime: &tokio::runtime::Runtime,
    cx: &mut gpui::TestAppContext,
) {
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine)
    };
    state.update(cx, |state, cx| state.attach_test_engine(client, cx));
}

pub(crate) fn mount<'a>(
    shell: &gpui::Entity<Shell>,
    cx: &'a mut gpui::TestAppContext,
) -> &'a mut gpui::VisualTestContext {
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    visual
}

pub(crate) fn diff_surfaces(
    shell: &gpui::Entity<Shell>,
    visual: &mut gpui::VisualTestContext,
) -> Vec<(u64, String)> {
    shell.read_with(visual, |shell, cx| {
        shell
            .right_surface_rows(cx)
            .into_iter()
            .filter_map(|(surface, title)| match surface {
                crate::shell::right_pane::RightSurface::Diff(id) => Some((id, title.to_string())),
                _ => None,
            })
            .collect()
    })
}

// ---- Background ----

/// One process row of a watch frame, mirroring the engine's wire shape
/// (`kind: process` carries pid/exit fields).
pub(crate) fn process_row(
    id: &str,
    chat: &str,
    command: &str,
    pid: Option<u32>,
    running: bool,
    exit: Option<i32>,
    started_at: u64,
) -> serde_json::Value {
    serde_json::json!({
        "processId": id,
        "chatId": chat,
        "command": command,
        "name": id,
        "cwd": "/repo",
        "pid": pid,
        "running": running,
        "startedAt": started_at,
        "exitCode": exit,
        "exitedAt": Option::<u64>::None,
        "kind": "process",
    })
}

/// One live workflow row (`processId` is the run's call id; no pid, no
/// exit — it leaves the list when the run settles).
pub(crate) fn workflow_row(
    id: &str,
    chat: &str,
    name: &str,
    agents: usize,
    tokens: u64,
    started_at: u64,
) -> serde_json::Value {
    serde_json::json!({
        "processId": id,
        "chatId": chat,
        "command": name,
        "cwd": "",
        "pid": null,
        "running": true,
        "startedAt": started_at,
        "exitCode": null,
        "exitedAt": null,
        "kind": "workflow",
        "agents": agents,
        "tokens": tokens,
    })
}
/// `debug_bounds` only takes `&'static str`; the per-row selectors are
/// built per test, so leak the few short strings.
pub(crate) fn bg_selector(kind: &str, id: &str) -> &'static str {
    Box::leak(format!("chat-controls-bg-{kind}-{id}").into_boxed_str())
}
/// The engine behind the Background tests: EVERY incoming call is
/// recorded before dispatch. `WATCH_BACKGROUND_PROCESSES` answers with a
/// stream the test pushes the engine's snapshot frames into (the
/// attach-scoped standing watch); the three row actions — kill, remove,
/// stop-workflow — are recorded and answered `{}` (or a failure while
/// [`BackgroundEngine::set_fail_actions`] is set, for the failure-path
/// tests); everything else is UnknownMethod, so any accidental extra
/// request shows up both in `recorded()` and as retry noise.
#[derive(Default)]
pub(crate) struct BackgroundEngine {
    calls: Mutex<Vec<(String, serde_json::Value)>>,
    watch_txs: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
    /// Live `SubscribeBackgroundProcess` streams. The sender keeps the
    /// stream open; the token dies with the client's side, so a dropped
    /// log view stops counting.
    log_streams: Mutex<
        Vec<(
            mpsc::UnboundedSender<serde_json::Value>,
            std::sync::Weak<()>,
        )>,
    >,
    fail_actions: Mutex<bool>,
    failed_calls: Mutex<Vec<String>>,
}

impl BackgroundEngine {
    /// Fan one snapshot frame out to every live watch subscriber.
    pub(crate) fn push_background_frame(&self, rows: Vec<serde_json::Value>) {
        let txs = self.watch_txs.lock().expect("watch txs lock");
        for tx in txs.iter() {
            let _ = tx.unbounded_send(serde_json::Value::Array(rows.clone()));
        }
    }

    pub(crate) fn recorded(&self) -> Vec<(String, serde_json::Value)> {
        self.calls.lock().expect("recorded RPC lock").clone()
    }

    pub(crate) fn clear_calls(&self) {
        self.calls.lock().expect("recorded RPC lock").clear();
    }

    /// Live `WatchBackgroundProcesses` subscribers — a push is only
    /// deterministic once the standing watch has registered.
    pub(crate) fn subscribers(&self) -> usize {
        self.watch_txs.lock().expect("watch txs lock").len()
    }

    /// Live process-log streams. Weak tokens from dropped subscriptions
    /// are dropped here, so the count is what's still held.
    pub(crate) fn log_subscribers(&self) -> usize {
        let mut streams = self.log_streams.lock().expect("log streams lock");
        streams.retain(|(_, token)| token.strong_count() > 0);
        streams.len()
    }

    /// Make the row-action methods fail (as an unreachable engine would)
    /// until cleared — the failure branch's test seam.
    pub(crate) fn set_fail_actions(&self, fail: bool) {
        *self.fail_actions.lock().expect("fail flag lock") = fail;
    }

    /// The methods the engine actually answered with an error, in order —
    /// proof the failure seam was live when the UI under test acted.
    pub(crate) fn failed(&self) -> Vec<String> {
        self.failed_calls.lock().expect("failed calls lock").clone()
    }

    /// The business actions only (kill / remove / stop-workflow) —
    /// watches and unrelated methods excluded.
    pub(crate) fn actions(&self) -> Vec<(String, serde_json::Value)> {
        self.recorded()
            .into_iter()
            .filter(|(method, _)| {
                [
                    methods::KILL_BACKGROUND_PROCESS,
                    methods::REMOVE_BACKGROUND_PROCESS,
                    methods::STOP_WORKFLOW,
                ]
                .contains(&method.as_str())
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl holt_rpc::RpcService for BackgroundEngine {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
        self.calls
            .lock()
            .expect("recorded RPC lock")
            .push((method.to_string(), params.clone()));
        match method {
            methods::WATCH_BACKGROUND_PROCESSES => {
                let (tx, rx) = mpsc::unbounded();
                self.watch_txs.lock().expect("watch txs lock").push(tx);
                Ok(holt_rpc::RpcReply::Stream(rx.boxed()))
            }
            methods::SUBSCRIBE_BACKGROUND_PROCESS => {
                let (tx, rx) = mpsc::unbounded();
                let token = std::sync::Arc::new(());
                self.log_streams
                    .lock()
                    .expect("log streams lock")
                    .push((tx, std::sync::Arc::downgrade(&token)));
                // The token stays alive for as long as the client holds
                // the stream. The stored sender keeps it from ending.
                Ok(holt_rpc::RpcReply::Stream(
                    rx.boxed()
                        .map(move |value| {
                            let _token = &token;
                            value
                        })
                        .boxed(),
                ))
            }
            methods::KILL_BACKGROUND_PROCESS
            | methods::REMOVE_BACKGROUND_PROCESS
            | methods::STOP_WORKFLOW => {
                if *self.fail_actions.lock().expect("fail flag lock") {
                    self.failed_calls
                        .lock()
                        .expect("failed calls lock")
                        .push(method.to_string());
                    Err(holt_rpc::RpcError::Failed(format!("{method} failed")))
                } else {
                    holt_rpc::RpcReply::value(&serde_json::json!({}))
                }
            }
            _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
        }
    }
}
pub(crate) fn attach_background_engine(
    state: &gpui::Entity<AppState>,
    engine: Arc<BackgroundEngine>,
    runtime: &tokio::runtime::Runtime,
    cx: &mut gpui::TestAppContext,
) {
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine)
    };
    state.update(cx, |state, cx| state.attach_test_engine(client, cx));
}
/// Full Shell window with two chats and a background-process fake, the
/// sidebar in and Chat Controls expanded, so a row click can open the
/// right pane.
pub(crate) fn with_process_log_window(
    cx: &mut gpui::TestAppContext,
    body: impl FnOnce(
        &gpui::Entity<Shell>,
        &gpui::Entity<AppState>,
        &Arc<BackgroundEngine>,
        &tokio::runtime::Runtime,
        &mut gpui::VisualTestContext,
    ),
) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| {
        cx.set_global(Theme::default());
        crate::motion::set_reduced_motion(cx, true);
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let state = cx.new(|_| {
        let mut state = AppState::new();
        state.selected_chat = Some("a".into());
        state.chats = vec![plain_chat("a"), plain_chat("b")];
        state
    });
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let (shell, visual) = cx.add_window_view(|_, cx| {
        let mut shell = Shell::new(
            state.clone(),
            crate::state::EngineBootConfig {
                data_dir: std::env::temp_dir(),
            },
            cx,
        );
        shell.debug_gate = Some(crate::state::GatePhase::Ready);
        shell.route = Route::Chat;
        shell.active_chat = "a".into();
        shell.settings.sidebar_collapsed = true;
        shell.settings.state_card_expanded = true;
        shell
    });
    visual.simulate_resize(size(px(1_800.0), px(900.0)));
    for _ in 0..20 {
        if engine.subscribers() >= 1 {
            break;
        }
        pump(visual, &runtime);
    }
    assert_eq!(engine.subscribers(), 1, "the standing watch subscribed");
    body(&shell, &state, &engine, &runtime, visual);
}
