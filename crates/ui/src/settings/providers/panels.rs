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
            pill.border_color(theme.accent)
                .bg(theme.accent_wash)
                .text_color(theme.accent)
                .font_weight(gpui::FontWeight::MEDIUM)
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

    let variant_label = variant
        .map(|variant| variant.name.clone())
        .unwrap_or_else(|| provider.name.clone());

    let probe_id = variant_id.clone();
    let save_variant = variant_id.clone();
    let save_org = org_id.clone();
    // The header's Reset: confirms in a modal before dropping this provider's
    // live overrides back to the compiled catalog.
    let reset_id = variant_id.clone();
    let reset = reset_catalog_link(index, &reset_id, &variant_label, custom, theme, cx);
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
                .child(popover::dialog_title(theme, &provider.name))
                .child(popover::dialog_body(
                    theme,
                    t!("settings_providers_usage.providers.configure_subtitle"),
                ))
                .children(variant_selector(provider, &variant_id, theme, cx)),
        )
        .child(div().flex_none().child(reset));

    // The grouped form card: label left, the value (or its control) right.
    let form_row = |label: AnyElement, value: AnyElement, first: bool, theme: &Theme| {
        grouped_form_row(theme, first)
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
                widgets::quiet_text_button(theme)
                    .id(("test-provider", index))
                    .debug_selector(|| "test-provider".into())
                    .hover(|el| el.bg(crate::theme::ink(0.06)).text_color(theme.text))
                    .on_click(cx.listener(move |page, _, _, cx| page.probe(probe_id.clone(), cx)))
                    .child(t!("settings_providers_usage.providers.test")),
            )
            // Remove key: a variant with a stored key shows a compact trash
            // icon button that opens a confirmation dialog; a variant without
            // a key does not show the action at all.
            .children(variant.and_then(|variant| {
                variant.configured.then(|| {
                    let remove_key_id = variant_id.clone();
                    let remove_key_label = variant_label.clone();
                    let danger = theme.danger;
                    let danger_muted = theme.danger_muted;
                    let group_name = SharedString::from(format!("remove-provider-key-{index}"));
                    widgets::small_icon_button_frame(group_name.clone())
                        .size(px(28.0))
                        .debug_selector(|| "remove-provider-key".into())
                        .group(group_name.clone())
                        .hover(move |style| style.bg(danger.opacity(0.10)))
                        .tooltip(|_, cx| {
                            cx.new(|_| {
                                crate::popover::TextTooltip(
                                    t!("settings_providers_usage.providers.remove_key").into(),
                                )
                            })
                            .into()
                        })
                        .on_click(cx.listener(move |page, _, _, cx| {
                            cx.stop_propagation();
                            page.request_remove_key(
                                remove_key_id.clone(),
                                remove_key_label.clone(),
                                cx,
                            )
                        }))
                        .child(
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(14.0))
                                .text_color(theme.text_muted)
                                .group_hover(group_name, move |style| {
                                    style.text_color(danger_muted)
                                }),
                        )
                })
            }))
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

    // Base URL: the endpoint as a row of the same card. A custom provider's
    // definition carries the endpoint, so the pencil flips the row into the
    // draft input. A builtin's is the catalog overlay's to override
    // (ADR-three-layer-provider-catalog): `SaveCustomProvider` refuses a
    // catalog id, so an editor here would be a write that cannot land —
    // the row only states the served endpoint.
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
            .children(custom.then(|| {
                let id = ("edit-base-url", index);
                let mut button = div()
                    .id(id)
                    .debug_selector(|| "edit-base-url".into())
                    .size(px(24.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(Theme::CONTROL_RADIUS))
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
            }))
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

/// One Models-menu row's inputs: the slot and ids the element ids key off,
/// the display label, whether the model is in the picker (`checked`) or
/// hidden, and whether it is user-owned (edit and delete show).
struct ModelCheckRow<'a> {
    index: usize,
    raw_id: &'a str,
    label: &'a str,
    checked: bool,
    provider: String,
    model_id: String,
    custom: bool,
}

/// One row of the Models menu: a checkbox, the label, and — for a
/// user-owned row — edit and delete. Checking hides or unhides; the menu
/// stays open.
fn model_check_row(
    row: ModelCheckRow,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let ModelCheckRow {
        index,
        raw_id,
        label,
        checked,
        provider,
        model_id,
        custom,
    } = row;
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
                    ModelCheckRow {
                        index,
                        raw_id: raw,
                        label: &model.label,
                        checked: true,
                        provider: variant_id.to_string(),
                        model_id: model.id.clone(),
                        custom: model.custom,
                    },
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
                ModelCheckRow {
                    index,
                    raw_id: raw,
                    label: &label,
                    checked: false,
                    provider: variant_id.to_string(),
                    model_id: model.id.clone(),
                    custom: false,
                },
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

/// Which destructive action a Configure-dialog confirmation modal guards.
#[derive(Clone, Copy)]
pub(super) enum VariantConfirmKind {
    RemoveKey,
    Reset { custom: bool },
}

/// A pending key removal or per-provider reset, awaiting its confirm dialog.
pub(super) struct VariantConfirm {
    pub(super) kind: VariantConfirmKind,
    pub(super) variant_id: String,
    pub(super) name: String,
    pub(super) focus: gpui::FocusHandle,
    pub(super) focus_pending: bool,
}

struct ConfirmDialogSpec<'a> {
    title: &'a str,
    body: SharedString,
    cancel_id: &'static str,
    cancel_label: &'a str,
    confirm_id: &'static str,
    confirm_label: &'a str,
    focus: Option<&'a gpui::FocusHandle>,
}

fn confirm_dialog_card(
    spec: ConfirmDialogSpec<'_>,
    theme: &Theme,
    on_cancel: impl Fn(&mut ProvidersPage, &mut Window, &mut Context<ProvidersPage>) + 'static,
    on_confirm: impl Fn(&mut ProvidersPage, &mut Window, &mut Context<ProvidersPage>) + 'static,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let cancel_id = spec.cancel_id;
    let confirm_id = spec.confirm_id;
    let on_cancel = std::rc::Rc::new(on_cancel);
    let cancel_out = on_cancel.clone();
    let cancel_key = on_cancel.clone();
    let mut card = popover::dialog_card(theme)
        .on_mouse_down_out(cx.listener(move |page, _, window, cx| {
            cancel_out(page, window, cx);
        }))
        .on_key_down(
            cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cancel_key(page, window, cx);
                    cx.stop_propagation();
                }
            }),
        );
    if let Some(focus) = spec.focus {
        card = card.track_focus(focus);
    }
    card.child(popover::dialog_title(theme, spec.title))
        .child(
            div()
                .mt(px(6.0))
                .child(popover::dialog_body(theme, spec.body)),
        )
        .child(
            div()
                .mt(px(16.0))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(theme, spec.cancel_label, cancel_id)
                        .id(cancel_id)
                        .debug_selector(move || cancel_id.into())
                        .on_click(cx.listener(move |page, _, window, cx| {
                            on_cancel(page, window, cx);
                        })),
                )
                .child(
                    popover::btn_danger(theme, spec.confirm_label)
                        .id(confirm_id)
                        .debug_selector(move || confirm_id.into())
                        .on_click(cx.listener(move |page, _, window, cx| {
                            on_confirm(page, window, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// The header's Reset button: opens the per-provider reset confirm dialog.
pub(super) fn reset_catalog_link(
    index: usize,
    provider_id: &str,
    provider_label: &str,
    custom: bool,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let reset_provider = provider_id.to_string();
    let reset_label = provider_label.to_string();
    let group_name = SharedString::from(format!("reset-provider-{index}"));
    let hover_text = theme.text;
    widgets::quiet_text_button(theme)
        .id(("reset-provider", index))
        .debug_selector(move || format!("reset-provider-{index}"))
        .group(group_name.clone())
        .flex_none()
        .gap(px(6.0))
        .hover(move |style| style.bg(crate::theme::ink(0.06)).text_color(hover_text))
        .on_click(cx.listener(move |page, _, _, cx| {
            cx.stop_propagation();
            page.request_reset(reset_provider.clone(), reset_label.clone(), custom, cx);
        }))
        .child(
            crate::icons::icon(crate::icons::RESTART)
                .size(px(13.0))
                .flex_none()
                .text_color(theme.text_muted)
                .group_hover(group_name, move |style| style.text_color(hover_text)),
        )
        .child(t!("settings_providers_usage.providers.reset"))
        .into_any_element()
}

/// Confirm removing a stored API key or resetting a provider's live catalog entries.
pub(super) fn variant_confirm_dialog(
    confirm: &VariantConfirm,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> (&'static str, AnyElement) {
    let variant_id = confirm.variant_id.clone();
    let cancel_label = t!("settings_providers_usage.providers.cancel");
    match confirm.kind {
        VariantConfirmKind::RemoveKey => {
            let title = t!(
                "settings_providers_usage.providers.remove_key_dialog_title",
                name = confirm.name.as_str()
            );
            let body = t!(
                "settings_providers_usage.providers.remove_key_dialog_body",
                name = confirm.name.as_str()
            );
            let confirm_label = t!("settings_providers_usage.providers.remove_key");
            let card = confirm_dialog_card(
                ConfirmDialogSpec {
                    title: &title,
                    body: SharedString::from(body.into_owned()),
                    cancel_id: "remove-key-cancel",
                    cancel_label: &cancel_label,
                    confirm_id: "remove-key-confirm",
                    confirm_label: &confirm_label,
                    focus: Some(&confirm.focus),
                },
                theme,
                |page, window, cx| page.dismiss_variant_confirm(window, cx),
                move |page, window, cx| {
                    page.dismiss_variant_confirm(window, cx);
                    page.remove_key(variant_id.clone(), cx);
                },
                cx,
            );
            ("remove-provider-key-dialog", card)
        }
        VariantConfirmKind::Reset { custom } => {
            let title = t!(
                "settings_providers_usage.providers.reset_dialog_title",
                name = confirm.name.as_str()
            );
            let body = if custom {
                t!("settings_providers_usage.providers.remove_dialog_body")
            } else {
                t!(
                    "settings_providers_usage.providers.reset_dialog_body",
                    name = confirm.name.as_str()
                )
            };
            let confirm_label = t!("settings_providers_usage.providers.reset");
            let card = confirm_dialog_card(
                ConfirmDialogSpec {
                    title: &title,
                    body: SharedString::from(body.into_owned()),
                    cancel_id: "reset-provider-cancel",
                    cancel_label: &cancel_label,
                    confirm_id: "reset-provider-confirm",
                    confirm_label: &confirm_label,
                    focus: Some(&confirm.focus),
                },
                theme,
                |page, window, cx| page.dismiss_variant_confirm(window, cx),
                move |page, window, cx| {
                    page.dismiss_variant_confirm(window, cx);
                    page.reset_provider(variant_id.clone(), custom, cx);
                },
                cx,
            );
            ("reset-provider-dialog", card)
        }
    }
}

/// Confirm removing a custom provider and its catalog entries.
pub(super) fn remove_provider_dialog(
    confirm: &RemoveConfirm,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let provider = confirm.provider.clone();
    let org = confirm.org.clone();
    let title = t!(
        "settings_providers_usage.providers.remove_dialog_title",
        name = confirm.name.as_str()
    );
    let body = t!("settings_providers_usage.providers.remove_dialog_body");
    let cancel_label = t!("settings_providers_usage.providers.cancel");
    let confirm_label = t!("settings_providers_usage.providers.remove");
    confirm_dialog_card(
        ConfirmDialogSpec {
            title: &title,
            body: SharedString::from(body.into_owned()),
            cancel_id: "remove-provider-cancel",
            cancel_label: &cancel_label,
            confirm_id: "remove-provider-confirm",
            confirm_label: &confirm_label,
            focus: None,
        },
        theme,
        |page, _, cx| {
            page.confirm_remove = None;
            cx.notify();
        },
        move |page, _, cx| {
            page.confirm_remove = None;
            page.remove_custom_provider(provider.clone(), org.clone(), cx);
        },
        cx,
    )
}

/// The global reset's confirm dialog (the archived page's clear-all
/// pattern): destructive, counted-out, explicit.
pub(super) fn reset_all_dialog(theme: &Theme, cx: &mut Context<ProvidersPage>) -> AnyElement {
    let title = t!("settings_providers_usage.providers.reset_all_title");
    let body = t!("settings_providers_usage.providers.reset_all_body");
    let cancel_label = t!("settings_providers_usage.providers.cancel");
    let confirm_label = t!("settings_providers_usage.providers.reset_all");
    confirm_dialog_card(
        ConfirmDialogSpec {
            title: &title,
            body: SharedString::from(body.into_owned()),
            cancel_id: "reset-all-cancel",
            cancel_label: &cancel_label,
            confirm_id: "reset-all-confirm",
            confirm_label: &confirm_label,
            focus: None,
        },
        theme,
        |page, _, cx| {
            page.confirm_reset_all = false;
            cx.notify();
        },
        |page, _, cx| {
            page.confirm_reset_all = false;
            page.reset_all(cx);
        },
        cx,
    )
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

    /// The Configure dialog closed: its transients (drafts, pending
    /// confirmations, record form) retire with it and the key re-masks. A key
    /// typed and then cancelled is no draft to keep: the field empties with
    /// the dialog, and a reveal still on its way is dropped with it, so
    /// reopening reads the store again instead of resurfacing what was
    /// abandoned — masked, that draft passed for the stored key, and rode
    /// the next save.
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
        self.key_tasks.clear();
        for input in self.inputs.values() {
            input.update(cx, |input, cx| input.set_text(String::new(), cx));
        }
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

    /// Save on the dialog. A custom provider's definition (the dialect and
    /// the Base URL are edited here) and only a key that was typed go to the
    /// engine as one operation: the definition lands first, and when the
    /// key's write then fails the engine puts a moved endpoint back — a
    /// stored key never stays next to an endpoint it was not saved for. A
    /// refused definition writes nothing, so a provider added without a key
    /// (a local gateway) stays editable. A builtin has no definition to
    /// write — `SaveCustomProvider` refuses a catalog id — so its only write
    /// is the key: with the field empty, Save has nothing to do.
    pub(super) fn save_configure(
        &mut self,
        variant_id: String,
        org_id: String,
        cx: &mut Context<Self>,
    ) {
        // One write at a time: a second Save, or a Remove key, would race
        // the pair that is mid-change.
        if self.saving {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        // The key goes to the store as typed; only the nothing-typed test
        // ignores surrounding whitespace.
        let key = self
            .inputs
            .get(&variant_id)
            .map(|input| input.read(cx).text().to_string())
            .unwrap_or_default();
        let custom = self.providers.ready().is_some_and(|rows| {
            rows.iter()
                .any(|row| row.id.as_str() == org_id.as_str() && row.custom)
        });
        if !custom && key.trim().is_empty() {
            self.fail(
                t!("settings_providers_usage.providers.error_api_key_required"),
                cx,
            );
            return;
        }
        // A custom provider always re-sends its definition: the drafted
        // Base URL, or — with no draft, or one cleared back to blank, as
        // the row then shows — the served endpoint, never a blank.
        let base_url = custom.then(|| {
            let served_endpoint = self.providers.ready().and_then(|rows| {
                rows.iter()
                    .flat_map(|row| row.variants.iter())
                    .find(|variant| variant.id.as_str() == variant_id.as_str())
                    .and_then(|variant| variant.base_url.clone())
            });
            let draft = self
                .configure_base_url
                .as_ref()
                .map(|input| input.read(cx).text().trim().to_string())
                .filter(|draft| !draft.is_empty());
            draft.or(served_endpoint).unwrap_or_default()
        });
        let dialect = self.configure_api.clone();
        // One save at a time; while it is being written this dialog starts
        // no probe and no second write over it (see `probe`).
        self.saving = true;
        self.write_task = Some(cx.spawn(async move |this, cx| {
            // One reply for the whole save: a custom provider's definition
            // carries its typed key, and a builtin writes its key alone.
            let result = match base_url {
                Some(base_url) => {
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
                    let mut params = serde_json::json!({
                        "id": org_id,
                        "name": name.unwrap_or_default(),
                        "baseUrl": base_url,
                        "defaultApi": dialect,
                    });
                    if !key.trim().is_empty() {
                        params["key"] = serde_json::Value::String(key.clone());
                    }
                    engine
                        .client()
                        .call(methods::SAVE_CUSTOM_PROVIDER, params)
                        .await
                }
                None => {
                    engine
                        .client()
                        .call(
                            methods::SAVE_PROVIDER_KEY,
                            serde_json::json!({"providerId": variant_id, "key": key}),
                        )
                        .await
                }
            };
            this.update(cx, |page, cx| {
                page.saving = false;
                match result {
                    Ok(_) => {
                        crate::pickers::bump_provider_catalog(cx);
                        page.close_configure(cx);
                        cx.emit(ProvidersPageEvent::Saved(
                            t!("settings_providers_usage.providers.save_success")
                                .into_owned()
                                .into(),
                        ));
                    }
                    // The dialog stays on its drafts with the engine's
                    // reason. Nothing of the pair is left mixed: a refused
                    // definition wrote nothing, and a key that would not
                    // write took its endpoint change back with it.
                    Err(error) => page.fail(error.to_string(), cx),
                }
                page.load(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Open the confirmation dialog to drop one variant's stored key.
    pub(super) fn request_remove_key(
        &mut self,
        variant_id: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        if self.saving {
            return;
        }
        self.confirm_variant = Some(VariantConfirm {
            kind: VariantConfirmKind::RemoveKey,
            variant_id,
            name,
            focus: cx.focus_handle(),
            focus_pending: true,
        });
        cx.notify();
    }

    /// Open the confirmation dialog to reset one provider's catalog overrides.
    pub(super) fn request_reset(
        &mut self,
        variant_id: String,
        name: String,
        custom: bool,
        cx: &mut Context<Self>,
    ) {
        if self.saving {
            return;
        }
        self.confirm_variant = Some(VariantConfirm {
            kind: VariantConfirmKind::Reset { custom },
            variant_id,
            name,
            focus: cx.focus_handle(),
            focus_pending: true,
        });
        cx.notify();
    }

    pub(super) fn dismiss_variant_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_variant = None;
        if self.configure_open {
            window.focus(&self.configure_focus, cx);
        }
        cx.notify();
    }

    /// `RemoveProviderKey` for one variant. It is unconfigured from here:
    /// the field showed the stored key, so it empties — and a reveal still
    /// on its way is dropped, or it would refill the field with the key
    /// that just left — its last probe verdict goes with the key, and the
    /// list reloads to file the row under Not configured.
    fn remove_key(&mut self, variant_id: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.saving = true;
        self.write_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::REMOVE_PROVIDER_KEY,
                    serde_json::json!({"providerId": variant_id}),
                )
                .await;
            this.update(cx, |page, cx| {
                page.saving = false;
                match result {
                    Ok(_) => {
                        page.key_tasks.clear();
                        if let Some(input) = page.inputs.get(&variant_id) {
                            input.update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        // A verdict about the key that just left says
                        // nothing about the variant as it stands.
                        page.probes.remove(&variant_id);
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

    /// Retire the per-provider transients: the record form and any pending
    /// key/reset confirmation belong to the provider and variant the pane was
    /// showing.
    pub(super) fn close_panel_forms(&mut self) {
        // A record still on its way must not reopen the form over a provider
        // the user has switched away from.
        self.record_form_epoch += 1;
        self.record_form = None;
        self.confirm_variant = None;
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

    pub(super) fn reset_provider(
        &mut self,
        provider: String,
        custom: bool,
        cx: &mut Context<Self>,
    ) {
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
                        if custom && page.selected.as_deref() == Some(provider.as_str()) {
                            page.selected = None;
                            page.close_configure(cx);
                        } else {
                            page.close_panel_forms();
                        }
                        crate::pickers::bump_provider_catalog(cx);
                        page.load(cx);
                        if !custom {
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
    /// map (its own flow opens it), so the two never fight over state. The
    /// engine already holds a probe back until a save in front of it is
    /// done, so the pair is never read half-applied; the dialog starts none
    /// over its own save all the same — a probe queued behind a save would
    /// report on a pair the user has not yet seen land.
    pub(super) fn probe(&mut self, provider: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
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
    use crate::settings::providers::test_support::EngineHarness;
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

    /// A real engine on a fresh data dir, with one user-defined provider
    /// stored through the RPC contract — with a key when `key` is some.
    async fn engine_with_gateway(
        key: Option<&str>,
    ) -> (
        crate::engine_fixture::Fixture,
        std::sync::Arc<holt_engine::LocalEngine>,
    ) {
        use crate::engine_fixture::{Fixture, ScriptedProvider};
        use holt_rpc::RpcService as _;

        let fixture = Fixture::new();
        let engine = std::sync::Arc::new(fixture.engine(&ScriptedProvider::new(vec![])));
        engine
            .handle(
                methods::SAVE_CUSTOM_PROVIDER,
                serde_json::json!({
                    "id": "gw",
                    "name": "Company Gateway",
                    "baseUrl": "https://gw.example/v1",
                    "defaultApi": "openai-completions",
                }),
            )
            .await
            .unwrap();
        if let Some(key) = key {
            engine
                .handle(
                    methods::SAVE_PROVIDER_KEY,
                    serde_json::json!({"providerId": "gw", "key": key}),
                )
                .await
                .unwrap();
        }
        (fixture, engine)
    }

    /// What the engine stores for a provider: its key (`None` when none)
    /// and the endpoint `ListProviders` serves for its variant.
    async fn stored_provider(
        engine: &holt_engine::LocalEngine,
        provider: &str,
    ) -> (Option<String>, Option<String>) {
        use holt_rpc::{RpcReply, RpcService as _};

        let holt_rpc::RpcReply::Value(key) = engine
            .handle(
                methods::REVEAL_PROVIDER_KEY,
                serde_json::json!({"providerId": provider}),
            )
            .await
            .unwrap()
        else {
            panic!("RevealProviderKey did not return a value");
        };
        let key = key["key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .map(str::to_string);
        let RpcReply::Value(rows) = engine
            .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("ListProviders did not return a value");
        };
        let base_url = rows
            .as_array()
            .expect("a list of rows")
            .iter()
            .flat_map(|row| row["variants"].as_array().into_iter().flatten())
            .find(|variant| variant["id"] == serde_json::json!(provider))
            .and_then(|variant| variant["baseUrl"].as_str())
            .map(str::to_string);
        (key, base_url)
    }

    fn page_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The reported scenario end to end on a real engine: a custom
    /// provider's Base URL drafted to something the engine refuses, a
    /// different key typed over the stored one. The definition never lands,
    /// so the key never moves either — the dialog used to write the key
    /// whatever the definition's save had said.
    #[gpui::test]
    fn a_refused_endpoint_leaves_the_stored_key_as_it_was(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{EngineHarness, engine_harness};

        let runtime = page_runtime();
        let (_fixture, engine) = runtime.block_on(engine_with_gateway(Some("sk-original")));
        let mut harness: EngineHarness<'_> = engine_harness(cx, runtime, engine.clone());
        let page = harness.page.clone();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("gw".into(), cx)
        });
        harness.settle(|visual| {
            page.update(&mut *visual, |page, _| {
                page.selected.as_deref() == Some("gw") && page.inputs.contains_key("gw")
            })
        });

        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = errors.clone();
        let _listener = harness.visual.update(|_window, cx| {
            cx.new(|cx| {
                cx.subscribe(&page, move |_, _, event: &ProvidersPageEvent, _| {
                    if let ProvidersPageEvent::Error(message) = event {
                        sink.lock().unwrap().push(message.to_string());
                    }
                })
                .detach();
            })
        });

        harness.click("edit-base-url");
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.configure_base_url
                .as_ref()
                .expect("the pencil opened the editor")
                .update(cx, |input, cx| input.set_text("not a url".to_string(), cx));
            page.inputs
                .get("gw")
                .expect("the key input")
                .clone()
                .update(cx, |input, cx| input.set_text("sk-typed".to_string(), cx));
        });
        harness.click("configure-save");
        harness.settle(|_| !errors.lock().unwrap().is_empty());
        let errors = errors.lock().unwrap().clone();
        assert!(
            errors.len() == 1 && errors[0].contains("baseUrl"),
            "the engine's refusal is the one report: {errors:?}"
        );

        let (key, base_url) = harness.runtime.block_on(stored_provider(&engine, "gw"));
        assert_eq!(
            key.as_deref(),
            Some("sk-original"),
            "the stored key never moved"
        );
        assert_eq!(base_url.as_deref(), Some("https://gw.example/v1"));
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(open, "the dialog stays for a correction");
    }

    /// A provider added without a key — a local gateway — stays editable:
    /// its Base URL saves on the definition alone, and no key write rides
    /// it. The dialog used to refuse every save until a key was typed.
    #[gpui::test]
    fn a_keyless_custom_provider_saves_its_definition(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{EngineHarness, engine_harness};

        let runtime = page_runtime();
        let (_fixture, engine) = runtime.block_on(engine_with_gateway(None));
        let mut harness: EngineHarness<'_> = engine_harness(cx, runtime, engine.clone());
        let page = harness.page.clone();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("gw".into(), cx)
        });
        harness.settle(|visual| {
            page.update(&mut *visual, |page, _| {
                page.selected.as_deref() == Some("gw") && page.inputs.contains_key("gw")
            })
        });

        harness.click("edit-base-url");
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.configure_base_url
                .as_ref()
                .expect("the pencil opened the editor")
                .update(cx, |input, cx| {
                    input.set_text("https://gw.example/v2".to_string(), cx)
                });
        });
        harness.click("configure-save");
        harness.settle(|visual| page.update(&mut *visual, |page, _| !page.configure_open));
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(!open, "the definition-only save closes the dialog");

        let (key, base_url) = harness.runtime.block_on(stored_provider(&engine, "gw"));
        assert_eq!(base_url.as_deref(), Some("https://gw.example/v2"));
        assert_eq!(key, None, "no key write rode the save");
    }

    /// A builtin's endpoint is the catalog overlay's: on a real engine the
    /// row offers no editor, and Save writes the key alone — the one write
    /// the engine takes for a catalog id.
    #[gpui::test]
    fn a_builtin_saves_its_key_and_never_a_definition(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{EngineHarness, engine_harness};
        use holt_rpc::{RpcReply, RpcService as _};

        let runtime = page_runtime();
        let (_fixture, engine) = runtime.block_on(engine_with_gateway(None));
        let RpcReply::Value(rows) = runtime
            .block_on(engine.handle(methods::LIST_PROVIDERS, serde_json::json!({})))
            .unwrap()
        else {
            panic!("ListProviders did not return a value");
        };
        let builtin = rows
            .as_array()
            .expect("a list of rows")
            .iter()
            .find(|row| row["custom"] == serde_json::json!(false))
            .and_then(|row| row["variants"].as_array())
            .and_then(|variants| variants.first())
            .and_then(|variant| variant["id"].as_str())
            .expect("the catalog lists a builtin")
            .to_string();

        let mut harness: EngineHarness<'_> = engine_harness(cx, runtime, engine.clone());
        let page = harness.page.clone();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider(builtin.clone(), cx)
        });
        harness.settle(|visual| {
            page.update(&mut *visual, |page, _| {
                page.active_variant_id(&builtin)
                    .is_some_and(|variant| variant == builtin)
            })
        });
        assert!(
            harness.visual.debug_bounds("edit-base-url").is_none(),
            "a builtin row offers no Base URL editor"
        );

        harness.page.update(&mut *harness.visual, |page, cx| {
            page.inputs
                .get(&builtin)
                .expect("the key input")
                .clone()
                .update(cx, |input, cx| input.set_text("sk-builtin".to_string(), cx));
        });
        harness.click("configure-save");
        harness.settle(|visual| page.update(&mut *visual, |page, _| !page.configure_open));
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(!open, "the key-only save closes the dialog");

        let (key, _) = harness.runtime.block_on(stored_provider(&engine, &builtin));
        assert_eq!(key.as_deref(), Some("sk-builtin"), "the key is the save");
    }

    /// The variant `ListProviders` serves for one id: its `configured` flag
    /// and endpoint live here.
    async fn listed_variant(
        engine: &holt_engine::LocalEngine,
        variant: &str,
    ) -> Option<serde_json::Value> {
        use holt_rpc::{RpcReply, RpcService as _};

        let RpcReply::Value(rows) = engine
            .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("ListProviders did not return a value");
        };
        rows.as_array()
            .expect("a list of rows")
            .iter()
            .flat_map(|row| row["variants"].as_array().into_iter().flatten())
            .find(|served| served["id"] == serde_json::json!(variant))
            .cloned()
    }

    /// The first variant of the first builtin the catalog lists.
    async fn builtin_variant(engine: &holt_engine::LocalEngine) -> String {
        use holt_rpc::{RpcReply, RpcService as _};

        let RpcReply::Value(rows) = engine
            .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("ListProviders did not return a value");
        };
        rows.as_array()
            .expect("a list of rows")
            .iter()
            .find(|row| row["custom"] == serde_json::json!(false))
            .and_then(|row| row["variants"].as_array())
            .and_then(|variants| variants.first())
            .and_then(|variant| variant["id"].as_str())
            .expect("the catalog lists a builtin")
            .to_string()
    }

    /// Make the credential store stop taking writes, the way the engine's
    /// own test does: a non-empty directory where its file belongs fails
    /// the save's rename, while the settings a definition is written to
    /// stay writable.
    fn jam_credential_store(fixture: &crate::engine_fixture::Fixture) {
        let credentials = fixture.data_dir.path().join("provider-credentials.json");
        let _ = std::fs::remove_file(&credentials);
        std::fs::create_dir(&credentials).unwrap();
        std::fs::write(credentials.join("occupied"), b"x").unwrap();
    }

    /// Collect the page's error toasts: the sink, and the listener entity
    /// that must outlive the waits for it to keep receiving.
    fn error_sink(
        visual: &mut gpui::VisualTestContext,
        page: &Entity<ProvidersPage>,
    ) -> (std::sync::Arc<std::sync::Mutex<Vec<String>>>, Entity<()>) {
        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = errors.clone();
        let listener = visual.update(|_window, cx| {
            cx.new(|cx| {
                cx.subscribe(page, move |_, _, event: &ProvidersPageEvent, _| {
                    if let ProvidersPageEvent::Error(message) = event {
                        sink.lock().unwrap().push(message.to_string());
                    }
                })
                .detach();
            })
        });
        (errors, listener)
    }

    /// What a variant's key input currently shows.
    fn key_field(
        visual: &mut gpui::VisualTestContext,
        page: &Entity<ProvidersPage>,
        variant: &str,
    ) -> String {
        page.update(visual, |page, cx| {
            page.inputs
                .get(variant)
                .map(|input| input.read(cx).text().to_string())
                .unwrap_or_default()
        })
    }

    fn type_key(
        visual: &mut gpui::VisualTestContext,
        page: &Entity<ProvidersPage>,
        variant: &str,
        text: &str,
    ) {
        page.update(visual, |page, cx| {
            page.inputs
                .get(variant)
                .unwrap_or_else(|| panic!("the {variant} key input"))
                .clone()
                .update(cx, |input, cx| input.set_text(text.to_string(), cx));
        });
    }

    /// Open the Configure dialog on a provider over a real engine, and let
    /// the selection's reads land.
    fn open_configure(harness: &mut EngineHarness<'_>, provider: &str) {
        let page = harness.page.clone();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider(provider.into(), cx)
        });
        harness.settle(|visual| {
            page.update(visual, |page, _| {
                page.selected.as_deref() == Some(provider) && page.inputs.contains_key(provider)
            })
        });
    }

    /// The second write is the one that can strand a pair, met the way the
    /// user meets it: the Base URL drafted to a new endpoint and a new key
    /// typed over the stored one, with the key's write failing. The dialog
    /// used to land the endpoint and then fail on the key, leaving the new
    /// endpoint beside the old key — which Test would send to a host it was
    /// never saved for. The pair now goes as one operation, and the engine
    /// takes the endpoint back.
    #[gpui::test]
    fn a_failed_key_write_takes_the_endpoint_back(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{EngineHarness, engine_harness};

        let runtime = page_runtime();
        let (fixture, engine) = runtime.block_on(engine_with_gateway(Some("sk-original")));
        jam_credential_store(&fixture);
        let mut harness: EngineHarness<'_> = engine_harness(cx, runtime, engine.clone());
        let page = harness.page.clone();
        open_configure(&mut harness, "gw");
        let (errors, _listener) = error_sink(harness.visual, &page);

        harness.click("edit-base-url");
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.configure_base_url
                .as_ref()
                .expect("the pencil opened the editor")
                .update(cx, |input, cx| {
                    input.set_text("https://gw.example/v2".to_string(), cx)
                });
        });
        type_key(harness.visual, &page, "gw", "sk-typed");
        harness.click("configure-save");
        harness.settle(|_| !errors.lock().unwrap().is_empty());
        let reported = errors.lock().unwrap().clone();
        assert_eq!(
            reported.len(),
            1,
            "the key's write is the one failure: {reported:?}"
        );
        assert!(
            reported[0].contains("withdrawn"),
            "the report says the endpoint went back: {reported:?}"
        );

        let (key, base_url) = harness.runtime.block_on(stored_provider(&engine, "gw"));
        assert_eq!(
            base_url.as_deref(),
            Some("https://gw.example/v1"),
            "the endpoint is back at the one the stored key belongs to"
        );
        assert_eq!(
            key.as_deref(),
            Some("sk-original"),
            "the stored key never moved"
        );
        let (open, saving) = harness.page.update(&mut *harness.visual, |page, _| {
            (page.configure_open, page.saving)
        });
        assert!(open, "the dialog stays for a retry");
        assert!(!saving, "the failed save is no longer in flight");
    }

    /// While a save is in flight the pair is mid-write in the engine — the
    /// endpoint lands before its key — so Test starts no probe, and no
    /// second write starts over the save. The save keeps a task slot of its
    /// own: a listing spawned into the page's shared slot in that window
    /// does not cancel its completion and leave the page saving forever.
    /// Once the reply lands, Test answers again.
    #[gpui::test]
    fn test_waits_for_a_save_in_flight(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{
            ProvidersHarness, add_custom_row, providers_harness,
        };

        let mut harness: ProvidersHarness<'_> = providers_harness(cx);
        harness
            .engine
            .keys
            .lock()
            .unwrap()
            .insert("gw".to_string(), "sk-original".to_string());
        add_custom_row(
            &harness.engine,
            "gw",
            "Company Gateway",
            "https://gw.example/v1",
            true,
        );
        harness
            .page
            .update(&mut *harness.visual, |page, cx| page.load(cx));
        harness.pump();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("gw".into(), cx)
        });
        let page = harness.page.clone();
        harness.settle(|visual| !key_field(visual, &page, "gw").is_empty());
        type_key(harness.visual, &page, "gw", "sk-typed");

        // Save, then act before the runtime turns: the save is in flight.
        let (saving, probed) = harness.page.update(&mut *harness.visual, |page, cx| {
            page.save_configure("gw".into(), "gw".into(), cx);
            let saving = page.saving;
            page.probe("gw".into(), cx);
            // A probe marks itself as it starts; none may start here.
            let probed = page.probes.contains_key("gw");
            page.save_configure("gw".into(), "gw".into(), cx);
            // Remove key: neither the confirm modal nor a direct removal may
            // start while a save is already in flight.
            page.request_remove_key("gw".into(), "Company Gateway".into(), cx);
            let confirm_opened = page.confirm_variant.is_some();
            assert!(!confirm_opened, "Remove key during a save opens no confirm");
            page.remove_key("gw".into(), cx);
            // A listing for the dialog's Hidden menu: it spawns into the
            // page's shared task slot.
            page.load_hidden("gw", true, cx);
            (saving, probed)
        });
        assert!(saving, "premise: the save is in flight");
        assert!(!probed, "Test during a save starts no probe");

        harness.pump();
        let saves = harness.engine.custom_saves.lock().unwrap().clone();
        assert_eq!(saves.len(), 1, "one write for the pair: {saves:?}");
        assert_eq!(saves[0]["key"], "sk-typed");
        assert!(
            harness.engine.removed_keys.lock().unwrap().is_empty(),
            "no second write started over the save"
        );
        let (open, saving) = harness.page.update(&mut *harness.visual, |page, _| {
            (page.configure_open, page.saving)
        });
        assert!(!open, "the save closed the dialog");
        assert!(!saving, "its completion landed");

        // The pair is at rest again: Test reads it back.
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("gw".into(), cx)
        });
        harness.pump();
        harness
            .page
            .update(&mut *harness.visual, |page, cx| page.probe("gw".into(), cx));
        harness.pump();
        assert_eq!(harness.engine.probes.lock().unwrap().len(), 1);
    }

    /// Cancel discards what was typed: the field empties with the dialog,
    /// and a reopen reads the store again. The draft used to stay behind,
    /// masked — passing for the stored key — and ride the next save of the
    /// endpoint alone.
    #[gpui::test]
    fn cancel_discards_the_key_draft(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{
            ProvidersHarness, add_custom_row, providers_harness,
        };

        let mut harness: ProvidersHarness<'_> = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness
            .engine
            .keys
            .lock()
            .unwrap()
            .insert("gw".to_string(), "sk-original".to_string());
        add_custom_row(
            &harness.engine,
            "gw",
            "Company Gateway",
            "https://gw.example/v1",
            true,
        );
        harness
            .page
            .update(&mut *harness.visual, |page, cx| page.load(cx));
        harness.pump();
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("gw".into(), cx)
        });
        let page = harness.page.clone();
        harness.settle(|visual| !key_field(visual, &page, "gw").is_empty());
        assert_eq!(
            key_field(harness.visual, &page, "gw"),
            "sk-original",
            "premise: the reveal filled the stored key"
        );

        type_key(harness.visual, &page, "gw", "sk-abandoned");
        harness.click("configure-cancel");
        assert!(
            key_field(harness.visual, &page, "gw").is_empty(),
            "the cancelled draft left the field with the dialog"
        );

        // Reopened, the field reads the store again — and a save of the
        // endpoint alone carries what is stored, never what was cancelled.
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.focus_provider("gw".into(), cx)
        });
        harness.settle(|visual| !key_field(visual, &page, "gw").is_empty());
        assert_eq!(
            key_field(harness.visual, &page, "gw"),
            "sk-original",
            "a reopen reads the store, not what was cancelled"
        );
        harness.click("edit-base-url");
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.configure_base_url
                .as_ref()
                .expect("the pencil opened the editor")
                .update(cx, |input, cx| {
                    input.set_text("https://gw.example/v2".to_string(), cx)
                });
        });
        harness.click("configure-save");
        harness.pump();
        let saves = harness.engine.custom_saves.lock().unwrap().clone();
        assert_eq!(saves.len(), 1, "the endpoint saved: {saves:?}");
        assert_eq!(saves[0]["baseUrl"], "https://gw.example/v2");
        assert_eq!(
            saves[0]["key"], "sk-original",
            "the save carried the stored key"
        );
    }

    /// The key row's Remove key, on a builtin through a real engine: a
    /// variant without a stored key offers none; clicking the trash button
    /// opens a confirm modal without shifting the row, Cancel / Escape / mask
    /// click dismiss only the confirm modal, and confirming drops the key —
    /// leaving the variant unconfigured from then on (the field empties, an
    /// earlier Test's verdict goes with the key, the row files it under Not
    /// configured, and the action goes too).
    #[gpui::test]
    fn removing_a_key_leaves_the_variant_unconfigured(cx: &mut gpui::TestAppContext) {
        use crate::settings::providers::test_support::{EngineHarness, engine_harness};

        let runtime = page_runtime();
        let (_fixture, engine) = runtime.block_on(engine_with_gateway(None));
        let builtin = runtime.block_on(builtin_variant(&engine));
        let mut harness: EngineHarness<'_> = engine_harness(cx, runtime, engine.clone());
        let page = harness.page.clone();
        open_configure(&mut harness, &builtin);
        assert!(
            harness.visual.debug_bounds("remove-provider-key").is_none(),
            "a variant without a stored key offers no removal"
        );

        type_key(harness.visual, &page, &builtin, "sk-builtin");
        harness.click("configure-save");
        harness.settle(|visual| page.update(visual, |page, _| !page.configure_open));
        let (key, _) = harness.runtime.block_on(stored_provider(&engine, &builtin));
        assert_eq!(
            key.as_deref(),
            Some("sk-builtin"),
            "premise: the key is stored"
        );

        // Reopened, the row is configured and offers the removal — with an
        // earlier Test's verdict under it, standing until the key goes.
        open_configure(&mut harness, &builtin);
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.probes.insert(
                builtin.clone(),
                ProbeState::Done(ProbeOutcome {
                    ok: true,
                    status: "ok".into(),
                    latency_ms: Some(5),
                    model_ids: Vec::new(),
                    dialect: None,
                    error: None,
                }),
            );
            cx.notify();
        });
        harness.pump();
        let remove_bounds = harness
            .visual
            .debug_bounds("remove-provider-key")
            .expect("a variant with a stored key offers its removal");

        // Clicking Remove key opens the confirmation dialog without shifting
        // the button or touching the stored key / probe verdict.
        harness.click("remove-provider-key");
        assert!(
            harness.visual.debug_bounds("remove-key-confirm").is_some(),
            "clicking Remove key opens the confirmation dialog"
        );
        assert_eq!(
            harness.visual.debug_bounds("remove-provider-key"),
            Some(remove_bounds),
            "opening the confirm dialog never shifts the row"
        );
        let (key, _) = harness.runtime.block_on(stored_provider(&engine, &builtin));
        assert_eq!(
            key.as_deref(),
            Some("sk-builtin"),
            "opening the confirm dialog drops nothing"
        );

        // Escape dismisses only the confirmation dialog, not Configure.
        harness.visual.simulate_keystrokes("escape");
        harness.pump();
        let (open, confirming, verdict_stands) =
            harness.page.update(&mut *harness.visual, |page, _| {
                (
                    page.configure_open,
                    page.confirm_variant.is_some(),
                    page.probes.contains_key(&builtin),
                )
            });
        assert!(open, "Escape dismissed only the confirm dialog");
        assert!(!confirming, "Escape closed the confirm dialog");
        assert!(verdict_stands, "cancelling retires no verdict");

        // Clicking Cancel leaves the key and Configure dialog open too.
        harness.click("remove-provider-key");
        harness.click("remove-key-cancel");
        let (open, confirming) = harness.page.update(&mut *harness.visual, |page, _| {
            (page.configure_open, page.confirm_variant.is_some())
        });
        assert!(open, "Cancel keeps Configure open");
        assert!(!confirming, "Cancel closed the confirm dialog");

        // Clicking the scrim outside the confirm card dismisses only the
        // confirm dialog and leaves Configure open.
        harness.click("remove-provider-key");
        harness.visual.simulate_mouse_down(
            gpui::point(px(5.0), px(5.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        harness.pump();
        let (open, confirming) = harness.page.update(&mut *harness.visual, |page, _| {
            (page.configure_open, page.confirm_variant.is_some())
        });
        assert!(open, "a mask click dismissed only the confirm dialog");
        assert!(!confirming, "the mask click closed the confirm dialog");

        // Confirming removes the stored key and leaves the variant unconfigured.
        harness.click("remove-provider-key");
        harness.click("remove-key-confirm");
        harness.settle(|visual| key_field(visual, &page, &builtin).is_empty());
        assert!(
            key_field(harness.visual, &page, &builtin).is_empty(),
            "the field empties: nothing is stored to show"
        );
        let verdict = harness.page.update(&mut *harness.visual, |page, _| {
            page.probes.contains_key(&builtin)
        });
        assert!(!verdict, "the verdict about the key went with it");
        let (key, _) = harness.runtime.block_on(stored_provider(&engine, &builtin));
        assert_eq!(key, None, "the stored key is gone");
        let served = harness
            .runtime
            .block_on(listed_variant(&engine, &builtin))
            .expect("the variant is still listed");
        assert_eq!(
            served["configured"],
            serde_json::json!(false),
            "the row files it under Not configured: {served}"
        );
        harness.pump();
        assert!(
            harness.visual.debug_bounds("remove-provider-key").is_none(),
            "the action went with the key"
        );
    }

    /// The header's Reset button opens a confirmation modal instead of
    /// morphing inline: Cancel and Escape dismiss only the confirm dialog,
    /// and Confirm resets the provider's live catalog entries while keeping
    /// its stored API key.
    #[gpui::test]
    fn resetting_a_provider_confirms_first(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("configure-provider-0");
        let engine = harness.engine.clone();
        let has_custom = || {
            engine
                .catalog
                .lock()
                .unwrap()
                .iter()
                .any(|row| row["id"] == "acme/acme-custom")
        };
        assert!(has_custom(), "premise: custom model is present");

        harness.click("reset-provider-0");
        assert!(
            harness
                .visual
                .debug_bounds("reset-provider-confirm")
                .is_some(),
            "clicking Reset opens the confirmation dialog"
        );
        assert!(has_custom(), "opening the dialog resets nothing yet");

        harness.click("reset-provider-cancel");
        assert!(has_custom(), "Cancel keeps the custom model");
        assert!(
            harness
                .page
                .update(&mut *harness.visual, |page, _| page.configure_open),
            "Cancel keeps Configure open"
        );

        harness.click("reset-provider-0");
        harness.visual.simulate_keystrokes("escape");
        harness.pump();
        assert!(
            harness
                .visual
                .debug_bounds("reset-provider-confirm")
                .is_none(),
            "Escape dismisses the reset confirm dialog"
        );
        assert!(
            harness
                .page
                .update(&mut *harness.visual, |page, _| page.configure_open),
            "the first Escape keeps Configure open"
        );
        assert!(has_custom(), "Escape resets nothing");

        // Focus returns to Configure so a second Escape closes it; reopen and confirm.
        harness.visual.simulate_keystrokes("escape");
        harness.pump();
        assert!(
            !harness
                .page
                .update(&mut *harness.visual, |page, _| page.configure_open),
            "the second Escape closes Configure"
        );
        harness.click("configure-provider-0");

        harness.click("reset-provider-0");
        harness.click("reset-provider-confirm");
        harness.pump();
        assert!(!has_custom(), "Confirm drops the provider's custom entries");
    }
}
