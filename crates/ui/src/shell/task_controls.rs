//! A task tab's controls (dynamic-orchestration task 23, §3.5/§3.6/§3.8 —
//! REQ-02/03/04/05; AC-02/04/05): what a task waits on the user for,
//! handled where the task is — its tab — without going back to the main
//! composer.
//!
//! Three producers, each read off the task's own state:
//!
//! - **Approval** — a pending permission gate of the task's current run
//!   (task 21), off the task's transcript: the gated target, Allow once,
//!   Deny, the note row carrying the denial note. No "always allow" here —
//!   a task run's ceiling is the root chat's to widen, not this strip's.
//! - **Question** — the task's pending `ask_user` card: its options, one
//!   page per question, the note row the free-text answer.
//! - **Conflict** — an undecided write conflict of the task (task 22),
//!   off the root's task list: both demands and the disputed place, Keep
//!   the other change (the note row carries the note the task reads) or
//!   Apply this task's change.
//!
//! Every verdict names its target — the task, and for an approval the run
//! — so a click or a key reaches exactly the task whose card it was, and
//! the engine refuses one that was meant for another. The strip is
//! rebuilt from the task's state on every frame: an item that left it
//! takes its affordances with it (a spent card offers nothing), and a
//! reply is applied only to the item it was sent for — a late receipt
//! changes nothing else. A refused verdict keeps the note with the reason
//! beside it. The strip never takes the keyboard on its own (closing the
//! pane or switching chats steals no focus); it answers keys when focused
//! (arrows, digits, Enter) and the mouse always.
//!
//! The tab's follow-up input is not the strip's: the note row owns an
//! input of its own (the share sheet's pattern), so a draft follow-up
//! never leaves as a denial's reason.

use std::borrow::Cow;

use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable, KeyDownEvent, SharedString, Subscription,
    Window, div, prelude::*, px,
};
use holt_doc::{CardQuestion, SessionMessageEntry};
use holt_proto::{ApprovalVerdict, TaskPhase, TaskSummary, TaskWaitReason, ToolCall};
use holt_rpc::methods;
use holt_rpc::orchestration::{ConflictRuling, TaskConflict};

use crate::composer::approval_bar::{
    ApprovalBar, BarKind, BarVerdict, gate_prompt, question_prompt,
};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::i18n::t;
use crate::motion;
use crate::shell::task_state::TaskView;
use crate::theme::Theme;
use crate::transcript::pending_approval_tool;
use crate::transcript::question_card::pending_question;

use super::task_tab::{TaskTab, TaskTabEvent};

// ---------------------------------------------------------------------------
// Pure model
// ---------------------------------------------------------------------------

/// What a verdict does.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    /// A permission verdict for the task's current run.
    Approval(ApprovalVerdict),
    /// The answers to a question card, one per question.
    Answer(Vec<String>),
    /// The ruling on a write conflict.
    Rule(ConflictRuling),
}

/// One thing the task waits on the user for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Pending {
    /// A pending permission gate: the approval id, the gated call.
    Approval { id: String, call: ToolCall },
    /// A pending question card: the card id, its questions.
    Question {
        id: String,
        questions: Vec<CardQuestion>,
    },
    /// An undecided write conflict of the task.
    Conflict(TaskConflict),
}

impl Pending {
    /// The identity a verdict names: the approval, the card, or the
    /// conflict.
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Approval { id, .. } | Self::Question { id, .. } => id,
            Self::Conflict(card) => &card.id,
        }
    }

    /// How many questions the card holds.
    fn question_count(&self) -> usize {
        match self {
            Self::Question { questions, .. } => questions.len(),
            _ => 0,
        }
    }

    /// The strip's cursor for this item: the gate's rows, or a question's
    /// pages.
    fn bar(&self) -> ApprovalBar {
        match self {
            Self::Approval { .. } => ApprovalBar::new(self.id().to_owned(), BarKind::Gate, 0),
            Self::Question { questions, .. } => {
                ApprovalBar::new(self.id().to_owned(), BarKind::Question, questions.len())
            }
            Self::Conflict(_) => ApprovalBar::new(self.id().to_owned(), BarKind::Conflict, 0),
        }
    }
}

/// A verdict on its way out: the item it answers, what it does, and the
/// note it carries (a denial's reason, a "keep" ruling's word for the
/// task).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decision {
    pub(crate) item_id: String,
    pub(crate) action: Action,
    pub(crate) note: Option<String>,
}

/// One selectable row of the strip.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ControlOption {
    pub(crate) label: SharedString,
    pub(crate) action: Action,
    /// The row speaks in the refusal's tint.
    pub(crate) danger: bool,
}

/// What the strip shows for one pending item (one question page, for a
/// card).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Control {
    pub(crate) kind: BarKind,
    pub(crate) title: String,
    /// The mono lead line: the gated target, or the disputed file.
    pub(crate) target: Option<String>,
    /// The lines under it — a conflict's two demands.
    pub(crate) detail: Vec<SharedString>,
    pub(crate) options: Vec<ControlOption>,
    /// The note row's placeholder.
    pub(crate) note_placeholder: Cow<'static, str>,
    /// A question card's pager: the 1-based page and the question count.
    pub(crate) pager: Option<(usize, usize)>,
}

impl Control {
    /// A gate: the target and two verdicts — allow once, deny (the note
    /// row is the denial note).
    pub(crate) fn approval(call: &ToolCall) -> Self {
        let prompt = gate_prompt(call);
        Self {
            kind: prompt.kind,
            title: prompt.title,
            target: prompt.target,
            detail: Vec::new(),
            options: prompt
                .options
                .into_iter()
                .filter(|option| {
                    matches!(
                        option.verdict,
                        BarVerdict::Gate(
                            ApprovalVerdict::Allow | ApprovalVerdict::Deny { note: None }
                        )
                    )
                })
                .map(|option| ControlOption {
                    label: option.label,
                    action: match option.verdict {
                        BarVerdict::Gate(verdict) => Action::Approval(verdict),
                        _ => unreachable!("a gate option carries a verdict"),
                    },
                    danger: option.danger,
                })
                .collect(),
            note_placeholder: prompt.note_placeholder,
            pager: None,
        }
    }

    /// One page of a question card.
    pub(crate) fn question(questions: &[CardQuestion], page: usize) -> Self {
        let prompt = question_prompt(questions, page);
        Self {
            kind: prompt.kind,
            title: prompt.title,
            target: None,
            detail: Vec::new(),
            options: prompt
                .options
                .into_iter()
                .map(|option| ControlOption {
                    label: option.label,
                    action: match option.verdict {
                        BarVerdict::Question(answer) => Action::Answer(vec![answer]),
                        _ => unreachable!("a question option carries an answer"),
                    },
                    danger: option.danger,
                })
                .collect(),
            note_placeholder: prompt.note_placeholder,
            pager: prompt.pager,
        }
    }

    /// A conflict card: the disputed file and lines, both demands, and
    /// the two rulings — the note row is the note a "keep" ruling carries.
    pub(crate) fn conflict(card: &TaskConflict) -> Self {
        Self {
            kind: BarKind::Conflict,
            title: t!("terminal_panel.task.controls.conflict_title").into_owned(),
            target: Some(
                t!(
                    "terminal_panel.task.controls.conflict_where",
                    path = card.path.display().to_string(),
                    lines = card.lines.as_str()
                )
                .into_owned(),
            ),
            detail: vec![
                t!(
                    "terminal_panel.task.controls.conflict_mine",
                    change = card.mine.change.as_str()
                )
                .into(),
                match &card.theirs {
                    Some(theirs) => t!(
                        "terminal_panel.task.controls.conflict_theirs",
                        label = theirs.label.as_str(),
                        change = theirs.change.as_str()
                    )
                    .into(),
                    None => t!(
                        "terminal_panel.task.controls.conflict_theirs_unknown",
                        change = "—"
                    )
                    .into(),
                },
            ],
            options: vec![
                ControlOption {
                    label: t!("terminal_panel.task.controls.conflict_take").into(),
                    action: Action::Rule(ConflictRuling::TakeMine),
                    danger: false,
                },
                ControlOption {
                    label: t!("terminal_panel.task.controls.conflict_keep").into(),
                    action: Action::Rule(ConflictRuling::KeepTheirs),
                    danger: true,
                },
            ],
            note_placeholder: t!("terminal_panel.task.controls.conflict_note_placeholder"),
            pager: None,
        }
    }

    /// The row count: the options and the trailing note row.
    pub(crate) fn rows(&self) -> usize {
        self.options.len() + 1
    }

    /// The note row's index: after the options.
    pub(crate) fn note_row(&self) -> usize {
        self.options.len()
    }
}

/// What the task waits on the user for, in the order the tab offers it:
/// the gate first (it holds the run), then the question, then each
/// undecided conflict of the task.
pub(crate) fn pending_items(
    entries: &[SessionMessageEntry],
    conflicts: &[TaskConflict],
    task_id: &str,
) -> Vec<Pending> {
    let mut pending = Vec::new();
    if let Some((call, gate)) = pending_approval_tool(entries) {
        pending.push(Pending::Approval { id: gate.id, call });
    }
    if let Some((id, questions)) = pending_question(entries) {
        pending.push(Pending::Question { id, questions });
    }
    pending.extend(
        conflicts
            .iter()
            .filter(|card| card.task_id == task_id)
            .cloned()
            .map(Pending::Conflict),
    );
    pending
}

/// How many items of a task wait on the user, for its row in the task
/// list (task 23): the wait the record names, plus every undecided
/// conflict the frame carries for it — a conflict wait is one of them,
/// not one more.
pub(crate) fn pending_count(summary: &TaskSummary, conflicts: &[TaskConflict]) -> usize {
    let conflicts = conflicts
        .iter()
        .filter(|card| card.task_id == summary.task_id)
        .count();
    match summary.waiting_for.as_ref() {
        Some(
            holt_proto::TaskWaitReason::Approval
            | holt_proto::TaskWaitReason::Question { .. }
            | holt_proto::TaskWaitReason::User,
        ) => conflicts + 1,
        Some(holt_proto::TaskWaitReason::Conflict) => conflicts.max(1),
        // A finished managed task waits on the user's check (task 24) —
        // one to handle, like a wait the record names.
        _ if summary.phase == holt_proto::TaskPhase::PendingCheck => conflicts + 1,
        _ => conflicts,
    }
}

/// The strip for `item` on one question page.
pub(crate) fn control_for(item: &Pending, page: usize) -> Control {
    match item {
        Pending::Approval { call, .. } => Control::approval(call),
        Pending::Question { questions, .. } => Control::question(questions, page),
        Pending::Conflict(card) => Control::conflict(card),
    }
}

/// The note row's text as a note: trimmed, and `None` when blank.
fn trimmed(note: Option<String>) -> Option<String> {
    let note = note?.trim().to_string();
    (!note.is_empty()).then_some(note)
}

/// What pressing a strip row does.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Press {
    /// The row's verdict goes out.
    Send(Decision),
    /// A question page's answer was stashed; other pages remain.
    Stashed,
    /// Nothing to send — a blank note where one is the answer, or a row
    /// the control lacks.
    Nothing,
}

/// Press row `row` of `control` for `item`, with the note row's text: an
/// option sends its verdict (a question's option fills its page first —
/// the card submits once every page is answered), the note row sends the
/// kind's refusal (a gate's denial — blank is a plain deny — or a
/// conflict's "keep" ruling) or a question's free-text answer. A conflict
/// keeps the note whichever row sends the ruling.
pub(crate) fn press(
    item: &Pending,
    bar: &mut ApprovalBar,
    control: &Control,
    row: usize,
    note: Option<String>,
) -> Press {
    let note = trimmed(note);
    let Some(option) = control.options.get(row) else {
        if row != control.note_row() {
            return Press::Nothing;
        }
        let decision = |action, note| {
            Press::Send(Decision {
                item_id: item.id().to_owned(),
                action,
                note,
            })
        };
        return match control.kind {
            BarKind::Gate => decision(Action::Approval(ApprovalVerdict::Deny { note }), None),
            BarKind::Question => note.map_or(Press::Nothing, |text| {
                stash_question_answer(item, bar, text)
            }),
            BarKind::Conflict => note.map_or(Press::Nothing, |text| {
                decision(Action::Rule(ConflictRuling::KeepTheirs), Some(text))
            }),
            BarKind::Plan => Press::Nothing,
        };
    };
    // A question's option fills its page; the card submits when the last
    // page is answered.
    if let (Action::Answer(answers), BarKind::Question) = (&option.action, control.kind) {
        return answers.first().cloned().map_or(Press::Nothing, |text| {
            stash_question_answer(item, bar, text)
        });
    }
    // A conflict's "keep" ruling carries the note, whichever row sends it.
    let note = matches!(option.action, Action::Rule(ConflictRuling::KeepTheirs))
        .then_some(note)
        .flatten();
    Press::Send(Decision {
        item_id: item.id().to_owned(),
        action: option.action.clone(),
        note,
    })
}

fn stash_question_answer(item: &Pending, bar: &mut ApprovalBar, answer: String) -> Press {
    let Some(slot) = bar.answers.get_mut(bar.page) else {
        return Press::Nothing;
    };
    *slot = Some(answer);
    let Some(answers) = bar.answers.iter().cloned().collect::<Option<Vec<_>>>() else {
        let page = bar.page;
        let next = (page + 1..bar.answers.len())
            .find(|&index| bar.answers[index].is_none())
            .or((0..page).find(|&index| bar.answers[index].is_none()));
        if let Some(target) = next {
            bar.page = target;
            bar.selection = 0;
        }
        return Press::Stashed;
    };
    Press::Send(Decision {
        item_id: item.id().to_owned(),
        action: Action::Answer(answers),
        note: None,
    })
}

/// The task a verdict names, read off the tab and its row when the
/// verdict is sent.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub(crate) chat_id: String,
    pub(crate) task_id: String,
    /// The task's current run: an approval names it, so a verdict meant
    /// for an earlier run is refused instead of releasing this one's gate.
    pub(crate) run_id: Option<String>,
    /// The requirements version a ruling is checked against.
    pub(crate) revision: u32,
}

/// The RPC a decision sends. Every request names its target — the
/// approval its task and run, the question its task, the ruling its
/// conflict and revision — so one meant for another task's item is
/// refused by the engine rather than applied.
pub(crate) fn decision_params(
    decision: &Decision,
    target: &Target,
    request_id: &str,
) -> (&'static str, serde_json::Value) {
    match &decision.action {
        Action::Approval(verdict) => {
            let mut params = serde_json::json!({
                "approvalId": decision.item_id,
                "verdict": verdict,
                "taskId": target.task_id,
            });
            if let Some(run_id) = &target.run_id {
                params["runId"] = serde_json::Value::String(run_id.clone());
            }
            (methods::RESOLVE_APPROVAL, params)
        }
        Action::Answer(answers) => (
            methods::SETTLE_QUESTION,
            serde_json::json!({
                "chatId": target.chat_id,
                "cardId": decision.item_id,
                "taskId": target.task_id,
                "choices": answers,
            }),
        ),
        Action::Rule(ruling) => {
            let mut params = serde_json::json!({
                "chatId": target.chat_id,
                "requestId": request_id,
                "kind": "resolveConflict",
                "taskId": target.task_id,
                "targetRevision": target.revision,
                "conflictId": decision.item_id,
                "ruling": ruling,
            });
            if let Some(note) = &decision.note {
                params["note"] = serde_json::Value::String(note.clone());
            }
            (methods::COMMAND_CHAT_TASK, params)
        }
    }
}

// ---------------------------------------------------------------------------
// The strip's state
// ---------------------------------------------------------------------------

/// A task tab's controls strip (task 23): the one item it shows, the
/// cursor over its rows, its own note input, and the verdict in flight.
pub(super) struct TaskControls {
    /// The strip's own focus handle: never focused on its own — it
    /// answers keys once the user clicks it, and whoever held the keyboard
    /// keeps it across a pane close or a chat switch.
    pub(super) focus: FocusHandle,
    /// The item the strip shows: the task's first pending one.
    item: Option<Pending>,
    /// The cursor over the shown item's rows; a question card's page.
    bar: Option<ApprovalBar>,
    /// The note row's own input — never the tab's follow-up input.
    note: Entity<ComposerInput>,
    /// A verdict is in flight for the shown item.
    pub(super) sending: bool,
    /// The last refused verdict's reason, kept until the item changes or
    /// another verdict goes out.
    failure: Option<SharedString>,
    /// Items answered here whose frame has not caught up yet — they offer
    /// nothing until the doc or the list marks them settled.
    answered: Vec<String>,
    _note_events: Subscription,
}

impl TaskControls {
    pub(super) fn new(cx: &mut Context<TaskTab>) -> Self {
        let placeholder: SharedString =
            t!("terminal_panel.task.controls.conflict_note_placeholder").into();
        let note = cx.new(|cx| ComposerInput::new(placeholder, cx));
        let note_events = cx.subscribe(
            &note,
            |this: &mut TaskTab, _, event: &ComposerInputEvent, cx| match event {
                // Enter in the note row is its verdict: the denial, the
                // answer, or the "keep" ruling with the note.
                ComposerInputEvent::Submitted => this.press_controls_note(cx),
                // The row's enabled state reads the note — a keystroke
                // must repaint the strip.
                ComposerInputEvent::Edited | ComposerInputEvent::ViewportChanged => cx.notify(),
                _ => {}
            },
        );
        Self {
            focus: cx.focus_handle(),
            item: None,
            bar: None,
            note,
            sending: false,
            failure: None,
            answered: Vec::new(),
            _note_events: note_events,
        }
    }

    /// An unbound tab offers nothing. Already clear, it touches nothing:
    /// the strip is reconciled on every frame, and resetting the note row
    /// would repaint the tab for nothing — every frame, without end.
    fn clear(&mut self, cx: &mut Context<TaskTab>) {
        if self.item.is_none()
            && !self.sending
            && self.failure.is_none()
            && self.answered.is_empty()
            && self.note.read(cx).text().is_empty()
        {
            return;
        }
        self.item = None;
        self.bar = None;
        self.sending = false;
        self.failure = None;
        self.answered.clear();
        self.reset_note(None, cx);
    }

    /// Empty the note row unless it already is, and move its placeholder
    /// only when it differs — a reset is a repaint, never a per-frame one.
    fn reset_note(&mut self, placeholder: Option<Cow<'static, str>>, cx: &mut Context<TaskTab>) {
        let note = self.note.clone();
        note.update(cx, |input, cx| {
            if !input.text().is_empty() {
                input.set_text("", cx);
            }
            if let Some(placeholder) = placeholder {
                let current: &str = input.placeholder().as_ref();
                let wanted: &str = placeholder.as_ref();
                if current != wanted {
                    input.set_placeholder(placeholder, cx);
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Task tab glue
// ---------------------------------------------------------------------------

impl TaskTab {
    /// Re-read the strip off the task's state: what still pends, what was
    /// answered here, and which item shows. An item that left the state
    /// (a settled gate, a stamped card, a ruled conflict) takes its rows
    /// with it — a spent card offers nothing.
    pub(super) fn reconcile_controls(&mut self, cx: &mut Context<Self>) {
        let Some(task_id) = self.task_id.clone() else {
            self.controls.clear(cx);
            return;
        };
        let pending = {
            let state = self.state.read(cx);
            let entries = state
                .tasks
                .task_view(&self.chat_id, &task_id)
                .map_or(&[][..], TaskView::entries);
            let summary = state
                .tasks
                .task_row(&self.chat_id, &task_id)
                .map(|row| &row.summary);
            let mut pending =
                pending_items(entries, state.tasks.conflicts(&self.chat_id), &task_id);
            // The transcript may publish a question before the task parks on
            // its card. Only the row's exact wait makes that card actionable;
            // approvals and conflicts keep their own independent producers.
            pending.retain(|item| match item {
                Pending::Question { id, .. } => summary.is_some_and(|summary| {
                    summary.phase == TaskPhase::Waiting
                        && matches!(
                            summary.waiting_for.as_ref(),
                            Some(TaskWaitReason::Question { card_id }) if card_id == id
                        )
                }),
                Pending::Approval { .. } | Pending::Conflict(_) => true,
            });
            pending
        };
        let controls = &mut self.controls;
        // An answered item that left the state needs no suppression.
        controls
            .answered
            .retain(|id| pending.iter().any(|item| item.id() == id));
        let next = pending
            .into_iter()
            .find(|item| !controls.answered.iter().any(|id| id == item.id()));
        if controls.item.as_ref().map(Pending::id) != next.as_ref().map(Pending::id) {
            controls.item = next;
            controls.bar = controls.item.as_ref().map(Pending::bar);
            controls.sending = false;
            controls.failure = None;
            let placeholder = controls
                .item
                .as_ref()
                .map(|item| control_for(item, 0).note_placeholder);
            controls.reset_note(placeholder, cx);
        } else if let (Some(shown), Some(bar)) = (controls.item.as_mut(), controls.bar.as_mut()) {
            // A card that changed shape keeps the answers it already has.
            if bar.answers.len() != shown.question_count() {
                bar.answers.resize(shown.question_count(), None);
            }
        }
    }

    /// A strip that ran out of items hands the keyboard it held to the
    /// tab's own input — nothing else's, and nothing when someone else
    /// already holds it.
    pub(super) fn settle_controls_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.controls.item.is_none() && self.controls.focus.is_focused(window) {
            let handle = self.input.focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    /// The strip's panel, or `None` when nothing waits on the user.
    pub(super) fn render_task_controls(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let item = self.controls.item.clone()?;
        let bar = self.controls.bar.clone()?;
        let control = control_for(&item, bar.page);
        let theme = Theme::of(cx).clone();
        let sending = self.controls.sending;
        let rows = control.rows();
        let selection = bar.selection.min(bar.note_row(rows));
        let note_row = bar.note_row(rows);
        let input_focused = self.controls.note.focus_handle(cx).is_focused(window);
        let note_selected = selection == note_row && !input_focused;

        let number_chip = |ix: usize, selected: bool| {
            div()
                .flex_none()
                .size(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .bg(if selected {
                    crate::theme::ink(0.16)
                } else {
                    crate::theme::ink(0.05)
                })
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(if selected {
                    theme.text
                } else {
                    theme.text_muted.opacity(0.6)
                })
                .child(SharedString::from(format!("{}", ix + 1)))
        };
        let row_frame = |selected: bool, key: String| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .px(px(12.0))
                .py(px(7.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(if selected {
                    crate::theme::ink(0.16)
                } else {
                    gpui::transparent_black()
                })
                .bg(if selected {
                    crate::theme::ink(0.09)
                } else {
                    motion::hover_blend(&key, gpui::transparent_black(), crate::theme::ink(0.06))
                })
        };

        // A question's answered page marks the stashed option with a check.
        let stashed = match control.kind {
            BarKind::Question => bar.answers.get(bar.page).cloned().flatten(),
            BarKind::Gate | BarKind::Plan | BarKind::Conflict => None,
        };
        let options = control.options.iter().enumerate().map(|(ix, option)| {
            let selected = ix == selection;
            let chosen = matches!(
                (&option.action, &stashed),
                (Action::Answer(answers), Some(answer)) if answers.first() == Some(answer)
            );
            row_frame(selected, format!("task-controls-option-{ix}"))
                .id(("task-controls-option", ix))
                .debug_selector(move || format!("task-controls-option-{ix}"))
                .on_hover(motion::hover_listener(format!("task-controls-option-{ix}")))
                .when(!sending, |row| {
                    row.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.press_controls(ix, cx);
                        }))
                })
                .child(number_chip(ix, selected))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(crate::typography::ui_rems(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if option.danger {
                            theme.danger_muted
                        } else if selected {
                            theme.text
                        } else {
                            theme.text.opacity(0.9)
                        })
                        .when(chosen, |label| {
                            label.child(div().mr(px(6.0)).text_color(theme.success).child("✓"))
                        })
                        .child(option.label.clone()),
                )
        });
        let note = row_frame(note_selected, "task-controls-note".to_string())
            .id("task-controls-note")
            .debug_selector(|| "task-controls-note".into())
            .on_hover(motion::hover_listener("task-controls-note"))
            .cursor_text()
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.focus_controls_note(window, cx);
            }))
            .child(number_chip(note_row, note_selected))
            .child(div().flex_1().min_w_0().child(self.controls.note.clone()));

        let mut panel = div()
            .id("task-controls")
            .debug_selector(|| "task-controls".into())
            .track_focus(&self.controls.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_controls_key(event, window, cx);
            }))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border)
            .bg(crate::theme::ink(0.02))
            .px(px(10.0))
            .py(px(8.0))
            .child(
                div()
                    .text_size(crate::typography::ui_rems(12.5))
                    .line_height(px(17.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(control.title.clone()),
            )
            // The question card's pager: which of the agent's questions
            // this page answers, flanked by click affordances for the ←/→
            // keys.
            .when_some(control.pager, |panel, (page, total)| {
                let page_arrow = |glyph: &'static str, enabled: bool, delta: isize| {
                    div()
                        .id(SharedString::from(format!("task-controls-page-{glyph}")))
                        .when(enabled && !sending, |el| {
                            el.cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.step_controls_page(delta, cx);
                                }))
                        })
                        .flex_none()
                        .px(px(4.0))
                        .text_size(crate::typography::ui_rems(13.0))
                        .line_height(px(14.0))
                        .text_color(if enabled {
                            theme.text_muted.opacity(0.9)
                        } else {
                            theme.text_muted.opacity(0.3)
                        })
                        .child(glyph)
                };
                panel.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .child(page_arrow("‹", page > 1, -1))
                        .child(
                            div()
                                .debug_selector(|| "task-controls-pager".into())
                                .text_size(crate::typography::ui_rems(11.0))
                                .text_color(theme.text_muted.opacity(0.7))
                                .child(SharedString::from(format!("{page}/{total}"))),
                        )
                        .child(page_arrow("›", page < total, 1)),
                )
            })
            // The target leads when the item has one: a bare mono line.
            .when_some(control.target.clone(), |panel, target| {
                panel.child(
                    div()
                        .debug_selector(|| "task-controls-target".into())
                        .w_full()
                        .font_family(theme.font_mono.clone())
                        .text_size(crate::typography::ui_rems(12.0))
                        .line_height(px(17.0))
                        .text_color(theme.text)
                        .truncate()
                        .child(SharedString::from(target)),
                )
            })
            .children(control.detail.iter().enumerate().map(|(ix, line)| {
                div()
                    .debug_selector(move || format!("task-controls-detail-{ix}"))
                    .w_full()
                    .font_family(theme.font_mono.clone())
                    .text_size(crate::typography::ui_rems(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.text_muted)
                    .child(line.clone())
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(options)
                    .child(note),
            );
        if sending {
            panel = panel.child(
                div()
                    .debug_selector(|| "task-controls-sending".into())
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_faint)
                    .child(t!("terminal_panel.task.controls.sending")),
            );
        }
        if let Some(failure) = self.controls.failure.clone() {
            panel = panel.child(
                div()
                    .debug_selector(|| "task-controls-failure".into())
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.danger_muted.opacity(0.9))
                    .child(
                        crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                            .size(px(12.0))
                            .flex_none(),
                    )
                    .child(div().min_w_0().flex_1().child(t!(
                        "terminal_panel.task.controls.failure",
                        reason = failure.to_string()
                    ))),
            );
        }
        Some(panel.into_any_element())
    }

    /// Keys on the strip: arrows move (and page a multi-question card),
    /// digits jump, Enter confirms — an option sends, the note row
    /// focuses the note input, whose Enter sends the note. A focused note
    /// input keeps its own keys.
    pub(super) fn on_controls_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controls.note.focus_handle(cx).is_focused(window) {
            return;
        }
        let (Some(item), Some(bar)) = (self.controls.item.clone(), self.controls.bar.clone())
        else {
            return;
        };
        let control = control_for(&item, bar.page);
        let rows = control.rows();
        let key = event.keystroke.key.as_str();
        if key == "up" || key == "down" {
            if let Some(bar) = self.controls.bar.as_mut() {
                bar.move_by(if key == "up" { -1 } else { 1 }, rows);
            }
            cx.stop_propagation();
            cx.notify();
        } else if key == "left" || key == "right" {
            if control.pager.is_some() {
                self.step_controls_page(if key == "left" { -1 } else { 1 }, cx);
            }
            cx.stop_propagation();
        } else if let Ok(digit) = key.parse::<usize>()
            && (1..=9).contains(&digit)
            && !event.keystroke.modifiers.modified()
        {
            let Some(bar) = self.controls.bar.as_mut() else {
                return;
            };
            if bar.press_number(digit, rows) {
                cx.stop_propagation();
                self.confirm_controls(window, cx);
            }
        } else if key == "enter" {
            self.confirm_controls(window, cx);
            cx.stop_propagation();
        }
    }

    /// Enter on the cursor row: an option sends, the note row hands the
    /// keyboard to the note input.
    fn confirm_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(item), Some(bar)) = (self.controls.item.clone(), self.controls.bar.clone())
        else {
            return;
        };
        let control = control_for(&item, bar.page);
        if bar.selection == bar.note_row(control.rows()) {
            self.focus_controls_note(window, cx);
            return;
        }
        self.press_controls(bar.selection, cx);
    }

    /// Send the verdict of option row `row` — for the item the strip
    /// shows now, never one it has left.
    fn press_controls(&mut self, row: usize, cx: &mut Context<Self>) {
        self.press_controls_row(Some(row), cx);
    }

    /// Send the note row's verdict.
    fn press_controls_note(&mut self, cx: &mut Context<Self>) {
        self.press_controls_row(None, cx);
    }

    fn press_controls_row(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        if self.controls.sending {
            return;
        }
        let Some(item) = self.controls.item.clone() else {
            return;
        };
        let outcome = {
            let Some(bar) = self.controls.bar.as_mut() else {
                return;
            };
            let control = control_for(&item, bar.page);
            let row = row.unwrap_or_else(|| control.note_row());
            let note = Some(self.controls.note.read(cx).text().to_string());
            press(&item, bar, &control, row, note)
        };
        match outcome {
            Press::Send(decision) => {
                self.controls.failure = None;
                cx.emit(TaskTabEvent::Decide { decision });
            }
            Press::Stashed => {
                // The page's answer rides the card; the note row empties
                // for the next question.
                self.controls
                    .note
                    .update(cx, |input, cx| input.set_text("", cx));
                cx.notify();
            }
            Press::Nothing => cx.notify(),
        }
    }

    fn focus_controls_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.controls.note.focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// ←/→ steps between a question card's pages while any question is
    /// unanswered (the card submits the moment all are). Re-entering an
    /// answered page restores its answer as the cursor: the matching
    /// option row, or the text back into the note input.
    fn step_controls_page(&mut self, delta: isize, cx: &mut Context<Self>) {
        let (Some(item), Some(bar)) = (self.controls.item.clone(), self.controls.bar.clone())
        else {
            return;
        };
        let Some((_, total)) = control_for(&item, bar.page).pager else {
            return;
        };
        let next = bar.page as isize + delta;
        if next < 0 || next as usize >= total {
            return;
        }
        let target = next as usize;
        let stashed = bar.answers.get(target).cloned().flatten();
        if let Some(bar) = self.controls.bar.as_mut() {
            bar.page = target;
            bar.selection = 0;
        }
        let control = control_for(&item, target);
        let restored = stashed.as_ref().and_then(|answer| {
            control.options.iter().position(|option| {
                matches!(&option.action, Action::Answer(answers) if answers.first() == Some(answer))
            })
        });
        if let Some(bar) = self.controls.bar.as_mut() {
            bar.selection = restored.unwrap_or(0);
        }
        let text = match (&stashed, restored) {
            (Some(text), None) => text.clone(),
            _ => String::new(),
        };
        self.controls
            .note
            .update(cx, |input, cx| input.set_text(text, cx));
        cx.notify();
    }

    /// The reply to a verdict, applied only to the item it was sent for:
    /// one that outlived its item (the strip moved on before it landed)
    /// changes nothing. A landed verdict holds the item down until its
    /// frame marks it settled; a refused one keeps the note and shows the
    /// reason.
    pub(super) fn controls_settled(
        &mut self,
        decision: &Decision,
        settled: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        if self.controls.item.as_ref().map(Pending::id) != Some(decision.item_id.as_str()) {
            return;
        }
        self.controls.sending = false;
        match settled {
            Ok(()) => {
                self.controls.failure = None;
                self.controls.answered.push(decision.item_id.clone());
                self.controls
                    .note
                    .update(cx, |input, cx| input.set_text("", cx));
            }
            Err(reason) => self.controls.failure = Some(reason.into()),
        }
        cx.notify();
    }

    /// A verdict the shell could not even send (no engine, no list): the
    /// reason stands on the strip, the note stays.
    pub(super) fn controls_fail(&mut self, reason: SharedString, cx: &mut Context<Self>) {
        self.controls.sending = false;
        self.controls.failure = Some(reason);
        cx.notify();
    }

    /// Whether the strip shows exactly `decision`'s item with nothing in
    /// flight — the check every verdict passes before anything is sent.
    pub(super) fn shows_decision(&self, decision: &Decision) -> bool {
        !self.controls.sending
            && self.controls.item.as_ref().map(Pending::id) == Some(decision.item_id.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::RightSurface;
    use crate::shell::task_test_support::support::*;
    use gpui::{App, TestAppContext, VisualTestContext};
    use holt_proto::{TaskInboxDigest, TaskWaitReason};
    use serde_json::json;

    const TASK_2: &str = "task-2";
    const DOC_2: &str = "chat-1--sub--2";

    fn gated(id: &str, path: &str) -> Pending {
        Pending::Approval {
            id: format!("{id}-gate"),
            call: ToolCall::WriteFile {
                path: path.into(),
                content: None,
            },
        }
    }

    fn card(id: &str, questions: Vec<CardQuestion>) -> Pending {
        Pending::Question {
            id: id.into(),
            questions,
        }
    }

    fn conflict(id: &str, task_id: &str) -> Pending {
        Pending::Conflict(conflict_card(id, task_id))
    }

    fn target(run_id: Option<&str>) -> Target {
        Target {
            chat_id: CHAT.into(),
            task_id: "task-1".into(),
            run_id: run_id.map(str::to_owned),
            revision: 7,
        }
    }

    /// Press a row with no note typed, and unwrap the verdict it sends.
    fn sent(item: &Pending, row: usize) -> Decision {
        let mut bar = item.bar();
        let control = control_for(item, 0);
        match press(item, &mut bar, &control, row, None) {
            Press::Send(decision) => decision,
            other => panic!("row {row} sends a verdict, got {other:?}"),
        }
    }

    /// The gate comes first, then the question, then the task's own
    /// conflicts — and a settled gate or card offers nothing.
    #[test]
    fn orchestration_task_controls_the_gate_leads_then_the_question_then_the_conflicts() {
        let entries = vec![
            gated_entry("w-1", "/work/a.rs"),
            question_entry(
                "q-1",
                vec![question("Prefix or suffix?", &["prefix", "suffix"])],
            ),
        ];
        let conflicts = vec![conflict_card("c-1", "task-1"), conflict_card("c-2", TASK_2)];
        let pending = pending_items(&entries, &conflicts, "task-1");
        assert_eq!(
            pending.iter().map(Pending::id).collect::<Vec<_>>(),
            vec!["w-1-gate", "q-1", "c-1"]
        );
        let settled = vec![settled_entry("w-1", "/work/a.rs")];
        assert!(pending_items(&settled, &[], "task-1").is_empty());
    }

    /// A gate offers allow and deny — never a session grant — with the
    /// gated file as its lead line; a conflict offers both rulings with
    /// both demands and the disputed place.
    #[test]
    fn orchestration_task_controls_each_item_offers_exactly_its_verdicts() {
        let _locale = crate::i18n::tests::locale_lock();
        let gate = Control::approval(&ToolCall::EditFile {
            path: "/work/a.rs".into(),
            old_string: None,
            new_string: None,
        });
        assert_eq!(gate.kind, BarKind::Gate);
        assert_eq!(gate.target.as_deref(), Some("/work/a.rs"));
        assert_eq!(gate.options.len(), 2, "no session grant from a task");
        assert_eq!(
            gate.options[0].action,
            Action::Approval(ApprovalVerdict::Allow)
        );
        assert!(matches!(
            gate.options[1].action,
            Action::Approval(ApprovalVerdict::Deny { note: None })
        ));
        assert!(gate.options[1].danger);
        assert_eq!(gate.rows(), 3);

        let conflict = Control::conflict(&conflict_card("c-1", "task-1"));
        assert_eq!(conflict.kind, BarKind::Conflict);
        assert!(conflict.target.as_deref().is_some_and(|line| {
            line.contains("settings.toml") && line.contains("after line 1")
        }));
        assert_eq!(conflict.detail.len(), 2);
        assert!(conflict.detail[0].contains("debug = false"));
        assert!(
            conflict.detail[1].contains("Remove debug")
                && conflict.detail[1].contains("- debug = true")
        );
        assert_eq!(
            conflict.options[0].action,
            Action::Rule(ConflictRuling::TakeMine)
        );
        assert_eq!(
            conflict.options[1].action,
            Action::Rule(ConflictRuling::KeepTheirs)
        );
        assert!(conflict.options[1].danger);
    }

    /// The row's count: a wait the user lifts is one, each undecided
    /// conflict is one, and a conflict wait is not counted twice.
    #[test]
    fn orchestration_task_controls_the_count_names_each_wait_once() {
        let summary = |waiting_for: Option<holt_proto::TaskWaitReason>| TaskSummary {
            waiting_for,
            ..task_row(CHAT, "task-1", TaskPhase::Waiting, 1, DOC).summary
        };
        let conflicts = vec![conflict_card("c-1", "task-1"), conflict_card("c-2", TASK_2)];
        assert_eq!(
            pending_count(&summary(Some(TaskWaitReason::Approval)), &conflicts),
            2
        );
        assert_eq!(
            pending_count(&summary(Some(TaskWaitReason::Conflict)), &conflicts),
            1
        );
        assert_eq!(
            pending_count(&summary(Some(TaskWaitReason::Conflict)), &[]),
            1
        );
        assert_eq!(
            pending_count(&summary(Some(TaskWaitReason::Slot)), &[]),
            0,
            "a slot wait is not the user's to lift"
        );
        assert_eq!(pending_count(&summary(None), &conflicts), 1);
        assert_eq!(pending_count(&summary(None), &[]), 0);
    }

    /// The conflict copy and the failure line exist in both languages.
    #[test]
    fn orchestration_task_controls_the_conflict_copy_exists_in_both_languages() {
        let _locale = crate::i18n::tests::locale_lock();
        let english = Control::conflict(&conflict_card("c-1", "task-1"));
        assert_eq!(english.title, "Two changes on the same lines");
        assert_eq!(english.options[1].label, "Keep the other change");
        assert_eq!(
            t!(
                "terminal_panel.task.controls.failure",
                reason = "the list is not ready"
            ),
            "Couldn't send: the list is not ready"
        );
        assert_eq!(
            t!("terminal_panel.task.supplements_waiting", count = 2_u32),
            "Delivered, not read yet: 2"
        );
        rust_i18n::set_locale("zh-CN");
        let chinese = Control::conflict(&conflict_card("c-1", "task-1"));
        assert_eq!(chinese.title, "同一段出现了两项改动");
        assert_eq!(chinese.options[1].label, "保留另一项改动");
        assert!(chinese.detail[0].contains("本任务"), "{:?}", chinese.detail);
        assert!(chinese.target.as_deref().unwrap().contains("——"));
        assert_eq!(
            t!("chat_controls.tasks_pending", count = 2_u64),
            "2 项待处理——打开任务"
        );
        assert_eq!(
            t!(
                "terminal_panel.task.controls.failure",
                reason = "the list is not ready"
            ),
            "发送失败：the list is not ready"
        );
        assert_eq!(t!("terminal_panel.task.controls.sending"), "发送中…");
        assert_eq!(
            t!("terminal_panel.task.supplements_waiting", count = 2_u32),
            "已送达、尚未读取：2"
        );
    }

    /// Every press names the item it was made on and the task it belongs
    /// to: an approval carries the task and its run, a question the task,
    /// a ruling the conflict and the revision. A question's pages fill
    /// one by one and submit together; a conflict's "keep" carries the
    /// note and nothing else does.
    #[test]
    fn orchestration_task_controls_every_press_names_its_item_and_its_target() {
        let gate = gated("w-1", "/work/a.rs");

        let allow = sent(&gate, 0);
        assert_eq!(
            decision_params(&allow, &target(Some("run-1")), "req"),
            (
                methods::RESOLVE_APPROVAL,
                json!({
                    "approvalId": "w-1-gate",
                    "verdict": {"kind": "allow"},
                    "taskId": "task-1",
                    "runId": "run-1",
                })
            )
        );
        // Without a run on the row the task alone is named.
        let deny = sent(&gate, 1);
        assert_eq!(
            decision_params(&deny, &target(None), "req").1,
            json!({
                "approvalId": "w-1-gate",
                "verdict": {"kind": "deny"},
                "taskId": "task-1",
            })
        );
        // The note row denies with the note — blank is a plain deny.
        let mut bar = gate.bar();
        let control = control_for(&gate, 0);
        assert_eq!(
            press(
                &gate,
                &mut bar,
                &control,
                control.note_row(),
                Some(" not here ".into())
            ),
            Press::Send(Decision {
                item_id: "w-1-gate".into(),
                action: Action::Approval(ApprovalVerdict::Deny {
                    note: Some("not here".into())
                }),
                note: None,
            })
        );
        assert_eq!(
            press(
                &gate,
                &mut bar,
                &control,
                control.note_row(),
                Some("  ".into())
            ),
            Press::Send(deny.clone())
        );
        assert_eq!(
            press(&gate, &mut bar, &control, control.rows(), None),
            Press::Nothing
        );

        // A one-question card answers with the option, or the note's text.
        let single = card(
            "q-1",
            vec![question("Prefix or suffix?", &["prefix", "suffix"])],
        );
        let option = sent(&single, 1);
        assert_eq!(
            decision_params(&option, &target(Some("run-1")), "req"),
            (
                methods::SETTLE_QUESTION,
                json!({
                    "chatId": CHAT,
                    "cardId": "q-1",
                    "taskId": "task-1",
                    "choices": ["suffix"],
                })
            )
        );
        let mut bar = single.bar();
        let control = control_for(&single, 0);
        assert_eq!(
            press(
                &single,
                &mut bar,
                &control,
                control.note_row(),
                Some("a third way".into())
            ),
            Press::Send(Decision {
                item_id: "q-1".into(),
                action: Action::Answer(vec!["a third way".into()]),
                note: None,
            })
        );
        assert_eq!(
            press(&single, &mut bar, &control, control.note_row(), None),
            Press::Nothing
        );

        // A two-question card stashes the first answer, opens the other
        // page, and submits both in question order whichever was
        // answered first.
        let double = card(
            "q-2",
            vec![
                question("Prefix or suffix?", &["prefix", "suffix"]),
                question("Where?", &["top", "bottom"]),
            ],
        );
        let mut bar = double.bar();
        let control = control_for(&double, 0);
        assert_eq!(control.pager, Some((1, 2)));
        assert_eq!(press(&double, &mut bar, &control, 1, None), Press::Stashed);
        assert_eq!((bar.page, bar.selection), (1, 0));
        let second = control_for(&double, 1);
        assert_eq!(
            press(&double, &mut bar, &second, 0, None),
            Press::Send(Decision {
                item_id: "q-2".into(),
                action: Action::Answer(vec!["suffix".into(), "top".into()]),
                note: None,
            })
        );

        // A free-text note on a multi-question card stashes only its page and
        // advances to the next unanswered page before submitting all answers.
        let mut bar = double.bar();
        let first = control_for(&double, 0);
        assert_eq!(
            press(
                &double,
                &mut bar,
                &first,
                first.note_row(),
                Some("  custom first  ".into())
            ),
            Press::Stashed
        );
        assert_eq!(bar.answers, vec![Some("custom first".into()), None]);
        assert_eq!((bar.page, bar.selection), (1, 0));
        let second = control_for(&double, 1);
        assert_eq!(
            press(
                &double,
                &mut bar,
                &second,
                second.note_row(),
                Some("custom second".into())
            ),
            Press::Send(Decision {
                item_id: "q-2".into(),
                action: Action::Answer(vec!["custom first".into(), "custom second".into()]),
                note: None,
            })
        );

        // A conflict rules by its id at the row's revision; the note rides
        // a "keep" only.
        let card = conflict("c-1", "task-1");
        let take = sent(&card, 0);
        assert_eq!(
            decision_params(&take, &target(Some("run-1")), "req-1"),
            (
                methods::COMMAND_CHAT_TASK,
                json!({
                    "chatId": CHAT,
                    "requestId": "req-1",
                    "kind": "resolveConflict",
                    "taskId": "task-1",
                    "targetRevision": 7,
                    "conflictId": "c-1",
                    "ruling": "takeMine",
                })
            )
        );
        let keep = sent(&card, 1);
        assert_eq!(
            decision_params(&keep, &target(None), "req-2").1["ruling"],
            json!("keepTheirs")
        );
        assert!(
            decision_params(&keep, &target(None), "req-2")
                .1
                .get("note")
                .is_none()
        );
        let mut bar = card.bar();
        let control = control_for(&card, 0);
        assert_eq!(
            press(
                &card,
                &mut bar,
                &control,
                1,
                Some("the setting goes".into())
            ),
            Press::Send(Decision {
                item_id: "c-1".into(),
                action: Action::Rule(ConflictRuling::KeepTheirs),
                note: Some("the setting goes".into()),
            })
        );
        // The note row IS the "keep" ruling.
        assert_eq!(
            press(
                &card,
                &mut bar,
                &control,
                control.note_row(),
                Some("the setting goes".into())
            ),
            Press::Send(Decision {
                item_id: "c-1".into(),
                action: Action::Rule(ConflictRuling::KeepTheirs),
                note: Some("the setting goes".into()),
            })
        );
        assert_eq!(
            press(&card, &mut bar, &control, control.note_row(), None),
            Press::Nothing
        );
        // "Take mine" drops a typed note: the task never reads it.
        assert_eq!(
            press(&card, &mut bar, &control, 0, Some("ignored".into())),
            Press::Send(take)
        );
    }

    // ------------------------------------------------------------------
    // The strip in the shell: the full mount, real focus, real frames.
    // ------------------------------------------------------------------

    fn tab_id(harness: &Harness, task_id: &str, cx: &VisualTestContext) -> u64 {
        cx.read(|cx| {
            harness
                .shell
                .read(cx)
                .task_tab_for(CHAT, task_id, cx)
                .map(|(id, _)| id)
                .expect("the task tab")
        })
    }

    fn with_controls<R>(
        harness: &Harness,
        task_id: &str,
        cx: &VisualTestContext,
        read: impl FnOnce(&TaskControls, &App) -> R,
    ) -> R {
        cx.read(|cx| {
            let (_, tab) = harness
                .shell
                .read(cx)
                .task_tab_for(CHAT, task_id, cx)
                .expect("the task tab");
            read(&tab.read(cx).controls, cx)
        })
    }

    fn shown_id(harness: &Harness, task_id: &str, cx: &VisualTestContext) -> Option<String> {
        with_controls(harness, task_id, cx, |controls, _| {
            controls.item.as_ref().map(|item| item.id().to_owned())
        })
    }

    fn focus_main_composer(harness: &Harness, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let handle = harness.shell.read(cx).composer.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        });
        cx.run_until_parked();
    }

    /// Hand the keyboard to a task's strip the way a click on it would.
    fn focus_strip(harness: &Harness, task_id: &str, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let (_, tab) = harness
                .shell
                .read(cx)
                .task_tab_for(CHAT, task_id, cx)
                .unwrap();
            let handle = tab.read(cx).controls.focus.clone();
            window.focus(&handle, cx);
        });
        cx.run_until_parked();
    }

    fn is_focused(harness: &Harness, task_id: &str, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| {
            let (_, tab) = harness
                .shell
                .read(cx)
                .task_tab_for(CHAT, task_id, cx)
                .unwrap();
            tab.read(cx).controls.focus.is_focused(window)
        })
    }

    /// Type into a strip's note row without the keyboard.
    fn set_note(harness: &Harness, task_id: &str, text: &str, cx: &mut VisualTestContext) {
        harness.shell.update(cx, |shell, cx| {
            let (_, tab) = shell.task_tab_for(CHAT, task_id, cx).expect("the task tab");
            tab.update(cx, |tab, cx| {
                tab.controls
                    .note
                    .update(cx, |input, cx| input.set_text(text, cx))
            });
        });
        cx.run_until_parked();
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} renders"));
        cx.simulate_click(bounds.center(), Default::default());
    }

    fn approvals(harness: &Harness) -> Vec<serde_json::Value> {
        harness.engine.calls_of(methods::RESOLVE_APPROVAL)
    }

    fn rulings(harness: &Harness) -> Vec<serde_json::Value> {
        harness
            .engine
            .calls_of(methods::COMMAND_CHAT_TASK)
            .into_iter()
            .filter(|params| params["kind"] == "resolveConflict")
            .collect()
    }

    /// Mount one task's full tab with its question already in the transcript.
    fn mount_question(
        harness: &Harness,
        row: TaskListTask,
        card_id: &str,
        cx: &mut VisualTestContext,
    ) {
        harness.engine.push_list(
            CHAT,
            &list_frame(CHAT, 0, vec![row], vec![bound_continuable(DOC, TASK)]),
        );
        pump(harness, cx);
        harness.shell.update(cx, |shell, cx| {
            shell.add_task_surface(
                CHAT.into(),
                DOC.into(),
                Some(TASK.into()),
                "Question".into(),
                cx,
            );
        });
        pump(harness, cx);
        harness.engine.push_message(
            CHAT,
            TASK,
            reset_frame(vec![question_entry(
                card_id,
                vec![question("Prefix or suffix?", &["prefix", "suffix"])],
            )]),
        );
        pump(harness, cx);
    }

    /// The transcript can publish the card before the task list parks on it:
    /// the control appears only once both watches name the same question.
    #[gpui::test]
    fn orchestration_task_controls_a_question_waits_for_the_row_to_park_on_it(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            mount_question(
                harness,
                task_row(CHAT, TASK, TaskPhase::Running, 2, DOC),
                "q-1",
                cx,
            );
            assert_eq!(shown_id(harness, TASK, cx), None);
            assert!(
                cx.debug_bounds("task-controls").is_none(),
                "a running task cannot accept its question's answer"
            );
            assert!(harness.engine.calls_of(methods::SETTLE_QUESTION).is_empty());

            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![waiting_row(
                        CHAT,
                        TASK,
                        TaskPhase::Waiting,
                        2,
                        TaskWaitReason::Question {
                            card_id: "q-1".into(),
                        },
                        "run-1",
                    )],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("q-1"));
            assert!(cx.debug_bounds("task-controls").is_some());
            assert!(
                harness.engine.calls_of(methods::SETTLE_QUESTION).is_empty(),
                "the row catching up sends no cached answer"
            );

            click(cx, "task-controls-option-0");
            pump(harness, cx);
            assert_eq!(
                harness.engine.calls_of(methods::SETTLE_QUESTION),
                vec![json!({
                    "chatId": CHAT,
                    "cardId": "q-1",
                    "taskId": TASK,
                    "choices": ["prefix"],
                })]
            );
        });
    }

    /// A pending card is not actionable while the row names another card.
    #[gpui::test]
    fn orchestration_task_controls_a_question_with_a_mismatched_row_card_stays_hidden(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            mount_question(
                harness,
                waiting_row(
                    CHAT,
                    TASK,
                    TaskPhase::Waiting,
                    2,
                    TaskWaitReason::Question {
                        card_id: "q-2".into(),
                    },
                    "run-1",
                ),
                "q-1",
                cx,
            );
            assert_eq!(shown_id(harness, TASK, cx), None);
            assert!(cx.debug_bounds("task-controls").is_none());
            assert!(harness.engine.calls_of(methods::SETTLE_QUESTION).is_empty());

            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![waiting_row(
                        CHAT,
                        TASK,
                        TaskPhase::Waiting,
                        2,
                        TaskWaitReason::Question {
                            card_id: "q-1".into(),
                        },
                        "run-1",
                    )],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("q-1"));
            assert!(cx.debug_bounds("task-controls").is_some());
        });
    }

    /// Park `task_id` on a gate over `path` and let the strip show it.
    fn arm_gate(
        harness: &Harness,
        task_id: &str,
        call: &str,
        path: &str,
        cx: &mut VisualTestContext,
    ) {
        harness
            .engine
            .push_message(CHAT, task_id, reset_frame(vec![gated_entry(call, path)]));
        pump(harness, cx);
        let expected = format!("{call}-gate");
        assert_eq!(
            shown_id(harness, task_id, cx).as_deref(),
            Some(expected.as_str()),
            "the strip shows the new gate"
        );
    }

    /// Two parked tasks with a tab each: the list frame and the tabs.
    fn two_gated_tabs(harness: &Harness, cx: &mut VisualTestContext) -> (u64, u64) {
        harness.engine.push_list(
            CHAT,
            &list_frame(
                CHAT,
                0,
                vec![
                    waiting_row(
                        CHAT,
                        TASK,
                        TaskPhase::Waiting,
                        2,
                        TaskWaitReason::Approval,
                        "run-1",
                    ),
                    waiting_row(
                        CHAT,
                        TASK_2,
                        TaskPhase::Waiting,
                        5,
                        TaskWaitReason::Approval,
                        "run-2",
                    ),
                ],
                vec![
                    bound_continuable(DOC, TASK),
                    bound_continuable(DOC_2, TASK_2),
                ],
            ),
        );
        pump(harness, cx);
        harness.shell.update(cx, |shell, cx| {
            shell.add_task_surface(
                CHAT.into(),
                DOC.into(),
                Some(TASK.into()),
                "First".into(),
                cx,
            );
            shell.add_task_surface(
                CHAT.into(),
                DOC_2.into(),
                Some(TASK_2.into()),
                "Second".into(),
                cx,
            );
        });
        pump(harness, cx);
        harness.engine.push_message(
            CHAT,
            TASK,
            reset_frame(vec![gated_entry("w-1", "/work/first.rs")]),
        );
        harness.engine.push_message(
            CHAT,
            TASK_2,
            reset_frame(vec![gated_entry("w-2", "/work/second.rs")]),
        );
        pump(harness, cx);
        (tab_id(harness, TASK, cx), tab_id(harness, TASK_2, cx))
    }

    /// AC-02: two tabs open; the pane closes and reopens onto the first
    /// tab's approval, the keyboard never moves, and handling it sends
    /// exactly one verdict — for that task and run. The second task's
    /// approval is neither consumed nor started.
    #[gpui::test]
    fn orchestration_task_controls_the_reopened_pane_still_shows_the_first_tasks_approval(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let (first, second) = two_gated_tabs(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(first), cx);
            });
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls").is_some());
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("w-1-gate"));
            assert_eq!(shown_id(harness, TASK_2, cx).as_deref(), Some("w-2-gate"));
            with_controls(harness, TASK, cx, |controls, _| {
                let item = controls.item.as_ref().unwrap();
                assert_eq!(
                    control_for(item, 0).target.as_deref(),
                    Some("/work/first.rs")
                );
            });
            focus_main_composer(harness, cx);

            // Close the pane, reopen it: the same tab, the same approval,
            // and the keyboard still where it was.
            harness.shell.update(cx, |shell, cx| {
                shell.toggle_right_pane(cx);
                assert!(!shell.right_pane_open(cx));
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-controls").is_none(),
                "a closed pane renders no strip"
            );
            assert!(
                approvals(harness).is_empty(),
                "closing the pane sends nothing"
            );
            harness.shell.update(cx, |shell, cx| {
                shell.toggle_right_pane(cx);
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    RightSurface::Task(id) if id == first
                ));
            });
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls").is_some());
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("w-1-gate"));
            assert!(!is_focused(harness, TASK, cx), "reopening steals no focus");
            assert!(
                cx.update(|window, cx| {
                    harness
                        .shell
                        .read(cx)
                        .composer
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                }),
                "the main composer keeps the keyboard"
            );

            // Handle the first tab's approval from its strip: one verdict,
            // naming that task and that run.
            focus_strip(harness, TASK, cx);
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert_eq!(
                approvals(harness),
                vec![json!({
                    "approvalId": "w-1-gate",
                    "verdict": {"kind": "allow"},
                    "taskId": TASK,
                    "runId": "run-1",
                })],
                "{:?}",
                harness.engine.calls()
            );
            with_controls(harness, TASK, cx, |controls, _| {
                assert!(controls.failure.is_none(), "{:?}", controls.failure);
                assert_eq!(controls.answered, ["w-1-gate"]);
            });
            assert!(
                cx.debug_bounds("task-controls").is_none(),
                "an answered gate offers nothing"
            );

            // The second task is untouched: its strip still shows its own
            // gate, unspent, and nothing was sent for it.
            assert_eq!(shown_id(harness, TASK_2, cx).as_deref(), Some("w-2-gate"));
            with_controls(harness, TASK_2, cx, |controls, _| {
                assert!(controls.answered.is_empty());
                assert!(!controls.sending);
            });
            assert_eq!(approvals(harness).len(), 1);

            // Its own verdict names its own task and run.
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(second), cx);
            });
            pump(harness, cx);
            click(cx, "task-controls-option-0");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 2);
            assert_eq!(approvals(harness)[1]["approvalId"], "w-2-gate");
            assert_eq!(approvals(harness)[1]["taskId"], TASK_2);
            assert_eq!(approvals(harness)[1]["runId"], "run-2");
        });
    }

    /// AC-04: keys and the mouse both reach the named target — arrows and
    /// Enter, a digit, the note row's typed denial, a clicked option —
    /// across an approval, a question, and a conflict; a spent card
    /// offers no row to press and no key reaches it.
    #[gpui::test]
    fn orchestration_task_controls_keys_and_mouse_reach_the_named_target_and_a_spent_card_offers_nothing(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let (first, _) = two_gated_tabs(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(first), cx);
            });
            pump(harness, cx);

            // Keys: down, Enter — the deny row.
            focus_strip(harness, TASK, cx);
            cx.simulate_keystrokes("down enter");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(approvals(harness)[0]["verdict"], json!({"kind": "deny"}));
            assert_eq!(approvals(harness)[0]["approvalId"], "w-1-gate");

            // Mouse: the allow row.
            arm_gate(harness, TASK, "w-3", "/work/third.rs", cx);
            click(cx, "task-controls-option-0");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 2);
            assert_eq!(approvals(harness)[1]["verdict"], json!({"kind": "allow"}));
            assert_eq!(approvals(harness)[1]["approvalId"], "w-3-gate");

            // A digit jumps: 2 denies.
            arm_gate(harness, TASK, "w-4", "/work/fourth.rs", cx);
            focus_strip(harness, TASK, cx);
            cx.simulate_keystrokes("2");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 3);
            assert_eq!(approvals(harness)[2]["verdict"], json!({"kind": "deny"}));

            // The note row: 3 selects it, Enter hands it the keyboard, the
            // typed text leaves as the denial's reason.
            arm_gate(harness, TASK, "w-5", "/work/fifth.rs", cx);
            focus_strip(harness, TASK, cx);
            // A digit confirms at once: the note row takes the keyboard.
            cx.simulate_keystrokes("3");
            cx.run_until_parked();
            assert!(
                cx.update(|window, cx| {
                    let (_, tab) = harness.shell.read(cx).task_tab_for(CHAT, TASK, cx).unwrap();
                    tab.read(cx)
                        .controls
                        .note
                        .focus_handle(cx)
                        .is_focused(window)
                }),
                "the note row takes the keyboard"
            );
            cx.simulate_input("not in this folder");
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 4, "{:?}", harness.engine.calls());
            assert_eq!(
                approvals(harness)[3]["verdict"],
                json!({"kind": "deny", "note": "not in this folder"})
            );
            assert_eq!(approvals(harness)[3]["taskId"], TASK);

            // A spent card: the frame settles the gate, the strip goes,
            // and neither a key at its old focus nor a click at its old
            // rows sends anything.
            arm_gate(harness, TASK, "w-6", "/work/sixth.rs", cx);
            let option_bounds = cx.debug_bounds("task-controls-option-0").unwrap();
            focus_strip(harness, TASK, cx);
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![settled_entry("w-6", "/work/sixth.rs")]),
            );
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls").is_none());
            assert!(cx.debug_bounds("task-controls-option-0").is_none());
            let sent = approvals(harness).len();
            cx.simulate_keystrokes("enter");
            cx.simulate_click(option_bounds.center(), Default::default());
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), sent, "a spent card sends nothing");

            // A question: two pages, answered by clicking an option on
            // each — one request carrying both answers in order.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![waiting_row(
                        CHAT,
                        TASK,
                        TaskPhase::Waiting,
                        4,
                        TaskWaitReason::Question {
                            card_id: "q-1".into(),
                        },
                        "run-3",
                    )],
                    vec![],
                ),
            );
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![question_entry(
                    "q-1",
                    vec![
                        question("Prefix or suffix?", &["prefix", "suffix"]),
                        question("Where?", &["top", "bottom"]),
                    ],
                )]),
            );
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("q-1"));
            assert!(cx.debug_bounds("task-controls-pager").is_some());
            click(cx, "task-controls-option-1");
            pump(harness, cx);
            assert!(
                harness.engine.calls_of(methods::SETTLE_QUESTION).is_empty(),
                "the card waits for its other page"
            );
            click(cx, "task-controls-option-0");
            pump(harness, cx);
            assert_eq!(
                harness.engine.calls_of(methods::SETTLE_QUESTION),
                vec![json!({
                    "chatId": CHAT,
                    "cardId": "q-1",
                    "taskId": TASK,
                    "choices": ["suffix", "top"],
                })]
            );

            // A conflict: the task's card at the row's revision, ruled by
            // clicking; "keep" carries the typed note.
            let frame = |seq: u64, conflicts: Vec<TaskConflict>| {
                let mut frame = list_frame(
                    CHAT,
                    seq,
                    vec![waiting_row(
                        CHAT,
                        TASK,
                        TaskPhase::Waiting,
                        7,
                        TaskWaitReason::Conflict,
                        "run-4",
                    )],
                    vec![],
                );
                frame.conflicts = conflicts;
                frame
            };
            harness
                .engine
                .push_list(CHAT, &frame(2, vec![conflict_card("c-1", TASK)]));
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("c-1"));
            assert!(cx.debug_bounds("task-controls-detail-0").is_some());
            assert!(cx.debug_bounds("task-controls-detail-1").is_some());
            click(cx, "task-controls-option-0");
            pump(harness, cx);
            assert_eq!(rulings(harness).len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(rulings(harness)[0]["kind"], "resolveConflict");
            assert_eq!(rulings(harness)[0]["taskId"], TASK);
            assert_eq!(rulings(harness)[0]["targetRevision"], 7);
            assert_eq!(rulings(harness)[0]["conflictId"], "c-1");
            assert_eq!(rulings(harness)[0]["ruling"], "takeMine");
            assert!(rulings(harness)[0].get("note").is_none());
            let request_id = rulings(harness)[0]["requestId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(!request_id.is_empty());

            harness
                .engine
                .push_list(CHAT, &frame(3, vec![conflict_card("c-2", TASK)]));
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("c-2"));
            set_note(harness, TASK, "the setting goes", cx);
            click(cx, "task-controls-option-1");
            pump(harness, cx);
            assert_eq!(rulings(harness).len(), 2);
            assert_eq!(rulings(harness)[1]["conflictId"], "c-2");
            assert_eq!(rulings(harness)[1]["ruling"], "keepTheirs");
            assert_eq!(rulings(harness)[1]["note"], "the setting goes");
            assert_ne!(
                rulings(harness)[1]["requestId"].as_str(),
                Some(request_id.as_str()),
                "each ruling is its own request"
            );
        });
    }

    /// A reply that outlived its item changes nothing on the item shown
    /// now: neither a landed verdict nor a refusal lands on the next
    /// card, whose note stays as typed and whose rows still answer.
    #[gpui::test]
    fn orchestration_task_controls_a_late_reply_changes_nothing_on_the_item_shown_now(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let (first, _) = two_gated_tabs(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(first), cx);
            });
            pump(harness, cx);
            focus_strip(harness, TASK, cx);
            harness.engine.hold_answers();
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 1);
            assert!(cx.debug_bounds("task-controls-sending").is_some());
            with_controls(harness, TASK, cx, |controls, _| assert!(controls.sending));

            // The card expires while the verdict is in flight.
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    settled_entry("w-1", "/work/first.rs"),
                    gated_entry("w-9", "/work/ninth.rs"),
                ]),
            );
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("w-9-gate"));
            with_controls(harness, TASK, cx, |controls, _| assert!(!controls.sending));
            set_note(harness, TASK, "typed for the ninth", cx);

            // The landed reply arrives: nothing of it touches the ninth.
            harness.engine.release_answers();
            pump(harness, cx);
            with_controls(harness, TASK, cx, |controls, cx| {
                // Nothing of the old verdict reached the ninth: its id
                // is not marked answered, no verdict and no failure.
                assert!(controls.answered.is_empty(), "{:?}", controls.answered);
                assert!(!controls.sending);
                assert!(controls.failure.is_none(), "{:?}", controls.failure);
                assert_eq!(controls.note.read(cx).text(), "typed for the ninth");
            });
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("w-9-gate"));

            // A refused reply that outlived its item is just as silent.
            focus_strip(harness, TASK, cx);
            harness.engine.hold_answers();
            harness
                .engine
                .answer_replies
                .lock()
                .unwrap()
                .push_back(Err("unknown or already-resolved approval".into()));
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![
                    settled_entry("w-9", "/work/ninth.rs"),
                    gated_entry("w-10", "/work/tenth.rs"),
                ]),
            );
            pump(harness, cx);
            set_note(harness, TASK, "typed for the tenth", cx);
            harness.engine.release_answers();
            pump(harness, cx);
            assert_eq!(shown_id(harness, TASK, cx).as_deref(), Some("w-10-gate"));
            with_controls(harness, TASK, cx, |controls, cx| {
                assert!(controls.answered.is_empty());
                assert!(controls.failure.is_none(), "{:?}", controls.failure);
                assert_eq!(controls.note.read(cx).text(), "typed for the tenth");
            });

            // The strip answers for the card it shows now.
            focus_strip(harness, TASK, cx);
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 3);
            assert_eq!(approvals(harness)[2]["approvalId"], "w-10-gate");
        });
    }

    /// A refused verdict keeps the strip, the typed note, and shows the
    /// reason — and the strip's copy is Chinese where the app is.
    #[gpui::test]
    fn orchestration_task_controls_a_refused_verdict_keeps_the_note_and_shows_the_reason_in_both_languages(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let (first, _) = two_gated_tabs(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.set_right_active(RightSurface::Task(first), cx);
            });
            pump(harness, cx);
            harness
                .engine
                .answer_replies
                .lock()
                .unwrap()
                .push_back(Err("that approval belongs to another task run".into()));
            focus_strip(harness, TASK, cx);
            // A digit confirms at once: the note row takes the keyboard.
            cx.simulate_keystrokes("3");
            cx.run_until_parked();
            cx.simulate_input("use the other branch");
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 1);
            assert_eq!(
                approvals(harness)[0]["verdict"],
                json!({"kind": "deny", "note": "use the other branch"})
            );
            assert!(
                cx.debug_bounds("task-controls").is_some(),
                "a refusal keeps the card"
            );
            assert!(cx.debug_bounds("task-controls-failure").is_some());
            with_controls(harness, TASK, cx, |controls, cx| {
                assert_eq!(
                    controls.failure.as_deref(),
                    Some("that approval belongs to another task run")
                );
                assert_eq!(controls.note.read(cx).text(), "use the other branch");
                assert!(!controls.sending);
                assert!(controls.answered.is_empty());
            });

            // The retry lands once the engine accepts it: the kept note
            // goes out again as it was typed.
            focus_strip(harness, TASK, cx);
            cx.simulate_keystrokes("3");
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert_eq!(approvals(harness).len(), 2);
            assert!(cx.debug_bounds("task-controls").is_none());

            // Chinese: the strip's copy and the failure line both read
            // from the zh-CN catalog.
            rust_i18n::set_locale("zh-CN");
            harness
                .engine
                .answer_replies
                .lock()
                .unwrap()
                .push_back(Err("no such approval".into()));
            arm_gate(harness, TASK, "w-3", "/work/third.rs", cx);
            with_controls(harness, TASK, cx, |controls, _| {
                let item = controls.item.as_ref().unwrap();
                let control = control_for(item, 0);
                assert_eq!(control.title, "写入此文件？");
                assert!(
                    control.options[1].label.contains("拒绝"),
                    "{:?}",
                    control.options[1].label
                );
            });
            focus_strip(harness, TASK, cx);
            // A digit confirms at once: the note row takes the keyboard.
            cx.simulate_keystrokes("3");
            cx.run_until_parked();
            cx.simulate_input("换一个目录");
            cx.simulate_keystrokes("enter");
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls-failure").is_some());
            with_controls(harness, TASK, cx, |controls, cx| {
                assert_eq!(controls.failure.as_deref(), Some("no such approval"));
                assert_eq!(controls.note.read(cx).text(), "换一个目录");
            });

            // A conflict's copy in Chinese, with its note row (the gate
            // above is spent, so the conflict leads).
            harness.engine.push_message(
                CHAT,
                TASK,
                reset_frame(vec![settled_entry("w-3", "/work/third.rs")]),
            );
            let mut frame = list_frame(
                CHAT,
                1,
                vec![waiting_row(
                    CHAT,
                    TASK,
                    TaskPhase::Waiting,
                    7,
                    TaskWaitReason::Conflict,
                    "run-4",
                )],
                vec![],
            );
            frame.conflicts = vec![conflict_card("c-1", TASK)];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            with_controls(harness, TASK, cx, |controls, _| {
                let control = control_for(controls.item.as_ref().unwrap(), 0);
                assert_eq!(control.title, "同一段出现了两项改动");
                assert_eq!(control.options[0].label, "采用本任务的改动");
                assert_eq!(control.options[1].label, "保留另一项改动");
                assert!(control.detail[0].contains("本任务"));
            });
            assert!(cx.debug_bounds("task-controls-detail-1").is_some());
        });
    }

    /// The task list's entry counts what waits on the user, and clicking
    /// it locates the task's tab — opening the pane — without moving the
    /// keyboard.
    #[gpui::test]
    fn orchestration_task_controls_the_list_entry_counts_the_waits_and_locates_the_tab_without_the_keyboard(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let mut frame = list_frame(
                CHAT,
                0,
                vec![
                    waiting_row(
                        CHAT,
                        TASK,
                        TaskPhase::Waiting,
                        2,
                        TaskWaitReason::Approval,
                        "run-1",
                    ),
                    task_row(CHAT, TASK_2, TaskPhase::Idle, 3, DOC),
                    waiting_row(
                        CHAT,
                        "task-3",
                        TaskPhase::Waiting,
                        4,
                        TaskWaitReason::Conflict,
                        "run-3",
                    ),
                ],
                vec![bound_continuable(DOC, TASK)],
            );
            // One undecided conflict each for the first and the third.
            frame.conflicts = vec![conflict_card("c-1", TASK), conflict_card("c-3", "task-3")];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            if cx.debug_bounds("chat-controls-panel").is_none() {
                click(cx, "chat-controls-trigger");
                pump(harness, cx);
            }
            assert!(cx.debug_bounds("chat-controls-panel").is_some());
            assert!(
                cx.debug_bounds("chat-controls-task-pending-task-1")
                    .is_some(),
                "a wait and a conflict"
            );
            assert!(
                cx.debug_bounds("chat-controls-task-pending-task-3")
                    .is_some()
            );
            assert!(
                cx.debug_bounds("chat-controls-task-pending-task-2")
                    .is_none(),
                "nothing waits on the second task"
            );
            focus_main_composer(harness, cx);

            // The chip is the row's: clicking it locates the tab.
            click(cx, "chat-controls-task-pending-task-1");
            pump(harness, cx);
            assert!(cx.debug_bounds("task-controls").is_some());
            assert_eq!(
                shown_id(harness, TASK, cx).as_deref(),
                Some("c-1"),
                "the conflict alone waits"
            );
            let id = tab_id(harness, TASK, cx);
            harness.shell.update(cx, |shell, cx| {
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    RightSurface::Task(active) if active == id
                ));
            });
            assert!(
                !is_focused(harness, TASK, cx),
                "locating never moves the keyboard"
            );
            assert!(
                cx.update(|window, cx| {
                    harness
                        .shell
                        .read(cx)
                        .composer
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                }),
                "the main composer keeps the keyboard"
            );
            assert!(approvals(harness).is_empty() && rulings(harness).is_empty());
        });
    }

    /// The tab shows the supplement status (task 23: 查看补充状态): the
    /// sends that stand delivered — acknowledged, persisted, not yet read by
    /// a run — are counted on the task's own tab, and the line leaves once
    /// the run has read them.
    #[gpui::test]
    fn orchestration_task_controls_the_tab_counts_the_supplements_no_run_has_read(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let mut busy = task_row(CHAT, TASK, TaskPhase::Running, 2, DOC);
            busy.summary.inbox = TaskInboxDigest {
                pending: 0,
                delivered: 2,
                processed: 1,
            };
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 0, vec![busy], vec![bound_continuable(DOC, TASK)]),
            );
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                shell.add_task_surface(
                    CHAT.into(),
                    DOC.into(),
                    Some(TASK.into()),
                    "Busy".into(),
                    cx,
                );
            });
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-supplements").is_some(),
                "two sends stand delivered"
            );

            // The run reads them: the next frame counts none, and the line
            // leaves.
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    1,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 3, DOC)],
                    vec![bound_continuable(DOC, TASK)],
                ),
            );
            pump(harness, cx);
            assert!(
                cx.debug_bounds("task-tab-supplements").is_none(),
                "nothing waits once every send was read"
            );
        });
    }
}
