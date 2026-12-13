mod connect;

use connect::Connection;
use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, Context, IntoElement, ScrollAnchor, SharedString, Task, Window, div, img,
    prelude::*, px,
};
use holt_rpc::{
    RpcErrorCode,
    mcp::{
        InstallationView, McpServerTarget, PresetError, PresetMethod, PresetRepairHint,
        PresetSettings, PresetStatus, PresetView, UpdateMcpPreset,
    },
    methods,
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{McpPage, RemoveConfirm, action, widgets};
use crate::{i18n::t, icons, theme::Theme};

#[derive(Default)]
pub(super) struct Presets {
    pub(super) catalog: Option<PresetSettings>,
    rows: BTreeMap<String, Row>,
    serial: u64,
    pub(super) read_failed: bool,
    #[cfg(test)]
    pub(super) opened: Vec<String>,
}

struct Row {
    connection: Connection,
    focus: gpui::FocusHandle,
    expanded: bool,
    names: Option<Vec<String>>,
    draft: Option<BTreeSet<String>>,
    error: Option<PresetError>,
    request: Option<(u64, Operation, Task<()>)>,
    anchor: ScrollAnchor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Connect(PresetMethod),
    Toggle,
    Test,
    Manage,
    Save,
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

    pub(super) fn reveal(&mut self, id: &str, window: &mut Window, cx: &mut Context<McpPage>) {
        if let Some(row) = self.rows.get_mut(id) {
            row.expanded = true;
            window.focus(&row.focus, cx);
            row.anchor.scroll_to(window, cx);
            cx.notify();
        }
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
            cx.notify();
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
            Operation::Toggle | Operation::Save => {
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
                }
                if page.presets.refreshing()
                    && matches!(op, Operation::Toggle | Operation::Save | Operation::Remove)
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
        "context7" => "mcp/context7.png",
        "deepwiki" => "mcp/deepwiki.png",
        "playwright" => "mcp/playwright.svg",
        "figma" => "mcp/figma.svg",
        _ => icons::CUBE,
    }
}

fn logo(id: &str, theme: &Theme) -> AnyElement {
    let path = mark(id);
    let art = if matches!(path, icons::CUBE | "mcp/github.svg") {
        icons::icon(path)
            .size(px(22.))
            .text_color(theme.text)
            .into_any_element()
    } else {
        img(path).size(px(24.)).rounded(px(5.)).into_any_element()
    };
    widgets::card_tile(theme, art).into_any_element()
}

/// One group's rows joined into a single card, each separated from the next
/// by a hairline. Whatever a row expands to stays above the divider that
/// ends it, so it reads as part of that row.
fn grouped_card(
    theme: &Theme,
    name: &'static str,
    top: gpui::Pixels,
    rows: Vec<AnyElement>,
) -> gpui::Div {
    let mut card = widgets::settings_card(theme)
        .mt(top)
        .debug_selector(move || name.to_owned());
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
        NodeTooOld => t!("settings_providers_usage.mcp.old_node"),
        MissingNpx => t!("settings_providers_usage.mcp.missing_npx"),
        InvalidNodeVersion | NodeExecutionFailed | NpxExecutionFailed => {
            t!("settings_providers_usage.mcp.runtime")
        }
        GithubAppUnavailable => t!("settings_providers_usage.mcp.github_unavailable"),
        Context7OauthUnavailable => t!("settings_providers_usage.mcp.context_unavailable"),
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
    match id {
        "github" => t!("settings_providers_usage.mcp.github_summary"),
        "context7" => t!("settings_providers_usage.mcp.context7_summary"),
        "deepwiki" => t!("settings_providers_usage.mcp.deepwiki_summary"),
        "playwright" => t!("settings_providers_usage.mcp.playwright_summary"),
        "figma" => t!("settings_providers_usage.mcp.figma_summary"),
        _ => t!("settings_providers_usage.mcp.unknown"),
    }
    .into()
}

/// What a service needs, or what its sign-in asks for. It shows under the
/// row only while the user's own connection request is in flight (see
/// `connect::panel`) — the moment it matters — so a catalog row carries one
/// description line only.
fn note(id: &str) -> Option<SharedString> {
    let note = match id {
        "github" => t!("settings_providers_usage.mcp.github_note"),
        "context7" => t!("settings_providers_usage.mcp.context7_note"),
        "deepwiki" => t!("settings_providers_usage.mcp.deepwiki_note"),
        "playwright" => t!("settings_providers_usage.mcp.playwright_note"),
        "figma" => t!("settings_providers_usage.mcp.figma_note"),
        _ => return None,
    };
    Some(note.into())
}

fn endpoint(id: &str, method: PresetMethod) -> SharedString {
    match id {
        "github" => "https://api.githubcopilot.com/mcp/".into(),
        "context7" if method == PresetMethod::Oauth => "https://mcp.context7.com/mcp/oauth".into(),
        "context7" => "https://mcp.context7.com/mcp".into(),
        "deepwiki" => "https://mcp.deepwiki.com/mcp".into(),
        "figma" => "http://127.0.0.1:3845/mcp".into(),
        "playwright" => format!(
            "{} · npx @playwright/mcp",
            t!("settings_providers_usage.mcp.local")
        )
        .into(),
        _ => t!("settings_providers_usage.mcp.unknown").into(),
    }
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
        if let Some(error) = read_error {
            list = list.child(widgets::error_strip(theme, error)).child(
                button(
                    theme,
                    "mcp-reload".into(),
                    t!("settings_providers_usage.mcp.reload"),
                )
                .on_click(cx.listener(|page, _, _, cx| page.load(cx))),
            );
        }
        let (installed, discover): (Vec<_>, Vec<_>) = catalog
            .presets
            .into_iter()
            .partition(|p| p.installation.is_some());
        list = list.child(
            widgets::card_caption(theme, t!("settings_providers_usage.mcp.installed")).mt(px(24.0)),
        );
        if installed.is_empty() && servers.is_empty() && catalog.preset_error.is_none() {
            list = list.child(
                widgets::row_description(theme, t!("settings_providers_usage.mcp.none_installed"))
                    .debug_selector(|| "mcp-none-installed".into())
                    .mt(px(8.0))
                    .py_2(),
            );
        }
        let rows = self.render_installed(theme, &installed, &servers, cx);
        if !rows.is_empty() {
            list = list.child(grouped_card(theme, "mcp-card-installed", px(8.0), rows));
        }
        list = list.child(
            widgets::card_caption(theme, t!("settings_providers_usage.mcp.discover")).mt(px(32.0)),
        );
        if discover.is_empty() && catalog.preset_error.is_none() {
            list = list.child(
                widgets::row_description(theme, t!("settings_providers_usage.mcp.all_installed"))
                    .debug_selector(|| "mcp-all-installed".into())
                    .mt(px(8.0))
                    .py_2(),
            );
        }
        if !discover.is_empty() {
            let rows = self.render_presets(theme, &discover, cx);
            list = list.child(grouped_card(theme, "mcp-card-discover", px(8.0), rows));
        }
        list.into_any_element()
    }

    /// Each preset's row, in catalog order.
    fn render_presets<'a>(
        &mut self,
        theme: &Theme,
        presets: impl IntoIterator<Item = &'a PresetView>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        presets
            .into_iter()
            .map(|preset| self.render_preset(theme, preset, cx))
            .collect()
    }

    /// The Installed group's rows: installations in catalog order, then the
    /// manual servers.
    fn render_installed(
        &mut self,
        theme: &Theme,
        installed: &[PresetView],
        servers: &[super::McpServerView],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = self.render_presets(theme, installed, cx);
        rows.extend(
            servers
                .iter()
                .map(|server| self.render_server_row(theme, server, cx)),
        );
        rows
    }

    fn render_preset(
        &mut self,
        theme: &Theme,
        preset: &PresetView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = preset.id.as_str();
        let name = if id == "figma" {
            t!("settings_providers_usage.mcp.figma_name").into_owned()
        } else {
            preset.display_name.clone()
        };
        let conflict = preset.status == PresetStatus::NameConflict;
        let available = !conflict
            && self
                .presets
                .catalog
                .as_ref()
                .is_some_and(|c| c.preset_error.is_none());
        let row = self
            .presets
            .rows
            .entry(id.to_owned())
            .or_insert_with(|| Row {
                focus: cx.focus_handle().tab_stop(false),
                anchor: ScrollAnchor::for_handle(self.scroll.clone()),
                connection: Connection::Idle,
                expanded: false,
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
        let editing = row.draft.is_some();
        let mut heading = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(widgets::row_title(theme, name.clone()));
        let mut info = div().flex_1().min_w_0().flex().flex_col().gap_1();
        let mut controls = div().flex_none().flex().items_center().gap_2();
        if let Some(record) = &preset.installation {
            let expected = record.installation_id;
            if !record.enabled {
                heading = heading.child(widgets::badge(
                    theme,
                    t!("settings_providers_usage.mcp.disabled"),
                ));
            }
            info = info
                .child(heading)
                .child(widgets::row_description(theme, endpoint(id, record.method)));
            if let Some(label) = account(record) {
                info = info.child(widgets::row_description(theme, label));
            }
            if preset.status == PresetStatus::NeedsAuth {
                info = info.child(
                    widgets::row_description(theme, t!("settings_providers_usage.mcp.needs_auth"))
                        .text_color(theme.danger_muted),
                );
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
            if let Some(names) = &row.names {
                let available = names
                    .iter()
                    .filter(|n| match &row.draft {
                        Some(draft) => !draft.contains(*n),
                        None => !record.disabled_tools.contains(n),
                    })
                    .count();
                let selector = format!("mcp-count-{id}-{available}-{}", names.len());
                info = info.child(
                    widgets::row_description(
                        theme,
                        t!(
                            "settings_providers_usage.mcp.count",
                            available = available,
                            total = names.len()
                        ),
                    )
                    .debug_selector(move || selector.clone()),
                );
            } else if let Some(count) = record.tool_count
                && row.error.is_none()
                && !busy
            {
                info = info.child(widgets::row_description(
                    theme,
                    t!("settings_providers_usage.mcp.total", count = count),
                ));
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
            let key = id.to_owned();
            if !busy && !editing {
                controls = controls.child(
                    action(
                        widgets::ghost_action(theme),
                        format!("mcp-preset-more-{id}"),
                        theme,
                    )
                    .aria_label(t!(
                        "settings_providers_usage.mcp.more",
                        name = name.as_str()
                    ))
                    .hover(|s| widgets::ghost_hover(theme, s))
                    .aria_expanded(row.expanded)
                    .when(row.expanded, |s| s.bg(theme.element_hover))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        if let Some(row) = page.presets.rows.get_mut(&key) {
                            row.expanded = !row.expanded;
                        }
                        cx.notify();
                    }))
                    .child(
                        icons::icon(icons::MENU_DOTS)
                            .size(px(16.))
                            .text_color(theme.text_muted),
                    ),
                );
            }
        } else {
            heading = heading.child(widgets::badge(
                theme,
                if matches!(id, "figma" | "playwright") {
                    t!("settings_providers_usage.mcp.local")
                } else {
                    t!("settings_providers_usage.mcp.remote")
                },
            ));
            // One quiet line per row: what the service needs or asks for
            // waits for the user's own request (see `connect::panel`).
            info = info.child(heading).child(
                widgets::row_description(theme, summary(id))
                    .debug_selector(move || format!("mcp-preset-summary-{id}")),
            );
            if ready && let Some(&method) = preset.methods.first() {
                controls = controls.child(connect::method_button(
                    theme,
                    id,
                    "connect",
                    method,
                    t!("settings_providers_usage.mcp.connect"),
                    cx,
                ));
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
        let selector = format!("mcp-preset-{id}");
        let mut column = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .track_focus(&row.focus)
            .tab_group()
            .anchor_scroll(Some(row.anchor.clone()))
            .flex_none()
            .flex()
            .flex_col()
            .child(
                widgets::card_row()
                    .items_start()
                    .child(logo(id, theme))
                    .child(info)
                    .child(controls),
            );
        // Everything the row shows below itself shares one inset detail
        // area behind a divider, so it reads as part of this server's card.
        let mut details = widgets::card_details();
        let mut detail_count = 0usize;
        if let Some(error) = row
            .error
            .or(preset.auth_error.filter(|_| !row.connecting()))
        {
            let selector = format!("mcp-preset-error-{id}");
            detail_count += 1;
            details = details.child(
                widgets::error_strip(theme, error_text(error))
                    .mt(px(0.0))
                    .debug_selector(move || selector.clone()),
            );
        }
        if id == "playwright"
            && matches!(
                row.error,
                Some(
                    PresetError::MissingRuntime
                        | PresetError::NodeTooOld
                        | PresetError::InvalidNodeVersion
                        | PresetError::NodeExecutionFailed
                        | PresetError::MissingNpx
                        | PresetError::NpxExecutionFailed
                )
            )
        {
            detail_count += 1;
            details = details.child(
                div().flex().child(
                    button(
                        theme,
                        "mcp-preset-node-download".into(),
                        t!("settings_providers_usage.mcp.download_node"),
                    )
                    .role(gpui::Role::Link)
                    .text_color(theme.accent)
                    .on_click(|_, _, cx| cx.open_url("https://nodejs.org/en/download")),
                ),
            );
        }
        if row.connecting() {
            let key = id.to_owned();
            column = column.on_key_down(cx.listener(
                move |page, ev: &gpui::KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" {
                        page.cancel_connect(&key, window, cx);
                        cx.stop_propagation();
                    }
                },
            ));
        }
        if self.presets.read_failed && matches!(row.connection, Connection::Refreshing(_)) {
            detail_count += 1;
            details = details.child(
                div().flex().child(
                    button(
                        theme,
                        format!("mcp-preset-reload-{id}"),
                        t!("settings_providers_usage.mcp.reload"),
                    )
                    .on_click(cx.listener(|page, _, _, cx| page.load(cx))),
                ),
            );
        } else if let Some(panel) = connect::panel(theme, preset, row, cx) {
            detail_count += 1;
            details = details.child(panel);
        }
        if let Some(op) = op
            && !matches!(op, Operation::Connect(_))
        {
            let label = match op {
                Operation::Test | Operation::Manage => t!("settings_providers_usage.mcp.testing"),
                Operation::Remove => t!("settings_providers_usage.mcp.removing"),
                _ => t!("settings_providers_usage.mcp.saving"),
            };
            let mut line = div()
                .flex()
                .items_center()
                .gap_2()
                .child(widgets::row_description(theme, label));
            if matches!(op, Operation::Test | Operation::Manage) {
                let key = id.to_owned();
                line = line.child(
                    button(
                        theme,
                        format!("mcp-preset-cancel-{id}"),
                        t!("settings_providers_usage.mcp.cancel"),
                    )
                    .on_click(cx.listener(move |page, _, window, cx| {
                        if let Some(row) = page.presets.rows.get_mut(&key) {
                            window.focus(&row.focus, cx);
                            row.request = None;
                        }
                        cx.notify();
                    })),
                );
            }
            detail_count += 1;
            details = details.child(line);
        }
        if row.expanded
            && !busy
            && let Some(record) = &preset.installation
        {
            let mut panel = div().flex().flex_col().gap_2();
            if !editing {
                let mut commands = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_1();
                let expected = record.installation_id;
                if !conflict {
                    if available {
                        commands = connect::account_actions(commands, theme, preset, cx);
                    }
                    for (slug, label, op) in [
                        (
                            "test",
                            t!("settings_providers_usage.mcp.test_connection"),
                            Operation::Test,
                        ),
                        (
                            "manage",
                            t!("settings_providers_usage.mcp.manage"),
                            Operation::Manage,
                        ),
                    ] {
                        let key = id.to_owned();
                        commands = commands.child(
                            button(theme, format!("mcp-preset-{slug}-{id}"), label).on_click(
                                cx.listener(move |page, _, window, cx| {
                                    page.preset_request(&key, expected, op, window, cx)
                                }),
                            ),
                        );
                    }
                }
                let key = id.to_owned();
                commands = commands.child(
                    button(
                        theme,
                        format!("mcp-preset-remove-{id}"),
                        t!("settings_providers_usage.mcp.remove"),
                    )
                    .text_color(theme.danger_muted)
                    .on_click(cx.listener(move |page, _, window, cx| {
                        page.confirm_remove = Some(RemoveConfirm {
                            name: name.clone(),
                            preset: Some((key.clone(), expected)),
                            cancel: cx.focus_handle(),
                            confirm: cx.focus_handle(),
                            previous: window.focused(cx),
                            focus_pending: true,
                        });
                        cx.notify();
                    })),
                );
                panel = panel.child(commands);
                if record.repair_hint == Some(PresetRepairHint::InstallPlaywrightBrowser) {
                    panel = panel.child(widgets::row_description(
                        theme,
                        t!("settings_providers_usage.mcp.browser_repair"),
                    ));
                }
            }
            if let Some(names) = &row.names {
                panel = panel.child(tool_list(theme, id, record, names, row.draft.as_ref(), cx));
            }
            detail_count += 1;
            details = details.child(panel);
        }
        if detail_count > 0 {
            column = column.child(widgets::card_divider(theme)).child(details);
        }
        column.into_any_element()
    }
}

fn tool_list(
    theme: &Theme,
    id: &str,
    record: &InstallationView,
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
    let key = id.to_owned();
    let cancel = button(
        theme,
        format!("mcp-preset-cancel-{id}"),
        t!("settings_providers_usage.mcp.cancel"),
    )
    .on_click(cx.listener(move |page, _, window, cx| {
        if let Some(row) = page.presets.rows.get_mut(&key) {
            window.focus(&row.focus, cx);
            row.draft = None;
            row.error = None;
        }
        cx.notify();
    }));
    let key = id.to_owned();
    let expected = record.installation_id;
    let save = action(
        widgets::outlined_action(theme),
        format!("mcp-preset-save-{id}"),
        theme,
    )
    .aria_label(t!("settings_providers_usage.mcp.save"))
    .child(t!("settings_providers_usage.mcp.save"))
    .on_click(cx.listener(move |page, _, window, cx| {
        page.preset_request(&key, expected, Operation::Save, window, cx)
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
        assert_eq!(icons::Assets.list("mcp/").unwrap().len(), 5);
        for id in ["github", "context7", "deepwiki", "playwright", "figma"] {
            assert_ne!(mark(id), icons::CUBE);
            assert!(icons::Assets.load(mark(id)).unwrap().is_some());
            for field in ["summary", "note"] {
                let key = format!("settings_providers_usage.mcp.{id}_{field}");
                for locale in ["en-US", "zh-CN"] {
                    let text = t!(key.as_str(), locale = locale);
                    assert!(!text.is_empty() && text != key, "{key} in {locale}");
                }
            }
        }
        assert_eq!(mark("new-service"), icons::CUBE);
    }
}
