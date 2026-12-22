//! The Chat Controls Mode section: the row's active Mode (Plan or Provider)
//! with its explanation and the existing Exit RPC. Plan wins when both flags
//! are somehow set; the engine keeps them mutually exclusive.

use super::*;
use crate::shell::notices::HoltNoticeKind;

/// What the Mode section shows and does for one active mode. Plan wins when
/// both flags are somehow set; the engine keeps them mutually exclusive.
#[derive(Debug, Clone)]
pub(super) struct ModeControl {
    icon: &'static str,
    name: Cow<'static, str>,
    status: Cow<'static, str>,
    blurb: Cow<'static, str>,
    tooltip: Cow<'static, str>,
    method: &'static str,
}

pub(super) fn mode_control_for(chat: &Chat) -> Option<ModeControl> {
    if let Some(plan) = chat.plan_mode.as_ref() {
        return Some(ModeControl {
            icon: crate::icons::CHECKLIST,
            name: t!("sidebar_spaces.state_card.plan_name"),
            status: t!("sidebar_spaces.state_card.plan_status"),
            blurb: t!(
                "sidebar_spaces.state_card.plan_blurb",
                mode = crate::pickers::mode_label(plan.entry_permission_mode)
            ),
            tooltip: t!("sidebar_spaces.state_card.plan_leave_tooltip"),
            method: methods::EXIT_PLAN_MODE,
        });
    }
    if chat.provider_mode {
        return Some(ModeControl {
            icon: crate::icons::CLOUD,
            name: t!("sidebar_spaces.state_card.provider_name"),
            status: t!("sidebar_spaces.state_card.provider_status"),
            blurb: t!("sidebar_spaces.state_card.provider_blurb"),
            tooltip: t!("sidebar_spaces.state_card.provider_leave_tooltip"),
            method: methods::EXIT_PROVIDER_MODE,
        });
    }
    None
}

impl Shell {
    pub(super) fn chat_controls_mode_section(
        &mut self,
        mode: ModeControl,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let method = mode.method;
        let tooltip: SharedString = mode.tooltip.into();
        div()
            .debug_selector(|| "chat-controls-mode-section".into())
            .flex_none()
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::icons::icon(mode.icon)
                            .size(px(14.0))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(mode.name),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(crate::typography::ui_rems(11.5))
                            .text_color(theme.text_faint)
                            .child(mode.status),
                    )
                    .child(
                        div()
                            .id("chat-controls-mode-exit")
                            .debug_selector(|| "chat-controls-mode-exit".into())
                            .flex_none()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|el| el.bg(crate::theme::ink(0.06)))
                            .tooltip(move |_, cx| {
                                cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                                    .into()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.exit_mode_from_chat_controls(method, cx);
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
                    .min_w_0()
                    .pl(px(20.0))
                    .line_clamp(4)
                    .text_size(crate::typography::ui_rems(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.text_faint)
                    .child(mode.blurb),
            )
            .into_any_element()
    }

    fn exit_mode_from_chat_controls(&mut self, method: &'static str, cx: &mut Context<Self>) {
        let mode = if method == methods::EXIT_PLAN_MODE {
            t!("sidebar_spaces.state_card.plan_name")
        } else {
            t!("sidebar_spaces.state_card.provider_name")
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                t!(
                    "sidebar_spaces.state_card.mode_engine_unreachable",
                    mode = mode
                )
                .into(),
                cx,
            );
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Err(error) = engine
                .client()
                .call(method, serde_json::json!({ "chatId": chat_id }))
                .await
            {
                tracing::warn!(error = %error, method, "leaving a mode from Chat Controls failed");
                let _ = this.update(cx, |this, cx| {
                    this.push_holt_notice(
                        HoltNoticeKind::Error,
                        t!(
                            "sidebar_spaces.state_card.mode_leave_failed",
                            mode = mode,
                            error = error
                        )
                        .into(),
                        cx,
                    );
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests;
