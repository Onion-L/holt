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
};

use gpui::{
    AnyElement, Context, Entity, EventEmitter, Focusable, IntoElement, Render, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use holt_proto::{Model, Provider};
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

/// Exact provider-row height: the slot math and the drag ghost measure
/// from this constant, so the insertion line never drifts off the rows.
const PROVIDER_ROW_HEIGHT: f32 = 48.0;

use add_dialog::*;
use logo_dialog::*;
use panels::*;
use record_form::*;

#[cfg(test)]
mod test_support;

/// Action outcomes surface to the shell: failures and a completed save both
/// as top-right toast notices.
#[derive(Debug, Clone)]
pub enum ProvidersPageEvent {
    Error(SharedString),
    Saved(SharedString),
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
/// offered again. A successful listing always opens the dialog, including an
/// empty listing or one whose every id is already offered.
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
    /// The provider the configure dialog acts on (the organization key).
    /// Selecting loads that provider's key, models, and hidden list.
    selected: Option<String>,
    /// The Configure dialog is open on `selected`.
    configure_open: bool,
    /// The Configure dialog card's focus — key dispatch (Escape) rides it.
    /// Taken once when the dialog opens. Focusing it on every frame stole
    /// the API-key field: the input entity re-renders this page on each edit.
    configure_focus: gpui::FocusHandle,
    configure_focus_pending: bool,
    /// The Models multi-select menu.
    configure_models_menu: Popup<()>,
    /// A custom provider's definition draft: the dialect pick and the Base
    /// URL input (builtin rows show both read-only and draft nothing).
    configure_api: String,
    configure_api_menu: Popup<()>,
    configure_base_url: Option<Entity<ComposerInput>>,
    /// The Base URL row's inline editor is open: the pencil flips the row
    /// into its input, the check (or Enter) flips it back to the value.
    configure_base_url_editing: bool,
    /// Focus the inline editor once, right after it is created.
    configure_base_url_focus_pending: bool,
    configure_base_url_sub: Option<Subscription>,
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
    /// A pending key removal or per-provider reset, awaiting its confirm dialog.
    confirm_variant: Option<VariantConfirm>,
    /// The remove-custom-provider confirm dialog.
    confirm_remove: Option<RemoveConfirm>,
    /// The logo dialog of the selected custom provider.
    logo_dialog: Option<LogoDialog>,
    /// The global reset's confirm dialog is open.
    confirm_reset_all: bool,
    task: Option<Task<()>>,
    /// The Configure dialog's write in flight — Save, or the key row's
    /// Remove key. While it is, a custom provider's endpoint and its key are
    /// mid-change in the engine, so Test does not read the pair back and no
    /// second write starts over the first.
    saving: bool,
    /// The slot for that write: its completion owns `saving`, so a row's
    /// Test or a model listing (which spawn into `task`) must not cancel it
    /// and leave the flag standing.
    write_task: Option<Task<()>>,
    /// The `Fetch models` probe and its preview: a slot of its own, so a row's
    /// pencil (which spawns into `task`) does not cancel a listing already on
    /// its way.
    probe_task: Option<Task<()>>,
    /// A provider to open on once the list loads ("Open in Settings" on a
    /// written proposal card).
    focus: Option<String>,
}

/// Configured rows first, the engine's order within each group.
fn configured_first(providers: &mut [Provider]) -> usize {
    providers.sort_by_key(|provider| !provider.configured);
    providers
        .iter()
        .take_while(|provider| provider.configured)
        .count()
}

/// One settings card: a hairline-bordered column of full-width rows, the
/// page's grouped-list surface (the mockup's two rounded cards).
fn provider_card(configured: bool, rows: Vec<AnyElement>, theme: &Theme) -> gpui::Div {
    div()
        .debug_selector(move || {
            if configured {
                "providers-configured".into()
            } else {
                "providers-not-configured".into()
            }
        })
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(Theme::PANEL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(crate::theme::ink(0.02))
        .overflow_hidden()
        .children(rows)
}

/// One provider row: the drag grip, the identity tile (brand mark, or a
/// custom provider's monogram), the name, and the Configure affordance on
/// the right — only Configure opens the provider's dialog; the row itself
/// is the drag surface.
fn provider_row(
    index: usize,
    provider: &Provider,
    first: bool,
    last: bool,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let id = provider.id.to_string();
    let brand_mark = match crate::pickers::provider_brand_icon(&provider.id) {
        Some(mark) => mark.render(px(18.), theme.text),
        None => crate::provider_logos::monogram(&provider.abbreviation, px(20.), theme)
            .into_any_element(),
    };
    // The logo rides bare — no tile chrome (user request).
    let tile = div()
        .flex_none()
        .w(px(32.0))
        .flex()
        .items_center()
        .justify_center()
        .child(brand_mark);
    let configure_id = id.clone();
    let (danger, danger_muted) = (theme.danger, theme.danger_muted);
    div()
        .id(("provider-row", index))
        .debug_selector(move || format!("provider-row-{index}"))
        .w_full()
        .h(px(PROVIDER_ROW_HEIGHT))
        .px(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        // The first row skips its separator (the card's own border sits
        // there) and the end rows carry the card's corner radius: the hover
        // wash then follows the silhouette instead of relying on the
        // card's clip, which gpui's hover paint can escape.
        .when(first, |row| {
            row.rounded_t(px(Theme::PANEL_RADIUS - 1.0)).border_t_0()
        })
        .when(last, |row| row.rounded_b(px(Theme::PANEL_RADIUS - 1.0)))
        .when(!first, |row| row.border_t_1())
        .border_color(theme.border)
        .hover(|el| el.bg(crate::theme::ink(0.04)))
        .child(tile)
        .child(
            widgets::row_title(theme, provider.name.clone())
                .flex_1()
                .min_w_0(),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.0))
                // Configure: a quiet text button that opens the dialog.
                .child({
                    let configure_id = configure_id.clone();
                    widgets::quiet_text_button(theme)
                        .id(("configure-provider", index))
                        .debug_selector(move || format!("configure-provider-{index}"))
                        .hover(|el| el.bg(crate::theme::ink(0.06)).text_color(theme.text))
                        .on_click(
                            cx.listener(move |page, _, _, cx| page.configure(&configure_id, cx)),
                        )
                        .child(t!("settings_providers_usage.providers.configure"))
                })
                // Delete: only a user-added provider is deletable — catalog
                // rows have nothing to remove.
                .children(provider.custom.then(|| {
                    let remove_id = id.clone();
                    let remove_name = provider.name.clone();
                    div()
                        .id(("delete-provider", index))
                        .debug_selector(move || format!("delete-provider-{index}"))
                        .size(px(28.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(Theme::CONTROL_RADIUS))
                        .cursor_pointer()
                        .text_color(theme.text_muted)
                        .hover(move |el| el.bg(danger.opacity(0.10)).text_color(danger_muted))
                        .tooltip(|_, cx| {
                            cx.new(|_| {
                                crate::popover::TextTooltip(
                                    t!("settings_providers_usage.providers.remove_provider").into(),
                                )
                            })
                            .into()
                        })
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
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                })),
        )
        .into_any_element()
}

/// The Configure dialog's API-dialect dropdown for a custom provider: the
/// engine's registered dialects, the draft lives in
/// [`ProvidersPage::configure_api`].
pub(super) fn configure_api_dropdown(
    page: &ProvidersPage,
    theme: &Theme,
    cx: &mut Context<ProvidersPage>,
) -> AnyElement {
    let selected = page.configure_api.clone();
    let rows: Vec<AnyElement> = page
        .api_dialects
        .ready()
        .map(|dialects| {
            dialects
                .iter()
                .map(|dialect| {
                    let picked = dialect.clone();
                    let selector = format!("configure-api-option-{dialect}");
                    popover::menu_row(
                        theme,
                        *dialect == selected,
                        format!("configure-api-row-{dialect}"),
                    )
                    .id(SharedString::from(format!("configure-api-{dialect}")))
                    .debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.pick_configure_api(picked.clone(), cx)
                    }))
                    .child(
                        div()
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(12.0))
                            .child(SharedString::from(dialect.clone())),
                    )
                    .into_any_element()
                })
                .collect()
        })
        .unwrap_or_default();
    let menu = popover::popover_card(theme)
        .w(px(280.0))
        .occlude()
        .on_mouse_down_out(cx.listener(|page, _, _, cx| {
            if page.configure_api_menu.begin_close() {
                popover::reap_popup(cx, |page: &mut ProvidersPage| &mut page.configure_api_menu);
                cx.notify();
            }
        }))
        .children(rows)
        .into_any_element();
    div()
        .id("configure-api-dropdown")
        .debug_selector(|| "configure-api-dropdown".into())
        .h(px(24.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|page, _, _, _| page.configure_api_menu.note_trigger_press()),
        )
        .on_click(cx.listener(|page, _, _, cx| page.toggle_configure_api_menu(cx)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.font_mono.clone())
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text)
                .child(SharedString::from(if selected.is_empty() {
                    t!("settings_providers_usage.providers.add_dialog.placeholder_default_api")
                        .into_owned()
                } else {
                    selected
                })),
        )
        .child(
            crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                .size(px(12.0))
                .flex_none()
                .text_color(theme.text_muted),
        )
        .when_some(page.configure_api_menu.get(), |trigger, _| {
            trigger.child(popover::anchored_menu_below_end_with_priority(
                "configure-api-menu",
                menu,
                page.configure_api_menu.closing_since(),
                popover::ABOVE_MODAL_PRIORITY,
            ))
        })
        .into_any_element()
}

/// Whether any dialog is stacked above the Configure dialog — its
/// mask-close must yield to the upper card (a click in the record form
/// reads as "outside" the card beneath it).
fn stacked_dialog_open(page: &ProvidersPage) -> bool {
    page.record_form.is_some()
        || page.fetch_dialog.is_some()
        || page.logo_dialog.is_some()
        || page.add_dialog
        || page.confirm_variant.is_some()
        || page.confirm_remove.is_some()
        || page.confirm_reset_all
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
                let configured_len = configured_count.min(providers.len());
                let configured: Vec<AnyElement> = providers
                    .iter()
                    .enumerate()
                    .take(configured_len)
                    .map(|(index, provider)| {
                        let first = index == 0;
                        let last = index + 1 == configured_len;
                        provider_row(index, provider, first, last, &theme, cx)
                    })
                    .collect();
                let unconfigured: Vec<AnyElement> = providers
                    .iter()
                    .enumerate()
                    .skip(configured_len)
                    .map(|(index, provider)| {
                        let first = index == configured_len;
                        let last = index + 1 == providers.len();
                        provider_row(index, provider, first, last, &theme, cx)
                    })
                    .collect();
                div()
                    .mt(px(20.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(widgets::section_label(
                        &theme,
                        t!("settings_providers_usage.providers.model_providers_label").into_owned(),
                    ))
                    .child(provider_card(true, configured, &theme))
                    .child(
                        widgets::section_label(
                            &theme,
                            t!("settings_providers_usage.providers.available_providers_label")
                                .into_owned(),
                        )
                        .mt(px(12.0)),
                    )
                    .children(
                        (!unconfigured.is_empty())
                            .then(|| provider_card(false, unconfigured, &theme)),
                    )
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
                            // The header carries the page's two global
                            // actions: the bordered Add provider and the
                            // destructive reset (which must not live inside
                            // the card it resets).
                            .child({
                                let hover_theme = theme.clone();
                                let (danger, danger_muted) =
                                    (theme.danger, theme.danger_muted);
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(action_button(&theme)
                                        .id("open-add-provider")
                                        .debug_selector(|| "open-add-provider".into())
                                        .hover(move |style| {
                                            widgets::ghost_hover(&hover_theme, style)
                                        })
                                        .on_click(cx.listener(|page, _, _, cx| {
                                            page.open_add_dialog(cx);
                                        }))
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
                                    .child(widgets::ghost_action(&theme)
                                        .id("reset-all-providers")
                                        .debug_selector(|| "reset-all-providers".into())
                                        .hover(move |style| {
                                            style.bg(danger.opacity(0.10)).text_color(danger_muted)
                                        })
                                        .on_click(cx.listener(|page, _, _, cx| {
                                            page.confirm_reset_all = true;
                                            cx.notify();
                                        }))
                                        .child(t!(
                                            "settings_providers_usage.providers.add_dialog.reset_all_providers"
                                        )),
                                    )
                            }),
                        )
                    .child(widgets::page_subtitle(
                        &theme,
                        t!("settings_providers_usage.providers.page_subtitle"),
                    ))
                    .child(body),
            );
        // The page hosts its own deferred-layer modals (the appearance
        // library's review dialog does the same). The Configure dialog sits
        // at the bottom of the stack: the record form, fetch dialog, logo
        // dialog, and confirm dialogs all open on top of it.
        let mut overlays: Vec<AnyElement> = Vec::new();
        if self.configure_open
            && let Some(index) = providers
                .iter()
                .position(|provider| self.selected.as_deref() == Some(provider.id.as_str()))
        {
            // Focus the card once, so Escape closes it. Repeating this on
            // every frame moves focus off the API-key field as soon as the
            // field notifies — the rename dialog's focus_pending pattern.
            if std::mem::take(&mut self.configure_focus_pending) {
                window.focus(&self.configure_focus, cx);
            }
            if std::mem::take(&mut self.configure_base_url_focus_pending)
                && let Some(input) = self.configure_base_url.as_ref()
            {
                let handle = input.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
            let card = popover::dialog_card(&theme)
                .track_focus(&self.configure_focus)
                .w(px(720.0))
                .max_w_full()
                // Sections own their padding: the form card insets 24, the
                // footer rule runs edge to edge (reference layout).
                .p(px(0.0))
                .gap(px(0.0))
                .bg(theme.surface_overlay)
                .on_mouse_down_out(cx.listener(|page, _, _, cx| {
                    // A press inside a dialog stacked ABOVE this card, or on
                    // a menu that hangs outside the card, is still "outside"
                    // it — the stack, not the mask, decides what closes. An
                    // open menu eats the press (its own handler dismisses it).
                    if page.record_api_menu.get().is_none()
                        && page.configure_models_menu.get().is_none()
                        && page.configure_api_menu.get().is_none()
                        && !stacked_dialog_open(page)
                    {
                        page.close_configure(cx);
                    }
                }))
                .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        if page.record_api_menu.get().is_some() {
                            page.close_record_api_menu(cx);
                        } else {
                            page.close_configure(cx);
                        }
                        cx.stop_propagation();
                    }
                }))
                .child(provider_configure_dialog(
                    self,
                    index,
                    &providers[index],
                    &theme,
                    cx,
                ));
            overlays.push(popover::modal(
                "configure-provider-dialog",
                window.viewport_size(),
                card.into_any_element(),
            ));
        }
        if let Some(confirm) = self.confirm_variant.as_mut()
            && std::mem::take(&mut confirm.focus_pending)
        {
            window.focus(&confirm.focus, cx);
        }
        if let Some(confirm) = self.confirm_variant.as_ref() {
            let (id, card) = variant_confirm_dialog(confirm, &theme, cx);
            overlays.push(popover::modal(id, window.viewport_size(), card));
        }
        if self.confirm_reset_all {
            overlays.push(popover::modal(
                "reset-all-providers-dialog",
                window.viewport_size(),
                reset_all_dialog(&theme, cx),
            ));
        }
        if let Some(confirm) = self.confirm_remove.as_ref() {
            overlays.push(popover::modal(
                "remove-provider-dialog",
                window.viewport_size(),
                remove_provider_dialog(confirm, &theme, cx),
            ));
        }
        if let Some(dialog) = self.logo_dialog.as_ref() {
            overlays.push(popover::modal(
                "provider-logo-dialog",
                window.viewport_size(),
                logo_dialog(dialog, &theme, cx),
            ));
        }
        if self.add_dialog {
            overlays.push(popover::modal(
                "add-provider-dialog",
                window.viewport_size(),
                add_provider_dialog(self, &theme, cx),
            ));
        }
        if self.record_form.is_some() {
            overlays.push(popover::modal(
                "record-form-dialog",
                window.viewport_size(),
                record_form_dialog(self, &theme, cx),
            ));
        }
        if self.fetch_dialog.is_some() {
            overlays.push(popover::modal(
                "fetch-models-dialog",
                window.viewport_size(),
                fetch_models_dialog(self, &theme, cx),
            ));
        }
        // The wrapper carries the outlet's full height: the page's own
        // size_full (and with it the list's scroll region) collapses inside
        // an auto-height parent.
        div()
            .size_full()
            .child(page)
            .children(overlays)
            .into_any_element()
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
) -> gpui::Stateful<gpui::Div> {
    let hover_theme = theme.clone();
    let toggle_id = variant_id.to_string();
    // The whole bordered box focuses the field. Clicks on the padding
    // otherwise miss the text element's hitbox and look like a dead input.
    let focus = input.focus_handle(cx);
    div()
        .id(("secret-field", index))
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            window.focus(&focus, cx);
        })
        .h(px(36.0))
        .pr(px(6.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        // Borderless: the row itself is the field's frame (reference
        // layout) — the eye is the row's trailing control.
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

/// One row inside a provider dialog's grouped form card (`min-h-[60px] px-6
/// py-3`), separated from the row above by a top hairline on every row after
/// the first. Callers lay out their own label/control columns inside it.
fn grouped_form_row(theme: &Theme, first: bool) -> gpui::Div {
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
            configure_open: false,
            configure_focus: cx.focus_handle(),
            configure_focus_pending: false,
            configure_models_menu: Popup::default(),
            configure_api: String::new(),
            configure_api_menu: Popup::default(),
            configure_base_url: None,
            configure_base_url_editing: false,
            configure_base_url_focus_pending: false,
            configure_base_url_sub: None,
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
            confirm_variant: None,
            confirm_remove: None,
            logo_dialog: None,
            confirm_reset_all: false,
            task: None,
            saving: false,
            write_task: None,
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

    /// Surface a failure to the shell's top-right error toast.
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

    /// Only Configure opens the dialog — a row click is the drag surface —
    /// and the detail renders inside it; Escape retires it.
    #[gpui::test]
    fn only_configure_opens_the_dialog(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("provider-row-0");
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(!open, "a row click never opens the dialog");

        harness.click("configure-provider-0");

        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(open, "the row opens the configure dialog");
        assert!(
            harness.visual.debug_bounds("test-provider").is_some(),
            "the detail renders inside the dialog"
        );

        harness.visual.simulate_keystrokes("escape");
        harness.pump();
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(!open, "escape closes the dialog");
    }

    /// A keystroke re-renders this page (the input entity is a child). That
    /// render must not pull focus back onto the dialog card.
    #[gpui::test]
    fn the_key_field_keeps_focus_when_the_dialog_rerenders(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("configure-provider-0");
        let input_focus = harness.page.update(&mut *harness.visual, |page, cx| {
            let org = page.selected.clone().unwrap();
            let id = page.active_variant_id(&org).unwrap();
            page.inputs.get(&id).unwrap().clone().focus_handle(cx)
        });
        harness.visual.update(|window, cx| {
            window.focus(&input_focus, cx);
        });
        harness
            .page
            .update(&mut *harness.visual, |_page, cx| cx.notify());
        harness.pump();
        let focused = harness.visual.update(|window, cx| {
            window
                .focused(cx)
                .is_some_and(|handle| handle == input_focus)
        });
        assert!(focused, "the key field stays focused across a re-render");
    }

    /// The Models row names its picks as chips (provider qualifier
    /// stripped), with a +N chip only past the first two.
    #[gpui::test]
    fn the_models_row_shows_the_picked_models_as_chips(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness.click("configure-provider-0");
        assert!(
            harness.visual.debug_bounds("model-chip-acme-1").is_some(),
            "the first pick renders"
        );
        assert!(
            harness
                .visual
                .debug_bounds("model-chip-acme-custom")
                .is_some(),
            "the second pick renders"
        );
        assert!(
            harness.visual.debug_bounds("model-chip-+1").is_none(),
            "two picks need no counter"
        );
    }

    /// A user-defined provider behind the page, its Configure dialog open:
    /// the one row whose Base URL and dialect are editable.
    fn open_gateway(harness: &mut ProvidersHarness<'_>) {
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
        harness.pump();
    }

    /// A custom provider's Base URL row flips into an inline editor; the
    /// check button (or Enter) ends the edit and keeps the draft for Save,
    /// which re-sends the definition carrying it — with no key typed, the
    /// definition is the whole save, so a provider added without a key (a
    /// local gateway) stays editable.
    #[gpui::test]
    fn the_base_url_edit_confirms_and_saves_its_draft(cx: &mut gpui::TestAppContext) {
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        open_gateway(&mut harness);

        harness.click("edit-base-url");
        let editing = harness.page.update(&mut *harness.visual, |page, _| {
            page.configure_base_url_editing
        });
        assert!(editing, "the pencil opens the inline editor");
        let (base_input, key_input) = harness.page.update(&mut *harness.visual, |page, _cx| {
            let org = page.selected.clone().unwrap();
            let variant = page.active_variant_id(&org).unwrap();
            (
                page.configure_base_url.clone().expect("base draft"),
                page.inputs.get(&variant).unwrap().clone(),
            )
        });
        base_input.update(&mut *harness.visual, |input, cx| {
            input.set_text("https://example.test".to_string(), cx)
        });

        // The same control is the check while editing.
        harness.click("edit-base-url");
        let (editing, draft) = harness.page.update(&mut *harness.visual, |page, cx| {
            (
                page.configure_base_url_editing,
                page.configure_base_url
                    .as_ref()
                    .map(|input| input.read(cx).text().to_string()),
            )
        });
        assert!(!editing, "the check ends the edit");
        assert_eq!(draft.as_deref(), Some("https://example.test"));

        let key = key_input.read_with(&*harness.visual, |input, _| input.text().to_string());
        assert!(key.is_empty(), "premise: no key typed");

        harness.click("configure-save");
        harness.pump();
        let saved = harness.engine.custom_saves.lock().unwrap().clone();
        assert_eq!(saved.len(), 1, "the edited endpoint rode the definition");
        assert_eq!(saved[0]["id"], "gw");
        assert_eq!(saved[0]["baseUrl"], "https://example.test");
        assert!(
            saved[0].get("key").is_none(),
            "an empty key field carries no key"
        );
        assert!(
            harness.engine.saved_keys.lock().unwrap().is_empty(),
            "and makes no separate key call"
        );
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(!open, "the keyless save still closes the dialog");
    }

    /// A builtin's endpoint is the catalog overlay's to override:
    /// `SaveCustomProvider` refuses a catalog id, so the row only states
    /// the endpoint — no editor drafts a write that cannot land — and with
    /// the key field empty Save has nothing to do.
    #[gpui::test]
    fn a_builtin_states_its_base_url_without_an_editor(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = errors.clone();
        let page = harness.page.clone();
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
        harness.click("configure-provider-0");
        assert!(
            harness.visual.debug_bounds("edit-base-url").is_none(),
            "a builtin row offers no Base URL editor"
        );

        harness.click("configure-save");
        assert_eq!(
            errors.lock().unwrap().as_slice(),
            [t!("settings_providers_usage.providers.error_api_key_required").to_string()],
            "an empty key on a builtin is the one refusal"
        );
        assert!(harness.engine.custom_saves.lock().unwrap().is_empty());
        assert!(harness.engine.saved_keys.lock().unwrap().is_empty());
        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(open, "the dialog stays: nothing was saved");
    }

    /// A save with no error retires the dialog and reports success to the
    /// shell — the settings page closes itself, the notice chip is the
    /// shell's. A builtin's save is its key alone: no definition is sent.
    #[gpui::test]
    fn a_successful_save_closes_the_dialog_and_emits_saved(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let mut harness = providers_harness(cx);
        harness
            .visual
            .update(|_window, cx| cx.set_reduce_motion(true));
        harness.click("configure-provider-0");

        let (input, variant) = harness.page.update(&mut *harness.visual, |page, cx| {
            let org = page.selected.clone().unwrap();
            let variant = page.active_variant_id(&org).unwrap();
            page.ensure_variant_inputs(&variant, cx);
            (page.inputs.get(&variant).unwrap().clone(), variant)
        });
        harness.page.update(&mut *harness.visual, |_, cx| {
            input.update(cx, |input, cx| input.set_text("sk-test".to_string(), cx))
        });

        let saved = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = saved.clone();
        let page = harness.page.clone();
        let _listener = harness.visual.update(|_window, cx| {
            cx.new(|cx| {
                cx.subscribe(&page, move |_, _, event, _| {
                    if let ProvidersPageEvent::Saved(message) = event {
                        sink.lock().unwrap().push(message.to_string());
                    }
                })
                .detach();
            })
        });

        harness.click("configure-save");
        harness.pump();

        let open = harness
            .page
            .update(&mut *harness.visual, |page, _| page.configure_open);
        assert!(!open, "a clean save closes the dialog");
        assert_eq!(
            saved.lock().unwrap().as_slice(),
            [t!("settings_providers_usage.providers.save_success").to_string()],
            "the shell receives one success report"
        );
        assert_eq!(
            harness
                .engine
                .saved_keys
                .lock()
                .unwrap()
                .first()
                .map(|params| params["providerId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()),
            Some(variant),
            "the key went to the engine"
        );
        assert!(
            harness.engine.custom_saves.lock().unwrap().is_empty(),
            "a builtin's save is its key alone: no definition is sent"
        );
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
