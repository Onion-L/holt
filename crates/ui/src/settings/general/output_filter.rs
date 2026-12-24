//! The engine snapshots this device preference once per Turn. Only change
//! the selected row after it acknowledges the save.
use gpui::{
    AnyElement, Context, Entity, IntoElement, MouseButton, Render, Window, div, prelude::*, px,
};
use holt_proto::{OutputFilterMode as Mode, OutputFilterState};
use holt_rpc::methods;

use super::{CONTROL_WIDTH, GROUP_GAP, group_header, group_row, group_rows, row_text};
use crate::{
    i18n::t,
    popover::{self, Popup},
    settings::widgets,
    state::AppState,
    theme::Theme,
};

pub(super) struct OutputFilterGroup {
    state: Entity<AppState>,
    snapshot: Option<OutputFilterState>,
    menu: Popup<()>,
    busy: bool,
    error: Option<String>,
    unavailable: bool,
}

fn label(mode: Mode) -> String {
    match mode {
        Mode::Off => t!("settings_general_appearance.filter.disabled"),
        Mode::Shadow => t!("settings_general_appearance.filter.shadow"),
        Mode::On => t!("settings_general_appearance.filter.enabled"),
    }
    .into_owned()
}

impl OutputFilterGroup {
    pub(super) fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut group = Self {
            state,
            snapshot: None,
            menu: Popup::default(),
            busy: false,
            error: None,
            unavailable: false,
        };
        group.request(None, cx);
        group
    }

    fn request(&mut self, mode: Option<Mode>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some(crate::state::engine_not_connected().into());
            return;
        };
        let (method, params) = match mode {
            None => (methods::GET_OUTPUT_FILTER_SETTINGS, serde_json::json!({})),
            Some(mode) => (
                methods::SAVE_OUTPUT_FILTER_SETTINGS,
                serde_json::json!({"mode":mode}),
            ),
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            this.update(cx, |group, cx| {
                group.busy = false;
                match result {
                    Ok(value) => match serde_json::from_value(value) {
                        Ok(state) => group.snapshot = Some(state),
                        Err(err) => group.error = Some(err.to_string()),
                    },
                    Err(holt_rpc::RpcError::UnknownMethod(_)) => group.unavailable = true,
                    Err(err) => group.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.menu.begin_close() {
            popover::reap_popup(cx, |group| &mut group.menu);
        }
    }

    fn picker(&self, selected: Mode, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let options = [
            (Mode::Off, "output-filter-off"),
            (Mode::Shadow, "output-filter-shadow"),
            (Mode::On, "output-filter-on"),
        ];
        let rows = options.into_iter().map(|(mode, id)| {
            popover::menu_row(theme, mode == selected, id)
                .id(id)
                .debug_selector(move || id.into())
                .on_click(cx.listener(move |group, _, _, cx| {
                    cx.stop_propagation();
                    group.close(cx);
                    if mode != selected {
                        group.request(Some(mode), cx);
                    }
                    cx.notify();
                }))
                .child(div().flex_1().truncate().child(label(mode)))
                .when(mode == selected, |row| {
                    row.child(
                        crate::icons::icon(crate::icons::CHECK)
                            .size(px(14.))
                            .text_color(theme.accent),
                    )
                })
                .into_any_element()
        });
        let menu = popover::popover_card(theme)
            .id("output-filter-options")
            .w(px(CONTROL_WIDTH))
            .flex()
            .flex_col()
            .gap(px(2.))
            .on_mouse_down_out(cx.listener(|group, _, _, cx| group.close(cx)))
            .children(rows)
            .into_any_element();
        widgets::dropdown_trigger(theme, CONTROL_WIDTH, self.menu.is_open())
            .id("output-filter-dropdown")
            .debug_selector(|| "output-filter-dropdown".into())
            .when(self.busy, |trigger| trigger.opacity(0.55))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|group, _, _, _| group.menu.note_trigger_press()),
            )
            .on_click(cx.listener(|group, _, _, cx| {
                if group.menu.take_press_was_open() || group.menu.is_open() {
                    group.close(cx);
                } else if !group.busy {
                    group.menu.open(());
                }
                cx.notify();
            }))
            .child(div().flex_1().min_w_0().truncate().child(label(selected)))
            .child(
                crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                    .size(px(14.))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            .when_some(self.menu.get().cloned(), |trigger, _| {
                trigger.child(popover::anchored_menu_below_with_priority(
                    "output-filter-menu",
                    menu,
                    self.menu.closing_since(),
                    popover::ABOVE_SETTINGS_PRIORITY,
                ))
            })
            .into_any_element()
    }
}

impl Render for OutputFilterGroup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.unavailable {
            return div().into_any_element();
        }
        let theme = Theme::of(cx).clone();
        let mut body = div().mt(px(GROUP_GAP)).child(group_header(
            &theme,
            &t!("settings_general_appearance.filter.title"),
            None,
            &t!("settings_general_appearance.filter.description"),
        ));
        if let Some(state) = &self.snapshot {
            let mode = state.settings.mode;
            let hint = match mode {
                Mode::Off => t!("settings_general_appearance.filter.off_hint"),
                Mode::Shadow => t!("settings_general_appearance.filter.shadow_hint"),
                Mode::On => t!("settings_general_appearance.filter.on_hint"),
            };
            body = body.child(
                group_rows().child(
                    group_row()
                        .child(row_text(
                            &theme,
                            &t!("settings_general_appearance.filter.mode"),
                            &hint,
                        ))
                        .child(self.picker(mode, &theme, cx)),
                ),
            );
            if mode != Mode::Off {
                let groups = if mode == Mode::Shadow {
                    &state.shadow
                } else {
                    &state.on
                };
                let (calls, hits, saved) = groups.values().fold((0, 0, 0), |(c, h, s), r| {
                    (
                        c + r.calls,
                        h + r.matched,
                        s + r.original_tokens.saturating_sub(r.output_tokens),
                    )
                });
                let summary = match mode {
                    Mode::Shadow => t!(
                        "settings_general_appearance.filter.estimate",
                        hits = hits,
                        calls = calls,
                        saved = saved
                    ),
                    _ => t!(
                        "settings_general_appearance.filter.reduced",
                        hits = hits,
                        calls = calls,
                        saved = saved,
                        reads = state.readbacks
                    ),
                };
                let breakdown = groups
                    .iter()
                    .filter(|(_, row)| row.matched > 0)
                    .map(|(key, row)| {
                        let name = match key.as_str() {
                            "tests" => t!("settings_general_appearance.filter.tests"),
                            "search" => t!("settings_general_appearance.filter.search"),
                            "logs" => t!("settings_general_appearance.filter.logs"),
                            "diagnostics" => t!("settings_general_appearance.filter.diagnostics"),
                            "cargo" => "Cargo".into(),
                            "git" => "Git".into(),
                            "node" => "Node.js".into(),
                            other => other.into(),
                        };
                        format!(
                            "{name} −{}",
                            row.original_tokens.saturating_sub(row.output_tokens)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" · ");
                let stats = div()
                    .flex_1()
                    .min_w_0()
                    .child(widgets::row_description(&theme, summary))
                    .when(!breakdown.is_empty(), |div| {
                        div.child(widgets::row_description(&theme, breakdown))
                    });
                body = body.child(
                    group_row().child(stats).child(
                        widgets::quiet_text_button(&theme)
                            .id("refresh-output-filter")
                            .hover(|row| row.text_color(theme.text))
                            .on_click(cx.listener(|group, _, _, cx| group.request(None, cx)))
                            .child(t!("settings_general_appearance.filter.refresh")),
                    ),
                );
            }
        } else if self.busy {
            body = body.child(popover::skeleton_rows(
                "output-filter-loading",
                &theme,
                1,
                cx.entity_id(),
                cx,
            ));
        }
        if let Some(error) = &self.error {
            body = body.child(widgets::error_strip(&theme, error.clone()));
        }
        body.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_rpc::{RpcError, RpcReply};

    struct Engine;

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for Engine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            let mut state = OutputFilterState::default();
            match method {
                methods::GET_OUTPUT_FILTER_SETTINGS => {}
                methods::SAVE_OUTPUT_FILTER_SETTINGS if params["mode"] == "on" => {
                    return Err(RpcError::Failed("disk full".into()));
                }
                methods::SAVE_OUTPUT_FILTER_SETTINGS => {
                    state.settings = serde_json::from_value(params).unwrap()
                }
                _ => return Err(RpcError::UnknownMethod(method.to_owned())),
            }
            RpcReply::value(&state)
        }
    }

    #[gpui::test]
    fn picker_keeps_the_last_saved_mode_on_error(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::motion::set_reduced_motion(cx, true);
        });
        let state = cx.new(|_| AppState::new());
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(std::sync::Arc::new(Engine))
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (page, visual) = cx.add_window_view(|_, cx| OutputFilterGroup::new(state, cx));
        for (option, expected, error) in [
            (None, Mode::Off, false),
            (Some("output-filter-shadow"), Mode::Shadow, false),
            (Some("output-filter-on"), Mode::Shadow, true),
        ] {
            if let Some(option) = option {
                for id in ["output-filter-dropdown", option] {
                    let bounds = visual
                        .debug_bounds(id)
                        .unwrap_or_else(|| panic!("missing {id}"));
                    visual.simulate_click(bounds.center(), Default::default());
                    visual.run_until_parked();
                }
            }
            for _ in 0..8 {
                runtime.block_on(async { tokio::task::yield_now().await });
                visual.run_until_parked();
            }
            page.update(&mut *visual, |page, _| {
                assert_eq!(page.snapshot.as_ref().unwrap().settings.mode, expected);
                assert_eq!(page.error.is_some(), error);
                assert!(!page.busy);
            });
        }
    }
}
