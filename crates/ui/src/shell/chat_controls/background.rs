//! The Chat Controls Background section: the selected chat's processes and
//! live workflow runs, one line each — status mark, task name, a workflow's
//! progress, and Stop / Remove at the right end — plus the armed two-click
//! workflow stop ([`WorkflowStopArm`]) and the process row's log entry.
//!
//! The section issues no watch of its own: it reads the standing
//! `WatchBackgroundProcesses` frames that
//! [`crate::state::AppState::apply_background_processes`] folds, so closing
//! the panel stops nothing — unlike the Changes subscription, which the
//! parent entry drops on every early return. The list's scroll floor is the
//! parent's [`scrollable_section_list`], shared with the Todo list.

use holt_rpc::background::{BackgroundProcessKind, BackgroundProcessStatus};
use holt_rpc::methods;

use super::*;

pub(super) const BG_ROW_HEIGHT: f32 = 28.0;
pub(in crate::shell) const BG_ROW_GAP: f32 = 6.0;

/// The name a background row shows. An older engine's frame omits `name`;
/// the command stands in.
fn background_task_name(status: &BackgroundProcessStatus) -> String {
    status
        .name
        .clone()
        .unwrap_or_else(|| status.command.clone())
}

/// Color of an exited row's static dot. A zero exit is quiet; anything else
/// is the failure color. Pure, so the branch stays unit-testable.
fn exited_dot_color(status: &BackgroundProcessStatus, theme: &Theme) -> gpui::Hsla {
    if status.exit_code.unwrap_or(-1) == 0 {
        theme.text_faint
    } else {
        theme.danger
    }
}

/// A workflow row's progress (`N agents · tokens`, or agents only when no
/// tokens have been spent). Process rows have none. Pure.
fn background_meta(status: &BackgroundProcessStatus) -> Option<SharedString> {
    if status.kind != BackgroundProcessKind::Workflow {
        return None;
    }
    let agents = status.agents.unwrap_or(0);
    let label = match status.tokens.filter(|tokens| *tokens > 0) {
        Some(tokens) => t!(
            "shell_chrome.titlebar.background_workflow",
            agents = agents,
            tokens = crate::token_display::compact_tokens(tokens)
        )
        .to_string(),
        None => t!(
            "shell_chrome.titlebar.background_workflow_agents",
            count = agents
        )
        .to_string(),
    };
    Some(SharedString::from(label))
}

/// The Background section's armed workflow stop (issue #77): which run's
/// row took the first click, and when. A row is armed only while the WHOLE
/// identity matches — the chat (the engine indexes runs by chat and call
/// id, so call ids collide across chats), the call id, and the run's own
/// start: a replacement run that reuses the call id inside the arm window
/// is a different row, and one press on it must arm, never confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowStopArm {
    chat_id: String,
    call_id: String,
    started_at: u64,
    at: std::time::Instant,
}

impl WorkflowStopArm {
    /// Whether `status`'s row is the armed one, `window` being how long
    /// the arm waits for the confirming click.
    fn armed_for(&self, status: &BackgroundProcessStatus, window: Duration) -> bool {
        self.chat_id == status.chat_id
            && self.call_id == status.process_id
            && self.started_at == status.started_at
            && self.at.elapsed() <= window
    }
}

impl Shell {
    /// How long an armed Background workflow-stop waits for the confirming
    /// click — the same window the transcript row's arm uses.
    const WORKFLOW_STOP_ARM_MS: u64 = 2500;

    /// The Background section: the selected chat's processes and live
    /// workflow runs, one single line each, read straight off the standing
    /// `WatchBackgroundProcesses` frames
    /// [`crate::state::AppState::apply_background_processes`] folds. That watch is attach-scoped
    /// — it runs whether or not this panel is open, so closing the panel
    /// never stops, removes, or hides background work — and it is also what
    /// removes an exited row
    /// ([`crate::state::AppState::remove_exited_background_processes`]); this
    /// section issues no request of its own. No rows, no section at all.
    pub(super) fn chat_controls_background_section(
        &mut self,
        body_max_height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // A chat switch must not leave an older chat's arm able to act on the
        // new context's same-named run: the Transcript clears its own arm on
        // a switch and this field mirrors that. Written during render
        // WITHOUT `cx.notify()` — the frame being built already reflects it,
        // and a notify from render would loop; the arm's timer still runs,
        // so the state settles either way.
        let selected = self.state.read(cx).selected_chat.clone();
        if self
            .workflow_stop_arm
            .as_ref()
            .is_some_and(|arm| Some(arm.chat_id.as_str()) != selected.as_deref())
        {
            self.workflow_stop_arm = None;
        }
        let statuses = self.background_processes(cx);
        if statuses.is_empty() {
            return None;
        }
        let engine = self.state.read(cx).engine().cloned();
        let header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                crate::icons::icon(crate::icons::BACKGROUND_TASKS)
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
                    .child(t!("chat_controls.background")),
            );
        let rows = statuses
            .iter()
            .map(|status| self.chat_controls_background_row(status, engine.clone(), theme, cx))
            .collect::<Vec<_>>();
        let floor_rows = if body_max_height >= MIN_BODY_FOR_LIST_FLOOR {
            statuses.len().min(SCROLL_LIST_FLOOR_ROWS)
        } else {
            0
        };
        let min_h =
            floor_rows as f32 * BG_ROW_HEIGHT + (floor_rows.saturating_sub(1) as f32) * BG_ROW_GAP;
        let bg_scroll = self.chat_controls_bg_scroll.clone();
        Some(
            div()
                .debug_selector(|| "chat-controls-background-section".into())
                .w_full()
                .flex_initial()
                .min_h_0()
                .px(px(12.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(BG_ROW_GAP))
                .child(header)
                .child(
                    scrollable_section_list("chat-controls-bg-list", min_h, &bg_scroll)
                        .gap(px(BG_ROW_GAP))
                        .children(rows),
                )
                .into_any_element(),
        )
    }

    /// This chat's background rows — processes and live workflow runs alike
    /// — filtered from the standing watch frames by the selected chat. The
    /// engine merges the two lists and orders them (`started_at` then id);
    /// the frame order is the render order.
    fn background_processes(&self, cx: &App) -> Vec<BackgroundProcessStatus> {
        let Some(chat) = self.state.read(cx).selected_chat.clone() else {
            return Vec::new();
        };
        self.state
            .read(cx)
            .background_processes
            .iter()
            .filter(|status| status.chat_id == chat)
            .cloned()
            .collect()
    }

    /// Arm the Background section's workflow stop (issue #77): the row's
    /// button turns danger-dressed until the confirming click or this
    /// timer's lapse. The arm is keyed by the whole run identity — see
    /// [`WorkflowStopArm`].
    fn arm_workflow_stop(&mut self, status: &BackgroundProcessStatus, cx: &mut Context<Self>) {
        let arm = WorkflowStopArm {
            chat_id: status.chat_id.clone(),
            call_id: status.process_id.clone(),
            started_at: status.started_at,
            at: std::time::Instant::now(),
        };
        self.workflow_stop_arm = Some(arm.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(Self::WORKFLOW_STOP_ARM_MS))
                .await;
            this.update(cx, |this, cx| {
                // Generation guard: the timer only retires its own arm.
                if this.workflow_stop_arm.as_ref() == Some(&arm) {
                    this.workflow_stop_arm = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Fire one process control call — `KillBackgroundProcess` (a running
    /// row's Stop) or `RemoveBackgroundProcess` (an exited row's ×: the
    /// hand retry of the remove its exit frame already sent).
    /// Failure stays a `tracing::warn!`: the row keeps whatever state the
    /// next watch frame reports and the button remains for a retry — no
    /// local fake success, and a kill never removes its row.
    fn send_background_process_action(
        engine: crate::state::EngineHandle,
        method: &'static str,
        process_id: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |_, _| {
            if let Err(error) = engine
                .client()
                .call(method, serde_json::json!({ "processId": process_id }))
                .await
            {
                tracing::warn!(%error, "background process action failed");
            }
        })
        .detach();
    }

    /// One line: a status mark, the task name, a workflow's progress, and
    /// stop/remove at the right end. A workflow's stop is the armed
    /// two-click kind ending in `StopWorkflow`, never a kill; a running
    /// process offers only Stop (a kill keeps the row listed); an exited
    /// process only Remove — the retry of the remove its exit frame already
    /// sent, kept for a refused one. A process row opens its log; a workflow
    /// row does not. The stop/remove button does not.
    fn chat_controls_background_row(
        &mut self,
        status: &BackgroundProcessStatus,
        engine: Option<crate::state::EngineHandle>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = status.process_id.clone();
        let is_workflow = status.kind == BackgroundProcessKind::Workflow;
        // Stop (running) or remove (exited) at the right end. A workflow's
        // stop is the two-step kind — it withdraws agents irreversibly.
        let act = if let Some(engine) = engine {
            let is_running = status.running;
            let armed = is_workflow
                && self.workflow_stop_arm.as_ref().is_some_and(|arm| {
                    arm.armed_for(status, Duration::from_millis(Self::WORKFLOW_STOP_ARM_MS))
                });
            let stop_hint: SharedString = t!(if armed {
                "shell_chrome.titlebar.background_stop_confirm"
            } else if is_workflow {
                "shell_chrome.titlebar.background_stop_workflow"
            } else {
                "shell_chrome.titlebar.background_stop"
            })
            .into();
            let clear_hint: SharedString = t!("shell_chrome.titlebar.background_clear").into();
            let hint = if is_workflow || is_running {
                stop_hint
            } else {
                clear_hint
            };
            let icon_color = if armed {
                theme.danger
            } else {
                theme.text_muted
            };
            let chat_id = status.chat_id.clone();
            let click_id = id.clone();
            let pressed = status.clone();
            let act_id = format!("chat-controls-bg-act-{id}");
            let act = div()
                .id(SharedString::from(act_id.clone()))
                .debug_selector(move || act_id.clone())
                .size(px(24.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(Theme::CONTROL_RADIUS))
                .cursor_pointer()
                .when(armed, |el| el.bg(theme.danger.opacity(0.12)))
                .tooltip(move |_, cx| cx.new(|_| crate::popover::TextTooltip(hint.clone())).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if armed {
                        // The confirming click: retire the arm and route the
                        // stop through `Shell::stop_workflow` — the same RPC
                        // and failure notice as the transcript row's. Never a
                        // kill (ADR-workflow-runs-ride-the-background-list).
                        this.workflow_stop_arm = None;
                        cx.notify();
                        this.stop_workflow(chat_id.clone(), click_id.clone(), cx);
                    } else if is_workflow {
                        this.arm_workflow_stop(&pressed, cx);
                    } else {
                        let (method, process_id) = if is_running {
                            (methods::KILL_BACKGROUND_PROCESS, click_id.clone())
                        } else {
                            (methods::REMOVE_BACKGROUND_PROCESS, click_id.clone())
                        };
                        Self::send_background_process_action(
                            engine.clone(),
                            method,
                            process_id,
                            cx,
                        );
                    }
                }))
                .child(
                    crate::icons::icon(if is_workflow || is_running {
                        crate::icons::STOP
                    } else {
                        crate::icons::CLOSE
                    })
                    .size_3()
                    .text_color(icon_color),
                );
            Some(act.into_any_element())
        } else {
            None
        };
        let state_id = format!("chat-controls-bg-state-{id}");
        let state_mark = if status.running {
            crate::loaders::busy_ring(state_id.clone(), 12.0, 1.5, theme.busy, cx.entity_id(), cx)
        } else {
            let dot = 12.0 - 2.0 * 1.5;
            let color = exited_dot_color(status, theme);
            let selector = format!("{state_id}-dot");
            div()
                .size(px(12.0))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .debug_selector(move || selector)
                .child(div().size(px(dot)).rounded(px(dot / 2.0)).bg(color))
                .into_any_element()
        };
        let name_id = format!("chat-controls-bg-name-{id}");
        let command = status.command.clone();
        let row_id = format!("chat-controls-bg-row-{id}");
        let opens_log = status.kind == BackgroundProcessKind::Process;
        let open_status = status.clone();
        div()
            .id(SharedString::from(row_id.clone()))
            .debug_selector(move || row_id)
            .when(opens_log, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(crate::theme::ink(0.04)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_process_log(&open_status, cx);
                    }))
            })
            .w_full()
            .h(px(BG_ROW_HEIGHT))
            .px(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .rounded(px(Theme::CONTROL_RADIUS))
            .child(
                div()
                    .debug_selector({
                        let state_id = state_id.clone();
                        move || state_id
                    })
                    .flex_none()
                    .child(state_mark),
            )
            .child(
                div()
                    .id(SharedString::from(name_id.clone()))
                    .debug_selector(move || name_id)
                    .min_w_0()
                    .flex_shrink(1.0)
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .tooltip(move |_, cx| {
                        cx.new(|_| crate::popover::TextTooltip(command.clone().into()))
                            .into()
                    })
                    .child(background_task_name(status)),
            )
            .children(background_meta(status).map(|label| {
                div()
                    .flex_none()
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_faint)
                    .child(label)
            }))
            .child(div().flex_1().min_w_0())
            .children(act)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;
