//! Shared UI test support for the orchestration surfaces (dynamic-
//! orchestration tasks 12, 14, 15, 16, 23, 24): a fake engine serving the
//! orchestration methods over pushable streams with a call log, and a
//! harness mounting the FULL Shell over it — the mount the focus- and
//! tab-sensitive suites need (a tab's draft, the pane's close rules, the
//! header's badge). Test-only; nothing here is reached by the app.

#[cfg(test)]
pub(crate) mod support {
    use crate::EngineBootConfig;
    use crate::settings::UiSettings;
    use crate::shell::Shell;
    use crate::state::AppState;
    use crate::theme::Theme;
    use futures::StreamExt as _;
    use gpui::prelude::*;
    pub(crate) use gpui::{TestAppContext, VisualTestContext};
    pub(crate) use holt_doc::parts::{GateVerdict, ToolGate, ToolGateState};
    pub(crate) use holt_doc::{
        CardQuestion, ChoiceCardState, MessagePart, MessageRole, SessionMessageEntry,
        TranscriptFrame,
    };
    pub(crate) use holt_proto::{
        ManagedSummary, TaskAccess, TaskCreator, TaskPhase, TaskSource, TaskSummary,
        TaskWaitReason, ToolCall,
    };
    pub(crate) use holt_rpc::orchestration::{
        ConflictSide, ContinuableLegacyDoc as WireContinuable, TaskConflict, TaskCounts,
        TaskListFrame, TaskListTask, TaskUsageSummary,
    };
    pub(crate) use holt_rpc::{RpcError, RpcReply, RpcService, memory_client, methods};
    pub(crate) use std::collections::{HashMap, VecDeque};
    pub(crate) use std::sync::{Arc, Mutex};
    use std::time::Duration;
    pub(crate) use tokio::sync::mpsc;

    pub(crate) const CHAT: &str = "chat-1";
    pub(crate) const DOC: &str = "chat-1--sub--1";
    pub(crate) const TASK: &str = "task-1";

    // ------------------------------------------------------------------
    // Fake engine: the orchestration methods (list, messages, create,
    // command) with captured senders and a call log; the subagent doc
    // watch (parent transcript included) as pushable streams; everything
    // else parks so the standing watches idle quietly.
    // ------------------------------------------------------------------

    #[derive(Default)]
    pub(crate) struct FakeEngine {
        pub(crate) calls: Mutex<Vec<(String, serde_json::Value)>>,
        pub(crate) list_streams:
            Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
        pub(crate) message_streams:
            Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
        pub(crate) doc_streams:
            Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
        pub(crate) opens: Mutex<HashMap<String, u32>>,
        /// Scripted replies; `Err(text)` fails the call the way a real
        /// engine's refusal arrives (`RpcError::Failed`). Empty → the
        /// default success reply.
        pub(crate) create_replies: Mutex<VecDeque<Result<serde_json::Value, String>>>,
        pub(crate) command_replies: Mutex<VecDeque<Result<serde_json::Value, String>>>,
        /// Scripted replies for the verdict channels a task tab's controls
        /// strip uses (task 23) — `ResolveApproval` and `SettleQuestion`,
        /// drawn in call order; empty → `{}`.
        pub(crate) answer_replies: Mutex<VecDeque<Result<serde_json::Value, String>>>,
        /// When set, a verdict call parks on this gate until the test
        /// releases it — the late receipt of a reply that outlived its item.
        pub(crate) answer_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
        pub(crate) list_unknown: Mutex<bool>,
        /// When set, SEND_CHAT_MESSAGE answers UnknownMethod (an old backend
        /// without the task-33 ordinary-send route).
        pub(crate) send_unknown: Mutex<bool>,
        /// When set, WATCH_TASK_MESSAGES subscribes fail with this text —
        /// the wire shape of a real storage failure.
        pub(crate) message_error: Mutex<Option<String>>,
        /// When set, WATCH_CHAT_TASKS subscribes fail with this text.
        pub(crate) list_error: Mutex<Option<String>>,
        /// Scripted `GetTaskReport` answers, keyed by reportId or recordId;
        /// a missing key refuses like an unknown id.
        pub(crate) report_replies: Mutex<HashMap<String, serde_json::Value>>,
        /// Scripted `SendChatMessage` answers; empty → a busy-reply receipt.
        pub(crate) send_replies: Mutex<VecDeque<Result<serde_json::Value, String>>>,
    }

    impl FakeEngine {
        pub(crate) fn calls(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().unwrap().clone()
        }

        pub(crate) fn calls_of(&self, method: &str) -> Vec<serde_json::Value> {
            self.calls()
                .into_iter()
                .filter(|(called, _)| called == method)
                .map(|(_, params)| params)
                .collect()
        }

        pub(crate) fn opens(&self, key: &str) -> u32 {
            self.opens.lock().unwrap().get(key).copied().unwrap_or(0)
        }

        /// Hold every verdict call until [`Self::release_answers`]; returns
        /// how many are parked right now.
        pub(crate) fn hold_answers(&self) {
            *self.answer_gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        }

        /// Let the parked verdict calls (and every later one) answer.
        pub(crate) fn release_answers(&self) {
            if let Some(gate) = self.answer_gate.lock().unwrap().take() {
                gate.notify_waiters();
            }
        }

        pub(crate) fn push_list(&self, chat_id: &str, frame: &TaskListFrame) {
            let value = serde_json::to_value(frame).unwrap();
            self.push(&self.list_streams, chat_id, value);
        }

        pub(crate) fn push_message(&self, chat_id: &str, task_id: &str, value: serde_json::Value) {
            let label = format!("{chat_id}\u{0}{task_id}");
            self.push(&self.message_streams, &label, value);
        }

        pub(crate) fn push_doc(&self, chat_id: &str, value: serde_json::Value) {
            self.push(&self.doc_streams, chat_id, value);
        }

        pub(crate) fn push(
            &self,
            streams: &Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
            label: &str,
            value: serde_json::Value,
        ) {
            streams.lock().unwrap().retain(|key, senders| {
                key != label || {
                    senders.retain(|sender| sender.send(value.clone()).is_ok());
                    !senders.is_empty()
                }
            });
        }

        pub(crate) fn stream_sender(
            &self,
            streams: &Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
            label: &str,
        ) -> Option<mpsc::UnboundedSender<serde_json::Value>> {
            streams
                .lock()
                .unwrap()
                .get(label)
                .and_then(|senders| senders.first().cloned())
        }
    }

    #[async_trait::async_trait]
    impl RpcService for FakeEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            if let Ok(mut calls) = self.calls.lock() {
                // Only the methods a test can name statically are logged.
                if matches!(
                    method,
                    methods::CREATE_CHAT_TASK
                        | methods::COMMAND_CHAT_TASK
                        | methods::QUEUE_COMMAND
                        | methods::RESOLVE_APPROVAL
                        | methods::SETTLE_QUESTION
                        | methods::SEND_CHAT_MESSAGE
                        | methods::GET_TASK_REPORT
                ) {
                    calls.push((method.to_string(), params.clone()));
                }
            }
            // A held verdict parks before it is answered (task 23).
            let held = matches!(method, methods::RESOLVE_APPROVAL | methods::SETTLE_QUESTION)
                .then(|| self.answer_gate.lock().unwrap().clone())
                .flatten();
            if let Some(gate) = held {
                gate.notified().await;
            }
            match method {
                methods::WATCH_CHAT_TASKS => {
                    if *self.list_unknown.lock().unwrap() {
                        return Err(RpcError::UnknownMethod(method.to_string()));
                    }
                    if let Some(text) = self.list_error.lock().unwrap().clone() {
                        return Err(RpcError::Failed(text));
                    }
                    let label = params["chatId"].as_str().unwrap_or("").to_string();
                    self.register(&self.list_streams, &label)
                }
                methods::WATCH_TASK_MESSAGES => {
                    if let Some(text) = self.message_error.lock().unwrap().clone() {
                        return Err(RpcError::Failed(text));
                    }
                    let label = format!(
                        "{}\u{0}{}",
                        params["chatId"].as_str().unwrap_or(""),
                        params["taskId"].as_str().unwrap_or("")
                    );
                    self.register(&self.message_streams, &label)
                }
                methods::WATCH_DOC_MESSAGES => {
                    let label = params["chatId"].as_str().unwrap_or("").to_string();
                    self.register(&self.doc_streams, &label)
                }
                methods::FETCH_TOOL_BLOB => Err(RpcError::Failed("no blob for this doc".into())),
                methods::CREATE_CHAT_TASK => {
                    let reply = self
                        .create_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| {
                            Ok(serde_json::json!({
                                "taskId": TASK, "created": true, "revision": 1,
                                "sourceBoundary": {"source": {"kind": "legacyChild", "docId": DOC},
                                                   "capturedAt": 0, "sourceMessages": 2}
                            }))
                        });
                    match reply {
                        Ok(reply) => RpcReply::value(&reply),
                        Err(text) => Err(RpcError::Failed(text)),
                    }
                }
                methods::COMMAND_CHAT_TASK => {
                    let reply = self
                        .command_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| {
                            Ok(serde_json::json!({
                                "task": {"taskId": TASK, "phase": "idle", "revision": 1},
                                "ruled": null,
                            }))
                        });
                    match reply {
                        Ok(reply) => RpcReply::value(&reply),
                        Err(text) => Err(RpcError::Failed(text)),
                    }
                }
                methods::GET_TASK_REPORT => {
                    let key = params["reportId"]
                        .as_str()
                        .or_else(|| params["recordId"].as_str())
                        .unwrap_or("");
                    if let Some(reply) = self.report_replies.lock().unwrap().get(key).cloned() {
                        RpcReply::value(&reply)
                    } else {
                        Err(RpcError::Failed(format!(
                            "report or record {key} is not registered"
                        )))
                    }
                }
                methods::SEND_CHAT_MESSAGE => {
                    if *self.send_unknown.lock().unwrap() {
                        return Err(RpcError::UnknownMethod(method.to_string()));
                    }
                    let reply = self
                        .send_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| {
                            Ok(serde_json::json!({
                                "messageId": params["requestId"],
                                "destination": "busyReply",
                                "recordId": format!("reply-{}", params["requestId"].as_str().unwrap_or("req")),
                            }))
                        });
                    match reply {
                        Ok(reply) => RpcReply::value(&reply),
                        Err(text) => Err(RpcError::Failed(text)),
                    }
                }
                methods::RESOLVE_APPROVAL | methods::SETTLE_QUESTION => {
                    let reply = self
                        .answer_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| Ok(serde_json::json!({})));
                    match reply {
                        Ok(reply) => RpcReply::value(&reply),
                        Err(text) => Err(RpcError::Failed(text)),
                    }
                }
                _ => Ok(RpcReply::Stream(futures::stream::pending().boxed())),
            }
        }
    }

    impl FakeEngine {
        pub(crate) fn register(
            &self,
            streams: &Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
            label: &str,
        ) -> Result<RpcReply, RpcError> {
            *self
                .opens
                .lock()
                .unwrap()
                .entry(label.to_string())
                .or_default() += 1;
            let (tx, rx) = mpsc::unbounded_channel();
            streams
                .lock()
                .unwrap()
                .entry(label.to_string())
                .or_default()
                .push(tx.clone());
            Ok(RpcReply::Stream(
                futures::stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|value| (value, rx))
                })
                .boxed(),
            ))
        }
    }

    // ------------------------------------------------------------------
    // Harness: full Shell over the fake engine, RPC dispatch on a
    // current-thread runtime pumped from the test thread. The chat row
    // carries a provider/model config so `task_model_pieces` resolves
    // without a loaded catalog.
    // ------------------------------------------------------------------

    pub(crate) struct Harness {
        pub(crate) shell: gpui::Entity<crate::shell::Shell>,
        pub(crate) state: gpui::Entity<AppState>,
        pub(crate) engine: Arc<FakeEngine>,
        pub(crate) runtime: tokio::runtime::Runtime,
        pub(crate) _data_dir: tempfile::TempDir,
    }

    pub(crate) fn pump(harness: &Harness, cx: &mut VisualTestContext) {
        for _ in 0..20 {
            harness
                .runtime
                .block_on(async { tokio::task::yield_now().await });
            cx.run_until_parked();
        }
    }

    /// Walk the background executor's clock past a retry delay (the retry
    /// timer is the only fixed schedule here; everything else waits on
    /// frames).
    pub(crate) fn advance_clock(cx: &mut VisualTestContext, duration: Duration) {
        cx.background_executor.advance_clock(duration);
    }

    pub(crate) fn with_harness(
        cx: &mut TestAppContext,
        body: impl FnOnce(&Harness, &mut VisualTestContext),
    ) {
        with_configured_harness(cx, |_| {}, body);
    }

    /// [`with_harness`] with a hook on the fake engine BEFORE the Shell
    /// attaches — for postures the first subscription must already meet (a
    /// failing or absent list).
    pub(crate) fn with_configured_harness(
        cx: &mut TestAppContext,
        configure: impl FnOnce(&Arc<FakeEngine>),
        body: impl FnOnce(&Harness, &mut VisualTestContext),
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(FakeEngine::default());
        configure(&engine);
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let data_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            // Deterministic layout: pane tweens snap to their targets, so a
            // click can never chase a mid-flight width animation.
            crate::motion::set_reduced_motion(cx, true);
            crate::settings::init(UiSettings::default(), data_dir.path(), cx);
        });
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": CHAT, "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z",
                    "config": {"provider": "openai", "model": "openai/gpt-5.4"}
                }))
                .unwrap(),
            );
            state.selected_chat = Some(CHAT.into());
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        let harness = Harness {
            shell,
            state,
            engine,
            runtime,
            _data_dir: data_dir,
        };
        harness
            .state
            .update(cx, |state, cx| state.attach_test_engine(client, cx));
        pump(&harness, cx);
        body(&harness, cx);
    }

    // ------------------------------------------------------------------
    // Frame builders
    // ------------------------------------------------------------------

    pub(crate) fn entry(id: &str, role: MessageRole, text: &str) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![MessagePart::Text {
                id: format!("{id}-t0"),
                text: text.into(),
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        }
    }

    pub(crate) fn task_row(
        chat_id: &str,
        task_id: &str,
        phase: TaskPhase,
        revision: u32,
        doc: &str,
    ) -> TaskListTask {
        TaskListTask {
            summary: TaskSummary {
                root_chat_id: chat_id.into(),
                task_id: task_id.into(),
                title: "Inspect module".into(),
                source: TaskSource::LegacyChild { doc_id: doc.into() },
                created_by: TaskCreator::User,
                access: TaskAccess::Investigation,
                managed: false,
                revision,
                attempt: 0,
                phase,
                waiting_for: None,
                run_id: None,
                archived: false,
                inbox: Default::default(),
                outcome: None,
                review: None,
                report_id: None,
                event: None,
                read_cursor: None,
                managed_summary: None,
            },
            usage: TaskUsageSummary::default(),
        }
    }

    /// A managed development task's row (task 24): the record a
    /// development run works under, with its published contract on it.
    pub(crate) fn managed_row(
        chat_id: &str,
        task_id: &str,
        phase: TaskPhase,
        revision: u32,
        run_id: &str,
    ) -> TaskListTask {
        let mut row = task_row(chat_id, task_id, phase, revision, DOC);
        row.summary.managed = true;
        row.summary.access = TaskAccess::Development;
        row.summary.run_id = Some(run_id.into());
        row.summary.managed_summary = Some(ManagedSummary {
            objective: "Implement the sidebar search box".into(),
            criteria: vec![
                "The list filters as you type".into(),
                "A test covers filtering".into(),
            ],
        });
        row
    }

    /// A continued investigation's row: read-only for good — the ceiling
    /// of the role it was verified with.
    pub(crate) fn investigation_row(
        chat_id: &str,
        task_id: &str,
        phase: TaskPhase,
        revision: u32,
    ) -> TaskListTask {
        let mut row = task_row(chat_id, task_id, phase, revision, DOC);
        row.summary.source = TaskSource::LegacyChild { doc_id: DOC.into() };
        row
    }

    pub(crate) fn list_frame(
        chat_id: &str,
        seq: u64,
        tasks: Vec<TaskListTask>,
        continuable: Vec<WireContinuable>,
    ) -> TaskListFrame {
        TaskListFrame {
            chat_id: chat_id.into(),
            seq,
            collection_version: seq,
            parallel_runs: 3,
            tasks,
            continuable,
            counts: TaskCounts::default(),
            usage: TaskUsageSummary::default(),
            conflicts: Vec::new(),
            timeline: Vec::new(),
        }
    }

    pub(crate) fn reset_frame(entries: Vec<SessionMessageEntry>) -> serde_json::Value {
        serde_json::to_value(&TranscriptFrame::Reset { reset: entries }).unwrap()
    }

    pub(crate) fn tool_entry(
        id: &str,
        call: ToolCall,
        state: ToolGateState,
    ) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Tool {
                id: id.into(),
                call,
                is_error: false,
                resolved: false,
                output: None,
                diff: None,
                output_ref: None,
                output_bytes: None,
                diff_ref: None,
                diff_stats: None,
                subagent_ref: None,
                subagent_status: None,
                subagent_tail: None,
                subagent_usage: None,
                gate: Some(ToolGate {
                    id: format!("{id}-gate"),
                    state,
                    origin: None,
                }),
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        }
    }

    /// An assistant entry whose only call is a gated write waiting for the
    /// user (the gate id is `{id}-gate`).
    pub(crate) fn gated_entry(id: &str, path: &str) -> SessionMessageEntry {
        tool_entry(
            id,
            ToolCall::WriteFile {
                path: path.into(),
                content: None,
            },
            ToolGateState::Pending { note: None },
        )
    }

    /// The same call, its gate already settled — the card is spent.
    pub(crate) fn settled_entry(id: &str, path: &str) -> SessionMessageEntry {
        tool_entry(
            id,
            ToolCall::WriteFile {
                path: path.into(),
                content: None,
            },
            ToolGateState::Settled {
                verdict: GateVerdict::Allowed,
            },
        )
    }

    /// An assistant entry carrying a pending `ask_user` card.
    pub(crate) fn question_entry(id: &str, questions: Vec<CardQuestion>) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::QuestionCard {
                id: id.into(),
                questions,
                answers: Vec::new(),
                state: ChoiceCardState::Pending,
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        }
    }

    pub(crate) fn question(text: &str, options: &[&str]) -> CardQuestion {
        CardQuestion {
            question: text.into(),
            options: options.iter().map(|option| (*option).into()).collect(),
        }
    }

    /// An undecided write conflict card of `task_id` (task 22).
    pub(crate) fn conflict_card(id: &str, task_id: &str) -> TaskConflict {
        TaskConflict {
            id: id.into(),
            task_id: task_id.into(),
            path: "/work/settings.toml".into(),
            mine: ConflictSide {
                label: "Keep the setting".into(),
                change: "replace \"debug = true\" with \"debug = false\"".into(),
            },
            theirs: Some(ConflictSide {
                label: "Remove debug".into(),
                change: "- debug = true".into(),
            }),
            lines: "after line 1".into(),
            waiting: true,
            at: 0,
        }
    }

    /// A task whose row carries a run and a wait, for the controls strip.
    pub(crate) fn waiting_row(
        chat_id: &str,
        task_id: &str,
        phase: TaskPhase,
        revision: u32,
        waiting_for: TaskWaitReason,
        run_id: &str,
    ) -> TaskListTask {
        let mut row = task_row(chat_id, task_id, phase, revision, DOC);
        row.summary.waiting_for = Some(waiting_for);
        row.summary.run_id = Some(run_id.into());
        row
    }

    pub(crate) fn view_ids(harness: &Harness, cx: &VisualTestContext) -> Vec<String> {
        cx.read(|cx| {
            harness
                .state
                .read(cx)
                .tasks
                .task_view(CHAT, TASK)
                .map(|view| {
                    view.entries()
                        .iter()
                        .map(|entry| entry.id.clone())
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    pub(crate) fn parent_ids(harness: &Harness, cx: &VisualTestContext) -> Vec<String> {
        cx.read(|cx| {
            harness
                .state
                .read(cx)
                .transcript
                .iter()
                .map(|entry| entry.id.clone())
                .collect()
        })
    }

    pub(crate) fn unbound_continuable(doc: &str) -> WireContinuable {
        WireContinuable {
            doc_id: doc.into(),
            role: Some("explorer".into()),
            access: TaskAccess::Investigation,
            task_id: None,
        }
    }

    pub(crate) fn bound_continuable(doc: &str, task_id: &str) -> WireContinuable {
        WireContinuable {
            doc_id: doc.into(),
            role: None,
            access: TaskAccess::Investigation,
            task_id: Some(task_id.into()),
        }
    }
}
