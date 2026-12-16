//! The right-pane task tab (dynamic-orchestration task 12): one continued
//! conversation per finished child record, opened from the Subagent tab's
//! engine-verified continue entry.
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
    App, Context, Entity, EventEmitter, Render, SharedString, Subscription, div, prelude::*, px,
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

/// One task tab. An entity: it owns the follow-up input and the transcript
/// and emits the intents; the shell holds the map (like `subagent_tabs`)
/// and the RPC paths.
pub(super) struct TaskTab {
    state: Entity<AppState>,
    /// The root chat whose collection owns the task.
    pub(super) chat_id: String,
    /// The finished child document the task continues — the tab's identity
    /// until the first bind and the prefix's source either way.
    pub(super) doc_id: String,
    /// The bound task — `None` until the first follow-up created it.
    pub(super) task_id: Option<String>,
    pub(super) title: SharedString,
    /// The tab's own input target: Enter here sends the task's message and
    /// nothing else. Never the main composer.
    pub(super) input: Entity<ComposerInput>,
    transcript: Entity<Transcript>,
    /// A create/send/stop/continue RPC is in flight.
    pub(super) sending: bool,
    /// The last failed attempt's message, rendered beside a Retry when the
    /// attempt carried a first message (`pending`).
    pub(super) failure: Option<SharedString>,
    pub(super) pending: Option<TaskPending>,
    _input_events: Subscription,
}

impl EventEmitter<TaskTabEvent> for TaskTab {}

impl TaskTab {
    pub(super) fn new(
        state: Entity<AppState>,
        chat_id: String,
        doc_id: String,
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
        // exact), then the merged task view (prefix + own turns).
        let transcript = match &task_id {
            Some(task_id) => cx.new(|cx| {
                Transcript::for_task(state.clone(), chat_id.clone(), task_id.clone(), true, cx)
            }),
            None => cx.new(|cx| Transcript::for_doc(state.clone(), doc_id.clone(), false, cx)),
        };
        Self {
            state,
            chat_id,
            doc_id,
            task_id,
            title: title.into(),
            input,
            transcript,
            sending: false,
            failure: None,
            pending: None,
            _input_events: input_events,
        }
    }

    /// The transcript body the right pane renders.
    pub(super) fn transcript(&self) -> Entity<Transcript> {
        self.transcript.clone()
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

    fn fail(&mut self, message: SharedString, cx: &mut Context<Self>) {
        self.sending = false;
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
            .is_some_and(|sent| self.input.read(cx).text().trim() == sent.as_str());
        if clear {
            self.input.update(cx, |input, cx| input.set_text("", cx));
        }
        cx.notify();
    }
}

impl Render for TaskTab {
    /// The tab's footer: status line (phase / waiting reason / failure /
    /// the read-only note) over the input row (input · continue · stop ·
    /// send). The transcript above is rendered by the shell's surface arm.
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let view_supported = self.task_id.as_ref().is_none_or(|task_id| {
            self.state
                .read(cx)
                .tasks
                .task_view(&self.chat_id, task_id)
                .is_none_or(|view| !view.is_unsupported())
        });
        let row = self
            .task_id
            .as_ref()
            .and_then(|task_id| self.state.read(cx).tasks.task_row(&self.chat_id, task_id));
        let list_error = self.task_id.as_ref().and_then(|_| {
            let list = self.state.read(cx).tasks.root_list(&self.chat_id)?;
            match list.status() {
                crate::shell::task_state::TaskListStatus::Failed(error) => Some(error.clone()),
                _ => None,
            }
        });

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
        let status = match (&self.task_id, row) {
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
                    .child(t!("terminal_panel.task.readonly_prefix"))
                    .into_any_element(),
            ),
        };
        footer = footer.children(status);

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
        let can_send = !self.sending && !self.input.read(cx).text().trim().is_empty();
        let can_stop = row.is_some_and(|row| stop_offered(row.summary.phase));
        let can_continue = row.is_some_and(|row| continue_offered(row.summary.phase));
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
    if summary.access == TaskAccess::Investigation {
        line = line.child(
            div()
                .debug_selector(|| "task-tab-readonly-chip".into())
                .flex_none()
                .rounded(px(5.0))
                .px(px(5.0))
                .py(px(1.0))
                .text_size(crate::typography::ui_rems(10.0))
                .text_color(theme.text_faint)
                .border_1()
                .border_color(theme.border)
                .child(t!("terminal_panel.task.readonly")),
        );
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Muted,
    Active,
    Good,
    Bad,
}

/// The phase's copy and tone; every waiting reason names itself.
fn phase_copy(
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
            .find(|(_, tab)| tab.read(cx).doc_id == doc_id)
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
        let tab = cx.new(|cx| {
            TaskTab::new(
                state,
                chat_id.clone(),
                doc_id.clone(),
                bound_task.clone(),
                title.clone(),
                cx,
            )
        });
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
        match bound_task {
            Some(task_id) => self.bind_task_tab(id, task_id, cx),
            None => {
                // The unbound stage reads the finished document's own copy;
                // make sure a feed is alive (single-flight — the Subagent
                // tab usually holds it already; the frozen blob path is
                // superseded by a live replay of the same ended record).
                let doc_id = doc_id.clone();
                self.state
                    .update(cx, |s, cx| s.watch_subagent_doc(doc_id, cx));
            }
        }
        self.set_right_active(RightSurface::Task(id), cx);
    }

    /// Re-key a tab onto its task: pin the merged message view, swap the
    /// transcript, and release the document feed if nothing else shows it.
    pub(super) fn bind_task_tab(&mut self, id: u64, task_id: String, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        let (chat_id, doc_id) = {
            let tab = tab.read(cx);
            (tab.chat_id.clone(), tab.doc_id.clone())
        };
        self.state.update(cx, |s, cx| {
            s.watch_task_view(chat_id.clone(), task_id.clone(), cx)
        });
        tab.update(cx, |tab, cx| tab.bind_task(task_id, cx));
        self.release_doc_feed(&doc_id, cx);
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
                tab.doc_id == doc_id && tab.task_id.is_none()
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
        }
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

    /// The follow-up submit: unbound, the first message CREATES the task;
    /// bound, a deduplicated supplement. Both keep the draft until the
    /// RPC settles and store the attempt for the verbatim retry.
    fn send_task_followup(&mut self, id: u64, text: String, cx: &mut Context<Self>) {
        let Some(tab) = self.task_tabs.get(&id).cloned() else {
            return;
        };
        if text.is_empty() || tab.read(cx).sending {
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
        let (chat_id, doc_id, title) = {
            let tab = tab.read(cx);
            (
                tab.chat_id.clone(),
                tab.doc_id.clone(),
                tab.title.to_string(),
            )
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        match tab.read(cx).task_id.clone() {
            None => {
                tab.update(cx, |tab, _| {
                    tab.sending = true;
                    tab.pending = Some(TaskPending::Create {
                        request_id: request_id.clone(),
                        text: text.clone(),
                    });
                });
                let params = create_params(&chat_id, &request_id, &doc_id, &title, &text, &pieces);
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
        match pending {
            TaskPending::Create { .. } => {
                let (chat_id, doc_id, title) = {
                    let tab = tab.read(cx);
                    (
                        tab.chat_id.clone(),
                        tab.doc_id.clone(),
                        tab.title.to_string(),
                    )
                };
                let pieces = match self.task_model_pieces(cx) {
                    Ok(pieces) => pieces,
                    Err(message) => {
                        tab.update(cx, |tab, cx| tab.fail(message, cx));
                        return;
                    }
                };
                let params = create_params(&chat_id, &request_id, &doc_id, &title, &text, &pieces);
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
                let pieces = match self.task_model_pieces(cx) {
                    Ok(pieces) => pieces,
                    Err(message) => {
                        tab.update(cx, |tab, cx| tab.fail(message, cx));
                        return;
                    }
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
                        tab.update(cx, |tab, cx| tab.succeed(cx));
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

/// One `CreateChatTask` params object: the `legacyChild` source, the first
/// message, and the model pieces.
fn create_params(
    chat_id: &str,
    request_id: &str,
    doc_id: &str,
    title: &str,
    message: &str,
    pieces: &ModelPieces,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "chatId": chat_id,
        "requestId": request_id,
        "source": {"kind": "legacyChild", "docId": doc_id},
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
    use crate::EngineBootConfig;
    use crate::settings::UiSettings;
    use crate::shell::task_state::TaskViewKey;
    use crate::theme::Theme;
    use futures::StreamExt as _;
    use gpui::{App, TestAppContext, VisualTestContext};
    use std::time::Duration;

    use crate::watch_coordinator::WatchCoordinator;
    use holt_doc::{MessagePart, MessageRole, SessionMessageEntry, TranscriptFrame};
    use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSource, TaskSummary};
    use holt_rpc::orchestration::{
        ContinuableLegacyDoc as WireContinuable, TaskListFrame, TaskListTask, TaskUsageSummary,
    };
    use holt_rpc::{RpcError, RpcReply, RpcService, memory_client, methods};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    const CHAT: &str = "chat-1";
    const DOC: &str = "chat-1--sub--1";
    const TASK: &str = "task-1";

    // ------------------------------------------------------------------
    // Fake engine: the orchestration methods (list, messages, create,
    // command) with captured senders and a call log; the subagent doc
    // watch (parent transcript included) as pushable streams; everything
    // else parks so the standing watches idle quietly.
    // ------------------------------------------------------------------

    #[derive(Default)]
    struct FakeEngine {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        list_streams: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
        message_streams: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
        doc_streams: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<serde_json::Value>>>>,
        opens: Mutex<HashMap<String, u32>>,
        /// Scripted replies; `Err(text)` fails the call the way a real
        /// engine's refusal arrives (`RpcError::Failed`). Empty → the
        /// default success reply.
        create_replies: Mutex<VecDeque<Result<serde_json::Value, String>>>,
        command_replies: Mutex<VecDeque<Result<serde_json::Value, String>>>,
        list_unknown: Mutex<bool>,
        /// When set, WATCH_TASK_MESSAGES subscribes fail with this text —
        /// the wire shape of a real storage failure.
        message_error: Mutex<Option<String>>,
    }

    impl FakeEngine {
        fn calls(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().unwrap().clone()
        }

        fn calls_of(&self, method: &str) -> Vec<serde_json::Value> {
            self.calls()
                .into_iter()
                .filter(|(called, _)| called == method)
                .map(|(_, params)| params)
                .collect()
        }

        fn opens(&self, key: &str) -> u32 {
            self.opens.lock().unwrap().get(key).copied().unwrap_or(0)
        }

        fn push_list(&self, chat_id: &str, frame: &TaskListFrame) {
            let value = serde_json::to_value(frame).unwrap();
            self.push(&self.list_streams, chat_id, value);
        }

        fn push_message(&self, chat_id: &str, task_id: &str, value: serde_json::Value) {
            let label = format!("{chat_id}\u{0}{task_id}");
            self.push(&self.message_streams, &label, value);
        }

        fn push_doc(&self, chat_id: &str, value: serde_json::Value) {
            self.push(&self.doc_streams, chat_id, value);
        }

        fn push(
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

        fn stream_sender(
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
                    methods::CREATE_CHAT_TASK | methods::COMMAND_CHAT_TASK | methods::QUEUE_COMMAND
                ) {
                    calls.push((method.to_string(), params.clone()));
                }
            }
            match method {
                methods::WATCH_CHAT_TASKS => {
                    if *self.list_unknown.lock().unwrap() {
                        return Err(RpcError::UnknownMethod(method.to_string()));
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
                            }))
                        });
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
        fn register(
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

    struct Harness {
        shell: gpui::Entity<crate::shell::Shell>,
        state: gpui::Entity<AppState>,
        engine: Arc<FakeEngine>,
        runtime: tokio::runtime::Runtime,
        _data_dir: tempfile::TempDir,
    }

    fn pump(harness: &Harness, cx: &mut VisualTestContext) {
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
    fn advance_clock(cx: &mut VisualTestContext, duration: Duration) {
        cx.background_executor.advance_clock(duration);
    }

    fn with_harness(cx: &mut TestAppContext, body: impl FnOnce(&Harness, &mut VisualTestContext)) {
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

    fn entry(id: &str, role: MessageRole, text: &str) -> SessionMessageEntry {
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

    fn task_row(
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
            },
            usage: TaskUsageSummary::default(),
        }
    }

    fn list_frame(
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
        }
    }

    fn reset_frame(entries: Vec<SessionMessageEntry>) -> serde_json::Value {
        serde_json::to_value(&TranscriptFrame::Reset { reset: entries }).unwrap()
    }

    fn view_ids(harness: &Harness, cx: &VisualTestContext) -> Vec<String> {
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

    fn parent_ids(harness: &Harness, cx: &VisualTestContext) -> Vec<String> {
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

    fn unbound_continuable(doc: &str) -> WireContinuable {
        WireContinuable {
            doc_id: doc.into(),
            role: Some("explorer".into()),
            access: TaskAccess::Investigation,
            task_id: None,
        }
    }

    fn bound_continuable(doc: &str, task_id: &str) -> WireContinuable {
        WireContinuable {
            doc_id: doc.into(),
            role: None,
            access: TaskAccess::Investigation,
            task_id: Some(task_id.into()),
        }
    }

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
                    .find(|(_, tab)| tab.read(cx).doc_id == DOC)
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
                    .find(|(_, tab)| tab.read(cx).doc_id == DOC)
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
                    .find(|(_, tab)| tab.read(cx).doc_id == DOC)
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
                    .find(|(_, tab)| tab.read(cx).doc_id == DOC)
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
}
