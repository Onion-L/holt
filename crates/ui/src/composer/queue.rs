//! Presentation and commands for the selected chat's engine-owned queue.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use gpui::{Context, Entity, Focusable, KeyDownEvent, Subscription, Window, div, prelude::*, px};
use holt_rpc::methods;

use super::layout::INPUT_LINE_HEIGHT;
use super::{Composer, ComposerInput, ComposerInputEvent};
use crate::i18n::t;
use crate::theme::Theme;

/// Continue automatic execution when work waits, an error can be cleared,
/// or a parked Goal requires an explicit Continue before it can Resume.
pub(super) fn queue_resume_visible(queue: &holt_proto::MessageQueue) -> bool {
    queue.paused
        && (!queue.pending.is_empty()
            || queue.error.is_some()
            || queue.goal_activity.as_ref().is_some_and(|activity| {
                matches!(
                    activity.phase,
                    holt_proto::GoalActivityPhase::Paused | holt_proto::GoalActivityPhase::Blocked
                )
            }))
}

/// Keep long queues from taking over the composer; `uniform_list` scrolls the
/// rows that do not fit in this viewport.
const QUEUE_LIST_MAX_HEIGHT: f32 = 240.0;

/// How long a pending-only queue stays invisible on an otherwise healthy,
/// unpaused, idle queue. A just-sent message parks in `pending` for one
/// driver task hop plus a credentials resolve before `queue.start` admits
/// it; rendering that window immediately flashes the queue panel on every
/// ordinary send. Real states — a pause, an error, a Turn holding the
/// execution channel, a parked refusal — render with no grace.
const QUEUE_PENDING_GRACE: Duration = Duration::from_millis(300);

/// Inline editor state for one pending queue message. The editor renders as
/// a borderless input inside the message's own row — Enter saves, Escape
/// cancels — and never touches the per-chat drafts the composer input
/// holds. `original` is the body the editor opened with: an item that left
/// the pending list (started, deleted elsewhere) dismisses an untouched
/// editor but keeps one holding unsaved text, so Save can surface the
/// engine's "already executing" refusal instead of silently dropping it.
/// For a skill invocation the editor holds only its extra instructions —
/// name, kind, and captured configuration are the queue's.
pub(super) struct QueueEdit {
    pub(super) message_id: String,
    pub(super) original: String,
    /// The appended path list lifted out of the prompt at open
    /// (`split_sent_references`): it never enters the editor's text — it
    /// renders as the removable chip strip above the list, and Save
    /// re-appends what remains, so the raw `Referenced paths:` transport
    /// stays out of the user's way without dropping the attachments the
    /// model receives.
    pub(super) references: Vec<crate::path_refs::SentReference>,
    /// The list as lifted at open: an edit whose only change is chip
    /// removal still counts as touched for the stale-dismissal check.
    pub(super) original_references: Vec<crate::path_refs::SentReference>,
    pub(super) input: Entity<ComposerInput>,
    pub(super) focus_pending: bool,
    _events: Subscription,
}

impl Composer {
    pub(super) fn retry_submission(&mut self, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let chat_id = self.current_key.clone();
        let Some(failed) = self.failed_submissions.get(&chat_id).cloned() else {
            return;
        };
        let (text, method, params) = (failed.text, failed.method, failed.params);
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.sending = true;
        cx.notify();
        self.send_task = Some(cx.spawn(async move |this, cx| {
            let result = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                method,
                params,
                std::time::Duration::from_secs(30),
            )
            .await;
            this.update(cx, |this, cx| {
                this.sending = false;
                match result {
                    Ok(_) => {
                        this.failed_submissions.remove(&chat_id);
                        if this
                            .drafts
                            .get(&chat_id)
                            .is_some_and(|draft| draft.trim() == text)
                        {
                            this.drafts.remove(&chat_id);
                        }
                        if this.failure_key.as_ref() == Some(&chat_id) {
                            this.failure = None;
                        }
                        if this.current_key == chat_id && this.input.read(cx).text().trim() == text
                        {
                            this.input.update(cx, |input, cx| input.set_text("", cx));
                        }
                    }
                    Err(error) => {
                        this.failure = Some(super::send::submission_error(method, error).into());
                        this.failure_key = Some(chat_id);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Start editing a pending item's one editable field: the message body
    /// (skill mentions ride it verbatim since ADR-skill-invocation-is-an-inline-mention). The appended path
    /// list lifts out of the editing text into the removable chip strip —
    /// Save re-appends what remains. The captured model, the kind, and the
    /// position belong to the queue and are not offered here.
    pub(super) fn open_queue_edit(&mut self, message_id: &str, cx: &mut Context<Self>) {
        let (body, references) = {
            let state = self.state.read(cx);
            let Some(item) = state.message_queue.as_ref().and_then(|queue| {
                queue
                    .pending
                    .iter()
                    .find(|item| item.message_id == message_id)
            }) else {
                return;
            };
            // A first Goal Run cannot be edited independently of its
            // objective. Stop the Goal and submit a new `/goal` instead.
            let Some(split) = split_pending_prompt(item).filter(|_| !first_goal_run(item)) else {
                return;
            };
            split
        };
        let placeholder = t!("composer_input.placeholder.edit_queued");
        let input = cx.new(|cx| ComposerInput::new(placeholder, cx));
        input.update(cx, |input, cx| {
            // The editor lives in a fixed 30px `uniform_list` row: clamp the
            // laid-out height to one line so a multi-line draft scrolls
            // internally instead of painting over neighbouring rows.
            input.set_max_display_height(INPUT_LINE_HEIGHT);
            input.set_text(body.clone(), cx);
        });
        let events = cx.subscribe(&input, |this: &mut Self, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.save_queue_edit(cx);
            }
        });
        self.queue_edit = Some(QueueEdit {
            message_id: message_id.into(),
            original: body,
            original_references: references.clone(),
            references,
            input,
            focus_pending: true,
            _events: events,
        });
        cx.notify();
    }

    /// Remove one attachment from the open queue edit's chip strip. The
    /// change is session-local until Save re-appends what remains; Cancel
    /// discards it. The queue's stored prompt keeps the path referenced
    /// until the save lands, so the engine's managed-file reclaim cannot
    /// race the edit.
    pub(super) fn remove_queue_edit_reference(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(edit) = self.queue_edit.as_mut() else {
            return;
        };
        if crate::path_refs::remove_lifted_reference(&mut edit.references, path) {
            cx.notify();
        }
    }

    pub(super) fn run_queue_now(&mut self, message_id: String, cx: &mut Context<Self>) {
        if self.queue_busy {
            return;
        }
        let chat_id = self.current_key.clone();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.queue_busy = true;
        cx.notify();
        self.queue_task = Some(cx.spawn(async move |this, cx| {
            let result = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                methods::QUEUE_COMMAND,
                serde_json::json!({
                    "chatId": chat_id,
                    "command": {
                        "kind": "steer",
                        "prompt": "",
                        "messageId": message_id,
                    },
                }),
                std::time::Duration::from_secs(30),
            )
            .await;
            this.update(cx, |this, cx| {
                this.queue_busy = false;
                if let Err(error) = result {
                    this.failure =
                        Some(t!("composer_input.queue.run_failed", error = error).into());
                    this.failure_key = Some(chat_id);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Save the edit through the typed RPC boundary. The path list's
    /// remaining chips re-append to the edited body; the empty guard runs
    /// on the recombined prompt, so a references-only message stays
    /// submittable while a fully emptied one refuses with a reason. The
    /// acknowledgement means the queue file was persisted; a failure keeps
    /// the editor open with the unsaved text.
    pub(super) fn save_queue_edit(&mut self, cx: &mut Context<Self>) {
        if self.queue_busy {
            return;
        }
        let Some(edit) = self.queue_edit.as_ref() else {
            return;
        };
        let message_id = edit.message_id.clone();
        let body = edit.input.read(cx).text().trim().to_string();
        let prompt = crate::path_refs::append_lifted_references(&body, &edit.references);
        if prompt.trim().is_empty() {
            // Body cleared and every attachment removed — there is nothing
            // left to send. Say so instead of silently swallowing the Save.
            self.failure = Some(crate::path_refs::empty_edit_message().into());
            self.failure_key = Some(self.current_key.clone());
            cx.notify();
            return;
        }
        let chat_id = self.current_key.clone();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.queue_busy = true;
        cx.notify();
        self.queue_task = Some(cx.spawn(async move |this, cx| {
            let result = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                methods::EDIT_QUEUED_MESSAGE,
                serde_json::json!({"chatId": chat_id, "messageId": message_id, "prompt": prompt}),
                std::time::Duration::from_secs(30),
            )
            .await;
            this.update(cx, |this, cx| {
                this.queue_busy = false;
                match result {
                    Ok(_) => {
                        // Only close the editor that saved; a stale one was
                        // already dismissed when its message left the queue.
                        if this
                            .queue_edit
                            .as_ref()
                            .is_some_and(|edit| edit.message_id == message_id)
                        {
                            this.queue_edit = None;
                        }
                    }
                    Err(error) => {
                        this.failure =
                            Some(t!("composer_input.queue.save_failed", error = error).into());
                        this.failure_key = Some(chat_id);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn cancel_queue_edit(&mut self, cx: &mut Context<Self>) {
        if self.queue_edit.take().is_some() {
            cx.notify();
        }
    }

    /// Remove a pending message. A stale action (the item already started)
    /// surfaces the engine's refusal instead of touching the active Turn.
    pub(super) fn delete_queued_message(&mut self, message_id: String, cx: &mut Context<Self>) {
        if self.queue_busy {
            return;
        }
        let chat_id = self.current_key.clone();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.queue_busy = true;
        cx.notify();
        self.queue_task = Some(cx.spawn(async move |this, cx| {
            let result = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                methods::DELETE_QUEUED_MESSAGE,
                serde_json::json!({"chatId": chat_id, "messageId": message_id}),
                std::time::Duration::from_secs(30),
            )
            .await;
            this.update(cx, |this, cx| {
                this.queue_busy = false;
                if let Err(error) = result {
                    this.failure =
                        Some(t!("composer_input.queue.delete_failed", error = error).into());
                    this.failure_key = Some(chat_id);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Resume the queue's automatic execution (ADR-attended-sends-run-through-a-paused-queue): lifts the pause
    /// and the single-run scope of an attended send, so parked work drains.
    pub(super) fn resume_queue(&mut self, cx: &mut Context<Self>) {
        if self.queue_busy {
            return;
        }
        let chat_id = self.current_key.clone();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.queue_busy = true;
        cx.notify();
        self.queue_task = Some(cx.spawn(async move |this, cx| {
            let result = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                methods::CONTINUE_MESSAGE_QUEUE,
                serde_json::json!({ "chatId": chat_id }),
                std::time::Duration::from_secs(30),
            )
            .await;
            this.update(cx, |this, cx| {
                this.queue_busy = false;
                if let Err(error) = result {
                    this.failure =
                        Some(t!("composer_input.queue.resume_failed", error = error).into());
                    this.failure_key = Some(chat_id);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn render_message_queue(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(queue) = self.state.read(cx).message_queue.clone() else {
            self.queue_pending_since = None;
            self.queue_pending_grace_task = None;
            return div().into_any_element();
        };
        // A stale editor (its message started or was removed elsewhere) is
        // dismissed only when it holds no unsaved text; an edited one stays
        // open so Save surfaces the engine's "already executing" refusal
        // instead of the edit being silently dropped.
        if let Some(edit) = self.queue_edit.as_ref() {
            let still_pending = queue
                .pending
                .iter()
                .any(|item| item.message_id == edit.message_id);
            let untouched = edit.input.read(cx).text() == edit.original
                && edit.references == edit.original_references;
            if !still_pending && untouched {
                self.queue_edit = None;
            }
        }
        if queue.pending.is_empty() && queue.error.is_none() && !queue_resume_visible(&queue) {
            self.queue_pending_since = None;
            self.queue_pending_grace_task = None;
            return div().into_any_element();
        }
        // The transient window: nothing is wrong and nothing is running —
        // the only content is work the driver is seconds away from
        // admitting. Hold the panel back for the grace period so an
        // ordinary send never flashes the queue panel; anything that
        // genuinely needs attention (pause, error, an executing Turn, a
        // parked refusal) renders immediately.
        let settled = queue.paused
            || queue.error.is_some()
            || queue.active_message_id.is_some()
            || queue.pending.iter().any(|item| item.error.is_some());
        if settled {
            self.queue_pending_since = None;
            self.queue_pending_grace_task = None;
        } else {
            match self.queue_pending_since {
                None => {
                    self.queue_pending_since = Some(Instant::now());
                    self.queue_pending_grace_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(QUEUE_PENDING_GRACE).await;
                        this.update(cx, |_, cx| cx.notify()).ok();
                    }));
                    return div().into_any_element();
                }
                Some(since) if since.elapsed() < QUEUE_PENDING_GRACE => {
                    return div().into_any_element();
                }
                Some(_) => {}
            }
        }
        if let Some(edit) = self.queue_edit.as_mut()
            && std::mem::take(&mut edit.focus_pending)
        {
            let handle = edit.input.focus_handle(cx);
            window.focus(&handle, cx);
        }
        let theme = Theme::of(cx);
        let pending = queue.pending.clone();
        let count = pending.len();
        let editing_id = self.queue_edit.as_ref().map(|edit| edit.message_id.clone());
        // uniform_list's item closure sees only `&mut App`, so row handlers
        // dispatch through the composer's weak handle instead of a listener.
        let composer = cx.weak_entity();
        // The header's Resume control dispatches the same way; the list
        // closure consumes the first handle.
        let header_composer = composer.clone();
        // The editor renders inline in its own row; the entity is cloned in so
        // the closure can hand it to that row.
        let edit_input = self.queue_edit.as_ref().map(|edit| edit.input.clone());
        // The open edit's attachments render as a removable chip strip above
        // the list (one edit exists at a time); removal is session-local
        // until Save.
        let edit_refs = self
            .queue_edit
            .as_ref()
            .filter(|edit| !edit.references.is_empty())
            .map(|edit| edit.references.clone());
        let error = queue
            .error
            .clone()
            .or_else(|| pending.first().and_then(|item| item.error.clone()));
        // Only a pause names itself: the rows below already show what is
        // waiting, and nothing else about a running queue needs a header.
        let list_visible = count > 0;
        let error_visible = error.is_some();
        let chips_visible = edit_refs.is_some();
        let body_present = list_visible || error_visible || chips_visible;
        // The list viewport; rows beyond the cap scroll inside `uniform_list`.
        let list_content_height = if list_visible {
            30.0 * count as f32 + 8.0
        } else {
            0.0
        };
        let list_height = list_content_height.min(QUEUE_LIST_MAX_HEIGHT);
        let body = if body_present {
            let mut content = div().w_full().min_w_0().flex().flex_col().gap_2();
            if let Some(refs) = edit_refs.as_ref() {
                // One clipped row: chip labels truncate at the shared cap,
                // so an overflowing count clips instead of reflowing the
                // list's fixed-height rows.
                let mut strip = div()
                    .w_full()
                    .min_w_0()
                    .h(px(crate::badges::BADGE_HEIGHT))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .pl(px(12.0));
                for (cix, reference) in refs.iter().enumerate() {
                    let path = reference.path.clone();
                    strip = strip.child(crate::badges::render_removable_ref(
                        ("queue-edit-ref", cix),
                        ("queue-edit-ref-remove", cix),
                        reference,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.remove_queue_edit_reference(&path, cx);
                        }),
                    ));
                }
                content = content.child(strip);
            }
            if list_visible {
                content = content.child(
                    gpui::uniform_list("pending-messages", count, move |range, _, cx| {
                        let theme = Theme::of(cx);
                        range
                            .map(|ix| {
                                let item = &pending[ix];
                                // Typed rows (ticket 04): the command kind
                                // leads, never a raw slash directive. The
                                // prompt text rides verbatim — inline skill
                                // mentions included (ADR-skill-invocation-is-an-inline-mention) — but the
                                // appended path list leaves the title: it
                                // collapses to a paperclip + basenames, the
                                // same projection the transcript applies to
                                // sent bubbles.
                                let (title, references) = split_pending_prompt(item)
                                    .unwrap_or_else(|| ("/compact".to_string(), Vec::new()));
                                let first_goal_run = first_goal_run(item);
                                let title = if first_goal_run {
                                    crate::badges::split(&title).0
                                } else {
                                    title
                                };
                                // A `/goal` arming or `/workflow` send queues
                                // the text plus a marker line: the row shows
                                // the text only, like its sent bubble.
                                let title = crate::goal::strip_block(&title)
                                    .or_else(|| crate::workflow::strip_block(&title))
                                    .unwrap_or(title);
                                // A goal continuation (ADR-goal-mode-verified-loop-at-turn-settle) reads as the
                                // loop's round, never its machine prompt — the
                                // transcript's loop-row projection.
                                let goal_round = item.goal_round;
                                let goal_reason = item.goal_reason.clone();
                                let editing =
                                    editing_id.as_deref() == Some(item.message_id.as_str());
                                let row = div()
                                    .id(gpui::SharedString::from(item.message_id.clone()))
                                    .h(px(30.0))
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .pr(px(6.0))
                                    .text_size(crate::typography::ui_rems(12.5))
                                    .when(!editing, |el| el.hover(|el| el.bg(theme.glass_hover())))
                                    .when(editing, |el| {
                                        el.bg(theme.glass_hover()).on_key_down({
                                            let composer = composer.clone();
                                            move |event: &KeyDownEvent, _, cx| {
                                                // Escape cancels the edit; it
                                                // must never reach the shell's
                                                // Turn-interrupt binding.
                                                if event.keystroke.key == "escape" {
                                                    cx.stop_propagation();
                                                    composer
                                                        .update(cx, |this, cx| {
                                                            this.cancel_queue_edit(cx)
                                                        })
                                                        .ok();
                                                }
                                            }
                                        })
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .pl(px(12.0))
                                            // Editing swaps the row's title
                                            // for a borderless inline input;
                                            // the attachments sit in the chip
                                            // strip above the list.
                                            .when(editing, |el| {
                                                el.when_some(edit_input.clone(), |el, input| {
                                                    el.child(div().w_full().min_w_0().child(input))
                                                })
                                            })
                                            .when(!editing, |el| {
                                                let mut cell = div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.0));
                                                if let Some(round) = goal_round.as_ref() {
                                                    return el.child(
                                                        cell.child(
                                                            crate::icons::icon(
                                                                crate::icons::TARGET,
                                                            )
                                                            .size(px(12.0))
                                                            .flex_none()
                                                            .text_color(theme.text_muted),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_none()
                                                                .text_color(theme.text)
                                                                .child(crate::goal::round_label(
                                                                    round,
                                                                )),
                                                        )
                                                        .when(!goal_reason.is_empty(), |cell| {
                                                            cell.child(
                                                                div()
                                                                    .min_w_0()
                                                                    .flex_shrink(1.0)
                                                                    .truncate()
                                                                    .text_color(theme.text_muted)
                                                                    .child(goal_reason.clone()),
                                                            )
                                                        }),
                                                    );
                                                }
                                                if first_goal_run || !references.is_empty() {
                                                    cell = cell.child(
                                                        crate::icons::icon(if first_goal_run {
                                                            crate::icons::TARGET
                                                        } else {
                                                            crate::icons::PAPERCLIP
                                                        })
                                                        .size(px(12.0))
                                                        .flex_none()
                                                        .text_color(theme.text_muted),
                                                    );
                                                }
                                                // A references-only message's
                                                // title IS the attachments.
                                                let body = if title.is_empty() {
                                                    crate::path_refs::reference_summary(
                                                        &references,
                                                        usize::MAX,
                                                    )
                                                } else {
                                                    title.clone()
                                                };
                                                cell = cell.child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_shrink(1.0)
                                                        .truncate()
                                                        .text_color(theme.text)
                                                        .child(body),
                                                );
                                                // Beside a non-empty body the
                                                // attachments collapse to a
                                                // muted tail that never
                                                // truncates away.
                                                if !references.is_empty() && !title.is_empty() {
                                                    cell = cell.child(
                                                        div()
                                                            .flex_none()
                                                            .text_color(theme.text_faint)
                                                            .child(
                                                                crate::path_refs::reference_summary(
                                                                    &references,
                                                                    1,
                                                                ),
                                                            ),
                                                    );
                                                }
                                                el.child(cell)
                                            }),
                                    );
                                // The editing row's affordances: Enter saves,
                                // Escape cancels, plus explicit confirm /
                                // cancel icons on the right.
                                if editing {
                                    return row.child(
                                        div()
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .gap(px(2.0))
                                            .child(queue_row_action(
                                                format!("queue-save-{}", item.message_id),
                                                t!("composer_input.queue.save_aria"),
                                                crate::icons::CHECK,
                                                theme.glass_hover(),
                                                theme.text_muted,
                                                {
                                                    let composer = composer.clone();
                                                    move |_, _, cx| {
                                                        composer
                                                            .update(cx, |this, cx| {
                                                                cx.stop_propagation();
                                                                this.save_queue_edit(cx);
                                                            })
                                                            .ok();
                                                    }
                                                },
                                            ))
                                            .child(queue_row_action(
                                                format!("queue-cancel-{}", item.message_id),
                                                t!("composer_input.queue.cancel_aria"),
                                                crate::icons::CLOSE,
                                                theme.glass_hover(),
                                                theme.text_muted,
                                                {
                                                    let composer = composer.clone();
                                                    move |_, _, cx| {
                                                        composer
                                                            .update(cx, |this, cx| {
                                                                this.cancel_queue_edit(cx)
                                                            })
                                                            .ok();
                                                    }
                                                },
                                            )),
                                    );
                                }
                                let delete = queue_row_action(
                                    format!("queue-delete-{}", item.message_id),
                                    if item.goal_continuation {
                                        t!("composer_input.queue.delete_goal_aria")
                                    } else {
                                        t!("composer_input.queue.delete_aria")
                                    },
                                    crate::icons::TRASH_BIN_MINIMALISTIC,
                                    theme.glass_hover(),
                                    theme.text_muted,
                                    {
                                        let composer = composer.clone();
                                        let message_id = item.message_id.clone();
                                        move |_, _, cx| {
                                            composer
                                                .update(cx, |this, cx| {
                                                    this.delete_queued_message(
                                                        message_id.clone(),
                                                        cx,
                                                    )
                                                })
                                                .ok();
                                        }
                                    },
                                );
                                // A pending Compaction executes strictly in
                                // order: delete is its only action.
                                if item.kind == holt_proto::PendingKind::Compact {
                                    return row.child(
                                        div()
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .gap(px(2.0))
                                            .child(delete),
                                    );
                                }
                                row.child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(2.0))
                                        .child(queue_row_action(
                                            format!("queue-run-{}", item.message_id),
                                            t!("composer_input.queue.run_now_aria"),
                                            crate::icons::ARROW_RIGHT,
                                            theme.glass_hover(),
                                            theme.text_muted,
                                            {
                                                let composer = composer.clone();
                                                let message_id = item.message_id.clone();
                                                move |_, _, cx| {
                                                    composer
                                                        .update(cx, |this, cx| {
                                                            this.run_queue_now(
                                                                message_id.clone(),
                                                                cx,
                                                            )
                                                        })
                                                        .ok();
                                                }
                                            },
                                        ))
                                        .when(!first_goal_run, |el| {
                                            el.child(queue_row_action(
                                                format!("queue-edit-{}", item.message_id),
                                                t!("composer_input.queue.edit_aria"),
                                                crate::icons::PEN,
                                                theme.glass_hover(),
                                                theme.text_muted,
                                                {
                                                    let composer = composer.clone();
                                                    let message_id = item.message_id.clone();
                                                    move |_, _, cx| {
                                                        composer
                                                            .update(cx, |this, cx| {
                                                                this.open_queue_edit(
                                                                    &message_id,
                                                                    cx,
                                                                )
                                                            })
                                                            .ok();
                                                    }
                                                },
                                            ))
                                        })
                                        .child(delete),
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                    .h(px(list_height))
                    .max_h(px(QUEUE_LIST_MAX_HEIGHT))
                    .w_full()
                    .min_w_0()
                    .occlude(),
                );
            }
            if let Some(error) = error.as_ref() {
                content = content.child(
                    div()
                        .min_w_0()
                        .text_color(theme.danger)
                        .child(error.clone()),
                );
            }
            content.into_any_element()
        } else {
            div().into_any_element()
        };
        div()
            .id("message-queue")
            .w_full()
            .min_w_0()
            // This is an overlay above the transcript, so it must paint an
            // opaque surface; otherwise transcript text remains visible
            // through the queue rows.
            .bg(theme.bg)
            .border_1()
            .border_b_0()
            .border_color(theme.border)
            .rounded_tl(px(12.0))
            .rounded_tr(px(12.0))
            .px_2()
            .py_1()
            .flex()
            .flex_col()
            .gap_2()
            .text_size(crate::typography::ui_rems(12.0))
            // A pause is the one state that names itself, so it is the only
            // state with a header: the label plus the Resume control. An
            // unpaused queue is just its rows — nothing to fold away.
            .when(queue.paused, |el| {
                el.child(
                    div()
                        .id("message-queue-header")
                        .debug_selector(|| "message-queue-header".into())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px(px(4.0))
                        .py(px(2.0))
                        .child(
                            div()
                                .debug_selector(|| "message-queue-label".into())
                                .text_color(theme.text_muted)
                                .child(t!("composer_input.queue.paused")),
                        )
                        // Shown when the queue is paused with work waiting.
                        .when(queue_resume_visible(&queue), |el| {
                            el.child(
                                queue_row_action(
                                    "queue-resume".into(),
                                    t!("composer_input.queue.resume_aria"),
                                    crate::icons::ARROW_RIGHT,
                                    theme.glass_hover(),
                                    theme.text_muted,
                                    {
                                        let composer = header_composer.clone();
                                        move |_, _, cx| {
                                            composer
                                                .update(cx, |this, cx| this.resume_queue(cx))
                                                .ok();
                                        }
                                    },
                                )
                                .debug_selector(|| "queue-resume".into()),
                            )
                        }),
                )
            })
            .child(body)
            .into_any_element()
    }
}

/// One 26px icon button in a pending row (edit / delete). `on_click` runs
/// with `&mut App`; row handlers dispatch through the composer's weak handle.
fn queue_row_action(
    id: String,
    label: Cow<'static, str>,
    icon_path: &'static str,
    hover_bg: gpui::Hsla,
    icon_color: gpui::Hsla,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(gpui::SharedString::from(id))
        .role(gpui::Role::Button)
        .aria_label(label)
        .focusable()
        .size(px(26.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(Theme::CONTROL_RADIUS))
        .cursor_pointer()
        .hover(move |el| el.bg(hover_bg))
        .on_click(on_click)
        .child(
            crate::icons::icon(icon_path)
                .size(px(14.0))
                .text_color(icon_color),
        )
}

/// The editable prompt pieces of a pending item: the lifted body and
/// references for ordinary/skill items (ADR-skill-invocation-is-an-inline-mention); `None` for a pending
/// Compaction, which has no editable field — its row shows the fixed
/// directive title instead.
fn split_pending_prompt(
    item: &holt_proto::PendingMessage,
) -> Option<(String, Vec<crate::path_refs::SentReference>)> {
    match item.kind {
        // Pending Skill items no longer exist (load-time migration,
        // ADR-skill-invocation-is-an-inline-mention); the arm stays for the enum.
        holt_proto::PendingKind::Ordinary | holt_proto::PendingKind::Skill => Some(
            crate::path_refs::split_sent_references(&item.request.prompt),
        ),
        holt_proto::PendingKind::Compact => None,
    }
}

fn first_goal_run(item: &holt_proto::PendingMessage) -> bool {
    // Ordinary work inherits the active goal's generation; only the
    // engine-marked continuation with no round is the opening Goal Run.
    item.goal_continuation && item.goal_generation.is_some() && item.goal_round.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;

    #[gpui::test]
    fn deleting_the_last_pending_item_hides_a_paused_queue(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|_, cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let composer = cx.new(|cx| Composer::new(state.clone(), cx));
        let queue: holt_proto::MessageQueue = serde_json::from_value(serde_json::json!({
            "pending": [{
                "messageId": "compact-1", "kind": "compact", "submittedAt": 0,
                "request": {
                    "prompt": "", "provider": "openai", "model": "openai/gpt-5.4",
                    "cwd": "/tmp"
                },
                "error": "There is nothing to compact"
            }],
            "paused": true
        }))
        .unwrap();
        state.update(cx, |state, _| state.message_queue = Some(queue));
        let height = std::rc::Rc::new(std::cell::Cell::new(px(0.0)));
        struct QueueView {
            composer: Entity<Composer>,
            height: std::rc::Rc<std::cell::Cell<gpui::Pixels>>,
        }
        impl Render for QueueView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let height = self.height.clone();
                div()
                    .relative()
                    .w(px(600.0))
                    .child(
                        self.composer
                            .update(cx, |this, cx| this.render_message_queue(window, cx)),
                    )
                    .child(
                        gpui::canvas(
                            |_, _, _| (),
                            move |bounds, _, _, _| height.set(bounds.size.height),
                        )
                        .absolute()
                        .inset_0(),
                    )
            }
        }
        let view = cx.new(|_| QueueView {
            composer,
            height: height.clone(),
        });
        let draw_height = |cx: &mut gpui::VisualTestContext| {
            cx.draw(
                gpui::point(px(0.0), px(0.0)),
                gpui::size(px(600.0), px(400.0)),
                |_, _| view.clone().into_any_element(),
            );
        };
        draw_height(cx);
        assert!(height.get() > px(0.0));
        state.update(cx, |state, _| {
            state.message_queue.as_mut().unwrap().pending.clear()
        });
        draw_height(cx);
        assert_eq!(
            height.get(),
            px(0.0),
            "empty paused queue still occupies space"
        );
    }

    /// The queue is not collapsible: unpaused, it is just its rows — no header,
    /// no toggle above them. A pause is the one state that names itself, and
    /// its header is the label with the Resume control pinned to the right
    /// edge.
    #[gpui::test]
    fn an_unpaused_queue_is_rows_only_and_a_pause_adds_its_header(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let height = std::rc::Rc::new(std::cell::Cell::new(px(0.0)));

        struct QueueView {
            composer: Entity<Composer>,
            height: std::rc::Rc<std::cell::Cell<gpui::Pixels>>,
        }

        impl Render for QueueView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let height = self.height.clone();
                div().size_full().child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .child(
                            div()
                                .relative()
                                .child(
                                    self.composer.update(cx, |this, cx| {
                                        this.render_message_queue(window, cx)
                                    }),
                                )
                                .child(
                                    gpui::canvas(
                                        |_, _, _| (),
                                        move |bounds, _, _, _| height.set(bounds.size.height),
                                    )
                                    .absolute()
                                    .inset_0(),
                                ),
                        ),
                )
            }
        }

        let state = cx.new(|_| AppState::new());
        let (view, visual) = cx.add_window_view(|_window, cx| QueueView {
            composer: cx.new(|cx| Composer::new(state.clone(), cx)),
            height: height.clone(),
        });
        // A Turn holds the channel while one more message waits.
        visual.update(|_, cx| {
            state.update(cx, |state, _| {
                state.message_queue = Some(
                    serde_json::from_value(serde_json::json!({
                        "pending": [{
                            "messageId": "m-1", "kind": "ordinary", "submittedAt": 0,
                            "request": {
                                "prompt": "hello", "provider": "openai",
                                "model": "openai/gpt-5.4", "cwd": "/tmp"
                            },
                        }],
                        "paused": false,
                        "activeMessageId": "m-0"
                    }))
                    .unwrap(),
                );
            })
        });
        // Force the first frame: a window only paints after a notify.
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        // The panel is on screen for its rows alone.
        assert!(height.get() > px(0.0), "the pending row keeps the panel up");
        assert!(
            visual.debug_bounds("message-queue-header").is_none(),
            "an unpaused queue renders no header"
        );
        assert!(
            visual.debug_bounds("queue-resume").is_none(),
            "a running queue has nothing to resume"
        );

        // A pause is the one state the header names.
        visual.update(|_, cx| {
            state.update(cx, |state, _| {
                state.message_queue.as_mut().unwrap().paused = true;
            })
        });
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        let header = visual
            .debug_bounds("message-queue-header")
            .expect("a paused queue renders its header");
        let label = visual
            .debug_bounds("message-queue-label")
            .expect("a paused queue is labelled");
        let resume = visual
            .debug_bounds("queue-resume")
            .expect("the paused header carries Resume");
        assert!(label.left() > header.left() && label.right() < resume.left());
        // Only the header's 4px inline padding separates the two right edges.
        assert_eq!(
            resume.right(),
            header.right() - px(4.0),
            "Resume stays at the right edge"
        );
    }

    #[gpui::test]
    fn the_queue_editor_edits_the_body_not_the_path_trailer(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|_, cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let composer = cx.new(|cx| Composer::new(state.clone(), cx));
        let queue: holt_proto::MessageQueue = serde_json::from_value(serde_json::json!({
            "pending": [{
                "messageId": "m-1", "kind": "ordinary", "submittedAt": 0,
                "request": {
                    "prompt": "look at this\n\nReferenced paths:\n- \"/abs/a.png\"\n- \"/abs/dir/\"",
                    "provider": "openai", "model": "openai/gpt-5.4", "cwd": "/tmp"
                },
            }],
            "paused": true
        }))
        .unwrap();
        state.update(cx, |state, _| state.message_queue = Some(queue));
        composer.update(cx, |this, cx| this.open_queue_edit("m-1", cx));
        composer.update(cx, |this, cx| {
            let edit = this.queue_edit.as_ref().expect("editor opens");
            // The raw transport never enters the editing text; the lifted
            // references ride the edit session for the save-time re-append.
            assert_eq!(edit.input.read(cx).text(), "look at this");
            assert_eq!(edit.original, "look at this");
            assert_eq!(edit.references.len(), 2);
            assert_eq!(edit.references[0].path, "/abs/a.png");
            assert!(edit.references[1].is_dir);
        });
        // Chip removal is session-local and survives for the re-append.
        composer.update(cx, |this, cx| {
            this.remove_queue_edit_reference("/abs/a.png", cx);
            let edit = this.queue_edit.as_ref().unwrap();
            assert_eq!(edit.references.len(), 1);
            assert_eq!(edit.references[0].path, "/abs/dir/");
            assert_eq!(edit.original_references.len(), 2);
            // A removal-only edit counts as touched, so the stale-dismissal
            // path keeps the editor open.
            assert_ne!(edit.references, edit.original_references);
        });
    }

    #[test]
    fn the_resume_control_shows_when_paused_with_work_waiting() {
        let queue = |paused: bool, prompts: &[&str]| -> holt_proto::MessageQueue {
            serde_json::from_value(serde_json::json!({
                "pending": prompts.iter().map(|p| serde_json::json!({
                    "messageId": format!("m-{p}"), "kind": "ordinary", "submittedAt": 0,
                    "request": {
                        "prompt": p, "provider": "openai", "model": "openai/gpt-5.4",
                        "cwd": "/tmp"
                    },
                })).collect::<Vec<_>>(),
                "paused": paused,
            }))
            .unwrap()
        };
        assert!(queue_resume_visible(&queue(true, &["a"])));
        assert!(
            !queue_resume_visible(&queue(false, &["a"])),
            "a running queue has nothing to resume"
        );
        assert!(
            !queue_resume_visible(&queue(true, &[])),
            "nothing parked: no control"
        );
    }

    #[test]
    fn paused_empty_queue_can_continue_before_goal_resume() {
        let parked = holt_proto::MessageQueue {
            paused: true,
            goal_activity: Some(holt_proto::GoalActivity {
                generation: Some("parked".into()),
                phase: holt_proto::GoalActivityPhase::Paused,
            }),
            ..Default::default()
        };
        assert!(queue_resume_visible(&parked));
    }

    #[gpui::test]
    fn an_ordinary_pending_message_with_a_goal_generation_stays_editable(
        cx: &mut gpui::TestAppContext,
    ) {
        let cx = cx.add_empty_window();
        cx.update(|_, cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let composer = cx.new(|cx| Composer::new(state.clone(), cx));
        state.update(cx, |state, _| {
            state.message_queue = Some(
                serde_json::from_value(serde_json::json!({
                    "pending": [{
                        "messageId": "ordinary-goal-context", "kind": "ordinary", "submittedAt": 0,
                        "goalGeneration": "goal-1",
                        "request": {
                            "prompt": "ordinary queued message", "provider": "openai",
                            "model": "openai/gpt-5.4", "cwd": "/tmp"
                        },
                    }],
                    "paused": true
                }))
                .unwrap(),
            );
        });
        composer.update(cx, |this, cx| {
            this.open_queue_edit("ordinary-goal-context", cx)
        });
        composer.update(cx, |this, _| assert!(this.queue_edit.is_some()));
    }

    #[test]
    fn only_a_goal_continuation_without_a_round_is_the_first_goal_run() {
        let item = |continuation| {
            serde_json::from_value(serde_json::json!({
                "messageId": "m-goal", "kind": "ordinary", "submittedAt": 0,
                "goalGeneration": "goal-1", "goalContinuation": continuation,
                "request": {
                    "prompt": "message", "provider": "openai",
                    "model": "openai/gpt-5.4", "cwd": "/tmp"
                },
            }))
            .unwrap()
        };
        assert!(
            !first_goal_run(&item(false)),
            "ordinary work can carry the active goal's generation"
        );
        assert!(first_goal_run(&item(true)));
    }
}
