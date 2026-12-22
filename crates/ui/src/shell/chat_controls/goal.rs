//! The Chat Controls Goal section: the selected chat's objective, status,
//! verified steps and last reason, with an immediate Pause, an armed Resume
//! and a confirmed Stop. The Resume arm's lifecycle lives here — arming, its
//! lapse timer and the chat-switch retire — while the retire is only called
//! from [`Shell::render_chat_controls`], where every frame passes.

use holt_proto::{ChatGoalState, GoalStatus};

use super::*;
use crate::shell::notices::HoltNoticeKind;

/// The Goal section's armed Resume (v0.11.0 feedback): Resume takes the
/// very slot Pause held, so a click landing as the status flipped used to
/// resume at once — and a resumed goal starts its round from whatever
/// Todo stands. The first click arms; only a second inside the window
/// resumes. Keyed like the `SetGoalPaused` call it guards — the chat and
/// the `expectedGeneration` — so a chat switch or a new generation (a
/// resume always opens one) never inherits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoalResumeArm {
    chat_id: String,
    generation: Option<String>,
    at: std::time::Instant,
}

impl GoalResumeArm {
    /// Whether this arm still confirms a Resume of `generation` in `chat_id`,
    /// `window` being how long it waits for the confirming click.
    fn armed_for(&self, chat_id: &str, generation: Option<&str>, window: Duration) -> bool {
        self.chat_id == chat_id
            && self.generation.as_deref() == generation
            && self.at.elapsed() <= window
    }
}

impl Shell {
    /// A chat switch must not leave the Goal Resume arm able to confirm on
    /// a return to its chat: the Goal section only renders under a goal, so
    /// the caller is [`Shell::render_chat_controls`], ahead of its early
    /// returns. Written during render WITHOUT `cx.notify()` — the frame
    /// being built already reflects it, and the arm's timer still runs.
    pub(super) fn clear_goal_resume_arm_on_chat_switch(&mut self, selected: Option<&str>) {
        if self
            .goal_resume_arm
            .as_ref()
            .is_some_and(|arm| Some(arm.chat_id.as_str()) != selected)
        {
            self.goal_resume_arm = None;
        }
    }

    /// How long an armed Goal Resume waits for the confirming click — the
    /// same window as the other arms.
    const GOAL_RESUME_ARM_MS: u64 = 2500;

    /// Arm the Goal section's Resume: the slot's button stays accent-dressed
    /// until the confirming click or this timer's lapse — see
    /// [`GoalResumeArm`].
    fn arm_goal_resume(&mut self, target: crate::goal::GoalTarget, cx: &mut Context<Self>) {
        let arm = GoalResumeArm {
            chat_id: target.chat_id,
            generation: target.generation,
            at: std::time::Instant::now(),
        };
        self.goal_resume_arm = Some(arm.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(Self::GOAL_RESUME_ARM_MS))
                .await;
            this.update(cx, |this, cx| {
                // Generation guard: the timer only retires its own arm.
                if this.goal_resume_arm.as_ref() == Some(&arm) {
                    this.goal_resume_arm = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn chat_controls_goal_section(
        &mut self,
        goal: &ChatGoalState,
        phase: Option<LoopPhase>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_tint = goal_status_tint(phase, theme);
        let stopped = goal.status != GoalStatus::Active;
        let blocked = goal.status == GoalStatus::Blocked;
        let winding_down = matches!(phase, Some(LoopPhase::Stopping));
        let pause_available = if stopped {
            matches!(phase, Some(LoopPhase::Paused | LoopPhase::Blocked))
        } else {
            !winding_down
        };
        let target = crate::goal::GoalTarget::selected(self.state.read(cx));
        let window = Duration::from_millis(Self::GOAL_RESUME_ARM_MS);
        let resume_armed = stopped
            && pause_available
            && target.as_ref().is_some_and(|target| {
                self.goal_resume_arm.as_ref().is_some_and(|arm| {
                    arm.armed_for(&target.chat_id, target.generation.as_deref(), window)
                })
            });
        let pause_tooltip = if stopped {
            t!(if resume_armed {
                "sidebar_spaces.state_card.resume_confirm_tooltip"
            } else {
                "sidebar_spaces.state_card.resume_tooltip"
            })
        } else {
            t!("sidebar_spaces.state_card.pause_tooltip")
        };
        let mut section = div()
            .debug_selector(|| "chat-controls-goal-section".into())
            .flex_none()
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::icons::icon(crate::icons::TARGET)
                            .size(px(14.0))
                            .flex_none()
                            .text_color(status_tint),
                    )
                    .child(
                        div()
                            .debug_selector(|| "chat-controls-goal-name".into())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(goal_title(goal)),
                    )
                    .child(
                        div()
                            .id("chat-controls-goal-pause")
                            .debug_selector(|| "chat-controls-goal-pause".into())
                            .flex_none()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(pause_available, |el| {
                                el.cursor_pointer()
                                    .hover(|el| el.bg(crate::theme::ink(0.06)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let Some(target) = target.as_ref() else {
                                            return;
                                        };
                                        if !stopped {
                                            this.set_goal_paused_from_controls(true, cx);
                                        } else if this.goal_resume_arm.as_ref().is_some_and(|arm| {
                                            arm.armed_for(
                                                &target.chat_id,
                                                target.generation.as_deref(),
                                                window,
                                            )
                                        }) {
                                            this.goal_resume_arm = None;
                                            this.set_goal_paused_from_controls(false, cx);
                                        } else {
                                            this.arm_goal_resume(target.clone(), cx);
                                        }
                                    }))
                            })
                            .when(!pause_available, |el| el.opacity(0.45))
                            .when(resume_armed, |el| el.bg(theme.accent.opacity(0.12)))
                            .tooltip(move |_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(pause_tooltip.clone().into())
                                })
                                .into()
                            })
                            .child(
                                crate::icons::icon(if stopped {
                                    crate::icons::PLAY
                                } else {
                                    crate::icons::PAUSE
                                })
                                .size(px(13.0))
                                .text_color(if resume_armed {
                                    theme.accent
                                } else {
                                    theme.text_muted
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("chat-controls-goal-stop")
                            .debug_selector(|| "chat-controls-goal-stop".into())
                            .flex_none()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|el| el.bg(crate::theme::ink(0.06)))
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("sidebar_spaces.state_card.clear_tooltip").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_goal_from_controls(window, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::CLOSE_CIRCLE)
                                    .size(px(13.0))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .pl(px(20.0))
                    .child(goal_status(goal, phase, theme, cx)),
            )
            .child(
                div()
                    .debug_selector(|| "chat-controls-goal-objective".into())
                    .min_w_0()
                    .pl(px(20.0))
                    .line_clamp(5)
                    .text_size(crate::typography::ui_rems(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(goal.text.clone())),
            );
        if !goal.steps.is_empty() {
            let verified = goal.steps.iter().filter(|step| step.done).count();
            let total = goal.steps.len();
            section = section.child(
                div()
                    .id("chat-controls-goal-verified")
                    .debug_selector(|| "chat-controls-goal-verified".into())
                    .pl(px(20.0))
                    .mt(px(2.0))
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_faint)
                    .child(t!(
                        "sidebar_spaces.state_card.verified_count",
                        verified = verified,
                        total = total
                    ))
                    .tooltip(move |_, cx| {
                        cx.new(|_| {
                            crate::popover::TextTooltip(
                                t!(
                                    "sidebar_spaces.state_card.verified_tooltip",
                                    verified = verified,
                                    total = total
                                )
                                .into(),
                            )
                        })
                        .into()
                    }),
            );
        }
        if let Some(reason) = goal_reason_line(goal) {
            section = section.child(
                div()
                    .debug_selector(|| "chat-controls-goal-reason".into())
                    .pl(px(20.0))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(5.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .line_height(px(17.0))
                    .text_color(if blocked {
                        status_tint
                    } else {
                        theme.text_faint
                    })
                    .when(blocked, |el| {
                        el.child(
                            crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                                .size(px(12.0))
                                .flex_none()
                                .mt(px(2.0)),
                        )
                    })
                    .child(div().min_w_0().line_clamp(4).child(reason)),
            );
        }
        section.into_any_element()
    }

    fn set_goal_paused_from_controls(&mut self, paused: bool, cx: &mut Context<Self>) {
        if !paused
            && !matches!(
                crate::goal::loop_phase(self.state.read(cx)),
                Some(LoopPhase::Paused | LoopPhase::Blocked)
            )
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                t!("sidebar_spaces.state_card.goal_engine_unreachable").into(),
                cx,
            );
            return;
        };
        let Some(target) = crate::goal::GoalTarget::selected(self.state.read(cx)) else {
            return;
        };
        let request = if paused {
            None
        } else {
            self.state.read(cx).selected_chat_row().and_then(|chat| {
                crate::goal::run_request_for_chat(
                    chat,
                    self.composer.read(cx).pickers().read(cx),
                    cx,
                )
            })
        };
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::SET_GOAL_PAUSED,
                    serde_json::json!({
                        "chatId": target.chat_id,
                        "expectedGeneration": target.generation,
                        "paused": paused,
                        "request": request,
                    }),
                )
                .await;
            if let Err(error) = result {
                tracing::warn!(error = %error, "SetGoalPaused from Chat Controls failed");
                let _ = this.update(cx, |this, cx| {
                    let message = if paused {
                        t!("sidebar_spaces.state_card.pause_failed", error = error)
                    } else {
                        t!("sidebar_spaces.state_card.resume_failed", error = error)
                    };
                    this.push_holt_notice(HoltNoticeKind::Error, message.into(), cx);
                });
            }
        })
        .detach();
    }

    fn clear_goal_from_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                t!("sidebar_spaces.state_card.goal_engine_unreachable").into(),
                cx,
            );
            return;
        };
        let Some(target) = crate::goal::GoalTarget::selected(self.state.read(cx)) else {
            return;
        };
        let confirmation = crate::goal::confirm_clear(window, cx);
        cx.spawn(async move |this, cx| {
            if !confirmation.await
                || !this
                    .update(cx, |this, cx| target.is_current(this.state.read(cx)))
                    .unwrap_or(false)
            {
                return;
            }
            let result = engine
                .client()
                .call(
                    methods::CLEAR_GOAL,
                    serde_json::json!({
                        "chatId": target.chat_id,
                        "expectedGeneration": target.generation,
                    }),
                )
                .await;
            match result {
                Ok(_) => {
                    let _ = this.update(cx, |this, cx| {
                        this.push_holt_notice(
                            HoltNoticeKind::Plain,
                            t!("sidebar_spaces.state_card.goal_cleared").into(),
                            cx,
                        );
                    });
                }
                Err(error) => {
                    tracing::warn!(error = %error, "ClearGoal from Chat Controls failed");
                    let _ = this.update(cx, |this, cx| {
                        this.push_holt_notice(
                            HoltNoticeKind::Error,
                            t!("sidebar_spaces.state_card.clear_failed", error = error).into(),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}

fn goal_title(goal: &ChatGoalState) -> SharedString {
    goal.name
        .clone()
        .unwrap_or_else(|| t!("sidebar_spaces.state_card.goal_fallback").into_owned())
        .into()
}

/// One compact phase/round label. A later round keeps its number in every
/// phase, while blocked additionally gets its own icon and tint.
fn goal_status_label(goal: &ChatGoalState, phase: LoopPhase) -> SharedString {
    let verb: Cow<'static, str> = match phase {
        LoopPhase::Starting => t!("sidebar_spaces.state_card.status_starting"),
        LoopPhase::Working => t!("sidebar_spaces.state_card.status_working"),
        LoopPhase::Checking => t!("sidebar_spaces.state_card.status_checking"),
        LoopPhase::Queued => t!("sidebar_spaces.state_card.status_queued"),
        LoopPhase::AwaitingAnswer => t!("sidebar_spaces.state_card.status_awaiting"),
        LoopPhase::Paused => t!("sidebar_spaces.state_card.status_paused"),
        LoopPhase::Blocked => t!("sidebar_spaces.state_card.status_blocked"),
        LoopPhase::Stopping => t!("sidebar_spaces.state_card.status_stopping"),
    };
    if goal.iteration == 0 || phase == LoopPhase::Starting {
        verb.into()
    } else {
        t!(
            "sidebar_spaces.state_card.status_round",
            n = goal.iteration,
            verb = verb
        )
        .into()
    }
}

fn goal_status(
    goal: &ChatGoalState,
    phase: Option<LoopPhase>,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let live = matches!(
        phase,
        Some(LoopPhase::Starting | LoopPhase::Working | LoopPhase::Checking)
    );
    let opacity = if live {
        let beat = motion::pulse_delta(&motion::HOLT_PULSE, cx.entity_id(), cx);
        motion::lerp(0.5, 1.0, motion::pulse_wave(beat))
    } else {
        1.0
    };
    div()
        .flex_none()
        .text_size(crate::typography::ui_rems(11.5))
        .line_height(px(17.0))
        .text_color(goal_status_tint(phase, theme))
        .opacity(opacity)
        .child(phase.map_or_else(
            || t!("sidebar_spaces.state_card.status_unavailable").into(),
            |phase| goal_status_label(goal, phase),
        ))
        .into_any_element()
}

fn goal_status_tint(phase: Option<LoopPhase>, theme: &Theme) -> gpui::Hsla {
    match phase {
        Some(LoopPhase::Blocked) => crate::theme::AccentColor::Orange.primary(theme.appearance),
        Some(LoopPhase::AwaitingAnswer) => theme.accent,
        Some(LoopPhase::Paused) => theme.text_muted,
        _ => theme.text_faint,
    }
}

fn goal_reason_line(goal: &ChatGoalState) -> Option<String> {
    if goal.eval_failures > 0 {
        return Some(
            t!(
                "sidebar_spaces.state_card.verifier_failed",
                count = goal.eval_failures
            )
            .into(),
        );
    }
    goal.last_reason.clone()
}

#[cfg(test)]
mod tests;
