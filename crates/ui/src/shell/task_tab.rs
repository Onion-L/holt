//! The right-pane task tab (dynamic-orchestration task 12): one tab per
//! task — a continued conversation per finished child record, opened from
//! the Subagent tab's engine-verified continue entry, or a side chat the
//! user opens from the main chat (task 14: the header's button and
//! `/side`, each a draft tab until its first send mints the task).
//!
//! The tab is also where the task's other user-facing surfaces live: the
//! share sheet that hands an edited conclusion to the main chat (task 16),
//! the controls strip for the task's waits on the user (task 23, in
//! `super::task_controls`), and the managed-development contract with the
//! user's check (task 24).
//!
//! The tab is the conversation's home across the whole flow: before the
//! first follow-up it shows the finished record's transcript as the
//! read-only prefix (the doc's own copy) and the first send mints the task
//! (`CreateChatTask`); after it the tab is keyed by the task — the merged
//! message watch (prefix + own turns) feeds the transcript and further
//! sends ride `CommandChatTask`'s deduplicated delivery. Re-clicking the
//! entry always returns to THIS tab (`已续聊的定位到同一标签`).
//!
//! Independence rules this surface lives by:
//!
//! - the input, focus, stop, and continue belong to the TAB, never to the
//!   main composer — a focused task input's Enter sends the task's
//!   follow-up and nothing else, and the main chat keeps its own composer;
//! - stop targets exactly the focused task (one `stop` command, one
//!   taskId); closing the tab or the pane sends nothing — commands are
//!   explicit clicks, never teardown;
//! - the watch lifetimes are task 11's: the root list follows the
//!   selection (the tab reads its cached frame), the message view lives
//!   with the tab and closes with it;
//! - records the engine does not offer (`continuable` omits scripted,
//!   structured, running, unprovable records) get no entry and no input —
//!   the Subagent tab stays read-only.

use gpui::{
    App, Context, Entity, EventEmitter, Focusable, Render, SharedString, Subscription, div,
    prelude::*, px,
};

use holt_proto::{TaskAccess, TaskOutcome, TaskPhase, TaskWaitReason};
use holt_rpc::methods;
use holt_rpc::orchestration::TaskListTask;

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::i18n::t;
use crate::state::AppState;
use crate::theme::Theme;
use crate::transcript::Transcript;

use super::RightSurface;
use super::Shell;
use super::task_controls::{Decision, TaskControls};

/// What a task tab asked the shell to do; the shell owns the RPC (it
/// resolves the model pieces the way a send does) and the tab state that
/// follows the reply.
#[derive(Debug, Clone)]
pub(super) enum TaskTabEvent {
    /// The tab's own input submitted — a first message while unbound (it
    /// creates the task), a follow-up once bound.
    Followup { text: String },
    /// The tab's stop button: one `stop` command for THIS task.
    Stop,
    /// The tab's continue button: reopen the stopped/failed/interrupted
    /// record.
    Continue,
    /// The failure notice's Retry: the stored first message goes out again
    /// under the SAME requestId — the engine replays the original receipt
    /// instead of delivering it twice.
    Resend,
    /// The share sheet's confirm (task 16): the EDITED conclusion goes to
    /// the main chat and nothing else does.
    Share { text: String },
    /// The share sheet's cancel: nothing is sent, the sheet closes, and
    /// the main composer's draft stays as it was.
    ShareCancel,
    /// A verdict off the tab's controls strip (task 23): an approval, a
    /// question's answers, or a conflict ruling — each naming the item it
    /// was pressed on.
    Decide { decision: Decision },
    /// The "Confirm done" button of a finished managed task (task 24): the
    /// user's check accepts the work. The other half of the check is the
    /// input itself — a message typed at the check sends the work back.
    Accept,
}

/// The in-flight first message or follow-up a retry must resend verbatim:
/// a fresh requestId could double-deliver what a lost reply actually
/// landed (the engine deduplicates by requestId, so the retry rides the
/// original one).
#[derive(Debug, Clone)]
pub(super) enum TaskPending {
    Create { request_id: String, text: String },
    Send { request_id: String, text: String },
}

impl TaskPending {
    fn request_id(&self) -> &str {
        match self {
            Self::Create { request_id, .. } | Self::Send { request_id, .. } => request_id,
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Create { text, .. } | Self::Send { text, .. } => text,
        }
    }
}

/// Where a task tab came from before (and after) its first send — the two
/// tab identities the right pane holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TaskTabOrigin {
    /// A finished child record's continuation: the document is the tab's
    /// identity for good, and the read-only prefix's source.
    Legacy { doc_id: String },
    /// A side chat opened from the main chat (task 14): a LOCAL draft
    /// identity isolates unsent tabs from one another until the first send
    /// binds the engine's task id; the draft carries its own input,
    /// references, and reading position.
    Draft { draft_id: String },
}

impl TaskTabOrigin {
    /// The `CreateChatTask` source the first send names.
    fn source(&self) -> holt_proto::TaskSource {
        match self {
            Self::Legacy { doc_id } => holt_proto::TaskSource::LegacyChild {
                doc_id: doc_id.clone(),
            },
            Self::Draft { .. } => holt_proto::TaskSource::Root,
        }
    }

    /// The finished child document, for a continued record.
    pub(super) fn doc_id(&self) -> Option<&str> {
        match self {
            Self::Legacy { doc_id } => Some(doc_id.as_str()),
            Self::Draft { .. } => None,
        }
    }
}

/// One task tab. An entity: it owns the follow-up input and the transcript
/// and emits the intents; the shell holds the map (like `subagent_tabs`)
/// and the RPC paths.
pub(super) struct TaskTab {
    pub(super) state: Entity<AppState>,
    /// The root chat whose collection owns the task.
    pub(super) chat_id: String,
    pub(super) origin: TaskTabOrigin,
    /// The bound task — `None` until the first follow-up created it.
    pub(super) task_id: Option<String>,
    pub(super) title: SharedString,
    /// The tab's own input target: Enter here sends the task's message and
    /// nothing else. Never the main composer.
    pub(super) input: Entity<ComposerInput>,
    /// The tab's own staged path references — pasted or dropped paths that
    /// ride the next send as plain prompt text. Per tab, never shared with
    /// the main composer or another tab's draft.
    pub(super) staged_refs: Vec<crate::path_refs::PathRef>,
    transcript: Entity<Transcript>,
    /// A create/send/stop/continue RPC is in flight.
    pub(super) sending: bool,
    /// The last failed attempt's message, rendered beside a Retry when the
    /// attempt carried a first message (`pending`).
    pub(super) failure: Option<SharedString>,
    pub(super) pending: Option<TaskPending>,
    /// The share sheet (task 16): `Some` while the user edits a conclusion
    /// to hand the main agent. Holds the editable text; `None` once sent
    /// or cancelled.
    pub(super) share: Option<ShareSheet>,
    /// A freshly opened empty draft takes the keyboard focus on its first
    /// render (the window is in reach there, not at construction).
    focus_pending: bool,
    /// The event id this tab last reported read (task 15): a rendered,
    /// visible tab reads its task's latest event once, never per frame.
    read_marked: Option<String>,
    /// The controls strip (task 23): the task's pending approval,
    /// question, and conflicts, handled here.
    pub(super) controls: TaskControls,
    _input_events: Subscription,
}

/// The share sheet's editable draft (task 16): the conclusion the user is
/// about to hand the main agent, and whether the send is in flight.
pub(super) struct ShareSheet {
    pub(super) text: String,
    pub(super) sending: bool,
    pub(super) failure: Option<SharedString>,
    /// The requestId a retried share rides — the engine replays the
    /// original delivery under it instead of sending twice.
    pub(super) request_id: String,
    /// The sheet's own editable input.
    pub(super) input: Entity<ComposerInput>,
    /// The sheet's events (confirm on Enter, repaint on edit).
    pub(super) subscription: Option<Subscription>,
}

impl EventEmitter<TaskTabEvent> for TaskTab {}

impl TaskTab {
    /// Open a tab for a finished child record's conversation — bound when
    /// the record already continues, unbound otherwise.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        state: Entity<AppState>,
        chat_id: String,
        origin: TaskTabOrigin,
        task_id: Option<String>,
        title: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = if task_id.is_some() {
            t!("terminal_panel.task.input_placeholder")
        } else {
            t!("terminal_panel.task.opening_placeholder")
        };
        let input = cx.new(|cx| ComposerInput::new(placeholder, cx));
        let input_events = cx.subscribe(
            &input,
            |this: &mut Self, _, event: &ComposerInputEvent, cx| {
                match event {
                    ComposerInputEvent::Submitted => {
                        let text = this.input.read(cx).text().trim().to_string();
                        cx.emit(TaskTabEvent::Followup { text });
                    }
                    // Paths pasted into the tab's input stage on THIS tab.
                    ComposerInputEvent::PastedPaths(paths) => {
                        this.add_paths(paths.clone(), cx);
                    }
                    // The send button's enabled state reads the draft — a
                    // keystroke must repaint the footer or the button would
                    // stay a dead (listener-less) chip.
                    ComposerInputEvent::Edited | ComposerInputEvent::ViewportChanged => cx.notify(),
                    _ => {}
                }
            },
        );
        // The transcript source follows the bind state: the finished
        // document's own copy until the task exists (the record is ENDED —
        // eligibility is a precondition of the entry, so a frozen read is
        // exact), then the merged task view (prefix + own turns). A draft
        // has neither yet: its view key names a task no view holds, so it
        // renders empty until the first send binds the real one.
        let transcript = match (&origin, &task_id) {
            (_, Some(task_id)) => cx.new(|cx| {
                Transcript::for_task(state.clone(), chat_id.clone(), task_id.clone(), true, cx)
            }),
            (TaskTabOrigin::Legacy { doc_id }, None) => {
                cx.new(|cx| Transcript::for_doc(state.clone(), doc_id.clone(), false, cx))
            }
            (TaskTabOrigin::Draft { draft_id }, None) => cx.new(|cx| {
                Transcript::for_task(
                    state.clone(),
                    chat_id.clone(),
                    format!("draft-{draft_id}"),
                    true,
                    cx,
                )
            }),
        };
        Self {
            state,
            chat_id,
            origin,
            task_id,
            title: title.into(),
            input,
            staged_refs: Vec::new(),
            transcript,
            sending: false,
            failure: None,
            pending: None,
            share: None,
            focus_pending: false,
            read_marked: None,
            controls: TaskControls::new(cx),
            _input_events: input_events,
        }
    }

    /// The transcript body the right pane renders.
    pub(super) fn transcript(&self) -> Entity<Transcript> {
        self.transcript.clone()
    }

    /// Whether this tab is a side-chat draft that no send has bound yet.
    pub(super) fn is_unbound_draft(&self) -> bool {
        matches!(self.origin, TaskTabOrigin::Draft { .. }) && self.task_id.is_none()
    }

    /// Stage pasted or dropped paths on THIS tab (deduplicated, bound the
    /// way the composer binds them). They ride the next send as plain text.
    pub(super) fn add_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            match crate::path_refs::bind(&path) {
                Ok(reference) => {
                    crate::path_refs::push_unique(&mut self.staged_refs, reference);
                }
                Err(error) => {
                    tracing::debug!(path = %path.display(), %error, "a path dropped from a task tab")
                }
            }
        }
        cx.notify();
    }

    /// Drop one staged reference by its path.
    pub(super) fn unstage_ref(&mut self, path: &str, cx: &mut Context<Self>) {
        self.staged_refs
            .retain(|reference| reference.full_path() != path);
        cx.notify();
    }

    /// The message a send carries: the typed text with the staged
    /// references appended, the composer's own format.
    fn outbound_message(&self, cx: &App) -> String {
        let text = self.input.read(cx).text().trim().to_string();
        crate::path_refs::append_references(&text, &self.staged_refs)
    }

    /// The first follow-up created the task: re-key the tab, swap the
    /// transcript onto the merged task view, and reword the input. The
    /// caller pins the view (`watch_task_view`) and releases the doc feed.
    pub(super) fn bind_task(&mut self, task_id: String, cx: &mut Context<Self>) {
        if self.task_id.as_deref() == Some(task_id.as_str()) {
            return;
        }
        self.task_id = Some(task_id.clone());
        self.transcript = cx.new(|cx| {
            Transcript::for_task(self.state.clone(), self.chat_id.clone(), task_id, true, cx)
        });
        self.input.update(cx, |input, cx| {
            input.set_placeholder(t!("terminal_panel.task.input_placeholder"), cx)
        });
        cx.notify();
    }

    /// Retitle the tab (the first send of a draft names it).
    pub(super) fn set_title(&mut self, title: String, cx: &mut Context<Self>) {
        self.title = title.into();
        cx.notify();
    }

    /// Open the share sheet (task 16) on the task's latest reply — the
    /// editable conclusion. Only what the user confirms leaves the task.
    pub(super) fn open_share_sheet(&mut self, cx: &mut Context<Self>) {
        let latest = self
            .state
            .read(cx)
            .tasks
            .task_view(&self.chat_id, self.task_id.as_deref().unwrap_or_default())
            .map(|view| latest_reply_text(view.entries()))
            .unwrap_or_default();
        let input =
            cx.new(|cx| ComposerInput::new(t!("terminal_panel.task.share_placeholder"), cx));
        input.update(cx, |input, cx| input.set_text(&latest, cx));
        let subscription = cx.subscribe(
            &input,
            |this: &mut Self, _, event: &ComposerInputEvent, cx| match event {
                ComposerInputEvent::Submitted => {
                    let text = this.share.as_ref().map(|share| share.text.clone());
                    if let Some(text) = text {
                        cx.emit(TaskTabEvent::Share { text });
                    }
                }
                ComposerInputEvent::Edited => {
                    let text = this.share_input_text(cx);
                    if let Some(share) = this.share.as_mut() {
                        share.text = text;
                    }
                    cx.notify();
                }
                _ => {}
            },
        );
        self.share = Some(ShareSheet {
            text: latest,
            sending: false,
            failure: None,
            request_id: uuid::Uuid::new_v4().to_string(),
            input,
            subscription: Some(subscription),
        });
        cx.notify();
    }

    fn share_input_text(&self, cx: &App) -> String {
        self.share
            .as_ref()
            .map(|share| share.input.read(cx).text().trim().to_string())
            .unwrap_or_default()
    }

    /// Close the share sheet. `sent` clears the main composer's matching
    /// draft only when the sheet's send succeeded; a cancel leaves it.
    pub(super) fn close_share_sheet(&mut self, cx: &mut Context<Self>) {
        if let Some(mut share) = self.share.take() {
            share.subscription.take();
        }
        self.sending = false;
        cx.notify();
    }

    fn fail(&mut self, message: SharedString, cx: &mut Context<Self>) {
        self.sending = false;
        if let Some(share) = self.share.as_mut() {
            share.sending = false;
            share.failure = Some(message.clone());
        }
        self.failure = Some(message);
        cx.notify();
    }

    fn succeed(&mut self, cx: &mut Context<Self>) {
        self.sending = false;
        self.failure = None;
        // Clear the draft only when the input still holds the message that
        // just went out — text typed while the send was in flight (a
        // submission the in-flight guard defers) must survive the reply.
        // A stop/continue success (`pending` None) never touches the draft.
        let sent = self
            .pending
            .take()
            .map(|attempt| attempt.text().to_string());
        let clear = sent
            .as_ref()
            .is_some_and(|sent| self.outbound_message(cx).trim() == sent.trim());
        if clear {
            self.input.update(cx, |input, cx| input.set_text("", cx));
            // The references rode the message that just left.
            self.staged_refs.clear();
        }
        cx.notify();
    }
}

impl Render for TaskTab {
    /// The tab's footer: status line (phase / waiting reason / failure /
    /// the read-only note) over the input row (input · continue · stop ·
    /// send). The transcript above is rendered by the shell's surface arm.
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            window.focus(&self.input.focus_handle(cx), cx);
        }
        let theme = Theme::of(cx).clone();
        let view_supported = self.task_id.as_ref().is_none_or(|task_id| {
            self.state
                .read(cx)
                .tasks
                .task_view(&self.chat_id, task_id)
                .is_none_or(|view| !view.is_unsupported())
        });
        let row = self.task_id.as_ref().and_then(|task_id| {
            self.state
                .read(cx)
                .tasks
                .task_row(&self.chat_id, task_id)
                .cloned()
        });
        // A rendered tab IS the user reading the task: its latest event
        // reports read once per event (task 15). The command is
        // fire-and-forget; the frame it produces clears the unread dot.
        if let Some(row) = &row
            && row.summary.is_unread()
            && let Some(event) = &row.summary.event
            && self.read_marked.as_deref() != Some(event.id.as_str())
        {
            self.read_marked = Some(event.id.clone());
            let event_id = event.id.clone();
            let task_id = row.summary.task_id.clone();
            if let Some(engine) = self.state.read(cx).engine().cloned() {
                let chat_id = self.chat_id.clone();
                cx.spawn(async move |_, cx| {
                    let result = engine
                        .client()
                        .call(
                            methods::COMMAND_CHAT_TASK,
                            serde_json::json!({
                                "chatId": chat_id,
                                "requestId": uuid::Uuid::new_v4().to_string(),
                                "kind": "markRead",
                                "taskId": task_id,
                                "eventId": event_id,
                            }),
                        )
                        .await;
                    if let Err(error) = result {
                        tracing::debug!(%error, "a task's read cursor could not advance");
                    }
                    let _ = cx;
                })
                .detach();
            }
        }
        let list_error = self.task_id.as_ref().and_then(|_| {
            let list = self.state.read(cx).tasks.root_list(&self.chat_id)?;
            match list.status() {
                crate::shell::task_state::TaskListStatus::Failed(error) => Some(error.clone()),
                _ => None,
            }
        });
        // The controls strip reads the same frame (task 23): what the
        // task waits on the user for, and what is left of it.
        self.reconcile_controls(cx);
        self.settle_controls_focus(window, cx);

        let mut footer = div()
            .debug_selector(|| "task-tab-footer".into())
            .flex_none()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(theme.border)
            .px(px(10.0))
            .pt(px(6.0))
            .pb(px(8.0))
            .gap(px(6.0));

        // A failed attempt stands beside its Retry (the composer's shape):
        // the stored message resends under the original requestId.
        if let Some(failure) = self.failure.clone() {
            let retryable = self.pending.is_some();
            footer = footer.child(
                div()
                    .debug_selector(|| "task-tab-failure".into())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.danger.opacity(0.16))
                    .bg(theme.danger.opacity(0.05))
                    .px(px(8.0))
                    .py(px(5.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.danger_muted.opacity(0.9))
                    .child(
                        crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                            .size(px(12.0))
                            .flex_none(),
                    )
                    .child(div().min_w_0().flex_1().truncate().child(failure))
                    .when(retryable, |row| {
                        row.child(
                            div()
                                .id("task-tab-retry")
                                .debug_selector(|| "task-tab-retry".into())
                                .flex_none()
                                .rounded(px(6.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .cursor_pointer()
                                .text_color(theme.text_muted)
                                .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(TaskTabEvent::Resend);
                                }))
                                .child(t!("terminal_panel.task.retry")),
                        )
                    }),
            );
        }

        // The status line: the record's phase while bound, the read-only
        // note before the first follow-up mints the task.
        let status = match (&self.task_id, row.as_ref()) {
            (Some(_), Some(row)) => Some(status_line(row, list_error.as_deref(), &theme)),
            (Some(_), None) => {
                // No row yet: the honest state is the list's own posture —
                // a standing failure keeps its text (never a fake
                // "loading"), an unsupported watch says so, and a genuine
                // opening says loading.
                let failed = list_error.clone();
                let mut line = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(crate::typography::ui_rems(11.0));
                if let Some(error) = failed {
                    line = line
                        .debug_selector(|| "task-tab-list-error".into())
                        .text_color(theme.danger_muted.opacity(0.9))
                        .child(SharedString::from(error));
                } else if !view_supported {
                    line = line
                        .text_color(theme.text_faint)
                        .child(t!("terminal_panel.task.unsupported"));
                } else {
                    line = line
                        .text_color(theme.text_faint)
                        .child(t!("terminal_panel.task.loading"));
                }
                Some(line.into_any_element())
            }
            (None, _) => Some(
                div()
                    .debug_selector(|| "task-tab-readonly-note".into())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_faint)
                    .child(if self.is_unbound_draft() {
                        SharedString::from(t!("terminal_panel.task.draft_note").into_owned())
                    } else {
                        SharedString::from(t!("terminal_panel.task.readonly_prefix").into_owned())
                    })
                    .into_any_element(),
            ),
        };
        footer = footer.children(status);

        // The supplement status (task 23): what the user sent that no run
        // has read yet — a send is acknowledged as delivered before the
        // task reads it.
        footer = footer.children(row.as_ref().and_then(|row| supplement_line(row, &theme)));

        // The managed summary (task 24): what a managed task is to do and
        // how the user's check judges it — the one piece of task text the
        // list publishes. An independent discussion shows none.
        if let Some(summary) = row
            .as_ref()
            .and_then(|row| row.summary.managed_summary.as_ref())
        {
            footer = footer.child(managed_summary(summary, &theme));
        }

        // The controls strip (task 23): the task's pending gate, question,
        // or conflict, answered here — never through the main composer.
        footer = footer.children(self.render_task_controls(window, cx));

        // The share sheet (task 16): a cancelable, editable preview of the
        // conclusion. Only the confirmed text leaves the task — never the
        // discussion behind it — and a cancel changes nothing.
        let sheet_state = self.share.as_ref().map(|share| {
            (
                share.input.clone(),
                share.sending,
                share.failure.clone(),
                !share.text.trim().is_empty(),
            )
        });
        if let Some((share_input, share_sending, share_failure, share_has_text)) = sheet_state {
            let can_share = !share_sending && share_has_text;
            let mut sheet = div()
                .debug_selector(|| "task-share-sheet".into())
                .flex()
                .flex_col()
                .gap(px(6.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border)
                .bg(crate::theme::ink(0.02))
                .px(px(8.0))
                .py(px(6.0))
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.text_muted)
                        .child(t!("terminal_panel.task.share_title")),
                )
                .child(
                    div()
                        .id("task-share-input")
                        .debug_selector(|| "task-share-input".into())
                        .w_full()
                        .min_h(px(56.0))
                        .max_h(px(160.0))
                        .overflow_hidden()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(crate::theme::flatten(theme.input_glass_bg(), theme.bg))
                        .px(px(8.0))
                        .py(px(4.0))
                        .child(share_input.clone()),
                );
            if let Some(error) = share_failure {
                sheet = sheet.child(
                    div()
                        .debug_selector(|| "task-share-error".into())
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.danger_muted.opacity(0.9))
                        .child(error),
                );
            }
            sheet = sheet.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("task-share-cancel")
                            .debug_selector(|| "task-share-cancel".into())
                            .rounded(px(8.0))
                            .px(px(10.0))
                            .py(px(5.0))
                            .cursor_pointer()
                            .text_size(crate::typography::ui_rems(11.5))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(crate::theme::ink(0.06)).text_color(theme.text))
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.stop_propagation();
                                cx.emit(TaskTabEvent::ShareCancel);
                            }))
                            .child(t!("terminal_panel.task.share_cancel")),
                    )
                    .child(
                        div()
                            .id("task-share-confirm")
                            .debug_selector(|| "task-share-confirm".into())
                            .rounded(px(8.0))
                            .px(px(10.0))
                            .py(px(5.0))
                            .text_size(crate::typography::ui_rems(11.5))
                            .map(|btn| {
                                if can_share {
                                    btn.bg(theme.text)
                                        .text_color(theme.on_solid)
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                } else {
                                    btn.bg(crate::theme::ink(0.05)).text_color(theme.text_faint)
                                }
                            })
                            .when(can_share, |btn| {
                                btn.on_click(cx.listener(|this: &mut Self, _, _, cx| {
                                    cx.stop_propagation();
                                    let text = this
                                        .share
                                        .as_ref()
                                        .map(|share| share.text.clone())
                                        .unwrap_or_default();
                                    cx.emit(TaskTabEvent::Share { text });
                                }))
                            })
                            .child(t!("terminal_panel.task.share_confirm")),
                    ),
            );
            footer = footer.child(sheet);
        }

        // The staged references ride the next send; each is this tab's own.
        if !self.staged_refs.is_empty() {
            let refs = self.staged_refs.clone();
            footer = footer.child(
                div()
                    .debug_selector(|| "task-tab-refs".into())
                    .flex()
                    .flex_wrap()
                    .gap(px(4.0))
                    .children(refs.iter().enumerate().map(|(index, reference)| {
                        let path = reference.full_path();
                        div()
                            .id(("task-tab-ref", index))
                            .debug_selector(move || format!("task-tab-ref-{index}"))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border)
                            .px(px(6.0))
                            .py(px(2.0))
                            .text_size(crate::typography::ui_rems(10.5))
                            .text_color(theme.text_muted)
                            .child(reference.name())
                            .child(
                                div()
                                    .id(("task-tab-ref-remove", index))
                                    .cursor_pointer()
                                    .text_color(theme.text_faint)
                                    .hover(|s| s.text_color(theme.danger_muted))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.unstage_ref(&path, cx);
                                    }))
                                    .child("×"),
                            )
                    })),
            );
        }

        // The message watch's standing failure (the list side has its own
        // line above): the state layer keeps the rows readable beside it,
        // so the error is an addition, never a replacement — and the fresh
        // reset of the retry loop clears it.
        let view_error = self.task_id.as_ref().and_then(|task_id| {
            self.state
                .read(cx)
                .tasks
                .task_view(&self.chat_id, task_id)
                .and_then(|view| view.error().map(str::to_owned))
        });
        if let Some(error) = view_error {
            footer = footer.child(
                div()
                    .debug_selector(|| "task-tab-view-error".into())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.danger_muted.opacity(0.8))
                    .child(SharedString::from(error)),
            );
        }

        // The input row. An unsupported message watch (an old backend)
        // leaves no usable surface — the notice stands alone.
        if !view_supported {
            return footer.into_any_element();
        }
        let can_send = !self.sending && !self.outbound_message(cx).trim().is_empty();
        // A finished managed task waits for the user's check (task 24):
        // the input is "keep revising" (its send queues a rework pass) and
        // the button is "confirm done".
        let at_check = row
            .as_ref()
            .is_some_and(|row| row.summary.phase == TaskPhase::PendingCheck);
        if row.is_some() {
            let wanted: SharedString = if at_check {
                t!("terminal_panel.task.rework_placeholder").into()
            } else {
                t!("terminal_panel.task.input_placeholder").into()
            };
            self.input.update(cx, |input, cx| {
                if input.placeholder() != &wanted {
                    input.set_placeholder(wanted.clone(), cx);
                }
            });
        }
        let can_stop = row
            .as_ref()
            .is_some_and(|row| stop_offered(row.summary.phase));
        let can_continue = row
            .as_ref()
            .is_some_and(|row| continue_offered(row.summary.phase));
        // The share entry (task 16): a bound task's conclusion can be
        // handed to the main agent through the editable sheet.
        let can_share = self.task_id.is_some() && self.share.is_none() && !self.sending;
        footer = footer.child(
            div()
                .flex()
                .items_end()
                .gap(px(6.0))
                .child(
                    div()
                        .id("task-tab-input")
                        .debug_selector(|| "task-tab-input".into())
                        .flex_1()
                        .min_w_0()
                        .max_h(px(120.0))
                        .overflow_hidden()
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(crate::theme::flatten(theme.input_glass_bg(), theme.bg))
                        .px(px(8.0))
                        .py(px(4.0))
                        .child(self.input.clone()),
                )
                .when(can_share, |row| {
                    row.child(
                        div()
                            .id("task-tab-share")
                            .debug_selector(|| "task-tab-share".into())
                            .flex_none()
                            .size(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(crate::theme::ink(0.08)).text_color(theme.text))
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("terminal_panel.task.share_entry").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_share_sheet(cx);
                            }))
                            .child(crate::icons::icon(crate::icons::ARROW_UP_RIGHT).size(px(14.0))),
                    )
                })
                .when(can_continue, |row| {
                    row.child(
                        div()
                            .id("task-tab-continue")
                            .debug_selector(|| "task-tab-continue".into())
                            .flex_none()
                            .size(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(crate::theme::ink(0.08)).text_color(theme.text))
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("terminal_panel.task.continue").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.stop_propagation();
                                cx.emit(TaskTabEvent::Continue);
                            }))
                            .child(crate::icons::icon(crate::icons::PLAY).size(px(14.0))),
                    )
                })
                .when(at_check && !self.sending, |row| {
                    row.child(
                        div()
                            .id("task-tab-accept")
                            .debug_selector(|| "task-tab-accept".into())
                            .flex_none()
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .rounded(px(8.0))
                            .px(px(10.0))
                            .bg(theme.text)
                            .text_color(theme.on_solid)
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .text_size(crate::typography::ui_rems(11.5))
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("terminal_panel.task.accept_tooltip").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.stop_propagation();
                                cx.emit(TaskTabEvent::Accept);
                            }))
                            .child(t!("terminal_panel.task.accept")),
                    )
                })
                .when(can_stop, |row| {
                    row.child(
                        div()
                            .id("task-tab-stop")
                            .debug_selector(|| "task-tab-stop".into())
                            .flex_none()
                            .size(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .text_color(theme.text_muted)
                            .hover(|s| {
                                s.bg(theme.danger.opacity(0.12))
                                    .text_color(theme.danger_muted)
                            })
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("terminal_panel.task.stop").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.stop_propagation();
                                cx.emit(TaskTabEvent::Stop);
                            }))
                            .child(crate::icons::icon(crate::icons::STOP).size(px(14.0))),
                    )
                })
                .child(
                    div()
                        .id("task-tab-send")
                        .debug_selector(|| "task-tab-send".into())
                        .flex_none()
                        .size(px(28.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.0))
                        .map(|btn| {
                            if can_send {
                                btn.bg(theme.text)
                                    .text_color(theme.on_solid)
                                    .cursor_pointer()
                                    .hover(|s| s.opacity(0.9))
                            } else {
                                btn.bg(crate::theme::ink(0.05)).text_color(theme.text_faint)
                            }
                        })
                        .tooltip(|_, cx| {
                            cx.new(|_| {
                                crate::popover::TextTooltip(
                                    t!("conversation_transcript.common.send").into(),
                                )
                            })
                            .into()
                        })
                        .when(can_send, |btn| {
                            btn.on_click(cx.listener(|this: &mut Self, _, _, cx| {
                                cx.stop_propagation();
                                let text = this.input.read(cx).text().trim().to_string();
                                cx.emit(TaskTabEvent::Followup { text });
                            }))
                        }),
                ),
        );
        footer.into_any_element()
    }
}

/// Whether the stop button shows for a phase: anything with work that can
/// be withdrawn or cancelled — never the rest states (stop is idempotent
/// there, but an absent button cannot be mis-clicked).
fn stop_offered(phase: TaskPhase) -> bool {
    matches!(
        phase,
        TaskPhase::Waiting
            | TaskPhase::Running
            | TaskPhase::Stopping
            | TaskPhase::Reworking
            | TaskPhase::PendingCheck
            | TaskPhase::Reviewing
    )
}

/// Whether the continue button shows: the settled states the engine's
/// explicit continue reopens (idle is already open — the input IS the
/// continue).
fn continue_offered(phase: TaskPhase) -> bool {
    matches!(
        phase,
        TaskPhase::Stopped | TaskPhase::Failed | TaskPhase::Interrupted | TaskPhase::Passed
    )
}

/// One status line for the record's current phase: waiting reasons, the
/// failure's kept reason, and the interruption note — the honest state the
/// summary carries, never a generic "working".
fn status_line(row: &TaskListTask, list_error: Option<&str>, theme: &Theme) -> gpui::AnyElement {
    let summary = &row.summary;
    let mut line = div()
        .debug_selector(|| "task-tab-status".into())
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_size(crate::typography::ui_rems(11.0));
    // The access ceiling is part of the contract the tab renders: an
    // investigation task stays read-only, and the chip says so.
    // A managed development task says so (task 24): its writes wait on the
    // permission gate and its finished work waits for the user's check.
    let chip = |selector: &'static str, text: SharedString| {
        div()
            .debug_selector(move || selector.into())
            .flex_none()
            .rounded(px(5.0))
            .px(px(5.0))
            .py(px(1.0))
            .text_size(crate::typography::ui_rems(10.0))
            .text_color(theme.text_faint)
            .border_1()
            .border_color(theme.border)
            .child(text)
    };
    if summary.access == TaskAccess::Investigation {
        line = line.child(chip(
            "task-tab-readonly-chip",
            t!("terminal_panel.task.readonly").into(),
        ));
    } else if summary.managed {
        line = line.child(chip(
            "task-tab-managed-chip",
            t!("terminal_panel.task.managed").into(),
        ));
    }
    let (text, tone) = phase_copy(
        summary.phase,
        summary.waiting_for.as_ref(),
        summary.outcome.as_ref(),
    );
    let color = match tone {
        Tone::Muted => theme.text_faint,
        Tone::Active => theme.text_muted,
        Tone::Good => theme.success,
        Tone::Bad => theme.danger_muted,
    };
    line = line
        .child(div().size(px(5.0)).rounded_full().bg(color))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.text_muted)
                .child(text),
        );
    // The engine's own refusal for the root list (storage, transport)
    // stands beside the phase — commands built from a frame this stale
    // would be refused anyway.
    if let Some(error) = list_error {
        line = line.child(
            div()
                .debug_selector(|| "task-tab-list-error".into())
                .min_w_0()
                .flex_1()
                .truncate()
                .text_color(theme.danger_muted.opacity(0.8))
                .child(SharedString::from(error.to_owned())),
        );
    }
    line.into_any_element()
}

/// The task's supplement status (task 23: 查看补充状态): how many of the
/// user's sends stand delivered — acknowledged, persisted, and not yet read
/// by a run, which takes them at its next complete tool round or in the
/// follow-up turn. Nothing shows once every send was read.
fn supplement_line(row: &TaskListTask, theme: &Theme) -> Option<gpui::AnyElement> {
    let waiting = row.summary.inbox.delivered;
    (waiting > 0).then(|| {
        div()
            .debug_selector(|| "task-tab-supplements".into())
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(crate::typography::ui_rems(11.0))
            .text_color(theme.text_faint)
            .child(SharedString::from(
                t!("terminal_panel.task.supplements_waiting", count = waiting).into_owned(),
            ))
            .into_any_element()
    })
}

/// A managed task's published contract (task 24): the objective and the
/// acceptance criteria the user's check judges by.
fn managed_summary(summary: &holt_proto::ManagedSummary, theme: &Theme) -> gpui::AnyElement {
    div()
        .debug_selector(|| "task-tab-contract".into())
        .flex()
        .flex_col()
        .gap(px(2.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border)
        .bg(crate::theme::ink(0.02))
        .px(px(8.0))
        .py(px(6.0))
        .child(
            div()
                .text_size(crate::typography::ui_rems(11.0))
                .line_height(px(15.0))
                .text_color(theme.text_muted)
                .child(t!(
                    "terminal_panel.task.contract_objective",
                    objective = summary.objective.as_str()
                )),
        )
        .when(!summary.criteria.is_empty(), |block| {
            block
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(10.0))
                        .text_color(theme.text_faint)
                        .child(t!("terminal_panel.task.contract_criteria")),
                )
                .children(summary.criteria.iter().enumerate().map(|(ix, criterion)| {
                    div()
                        .debug_selector(move || format!("task-tab-criterion-{ix}"))
                        .text_size(crate::typography::ui_rems(10.5))
                        .line_height(px(14.0))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(format!("· {criterion}")))
                }))
        })
        .into_any_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Muted,
    Active,
    Good,
    Bad,
}

/// The phase's copy and tone; every waiting reason names itself. Shared
/// with the task list section (task 15), so a row and its tab never
/// disagree about what a phase reads as.
pub(super) fn phase_copy(
    phase: TaskPhase,
    waiting_for: Option<&TaskWaitReason>,
    outcome: Option<&TaskOutcome>,
) -> (SharedString, Tone) {
    match phase {
        TaskPhase::Idle => (
            t!("terminal_panel.task.phase.idle").into_owned().into(),
            Tone::Muted,
        ),
        TaskPhase::Waiting => (
            match waiting_for {
                Some(TaskWaitReason::Slot) => {
                    t!("terminal_panel.task.waiting.slot").into_owned().into()
                }
                Some(TaskWaitReason::Prerequisite { task_id }) => t!(
                    "terminal_panel.task.waiting.prerequisite",
                    task = task_id.as_str()
                )
                .into_owned()
                .into(),
                Some(TaskWaitReason::Approval) => t!("terminal_panel.task.waiting.approval")
                    .into_owned()
                    .into(),
                Some(TaskWaitReason::Conflict) => t!("terminal_panel.task.waiting.conflict")
                    .into_owned()
                    .into(),
                Some(TaskWaitReason::File { path }) => {
                    t!("terminal_panel.task.waiting.file", path = path.as_str())
                        .into_owned()
                        .into()
                }
                Some(TaskWaitReason::Question { .. }) => t!("terminal_panel.task.waiting.question")
                    .into_owned()
                    .into(),
                Some(TaskWaitReason::User) => {
                    t!("terminal_panel.task.waiting.user").into_owned().into()
                }
                None => t!("terminal_panel.task.waiting.unnamed")
                    .into_owned()
                    .into(),
            },
            Tone::Active,
        ),
        TaskPhase::Running => (
            t!("terminal_panel.task.phase.running").into_owned().into(),
            Tone::Active,
        ),
        TaskPhase::Stopping => (
            t!("terminal_panel.task.phase.stopping").into_owned().into(),
            Tone::Active,
        ),
        TaskPhase::Stopped => (
            t!("terminal_panel.task.phase.stopped").into_owned().into(),
            Tone::Muted,
        ),
        TaskPhase::Interrupted => (
            t!("terminal_panel.task.phase.interrupted")
                .into_owned()
                .into(),
            Tone::Bad,
        ),
        TaskPhase::PendingCheck => (
            t!("terminal_panel.task.phase.pending_check")
                .into_owned()
                .into(),
            Tone::Active,
        ),
        TaskPhase::Reviewing => (
            t!("terminal_panel.task.phase.reviewing")
                .into_owned()
                .into(),
            Tone::Active,
        ),
        TaskPhase::Reworking => (
            t!("terminal_panel.task.phase.reworking")
                .into_owned()
                .into(),
            Tone::Active,
        ),
        TaskPhase::Passed => (
            t!("terminal_panel.task.phase.passed").into_owned().into(),
            Tone::Good,
        ),
        TaskPhase::Failed => {
            let reason = match outcome {
                Some(TaskOutcome::Failed { reason, .. }) => reason.as_str(),
                _ => "",
            };
            (
                if reason.is_empty() {
                    t!("terminal_panel.task.phase.failed").into_owned().into()
                } else {
                    t!("terminal_panel.task.phase.failed_reason", reason = reason)
                        .into_owned()
                        .into()
                },
                Tone::Bad,
            )
        }
    }
}

// ----------------------------------------------------------------------
// Shell-side surface: open/locate the tab, the continue entry, and the
// RPC paths behind its events.
// ----------------------------------------------------------------------

impl Shell {
    /// Test seam: the Subagent surface showing `doc_id` (the tests close
    /// tabs by surface, like the ✕ does).
    #[cfg(test)]
    pub(super) fn subagent_surface_for_doc(&self, doc_id: &str) -> RightSurface {
        let (&id, _) = self
            .subagent_tabs
            .iter()
            .find(|(_, tab)| tab.doc_id == doc_id)
            .expect("the subagent tab");
        RightSurface::Subagent(id)
    }

    /// The Subagent tab's engine-verified continue entry: rendered only
    /// when the record is offered (`continuable`), carrying the bound task
    /// when one exists. The label is one click either way — open the
    /// conversation.
    pub(super) fn render_subagent_continue_entry(
        &mut self,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let theme = Theme::of(cx).clone();
        let tab = self.subagent_tabs.get(&id)?;
        let chat_id = tab.chat_id.clone();
        let doc_id = tab.doc_id.clone();
        let title = tab.title.to_string();
        let list = self.state.read(cx).tasks.root_list(&chat_id)?;
        // No frame yet, or an old backend: hide the entry — the plain
        // read-only tab stands (§3.8: 旧后端不支持时隐藏未提供的操作).
        if list.frame().is_none() || list.is_unsupported() {
            return None;
        }
        let entry = self
            .state
            .read(cx)
            .tasks
            .continuable_doc(&chat_id, &doc_id)?;
        let bound = entry.task_id.clone();
        let access = entry.access;
        let label: SharedString = SharedString::from(t!("terminal_panel.task.continue_entry"));
        Some(
            div()
                .debug_selector(|| "task-continue-entry".into())
                .flex_none()
                .h(px(36.0))
                .px(px(10.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id("task-continue-button")
                        .debug_selector(|| "task-continue-button".into())
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(8.0))
                        .px(px(10.0))
                        .py(px(5.0))
                        .cursor_pointer()
                        .border_1()
                        .border_color(theme.border)
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_muted)
                        .bg(crate::theme::ink(0.02))
                        .hover(|s| {
                            s.bg(crate::theme::ink(0.06))
                                .text_color(theme.text)
                                .border_color(theme.border_strong)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.add_task_surface(
                                chat_id.clone(),
                                doc_id.clone(),
                                bound.clone(),
                                title.clone(),
                                cx,
                            );
                        }))
                        .child(crate::icons::icon(crate::icons::CHAT_ROUND_LINE).size(px(13.0)))
                        .child(div().child(label)),
                )
                .when(access == TaskAccess::Investigation, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(crate::typography::ui_rems(10.5))
                            .text_color(theme.text_faint)
                            .child(t!("terminal_panel.task.readonly")),
                    )
                })
                .into_any_element(),
        )
    }

    /// Open — or return to — the one task tab for `doc_id`. A bound entry
    /// binds (or confirms) the tab's task; an unbound one opens in the
    /// read-only-prefix stage.
    pub(super) fn add_task_surface(
        &mut self,
        chat_id: String,
        doc_id: String,
        bound_task: Option<String>,
        title: String,
        cx: &mut Context<Self>,
    ) {
        // The chip lives in the conversation column's host row — the pane
        // it opens into may still be closed.
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        if let Some((&id, existing)) = self
            .task_tabs
            .iter()
            .find(|(_, tab)| tab.read(cx).origin.doc_id() == Some(doc_id.as_str()))
        {
            let needs_bind = existing.read(cx).task_id.is_none() && bound_task.is_some();
            self.set_right_active(RightSurface::Task(id), cx);
            if needs_bind {
                self.bind_task_tab(id, bound_task.expect("checked above"), cx);
            }
            return;
        }
        self.task_seq += 1;
        let id = self.task_seq;
        let state = self.state.clone();
        let doc_id_for_tab = doc_id.clone();
        let tab = cx.new(|cx| {
            TaskTab::new(
                state,
                chat_id.clone(),
                TaskTabOrigin::Legacy {
                    doc_id: doc_id_for_tab.clone(),
                },
                bound_task.clone(),
                title.clone(),
                cx,
            )
        });
        self.register_task_tab(id, tab, cx);
        match bound_task {
            Some(task_id) => self.bind_task_tab(id, task_id, cx),
            None => {
                // The unbound stage reads the finished document's own copy;
                // make sure a feed is alive (single-flight — the Subagent
                // tab usually holds it already; the frozen blob path is
                // superseded by a live replay of the same ended record).
                self.state
                    .update(cx, |s, cx| s.watch_subagent_doc(doc_id.clone(), cx));
            }
        }
        self.set_right_active(RightSurface::Task(id), cx);
    }

    /// Open a NEW side-chat draft from the main chat (task 14): every call
    /// is another peer tab — a local draft identity keeps unsent tabs
    /// apart until the first send binds the engine's task. With `initial`,
    /// the text (a `/side <content>` directive's body) seeds the draft and
    /// submits at once; without it, an empty draft opens and nothing is
    /// sent (空白草稿不产生模型请求). Returns the surface id.
    pub(super) fn add_side_surface(
        &mut self,
        chat_id: String,
        initial: Option<String>,
        cx: &mut Context<Self>,
    ) -> u64 {
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        self.task_seq += 1;
        let id = self.task_seq;
        let state = self.state.clone();
        let draft_id = uuid::Uuid::new_v4().to_string();
        let title = t!("terminal_panel.task.side_chat_title").into_owned();
        let tab = cx.new(|cx| {
            TaskTab::new(
                state,
                chat_id,
                TaskTabOrigin::Draft { draft_id },
                None,
                title,
                cx,
            )
        });
        self.register_task_tab(id, tab.clone(), cx);
        self.set_right_active(RightSurface::Task(id), cx);
        // An empty draft opens focused and ready to type (on its first
        // render, when a window is in reach); a seeded one submits at once.
        tab.update(cx, |tab, cx| match initial.clone() {
            Some(initial) => {
                tab.input
                    .update(cx, |input, cx| input.set_text(&initial, cx));
                cx.emit(TaskTabEvent::Followup { text: initial });
            }
            None => tab.focus_pending = true,
        });
        id
    }

    /// The tab already showing `task_id` under `chat_id`, when one is open.
    pub(super) fn task_tab_for(
        &self,
        chat_id: &str,
        task_id: &str,
        cx: &App,
    ) -> Option<(u64, Entity<TaskTab>)> {
        self.task_tabs.iter().find_map(|(id, tab)| {
            let tab_ref = tab.read(cx);
            (tab_ref.chat_id == chat_id && tab_ref.task_id.as_deref() == Some(task_id))
                .then(|| (*id, tab.clone()))
        })
    }

    /// Open (or return to) the tab of an existing task — the task list's
    /// "locate" path. Locating never steals the keyboard focus
    /// (点击定位原标签，不抢焦点): the tab activates in the pane and the
    /// pane opens, but whoever holds the focus keeps it.
    pub(super) fn locate_task_surface(
        &mut self,
        chat_id: String,
        task_id: String,
        title: String,
        access: holt_proto::TaskAccess,
        cx: &mut Context<Self>,
    ) {
        let _ = access;
        if let Some((id, _)) = self.task_tab_for(&chat_id, &task_id, cx) {
            if !self.right_pane_open(cx) {
                self.toggle_right_pane(cx);
            }
            self.set_right_active(RightSurface::Task(id), cx);
            return;
        }
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        self.task_seq += 1;
        let id = self.task_seq;
        let state = self.state.clone();
        // A legacy continuation's prefix rides its document; a side chat's
        // view is its own turns alone.
        let doc_id = self
            .state
            .read(cx)
            .tasks
            .task_row(&chat_id, &task_id)
            .and_then(|row| match &row.summary.source {
                holt_proto::TaskSource::LegacyChild { doc_id } => Some(doc_id.clone()),
                _ => None,
            });
        let origin = match &doc_id {
            Some(doc_id) => TaskTabOrigin::Legacy {
                doc_id: doc_id.clone(),
            },
            None => TaskTabOrigin::Draft {
                draft_id: uuid::Uuid::new_v4().to_string(),
            },
        };
        let tab = cx.new(|cx| TaskTab::new(state, chat_id, origin, Some(task_id), title, cx));
        self.register_task_tab(id, tab, cx);
        self.set_right_active(RightSurface::Task(id), cx);
        let task_id = self.task_tabs[&id]
            .read(cx)
            .task_id
            .clone()
            .expect("bound above");
        self.bind_task_tab(id, task_id, cx);
    }

    /// Wire a freshly built tab into the shell's maps and the strip.
    fn register_task_tab(&mut self, id: u64, tab: Entity<TaskTab>, cx: &mut Context<Self>) {
        let events = cx.subscribe(
            &tab,
            |this: &mut Self, tab: Entity<TaskTab>, event: &TaskTabEvent, cx| {
                // The subscription hands back the entity; the maps are keyed
                // by surface id.
                let Some((&id, _)) = this
                    .task_tabs
                    .iter()
                    .find(|(_, registered)| **registered == tab)
                else {
                    return;
                };
                this.on_task_tab_event(id, event, cx);
            },
        );
        self.task_tabs.insert(id, tab);
        self.task_tab_subs.insert(id, events);
        let key = self.panel_key(cx);
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::Task(id));
    }

    /// Re-key a tab onto its task: pin the merged message view, swap the
    /// transcript, and release the document feed if nothing else shows it.
    pub(super) fn bind_task_tab(&mut self, id: u64, task_id: String, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        let (chat_id, doc_id) = {
            let tab = tab.read(cx);
            (tab.chat_id.clone(), tab.origin.doc_id().map(str::to_owned))
        };
        self.state.update(cx, |s, cx| {
            s.watch_task_view(chat_id.clone(), task_id.clone(), cx)
        });
        tab.update(cx, |tab, cx| tab.bind_task(task_id, cx));
        if let Some(doc_id) = doc_id {
            self.release_doc_feed(&doc_id, cx);
        }
        cx.notify();
    }

    /// Whether any open surface still needs the document's transcript
    /// feed: the Subagent tab that shows it, or a task tab still in its
    /// unbound stage (whose prefix rides the doc's copy until the task
    /// binds).
    pub(super) fn doc_feed_needed(&self, doc_id: &str, cx: &App) -> bool {
        self.subagent_tabs.values().any(|tab| tab.doc_id == doc_id)
            || self.task_tabs.iter().any(|(_, tab)| {
                let tab = tab.read(cx);
                tab.origin.doc_id() == Some(doc_id) && tab.task_id.is_none()
            })
    }

    /// Drop the document's transcript feed unless another open surface
    /// still shows it.
    fn release_doc_feed(&mut self, doc_id: &str, cx: &mut Context<Self>) {
        if self.doc_feed_needed(doc_id, cx) {
            return;
        }
        let doc_id = doc_id.to_string();
        self.state
            .update(cx, |s, _| s.unwatch_subagent_doc(&doc_id));
    }

    fn on_task_tab_event(&mut self, id: u64, event: &TaskTabEvent, cx: &mut Context<Self>) {
        match event {
            TaskTabEvent::Followup { text } => self.send_task_followup(id, text.clone(), cx),
            TaskTabEvent::Stop => self.stop_task_tab(id, cx),
            TaskTabEvent::Continue => self.continue_task_tab(id, cx),
            TaskTabEvent::Resend => self.resend_task(id, cx),
            TaskTabEvent::Share { text } => self.share_task_conclusion(id, text.clone(), cx),
            TaskTabEvent::ShareCancel => {
                if let Some(tab) = self.task_tabs.get(&id).cloned() {
                    tab.update(cx, |tab, cx| tab.close_share_sheet(cx));
                }
            }
            TaskTabEvent::Decide { decision } => {
                self.decide_task(id, decision.clone(), cx);
            }
            TaskTabEvent::Accept => self.run_task_command(id, "acceptCheck", None, cx),
        }
    }

    /// A verdict off a task tab's controls strip (task 23): ONE request
    /// naming THIS task — and, for an approval, its current run — sent
    /// only while the strip still shows the item it was pressed on (a
    /// spent card sends nothing). The reply lands on the strip only if it
    /// still shows that item: one that outlived its item is dropped, so
    /// it can neither settle nor fail whatever the strip shows now.
    fn decide_task(&mut self, id: u64, decision: Decision, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        let (chat_id, task_id) = {
            let tab = tab.read(cx);
            if !tab.shows_decision(&decision) {
                return;
            }
            (tab.chat_id.clone(), tab.task_id.clone())
        };
        let Some(task_id) = task_id else {
            return;
        };
        let engine = match self.task_engine(cx) {
            Ok(engine) => engine,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.controls_fail(message, cx));
                return;
            }
        };
        let Some(row) = self.state.read(cx).tasks.task_row(&chat_id, &task_id) else {
            tab.update(cx, |tab, cx| {
                tab.controls_fail(
                    SharedString::from(t!("terminal_panel.task.list_not_ready")),
                    cx,
                )
            });
            return;
        };
        let target = super::task_controls::Target {
            chat_id,
            task_id,
            run_id: row.summary.run_id.clone(),
            revision: row.summary.revision,
        };
        let (method, params) = super::task_controls::decision_params(
            &decision,
            &target,
            &uuid::Uuid::new_v4().to_string(),
        );
        tab.update(cx, |tab, cx| {
            tab.controls.sending = true;
            cx.notify();
        });
        cx.spawn(async move |this, cx| {
            let settled = engine
                .client()
                .call(method, params)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.task_tabs.get(&id).cloned() {
                    tab.update(cx, |tab, cx| tab.controls_settled(&decision, settled, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The model pieces a task send rides, resolved the way a turn send
    /// resolves its own — the same picker pair the main composer would use.
    fn task_model_pieces(&self, cx: &App) -> Result<ModelPieces, SharedString> {
        let pickers = self.composer.read(cx).pickers().clone();
        let resolved = pickers.read(cx).resolved(cx);
        let provider = resolved.provider.ok_or_else(|| {
            SharedString::from(t!("composer_input.failure.configure_provider").into_owned())
        })?;
        let model = resolved.model.ok_or_else(|| {
            SharedString::from(t!("composer_input.failure.choose_model").into_owned())
        })?;
        Ok(ModelPieces {
            provider: provider.0,
            model,
            reasoning: resolved.reasoning,
        })
    }

    fn task_engine(&self, cx: &App) -> Result<crate::state::EngineHandle, SharedString> {
        self.state
            .read(cx)
            .engine()
            .cloned()
            .ok_or_else(|| SharedString::from(crate::state::engine_not_connected().into_owned()))
    }

    /// The follow-up submit: unbound, the first message CREATES the task
    /// (a continued record or a side-chat draft — the source follows the
    /// tab's origin); bound, a deduplicated supplement. Both keep the draft
    /// until the RPC settles and store the attempt for the verbatim retry.
    fn send_task_followup(&mut self, id: u64, _text: String, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        let (text, origin, chat_id, title, task_id) = {
            let tab = tab.read(cx);
            (
                tab.outbound_message(cx),
                tab.origin.clone(),
                tab.chat_id.clone(),
                tab.title.to_string(),
                tab.task_id.clone(),
            )
        };
        if text.trim().is_empty() || tab.read(cx).sending {
            return;
        }
        let engine = match self.task_engine(cx) {
            Ok(engine) => engine,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.fail(message, cx));
                return;
            }
        };
        let pieces = match self.task_model_pieces(cx) {
            Ok(pieces) => pieces,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.fail(message, cx));
                return;
            }
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        match task_id {
            None => {
                // A side-chat draft takes its name from its first message;
                // a continued record keeps the finished child's title.
                let title = match &origin {
                    TaskTabOrigin::Draft { .. } => {
                        let derived = title_from_message(&text);
                        tab.update(cx, |tab, cx| tab.set_title(derived.clone(), cx));
                        derived
                    }
                    TaskTabOrigin::Legacy { .. } => title,
                };
                tab.update(cx, |tab, _| {
                    tab.sending = true;
                    tab.pending = Some(TaskPending::Create {
                        request_id: request_id.clone(),
                        text: text.clone(),
                    });
                });
                let params = create_params(&chat_id, &request_id, &origin, &title, &text, &pieces);
                self.dispatch_task_rpc(id, engine, methods::CREATE_CHAT_TASK, params, true, cx);
            }
            Some(task_id) => {
                let Some(revision) = self
                    .state
                    .read(cx)
                    .tasks
                    .task_row(&chat_id, &task_id)
                    .map(|row| row.summary.revision)
                else {
                    tab.update(cx, |tab, cx| {
                        tab.fail(
                            SharedString::from(t!("terminal_panel.task.list_not_ready")),
                            cx,
                        )
                    });
                    return;
                };
                tab.update(cx, |tab, _| {
                    tab.sending = true;
                    tab.pending = Some(TaskPending::Send {
                        request_id: request_id.clone(),
                        text: text.clone(),
                    });
                });
                let params = command_params(
                    &chat_id,
                    &request_id,
                    "send",
                    &task_id,
                    revision,
                    Some(&pieces),
                    Some(&text),
                );
                self.dispatch_task_rpc(id, engine, methods::COMMAND_CHAT_TASK, params, false, cx);
            }
        }
    }

    /// The failure notice's Retry: the stored message goes out under the
    /// SAME requestId (the engine replays the original receipt on a
    /// landed-but-unacknowledged attempt); the revision re-reads fresh — a
    /// stale-target attempt was refused before anything moved, so nothing
    /// to replay exists yet.
    fn resend_task(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        let Some(pending) = tab.read(cx).pending.clone() else {
            return;
        };
        if tab.read(cx).sending {
            return;
        }
        let engine = match self.task_engine(cx) {
            Ok(engine) => engine,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.fail(message, cx));
                return;
            }
        };
        let request_id = pending.request_id().to_string();
        let text = pending.text().to_string();
        let pieces = match self.task_model_pieces(cx) {
            Ok(pieces) => pieces,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.fail(message, cx));
                return;
            }
        };
        match pending {
            TaskPending::Create { .. } => {
                let (chat_id, origin, title) = {
                    let tab = tab.read(cx);
                    (
                        tab.chat_id.clone(),
                        tab.origin.clone(),
                        tab.title.to_string(),
                    )
                };
                let params = create_params(&chat_id, &request_id, &origin, &title, &text, &pieces);
                self.dispatch_task_rpc(id, engine, methods::CREATE_CHAT_TASK, params, true, cx);
            }
            TaskPending::Send { .. } => {
                let Some(task_id) = tab.read(cx).task_id.clone() else {
                    return;
                };
                let chat_id = tab.read(cx).chat_id.clone();
                let Some(revision) = self
                    .state
                    .read(cx)
                    .tasks
                    .task_row(&chat_id, &task_id)
                    .map(|row| row.summary.revision)
                else {
                    tab.update(cx, |tab, cx| {
                        tab.fail(
                            SharedString::from(t!("terminal_panel.task.list_not_ready")),
                            cx,
                        )
                    });
                    return;
                };
                let params = command_params(
                    &chat_id,
                    &request_id,
                    "send",
                    &task_id,
                    revision,
                    Some(&pieces),
                    Some(&text),
                );
                tab.update(cx, |tab, _| tab.sending = true);
                self.dispatch_task_rpc(id, engine, methods::COMMAND_CHAT_TASK, params, false, cx);
            }
        }
    }

    /// The share sheet's confirm (task 16): ONE `share` command naming
    /// THIS task and the edited text. The attempt keeps its requestId, so a
    /// retry after a lost reply replays the engine's original delivery
    /// instead of sending the conclusion twice. The main composer's draft
    /// is never touched.
    fn share_task_conclusion(&mut self, id: u64, text: String, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        let Some(task_id) = tab.read(cx).task_id.clone() else {
            return;
        };
        let sending = tab
            .read(cx)
            .share
            .as_ref()
            .is_none_or(|share| share.sending);
        if sending || text.trim().is_empty() {
            return;
        }
        let engine = match self.task_engine(cx) {
            Ok(engine) => engine,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.fail(message, cx));
                return;
            }
        };
        // The main chat's own configuration sends the conclusion — no
        // model pieces ride the share.
        let chat_id = tab.read(cx).chat_id.clone();
        let Some(revision) = self
            .state
            .read(cx)
            .tasks
            .task_row(&chat_id, &task_id)
            .map(|row| row.summary.revision)
        else {
            tab.update(cx, |tab, cx| {
                tab.fail(
                    SharedString::from(t!("terminal_panel.task.list_not_ready")),
                    cx,
                )
            });
            return;
        };
        let request_id = tab
            .read(cx)
            .share
            .as_ref()
            .map(|share| share.request_id.clone())
            .unwrap_or_default();
        tab.update(cx, |tab, _| {
            tab.sending = true;
            if let Some(share) = tab.share.as_mut() {
                share.sending = true;
                share.failure = None;
                share.text = text.clone();
            }
        });
        let params = command_params(
            &chat_id,
            &request_id,
            "share",
            &task_id,
            revision,
            None,
            Some(&text),
        );
        self.dispatch_task_rpc(id, engine, methods::COMMAND_CHAT_TASK, params, false, cx);
    }

    /// The tab's stop: ONE command naming THIS task. Closing the tab or
    /// the pane never reaches here.
    fn stop_task_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        self.run_task_command(id, "stop", None, cx);
    }

    /// The tab's continue: reopen the settled record under the currently
    /// picked model.
    fn continue_task_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        let pieces = match self.task_model_pieces(cx) {
            Ok(pieces) => pieces,
            Err(message) => {
                if let Some(tab) = self.task_tabs.get(&id).cloned() {
                    tab.update(cx, |tab, cx| tab.fail(message, cx));
                }
                return;
            }
        };
        self.run_task_command(id, "continue", Some(pieces), cx);
    }

    /// Shared stop/continue plumbing: resolve task + revision, send the
    /// command, surface the refusal on the tab.
    fn run_task_command(
        &mut self,
        id: u64,
        kind: &'static str,
        model_pieces: Option<ModelPieces>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        if tab.read(cx).sending {
            return;
        }
        let engine = match self.task_engine(cx) {
            Ok(engine) => engine,
            Err(message) => {
                tab.update(cx, |tab, cx| tab.fail(message, cx));
                return;
            }
        };
        let Some(task_id) = tab.read(cx).task_id.clone() else {
            return;
        };
        let chat_id = tab.read(cx).chat_id.clone();
        let Some(revision) = self
            .state
            .read(cx)
            .tasks
            .task_row(&chat_id, &task_id)
            .map(|row| row.summary.revision)
        else {
            tab.update(cx, |tab, cx| {
                tab.fail(
                    SharedString::from(t!("terminal_panel.task.list_not_ready")),
                    cx,
                )
            });
            return;
        };
        let params = command_params(
            &chat_id,
            &uuid::Uuid::new_v4().to_string(),
            kind,
            &task_id,
            revision,
            model_pieces.as_ref(),
            None,
        );
        tab.update(cx, |tab, _| tab.sending = true);
        self.dispatch_task_rpc(id, engine, methods::COMMAND_CHAT_TASK, params, false, cx);
    }

    /// One task RPC in flight. `creates` marks the create (the reply binds
    /// the tab); every reply clears the attempt and the failure, every
    /// error lands on the tab with the attempt kept for retry.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_task_rpc(
        &mut self,
        id: u64,
        engine: crate::state::EngineHandle,
        method: &'static str,
        params: serde_json::Value,
        creates: bool,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            let _ = this.update(cx, |this, cx| {
                let Some(tab) = this.task_tabs.get(&id).cloned() else {
                    return;
                };
                match result {
                    Ok(value) => {
                        if creates {
                            let Some(task_id) = value
                                .get("taskId")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                            else {
                                tab.update(cx, |tab, cx| {
                                    tab.fail(
                                        SharedString::from(t!(
                                            "terminal_panel.task.reply_malformed"
                                        )),
                                        cx,
                                    )
                                });
                                return;
                            };
                            this.bind_task_tab(id, task_id, cx);
                        }
                        tab.update(cx, |tab, cx| {
                            let share_sent = tab.share.as_ref().is_some_and(|share| share.sending);
                            tab.succeed(cx);
                            // A share that landed closes its sheet; the
                            // message it sent is the main chat's now.
                            if share_sent {
                                tab.close_share_sheet(cx);
                            }
                        });
                    }
                    Err(error) => {
                        let message: SharedString = error.to_string().into();
                        tab.update(cx, |tab, cx| tab.fail(message, cx));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// The model pieces a task send rides, resolved at send time — the engine
/// resolves the key from the provider pair.
#[derive(Debug, Clone)]
struct ModelPieces {
    provider: String,
    model: String,
    reasoning: Option<holt_proto::ReasoningLevel>,
}

impl ModelPieces {
    fn apply(&self, params: &mut serde_json::Value) {
        params["provider"] = serde_json::Value::String(self.provider.clone());
        params["model"] = serde_json::Value::String(self.model.clone());
        if let Some(level) = self.reasoning
            && let Some(value) = serde_json::to_value(level).ok()
        {
            params["reasoning"] = value;
        }
    }
}

/// The latest assistant reply of a task view — the conclusion the share
/// sheet opens on (the user edits it before anything leaves the task).
pub(super) fn latest_reply_text(entries: &[holt_doc::SessionMessageEntry]) -> String {
    entries
        .iter()
        .rev()
        .find(|entry| entry.role == holt_doc::MessageRole::Assistant)
        .map(|entry| {
            entry
                .parts
                .iter()
                .filter_map(|part| match part {
                    holt_doc::MessagePart::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The list label a first send gives a side-chat draft: its first
/// non-empty line, bounded — the title the strip and the task list show.
pub(super) fn title_from_message(message: &str) -> String {
    let line = message
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut chars = line.chars();
    let title: String = chars.by_ref().take(48).collect();
    if chars.next().is_some() {
        format!("{title}…")
    } else {
        title
    }
}

/// One `CreateChatTask` params object: the source the tab's origin names
/// (`legacyChild` for a continued record, `root` for a side-chat draft),
/// the first message, and the model pieces.
fn create_params(
    chat_id: &str,
    request_id: &str,
    origin: &TaskTabOrigin,
    title: &str,
    message: &str,
    pieces: &ModelPieces,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "chatId": chat_id,
        "requestId": request_id,
        "source": serde_json::to_value(origin.source()).expect("a task source serializes"),
        "message": message,
        "title": title,
        "criteria": [],
    });
    pieces.apply(&mut params);
    params
}

/// One `CommandChatTask` params object: the tagged action rides flat
/// beside `chatId`/`requestId` (the shape the request flattens). `None`
/// model pieces leave the fields out — `stop` carries none.
fn command_params(
    chat_id: &str,
    request_id: &str,
    kind: &'static str,
    task_id: &str,
    target_revision: u32,
    pieces: Option<&ModelPieces>,
    payload: Option<&str>,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "chatId": chat_id,
        "requestId": request_id,
        "kind": kind,
        "taskId": task_id,
        "targetRevision": target_revision,
    });
    if let Some(payload) = payload {
        params["payload"] = serde_json::Value::String(payload.to_owned());
    }
    if let Some(pieces) = pieces {
        pieces.apply(&mut params);
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::shell::task_state::TaskViewKey;
    use crate::watch_coordinator::WatchCoordinator;
    use gpui::App;
    use holt_doc::{MessageRole, TranscriptFrame};
    use holt_proto::TaskPhase;

    pub(super) use crate::shell::task_test_support::support::*;
    // ------------------------------------------------------------------
    // AC-1: two follow-ups, close the last tab, reopen — the original
    // investigation and both follow-ups come back on the same tab, and the
    // parent transcript is untouched throughout.
    // ------------------------------------------------------------------

    #[gpui::test]
    fn orchestration_continue_ui_two_followups_survive_close_and_reopen(cx: &mut TestAppContext) {
        with_harness(cx, |harness, cx| {
            // The parent transcript holds the finished call; the finished
            // child document holds the investigation. Both feed through
            // real watch streams.
            let parent_reset = reset_frame(vec![
                entry("p1", MessageRole::User, "Investigate the module"),
                entry("p2", MessageRole::Assistant, "Parent done"),
            ]);
            harness.engine.push_doc(CHAT, parent_reset);
            let doc_reset = reset_frame(vec![
                entry("d1", MessageRole::User, "Investigate the module"),
                entry(
                    "d2",
                    MessageRole::Assistant,
                    "Findings: samples live in auth",
                ),
            ]);
            harness.engine.push_doc(DOC, doc_reset);
            pump(harness, cx);
            let parent_before = parent_ids(harness, cx);
            assert_eq!(parent_before, ["p1", "p2"]);

            // The finished record's tab: the frozen read.
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    DOC.into(),
                    "Inspect module".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            assert!(
                harness.engine.opens(DOC) >= 1,
                "the doc feed opened for the tab"
            );

            // The engine's task list offers the record: the continue entry
            // renders.
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 0, vec![], vec![unbound_continuable(DOC)]),
            );
            pump(harness, cx);
            let entry_bounds = cx.debug_bounds("task-continue-button");
            assert!(
                entry_bounds.is_some(),
                "the engine-verified continue entry renders on the Subagent tab"
            );

            // Click continue: the task tab opens in its unbound stage.
            cx.simulate_click(entry_bounds.unwrap().center(), Default::default());
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert!(shell.right_pane_open(cx));
                assert!(
                    matches!(shell.resolved_right_active(cx), RightSurface::Task(_)),
                    "the task tab is the active surface: {:?}",
                    shell.resolved_right_active(cx)
                );
            });
            assert_eq!(
                harness.engine.opens(&format!("{CHAT}\u{0}{TASK}")),
                0,
                "no task message watch before the first follow-up creates the task"
            );

            // The first follow-up: typed into the TAB's input, submitted
            // with Enter — the tab's own send path, never the main chat's.
            let input_bounds = cx.debug_bounds("task-tab-input");
            assert!(
                input_bounds.is_some(),
                "the eligible record's tab offers an input"
            );
            cx.simulate_click(input_bounds.unwrap().center(), Default::default());
            pump(harness, cx);
            let tab_id = harness.shell.update(cx, |shell, cx| {
                let (&id, _) = shell
                    .task_tabs
                    .iter()
                    .find(|(_, tab)| tab.read(cx).origin.doc_id() == Some(DOC))
                    .expect("the task tab exists");
                let input = shell.task_tabs[&id].read(cx).input.clone();
                input.update(cx, |input, cx| {
                    input.set_text("Which samples did you use?", cx)
                });
                id
            });
            cx.simulate_keystrokes("enter");
            pump(harness, cx);

            // The create call: the engine-verified first send.
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(creates[0]["chatId"], CHAT);
            assert_eq!(creates[0]["source"]["kind"], "legacyChild");
            assert_eq!(creates[0]["source"]["docId"], DOC);
            assert_eq!(creates[0]["message"], "Which samples did you use?");
            assert_eq!(creates[0]["provider"], "openai");
            assert_eq!(creates[0]["model"], "openai/gpt-5.4");
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "the task send must not touch the main chat's queue"
            );

            // The reply bound the tab: the merged message watch opened.
            assert_eq!(
                harness.engine.opens(&format!("{CHAT}\u{0}{TASK}")),
                1,
                "the bound tab watches its task's messages"
            );
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&tab_id].read(cx);
                assert_eq!(tab.task_id.as_deref(), Some(TASK));
                assert!(!tab.sending);
                assert!(tab.failure.is_none());
            });

            // The first turn lands: prefix + ask + reply.
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    entry("d1", MessageRole::User, "Investigate the module"),
                    entry(
                        "d2",
                        MessageRole::Assistant,
                        "Findings: samples live in auth",
                    ),
                    entry("m1", MessageRole::User, "Which samples did you use?"),
                    entry("m2", MessageRole::Assistant, "The auth module samples"),
                ]),
            );
            pump(harness, cx);
            assert_eq!(
                view_ids(harness, cx),
                ["d1", "d2", "m1", "m2"],
                "the view shows the original investigation and the first follow-up"
            );

            // The list frame refreshes with the bound row (the engine
            // publishes it on the collection commit) — the follow-up
            // command needs its revision.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);

            // The second follow-up rides the send button.
            harness.shell.update(cx, |shell, cx| {
                let input = shell.task_tabs[&tab_id].read(cx).input.clone();
                input.update(cx, |input, cx| {
                    input.set_text("And the pinyin variant?", cx)
                });
            });
            let send_bounds = cx.debug_bounds("task-tab-send").expect("the send button");
            cx.simulate_click(send_bounds.center(), Default::default());
            pump(harness, cx);

            let commands = harness.engine.calls_of(methods::COMMAND_CHAT_TASK);
            assert_eq!(commands.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(commands[0]["kind"], "send");
            assert_eq!(commands[0]["taskId"], TASK);
            assert_eq!(commands[0]["targetRevision"], 1);
            assert_eq!(commands[0]["payload"], "And the pinyin variant?");
            assert_eq!(commands[0]["provider"], "openai");
            assert_eq!(commands[0]["model"], "openai/gpt-5.4");
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    entry("d1", MessageRole::User, "Investigate the module"),
                    entry(
                        "d2",
                        MessageRole::Assistant,
                        "Findings: samples live in auth",
                    ),
                    entry("m1", MessageRole::User, "Which samples did you use?"),
                    entry("m2", MessageRole::Assistant, "The auth module samples"),
                    entry("m3", MessageRole::User, "And the pinyin variant?"),
                    entry("m4", MessageRole::Assistant, "Pinyin works"),
                ]),
            );
            pump(harness, cx);
            assert_eq!(
                view_ids(harness, cx),
                ["d1", "d2", "m1", "m2", "m3", "m4"],
                "both follow-ups ride the same conversation"
            );

            // Capture the message watch's sender before any close — the
            // fake prunes dead senders on push, so liveness reads the
            // captured handle.
            let message_sender = harness
                .engine
                .stream_sender(
                    &harness.engine.message_streams,
                    &format!("{CHAT}\u{0}{TASK}"),
                )
                .expect("the task message watch is open");

            // Close the Subagent tab first (the bound task tab no longer
            // needs the doc feed — its prefix rides the task view), then
            // the task tab: the pane collapses with its LAST tab.
            let sub_surface = harness
                .shell
                .update(cx, |shell, _| shell.subagent_surface_for_doc(DOC));
            cx.update(|window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.close_right_surface(sub_surface, window, cx);
                });
            });
            pump(harness, cx);
            cx.update(|window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    assert!(
                        shell.right_pane_open(cx),
                        "a strip that still holds the task tab keeps the pane"
                    );
                    shell.close_right_surface(RightSurface::Task(tab_id), window, cx);
                    assert!(
                        !shell.right_pane_open(cx),
                        "closing the last tab collapses the pane"
                    );
                });
            });
            pump(harness, cx);
            // The closed view's subscription is gone engine-side.
            assert!(
                message_sender.is_closed(),
                "the closed tab released its message subscription"
            );

            // Reopen through the entry (the record is bound now): the same
            // conversation comes back.
            cx.update(|_window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.toggle_right_pane(cx);
                });
            });
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    DOC.into(),
                    "Inspect module".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            let entry_bounds = cx
                .debug_bounds("task-continue-button")
                .expect("the bound entry still renders");
            cx.simulate_click(entry_bounds.center(), Default::default());
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    RightSurface::Task(_)
                ));
            });
            assert_eq!(
                harness.engine.opens(&format!("{CHAT}\u{0}{TASK}")),
                2,
                "the reopen watches the SAME task again"
            );
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    entry("d1", MessageRole::User, "Investigate the module"),
                    entry(
                        "d2",
                        MessageRole::Assistant,
                        "Findings: samples live in auth",
                    ),
                    entry("m1", MessageRole::User, "Which samples did you use?"),
                    entry("m2", MessageRole::Assistant, "The auth module samples"),
                    entry("m3", MessageRole::User, "And the pinyin variant?"),
                    entry("m4", MessageRole::Assistant, "Pinyin works"),
                ]),
            );
            pump(harness, cx);
            assert_eq!(
                view_ids(harness, cx),
                ["d1", "d2", "m1", "m2", "m3", "m4"],
                "the reopened tab shows the original investigation and both follow-ups"
            );

            // The parent transcript is byte-identical through everything.
            assert_eq!(
                parent_ids(harness, cx),
                parent_before,
                "the parent call's transcript is untouched"
            );
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "no main-chat send ever fired"
            );
            // The reopened Subagent tab re-opened the doc feed (it was
            // released when its last viewer closed) — while it was alive it
            // stayed single-flight (one open for the whole first flow).
            assert_eq!(
                harness.engine.opens(DOC),
                2,
                "the feed ran once for the whole first flow, once for the reopen"
            );
        });
    }

    // ------------------------------------------------------------------
    // AC-2: stop targets exactly the focused task; closing the pane sends
    // nothing; continue reopens; an ineligible record never gets a usable
    // input.
    // ------------------------------------------------------------------

    #[gpui::test]
    fn orchestration_continue_ui_stop_targets_the_focused_task_and_pane_close_sends_nothing(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![
                        task_row(CHAT, "task-1", TaskPhase::Running, 2, DOC),
                        task_row(CHAT, "task-2", TaskPhase::Running, 3, "chat-1--sub--2"),
                    ],
                    vec![
                        bound_continuable(DOC, "task-1"),
                        bound_continuable("chat-1--sub--2", "task-2"),
                    ],
                ),
            );
            pump(harness, cx);

            // Two task tabs, one per record; the SECOND one is active after
            // the adds.
            harness.shell.update(cx, |shell, cx| {
                shell.add_task_surface(
                    CHAT.into(),
                    DOC.into(),
                    Some("task-1".into()),
                    "First".into(),
                    cx,
                );
                shell.add_task_surface(
                    CHAT.into(),
                    "chat-1--sub--2".into(),
                    Some("task-2".into()),
                    "Second".into(),
                    cx,
                );
            });
            pump(harness, cx);
            assert_eq!(
                harness.engine.opens(&format!("{CHAT}\u{0}task-1")),
                1,
                "each bound tab watches its own task"
            );
            assert_eq!(harness.engine.opens(&format!("{CHAT}\u{0}task-2")), 1);

            // Activate the FIRST tab and stop it: exactly one stop, naming
            // task-1 at the revision the frame carries.
            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, "task-1", cx);
                shell.set_right_active(RightSurface::Task(id), cx);
            });
            pump(harness, cx);
            let stop_bounds = cx
                .debug_bounds("task-tab-stop")
                .expect("stop renders while running");
            cx.simulate_click(stop_bounds.center(), Default::default());
            pump(harness, cx);
            let stops = harness
                .engine
                .calls_of(methods::COMMAND_CHAT_TASK)
                .into_iter()
                .filter(|params| params["kind"] == "stop")
                .collect::<Vec<_>>();
            assert_eq!(stops.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(stops[0]["taskId"], "task-1");
            assert_eq!(stops[0]["targetRevision"], 2);
            assert_eq!(stops[0]["chatId"], CHAT);

            // Switch to the second tab: ITS stop names task-2, not task-1.
            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, "task-2", cx);
                shell.set_right_active(RightSurface::Task(id), cx);
            });
            pump(harness, cx);
            let stop_bounds = cx
                .debug_bounds("task-tab-stop")
                .expect("stop renders on the second tab");
            cx.simulate_click(stop_bounds.center(), Default::default());
            pump(harness, cx);
            let stops = harness
                .engine
                .calls_of(methods::COMMAND_CHAT_TASK)
                .into_iter()
                .filter(|params| params["kind"] == "stop")
                .collect::<Vec<_>>();
            assert_eq!(stops.len(), 2);
            assert_eq!(stops[1]["taskId"], "task-2", "{stops:?}");
            assert_eq!(stops[1]["targetRevision"], 3);

            // Closing the pane sends NOTHING.
            let calls_before = harness.engine.calls().len();
            cx.update(|_window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.toggle_right_pane(cx);
                    assert!(!shell.right_pane_open(cx));
                });
            });
            pump(harness, cx);
            assert_eq!(
                harness.engine.calls().len(),
                calls_before,
                "closing the pane must not send any command"
            );

            // Continue: the frame parks the first task at `stopped`; the
            // reopened pane's tab shows the continue button and its command
            // reopens THAT task with the picked model pieces.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![
                        task_row(CHAT, "task-1", TaskPhase::Stopped, 2, DOC),
                        task_row(CHAT, "task-2", TaskPhase::Running, 3, "chat-1--sub--2"),
                    ],
                    vec![bound_continuable(DOC, "task-1")],
                ),
            );
            cx.update(|_window, cx| {
                harness
                    .shell
                    .update(cx, |shell, cx| shell.toggle_right_pane(cx));
            });
            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, "task-1", cx);
                shell.set_right_active(RightSurface::Task(id), cx);
            });
            pump(harness, cx);
            let continue_bounds = cx
                .debug_bounds("task-tab-continue")
                .expect("continue renders on a stopped task");
            cx.simulate_click(continue_bounds.center(), Default::default());
            pump(harness, cx);
            let continues = harness
                .engine
                .calls_of(methods::COMMAND_CHAT_TASK)
                .into_iter()
                .filter(|params| params["kind"] == "continue")
                .collect::<Vec<_>>();
            assert_eq!(continues.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(continues[0]["taskId"], "task-1");
            assert_eq!(continues[0]["targetRevision"], 2);
            assert_eq!(continues[0]["provider"], "openai");
            assert_eq!(continues[0]["model"], "openai/gpt-5.4");
        });
    }

    fn tab_id_for(shell: &Shell, task_id: &str, cx: &App) -> u64 {
        shell
            .task_tabs
            .iter()
            .find(|(_, tab)| tab.read(cx).task_id.as_deref() == Some(task_id))
            .map(|(id, _)| *id)
            .expect("the task tab")
    }

    /// An ineligible record (the engine's `continuable` omits it — a
    /// scripted or unprovable document) gets no entry and no input.
    #[gpui::test]
    fn orchestration_continue_ui_an_ineligible_record_gets_no_entry_or_input(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            // Only doc-2 is offered; the script record doc-1 is not.
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 0, vec![], vec![unbound_continuable("chat-1--sub--2")]),
            );
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    DOC.into(),
                    "Scripted step".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-continue-button").is_none(),
                "an ineligible record shows no continue entry"
            );

            // The offered record's entry works.
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    "chat-1--sub--2".into(),
                    "Real investigation".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            let bounds = cx
                .debug_bounds("task-continue-button")
                .expect("the offered record shows the entry");
            cx.simulate_click(bounds.center(), Default::default());
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-input").is_some(),
                "the offered record's tab is inputable"
            );
        });
    }

    /// The doc feed coordination: an UNBOUND task tab's read-only prefix
    /// rides the finished document's copy, so closing the Subagent tab it
    /// was opened from must leave the feed alive — the prefix keeps
    /// rendering while the tab waits for its first follow-up.
    #[gpui::test]
    fn orchestration_continue_ui_closing_the_subagent_tab_keeps_the_unbound_tabs_prefix(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let doc_entries = vec![
                entry("d1", MessageRole::User, "Investigate the module"),
                entry("d2", MessageRole::Assistant, "Findings live in auth"),
            ];
            let doc_frame = TranscriptFrame::Reset {
                reset: doc_entries.clone(),
            };
            harness
                .engine
                .push_doc(DOC, serde_json::to_value(&doc_frame).unwrap());
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    DOC.into(),
                    "Inspect module".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            let feed = harness
                .engine
                .stream_sender(&harness.engine.doc_streams, DOC)
                .expect("the doc feed opened");

            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 0, vec![], vec![unbound_continuable(DOC)]),
            );
            pump(harness, cx);
            let bounds = cx
                .debug_bounds("task-continue-button")
                .expect("the entry renders");
            cx.simulate_click(bounds.center(), Default::default());
            pump(harness, cx);
            assert_eq!(
                view_ids(harness, cx),
                Vec::<String>::new(),
                "no task view exists while the tab is unbound"
            );

            // Close the Subagent tab: the unbound task tab still shows the
            // doc's rows, so the feed must survive.
            let sub_surface = harness
                .shell
                .update(cx, |shell, _| shell.subagent_surface_for_doc(DOC));
            cx.update(|window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.close_right_surface(sub_surface, window, cx);
                });
            });
            pump(harness, cx);
            assert!(
                !feed.is_closed(),
                "the unbound tab's prefix feed outlives the Subagent tab"
            );
            harness
                .engine
                .push_doc(DOC, serde_json::to_value(&doc_frame).unwrap());
            pump(harness, cx);
            let doc_rows = cx.read(|cx| {
                let state = harness.state.read(cx);
                state
                    .override_transcript(
                        &TaskViewKey {
                            chat_id: CHAT.into(),
                            task_id: TASK.into(),
                        }
                        .encoded(),
                    )
                    .is_empty()
            });
            assert!(
                doc_rows,
                "the unbound tab reads the DOC store, not a task view"
            );

            // The first follow-up binds: the doc feed is released (nothing
            // else shows the doc) and the merged view takes over.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            let input_bounds = cx.debug_bounds("task-tab-input").expect("the input");
            cx.simulate_click(input_bounds.center(), Default::default());
            let tab_id = harness.shell.update(cx, |shell, cx| {
                let (&id, _) = shell
                    .task_tabs
                    .iter()
                    .find(|(_, tab)| tab.read(cx).origin.doc_id() == Some(DOC))
                    .expect("the task tab");
                let input = shell.task_tabs[&id].read(cx).input.clone();
                input.update(cx, |input, cx| input.set_text("First follow-up", cx));
                id
            });
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    entry("d1", MessageRole::User, "Investigate the module"),
                    entry("d2", MessageRole::Assistant, "Findings live in auth"),
                    entry("m1", MessageRole::User, "First follow-up"),
                    entry("m2", MessageRole::Assistant, "Answered"),
                ]),
            );
            pump(harness, cx);
            assert_eq!(view_ids(harness, cx), ["d1", "d2", "m1", "m2"]);
            assert!(
                feed.is_closed(),
                "the bind releases the doc feed once nothing else shows the doc"
            );
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&tab_id].read(cx);
                assert_eq!(tab.task_id.as_deref(), Some(TASK));
                assert!(tab.failure.is_none(), "{:?}", tab.failure);
            });
        });
    }

    /// The failure/retry path (PRD §6 一致性): a refused attempt keeps its
    /// draft beside a Retry, and the retry resends the STORED attempt under
    /// the SAME requestId — the engine's dedup answers a landed-but-lost
    /// first attempt with the original receipt instead of a second message.
    #[gpui::test]
    fn orchestration_continue_ui_a_refused_message_retries_under_the_same_request_id(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 0, vec![], vec![unbound_continuable(DOC)]),
            );
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    DOC.into(),
                    "Inspect module".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            let bounds = cx.debug_bounds("task-continue-button").expect("the entry");
            cx.simulate_click(bounds.center(), Default::default());
            pump(harness, cx);

            // The first message is refused.
            harness
                .engine
                .create_replies
                .lock()
                .unwrap()
                .push_back(Err("provider exploded".into()));
            let input_bounds = cx.debug_bounds("task-tab-input").expect("the input");
            cx.simulate_click(input_bounds.center(), Default::default());
            harness.shell.update(cx, |shell, cx| {
                let (&id, _) = shell
                    .task_tabs
                    .iter()
                    .find(|(_, tab)| tab.read(cx).origin.doc_id() == Some(DOC))
                    .expect("the task tab");
                let input = shell.task_tabs[&id].read(cx).input.clone();
                input.update(cx, |input, cx| {
                    input.set_text("Which samples did you use?", cx)
                });
            });
            cx.simulate_keystrokes("enter");
            pump(harness, cx);

            // The refusal lands on the tab; the draft stays for the retry.
            let tab_id = harness.shell.update(cx, |shell, cx| {
                let (&id, tab) = shell
                    .task_tabs
                    .iter()
                    .find(|(_, tab)| tab.read(cx).origin.doc_id() == Some(DOC))
                    .expect("the task tab");
                let tab = tab.read(cx);
                assert_eq!(
                    tab.failure.as_deref(),
                    Some("provider exploded"),
                    "{:?}",
                    tab.failure
                );
                assert!(!tab.sending);
                assert!(tab.pending.is_some(), "the attempt is kept for retry");
                assert_eq!(
                    tab.input.read(cx).text(),
                    "Which samples did you use?",
                    "a refused attempt never eats the draft"
                );
                id
            });
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 1);
            let create_request_id = creates[0]["requestId"].as_str().unwrap().to_owned();

            // The Retry resends the stored attempt under the SAME requestId
            // (this one lands: the queue is empty → the default success).
            let retry_bounds = cx.debug_bounds("task-tab-retry").expect("the Retry");
            cx.simulate_click(retry_bounds.center(), Default::default());
            pump(harness, cx);
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 2, "{:?}", harness.engine.calls());
            assert_eq!(
                creates[1]["requestId"].as_str().unwrap(),
                create_request_id,
                "the retry must ride the original requestId"
            );
            assert_eq!(creates[1]["message"], "Which samples did you use?");
            assert_eq!(creates[1]["source"]["docId"], DOC);
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&tab_id].read(cx);
                assert_eq!(tab.task_id.as_deref(), Some(TASK));
                assert!(tab.failure.is_none(), "{:?}", tab.failure);
                assert_eq!(
                    tab.input.read(cx).text(),
                    "",
                    "a clean success clears the draft"
                );
            });

            // The bound tab's send fails the same way and retries the same
            // way.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            harness
                .engine
                .command_replies
                .lock()
                .unwrap()
                .push_back(Err("storage is broken".into()));
            harness.shell.update(cx, |shell, cx| {
                let input = shell.task_tabs[&tab_id].read(cx).input.clone();
                input.update(cx, |input, cx| input.set_text("Follow-up two", cx));
            });
            let send_bounds = cx.debug_bounds("task-tab-send").expect("the send button");
            cx.simulate_click(send_bounds.center(), Default::default());
            pump(harness, cx);
            let commands = harness.engine.calls_of(methods::COMMAND_CHAT_TASK);
            assert_eq!(commands.len(), 1);
            let send_request_id = commands[0]["requestId"].as_str().unwrap().to_owned();
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&tab_id].read(cx);
                assert_eq!(tab.failure.as_deref(), Some("storage is broken"));
                assert_eq!(
                    tab.input.read(cx).text(),
                    "Follow-up two",
                    "a refused send keeps its draft"
                );
            });
            let retry_bounds = cx.debug_bounds("task-tab-retry").expect("the Retry");
            cx.simulate_click(retry_bounds.center(), Default::default());
            pump(harness, cx);
            let commands = harness.engine.calls_of(methods::COMMAND_CHAT_TASK);
            assert_eq!(commands.len(), 2);
            assert_eq!(
                commands[1]["requestId"].as_str().unwrap(),
                send_request_id,
                "the send retry rides the original requestId"
            );
            assert_eq!(commands[1]["payload"], "Follow-up two");
            assert_eq!(commands[1]["targetRevision"], 1);
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&tab_id].read(cx);
                assert!(tab.failure.is_none());
                assert!(tab.pending.is_none());
            });
        });
    }

    /// Text typed while a send is in flight survives the reply: the draft
    /// is cleared only when it still holds exactly the message that went
    /// out — the reply of one send must never eat the next one's text.
    #[gpui::test]
    fn orchestration_continue_ui_typing_while_a_send_is_in_flight_keeps_the_draft(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.add_task_surface(
                    CHAT.into(),
                    DOC.into(),
                    Some(TASK.into()),
                    "Inspect module".into(),
                    cx,
                );
            });
            pump(harness, cx);

            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, TASK, cx);
                let input = shell.task_tabs[&id].read(cx).input.clone();
                input.update(cx, |input, cx| input.set_text("First", cx));
            });
            let send_bounds = cx.debug_bounds("task-tab-send").expect("the send button");
            cx.simulate_click(send_bounds.center(), Default::default());
            // In flight (the reply has not been pumped yet): more text goes in.
            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, TASK, cx);
                let input = shell.task_tabs[&id].read(cx).input.clone();
                input.update(cx, |input, cx| input.set_text("First and more", cx));
            });
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, TASK, cx);
                let tab = shell.task_tabs[&id].read(cx);
                assert!(tab.failure.is_none(), "{:?}", tab.failure);
                assert_eq!(
                    tab.input.read(cx).text(),
                    "First and more",
                    "the reply of the first send must not wipe text typed during flight"
                );
            });

            // The kept draft sends as its own message — two messages, two
            // requestIds.
            let send_bounds = cx.debug_bounds("task-tab-send").expect("the send button");
            cx.simulate_click(send_bounds.center(), Default::default());
            pump(harness, cx);
            let commands = harness.engine.calls_of(methods::COMMAND_CHAT_TASK);
            assert_eq!(commands.len(), 2);
            assert_eq!(commands[0]["payload"], "First");
            assert_eq!(commands[1]["payload"], "First and more");
            assert_ne!(
                commands[0]["requestId"], commands[1]["requestId"],
                "two distinct messages are two distinct attempts"
            );
            harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, TASK, cx);
                let tab = shell.task_tabs[&id].read(cx);
                assert_eq!(
                    tab.input.read(cx).text(),
                    "",
                    "an untouched draft clears on success"
                );
            });
        });
    }

    /// The message watch's standing failure renders beside what the view
    /// kept (never silent), and the retry loop's fresh reset clears it.
    #[gpui::test]
    fn orchestration_continue_ui_a_failing_message_watch_shows_its_error_and_heals(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            *harness.engine.message_error.lock().unwrap() =
                Some("task collection went away".into());
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.add_task_surface(
                    CHAT.into(),
                    DOC.into(),
                    Some(TASK.into()),
                    "Inspect module".into(),
                    cx,
                );
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-view-error").is_some(),
                "the view's standing failure is visible on the tab"
            );
            // The failed attempt never registered a stream (the fake counts
            // successful registrations only).
            let opens_before = harness.engine.opens(&format!("{CHAT}\u{0}{TASK}"));

            // The failure clears; the retry loop's next attempt registers a
            // stream again, and its fresh reset clears the standing error.
            *harness.engine.message_error.lock().unwrap() = None;
            advance_clock(
                cx,
                WatchCoordinator::RETRY_DELAY + Duration::from_millis(500),
            );
            pump(harness, cx);
            assert!(
                harness.engine.opens(&format!("{CHAT}\u{0}{TASK}")) > opens_before,
                "the watch retried past the failure"
            );
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    entry("d1", MessageRole::User, "Investigate the module"),
                    entry("m1", MessageRole::User, "First follow-up"),
                ]),
            );
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-view-error").is_none(),
                "the fresh reset clears the standing error"
            );
            assert_eq!(view_ids(harness, cx), ["d1", "m1"]);
        });
    }

    /// An old backend (UnknownMethod on the list watch) retires the
    /// surface: no entry renders and the plain read-only tab stands.
    #[gpui::test]
    fn orchestration_continue_ui_an_old_backend_hides_the_continue_entry(cx: &mut TestAppContext) {
        with_harness(cx, |harness, cx| {
            *harness.engine.list_unknown.lock().unwrap() = true;
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some(CHAT.into()), cx));
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.add_subagent_surface(
                    CHAT.into(),
                    DOC.into(),
                    "Inspect module".into(),
                    true,
                    cx,
                );
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-continue-button").is_none(),
                "an old backend hides the continue entry; the plain tab stands"
            );
        });
    }

    // ------------------------------------------------------------------
    // Task 14: the side-chat entry — the header button and `/side` open
    // isolated drafts; nothing is sent until the user does.
    // ------------------------------------------------------------------

    /// Type into the MAIN composer and press Enter — the way a user
    /// submits a directive.
    fn submit_main_composer(harness: &Harness, text: &str, cx: &mut VisualTestContext) {
        harness.shell.update(cx, |shell, cx| {
            shell
                .composer
                .update(cx, |composer, cx| composer.test_set_draft(text, cx))
        });
        cx.update(|window, cx| {
            let handle = harness.shell.read(cx).composer.focus_handle(cx);
            window.focus(&handle, cx);
        });
        cx.simulate_keystrokes("enter");
        pump(harness, cx);
    }

    /// The most recently opened task tab's surface id.
    fn draft_tab_id(shell: &Shell) -> u64 {
        shell
            .task_tabs
            .keys()
            .copied()
            .max()
            .expect("a task tab exists")
    }

    #[gpui::test]
    fn orchestration_side_entry_button_and_command_open_isolated_drafts(cx: &mut TestAppContext) {
        with_harness(cx, |harness, cx| {
            // The engine answered for the chat's task list: the trigger
            // and the directive are both offered.
            harness
                .engine
                .push_list(CHAT, &list_frame(CHAT, 0, vec![], vec![]));
            pump(harness, cx);
            let trigger = cx
                .debug_bounds("side-chats-trigger")
                .expect("the side-chat trigger renders once the engine answered");

            // The button opens an empty draft: nothing is created, nothing
            // is queued, no message watch opens.
            cx.simulate_click(trigger.center(), Default::default());
            pump(harness, cx);
            let first = harness.shell.update(cx, |shell, cx| {
                assert_eq!(shell.task_tabs.len(), 1);
                let (id, _) = shell.task_tabs.iter().next().expect("the draft tab");
                let tab = shell.task_tabs[id].read(cx);
                assert!(tab.is_unbound_draft(), "a fresh side-chat draft");
                assert!(tab.task_id.is_none());
                assert!(matches!(tab.origin, TaskTabOrigin::Draft { .. }));
                *id
            });
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty(),
                "an empty draft creates nothing: {:?}",
                harness.engine.calls()
            );
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "the button never touches the main chat's queue"
            );
            pump(harness, cx);
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty(),
                "a draft that stays empty makes no model request"
            );

            // Draft one gets text and a reference of its own (references bind
            // only to targets that exist).
            let scratch = tempfile::tempdir().expect("a scratch directory");
            let notes = scratch.path().join("notes.txt");
            std::fs::write(&notes, "draft one's own notes").expect("the notes file");
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&first].read(cx).input.clone();
                tab.update(cx, |input, cx| input.set_text("draft one", cx));
                shell.task_tabs[&first]
                    .update(cx, |tab, cx| tab.add_paths(vec![notes.clone()], cx));
            });
            pump(harness, cx);

            // The button again: a SECOND, independent draft.
            let trigger = cx.debug_bounds("side-chats-trigger").expect("the trigger");
            cx.simulate_click(trigger.center(), Default::default());
            pump(harness, cx);
            let second = harness.shell.update(cx, |shell, cx| {
                assert_eq!(
                    shell.task_tabs.len(),
                    2,
                    "every click is another peer draft"
                );
                let id = shell
                    .task_tabs
                    .iter()
                    .find(|(id, _)| **id != first)
                    .map(|(id, _)| *id)
                    .expect("the second draft");
                let tab = shell.task_tabs[&id].read(cx);
                assert_eq!(
                    tab.input.read(cx).text(),
                    "",
                    "the second draft starts empty"
                );
                assert!(tab.staged_refs.is_empty(), "references never cross drafts");
                id
            });

            // Switching back: draft one keeps its text and its reference.
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(first), cx);
                let tab = shell.task_tabs[&first].read(cx);
                assert_eq!(tab.input.read(cx).text(), "draft one");
                assert_eq!(tab.staged_refs.len(), 1);
            });
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(second), cx);
                let tab = shell.task_tabs[&second].read(cx);
                assert_eq!(tab.input.read(cx).text(), "");
                assert!(tab.staged_refs.is_empty());
            });

            // `/side` in the main composer while nothing else changed: a
            // third empty draft, the directive gone, the queue untouched.
            submit_main_composer(harness, "/side", cx);
            harness.shell.update(cx, |shell, cx| {
                assert_eq!(
                    shell.task_tabs.len(),
                    3,
                    "a bare /side opens one more draft"
                );
                assert_eq!(
                    shell.composer.read(cx).test_draft(cx),
                    "",
                    "the directive left the composer"
                );
                let latest = draft_tab_id(shell);
                assert!(shell.task_tabs[&latest].read(cx).is_unbound_draft());
            });
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "the directive never reaches the queue, as a send or a Steer: {:?}",
                harness.engine.calls()
            );
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty()
            );

            // `/side <content>` seeds a draft and submits it exactly once,
            // as a root-source create — never as a queued main message.
            submit_main_composer(harness, "/side where should the search box go?", cx);
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(creates[0]["chatId"], CHAT);
            assert_eq!(creates[0]["source"]["kind"], "root");
            assert_eq!(creates[0]["message"], "where should the search box go?");
            assert_eq!(creates[0]["title"], "where should the search box go?");
            assert_eq!(creates[0]["provider"], "openai");
            assert_eq!(creates[0]["model"], "openai/gpt-5.4");
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "a seeded side chat is never a queued main message"
            );
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert_eq!(shell.task_tabs.len(), 4);
                assert_eq!(shell.composer.read(cx).test_draft(cx), "");
                // The seeded draft bound to the engine's task; the empty
                // drafts stay unbound.
                let bound = shell
                    .task_tabs
                    .iter()
                    .filter(|(_, tab)| tab.read(cx).task_id.is_some())
                    .count();
                assert_eq!(bound, 1);
            });
            assert_eq!(
                harness.engine.calls_of(methods::CREATE_CHAT_TASK).len(),
                1,
                "the seeded send happened once"
            );
        });
    }

    /// A first send that fails keeps its draft and retries under the SAME
    /// requestId — the engine replays the original receipt instead of
    /// minting a second task.
    #[gpui::test]
    fn orchestration_side_entry_a_failed_first_send_retries_under_the_same_request_id(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness
                .engine
                .push_list(CHAT, &list_frame(CHAT, 0, vec![], vec![]));
            harness
                .engine
                .create_replies
                .lock()
                .unwrap()
                .push_back(Err("the task's documents could not be saved".into()));
            pump(harness, cx);
            let trigger = cx.debug_bounds("side-chats-trigger").expect("the trigger");
            cx.simulate_click(trigger.center(), Default::default());
            pump(harness, cx);
            let id = cx.read(|cx| draft_tab_id(harness.shell.read(cx)));
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&id].read(cx).input.clone();
                tab.update(cx, |input, cx| input.set_text("first ask", cx));
                shell.set_right_active(RightSurface::Task(id), cx);
            });
            let input = cx
                .debug_bounds("task-tab-input")
                .expect("the draft's input");
            cx.simulate_click(input.center(), Default::default());
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 1);
            let request_id = creates[0]["requestId"].as_str().unwrap().to_owned();
            assert_eq!(creates[0]["message"], "first ask");
            assert_eq!(
                creates[0]["title"], "first ask",
                "the draft takes its name from the first message"
            );
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&id].read(cx);
                assert!(tab.task_id.is_none(), "a failed create binds nothing");
                assert_eq!(
                    tab.input.read(cx).text(),
                    "first ask",
                    "the draft survives the failure"
                );
                assert!(tab.failure.is_some());
            });
            let retry = cx
                .debug_bounds("task-tab-retry")
                .expect("the retry beside the failure");
            cx.simulate_click(retry.center(), Default::default());
            pump(harness, cx);
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 2);
            assert_eq!(
                creates[1]["requestId"],
                request_id.as_str(),
                "the retry rides the original requestId"
            );
            assert_eq!(creates[1]["message"], "first ask");
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&id].read(cx);
                assert_eq!(
                    tab.task_id.as_deref(),
                    Some(TASK),
                    "the retry bound the tab"
                );
                assert!(tab.failure.is_none());
                assert_eq!(tab.input.read(cx).text(), "", "the sent draft cleared");
            });
        });
    }

    /// A live main Turn is no reason to queue: `/side <content>` typed
    /// while the main chat runs opens its side chat exactly once, the main
    /// queue is never touched — as a queued message, a Steer, or an
    /// interrupt — and the Turn is still running afterwards.
    #[gpui::test]
    fn orchestration_side_entry_a_live_main_turn_keeps_running_while_a_side_chat_opens(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness
                .engine
                .push_list(CHAT, &list_frame(CHAT, 0, vec![], vec![]));
            // The main chat's Turn is live: the queue holds an active message.
            harness.shell.update(cx, |shell, cx| {
                shell.state.update(cx, |state, _| {
                    state.message_queue = Some(
                        serde_json::from_value(serde_json::json!({
                            "pending": [],
                            "paused": false,
                            "activeMessageId": "m-live",
                        }))
                        .unwrap(),
                    );
                });
            });
            pump(harness, cx);

            submit_main_composer(harness, "/side where should the search box go?", cx);
            let creates = harness.engine.calls_of(methods::CREATE_CHAT_TASK);
            assert_eq!(creates.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(creates[0]["source"]["kind"], "root");
            assert_eq!(creates[0]["message"], "where should the search box go?");
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "a side chat is never queued, steered, or interrupted past a live Turn: {:?}",
                harness.engine.calls()
            );
            let running = cx.read(|cx| {
                harness
                    .shell
                    .read(cx)
                    .state
                    .read(cx)
                    .message_queue
                    .as_ref()
                    .and_then(|queue| queue.active_message_id.clone())
            });
            assert_eq!(
                running.as_deref(),
                Some("m-live"),
                "the main chat's Turn still runs"
            );
        });
    }

    /// An old backend: no trigger, and `/side` stays an ordinary message —
    /// the send is never intercepted on a promise the engine cannot keep.
    #[gpui::test]
    fn orchestration_side_entry_an_old_backend_leaves_side_as_an_ordinary_message(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            *harness.engine.list_unknown.lock().unwrap() = true;
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some(CHAT.into()), cx));
            pump(harness, cx);
            assert!(
                cx.debug_bounds("side-chats-trigger").is_none(),
                "an old backend hides the side-chat entry"
            );
            submit_main_composer(harness, "/side hello", cx);
            let queued = harness.engine.calls_of(methods::QUEUE_COMMAND);
            assert_eq!(queued.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(queued[0]["chatId"], CHAT);
            assert_eq!(queued[0]["command"]["request"]["prompt"], "/side hello");
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty()
            );
            harness.shell.update(cx, |shell, _| {
                assert!(
                    shell.task_tabs.is_empty(),
                    "no side-chat tab opened on an old backend"
                );
            });
        });
    }

    // ------------------------------------------------------------------
    // Task 16 (AC-03): the share sheet — an editable, cancelable preview of
    // the conclusion. Only the confirmed text leaves the task; cancel, a
    // focus change, a retry, and a selection change never mis-send or
    // double-send, and the main composer's draft is never touched.
    // ------------------------------------------------------------------

    const REPLY_TEXT: &str = "Put it in the sidebar; MARKER-side-only-9c1e is the trade-off.";
    const EDITED: &str = "Conclusion: sidebar on narrow screens only.";

    /// A bound task tab whose view holds one finished exchange, the main
    /// composer holding a draft of its own. Returns the surface id.
    fn bound_tab_with_discussion(harness: &Harness, cx: &mut VisualTestContext) -> u64 {
        harness.engine.push_list(
            CHAT,
            &list_frame(
                CHAT,
                0,
                vec![task_row(CHAT, TASK, TaskPhase::Idle, 3, DOC)],
                vec![bound_continuable(DOC, TASK)],
            ),
        );
        pump(harness, cx);
        harness.shell.update(cx, |shell, cx| {
            shell.add_task_surface(
                CHAT.into(),
                DOC.into(),
                Some(TASK.into()),
                "Search box".into(),
                cx,
            );
            shell.composer.update(cx, |composer, cx| {
                composer.test_set_draft("the main draft stays", cx)
            });
        });
        pump(harness, cx);
        harness.engine.push_message(
            CHAT,
            TASK,
            reset_frame(vec![
                entry("u1", MessageRole::User, "Where should the search go?"),
                entry("a1", MessageRole::Assistant, REPLY_TEXT),
            ]),
        );
        pump(harness, cx);
        cx.read(|cx| tab_id_for(harness.shell.read(cx), TASK, cx))
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} renders"));
        cx.simulate_click(bounds.center(), Default::default());
    }

    fn shares(harness: &Harness) -> Vec<serde_json::Value> {
        harness
            .engine
            .calls_of(methods::COMMAND_CHAT_TASK)
            .into_iter()
            .filter(|params| params["kind"] == "share")
            .collect()
    }

    /// Open the sheet through its entry and return the sheet's input.
    fn open_share(
        harness: &Harness,
        cx: &mut VisualTestContext,
        id: u64,
    ) -> gpui::Entity<ComposerInput> {
        click(cx, "task-tab-share");
        pump(harness, cx);
        assert!(
            cx.debug_bounds("task-share-sheet").is_some(),
            "the sheet opens"
        );
        harness.shell.update(cx, |shell, cx| {
            shell.task_tabs[&id]
                .read(cx)
                .share
                .as_ref()
                .unwrap()
                .input
                .clone()
        })
    }

    /// The sheet opens on the task's latest reply as an editable preview;
    /// confirm sends ONE `share` carrying exactly the edited text — no
    /// model pieces, never a queued main message — and leaves the main
    /// draft and the tab as they were.
    #[gpui::test]
    fn orchestration_share_the_sheet_previews_the_latest_reply_and_shares_only_the_edited_text(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let id = bound_tab_with_discussion(harness, cx);
            assert!(
                cx.debug_bounds("task-share-sheet").is_none(),
                "nothing opens until the entry is used"
            );
            let input = open_share(harness, cx, id);
            assert_eq!(
                cx.read(|cx| input.read(cx).text().to_string()),
                REPLY_TEXT,
                "the preview is the latest reply, verbatim"
            );

            // The user edits the conclusion down; only that text is shared.
            input.update(cx, |input, cx| input.set_text(EDITED, cx));
            pump(harness, cx);
            click(cx, "task-share-confirm");
            pump(harness, cx);

            let sent = shares(harness);
            assert_eq!(sent.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(sent[0]["kind"], "share");
            assert_eq!(sent[0]["chatId"], CHAT);
            assert_eq!(sent[0]["taskId"], TASK);
            assert_eq!(
                sent[0]["targetRevision"], 3,
                "the row's revision rides the command"
            );
            assert_eq!(
                sent[0]["payload"], EDITED,
                "the confirmed body, nothing else"
            );
            for absent in ["provider", "model", "reasoning"] {
                assert!(
                    sent[0].get(absent).is_none(),
                    "no model pieces ride the share: {absent} in {sent:?}"
                );
            }
            assert!(
                sent[0]["payload"]
                    .as_str()
                    .is_none_or(|payload| !payload.contains("MARKER-side-only-9c1e")),
                "the discussion's own words never leave the task"
            );
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "a share is never a queued main message from the UI"
            );
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty()
            );

            // The sheet closed on the landed share; the tab and the main
            // draft stand.
            assert!(cx.debug_bounds("task-share-sheet").is_none());
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&id].read(cx);
                assert!(tab.share.is_none(), "a landed share closes its sheet");
                assert_eq!(tab.task_id.as_deref(), Some(TASK));
                assert_eq!(
                    tab.input.read(cx).text(),
                    "",
                    "the tab's own draft is untouched"
                );
                assert_eq!(
                    shell.composer.read(cx).test_draft(cx),
                    "the main draft stays",
                    "the main composer is never touched"
                );
            });
            assert_eq!(
                shares(harness).len(),
                1,
                "nothing else was sent on the share's behalf"
            );
        });
    }

    /// Cancel sends nothing and changes nothing; a focus change neither
    /// closes the sheet nor sends — the conclusion leaves only on confirm.
    #[gpui::test]
    fn orchestration_share_cancel_and_a_focus_change_send_nothing(cx: &mut TestAppContext) {
        with_harness(cx, |harness, cx| {
            let id = bound_tab_with_discussion(harness, cx);
            let input = open_share(harness, cx, id);
            input.update(cx, |input, cx| input.set_text(EDITED, cx));
            pump(harness, cx);

            // Focus moves to the main composer while the sheet is open.
            cx.update(|window, cx| {
                let handle = harness.shell.read(cx).composer.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            });
            cx.run_until_parked();
            assert!(
                cx.debug_bounds("task-share-sheet").is_some(),
                "a focus change leaves the sheet open"
            );
            assert!(shares(harness).is_empty(), "nothing was sent");

            // Cancel: the sheet goes, the task and the tab stay as they
            // were, the entry is back, and no command was issued.
            click(cx, "task-share-cancel");
            pump(harness, cx);
            assert!(cx.debug_bounds("task-share-sheet").is_none());
            assert!(
                cx.debug_bounds("task-tab-share").is_some(),
                "the entry returns"
            );
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .is_empty(),
                "{:?}",
                harness.engine.calls()
            );
            harness.shell.update(cx, |shell, cx| {
                let tab = shell.task_tabs[&id].read(cx);
                assert!(tab.share.is_none());
                assert_eq!(tab.task_id.as_deref(), Some(TASK));
                assert!(tab.failure.is_none(), "a cancel is not a failure");
                assert_eq!(
                    shell.composer.read(cx).test_draft(cx),
                    "the main draft stays"
                );
                // The discussion itself is untouched — the reply still
                // reads as it did.
                let view = shell.state.read(cx).tasks.task_view(CHAT, TASK).unwrap();
                assert_eq!(view.entries().len(), 2);
            });
        });
    }

    /// A share the engine refused keeps the sheet and the edited text with
    /// the reason beside it; the retry rides the SAME requestId, so a lost
    /// reply can never deliver the conclusion twice, and the landed retry
    /// closes the sheet.
    #[gpui::test]
    fn orchestration_share_a_refused_share_keeps_its_text_and_retries_under_the_same_request_id(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness
                .engine
                .command_replies
                .lock()
                .unwrap()
                .push_back(Err("the collection's frame is unreadable".into()));
            let id = bound_tab_with_discussion(harness, cx);
            let input = open_share(harness, cx, id);
            input.update(cx, |input, cx| input.set_text(EDITED, cx));
            pump(harness, cx);

            click(cx, "task-share-confirm");
            pump(harness, cx);
            let first = shares(harness);
            assert_eq!(first.len(), 1, "{:?}", harness.engine.calls());
            let request_id = first[0]["requestId"].as_str().unwrap().to_owned();
            assert!(
                cx.debug_bounds("task-share-sheet").is_some(),
                "the sheet stays"
            );
            assert!(
                cx.debug_bounds("task-share-error").is_some(),
                "the reason shows"
            );
            assert_eq!(
                cx.read(|cx| input.read(cx).text().to_string()),
                EDITED,
                "the edited text survives"
            );

            // The retry: same request, same body.
            click(cx, "task-share-confirm");
            pump(harness, cx);
            let retried = shares(harness);
            assert_eq!(retried.len(), 2);
            assert_eq!(retried[1]["requestId"], request_id.as_str());
            assert_eq!(retried[1]["payload"], EDITED);
            assert!(
                cx.debug_bounds("task-share-sheet").is_none(),
                "the landed retry closes"
            );
            assert!(cx.debug_bounds("task-share-error").is_none());
            harness.shell.update(cx, |shell, cx| {
                assert!(shell.task_tabs[&id].read(cx).share.is_none());
                assert!(shell.task_tabs[&id].read(cx).failure.is_none());
            });
        });
    }

    /// The share targets the task's OWN root: however the selection moves
    /// while the sheet is open, confirm names the root the task belongs
    /// to — never the chat the user switched to — and a confirm while one
    /// is in flight sends nothing more.
    #[gpui::test]
    fn orchestration_share_targets_the_tasks_root_however_the_selection_moves(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let id = bound_tab_with_discussion(harness, cx);
            let input = open_share(harness, cx, id);
            input.update(cx, |input, cx| input.set_text(EDITED, cx));
            pump(harness, cx);

            // The user switches to another main chat with the sheet open.
            harness.state.update(cx, |state, cx| {
                state.chats.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "chat-2", "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z",
                        "config": {"provider": "openai", "model": "openai/gpt-5.4"}
                    }))
                    .unwrap(),
                );
                state.select_chat(Some("chat-2".into()), cx);
            });
            pump(harness, cx);
            assert!(shares(harness).is_empty(), "switching sends nothing");

            // Confirm from the still-open sheet: the task's root, not the
            // new selection. (The confirm button emits this very event.)
            let tab = harness
                .shell
                .update(cx, |shell, _| shell.task_tabs[&id].clone());
            tab.update(cx, |tab, cx| {
                assert!(
                    tab.share.is_some(),
                    "the sheet outlives the selection change"
                );
                cx.emit(TaskTabEvent::Share {
                    text: tab.share.as_ref().unwrap().text.clone(),
                })
            });
            pump(harness, cx);
            let sent = shares(harness);
            assert_eq!(sent.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(sent[0]["chatId"], CHAT, "never the newly selected chat");
            assert_eq!(sent[0]["taskId"], TASK);
            assert_eq!(sent[0]["payload"], EDITED);
            assert!(
                harness.engine.calls_of(methods::QUEUE_COMMAND).is_empty(),
                "nothing reached the new chat's queue either"
            );
        });
    }

    // ------------------------------------------------------------------
    // Task 24: managed development from the same conversation
    // ------------------------------------------------------------------

    /// AC-02 (完整 Shell 关闭面板时 B 完成，A 仍等审批): two development
    /// tasks, A's tab active; the pane closes; while it is closed B's work
    /// finishes and A is still waiting on its approval. Reopened, the same
    /// tab is active with the same approval waiting, and B's tab offers the
    /// check's two commands — "keep revising" through the input, "confirm
    /// done" through the button — each naming B alone.
    #[gpui::test]
    fn orchestration_development_with_the_pane_closed_b_finishes_while_a_waits_for_approval(
        cx: &mut TestAppContext,
    ) {
        const TASK_B: &str = "task-2";
        const DOC_B: &str = "chat-1--sub--2";
        with_harness(cx, |harness, cx| {
            let waiting_a = || {
                let mut row = managed_row(CHAT, TASK, TaskPhase::Waiting, 2, "run-a");
                row.summary.waiting_for = Some(holt_proto::TaskWaitReason::Approval);
                row
            };
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![
                        waiting_a(),
                        managed_row(CHAT, TASK_B, TaskPhase::Running, 2, "run-b"),
                    ],
                    vec![
                        bound_continuable(DOC, TASK),
                        bound_continuable(DOC_B, TASK_B),
                    ],
                ),
            );
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.add_task_surface(CHAT.into(), DOC.into(), Some(TASK.into()), "A".into(), cx);
                shell.add_task_surface(
                    CHAT.into(),
                    DOC_B.into(),
                    Some(TASK_B.into()),
                    "B".into(),
                    cx,
                );
            });
            pump(harness, cx);
            let first = harness.shell.update(cx, |shell, cx| {
                let id = tab_id_for(shell, TASK, cx);
                shell.set_right_active(RightSurface::Task(id), cx);
                id
            });
            let second = cx.read(|cx| tab_id_for(harness.shell.read(cx), TASK_B, cx));
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![gated_entry("w-1", "/work/a.rs")]),
            );
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-controls").is_some(),
                "A waits on its approval"
            );
            assert!(cx.debug_bounds("task-tab-managed-chip").is_some());
            assert!(
                cx.debug_bounds("task-tab-accept").is_none(),
                "A is still working"
            );

            // The pane closes: nothing is sent.
            harness.shell.update(cx, |shell, cx| {
                shell.toggle_right_pane(cx);
                assert!(!shell.right_pane_open(cx));
            });
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls").is_none());

            // While it is closed, B finishes — its work waits for the
            // user's check — and A is still waiting on its approval.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![
                        waiting_a(),
                        managed_row(CHAT, TASK_B, TaskPhase::PendingCheck, 3, "run-b"),
                    ],
                    vec![
                        bound_continuable(DOC, TASK),
                        bound_continuable(DOC_B, TASK_B),
                    ],
                ),
            );
            pump(harness, cx);
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .is_empty(),
                "a closed pane sends nothing: {:?}",
                harness.engine.calls()
            );

            // Reopened: the same tab, the same approval.
            harness.shell.update(cx, |shell, cx| {
                shell.toggle_right_pane(cx);
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    RightSurface::Task(id) if id == first
                ));
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-controls").is_some(),
                "A's approval still waits"
            );
            assert!(cx.debug_bounds("task-tab-managed-chip").is_some());
            assert!(cx.debug_bounds("task-tab-accept").is_none());

            // B's tab: the finished work waits for the check, with both
            // commands and the contract it is judged by.
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(second), cx);
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-accept").is_some(),
                "B awaits the check"
            );
            assert!(
                cx.debug_bounds("task-controls").is_none(),
                "nothing else waits on B"
            );
            assert!(cx.debug_bounds("task-tab-managed-chip").is_some());
            assert!(cx.debug_bounds("task-tab-readonly-chip").is_none());
            assert!(cx.debug_bounds("task-tab-contract").is_some());
            assert!(cx.debug_bounds("task-tab-criterion-0").is_some());
            assert!(cx.debug_bounds("task-tab-criterion-1").is_some());

            // "Keep revising": the typed note goes out as B's send.
            harness.shell.update(cx, |shell, cx| {
                let input = shell.task_tabs[&second].read(cx).input.clone();
                input.update(cx, |input, cx| {
                    input.set_text("Tighten the empty state", cx)
                });
            });
            pump(harness, cx);
            click(cx, "task-tab-send");
            pump(harness, cx);
            let sends: Vec<serde_json::Value> = harness
                .engine
                .calls_of(methods::COMMAND_CHAT_TASK)
                .into_iter()
                .filter(|params| params["kind"] == "send")
                .collect();
            assert_eq!(sends.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(sends[0]["taskId"], TASK_B);
            assert_eq!(sends[0]["targetRevision"], 3);
            assert_eq!(sends[0]["payload"], "Tighten the empty state");

            // "Confirm done": one acceptance, for B at its revision.
            click(cx, "task-tab-accept");
            pump(harness, cx);
            let accepts: Vec<serde_json::Value> = harness
                .engine
                .calls_of(methods::COMMAND_CHAT_TASK)
                .into_iter()
                .filter(|params| params["kind"] == "acceptCheck")
                .collect();
            assert_eq!(accepts.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(accepts[0]["taskId"], TASK_B);
            assert_eq!(accepts[0]["targetRevision"], 3);
            assert_eq!(accepts[0]["chatId"], CHAT);

            // A was never touched: no command named it, and its approval
            // is still what its tab shows.
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .iter()
                    .all(|params| params["taskId"] != TASK),
                "{:?}",
                harness.engine.calls()
            );
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(first), cx);
            });
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls").is_some());
            assert!(cx.debug_bounds("task-tab-accept").is_none());
        });
    }

    /// AC-04 (直接开发、讨论转开发和旧调查只读): the three paths read
    /// differently. A task that is managed from the start shows its
    /// contract and no read-only chip; an independent discussion shows the
    /// read-only chip and no contract until the frame says it turned —
    /// then the chip changes and the contract appears; a continued
    /// investigation keeps the chip and never gains a contract.
    #[gpui::test]
    fn orchestration_development_direct_discussion_and_old_investigation_read_differently(
        cx: &mut TestAppContext,
    ) {
        const TASK_2: &str = "task-2";
        const DOC_2: &str = "chat-1--sub--2";
        const DISCUSSION: &str = "task-3";
        const DOC_3: &str = "chat-1--sub--3";
        with_harness(cx, |harness, cx| {
            // Direct development, and an old investigation.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![
                        managed_row(CHAT, TASK, TaskPhase::Running, 2, "run-1"),
                        investigation_row(CHAT, TASK_2, TaskPhase::Idle, 1),
                    ],
                    vec![
                        bound_continuable(DOC, TASK),
                        bound_continuable(DOC_2, TASK_2),
                    ],
                ),
            );
            pump(harness, cx);
            let open = |harness: &Harness, cx: &mut VisualTestContext, task: &str, doc: &str| {
                harness.shell.update(cx, |shell, cx| {
                    shell.add_task_surface(
                        CHAT.into(),
                        doc.into(),
                        Some(task.into()),
                        task.into(),
                        cx,
                    );
                    tab_id_for(shell, task, cx)
                })
            };
            let direct = open(harness, cx, TASK, DOC);
            let old = open(harness, cx, TASK_2, DOC_2);
            pump(harness, cx);

            // An independent discussion, before it turns.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![
                        managed_row(CHAT, TASK, TaskPhase::Running, 2, "run-1"),
                        investigation_row(CHAT, TASK_2, TaskPhase::Idle, 1),
                        task_row(CHAT, DISCUSSION, TaskPhase::Idle, 1, DOC_3),
                    ],
                    vec![
                        bound_continuable(DOC, TASK),
                        bound_continuable(DOC_2, TASK_2),
                        bound_continuable(DOC_3, DISCUSSION),
                    ],
                ),
            );
            pump(harness, cx);
            let discussion = open(harness, cx, DISCUSSION, DOC_3);
            pump(harness, cx);
            let activate = |harness: &Harness, cx: &mut VisualTestContext, id: u64| {
                harness.shell.update(cx, |shell, cx| {
                    shell.set_right_active(RightSurface::Task(id), cx);
                });
                pump(harness, cx);
            };

            // Direct development: the contract, the managed chip, no
            // read-only chip.
            activate(harness, cx, direct);
            assert!(cx.debug_bounds("task-tab-managed-chip").is_some());
            assert!(cx.debug_bounds("task-tab-contract").is_some());
            assert!(cx.debug_bounds("task-tab-readonly-chip").is_none());
            assert!(
                cx.debug_bounds("task-tab-accept").is_none(),
                "still working"
            );

            // The old investigation: read-only for good, nothing published.
            activate(harness, cx, old);
            assert!(cx.debug_bounds("task-tab-readonly-chip").is_some());
            assert!(cx.debug_bounds("task-tab-managed-chip").is_none());
            assert!(cx.debug_bounds("task-tab-contract").is_none());
            assert!(cx.debug_bounds("task-tab-accept").is_none());

            // The discussion before it turns: read-only, nothing published.
            activate(harness, cx, discussion);
            assert!(cx.debug_bounds("task-tab-readonly-chip").is_some());
            assert!(cx.debug_bounds("task-tab-contract").is_none());

            // The frame says it turned: the same tab, now managed
            // development with its contract.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    2,
                    vec![
                        managed_row(CHAT, TASK, TaskPhase::Running, 2, "run-1"),
                        investigation_row(CHAT, TASK_2, TaskPhase::Idle, 1),
                        managed_row(CHAT, DISCUSSION, TaskPhase::Running, 2, "run-2"),
                    ],
                    vec![
                        bound_continuable(DOC, TASK),
                        bound_continuable(DOC_2, TASK_2),
                        bound_continuable(DOC_3, DISCUSSION),
                    ],
                ),
            );
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-readonly-chip").is_none(),
                "it is no longer read-only"
            );
            assert!(cx.debug_bounds("task-tab-managed-chip").is_some());
            assert!(cx.debug_bounds("task-tab-contract").is_some());
            assert!(cx.debug_bounds("task-tab-criterion-0").is_some());
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .is_empty(),
                "reading the tab sends nothing"
            );
        });
    }

    /// The managed-summary copy exists in both languages (task 24).
    #[test]
    fn orchestration_development_the_check_copy_exists_in_both_languages() {
        let _locale = crate::i18n::tests::locale_lock();
        assert_eq!(t!("terminal_panel.task.managed"), "Managed development");
        assert_eq!(t!("terminal_panel.task.accept"), "Confirm done");
        assert_eq!(
            t!("terminal_panel.task.phase.pending_check"),
            "Finished — waiting for your check"
        );
        assert_eq!(
            t!(
                "terminal_panel.task.contract_objective",
                objective = "Implement it"
            ),
            "Objective: Implement it"
        );
        rust_i18n::set_locale("zh-CN");
        assert_eq!(t!("terminal_panel.task.managed"), "受管开发");
        assert_eq!(t!("terminal_panel.task.accept"), "确认结束");
        assert_eq!(
            t!("terminal_panel.task.rework_placeholder"),
            "说明要修改什么…"
        );
        assert_eq!(
            t!("terminal_panel.task.phase.pending_check"),
            "已完成——等待你的检查"
        );
        assert_eq!(
            t!(
                "terminal_panel.task.contract_objective",
                objective = "实现它"
            ),
            "目标：实现它"
        );
    }
}
