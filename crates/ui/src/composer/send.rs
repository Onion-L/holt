//! The send path: ordinary-message enqueue, direct slash commands,
//! durable-delivery retries, and Stop/interrupt.

use super::Composer;
use super::FailedSubmission;
use super::send_mode::{
    EscInterruptOutcome, SendButtonMode, composer_has_content, esc_interrupt_outcome,
    send_button_mode,
};

use std::borrow::Cow;
use std::time::{Duration, Instant};

use gpui::{App, Context, SharedString, div, prelude::*, px};

use holt_doc::SessionCommandPayload;
use holt_proto::RunRequest;
use holt_rpc::methods;

use super::ComposerEvent;

use crate::attachments;
use crate::i18n::t;
use crate::state::Indicator;
use crate::theme::Theme;

/// How long an armed Interrupt confirmation (CONTEXT.md) waits for the
/// confirming press before it lapses back to the normal button.
const INTERRUPT_ARM_RESET_MS: u64 = 2500;

/// The `/plan status` notice line from a `PlanModeState` reply. The
/// proposed plan's own card carries the per-proposal state in the
/// transcript; the notice is just the chat-level mode.
fn plan_status_notice(state: &serde_json::Value) -> Cow<'static, str> {
    if state["active"] == serde_json::json!(true) {
        t!("composer_input.notice.plan_status_on")
    } else {
        t!("composer_input.notice.plan_status_off")
    }
}

fn failure_restore_text(parsed: &super::slash::Parsed, typed: String) -> Option<String> {
    (!matches!(parsed, super::slash::Parsed::Compact)).then_some(typed)
}

pub(super) fn submission_error(method: &str, error: String) -> String {
    if method == methods::CREATE_GOAL {
        t!("composer_input.failure.goal_failed", error = error).into_owned()
    } else {
        t!("composer_input.failure.send_failed", error = error).into_owned()
    }
}

impl Composer {
    pub(super) fn run_live(&self, cx: &App) -> bool {
        let s = self.state.read(cx);
        let Some(chat_id) = s.selected_chat.as_deref() else {
            return false;
        };
        matches!(
            s.indicator_for(chat_id, chrono::Utc::now()),
            Indicator::Working | Indicator::AwaitingInput
        )
    }

    /// New-chat sends need a space row: transiently absent only before the
    /// first spaces frame lands (the engine's Home space guarantees one
    /// afterwards — ADR-home-space-for-project-less-chats). Existing chats carry their own space, so
    /// they always send.
    fn send_blocked(&self, cx: &App) -> bool {
        if self.pasting.get(&self.current_key).copied().unwrap_or(0) > 0 {
            return true;
        }
        if self.failed_submissions.contains_key(&self.current_key) {
            return true;
        }
        let state = self.state.read(cx);
        if state.selected_chat.is_some() {
            return self.sending || !self.pickers.read(cx).can_send(cx);
        }
        // New-chat canvas: needs a space row and a configured provider/model.
        self.sending || state.selected_space_row().is_none() || !self.pickers.read(cx).can_send(cx)
    }

    /// Whether the composer holds anything a send could carry — typed text,
    /// a staged path reference, or a diff comment. The send path, the
    /// button mode, and the submit path's no-content guard all read it.
    pub(super) fn has_content(&self, cx: &App) -> bool {
        composer_has_content(
            self.input.read(cx).text(),
            self.staged_refs().len(),
            self.staged_comments(cx).len(),
        )
    }

    pub(super) fn button_mode(&self, cx: &App) -> SendButtonMode {
        send_button_mode(self.run_live(cx), self.has_content(cx))
    }

    pub(super) fn on_submit(&mut self, cx: &mut Context<Self>) {
        self.finish_submit(false, false, cx);
    }

    /// Cmd-Enter. While a Turn is live this steers; otherwise it is an
    /// ordinary send. An empty draft stays inert, same as Enter.
    pub(super) fn on_submit_now(&mut self, cx: &mut Context<Self>) {
        self.finish_submit(true, false, cx);
    }

    /// Explicit queue entry (the Queue button on a live Turn, or Alt-Enter):
    /// always the old queue path, never the busy-time reply and never a
    /// steer.
    pub(super) fn on_submit_queue(&mut self, cx: &mut Context<Self>) {
        self.finish_submit(false, true, cx);
    }

    fn finish_submit(&mut self, immediate: bool, explicit_queue: bool, cx: &mut Context<Self>) {
        if self.approval_bar.is_some() {
            // Enter inside the approval bar's note row sends the typed
            // note with the kind's negative verdict (blank degrades
            // plainly).
            self.resolve_bar_note(cx);
            return;
        }
        if self.wizard.is_some() {
            // Enter inside the panel's free-text input submits the page.
            let typed = self.input.read(cx).text().trim().to_string();
            if let Some(w) = self.wizard.as_mut() {
                w.set_typed(typed);
            }
            self.wizard_advance(cx);
            return;
        }
        // Empty-composer Enter is INERT (user decision, post-verification):
        // it never arms, never confirms, never interrupts — the fall-through
        // below lands on submit_text's no-content guard. The keyboard stop
        // is Esc alone; Enter only submits or queues actual content.
        let text = self.input.read(cx).text().trim().to_string();
        self.queue_submission(text, immediate, explicit_queue, cx);
    }

    /// Submit text that may have come from the slash popup instead of the
    /// input. Keeping this separate lets commands such as `/compact` dispatch
    /// without briefly filling the composer first.
    pub(super) fn submit_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.queue_submission(text, false, false, cx);
    }

    fn queue_submission(
        &mut self,
        text: String,
        immediate: bool,
        explicit_queue: bool,
        cx: &mut Context<Self>,
    ) {
        if self.sending {
            return;
        }
        if self
            .failed_submissions
            .get(&self.current_key)
            .is_some_and(|failed| failed.text == text)
        {
            self.retry_submission(cx);
            return;
        }
        // Slash commands are handled by the composer itself (ADR-metadata-only-skill-advertising):
        // `/compact` with arguments never reaches the prompt path (ADR-compaction-is-not-a-turn
        // — it takes none). Skills are not a directive anymore (ADR-skill-invocation-is-an-inline-mention):
        // inline `$` mentions ride ordinary sends.
        // A skill switched off in Settings → Skills is refused even when
        // typed out in full — disabled means unusable, not just hidden.
        // (The check runs on the raw text, directive or not.)
        let disabled_hit = super::mentions::skill_mention_names(&text)
            .into_iter()
            .find(|name| crate::settings::current(cx).disabled_skills.contains(name));
        if let Some(name) = disabled_hit {
            self.failure = Some(t!("composer_input.failure.skill_disabled", name = name).into());
            self.failure_key = None;
            cx.notify();
            return;
        }
        // `/side` is intercepted only where the engine answered for this
        // chat's task list (task 14): an old backend — or one nothing has
        // been heard from yet — leaves the text an ordinary message
        // (§3.8: 旧后端不支持时…保留原聊天行为).
        let parsed = match super::slash::parse(&text) {
            super::slash::Parsed::Side(_) if !self.side_offered(cx) => super::slash::Parsed::Plain,
            other => other,
        };
        match parsed {
            // Never the queue, never Steer, never a script command: the
            // shell opens the draft and the directive goes with it.
            super::slash::Parsed::Side(content) => {
                self.open_side_chat(text.clone(), content, cx);
                return;
            }
            super::slash::Parsed::MalformedCompact => {
                self.failure = Some(t!("composer_input.failure.usage_compact").into());
                self.failure_key = None;
                cx.notify();
                return;
            }
            super::slash::Parsed::MalformedInit => {
                self.failure = Some(t!("composer_input.failure.usage_init").into());
                self.failure_key = None;
                cx.notify();
                return;
            }
            // `/init` bootstraps a repository's AGENTS.md; the Home space
            // has no repository to bootstrap (ADR-home-space-for-project-less-chats).
            super::slash::Parsed::Init if self.state.read(cx).target_in_home_space() => {
                self.failure = Some(t!("composer_input.failure.init_needs_project").into());
                self.failure_key = None;
                cx.notify();
                return;
            }
            // The /plan mode-only forms dispatch themselves (ADR-plan-mode-is-an-independent-approval-checkpoint).
            // They send no message, so they never reach the send path —
            // a draft chat has nothing to enter or query yet.
            super::slash::Parsed::Plan { action } => match action {
                super::slash::PlanAction::Enter => {
                    self.pickers.update(cx, |pickers, cx| {
                        pickers.provider_mode_draft = false;
                        cx.notify();
                    });
                    if self.state.read(cx).selected_chat.is_some() {
                        self.plan_command("enter", None, cx);
                    } else {
                        self.plan_mode_draft = true;
                    }
                    return;
                }
                super::slash::PlanAction::Exit => {
                    if self.state.read(cx).selected_chat.is_some() {
                        self.plan_command("exit", None, cx);
                    } else {
                        // Canvas draft: drop it, like /provider off.
                        self.plan_mode_draft = false;
                    }
                    return;
                }
                super::slash::PlanAction::Task(_) => {}
            },
            super::slash::Parsed::Provider { action } => match action {
                super::slash::ProviderAction::Enter => {
                    self.provider_command(true, cx);
                    return;
                }
                super::slash::ProviderAction::Exit => {
                    self.provider_command(false, cx);
                    return;
                }
                super::slash::ProviderAction::Task(_) => {}
            },
            super::slash::Parsed::MalformedGoal => {
                self.failure = Some(t!("composer_input.failure.usage_goal").into());
                self.failure_key = self.state.read(cx).selected_chat.clone();
                cx.notify();
                return;
            }
            // `/goal off|pause|resume` dispatch themselves (ADR-goal-mode-verified-loop-at-turn-settle);
            // `/goal <objective>` falls through to the send path, which
            // arms the goal and sends the objective as the first Turn —
            // the raw directive never becomes prompt text.
            super::slash::Parsed::Goal {
                action: super::slash::GoalAction::Set(_),
            } => {}
            super::slash::Parsed::Goal { action } => {
                self.goal_command(action, text, cx);
                return;
            }
            super::slash::Parsed::MalformedWorkflow => {
                self.failure = Some(t!("composer_input.failure.usage_workflow").into());
                self.failure_key = None;
                cx.notify();
                return;
            }
            _ => {}
        }
        let no_content = !composer_has_content(
            &text,
            self.staged_refs().len(),
            self.staged_comments(cx).len(),
        );
        match self.button_mode(cx) {
            // Live with nothing to send: no submit-path stop anymore —
            // empty-Enter is inert by user decision (never arms, confirms,
            // or interrupts). The mouse stop square interrupts via its own
            // handler.
            SendButtonMode::Stop => {}
            _ if no_content => {}
            _ if self.send_blocked(cx) => {}
            SendButtonMode::Send | SendButtonMode::Queue => {
                self.send(text, immediate, explicit_queue, cx)
            }
        }
    }
    /// Whether `/side` is offered for the selected chat (an existing chat
    /// the engine answered for). The new-chat canvas has no main chat to
    /// open a side chat from.
    /// `/side [content]` (dynamic-orchestration task 14): hand the shell a
    /// side-chat draft — seeded and submitted once with `content`, empty
    /// and unsent without it. The raw directive never becomes a prompt: it
    /// leaves the composer only while the input still holds exactly it,
    /// and nothing is queued, steered, or scripted.
    fn open_side_chat(&mut self, typed: String, content: Option<String>, cx: &mut Context<Self>) {
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            self.failure = Some(t!("composer_input.failure.side_needs_chat").into());
            self.failure_key = None;
            cx.notify();
            return;
        };
        if self.state.read(cx).engine().is_none() {
            self.fail_offline();
            self.failure_key = Some(chat_id);
            cx.notify();
            return;
        }
        cx.emit(ComposerEvent::OpenSideChat {
            chat_id: chat_id.clone(),
            content,
        });
        if self.input.read(cx).text().trim() == typed {
            self.input.update(cx, |input, cx| input.set_text("", cx));
        }
        if self.failure_key.as_ref() == Some(&chat_id)
            && !self.failed_submissions.contains_key(&chat_id)
        {
            self.failure = None;
            self.failure_key = None;
        }
        cx.notify();
    }

    /// The control-only `/goal` forms (`off` / `pause` / `resume`,
    /// ADR-goal-mode-verified-loop-at-turn-settle) — `/goal <objective>` rides the send path instead. These
    /// need an existing chat: there is no loop to drive on the canvas.
    fn goal_command(
        &mut self,
        action: super::slash::GoalAction,
        typed: String,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.fail_offline();
            self.failure_key = None;
            cx.notify();
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            self.failure = Some(t!("composer_input.failure.goal_needs_chat").into());
            self.failure_key = None;
            cx.notify();
            return;
        };
        use super::slash::GoalAction;
        let state = self.state.read(cx);
        let clear_target = match action {
            GoalAction::Clear => {
                let Some(target) = crate::goal::GoalTarget::selected(state) else {
                    self.failure = Some(t!("composer_input.failure.goal_missing").into());
                    self.failure_key = Some(chat_id);
                    cx.notify();
                    return;
                };
                Some(target)
            }
            _ => None,
        };
        let request = if matches!(action, GoalAction::Resume) {
            state
                .selected_chat_row()
                .and_then(|chat| crate::goal::run_request_for_chat(chat, self.pickers.read(cx), cx))
        } else {
            None
        };
        let expected_generation = state
            .selected_chat_row()
            .and_then(|chat| chat.goal.as_ref().and_then(|goal| goal.generation.as_ref()));
        let (method, params) = match action {
            GoalAction::Clear => (
                methods::CLEAR_GOAL,
                serde_json::json!({ "chatId": chat_id, "expectedGeneration": expected_generation }),
            ),
            GoalAction::Pause | GoalAction::Resume => (
                methods::SET_GOAL_PAUSED,
                serde_json::json!({
                    "chatId": chat_id,
                    "paused": matches!(action, GoalAction::Pause),
                    "request": request,
                    "expectedGeneration": expected_generation,
                }),
            ),
            GoalAction::Set(_) => return,
        };
        let window = cx.active_window();
        cx.spawn(async move |this, cx| {
            if let Some(target) = clear_target {
                let Some(answer) = window.and_then(|window| {
                    window
                        .update(cx, |_, window, cx| crate::goal::confirm_clear(window, cx))
                        .ok()
                }) else {
                    return;
                };
                if !answer.await
                    || !this
                        .update(cx, |this, cx| target.is_current(this.state.read(cx)))
                        .unwrap_or(false)
                {
                    return;
                }
            }
            let result = engine.client().call(method, params).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(_) => {
                        if this.current_key == chat_id && this.input.read(cx).text().trim() == typed
                        {
                            this.input.update(cx, |input, cx| input.set_text("", cx));
                        }
                        if this.failure_key.as_ref() == Some(&chat_id)
                            && !this.failed_submissions.contains_key(&chat_id)
                        {
                            this.failure = None;
                            this.failure_key = None;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "/goal command failed");
                        this.failure =
                            Some(t!("composer_input.failure.goal_failed", error = error).into());
                        this.failure_key = Some(chat_id);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Durably enqueue an ordinary message. New chats
    /// thread the picked config in: worktree creation (when the isolated toggle
    /// is on), `Mutate createChat` with the `ChatConfig` + cwd, and the model /
    /// reasoning / options on the Run request itself.
    fn send(
        &mut self,
        mut text: String,
        immediate: bool,
        explicit_queue: bool,
        cx: &mut Context<Self>,
    ) {
        // A bare `/` is the open-all popup, not a message (issue #86):
        // pressing Enter there used to send a literal slash. Nothing has
        // been mutated at this point — the draft stays as the user left it.
        if text.trim() == "/" {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.fail_offline();
            self.failure_key = None; // global — meaningful on every chat
            cx.notify();
            return;
        };
        // Decided at the keypress: a live Turn makes Cmd-Enter a steer.
        // Enter, the send button, and an idle Cmd-Enter stay ordinary runs.
        let steer = immediate && self.run_live(cx);
        // Chat id: existing selection, or client-minted for the new-chat canvas
        // (the chat then appears from the doc host once the doc materializes).
        let (chat_id, is_new) = match self.state.read(cx).selected_chat.clone() {
            Some(id) => (id, false),
            None => (uuid::Uuid::new_v4().to_string(), true),
        };
        // Where the new session runs (Current checkout / reuse an existing
        // worktree / fresh worktree off the picked base) — resolved NOW so
        // the async block needs no picker access.
        let plan = self.pickers.read(cx).checkout_plan();
        // Fully-resolved model/reasoning/options — concrete values (chat config
        // or defaults), so the engine never has to guess a "default".
        let resolved = self.pickers.read(cx).resolved(cx);
        let existing_cwd = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.cwd.clone());
        // The chat's permission mode rides the Run request (ADR-permission-modes-gate-mutations-no-os-sandbox): an
        // existing chat carries its stored mode; a fresh row takes the draft
        // pick when one was made, else the engine's sticky default. (The
        // field is advisory — the engine preserves the STORED mode; the
        // draft pick lands authoritatively via setChatPermissionMode below.)
        let sticky_mode = self.pickers.read(cx).sticky_mode();
        let draft_mode = if is_new {
            self.pickers.read(cx).draft().permission_mode
        } else {
            None
        };
        let permission_mode = crate::pickers::resolve_permission_mode(
            self.state
                .read(cx)
                .selected_chat_row()
                .and_then(|c| c.config.as_ref().map(|config| config.permission_mode)),
            draft_mode,
            sticky_mode,
        );
        let space = self.state.read(cx).selected_space_row().cloned();
        let local_device_id = self.state.read(cx).local_device_id.clone();
        let device_id = if is_new {
            local_device_id
                .clone()
                .unwrap_or_else(|| "local".to_string())
        } else {
            self.state
                .read(cx)
                .selected_chat_row()
                .map(|c| c.device_id.clone())
                .or_else(|| local_device_id.clone())
                .unwrap_or_else(|| "local".to_string())
        };
        let space_id = space.as_ref().map(|s| s.id.clone());
        let space_path = space.as_ref().map(|s| s.path.clone());
        // Slash interception (ADR-metadata-only-skill-advertising): `/compact` and `/init` rewrite the
        // queued payload directly; a skill mention in the text stays and
        // resolves at engine admission (ADR-skill-invocation-is-an-inline-mention). Staged image attachments
        // and diff-comment folding stay put for the next ordinary message;
        // path references do NOT travel alone — an ordinary send consumes
        // them into the prompt (spec: skills receive both reference forms).
        let mut slash = super::slash::parse(&text);
        let workflow_requested = matches!(slash, super::slash::Parsed::Workflow(_));
        if is_new
            && matches!(slash, super::slash::Parsed::Goal { .. })
            && (self.plan_mode_draft || self.pickers.read(cx).provider_mode_draft)
        {
            self.failure = Some(t!("composer_input.failure.goal_conflicts_with_mode").into());
            self.failure_key = None;
            cx.notify();
            return;
        }
        // `/plan <task>` (ADR-plan-mode-is-an-independent-approval-checkpoint): the task IS the outgoing planning
        // input — an ordinary message — so the content is rewritten here
        // and the directive itself never reaches the model. The enter RPC
        // rides the async block below (after createChat, before the queue);
        // a failed enter restores the ORIGINAL directive (with it), never
        // the bare task — resubmitting that as an ordinary message would
        // silently skip Plan Mode.
        let mut plan_enter = false;
        if is_new && self.plan_mode_draft {
            plan_enter = true;
            self.plan_mode_draft = false;
        }
        // Provider Mode (ADR-provider-mode-is-a-chat-mode) rides the same way: a canvas draft or
        // `/provider <task>` enters before the run is queued. The draft
        // lives on the pickers alone — its chip's close button clears it.
        let mut provider_enter = false;
        if is_new && self.pickers.read(cx).provider_mode_draft {
            provider_enter = true;
            self.pickers.update(cx, |pickers, cx| {
                pickers.provider_mode_draft = false;
                cx.notify();
            });
        }
        // `/goal <objective>` arms after createChat (ADR-goal-mode-verified-loop-at-turn-settle).
        let mut goal_set: Option<String> = None;
        let restore_text;
        if let super::slash::Parsed::Plan {
            action: super::slash::PlanAction::Task(task),
        } = &slash
        {
            restore_text = Some(text.clone());
            text = task.clone();
            // Normalize the parsed shape so the downstream ordinary-message
            // path (references, stashes, echo) applies untouched.
            slash = super::slash::Parsed::Plain;
            plan_enter = true;
        } else if let super::slash::Parsed::Provider {
            action: super::slash::ProviderAction::Task(task),
        } = &slash
        {
            restore_text = Some(text.clone());
            text = task.clone();
            slash = super::slash::Parsed::Plain;
            provider_enter = true;
        } else if let super::slash::Parsed::Goal {
            action: super::slash::GoalAction::Set(objective),
        } = &slash
        {
            // Keep the original directive for retry and order the prompt's
            // marker ahead of its comment and reference trailers.
            let objective = super::mentions::resolve_mentions(objective);
            restore_text = Some(text.clone());
            text = crate::goal::with_goal_block(&objective);
            slash = super::slash::Parsed::Plain;
            goal_set = Some(objective);
        } else if let super::slash::Parsed::Workflow(task) = &slash {
            // `/workflow <task>`: the task plus the marker line the model
            // reads as "call the Workflow tool"; the transcript lifts the
            // marker back out as the bubble's `Workflow` chip. A failed send
            // restores the directive, like `/goal`.
            restore_text = Some(text.clone());
            text = crate::workflow::with_workflow_block(task);
            slash = super::slash::Parsed::Plain;
        } else if matches!(slash, super::slash::Parsed::Init) {
            // `/init`: the queued message's prompt is the bundled template
            // (codex's `include_str!` shape) — the directive itself never
            // reaches the model, and a failed send restores `/init`, never
            // the template body.
            restore_text = Some(text.clone());
            text = super::slash::INIT_PROMPT.to_string();
            slash = super::slash::Parsed::Plain;
        } else {
            restore_text = None;
        }
        // Both intercepted commands travel alone (ADR-metadata-only-skill-advertising/0011): staged
        // attachments and diff-comment folding stay put for the next
        // ordinary message.
        let travels_alone = matches!(slash, super::slash::Parsed::Compact);
        // `typed` keeps the user's own words for the failure hand-back below:
        // restoring the folded prompt would paste the comment block into the
        // input as literal text. Computed now because a retry of an uncertain
        // acknowledgement must leave every stash untouched — the frozen
        // payload already carries those references, and consuming the chips
        // here would drop the newer staging without sending it.
        let typed = restore_text.unwrap_or_else(|| text.clone());
        let retry = self
            .failed_submissions
            .get(&chat_id)
            .filter(|failed| failed.text == typed)
            .map(|failed| failed.params.clone());
        let keeps_stash = travels_alone || retry.is_some();
        // `/compact` (and a retry, per above) leaves path references staged
        // for a later message; ordinary messages and skill invocations
        // consume the chips now.
        let references = if matches!(slash, super::slash::Parsed::Compact) || retry.is_some() {
            Vec::new()
        } else {
            self.path_refs.remove(&self.current_key).unwrap_or_default()
        };
        let key = self.current_key.clone();
        let comments = if keeps_stash {
            Vec::new()
        } else {
            self.state.update(cx, |state, cx| {
                let taken = state.take_diff_comments(&key);
                if !taken.is_empty() {
                    cx.notify();
                }
                taken
            })
        };
        let submission_text = typed.clone();
        // A retry re-freezes the original payload; its managed references
        // carry over structurally from the failed entry (the chips were
        // consumed by the first attempt).
        let failed_managed_refs = if retry.is_some() {
            self.failed_submissions
                .get(&chat_id)
                .map(|failed| failed.managed_refs.clone())
                .unwrap_or_default()
        } else {
            references
                .iter()
                .filter(|reference| reference.managed)
                .cloned()
                .collect()
        };
        // Inline `@` mention links become readable absolute paths in place
        // BEFORE anything else folds in — the internal `holt-file:` scheme
        // never reaches the queue, the Transcript, or the model.
        let text = super::mentions::resolve_mentions(&text);
        let text = if comments.is_empty() {
            text
        } else {
            crate::comments::with_comments(&text, &comments)
        };
        self.preview = None;
        let message_id = uuid::Uuid::new_v4().to_string();

        // No optimistic echo: every submission is a typed queue item now
        // (ticket 04) — it shows in the queue panel immediately and enters
        // the Transcript only when the engine admits it, in the engine's own
        // frame. `/compact` likewise has no user entry to echo — the
        // Compacting status is the whole UI story until the divider lands
        // (ADR-compaction-is-not-a-turn).
        self.state.update(cx, |s, cx| {
            if is_new {
                s.select_chat(Some(chat_id.clone()), cx);
            }
            cx.notify();
        });

        let send_special_mode = self.state.read(cx).selected_chat_row().is_some_and(|row| {
            row.plan_mode.is_some()
                || row.provider_mode
                || row.routine_run.is_some()
                || row.goal.is_some()
        });
        let send_skill_invocation = !super::mentions::skill_mention_names(&text).is_empty();
        self.input.update(cx, |input, cx| input.set_text("", cx));
        self.drafts.remove(&self.current_key);
        self.failure = None;
        self.send_target = None;
        self.sending = true;
        cx.notify();

        let restore_text = failure_restore_text(&slash, typed);
        let err_chat_id = chat_id.clone();
        let err_message_id = message_id.clone();
        self.send_task = Some(cx.spawn(async move |this, cx| {
            let result: Result<Option<SharedString>, String> = async {
                let mut target_notice: Option<SharedString> = None;
                // Attachments stage FIRST — before the chat row or anything
                // else exists. Staging is chat-independent (keyed by
                // uploadId), and ordering it first makes a new-chat send
                // atomic: a staging failure aborts with NOTHING created,
                // instead of stranding a just-minted empty chat (v0.2.12
                // "failed to stage → empty transcript" report).
                //
                // Queued flow: commit the bytes to the local engine's uploads
                // dir (fast, offline-safe) — the queued command carries the
                // `pending://` refs and the engine rewrites them to absolute
                // paths once the bytes land. Legacy flow: stage up front,
                // bounded by a total budget so a degraded engine fails the
                // send loudly instead of grinding through silent per-chunk
                // retries for minutes.
                let content = text.clone();

                // Resolve the working directory: existing chats keep theirs;
                // a new chat runs in its SPACE's folder
                // (ADR-branch-is-live-working-tree-state — the reuse-worktree arm
                // is gone), or the Home space when the canvas has no project picked
                // (ADR-home-space-for-project-less-chats: admission swaps the Home
                // path for the chat's own `<dataDir>/workspace/<chatId>` folder),
                // unless a fresh isolated worktree is minted off the picked base ref
                // on send (a WorktreeSpec riding the Run command).
                let cwd = if is_new {
                    space_path.clone()
                } else {
                    existing_cwd
                }
                .unwrap_or_else(|| ".".to_string());
                // Fresh-worktree plans ride the QUEUED Run command (a
                // WorktreeSpec the engine materializes at drain time) instead
                // of a blocking CreateWorktree RPC here: the retired relay RPC
                // had no timeout, so a lost frame wedged the send on
                // "Sending…" forever while the session ran anyway (2026-08-18).
                let mut run_worktree: Option<holt_proto::WorktreeSpec> = None;
                // The picked ref rides createChat so the session footer names
                // it from the first frame (it read "Select ref" until the
                // engine's diff reconciler got around to stamping the branch).
                let mut chat_branch: Option<String> = None;
                if is_new {
                    match &plan {
                        crate::pickers::CheckoutPlan::CurrentCheckout { branch } => {
                            chat_branch = branch.clone();
                        }
                        crate::pickers::CheckoutPlan::NewWorktree { base } => {
                            // Footer shows the base until the engine stamps
                            // the actual holt/<name> branch post-creation. cwd
                            // stays the repo folder — an engine that doesn't
                            // know the spec degrades to the main checkout
                            // instead of failing the run.
                            chat_branch = base.clone();
                            if let Some(repo_path) = &space_path {
                                // The branch list may never arrive (engine
                                // still booting, a cold start) and the picker
                                // has no base. That must NOT silently drop the
                                // isolation the user picked (2026-08-19: "New
                                // worktree" ran in the main checkout): default
                                // to HEAD, which git resolves as the repo's
                                // current checkout state.
                                let base =
                                    base.clone().unwrap_or_else(|| "HEAD".to_string());
                                run_worktree = Some(holt_proto::WorktreeSpec {
                                    repo_path: repo_path.clone(),
                                    base,
                                });
                            }
                        }
                    }
                }

                // Best-effort Mutate createChat with the picked config: the
                // engine resolves device + cwd from the space row (the Home
                // row for a "No project" canvas; idempotent —
                // the doc host would materialize the chat on first command
                // anyway, so failures are non-fatal).
                if is_new {
                    let mut mutate = serde_json::json!({
                        "op": "createChat",
                        "chatId": chat_id,
                    });
                    if let Some(object) = mutate.as_object_mut() {
                        match &space_id {
                            Some(space_id) => {
                                object.insert(
                                    "spaceId".into(),
                                    serde_json::Value::String(space_id.clone()),
                                );
                            }
                            None => {
                                object.insert(
                                    "deviceId".into(),
                                    serde_json::Value::String(device_id.clone()),
                                );
                            }
                        }
                    }
                    if let Some(object) = mutate.as_object_mut() {
                        if let Some(branch) = &chat_branch {
                            object.insert(
                                "branch".into(),
                                serde_json::Value::String(branch.clone()),
                            );
                        }
                        // Best-effort pre-stamp of the isolation intent: the
                        // engine's durable carrier is the queued Run's
                        // WorktreeSpec (ADR-session-worktrees-are-chat-owned-isolation) — this only makes the footer
                        // and sidebar correct before the first admission.
                        if let Some(spec) = &run_worktree
                            && let Ok(value) = serde_json::to_value(spec)
                        {
                            object.insert("worktree".into(), value);
                        }
                        if let Some(config) = resolved.chat_config()
                            && let Ok(config) = serde_json::to_value(&config)
                        {
                            object.insert("config".into(), config);
                        }
                    }
                    if let Err(err) = attachments::call_with_timeout(
                        &engine,
                        cx.background_executor(),
                        methods::MUTATE,
                        mutate,
                        std::time::Duration::from_secs(30),
                    )
                    .await
                    {
                        tracing::warn!(error = %err, "CreateChat mutate unavailable; doc host will materialize the chat");
                    }
                }

                // A permission mode picked on the canvas applies NOW — after
                // createChat, before the first Run is queued — so the first
                // Turn snapshots the chosen mode (the engine reads the mode at
                // run acceptance) and the sticky default is saved (ADR-permission-modes-gate-mutations-no-os-sandbox).
                // Best-effort like createChat: a failure just means the chat
                // keeps the inherited default.
                if is_new && let Some(mode) = draft_mode {
                    crate::pickers::set_chat_permission_mode(
                        &engine,
                        cx.background_executor(),
                        &chat_id,
                        mode,
                    )
                    .await;
                }
                // `/plan <task>` (ADR-plan-mode-is-an-independent-approval-checkpoint): Plan Mode is ON before the run
                // is queued, so the task's Turn admits as a planning Turn
                // (read-only tools + the plan document). Idempotent —
                // entering an already-planning chat is a no-op. FATAL on a
                // new chat, unlike the best-effort createChat above: the
                // engine refuses an unknown chatId, so a createChat failure
                // fails the send instead of silently downgrading to an
                // ordinary implementation message.
                if plan_enter
                    && let Err(err) = attachments::call_with_timeout(
                        &engine,
                        cx.background_executor(),
                        methods::ENTER_PLAN_MODE,
                        serde_json::json!({ "chatId": chat_id }),
                        std::time::Duration::from_secs(30),
                    )
                    .await
                {
                    return Err(t!("composer_input.failure.plan_failed", error = err).into());
                }
                if provider_enter
                    && let Err(err) = attachments::call_with_timeout(
                        &engine,
                        cx.background_executor(),
                        methods::ENTER_PROVIDER_MODE,
                        serde_json::json!({ "chatId": chat_id }),
                        std::time::Duration::from_secs(30),
                    )
                    .await
                {
                    return Err(t!("composer_input.failure.provider_failed", error = err).into());
                }
                let compact = matches!(slash, super::slash::Parsed::Compact);
                let request = RunRequest {
                    prompt: if compact {
                        String::new()
                    } else {
                        crate::path_refs::append_references(&content, &references)
                    },
                    provider: resolved.provider.clone().ok_or_else(|| {
                        t!("composer_input.failure.configure_provider").into_owned()
                    })?,
                    model: resolved.model.clone().ok_or_else(|| {
                        t!("composer_input.failure.choose_model").into_owned()
                    })?,
                    reasoning: resolved.reasoning,
                    model_options: resolved.model_options.clone(),
                    cwd,
                    permission_mode,
                    auto_approve: false,
                    attachments: Vec::new(),
                    worktree: run_worktree,
                    workflow_requested,
                };
                // Ordinary main-chat sends use `SendChatMessage` (task 33):
                // Enter or an idle Cmd-Enter gets the one-shot routing choice
                // (queue when the main channel is free, busy-time short reply
                // when it is busy). Explicit queue, Steer, specialized modes,
                // script/skill entries, and a brand-new chat keep the original
                // QueueCommand path; an old backend falls back ONLY on an
                // explicit UnknownMethod, never on a timeout.
                let special_mode = send_special_mode;
                let skill_invocation = send_skill_invocation;
                let ordinary_send = !is_new
                    && !explicit_queue
                    && !steer
                    && !compact
                    && goal_set.is_none()
                    && !workflow_requested
                    && !plan_enter
                    && !provider_enter
                    && !matches!(slash, super::slash::Parsed::Init)
                    && !special_mode
                    && !skill_invocation;
                let (method, mut params) = if let Some(goal_text) = &goal_set {
                    (
                        methods::CREATE_GOAL,
                        crate::goal::create_params(&chat_id, goal_text, &message_id, Some(request)),
                    )
                } else if ordinary_send {
                    let mut request_json = serde_json::to_value(&request).map_err(|error| {
                        submission_error(methods::SEND_CHAT_MESSAGE, error.to_string())
                    })?;
                    if let Some(object) = request_json.as_object_mut() {
                        object.insert("chatId".into(), serde_json::json!(chat_id));
                        object.insert(
                            "requestId".into(),
                            serde_json::json!(message_id.clone()),
                        );
                        object.insert(
                            "request".into(),
                            serde_json::to_value(&request).unwrap_or_default(),
                        );
                    }
                    (methods::SEND_CHAT_MESSAGE, request_json)
                } else {
                    let command = if compact {
                        SessionCommandPayload::Compact { request, message_id: message_id.clone() }
                    } else if steer {
                        let prompt = request.prompt.clone();
                        SessionCommandPayload::Steer {
                            prompt,
                            message_id: Some(message_id.clone()),
                            request: Some(request),
                        }
                    } else {
                        SessionCommandPayload::Run { request, message_id: message_id.clone() }
                    };
                    let command = serde_json::to_value(&command).map_err(|error| {
                        submission_error(methods::QUEUE_COMMAND, error.to_string())
                    })?;
                    (
                        methods::QUEUE_COMMAND,
                        serde_json::json!({ "chatId": chat_id, "command": command }),
                    )
                };
                // Every queued command carries a client-minted identity, so
                // the durable-enqueue retry path covers ordinary messages,
                // skill invocations, and Compaction alike.
                if let Some(retry) = retry { params = retry; }
                this.update(cx, |composer, _| {
                    composer.failed_submissions.insert(
                        chat_id.clone(),
                        FailedSubmission {
                            text: submission_text.clone(),
                            method,
                            params: params.clone(),
                            managed_refs: failed_managed_refs.clone(),
                        },
                    );
                }).ok();
                // Deadline-bounded: QueueCommand is a local write, but a
                // parked backend handle can stall forever —
                // the send task must never grind silently (2026-08-19).
                if method == methods::SEND_CHAT_MESSAGE {
                    let result = attachments::call_rpc_with_timeout(
                        &engine,
                        cx.background_executor(),
                        method,
                        params.clone(),
                        std::time::Duration::from_secs(30),
                    )
                    .await;
                    match result {
                        Ok(reply) => {
                            let label = if reply["destination"] == "busyReply" {
                                t!("composer_input.send_button.target_busy_reply")
                            } else {
                                t!("composer_input.send_button.target_queue")
                            };
                            target_notice = Some(SharedString::from(label.into_owned()));
                        }
                        Err(holt_rpc::RpcError::UnknownMethod(_)) => {
                            // Old backend: only an explicit UnknownMethod
                            // falls back to the original queue command with
                            // the same request identity. A timeout or any
                            // other transport failure keeps the new route.
                            let request: RunRequest =
                                serde_json::from_value(params.clone()).map_err(|error| {
                                    submission_error(methods::QUEUE_COMMAND, error.to_string())
                                })?;
                            let request_id = params
                                .get("requestId")
                                .or_else(|| params.get("request_id"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| message_id.clone());
                            let command = SessionCommandPayload::Run {
                                request,
                                message_id: request_id,
                            };
                            let command = serde_json::to_value(&command).map_err(|error| {
                                submission_error(methods::QUEUE_COMMAND, error.to_string())
                            })?;
                            let fallback = serde_json::json!({
                                "chatId": chat_id,
                                "command": command,
                            });
                            this.update(cx, |composer, _| {
                                composer.failed_submissions.insert(
                                    chat_id.clone(),
                                    FailedSubmission {
                                        text: submission_text.clone(),
                                        method: methods::QUEUE_COMMAND,
                                        params: fallback.clone(),
                                        managed_refs: failed_managed_refs.clone(),
                                    },
                                );
                            })
                            .ok();
                            attachments::call_rpc_with_timeout(
                                &engine,
                                cx.background_executor(),
                                methods::QUEUE_COMMAND,
                                fallback,
                                std::time::Duration::from_secs(30),
                            )
                            .await
                            .map_err(|e| {
                                submission_error(
                                    methods::QUEUE_COMMAND,
                                    e.to_string(),
                                )
                            })?;
                            target_notice = Some(SharedString::from(
                                t!("composer_input.send_button.target_queue").into_owned(),
                            ));
                        }
                        Err(error) => {
                            return Err(submission_error(method, error.to_string()));
                        }
                    }
                } else {
                    attachments::call_with_timeout(
                        &engine,
                        cx.background_executor(),
                        method,
                        params.clone(),
                        std::time::Duration::from_secs(30),
                    )
                    .await
                    .map_err(|e| {
                        submission_error(method, e)
                    })?;
                    if method == methods::QUEUE_COMMAND
                        && params["command"]["kind"] == "run"
                    {
                        target_notice = Some(SharedString::from(
                            t!("composer_input.send_button.target_queue").into_owned(),
                        ));
                    }
                }
                Ok(target_notice)
            }
            .await;
            this.update(cx, |composer, cx| {
                composer.sending = false;
                composer
                    .state
                    .update(cx, |s, _| s.end_upload_progress());
                match result {
                    Ok(target) => {
                        composer.failed_submissions.remove(&err_chat_id);
                        if let Some(target) = target {
                            composer.send_target = Some((err_chat_id.clone(), target));
                        }
                    }
                    Err(message) => {
                        // A lost acknowledgement may follow a durable enqueue.
                        // Preserve the chat and retry the original message ID.
                        let restore_key = err_chat_id.clone();
                        composer.failure = Some(message.into());
                        composer.failure_key = Some(restore_key.clone());
                        composer.state.update(cx, |s, cx| {
                            s.remove_echo(&err_chat_id, &err_message_id);
                            s.end_pending_send(&err_chat_id, &err_message_id);
                            if !composer.failed_submissions.contains_key(&restore_key) {
                                for comment in &comments { s.add_diff_comment(&restore_key, comment.clone()); }
                            }
                            cx.notify();
                        });
                        if let Some(restore_text) = restore_text {
                            if composer.current_key != restore_key {
                                composer.drafts.entry(restore_key.clone()).or_insert(restore_text);
                            } else {
                                let fresh = composer.input.read(cx).text().to_string();
                                if fresh.is_empty() {
                                    composer.input.update(cx, |input, cx| input.set_text(restore_text, cx));
                                }
                            }
                        }
                        if !references.is_empty() && !composer.failed_submissions.contains_key(&restore_key) {
                            // References staged while the send was in flight
                            // survive the restore, deduped by target path.
                            let mut merged = references.clone();
                            for key in [err_chat_id.clone(), restore_key.clone()] {
                                if let Some(slot) = composer.path_refs.get_mut(&key) {
                                    let fresh: Vec<_> = slot
                                        .drain(..)
                                        .filter(|e| !merged.iter().any(|f| f.path == e.path))
                                        .collect();
                                    merged.extend(fresh);
                                }
                            }
                            composer.path_refs.insert(restore_key.clone(), merged);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Raw Escape on the composer: the Interrupt confirmation protocol
    /// (CONTEXT.md). While a Turn runs, the first Esc arms — the button
    /// shows ESC in its usual circle form — and a second Esc within the
    /// window interrupts. One exception keeps prototype 3-A's behavior:
    /// while a confirm-changes Approval gate pends, Esc interrupts
    /// directly, in one press. A Plan-kind bar leaves Esc inert (no Turn
    /// is blocked on a plan).
    ///
    /// Other surfaces own their Escape first — the attachment lightbox, the
    /// question wizard, an open picker popover or switch dialog (which also
    /// stops propagation), and an approval note editor (handled in the
    /// transcript) — so this fires only on a genuinely unclaimed key.
    ///
    /// SCOPE: the handler deliberately lives on the composer root, not the
    /// shell root. A shell-wide hook was evaluated and rejected: bubble-phase
    /// Esc leaks past several surfaces that close themselves without
    /// `stop_propagation` (the rename dialog, the switch dialog) and would
    /// reach inputs that have no Esc semantics of their own (changes-pane
    /// comment drafts), so a global handler would need a growing guard list
    /// to avoid interrupting a run as a side effect of dismissing something.
    /// The composer scope covers the realistic case anyway: the shell lands
    /// initial focus on the composer and re-routes focus there whenever it is
    /// lost (shell.rs `on_focus_lost`), so during a pending approval focus is
    /// in the composer subtree unless a surface that consumes Esc itself
    /// (terminal, dialogs) owns it.
    pub(super) fn on_escape(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        if self.preview.is_some()
            || self.wizard.is_some()
            || self.pickers.read(cx).keyboard_overlay_open()
        {
            return;
        }
        let gate_pends =
            crate::transcript::pending_approval_gate(&self.state.read(cx).transcript).is_some();
        if gate_pends {
            cx.stop_propagation();
            self.interrupt(cx);
            return;
        }
        // A Plan-kind bar owns the keyboard too — nothing to arm against.
        if self.approval_bar.is_some() {
            return;
        }
        match esc_interrupt_outcome(self.run_live(cx), self.interrupt_arm.is_some()) {
            EscInterruptOutcome::NotLive => self.interrupt_arm = None,
            EscInterruptOutcome::Arm => {
                cx.stop_propagation();
                self.arm_interrupt(cx);
                cx.notify();
            }
            EscInterruptOutcome::Interrupt => {
                cx.stop_propagation();
                self.interrupt_arm = None;
                self.interrupt(cx);
            }
        }
    }

    /// Arm the Interrupt confirmation: the first stop-key press (Esc —
    /// Enter is out of the protocol) while a Turn runs. The button shows
    /// ESC in its usual circle form (no capsule); the confirming press
    /// interrupts until this timer's lapse, the Turn's end, or a chat
    /// switch clears the arm.
    fn arm_interrupt(&mut self, cx: &mut Context<Self>) {
        let deadline = Instant::now() + Duration::from_millis(INTERRUPT_ARM_RESET_MS);
        self.interrupt_arm = Some(deadline);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(INTERRUPT_ARM_RESET_MS))
                .await;
            this.update(cx, |this, cx| {
                // Generation guard: a timer only retires its own arm — a
                // re-arm after a clear carries a later deadline.
                if this.interrupt_arm == Some(deadline) {
                    this.interrupt_arm = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The mode-only `/plan` forms (ADR-plan-mode-is-an-independent-approval-checkpoint): Enter / Off / Status over
    /// the current chat. They carry no message, so the composer surfaces
    /// the outcome on its notice line and never reaches the send path.
    /// On the new-chat canvas there is nothing to enter or query yet —
    /// `/plan <task>` is the way to start planning there.
    pub(super) fn plan_command(
        &mut self,
        action: &'static str,
        _task: Option<()>,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.fail_offline();
            self.failure_key = None;
            cx.notify();
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            self.failure = Some(t!("composer_input.failure.plan_needs_chat").into());
            self.failure_key = None;
            cx.notify();
            return;
        };
        let method = match action {
            "enter" => methods::ENTER_PLAN_MODE,
            "exit" => methods::EXIT_PLAN_MODE,
            _ => methods::GET_PLAN_MODE,
        };
        cx.spawn(async move |this, cx| {
            match engine
                .client()
                .call(method, serde_json::json!({ "chatId": chat_id }))
                .await
            {
                Ok(state) => {
                    let notice = match action {
                        "enter" => t!("composer_input.notice.plan_on"),
                        "exit" => t!("composer_input.notice.plan_off"),
                        _ => plan_status_notice(&state),
                    };
                    let _ = this.update(cx, |this, cx| {
                        if !notice.is_empty() {
                            this.failure = Some(notice.into());
                        }
                        // Chat-scoped like failed sends: chat A's Plan Mode
                        // status must not render under chat B.
                        this.failure_key = Some(chat_id.clone());
                        cx.notify();
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "/plan command failed");
                    let _ = this.update(cx, |this, cx| {
                        this.failure =
                            Some(t!("composer_input.failure.plan_failed", error = err).into());
                        this.failure_key = Some(chat_id.clone());
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// The mode-only `/provider` forms (ADR-provider-mode-is-a-chat-mode). On the new-chat canvas
    /// they only flip the draft the first send enters with; on a chat they
    /// call the engine and the notice line confirms the switch.
    pub(crate) fn provider_command(&mut self, enter: bool, cx: &mut Context<Self>) {
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            if enter {
                self.plan_mode_draft = false;
            }
            self.pickers.update(cx, |pickers, cx| {
                pickers.provider_mode_draft = enter;
                cx.notify();
            });
            cx.notify();
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.fail_offline();
            self.failure_key = None;
            cx.notify();
            return;
        };
        let method = if enter {
            methods::ENTER_PROVIDER_MODE
        } else {
            methods::EXIT_PROVIDER_MODE
        };
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(method, serde_json::json!({ "chatId": chat_id }))
                .await;
            let notice = if enter {
                t!("composer_input.notice.provider_on")
            } else {
                t!("composer_input.notice.provider_off")
            };
            let _ = this.update(cx, |this, cx| {
                match result {
                    // Chat-scoped like failed sends: chat A's switch must not
                    // render under chat B.
                    Ok(_) => this.failure = Some(notice.into()),
                    Err(err) => {
                        tracing::warn!(error = %err, "/provider command failed");
                        this.failure =
                            Some(t!("composer_input.failure.provider_failed", error = err).into());
                    }
                }
                this.failure_key = Some(chat_id.clone());
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn interrupt(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };
        let failure_chat = chat_id.clone();
        let params = serde_json::json!({
            "chatId": chat_id,
            "command": { "kind": "interrupt" },
        });
        // Keep each control request alive through delivery, including when
        // Continue follows Stop before its response arrives.
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::QUEUE_COMMAND, params).await;
            if let Err(err) = result {
                this.update(cx, |composer, cx| {
                    composer.failure =
                        Some(t!("composer_input.failure.stop_failed", error = err).into());
                    composer.failure_key = Some(failure_chat);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }
    pub(super) fn render_send_button(
        &mut self,
        mode: SendButtonMode,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::of(cx);
        // Armed Interrupt confirmation (CONTEXT.md): the button shows ESC —
        // the SAME 28px circle as the normal button (no capsule), overriding
        // the Stop square or Queue arrow until the arm is confirmed or
        // lapses. Click or a confirming Esc interrupts.
        if self.interrupt_arm.is_some() && self.run_live(cx) {
            return div()
                .id("composer-esc-confirm")
                .role(gpui::Role::Button)
                .aria_label(t!("composer_input.send_button.interrupt_aria"))
                .focusable()
                .tooltip(|_, cx| {
                    cx.new(|_| {
                        crate::popover::TextTooltip(
                            t!("composer_input.send_button.interrupt_tooltip").into(),
                        )
                    })
                    .into()
                })
                .size(px(28.0))
                .flex_none()
                .rounded_full()
                .bg(theme.text)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .focus(|s| s.border_2().border_color(theme.border_strong))
                .text_size(crate::typography::ui_rems(9.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.bg)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.interrupt_arm = None;
                    this.interrupt(cx);
                }))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        this.interrupt_arm = None;
                        this.interrupt(cx);
                    }
                }))
                .child("ESC")
                .into_any_element();
        }
        // Holt composer-actions.tsx: a size-7 filled circle — up-arrow to
        // send/queue, a dark rounded square on the same light circle to stop.
        match mode {
            SendButtonMode::Stop => div()
                .id("composer-stop")
                .role(gpui::Role::Button)
                .aria_label(t!("composer_input.send_button.stop_aria"))
                .focusable()
                .tooltip(|_, cx| {
                    cx.new(|_| {
                        crate::popover::TextTooltip(
                            t!("composer_input.send_button.stop_tooltip").into(),
                        )
                    })
                    .into()
                })
                .size(px(28.0))
                .flex_none()
                .rounded_full()
                .bg(theme.text)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .focus(|s| s.border_2().border_color(theme.border_strong))
                .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        this.interrupt(cx);
                    }
                }))
                .child(div().size(px(11.0)).rounded(px(3.0)).bg(theme.bg))
                .into_any_element(),
            SendButtonMode::Send | SendButtonMode::Queue => {
                // Dimmed and inert while no project is picked or no agent is
                // runnable (`send_blocked` also gates `on_submit`, so Enter
                // is a no-op too).
                let blocked = self.send_blocked(cx);
                let queue_mode = matches!(mode, SendButtonMode::Queue);
                let aria: SharedString = if queue_mode {
                    t!("composer_input.send_button.queue_aria").into()
                } else {
                    t!("composer_input.send_button.send_aria").into()
                };
                let tooltip_text: SharedString = if queue_mode {
                    t!("composer_input.send_button.queue_tooltip").into()
                } else {
                    t!("composer_input.send_button.send_tooltip").into()
                };
                div()
                    .id("composer-send")
                    .debug_selector(|| "composer-send".into())
                    .role(gpui::Role::Button)
                    .aria_label(aria)
                    .focusable()
                    .tooltip(move |_, cx| {
                        let text = tooltip_text.clone();
                        cx.new(move |_| crate::popover::TextTooltip(text)).into()
                    })
                    .size(px(28.0))
                    .flex_none()
                    .rounded_full()
                    .bg(theme.text)
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(blocked, |el| el.opacity(0.35))
                    .when(!blocked, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.opacity(0.85))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // The Queue-mode button is the explicit queue
                                // entry (task 33); an idle/Stop-less Send button
                                // takes the ordinary route.
                                if matches!(mode, SendButtonMode::Queue) {
                                    this.on_submit_queue(cx);
                                } else {
                                    this.on_submit(cx);
                                }
                            }))
                    })
                    .child(
                        crate::icons::icon(crate::icons::ARROW_UP)
                            .size(px(14.0))
                            .text_color(theme.bg),
                    )
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::slash, Composer, INTERRUPT_ARM_RESET_MS, failure_restore_text, plan_status_notice,
    };
    use crate::i18n::t;
    use crate::theme::Theme;
    use gpui::AppContext as _;
    use holt_rpc::methods;
    use std::time::Duration;

    #[test]
    fn compact_failure_does_not_restore_the_command_as_draft() {
        let parsed = slash::parse("/compact");
        assert_eq!(failure_restore_text(&parsed, "/compact".into()), None);
    }

    #[test]
    fn ordinary_send_failure_still_restores_typed_text() {
        let parsed = slash::parse("keep working");
        assert_eq!(
            failure_restore_text(&parsed, "keep working".into()),
            Some("keep working".into())
        );
    }

    #[test]
    fn a_failed_task_send_restores_the_full_directive() {
        // The restore hands back the ORIGINAL input — directive included —
        // so a retry re-enters Plan Mode instead of sending the bare task
        // as an ordinary implementation message.
        let parsed = slash::parse("/plan redesign the ingest pipeline");
        assert_eq!(
            failure_restore_text(&parsed, "/plan redesign the ingest pipeline".into()),
            Some("/plan redesign the ingest pipeline".into())
        );
    }

    #[test]
    fn a_failed_init_restores_the_command_not_the_template() {
        // `/init`'s queued prompt is the bundled template; the failure
        // hand-back is the typed command, so a retry re-enters the send
        // path instead of editing a wall of template text.
        let parsed = slash::parse("/init");
        assert_eq!(
            failure_restore_text(&parsed, "/init".into()),
            Some("/init".into())
        );
    }

    #[gpui::test]
    fn slash_goal_starts_atomically_and_retries_the_same_request(cx: &mut gpui::TestAppContext) {
        use holt_rpc::methods;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Engine {
            calls: Mutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if ![
                    methods::CREATE_GOAL,
                    methods::SET_GOAL_PAUSED,
                    methods::QUEUE_COMMAND,
                ]
                .contains(&method)
                {
                    return Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()));
                }
                let mut calls = self.calls.lock().unwrap();
                calls.push((method.to_owned(), params));
                if calls.len() == 1 {
                    return Err(holt_rpc::RpcError::Coded {
                        code: holt_rpc::RpcErrorCode::QueuePaused,
                        message: "the queue is paused".into(),
                    });
                }
                holt_rpc::RpcReply::value(&serde_json::json!({}))
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(Engine::default());
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = crate::state::AppState::new();
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "c", "deviceId": "d", "archived": false, "cwd": "/tmp",
                    "createdAt": "2026-10-10T00:00:00Z",
                "config": { "provider": "openai", "model": "openai/gpt-5.4" },
                }))
                .unwrap(),
            );
            state.selected_chat = Some("c".into());
            state.begin_pending_send("c", "another-live-run", chrono::Utc::now());
            state
        });
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let composer = cx.new(|cx| Composer::new(state, cx));
        composer.update(cx, |composer, cx| {
            composer.path_refs.insert(
                "c".into(),
                vec![crate::path_refs::PathRef {
                    id: "ref".into(),
                    path: "/tmp/report.txt".into(),
                    is_dir: false,
                    managed: false,
                }],
            );
            composer.input.update(cx, |input, cx| {
                input.set_text("/goal finish the report", cx)
            });
            composer.on_submit(cx);
        });
        let drive = |cx: &mut gpui::TestAppContext| {
            for _ in 0..8 {
                runtime.block_on(tokio::task::yield_now());
                cx.run_until_parked();
            }
        };
        drive(cx);
        composer.update(cx, |composer, cx| {
            assert_eq!(composer.input.read(cx).text(), "/goal finish the report");
            let failure = composer
                .failure
                .as_ref()
                .expect("paused queue rejects the goal");
            assert!(
                failure.text.contains("the queue is paused"),
                "failure was {}",
                failure.text
            );
            composer.on_submit(cx);
        });
        drive(cx);
        composer.update(cx, |composer, cx| {
            assert!(composer.failure.is_none());
            assert_eq!(composer.input.read(cx).text(), "");
            composer.submit_text("/goal pause".into(), cx);
        });
        drive(cx);
        let calls = engine.calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "both goal attempts and pause use one RPC each"
        );
        assert_eq!(calls[0].0, methods::CREATE_GOAL);
        assert_eq!(
            calls[0], calls[1],
            "retry freezes the prompt and message id"
        );
        let create = &calls[0].1;
        assert!(create.get("intent").is_none());
        assert_eq!(create["chatId"], "c");
        assert_eq!(create["text"], "finish the report");
        assert_eq!(create["request"]["provider"], "openai");
        assert!(
            create["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        let prompt = create["request"]["prompt"].as_str().unwrap();
        assert!(prompt.starts_with(&crate::goal::with_goal_block("finish the report")));
        assert!(prompt.contains("/tmp/report.txt"));
        assert!(create["request"].get("workflowRequested").is_none());
        assert_eq!(calls[2].0, methods::SET_GOAL_PAUSED);
        assert_eq!(calls[2].1["paused"], true);
    }

    #[gpui::test]
    fn slash_workflow_sets_workflow_requested_and_retries_frozen_payload(
        cx: &mut gpui::TestAppContext,
    ) {
        use holt_rpc::methods;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Engine {
            fail_next_queue: Mutex<bool>,
            calls: Mutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if ![
                    methods::QUEUE_COMMAND,
                    methods::CREATE_GOAL,
                    methods::ENTER_PLAN_MODE,
                    methods::ENTER_PROVIDER_MODE,
                ]
                .contains(&method)
                {
                    return Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()));
                }
                self.calls.lock().unwrap().push((method.to_owned(), params));
                if method == methods::QUEUE_COMMAND
                    && std::mem::take(&mut *self.fail_next_queue.lock().unwrap())
                {
                    return Err(holt_rpc::RpcError::Failed("transient enqueue error".into()));
                }
                holt_rpc::RpcReply::value(&serde_json::json!({}))
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(Engine {
            fail_next_queue: Mutex::new(true),
            calls: Mutex::new(Vec::new()),
        });
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = crate::state::AppState::new();
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "c", "deviceId": "d", "archived": false, "cwd": "/tmp",
                    "createdAt": "2026-10-10T00:00:00Z",
                    "config": { "provider": "openai", "model": "openai/gpt-5.4" },
                }))
                .unwrap(),
            );
            state.selected_chat = Some("c".into());
            state
        });
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let composer = cx.new(|cx| Composer::new(state, cx));
        let drive = |cx: &mut gpui::TestAppContext| {
            for _ in 0..8 {
                runtime.block_on(tokio::task::yield_now());
                cx.run_until_parked();
            }
        };

        // Bare `/workflow` shows usage error and sends nothing.
        composer.update(cx, |composer, cx| {
            composer.submit_text("/workflow".into(), cx);
            assert_eq!(
                composer.failure.as_ref().map(|f| f.text.as_ref()),
                Some(t!("composer_input.failure.usage_workflow").as_ref())
            );
        });
        assert!(engine.calls.lock().unwrap().is_empty());

        // `/workflow <task>` fails once, restores directive, and retries the frozen payload.
        composer.update(cx, |composer, cx| {
            composer
                .input
                .update(cx, |input, cx| input.set_text("/workflow audit engine", cx));
            composer.on_submit(cx);
        });
        drive(cx);
        composer.update(cx, |composer, cx| {
            assert_eq!(composer.input.read(cx).text(), "/workflow audit engine");
            assert!(composer.failure.is_some());
            composer.on_submit(cx);
        });
        drive(cx);

        // Ordinary message and other slash directives must not set workflowRequested.
        for text in [
            "please use Workflow tool",
            "/plan plan the refactor",
            "/provider configure model",
            "/compact",
            "/goal verify workflow",
        ] {
            composer.update(cx, |composer, cx| {
                composer.submit_text(text.into(), cx);
            });
            drive(cx);
        }

        let calls = engine.calls.lock().unwrap();
        // 0: failed /workflow, 1: retried /workflow
        assert_eq!(calls[0].0, methods::QUEUE_COMMAND);
        assert_eq!(
            calls[0], calls[1],
            "retry replays the exact frozen /workflow payload"
        );
        let wf_req = &calls[0].1["command"]["request"];
        assert_eq!(wf_req["workflowRequested"], true);
        let wf_prompt = wf_req["prompt"].as_str().unwrap();
        assert_eq!(
            crate::workflow::strip_block(wf_prompt).as_deref(),
            Some("audit engine")
        );

        let queue_and_goal_requests: Vec<&serde_json::Value> = calls[2..]
            .iter()
            .filter_map(|(method, params)| {
                if method == methods::QUEUE_COMMAND {
                    Some(&params["command"]["request"])
                } else if method == methods::CREATE_GOAL {
                    Some(&params["request"])
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(queue_and_goal_requests.len(), 5);
        for req_json in queue_and_goal_requests {
            assert!(
                req_json.get("workflowRequested").is_none(),
                "non-workflow request unexpectedly carried workflowRequested: {req_json}"
            );
            let parsed: holt_proto::RunRequest =
                serde_json::from_value(req_json.clone()).expect("deserialize RunRequest");
            assert!(!parsed.workflow_requested);
        }
    }

    #[test]
    fn plan_status_notices_render_the_chat_level_mode() {
        let _locale = crate::i18n::tests::locale_lock();
        assert_eq!(
            plan_status_notice(&serde_json::json!({ "active": false })),
            t!("composer_input.notice.plan_status_off")
        );
        assert_eq!(
            plan_status_notice(&serde_json::json!({ "active": true })),
            t!("composer_input.notice.plan_status_on")
        );
    }

    /// A composer whose selected chat reads as live (a pending send keeps
    /// the indicator Working) — the Interrupt confirmation tests'
    /// precondition.
    fn live_composer(cx: &mut gpui::VisualTestContext) -> gpui::Entity<Composer> {
        cx.update(|_, cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| crate::state::AppState::new());
        state.update(cx, |s, _| {
            s.selected_chat = Some("c".into());
            s.begin_pending_send("c", "m1", chrono::Utc::now());
        });
        cx.new(|cx| Composer::new(state, cx))
    }

    #[gpui::test]
    fn empty_enter_on_a_live_run_is_inert(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let composer = live_composer(cx);

        composer.update(cx, |this, cx| {
            this.on_submit(cx);
            assert!(this.interrupt_arm.is_none(), "empty Enter never arms");
            assert!(!this.is_sending(), "empty Enter sends nothing");
        });
        // A repeat press is equally inert — Enter never confirms either.
        composer.update(cx, |this, cx| {
            this.on_submit(cx);
            assert!(this.interrupt_arm.is_none(), "Enter never confirms the arm");
        });
    }

    #[gpui::test]
    fn enter_with_content_while_armed_takes_the_ordinary_path(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let composer = live_composer(cx);

        composer.update(cx, |this, cx| {
            this.arm_interrupt(cx);
            assert!(this.interrupt_arm.is_some());
        });
        // Typing then submitting never disarms: the press queues as usual
        // and Enter plays no part in the protocol.
        composer.update(cx, |this, cx| {
            this.input
                .update(cx, |input, cx| input.set_text("hello", cx));
            this.on_submit(cx);
            assert!(
                this.interrupt_arm.is_some(),
                "content Enter never touches the arm"
            );
        });
    }

    #[gpui::test]
    fn the_arm_clears_when_the_turn_ends(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|_, cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| crate::state::AppState::new());
        state.update(cx, |s, _| {
            s.selected_chat = Some("c".into());
            s.begin_pending_send("c", "m1", chrono::Utc::now());
        });
        let composer = cx.new(|cx| Composer::new(state.clone(), cx));

        composer.update(cx, |this, cx| {
            this.arm_interrupt(cx);
            assert!(this.interrupt_arm.is_some());
        });
        // The run ends; a queued Turn starting inside the window must need
        // two fresh presses again, never inherit the old confirmation.
        state.update(cx, |s, cx| {
            s.end_pending_send("c", "m1");
            // Run-end frames reach the composer through the state observer.
            cx.notify();
        });
        composer.update(cx, |this, _| {
            assert!(this.interrupt_arm.is_none(), "the arm dies with the Turn");
        });
    }

    #[gpui::test]
    fn the_arm_lapses_after_the_window(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let composer = live_composer(cx);

        composer.update(cx, |this, cx| {
            this.arm_interrupt(cx);
            assert!(this.interrupt_arm.is_some());
        });
        // Mid-window the arm holds.
        cx.executor()
            .advance_clock(Duration::from_millis(INTERRUPT_ARM_RESET_MS / 2));
        cx.run_until_parked();
        composer.update(cx, |this, _| {
            assert!(
                this.interrupt_arm.is_some(),
                "the arm survives inside the window"
            );
        });
        // Exactly at the window's edge (two half-window advances) the timer
        // retires its
        // own arm: the next stop needs two presses
        // again.
        cx.executor()
            .advance_clock(Duration::from_millis(INTERRUPT_ARM_RESET_MS / 2));
        cx.run_until_parked();
        composer.update(cx, |this, _| {
            assert!(this.interrupt_arm.is_none(), "the arm lapses at the window");
        });
        // The lapsed window leaves no residue: the next stop press (Esc —
        // Enter is out of the protocol) arms afresh, press one of the next
        // two-press cycle, instead of interrupting outright or inheriting
        // the retired deadline.
        let esc = gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("escape").unwrap(),
            is_held: false,
            prefer_character_input: false,
        };
        composer.update(cx, |this, cx| {
            this.on_escape(&esc, cx);
            assert!(this.interrupt_arm.is_some(), "the next stop arms afresh");
        });
    }

    #[gpui::test]
    fn enter_without_a_live_run_never_arms(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|_, cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| crate::state::AppState::new());
        state.update(cx, |s, _| s.selected_chat = Some("c".into()));
        let composer = cx.new(|cx| Composer::new(state, cx));

        composer.update(cx, |this, cx| {
            this.on_submit(cx);
            assert!(
                this.interrupt_arm.is_none(),
                "an idle run gives Enter nothing to arm"
            );
        });
        composer.update(cx, |this, cx| {
            this.input
                .update(cx, |input, cx| input.set_text("hello", cx));
            this.on_submit(cx);
            assert!(this.interrupt_arm.is_none());
        });
    }

    /// Build a composer over a fake engine that records (method, params),
    /// run `body` with the visual context, then drop the window view.
    fn with_composer(
        cx: &mut gpui::TestAppContext,
        engine: std::sync::Arc<dyn holt_rpc::RpcService>,
        configure_state: impl FnOnce(&mut crate::state::AppState),
        body: impl FnOnce(
            &gpui::Entity<Composer>,
            &gpui::Entity<crate::state::AppState>,
            &tokio::runtime::Runtime,
            &mut gpui::VisualTestContext,
        ),
    ) {
        use gpui::Focusable as _;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine)
        };
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::composer::init(cx);
        });
        let state = cx.new(|_| {
            let mut state = crate::state::AppState::new();
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "c", "deviceId": "d", "archived": false, "cwd": "/tmp",
                    "createdAt": "2026-10-10T00:00:00Z",
                    "config": { "provider": "openai", "model": "openai/gpt-5.4" },
                }))
                .unwrap(),
            );
            state.selected_chat = Some("c".into());
            state.begin_pending_send("c", "m-live", chrono::Utc::now());
            configure_state(&mut state);
            state
        });
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (composer, vcx) = cx.add_window_view(|_, cx| Composer::new(state.clone(), cx));
        vcx.update(|window, cx| {
            composer.update(cx, |composer, cx| {
                window.focus(&composer.focus_handle(cx), cx);
            });
        });
        vcx.run_until_parked();
        body(&composer, &state, &runtime, vcx);
    }

    fn drive(runtime: &tokio::runtime::Runtime, cx: &mut gpui::VisualTestContext) {
        for _ in 0..10 {
            runtime.block_on(async { tokio::task::yield_now().await });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn cmd_enter_steers_a_live_turn_and_enter_queues(cx: &mut gpui::TestAppContext) {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Engine {
            calls: Mutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if !matches!(method, methods::QUEUE_COMMAND | methods::SEND_CHAT_MESSAGE) {
                    return Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()));
                }
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_owned(), params.clone()));
                holt_rpc::RpcReply::value(&serde_json::json!({
                    "messageId": params["requestId"],
                    "destination": "busyReply",
                }))
            }
        }

        let engine = Arc::new(Engine::default());
        let engine_for_body = engine.clone();
        with_composer(
            cx,
            engine.clone(),
            |_| {},
            move |composer, state, runtime, cx| {
                // Live Enter: ordinary send -> SendChatMessage (busy reply path).
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("busy question", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                let logged = engine_for_body.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 1, "{logged:?}");
                assert_eq!(logged[0].0, methods::SEND_CHAT_MESSAGE);
                assert_eq!(logged[0].1["prompt"], "busy question");
                assert_eq!(logged[0].1["request"]["prompt"], "busy question");
                assert!(
                    logged[0].1["requestId"]
                        .as_str()
                        .is_some_and(|id| !id.is_empty())
                );
                let target = cx.read(|cx| {
                    composer
                        .read(cx)
                        .send_target
                        .as_ref()
                        .map(|(key, text)| (key.clone(), text.to_string()))
                });
                assert_eq!(
                    target,
                    Some((
                        "c".to_string(),
                        t!("composer_input.send_button.target_busy_reply").into_owned()
                    )),
                    "the landed busy reply names its destination"
                );

                // Live Cmd-Enter: explicit Steer through the original queue command.
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("now", cx));
                });
                cx.simulate_keystrokes("cmd-enter");
                drive(runtime, cx);
                let logged = engine_for_body.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 2, "{logged:?}");
                assert_eq!(logged[1].0, methods::QUEUE_COMMAND);
                assert_eq!(logged[1].1["command"]["kind"], "steer");
                assert_eq!(logged[1].1["command"]["prompt"], "now");
                assert_eq!(logged[1].1["command"]["request"]["prompt"], "now");

                // Live Alt-Enter: dedicated explicit queue entry -> old QueueCommand.
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("queued explicitly", cx));
                });
                cx.simulate_keystrokes("alt-enter");
                drive(runtime, cx);
                let logged = engine_for_body.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 3, "{logged:?}");
                assert_eq!(logged[2].0, methods::QUEUE_COMMAND);
                assert_eq!(logged[2].1["command"]["kind"], "run");
                assert_eq!(
                    logged[2].1["command"]["request"]["prompt"],
                    "queued explicitly"
                );

                // The Queue button on a live Turn is the explicit queue entry too:
                // it sends the old queue command and shows the queued target.
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("queue button", cx));
                });
                cx.run_until_parked();
                let send_bounds = cx
                    .debug_bounds("composer-send")
                    .expect("live composer renders its Queue button");
                cx.simulate_click(send_bounds.center(), Default::default());
                drive(runtime, cx);
                let logged = engine_for_body.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 4, "{logged:?}");
                assert_eq!(logged[3].0, methods::QUEUE_COMMAND);
                assert_eq!(logged[3].1["command"]["kind"], "run");
                assert_eq!(logged[3].1["command"]["request"]["prompt"], "queue button");
                let target = cx.read(|cx| {
                    composer
                        .read(cx)
                        .send_target
                        .as_ref()
                        .map(|(key, text)| (key.clone(), text.to_string()))
                });
                assert_eq!(
                    target,
                    Some((
                        "c".to_string(),
                        t!("composer_input.send_button.target_queue").into_owned()
                    )),
                    "the queued send names its destination"
                );

                // Idle Cmd-Enter is an ordinary send again.
                cx.update(|window, cx| {
                    use gpui::Focusable as _;
                    composer.update(cx, |composer, cx| {
                        window.focus(&composer.focus_handle(cx), cx);
                    });
                });
                state.update(cx, |state, _| state.end_pending_send("c", "m-live"));
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("idle", cx));
                });
                cx.simulate_keystrokes("cmd-enter");
                drive(runtime, cx);
                let logged = engine_for_body.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 5, "{logged:?}");
                assert_eq!(logged[4].0, methods::SEND_CHAT_MESSAGE);
                assert_eq!(logged[4].1["prompt"], "idle");
            },
        );
    }

    #[gpui::test]
    fn orchestration_composer_routing_falls_back_only_on_unknown_method_and_preserves_retry_identity(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Engine {
            calls: Mutex<Vec<(String, serde_json::Value)>>,
            mode: Mutex<&'static str>,
        }

        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if matches!(method, methods::SEND_CHAT_MESSAGE | methods::QUEUE_COMMAND) {
                    self.calls
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), params.clone()));
                }
                match (*self.mode.lock().unwrap(), method) {
                    ("old", methods::SEND_CHAT_MESSAGE) => {
                        Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()))
                    }
                    ("old", methods::QUEUE_COMMAND) => {
                        holt_rpc::RpcReply::value(&serde_json::json!({}))
                    }
                    ("fail", methods::SEND_CHAT_MESSAGE) => {
                        Err(holt_rpc::RpcError::Failed("transient failure".into()))
                    }
                    ("fail", methods::QUEUE_COMMAND) => {
                        holt_rpc::RpcReply::value(&serde_json::json!({}))
                    }
                    (_, methods::SEND_CHAT_MESSAGE) => {
                        holt_rpc::RpcReply::value(&serde_json::json!({
                            "messageId": params["requestId"],
                            "destination": "busyReply",
                        }))
                    }
                    _ => holt_rpc::RpcReply::value(&serde_json::json!({})),
                }
            }
        }

        // Old backend: only explicit UnknownMethod falls back to QueueCommand
        // with the same request identity and prompt.
        let engine = Arc::new(Engine::default());
        *engine.mode.lock().unwrap() = "old";
        let old_engine = engine.clone();
        with_composer(
            cx,
            engine,
            |_| {},
            move |composer, _state, runtime, cx| {
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("old backend", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                let logged = old_engine.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 2, "{logged:?}");
                assert_eq!(logged[0].0, methods::SEND_CHAT_MESSAGE);
                assert_eq!(logged[1].0, methods::QUEUE_COMMAND);
                let request_id = logged[0].1["requestId"].as_str().unwrap().to_owned();
                assert_eq!(logged[1].1["command"]["messageId"], request_id);
                assert_eq!(logged[1].1["command"]["request"]["prompt"], "old backend");
            },
        );

        // Transport/model failure: no silent route switch; retry re-sends the
        // SAME SendChatMessage requestId and prompt (attachments/options ride
        // the stored params).
        let engine2 = Arc::new(Engine::default());
        *engine2.mode.lock().unwrap() = "fail";
        let fail_engine = engine2.clone();
        with_composer(
            cx,
            engine2,
            |_| {},
            move |composer, _state, runtime, cx| {
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("retry me", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                let first = fail_engine.calls.lock().unwrap().clone();
                assert_eq!(first.len(), 1, "{first:?}");
                assert_eq!(first[0].0, methods::SEND_CHAT_MESSAGE);
                let id = first[0].1["requestId"].as_str().unwrap().to_owned();
                composer.update(cx, |composer, cx| composer.retry_submission(cx));
                drive(runtime, cx);
                let retried = fail_engine.calls.lock().unwrap().clone();
                assert_eq!(retried.len(), 2, "{retried:?}");
                assert_eq!(retried[1].0, methods::SEND_CHAT_MESSAGE);
                assert_eq!(retried[1].1["requestId"], id);
                assert_eq!(retried[1].1["prompt"], "retry me");
                assert_eq!(retried[1].1["modelOptions"], first[0].1["modelOptions"]);
                // If a retry hits an older backend returning UnknownMethod, the
                // fallback QueueCommand preserves the original requestId.
                *fail_engine.mode.lock().unwrap() = "old";
                composer.update(cx, |composer, cx| composer.retry_submission(cx));
                drive(runtime, cx);
                let after_fallback = fail_engine.calls.lock().unwrap().clone();
                assert_eq!(after_fallback.len(), 4, "{after_fallback:?}");
                assert_eq!(after_fallback[2].0, methods::SEND_CHAT_MESSAGE);
                assert_eq!(after_fallback[3].0, methods::QUEUE_COMMAND);
                assert_eq!(after_fallback[3].1["command"]["messageId"], id);
            },
        );

        // Special mode keeps the original queue path.
        let engine3 = Arc::new(Engine::default());
        *engine3.mode.lock().unwrap() = "new";
        let mode_engine = engine3.clone();
        with_composer(
            cx,
            engine3,
            |state| {
                state.chats[0].provider_mode = true;
            },
            move |composer, _state, runtime, cx| {
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("provider mode", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                let logged = mode_engine.calls.lock().unwrap().clone();
                assert_eq!(logged.len(), 1, "{logged:?}");
                assert_eq!(logged[0].0, methods::QUEUE_COMMAND);
                assert_eq!(logged[0].1["command"]["request"]["prompt"], "provider mode");
            },
        );
    }

    #[gpui::test]
    fn orchestration_composer_routing_empty_enter_stays_inert_and_shift_enter_newlines(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Engine {
            calls: Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                _params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if matches!(method, methods::SEND_CHAT_MESSAGE | methods::QUEUE_COMMAND) {
                    self.calls.lock().unwrap().push(method.to_owned());
                }
                holt_rpc::RpcReply::value(&serde_json::json!({}))
            }
        }
        let engine = Arc::new(Engine::default());
        let calls_engine = engine.clone();
        with_composer(
            cx,
            engine,
            |_| {},
            move |composer, _state, runtime, cx| {
                cx.simulate_keystrokes("enter");
                drive(runtime, cx);
                assert!(
                    calls_engine.calls.lock().unwrap().is_empty(),
                    "empty Enter sent"
                );
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("line1", cx));
                });
                cx.simulate_keystrokes("shift-enter");
                drive(runtime, cx);
                assert!(
                    calls_engine.calls.lock().unwrap().is_empty(),
                    "Shift-Enter sent instead of inserting a newline"
                );
                assert_eq!(
                    cx.read(|cx| composer.read(cx).input.read(cx).text().to_string()),
                    "line1\n"
                );
            },
        );
    }

    #[gpui::test]
    fn orchestration_composer_routing_new_chat_skills_and_workflow_keep_old_queue_path(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Engine {
            calls: Mutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if matches!(
                    method,
                    methods::SEND_CHAT_MESSAGE | methods::QUEUE_COMMAND | methods::MUTATE
                ) {
                    self.calls
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), params.clone()));
                    holt_rpc::RpcReply::value(&serde_json::json!({}))
                } else {
                    Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()))
                }
            }
        }

        // Existing chat: a skill mention and `/workflow` are specialized
        // entries and stay on the old queue path.
        let engine = Arc::new(Engine::default());
        let calls_engine = engine.clone();
        with_composer(
            cx,
            engine,
            |_| {},
            move |composer, _state, runtime, cx| {
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("$security-audit go", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("/workflow audit engine", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                let calls = calls_engine.calls.lock().unwrap().clone();
                assert_eq!(calls.len(), 2, "{calls:?}");
                assert_eq!(calls[0].0, methods::QUEUE_COMMAND);
                assert!(
                    calls[0].1["command"]["request"]["prompt"]
                        .as_str()
                        .is_some_and(|prompt| prompt.contains("security-audit")),
                    "{}",
                    calls[0].1
                );
                assert_eq!(calls[1].0, methods::QUEUE_COMMAND);
                assert_eq!(calls[1].1["command"]["request"]["workflowRequested"], true);
            },
        );

        // New chat (no selected chat): the first send keeps createChat and
        // the original QueueCommand path, never SendChatMessage.
        let engine2 = Arc::new(Engine::default());
        let calls_engine2 = engine2.clone();
        let dir = std::env::temp_dir().join(format!("holt-composer-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let defaults_dir = dir.clone();
        with_composer(
            cx,
            engine2,
            move |state| {
                state.data_dir = Some(defaults_dir.clone());
                let defaults = crate::settings::composer::ComposerDefaults {
                    provider: Some("openai".into()),
                    ..Default::default()
                };
                let mut defaults = defaults;
                defaults.remember_model("openai".into(), "openai/gpt-5.4".into(), "GPT-5.4".into());
                defaults.save(&defaults_dir).unwrap();
                state.selected_chat = None;
                state.spaces.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "space-1", "deviceId": "test-device",
                        "path": "/tmp", "createdAt": "2026-12-01T00:00:00Z"
                    }))
                    .unwrap(),
                );
                state.selected_space = Some("space-1".into());
            },
            move |composer, _state, runtime, cx| {
                composer.update(cx, |composer, cx| {
                    composer
                        .input
                        .update(cx, |input, cx| input.set_text("first message", cx));
                    composer.on_submit(cx);
                });
                drive(runtime, cx);
                let calls = calls_engine2.calls.lock().unwrap().clone();
                let queued: Vec<_> = calls
                    .iter()
                    .filter(|(method, _)| method == methods::QUEUE_COMMAND)
                    .collect();
                assert_eq!(queued.len(), 1, "{calls:?}");
                assert_eq!(queued[0].1["command"]["kind"], "run");
                assert_eq!(queued[0].1["command"]["request"]["prompt"], "first message");
                assert!(
                    calls
                        .iter()
                        .all(|(method, _)| method != methods::SEND_CHAT_MESSAGE),
                    "a new chat went through SendChatMessage: {calls:?}"
                );
            },
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
