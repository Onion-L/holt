//! Provider panel rows: the detail pane, key input, model table, hidden
//! models, variant switching, and the per-provider/global resets.

use super::*;

/// One hidden-model row as `ListHiddenModels` reports it — the same summary
/// fields a picker row carries, so the Not-in-picker section reads the
/// table's columns too.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct HiddenModel {
    id: String,
    label: Option<String>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    cost: Option<ModelCostSummary>,
    #[serde(default)]
    image_capability: ImageCapability,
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

/// The Configure dialog's content (the mockup's grouped form): a header
/// over a hairline card of label/value rows — Name, API key, API dialect,
/// Models — with the Models table and the Advanced block (Base URL)
/// behind disclosures, and the Delete/Cancel/Save footer.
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
    let in_picker = models.ready().map(|rows| rows.len()).unwrap_or(0);
    let not_in_picker = hidden.ready().map(|rows| rows.len()).unwrap_or(0);
    let endpoint = variant.and_then(|variant| variant.base_url.clone());
    let dialect = variant.and_then(|variant| variant.api.clone());
    let custom = provider.custom;

    let probe_id = variant_id.clone();
    let save_variant = variant_id.clone();
    let save_org = org_id.clone();
    let header = div()
        .w_full()
        .px(px(24.0))
        .pt(px(24.0))
        .pb(px(16.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(crate::typography::ui_rems(17.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(SharedString::from(provider.name.clone())),
        )
        .child(popover::dialog_body(
            theme,
            t!("settings_providers_usage.providers.configure_subtitle"),
        ))
        .children(variant_selector(provider, &variant_id, theme, cx));

    // The grouped form card: label left, the value (or its control) right.
    let form_row = |label: AnyElement, value: AnyElement, first: bool, theme: &Theme| {
        div()
            .w_full()
            .min_h(px(56.0))
            .px(px(16.0))
            .py(px(10.0))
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
                    .w(px(280.0))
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
                    .hover(|el| el.bg(crate::theme::ink(0.06)))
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
            .child(SharedString::from(dialect.unwrap_or_else(|| "—".into())))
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

    let models_value = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(
            div()
                .text_size(crate::typography::ui_rems(13.0))
                .text_color(theme.text)
                .child(SharedString::from(
                    t!(
                        "settings_providers_usage.providers.models_selected",
                        count = in_picker,
                        total = in_picker + not_in_picker
                    )
                    .into_owned(),
                )),
        )
        .child(
            crate::icons::icon(if page.configure_models_open {
                crate::icons::ALT_ARROW_UP
            } else {
                crate::icons::ALT_ARROW_DOWN
            })
            .size(px(12.0))
            .text_color(theme.text_faint),
        )
        .into_any_element();
    let models_row = div()
        .id(("configure-models-toggle", index))
        .debug_selector(|| "configure-models-toggle".into())
        .cursor_pointer()
        .child(form_row(
            widgets::field_label(theme, t!("settings_providers_usage.providers.models_label"))
                .into_any_element(),
            models_value,
            false,
            theme,
        ))
        .on_click(cx.listener(move |page, _, _, cx| {
            page.configure_models_open = !page.configure_models_open;
            cx.notify();
        }));

    let form_card = div()
        .mx(px(24.0))
        .flex()
        .flex_col()
        .rounded(px(Theme::PANEL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(crate::theme::ink(0.02))
        .overflow_hidden()
        .child(name_row)
        .child(key_row)
        .child(dialect_row)
        .child(models_row);

    // Models disclosure: the same table the old pane carried, in place.
    let fetch_id = variant_id.clone();
    let add_record_id = variant_id.clone();
    let models_block = page.configure_models_open.then(|| {
        div()
            .mx(px(24.0))
            .mt(px(12.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            // The disclosure carries the list's two actions: fetch from the
            // vendor and hand-write a record.
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .mr(px(-10.0))
                    .child(
                        widgets::ghost_action(theme)
                            .id(("fetch-vendor", index))
                            .debug_selector(|| "fetch-vendor".into())
                            .py(px(2.0))
                            .hover(|style| style.bg(crate::theme::ink(0.04)))
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_fetch(fetch_id.clone(), cx)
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
                            .py(px(2.0))
                            .hover(|style| style.bg(crate::theme::ink(0.04)))
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_record_form(add_record_id.clone(), None, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::PLUS)
                                    .size(px(12.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(t!("settings_providers_usage.providers.add_model")),
                    ),
            )
            .child(model_table(
                cx.entity(),
                index,
                &variant_id,
                models,
                theme,
                cx,
            ))
            .children(hidden_section(
                cx.entity(),
                index,
                &variant_id,
                hidden,
                theme,
            ))
    });

    // Advanced: Base URL — editable on a custom definition, read-only
    // otherwise. The timeout the mockup names is not served by the engine,
    // so the row names what exists.
    let advanced_value = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(
            div()
                .text_size(crate::typography::ui_rems(13.0))
                .text_color(theme.text_muted)
                .child(SharedString::from(
                    endpoint.clone().unwrap_or_else(|| "—".into()),
                )),
        )
        .child(
            crate::icons::icon(if page.configure_advanced_open {
                crate::icons::ALT_ARROW_UP
            } else {
                crate::icons::ALT_ARROW_DOWN
            })
            .size(px(12.0))
            .text_color(theme.text_faint),
        )
        .into_any_element();
    let advanced_row = div()
        .id(("configure-advanced-toggle", index))
        .debug_selector(|| "configure-advanced-toggle".into())
        .mx(px(24.0))
        .min_h(px(52.0))
        .py(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(16.0))
        .cursor_pointer()
        .child(widgets::field_label(
            theme,
            t!("settings_providers_usage.providers.advanced_label"),
        ))
        .child(div().flex_1())
        .child(advanced_value)
        .on_click(cx.listener(move |page, _, _, cx| {
            page.configure_advanced_open = !page.configure_advanced_open;
            cx.notify();
        }));
    let remove_key_id = variant_id.clone();
    let reset_provider = variant_id.clone();
    let armed = page.armed_reset.as_deref() == Some(variant_id.as_str());
    let logo_provider = provider.clone();
    let (danger, danger_muted) = (theme.danger, theme.danger_muted);
    let advanced_block = page.configure_advanced_open.then(|| {
        div()
            .mx(px(24.0))
            .mt(px(4.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            // A custom definition's endpoint is editable; a builtin row's is
            // the catalog's word.
            .children(
                custom
                    .then(|| {
                        page.configure_base_url
                            .clone()
                            .map(|input| bordered_input(theme, input).w_full().into_any_element())
                    })
                    .flatten(),
            )
            // Maintenance: the custom mark's logo editor, the stored key's
            // removal, and the two-step reset to the catalog.
            .children(custom.then(|| {
                div()
                    .ml(px(-10.0))
                    .child(
                        widgets::ghost_action(theme)
                            .id(("provider-logo", index))
                            .debug_selector(|| "provider-logo".into())
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_logo_dialog(&logo_provider.clone(), cx)
                            }))
                            .child(t!("settings_providers_usage.providers.logo_label")),
                    )
                    .into_any_element()
            }))
            .child(
                div().ml(px(-10.0)).child(
                    widgets::ghost_action(theme)
                        .id(("remove-provider", index))
                        .hover(move |style| style.bg(danger.opacity(0.10)).text_color(danger_muted))
                        .on_click(
                            cx.listener(move |page, _, _, cx| {
                                page.remove(remove_key_id.clone(), cx)
                            }),
                        )
                        .child(t!("settings_providers_usage.providers.remove_key")),
                ),
            )
            .child(reset_catalog_link(index, &reset_provider, armed, theme, cx))
            .into_any_element()
    });

    // The footer: Delete rides left for a user-added provider; Cancel and
    // Save close out the right.
    let remove_id = org_id.clone();
    let remove_name = provider.name.clone();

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
                        .child(t!("settings_providers_usage.providers.remove")),
                )
                .into_any_element()
        }))
        .child(div().flex_1())
        .child(
            popover::btn_ghost(
                theme,
                &t!("settings_providers_usage.providers.cancel"),
                "configure-cancel",
            )
            .id("configure-cancel")
            .debug_selector(|| "configure-cancel".into())
            .h(px(38.0))
            .px(px(16.0))
            .py(px(0.0))
            .flex()
            .items_center()
            .on_click(cx.listener(|page, _, _, cx| page.close_configure(cx))),
        )
        .child(
            popover::btn_primary(theme, &t!("settings_providers_usage.providers.save"))
                .id(("configure-save", index))
                .debug_selector(|| "configure-save".into())
                .h(px(38.0))
                .px(px(16.0))
                .py(px(0.0))
                .flex()
                .items_center()
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.save_configure(save_variant.clone(), save_org.clone(), cx)
                })),
        );

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(header)
        .child(form_card)
        .children(models_block)
        .child(advanced_row)
        .children(advanced_block)
        .children(
            probe_status_line(index, probe, theme)
                .map(|line| div().px(px(24.0)).pt(px(8.0)).child(line)),
        )
        .child(footer)
        .into_any_element()
}

/// A token budget as the table shows it: `1.0M`, `128K`, `8K` — one decimal
/// only in the millions, whole thousands otherwise. None renders a dash.
fn budget_text(value: Option<u64>) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{}K", value / 1_000)
    } else {
        value.to_string()
    }
}

/// A model row's INPUT column: the modalities the engine reports.
fn input_text(image_capability: ImageCapability) -> String {
    match image_capability {
        ImageCapability::Supported => "text · img".into(),
        ImageCapability::Unsupported => "text".into(),
        ImageCapability::Unknown => "—".into(),
    }
}

/// The model table: a column header row over the picker rows, each with its
/// PICKER toggle and — for user-owned rows — the hover edit/delete pair.
pub(super) fn model_table(
    page_entity: gpui::Entity<ProvidersPage>,
    index: usize,
    provider_id: &str,
    models: Loadable<Vec<Model>>,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    match models {
        Loadable::Idle | Loadable::Loading => popover::skeleton_rows(
            "provider-model-skeleton",
            theme,
            4,
            page_entity.entity_id(),
            cx,
        ),
        Loadable::Error(error) => widgets::error_strip(theme, error).into_any_element(),
        Loadable::Ready(models) if models.is_empty() => div()
            .py(px(8.0))
            .text_size(crate::typography::ui_rems(12.0))
            .text_color(theme.text_muted)
            .child(t!("settings_providers_usage.providers.no_models"))
            .into_any_element(),
        Loadable::Ready(models) => {
            let count = models.len();
            let height = (count as f32 * 40.0).min(200.0);
            let provider_prefix = format!("{provider_id}/");
            let provider_for_edit = provider_id.to_string();
            let models = Arc::new(models);
            let row_models = Arc::clone(&models);
            let row_theme = theme.clone();
            let list = gpui::uniform_list(
                ("provider-model-list", index),
                count,
                move |range, _window, cx| {
                    page_entity.update(cx, |_page, cx| {
                        range
                            .filter_map(|row| row_models.get(row))
                            .map(|model| {
                                let raw_id =
                                    model.id.strip_prefix(&provider_prefix).unwrap_or(&model.id);
                                let group = SharedString::from(format!(
                                    "provider-model-row-{index}-{raw_id}"
                                ));
                                let toggle_provider = provider_for_edit.clone();
                                let toggle_model = model.id.clone();
                                let mut list_row = div()
                                    .group(group.clone())
                                    .w_full()
                                    .h(px(40.0))
                                    .px(px(4.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .hover(|style| style.bg(crate::theme::ink(0.03)))
                                    // The name and its mono id share the
                                    // model column; both truncate.
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_baseline()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .max_w(px(320.0))
                                                    .truncate()
                                                    .text_size(crate::typography::ui_rems(12.5))
                                                    .text_color(row_theme.text)
                                                    .child(SharedString::from(model.label.clone())),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_family(row_theme.font_mono.clone())
                                                    .text_size(crate::typography::ui_rems(11.0))
                                                    .text_color(row_theme.text_muted)
                                                    .child(SharedString::from(raw_id.to_string())),
                                            ),
                                    )
                                    .child(number_cell(
                                        budget_text(model.context_window),
                                        px(64.0),
                                        &row_theme,
                                    ))
                                    .child(number_cell(
                                        budget_text(model.max_output_tokens),
                                        px(64.0),
                                        &row_theme,
                                    ))
                                    .child(number_cell(
                                        model
                                            .cost
                                            .map(|cost| price_text(cost.input))
                                            .unwrap_or_else(|| "—".into()),
                                        px(56.0),
                                        &row_theme,
                                    ))
                                    .child(number_cell(
                                        model
                                            .cost
                                            .map(|cost| price_text(cost.output))
                                            .unwrap_or_else(|| "—".into()),
                                        px(56.0),
                                        &row_theme,
                                    ))
                                    .child(number_cell(
                                        input_text(model.image_capability),
                                        px(72.0),
                                        &row_theme,
                                    ));
                                // Only user-added rows are editable and
                                // deletable — the hover pair rides before the
                                // toggle.
                                if model.custom {
                                    let idle_icon = row_theme.text_muted;
                                    let hover_icon = row_theme.text;
                                    let edit_provider = provider_for_edit.clone();
                                    let edit_model = model.id.clone();
                                    list_row = list_row.child(
                                        widgets::ghost_action(&row_theme)
                                            .id((
                                                gpui::ElementId::from(("edit-model", index)),
                                                raw_id.to_string(),
                                            ))
                                            .flex_none()
                                            .px(px(6.0))
                                            .py(px(4.0))
                                            .opacity(0.0)
                                            .group_hover(group.clone(), |s| s.opacity(1.0))
                                            .on_click(cx.listener(move |page, _, _, cx| {
                                                page.edit_model(
                                                    edit_provider.clone(),
                                                    edit_model.clone(),
                                                    cx,
                                                )
                                            }))
                                            .child(
                                                crate::icons::icon(crate::icons::PEN)
                                                    .size(px(12.0))
                                                    .text_color(idle_icon)
                                                    .hover(move |style| {
                                                        style.text_color(hover_icon)
                                                    }),
                                            ),
                                    );
                                    let provider = provider_for_edit.clone();
                                    let model_id = model.id.clone();
                                    list_row = list_row.child(
                                        widgets::ghost_action(&row_theme)
                                            .id((
                                                gpui::ElementId::from(("remove-model", index)),
                                                raw_id.to_string(),
                                            ))
                                            .flex_none()
                                            .px(px(6.0))
                                            .py(px(4.0))
                                            .opacity(0.0)
                                            .group_hover(group.clone(), |s| s.opacity(1.0))
                                            .on_click(cx.listener(move |page, _, _, cx| {
                                                page.remove_model(
                                                    provider.clone(),
                                                    model_id.clone(),
                                                    cx,
                                                )
                                            }))
                                            // Svg reads only its own text color,
                                            // so the tint and hover live on the
                                            // icon — no background wash.
                                            .child(
                                                crate::icons::icon(crate::icons::CLOSE)
                                                    .size(px(12.0))
                                                    .text_color(idle_icon)
                                                    .hover(move |style| {
                                                        style.text_color(hover_icon)
                                                    }),
                                            ),
                                    );
                                } else {
                                    // Keep the hover affordance column from
                                    // collapsing the toggle's position: the
                                    // builtin rows carry nothing there.
                                    list_row = list_row.child(div().flex_none().w(px(30.0)));
                                }
                                list_row = list_row.child(
                                    div()
                                        .id((
                                            gpui::ElementId::from(("picker-toggle", index)),
                                            raw_id.to_string(),
                                        ))
                                        .flex_none()
                                        .px(px(4.0))
                                        .py(px(4.0))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |page, _, _, cx| {
                                            page.hide_model(
                                                toggle_provider.clone(),
                                                toggle_model.clone(),
                                                cx,
                                            )
                                        }))
                                        .child(widgets::toggle_switch(&row_theme, true)),
                                );
                                list_row.into_any_element()
                            })
                            .collect()
                    })
                },
            )
            .h(px(height))
            .w_full()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .into_any_element();
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(table_header(theme, false))
                .child(div().w_full().mx(px(-4.0)).child(list))
                .into_any_element()
        }
    }
}

/// One right-aligned table cell.
fn number_cell(text: String, width: gpui::Pixels, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .w(width)
        .text_right()
        .truncate()
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text_muted)
        .child(SharedString::from(text))
        .into_any_element()
}

/// The table's uppercase column header. The Not-in-picker section reuses it
/// with its own muted tone.
fn table_header(theme: &Theme, muted: bool) -> AnyElement {
    let tone = if muted {
        theme.text_muted.opacity(0.7)
    } else {
        theme.text_faint
    };
    let cell = |label: Cow<'static, str>, width: gpui::Pixels| {
        div()
            .flex_none()
            .w(width)
            .text_right()
            .text_size(crate::typography::ui_rems(10.5))
            .text_color(tone)
            .child(SharedString::from(label.into_owned().to_uppercase()))
    };
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(4.0))
        .pb(px(6.0))
        .border_b_1()
        .border_color(theme.border.opacity(0.6))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(crate::typography::ui_rems(10.5))
                .text_color(tone)
                .child(SharedString::from(
                    t!("settings_providers_usage.providers.col_model")
                        .into_owned()
                        .to_uppercase(),
                )),
        )
        .child(cell(
            t!("settings_providers_usage.providers.col_context"),
            px(64.0),
        ))
        .child(cell(
            t!("settings_providers_usage.providers.col_max_out"),
            px(64.0),
        ))
        .child(cell(
            t!("settings_providers_usage.providers.col_cost_in"),
            px(56.0),
        ))
        .child(cell(
            t!("settings_providers_usage.providers.col_cost_out"),
            px(56.0),
        ))
        .child(cell(
            t!("settings_providers_usage.providers.col_input"),
            px(72.0),
        ))
        .child(
            div()
                .flex_none()
                .w(px(56.0))
                .text_right()
                .text_size(crate::typography::ui_rems(10.5))
                .text_color(tone)
                .child(SharedString::from(
                    t!("settings_providers_usage.providers.col_picker")
                        .into_owned()
                        .to_uppercase(),
                )),
        )
        .into_any_element()
}

/// A pending custom-provider removal, awaiting its confirm dialog.
pub(super) struct RemoveConfirm {
    pub(super) provider: String,
    pub(super) org: String,
    pub(super) name: String,
}

/// The pane's bottom-left reset: the two-step "Reset to catalog". The
/// definition removal for custom providers lives in the header instead.
pub(super) fn reset_catalog_link(
    index: usize,
    provider_id: &str,
    armed: bool,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let danger = theme.danger;
    let danger_muted = theme.danger_muted;
    let reset_provider = provider_id.to_string();
    div()
        .pt(px(12.0))
        .border_t_1()
        .border_color(theme.border)
        .child(
            div().ml(px(-10.0)).flex().items_center().child(
                widgets::ghost_action(theme)
                    .id(("reset-provider", index))
                    .hover(move |style| style.bg(danger.opacity(0.10)).text_color(danger_muted))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.arm_or_reset(reset_provider.clone(), cx)
                    }))
                    .child(if armed {
                        t!("settings_providers_usage.providers.reset_confirm")
                    } else {
                        t!("settings_providers_usage.providers.reset_to_catalog")
                    }),
            ),
        )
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

/// The hidden block: a collapsible header (chevron + count, collapsed by
/// default) over one greyed row per hidden model with an unhide action.
/// `None` when the provider hides nothing.
/// The Not-in-picker section: the same table's columns over the provider's
/// hidden rows, greyed, each toggle reading off — clicking one unhides the
/// row. Always visible when the provider carries hidden rows.
pub(super) fn hidden_section(
    page_entity: gpui::Entity<ProvidersPage>,
    index: usize,
    provider_id: &str,
    hidden: Loadable<Vec<HiddenModel>>,
    theme: &Theme,
) -> Option<AnyElement> {
    let rows = hidden.ready()?;
    if rows.is_empty() {
        return None;
    }
    let count = rows.len();
    let height = (count as f32 * 40.0).min(120.0);
    let provider_prefix = format!("{provider_id}/");
    let provider = provider_id.to_string();
    let rows = Arc::new(rows.clone());
    let row_theme = theme.clone();
    let list = gpui::uniform_list(
        ("provider-hidden-list", index),
        count,
        move |range, _window, cx| {
            page_entity.update(cx, |_page, cx| {
                range
                    .filter_map(|row| rows.get(row))
                    .map(|model| {
                        let raw_id = model.id.strip_prefix(&provider_prefix).unwrap_or(&model.id);
                        let unhide_provider = provider.clone();
                        let unhide_id = model.id.clone();
                        div()
                            .w_full()
                            .h(px(40.0))
                            .px(px(4.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .opacity(0.55)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .max_w(px(320.0))
                                            .truncate()
                                            .text_size(crate::typography::ui_rems(12.5))
                                            .text_color(row_theme.text_muted)
                                            .child(SharedString::from(
                                                model
                                                    .label
                                                    .clone()
                                                    .unwrap_or_else(|| raw_id.to_string()),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(row_theme.font_mono.clone())
                                            .text_size(crate::typography::ui_rems(11.0))
                                            .text_color(row_theme.text_muted.opacity(0.7))
                                            .child(SharedString::from(raw_id.to_string())),
                                    ),
                            )
                            .child(number_cell(
                                budget_text(model.context_window),
                                px(64.0),
                                &row_theme,
                            ))
                            .child(number_cell(
                                budget_text(model.max_output_tokens),
                                px(64.0),
                                &row_theme,
                            ))
                            .child(number_cell(
                                model
                                    .cost
                                    .map(|cost| price_text(cost.input))
                                    .unwrap_or_else(|| "—".into()),
                                px(56.0),
                                &row_theme,
                            ))
                            .child(number_cell(
                                model
                                    .cost
                                    .map(|cost| price_text(cost.output))
                                    .unwrap_or_else(|| "—".into()),
                                px(56.0),
                                &row_theme,
                            ))
                            .child(number_cell(
                                input_text(model.image_capability),
                                px(72.0),
                                &row_theme,
                            ))
                            .child(div().flex_none().w(px(30.0)))
                            .child(
                                div()
                                    .id((
                                        gpui::ElementId::from(("unhide-model", index)),
                                        raw_id.to_string(),
                                    ))
                                    .flex_none()
                                    .px(px(4.0))
                                    .py(px(4.0))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |page, _, _, cx| {
                                        page.unhide_model(
                                            unhide_provider.clone(),
                                            unhide_id.clone(),
                                            cx,
                                        )
                                    }))
                                    .child(widgets::toggle_switch(&row_theme, false)),
                            )
                            .into_any_element()
                    })
                    .collect()
            })
        },
    )
    .h(px(height))
    .w_full()
    .occlude()
    .on_scroll(|_, _, cx| cx.stop_propagation());
    Some(
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pt(px(4.0))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(widgets::section_label(
                        theme,
                        t!("settings_providers_usage.providers.not_in_picker"),
                    ))
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_faint)
                            .child(SharedString::from(
                                t!(
                                    "settings_providers_usage.providers.stay_in_catalog",
                                    count = count
                                )
                                .into_owned(),
                            )),
                    ),
            )
            .child(table_header(theme, true))
            .child(div().w_full().mx(px(-4.0)).child(list))
            .into_any_element(),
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
        self.configure_models_open = true;
        self.configure_advanced_open = false;
        self.configure_api_menu = Popup::default();
        self.configure_base_url = None;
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
        if let Some(base_url) = variant.base_url.clone() {
            self.configure_base_url = Some(cx.new(|cx| {
                let mut input = ComposerInput::new(
                    t!("settings_providers_usage.providers.add_dialog.field_base_url"),
                    cx,
                );
                if !base_url.is_empty() {
                    input.set_text(base_url, cx);
                }
                input
            }));
        }
        cx.notify();
    }

    /// The Configure dialog closed: its transients (drafts, armed reset,
    /// record form) retire with it and the key re-masks.
    pub(super) fn close_configure(&mut self, cx: &mut Context<Self>) {
        self.configure_open = false;
        self.configure_models_open = true;
        self.configure_advanced_open = false;
        self.configure_api_menu = Popup::default();
        self.configure_base_url = None;
        self.conceal_keys(cx);
        self.close_panel_forms();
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
        let base_url = self
            .configure_base_url
            .as_ref()
            .map(|input| input.read(cx).text().trim().to_string());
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
                if let Some(Err(error)) = definition {
                    page.fail(error.to_string(), cx);
                }
                match key_result {
                    Ok(_) => {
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

    /// Retire the per-provider transients: the record form and any armed
    /// reset belong to the provider the pane was showing.
    pub(super) fn close_panel_forms(&mut self) {
        // A record still on its way must not reopen the form over a provider
        // the user has switched away from.
        self.record_form_epoch += 1;
        self.record_form = None;
        self.armed_reset = None;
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

    pub(super) fn remove(&mut self, provider: String, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::REMOVE_PROVIDER_KEY,
                    serde_json::json!({"providerId": provider}),
                )
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        page.conceal_keys(cx);
                        if let Some(input) = page.inputs.get(&provider) {
                            input.update(cx, |input, cx| input.set_text("", cx));
                        }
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
