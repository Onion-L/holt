//! Settings → Providers: the provider list and the Add Provider dialog.
//!
//! `panels` — provider rows: keys, model list, hidden models, resets
//! (ADR-three-layer-provider-catalog's catalog layers).
//! `record_form` — the manual model-record dialog (ADR-model-setup-applies-stored-proposals).
//! `add_dialog` — the Add Provider dialog and the manual definition
//! form.
//! `logo_dialog` — a custom provider's logo: upload a file or paste SVG.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Task, Window,
    div, prelude::*, px,
};
use holt_proto::{ImageCapability, Model, ModelCostSummary, Provider};
use holt_rpc::methods;
use serde::Deserialize;

use crate::{
    composer::ComposerInput,
    i18n::t,
    popover::{self, Loadable, Popup},
    settings::widgets,
    state::AppState,
    theme::Theme,
};

mod add_dialog;
mod logo_dialog;
mod panels;
mod record_form;

use add_dialog::*;
use logo_dialog::*;
use panels::*;
use record_form::*;

#[cfg(test)]
mod test_support;

/// Action failures surface to the shell, which renders them as a
/// window-top modal.
#[derive(Debug, Clone)]
pub enum ProvidersPageEvent {
    Error(SharedString),
}

/// One ProbeProvider reply, as the settings page consumes it. `status`
/// carries the verdict words the engine defined: `ok` (endpoint reachable,
/// listing in `model_ids` — no claim about the key), `key_rejected` (the
/// only verdict that says the stored key is wrong), `unverifiable`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProbeOutcome {
    ok: bool,
    status: String,
    latency_ms: Option<u64>,
    #[serde(default)]
    model_ids: Vec<String>,
    dialect: Option<String>,
    error: Option<String>,
}

/// Per-variant probe lifecycle: the Test button and the fetch dialog share
/// this slot — running while the call is out, the reply after.
#[derive(Debug, Clone)]
pub(super) enum ProbeState {
    Running,
    Done(ProbeOutcome),
}

/// One row of a vendor listing as the engine would file it
/// (ADR-fetched-models-adopt-the-catalogs-record): `PreviewFetchedModels`'s
/// reply. An id the catalog carries comes adopted; any other comes with the
/// numbers it starts from — a sibling's, or the plain defaults.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FetchedFacts {
    pub(super) id: String,
    /// The provider already offers this id, by the test `SaveFetchedModels`
    /// refuses on — whatever the panel's listing hides of it.
    #[serde(default)]
    pub(super) offered: bool,
    pub(super) name: String,
    /// The catalog's `provider/model` an adopted id takes.
    #[serde(default)]
    pub(super) source: Option<String>,
    /// The `provider/model` a new id starts from.
    #[serde(default)]
    pub(super) starts_from: Option<String>,
    /// The catalog names no levels for this model: the row's are its
    /// family's, and the user's to correct.
    #[serde(default)]
    pub(super) levels_estimated: bool,
    #[serde(default)]
    pub(super) estimated_from: Option<String>,
    #[serde(default = "default_true")]
    pub(super) can_turn_off: bool,
    pub(super) context_window: u64,
    pub(super) max_tokens: u64,
    #[serde(default)]
    pub(super) reasoning_levels: Vec<String>,
    #[serde(default)]
    pub(super) input: Vec<String>,
    pub(super) cost: FetchedCost,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FetchedCost {
    pub(super) input: f64,
    pub(super) output: f64,
}

fn default_true() -> bool {
    true
}

/// The thinking levels a row's chips offer, lowest first.
pub(super) const THINKING_LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// A row's numbers as the dialog reads them, whether it lets them be edited
/// or only shows them.
#[derive(Debug, Clone, Copy)]
pub(super) struct FetchNumbers {
    pub(super) context_window: u64,
    pub(super) max_tokens: u64,
    pub(super) input_cost: f64,
    pub(super) output_cost: f64,
}

/// One row of the fetch dialog.
pub(super) struct FetchRow {
    pub(super) id: String,
    /// The catalog's `provider/model` this id is adopted from; `None` for a
    /// new one.
    pub(super) source: Option<String>,
    /// A new id: the `provider/model` it starts from, when a sibling gave it
    /// its numbers.
    pub(super) starts_from: Option<String>,
    /// The provider already offers this id: shown, never selectable.
    pub(super) added: bool,
    /// The name as saved; blank leaves the default to the engine.
    pub(super) name: Entity<ComposerInput>,
    /// A new row's numbers, edited in place; `None` where they are only read.
    pub(super) inputs: Option<FetchInputs>,
    /// Read-only numbers, for an adopted or already-added row.
    pub(super) numbers: Option<FetchNumbers>,
    /// The levels the row offers, as saved.
    pub(super) levels: Vec<String>,
    /// The levels as the row opened, when they can be edited: saving sends
    /// them only once they differ.
    pub(super) opening_levels: Option<Vec<String>>,
    /// The levels are an estimate, so the chips are switches.
    pub(super) estimated: bool,
    pub(super) estimated_from: Option<String>,
    pub(super) can_turn_off: bool,
    /// Image input, for a new row; read from the facts otherwise.
    pub(super) image: bool,
}

/// A new row's editable numbers.
#[derive(Clone)]
pub(super) struct FetchInputs {
    pub(super) context_window: Entity<ComposerInput>,
    pub(super) max_tokens: Entity<ComposerInput>,
    pub(super) input_cost: Entity<ComposerInput>,
    pub(super) output_cost: Entity<ComposerInput>,
}

/// One set of numbers for every new row at once, offered when the listing
/// brings several: a long gateway listing starts uniform, and a row that
/// differs is corrected on its own.
pub(super) struct FetchBulk {
    pub(super) context_window: Entity<ComposerInput>,
    pub(super) max_tokens: Entity<ComposerInput>,
    pub(super) levels: Vec<String>,
    pub(super) image: bool,
}

/// The fetch dialog: a ProbeProvider listing as a table — one row per id,
/// its name over its id, its context window, max output, thinking levels,
/// and price, and where each comes from. An id the catalog carries keeps the
/// catalog's numbers; a new one opens with a sibling's or the plain defaults
/// and is edited in place; one the provider already offers is shown but not
/// offered again.
pub(super) struct FetchDialog {
    pub(super) provider: String,
    pub(super) rows: Vec<FetchRow>,
    pub(super) checked: HashSet<String>,
    pub(super) bulk: Option<FetchBulk>,
    pub(super) saving: bool,
    pub(super) error: Option<String>,
}

impl EventEmitter<ProvidersPageEvent> for ProvidersPage {}

pub struct ProvidersPage {
    state: Entity<AppState>,
    providers: Loadable<Vec<Provider>>,
    /// The provider the detail pane shows (the organization key). The pane
    /// is persistent — selecting loads that provider's key, models, and
    /// hidden list; there is no accordion to collapse anymore.
    selected: Option<String>,
    selected_variant: HashMap<String, String>,
    inputs: HashMap<String, Entity<ComposerInput>>,
    models: HashMap<String, Loadable<Vec<Model>>>,
    model_tasks: HashMap<String, Task<()>>,
    /// Per-variant reveal tasks: selection fires the reveal and the
    /// model-list fetch together, and both used to share the page task
    /// slot — the second spawn cancelled the first, so a stored key never
    /// filled its input on a first selection.
    key_tasks: HashMap<String, Task<()>>,
    /// Variants whose API-key input is currently unmasked; everything starts
    /// masked on every selection and re-masks when the selection switches or
    /// the page is left.
    revealed: HashSet<String>,
    /// The Add Provider dialog (the manual form) is open.
    add_dialog: bool,
    new_provider_inputs: HashMap<&'static str, Entity<ComposerInput>>,
    new_provider_error: Option<String>,
    /// The logo file picked in the Add Provider dialog, uploaded right
    /// after the definition saves.
    new_provider_logo: Option<std::path::PathBuf>,
    /// The Add Provider dialog's API-dialect dropdown.
    add_api_menu: Popup<()>,
    /// The mounted model-record form, targeting the expanded panel's active
    /// variant (ADR-model-setup-applies-stored-proposals's manual half of the write path).
    record_form: Option<RecordForm>,
    /// Bumped whenever the record form is (re)opened: a row's record still
    /// on its way from an earlier form must not replace what the user
    /// opened since.
    record_form_epoch: u64,
    /// ProbeProvider results per variant (the Test button's status line;
    /// the fetch dialog opens from a fresh probe's `ok`).
    probes: HashMap<String, ProbeState>,
    /// The fetch-from-vendor dialog, targeting the expanded panel's
    /// active variant.
    fetch_dialog: Option<FetchDialog>,
    /// The record form's dialect dropdown; page-level because the form is
    /// an Option the popup accessor can't borrow through.
    record_api_menu: Popup<()>,
    /// The engine's registered API dialects (the dropdown's options),
    /// loaded once per page.
    api_dialects: Loadable<Vec<String>>,
    /// Hidden rows per variant, loaded beside the model list; the detail
    /// pane shows them as its Not-in-picker section.
    hidden: HashMap<String, Loadable<Vec<HiddenModel>>>,
    /// Two-step per-provider reset confirmation: the first click arms, the
    /// second executes. The GLOBAL reset rides a confirm dialog instead
    /// (`confirm_reset_all`) — the armed-button copy never fit the row.
    armed_reset: Option<String>,
    /// The remove-custom-provider confirm dialog.
    confirm_remove: Option<RemoveConfirm>,
    /// The logo dialog of the selected custom provider.
    logo_dialog: Option<LogoDialog>,
    /// The global reset's confirm dialog is open.
    confirm_reset_all: bool,
    task: Option<Task<()>>,
    /// The `Fetch models` probe and its preview: a slot of its own, so a row's
    /// pencil (which spawns into `task`) does not cancel a listing already on
    /// its way.
    probe_task: Option<Task<()>>,
    /// A provider to open on once the list loads ("Open in Settings" on a
    /// written proposal card).
    focus: Option<String>,
}

fn configured_first(providers: &mut [Provider]) -> usize {
    providers.sort_by_key(|provider| !provider.configured);
    providers
        .iter()
        .take_while(|provider| provider.configured)
        .count()
}

fn provider_section(
    theme: &Theme,
    configured: bool,
    separated: bool,
    rows: Vec<AnyElement>,
) -> AnyElement {
    if rows.is_empty() {
        return div().into_any_element();
    }
    let count = rows.len();
    let (label, selector) = if configured {
        (
            t!("settings_providers_usage.providers.connected_label"),
            "providers-configured",
        )
    } else {
        (
            t!("settings_providers_usage.providers.available_label"),
            "providers-not-configured",
        )
    };
    div()
        .debug_selector(move || selector.into())
        .mt(px(if separated { 24.0 } else { 4.0 }))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(8.0))
                .child(widgets::section_label(theme, label))
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.text_faint)
                        .child(count.to_string()),
                )
                .child(div().flex_1().h(px(1.0)).bg(theme.border.opacity(0.6))),
        )
        .child(div().flex().flex_col().gap(px(2.0)).children(rows))
        .into_any_element()
}

/// One sidebar row: the status dot, the provider's name, and its picker
/// count (connected rows) or the plus affordance (available rows). The
/// whole row selects; the selected one reads raised.
fn provider_row(
    page: &ProvidersPage,
    index: usize,
    provider: &Provider,
    selected: bool,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let id = provider.id.to_string();
    let dot = if provider.configured {
        theme.success
    } else {
        theme.text_muted.opacity(0.4)
    };
    // The sidebar counts what the picker holds for the provider's active
    // variant; an available row shows the plus instead of a number.
    let count = if provider.configured {
        page.active_variant_id(&id)
            .and_then(|variant| page.models.get(&variant))
            .and_then(|models| models.ready())
            .map(|models| models.len().to_string())
    } else {
        None
    };
    widgets::flat_row()
        .id(("provider-row", index))
        .debug_selector(move || format!("provider-row-{index}"))
        .cursor_pointer()
        .w_full()
        .h(px(32.0))
        .px(px(10.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .gap(px(10.0))
        .when(selected, |row| row.bg(crate::theme::ink(0.05)))
        .hover(|style| style.bg(crate::theme::ink(0.04)))
        .on_click(cx.listener(move |page, _, _, cx| page.select(&id, cx)))
        .child(div().size(px(6.0)).flex_none().rounded_full().bg(dot))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(crate::typography::ui_rems(13.0))
                .text_color(theme.text)
                .child(SharedString::from(provider.name.clone())),
        )
        .children(count.map(|count| {
            div()
                .flex_none()
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_faint)
                .child(SharedString::from(count))
        }))
        .children((!provider.configured).then(|| {
            crate::icons::icon(crate::icons::PLUS)
                .size(px(12.0))
                .flex_none()
                .text_color(theme.text_muted)
        }))
        .into_any_element()
}

/// The sidebar's bottom row: re-read the provider catalog from the engine.
fn refresh_catalog_row(theme: &Theme, cx: &mut Context<ProvidersPage>) -> AnyElement {
    div()
        .mt(px(18.0))
        .child(
            widgets::ghost_action(theme)
                .id("refresh-provider-catalog")
                .debug_selector(|| "refresh-provider-catalog".into())
                .px(px(10.0))
                .hover(|style| style.bg(crate::theme::ink(0.04)))
                .on_click(cx.listener(|page, _, _, cx| {
                    crate::pickers::bump_provider_catalog(cx);
                    page.reload_models(cx);
                    page.load(cx);
                }))
                .child(
                    crate::icons::icon(crate::icons::REFRESH)
                        .size(px(12.0))
                        .text_color(theme.text_muted),
                )
                .child(t!("settings_providers_usage.providers.refresh_catalog")),
        )
        .into_any_element()
}

impl Render for ProvidersPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let mut providers = self.providers.ready().cloned().unwrap_or_default();
        let configured_count = configured_first(&mut providers);
        let body = match &self.providers {
            Loadable::Idle | Loadable::Loading => {
                popover::skeleton_rows("providers-skeleton", &theme, 6, cx.entity_id(), cx)
                    .into_any_element()
            }
            Loadable::Error(error) => {
                widgets::error_strip(&theme, error.clone()).into_any_element()
            }
            Loadable::Ready(_) => {
                let selected = self.selected.clone();
                let mut rows: Vec<AnyElement> = providers
                    .iter()
                    .enumerate()
                    .map(|(index, provider)| {
                        provider_row(
                            self,
                            index,
                            provider,
                            selected.as_deref() == Some(provider.id.as_str()),
                            &theme,
                            cx,
                        )
                    })
                    .collect();
                let unconfigured = rows.split_off(configured_count.min(rows.len()));
                let configured = rows;
                let separated = !configured.is_empty();
                let sidebar = div()
                    .w(px(220.0))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .child(provider_section(&theme, true, false, configured))
                    .child(provider_section(&theme, false, separated, unconfigured))
                    .child(refresh_catalog_row(&theme, cx));
                // The detail pane shows the selection; the ids follow the
                // grouped display order, so the index comes from the same
                // enumeration the sidebar used.
                let selected_index = providers
                    .iter()
                    .position(|provider| selected.as_deref() == Some(provider.id.as_str()));
                let detail = match selected_index {
                    Some(index) => provider_detail(self, index, &providers[index], &theme, cx),
                    None => div()
                        .flex_1()
                        .min_w_0()
                        .pt(px(48.0))
                        .text_size(crate::typography::ui_rems(13.0))
                        .text_color(theme.text_muted)
                        .child(t!(
                            "settings_providers_usage.providers.no_provider_selected"
                        ))
                        .into_any_element(),
                };
                div()
                    .mt(px(18.0))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(32.0))
                    .child(sidebar)
                    .child(detail)
                    .into_any_element()
            }
        };
        let page = div()
            .id("providers-page")
            .size_full()
            .overflow_y_scroll()
            .child(
                widgets::page_column()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(widgets::page_header(
                                &theme,
                                &t!("settings_providers_usage.providers.page_title"),
                                None,
                            ))
                            .child(div().flex_1())
                            .child(top_action_row(&theme, cx)),
                    )
                    .child(widgets::page_subtitle(
                        &theme,
                        t!("settings_providers_usage.providers.page_subtitle"),
                    ))
                    .child(body),
            );
        // The page hosts its own deferred-layer modals (the appearance
        // library's review dialog does the same).
        if self.confirm_reset_all {
            let card = reset_all_dialog(&theme, cx);
            return div()
                .child(page)
                .child(popover::modal(
                    "reset-all-providers-dialog",
                    window.viewport_size(),
                    card,
                ))
                .into_any_element();
        }
        if let Some(confirm) = self.confirm_remove.as_ref() {
            let card = remove_provider_dialog(confirm, &theme, cx);
            return div()
                .child(page)
                .child(popover::modal(
                    "remove-provider-dialog",
                    window.viewport_size(),
                    card,
                ))
                .into_any_element();
        }
        if let Some(dialog) = self.logo_dialog.as_ref() {
            let card = logo_dialog(dialog, &theme, cx);
            return div()
                .child(page)
                .child(popover::modal(
                    "provider-logo-dialog",
                    window.viewport_size(),
                    card,
                ))
                .into_any_element();
        }
        if self.add_dialog {
            let card = add_provider_dialog(self, &theme, cx);
            return div()
                .child(page)
                .child(popover::modal(
                    "add-provider-dialog",
                    window.viewport_size(),
                    card,
                ))
                .into_any_element();
        }
        if self.record_form.is_some() {
            let card = record_form_dialog(self, &theme, cx);
            return div()
                .child(page)
                .child(popover::modal(
                    "record-form-dialog",
                    window.viewport_size(),
                    card,
                ))
                .into_any_element();
        }
        if self.fetch_dialog.is_some() {
            let card = fetch_models_dialog(self, &theme, cx);
            return div()
                .child(page)
                .child(popover::modal(
                    "fetch-models-dialog",
                    window.viewport_size(),
                    card,
                ))
                .into_any_element();
        }
        page.into_any_element()
    }
}

/// The API-key field: the bordered input carrying the stored key, masked to
/// bullets, with the in-field eye toggle that flips the projection.
fn secret_field(
    theme: &Theme,
    input: Entity<ComposerInput>,
    revealed: bool,
    index: usize,
    variant_id: &str,
    cx: &mut Context<ProvidersPage>,
) -> gpui::Div {
    let hover_theme = theme.clone();
    let toggle_id = variant_id.to_string();
    div()
        .h(px(36.0))
        .pl(px(12.0))
        .pr(px(6.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(theme.input_glass_bg())
        // The input's root is `w_full`: without a shrinkable track it claims
        // the whole content box and pushes the flex-none eye past the border.
        .child(div().flex_1().min_w_0().child(input))
        .child(
            widgets::ghost_action(theme)
                .flex_none()
                .id(("toggle-key-mask", index))
                .hover(move |style| widgets::ghost_hover(&hover_theme, style))
                .on_click(
                    cx.listener(move |page, _, _, cx| page.toggle_mask(toggle_id.clone(), cx)),
                )
                .child(
                    crate::icons::icon(if revealed {
                        crate::icons::EYE_SLASH
                    } else {
                        crate::icons::EYE
                    })
                    .size(px(15.0))
                    .text_color(theme.text_muted),
                ),
        )
}

fn bordered_input(theme: &Theme, input: Entity<ComposerInput>) -> gpui::Div {
    div()
        .h(px(36.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .rounded(px(Theme::CONTROL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(theme.input_glass_bg())
        .child(input)
}

/// A bordered button matching [`bordered_input`]'s 36px height, so the two sit
/// flush on the same row. Caller adds id + hover + click.
fn action_button(theme: &Theme) -> gpui::Div {
    div()
        .h(px(36.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .rounded(px(Theme::CONTROL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text)
        .cursor_pointer()
}

impl Drop for ProvidersPage {
    fn drop(&mut self) {
        self.revealed.clear();
    }
}

impl ProvidersPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut page = Self {
            state,
            providers: Loadable::Idle,
            selected: None,
            selected_variant: HashMap::new(),
            inputs: HashMap::new(),
            models: HashMap::new(),
            model_tasks: HashMap::new(),
            key_tasks: HashMap::new(),
            revealed: HashSet::new(),
            add_dialog: false,
            new_provider_inputs: HashMap::new(),
            new_provider_error: None,
            new_provider_logo: None,
            add_api_menu: Popup::default(),
            record_form: None,
            record_form_epoch: 0,
            probes: HashMap::new(),
            fetch_dialog: None,
            record_api_menu: Popup::default(),
            api_dialects: Loadable::Idle,
            hidden: HashMap::new(),
            armed_reset: None,
            confirm_remove: None,
            logo_dialog: None,
            confirm_reset_all: false,
            task: None,
            probe_task: None,
            focus: None,
        };
        page.load(cx);
        page
    }

    /// Re-mask every key input and forget which were unmasked — called when
    /// the panel collapses, the variant switches, or the page is left.
    fn conceal_keys(&mut self, cx: &mut Context<Self>) {
        self.revealed.clear();
        for input in self.inputs.values() {
            input.update(cx, |input, cx| input.set_masked(true, cx));
        }
    }

    /// The shell's leave-the-page hook: the page entity outlives the visit.
    pub fn clear_revealed(&mut self, cx: &mut Context<Self>) {
        self.conceal_keys(cx);
        cx.notify();
    }

    /// Surface a failure to the shell's window-top error modal.
    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        cx.emit(ProvidersPageEvent::Error(message.into()));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::providers::test_support::*;

    fn provider(id: &str, configured: bool) -> Provider {
        Provider {
            id: id.into(),
            name: id.into(),
            abbreviation: id[..2].to_ascii_uppercase(),
            configured,
            variants: Vec::new(),
            custom: false,
            logo: None,
        }
    }

    #[test]
    fn configured_first_preserves_the_order_within_each_group() {
        let mut rows = vec![
            provider("plain-a", false),
            provider("ready-a", true),
            provider("plain-b", false),
            provider("ready-b", true),
        ];
        assert_eq!(configured_first(&mut rows), 2);
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["ready-a", "ready-b", "plain-a", "plain-b"]);
    }

    #[gpui::test]
    fn configured_and_unconfigured_providers_have_separate_sections(cx: &mut gpui::TestAppContext) {
        let harness = providers_harness(cx);
        harness.page.update(&mut *harness.visual, |page, cx| {
            page.providers = Loadable::Ready(vec![
                provider("plain-a", false),
                provider("ready-a", true),
                provider("plain-b", false),
                provider("ready-b", true),
            ]);
            cx.notify();
        });
        harness.pump();

        let configured = harness.visual.debug_bounds("providers-configured").unwrap();
        let first = harness.visual.debug_bounds("provider-row-0").unwrap();
        let second = harness.visual.debug_bounds("provider-row-1").unwrap();
        let unconfigured = harness
            .visual
            .debug_bounds("providers-not-configured")
            .unwrap();
        let third = harness.visual.debug_bounds("provider-row-2").unwrap();
        assert!(configured.top() < first.top());
        assert!(first.bottom() <= second.top());
        assert!(second.bottom() <= unconfigured.top());
        assert!(unconfigured.top() < third.top());
    }
}
