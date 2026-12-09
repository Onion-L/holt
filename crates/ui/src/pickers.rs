//! Composer pickers: RepoPicker (recents + search +
//! in-app folder browser + clone/create), BranchPicker (search + create row +
//! immediate safe switches of the target working directory — live in
//! sessions too, ADR-branch-is-live-working-tree-state), ProviderModelPicker (provider rail + model list,
//! provider locked once the chat exists), TraitsPicker (reasoning ladder +
//! advertised model options; trigger shows the non-default summary
//! "High · 1M · Fast").
//!
//! Draft selections accumulate into a [`DraftConfig`] the composer threads
//! into the Run command and the `Mutate createChat` call on first send;
//! session picks switch the chat's working directory right away.
//!
//! Pure logic (repo ordering, folder-browser navigation, pick routing,
//! traits summary) lives in free functions with unit tests; RPC results
//! land in [`Loadable`] slots rendered as skeletons / inline errors with
//! Retry.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};

use holt_proto::{
    AgentInstanceView, AgentListReply, AgentModelView, AgentRef, ChatUsage, Model, PermissionMode,
    Provider, ProviderId, ReasoningLevel, RepoRef,
};

/// Display cap for the ref list (t3code shows pages of 100 with a status
/// footer; a flat cap + "Showing X of Y refs" reads the same without
/// pagination plumbing).
const MAX_REF_ROWS: usize = 300;
const PROVIDER_TOOLTIP_DELAY: Duration = Duration::from_secs(1);

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::i18n::t;
use crate::popover::{self, Loadable, MenuKey};
use crate::settings::composer::ComposerDefaults;
use crate::state::{AppState, EngineHandle, Indicator};
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Module layout: this file is the facade (`Pickers` entity, open/close, chip
// orchestration); pure domain logic lives in `logic`, catalog loads in
// `catalog`, the provider/model picker in `provider_model`, branch/checkout
// in `checkout`, the project picker in `space`, and shared frame/chip/search/
// scrollbar helpers in `common`. Public names keep their `crate::pickers`
// paths through the re-exports below.
// ---------------------------------------------------------------------------

mod catalog;
mod checkout;
mod common;
mod logic;
mod mode;
mod provider_model;
mod space;

use common::{attach_overlay, attach_overlay_end};
pub(crate) use logic::normalize_model_rows;
pub use logic::{
    CheckoutKind, CheckoutPlan, DraftConfig, ResolvedRunConfig, SwitchDialogContent, breadcrumbs,
    browser_rows, child_path, clamp_reasoning, completion_prefix_len, default_model,
    default_reasoning, model_belongs_to, offered_providers, parent_path, reasoning_label,
    segment_target, traits_customized, traits_summary, typed_path_target,
};
pub use mode::{MODE_TIERS, mode_description, mode_icon, mode_index, mode_label};
pub(crate) use mode::{resolve_permission_mode, set_chat_permission_mode};
use provider_model::{ModelRail, ModelRowData, ModelRowsKey};
pub(crate) use provider_model::{builtin_brand_icon, provider_brand_icon};

/// Dev/testing knob: `HOLT_SLOW_CATALOG_MS=<ms>` delays every provider and
/// model catalog result app-side — the chip/tab/list loading states are
/// sub-second against a warm local daemon and unstageable otherwise
/// (headless-rig captures; same family as `HOLT_OPEN_PICKER`).
fn slow_catalog_delay() -> Option<std::time::Duration> {
    std::env::var("HOLT_SLOW_CATALOG_MS")
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
}

// ---------------------------------------------------------------------------
// Catalog invalidation (Settings → Providers changes)
// ---------------------------------------------------------------------------

/// Marker global: [`bump_provider_catalog`] pokes it whenever a Settings →
/// A provider credential change updates availability, and every [`Pickers`] observes it
/// to force-refresh its cached provider catalog — without this the composer
/// served the boot-time list until restart (user report).
#[derive(Default)]
pub struct ProviderCatalogChanged;

impl gpui::Global for ProviderCatalogChanged {}

/// Notify all composers that the provider catalog changed. The global carries
/// no data — `default_global` pushes the observer effect, and the observers
/// re-fetch from the engine (the source of truth).
pub fn bump_provider_catalog(cx: &mut App) {
    cx.default_global::<ProviderCatalogChanged>();
}

// ---------------------------------------------------------------------------
// Entity
// ---------------------------------------------------------------------------

/// Sentinel for "no keyboard-highlighted row" (`active`): matches no index,
/// and `usize::MAX as isize == -1` — `menu_step` treats it like `None`, so
/// the first Down lands on row 0.
const NO_ACTIVE_ROW: usize = usize::MAX;

/// Which picker popover is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Branch,
    /// The checkout-kind dropdown in the composer footer (Current
    /// checkout/worktree | New worktree).
    Checkout,
    /// The combined agent/model/traits popover: provider tabs across the top,
    /// the tab's model list beneath the search, and the pinned traits tray
    /// (reasoning ladder + model options) at the bottom — one trigger, one
    /// card (the separate Traits popover folded in here).
    ProviderModel,
    /// The permission-mode tier menu (ADR-permission-modes-gate-mutations-no-os-sandbox): the footer's persistent
    /// shield control — same chip, same menu, in empty and populated chats.
    Mode,
    /// The context occupancy ring's click-pinned usage card.
    ContextUsage,
    /// New-session canvas only: which project the session mints into. A pick
    /// re-keys everything project-derived (refs) via the state observer.
    Space,
}

pub struct Pickers {
    state: Entity<AppState>,
    config: DraftConfig,
    /// Sticky last-used picks (holt `holt.composer.defaults:v1`): seeds the
    /// new-chat chips and is rewritten on every new-chat pick.
    defaults: ComposerDefaults,
    /// Where [`Self::defaults`] persists (`{data_dir}/composer-defaults.json`);
    /// `None` before bootstrap stamps the state (writes are skipped).
    data_dir: Option<PathBuf>,
    /// Selection the draft picks belong to — switching chats drops them so a
    /// pick made in one chat never leaks into another.
    draft_owner: Option<String>,
    /// The engine's sticky permission-mode default for new chats (ADR-permission-modes-gate-mutations-no-os-sandbox),
    /// fetched once via `GetPermissionModeDefault`: the canvas chip's
    /// fallback when no chat row and no draft pick applies.
    sticky_mode: PermissionMode,
    sticky_mode_loaded: bool,
    /// The new-chat canvas's Provider Mode draft (ADR-provider-mode-is-a-chat-mode): the first send
    /// enters Provider Mode. Only read while no chat is selected.
    pub(crate) provider_mode_draft: bool,
    /// Space the branch draft/cache belong to (see the state observer).
    space_owner: Option<String>,
    /// Whether the selected chat's Turn was running at the last state
    /// change: a Turn ending re-lists refs, since the agent may have
    /// switched branches.
    turn_live: bool,
    open: popover::Popup<PickerKind>,
    /// The provider/model picker's rail selection (provider catalog vs the effective
    /// provider's list). Re-primed on every open.
    model_rail: ModelRail,
    providers: Loadable<Vec<Provider>>,
    models: HashMap<ProviderId, Loadable<Vec<Model>>>,
    /// External Agent instances (ListAgents) and their dynamic models.
    /// Loaded lazily on picker open; empty until then (Holt-only UI).
    agents: Loadable<Vec<holt_proto::AgentInstanceView>>,
    agent_models: HashMap<String, Loadable<Vec<holt_proto::AgentModelView>>>,
    agents_task: Option<Task<()>>,
    agents_experimental: bool,
    refs: Loadable<Vec<RepoRef>>,
    /// Working directory the `refs` slot was listed against (invalidated
    /// when the target moves — a chat with its own folder, a space switch).
    refs_target: Option<String>,
    /// Highlighted row in the open list (keyboard nav).
    active: usize,
    /// The composer pill's current width (composer column minus its padding),
    /// fed by the composer's width pass. The usage popover spans it so it
    /// reads as wide as the command menu.
    composer_width: Option<f32>,
    /// Models-list scroll — keyboard nav keeps the highlighted row in view.
    /// A `UniformListScrollHandle`: the model list virtualizes (7k-model
    /// catalogs must scroll smoothly), and this is its handle; the plain
    /// base handle inside serves the floating scrollbar's metrics.
    model_scroll: gpui::UniformListScrollHandle,
    /// Flattened rows the list/keyboard/⌘N all walk, cached per
    /// [`ModelRowsKey`]: a 7k-model catalog rebuilt+ranked on every
    /// keystroke, arrow press AND render was the picker's open/scroll lag.
    model_rows_cache: std::cell::RefCell<Option<(ModelRowsKey, std::sync::Arc<Vec<ModelRowData>>)>>,
    /// Bumped on every catalog/provider catalog mutation; invalidates the cache.
    catalog_rev: u64,
    /// Hover/drag state of the floating model-list scrollbar.
    model_bar: popover::MenuScrollbarState,
    /// Shared search / URL / name input, reused across popovers.
    search: Entity<ComposerInput>,
    /// One-shot mute for the next Edited event's highlight reset — armed by
    /// [`Self::toggle`]'s programmatic clear (see the subscription).
    search_reset_muted: bool,
    focus: FocusHandle,
    /// `HOLT_OPEN_PICKER` boot: keep claiming focus until it sticks, so
    /// keyboard nav drives the data-side-opened popover (headless rigs have
    /// no synthetic pointer, but synthetic keys do arrive).
    boot_focus_pending: bool,
    load_task: Option<Task<()>>,
    /// Own slot: the refs load runs concurrently with the eager
    /// provider/model loads — sharing `load_task` would abort one mid-flight.
    refs_task: Option<Task<()>>,
    /// In-flight branch switch (the ref being switched to): one at a time,
    /// draft or session alike (ADR-branch-is-live-working-tree-state).
    switching: Option<String>,
    switch_task: Option<Task<()>>,
    /// The raised switch-failure dialog (ADR-branch-is-live-working-tree-state): inform-only, dismissed
    /// explicitly. Set by the pick/create failure paths; `None` = quiet.
    switch_dialog: Option<SwitchDialogContent>,
    mutate_task: Option<Task<()>>,
    /// The branch picker's create row: an inline name input collapsed behind
    /// an affordance until engaged (`CreateBranch` — create-and-switch).
    branch_create: Entity<ComposerInput>,
    branch_create_engaged: bool,
    create_task: Option<Task<()>>,
    _search_events: Subscription,
    _create_events: Subscription,
    _state_observe: Subscription,
    _catalog_observe: Subscription,
}

impl Pickers {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| ComposerInput::new(t!("pickers_dialogs.search.default"), cx));
        // The branch picker's create-row input: Enter submits, Escape is the
        // frame's to handle (abandon the row, keep the popover open).
        let branch_create = cx
            .new(|cx| ComposerInput::new(t!("pickers_dialogs.branch.new_branch_placeholder"), cx));
        let create_events = cx.subscribe(&branch_create, |this: &mut Self, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.create_branch_submit(cx);
            }
        });
        let search_events = cx.subscribe(&search, |this: &mut Self, _, event, cx| match event {
            ComposerInputEvent::Edited => {
                // Typing in a filter resets the highlight to the top of the
                // fresh results. `set_text` emits Edited on programmatic
                // clears too, and this subscription runs AFTER `toggle`
                // returns — an unmuted reset clobbers the just-anchored
                // selected row back to 0, leaving the top row wearing a
                // second highlight next to the selection (user report;
                // `toggle` arms the mute right before its clear).
                if !std::mem::take(&mut this.search_reset_muted) {
                    if this.open_kind() == Some(PickerKind::Branch) {
                        this.active = 0;
                    }
                    if this.open_kind() == Some(PickerKind::ProviderModel) {
                        this.active = 0;
                        this.model_scroll_base().set_offset(gpui::Point::default());
                    }
                }
                cx.notify();
            }
            ComposerInputEvent::Submitted => this.on_search_submit(cx),
            // Pasted images/files don't apply to a search box.
            ComposerInputEvent::PastedImages(_)
            | ComposerInputEvent::PastedPaths(_)
            | ComposerInputEvent::CursorMoved
            | ComposerInputEvent::ViewportChanged
            | ComposerInputEvent::MentionNavigate(_)
            | ComposerInputEvent::MentionAccept
            | ComposerInputEvent::MentionDismiss
            | ComposerInputEvent::PreviewImage(_) => {}
        });
        // Chat selection / config changes must re-render the chips (child views
        // only re-render on their own notify). A selection change also drops
        // the draft picks — they belonged to the previous chat/new-chat canvas.
        let state_observe = cx.observe(&state, |this: &mut Self, state, cx| {
            let selected = state.read(cx).selected_chat.clone();
            if selected != this.draft_owner {
                this.draft_owner = selected;
                this.config.provider = None;
                this.config.model = None;
                this.config.reasoning = None;
                this.config.model_options.clear();
            }
            // A space switch invalidates the branch draft + cache — the folder
            // changed under them.
            let space = state.read(cx).selected_space.clone();
            if space != this.space_owner {
                this.space_owner = space;
                this.config.branch = None;
                this.config.checkout = CheckoutKind::default();
                this.refs = Loadable::Idle;
                this.refs_target = None;
            }
            let turn_live = state.read(cx).selected_chat.as_deref().is_some_and(|chat| {
                matches!(
                    state.read(cx).indicator_for(chat, chrono::Utc::now()),
                    Indicator::Working | Indicator::AwaitingInput
                )
            });
            if std::mem::replace(&mut this.turn_live, turn_live) && !turn_live {
                this.refresh_refs(cx);
            }
            // The usage popover's frame can vanish mid-open — a chat switch
            // clears it, an engine reconnect drops the watch — and an open
            // picker with nothing left to show would keep swallowing
            // shortcuts and remount over whatever chat comes next. Close it
            // instead; the user's next ring click reopens it on the new
            // frame.
            if this.open_kind() == Some(PickerKind::ContextUsage)
                && state.read(cx).chat_usage.is_none()
            {
                this.close(cx);
            }
            cx.notify();
        });
        // A Settings → Providers change updated the configured set: force-refresh
        // the cached catalog so the rail/chips follow without a restart
        // (stale rows stay visible while the reload runs).
        let catalog_observe = cx.observe_global::<ProviderCatalogChanged>(|this: &mut Self, cx| {
            this.ensure_providers(true, cx);
            cx.notify();
        });
        // Dev/testing knob: `HOLT_OPEN_PICKER=model|traits|repo|branch` boots
        // with that popover open — synthetic input can't reach the app on
        // headless compositors, so captures need a data-side path.
        let boot_open = match std::env::var("HOLT_OPEN_PICKER").ok().as_deref() {
            Some("model") => Some(PickerKind::ProviderModel),
            Some("traits") => Some(PickerKind::ProviderModel),
            Some("branch") => Some(PickerKind::Branch),
            Some("checkout") => Some(PickerKind::Checkout),
            Some("mode") => Some(PickerKind::Mode),
            Some("project") => Some(PickerKind::Space),
            _ => None,
        };
        let mut open = popover::Popup::default();
        if let Some(kind) = boot_open {
            open.open(kind);
        }
        // Sticky last-used picks: loaded synchronously so the very first frame
        // shows the remembered provider/model/reasoning, never a placeholder.
        let data_dir = state.read(cx).data_dir.clone();
        let defaults = data_dir
            .as_deref()
            .map(ComposerDefaults::load)
            .unwrap_or_default();
        // Restore the last project pick (the canvas's "defaults to last
        // selected" rule) — the Home space id included: a remembered "Work
        // outside a project" canvas comes back as itself. Vanished rows heal
        // in `apply_spaces`.
        {
            let project = defaults.project.clone();
            state.update(cx, |s, _| {
                if s.selected_space.is_none() {
                    s.selected_space = project;
                }
            });
        }
        let draft_owner = state.read(cx).selected_chat.clone();
        let space_owner = state.read(cx).selected_space.clone();
        Self {
            state,
            space_owner,
            turn_live: false,
            config: DraftConfig::default(),
            defaults,
            data_dir,
            draft_owner,
            sticky_mode: PermissionMode::default(),
            sticky_mode_loaded: false,
            provider_mode_draft: false,
            open,
            model_rail: ModelRail::default(),
            providers: Loadable::Idle,
            models: HashMap::new(),
            agents: Loadable::Idle,
            agent_models: HashMap::new(),
            agents_task: None,
            agents_experimental: false,
            refs: Loadable::Idle,
            refs_target: None,
            active: 0,
            composer_width: None,
            model_scroll: gpui::UniformListScrollHandle::new(),
            model_rows_cache: std::cell::RefCell::new(None),
            catalog_rev: 0,
            model_bar: popover::MenuScrollbarState::default(),
            search,
            search_reset_muted: false,
            focus: cx.focus_handle(),
            boot_focus_pending: boot_open.is_some(),
            load_task: None,
            refs_task: None,
            switching: None,
            switch_task: None,
            switch_dialog: None,
            mutate_task: None,
            branch_create,
            branch_create_engaged: false,
            create_task: None,
            _search_events: search_events,
            _create_events: create_events,
            _state_observe: state_observe,
            _catalog_observe: catalog_observe,
        }
    }

    /// Persist the sticky defaults (best-effort; picks are rare and tiny).
    fn save_defaults(&self) {
        if let Some(dir) = self.data_dir.as_deref()
            && let Err(err) = self.defaults.save(dir)
        {
            tracing::warn!(error = %err, "composer-defaults save failed");
        }
    }

    pub fn draft(&self) -> &DraftConfig {
        &self.config
    }

    /// The engine's sticky permission-mode default for new chats (ADR-permission-modes-gate-mutations-no-os-sandbox):
    /// what an untouched canvas send would actually run under.
    pub(crate) fn sticky_mode(&self) -> PermissionMode {
        self.sticky_mode
    }

    /// Provider is locked once the chat exists.
    fn provider_locked(&self, _cx: &App) -> bool {
        false
    }

    fn engine(&self, cx: &App) -> Option<EngineHandle> {
        self.state.read(cx).engine().cloned()
    }

    /// Effective provider: picked, or the chat's config, or the first listed.
    fn effective_provider(&self, cx: &App) -> Option<ProviderId> {
        if let Some(provider) = self.config.provider.clone() {
            return Some(provider);
        }
        if let Some(config) = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
        {
            return config.provider.clone();
        }
        // New-chat canvas: the remembered last-used provider (sticky defaults),
        // when the loaded catalog still offers it (its key may have been
        // removed in Settings → Providers since).
        if let Some(provider) = self.defaults.provider.as_ref() {
            let provider_id = ProviderId(provider.clone());
            let offered = match self.providers.ready() {
                Some(list) => offered_providers(list).iter().any(|d| d.id == provider_id),
                None => true, // catalog not loaded yet — trust the memory
            };
            if offered {
                return Some(provider_id);
            }
        }
        // Fall back to the first configured provider.
        self.providers
            .ready()
            .and_then(|list| offered_providers(list).first().map(|d| d.id.clone()))
    }

    /// The explicit model pick: the draft's, else the selected chat's
    /// config, else none. A pick belonging to another provider is
    /// discarded — a draft provider switch on an existing chat leaves the
    /// chat's old id as the effective one, and pairing it with the new
    /// provider assembles a request the engine rejects ("provider and
    /// model do not match").
    fn explicit_model_id<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        let picked = self.config.model.as_deref().or_else(|| {
            self.state
                .read(cx)
                .selected_chat_row()
                .and_then(|chat| chat.config.as_ref().map(|config| config.model.as_str()))
        });
        let provider = self.effective_provider(cx);
        if let (Some(id), Some(provider)) = (picked, provider.as_ref())
            && model_belongs_to(id, provider.as_str())
        {
            return Some(id);
        }
        None
    }

    /// Effective model id: the explicit pick, else (on the new-chat canvas)
    /// the remembered last-used model for the provider.
    fn effective_model_id<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        if let Some(id) = self.explicit_model_id(cx) {
            return Some(id);
        }
        let provider = self.effective_provider(cx)?;
        self.defaults
            .model_for(provider.as_str())
            .map(|m| m.id.as_str())
    }

    /// Effective reasoning — always concrete once the model is known: the
    /// draft pick / chat config / remembered default, clamped to the selected
    /// model's ladder, falling back to the model's default level.
    fn effective_reasoning(&self, cx: &App) -> Option<ReasoningLevel> {
        let explicit = self.config.reasoning.or_else(|| {
            match self.state.read(cx).selected_chat_row() {
                Some(chat) => chat.config.as_ref().and_then(|c| c.reasoning),
                // New chat: the remembered last-used level.
                None => self.defaults.reasoning,
            }
        });
        if self.selected_model(cx).is_none() {
            // Catalog not loaded yet: show the explicit value as-is (nothing
            // to clamp against); it resolves to a concrete level on load.
            return explicit;
        }
        clamp_reasoning(explicit, &self.trait_ladder(cx))
    }

    /// The selected model — concrete from the moment the list loads: the
    /// effective id when the list still offers it, else the provider default
    /// (first row). Never `None` with a non-empty catalog.
    pub(crate) fn selected_model<'a>(&'a self, cx: &'a App) -> Option<&'a Model> {
        let provider = self.effective_provider(cx)?;
        let models = self.models.get(&provider)?.ready()?;
        match self.effective_model_id(cx) {
            Some(id) => models
                .iter()
                .find(|m| m.id == id)
                .or_else(|| default_model(models)),
            None => default_model(models),
        }
    }

    /// The explicit (non-default) option picks: the chat's persisted
    /// selections for existing chats, the draft's for the new-chat canvas.
    fn explicit_options(&self, cx: &App) -> serde_json::Map<String, serde_json::Value> {
        match self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
        {
            Some(config) => config.model_options.clone(),
            None => self.config.model_options.clone(),
        }
    }

    /// The fully-resolved config the composer threads into the Run request and
    /// `Mutate createChat`: concrete model + reasoning whenever the catalog is
    /// loaded (no "engine picks a default" passthrough).
    /// The resolved provider's steering mode, from the loaded descriptor list.
    /// `None` while the catalog is loading (callers should assume the common
    /// StepBoundary case and show nothing).
    pub fn resolved_steering_mode(&self, _cx: &App) -> Option<holt_proto::SteeringMode> {
        Some(holt_proto::SteeringMode::StepBoundary)
    }

    /// The catalog is loaded and has no configured provider.
    pub fn no_providers_available(&self) -> bool {
        self.providers
            .ready()
            .is_some_and(|list| offered_providers(list).is_empty())
    }

    pub fn can_send(&self, cx: &App) -> bool {
        // External target: sendability is instance+model, never a
        // Holt provider (a user may have no Holt provider key at all).
        if matches!(self.effective_agent(cx), AgentRef::Antigravity { .. }) {
            return self.resolved(cx).model.is_some();
        }
        let Some(providers) = self.providers.ready() else {
            return true;
        };
        let Some(selected) = self.effective_provider(cx) else {
            return false;
        };
        offered_providers(providers)
            .iter()
            .any(|provider| provider.id == selected)
            && self.resolved(cx).model.is_some()
    }

    /// The fresh-install explanation the composer renders when a send is
    /// blocked by setup (issue #71 — the disabled button otherwise reads as
    /// a dead app): `None` while providers are still loading or everything
    /// resolves; `Some(true)` = no keyed provider to send with; `Some(false)`
    /// = provider fine but no model.
    pub(crate) fn send_setup_block(&self, cx: &App) -> Option<bool> {
        if matches!(self.effective_agent(cx), AgentRef::Antigravity { .. }) {
            return (!self.resolved(cx).model.is_some()).then_some(false);
        }
        let providers = self.providers.ready()?;
        let offered = offered_providers(providers);
        let provider_ok = self
            .effective_provider(cx)
            .is_some_and(|selected| offered.iter().any(|p| p.id == selected));
        if !provider_ok {
            return Some(true);
        }
        (!self.resolved(cx).model.is_some()).then_some(false)
    }

    /// Every loaded model of the configured providers, provider by provider
    /// in catalog order: what a Routine's model is picked from.
    pub(crate) fn offered_models(&self) -> Vec<&Model> {
        let Some(providers) = self.providers.ready() else {
            return Vec::new();
        };
        offered_providers(providers)
            .into_iter()
            .filter_map(|provider| self.models.get(&provider.id)?.ready())
            .flatten()
            .collect()
    }

    /// A model's display label from the loaded catalog; `None` until that
    /// provider's catalog lands (or the id isn't in it).
    pub fn model_label(&self, provider: &ProviderId, id: &str) -> Option<&str> {
        self.models
            .get(provider)?
            .ready()?
            .iter()
            .find(|model| model.id == id)
            .map(|model| model.label.as_str())
    }

    /// The Agent this picker currently targets: the draft pick, else the
    /// selected chat's own config, else the remembered canvas pick,
    /// else the Holt Agent — an external Agent is never a silent
    /// default for an existing chat (REQ-01).
    pub(crate) fn effective_agent(&self, cx: &App) -> AgentRef {
        if let Some(agent) = &self.config.agent {
            return agent.clone();
        }
        if let Some(config) = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
        {
            return config.agent.clone();
        }
        self.defaults.agent.clone().unwrap_or_default()
    }

    /// The selected chat's config agent when it is `instance_id`.
    fn chat_agent_model(&self, cx: &App, instance_id: &str) -> Option<String> {
        let config = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())?;
        (config.agent.instance_id() == Some(instance_id)).then(|| config.model.clone())
    }

    /// The external model the picker currently resolves to: the draft's
    /// pick for this instance, else the chat's saved model for it, else
    /// the first catalog row. None while the catalog is unavailable.
    pub(crate) fn selected_agent_model(
        &self,
        cx: &App,
        instance_id: &str,
    ) -> Option<holt_proto::AgentModelView> {
        let models = self.agent_models.get(instance_id)?.ready()?;
        let picked = match &self.config.agent {
            Some(AgentRef::Antigravity { instance_id: draft }) if draft == instance_id => {
                self.config.model.clone()
            }
            _ => None,
        }
        .or_else(|| self.chat_agent_model(cx, instance_id));
        picked
            .as_deref()
            .and_then(|id| models.iter().find(|m| m.id == id).cloned())
            .or_else(|| models.first().cloned())
    }

    pub fn resolved(&self, cx: &App) -> ResolvedRunConfig {
        let agent = self.effective_agent(cx);
        if let AgentRef::Antigravity { instance_id } = &agent {
            let model = match &self.config.agent {
                Some(AgentRef::Antigravity { instance_id: draft }) if draft == instance_id => {
                    self.config.model.clone()
                }
                _ => None,
            }
            .or_else(|| self.chat_agent_model(cx, instance_id))
            .or_else(|| {
                self.selected_agent_model(cx, instance_id)
                    .map(|m| m.id.clone())
            });
            return ResolvedRunConfig {
                agent: agent.clone(),
                provider: None,
                model,
                reasoning: self.config.reasoning.or_else(|| {
                    self.state
                        .read(cx)
                        .selected_chat_row()
                        .and_then(|c| c.config.as_ref())
                        .and_then(|c| c.reasoning)
                }),
                model_options: Default::default(),
            };
        }
        ResolvedRunConfig {
            agent: AgentRef::Holt,
            provider: self.effective_provider(cx),
            model: self
                .selected_model(cx)
                .map(|m| m.id.clone())
                // No listed row is selected: fall back to the id we know.
                .or_else(|| self.unlisted_model_id(cx)),
            reasoning: self.effective_reasoning(cx),
            model_options: self.explicit_options(cx),
        }
    }

    /// The fallback for [`Self::resolved`] when no listed row is selected.
    /// An explicit pick (draft or chat config) rides even a loaded list:
    /// hiding is cosmetic, a hidden model leaves the listing only and the
    /// engine keeps resolving a configured chat's model, so a
    /// fully-hidden provider (a loaded, empty list) must not strand it.
    /// The remembered default is an offline memory — once the provider's
    /// list is loaded, a default the list does not offer is not sendable
    /// (queueing it would die at the engine's "unknown model").
    fn unlisted_model_id(&self, cx: &App) -> Option<String> {
        if let Some(id) = self.explicit_model_id(cx) {
            return Some(id.to_string());
        }
        let provider = self.effective_provider(cx)?;
        if matches!(self.models.get(&provider), Some(Loadable::Ready(_))) {
            return None;
        }
        self.effective_model_id(cx).map(str::to_string)
    }

    // ---- open/close ----

    /// The picker that's open AND interactive — `None` while one animates out.
    fn open_kind(&self) -> Option<PickerKind> {
        self.open.as_open().copied()
    }

    pub(crate) fn context_usage_open(&self) -> bool {
        self.open_kind() == Some(PickerKind::ContextUsage)
    }

    /// Feed the composer pill's width through (composer column minus its
    /// horizontal padding); set during the composer's width pass.
    pub(crate) fn set_composer_width(&mut self, width: f32) {
        self.composer_width = Some(width);
    }

    /// The open usage popover, mounted by the composer ON THE PILL: it spans
    /// the pill's width, so the pill — not the ring chip — is its anchor, and
    /// it reads as sitting directly above the composer.
    pub(crate) fn take_context_usage_overlay(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.mounted_kind() != Some(PickerKind::ContextUsage) {
            return None;
        }
        // The frame can vanish under a mounted popover — a chat switch clears
        // it (`AppState::select_chat`), and the engine watch ends on a
        // reconnect or delete. The picker closes itself on the same loss; this
        // guard covers the exit-animation frames in between, unmounting the
        // overlay rather than expecting a frame that is already gone.
        let usage = self.state.read(cx).chat_usage.clone()?;
        let closing = self.open.closing_since();
        Some(popover::anchored_menu_above_end(
            "context-usage-popover",
            self.render_context_usage_popover(usage, cx),
            closing,
        ))
    }

    pub(crate) fn note_context_usage_press(&mut self) {
        self.open
            .note_trigger_press_matching(|open| *open == PickerKind::ContextUsage);
    }

    pub(crate) fn toggle_context_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle(PickerKind::ContextUsage, window, cx);
        if self.context_usage_open() {
            let state = self.state.clone();
            cx.spawn(async move |_, cx| {
                crate::chat_usage::request_context_preview(state.downgrade(), cx).await
            })
            .detach();
        }
    }

    /// Whether any picker popover is open (shell-side: session-nav shortcuts
    /// go quiet underneath an open popover instead of yanking the session out
    /// from under it).
    pub fn is_open(&self) -> bool {
        self.open.as_open().is_some()
    }

    /// Whether any surface that owns its own Escape is up — a picker popover
    /// OR the switch-refusal dialog (whose Esc closes it WITHOUT stopping
    /// propagation, so an ancestor's raw-Escape handler must stand down).
    pub fn keyboard_overlay_open(&self) -> bool {
        self.is_open() || self.switch_dialog.is_some()
    }

    /// The picker to render: open or mid-exit.
    fn mounted_kind(&self) -> Option<PickerKind> {
        self.open.get().copied()
    }

    /// Begin the exit animation (shared by every close path).
    fn animate_close(&mut self, cx: &mut Context<Self>) {
        self.model_bar = popover::MenuScrollbarState::default();
        self.branch_create_engaged = false;
        if self.open.begin_close() {
            popover::reap_popup(cx, |pickers: &mut Self| &mut pickers.open);
        }
    }

    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.animate_close(cx);
        cx.notify();
    }

    /// Capture knob (`HOLT_OPEN_DIALOG=model`): open the combined
    /// provider/model menu programmatically.
    /// A jump-slot press while the model menu is open. The shell's session
    /// bindings (Mod+1…9) win the dispatch race — gpui runs a matched
    /// binding before any key handler — so the shell forwards the slot here
    /// instead of going quiet and eating the very chips the rows advertise
    /// (macOS field report: "cmd shortcuts do nothing in the model
    /// selector"). Returns whether the menu was open and the slot consumed.
    pub fn jump_model_slot(&mut self, slot: usize, cx: &mut Context<Self>) -> bool {
        if self.open_kind() != Some(PickerKind::ProviderModel) {
            return false;
        }
        self.activate_model_index(slot, cx);
        cx.notify();
        true
    }

    pub fn open_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_kind() != Some(PickerKind::ProviderModel) {
            self.toggle(PickerKind::ProviderModel, window, cx);
        }
    }

    fn toggle(&mut self, kind: PickerKind, window: &mut Window, cx: &mut Context<Self>) {
        // A press that found this picker open closes it — the card's
        // `on_mouse_down_out` already began the close on that same press,
        // so by click time the popup reads as closed and a plain toggle
        // would reopen it. A press while a DIFFERENT picker is open doesn't
        // count (see note_trigger_press_matching): that click switches.
        let pressed_open = self.open.take_press_was_open();
        if self.open_kind() == Some(kind) || pressed_open {
            self.animate_close(cx);
            cx.notify();
            return;
        }
        self.open.open(kind);
        // Clearing stale text emits Edited AFTER this function returns —
        // mute that one event so its reset can't clobber the highlight
        // anchored below (the no-op clear is also skipped for the same
        // reason).
        self.search_reset_muted = !self.search.read(cx).text().is_empty();
        self.search.update(cx, |input, cx| {
            input.set_placeholder(t!("pickers_dialogs.search.default"), cx);
            if !input.text().is_empty() {
                input.set_text("", cx);
            }
        });
        // Prime the model picker's rail BEFORE anchoring the highlight (the
        // visible rows depend on it): the provider catalog view when models exist —
        // t3 ModelPickerContent's initial selection — else the effective
        // provider. Locked chats stay on their own provider.
        if kind == PickerKind::ProviderModel {
            self.model_rail = ModelRail::Provider;
            self.ensure_agents(false, cx);
        }
        // The keyboard-nav highlight starts ON the selected row — row 0
        // otherwise reads as a second active row (user report).
        self.active = match kind {
            PickerKind::Checkout => match self.config.checkout {
                CheckoutKind::Local => 0,
                CheckoutKind::NewWorktree => 1,
            },
            PickerKind::Branch => self.selected_ref_index(cx),
            PickerKind::ProviderModel => self.selected_model_index(cx),
            // Pre-anchored on the current tier (the Checkout pattern).
            PickerKind::Mode => mode_index(self.effective_permission_mode(cx)),
            PickerKind::ContextUsage => 0,
            PickerKind::Space => self.selected_space_index(cx),
        };
        if kind == PickerKind::ProviderModel {
            self.model_scroll_base().set_offset(gpui::Point::default());
            self.model_scroll
                .scroll_to_item(self.active, gpui::ScrollStrategy::Nearest);
        }
        // Searchable pickers focus the filter input (it sits inside the frame,
        // so the frame's key handler still sees arrows/Enter); the rest focus
        // the frame itself for pure keyboard nav.
        match kind {
            PickerKind::Branch => {
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder(t!("pickers_dialogs.search.refs"), cx);
                });
                window.focus(&handle, cx);
            }
            PickerKind::Space => {
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder(t!("pickers_dialogs.search.projects"), cx);
                });
                window.focus(&handle, cx);
            }
            PickerKind::ProviderModel => {
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder(t!("pickers_dialogs.search.models"), cx);
                });
                window.focus(&handle, cx);
            }
            _ => window.focus(&self.focus, cx),
        }
        match kind {
            // Force: the checkout state moves under us (a send mints a
            // worktree+branch, terminals switch refs) — every open
            // revalidates, keeping stale rows visible until fresh ones land.
            PickerKind::Branch | PickerKind::Checkout => self.ensure_refs(true, cx),
            PickerKind::ProviderModel => {
                // Force: configured providers can change in Settings —
                // every open revalidates, keeping current rows visible until
                // the fresh catalog lands.
                self.ensure_providers(true, cx);
                // Revalidate models on every open instead of pinning a stale
                // catalog until the application restarts.
                self.prefetch_models(true, cx);
            }
            // Projects are already synced state — nothing to load.
            PickerKind::Space => {}
            // The mode menu renders from synced state — nothing to load.
            PickerKind::Mode => {}
            // The usage card renders from the synced WatchChatUsage frame.
            PickerKind::ContextUsage => {}
        }
        cx.notify();
    }

    fn on_search_submit(&mut self, cx: &mut Context<Self>) {
        if self.open_kind() == Some(PickerKind::Branch)
            && let Some(row) = self.filtered_ref_rows(cx).into_iter().nth(self.active)
        {
            self.pick_ref(row, cx);
        }
        if self.open_kind() == Some(PickerKind::Space)
            && let Some(space) = self.filtered_space_rows(cx).into_iter().nth(self.active)
        {
            self.pick_space(space.id, cx);
        }
        // The model search box submits the highlighted row (Enter reaches
        // here via the input's Submitted event while it holds focus).
        if self.open_kind() == Some(PickerKind::ProviderModel) {
            self.activate_model_row(cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The frame stays mounted (and possibly focused) through the exit
        // animation — keys must not drive a dying popover.
        if !self.open.is_open() {
            return;
        }
        // ⌘1…⌘9 jump-picks the Nth visible model row (t3 modelPickerKeys;
        // the chips on the rows advertise these).
        if self.open_kind() == Some(PickerKind::ProviderModel)
            && event.keystroke.modifiers.platform
            && let Ok(n) = event.keystroke.key.parse::<usize>()
            && (1..=9).contains(&n)
        {
            self.activate_model_index(n - 1, cx);
            cx.notify();
            return;
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        // An engaged create row owns Enter/Escape: Enter submits through the
        // input's Submitted event, Escape abandons the row without closing
        // the popover.
        let create_focused = self.branch_create_engaged
            && self
                .branch_create
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
        match key {
            MenuKey::Escape => {
                if create_focused {
                    self.branch_create_engaged = false;
                    window.focus(&self.focus, cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                self.animate_close(cx);
                cx.notify();
                // The key is spent — an ancestor (the composer's Esc-interrupt)
                // must not also see it.
                cx.stop_propagation();
            }
            MenuKey::Up | MenuKey::Down => {
                let delta = if key == MenuKey::Up { -1 } else { 1 };
                let count = match self.open_kind() {
                    Some(PickerKind::Branch) => self.filtered_ref_rows(cx).len().min(MAX_REF_ROWS),
                    Some(PickerKind::Checkout) => 2,
                    // Keyboard nav walks the MODEL list only; the traits
                    // chips below (reasoning ladder, model options) are
                    // mouse-only.
                    Some(PickerKind::ProviderModel) => self.model_rows_len(cx),
                    Some(PickerKind::Mode) => MODE_TIERS.len(),
                    Some(PickerKind::ContextUsage) => 0,
                    Some(PickerKind::Space) => self.filtered_space_rows(cx).len(),
                    None => 0,
                };
                let current = (self.active != NO_ACTIVE_ROW).then_some(self.active);
                self.active = popover::menu_step(current, count, delta as isize).unwrap_or(0);
                // Keep the highlighted MODEL row in view (the rows are the
                // scroll container's direct children, so indices map 1:1);
                // the traits chips below live in the pinned tray and never
                // need scrolling into view.
                if self.open_kind() == Some(PickerKind::ProviderModel)
                    && self.active < self.model_rows_len(cx)
                {
                    self.model_scroll
                        .scroll_to_item(self.active, gpui::ScrollStrategy::Nearest);
                }
                cx.notify();
            }
            MenuKey::Enter if !search_focused && !create_focused => {
                if self.open_kind() == Some(PickerKind::ProviderModel) {
                    self.activate_model_row(cx);
                } else if self.open_kind() == Some(PickerKind::Checkout) {
                    let kind = if self.active == 0 {
                        CheckoutKind::Local
                    } else {
                        CheckoutKind::NewWorktree
                    };
                    self.pick_checkout(kind, cx);
                } else if self.open_kind() == Some(PickerKind::Mode) {
                    let mode = MODE_TIERS[self.active.min(MODE_TIERS.len() - 1)];
                    self.pick_permission_mode(mode, cx);
                } else {
                    self.on_search_submit(cx);
                }
            }
            _ => {}
        }
    }

    // ---- render ----

    /// The switch-failure modal (ADR-branch-is-live-working-tree-state): inform-only — explanation, the
    /// blocking file list when the refusal carried one, and a single
    /// dismiss. No force, stash, or discard action exists anywhere.
    fn render_switch_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let Some(content) = self.switch_dialog.clone() else {
            return div().into_any_element();
        };
        let mut card = popover::dialog_card(&theme)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.switch_dialog = None;
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.switch_dialog = None;
                    cx.notify();
                }
            }))
            .child(popover::dialog_title(&theme, &content.title))
            .child(
                div()
                    .mt(px(6.0))
                    .child(popover::dialog_body(&theme, content.message.clone())),
            );
        if !content.files.is_empty() {
            card = card.child(
                div()
                    .id("switch-refusal-files")
                    .mt(px(10.0))
                    .max_h(px(180.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(crate::theme::hairline(0.08))
                    .bg(crate::theme::ink(0.04))
                    .children(content.files.iter().map(|file| {
                        div()
                            .px(px(10.0))
                            .py(px(4.0))
                            .text_size(crate::typography::ui_rems(12.0))
                            .font_family(theme.font_mono.clone())
                            .text_color(theme.text_muted.opacity(0.9))
                            .child(SharedString::from(file.clone()))
                    })),
            );
        }
        card = card.child(
            div()
                .mt(px(16.0))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_primary(&theme, &t!("pickers_dialogs.switch_dialog.got_it"))
                        .id("switch-dialog-dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.switch_dialog = None;
                            cx.notify();
                        })),
                ),
        );
        popover::modal(
            "switch-refusal-dialog",
            window.viewport_size(),
            card.into_any_element(),
        )
    }

    /// The new-session target row — the project and branch selectors rendered
    /// ABOVE the composer pill, left-aligned like the checkout toolbar (the
    /// composer footer keeps only the mode + checkout chips, and sessions show
    /// their target in the titlebar instead).
    pub fn render_target_selectors(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let closing = self.open.closing_since();
        let git = self
            .state
            .read(cx)
            .selected_space_row()
            .is_some_and(|space| space.git_detected);
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            Some(PickerKind::Space) => {
                let content = self.render_space_popover(cx);
                Some((PickerKind::Space, self.popover_frame(280.0, content, cx)))
            }
            Some(PickerKind::Branch) if git => {
                let content = self.render_branch_popover(cx);
                Some((PickerKind::Branch, self.popover_frame(320.0, content, cx)))
            }
            _ => None,
        };
        let project_label: SharedString = {
            let state = self.state.read(cx);
            state
                .selected_space_row()
                .map(|s| s.display_name().to_string())
                .unwrap_or_else(|| t!("pickers_dialogs.space.no_project").into_owned())
                .into()
        };
        let project_chip = self.footer_chip(
            PickerKind::Space,
            "picker-project",
            crate::icons::FOLDER,
            project_label,
            &theme,
            cx,
        );
        // The target's branch rides here with the project (the reference's
        // target row); the footer below the pill is left for the mode and
        // checkout chips.
        let branch_chip = git.then(|| {
            self.ensure_refs(false, cx);
            let ref_label = self.ref_label();
            self.footer_chip(
                PickerKind::Branch,
                "picker-branch",
                crate::icons::GIT_BRANCH,
                ref_label,
                &theme,
                cx,
            )
        });
        // Same left-edge geometry as the checkout toolbar under the pill
        // (`render_footer`'s row): full-width, 10px inset, chips hugging the
        // left. The row sits just above the composer pill, so the menus open
        // UPWARD.
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(10.0))
            .child(attach_overlay(
                project_chip,
                &mut overlay,
                PickerKind::Space,
                "project-popover",
                closing,
            ))
            .when_some(branch_chip, |el, chip| {
                el.child(attach_overlay(
                    chip,
                    &mut overlay,
                    PickerKind::Branch,
                    "branch-popover",
                    closing,
                ))
            })
            .into_any_element()
    }

    fn render_context_usage_popover(&self, usage: ChatUsage, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(14.0))
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(13.0))
                            .text_color(theme.text_muted)
                            .child(t!("conversation_transcript.usage.title")),
                    )
                    .child(
                        div()
                            .id("chat-usage-view-report")
                            .debug_selector(|| "chat-usage-view-report".into())
                            .text_size(crate::typography::ui_rems(12.5))
                            .text_color(theme.text_muted)
                            .cursor_pointer()
                            .hover(|style| style.text_color(theme.text))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(crate::shell::OpenContextUsageSection("".into())),
                                    cx,
                                );
                            })
                            .child(t!("conversation_transcript.usage.view_report")),
                    ),
            )
            .child(
                div()
                    .id("chat-usage-close")
                    .flex_none()
                    .size(px(20.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.element_hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close(cx);
                    }))
                    .child(
                        crate::icons::icon(crate::icons::MINUS)
                            .size(px(12.0))
                            .text_color(theme.text_muted),
                    ),
            );
        let content = div()
            .w_full()
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .text_size(crate::typography::ui_rems(12.0))
            .child(header)
            .child(crate::chat_usage::card_content(&usage, &theme));
        // The command menu spans the composer pill; the composer feeds this
        // popover its pill width. Until the first width pass lands, fall back
        // to the card's own width.
        let width = self.composer_width.unwrap_or(crate::chat_usage::CARD_WIDTH);
        self.popover_frame_flush(width, content.into_any_element(), cx)
    }

    /// The composer footer row: the persistent permission-mode shield
    /// (ADR-permission-modes-gate-mutations-no-os-sandbox) first, then the checkout-kind + branch chip when the picked
    /// (or session's) project has git. In a session the branch chip is live
    /// (ADR-branch-is-live-working-tree-state): it renders the working directory's current branch and its
    /// picker switches the chat's own folder. The project picker lives in the
    /// row above the pill ([`Self::render_target_selectors`]); sessions name
    /// their target in the titlebar. The mode control renders in BOTH empty
    /// and populated chats, git or not — the row only goes away with the
    /// composer itself.
    pub fn render_footer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        // A selected chat whose workspace row hasn't synced yet (the moment
        // right after send mints it) still renders the DRAFT footer — the
        // values are identical, so the toolbar never blinks through a
        // half-empty transitional state.
        let (space, session, change_request) = {
            let state = self.state.read(cx);
            let space = state.selected_space_row().cloned();
            let session = state
                .selected_chat
                .as_ref()
                .and_then(|_| state.selected_chat_row().cloned());
            let change_request = session
                .as_ref()
                .and_then(|chat| state.change_request_for_chat(chat).cloned());
            (space, session, change_request)
        };
        let row = || {
            // Bottom air: the container's 8px gap sits above the toolbar;
            // bleeding 2 of the container's 16px bottom padding (mb -2)
            // leaves 14 below — the prototype's `padding: 0 16px 14px`
            // composer-wrap rhythm (more air below than above: the window
            // edge needs more room than the pill does).
            // `w_full` is load-bearing: without it the canvas layout sizes
            // the row to CONTENT, and the left cluster's flex_1 (basis 0)
            // collapsed to zero width — both clusters painted from the same
            // origin, chips overlapping (user report).
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(10.0))
                .mb(px(-2.0))
        };

        if let Some(chat) = &session {
            // A live session: the branch chip is the same interactive pick
            // the draft renders (ADR-branch-is-live-working-tree-state) — it shows the working
            // directory's live current branch, and a pick safe-switches the
            // chat's own folder immediately (mid-Turn included). The
            // checkout-kind label stays display-only here; its "New
            // worktree" option is a draft-only affordance. Both are git-only;
            // the mode chip leads the row either way.
            let closing = self.open.closing_since();
            let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
                Some(PickerKind::Branch) => {
                    let content = self.render_branch_popover(cx);
                    Some((PickerKind::Branch, self.popover_frame(320.0, content, cx)))
                }
                Some(PickerKind::Mode) => {
                    let content = self.render_mode_popover(cx);
                    Some((PickerKind::Mode, self.popover_frame(300.0, content, cx)))
                }
                // ContextUsage mounts on the composer pill, not here.
                _ => None,
            };
            let mode_chip = self.mode_chip(&theme, cx);
            let mut left = div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .child(attach_overlay(
                    mode_chip,
                    &mut overlay,
                    PickerKind::Mode,
                    "mode-popover",
                    closing,
                ));
            // Mirrors the draft chips: mode + checkout hug the left edge, ref
            // the right.
            let mut right = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .min_w_0()
                .when_some(change_request, |el, summary| {
                    el.child(crate::change_requests::pull_request_badge(
                        "composer-pull-request".into(),
                        summary,
                        crate::change_requests::ChangeRequestBadgeSurface::Composer,
                        &theme,
                    ))
                });
            // The context ring sits immediately left of the branch chip,
            // and on its own when the space has no git (no branch chip to
            // lead). A frame the engine has not published yet renders
            // nothing rather than an empty ring. The popover itself mounts
            // on the composer pill (see `take_context_usage_overlay`) — it
            // spans the pill, so the pill is its anchor.
            let usage = self.state.read(cx).chat_usage.clone();
            let usage_ring = crate::chat_usage::ring(
                usage.as_ref(),
                self.context_usage_open(),
                &theme,
                &cx.entity(),
            );
            if let Some(space) = space.as_ref().filter(|s| s.git_detected) {
                // One rule for the kind icon and its label (ADR-branch-is-live-working-tree-state).
                let is_worktree = logic::session_runs_in_worktree(&space.path, chat.cwd.as_deref());
                let icon_path = if is_worktree {
                    crate::icons::FOLDER_WITH_FILES
                } else {
                    crate::icons::FOLDER
                };
                let kind_label = logic::session_checkout_label(&space.path, chat.cwd.as_deref());
                // Refs feed the live label — eager + idempotent, keyed to the
                // chat's own working directory.
                self.ensure_refs(false, cx);
                let branch_label = logic::session_branch_label(
                    self.live_current_branch().as_deref(),
                    chat.branch.as_deref(),
                );
                let ref_chip = self.footer_chip(
                    PickerKind::Branch,
                    "picker-branch-session",
                    crate::icons::GIT_BRANCH,
                    SharedString::from(branch_label),
                    &theme,
                    cx,
                );
                left = left.child(Self::footer_label(
                    icon_path,
                    SharedString::from(kind_label),
                    &theme,
                ));
                right = right.children(usage_ring).child(attach_overlay_end(
                    ref_chip,
                    &mut overlay,
                    PickerKind::Branch,
                    "branch-popover-session",
                    closing,
                ));
            } else {
                right = right.children(usage_ring);
            }
            return Some(row().child(left).child(right).into_any_element());
        }

        // New-session draft: the mode chip leads, then the checkout chip when
        // the project has git. The project and branch pickers live in the row
        // above the pill (`render_target_selectors`). Non-git projects still
        // get the row — the mode control is persistent.
        let git = space.as_ref().is_some_and(|s| s.git_detected);
        let closing = self.open.closing_since();
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            Some(PickerKind::Checkout) if git => {
                let content = self.render_checkout_popover(cx);
                Some((PickerKind::Checkout, self.popover_frame(224.0, content, cx)))
            }
            Some(PickerKind::Mode) => {
                let content = self.render_mode_popover(cx);
                Some((PickerKind::Mode, self.popover_frame(300.0, content, cx)))
            }
            // The Space and Branch popovers mount on the target row above the
            // pill (`render_target_selectors`), not here.
            _ => None,
        };
        let mode_chip = self.mode_chip(&theme, cx);
        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .child(attach_overlay(
                mode_chip,
                &mut overlay,
                PickerKind::Mode,
                "mode-popover",
                closing,
            ));
        if git {
            let kind_icon = match self.config.checkout {
                CheckoutKind::Local => crate::icons::FOLDER,
                CheckoutKind::NewWorktree => crate::icons::FOLDER_WITH_FILES,
            };
            let kind_chip = self.footer_chip(
                PickerKind::Checkout,
                "picker-checkout",
                kind_icon,
                SharedString::from(self.checkout_label()),
                &theme,
                cx,
            );
            left = left.child(attach_overlay(
                kind_chip,
                &mut overlay,
                PickerKind::Checkout,
                "checkout-popover",
                closing,
            ));
        }
        // The branch chip moved to the target row above the pill.
        Some(row().child(left).into_any_element())
    }
}

impl Render for Pickers {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        // A HOLT_OPEN_PICKER popover never went through `toggle`, so claim
        // its keyboard focus here (re-claim until it sticks — the shell's
        // first-paint fallback focuses the composer after our first render).
        if self.boot_focus_pending {
            match self.open_kind() {
                Some(PickerKind::Branch) => {
                    self.search.update(cx, |input, cx| {
                        input.set_placeholder(t!("pickers_dialogs.search.refs"), cx);
                    });
                    let handle = self.search.read(cx).focus_handle(cx);
                    if handle.is_focused(window) {
                        self.boot_focus_pending = false;
                    } else {
                        window.focus(&handle, cx);
                    }
                }
                Some(_) => {
                    if self.focus.is_focused(window) {
                        self.boot_focus_pending = false;
                    } else {
                        window.focus(&self.focus, cx);
                    }
                }
                None => self.boot_focus_pending = false,
            }
        }

        // Eager-load the provider catalog + every offered provider's models so
        // the chip reads "Fable 5" (a concrete pick) before any popover
        // opens, and rail switches inside the picker are instant.
        self.ensure_providers(false, cx);
        self.prefetch_models(false, cx);
        // The canvas mode chip's fallback: the engine's sticky new-chat
        // default (ADR-permission-modes-gate-mutations-no-os-sandbox) — idempotent, one fetch per engine attach.
        self.ensure_mode_default(cx);
        // A popover opened data-side (HOLT_OPEN_PICKER) never went through
        // `toggle`, so kick its loads here (all ensure_* are idempotent).
        if matches!(
            self.open_kind(),
            Some(PickerKind::Branch) | Some(PickerKind::Checkout)
        ) && matches!(self.refs, Loadable::Idle)
        {
            self.ensure_refs(false, cx);
        }
        // Chip shows the model's display name alone (holt `modelText`); the
        // provider reads from the brand mark beside it. Never "Default model":
        // before the catalog lands the remembered label (or the configured id)
        // names the pick; the loaded list then resolves it to a concrete row.
        // No-provider state: nothing runnable resolved (and the catalog is
        // loaded, so that's a conclusion, not a loading gap) — the chip says
        // so instead of wearing a provider mark that cannot run.
        let no_providers = self.no_providers_available() && self.effective_provider(cx).is_none();
        let model_label: SharedString = if no_providers {
            SharedString::from(t!("pickers_dialogs.provider_model.configure_provider"))
        } else {
            let loaded = self.selected_model(cx).map(|m| m.label.clone());
            let label = loaded.or_else(|| {
                // Mirror `unlisted_model_id`: an explicit pick stays named
                // even when the loaded list hides it (hiding is cosmetic),
                // the remembered default names the chip only while the
                // list has not loaded, and a loaded-and-empty provider
                // with no pick wears its provider mark alone instead of
                // naming a model it cannot send.
                if let Some(id) = self.explicit_model_id(cx) {
                    return Some(
                        self.effective_provider(cx)
                            .and_then(|provider| self.defaults.model_for(provider.as_str()))
                            .filter(|m| m.id == id)
                            .map(|m| m.label.clone())
                            .or_else(|| self.defaults.label_for(id).map(str::to_string))
                            .unwrap_or_else(|| id.to_string()),
                    );
                }
                let provider = self.effective_provider(cx)?;
                if matches!(self.models.get(&provider), Some(Loadable::Ready(_))) {
                    return None;
                }
                self.defaults
                    .model_for(provider.as_str())
                    .map(|m| m.label.clone())
            });
            label.map(SharedString::from).unwrap_or_default()
        };
        let catalog_loading = matches!(self.providers, Loadable::Idle | Loadable::Loading);
        let models_loading = self.effective_provider(cx).is_some_and(|provider| {
            !matches!(
                self.models.get(&provider),
                Some(Loadable::Ready(_)) | Some(Loadable::Error(_))
            )
        });
        // Provider unknown while the catalog resolves: the pixel-glyph loader
        // instead of guessing a brand mark.
        let chip_icon_loading =
            self.effective_provider(cx).is_none() && !no_providers && catalog_loading;
        // Provider known but nothing names the model yet (fresh install, no
        // remembered pick): a ghost label instead of a bare icon.
        let chip_label_loading =
            !no_providers && model_label.is_empty() && (catalog_loading || models_loading);
        let provider_icon: crate::provider_logos::BrandMark = match self.effective_provider(cx) {
            Some(provider) => provider_brand_icon(&provider)
                .unwrap_or_else(|| crate::provider_logos::BrandMark::icon(crate::icons::BOT)),
            None if no_providers => crate::provider_logos::BrandMark::icon(crate::icons::TERMINAL),
            None => crate::provider_logos::BrandMark::icon(crate::icons::BOT),
        };
        let explicit_options = self.explicit_options(cx);
        let traits_set = traits_summary(
            self.selected_model(cx),
            self.effective_reasoning(cx),
            &explicit_options,
        );
        let traits_active = traits_customized(
            self.selected_model(cx),
            self.effective_reasoning(cx),
            &self.trait_ladder(cx),
            &explicit_options,
        );
        // Render the open popover's body first (mutable borrow), then the
        // chips. Branch/Checkout render in the composer FOOTER row (see
        // `render_footer`), not here.
        let closing = self.open.closing_since();
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            // Footer- and target-row pickers — their popovers mount there.
            Some(PickerKind::Branch)
            | Some(PickerKind::Checkout)
            | Some(PickerKind::Mode)
            | Some(PickerKind::ContextUsage)
            | Some(PickerKind::Space) => None,
            Some(PickerKind::ProviderModel) => {
                let content = self.render_provider_model_popover(cx);
                Some((
                    PickerKind::ProviderModel,
                    // Compact single-provider pane (t3 ModelPickerContent
                    // shrunk to its tabbed layout).
                    self.popover_frame_flush(304.0, content, cx),
                ))
            }
            None => None,
        };

        // Left cluster: empty — the project picker lives in the row above
        // the pill (`render_target_selectors`).
        // Right cluster: agent+model and traits — the composer appends
        // attach + send after this element (holt composer-actions.tsx
        // arrangement).
        let left = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .gap(px(4.0));
        // ONE chip for the whole run identity (user request): brand icon +
        // model name, then the joined traits summary ("Medium", "High · 1M ·
        // Fast", "Agent · Balance") as the chip's muted second tone — the
        // run's configuration reads without opening anything, and the suffix
        // brightens only when something departs from its default. No suffix
        // when the model has neither a ladder nor options (e.g. Hermes).
        let chip_suffix = traits_set.map(|summary| {
            (
                SharedString::from(summary),
                traits_active.then(|| theme.text.opacity(0.85)),
            )
        });
        let model_chip = self.trigger_chip(
            PickerKind::ProviderModel,
            model_label,
            true,
            Some(provider_icon),
            chip_icon_loading,
            chip_label_loading,
            chip_suffix,
            no_providers,
            &theme,
            cx,
        );
        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(4.0))
            // End-anchored: the menu's right edge sits flush with the chip's
            // right edge (user request), same as the footer's ref popover.
            .child(attach_overlay_end(
                model_chip,
                &mut overlay,
                PickerKind::ProviderModel,
                "model-popover",
                closing,
            ));
        // The switch-failure modal rides this entity wherever the composer
        // mounts it (deferred + priority: it floats above all session
        // chrome); an empty div when the dialog is down.
        let switch_dialog = if self.switch_dialog.is_some() {
            self.render_switch_dialog(window, cx)
        } else {
            div().into_any_element()
        };
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(Theme::SPACE_SM))
            // GPUI dispatches this captured stream while the thumb is dragged,
            // including when the pointer has left the model popover.
            .on_drag_move(cx.listener(Self::on_model_scrollbar_drag_move))
            .child(left)
            .child(right)
            // Out-of-flow wrapper: the modal positions itself at window
            // coordinates (anchored Window mode), but an in-flow child here
            // is justify_between's third item — which centers the model chip
            // in the pill instead of pinning it to the right edge.
            .child(div().absolute().child(switch_dialog))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_proto::{Chat, ChatConfig, ChatScope, ProviderVariant, TitleSource};

    fn chat_on(provider: &str, model: &str) -> Chat {
        Chat {
            id: "c1".into(),
            device_id: "dev".into(),
            title: None,
            title_source: TitleSource::default(),
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: Some("/project".into()),
            branch: None,
            checkout_id: None,
            source_context: None,
            config: Some(ChatConfig {
                agent: holt_proto::AgentRef::Holt,
                provider: Some(ProviderId(provider.into())),
                model: model.into(),
                reasoning: None,
                model_options: Default::default(),
                permission_mode: PermissionMode::default(),
                scope: ChatScope::default(),
            }),
            last_message_preview: None,
            last_message_at: None,
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            space_id: Some("space".into()),
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            worktree: None,
            provider_mode: false,
            routine_run: None,
            goal: None,
        }
    }

    /// A configured provider row shaped the way the engine serves it: one
    /// concrete variant under the organization row.
    fn provider_row(id: &str) -> Provider {
        Provider {
            id: ProviderId(id.into()),
            name: id.into(),
            abbreviation: id[..2].to_ascii_uppercase(),
            configured: true,
            variants: vec![ProviderVariant {
                id: ProviderId(id.into()),
                name: id.into(),
                configured: true,
                base_url: None,
                api: None,
            }],
            custom: false,
            logo: None,
        }
    }

    fn model_row(id: &str, label: &str) -> Model {
        Model {
            id: id.to_string(),
            provider: ProviderId(id.split('/').next().unwrap_or(id).into()),
            label: label.to_string(),
            description: None,
            reasoning_levels: Vec::new(),
            default_reasoning: None,
            options: Vec::new(),
            custom: false,
            context_window: None,
            image_capability: holt_proto::ImageCapability::Unknown,
            max_output_tokens: None,
            cost: None,
        }
    }

    /// The provider-switch regression (user report 2026-10-14): an existing
    /// chat whose provider tab was switched to a provider with a loaded and
    /// EMPTY model list queued `provider: ollama, model:
    /// zai-coding-cn/glm-5.3-flash` — the draft provider paired with the
    /// chat config's model — and the run died at the engine's
    /// "provider and model do not match".
    #[gpui::test]
    fn resolved_never_pairs_a_provider_with_another_providers_model(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let state = cx.new(|_| AppState::new());
        state.update(cx, |s, _| {
            s.chats
                .push(chat_on("zai-coding-cn", "zai-coding-cn/glm-5.3-flash"));
            s.selected_chat = Some("c1".into());
        });
        let pickers = cx.new(|cx| Pickers::new(state.clone(), cx));

        pickers.update(cx, |this, cx| {
            this.providers =
                Loadable::Ready(vec![provider_row("zai-coding-cn"), provider_row("ollama")]);
            this.models.insert(
                ProviderId("zai-coding-cn".into()),
                Loadable::Ready(vec![model_row(
                    "zai-coding-cn/glm-5.3-flash",
                    "GLM-5.3-Flash",
                )]),
            );
            // Ollama exists but carries no model records: an empty LOADED
            // list, exactly the report.
            this.models
                .insert(ProviderId("ollama".into()), Loadable::Ready(Vec::new()));
            // The remembered ollama pick is provider-consistent but absent
            // from that empty list.
            this.defaults.remember_model(
                "ollama".into(),
                "ollama/qwen3.5:0.8b".into(),
                "Qwen3.5 0.8B".into(),
            );

            // Without a draft provider pick the chat's own pair resolves.
            let resolved = this.resolved(cx);
            assert_eq!(
                resolved.provider.as_ref().map(|p| p.as_str()),
                Some("zai-coding-cn")
            );
            assert_eq!(
                resolved.model.as_deref(),
                Some("zai-coding-cn/glm-5.3-flash")
            );
            assert!(this.can_send(cx));

            // The report's state: the Ollama tab picked on the existing chat.
            this.config.provider = Some(ProviderId("ollama".into()));
            // The foreign chat id is dropped; the provider's remembered
            // model stands in as the effective id.
            assert_eq!(this.effective_model_id(cx), Some("ollama/qwen3.5:0.8b"));
            // But nothing is sendable against a loaded empty list: the
            // chat's id is foreign and a remembered default is only an
            // offline memory — no cross-provider pair, no queue entry that
            // dies at resolution.
            let resolved = this.resolved(cx);
            assert_eq!(
                resolved.provider.as_ref().map(|p| p.as_str()),
                Some("ollama")
            );
            assert_eq!(
                resolved.model, None,
                "no explicit pick is sendable and the remembered default is offline-only"
            );
            assert!(!this.can_send(cx));

            // Offline fallback intact: with the list not loaded the id we
            // know still rides the request.
            this.models
                .insert(ProviderId("ollama".into()), Loadable::Loading);
            let resolved = this.resolved(cx);
            assert_eq!(resolved.model.as_deref(), Some("ollama/qwen3.5:0.8b"));
            assert!(this.can_send(cx));
        });
    }

    /// The hidden-model contract (provider-transport: "hiding is cosmetic —
    /// a hidden model leaves listings only; resolution keeps working so a
    /// configured chat never breaks"): a provider whose every model is
    /// hidden lists as empty, and the configured chat must still send on
    /// its own model id.
    #[gpui::test]
    fn a_fully_hidden_provider_keeps_a_configured_chat_sendable(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let state = cx.new(|_| AppState::new());
        state.update(cx, |s, _| {
            s.chats
                .push(chat_on("zai-coding-cn", "zai-coding-cn/glm-5.3-flash"));
            s.selected_chat = Some("c1".into());
        });
        let pickers = cx.new(|cx| Pickers::new(state.clone(), cx));

        pickers.update(cx, |this, cx| {
            this.providers = Loadable::Ready(vec![provider_row("zai-coding-cn")]);
            // Every model hidden: the listing arrives loaded and empty.
            this.models.insert(
                ProviderId("zai-coding-cn".into()),
                Loadable::Ready(Vec::new()),
            );
            let resolved = this.resolved(cx);
            assert_eq!(
                resolved.provider.as_ref().map(|p| p.as_str()),
                Some("zai-coding-cn")
            );
            assert_eq!(
                resolved.model.as_deref(),
                Some("zai-coding-cn/glm-5.3-flash"),
                "the chat's configured id stays sendable — hiding is cosmetic"
            );
            assert!(this.can_send(cx));
            // The persisted config round-trips the same pair.
            let config = resolved.chat_config().expect("a sendable chat config");
            assert_eq!(config.provider.as_ref().unwrap().as_str(), "zai-coding-cn");
            assert_eq!(config.model, "zai-coding-cn/glm-5.3-flash");
        });
    }
}
