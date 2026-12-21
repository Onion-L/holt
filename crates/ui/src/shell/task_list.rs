//! The task list section (dynamic-orchestration task 15): the selected
//! chat's persistent entry to its side chats and continued records — a
//! Chat Controls zone that keeps showing the root's running, waiting,
//! failed, and unread tasks (and their spend) with every panel closed,
//! because the same frame feeds the chat header's badge
//! ([`Shell::render_side_chat_trigger`]).
//!
//! What the section does:
//!
//! - one row per task — the list label, the honest status line (the tab's
//!   own [`super::task_tab::phase_copy`]: every wait names its reason), an
//!   unread dot, and
//!   the failure kind a failed row carries distinctly (model, storage,
//!   gate, preparation, refusal — REQ-06's separate notices). Clicking a
//!   row LOCATES its tab ([`Shell::locate_task_surface`]) without taking
//!   the keyboard focus;
//! - the root's parallel limit, 1–8, a stepper whose every step is one
//!   `setParallelRuns` command — lowering never kills a running task
//!   (the engine's rule), and the setting is this root's alone;
//! - archive and unarchive — archiving is open only to a stopped record
//!   with nothing undecided (the engine refuses the rest and the row
//!   hides its action); archived rows sit behind a toggle so a stored
//!   discussion can be found again;
//! - "New side chat" — the same draft the header's button and `/side`
//!   open.
//!
//! Every action is one real `CommandChatTask`; a refusal lands on the
//! section's own error line with the engine's reason, never as a silently
//! unchanged list.

use gpui::{AnyElement, Context, div, prelude::*, px};
use holt_proto::{TaskFailureKind, TaskOutcome, TaskPhase, TaskWaitReason};
use holt_rpc::methods;
use holt_rpc::orchestration::TaskListTask;

use super::Shell;
use super::chat_controls::{
    BG_ROW_GAP, MIN_BODY_FOR_LIST_FLOOR, SCROLL_LIST_FLOOR_ROWS, scrollable_section_list,
};
use crate::i18n::t;
use crate::theme::Theme;

/// The task row's height and the stepper's control size.
const TASK_ROW_HEIGHT: f32 = 28.0;
const STEP_SIZE: f32 = 20.0;
/// The engine's default parallel limit — what the stepper shows before a
/// frame names the root's setting.
const DEFAULT_PARALLEL_RUNS: usize = 3;

/// Scope `Shell::task_list_error` (an `Option<SharedString>` owned by
/// `shell.rs`) to the chat whose command failed, using the same NUL separator
/// convention as `TaskViewKey::encoded`.
fn encode_task_list_error(chat_id: &str, error: &str) -> gpui::SharedString {
    format!("{chat_id}\u{0}{error}").into()
}

fn decode_task_list_error(raw: &str) -> Option<(&str, &str)> {
    raw.split_once('\u{0}')
}

impl Shell {
    /// The selected chat's task section — `None` while the engine has not
    /// answered for the root's list yet (nothing honest to show) or on an
    /// old backend. A real failure (storage, transport) keeps the section
    /// with its error: a failed list is never an empty one.
    pub(super) fn chat_controls_tasks_section(
        &mut self,
        body_max_height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (chat_id, frame, error) = {
            let state = self.state.read(cx);
            let chat_id = state.selected_chat.clone()?;
            let list = state.tasks.root_list(&chat_id)?;
            if list.is_unsupported() || list.is_loading() {
                return None;
            }
            (
                chat_id,
                list.frame().cloned(),
                list.error().map(str::to_owned),
            )
        };
        let engine = self.state.read(cx).engine().cloned();
        let show_archived = self.task_list_show_archived;
        let rows: Vec<TaskListTask> = frame
            .as_ref()
            .map(|frame| {
                frame
                    .tasks
                    .iter()
                    .filter(|row| row.summary.archived == show_archived)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let archived = frame
            .as_ref()
            .map(|frame| {
                frame
                    .tasks
                    .iter()
                    .filter(|row| row.summary.archived)
                    .count()
            })
            .unwrap_or(0);

        // The header: the section's name over the attention summary and
        // the root's task spend — the two lines the badge counts come
        // from, readable here in full.
        let counts = frame.as_ref().map(|frame| frame.counts).unwrap_or_default();
        let usage = frame.as_ref().map(|frame| frame.usage).unwrap_or_default();
        let mut summary: Vec<String> = Vec::new();
        if counts.running > 0 {
            summary.push(
                t!(
                    "chat_controls.tasks_summary_running",
                    count = counts.running as u64
                )
                .into_owned(),
            );
        }
        if counts.waiting > 0 {
            summary.push(
                t!(
                    "chat_controls.tasks_summary_waiting",
                    count = counts.waiting as u64
                )
                .into_owned(),
            );
        }
        if counts.queued > 0 {
            summary.push(
                t!(
                    "chat_controls.tasks_summary_queued",
                    count = counts.queued as u64
                )
                .into_owned(),
            );
        }
        if counts.failed > 0 {
            summary.push(
                t!(
                    "chat_controls.tasks_summary_failed",
                    count = counts.failed as u64
                )
                .into_owned(),
            );
        }
        if counts.unread > 0 {
            summary.push(
                t!(
                    "chat_controls.tasks_summary_unread",
                    count = counts.unread as u64
                )
                .into_owned(),
            );
        }
        let summary_line = if summary.is_empty() {
            t!("chat_controls.tasks_summary_clear").into_owned()
        } else {
            summary.join(" · ")
        };
        let usage_line = if usage.records > 0 {
            t!(
                "chat_controls.tasks_usage",
                tokens = usage.gross_tokens,
                records = usage.records
            )
            .into_owned()
        } else {
            String::new()
        };
        let header = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::icons::icon(crate::icons::CHAT_ROUND_LINE)
                            .size(px(14.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(crate::typography::ui_rems(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(t!("chat_controls.tasks")),
                    )
                    .child(
                        div()
                            .id("chat-controls-tasks-new")
                            .debug_selector(|| "chat-controls-tasks-new".into())
                            .flex_none()
                            .size(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(Theme::CONTROL_RADIUS))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.glass_hover()))
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("chat_controls.tasks_new").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener({
                                let chat_id = chat_id.clone();
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.add_side_surface(chat_id.clone(), None, cx);
                                }
                            }))
                            .child(
                                crate::icons::icon(crate::icons::PLUS)
                                    .size_3()
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "chat-controls-tasks-summary".into())
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(if counts.waiting > 0 || counts.failed > 0 {
                        theme.text
                    } else {
                        theme.text_faint
                    })
                    .child(summary_line),
            )
            .when(!usage_line.is_empty(), |header| {
                header.child(
                    div()
                        .debug_selector(|| "chat-controls-tasks-usage".into())
                        .text_size(crate::typography::ui_rems(10.5))
                        .text_color(theme.text_faint)
                        .child(usage_line),
                )
            });

        // The standing failure of the list watch, distinct from a failed
        // task: storage and transport read as storage and transport.
        let list_error = error.map(|error| {
            div()
                .debug_selector(|| "chat-controls-tasks-list-error".into())
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.danger_muted.opacity(0.9))
                .child(format!("{} {error}", t!("chat_controls.tasks_list_failed")))
                .into_any_element()
        });
        // A refused command's reason (an archive the engine declined, an
        // out-of-range limit), shown only for the chat that issued it.
        let command_error = self
            .task_list_error
            .as_deref()
            .and_then(decode_task_list_error)
            .filter(|(err_chat_id, _)| *err_chat_id == chat_id)
            .map(|(_, error)| {
                let error = gpui::SharedString::from(error.to_owned());
                div()
                    .debug_selector(|| "chat-controls-tasks-error".into())
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.danger_muted.opacity(0.9))
                    .child(error)
                    .into_any_element()
            });

        let row_elements: Vec<AnyElement> = rows
            .iter()
            .map(|row| self.chat_controls_task_row(&chat_id, row, engine.clone(), theme, cx))
            .collect();
        let floor_rows = if body_max_height >= MIN_BODY_FOR_LIST_FLOOR {
            rows.len().min(SCROLL_LIST_FLOOR_ROWS)
        } else {
            0
        };
        let min_h =
            floor_rows as f32 * TASK_ROW_HEIGHT + floor_rows.saturating_sub(1) as f32 * BG_ROW_GAP;
        let scroll = self.chat_controls_tasks_scroll.clone();
        let list = if rows.is_empty() {
            div()
                .debug_selector(|| "chat-controls-tasks-empty".into())
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_faint)
                .child(t!(if show_archived {
                    "chat_controls.tasks_no_archived"
                } else {
                    "chat_controls.tasks_empty"
                }))
                .into_any_element()
        } else {
            scrollable_section_list("chat-controls-tasks-list", min_h, &scroll)
                .gap(px(BG_ROW_GAP))
                .children(row_elements)
                .into_any_element()
        };

        // The archived toggle, then the parallel-limit stepper: both always
        // present — the stepper is the one control the section exists for
        // even on an empty list.
        let archived_toggle = (archived > 0 || show_archived).then(|| {
            let label: gpui::SharedString = if show_archived {
                t!("chat_controls.tasks_hide_archived").into()
            } else {
                t!("chat_controls.tasks_show_archived", count = archived as u64).into()
            };
            div()
                .id("chat-controls-tasks-archived")
                .debug_selector(|| "chat-controls-tasks-archived".into())
                .flex_none()
                .cursor_pointer()
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_muted)
                .hover(|s| s.text_color(theme.text))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.task_list_show_archived = !this.task_list_show_archived;
                    cx.notify();
                }))
                .child(label)
                .into_any_element()
        });
        let parallel = frame
            .as_ref()
            .map(|frame| frame.parallel_runs)
            .unwrap_or(DEFAULT_PARALLEL_RUNS);
        Some(
            div()
                .debug_selector(|| "chat-controls-tasks-section".into())
                .w_full()
                .flex_initial()
                .min_h_0()
                .px(px(12.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(BG_ROW_GAP))
                .child(header)
                .children(list_error)
                .children(command_error)
                .child(list)
                .children(archived_toggle)
                .child(self.chat_controls_parallel_runs(parallel, engine, theme, cx))
                .into_any_element(),
        )
    }

    /// One task row: the status dot, the list label, the honest status
    /// line, an unread dot, and — where the record allows it — the
    /// archive/unarchive action. The row itself locates the task's tab
    /// without taking the keyboard focus.
    fn chat_controls_task_row(
        &mut self,
        chat_id: &str,
        row: &TaskListTask,
        engine: Option<crate::state::EngineHandle>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let summary = &row.summary;
        let task_id = summary.task_id.clone();
        let title: gpui::SharedString = summary.title.clone().into();
        let unread = summary.is_unread();
        let (status, tone) = super::task_tab::phase_copy(
            summary.phase,
            summary.waiting_for.as_ref(),
            summary.outcome.as_ref(),
        );
        let status_color = match tone {
            super::task_tab::Tone::Muted => theme.text_faint,
            super::task_tab::Tone::Active => theme.text_muted,
            super::task_tab::Tone::Good => theme.success,
            super::task_tab::Tone::Bad => theme.danger_muted,
        };
        let active = matches!(
            summary.phase,
            TaskPhase::Running | TaskPhase::Stopping | TaskPhase::Reworking | TaskPhase::Reviewing
        );
        let dot = if active {
            let id = format!("chat-controls-task-busy-{task_id}");
            crate::loaders::busy_ring(id, 10.0, 1.5, theme.busy, cx.entity_id(), cx)
        } else if summary.phase == TaskPhase::Waiting {
            let wait = summary.waiting_for.as_ref();
            let color = match wait {
                Some(
                    TaskWaitReason::Approval
                    | TaskWaitReason::Question { .. }
                    | TaskWaitReason::Conflict
                    | TaskWaitReason::User,
                ) => theme.text,
                _ => theme.text_faint,
            };
            div()
                .size(px(8.0))
                .flex_none()
                .rounded_full()
                .border_1()
                .border_color(color)
                .into_any_element()
        } else {
            div()
                .size(px(8.0))
                .flex_none()
                .rounded_full()
                .bg(status_color)
                .into_any_element()
        };
        // A failure names its kind: the list draws a different line for a
        // model failure, a save that failed, a gate refusal, a preparation
        // failure, and a run that never started.
        let failure_kind = match (&summary.outcome, summary.phase) {
            (Some(TaskOutcome::Failed { failure, .. }), _) => Some(*failure),
            _ => None,
        };
        // The row's two classified lines carry what they show in their
        // selectors — the status line its phase and wait, the failure line
        // its kind — so a test can tell the notices apart the way a user
        // does (REQ-06: a storage failure, a model failure, a full slot
        // quota, a wait on the user and a wait on a file read differently).
        let phase = format!("{:?}", summary.phase).to_lowercase();
        let status_selector = match summary.waiting_for.as_ref() {
            Some(TaskWaitReason::Approval) => format!("chat-controls-task-status-{phase}-approval"),
            Some(TaskWaitReason::Question { .. }) => {
                format!("chat-controls-task-status-{phase}-question")
            }
            Some(TaskWaitReason::Conflict) => format!("chat-controls-task-status-{phase}-conflict"),
            Some(TaskWaitReason::User) => format!("chat-controls-task-status-{phase}-user"),
            Some(TaskWaitReason::Slot) => format!("chat-controls-task-status-{phase}-slot"),
            Some(TaskWaitReason::Prerequisite { .. }) => {
                format!("chat-controls-task-status-{phase}-prerequisite")
            }
            Some(TaskWaitReason::File { .. }) => format!("chat-controls-task-status-{phase}-file"),
            None => format!("chat-controls-task-status-{phase}"),
        };
        let kind_line = failure_kind.map(|kind| {
            let key = match kind {
                TaskFailureKind::Model => "chat_controls.tasks_failure_model",
                TaskFailureKind::Storage => "chat_controls.tasks_failure_storage",
                TaskFailureKind::Gate => "chat_controls.tasks_failure_gate",
                TaskFailureKind::Preparation => "chat_controls.tasks_failure_preparation",
                TaskFailureKind::Refused => "chat_controls.tasks_failure_refused",
            };
            let kind_selector = format!(
                "chat-controls-task-failure-{}",
                match kind {
                    TaskFailureKind::Model => "model",
                    TaskFailureKind::Storage => "storage",
                    TaskFailureKind::Gate => "gate",
                    TaskFailureKind::Preparation => "preparation",
                    TaskFailureKind::Refused => "refused",
                }
            );
            div()
                .debug_selector(move || kind_selector.clone())
                .flex_none()
                .text_size(crate::typography::ui_rems(10.0))
                .text_color(theme.danger_muted.opacity(0.9))
                .child(t!(key))
                .into_any_element()
        });
        // Archive / unarchive where the record allows it. Archiving needs a
        // record at rest with nothing undecided — the engine's own check;
        // the row hides the action where it would be refused.
        let archivable = summary.archived || (summary.is_archivable() && engine.is_some());
        let archive_hint: gpui::SharedString = if summary.archived {
            t!("chat_controls.tasks_unarchive").into()
        } else {
            t!("chat_controls.tasks_archive").into()
        };
        let act_id = format!("chat-controls-task-archive-{task_id}");
        let act = archivable.then(|| {
            let chat_id = chat_id.to_owned();
            let task_id = task_id.clone();
            let revision = summary.revision;
            let archive = !summary.archived;
            let engine = engine.clone();
            div()
                .id(gpui::SharedString::from(act_id.clone()))
                .debug_selector(move || act_id.clone())
                .size(px(22.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(Theme::CONTROL_RADIUS))
                .cursor_pointer()
                .hover(|s| s.bg(theme.glass_hover()))
                .tooltip(move |_, cx| {
                    cx.new(|_| crate::popover::TextTooltip(archive_hint.clone()))
                        .into()
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.send_task_list_command(
                        engine
                            .clone()
                            .expect("the action renders only with an engine"),
                        chat_id.clone(),
                        if archive { "archive" } else { "unarchive" },
                        &task_id,
                        revision,
                        None,
                        cx,
                    );
                }))
                .child(
                    crate::icons::icon(if summary.archived {
                        crate::icons::UNDO_LEFT_ROUND
                    } else {
                        crate::icons::ARCHIVE_MINIMALISTIC
                    })
                    .size_3()
                    .text_color(theme.text_muted),
                )
                .into_any_element()
        });
        // What waits on the user in this task (task 23): the wait the
        // record names plus its undecided conflicts. The count is the
        // row's own entry to the task's controls strip — the row locates
        // the tab, exactly as it always does, without the keyboard.
        let pending = super::task_controls::pending_count(
            summary,
            self.state.read(cx).tasks.conflicts(chat_id),
        );
        let pending_selector = format!("chat-controls-task-pending-{task_id}");
        let pending_chip = (pending > 0).then(|| {
            div()
                .debug_selector(move || pending_selector.clone())
                .flex_none()
                .rounded(px(999.0))
                .px(px(6.0))
                .py(px(1.5))
                .bg(theme.text.opacity(0.08))
                .text_size(crate::typography::ui_rems(10.0))
                .text_color(theme.text_muted)
                .child(t!("chat_controls.tasks_pending", count = pending as u64))
                .into_any_element()
        });
        // "New task from this one" (task 26): on every row — running or
        // finished — the same peer draft a task tab's own entry opens. It
        // needs no engine until its first send, and it never locates the
        // row's tab (the click stops here).
        let new_id = format!("chat-controls-task-new-{task_id}");
        let new_from = {
            let chat_id = chat_id.to_owned();
            let task_id = task_id.clone();
            div()
                .id(gpui::SharedString::from(new_id.clone()))
                .debug_selector(move || new_id.clone())
                .size(px(22.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(Theme::CONTROL_RADIUS))
                .cursor_pointer()
                .hover(|s| s.bg(theme.glass_hover()))
                .tooltip(|_, cx| {
                    cx.new(|_| {
                        crate::popover::TextTooltip(t!("chat_controls.tasks_new_from").into())
                    })
                    .into()
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.add_peer_surface(chat_id.clone(), task_id.clone(), cx);
                }))
                .child(
                    crate::icons::icon(crate::icons::ADD_CIRCLE)
                        .size_3()
                        .text_color(theme.text_muted),
                )
                .into_any_element()
        };
        let row_id = format!("chat-controls-task-row-{task_id}");
        let row_task_id = task_id.clone();
        let row_chat_id = chat_id.to_owned();
        let row_title = title.clone();
        let row_access = summary.access;
        div()
            .id(gpui::SharedString::from(row_id.clone()))
            .debug_selector(move || row_id.clone())
            .w_full()
            .h(px(TASK_ROW_HEIGHT))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(6.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(|s| s.bg(theme.glass_hover()))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.locate_task_surface(
                    row_chat_id.clone(),
                    row_task_id.clone(),
                    row_title.to_string(),
                    row_access,
                    cx,
                );
            }))
            .child(dot)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text)
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .debug_selector(move || status_selector.clone())
                            .w_full()
                            .truncate()
                            .text_size(crate::typography::ui_rems(10.5))
                            .text_color(status_color)
                            .child(status),
                    ),
            )
            .children(kind_line)
            .children(pending_chip)
            .when(unread, |row| {
                row.child(
                    div()
                        .debug_selector(|| "chat-controls-task-unread".into())
                        .flex_none()
                        .size(px(6.0))
                        .rounded_full()
                        .bg(theme.text)
                        .into_any_element(),
                )
            })
            .child(new_from)
            .children(act)
            .into_any_element()
    }

    /// The parallel-limit stepper: 1–8 for THIS root. Each step is one
    /// `setParallelRuns` command; the frame's value is what renders, so a
    /// refused step simply never moves the number. The ends are disabled,
    /// and nothing steps without an engine.
    fn chat_controls_parallel_runs(
        &mut self,
        runs: usize,
        engine: Option<crate::state::EngineHandle>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chat_id = self
            .state
            .read(cx)
            .selected_chat
            .clone()
            .unwrap_or_default();
        let step = |delta: i64| -> Option<usize> {
            engine.as_ref()?;
            let target = (runs as i64 + delta).clamp(1, 8) as usize;
            (target != runs).then_some(target)
        };
        let down_target = step(-1);
        let up_target = step(1);
        let button = |id: &'static str,
                      enabled: bool,
                      icon: &'static str,
                      target: Option<usize>,
                      engine: &Option<crate::state::EngineHandle>,
                      chat_id: &str,
                      theme: &Theme| {
            let engine = engine.clone();
            let chat_id = chat_id.to_owned();
            div()
                .id(id)
                .debug_selector(move || id.into())
                .size(px(STEP_SIZE))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .map(|el| {
                    if enabled {
                        el.cursor_pointer().hover(|s| s.bg(theme.glass_hover()))
                    } else {
                        el
                    }
                })
                .child(
                    crate::icons::icon(icon)
                        .size(px(11.0))
                        .text_color(if enabled {
                            theme.text_muted
                        } else {
                            theme.text_faint
                        }),
                )
                .when(target.is_some(), |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(target) = target {
                            this.send_task_list_command(
                                engine
                                    .clone()
                                    .expect("the step renders only with an engine"),
                                chat_id.clone(),
                                "setParallelRuns",
                                "",
                                0,
                                Some(target),
                                cx,
                            );
                        }
                    }))
                })
        };
        div()
            .debug_selector(|| "chat-controls-tasks-parallel".into())
            .flex_none()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_muted)
                    .child(t!("chat_controls.tasks_parallel")),
            )
            .child(button(
                "chat-controls-tasks-parallel-down",
                down_target.is_some(),
                crate::icons::MINUS,
                down_target,
                &engine,
                &chat_id,
                theme,
            ))
            .child(
                div()
                    .debug_selector(|| "chat-controls-tasks-parallel-value".into())
                    .min_w(px(14.0))
                    .text_center()
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text)
                    .child(format!("{runs}")),
            )
            .child(button(
                "chat-controls-tasks-parallel-up",
                up_target.is_some(),
                crate::icons::PLUS,
                up_target,
                &engine,
                &chat_id,
                theme,
            ))
            .into_any_element()
    }

    /// One collection or per-task list command — `archive`, `unarchive`,
    /// or `setParallelRuns` — through the same `CommandChatTask` the tab
    /// uses. A refusal lands on the section's error line with the engine's
    /// reason; a success clears it. Fire-and-forget: the list frame the
    /// command produces is what shows the result.
    #[expect(clippy::too_many_arguments)]
    fn send_task_list_command(
        &mut self,
        engine: crate::state::EngineHandle,
        chat_id: String,
        kind: &'static str,
        task_id: &str,
        revision: u32,
        runs: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let mut params = serde_json::json!({
            "chatId": chat_id,
            "requestId": uuid::Uuid::new_v4().to_string(),
            "kind": kind,
        });
        if !task_id.is_empty() {
            params["taskId"] = serde_json::Value::String(task_id.to_owned());
            params["targetRevision"] = serde_json::json!(revision);
        }
        if let Some(runs) = runs {
            params["runs"] = serde_json::json!(runs);
        }
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::COMMAND_CHAT_TASK, params)
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(_) => {
                        if this
                            .task_list_error
                            .as_deref()
                            .and_then(decode_task_list_error)
                            .is_some_and(|(err_chat_id, _)| err_chat_id == chat_id)
                        {
                            this.task_list_error = None;
                        }
                    }
                    Err(error) => {
                        this.task_list_error =
                            Some(encode_task_list_error(&chat_id, &error.to_string()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::RightSurface;
    use crate::shell::task_tab::TaskTabOrigin;
    use crate::shell::task_test_support::support::*;
    use gpui::{Focusable, TestAppContext};
    use holt_proto::{TaskEvent, TaskEventKind};

    const TASK_2: &str = "task-2";
    const TASK_3: &str = "task-3";
    const TASK_4: &str = "task-4";

    /// `debug_bounds` takes a static selector; the classified lines carry
    /// dynamic ones, which the tests hand it once.
    fn has(cx: &mut VisualTestContext, selector: String) -> bool {
        cx.debug_bounds(selector.leak()).is_some()
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} renders"));
        cx.simulate_click(bounds.center(), Default::default());
    }

    /// Open the Chat Controls panel the way the titlebar does.
    fn open_controls(harness: &Harness, cx: &mut VisualTestContext) {
        if cx.debug_bounds("chat-controls-panel").is_none() {
            click(cx, "chat-controls-trigger");
            pump(harness, cx);
        }
        assert!(
            cx.debug_bounds("chat-controls-panel").is_some(),
            "the controls panel opens"
        );
    }

    fn unread(mut row: TaskListTask) -> TaskListTask {
        row.summary.event = Some(TaskEvent {
            id: "e1".into(),
            kind: TaskEventKind::Answered,
            at: 0,
        });
        row
    }

    fn waiting(mut row: TaskListTask, reason: TaskWaitReason) -> TaskListTask {
        row.summary.phase = TaskPhase::Waiting;
        row.summary.waiting_for = Some(reason);
        row
    }

    fn failed(mut row: TaskListTask, failure: TaskFailureKind) -> TaskListTask {
        row.summary.phase = TaskPhase::Failed;
        row.summary.outcome = Some(TaskOutcome::Failed {
            run_id: "run-1".into(),
            reason: "the provider dropped the stream".into(),
            failure,
        });
        row
    }

    fn list_commands(harness: &Harness, kind: &str) -> Vec<serde_json::Value> {
        harness
            .engine
            .calls_of(methods::COMMAND_CHAT_TASK)
            .into_iter()
            .filter(|params| params["kind"] == kind)
            .collect()
    }

    /// How many times the root's list subscribed so far. The Shell's own
    /// boot may open it more than once; what the tests pin is that nothing
    /// a tab does moves this number.
    fn list_opens(harness: &Harness) -> u32 {
        harness.engine.opens(CHAT)
    }

    /// The section shows each state as its own notice: the counts and the
    /// spend in the header, a row's phase and wait on its status line, a
    /// failure's kind on its own, an unread dot, and the archive action
    /// only where the record allows it. The `+` opens a side-chat draft.
    #[gpui::test]
    fn orchestration_task_list_the_section_shows_each_state_as_its_own_notice(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let mut frame = list_frame(
                CHAT,
                0,
                vec![
                    task_row(CHAT, TASK, TaskPhase::Running, 1, DOC),
                    waiting(
                        task_row(CHAT, TASK_2, TaskPhase::Waiting, 1, DOC),
                        TaskWaitReason::Approval,
                    ),
                    failed(
                        task_row(CHAT, TASK_3, TaskPhase::Failed, 1, DOC),
                        TaskFailureKind::Model,
                    ),
                    unread(task_row(CHAT, TASK_4, TaskPhase::Idle, 2, DOC)),
                ],
                vec![],
            );
            frame.counts = TaskCounts {
                running: 1,
                waiting: 1,
                queued: 0,
                failed: 1,
                unread: 1,
                conflicts: 0,
            };
            frame.usage = TaskUsageSummary {
                gross_tokens: 1234,
                records: 4,
            };
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            open_controls(harness, cx);

            for selector in [
                "chat-controls-tasks-section",
                "chat-controls-tasks-summary",
                "chat-controls-tasks-usage",
                "chat-controls-tasks-parallel",
                "chat-controls-tasks-parallel-value",
                "chat-controls-task-row-task-1",
                "chat-controls-task-row-task-2",
                "chat-controls-task-row-task-3",
                "chat-controls-task-row-task-4",
                "chat-controls-task-unread",
            ] {
                assert!(cx.debug_bounds(selector).is_some(), "{selector} renders");
            }
            // Phase, wait, and failure kind are three different notices.
            assert!(has(cx, "chat-controls-task-status-running".into()));
            assert!(has(cx, "chat-controls-task-status-waiting-approval".into()));
            assert!(has(cx, "chat-controls-task-status-failed".into()));
            assert!(has(cx, "chat-controls-task-status-idle".into()));
            assert!(has(cx, "chat-controls-task-failure-model".into()));
            assert!(!has(cx, "chat-controls-task-failure-storage".into()));
            assert!(!has(cx, "chat-controls-task-status-waiting-file".into()));
            assert!(
                !has(cx, "chat-controls-task-status-waiting-slot".into()),
                "a full slot quota is not a wait on the user"
            );

            // Archive only where the engine would allow it: not a running
            // task, not one waiting on an approval; yes to one at rest.
            assert!(
                cx.debug_bounds("chat-controls-task-archive-task-1")
                    .is_none()
            );
            assert!(
                cx.debug_bounds("chat-controls-task-archive-task-2")
                    .is_none()
            );
            assert!(
                cx.debug_bounds("chat-controls-task-archive-task-3")
                    .is_some()
            );
            assert!(
                cx.debug_bounds("chat-controls-task-archive-task-4")
                    .is_some()
            );
            // No archived rows yet: no toggle.
            assert!(cx.debug_bounds("chat-controls-tasks-archived").is_none());

            // The `+` is the same draft `/side` and the header button open.
            click(cx, "chat-controls-tasks-new");
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert_eq!(shell.task_tabs.len(), 1);
                let tab = shell.task_tabs.values().next().unwrap().read(cx);
                assert!(tab.is_unbound_draft());
            });
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty()
            );
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .is_empty(),
                "looking at the list sends nothing"
            );
        });
    }

    /// Clicking a row locates the task's tab — opened once, returned to
    /// afterwards — and leaves the keyboard focus where the user had it.
    #[gpui::test]
    fn orchestration_task_list_a_row_locates_its_tab_once_without_taking_the_focus(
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
            let opens = list_opens(harness);
            open_controls(harness, cx);

            cx.update(|window, cx| {
                let handle = harness.shell.read(cx).composer.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            });
            cx.run_until_parked();
            click(cx, "chat-controls-task-row-task-1");
            pump(harness, cx);
            let id = harness.shell.update(cx, |shell, cx| {
                assert_eq!(shell.task_tabs.len(), 1, "the row opened the task's tab");
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    RightSurface::Task(_)
                ));
                *shell.task_tabs.keys().next().unwrap()
            });
            cx.update(|window, cx| {
                let composer = harness.shell.read(cx).composer.clone();
                assert!(
                    composer.read(cx).focus_handle(cx).is_focused(window),
                    "locating a tab is not a focus change"
                );
            });

            // The pane closed (the last tab gone): the same row finds the
            // task again — a fresh tab, never a second one for the task.
            cx.update(|window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.close_right_surface(RightSurface::Task(id), window, cx)
                })
            });
            pump(harness, cx);
            assert_eq!(harness.engine.calls_of(methods::COMMAND_CHAT_TASK).len(), 0);
            open_controls(harness, cx);
            click(cx, "chat-controls-task-row-task-1");
            pump(harness, cx);
            harness.shell.update(cx, |shell, _| {
                assert_eq!(shell.task_tabs.len(), 1, "one tab per task");
            });
            assert_eq!(list_opens(harness), opens, "the list watch never reopened");
        });
    }

    /// Task 26 (REQ-06: 在运行中和已结束任务的可见入口提供新建操作): a
    /// row's entry — on a running task and on a finished one — opens a peer
    /// draft for THAT task without locating the row's own tab, and nothing
    /// is sent: the snapshot waits for the draft's first message.
    #[gpui::test]
    fn orchestration_source_ui_a_rows_entry_opens_a_peer_draft_without_locating_its_tab(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![
                        task_row(CHAT, TASK, TaskPhase::Running, 1, DOC),
                        task_row(CHAT, TASK_2, TaskPhase::Idle, 1, DOC),
                    ],
                    vec![],
                ),
            );
            pump(harness, cx);
            open_controls(harness, cx);

            // A running task's row.
            click(cx, "chat-controls-task-new-task-1");
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert_eq!(
                    shell.task_tabs.len(),
                    1,
                    "the row opened a draft, not its tab"
                );
                assert!(
                    shell.task_tab_for(CHAT, TASK, cx).is_none(),
                    "the row's own tab stays closed"
                );
                let RightSurface::Task(id) = shell.resolved_right_active(cx) else {
                    panic!("the draft is active")
                };
                let tab = shell.task_tabs[&id].read(cx);
                assert!(tab.is_unbound_draft());
                assert!(matches!(
                    &tab.origin,
                    TaskTabOrigin::FromTask { source_task_id, source_title, .. }
                        if source_task_id == TASK && source_title == "Inspect module"
                ));
            });
            assert!(
                cx.debug_bounds("task-tab-source-scope-discussion")
                    .is_some()
            );

            // Chat Controls stands only while the right pane is closed, so
            // the pane goes first (a close that sends nothing); a finished
            // task's row: another draft, its own source.
            harness.shell.update(cx, |shell, cx| {
                shell.toggle_right_pane(cx);
                assert!(!shell.right_pane_open(cx));
            });
            pump(harness, cx);
            open_controls(harness, cx);
            click(cx, "chat-controls-task-new-task-2");
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert_eq!(
                    shell.task_tabs.len(),
                    2,
                    "every click is another peer draft"
                );
                assert!(shell.task_tab_for(CHAT, TASK_2, cx).is_none());
                let RightSurface::Task(id) = shell.resolved_right_active(cx) else {
                    panic!("the draft is active")
                };
                let tab = shell.task_tabs[&id].read(cx);
                assert!(matches!(
                    &tab.origin,
                    TaskTabOrigin::FromTask { source_task_id, .. } if source_task_id == TASK_2
                ));
            });
            assert!(
                harness
                    .engine
                    .calls_of(methods::CREATE_CHAT_TASK)
                    .is_empty(),
                "the entry sends nothing"
            );
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .is_empty(),
                "looking at the list sends nothing: {:?}",
                harness.engine.calls()
            );
        });
    }

    /// The parallel stepper: every step is one `setParallelRuns` for THIS
    /// root, the frame's value is what renders (a step never shows a number
    /// the engine has not confirmed), and the ends — 1 and 8 — are dead.
    #[gpui::test]
    fn orchestration_task_list_the_parallel_stepper_steps_between_one_and_eight(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            harness
                .engine
                .push_list(CHAT, &list_frame(CHAT, 0, vec![], vec![]));
            pump(harness, cx);
            open_controls(harness, cx);

            // Default 3: one step up asks for 4.
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            let steps = list_commands(harness, "setParallelRuns");
            assert_eq!(steps.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(steps[0]["chatId"], CHAT);
            assert_eq!(steps[0]["runs"], 4);
            assert!(
                steps[0]["requestId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
            );
            // The frame still says 3, so the next step asks for 4 again —
            // never 5 on the strength of a click alone.
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            assert_eq!(list_commands(harness, "setParallelRuns")[1]["runs"], 4);

            // The engine confirms 8: the up control is dead there.
            let mut frame = list_frame(CHAT, 1, vec![], vec![]);
            frame.parallel_runs = 8;
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            assert_eq!(
                list_commands(harness, "setParallelRuns").len(),
                2,
                "8 is the ceiling"
            );
            click(cx, "chat-controls-tasks-parallel-down");
            pump(harness, cx);
            assert_eq!(list_commands(harness, "setParallelRuns")[2]["runs"], 7);

            // The engine confirms 1: the down control is dead there, and
            // lowering is what the user asked for — no task is stopped on
            // its behalf (the engine's rule; the UI sends no stop).
            let mut frame = list_frame(CHAT, 2, vec![], vec![]);
            frame.parallel_runs = 1;
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            click(cx, "chat-controls-tasks-parallel-down");
            pump(harness, cx);
            let steps = list_commands(harness, "setParallelRuns");
            assert_eq!(steps.len(), 3, "1 is the floor");
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            assert_eq!(list_commands(harness, "setParallelRuns")[3]["runs"], 2);
            assert!(
                list_commands(harness, "stop").is_empty(),
                "{:?}",
                harness.engine.calls()
            );
        });
    }

    /// Archive rides one command with the row's revision, the archived row
    /// leaves the list, the toggle finds it again, and unarchive brings it
    /// back; a refusal the engine sends lands on the section's error line.
    #[gpui::test]
    fn orchestration_task_list_archive_hides_a_row_the_toggle_finds_it_and_unarchive_restores_it(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let settled = unread(task_row(CHAT, TASK, TaskPhase::Idle, 2, DOC));
            let running = task_row(CHAT, TASK_2, TaskPhase::Running, 1, DOC);
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 0, vec![settled.clone(), running.clone()], vec![]),
            );
            pump(harness, cx);
            open_controls(harness, cx);
            assert!(cx.debug_bounds("chat-controls-task-unread").is_some());

            // A running task offers no archive; the settled one does.
            assert!(
                cx.debug_bounds("chat-controls-task-archive-task-2")
                    .is_none()
            );
            click(cx, "chat-controls-task-archive-task-1");
            pump(harness, cx);
            let archives = list_commands(harness, "archive");
            assert_eq!(archives.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(archives[0]["taskId"], TASK);
            assert_eq!(archives[0]["targetRevision"], 2);
            assert_eq!(archives[0]["chatId"], CHAT);

            // The engine archived it: the row leaves the list with its
            // unread dot, and the toggle counts what is stored.
            let mut archived = settled.clone();
            archived.summary.archived = true;
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 1, vec![archived.clone(), running.clone()], vec![]),
            );
            pump(harness, cx);
            assert!(cx.debug_bounds("chat-controls-task-row-task-1").is_none());
            assert!(cx.debug_bounds("chat-controls-task-unread").is_none());
            assert!(cx.debug_bounds("chat-controls-task-row-task-2").is_some());

            // The toggle finds the stored discussion again.
            click(cx, "chat-controls-tasks-archived");
            pump(harness, cx);
            assert!(cx.debug_bounds("chat-controls-task-row-task-1").is_some());
            assert!(cx.debug_bounds("chat-controls-task-row-task-2").is_none());
            click(cx, "chat-controls-task-archive-task-1");
            pump(harness, cx);
            let restores = list_commands(harness, "unarchive");
            assert_eq!(restores.len(), 1, "{:?}", harness.engine.calls());
            assert_eq!(restores[0]["taskId"], TASK);
            assert_eq!(restores[0]["targetRevision"], 2);

            // Back on the live list, a refusal the engine sends (the record
            // moved on, a stale view) is shown — not swallowed as a list
            // that silently failed to change — and the next success clears it.
            click(cx, "chat-controls-tasks-archived");
            pump(harness, cx);
            harness
                .engine
                .command_replies
                .lock()
                .unwrap()
                .push_back(Err("it still holds 1 unprocessed supplement(s)".into()));
            let mut moved = settled.clone();
            moved.summary.archived = false;
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 2, vec![moved, running.clone()], vec![]),
            );
            pump(harness, cx);
            click(cx, "chat-controls-task-archive-task-1");
            pump(harness, cx);
            assert!(cx.debug_bounds("chat-controls-tasks-error").is_some());
            harness.shell.update(cx, |shell, _| {
                assert_eq!(
                    shell
                        .task_list_error
                        .as_deref()
                        .and_then(decode_task_list_error),
                    Some((CHAT, "it still holds 1 unprocessed supplement(s)"))
                );
            });
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            assert!(
                cx.debug_bounds("chat-controls-tasks-error").is_none(),
                "a later success clears the line"
            );
        });
    }

    /// AC-02: the list is the root's, not a tab's — it and the header's
    /// badge keep following the frame after the last tab closes, on the
    /// same watch, and an unread answer stays a reminder until it is read.
    #[gpui::test]
    fn orchestration_task_list_the_list_and_the_badge_outlive_the_last_tab(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let mut frame = list_frame(
                CHAT,
                0,
                vec![task_row(CHAT, TASK, TaskPhase::Running, 1, DOC)],
                vec![bound_continuable(DOC, TASK)],
            );
            frame.counts = TaskCounts {
                running: 1,
                ..TaskCounts::default()
            };
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            let opens = list_opens(harness);
            assert!(
                cx.debug_bounds("side-chats-badge").is_some(),
                "a running task is a reminder"
            );

            // Open the task's tab from the list, then close it — the last
            // tab, which closes the pane.
            open_controls(harness, cx);
            click(cx, "chat-controls-task-row-task-1");
            pump(harness, cx);
            let id = harness.shell.update(cx, |shell, _| {
                assert_eq!(shell.task_tabs.len(), 1);
                *shell.task_tabs.keys().next().unwrap()
            });
            assert_eq!(harness.engine.opens(&format!("{CHAT}\u{0}{TASK}")), 1);
            cx.update(|window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.close_right_surface(RightSurface::Task(id), window, cx)
                })
            });
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert!(shell.task_tabs.is_empty());
                assert!(!shell.right_pane_open(cx));
            });

            // With no tab left the frame still moves the list: the run
            // settled, unread.
            let mut frame = list_frame(
                CHAT,
                1,
                vec![unread(task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC))],
                vec![bound_continuable(DOC, TASK)],
            );
            frame.counts = TaskCounts {
                unread: 1,
                ..TaskCounts::default()
            };
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            assert!(
                cx.debug_bounds("side-chats-badge").is_some(),
                "an unread answer reminds"
            );
            open_controls(harness, cx);
            assert!(cx.debug_bounds("chat-controls-task-row-task-1").is_some());
            assert!(cx.debug_bounds("chat-controls-task-unread").is_some());
            assert!(has(cx, "chat-controls-task-status-idle".into()));

            // Read: the dot and the badge go; the row stays, findable.
            let mut read = unread(task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC));
            read.summary.read_cursor = Some("e1".into());
            harness.engine.push_list(
                CHAT,
                &list_frame(CHAT, 2, vec![read], vec![bound_continuable(DOC, TASK)]),
            );
            pump(harness, cx);
            assert!(cx.debug_bounds("side-chats-badge").is_none());
            assert!(cx.debug_bounds("chat-controls-task-row-task-1").is_some());
            assert!(cx.debug_bounds("chat-controls-task-unread").is_none());
            assert_eq!(list_opens(harness), opens, "one watch served every frame");
            assert!(
                harness
                    .engine
                    .calls_of(methods::COMMAND_CHAT_TASK)
                    .is_empty(),
                "nothing was sent on the list's behalf"
            );
        });
    }

    /// A failed list is never an empty one: the section stays with the
    /// engine's own reason until a retry's frame heals it, and an old
    /// backend that cannot serve the list shows no section at all.
    #[gpui::test]
    fn orchestration_task_list_a_failed_list_keeps_its_error_and_an_old_backend_shows_no_section(
        cx: &mut TestAppContext,
    ) {
        use crate::watch_coordinator::WatchCoordinator;

        with_configured_harness(
            cx,
            |engine| {
                *engine.list_error.lock().unwrap() =
                    Some("the collection's frame is unreadable".into());
            },
            |harness, cx| {
                open_controls(harness, cx);
                assert!(cx.debug_bounds("chat-controls-tasks-section").is_some());
                assert!(cx.debug_bounds("chat-controls-tasks-list-error").is_some());
                assert!(cx.debug_bounds("chat-controls-task-row-task-1").is_none());
                assert!(cx.debug_bounds("side-chats-badge").is_none());
                // The engine still serves the surface (a storage failure is
                // not an old backend): the side-chat entry stays, with
                // nothing counted behind it.
                assert!(cx.debug_bounds("side-chats-trigger").is_some());
                cx.update(|_window, cx| {
                    harness.shell.update(cx, |shell, cx| {
                        assert!(
                            matches!(
                                shell
                                    .state
                                    .read(cx)
                                    .tasks
                                    .root_list(CHAT)
                                    .map(|list| list.status()),
                                Some(crate::shell::task_state::TaskListStatus::Failed(_))
                            ),
                            "the failure is the list's status, not an empty frame"
                        );
                    });
                });

                // The watch keeps retrying: once the engine answers again,
                // the error line goes and the rows render.
                *harness.engine.list_error.lock().unwrap() = None;
                advance_clock(cx, WatchCoordinator::RETRY_DELAY);
                pump(harness, cx);
                harness.engine.push_list(
                    CHAT,
                    &list_frame(
                        CHAT,
                        0,
                        vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                        vec![],
                    ),
                );
                pump(harness, cx);
                assert!(cx.debug_bounds("chat-controls-tasks-list-error").is_none());
                assert!(cx.debug_bounds("chat-controls-task-row-task-1").is_some());
            },
        );

        with_configured_harness(
            cx,
            |engine| *engine.list_unknown.lock().unwrap() = true,
            |harness, cx| {
                open_controls(harness, cx);
                assert!(
                    cx.debug_bounds("chat-controls-tasks-section").is_none(),
                    "an old backend shows no task section"
                );
                assert!(cx.debug_bounds("side-chats-trigger").is_none());
            },
        );
    }

    #[gpui::test]
    fn orchestration_task_list_command_error_is_scoped_to_its_chat(cx: &mut TestAppContext) {
        with_harness(cx, |harness, cx| {
            harness.state.update(cx, |state, _cx| {
                state.chats.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "chat-2", "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z",
                        "config": {"provider": "openai", "model": "openai/gpt-5.4"}
                    }))
                    .unwrap(),
                );
            });
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![],
                ),
            );
            pump(harness, cx);
            open_controls(harness, cx);
            harness
                .engine
                .command_replies
                .lock()
                .unwrap()
                .push_back(Err("limit rejected".into()));
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            assert!(cx.debug_bounds("chat-controls-tasks-error").is_some());

            // Switching to chat-2 hides chat-1's refusal, and a success on
            // chat-2 does not clear chat-1's refusal.
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-2".into()), cx));
            pump(harness, cx);
            harness
                .engine
                .push_list("chat-2", &list_frame("chat-2", 0, vec![], vec![]));
            pump(harness, cx);
            assert!(cx.debug_bounds("chat-controls-tasks-error").is_none());
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);

            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some(CHAT.into()), cx));
            pump(harness, cx);
            harness.engine.push_list(
                CHAT,
                &list_frame(
                    CHAT,
                    0,
                    vec![task_row(CHAT, TASK, TaskPhase::Idle, 1, DOC)],
                    vec![],
                ),
            );
            pump(harness, cx);
            assert!(
                cx.debug_bounds("chat-controls-tasks-error").is_some(),
                "chat-2's success must not clear chat-1's refusal"
            );
            click(cx, "chat-controls-tasks-parallel-up");
            pump(harness, cx);
            assert!(cx.debug_bounds("chat-controls-tasks-error").is_none());
        });
    }
}
