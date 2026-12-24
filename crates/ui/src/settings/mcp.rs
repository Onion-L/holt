//! Manual MCP definitions and the engine's read-only preset catalog share
//! one page. Only manual definitions ever enter the editor or JSON payloads.

mod presets;

use std::collections::BTreeMap;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, Focusable, IntoElement, Render, SharedString,
    Task, Window, div, prelude::*, px,
};
use holt_rpc::methods;

use crate::{
    composer::ComposerInput,
    i18n::t,
    popover::{self, Loadable},
    settings::widgets,
    state::AppState,
    theme::Theme,
};

use presets::{ManageDialog, MenuOwner};

/// What the MCP page asks the shell to report: the shared toast stack.
/// Row-internal state never grows an error line; everything transient
/// rides these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpPageEvent {
    Error(SharedString),
    Success(SharedString),
}

impl EventEmitter<McpPageEvent> for McpPage {}

/// One server as the Get reply shapes it — the flat, hand-editable entry
/// form the engine serves.
#[derive(Debug, Clone, Default, PartialEq)]
struct McpServerView {
    name: String,
    enabled: bool,
    startup_timeout_ms: u64,
    tool_timeout_ms: u64,
    command: Option<String>,
    url: Option<String>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    headers: BTreeMap<String, String>,
    bearer_token_env_var: Option<String>,
    enabled_tools: Vec<String>,
    disabled_tools: Vec<String>,
}

impl McpServerView {
    fn parse(value: &serde_json::Value) -> Self {
        let str_field = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let list_field = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let map_field = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_object)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|(name, value)| {
                            value
                                .as_str()
                                .map(|value| (name.clone(), value.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            name: str_field("name").unwrap_or_default(),
            enabled: value
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            // The Get view always carries the shared fields explicitly;
            // defaults fill in for older replies.
            startup_timeout_ms: value
                .get("startupTimeoutMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(10_000),
            tool_timeout_ms: value
                .get("toolTimeoutMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(60_000),
            command: str_field("command"),
            url: str_field("url"),
            args: list_field("args"),
            env: map_field("env"),
            cwd: str_field("cwd"),
            headers: map_field("headers"),
            bearer_token_env_var: str_field("bearerTokenEnvVar"),
            enabled_tools: list_field("enabledTools"),
            disabled_tools: list_field("disabledTools"),
        }
    }

    /// The flat Save payload — exactly the entry shape a hand edit or the
    /// engine's strict parse expects.
    fn to_payload(&self) -> serde_json::Value {
        let mut payload = serde_json::Map::new();
        if let Some(command) = &self.command {
            payload.insert("command".into(), serde_json::json!(command));
        }
        if let Some(url) = &self.url {
            payload.insert("url".into(), serde_json::json!(url));
        }
        if !self.args.is_empty() {
            payload.insert("args".into(), serde_json::json!(self.args));
        }
        if !self.env.is_empty() {
            payload.insert("env".into(), serde_json::json!(self.env));
        }
        if let Some(cwd) = &self.cwd {
            payload.insert("cwd".into(), serde_json::json!(cwd));
        }
        if !self.headers.is_empty() {
            payload.insert("headers".into(), serde_json::json!(self.headers));
        }
        if let Some(var) = &self.bearer_token_env_var {
            payload.insert("bearerTokenEnvVar".into(), serde_json::json!(var));
        }
        if !self.enabled {
            payload.insert("enabled".into(), serde_json::json!(false));
        }
        if self.startup_timeout_ms != 10_000 {
            payload.insert(
                "startupTimeoutMs".into(),
                serde_json::json!(self.startup_timeout_ms),
            );
        }
        if self.tool_timeout_ms != 60_000 {
            payload.insert(
                "toolTimeoutMs".into(),
                serde_json::json!(self.tool_timeout_ms),
            );
        }
        if !self.enabled_tools.is_empty() {
            payload.insert("enabledTools".into(), serde_json::json!(self.enabled_tools));
        }
        if !self.disabled_tools.is_empty() {
            payload.insert(
                "disabledTools".into(),
                serde_json::json!(self.disabled_tools),
            );
        }
        serde_json::Value::Object(payload)
    }

    /// The row's transport summary: the stdio command line or the URL.
    fn transport_summary(&self) -> String {
        if let Some(command) = &self.command {
            if self.args.is_empty() {
                command.clone()
            } else {
                format!("{} {}", command, self.args.join(" "))
            }
        } else if let Some(url) = &self.url {
            url.clone()
        } else {
            t!("settings_providers_usage.mcp.no_transport").into_owned()
        }
    }

    fn is_http(&self) -> bool {
        self.url.is_some()
    }
}

#[derive(Debug, Default)]
struct ImportBatch {
    entries: Vec<(String, McpServerView)>,
    errors: Vec<String>,
}

/// Parse pasted JSON into importable entries (ADR-mcp-servers-join-as-engine-clients-behind-the-gate ticket 08): the
/// Claude-style `{"mcpServers": {…}}` wrapper maps names from its keys; a
/// bare single-server object takes its name from a `"name"` field. Only
/// the essentials pre-validate here — the engine's strict parse is the
/// authority and its errors surface per entry.
fn parse_import(text: &str) -> Result<ImportBatch, String> {
    let value: serde_json::Value = serde_json::from_str(text.trim()).map_err(|error| {
        t!(
            "settings_providers_usage.mcp.import_not_json",
            error = error
        )
        .into_owned()
    })?;
    let entries: Vec<(String, serde_json::Value)> = if let Some(map) = value
        .get("mcpServers")
        .and_then(serde_json::Value::as_object)
    {
        map.iter()
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect()
    } else if value
        .as_object()
        .is_some_and(|object| object.contains_key("command") || object.contains_key("url"))
    {
        let name = value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| t!("settings_providers_usage.mcp.import_bare_name").into_owned())?;
        vec![(name.to_string(), value)]
    } else {
        return Err(t!("settings_providers_usage.mcp.import_expected").into_owned());
    };
    if entries.is_empty() {
        return Err(t!("settings_providers_usage.mcp.import_no_servers").into_owned());
    }
    let mut batch = ImportBatch::default();
    for (name, server) in entries {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            batch.errors.push(
                t!(
                    "settings_providers_usage.mcp.import_bad_name",
                    name = name.as_str()
                )
                .into_owned(),
            );
            continue;
        }
        let mut view = McpServerView::parse(&server);
        view.name = name.clone();
        if view.command.is_none() && view.url.is_none() {
            batch.errors.push(
                t!(
                    "settings_providers_usage.mcp.import_needs_transport",
                    name = name.as_str()
                )
                .into_owned(),
            );
            continue;
        }
        batch.entries.push((name, view));
    }
    if batch.entries.is_empty() {
        return Err(batch.errors.join("\n"));
    }
    Ok(batch)
}

/// What a probe reported, held per server name until the next probe.
/// Success carries only the count — the tools themselves show up in the
/// transcript the moment the model calls one. A failure leaves nothing:
/// the slot reverts and the toast carries the reason.
#[derive(Debug, Clone)]
enum ProbeView {
    Running,
    Ok {
        tool_count: usize,
        at: std::time::Instant,
    },
}

/// Which transport the editor dialog is filling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorTransport {
    Stdio,
    Http,
}

/// Which input mode the ADD dialog is in: the structured form, or a
/// pasted `{"mcpServers": …}` JSON blob (import). Editing an existing
/// server is form-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorMode {
    Form,
    Json,
}

/// The add/edit dialog. Plain fields ride `ComposerInput` entities; the
/// editing target (`None` = adding) names the server being replaced.
struct McpEditor {
    editing: Option<String>,
    mode: EditorMode,
    json: Entity<ComposerInput>,
    transport: EditorTransport,
    name: Entity<ComposerInput>,
    command: Entity<ComposerInput>,
    args: Entity<ComposerInput>,
    env: Entity<ComposerInput>,
    cwd: Entity<ComposerInput>,
    url: Entity<ComposerInput>,
    headers: Entity<ComposerInput>,
    bearer: Entity<ComposerInput>,
    startup_timeout: Entity<ComposerInput>,
    tool_timeout: Entity<ComposerInput>,
    enabled: bool,
    conflicts: Vec<String>,
    imported: Vec<String>,
    focus_pending: bool,
    /// The last save's failure, shown inline until the form changes.
    error: Option<String>,
}

/// Parse `KEY=VALUE` lines — the env field's wire form. The value keeps
/// any `:` or later `=` it carries.
fn parse_env_lines(text: &str) -> BTreeMap<String, String> {
    parse_pair_lines(text, '=')
}

/// Parse `Header-Name: value` lines — the headers field's wire form. The
/// value keeps any `=` it carries.
fn parse_header_lines(text: &str) -> BTreeMap<String, String> {
    parse_pair_lines(text, ':')
}

fn parse_pair_lines(text: &str, separator: char) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let split = line
            .split_once(separator)
            .map(|(name, value)| (name.trim(), value.trim()))
            .filter(|(name, _)| !name.is_empty());
        if let Some((name, value)) = split {
            map.insert(name.to_string(), value.to_string());
        }
    }
    map
}

#[derive(Default)]
struct ImportReport {
    saved: Vec<String>,
    conflicts: Vec<String>,
    errors: Vec<String>,
}

fn reserved(name: &str) -> String {
    t!("settings_providers_usage.mcp.reserved", name = name).into_owned()
}

async fn import_entries(client: &holt_rpc::RpcClient, batch: ImportBatch) -> ImportReport {
    let mut report = ImportReport {
        errors: batch.errors,
        ..Default::default()
    };
    for (name, server) in batch.entries {
        match client
            .call(
                methods::SAVE_MCP_SERVER,
                serde_json::json!({ "name": name, "server": server.to_payload() }),
            )
            .await
        {
            Ok(_) => report.saved.push(name),
            Err(error) if error.code() == Some(holt_rpc::RpcErrorCode::McpNameConflict) => {
                report.errors.push(reserved(&name));
                report.conflicts.push(name);
            }
            Err(error) => report.errors.push(
                t!(
                    "settings_providers_usage.mcp.import_entry_failed",
                    name = name.as_str(),
                    error = error
                )
                .into_owned(),
            ),
        }
    }
    report
}

fn tab_navigation(event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut App) {
    if event.keystroke.key == "tab" {
        if event.keystroke.modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        cx.stop_propagation();
    }
}

fn action(base: gpui::Div, id: String, theme: &Theme) -> gpui::Stateful<gpui::Div> {
    let accent = theme.accent;
    base.id(SharedString::from(id.clone()))
        .debug_selector(move || id.clone())
        .role(gpui::Role::Button)
        .tab_index(0)
        .cursor_pointer()
        .focus_visible(move |s| s.bg(accent.opacity(0.18)).text_color(accent))
}

pub struct McpPage {
    presets: presets::Presets,
    scroll: gpui::ScrollHandle,
    focus: gpui::FocusHandle,
    focus_pending: bool,
    revision: u64,
    state: Entity<AppState>,
    servers: Loadable<Vec<McpServerView>>,
    validation_error: Option<String>,
    editor: Option<McpEditor>,
    probe: BTreeMap<String, ProbeView>,
    /// The last enabled-toggle flip and when it happened — the animated
    /// switch plays its slide only inside a short window after the click,
    /// so loads and reloads never replay every knob slide at once (the
    /// Skills page's pattern).
    toggle_flip: Option<(String, std::time::Instant)>,
    /// The open Manage-tools dialog (one at a time).
    manage: Option<ManageDialog>,
    /// The page's toast emissions for tests: no shell is mounted to read
    /// the real stack.
    #[cfg(test)]
    test_toasts: Vec<(bool, String)>,
    /// The focus handle a connect-dialog stage transition asked to start
    /// with; consumed by the next render of the dialog.
    connect_focus: Option<gpui::FocusHandle>,
    /// The server awaiting remove confirmation in a modal dialog.
    confirm_remove: Option<RemoveConfirm>,
    /// One slot per in-flight RPC: a dropped gpui `Task` cancels its
    /// future, so concurrent actions (a probe plus an enabled toggle)
    /// must not evict each other.
    tasks: Vec<Task<()>>,
}

struct RemoveConfirm {
    preset: Option<(String, uuid::Uuid)>,
    previous: Option<gpui::FocusHandle>,
    name: String,
    cancel: gpui::FocusHandle,
    confirm: gpui::FocusHandle,
    focus_pending: bool,
}

impl McpPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut page = Self {
            state,
            servers: Loadable::Idle,
            presets: presets::Presets::new(cx),
            scroll: Default::default(),
            focus: cx.focus_handle().tab_stop(false),
            focus_pending: true,
            revision: 0,
            validation_error: None,
            editor: None,
            probe: BTreeMap::new(),
            toggle_flip: None,
            manage: None,
            #[cfg(test)]
            test_toasts: Vec::new(),
            connect_focus: None,
            confirm_remove: None,
            tasks: Vec::new(),
        };
        page.load(cx);
        page
    }

    /// Surface a failure through the shell's top-right error toast.
    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        let message = message.into();
        // The shell's subscriber turns this into a top-right toast; the
        // test sink reads the same emissions without a shell.
        #[cfg(test)]
        self.test_toasts.push((false, message.to_string()));
        cx.emit(McpPageEvent::Error(message));
        cx.notify();
    }

    /// Surface a completed action through the shell's success toast.
    fn pass(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        let message = message.into();
        #[cfg(test)]
        self.test_toasts.push((true, message.to_string()));
        cx.emit(McpPageEvent::Success(message));
        cx.notify();
    }

    fn engine_call(
        &mut self,
        cx: &mut Context<Self>,
        method: &'static str,
        params: serde_json::Value,
        then: impl FnOnce(&mut Self, serde_json::Value, &mut Context<Self>) + 'static,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.servers = Loadable::Error(crate::state::engine_not_connected().into());
            return;
        };
        let revision = self.revision;
        let name = params["name"].as_str().map(str::to_owned);
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            this.update(cx, |page, cx| {
                if method == methods::GET_MCP_SETTINGS && revision != page.revision {
                    return;
                }
                match result {
                    Ok(value) => {
                        if matches!(
                            method,
                            methods::SAVE_MCP_SERVER | methods::REMOVE_MCP_SERVER
                        ) {
                            page.editor = None;
                            page.confirm_remove = None;
                            if revision != page.revision {
                                page.load(cx);
                                return;
                            }
                        }
                        then(page, value, cx);
                    }
                    Err(error) if error.code() == Some(holt_rpc::RpcErrorCode::McpNameConflict) => {
                        if let (Some(editor), Some(name)) = (page.editor.as_mut(), name) {
                            editor.error = Some(reserved(&name));
                            editor.conflicts = vec![name];
                        }
                        page.load(cx);
                    }
                    Err(_)
                        if method == methods::GET_MCP_SETTINGS
                            && page.servers.ready().is_some() =>
                    {
                        page.presets.read_failed = true;
                    }
                    Err(holt_rpc::RpcError::UnknownMethod(_)) => {
                        page.servers = Loadable::Error(
                            t!("settings_providers_usage.mcp.version_skew").into_owned(),
                        );
                    }
                    Err(error) => {
                        if let Some(editor) = page.editor.as_mut() {
                            editor.error = Some(error.to_string());
                        } else {
                            page.servers = Loadable::Error(error.to_string());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Fresh Get: definitions plus any file-level validation error.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.engine_call(
            cx,
            methods::GET_MCP_SETTINGS,
            serde_json::json!({}),
            |page, value, _cx| page.apply_state(value),
        );
    }

    fn save(&mut self, cx: &mut Context<Self>, name: String, server: McpServerView) {
        self.engine_call(
            cx,
            methods::SAVE_MCP_SERVER,
            serde_json::json!({ "name": name, "server": server.to_payload() }),
            |page, value, _| page.apply_state(value),
        );
    }

    fn remove(&mut self, cx: &mut Context<Self>, name: String) {
        self.engine_call(
            cx,
            methods::REMOVE_MCP_SERVER,
            serde_json::json!({ "name": name }),
            |page, value, _| page.apply_state(value),
        );
    }

    fn import(&mut self, cx: &mut Context<Self>, entries: ImportBatch) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.tasks.push(cx.spawn(async move |this, cx| {
            let report = import_entries(engine.client(), entries).await;
            this.update(cx, |page, cx| {
                if report.errors.is_empty() {
                    page.editor = None;
                } else if let Some(editor) = page.editor.as_mut() {
                    editor.conflicts = report.conflicts;
                    editor.error = Some(report.errors.join("\n"));
                    editor.imported = report.saved;
                }
                page.load(cx);
            })
            .ok();
        }));
    }

    fn probe(&mut self, cx: &mut Context<Self>, name: String) {
        self.probe.insert(name.clone(), ProbeView::Running);
        self.engine_call(
            cx,
            methods::TEST_MCP_SERVER,
            serde_json::json!({ "name": name }),
            move |page, value, cx| {
                let succeeded = value["status"] == "ok";
                if succeeded {
                    page.probe.insert(
                        name.clone(),
                        ProbeView::Ok {
                            tool_count: value["toolCount"].as_u64().unwrap_or(0) as usize,
                            at: std::time::Instant::now(),
                        },
                    );
                } else {
                    // A failure leaves no line behind: the slot reverts to
                    // the menu trigger and the toast carries the reason.
                    page.probe.remove(&name);
                    let fallback = t!("settings_providers_usage.mcp.test_failed_default");
                    let reason = value["reason"].as_str().unwrap_or(fallback.as_ref());
                    page.fail(
                        t!("settings_providers_usage.mcp.test_failed", reason = reason),
                        cx,
                    );
                }
                cx.notify();
                // The ✓ pill is a transient confirmation: back to Test
                // after a few seconds. The landing time guards against a
                // stale timer wiping a fresher re-test's result. The delay
                // rides gpui's own executor timer — this future runs on
                // gpui's scheduler, which is no tokio runtime, so a
                // `tokio::time::sleep` here would abort the app.
                if succeeded {
                    let revert = name.clone();
                    let timer = cx
                        .background_executor()
                        .timer(std::time::Duration::from_secs(2));
                    page.tasks.push(cx.spawn(async move |this, cx| {
                        timer.await;
                        this.update(cx, |page, cx| {
                            if matches!(
                                page.probe.get(&revert),
                                Some(ProbeView::Ok { at, .. })
                                    if at.elapsed() >= std::time::Duration::from_secs(2)
                            ) {
                                page.probe.remove(&revert);
                                cx.notify();
                            }
                        })
                        .ok();
                    }));
                }
            },
        );
    }

    fn apply_state(&mut self, value: serde_json::Value) {
        self.revision += 1;
        self.presets.apply(&value);
        if self
            .confirm_remove
            .as_ref()
            .and_then(|c| c.preset.as_ref())
            .is_some_and(|(id, expected)| {
                self.presets
                    .installation(id)
                    .is_none_or(|r| r.installation_id != *expected)
            })
        {
            self.confirm_remove = None;
        }
        self.servers = Loadable::Ready(
            value["servers"]
                .as_array()
                .map(|rows| rows.iter().map(McpServerView::parse).collect())
                .unwrap_or_default(),
        );
        self.validation_error = value["validationError"].as_str().map(str::to_string);
        // Probe results for vanished servers go with them.
        let live: Vec<&String> = match &self.servers {
            Loadable::Ready(servers) => servers.iter().map(|server| &server.name).collect(),
            _ => Vec::new(),
        };
        self.probe.retain(|name, _| live.contains(&name));
    }

    fn open_editor(&mut self, server: Option<&McpServerView>, cx: &mut Context<Self>) {
        let transport = match server {
            Some(server) if server.is_http() => EditorTransport::Http,
            _ => EditorTransport::Stdio,
        };
        let editor = McpEditor {
            editing: server.map(|server| server.name.clone()),
            mode: EditorMode::Form,
            json: cx.new(|cx| ComposerInput::new("{\n  \"mcpServers\": { … }\n}", cx)),
            transport,
            name: cx.new(|cx| {
                let mut input =
                    ComposerInput::new(t!("settings_providers_usage.mcp.placeholder_name"), cx);
                input.set_text(
                    server.map(|server| server.name.clone()).unwrap_or_default(),
                    cx,
                );
                input
            }),
            command: cx.new(|cx| {
                let mut input = ComposerInput::new("npx", cx);
                input.set_text(
                    server
                        .and_then(|server| server.command.clone())
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            args: cx.new(|cx| {
                let mut input =
                    ComposerInput::new(t!("settings_providers_usage.mcp.placeholder_args"), cx);
                input.set_text(
                    server
                        .map(|server| server.args.join("\n"))
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            env: cx.new(|cx| {
                let mut input =
                    ComposerInput::new(t!("settings_providers_usage.mcp.placeholder_env"), cx);
                input.set_text(
                    server
                        .map(|server| {
                            server
                                .env
                                .iter()
                                .map(|(name, value)| format!("{name}={value}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            cwd: cx.new(|cx| {
                let mut input =
                    ComposerInput::new(t!("settings_providers_usage.mcp.placeholder_cwd"), cx);
                input.set_text(
                    server
                        .and_then(|server| server.cwd.clone())
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            url: cx.new(|cx| {
                let mut input = ComposerInput::new("https://example.com/mcp", cx);
                input.set_text(
                    server
                        .and_then(|server| server.url.clone())
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            headers: cx.new(|cx| {
                let mut input =
                    ComposerInput::new(t!("settings_providers_usage.mcp.placeholder_headers"), cx);
                input.set_text(
                    server
                        .map(|server| {
                            server
                                .headers
                                .iter()
                                .map(|(name, value)| format!("{name}: {value}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            bearer: cx.new(|cx| {
                let mut input = ComposerInput::new("ENVIRONMENT_VARIABLE_NAME", cx);
                input.set_text(
                    server
                        .and_then(|server| server.bearer_token_env_var.clone())
                        .unwrap_or_default(),
                    cx,
                );
                input
            }),
            startup_timeout: cx.new(|cx| {
                let mut input = ComposerInput::new("10000", cx);
                input.set_text(
                    server
                        .map(|server| server.startup_timeout_ms.to_string())
                        .unwrap_or_else(|| "10000".into()),
                    cx,
                );
                input
            }),
            tool_timeout: cx.new(|cx| {
                let mut input = ComposerInput::new("60000", cx);
                input.set_text(
                    server
                        .map(|server| server.tool_timeout_ms.to_string())
                        .unwrap_or_else(|| "60000".into()),
                    cx,
                );
                input
            }),
            enabled: server.map(|server| server.enabled).unwrap_or(true),
            error: None,
            conflicts: vec![],
            imported: vec![],
            focus_pending: true,
        };
        self.editor = Some(editor);
        self.confirm_remove = None;
        cx.notify();
    }

    /// Build the Save payload from the form. Returns the name error first —
    /// the engine re-validates everything strictly anyway.
    fn editor_server(&self, cx: &App) -> Result<(String, McpServerView), String> {
        let editor = self.editor.as_ref().expect("editor open");
        let name = editor.name.read(cx).text().trim().to_string();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(t!("settings_providers_usage.mcp.error_name_invalid").into_owned());
        }
        let parse_ms = |input: &Entity<ComposerInput>, default: u64| -> Result<u64, String> {
            let text = input.read(cx).text().trim().to_string();
            if text.is_empty() {
                return Ok(default);
            }
            text.parse::<u64>().map_err(|_| {
                t!(
                    "settings_providers_usage.mcp.error_timeout",
                    text = text.as_str()
                )
                .into_owned()
            })
        };
        let mut server = McpServerView {
            name: name.clone(),
            enabled: editor.enabled,
            startup_timeout_ms: parse_ms(&editor.startup_timeout, 10_000)?,
            tool_timeout_ms: parse_ms(&editor.tool_timeout, 60_000)?,
            ..Default::default()
        };
        match editor.transport {
            EditorTransport::Stdio => {
                let command = editor.command.read(cx).text().trim().to_string();
                if command.is_empty() {
                    return Err(
                        t!("settings_providers_usage.mcp.error_command_required").into_owned()
                    );
                }
                server.command = Some(command);
                server.args = editor
                    .args
                    .read(cx)
                    .text()
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect();
                server.env = parse_env_lines(editor.env.read(cx).text());
                let cwd = editor.cwd.read(cx).text().trim().to_string();
                server.cwd = (!cwd.is_empty()).then_some(cwd);
            }
            EditorTransport::Http => {
                let url = editor.url.read(cx).text().trim().to_string();
                if url.is_empty() {
                    return Err(t!("settings_providers_usage.mcp.error_url_required").into_owned());
                }
                server.url = Some(url);
                server.headers = parse_header_lines(editor.headers.read(cx).text());
                let bearer = editor.bearer.read(cx).text().trim().to_string();
                server.bearer_token_env_var = (!bearer.is_empty()).then_some(bearer);
            }
        }
        Ok((name, server))
    }

    fn render_header(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = div().flex().flex_wrap().items_center().gap_2();
        for (slug, label, mode, base) in [
            (
                "import",
                t!("settings_providers_usage.mcp.import_json"),
                EditorMode::Json,
                widgets::quiet_text_button(theme),
            ),
            (
                "add",
                t!("settings_providers_usage.mcp.manual"),
                EditorMode::Form,
                widgets::card_action(theme).child(
                    crate::icons::icon(crate::icons::PLUS)
                        .size(px(14.))
                        .text_color(theme.text),
                ),
            ),
        ] {
            let button = action(base, format!("mcp-open-{slug}"), theme)
                .aria_label(label.clone())
                .hover(|s| widgets::ghost_hover(theme, s))
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.open_editor(None, cx);
                    if let Some(editor) = page.editor.as_mut() {
                        editor.mode = mode;
                    }
                }));
            bar = bar.child(button.child(label));
        }
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                widgets::page_header(theme, &t!("settings_providers_usage.mcp.page_title"), None)
                    .debug_selector(|| "mcp-title".into()),
            )
            .child(bar)
            .into_any_element()
    }

    fn render_server_row(
        &mut self,
        theme: &Theme,
        server: &McpServerView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = server.name.clone();
        let toggle_theme = theme.clone();
        let toggle_server = server.clone();
        let toggle_name = name.clone();
        let animating = self.toggle_flip.as_ref().is_some_and(|(flipped, at)| {
            flipped == &name
                && at.elapsed()
                    < std::time::Duration::from_millis(400).mul_f32(crate::motion::speed_scale())
        });
        let switch = if animating {
            // The state in the key restarts gpui's element-id-keyed clock,
            // so the flip plays exactly once as the transition.
            widgets::animated_toggle_switch(
                &toggle_theme,
                server.enabled,
                format!("mcp-switch-{name}-{}", server.enabled),
            )
        } else {
            widgets::toggle_switch(&toggle_theme, server.enabled)
        };
        // Match the preset rows' switch and menu positions.
        let mut row = widgets::card_row()
            .gap_2()
            .child(
                widgets::card_tile(
                    theme,
                    crate::icons::icon(crate::icons::CUBE)
                        .size(px(18.0))
                        .text_color(theme.text_muted)
                        .into_any_element(),
                )
                .mr_1(),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(widgets::ROW_TITLE_SIZE))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if server.enabled {
                                theme.text
                            } else {
                                theme.text_muted
                            })
                            .child(SharedString::from(server.name.clone())),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(11.5))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(format!(
                                "{} · {} · {}",
                                t!("settings_providers_usage.mcp.custom"),
                                if server.is_http() { "http" } else { "stdio" },
                                server.transport_summary()
                            ))),
                    ),
            )
            .child(
                action(div(), format!("mcp-toggle-{name}"), theme)
                    .role(gpui::Role::Switch)
                    .aria_toggled(server.enabled.into())
                    .aria_label(t!(
                        "settings_providers_usage.mcp.switch",
                        name = name.as_str()
                    ))
                    .flex_none()
                    .p_1()
                    .cursor_pointer()
                    .on_click(cx.listener(move |page, _, _, cx| {
                        let mut server = toggle_server.clone();
                        server.enabled = !server.enabled;
                        page.save(cx, toggle_name.clone(), server);
                        page.toggle_flip = Some((toggle_name.clone(), std::time::Instant::now()));
                    }))
                    .child(switch),
            );
        // The trigger slot: the same `···` menu the preset rows use —
        // Test, Edit, Remove — with the probe's state riding it in place
        // while a test runs ("Testing…") and a transient ✓ pill when it
        // passed (click to run again). A failure leaves no line: the slot
        // reverts and the toast carries the reason.
        let trigger = match self.probe.get(&server.name) {
            Some(ProbeView::Running) => {
                row = row.child(Self::testing_chip(theme, &name, cx));
                None
            }
            Some(ProbeView::Ok { tool_count, .. }) => {
                let count = *tool_count;
                let action_name = name.clone();
                let badge_theme = theme.clone();
                // The pill itself is the click target — a wrapper's hover
                // wash would paint under the pill's own background and
                // never show.
                row = row.child(
                    widgets::badge_active(
                        theme,
                        t!("settings_providers_usage.mcp.tools_count", count = count),
                    )
                    .id(SharedString::from(format!("mcp-test-{name}")))
                    .tab_index(0)
                    .focus_visible(|s| s.bg(theme.element_hover))
                    .cursor_pointer()
                    .hover(move |style| style.bg(badge_theme.success.opacity(0.25)))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.probe(cx, action_name.clone());
                    })),
                );
                None
            }
            _ => Some(MenuOwner::Manual(name.clone())),
        };
        if let Some(owner) = trigger {
            let open_menu = self.presets.menu.get() == Some(&owner);
            let menu_card = open_menu.then(|| self.render_row_menu_card(theme, &owner, cx));
            row = row.child(Self::more_trigger(
                theme,
                &owner,
                SharedString::from(name.clone()),
                &self.presets.menu,
                menu_card,
                cx,
            ));
        }
        row.into_any_element()
    }

    /// One labeled dialog field: label, then the bordered input.
    fn dialog_field(theme: &Theme, label: &str, input: &Entity<ComposerInput>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(widgets::field_label(theme, label))
            .child(
                div()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.input_glass_bg())
                    .child(input.clone()),
            )
    }

    fn render_editor_dialog(
        &mut self,
        theme: &Theme,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(editor) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let editing = editor.editing.clone();
        let adding = editing.is_none();
        let transport = editor.transport;
        let json_mode = adding && editor.mode == EditorMode::Json;
        let mut form = div()
            .id("mcp-form")
            .overflow_y_scroll()
            .max_h(viewport.height * 0.65)
            .mt(px(12.0))
            .flex()
            .flex_col()
            .gap(px(12.0));
        // The mode picker — adding only: the structured form, or a pasted
        // mcpServers JSON blob. Editing is form-only.
        if adding {
            let mut modes = div().flex().flex_row().gap(px(6.0));
            for (option, label) in [
                (
                    EditorMode::Form,
                    t!("settings_providers_usage.mcp.mode_form"),
                ),
                (
                    EditorMode::Json,
                    t!("settings_providers_usage.mcp.mode_json"),
                ),
            ] {
                let selected = if json_mode {
                    option == EditorMode::Json
                } else {
                    option == EditorMode::Form
                };
                let button_theme = theme.clone();
                modes = modes.child(
                    widgets::ghost_action(theme)
                        .id(SharedString::from(format!(
                            "mcp-mode-{}",
                            if option == EditorMode::Form {
                                "form"
                            } else {
                                "json"
                            }
                        )))
                        .tab_index(0)
                        .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(if selected { theme.accent } else { theme.border })
                        .when(selected, |button| {
                            button
                                .bg(theme.accent_wash)
                                .text_color(theme.accent)
                                .font_weight(gpui::FontWeight::MEDIUM)
                        })
                        .when(!selected, |button| {
                            button.hover(move |style| widgets::ghost_hover(&button_theme, style))
                        })
                        .on_click(cx.listener(move |page, _, _, cx| {
                            if let Some(editor) = page.editor.as_mut() {
                                editor.mode = option;
                                editor.focus_pending = true;
                                editor.error = None;
                                editor.conflicts.clear();
                                editor.imported.clear();
                            }
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            form = form.child(modes);
        }
        if json_mode {
            form = form.child(
                div()
                    .px(px(10.0))
                    .py(px(7.0))
                    .min_h(px(160.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.input_glass_bg())
                    .child(editor.json.clone()),
            );
        } else {
            if adding {
                form = form.child(Self::dialog_field(
                    theme,
                    &t!("settings_providers_usage.mcp.field_name"),
                    &editor.name,
                ));
            }
            // The transport picker: two segmented buttons.
            let mut transport_row = div().flex().flex_row().gap(px(6.0));
            for (option, label) in [
                (
                    EditorTransport::Stdio,
                    t!("settings_providers_usage.mcp.transport_stdio"),
                ),
                (
                    EditorTransport::Http,
                    t!("settings_providers_usage.mcp.transport_http"),
                ),
            ] {
                let selected = transport == option;
                let button_theme = theme.clone();
                transport_row = transport_row.child(
                    widgets::ghost_action(theme)
                        .id(SharedString::from(format!(
                            "mcp-transport-{}",
                            if option == EditorTransport::Stdio {
                                "stdio"
                            } else {
                                "http"
                            }
                        )))
                        .tab_index(0)
                        .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(if selected { theme.accent } else { theme.border })
                        .when(selected, |button| {
                            button
                                .bg(theme.accent_wash)
                                .text_color(theme.accent)
                                .font_weight(gpui::FontWeight::MEDIUM)
                        })
                        .when(!selected, |button| {
                            button.hover(move |style| widgets::ghost_hover(&button_theme, style))
                        })
                        .on_click(cx.listener(move |page, _, _, cx| {
                            if let Some(editor) = page.editor.as_mut() {
                                editor.transport = option;
                                editor.error = None;
                                editor.conflicts.clear();
                                editor.imported.clear();
                            }
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            form = form.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(widgets::field_label(
                        theme,
                        t!("settings_providers_usage.mcp.field_transport"),
                    ))
                    .child(transport_row),
            );
            let timeout_row =
                |left: (&str, &Entity<ComposerInput>), right: (&str, &Entity<ComposerInput>)| {
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Self::dialog_field(theme, left.0, left.1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Self::dialog_field(theme, right.0, right.1)),
                        )
                };
            match transport {
                EditorTransport::Stdio => {
                    form = form
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_command"),
                            &editor.command,
                        ))
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_arguments"),
                            &editor.args,
                        ))
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_environment"),
                            &editor.env,
                        ))
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_cwd"),
                            &editor.cwd,
                        ))
                        .child(timeout_row(
                            (
                                &t!("settings_providers_usage.mcp.field_startup_timeout"),
                                &editor.startup_timeout,
                            ),
                            (
                                &t!("settings_providers_usage.mcp.field_call_timeout"),
                                &editor.tool_timeout,
                            ),
                        ));
                }
                EditorTransport::Http => {
                    form = form
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_url"),
                            &editor.url,
                        ))
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_headers"),
                            &editor.headers,
                        ))
                        .child(Self::dialog_field(
                            theme,
                            &t!("settings_providers_usage.mcp.field_bearer"),
                            &editor.bearer,
                        ))
                        .child(timeout_row(
                            (
                                &t!("settings_providers_usage.mcp.field_startup_timeout"),
                                &editor.startup_timeout,
                            ),
                            (
                                &t!("settings_providers_usage.mcp.field_call_timeout"),
                                &editor.tool_timeout,
                            ),
                        ));
                }
            }
            // Enabled toggle.
            let enabled = editor.enabled;
            form = form.child(
                div()
                    .id("mcp-editor-enabled")
                    .tab_index(0)
                    .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |page, _, _, cx| {
                        if let Some(editor) = page.editor.as_mut() {
                            editor.enabled = !enabled;
                        }
                        cx.notify();
                    }))
                    .child(widgets::toggle_switch(theme, editor.enabled))
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text_muted)
                            .child(t!("settings_providers_usage.mcp.field_enabled")),
                    ),
            );
        }
        if let Some(error) = &editor.error {
            form = form.child(widgets::error_strip(theme, error.clone()));
            for name in &editor.imported {
                form = form.child(
                    widgets::row_description(
                        theme,
                        t!(
                            "settings_providers_usage.mcp.imported",
                            name = name.as_str()
                        ),
                    )
                    .text_color(theme.text),
                );
            }
            for id in &editor.conflicts {
                let label = format!(
                    "{} · {id}",
                    t!("settings_providers_usage.mcp.view_existing")
                );
                form = form.child(
                    action(
                        widgets::ghost_action(theme),
                        format!("mcp-existing-{id}"),
                        theme,
                    )
                    .aria_label(label.clone())
                    .child(label)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.editor = None;
                        cx.notify();
                    })),
                );
            }
        }
        let cancel_theme = theme.clone();
        let card = popover::dialog_card(theme)
            .w(px(440.0))
            .id("mcp-editor-card")
            .tab_group()
            .on_key_down(tab_navigation)
            // A mask click dismisses — the same outside-click close the
            // popover menus use.
            .on_mouse_down_out(cx.listener(|page, _, _, cx| {
                page.editor = None;
                cx.notify();
            }))
            .on_key_down(cx.listener(|page, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    page.editor = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(popover::dialog_title(
                theme,
                &match &editing {
                    Some(name) => t!(
                        "settings_providers_usage.mcp.edit_title",
                        name = name.as_str()
                    )
                    .into_owned(),
                    None => t!("settings_providers_usage.mcp.add_title").into_owned(),
                },
            ))
            .when(adding, |card| {
                card.child(
                    div()
                        .text_size(crate::typography::ui_rems(11.5))
                        .text_color(theme.text_muted)
                        .child(t!("settings_providers_usage.mcp.add_hint")),
                )
            })
            .child(form)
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
                            &t!("settings_providers_usage.mcp.cancel"),
                            "mcp-editor-cancel",
                        )
                        .id("mcp-editor-cancel")
                        .tab_index(0)
                        .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                        .hover(move |style| widgets::ghost_hover(&cancel_theme, style))
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.editor = None;
                            cx.notify();
                        })),
                    )
                    .child(if json_mode {
                        popover::btn_primary(theme, &t!("settings_providers_usage.mcp.import"))
                            .id("mcp-editor-import")
                            .tab_index(0)
                            .focus_visible(|s| {
                                s.bg(theme.accent.opacity(0.25)).text_color(theme.text)
                            })
                            .on_click(cx.listener(|page, _, _, cx| {
                                let text = page
                                    .editor
                                    .as_ref()
                                    .map(|editor| editor.json.read(cx).text().to_string())
                                    .unwrap_or_default();
                                match parse_import(&text) {
                                    Ok(entries) => page.import(cx, entries),
                                    Err(error) => {
                                        if let Some(editor) = page.editor.as_mut() {
                                            editor.conflicts.clear();
                                            editor.imported.clear();
                                            editor.error = Some(error);
                                        }
                                        cx.notify();
                                    }
                                }
                            }))
                    } else {
                        popover::btn_primary(theme, &t!("settings_providers_usage.mcp.save"))
                            .id("mcp-editor-save")
                            .tab_index(0)
                            .focus_visible(|s| {
                                s.bg(theme.accent.opacity(0.25)).text_color(theme.text)
                            })
                            .on_click(cx.listener(|page, _, _, cx| match page.editor_server(cx) {
                                Ok((name, server)) => page.save(cx, name, server),
                                Err(error) => {
                                    if let Some(editor) = page.editor.as_mut() {
                                        editor.conflicts.clear();
                                        editor.imported.clear();
                                        editor.error = Some(error);
                                    }
                                    cx.notify();
                                }
                            }))
                    }),
            )
            .into_any_element();
        popover::modal("mcp-editor-dialog", viewport, card)
    }

    fn dismiss_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(previous) = self.confirm_remove.take().and_then(|c| c.previous) {
            window.focus(&previous, cx);
        }
        cx.notify();
    }

    fn render_remove_dialog(
        &mut self,
        theme: &Theme,
        viewport: gpui::Size<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(confirm) = self.confirm_remove.as_mut() else {
            return div().into_any_element();
        };
        if std::mem::take(&mut confirm.focus_pending) {
            window.focus(&confirm.cancel, cx);
        }
        let name = confirm.name.clone();
        let preset = confirm.preset.clone();
        let body = if preset.is_some() {
            t!("settings_providers_usage.mcp.remove_preset")
        } else {
            t!("settings_providers_usage.mcp.remove_confirm_body")
        };

        let card = popover::dialog_card(theme)
            .id("mcp-remove-card")
            .debug_selector(|| "mcp-remove-card".into())
            .on_mouse_down_out(cx.listener(|page, _, window, cx| page.dismiss_remove(window, cx)))
            .tab_group()
            .on_key_down(cx.listener(|page, ev: &gpui::KeyDownEvent, window, cx| {
                if ev.keystroke.key == "tab"
                    && let Some(dialog) = &page.confirm_remove
                {
                    window.focus(
                        if dialog.cancel.is_focused(window) {
                            &dialog.confirm
                        } else {
                            &dialog.cancel
                        },
                        cx,
                    );
                    cx.stop_propagation();
                } else if ev.keystroke.key == "escape" {
                    page.dismiss_remove(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(popover::dialog_title(
                theme,
                &t!(
                    "settings_providers_usage.mcp.remove_confirm_title",
                    name = name.as_str()
                ),
            ))
            .child(div().mt(px(6.0)).child(popover::dialog_body(theme, body)))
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
                            &t!("settings_providers_usage.mcp.cancel"),
                            "mcp-remove-cancel",
                        )
                        .id("mcp-remove-cancel")
                        .track_focus(&confirm.cancel)
                        .tab_index(0)
                        .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                        .debug_selector(|| "mcp-remove-cancel".into())
                        .on_click(
                            cx.listener(|page, _, window, cx| page.dismiss_remove(window, cx)),
                        ),
                    )
                    .child(
                        popover::btn_danger(theme, &t!("settings_providers_usage.mcp.remove"))
                            .id("mcp-remove-confirm")
                            .track_focus(&confirm.confirm)
                            .tab_index(0)
                            .focus_visible(|s| {
                                s.bg(theme.accent.opacity(0.25)).text_color(theme.text)
                            })
                            .debug_selector(|| "mcp-remove-confirm".into())
                            .on_click(cx.listener(move |page, _, window, cx| {
                                page.dismiss_remove(window, cx);
                                if let Some((id, expected)) = &preset {
                                    page.preset_request(
                                        id,
                                        *expected,
                                        presets::Operation::Remove,
                                        window,
                                        cx,
                                    );
                                } else {
                                    page.remove(cx, name.clone());
                                }
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element();
        popover::modal("mcp-remove-dialog", viewport, card)
    }
}

impl Render for McpPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            window.focus(&self.focus, cx);
        }
        // The connect dialog's stage handover: focused before anything
        // builds, exactly like the editor's own pending focus. The handle
        // itself stays in the stage's state — the render-local clone would
        // die with the frame and drop the focus with it.
        if let Some(handle) = self.connect_focus.take() {
            window.focus(&handle, cx);
        }
        if let Some(editor) = &mut self.editor
            && std::mem::take(&mut editor.focus_pending)
        {
            let input = match editor.mode {
                EditorMode::Json => &editor.json,
                EditorMode::Form if editor.editing.is_none() => &editor.name,
                EditorMode::Form if editor.transport == EditorTransport::Http => &editor.url,
                EditorMode::Form => &editor.command,
            };
            window.focus(&input.focus_handle(cx), cx);
        }
        let theme = Theme::of(cx).clone();
        let body = match &self.servers {
            Loadable::Idle | Loadable::Loading => {
                popover::skeleton_rows("mcp-skeleton", &theme, 3, cx.entity_id(), cx)
                    .into_any_element()
            }
            Loadable::Error(error) => {
                widgets::error_strip(&theme, error.clone()).into_any_element()
            }
            Loadable::Ready(servers) => {
                let query = self.presets.search.read(cx).text().to_owned();
                self.render_catalog(&theme, servers.clone(), &query, cx)
            }
        };
        let mut page = widgets::wide_page_column()
            .child(self.render_header(&theme, cx))
            .child(widgets::page_subtitle(
                &theme,
                t!("settings_providers_usage.mcp.page_subtitle"),
            ));
        if let Some(error) = self.validation_error.clone() {
            page = page.child(widgets::warning_strip(
                &theme,
                t!(
                    "settings_providers_usage.mcp.invalid_file",
                    error = error.as_str()
                ),
            ));
        }
        let page = div()
            .id("mcp-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .track_focus(&self.focus)
            .tab_group()
            .on_key_down(tab_navigation)
            .on_key_down(cx.listener(|page, ev: &gpui::KeyDownEvent, window, cx| {
                if ev.keystroke.key != "escape" {
                    return;
                }
                if page.presets.search.focus_handle(cx).is_focused(window)
                    && !page.presets.search.read(cx).is_empty()
                {
                    page.presets.search.update(cx, |input, cx| {
                        input.set_text(String::new(), cx);
                    });
                    cx.stop_propagation();
                } else if page.presets.menu.is_open() {
                    page.close_row_menu(cx);
                    cx.stop_propagation();
                }
            }))
            .child(page.child(body));
        // The dialogs ride the deferred layer above everything. One at a
        // time: each is a modal, so its state never overlaps another's.
        let viewport = window.viewport_size();
        let dialog = if self.editor.is_some() {
            Some(self.render_editor_dialog(&theme, viewport, cx))
        } else if self.confirm_remove.is_some() {
            Some(self.render_remove_dialog(&theme, viewport, window, cx))
        } else if self.manage.is_some() {
            Some(self.render_manage_dialog(&theme, viewport, window, cx))
        } else {
            self.render_connect_dialog(&theme, viewport, window, cx)
        };
        if let Some(dialog) = dialog {
            return div()
                .size_full()
                .child(page)
                .child(dialog)
                .into_any_element();
        }
        page.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(value: serde_json::Value) -> McpServerView {
        McpServerView::parse(&value)
    }

    #[test]
    fn views_parse_the_flat_reply_shape() {
        let view = server(serde_json::json!({
            "name": "example",
            "command": "npx",
            "args": ["-y", "server"],
            "env": { "KEY": "value" },
            "cwd": "/tmp",
            "enabled": false,
            "enabledTools": ["echo"],
            "disabledTools": ["noisy"],
        }));
        assert_eq!(view.name, "example");
        assert!(!view.enabled);
        assert_eq!(view.command.as_deref(), Some("npx"));
        assert_eq!(view.args, vec!["-y", "server"]);
        assert_eq!(view.env.get("KEY").map(String::as_str), Some("value"));
        assert_eq!(view.cwd.as_deref(), Some("/tmp"));
        assert_eq!(view.enabled_tools, vec!["echo"]);
        assert_eq!(view.disabled_tools, vec!["noisy"]);
        assert_eq!(view.transport_summary(), "npx -y server");
        assert!(!view.is_http());
        // Older replies without the fields fall back to the defaults.
        assert_eq!(view.startup_timeout_ms, 10_000);
        assert_eq!(view.tool_timeout_ms, 60_000);

        let view = server(serde_json::json!({
            "name": "remote",
            "url": "https://example.com/mcp",
            "bearerTokenEnvVar": "TOKEN_VAR",
            "enabled": true,
        }));
        assert!(view.is_http());
        assert_eq!(view.transport_summary(), "https://example.com/mcp");
        assert_eq!(view.bearer_token_env_var.as_deref(), Some("TOKEN_VAR"));

        // Timeouts parse and survive a payload round trip.
        let view = server(serde_json::json!({
            "name": "slow",
            "command": "x",
            "startupTimeoutMs": 60000,
            "toolTimeoutMs": 120000,
        }));
        assert_eq!(view.startup_timeout_ms, 60_000);
        assert_eq!(view.tool_timeout_ms, 120_000);
        let payload = view.to_payload();
        assert_eq!(payload["startupTimeoutMs"], 60000);
        assert_eq!(payload["toolTimeoutMs"], 120000);
    }

    #[test]
    fn payloads_round_trip_through_the_flat_shape() {
        let view = server(serde_json::json!({
            "name": "example",
            "command": "npx",
            "args": ["-y", "server"],
            "enabled": false,
        }));
        let payload = view.to_payload();
        assert_eq!(payload["command"], "npx");
        assert_eq!(payload["enabled"], false);
        // Defaults stay off the wire.
        assert!(payload.get("cwd").is_none());
        assert!(payload.get("enabledTools").is_none());
    }

    #[test]
    fn env_lines_split_on_equals_only() {
        let map = parse_env_lines("A=1\nKEY=http://x/y\n# not a pair\n\nB=x=y");
        assert_eq!(map.get("A").map(String::as_str), Some("1"));
        // A URL in the value keeps its colons and slashes.
        assert_eq!(map.get("KEY").map(String::as_str), Some("http://x/y"));
        assert_eq!(map.get("B").map(String::as_str), Some("x=y"));
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn header_lines_split_on_colons_only() {
        let map = parse_header_lines("Authorization: Bearer abc=def\nX-Static: 1\nbroken");
        // An `=` inside the value never splits the header.
        assert_eq!(
            map.get("Authorization").map(String::as_str),
            Some("Bearer abc=def")
        );
        assert_eq!(map.get("X-Static").map(String::as_str), Some("1"));
        // A line without the separator is dropped, never half-parsed.
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn import_parses_the_claude_style_wrapper() {
        let entries = parse_import(
            r#"{
  "mcpServers": {
    "dashboard-icons": {
      "command": "npx",
      "args": ["-y", "mcp-remote", "https://dashboardicons.com/api/mcp"]
    }
  }
}"#,
        )
        .unwrap()
        .entries;
        assert_eq!(entries.len(), 1);
        let (name, view) = &entries[0];
        assert_eq!(name, "dashboard-icons");
        assert_eq!(view.command.as_deref(), Some("npx"));
        assert_eq!(
            view.args,
            vec!["-y", "mcp-remote", "https://dashboardicons.com/api/mcp"]
        );
        // The payload carries no name field — the engine rejects one.
        assert!(view.to_payload().get("name").is_none());
    }

    #[test]
    fn import_parses_multiple_servers_and_bare_entries() {
        let entries = parse_import(
            r#"{"mcpServers": {
                "a": { "command": "x" },
                "b": { "url": "https://b/mcp" }
            }}"#,
        )
        .unwrap()
        .entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "a");
        assert_eq!(entries[1].0, "b");
        // A bare single-server object needs an explicit name.
        let (name, view) = parse_import(r#"{ "name": "solo", "url": "https://solo/mcp" }"#)
            .unwrap()
            .entries
            .pop()
            .unwrap();
        assert_eq!(name, "solo");
        assert_eq!(view.url.as_deref(), Some("https://solo/mcp"));
    }

    #[test]
    fn import_rejects_with_the_reason_named() {
        // The assertions pin the English error copy: hold the locale lock
        // and pin the locale so a concurrent switching test can't flip it.
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        // Broken JSON.
        assert!(
            parse_import("{broken")
                .unwrap_err()
                .contains("not valid JSON")
        );
        // The wrong shape.
        assert!(
            parse_import(r#"[1, 2]"#)
                .unwrap_err()
                .contains("mcpServers")
        );
        // A bare object without a name.
        assert!(
            parse_import(r#"{ "command": "x" }"#)
                .unwrap_err()
                .contains("name field")
        );
        // An empty wrapper.
        assert!(
            parse_import(r#"{"mcpServers": {}}"#)
                .unwrap_err()
                .contains("no servers")
        );
        // An illegal server name.
        assert!(
            parse_import(r#"{"mcpServers": {"my server": {"command": "x"}}}"#)
                .unwrap_err()
                .contains("[A-Za-z0-9_-]")
        );
        // A transportless entry.
        assert!(
            parse_import(r#"{"mcpServers": {"x": {"enabled": true}}}"#)
                .unwrap_err()
                .contains("command")
        );
    }

    #[tokio::test]
    async fn import_skips_reserved_names_and_saves_the_following_entries() {
        use crate::engine_fixture::{Fixture, ScriptedProvider};
        let fixture = Fixture::new();
        let path = fixture.data_dir.path().join("mcp-presets.json");
        let original = serde_json::json!({
            "schemaVersion": 1,
            "installations": {"deepwiki": {
                "installationId": "156d89ca-8a33-423d-90b6-10b94e92bb17",
                "method": "direct", "enabled": false, "disabledTools": []
            }}
        })
        .to_string();
        std::fs::write(&path, &original).unwrap();
        let engine = fixture.engine(&ScriptedProvider::new(vec![]));
        let client = holt_rpc::memory_client(std::sync::Arc::new(engine));
        let entries = parse_import(
            r#"{"mcpServers":{"broken":{},"deepwiki":{"command":"first"},"other":{"command":"second"}}}"#,
        )
        .unwrap();
        let report = import_entries(&client, entries).await;
        assert_eq!(report.errors.len(), 2);
        assert_eq!(report.conflicts, ["deepwiki"]);
        assert_eq!(report.saved, ["other"]);
        let settings = client
            .call(methods::GET_MCP_SETTINGS, serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(settings["servers"].as_array().unwrap().len(), 1);
        assert_eq!(settings["servers"][0]["name"], "other");
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    mod connection;
    mod management;

    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeMcpEngine {
        catalog: Mutex<Option<Vec<Value>>>,
        calls: Mutex<Vec<(String, Value)>>,
        streams: Mutex<BTreeMap<String, futures::channel::mpsc::UnboundedSender<Value>>>,
        fail_next: Mutex<bool>,
        pause: Mutex<Option<Arc<tokio::sync::Notify>>>,
        servers: Mutex<Vec<Value>>,
        removed: Mutex<Vec<String>>,
    }

    impl FakeMcpEngine {
        fn snapshot(&self) -> serde_json::Value {
            let servers = self.servers.lock().unwrap().clone();
            let mut value = json!({"servers":servers,"validationError":null});
            if let Some(catalog) = &*self.catalog.lock().unwrap() {
                value["presets"] = json!(catalog);
            }
            value
        }
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for FakeMcpEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            // AppState also starts unrelated chat and connectivity subscriptions.
            if !method.contains("Mcp") {
                return Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()));
            }
            self.calls
                .lock()
                .unwrap()
                .push((method.into(), params.clone()));
            if method == methods::CONNECT_MCP_PRESET {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                self.streams
                    .lock()
                    .unwrap()
                    .insert(params["presetId"].as_str().unwrap().to_owned(), tx);
                return Ok(holt_rpc::RpcReply::Stream(Box::pin(rx)));
            }
            let snapshot = (method == methods::GET_MCP_SETTINGS).then(|| self.snapshot());
            let pause = self.pause.lock().unwrap().take();
            if let Some(release) = pause {
                release.notified().await;
            }
            let fail = std::mem::take(&mut *self.fail_next.lock().unwrap());
            if method == methods::TEST_MCP_SERVER {
                return holt_rpc::RpcReply::value(&if fail {
                    json!({"status":"failed","errorCode":"timeout"})
                } else {
                    json!({"status":"ok","toolCount":2,"toolNames":["list","read"]})
                });
            }
            if fail {
                return Err(holt_rpc::RpcError::Failed("write failed".into()));
            }
            match method {
                methods::UPDATE_MCP_PRESET | methods::REMOVE_MCP_SERVER
                    if params.get("presetId").is_some() =>
                {
                    {
                        let mut state = self.catalog.lock().unwrap();
                        let row = state
                            .as_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|p| p["id"] == params["presetId"])
                            .unwrap();
                        assert_eq!(
                            row["installation"]["installationId"],
                            params["expectedInstallationId"]
                        );
                        if method == methods::REMOVE_MCP_SERVER {
                            row["installation"] = Value::Null;
                            row["status"] = json!("available");
                        } else {
                            for key in ["enabled", "disabledTools", "readOnly"] {
                                if let Some(value) = params.get(key) {
                                    row["installation"][key] = value.clone();
                                }
                            }
                            if let Some(read_only) = params.get("readOnly").and_then(Value::as_bool)
                            {
                                row["installation"]["toolCount"] =
                                    json!(if read_only { 12 } else { 20 });
                            }
                        }
                    }
                    holt_rpc::RpcReply::value(&self.snapshot())
                }
                methods::GET_MCP_SETTINGS => holt_rpc::RpcReply::value(&snapshot.unwrap()),
                methods::REMOVE_MCP_SERVER => {
                    let name = params["name"].as_str().unwrap().to_string();
                    self.removed.lock().unwrap().push(name.clone());
                    self.servers
                        .lock()
                        .unwrap()
                        .retain(|entry| entry["name"].as_str() != Some(name.as_str()));
                    holt_rpc::RpcReply::value(&self.snapshot())
                }
                _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
            }
        }
    }

    /// The page's toast emissions, read through the page itself: the
    /// shell owns the real stack, and these tests mount the page alone.
    type Toasts = Arc<Mutex<Vec<(bool, String)>>>;

    fn mount<'a>(
        cx: &'a mut gpui::TestAppContext,
        engine: &Arc<FakeMcpEngine>,
    ) -> (
        Entity<McpPage>,
        &'a mut gpui::VisualTestContext,
        Toasts,
        impl Fn(&mut gpui::VisualTestContext) + use<>,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_reduce_motion(true);
            crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
        });
        let state = cx.new(|_| AppState::new());
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (page, visual) = cx.add_window_view(|_window, cx| McpPage::new(state, cx));

        let toasts: Toasts = Default::default();
        let sink = toasts.clone();
        let mirror = page.downgrade();
        let pump = move |visual: &mut gpui::VisualTestContext| {
            let _keep_dir = &dir;
            for _ in 0..6 {
                runtime.block_on(async { tokio::task::yield_now().await });
                visual.run_until_parked();
            }
            // Mirror the page's emissions into the sink the tests read —
            // after the park pass, so this pump's events are included. A
            // weak handle: the pump itself must never keep the page alive
            // (the leaving-settings release depends on that).
            if let Some(page) = mirror.upgrade() {
                let fresh = page.update(visual, |page, _| std::mem::take(&mut page.test_toasts));
                if !fresh.is_empty() {
                    sink.lock().unwrap().extend(fresh);
                }
            }
        };

        (page, visual, toasts, pump)
    }

    #[gpui::test]
    fn removing_a_server_asks_in_a_confirm_dialog(cx: &mut gpui::TestAppContext) {
        let engine = std::sync::Arc::new(FakeMcpEngine {
            servers: std::sync::Mutex::new(vec![serde_json::json!({
                "name": "dashboard-icons",
                "command": "npx",
                "args": ["-y", "mcp-remote", "https://dashboardicons.com/api/mcp"],
                "enabled": true,
            })]),
            ..Default::default()
        });
        let (page, visual, toasts, pump) = mount(cx, &engine);
        pump(visual);

        let more = visual
            .debug_bounds("mcp-more-manual-dashboard-icons")
            .expect("row menu trigger")
            .center();
        visual.simulate_click(more, Default::default());
        pump(visual);
        let remove_btn = visual
            .debug_bounds("mcp-menu-manual-dashboard-icons-remove")
            .expect("menu remove item")
            .center();
        visual.simulate_click(remove_btn, Default::default());
        pump(visual);
        // The menu plays its exit phase, but its logic state reads closed.
        assert!(!page.read_with(visual, |page, _| page.presets.menu.is_open()));
        assert!(visual.debug_bounds("mcp-remove-card").is_some());
        assert!(engine.removed.lock().unwrap().is_empty());

        // Cancel dismisses without removing.
        let cancel_btn = visual
            .debug_bounds("mcp-remove-cancel")
            .expect("dialog cancel button")
            .center();
        visual.simulate_click(cancel_btn, Default::default());
        pump(visual);
        assert!(visual.debug_bounds("mcp-remove-card").is_none());
        assert!(engine.removed.lock().unwrap().is_empty());

        // Escape dismisses without removing. The wall clock steps past the
        // previous menu's exit phase, so this press opens, not toggles.
        management::settle(visual);
        visual.simulate_click(more, Default::default());
        pump(visual);
        let item = visual
            .debug_bounds("mcp-menu-manual-dashboard-icons-remove")
            .expect("menu remove item again")
            .center();
        visual.simulate_click(item, Default::default());
        pump(visual);
        assert!(visual.debug_bounds("mcp-remove-card").is_some());
        visual.simulate_keystrokes("escape");
        pump(visual);
        assert!(visual.debug_bounds("mcp-remove-card").is_none());
        assert!(engine.removed.lock().unwrap().is_empty());

        // Confirm closes the modal and removes the server.
        management::settle(visual);
        visual.simulate_click(more, Default::default());
        pump(visual);
        let item = visual
            .debug_bounds("mcp-menu-manual-dashboard-icons-remove")
            .expect("menu remove item third")
            .center();
        visual.simulate_click(item, Default::default());
        pump(visual);
        let confirm_btn = visual
            .debug_bounds("mcp-remove-confirm")
            .expect("dialog confirm button")
            .center();
        visual.simulate_click(confirm_btn, Default::default());
        pump(visual);

        assert!(visual.debug_bounds("mcp-remove-card").is_none());
        assert_eq!(*engine.removed.lock().unwrap(), vec!["dashboard-icons"]);
        assert!(
            visual
                .debug_bounds("mcp-more-manual-dashboard-icons")
                .is_none()
        );
        assert!(toasts.lock().unwrap().is_empty());
        page.read_with(visual, |page, _| {
            assert!(page.confirm_remove.is_none());
            assert!(
                page.servers
                    .ready()
                    .is_some_and(|servers| servers.is_empty())
            );
        });
    }
}
