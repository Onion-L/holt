//! The Add Provider dialog: the manual definition form, the page's top
//! action row, and client-side shape checks.

use super::*;

/// The custom-provider creation form's fields: (key, placeholder). The
/// placeholders are catalog lookups, so this is a function, not a const.
pub(super) fn new_provider_fields() -> [(&'static str, Cow<'static, str>); 5] {
    [
        (
            "id",
            t!("settings_providers_usage.providers.add_dialog.placeholder_provider_id"),
        ),
        (
            "name",
            t!("settings_providers_usage.providers.add_dialog.placeholder_display_name"),
        ),
        (
            "baseUrl",
            t!("settings_providers_usage.providers.add_dialog.placeholder_base_url"),
        ),
        (
            "defaultApi",
            t!("settings_providers_usage.providers.add_dialog.placeholder_default_api"),
        ),
        (
            "apiKey",
            t!("settings_providers_usage.providers.add_dialog.placeholder_api_key"),
        ),
    ]
}

/// The page's top action row: the manual Add Provider button next to the
/// global reset ghost button, all pushed right by a spacer; the reset opens
/// the confirm dialog.
pub(super) fn top_action_row(theme: &Theme, cx: &mut Context<ProvidersPage>) -> AnyElement {
    let danger = theme.danger;
    let danger_muted = theme.danger_muted;
    let hover_theme = theme.clone();
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .pb(px(6.0))
        .child(div().flex_1())
        .child(
            action_button(theme)
                .id("open-add-provider")
                .debug_selector(|| "open-add-provider".into())
                .hover(move |style| widgets::ghost_hover(&hover_theme, style))
                .on_click(cx.listener(|page, _, _, cx| page.open_add_dialog(cx)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            crate::icons::icon(crate::icons::PLUS)
                                .size(px(13.0))
                                .text_color(theme.text_muted),
                        )
                        .child(t!(
                            "settings_providers_usage.providers.add_dialog.add_provider"
                        )),
                ),
        )
        .child(
            widgets::ghost_action(theme)
                .id("reset-all-providers")
                .debug_selector(|| "reset-all-providers".into())
                .hover(move |style| style.bg(danger.opacity(0.10)).text_color(danger_muted))
                .on_click(cx.listener(|page, _, _, cx| {
                    page.confirm_reset_all = true;
                    cx.notify();
                }))
                .child(t!(
                    "settings_providers_usage.providers.add_dialog.reset_all_providers"
                )),
        )
        .into_any_element()
}

/// The Add Provider dialog: a grouped definition form with a separate
/// action bar. Rendered through `popover::modal` from the page.
pub(super) fn add_provider_dialog(
    page: &mut ProvidersPage,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    popover::dialog_card(theme)
        .id("add-provider-card")
        .debug_selector(|| "add-provider-card".into())
        .on_mouse_down_out(cx.listener(|page, _, _, cx| {
            if page.add_api_menu.get().is_some() {
                page.close_add_api_menu(cx);
            } else {
                page.close_add_dialog(cx);
            }
        }))
        .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                if page.add_api_menu.get().is_some() {
                    page.close_add_api_menu(cx);
                } else {
                    page.close_add_dialog(cx);
                }
                cx.stop_propagation();
            }
        }))
        .w(px(620.0))
        .p(px(0.0))
        .gap(px(0.0))
        .rounded(px(18.0))
        .border_color(theme.border_strong)
        .child(
            div()
                .px(px(24.0))
                .pt(px(24.0))
                .pb(px(20.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    popover::dialog_title(
                        theme,
                        &t!("settings_providers_usage.providers.add_dialog.add_provider"),
                    )
                    .debug_selector(|| "add-provider-title".into()),
                )
                .child(
                    popover::dialog_body(
                        theme,
                        t!("settings_providers_usage.providers.add_dialog.description"),
                    )
                    .debug_selector(|| "add-provider-description".into()),
                ),
        )
        .child(
            div()
                .px(px(24.0))
                .pb(px(24.0))
                .flex()
                .flex_col()
                .child(manual_tab(page, theme, cx)),
        )
        .child(
            div()
                .id("add-provider-actions")
                .debug_selector(|| "add-provider-actions".into())
                .border_t_1()
                .border_color(theme.border)
                .px(px(24.0))
                .pt(px(16.0))
                .pb(px(20.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(10.0))
                .child(
                    action_button(theme)
                        .id("cancel-custom-provider")
                        .debug_selector(|| "cancel-custom-provider".into())
                        .h(px(38.0))
                        .px(px(16.0))
                        .bg(theme.input_glass_bg())
                        .text_size(crate::typography::ui_rems(widgets::ROW_TITLE_SIZE))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .hover(move |style| widgets::ghost_hover(theme, style))
                        .on_click(cx.listener(|page, _, _, cx| page.close_add_dialog(cx)))
                        .child(t!("settings_providers_usage.providers.cancel")),
                )
                .child(
                    popover::btn_primary(
                        theme,
                        &t!("settings_providers_usage.providers.add_dialog.save_provider"),
                    )
                    .id("save-custom-provider")
                    .debug_selector(|| "save-custom-provider".into())
                    .h(px(38.0))
                    .px(px(16.0))
                    .py(px(0.0))
                    .bg(theme.accent_strong)
                    .text_color(theme.on_accent)
                    .on_click(cx.listener(|page, _, _, cx| page.save_custom_provider(cx))),
                ),
        )
        .into_any_element()
}

/// The Add Provider dialog's API-dialect dropdown. The engine's registered
/// dialects are a closed set, so the field is a picker rather than free text.
pub(super) fn add_api_dropdown(
    page: &ProvidersPage,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let selected = page
        .new_provider_inputs
        .get("defaultApi")
        .map(|input| input.read(cx).text().to_string())
        .unwrap_or_default();
    let showing_placeholder = selected.is_empty();
    let selected_label = if showing_placeholder {
        t!("settings_providers_usage.providers.add_dialog.placeholder_default_api").into_owned()
    } else {
        selected
    };
    let rows: Vec<AnyElement> = page
        .api_dialects
        .ready()
        .map(|dialects| {
            dialects
                .iter()
                .map(|dialect| {
                    let picked = dialect.clone();
                    let selector = format!("add-provider-api-option-{dialect}");
                    popover::menu_row(
                        theme,
                        *dialect == selected_label,
                        format!("add-provider-api-row-{dialect}"),
                    )
                    .id(SharedString::from(format!("add-provider-api-{dialect}")))
                    .debug_selector(move || selector.clone())
                    .on_click(
                        cx.listener(move |page, _, _, cx| page.pick_add_api(picked.clone(), cx)),
                    )
                    .child(
                        div()
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(widgets::ROW_TITLE_SIZE))
                            .child(SharedString::from(dialect.clone())),
                    )
                    .into_any_element()
                })
                .collect()
        })
        .unwrap_or_default();
    let menu = popover::popover_card(theme)
        .w(px(300.0))
        .occlude()
        .on_mouse_down_out(cx.listener(|page, _, _, cx| page.close_add_api_menu(cx)))
        .children(rows)
        .into_any_element();
    div()
        .id("add-provider-api-dropdown")
        .debug_selector(|| "add-provider-api-dropdown".into())
        .relative()
        .h(px(36.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(theme.input_glass_bg())
        .cursor_pointer()
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|page, _, _, _| page.add_api_menu.note_trigger_press()),
        )
        .on_click(cx.listener(|page, _, _, cx| page.toggle_add_api_menu(cx)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.font_mono.clone())
                .text_size(crate::typography::ui_rems(crate::composer::INPUT_TEXT_SIZE))
                .text_color(if showing_placeholder {
                    theme.text_faint
                } else {
                    theme.text
                })
                .child(SharedString::from(selected_label)),
        )
        .child(
            crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                .size(px(12.0))
                .flex_none()
                .text_color(theme.text_muted),
        )
        .when_some(page.add_api_menu.get(), |trigger, _| {
            trigger.child(popover::anchored_menu_below_end_with_priority(
                "add-provider-api-menu",
                menu,
                page.add_api_menu.closing_since(),
                popover::ABOVE_MODAL_PRIORITY,
            ))
        })
        .into_any_element()
}

/// The custom-provider definition form.
pub(super) fn manual_tab(
    page: &ProvidersPage,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let inputs = &page.new_provider_inputs;
    let logo_name = page.new_provider_logo.as_deref().map(|path| {
        SharedString::from(
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    });
    let api_dropdown = add_api_dropdown(page, theme, cx);
    let input_control = |key: &'static str| {
        let input = inputs
            .get(key)
            .unwrap_or_else(|| panic!("the {key} field exists"))
            .clone();
        bordered_input(theme, input).w_full().into_any_element()
    };
    let row = |key: &'static str, label: Cow<'static, str>, control: AnyElement| {
        div()
            .w_full()
            .min_h(px(56.0))
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(16.0))
            .border_b_1()
            .border_color(theme.border)
            .child(
                widgets::field_label(theme, label)
                    .debug_selector(move || format!("new-provider-{key}-label"))
                    .w(px(138.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .debug_selector(move || format!("new-provider-{key}-control"))
                    .flex_1()
                    .min_w_0()
                    .child(control),
            )
    };
    let group = div()
        .id("add-provider-details")
        .debug_selector(|| "add-provider-details".into())
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(Theme::PANEL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_card)
        .overflow_hidden()
        .child(row(
            "id",
            t!("settings_providers_usage.providers.add_dialog.field_provider_id"),
            input_control("id"),
        ))
        .child(row(
            "name",
            t!("settings_providers_usage.providers.add_dialog.field_display_name"),
            input_control("name"),
        ))
        .child(row(
            "baseUrl",
            t!("settings_providers_usage.providers.add_dialog.field_base_url"),
            input_control("baseUrl"),
        ))
        .child(row(
            "defaultApi",
            t!("settings_providers_usage.providers.add_dialog.field_default_api"),
            api_dropdown,
        ))
        .child(row(
            "apiKey",
            t!("settings_providers_usage.providers.add_dialog.field_api_key"),
            input_control("apiKey"),
        ))
        .child(
            div()
                .w_full()
                .min_h(px(62.0))
                .px(px(14.0))
                .py(px(10.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(16.0))
                .child(
                    widgets::field_label(
                        theme,
                        t!("settings_providers_usage.providers.add_dialog.logo_optional"),
                    )
                    .debug_selector(|| "new-provider-logo-label".into())
                    .w(px(138.0))
                    .flex_none()
                    .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .debug_selector(|| "new-provider-logo-control".into())
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            action_button(theme)
                                .flex_none()
                                .id("choose-new-provider-logo")
                                .debug_selector(|| "choose-new-provider-logo".into())
                                .hover(move |style| widgets::ghost_hover(theme, style))
                                .on_click(
                                    cx.listener(|page, _, _, cx| page.pick_new_provider_logo(cx)),
                                )
                                .child(t!(
                                    "settings_providers_usage.providers.add_dialog.choose_image"
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(crate::typography::ui_rems(
                                    widgets::ROW_DESCRIPTION_SIZE,
                                ))
                                .text_color(theme.text_muted)
                                .child(logo_name.clone().unwrap_or_else(|| {
                                    t!("settings_providers_usage.providers.add_dialog.logo_hint")
                                        .into()
                                })),
                        )
                        .children(logo_name.map(|_| {
                            widgets::ghost_action(theme)
                                .flex_none()
                                .id("clear-new-provider-logo")
                                .debug_selector(|| "clear-new-provider-logo".into())
                                .hover(move |style| widgets::ghost_hover(theme, style))
                                .on_click(cx.listener(|page, _, _, cx| {
                                    page.new_provider_logo = None;
                                    cx.notify();
                                }))
                                .child(t!("settings_providers_usage.providers.add_dialog.clear"))
                        })),
                ),
        );
    div()
        .w_full()
        .flex()
        .flex_col()
        .child(group)
        .children(
            page.new_provider_error
                .clone()
                .map(|message| widgets::error_strip(theme, message)),
        )
        .into_any_element()
}

/// Client-side checks for a new custom provider — the quick feedback before
/// the engine's authoritative validation replies. A custom provider is an
/// explicit user choice of endpoint, so both schemes pass here; the engine
/// still rejects URLs that are not usable http(s) endpoints.
pub(super) fn base_url_problem(base_url: &str) -> Option<String> {
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Some(
            t!("settings_providers_usage.providers.add_dialog.error_base_url_scheme").into_owned(),
        );
    }
    None
}

pub(super) fn new_provider_problem(id: &str, base_url: &str, default_api: &str) -> Option<String> {
    if id.is_empty() {
        return Some(
            t!("settings_providers_usage.providers.add_dialog.error_id_required").into_owned(),
        );
    }
    if id.contains('/') {
        return Some(
            t!("settings_providers_usage.providers.add_dialog.error_id_slash").into_owned(),
        );
    }
    if let Some(problem) = base_url_problem(base_url) {
        return Some(problem);
    }
    if default_api.is_empty() {
        return Some(
            t!("settings_providers_usage.providers.add_dialog.error_api_required").into_owned(),
        );
    }
    None
}

impl ProvidersPage {
    pub(super) fn open_add_dialog(&mut self, cx: &mut Context<Self>) {
        self.add_dialog = true;
        for (key, placeholder) in new_provider_fields() {
            // The key field is masked like every other key entry — the
            // manual form collects a credential, not chat text.
            let secret = key == "apiKey";
            self.new_provider_inputs.entry(key).or_insert_with(|| {
                cx.new(|cx| {
                    let mut input = if secret {
                        ComposerInput::new_secret(placeholder, cx)
                    } else {
                        ComposerInput::new(placeholder, cx)
                    };
                    if key == "defaultApi" {
                        input.set_text(
                            t!("settings_providers_usage.providers.add_dialog.placeholder_default_api"),
                            cx,
                        );
                    }
                    input
                })
            });
        }
        self.load_api_dialects(cx);
        cx.notify();
    }

    pub(super) fn close_add_dialog(&mut self, cx: &mut Context<Self>) {
        self.add_dialog = false;
        self.new_provider_error = None;
        self.new_provider_logo = None;
        self.add_api_menu = Popup::default();
        cx.notify();
    }

    pub(super) fn toggle_add_api_menu(&mut self, cx: &mut Context<Self>) {
        if self.add_api_menu.take_press_was_open() || self.add_api_menu.is_open() {
            self.close_add_api_menu(cx);
        } else {
            self.add_api_menu.open(());
        }
        cx.notify();
    }

    pub(super) fn close_add_api_menu(&mut self, cx: &mut Context<Self>) {
        if self.add_api_menu.begin_close() {
            popover::reap_popup(cx, |page: &mut ProvidersPage| &mut page.add_api_menu);
            cx.notify();
        }
    }

    pub(super) fn pick_add_api(&mut self, dialect: String, cx: &mut Context<Self>) {
        if let Some(input) = self.new_provider_inputs.get("defaultApi") {
            input.update(cx, |input, cx| input.set_text(dialect, cx));
        }
        self.new_provider_error = None;
        self.close_add_api_menu(cx);
        cx.notify();
    }

    pub(super) fn save_custom_provider(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let field = |page: &Self, key: &str, cx: &Context<Self>| {
            page.new_provider_inputs
                .get(key)
                .map(|input| input.read(cx).text().trim().to_string())
                .unwrap_or_default()
        };
        let id = field(self, "id", cx);
        let name = {
            let name = field(self, "name", cx);
            if name.is_empty() { id.clone() } else { name }
        };
        let base_url = field(self, "baseUrl", cx);
        let default_api = field(self, "defaultApi", cx);
        // The optional key: non-empty rides the same credential path as
        // every other key entry right after the definition; empty means
        // "leave any stored key untouched" — never a clearing write.
        let api_key = field(self, "apiKey", cx);
        let logo = self.new_provider_logo.clone();
        if let Some(problem) = new_provider_problem(&id, &base_url, &default_api) {
            self.new_provider_error = Some(problem);
            cx.notify();
            return;
        }
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::SAVE_CUSTOM_PROVIDER,
                    serde_json::json!({
                        "id": id,
                        "name": name,
                        "baseUrl": base_url,
                        "defaultApi": default_api,
                    }),
                )
                .await;
            let key_result = match (&result, api_key.is_empty()) {
                // The definition landed and a key was typed: write it
                // through the credential path before closing.
                (Ok(_), false) => Some(
                    engine
                        .client()
                        .call(
                            methods::SAVE_PROVIDER_KEY,
                            serde_json::json!({ "providerId": id, "key": api_key }),
                        )
                        .await,
                ),
                _ => None,
            };
            let logo_result = match (&result, logo) {
                (Ok(_), Some(path)) => Some(match read_logo_file(&path) {
                    Ok(bytes) => upload_logo_bytes(engine.client(), &id, &bytes).await,
                    Err(error) => Err(error),
                }),
                _ => None,
            };
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        page.close_add_dialog(cx);
                        for (key, input) in &page.new_provider_inputs {
                            let value = if *key == "defaultApi" {
                                t!("settings_providers_usage.providers.add_dialog.placeholder_default_api")
                                    .into_owned()
                            } else {
                                String::new()
                            };
                            input.update(cx, |input, cx| input.set_text(value, cx));
                        }
                        crate::pickers::bump_provider_catalog(cx);
                        page.load(cx);
                        // The definition is saved and the dialog closed; a
                        // failed key write is a storage fault, not a form
                        // error — surface it at the window top for a retry.
                        if let Some(Err(error)) = key_result {
                            page.fail(error.to_string(), cx);
                        }
                        if let Some(Err(error)) = logo_result {
                            page.fail(
                                t!(
                                    "settings_providers_usage.providers.logo_not_saved",
                                    error = error
                                ),
                                cx,
                            );
                        }
                    }
                    Err(error) => page.new_provider_error = Some(error.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Choose the Add dialog's logo file; it uploads with the definition.
    pub(super) fn pick_new_provider_logo(&mut self, cx: &mut Context<Self>) {
        // The picker must run outside every gpui borrow (see the backdrop
        // picker in Settings → Appearance).
        cx.spawn(async move |page, cx| {
            let Some(path) = crate::file_dialog::pick_logo(cx).await else {
                return;
            };
            page.update(cx, |page, cx| {
                page.new_provider_logo = Some(path);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn remove_custom_provider(
        &mut self,
        provider: String,
        org_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::REMOVE_CUSTOM_PROVIDER,
                    serde_json::json!({ "providerId": provider }),
                )
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        page.close_panel_forms();
                        page.expanded = None;
                        page.begin_collapse(org_id, cx);
                        crate::pickers::bump_provider_catalog(cx);
                        page.load(cx);
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::providers::test_support::*;

    #[test]
    fn new_provider_forms_check_shape_before_the_rpc() {
        assert!(new_provider_problem("", "https://x.example", "openai-completions").is_some());
        assert!(new_provider_problem("a/b", "https://x.example", "openai-completions").is_some());
        assert!(new_provider_problem("acme", "x.example", "openai-completions").is_some());
        assert!(new_provider_problem("acme", "https://x.example", "").is_some());
        assert!(
            new_provider_problem("acme", "https://x.example/v1", "openai-completions").is_none()
        );
        // A custom provider is an explicit endpoint choice: plaintext http
        // to any host passes the form.
        assert!(
            new_provider_problem("acme", "http://192.168.1.10:11434/v1", "openai-completions")
                .is_none()
        );
    }

    #[gpui::test]
    fn the_add_dialog_uses_the_grouped_form_layout(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("open-add-provider");

        let card = harness.visual.debug_bounds("add-provider-card").unwrap();
        assert!((f32::from(card.size.width) - 620.0).abs() < 0.01);

        let first = harness
            .visual
            .debug_bounds("new-provider-id-control")
            .unwrap();
        for selector in [
            "new-provider-name-control",
            "new-provider-baseUrl-control",
            "new-provider-defaultApi-control",
            "new-provider-apiKey-control",
            "new-provider-logo-control",
        ] {
            let bounds = harness.visual.debug_bounds(selector).unwrap();
            assert!((f32::from(bounds.left()) - f32::from(first.left())).abs() < 0.01);
            assert!((f32::from(bounds.size.width) - f32::from(first.size.width)).abs() < 0.01);
        }
        let label = harness
            .visual
            .debug_bounds("new-provider-id-label")
            .unwrap();
        assert!(label.right() <= first.left());

        let cancel = harness
            .visual
            .debug_bounds("cancel-custom-provider")
            .unwrap();
        let save = harness.visual.debug_bounds("save-custom-provider").unwrap();
        assert!(cancel.right() <= save.left());
        assert!((f32::from(cancel.top()) - f32::from(save.top())).abs() < 0.01);
        assert!(save.right() <= card.right());
    }

    #[gpui::test]
    fn the_add_dialog_type_scale_tracks_the_window_rem_size(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|window, _| window.set_rem_size(px(16.0)));
        harness.pump();
        harness.click("open-add-provider");

        let title = harness.visual.debug_bounds("add-provider-title").unwrap();
        let label = harness
            .visual
            .debug_bounds("new-provider-id-label")
            .unwrap();
        let ratio = f32::from(title.size.height) / f32::from(label.size.height);
        assert!(
            ratio < 1.35,
            "dialog title stays within the settings type scale"
        );

        harness.visual.update(|window, cx| {
            window.set_rem_size(px(20.0));
            cx.refresh_windows();
        });
        harness.pump();
        let zoomed_title = harness.visual.debug_bounds("add-provider-title").unwrap();
        let zoomed_label = harness
            .visual
            .debug_bounds("new-provider-id-label")
            .unwrap();
        assert!(zoomed_title.size.height > title.size.height);
        assert!(zoomed_label.size.height > label.size.height);
        let zoomed_ratio =
            f32::from(zoomed_title.size.height) / f32::from(zoomed_label.size.height);
        assert!((ratio - zoomed_ratio).abs() < 0.08);
    }

    #[gpui::test]
    fn the_add_dialog_picks_the_api_dialect_from_a_dropdown(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("open-add-provider");

        let selected = harness.page.update(&mut *harness.visual, |page, cx| {
            page.new_provider_inputs
                .get("defaultApi")
                .map(|input| input.read(cx).text().to_string())
        });
        assert_eq!(selected.as_deref(), Some("openai-completions"));

        harness.click("add-provider-api-dropdown");
        harness.click("add-provider-api-option-anthropic-messages");
        let selected = harness.page.update(&mut *harness.visual, |page, cx| {
            page.new_provider_inputs
                .get("defaultApi")
                .map(|input| input.read(cx).text().to_string())
        });
        assert_eq!(selected.as_deref(), Some("anthropic-messages"));

        harness.page.update(&mut *harness.visual, |page, cx| {
            for (field, text) in [
                ("id", "acme"),
                ("name", "Acme Labs"),
                ("baseUrl", "https://acme.example/v1"),
            ] {
                page.new_provider_inputs
                    .get(field)
                    .unwrap_or_else(|| panic!("the {field} field exists"))
                    .clone()
                    .update(cx, |input, cx| input.set_text(text, cx));
            }
        });
        harness.click("save-custom-provider");
        harness.pump();

        let saves = harness.engine.custom_saves.lock().unwrap().clone();
        assert_eq!(saves.len(), 1, "one SaveCustomProvider");
        assert_eq!(saves[0]["defaultApi"], "anthropic-messages");
    }

    /// Fills the manual form and saves. Returns the fake's recorded calls.
    fn fill_and_save_manual(
        harness: &mut ProvidersHarness<'_>,
        key: &str,
    ) -> Vec<serde_json::Value> {
        fill_and_save_manual_with_logo(harness, key, None)
    }

    fn fill_and_save_manual_with_logo(
        harness: &mut ProvidersHarness<'_>,
        key: &str,
        logo: Option<std::path::PathBuf>,
    ) -> Vec<serde_json::Value> {
        harness.click("open-add-provider");
        harness.pump();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.new_provider_logo = logo;
            for (field, text) in [
                ("id", "acme"),
                ("name", "Acme Labs"),
                ("baseUrl", "https://acme.example/v1"),
                ("defaultApi", "openai-completions"),
                ("apiKey", key),
            ] {
                let input = page
                    .new_provider_inputs
                    .get(field)
                    .unwrap_or_else(|| panic!("the {field} field exists"))
                    .clone();
                input.update(cx, |input, cx| input.set_text(text, cx));
            }
            page.save_custom_provider(cx);
        });
        harness.pump();
        harness.engine.custom_saves.lock().unwrap().clone()
    }

    /// The manual form's optional key field (issue 03): a non-empty value
    /// rides the same credential path as every other key entry — the
    /// provider save and the key save land together, no model involved.
    #[gpui::test]
    fn the_manual_tab_key_field_writes_the_credential_path(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        let saves = fill_and_save_manual(&mut harness, "sk-manual-secret");
        assert_eq!(saves.len(), 1, "the provider definition saved");
        let keys = harness.engine.saved_keys.lock().unwrap().clone();
        assert_eq!(
            keys.len(),
            1,
            "the typed key went through SaveProviderKey: {keys:?}"
        );
        assert_eq!(keys[0]["providerId"], "acme");
        assert_eq!(keys[0]["key"], "sk-manual-secret");
        assert_eq!(
            harness
                .engine
                .keys
                .lock()
                .unwrap()
                .get("acme")
                .map(String::as_str),
            Some("sk-manual-secret"),
            "the store holds the key the reveal path reads"
        );
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.add_dialog);
        assert!(!open, "the dialog closed on success");

        // The panel behind the dialog shows the stored state: expanding
        // acme's panel fills its masked key input through the reveal path.
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("provider-row-0");
        harness.pump();
        let stored = harness.page.update(&mut *harness.visual, |page, cx| {
            page.inputs
                .get("acme")
                .map(|input| input.read(cx).text().to_string())
        });
        assert_eq!(
            stored.as_deref(),
            Some("sk-manual-secret"),
            "the panel's masked input carries the stored key"
        );
    }

    /// An empty key field never writes — re-saving a definition over an
    /// existing provider leaves its stored key exactly as it was.
    #[gpui::test]
    fn an_empty_manual_key_field_leaves_the_stored_key_untouched(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .engine
            .keys
            .lock()
            .unwrap()
            .insert("acme".to_string(), "sk-original".to_string());
        let saves = fill_and_save_manual(&mut harness, "");
        assert_eq!(saves.len(), 1, "the definition still saves");
        assert!(
            harness.engine.saved_keys.lock().unwrap().is_empty(),
            "an empty field makes no key call"
        );
        assert_eq!(
            harness
                .engine
                .keys
                .lock()
                .unwrap()
                .get("acme")
                .map(String::as_str),
            Some("sk-original"),
            "the stored key survived the re-save"
        );
    }

    /// A logo picked in the dialog uploads right after the definition,
    /// under the new provider's id; none picked means no logo call.
    #[gpui::test]
    fn the_add_dialog_logo_uploads_after_the_definition(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        let logo = harness._dir.path().join("acme.svg");
        std::fs::write(&logo, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>").unwrap();
        let saves = fill_and_save_manual_with_logo(&mut harness, "", Some(logo));
        assert_eq!(saves.len(), 1);
        let calls = harness.engine.logo_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "one logo upload: {calls:?}");
        assert_eq!(calls[0].0, methods::SET_PROVIDER_LOGO);
        assert_eq!(calls[0].1["providerId"], "acme");
        let data = calls[0].1["data"].as_str().unwrap();
        assert_eq!(
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data).unwrap(),
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"
        );
        let pending = harness.page.update(&mut *harness.visual, |page, _| {
            page.new_provider_logo.clone()
        });
        assert!(pending.is_none(), "the picked file clears with the dialog");

        harness.engine.logo_calls.lock().unwrap().clear();
        fill_and_save_manual(&mut harness, "");
        assert!(harness.engine.logo_calls.lock().unwrap().is_empty());
    }
}
