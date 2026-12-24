mod connect;

use connect::Connection;
#[cfg(test)]
pub(super) use connect::trusted;
use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, Context, Entity, Focusable as _, IntoElement, SharedString, Subscription, Task,
    Window, div, img, prelude::*, px,
};
use holt_rpc::{
    RpcErrorCode,
    mcp::{
        Category, InstallationView, McpServerTarget, PresetError, PresetMethod, PresetRepairHint,
        PresetSettings, PresetStatus, PresetView, UpdateMcpPreset,
    },
    methods,
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{McpPage, RemoveConfirm, action, tab_navigation, widgets};
use crate::{
    composer::{ComposerInput, ComposerInputEvent},
    i18n::t,
    icons, loaders, popover,
    theme::Theme,
};

/// Which row owns the one open `···` menu. A preset id and a manual name
/// can collide (a manual server squatting a preset's name reports
/// `nameConflict`), so the two are distinct variants. One menu is ever
/// mounted; the popup state rides beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MenuOwner {
    Preset(String),
    Manual(String),
}

impl MenuOwner {
    /// The element-id key: namespaced so a manual server and a preset can
    /// never share a selector.
    fn key(&self) -> String {
        match self {
            MenuOwner::Preset(id) => format!("preset-{id}"),
            MenuOwner::Manual(name) => format!("manual-{name}"),
        }
    }
}

pub(super) type RowMenu = popover::Popup<MenuOwner>;

/// The Manage-tools dialog: which installation's tool list it shows, plus
/// its focus plumbing. The list itself stays in the row (`names`/`draft`).
pub(super) struct ManageDialog {
    pub(super) id: String,
    focus: gpui::FocusHandle,
    focus_pending: bool,
}

pub(super) struct Presets {
    pub(super) catalog: Option<PresetSettings>,
    rows: BTreeMap<String, Row>,
    serial: u64,
    pub(super) read_failed: bool,
    /// The one open `···` menu: its owner key plus the popup state (open,
    /// or playing the exit animation).
    pub(super) menu: RowMenu,
    pub(super) search: Entity<ComposerInput>,
    _search_events: Subscription,
    #[cfg(test)]
    pub(super) opened: Vec<String>,
}

impl Presets {
    pub(super) fn new(cx: &mut Context<McpPage>) -> Self {
        let search = cx.new(|cx| {
            let input =
                ComposerInput::new(t!("settings_providers_usage.mcp.search_placeholder"), cx);
            let _ = input.focus_handle(cx).tab_stop(true);
            input
        });
        let search_events = cx.subscribe(&search, |_, _, event: &ComposerInputEvent, cx| {
            if matches!(event, ComposerInputEvent::Edited) {
                cx.notify();
            }
        });
        Self {
            catalog: None,
            rows: BTreeMap::new(),
            serial: 0,
            read_failed: false,
            menu: RowMenu::default(),
            search,
            _search_events: search_events,
            #[cfg(test)]
            opened: Vec::new(),
        }
    }
}

struct Row {
    connection: Connection,
    focus: gpui::FocusHandle,
    names: Option<Vec<String>>,
    draft: Option<BTreeSet<String>>,
    error: Option<PresetError>,
    request: Option<(u64, Operation, Task<()>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Connect(PresetMethod),
    Toggle,
    Test,
    Manage,
    Save,
    ReadOnly,
    Remove,
}

fn installation<'a>(
    settings: &'a Option<PresetSettings>,
    id: &str,
) -> Option<&'a InstallationView> {
    settings
        .as_ref()?
        .presets
        .iter()
        .find(|p| p.id == id)?
        .installation
        .as_ref()
}

/// The row's display name: Figma's localized one, or the catalog's.
fn display_name(preset: &PresetView) -> String {
    if preset.id == "figma" {
        t!("settings_providers_usage.mcp.figma_name").into_owned()
    } else {
        preset.display_name.clone()
    }
}

fn menu_row_button(
    theme: &Theme,
    owner: &MenuOwner,
    slug: &str,
    active: bool,
    leading: AnyElement,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let key = owner.key();
    let fade = format!("mcp-menu-{key}-{slug}");
    let selector = format!("mcp-menu-{key}-{slug}");
    let destructive = slug == "remove";
    popover::menu_row(theme, active, fade)
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .when(destructive, |row| row.text_color(theme.danger))
        .child(leading)
        .child(label.into())
}

/// One action row of the row menus, in the routines card menu's shape.
/// The Remove slug carries the destructive tone, matching it.
fn menu_item(
    theme: &Theme,
    owner: &MenuOwner,
    slug: &str,
    icon_path: &'static str,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let icon_tone = if slug == "remove" {
        theme.danger.opacity(0.8)
    } else {
        theme.text_muted
    };
    menu_row_button(
        theme,
        owner,
        slug,
        false,
        icons::icon(icon_path)
            .size(px(14.0))
            .text_color(icon_tone)
            .into_any_element(),
        label,
    )
}

impl Presets {
    pub(super) fn installation(&self, id: &str) -> Option<&InstallationView> {
        installation(&self.catalog, id)
    }

    pub(super) fn apply(&mut self, value: &Value) {
        self.read_failed = false;
        let catalog = value.get("presets").map(|_| {
            PresetSettings::deserialize(value).unwrap_or(PresetSettings {
                presets: Vec::new(),
                preset_error: Some(PresetError::StoreInvalid),
            })
        });
        let previous = std::mem::replace(&mut self.catalog, catalog);
        self.rows.retain(|id, row| {
            let Some(preset) = self
                .catalog
                .as_mut()
                .and_then(|c| c.presets.iter_mut().find(|p| p.id == *id))
            else {
                return false;
            };
            let old = installation(&previous, id);
            let new = preset.installation.as_mut();
            let changed =
                old.map(|r| r.installation_id) != new.as_deref().map(|r| r.installation_id);
            if let Connection::Refreshing(count) = row.connection {
                if let Some(count) = count {
                    if changed && let Some(record) = new {
                        record.tool_count.get_or_insert(count);
                        return false;
                    }
                    row.error = Some(PresetError::StaleInstallation);
                }
                row.connection = Connection::Idle;
            }
            if changed || preset.status == PresetStatus::NameConflict {
                return false;
            }
            let (Some(old), Some(new)) = (old, new) else {
                return true;
            };
            // Keep only the user's changes over a refresh of the same installation.
            if let Some(draft) = &mut row.draft {
                for name in &new.disabled_tools {
                    if !old.disabled_tools.contains(name) {
                        draft.insert(name.clone());
                    }
                }
                for name in &old.disabled_tools {
                    if !new.disabled_tools.contains(name) {
                        draft.remove(name);
                    }
                }
            }
            true
        });
    }
}

impl McpPage {
    pub(super) fn preset_request(
        &mut self,
        id: &str,
        expected: Uuid,
        op: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self
            .presets
            .installation(id)
            .filter(|r| r.installation_id == expected)
            .cloned()
        else {
            return;
        };
        let Some(row) = self.presets.rows.get_mut(id) else {
            return;
        };
        if row.request.is_some() || row.connecting() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            row.error = Some(PresetError::ConnectionFailed);
            self.fail(error_text(PresetError::ConnectionFailed), cx);
            return;
        };
        let target = McpServerTarget::Preset {
            preset_id: id.to_owned(),
            expected_installation_id: expected,
        };
        let (method, params) = match op {
            Operation::Connect(_) => return,
            Operation::Test | Operation::Manage => {
                row.names = None;
                row.draft = None;
                (methods::TEST_MCP_SERVER, serde_json::json!(target))
            }
            Operation::Remove => (methods::REMOVE_MCP_SERVER, serde_json::json!(target)),
            Operation::Toggle | Operation::Save | Operation::ReadOnly => {
                let disabled_tools = if op == Operation::Save {
                    let Some(draft) = &row.draft else { return };
                    Some(draft.iter().cloned().collect())
                } else {
                    None
                };
                (
                    methods::UPDATE_MCP_PRESET,
                    serde_json::json!(UpdateMcpPreset {
                        preset_id: id.to_owned(),
                        expected_installation_id: expected,
                        enabled: (op == Operation::Toggle).then_some(!record.enabled),
                        disabled_tools,
                        read_only: (op == Operation::ReadOnly)
                            .then(|| !record.read_only.unwrap_or(true)),
                    }),
                )
            }
        };
        // Busy and editor states replace the initiating button. Keep Tab
        // navigation inside the row when its controls change.
        window.focus(
            if op == Operation::Remove {
                &self.focus
            } else {
                &row.focus
            },
            cx,
        );
        self.presets.serial += 1;
        let serial = self.presets.serial;
        row.error = None;
        row.connection = Connection::Idle;
        let id = id.to_owned();
        let task = cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            this.update(cx, |page, cx| {
                if page
                    .presets
                    .installation(&id)
                    .is_none_or(|r| r.installation_id != expected)
                {
                    return;
                }
                let Some(row) = page.presets.rows.get_mut(&id) else {
                    return;
                };
                if row
                    .request
                    .as_ref()
                    .is_none_or(|(token, _, _)| *token != serial)
                {
                    return;
                }
                row.request = None;
                let result = result
                    .map_err(|err| {
                        if err.code() == Some(RpcErrorCode::StaleInstallation) {
                            PresetError::StaleInstallation
                        } else if matches!(op, Operation::Test | Operation::Manage) {
                            PresetError::ConnectionFailed
                        } else {
                            PresetError::SaveFailed
                        }
                    })
                    .and_then(|value| page.finish_preset(&id, expected, op, value));
                if let Err(error) = result {
                    if let Some(row) = page.presets.rows.get_mut(&id) {
                        row.error = Some(error);
                    }
                    // Failures report through the shell's toast stack; the
                    // row itself never grows an error line.
                    page.fail(error_text(error), cx);
                    // A failed fetch leaves the Manage dialog nothing to
                    // show; it goes with the toast. A failed Save keeps it
                    // open — the draft survives for a retry.
                    if op == Operation::Manage {
                        page.manage = None;
                    }
                    if matches!(
                        error,
                        PresetError::StaleInstallation
                            | PresetError::NameConflict
                            | PresetError::AuthDenied
                            | PresetError::AuthExpired
                            | PresetError::RefreshSaveFailed
                    ) {
                        page.load(cx);
                    }
                } else if op == Operation::Test {
                    // The row's own count line refreshes with the probe;
                    // the toast is the moment's confirmation.
                    let count = page
                        .presets
                        .installation(&id)
                        .and_then(|r| r.tool_count)
                        .unwrap_or(0);
                    page.pass(
                        t!("settings_providers_usage.mcp.tools_count", count = count),
                        cx,
                    );
                } else if op == Operation::Save {
                    page.manage = None;
                }
                if page.presets.refreshing()
                    && matches!(
                        op,
                        Operation::Toggle
                            | Operation::Save
                            | Operation::Remove
                            | Operation::ReadOnly
                    )
                {
                    page.load(cx);
                }
                cx.notify();
            })
            .ok();
        });
        row.request = Some((serial, op, task));
        cx.notify();
    }

    fn finish_preset(
        &mut self,
        id: &str,
        expected: Uuid,
        op: Operation,
        value: Value,
    ) -> Result<(), PresetError> {
        let preset = self
            .presets
            .catalog
            .as_mut()
            .and_then(|catalog| catalog.presets.iter_mut().find(|p| p.id == id))
            .ok_or(PresetError::StaleInstallation)?;
        let row = self
            .presets
            .rows
            .get_mut(id)
            .ok_or(PresetError::StaleInstallation)?;
        if matches!(op, Operation::Test | Operation::Manage) {
            if value["status"] != "ok" {
                return Err(serde_json::from_value(value["errorCode"].clone())
                    .unwrap_or(PresetError::ConnectionFailed));
            }
            let names: Vec<String> = serde_json::from_value(value["toolNames"].clone())
                .map_err(|_| PresetError::InvalidToolName)?;
            let record = preset
                .installation
                .as_mut()
                .ok_or(PresetError::StaleInstallation)?;
            record.tool_count = Some(names.len());
            row.names = Some(names);
            if op == Operation::Manage {
                row.draft = Some(record.disabled_tools.iter().cloned().collect());
            }
        } else {
            let settings: PresetSettings =
                serde_json::from_value(value).map_err(|_| PresetError::SaveFailed)?;
            let next = settings
                .presets
                .into_iter()
                .find(|p| p.id == id)
                .ok_or(PresetError::StaleInstallation)?;
            if next.installation.as_ref().map(|r| r.installation_id)
                != (op != Operation::Remove).then_some(expected)
            {
                return Err(PresetError::StaleInstallation);
            }
            self.revision += 1;
            *preset = next;
            row.draft = None;
            if op == Operation::ReadOnly {
                row.names = None;
            }
            if op == Operation::Remove {
                self.presets.rows.remove(id);
            }
        }
        Ok(())
    }
}

fn mark(id: &str) -> &'static str {
    match id {
        "github" => "mcp/github.svg",
        "playwright" => "mcp/playwright.svg",
        "grep" => "mcp/grep.png",
        "chrome-devtools" => "mcp/chrome-devtools.png",
        "postman" => "mcp/postman.png",
        "context7" => "mcp/context7.png",
        "deepwiki" => "mcp/deepwiki.png",
        "openai-docs" => "mcp/openai-docs.svg",
        "microsoft-learn" => "mcp/microsoft-learn.svg",
        "aws-knowledge" => "mcp/aws-knowledge.svg",
        "hugging-face" => "mcp/hugging-face.svg",
        "firecrawl" => "mcp/firecrawl.svg",
        "supabase" => "mcp/supabase.png",
        "neon" => "mcp/neon.png",
        "sentry" => "mcp/sentry.png",
        "cloudflare" => "mcp/cloudflare.svg",
        "figma" => "mcp/figma.svg",
        "linear" => "mcp/linear.png",
        "notion" => "mcp/notion.svg",
        _ => icons::CUBE,
    }
}

fn logo(id: &str, theme: &Theme) -> AnyElement {
    let path = mark(id);
    let art = if matches!(
        path,
        icons::CUBE
            | "mcp/github.svg"
            | "mcp/openai-docs.svg"
            | "mcp/aws-knowledge.svg"
            | "mcp/notion.svg"
    ) {
        icons::icon(path)
            .size(px(22.))
            .text_color(theme.text)
            .into_any_element()
    } else {
        img(path).size(px(24.)).rounded(px(5.)).into_any_element()
    };
    widgets::card_tile(theme, art).into_any_element()
}

const CATEGORIES: [Category; 5] = [
    Category::Development,
    Category::Docs,
    Category::Database,
    Category::Deployment,
    Category::Collaboration,
];

fn category_slug(category: Category) -> &'static str {
    match category {
        Category::Development => "development",
        Category::Docs => "docs",
        Category::Database => "database",
        Category::Deployment => "deployment",
        Category::Collaboration => "collaboration",
    }
}

fn category_label(category: Category) -> SharedString {
    match category {
        Category::Development => t!("settings_providers_usage.mcp.category_development"),
        Category::Docs => t!("settings_providers_usage.mcp.category_docs"),
        Category::Database => t!("settings_providers_usage.mcp.category_database"),
        Category::Deployment => t!("settings_providers_usage.mcp.category_deployment"),
        Category::Collaboration => t!("settings_providers_usage.mcp.category_collaboration"),
    }
    .into()
}

fn matches(preset: &PresetView, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let needle = query.to_lowercase();
    display_name(preset).to_lowercase().contains(&needle)
        || summary(&preset.id).to_lowercase().contains(&needle)
}

/// A group of rows separated by hairlines.
fn grouped_card(
    theme: &Theme,
    name: impl Into<String>,
    top: gpui::Pixels,
    rows: Vec<AnyElement>,
) -> gpui::Div {
    let name = name.into();
    let selector_name = name.clone();
    let mut card = widgets::settings_card(theme)
        .mt(top)
        .debug_selector(move || selector_name.clone());
    for (index, row) in rows.into_iter().enumerate() {
        if index > 0 {
            let selector = format!("{name}-divider-{}", index - 1);
            card =
                card.child(widgets::card_divider(theme).debug_selector(move || selector.clone()));
        }
        card = card.child(row);
    }
    card
}

fn error_text(code: PresetError) -> SharedString {
    preset_error_text(code, None)
}

fn preset_error_text(code: PresetError, node_min: Option<&str>) -> SharedString {
    use PresetError::*;
    match code {
        StoreTooNew => t!("settings_providers_usage.mcp.store_new"),
        StoreInvalid | StoreUnreadable => t!("settings_providers_usage.mcp.store_error"),
        AuthDenied | AuthExpired => t!("settings_providers_usage.mcp.denied"),
        PermissionDenied => t!("settings_providers_usage.mcp.permission"),
        OrganizationRestricted => t!("settings_providers_usage.mcp.org"),
        SaveFailed => t!("settings_providers_usage.mcp.save_failed"),
        RefreshSaveFailed => t!("settings_providers_usage.mcp.rotation_failed"),
        InvalidToolName => t!("settings_providers_usage.mcp.invalid_tools"),
        NoTools => t!("settings_providers_usage.mcp.empty_tools"),
        Timeout => t!("settings_providers_usage.mcp.timeout"),
        StaleInstallation | NameConflict => t!("settings_providers_usage.mcp.changed"),
        MissingRuntime => t!("settings_providers_usage.mcp.missing_node"),
        NodeTooOld => t!(
            "settings_providers_usage.mcp.old_node",
            version = node_min.unwrap_or("20.0")
        ),
        MissingNpx => t!("settings_providers_usage.mcp.missing_npx"),
        InvalidNodeVersion | NodeExecutionFailed | NpxExecutionFailed => {
            t!("settings_providers_usage.mcp.runtime")
        }
        GithubAppUnavailable => t!("settings_providers_usage.mcp.github_unavailable"),
        AuthUnavailable => t!("settings_providers_usage.mcp.auth_unavailable"),
        InvalidParams => t!("settings_providers_usage.mcp.invalid_key"),
        Busy => t!("settings_providers_usage.mcp.busy"),
        Cancelled => t!("settings_providers_usage.mcp.cancelled"),
        ManualConfigInvalid => t!("settings_providers_usage.mcp.fix_manual"),
        MethodUnavailable => t!("settings_providers_usage.mcp.method_unavailable"),
        DesktopUnavailable => t!("settings_providers_usage.mcp.desktop"),
        ConnectionFailed => t!("settings_providers_usage.mcp.network"),
    }
    .into()
}

fn summary(id: &str) -> SharedString {
    let key = format!("settings_providers_usage.mcp.{id}_summary");
    let text = crate::i18n::ts(&key);
    if text == key {
        t!("settings_providers_usage.mcp.unknown").into()
    } else {
        text.into_owned().into()
    }
}

/// What a service needs, or what its sign-in asks for. It shows under the
/// row only while the user's own connection request is in flight (see
/// `connect::panel`) — the moment it matters — so a catalog row carries one
/// description line only.
fn note(id: &str) -> Option<SharedString> {
    let key = format!("settings_providers_usage.mcp.{id}_note");
    let text = crate::i18n::ts(&key);
    (text != key).then(|| text.into_owned().into())
}

fn account(record: &InstallationView) -> Option<SharedString> {
    let label = match record.method {
        PresetMethod::Device => t!("settings_providers_usage.mcp.device"),
        PresetMethod::Oauth => t!("settings_providers_usage.mcp.oauth"),
        PresetMethod::Token => t!("settings_providers_usage.mcp.token"),
        PresetMethod::ApiKey => t!("settings_providers_usage.mcp.key"),
        _ => return None,
    };
    Some(
        t!(
            "settings_providers_usage.mcp.account",
            name = record.account_label.as_deref().unwrap_or(label.as_ref())
        )
        .into(),
    )
}

fn preset_heading(theme: &Theme, name: &str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_2()
        .child(widgets::row_title(theme, name.to_owned()))
}

fn info_column() -> gpui::Div {
    div().flex_1().min_w_0().flex().flex_col().gap(px(2.))
}

fn discovery_info(theme: &Theme, preset: &PresetView, heading: gpui::Div) -> gpui::Div {
    let id = preset.id.as_str();
    let kind = if preset
        .methods
        .iter()
        .any(|method| matches!(method, PresetMethod::Local | PresetMethod::Desktop))
    {
        t!("settings_providers_usage.mcp.local")
    } else {
        t!("settings_providers_usage.mcp.remote")
    };
    let badge = widgets::card_caption(theme, kind)
        .text_size(crate::typography::ui_rems(10.5))
        .rounded_md()
        .bg(theme.ink(0.06))
        .px_1p5()
        .py(px(1.));
    let selector = format!("mcp-preset-summary-{id}");
    info_column().child(heading.child(badge)).child(
        widgets::row_description(theme, summary(id)).debug_selector(move || selector.clone()),
    )
}

const CONNECT_MIN_WIDTH: gpui::Rems = gpui::rems(5.);

/// Installed owns the focus handle and menu. Discover only mirrors the saved status.
fn configured_row(theme: &Theme, preset: &PresetView, record: &InstallationView) -> AnyElement {
    let id = preset.id.as_str();
    let (state, label, color) = match preset.status {
        PresetStatus::NameConflict => (
            "conflict",
            t!("settings_providers_usage.mcp.name_conflict"),
            theme.danger_muted,
        ),
        PresetStatus::NeedsAuth => (
            "needs-auth",
            t!("settings_providers_usage.mcp.needs_auth"),
            theme.danger_muted,
        ),
        _ if !record.enabled => (
            "disabled",
            t!("settings_providers_usage.mcp.disabled"),
            theme.text_muted,
        ),
        _ => (
            "configured",
            t!("settings_providers_usage.mcp.configured"),
            theme.text_muted,
        ),
    };
    let status = format!("mcp-{state}-{id}");
    let row = format!("mcp-discover-{id}");
    widgets::card_row()
        .flex_none()
        .gap_3()
        .id(SharedString::from(row.clone()))
        .debug_selector(move || row.clone())
        .child(logo(id, theme))
        .child(discovery_info(
            theme,
            preset,
            preset_heading(theme, &display_name(preset)),
        ))
        .child(
            div()
                .flex_none()
                .flex()
                .gap_2()
                .child(
                    widgets::row_description(theme, label)
                        .min_w(CONNECT_MIN_WIDTH)
                        .text_center()
                        .text_color(color)
                        .debug_selector(move || status.clone()),
                )
                .child(div().flex_none().w(px(widgets::SMALL_ICON_BUTTON_SIZE))),
        )
        .into_any_element()
}

fn button(theme: &Theme, id: String, label: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    let hover = theme.element_hover;
    let label = label.into();
    action(widgets::ghost_action(theme), id, theme)
        .aria_label(label.clone())
        .hover(move |s| s.bg(hover))
        .child(label)
}

impl McpPage {
    pub(super) fn render_catalog(
        &mut self,
        theme: &Theme,
        servers: Vec<super::McpServerView>,
        query: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = div().flex().flex_col().w_full();
        let Some(catalog) = self.presets.catalog.clone() else {
            if servers.is_empty() {
                list = list.child(widgets::row_description(
                    theme,
                    t!("settings_providers_usage.mcp.empty"),
                ));
            }
            let rows = self.render_installed(theme, &[], &servers, cx);
            if !rows.is_empty() {
                list = list.child(grouped_card(theme, "mcp-card-installed", px(12.0), rows));
            }
            return list.into_any_element();
        };
        let read_error = if self.presets.read_failed {
            Some(t!("settings_providers_usage.mcp.reload_failed").into())
        } else {
            catalog.preset_error.map(error_text)
        };
        if let Some(error) = read_error.clone() {
            list = list.child(widgets::error_strip(theme, error)).child(
                button(
                    theme,
                    "mcp-reload".into(),
                    t!("settings_providers_usage.mcp.reload"),
                )
                .on_click(cx.listener(|page, _, _, cx| page.load(cx))),
            );
        }
        let rows = self.render_installed(theme, &catalog.presets, &servers, cx);
        let count = rows.len();
        list = list.child(
            div()
                .mt_6()
                .flex()
                .items_baseline()
                .gap_2()
                .child(widgets::section_label(
                    theme,
                    t!("settings_providers_usage.mcp.installed"),
                ))
                .when(count > 0 && read_error.is_none(), |header| {
                    header.child(widgets::card_caption(theme, count.to_string()))
                }),
        );
        if rows.is_empty() && catalog.preset_error.is_none() {
            list = list.child(
                widgets::row_description(theme, t!("settings_providers_usage.mcp.none_installed"))
                    .debug_selector(|| "mcp-none-installed".into())
                    .mt(px(8.0))
                    .py_2(),
            );
        }
        if !rows.is_empty() {
            list = list.child(grouped_card(theme, "mcp-card-installed", px(8.0), rows));
        }
        if !catalog.presets.is_empty() {
            let search_box = div()
                .debug_selector(|| "mcp-discover-search".into())
                .flex_1()
                .min_w(px(0.0))
                .max_w(px(260.0))
                .h(px(36.0))
                .px(px(10.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.input_glass_bg())
                .child(
                    icons::icon(icons::MAGNIFER)
                        .size(px(14.0))
                        .flex_none()
                        .text_color(theme.text_muted.opacity(0.7)),
                )
                .child(div().flex_1().min_w_0().child(self.presets.search.clone()));
            list = list.child(
                div()
                    .mt_6()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        widgets::section_label(theme, t!("settings_providers_usage.mcp.discover"))
                            .flex_none()
                            .debug_selector(|| "mcp-discover-heading".into()),
                    )
                    .child(search_box),
            );
            let mut any_match = false;
            for category in CATEGORIES {
                let rows: Vec<_> = catalog
                    .presets
                    .iter()
                    .filter(|preset| preset.category == category && matches(preset, query))
                    .map(|preset| match &preset.installation {
                        Some(record) => configured_row(theme, preset, record),
                        None => self.render_preset(theme, preset, cx),
                    })
                    .collect();
                if rows.is_empty() {
                    continue;
                }
                let first = !any_match;
                any_match = true;
                let slug = category_slug(category);
                let top = if first { px(12.0) } else { px(20.0) };
                list = list
                    .child(widgets::section_label(theme, category_label(category)).mt(top))
                    .child(grouped_card(
                        theme,
                        format!("mcp-card-discover-{slug}"),
                        px(8.0),
                        rows,
                    ));
            }
            if !any_match {
                list = list.child(
                    widgets::row_description(theme, t!("settings_providers_usage.mcp.no_matches"))
                        .debug_selector(|| "mcp-no-matches".into())
                        .mt(px(8.0))
                        .py_2(),
                );
            }
        }
        list.into_any_element()
    }

    /// The Installed group's rows: installations in catalog order, then the
    /// manual servers.
    fn render_installed(
        &mut self,
        theme: &Theme,
        catalog: &[PresetView],
        servers: &[super::McpServerView],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows: Vec<_> = catalog
            .iter()
            .filter(|preset| preset.installation.is_some())
            .map(|preset| self.render_preset(theme, preset, cx))
            .collect();
        rows.extend(
            servers
                .iter()
                .map(|server| self.render_server_row(theme, server, cx)),
        );
        rows
    }

    /// The `···` trigger for one row, with its menu attached while open.
    /// The menu floats over the list — the row's height never changes.
    /// Free function: callers hold the row's borrow while placing it.
    pub(super) fn more_trigger(
        theme: &Theme,
        owner: &MenuOwner,
        label: SharedString,
        menu: &RowMenu,
        card: Option<AnyElement>,
        cx: &mut Context<McpPage>,
    ) -> gpui::Stateful<gpui::Div> {
        let pressed = owner.clone();
        let click_owner = owner.clone();
        let key = owner.key();
        let card_id: SharedString = format!("mcp-menu-card-{key}").into();
        let aria = t!("settings_providers_usage.mcp.more", name = label.as_ref());
        let mut trigger = action(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(widgets::SMALL_ICON_BUTTON_SIZE))
                .rounded_md(),
            format!("mcp-more-{key}"),
            theme,
        )
        .aria_label(aria)
        .hover(|s| widgets::ghost_hover(theme, s))
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(move |page, _, _, _| {
                // A press on a DIFFERENT row's trigger switches menus
                // instead of being swallowed by the closing one.
                page.presets
                    .menu
                    .note_trigger_press_matching(|open| *open == pressed);
            }),
        )
        .on_click(cx.listener(move |page, _, _, cx| {
            cx.stop_propagation();
            // A press that found the menu open closes it (the card's
            // mouse-down-out already began the close) — never reopen.
            if page.presets.menu.take_press_was_open() {
                page.close_row_menu(cx);
            } else {
                page.presets.menu.open(click_owner.clone());
                cx.notify();
            }
        }))
        .child(
            icons::icon(icons::MENU_DOTS)
                .size(px(16.))
                .text_color(theme.text_muted),
        );
        if let Some(card) = card {
            trigger = trigger.bg(theme.element_hover).relative().child(
                popover::anchored_menu_below_end_with_priority(
                    card_id,
                    card,
                    menu.closing_since(),
                    popover::ABOVE_SETTINGS_PRIORITY,
                ),
            );
        }
        trigger
    }

    /// The open menu's card. Content follows the owner: an installed or
    /// discover preset's actions, or a manual server's Test/Edit/Remove.
    /// Rows and the separator mirror the routines card's menu.
    pub(super) fn render_row_menu_card(
        &mut self,
        theme: &Theme,
        owner: &MenuOwner,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let preset = match owner {
            MenuOwner::Preset(id) => self
                .presets
                .catalog
                .as_ref()
                .and_then(|c| c.presets.iter().find(|p| p.id == *id))
                .cloned(),
            MenuOwner::Manual(_) => None,
        };
        let card_selector = owner.key();
        let mut card = popover::popover_card(theme)
            .w(px(190.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .debug_selector(move || format!("mcp-menu-card-{card_selector}"))
            .on_mouse_down_out(cx.listener(|page, _, _, cx| page.close_row_menu(cx)))
            .on_key_down(cx.listener(|page, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    page.close_row_menu(cx);
                    cx.stop_propagation();
                }
            }));
        if let Some(preset) = preset {
            card = self.preset_menu_rows(card, theme, &preset, cx);
        } else if let MenuOwner::Manual(name) = owner {
            card = self.manual_menu_rows(card, theme, name, cx);
        }
        card.into_any_element()
    }

    /// Menu rows for a preset. Discover rows list their alternative sign-in
    /// methods; installed rows list Test/Manage plus the account switchers,
    /// with Remove behind a separator.
    fn preset_menu_rows(
        &mut self,
        card: gpui::Div,
        theme: &Theme,
        preset: &PresetView,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let id = preset.id.clone();
        let mut card = card;
        if let Some(record) = &preset.installation {
            let expected = record.installation_id;
            let conflict = preset.status == PresetStatus::NameConflict;
            if !conflict {
                for (slug, label, icon_path, op) in [
                    (
                        "test",
                        t!("settings_providers_usage.mcp.test_connection"),
                        icons::REFRESH,
                        Operation::Test,
                    ),
                    (
                        "manage",
                        t!("settings_providers_usage.mcp.manage"),
                        icons::LIST,
                        Operation::Manage,
                    ),
                ] {
                    let key = id.clone();
                    card = card.child(
                        menu_item(
                            theme,
                            &MenuOwner::Preset(id.clone()),
                            slug,
                            icon_path,
                            label,
                        )
                        .on_click(cx.listener(
                            move |page, _, window, cx| {
                                page.close_row_menu(cx);
                                if op == Operation::Manage {
                                    page.open_manage(&key, expected, window, cx);
                                } else {
                                    page.preset_request(&key, expected, op, window, cx);
                                }
                            },
                        )),
                    );
                }
                if let Some(read_only) = record.read_only {
                    let active = !read_only;
                    let check_selector = format!("mcp-menu-preset-{id}-readonly-check");
                    let leading = if active {
                        icons::icon(icons::CHECK)
                            .size(px(14.0))
                            .text_color(theme.accent)
                            .debug_selector(move || check_selector.clone())
                            .into_any_element()
                    } else {
                        div().size(px(14.0)).flex_none().into_any_element()
                    };
                    let key = id.clone();
                    card = card.child(
                        menu_row_button(
                            theme,
                            &MenuOwner::Preset(id.clone()),
                            "readonly",
                            active,
                            leading,
                            t!("settings_providers_usage.mcp.allow_writes"),
                        )
                        .role(gpui::Role::CheckBox)
                        .aria_toggled(active.into())
                        .on_click(cx.listener(
                            move |page, _, window, cx| {
                                page.close_row_menu(cx);
                                page.preset_request(
                                    &key,
                                    expected,
                                    Operation::ReadOnly,
                                    window,
                                    cx,
                                );
                            },
                        )),
                    );
                }
                // Account switchers ride the same menu.
                for method in &preset.methods {
                    let (slug, label) = if connect::browser(*method) {
                        ("switch", t!("settings_providers_usage.mcp.switch_account"))
                    } else if connect::is_secret(*method) {
                        ("key", t!("settings_providers_usage.mcp.replace_key"))
                    } else {
                        continue;
                    };
                    let key = id.clone();
                    let method = *method;
                    card = card.child(
                        menu_item(
                            theme,
                            &MenuOwner::Preset(id.clone()),
                            slug,
                            icons::KEY_MINIMALISTIC,
                            label,
                        )
                        .on_click(cx.listener(
                            move |page, _, window, cx| {
                                page.close_row_menu(cx);
                                page.choose_method(&key, method, window, cx);
                            },
                        )),
                    );
                }
            }
            let key = id.clone();
            let owner = MenuOwner::Preset(id.clone());
            card = card.child(popover::menu_separator()).child(
                menu_item(
                    theme,
                    &owner,
                    "remove",
                    icons::TRASH_BIN_MINIMALISTIC,
                    t!("settings_providers_usage.mcp.remove"),
                )
                .on_click(cx.listener(move |page, _, window, cx| {
                    page.close_row_menu(cx);
                    page.confirm_remove = Some(RemoveConfirm {
                        name: page.menu_display_name(&owner),
                        preset: Some((key.clone(), expected)),
                        cancel: cx.focus_handle(),
                        confirm: cx.focus_handle(),
                        previous: window.focused(cx),
                        focus_pending: true,
                    });
                    cx.notify();
                })),
            );
        } else {
            // A discover row: its alternative sign-in methods beyond the
            // first (the Connect button's own).
            for method in preset.methods.iter().skip(1) {
                let (slug, label, icon_path) = if connect::browser(*method) {
                    (
                        "browser",
                        t!("settings_providers_usage.mcp.use_browser"),
                        icons::REFRESH,
                    )
                } else if *method == PresetMethod::Token {
                    (
                        "use-token",
                        t!("settings_providers_usage.mcp.use_token"),
                        icons::KEY_MINIMALISTIC,
                    )
                } else {
                    (
                        "use-key",
                        t!("settings_providers_usage.mcp.use_key"),
                        icons::KEY_MINIMALISTIC,
                    )
                };
                let key = id.clone();
                let method = *method;
                card = card.child(
                    menu_item(
                        theme,
                        &MenuOwner::Preset(id.clone()),
                        slug,
                        icon_path,
                        label,
                    )
                    .on_click(cx.listener(move |page, _, window, cx| {
                        page.close_row_menu(cx);
                        page.choose_method(&key, method, window, cx);
                    })),
                );
            }
        }
        card
    }

    /// Menu rows for a manual server: Test, Edit, then the destructive
    /// Remove behind a separator.
    fn manual_menu_rows(
        &mut self,
        card: gpui::Div,
        theme: &Theme,
        name: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let owner = MenuOwner::Manual(name.to_owned());
        let test = name.to_owned();
        let edit = name.to_owned();
        let remove = name.to_owned();
        card.child(
            menu_item(
                theme,
                &owner,
                "test",
                icons::REFRESH,
                t!("settings_providers_usage.mcp.test"),
            )
            .on_click(cx.listener(move |page, _, _, cx| {
                page.close_row_menu(cx);
                page.probe(cx, test.clone());
            })),
        )
        .child(
            menu_item(
                theme,
                &owner,
                "edit",
                icons::PEN,
                t!("settings_providers_usage.mcp.edit"),
            )
            .on_click(cx.listener(move |page, _, _, cx| {
                page.close_row_menu(cx);
                let server = page
                    .servers
                    .ready()
                    .and_then(|servers| servers.iter().find(|server| server.name == edit).cloned());
                page.open_editor(server.as_ref(), cx);
            })),
        )
        .child(popover::menu_separator())
        .child(
            menu_item(
                theme,
                &owner,
                "remove",
                icons::TRASH_BIN_MINIMALISTIC,
                t!("settings_providers_usage.mcp.remove"),
            )
            .on_click(cx.listener(move |page, _, window, cx| {
                page.close_row_menu(cx);
                page.confirm_remove = Some(RemoveConfirm {
                    preset: None,
                    previous: window.focused(cx),
                    name: remove.clone(),
                    cancel: cx.focus_handle(),
                    confirm: cx.focus_handle(),
                    focus_pending: true,
                });
                page.editor = None;
                cx.notify();
            })),
        )
    }

    pub(super) fn close_row_menu(&mut self, cx: &mut Context<Self>) {
        if self.presets.menu.begin_close() {
            popover::reap_popup(cx, |page: &mut Self| &mut page.presets.menu);
            cx.notify();
        }
    }

    /// The probe's in-place progress chip: the state a menu-started Test
    /// shows on the row while it runs.
    pub(super) fn testing_chip(theme: &Theme, key: &str, cx: &mut Context<McpPage>) -> AnyElement {
        let chip_id = format!("mcp-testing-{key}");
        let spinner_key = SharedString::from(chip_id.clone());
        div()
            .id(SharedString::from(chip_id.clone()))
            .debug_selector(move || chip_id.clone())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(crate::typography::ui_rems(12.0))
            .text_color(theme.text_muted.opacity(0.7))
            .child(loaders::mini_glyph_spinner(
                spinner_key,
                2.0,
                theme.glyph,
                cx.entity_id(),
                cx,
            ))
            .child(t!("settings_providers_usage.mcp.testing"))
            .into_any_element()
    }

    /// Open the Manage-tools dialog and fetch the tool list for it.
    pub(super) fn open_manage(
        &mut self,
        id: &str,
        expected: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.manage = Some(ManageDialog {
            id: id.to_owned(),
            focus: cx.focus_handle(),
            focus_pending: true,
        });
        self.preset_request(id, expected, Operation::Manage, window, cx);
    }

    /// Close the Manage dialog: an in-flight fetch dies with it, and the
    /// row's transient tool list goes with the dialog.
    pub(super) fn close_manage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(dialog) = self.manage.take()
            && let Some(row) = self.presets.rows.get_mut(&dialog.id)
        {
            if row
                .request
                .as_ref()
                .is_some_and(|(_, op, _)| matches!(op, Operation::Manage))
            {
                // Dropping the task cancels the RPC.
                row.request = None;
            }
            row.names = None;
            row.draft = None;
            window.focus(&row.focus, cx);
        }
        cx.notify();
    }

    fn render_preset(
        &mut self,
        theme: &Theme,
        preset: &PresetView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = preset.id.as_str();
        let name = display_name(preset);
        let conflict = preset.status == PresetStatus::NameConflict;
        let available = !conflict
            && self
                .presets
                .catalog
                .as_ref()
                .is_some_and(|c| c.preset_error.is_none());
        // The row's derived state, read in one block so the entry borrow
        // releases before the free-built controls call back into `self`.
        let (
            op,
            busy,
            ready,
            editing,
            names,
            draft,
            connecting,
            stage,
            failed_runtime,
            count_clean,
        ) = {
            let row = self
                .presets
                .rows
                .entry(id.to_owned())
                .or_insert_with(|| Row {
                    focus: cx.focus_handle().tab_stop(false),
                    connection: Connection::Idle,
                    names: None,
                    draft: None,
                    error: None,
                    request: None,
                });
            let op = row.request.as_ref().map(|(_, op, _)| *op);
            let busy = op.is_some() || row.connecting();
            let ready = available
                && !busy
                && row.draft.is_none()
                && !matches!(row.connection, Connection::Retry(_));
            (
                op,
                busy,
                ready,
                row.draft.is_some(),
                row.names.clone(),
                row.draft.clone(),
                row.connecting(),
                connect::Stage::of(row),
                connect::runtime_error(row),
                row.error.is_none(),
            )
        };
        let mut info;
        let mut heading = preset_heading(theme, &name);
        let mut controls = div().flex_none().flex().items_center().gap_2();
        let mut trigger = None;
        if let Some(record) = &preset.installation {
            let expected = record.installation_id;
            if !record.enabled {
                heading = heading.child(widgets::badge(
                    theme,
                    t!("settings_providers_usage.mcp.disabled"),
                ));
            }
            // Standing tool counts: the fetched list while the Manage
            // dialog holds it, the probe count otherwise.
            if let Some(names) = &names {
                // While the Manage dialog edits, the count reads the draft;
                // otherwise it reads the saved set.
                let enabled = names
                    .iter()
                    .filter(|n| match &draft {
                        Some(draft) => !draft.contains(*n),
                        None => !record.disabled_tools.contains(n),
                    })
                    .count();
                let selector = format!("mcp-count-{id}-{enabled}-{}", names.len());
                heading = heading.child(
                    widgets::row_description(
                        theme,
                        t!(
                            "settings_providers_usage.mcp.count",
                            available = enabled,
                            total = names.len()
                        ),
                    )
                    .debug_selector(move || selector.clone()),
                );
            } else if let Some(count) = record.tool_count
                && count_clean
                && !busy
            {
                let label = if count == 1 {
                    t!("settings_providers_usage.mcp.total.one")
                } else {
                    t!("settings_providers_usage.mcp.total.other", count = count)
                };
                let selector = format!("mcp-total-{id}-{count}");
                heading = heading.child(
                    widgets::card_caption(theme, label).debug_selector(move || selector.clone()),
                );
            }
            let address: SharedString = preset.endpoint.clone().into();
            let detail = match account(record) {
                Some(label) => format!("{label} · {address}").into(),
                None => address,
            };
            info = info_column()
                .child(heading)
                .child(widgets::row_description(theme, detail).truncate());
            if preset.status == PresetStatus::NeedsAuth {
                info = info.child(
                    widgets::row_description(theme, t!("settings_providers_usage.mcp.needs_auth"))
                        .text_color(theme.danger_muted),
                );
                // A standing authorization failure keeps its line: like the
                // needs-auth line, it is state the row carries, not a
                // transient report.
                if let Some(error) = preset.auth_error.filter(|_| !connecting) {
                    let selector = format!("mcp-preset-auth-error-{id}");
                    info = info.child(
                        widgets::row_description(
                            theme,
                            preset_error_text(error, preset.node_min.as_deref()),
                        )
                        .text_color(theme.danger_muted)
                        .debug_selector(move || selector.clone()),
                    );
                }
                let label = if matches!(record.method, PresetMethod::Token | PresetMethod::ApiKey) {
                    t!("settings_providers_usage.mcp.replace_key")
                } else {
                    t!("settings_providers_usage.mcp.reconnect")
                };
                if ready {
                    controls = controls.child(connect::method_button(
                        theme,
                        id,
                        "reconnect",
                        record.method,
                        label,
                        cx,
                    ));
                }
            }
            // Local browser servers carry a standing repair hint — a row
            // line, never an expansion.
            if record.repair_hint == Some(PresetRepairHint::InstallBrowser) {
                let hint = if id == "chrome-devtools" {
                    t!("settings_providers_usage.mcp.browser_repair_chrome")
                } else {
                    t!("settings_providers_usage.mcp.browser_repair")
                };
                info = info.child(widgets::row_description(theme, hint));
            }
            if !conflict {
                let key = id.to_owned();
                let switch = widgets::toggle_switch(theme, record.enabled);
                controls = if busy || editing {
                    controls.child(switch.opacity(0.55))
                } else {
                    controls.child(
                        action(
                            div().rounded_md().p_1(),
                            format!("mcp-preset-toggle-{id}"),
                            theme,
                        )
                        .role(gpui::Role::Switch)
                        .aria_toggled(record.enabled.into())
                        .aria_label(t!(
                            "settings_providers_usage.mcp.switch",
                            name = name.as_str()
                        ))
                        .on_click(cx.listener(move |page, _, window, cx| {
                            page.preset_request(&key, expected, Operation::Toggle, window, cx)
                        }))
                        .child(switch),
                    )
                };
            }
            // A reconnect in flight or failed runs the same in-place
            // states as a discover row: progress and cancel on the chip,
            // a Retry after a failure.
            if matches!(
                stage,
                connect::Stage::Running | connect::Stage::Saving | connect::Stage::Retry(_)
            ) {
                controls =
                    controls.child(connect::controls(theme, preset, stage, failed_runtime, cx));
            }
            // The menu trigger doubles as the probe's progress carrier: a
            // menu-started Test or ReadOnly switch shows its state here, in place.
            if matches!(op, Some(Operation::Test | Operation::ReadOnly)) {
                trigger = Some(Self::testing_chip(theme, id, cx));
            } else if !busy && !editing {
                let owner = MenuOwner::Preset(id.to_owned());
                let menu_card = (self.presets.menu.get() == Some(&owner))
                    .then(|| self.render_row_menu_card(theme, &owner, cx));
                trigger = Some(
                    Self::more_trigger(
                        theme,
                        &owner,
                        name.clone().into(),
                        &self.presets.menu,
                        menu_card,
                        cx,
                    )
                    .into_any_element(),
                );
            }
        } else {
            info = discovery_info(theme, preset, heading);
            if available {
                controls =
                    controls.child(connect::controls(theme, preset, stage, failed_runtime, cx));
                // Alternative sign-in methods live in the same `···` menu;
                // single-method rows carry no menu at all. A failed attempt
                // keeps its menu — the alternatives are how you come back.
                if preset.methods.len() > 1 && (ready || matches!(stage, connect::Stage::Retry(_)))
                {
                    let owner = MenuOwner::Preset(id.to_owned());
                    let menu_card = (self.presets.menu.get() == Some(&owner))
                        .then(|| self.render_row_menu_card(theme, &owner, cx));
                    trigger = Some(
                        Self::more_trigger(
                            theme,
                            &owner,
                            name.clone().into(),
                            &self.presets.menu,
                            menu_card,
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        if conflict {
            let key = id.to_owned();
            info = info
                .child(widgets::row_description(
                    theme,
                    t!("settings_providers_usage.mcp.conflict"),
                ))
                .child(
                    div().flex().child(
                        button(
                            theme,
                            format!("mcp-preset-existing-{id}"),
                            t!("settings_providers_usage.mcp.view_existing"),
                        )
                        .on_click(cx.listener(move |page, _, _, cx| {
                            let server = page
                                .servers
                                .ready()
                                .and_then(|s| s.iter().find(|s| s.name == key))
                                .cloned();
                            if let Some(server) = server {
                                page.open_editor(Some(&server), cx);
                            }
                        })),
                    ),
                );
        }
        if let Some(trigger) = trigger {
            controls = controls.child(trigger);
        } else if preset.installation.is_none()
            && available
            && matches!(stage, connect::Stage::Idle | connect::Stage::Retry(_))
        {
            // Keep Connect aligned with rows that offer alternative sign-in methods.
            controls = controls.child(div().flex_none().w(px(widgets::SMALL_ICON_BUTTON_SIZE)));
        }
        let selector = format!("mcp-preset-{id}");
        let mut column = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .flex_none()
            .flex()
            .flex_col()
            .child(
                widgets::card_row()
                    .gap_3()
                    .child(logo(id, theme))
                    .child(info)
                    .child(controls),
            );
        if let Some(focus) = self.presets.rows.get(id).map(|row| row.focus.clone()) {
            column = column.track_focus(&focus).tab_group();
        }
        column.into_any_element()
    }

    /// The Manage-tools dialog: the fetched tool list with per-tool
    /// switches, opened from the row's `···` menu. While the fetch runs it
    /// shows the probe's progress; Esc, an outside click or Cancel closes
    /// it and drops an in-flight fetch with it.
    pub(super) fn render_manage_dialog(
        &mut self,
        theme: &Theme,
        viewport: gpui::Size<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(dialog) = self.manage.as_mut() else {
            return div().into_any_element();
        };
        if std::mem::take(&mut dialog.focus_pending) {
            window.focus(&dialog.focus, cx);
        }
        let id = dialog.id.clone();
        let name = self.menu_display_name(&MenuOwner::Preset(id.clone()));
        let (names, draft) = {
            let Some(row) = self.presets.rows.get(&id) else {
                return div().into_any_element();
            };
            (row.names.clone(), row.draft.clone())
        };
        let record = self.presets.installation(&id).cloned();
        let cancel_focus = self.manage.as_ref().map(|dialog| dialog.focus.clone());
        let card_selector = format!("mcp-manage-card-{id}");
        let list_id = id.clone();
        let loading_id = id.clone();

        let mut card = popover::dialog_card(theme)
            .w(px(440.0))
            .id("mcp-manage-card")
            .debug_selector(move || card_selector.clone())
            .tab_group()
            .on_key_down(tab_navigation)
            .on_mouse_down_out(cx.listener(|page, _, window, cx| {
                page.close_manage(window, cx);
            }))
            .on_key_down(cx.listener(|page, ev: &gpui::KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    page.close_manage(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(popover::dialog_title(
                theme,
                &t!(
                    "settings_providers_usage.mcp.manage_title",
                    name = name.as_str()
                ),
            ));
        if let Some(names) = names {
            // The list carries its own Save/Cancel footer.
            card = card.child(
                div()
                    .mt(px(12.0))
                    .id("mcp-manage-list")
                    .overflow_y_scroll()
                    .max_h(viewport.height * 0.55)
                    .child(tool_list(
                        theme,
                        &list_id,
                        record.as_ref(),
                        &names,
                        draft.as_ref(),
                        cx,
                    )),
            );
        } else {
            card = card
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .items_center()
                        .gap_2()
                        .debug_selector(move || format!("mcp-stage-managing-{loading_id}"))
                        .child(widgets::row_description(
                            theme,
                            t!("settings_providers_usage.mcp.testing"),
                        )),
                )
                .child(
                    div().mt(px(16.0)).flex().flex_row().justify_end().child(
                        popover::btn_ghost(
                            theme,
                            &t!("settings_providers_usage.mcp.cancel"),
                            format!("mcp-manage-cancel-{id}"),
                        )
                        .id(SharedString::from(format!("mcp-manage-cancel-{id}")))
                        .debug_selector(move || format!("mcp-manage-cancel-{id}"))
                        .tab_index(0)
                        .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                        .when_some(cancel_focus.clone(), |btn, handle| btn.track_focus(&handle))
                        .on_click(cx.listener(|page, _, window, cx| page.close_manage(window, cx))),
                    ),
                );
        }
        popover::modal("mcp-manage-dialog", viewport, card.into_any_element())
    }

    /// The localized display name of the row a menu owner names, for the
    /// remove dialog's title.
    fn menu_display_name(&self, owner: &MenuOwner) -> String {
        match owner {
            MenuOwner::Preset(id) => self
                .presets
                .catalog
                .as_ref()
                .and_then(|c| c.presets.iter().find(|p| p.id == *id))
                .map(display_name)
                .unwrap_or_else(|| id.clone()),
            MenuOwner::Manual(name) => name.clone(),
        }
    }
}

fn tool_list(
    theme: &Theme,
    id: &str,
    record: Option<&InstallationView>,
    names: &[String],
    draft: Option<&BTreeSet<String>>,
    cx: &mut Context<McpPage>,
) -> AnyElement {
    let mut list = div().flex().flex_col().gap_1();
    if names.is_empty() {
        list = list.child(widgets::row_description(
            theme,
            t!("settings_providers_usage.mcp.empty_tools"),
        ));
    }
    let Some(draft) = draft else {
        return list
            .child(widgets::row_description(theme, names.join(", ")))
            .into_any_element();
    };
    let mut actions = div().flex().flex_wrap().gap_1();
    for (slug, label, enabled) in [
        ("all", t!("settings_providers_usage.mcp.all_on"), true),
        ("none", t!("settings_providers_usage.mcp.all_off"), false),
    ] {
        let key = id.to_owned();
        actions = actions.child(
            button(theme, format!("mcp-preset-{slug}-{id}"), label).on_click(cx.listener(
                move |page, _, _, cx| {
                    if let Some(row) = page.presets.rows.get_mut(&key)
                        && let (Some(draft), Some(names)) = (&mut row.draft, &row.names)
                    {
                        for name in names {
                            if enabled {
                                draft.remove(name);
                            } else {
                                draft.insert(name.clone());
                            }
                        }
                        cx.notify();
                    }
                },
            )),
        );
    }
    list = list.child(actions);
    for name in names {
        let key = id.to_owned();
        let tool = name.clone();
        let state = if draft.contains(name) {
            widgets::CheckboxState::Unchecked
        } else {
            widgets::CheckboxState::Checked
        };
        list = list.child(
            action(
                widgets::ghost_action(theme),
                format!("mcp-tool-{id}-{name}"),
                theme,
            )
            .hover(|s| widgets::ghost_hover(theme, s))
            .role(gpui::Role::CheckBox)
            .aria_label(name.clone())
            .aria_toggled((!draft.contains(name)).into())
            .child(widgets::checkbox(theme, state))
            .child(name.clone())
            .on_click(cx.listener(move |page, _, _, cx| {
                if let Some(draft) = page
                    .presets
                    .rows
                    .get_mut(&key)
                    .and_then(|row| row.draft.as_mut())
                {
                    if !draft.remove(&tool) {
                        draft.insert(tool.clone());
                    }
                    cx.notify();
                }
            })),
        );
    }
    let cancel = button(
        theme,
        format!("mcp-preset-cancel-{id}"),
        t!("settings_providers_usage.mcp.cancel"),
    )
    .on_click(cx.listener(move |page, _, window, cx| {
        page.close_manage(window, cx);
    }));
    let key = id.to_owned();
    let expected = record.map(|record| record.installation_id);
    let save = action(
        widgets::outlined_action(theme),
        format!("mcp-preset-save-{id}"),
        theme,
    )
    .aria_label(t!("settings_providers_usage.mcp.save"))
    .child(t!("settings_providers_usage.mcp.save"))
    .on_click(cx.listener(move |page, _, window, cx| {
        if let Some(expected) = expected {
            page.preset_request(&key, expected, Operation::Save, window, cx);
        }
    }));
    list.child(div().flex().justify_end().gap_2().child(cancel).child(save))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AssetSource;

    #[test]
    fn mcp_marks_and_service_copy_cover_both_locales() {
        const KNOWN: &[&str] = &[
            "github",
            "playwright",
            "grep",
            "chrome-devtools",
            "postman",
            "context7",
            "deepwiki",
            "openai-docs",
            "microsoft-learn",
            "aws-knowledge",
            "hugging-face",
            "firecrawl",
            "supabase",
            "neon",
            "sentry",
            "cloudflare",
            "figma",
            "linear",
            "notion",
        ];
        assert_eq!(icons::Assets.list("mcp/").unwrap().len(), KNOWN.len());
        for &id in KNOWN {
            assert_ne!(mark(id), icons::CUBE, "{id}");
            assert!(icons::Assets.load(mark(id)).unwrap().is_some(), "{id}");
        }
        // Literal `t!` calls so `every_literal_t_key_exists_in_the_catalog`
        // verifies every preset's summary and note in both languages.
        for locale in ["en-US", "zh-CN"] {
            let pairs = [
                (
                    "github",
                    t!(
                        "settings_providers_usage.mcp.github_summary",
                        locale = locale
                    ),
                    t!("settings_providers_usage.mcp.github_note", locale = locale),
                ),
                (
                    "playwright",
                    t!(
                        "settings_providers_usage.mcp.playwright_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.playwright_note",
                        locale = locale
                    ),
                ),
                (
                    "grep",
                    t!("settings_providers_usage.mcp.grep_summary", locale = locale),
                    t!("settings_providers_usage.mcp.grep_note", locale = locale),
                ),
                (
                    "chrome-devtools",
                    t!(
                        "settings_providers_usage.mcp.chrome-devtools_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.chrome-devtools_note",
                        locale = locale
                    ),
                ),
                (
                    "postman",
                    t!(
                        "settings_providers_usage.mcp.postman_summary",
                        locale = locale
                    ),
                    t!("settings_providers_usage.mcp.postman_note", locale = locale),
                ),
                (
                    "context7",
                    t!(
                        "settings_providers_usage.mcp.context7_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.context7_note",
                        locale = locale
                    ),
                ),
                (
                    "deepwiki",
                    t!(
                        "settings_providers_usage.mcp.deepwiki_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.deepwiki_note",
                        locale = locale
                    ),
                ),
                (
                    "openai-docs",
                    t!(
                        "settings_providers_usage.mcp.openai-docs_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.openai-docs_note",
                        locale = locale
                    ),
                ),
                (
                    "microsoft-learn",
                    t!(
                        "settings_providers_usage.mcp.microsoft-learn_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.microsoft-learn_note",
                        locale = locale
                    ),
                ),
                (
                    "aws-knowledge",
                    t!(
                        "settings_providers_usage.mcp.aws-knowledge_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.aws-knowledge_note",
                        locale = locale
                    ),
                ),
                (
                    "hugging-face",
                    t!(
                        "settings_providers_usage.mcp.hugging-face_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.hugging-face_note",
                        locale = locale
                    ),
                ),
                (
                    "firecrawl",
                    t!(
                        "settings_providers_usage.mcp.firecrawl_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.firecrawl_note",
                        locale = locale
                    ),
                ),
                (
                    "supabase",
                    t!(
                        "settings_providers_usage.mcp.supabase_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.supabase_note",
                        locale = locale
                    ),
                ),
                (
                    "neon",
                    t!("settings_providers_usage.mcp.neon_summary", locale = locale),
                    t!("settings_providers_usage.mcp.neon_note", locale = locale),
                ),
                (
                    "sentry",
                    t!(
                        "settings_providers_usage.mcp.sentry_summary",
                        locale = locale
                    ),
                    t!("settings_providers_usage.mcp.sentry_note", locale = locale),
                ),
                (
                    "cloudflare",
                    t!(
                        "settings_providers_usage.mcp.cloudflare_summary",
                        locale = locale
                    ),
                    t!(
                        "settings_providers_usage.mcp.cloudflare_note",
                        locale = locale
                    ),
                ),
                (
                    "figma",
                    t!(
                        "settings_providers_usage.mcp.figma_summary",
                        locale = locale
                    ),
                    t!("settings_providers_usage.mcp.figma_note", locale = locale),
                ),
                (
                    "linear",
                    t!(
                        "settings_providers_usage.mcp.linear_summary",
                        locale = locale
                    ),
                    t!("settings_providers_usage.mcp.linear_note", locale = locale),
                ),
                (
                    "notion",
                    t!(
                        "settings_providers_usage.mcp.notion_summary",
                        locale = locale
                    ),
                    t!("settings_providers_usage.mcp.notion_note", locale = locale),
                ),
            ];
            assert_eq!(pairs.len(), KNOWN.len());
            for (id, summary_text, note_text) in pairs {
                assert!(!summary_text.is_empty(), "{id} summary in {locale}");
                assert!(!note_text.is_empty(), "{id} note in {locale}");
            }
            // Note mentions key conditions from PRD REQ-03; old_node fills version.
            assert!(
                t!(
                    "settings_providers_usage.mcp.supabase_note",
                    locale = locale
                )
                .to_lowercase()
                .contains("read-only")
                    || locale == "zh-CN"
                        && t!(
                            "settings_providers_usage.mcp.supabase_note",
                            locale = locale
                        )
                        .contains("只读")
            );
            assert!(
                t!(
                    "settings_providers_usage.mcp.old_node",
                    locale = locale,
                    version = "20.19"
                )
                .contains("20.19")
            );
        }
        assert!(
            preset_error_text(PresetError::NodeTooOld, Some("20.0"))
                .as_ref()
                .contains("20.0")
        );
        assert!(
            preset_error_text(PresetError::NodeTooOld, Some("20.19"))
                .as_ref()
                .contains("20.19")
        );
        assert_eq!(mark("new-service"), icons::CUBE);
        assert_eq!(
            summary("future").as_ref(),
            t!("settings_providers_usage.mcp.unknown").as_ref()
        );
        assert!(note("future").is_none());
    }
}
