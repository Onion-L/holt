//! Provider panel rows: the detail pane, key input, model menu, hidden
//! models, variant switching, and the per-provider/global resets.

use super::*;

/// One hidden-model row as `ListHiddenModels` reports it. The model menu
/// only reads the id and the label.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct HiddenModel {
    id: String,
    label: Option<String>,
}

/// The probe status line under the key row: what the Test button learned.
/// The wording tracks the engine's three verdicts — `ok` claims the
/// endpoint, never the key (unauthenticated /models answers 200
/// regardless); only `key_rejected` speaks about the key.
pub(super) fn probe_status_line(
    index: usize,
    probe: Option<&ProbeState>,
    theme: &Theme,
) -> Option<AnyElement> {
    let probe = probe?;
    let (text, tone) = match probe {
        ProbeState::Running => (
            Some(t!("settings_providers_usage.providers.probe.testing").into_owned()),
            theme.text_muted,
        ),
        ProbeState::Done(outcome) => match outcome.status.as_str() {
            "ok" => {
                let count = outcome.model_ids.len();
                let line = match outcome.latency_ms {
                    Some(ms) => t!(
                        "settings_providers_usage.providers.probe.ok_latency",
                        count = count,
                        ms = ms
                    ),
                    None => t!("settings_providers_usage.providers.probe.ok", count = count),
                };
                (Some(line.into_owned()), theme.text_muted)
            }
            "key_rejected" => (
                Some(t!("settings_providers_usage.providers.probe.key_rejected").into_owned()),
                theme.danger_muted,
            ),
            _ => (
                outcome.error.clone().map(|error| {
                    t!(
                        "settings_providers_usage.providers.probe.unverifiable",
                        error = error
                    )
                    .into_owned()
                }),
                theme.text_muted,
            ),
        },
    };
    let text = text?;
    Some(
        div()
            .id(("probe-status", index))
            .debug_selector(|| "probe-status".into())
            .text_size(crate::typography::ui_rems(11.0))
            .text_color(tone)
            .child(SharedString::from(text))
            .into_any_element(),
    )
}

pub(super) fn mark_provider_loading(providers: &mut Loadable<Vec<Provider>>) {
    if !matches!(providers, Loadable::Ready(_)) {
        *providers = Loadable::Loading;
    }
}

/// The variant pills at the top of an expanded organization card — the region
/// / edition picker that decides which concrete provider the key and model
/// sections below act on. Absent for single-variant rows.
pub(super) fn variant_selector(
    provider: &Provider,
    active_variant: &str,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> Option<AnyElement> {
    if provider.variants.len() <= 1 {
        return None;
    }
    let org_id = provider.id.to_string();
    let mut row = div().flex().flex_wrap().items_center().gap(px(6.0));
    for variant in &provider.variants {
        let variant_id = variant.id.to_string();
        let selected = variant_id == active_variant;
        let hover_theme = theme.clone();
        let mut pill = div()
            .id(SharedString::from(format!(
                "provider-variant-{org_id}-{variant_id}"
            )))
            .cursor_pointer()
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(Theme::CONTROL_RADIUS))
            .border_1()
            .text_size(crate::typography::ui_rems(11.5))
            .child(SharedString::from(variant.name.clone()));
        pill = if selected {
            pill.border_color(theme.border_strong)
                .bg(crate::theme::ink(0.05))
                .text_color(theme.text)
        } else {
            pill.border_color(theme.border)
                .text_color(theme.text_muted)
                .hover(move |style| {
                    style
                        .bg(crate::theme::ink(0.03))
                        .text_color(hover_theme.text)
                })
        };
        row = row.child(pill.on_click(cx.listener({
            let org_id = org_id.clone();
            let variant_id = variant_id.clone();
            move |page, _, _, cx| page.switch_variant(org_id.clone(), variant_id.clone(), cx)
        })));
    }
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(widgets::field_label(
                theme,
                t!("settings_providers_usage.providers.endpoint_label"),
            ))
            .child(row)
            .into_any_element(),
    )
}

/// The Configure dialog's content: a header over a hairline card of
/// label/value rows — Name, API key, API dialect, Models. Models is a
/// multi-select menu. Advanced is a disclosure (Base URL, then the
/// maintenance actions), and the footer is Delete/Cancel/Save.
pub(super) fn provider_configure_dialog(
    page: &ProvidersPage,
    index: usize,
    provider: &Provider,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let org_id = provider.id.to_string();
    let variant_id = page
        .active_variant_id(&org_id)
        .unwrap_or_else(|| org_id.clone());
    let variant = provider
        .variants
        .iter()
        .find(|variant| variant.id.as_str() == variant_id);
    let input = page.inputs.get(&variant_id).cloned();
    let models = page
        .models
        .get(&variant_id)
        .cloned()
        .unwrap_or(Loadable::Idle);
    let hidden = page
        .hidden
        .get(&variant_id)
        .cloned()
        .unwrap_or(Loadable::Idle);
    let revealed = page.revealed.contains(&variant_id);
    let probe = page.probes.get(&variant_id);
    let endpoint = variant.and_then(|variant| variant.base_url.clone());
    let dialect = variant.and_then(|variant| variant.api.clone());
    let custom = provider.custom;

    let probe_id = variant_id.clone();
    let save_variant = variant_id.clone();
    let save_org = org_id.clone();
    // The header's Reset: this provider's catalog overrides go back to the
    // compiled row. Two-step, like the old Advanced link.
    let armed = page.armed_reset.as_deref() == Some(variant_id.as_str());
    let reset_id = variant_id.clone();
    let reset = reset_catalog_link(index, &reset_id, armed, theme, cx);
    let header = div()
        .w_full()
        .px(px(24.0))
        .pt(px(24.0))
        .pb(px(16.0))
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .gap(px(24.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(17.0))
                        .text_color(theme.text)
                        .child(SharedString::from(provider.name.clone())),
                )
                .child(popover::dialog_body(
                    theme,
                    t!("settings_providers_usage.providers.configure_subtitle"),
                ))
                .children(variant_selector(provider, &variant_id, theme, cx)),
        )
        .child(div().flex_none().child(reset));

    // The grouped form card: label left, the value (or its control) right.
    let form_row = |label: AnyElement, value: AnyElement, first: bool, theme: &Theme| {
        div()
            .w_full()
            .min_h(px(60.0))
            .px(px(24.0))
            .py(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(16.0))
            .when(!first, |row| row.border_t_1())
            .border_color(theme.border)
            .child(label)
            .child(div().flex_1())
            .child(value)
    };

    let name_row = form_row(
        widgets::field_label(
            theme,
            t!("settings_providers_usage.providers.record_form.field_name"),
        )
        .into_any_element(),
        div()
            .text_size(crate::typography::ui_rems(13.0))
            .text_color(theme.text)
            .child(SharedString::from(provider.name.clone()))
            .into_any_element(),
        true,
        theme,
    );

    let key_row = form_row(
        widgets::field_label(
            theme,
            t!("settings_providers_usage.providers.api_key_label"),
        )
        .into_any_element(),
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.0))
            .children(input.map(|input| {
                secret_field(theme, input, revealed, index, &variant_id, cx)
                    .w(px(300.0))
                    .into_any_element()
            }))
            .child(
                div()
                    .id(("test-provider", index))
                    .debug_selector(|| "test-provider".into())
                    .h(px(28.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .cursor_pointer()
                    .text_size(crate::typography::ui_rems(12.5))
                    .text_color(theme.text_muted)
                    .hover(|el| el.bg(crate::theme::ink(0.06)).text_color(theme.text))
                    .on_click(cx.listener(move |page, _, _, cx| page.probe(probe_id.clone(), cx)))
                    .child(t!("settings_providers_usage.providers.test")),
            )
            .into_any_element(),
        false,
        theme,
    );

    // The dialect: a custom provider picks from the engine's registered set;
    // a builtin row speaks what its catalog entry declares and cannot change.
    let dialect_value = if custom {
        crate::settings::providers::configure_api_dropdown(page, theme, cx)
    } else {
        div()
            .text_size(crate::typography::ui_rems(13.0))
            .text_color(theme.text)
            .child(SharedString::from(
                dialect.clone().unwrap_or_else(|| "—".into()),
            ))
            .into_any_element()
    };
    let dialect_row = form_row(
        widgets::field_label(
            theme,
            t!("settings_providers_usage.providers.record_form.api_dialect_label"),
        )
        .into_any_element(),
        dialect_value,
        false,
        theme,
    );

    let models_row = form_row(
        widgets::field_label(theme, t!("settings_providers_usage.providers.models_label"))
            .into_any_element(),
        models_dropdown(page, index, &variant_id, models, hidden, theme, cx),
        false,
        theme,
    );

    // Base URL: the endpoint as a row of the same card, with the pencil
    // flipping it into the draft input.
    let draft = page
        .configure_base_url
        .as_ref()
        .map(|input| input.read(cx).text().to_string());
    let base_value: AnyElement = if page.configure_base_url_editing {
        page.configure_base_url
            .clone()
            .map(|input| bordered_input(theme, input).w(px(320.0)).into_any_element())
            .unwrap_or_else(|| div().into_any_element())
    } else {
        div()
            .min_w_0()
            .max_w(px(360.0))
            .truncate()
            .text_size(crate::typography::ui_rems(13.0))
            .text_color(theme.text)
            .child(SharedString::from(
                draft
                    .filter(|draft| !draft.trim().is_empty())
                    .or(endpoint.clone())
                    .unwrap_or_else(|| "—".into()),
            ))
            .into_any_element()
    };
    let edit_base_id = variant_id.clone();
    let base_editing = page.configure_base_url_editing;
    let base_row = form_row(
        widgets::field_label(
            theme,
            t!("settings_providers_usage.providers.base_url_label"),
        )
        .into_any_element(),
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(base_value)
            .child({
                let id = ("edit-base-url", index);
                let mut button = div()
                    .id(id)
                    .debug_selector(|| "edit-base-url".into())
                    .size(px(24.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .text_color(theme.text_muted)
                    .hover(|el| el.bg(crate::theme::ink(0.06)).text_color(theme.text));
                if base_editing {
                    button = button
                        .on_click(cx.listener(|page, _, _, cx| page.commit_configure_base_url(cx)))
                } else {
                    button = button.on_click(cx.listener(move |page, _, _, cx| {
                        page.edit_configure_base_url(&edit_base_id, cx)
                    }))
                }
                button.child(
                    crate::icons::icon(if base_editing {
                        crate::icons::CHECK
                    } else {
                        crate::icons::PEN
                    })
                    .size(px(13.0))
                    .text_color(if base_editing {
                        theme.success
                    } else {
                        theme.text_muted
                    }),
                )
            })
            .into_any_element(),
        false,
        theme,
    );

    let form_card = div()
        .mx(px(24.0))
        .flex()
        .flex_col()
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border)
        .bg(crate::theme::ink(0.04))
        .overflow_hidden()
        .child(name_row)
        .child(key_row)
        .child(dialect_row)
        .child(models_row)
        .child(base_row);

    // The footer: Logo and Delete ride left for a user-added provider;
    // Cancel and Save close out the right.
    let remove_id = org_id.clone();
    let remove_name = provider.name.clone();
    let (danger, danger_muted) = (theme.danger, theme.danger_muted);
    let logo_provider = provider.clone();

    let footer = div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(24.0))
        .pt(px(16.0))
        .pb(px(20.0))
        .mt(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .children(custom.then(|| {
            widgets::ghost_action(theme)
                .id(("provider-logo", index))
                .debug_selector(|| "provider-logo".into())
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.open_logo_dialog(&logo_provider.clone(), cx)
                }))
                .child(t!("settings_providers_usage.providers.logo_label"))
                .into_any_element()
        }))
        .children(custom.then(|| {
            widgets::ghost_action(theme)
                .id(("configure-delete", index))
                .hover(move |style| style.bg(danger.opacity(0.10)).text_color(danger_muted))
                .on_click(cx.listener(move |page, _, _, cx| {
                    cx.stop_propagation();
                    page.confirm_remove = Some(RemoveConfirm {
                        provider: remove_id.clone(),
                        org: remove_id.clone(),
                        name: remove_name.clone(),
                    });
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(13.0))
                                .text_color(theme.text_muted),
                        )
                        .child(t!("settings_providers_usage.providers.delete")),
                )
                .into_any_element()
        }))
        .child(div().flex_1())
        .child(
            // Same pill as Save, ghost at rest: one footer rhythm.
            div()
                .id("configure-cancel")
                .debug_selector(|| "configure-cancel".into())
                .h(px(44.0))
                .px(px(26.0))
                .flex()
                .items_center()
                .rounded_full()
                .text_size(crate::typography::ui_rems(13.0))
                .text_color(theme.text_muted)
                .cursor_pointer()
                .hover(|el| el.bg(crate::theme::ink(0.06)).text_color(theme.text))
                .on_click(cx.listener(|page, _, _, cx| page.close_configure(cx)))
                .child(t!("settings_providers_usage.providers.cancel")),
        )
        .child(
            div()
                .id(("configure-save", index))
                .debug_selector(|| "configure-save".into())
                .h(px(44.0))
                .px(px(26.0))
                .flex()
                .items_center()
                .rounded_full()
                .bg(crate::theme::ink(0.14))
                .text_size(crate::typography::ui_rems(13.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .cursor_pointer()
                .hover(|el| el.bg(crate::theme::ink(0.20)))
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.save_configure(save_variant.clone(), save_org.clone(), cx)
                }))
                .child(t!("settings_providers_usage.providers.save")),
        );

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(header)
        .child(form_card)
        .children(
            probe_status_line(index, probe, theme)
                .map(|line| div().px(px(24.0)).pt(px(8.0)).child(line)),
        )
        .child(footer)
        .into_any_element()
}

/// One row of the Models menu: a checkbox, the label, and — for a
/// user-owned row — edit and delete. Checking hides or unhides; the menu
/// stays open.
fn model_check_row(
    index: usize,
    raw_id: &str,
    label: &str,
    checked: bool,
    provider: String,
    model_id: String,
    custom: bool,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let state = if checked {
        widgets::CheckboxState::Checked
    } else {
        widgets::CheckboxState::Unchecked
    };
    let selector = if checked {
        format!("model-option-{raw_id}")
    } else {
        format!("hidden-model-{raw_id}")
    };
    let hide_provider = provider.clone();
    let hide_id = model_id.clone();
    let mut row = popover::menu_row(
        theme,
        false,
        format!("configure-model-fade-{index}-{raw_id}-{checked}"),
    )
    .id(SharedString::from(format!(
        "configure-model-{index}-{raw_id}-{checked}"
    )))
    .debug_selector(move || selector.clone())
    .on_click(cx.listener(move |page, _, _, cx| {
        if checked {
            page.hide_model(hide_provider.clone(), hide_id.clone(), cx);
        } else {
            page.unhide_model(hide_provider.clone(), hide_id.clone(), cx);
        }
    }))
    .child(widgets::checkbox(theme, state))
    .child(
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .child(SharedString::from(label.to_string())),
    );
    if custom {
        let edit_provider = provider.clone();
        let edit_model = model_id.clone();
        let idle = theme.text_muted;
        row = row.child(
            div()
                .id(SharedString::from(format!("edit-model-{index}-{raw_id}")))
                .flex_none()
                .p(px(4.0))
                .on_click(cx.listener(move |page, _, _, cx| {
                    cx.stop_propagation();
                    page.configure_models_menu = Popup::default();
                    page.edit_model(edit_provider.clone(), edit_model.clone(), cx);
                }))
                .child(
                    crate::icons::icon(crate::icons::PEN)
                        .size(px(12.0))
                        .text_color(idle),
                ),
        );
        let remove_provider = provider;
        let remove_model = model_id;
        row = row.child(
            div()
                .id(SharedString::from(format!("remove-model-{index}-{raw_id}")))
                .flex_none()
                .p(px(4.0))
                .on_click(cx.listener(move |page, _, _, cx| {
                    cx.stop_propagation();
                    page.remove_model(remove_provider.clone(), remove_model.clone(), cx);
                }))
                .child(
                    crate::icons::icon(crate::icons::CLOSE)
                        .size(px(12.0))
                        .text_color(theme.text_muted),
                ),
        );
    }
    row.into_any_element()
}

fn models_menu_rows(
    index: usize,
    variant_id: &str,
    models: &Loadable<Vec<Model>>,
    hidden: &Loadable<Vec<HiddenModel>>,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> Vec<AnyElement> {
    let prefix = format!("{variant_id}/");
    let mut rows = Vec::new();
    match models {
        Loadable::Error(error) => {
            rows.push(
                div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.danger_muted)
                    .child(SharedString::from(error.clone()))
                    .into_any_element(),
            );
        }
        Loadable::Ready(list) => {
            for model in list {
                let raw = model.id.strip_prefix(&prefix).unwrap_or(&model.id);
                rows.push(model_check_row(
                    index,
                    raw,
                    &model.label,
                    true,
                    variant_id.to_string(),
                    model.id.clone(),
                    model.custom,
                    theme,
                    cx,
                ));
            }
        }
        Loadable::Idle | Loadable::Loading => {}
    }
    if let Loadable::Ready(list) = hidden
        && !list.is_empty()
    {
        rows.push(
            div()
                .px(px(8.0))
                .pt(px(8.0))
                .pb(px(2.0))
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_faint)
                .child(t!("settings_providers_usage.providers.not_in_picker"))
                .into_any_element(),
        );
        for model in list {
            let raw = model.id.strip_prefix(&prefix).unwrap_or(&model.id);
            let label = model.label.clone().unwrap_or_else(|| raw.to_string());
            rows.push(model_check_row(
                index,
                raw,
                &label,
                false,
                variant_id.to_string(),
                model.id.clone(),
                false,
                theme,
                cx,
            ));
        }
    }
    if rows.is_empty() && matches!(models, Loadable::Ready(_)) {
        rows.push(
            div()
                .px(px(8.0))
                .py(px(6.0))
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text_muted)
                .child(t!("settings_providers_usage.providers.no_models"))
                .into_any_element(),
        );
    }
    rows
}

/// The Models control: a select that opens a checkbox menu. Picker rows are
/// checked; hidden rows sit under them, unchecked. Fetch and Add model stay
/// at the bottom of the menu.
fn models_dropdown(
    page: &ProvidersPage,
    index: usize,
    variant_id: &str,
    models: Loadable<Vec<Model>>,
    hidden: Loadable<Vec<HiddenModel>>,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let in_picker = models.ready().map(|rows| rows.len()).unwrap_or(0);
    let hidden_count = hidden.ready().map(|rows| rows.len()).unwrap_or(0);
    let summary = SharedString::from(
        t!(
            "settings_providers_usage.providers.models_selected",
            count = in_picker,
            total = in_picker + hidden_count
        )
        .into_owned(),
    );
    // The row shows the picked models themselves — two chips, then a count
    // for the rest (reference layout). An empty picker keeps the count line.
    let picked: Vec<String> = models
        .ready()
        .map(|rows| {
            rows.iter()
                .map(|model| {
                    // The chip names the model itself, not its provider
                    // qualifier (`deepseek-chat`, not `deepseek/deepseek-chat`).
                    model
                        .id
                        .split_once('/')
                        .map(|(_, bare)| bare.to_string())
                        .unwrap_or_else(|| model.id.clone())
                })
                .collect()
        })
        .unwrap_or_default();
    let menu = page.configure_models_menu.get().is_some().then(|| {
        let fetch_id = variant_id.to_string();
        let add_id = fetch_id.clone();
        let entries = models_menu_rows(index, variant_id, &models, &hidden, theme, cx);
        popover::popover_card(theme)
            .w(px(280.0))
            .occlude()
            .on_mouse_down_out(cx.listener(|page, _, _, cx| {
                if page.configure_models_menu.begin_close() {
                    popover::reap_popup(cx, |page: &mut ProvidersPage| {
                        &mut page.configure_models_menu
                    });
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .child(
                div()
                    .id(("configure-models-scroll", index))
                    .max_h(px(280.0))
                    .overflow_y_scroll()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .flex()
                    .flex_col()
                    .children(entries),
            )
            .child(div().my(px(4.0)).h(px(1.0)).bg(theme.border))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        widgets::ghost_action(theme)
                            .id(("fetch-vendor", index))
                            .debug_selector(|| "fetch-vendor".into())
                            .flex_none()
                            .hover(|style| style.bg(crate::theme::ink(0.04)))
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.configure_models_menu = Popup::default();
                                page.open_fetch(fetch_id.clone(), cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::REFRESH)
                                    .size(px(12.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(t!("settings_providers_usage.providers.fetch_models")),
                    )
                    .child(
                        widgets::ghost_action(theme)
                            .id(("toggle-record-form", index))
                            .debug_selector(|| "toggle-record-form".into())
                            .flex_none()
                            .hover(|style| style.bg(crate::theme::ink(0.04)))
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.configure_models_menu = Popup::default();
                                page.open_record_form(add_id.clone(), None, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::PLUS)
                                    .size(px(12.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(t!("settings_providers_usage.providers.add_model")),
                    ),
            )
            .into_any_element()
    });
    div()
        .id(("configure-models-toggle", index))
        .debug_selector(|| "configure-models-toggle".into())
        .h(px(24.0))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|page, _, _, _| page.configure_models_menu.note_trigger_press()),
        )
        .on_click(cx.listener(|page, _, _, cx| page.toggle_configure_models_menu(cx)))
        .child(if picked.is_empty() {
            div()
                .text_size(crate::typography::ui_rems(13.0))
                .text_color(theme.text)
                .child(summary)
                .into_any_element()
        } else {
            let mut chips = div().flex().flex_row().items_center().gap(px(6.0));
            for id in picked.iter().take(2) {
                chips = chips.child(model_chip(id.clone(), theme));
            }
            if picked.len() > 2 {
                chips = chips.child(model_chip(format!("+{}", picked.len() - 2), theme));
            }
            chips.into_any_element()
        })
        .child(
            crate::icons::icon(if page.configure_models_menu.get().is_some() {
                crate::icons::ALT_ARROW_UP
            } else {
                crate::icons::ALT_ARROW_DOWN
            })
            .size(px(12.0))
            .flex_none()
            .text_color(theme.text_muted),
        )
        .when_some(menu, |trigger, menu| {
            trigger.child(popover::anchored_menu_below_end_with_priority(
                "configure-models-menu",
                menu,
                page.configure_models_menu.closing_since(),
                popover::ABOVE_MODAL_PRIORITY,
            ))
        })
        .into_any_element()
}

/// One picked model on the Models row: a quiet pill, truncated so a long
/// custom id never widens the dialog.
fn model_chip(label: String, theme: &Theme) -> gpui::Div {
    let selector = label.clone();
    div()
        .flex_none()
        .debug_selector(move || format!("model-chip-{selector}"))
        .h(px(24.0))
        .max_w(px(170.0))
        .px(px(10.0))
        .rounded_full()
        .bg(crate::theme::ink(0.06))
        .flex()
        .items_center()
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text)
        .child(div().min_w_0().truncate().child(SharedString::from(label)))
}

/// A pending custom-provider removal, awaiting its confirm dialog.
pub(super) struct RemoveConfirm {
    pub(super) provider: String,
    pub(super) org: String,
    pub(super) name: String,
}

/// The two-step Reset: the header's quiet icon button. The first click
/// arms it, the second drops this provider's user-written entries.
pub(super) fn reset_catalog_link(
    index: usize,
    provider_id: &str,
    armed: bool,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let reset_provider = provider_id.to_string();
    let label = if armed {
        t!("settings_providers_usage.providers.reset_armed")
    } else {
        t!("settings_providers_usage.providers.reset")
    };
    let tone = if armed {
        theme.warning
    } else {
        theme.text_muted
    };
    div()
        .id(("reset-provider", index))
        .debug_selector(move || format!("reset-provider-{index}"))
        .flex_none()
        .h(px(28.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(tone)
        .hover(|style| style.bg(crate::theme::ink(0.06)))
        .on_click(cx.listener(move |page, _, _, cx| page.arm_or_reset(reset_provider.clone(), cx)))
        .child(
            crate::icons::icon(crate::icons::RESTART)
                .size(px(13.0))
                .flex_none()
                .text_color(tone),
        )
        .child(label)
        .into_any_element()
}

/// Confirm removing a custom provider and its catalog entries.
pub(super) fn remove_provider_dialog(
    confirm: &RemoveConfirm,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let provider = confirm.provider.clone();
    let org = confirm.org.clone();
    popover::dialog_card(theme)
        .on_mouse_down_out(cx.listener(|page, _, _, cx| {
            page.confirm_remove = None;
            cx.notify();
        }))
        .child(popover::dialog_title(
            theme,
            &t!(
                "settings_providers_usage.providers.remove_dialog_title",
                name = confirm.name.as_str()
            ),
        ))
        .child(div().mt(px(6.0)).child(popover::dialog_body(
            theme,
            t!("settings_providers_usage.providers.remove_dialog_body"),
        )))
        .child(
            div()
                .mt(px(16.0))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(
                        theme,
                        &t!("settings_providers_usage.providers.cancel"),
                        "remove-provider-cancel",
                    )
                    .id("remove-provider-cancel")
                    .debug_selector(|| "remove-provider-cancel".into())
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.confirm_remove = None;
                        cx.notify();
                    })),
                )
                .child(
                    popover::btn_danger(theme, &t!("settings_providers_usage.providers.remove"))
                        .id("remove-provider-confirm")
                        .debug_selector(|| "remove-provider-confirm".into())
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.confirm_remove = None;
                            page.remove_custom_provider(provider.clone(), org.clone(), cx);
                        })),
                ),
        )
        .into_any_element()
}

/// The global reset's confirm dialog (the archived page's clear-all
/// pattern): destructive, counted-out, explicit.
pub(super) fn reset_all_dialog(theme: &Theme, cx: &mut Context<ProvidersPage>) -> AnyElement {
    popover::dialog_card(theme)
        .on_mouse_down_out(cx.listener(|page, _, _, cx| {
            page.confirm_reset_all = false;
            cx.notify();
        }))
        .child(popover::dialog_title(
            theme,
            &t!("settings_providers_usage.providers.reset_all_title"),
        ))
        .child(div().mt(px(6.0)).child(popover::dialog_body(
            theme,
            t!("settings_providers_usage.providers.reset_all_body"),
        )))
        .child(
            div()
                .mt(px(16.0))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(
                        theme,
                        &t!("settings_providers_usage.providers.cancel"),
                        "reset-all-cancel",
                    )
                    .id("reset-all-cancel")
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.confirm_reset_all = false;
                        cx.notify();
                    })),
                )
                .child(
                    popover::btn_danger(theme, &t!("settings_providers_usage.providers.reset_all"))
                        .id("reset-all-confirm")
                        .debug_selector(|| "reset-all-confirm".into())
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.confirm_reset_all = false;
                            page.reset_all(cx);
                        })),
                ),
        )
        .into_any_element()
}

impl ProvidersPage {
    pub(super) fn load(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        // Keep an already-rendered catalog mounted while refreshing it. Save
        // and Remove call this path while a provider panel may be expanded;
        // replacing Ready with Loading would unmount that panel and replay its
        // open animation when the RPC returns.
        mark_provider_loading(&mut self.providers);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::LIST_PROVIDERS, serde_json::json!({}))
                .await;
            this.update(cx, |page, cx| {
                page.providers = match result {
                    Ok(value) => serde_json::from_value(value)
                        .map(Loadable::Ready)
                        .unwrap_or_else(|error| Loadable::Error(error.to_string())),
                    Err(error) => Loadable::Error(error.to_string()),
                };
                if let Some(rows) = page.providers.ready() {
                    crate::provider_logos::sync(rows, cx);
                }
                page.apply_focus(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Open the page on one concrete provider: its organization expanded
    /// on that variant, now or once the list loads.
    pub(crate) fn focus_provider(&mut self, provider_id: String, cx: &mut Context<Self>) {
        self.focus = Some(provider_id);
        self.apply_focus(cx);
    }

    fn apply_focus(&mut self, cx: &mut Context<Self>) {
        let Some(rows) = self.providers.ready() else {
            return;
        };
        let Some(provider_id) = self.focus.take() else {
            return;
        };
        let Some(org) = rows.iter().find(|row| {
            row.id.as_str() == provider_id
                || row
                    .variants
                    .iter()
                    .any(|variant| variant.id.as_str() == provider_id)
        }) else {
            return;
        };
        let org_id = org.id.to_string();
        if org
            .variants
            .iter()
            .any(|variant| variant.id.as_str() == provider_id)
        {
            self.selected_variant.insert(org_id.clone(), provider_id);
        }
        self.configure(&org_id, cx);
    }

    /// The concrete provider the expanded card acts on: the remembered pick
    /// or the organization's first variant. Every per-provider RPC (save /
    /// reveal / remove key, list models, add model) addresses this id.
    pub(super) fn active_variant_id(&self, org_id: &str) -> Option<String> {
        if let Some(picked) = self.selected_variant.get(org_id) {
            return Some(picked.clone());
        }
        self.providers
            .ready()?
            .iter()
            .find(|row| row.id.as_str() == org_id)?
            .variants
            .first()
            .map(|variant| variant.id.to_string())
    }

    pub(super) fn ensure_variant_inputs(&mut self, variant_id: &str, cx: &mut Context<Self>) {
        self.inputs
            .entry(variant_id.to_string())
            .or_insert_with(|| {
                cx.new(|cx| {
                    ComposerInput::new_secret(
                        t!("settings_providers_usage.providers.api_key_label"),
                        cx,
                    )
                })
            });
    }

    /// Fetch the stored key and populate the variant's input. A return visit
    /// recreates the page with empty inputs, so without this the saved key is
    /// invisible. Only fills an untouched input — a fetch that lands after the
    /// user started typing (or already holds a draft) must not clobber it.
    pub(super) fn load_key(&mut self, variant_id: &str, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let variant = variant_id.to_string();
        let task = cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::REVEAL_PROVIDER_KEY,
                    serde_json::json!({"providerId": variant.clone()}),
                )
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(value) => {
                        let key = value
                            .get("key")
                            .and_then(serde_json::Value::as_str)
                            .filter(|key| !key.is_empty());
                        if let Some(key) = key
                            && let Some(input) = page.inputs.get(&variant)
                            && input.read(cx).text().is_empty()
                        {
                            input.update(cx, |input, cx| input.set_text(key, cx));
                        }
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        });
        self.key_tasks.insert(variant_id.to_string(), task);
    }

    /// The eye button: flip one variant's input between bullets and plain
    /// text. Purely a projection change — the content (and what Save writes)
    /// is identical either way.
    pub(super) fn toggle_mask(&mut self, variant_id: String, cx: &mut Context<Self>) {
        let unmask = !self.revealed.contains(&variant_id);
        if unmask {
            self.revealed.insert(variant_id.clone());
        } else {
            self.revealed.remove(&variant_id);
        }
        if let Some(input) = self.inputs.get(&variant_id) {
            input.update(cx, |input, cx| input.set_masked(!unmask, cx));
        }
        cx.notify();
    }

    /// A row's Configure: open the dialog on that provider, load its key,
    /// models, and hidden list, and seed a custom provider's definition
    /// draft (dialect pick + Base URL input) from what the engine serves.
    pub(super) fn configure(&mut self, org_id: &str, cx: &mut Context<Self>) {
        self.select(org_id, cx);
        self.configure_open = true;
        self.configure_focus_pending = true;
        self.configure_models_menu = Popup::default();
        self.configure_api_menu = Popup::default();
        self.configure_base_url = None;
        self.configure_base_url_editing = false;
        self.configure_base_url_focus_pending = false;
        self.configure_base_url_sub = None;
        let Some(rows) = self.providers.ready() else {
            return;
        };
        let Some(provider) = rows.iter().find(|row| row.id.as_str() == org_id) else {
            return;
        };
        if !provider.custom {
            return;
        }
        let Some(variant) = provider.variants.first() else {
            return;
        };
        self.configure_api = variant.api.clone().unwrap_or_default();
        cx.notify();
    }

    /// The Configure dialog closed: its transients (drafts, armed reset,
    /// record form) retire with it and the key re-masks.
    pub(super) fn close_configure(&mut self, cx: &mut Context<Self>) {
        self.configure_open = false;
        self.configure_focus_pending = false;
        self.configure_models_menu = Popup::default();
        self.configure_api_menu = Popup::default();
        self.configure_base_url = None;
        self.configure_base_url_editing = false;
        self.configure_base_url_focus_pending = false;
        self.configure_base_url_sub = None;
        self.conceal_keys(cx);
        self.close_panel_forms();
        cx.notify();
    }

    /// The Base URL row's pencil: seed an editable draft from the served
    /// endpoint. Save writes it back through the custom-provider definition.
    pub(super) fn edit_configure_base_url(&mut self, variant_id: &str, cx: &mut Context<Self>) {
        self.configure_base_url_editing = true;
        self.configure_base_url_focus_pending = true;
        if self.configure_base_url.is_some() {
            cx.notify();
            return;
        }
        let endpoint = self
            .providers
            .ready()
            .and_then(|rows| {
                rows.iter()
                    .flat_map(|provider| provider.variants.iter())
                    .find(|variant| variant.id.as_str() == variant_id)
                    .and_then(|variant| variant.base_url.clone())
            })
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut input = ComposerInput::new(
                t!("settings_providers_usage.providers.add_dialog.field_base_url"),
                cx,
            );
            if !endpoint.is_empty() {
                input.set_text(endpoint, cx);
            }
            input
        });
        // Enter commits the edit the same way the check button does.
        self.configure_base_url_sub = Some(cx.subscribe(&input, |page, _, event, cx| {
            if matches!(event, crate::composer::ComposerInputEvent::Submitted) {
                page.configure_base_url_editing = false;
                cx.notify();
            }
        }));
        self.configure_base_url = Some(input);
        cx.notify();
    }

    /// The check beside the inline editor: keep the draft, leave edit mode.
    pub(super) fn commit_configure_base_url(&mut self, cx: &mut Context<Self>) {
        self.configure_base_url_editing = false;
        cx.notify();
    }

    /// The dialog's dialect draft picks from the engine's registered set.
    pub(super) fn pick_configure_api(&mut self, dialect: String, cx: &mut Context<Self>) {
        self.configure_api = dialect;
        self.close_configure_api_menu(cx);
        cx.notify();
    }

    pub(super) fn toggle_configure_api_menu(&mut self, cx: &mut Context<Self>) {
        if self.configure_api_menu.is_open() {
            self.close_configure_api_menu(cx);
        } else {
            self.configure_api_menu.open(());
        }
        cx.notify();
    }

    fn close_configure_api_menu(&mut self, cx: &mut Context<Self>) {
        if self.configure_api_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.configure_api_menu);
            cx.notify();
        }
    }

    pub(super) fn toggle_configure_models_menu(&mut self, cx: &mut Context<Self>) {
        if self.configure_models_menu.take_press_was_open() || self.configure_models_menu.is_open()
        {
            self.close_configure_models_menu(cx);
        } else {
            self.configure_models_menu.open(());
        }
        cx.notify();
    }

    fn close_configure_models_menu(&mut self, cx: &mut Context<Self>) {
        if self.configure_models_menu.begin_close() {
            popover::reap_popup(cx, |page: &mut Self| &mut page.configure_models_menu);
            cx.notify();
        }
    }

    /// Save on the dialog: a custom provider's definition (name unchanged,
    /// the drafted Base URL and dialect) lands first, then the key — the
    /// add-dialog order, so a definition error never pairs with a stale
    /// endpoint key write.
    pub(super) fn save_configure(
        &mut self,
        variant_id: String,
        org_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let key = self
            .inputs
            .get(&variant_id)
            .map(|input| input.read(cx).text().to_string())
            .unwrap_or_default();
        if key.trim().is_empty() {
            self.fail(
                t!("settings_providers_usage.providers.error_api_key_required"),
                cx,
            );
            return;
        }
        let draft = self
            .configure_base_url
            .as_ref()
            .map(|input| input.read(cx).text().trim().to_string());
        // A custom provider always re-sends its definition (the dialect is
        // edited here too); a builtin only when the pencil drafted an
        // endpoint override. Without a draft the served endpoint is carried
        // through, never blanked.
        let custom = self.providers.ready().is_some_and(|rows| {
            rows.iter()
                .any(|row| row.id.as_str() == org_id.as_str() && row.custom)
        });
        let served_endpoint = self.providers.ready().and_then(|rows| {
            rows.iter()
                .flat_map(|row| row.variants.iter())
                .find(|variant| variant.id.as_str() == variant_id.as_str())
                .and_then(|variant| variant.base_url.clone())
        });
        let base_url = if custom {
            Some(draft.or(served_endpoint).unwrap_or_default())
        } else {
            draft
        };
        let dialect = self.configure_api.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let definition = if base_url.is_some() {
                let name = this
                    .update(cx, |page, _| {
                        page.providers
                            .ready()
                            .and_then(|rows| {
                                rows.iter()
                                    .find(|row| row.id.as_str() == org_id.as_str())
                                    .map(|row| row.name.clone())
                            })
                            .unwrap_or_else(|| org_id.clone())
                    })
                    .ok();
                Some(
                    engine
                        .client()
                        .call(
                            methods::SAVE_CUSTOM_PROVIDER,
                            serde_json::json!({
                                "id": org_id,
                                "name": name.unwrap_or_default(),
                                "baseUrl": base_url.clone().unwrap_or_default(),
                                "defaultApi": dialect,
                            }),
                        )
                        .await,
                )
            } else {
                None
            };
            let key_result = engine
                .client()
                .call(
                    methods::SAVE_PROVIDER_KEY,
                    serde_json::json!({"providerId": variant_id, "key": key}),
                )
                .await;
            this.update(cx, |page, cx| {
                let definition_error = definition.and_then(Result::err);
                if let Some(error) = &definition_error {
                    page.fail(error.to_string(), cx);
                }
                match key_result {
                    Ok(_) => {
                        crate::pickers::bump_provider_catalog(cx);
                        if definition_error.is_none() {
                            page.close_configure(cx);
                            cx.emit(ProvidersPageEvent::Saved(
                                t!("settings_providers_usage.providers.save_success")
                                    .into_owned()
                                    .into(),
                            ));
                        }
                        page.load(cx);
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Select the provider the configure dialog acts on: its active
    /// variant's key, models, and hidden list all load here. Re-selecting
    /// the shown provider re-runs the reads (the reveal fills only an
    /// untouched input).
    pub(super) fn select(&mut self, org_id: &str, cx: &mut Context<Self>) {
        let switching = self.selected.as_deref() != Some(org_id);
        self.selected = Some(org_id.to_string());
        if switching {
            self.conceal_keys(cx);
            self.close_panel_forms();
        }
        // Re-selecting still re-runs the reads: the reveal fills only an
        // untouched input, so a key stored since the pane first opened
        // lands on the next click without clobbering a draft.
        if let Some(variant_id) = self.active_variant_id(org_id) {
            self.ensure_variant_inputs(&variant_id, cx);
            self.load_key(&variant_id, cx);
            self.load_models(&variant_id, false, cx);
            self.load_hidden(&variant_id, false, cx);
        }
        cx.notify();
    }

    pub(super) fn switch_variant(
        &mut self,
        org_id: String,
        variant_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.selected_variant.get(&org_id).map(String::as_str) == Some(variant_id.as_str()) {
            return;
        }
        self.selected_variant.insert(org_id, variant_id.clone());
        self.conceal_keys(cx);
        self.close_panel_forms();
        self.ensure_variant_inputs(&variant_id, cx);
        self.load_key(&variant_id, cx);
        self.load_models(&variant_id, false, cx);
        self.load_hidden(&variant_id, false, cx);
        cx.notify();
    }

    /// Retire the per-provider transients: the record form and any armed
    /// reset belong to the provider the pane was showing.
    pub(super) fn close_panel_forms(&mut self) {
        // A record still on its way must not reopen the form over a provider
        // the user has switched away from.
        self.record_form_epoch += 1;
        self.record_form = None;
        self.armed_reset = None;
        self.configure_models_menu = Popup::default();
    }

    pub(super) fn load_models(&mut self, provider: &str, force: bool, cx: &mut Context<Self>) {
        if !force && matches!(self.models.get(provider), Some(Loadable::Ready(_))) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let provider = provider.to_string();
        if !matches!(self.models.get(&provider), Some(Loadable::Ready(_))) {
            self.models.insert(provider.clone(), Loadable::Loading);
        }
        let request_provider = provider.clone();
        let slot_provider = provider.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::LIST_MODELS,
                    serde_json::json!({"providerId": request_provider}),
                )
                .await;
            this.update(cx, |page, cx| {
                let models = match result {
                    Ok(value) => serde_json::from_value(value)
                        .map(Loadable::Ready)
                        .unwrap_or_else(|error| Loadable::Error(error.to_string())),
                    Err(error) => Loadable::Error(error.to_string()),
                };
                page.models.insert(slot_provider.clone(), models);
                // A fetch dialog that opened before this list landed learns
                // now which ids the provider already offers.
                page.fetch_models_loaded(&slot_provider, cx);
                cx.notify();
            })
            .ok();
        });
        self.model_tasks.insert(provider, task);
    }

    pub(super) fn remove_model(&mut self, provider: String, model: String, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::REMOVE_MODEL_RECORD,
                    serde_json::json!({"providerId": provider, "modelId": model}),
                )
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        crate::pickers::bump_provider_catalog(cx);
                        page.load_models(&provider, true, cx);
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn load_hidden(&mut self, provider: &str, force: bool, cx: &mut Context<Self>) {
        if !force && matches!(self.hidden.get(provider), Some(Loadable::Ready(_))) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let provider = provider.to_string();
        self.hidden.insert(provider.clone(), Loadable::Loading);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::LIST_HIDDEN_MODELS,
                    serde_json::json!({ "providerId": provider.clone() }),
                )
                .await;
            this.update(cx, |page, cx| {
                let rows = match result {
                    Ok(value) => serde_json::from_value(value)
                        .map(Loadable::Ready)
                        .unwrap_or_else(|error| Loadable::Error(error.to_string())),
                    Err(error) => Loadable::Error(error.to_string()),
                };
                page.hidden.insert(provider, rows);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Hides one catalog row: the engine takes the provider's whole hidden
    /// set, so the new set is the loaded one plus the id.
    pub(super) fn hide_model(
        &mut self,
        provider: String,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        let mut ids: Vec<String> = self
            .hidden
            .get(&provider)
            .and_then(Loadable::ready)
            .map(|rows| rows.iter().map(|row| row.id.clone()).collect())
            .unwrap_or_default();
        if !ids.contains(&model_id) {
            ids.push(model_id);
        }
        self.set_hidden(provider, ids, cx);
    }

    pub(super) fn unhide_model(
        &mut self,
        provider: String,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<String> = self
            .hidden
            .get(&provider)
            .and_then(Loadable::ready)
            .map(|rows| {
                rows.iter()
                    .map(|row| row.id.clone())
                    .filter(|id| id != &model_id)
                    .collect()
            })
            .unwrap_or_default();
        self.set_hidden(provider, ids, cx);
    }

    pub(super) fn set_hidden(
        &mut self,
        provider: String,
        model_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::SET_HIDDEN_MODELS,
                    serde_json::json!({
                        "providerId": provider.clone(),
                        "modelIds": model_ids,
                    }),
                )
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        crate::pickers::bump_provider_catalog(cx);
                        page.load_models(&provider, true, cx);
                        page.load_hidden(&provider, true, cx);
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Two-step per-provider reset: first click arms, second executes.
    pub(super) fn arm_or_reset(&mut self, provider: String, cx: &mut Context<Self>) {
        if self.armed_reset.as_deref() == Some(provider.as_str()) {
            self.armed_reset = None;
            self.reset_provider(provider, cx);
        } else {
            self.armed_reset = Some(provider);
            cx.notify();
        }
    }

    pub(super) fn reset_provider(&mut self, provider: String, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::RESET_PROVIDER_CATALOG,
                    serde_json::json!({ "providerId": provider }),
                )
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        page.close_panel_forms();
                        crate::pickers::bump_provider_catalog(cx);
                        page.load(cx);
                        page.load_models(&provider, true, cx);
                        page.load_hidden(&provider, true, cx);
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn reset_all(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::RESET_PROVIDER_CATALOG, serde_json::json!({}))
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        page.close_panel_forms();
                        crate::pickers::bump_provider_catalog(cx);
                        page.load(cx);
                        let refresh: Vec<String> = page.models.keys().cloned().collect();
                        for provider in refresh {
                            page.load_models(&provider, true, cx);
                            page.load_hidden(&provider, true, cx);
                        }
                    }
                    Err(error) => page.fail(error.to_string(), cx),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// The key row's Test button: one ProbeProvider call; the status line
    /// under the row renders the verdict. The fetch dialog reads the same
    /// map (its own flow opens it), so the two never fight over state.
    pub(super) fn probe(&mut self, provider: String, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.probes.insert(provider.clone(), ProbeState::Running);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::PROBE_PROVIDER,
                    serde_json::json!({ "providerId": provider }),
                )
                .await;
            this.update(cx, |page, cx| {
                match result.map_err(|error| error.to_string()).and_then(|value| {
                    serde_json::from_value::<ProbeOutcome>(value).map_err(|error| error.to_string())
                }) {
                    Ok(outcome) => {
                        page.probes
                            .insert(provider.clone(), ProbeState::Done(outcome));
                    }
                    Err(error) => {
                        page.probes.remove(&provider);
                        page.fail(error, cx);
                    }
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
    use crate::settings::providers::test_support::ProvidersHarness;
    use crate::settings::providers::test_support::providers_harness;

    #[test]
    fn refresh_keeps_ready_provider_rows_mounted() {
        let mut providers = Loadable::Ready(Vec::<Provider>::new());

        mark_provider_loading(&mut providers);

        assert!(matches!(providers, Loadable::Ready(_)));
    }

    /// "Open in Settings" names a concrete variant: the pane shows its
    /// organization selected on that variant, not the first one. Removing a
    /// custom provider goes through the confirm dialog: Cancel sends
    /// nothing, Remove sends the definition removal.
    #[gpui::test]
    fn focusing_a_variant_selects_its_organization_on_it(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::*;

        let harness = providers_harness(cx);
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("beta-cn".into(), cx)
        });
        harness.pump();
        let (selected, variant) = harness.page.update(&mut *harness.visual, |page, _| {
            (page.selected.clone(), page.active_variant_id("beta"))
        });
        assert_eq!(selected.as_deref(), Some("beta"));
        assert_eq!(variant.as_deref(), Some("beta-cn"));
    }

    /// Removing a custom provider goes through the confirm dialog: Cancel
    /// sends nothing, Remove sends the definition removal.
    #[gpui::test]
    fn removing_a_custom_provider_asks_first(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        let arm = |harness: &mut ProvidersHarness<'_>| {
            harness.page.update(&mut *harness.visual, |page, cx| {
                page.confirm_remove = Some(RemoveConfirm {
                    provider: "acme".into(),
                    org: "acme".into(),
                    name: "Acme".into(),
                });
                cx.notify();
            });
            harness.pump();
        };
        arm(&mut harness);
        harness.click("remove-provider-cancel");
        assert!(harness.engine.removed.lock().unwrap().is_empty());
        arm(&mut harness);
        harness.click("remove-provider-confirm");
        let removed = harness.engine.removed.lock().unwrap().clone();
        assert_eq!(removed.len(), 1, "{removed:?}");
        assert_eq!(removed[0]["providerId"], "acme");
    }
}
