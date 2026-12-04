//! Presentation and commands for the selected chat's engine-owned queue.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use gpui::{Context, Entity, Focusable, KeyDownEvent, Subscription, Window, div, prelude::*, px};
use holt_rpc::methods;

use super::layout::INPUT_LINE_HEIGHT;
use super::{Composer, ComposerInput, ComposerInputEvent};
use crate::i18n::t;
use crate::motion::{self, AnimationExt as _};
use crate::theme::Theme;

/// Grace period after [`motion::COLLAPSE`] ends during which the tween is
/// still considered animating. One frame's slack so a missed render near the
/// deadline doesn't drop the `with_animation` wrapper (next paint would
/// otherwise snap to the post-tween target without the easing curve).
const QUEUE_DISCLOSURE_TWEEN_GRACE: Duration = Duration::from_millis(120);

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

/// Interruptible height tween for the queue's expand/collapse body — the same
/// recipe as the shell sidebar disclosure (shell/spaces.rs). `epoch` bumps on
/// every toggle so the element-id-keyed `with_animation` clock remounts; a
/// mid-flight reversal captures the current interpolated height as the new
/// `from`, so the user never sees a snap when they click again.
#[derive(Clone, Copy)]
pub(super) struct QueueDisclosureMotion {
    pub(super) epoch: u64,
    pub(super) from: f32,
    pub(super) to: f32,
    started: Instant,
}

impl QueueDisclosureMotion {
    fn new(epoch: u64, from: f32, to: f32) -> Self {
        Self {
            epoch,
            from,
            to,
            started: Instant::now(),
        }
    }

    fn current(self) -> f32 {
        let total = motion::COLLAPSE.total().as_secs_f32();
        let raw = if total > 0.0 {
            self.started.elapsed().as_secs_f32() / total
        } else {
            1.0
        };
        motion::lerp(self.from, self.to, motion::COLLAPSE.progress(raw))
    }

    fn animating(self) -> bool {
        self.started.elapsed() < motion::COLLAPSE.total() + QUEUE_DISCLOSURE_TWEEN_GRACE
    }
}

impl Composer {
    /// Begin (or reverse) the queue body's expand/collapse tween. Captures the
    /// current interpolated height as the new `from` if a tween is already in
    /// flight, otherwise starts from `resting_height`. Mirrors
    /// [`crate::shell::Shell::begin_sidebar_disclosure_motion`].
    pub(super) fn begin_queue_disclosure_motion(
        &mut self,
        resting_height: f32,
        target_height: f32,
    ) {
        let previous = self.queue_motion;
        let from = previous
            .filter(|motion| motion.animating())
            .map(QueueDisclosureMotion::current)
            .unwrap_or(resting_height);
        let epoch = previous.map_or(1, |motion| motion.epoch + 1);
        self.queue_motion = Some(QueueDisclosureMotion::new(epoch, from, target_height));
    }
}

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
        self.queue_expanded = true;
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
        // waiting, and nothing else about a running queue needs a label.
        let header = queue
            .paused
            .then(|| t!("composer_input.queue.paused_count", count = count));
        let expanded = self.queue_expanded;
        // Body height for the expand/collapse tween: the list viewport (the
        // rows beyond the cap scroll inside `uniform_list`) plus the error
        // line, with a single `gap_2` (8px) between them when both are
        // mounted. Captured by the toggle handlers below so the tween starts
        // from the height the user actually saw when they clicked.
        let list_visible = count > 0;
        let error_visible = error.is_some();
        let chips_visible = edit_refs.is_some();
        let body_present = list_visible || error_visible || chips_visible;
        let list_content_height = if list_visible {
            30.0 * count as f32 + 8.0
        } else {
            0.0
        };
        let list_height = list_content_height.min(QUEUE_LIST_MAX_HEIGHT);
        // Single-line body text at the queue's 12px type size.
        const QUEUE_ERROR_LINE_HEIGHT: f32 = 22.0;
        const QUEUE_INTER_GAP: f32 = 8.0;
        let error_height = if error_visible {
            QUEUE_ERROR_LINE_HEIGHT
        } else {
            0.0
        };
        let chips_height = if chips_visible {
            crate::badges::BADGE_HEIGHT
        } else {
            0.0
        };
        // One gap_2 per pair of mounted sections (chips / list / error).
        let sections = list_visible as usize + error_visible as usize + chips_visible as usize;
        let gaps = sections.saturating_sub(1) as f32 * QUEUE_INTER_GAP;
        let body_height = chips_height + list_height + error_height + gaps;
        let target_body_height = if expanded { body_height } else { 0.0 };
        let body = if body_present {
            // Always mounted during the tween (the frame's `overflow_hidden`
            // + animated height clip the content). When `body_height` is 0
            // (no list, no error) we wouldn't reach this — `body_present`
            // gates it.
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
            // Frame clips the always-mounted body; the tween interpolates
            // its height between 0 and `body_height`, with a soft opacity
            // ramp and a 2px top lift for the "settling into place" feel.
            let frame = div()
                .w_full()
                .min_w_0()
                .flex_none()
                .overflow_hidden()
                .child(content);
            let tween = self.queue_motion.filter(|m| m.animating());
            let rendered: gpui::AnyElement = if let Some(tween) = tween {
                let epoch = tween.epoch;
                let from = tween.from;
                let to = tween.to;
                let denom = body_height.max(1.0);
                frame
                    .with_animation(
                        gpui::SharedString::from(format!("queue-body-{epoch}")),
                        motion::COLLAPSE.animation(),
                        move |el, t| {
                            let h = motion::lerp(from, to, t);
                            let reveal = (h / denom).clamp(0.0, 1.0);
                            el.h(px(h))
                                .opacity(0.4 + 0.6 * reveal)
                                .relative()
                                .top(px(-2.0 * (1.0 - reveal)))
                        },
                    )
                    .into_any_element()
            } else {
                frame.h(px(target_body_height)).into_any_element()
            };
            rendered
        } else {
            div().into_any_element()
        };
        // The toggle handlers capture `body_height` from the render closure
        // so the tween starts from the height the user actually saw.
        let click_toggle = cx.listener(move |this, _, _, cx| {
            let was_expanded = this.queue_expanded;
            let from = if was_expanded { body_height } else { 0.0 };
            let to = if was_expanded { 0.0 } else { body_height };
            this.queue_expanded = !was_expanded;
            this.begin_queue_disclosure_motion(from, to);
            cx.notify();
        });
        let key_toggle = cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                let was_expanded = this.queue_expanded;
                let from = if was_expanded { body_height } else { 0.0 };
                let to = if was_expanded { 0.0 } else { body_height };
                this.queue_expanded = !was_expanded;
                this.begin_queue_disclosure_motion(from, to);
                cx.notify();
            }
        });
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
            .child(
                div()
                    .id("message-queue-header")
                    .debug_selector(|| "message-queue-header".into())
                    .role(gpui::Role::Button)
                    .aria_label(if expanded {
                        t!("composer_input.queue.collapse_aria")
                    } else {
                        t!("composer_input.queue.expand_aria")
                    })
                    .focusable()
                    .flex()
                    .items_center()
                    .justify_between()
                    // `justify_between` sends a lone child to the left edge, so a
                    // header without a label pins its controls to the right.
                    .when(header.is_none(), |el| el.justify_end())
                    .gap_2()
                    .px(px(4.0))
                    .py(px(2.0))
                    .when_some(header, |el, header| {
                        el.child(
                            div()
                                .debug_selector(|| "message-queue-label".into())
                                .text_color(theme.text_muted)
                                .child(header),
                        )
                    })
                    // When the queue is paused with work waiting, the header carries the
                    // Resume control; it stops propagation so the header's own
                    // collapse toggle does not fire.
                    .child(
                        div()
                            .debug_selector(|| "message-queue-toggle".into())
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .when(queue_resume_visible(&queue), |el| {
                                el.child(queue_row_action(
                                    "queue-resume".into(),
                                    t!("composer_input.queue.resume_aria"),
                                    crate::icons::ARROW_RIGHT,
                                    theme.glass_hover(),
                                    theme.text_muted,
                                    {
                                        let composer = header_composer.clone();
                                        move |_, _, cx| {
                                            cx.stop_propagation();
                                            composer
                                                .update(cx, |this, cx| this.resume_queue(cx))
                                                .ok();
                                        }
                                    },
                                ))
                            })
                            .child(
                                crate::icons::icon(if expanded {
                                    crate::icons::ALT_ARROW_DOWN
                                } else {
                                    crate::icons::ALT_ARROW_RIGHT
                                })
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                            ),
                    )
                    .on_click(click_toggle)
                    .on_key_down(key_toggle),
            )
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

    /// The header names only a pause: unpaused, the rows already say what is
    /// waiting. With no label the controls are the header's lone child, and
    /// `justify_between` alone would swing them to its left edge.
    #[gpui::test]
    fn an_unpaused_queue_header_keeps_its_controls_at_the_right_edge(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.set_global(Theme::default()));

        struct QueueView {
            composer: Entity<Composer>,
        }

        impl Render for QueueView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .child(
                            self.composer
                                .update(cx, |this, cx| this.render_message_queue(window, cx)),
                        ),
                )
            }
        }

        let state = cx.new(|_| AppState::new());
        let (view, visual) = cx.add_window_view(|_window, cx| QueueView {
            composer: cx.new(|cx| Composer::new(state.clone(), cx)),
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

        let header = visual
            .debug_bounds("message-queue-header")
            .expect("the queue renders its header");
        let toggle = visual
            .debug_bounds("message-queue-toggle")
            .expect("the header keeps its toggle");
        assert!(
            visual.debug_bounds("message-queue-label").is_none(),
            "an unpaused queue is not labelled"
        );
        // Only the header's 4px inline padding separates the two right edges.
        assert_eq!(
            toggle.right(),
            header.right() - px(4.0),
            "the toggle stays at the right edge"
        );

        // A pause is the one state the header still names, and the toggle
        // does not move when the label returns beside it.
        visual.update(|_, cx| {
            state.update(cx, |state, _| {
                state.message_queue.as_mut().unwrap().paused = true;
            })
        });
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        let label = visual
            .debug_bounds("message-queue-label")
            .expect("a paused queue is labelled");
        let toggle = visual
            .debug_bounds("message-queue-toggle")
            .expect("the paused header keeps its toggle");
        let header = visual
            .debug_bounds("message-queue-header")
            .expect("the paused queue renders its header");
        assert_eq!(
            toggle.right(),
            header.right() - px(4.0),
            "the toggle stays at the right edge"
        );
        assert!(label.left() > header.left() && label.right() < toggle.left());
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

    #[test]
    fn queue_disclosure_motion_lands_exactly_on_its_target() {
        // Mirrors the sidebar disclosure test (shell/spaces.rs): once the
        // wall clock has passed the timeline + grace, `current()` snaps to
        // the target and `animating()` flips false — no leftover frames.
        let mut tween = QueueDisclosureMotion::new(1, 240.0, 0.0);
        tween.started = Instant::now() - motion::COLLAPSE.total().mul_f32(2.0);
        assert_eq!(tween.current(), 0.0);
        assert!(!tween.animating());
    }

    #[test]
    fn queue_disclosure_motion_reverses_without_a_snap() {
        // A second toggle mid-flight captures the current interpolated height
        // as the new `from`, so a half-expanded click that reverses lands on
        // the current visual height (no jump). The capture isn't bit-exact
        // because wall time advances between the two `current()` reads; a
        // sub-pixel tolerance is plenty for "no visible snap".
        let mut first = QueueDisclosureMotion::new(1, 0.0, 100.0);
        first.started = Instant::now() - motion::COLLAPSE.total().mul_f32(0.5);
        let mid = first.current();
        assert!(
            mid > 0.0 && mid < 100.0,
            "mid-flight value out of range: {mid}"
        );
        let previous = Some(first);
        let captured = previous
            .filter(|motion| motion.animating())
            .map(QueueDisclosureMotion::current)
            .unwrap_or(0.0);
        assert!(
            (captured - mid).abs() < 1.0,
            "reversal snap: {mid} vs {captured}"
        );
        // Critically: the captured height is still mid-flight (not at the
        // resting endpoint), so the reversal starts from where the user
        // sees the queue, not from 0 or 100.
        assert!(captured > 1.0 && captured < 99.0, "captured={captured}");
    }
}
