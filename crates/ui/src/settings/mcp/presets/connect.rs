//! A row owns the stream, including the authorization deadline. Only a
//! settings read confirms the installation and updates both sections.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::{Either, select};
use gpui::{ClipboardItem, Entity, Focusable, Subscription};
use holt_rpc::mcp::{ConnectEvent, ConnectMcpPreset};

use super::*;
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::settings::mcp::tab_navigation;

pub(super) enum Connection {
    Idle,
    Secret {
        method: PresetMethod,
        input: Entity<ComposerInput>,
        _submit: Subscription,
    },
    Checking,
    Authorizing {
        url: String,
        code: Option<String>,
        expires_at: u64,
        /// State-backed so the focused id outlives the frame that painted
        /// it — a handle owned only by the render pass dies with the frame
        /// and the focus goes with it.
        cancel: gpui::FocusHandle,
    },
    Testing,
    // Keep this row locked until Get resolves success or a cancel/commit race.
    Refreshing(Option<usize>),
    Retry(PresetMethod),
}

impl Row {
    pub(super) fn connecting(&self) -> bool {
        !matches!(self.connection, Connection::Idle | Connection::Retry(_))
    }
}

pub(super) fn method_button(
    theme: &Theme,
    id: &str,
    slug: &str,
    method: PresetMethod,
    label: impl Into<SharedString>,
    cx: &mut Context<McpPage>,
) -> gpui::Stateful<gpui::Div> {
    let key = id.to_owned();
    let label = label.into();
    let hover = theme.ink(0.09);
    action(
        widgets::card_action(theme)
            .min_w(CONNECT_MIN_WIDTH)
            .justify_center(),
        format!("mcp-preset-{slug}-{id}"),
        theme,
    )
    .aria_label(label.clone())
    .hover(move |s| s.bg(hover))
    .child(label)
    .on_click(cx.listener(move |page, _, window, cx| page.choose_method(&key, method, window, cx)))
}

/// What a discover row's Connect button carries. The row never grows:
/// running progress lives on the button, the interactive stages move into
/// the centered dialog, and a failure reports by toast with a Retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// No attempt: plain Connect.
    Idle,
    /// The last attempt failed; the button is Retry, carrying its method.
    Retry(PresetMethod),
    /// An attempt is in flight (checking, authorizing, testing, or a
    /// dialog holds its input).
    Running,
    /// A commit may have landed; Get is confirming. Not cancellable.
    Saving,
}

impl Stage {
    pub(super) fn of(row: &Row) -> Self {
        match &row.connection {
            Connection::Idle => Stage::Idle,
            Connection::Retry(method) => Stage::Retry(*method),
            Connection::Refreshing(_) => Stage::Saving,
            Connection::Secret { .. }
            | Connection::Checking
            | Connection::Testing
            | Connection::Authorizing { .. } => Stage::Running,
        }
    }
}

/// Whether the last failure was Playwright's runtime probe: its Retry row
/// carries the Node download link.
pub(super) fn runtime_error(row: &Row) -> bool {
    matches!(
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
}

/// The discover row's controls: the Connect button's state machine, plus
/// the Node download link when a Playwright runtime probe failed.
pub(super) fn controls(
    theme: &Theme,
    preset: &PresetView,
    stage: Stage,
    failed_runtime: bool,
    cx: &mut Context<McpPage>,
) -> gpui::Div {
    let id = preset.id.as_str();
    let mut cluster = div().flex_none().flex().items_center().gap_2();
    match stage {
        Stage::Idle => {
            if let Some(&method) = preset.methods.first() {
                cluster = cluster.child(method_button(
                    theme,
                    id,
                    "connect",
                    method,
                    t!("settings_providers_usage.mcp.connect"),
                    cx,
                ));
            }
        }
        Stage::Retry(method) => {
            let label = if method == PresetMethod::Local {
                t!("settings_providers_usage.mcp.recheck")
            } else {
                t!("settings_providers_usage.mcp.retry")
            };
            cluster = cluster.child(method_button(theme, id, "retry", method, label, cx));
            if failed_runtime {
                cluster = cluster.child(
                    button(
                        theme,
                        "mcp-preset-node-download".into(),
                        t!("settings_providers_usage.mcp.download_node"),
                    )
                    .role(gpui::Role::Link)
                    .text_color(theme.accent)
                    .on_click(|_, _, cx| cx.open_url("https://nodejs.org/en/download")),
                );
            }
        }
        Stage::Running | Stage::Saving => {
            let saving = stage == Stage::Saving;
            let label = if saving {
                t!("settings_providers_usage.mcp.saving")
            } else {
                t!("settings_providers_usage.mcp.connecting")
            };
            let stage_selector = format!(
                "mcp-stage-{}-{id}",
                if saving { "saving" } else { "connecting" }
            );
            let spinner_key = SharedString::from(stage_selector.clone());
            let mut chip = div()
                .id(SharedString::from(stage_selector.clone()))
                .debug_selector(move || stage_selector.clone())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.0))
                .pl_2()
                .rounded(px(8.0))
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text_muted)
                .child(loaders::mini_glyph_spinner(
                    spinner_key,
                    2.0,
                    theme.glyph,
                    cx.entity_id(),
                    cx,
                ))
                .child(label);
            if !saving {
                // The one cancellation affordance: a quiet × beside the
                // running chip.
                let key = id.to_owned();
                let stop = format!("mcp-preset-stop-{id}");
                let label: SharedString = t!("settings_providers_usage.mcp.cancel").into();
                let accent = theme.accent;
                chip =
                    chip.child(
                        widgets::small_icon_button(
                            stop.clone().into(),
                            icons::CLOSE,
                            label.clone(),
                            theme,
                        )
                        .debug_selector(move || stop.clone())
                        .role(gpui::Role::Button)
                        .aria_label(label)
                        .tab_index(0)
                        .focus_visible(move |s| s.bg(accent.opacity(0.18)))
                        .on_click(cx.listener(
                            move |page, _, window, cx| page.cancel_connect(&key, window, cx),
                        )),
                    );
            }
            cluster = cluster.child(chip);
        }
    }
    cluster
}

fn key_link(
    theme: &Theme,
    id: &str,
    method: PresetMethod,
    key_url: Option<&str>,
) -> Option<gpui::Stateful<gpui::Div>> {
    let url = key_url?.to_owned();
    let text = if method == PresetMethod::Token {
        t!("settings_providers_usage.mcp.get_token")
    } else {
        t!("settings_providers_usage.mcp.get_key")
    };
    Some(
        button(theme, format!("mcp-preset-get-key-{id}"), text)
            .role(gpui::Role::Link)
            .text_color(theme.accent)
            .on_click(move |_, _, cx| cx.open_url(&url)),
    )
}

pub(super) fn is_secret(method: PresetMethod) -> bool {
    matches!(method, PresetMethod::Token | PresetMethod::ApiKey)
}

pub(super) fn browser(method: PresetMethod) -> bool {
    matches!(method, PresetMethod::Device | PresetMethod::Oauth)
}

fn oauth_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let (before_query, query) = rest.split_once('?')?;
    if query.is_empty()
        || !query.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
        || before_query.contains('#')
        || !before_query.bytes().all(|b| b.is_ascii_graphic())
    {
        return None;
    }
    let host = before_query.split('/').next()?;
    (!host.is_empty()).then_some(host)
}

pub(in crate::settings::mcp) fn trusted(
    id: &str,
    method: PresetMethod,
    url: &str,
    code: Option<&str>,
    auth_hosts: &[String],
) -> bool {
    match (id, method, code) {
        ("github", PresetMethod::Device, Some(code)) => {
            url == "https://github.com/login/device"
                && code.len() == 9
                && code.bytes().enumerate().all(|(i, b)| {
                    if i == 4 {
                        b == b'-'
                    } else {
                        b.is_ascii_uppercase() || b.is_ascii_digit()
                    }
                })
        }
        (_, PresetMethod::Oauth, None) => {
            oauth_host(url).is_some_and(|host| auth_hosts.iter().any(|allowed| allowed == host))
        }
        _ => false,
    }
}

fn remaining(expires_at: u64) -> Duration {
    Duration::from_secs(expires_at).saturating_sub(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

impl Presets {
    pub(in crate::settings::mcp) fn refreshing(&self) -> bool {
        self.rows
            .values()
            .any(|row| matches!(row.connection, Connection::Refreshing(_)))
    }

    #[cfg(test)]
    pub(in crate::settings::mcp) fn key_input(&self, id: &str) -> Option<Entity<ComposerInput>> {
        match &self.rows.get(id)?.connection {
            Connection::Secret { input, .. } => Some(input.clone()),
            _ => None,
        }
    }

    fn open(&mut self, url: &str, cx: &mut Context<McpPage>) {
        #[cfg(test)]
        self.opened.push(url.to_string());
        cx.open_url(url);
    }
}

async fn next_event(
    stream: &mut Option<holt_rpc::RpcSubscription>,
    deadline: Option<Task<()>>,
) -> Option<ConnectEvent> {
    let next = Box::pin(stream.as_mut()?.recv_result());
    let value = match deadline {
        None => next.await,
        Some(timer) => match select(next, timer).await {
            Either::Left((value, _)) => value,
            Either::Right(_) => {
                return Some(ConnectEvent::Failed {
                    code: PresetError::AuthExpired,
                });
            }
        },
    };
    serde_json::from_value(value.ok()??).ok()
}

impl McpPage {
    pub(in crate::settings::mcp) fn choose_method(
        &mut self,
        id: &str,
        method: PresetMethod,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.presets.rows.get_mut(id) else {
            return;
        };
        if row.draft.is_some() || matches!(row.connection, Connection::Refreshing(_)) {
            return;
        }
        let switching = matches!(row.request, Some((_, Operation::Connect(_), _)));
        if row.request.is_some() && !switching {
            return;
        }
        // Only explicit method changes can interrupt an attempt.
        if let Some((_, Operation::Connect(current), _)) = row.request
            && (!browser(current) || !is_secret(method))
        {
            return;
        }
        row.request = None;
        row.error = None;
        row.connection = Connection::Idle;
        if is_secret(method) {
            let label = if method == PresetMethod::Token {
                t!("settings_providers_usage.mcp.token")
            } else {
                t!("settings_providers_usage.mcp.key")
            };
            let input = cx.new(|cx| ComposerInput::new_secret(label, cx));
            let key = id.to_owned();
            let submit = cx.subscribe_in(&input, window, move |page, sender, event, window, cx| {
                if matches!(event, ComposerInputEvent::Submitted)
                    && let Some(Row {
                        connection: Connection::Secret { input, .. },
                        ..
                    }) = page.presets.rows.get(&key)
                    && input == sender
                {
                    page.connect(&key, method, window, cx);
                }
            });
            window.focus(&input.focus_handle(cx), cx);
            row.connection = Connection::Secret {
                method,
                input,
                _submit: submit,
            };
            if switching {
                self.load(cx);
            }
            cx.notify();
        } else {
            self.connect(id, method, window, cx);
        }
    }

    pub(super) fn cancel_connect(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.presets.rows.get_mut(id) else {
            return;
        };
        if !row.connecting() || matches!(row.connection, Connection::Refreshing(_)) {
            return;
        }
        window.focus(&row.focus, cx);
        row.error = None;
        row.connection = Connection::Idle;
        if row.request.take().is_some() {
            // The commit can win the race against dropping the subscription.
            row.connection = Connection::Refreshing(None);
            self.load(cx);
        }
        cx.notify();
    }

    fn connect(
        &mut self,
        id: &str,
        method: PresetMethod,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preset) = self
            .presets
            .catalog
            .as_ref()
            .filter(|c| c.preset_error.is_none())
            .and_then(|c| c.presets.iter().find(|p| p.id == id))
            .filter(|p| p.status != PresetStatus::NameConflict && p.methods.contains(&method))
        else {
            return;
        };
        let expected = preset.installation.as_ref().map(|r| r.installation_id);
        let Some(row) = self.presets.rows.get_mut(id) else {
            return;
        };
        if row.request.is_some() || row.draft.is_some() {
            return;
        }
        let secret = if is_secret(method) {
            let Connection::Secret {
                input,
                method: selected,
                ..
            } = &row.connection
            else {
                return;
            };
            if *selected != method {
                return;
            }
            let text = input.read(cx).text().trim();
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_graphic()) {
                row.error = Some(PresetError::InvalidParams);
                window.focus(&input.focus_handle(cx), cx);
                cx.notify();
                return;
            }
            Some(text.to_owned())
        } else {
            None
        };
        window.focus(&row.focus, cx);
        row.connection = Connection::Checking;
        row.error = None;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            row.connection = Connection::Retry(method);
            row.error = Some(PresetError::ConnectionFailed);
            self.fail(error_text(PresetError::ConnectionFailed), cx);
            return;
        };
        self.presets.serial += 1;
        let serial = self.presets.serial;
        let id = id.to_owned();
        let request = ConnectMcpPreset {
            preset_id: id.clone(),
            expected_installation_id: expected,
            method,
            secret,
        };
        let params = serde_json::json!(request);
        drop(request);
        let task = cx.spawn(async move |this, cx| {
            let mut stream = engine
                .client()
                .subscribe(methods::CONNECT_MCP_PRESET, params)
                .await
                .ok();
            let mut deadline = None;
            loop {
                let event = next_event(&mut stream, deadline.take()).await;
                let keep = this.update(cx, |page, cx| {
                    page.connection_event(&id, serial, event, &mut deadline, cx)
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        });
        row.request = Some((serial, Operation::Connect(method), task));
        cx.notify();
    }

    fn connection_event(
        &mut self,
        id: &str,
        serial: u64,
        event: Option<ConnectEvent>,
        deadline: &mut Option<Task<()>>,
        cx: &mut Context<Self>,
    ) -> bool {
        let preset = self
            .presets
            .catalog
            .as_ref()
            .and_then(|c| c.presets.iter().find(|p| p.id == id));
        let auth_hosts = preset.map(|p| p.auth_hosts.clone()).unwrap_or_default();
        let node_min = preset.and_then(|p| p.node_min.clone());
        let Some(row) = self.presets.rows.get_mut(id) else {
            return false;
        };
        let Some((token, Operation::Connect(method), _)) = row.request else {
            return false;
        };
        if token != serial {
            return false;
        }
        cx.notify();
        let error = match event {
            Some(ConnectEvent::Checking) if matches!(row.connection, Connection::Checking) => {
                return true;
            }
            Some(ConnectEvent::Authorizing {
                url,
                user_code,
                expires_at,
            }) if matches!(row.connection, Connection::Checking)
                && trusted(id, method, &url, user_code.as_deref(), &auth_hosts) =>
            {
                let time = remaining(expires_at);
                if !time.is_zero() && time <= Duration::from_secs(900) {
                    *deadline = Some(cx.background_executor().timer(time));
                    let cancel = cx.focus_handle();
                    row.connection = Connection::Authorizing {
                        url: url.clone(),
                        code: user_code,
                        expires_at,
                        cancel: cancel.clone(),
                    };
                    // The dialog's cancel button takes focus, so Escape and
                    // Tab have a home from the first frame.
                    self.connect_focus = Some(cancel);
                    self.presets.open(&url, cx);
                    return true;
                }
                PresetError::AuthExpired
            }
            Some(ConnectEvent::Testing) => {
                row.connection = Connection::Testing;
                return true;
            }
            Some(ConnectEvent::Succeeded { tool_count }) => {
                row.request = None;
                row.connection = Connection::Refreshing(Some(tool_count));
                self.load(cx);
                return false;
            }
            Some(ConnectEvent::Failed { code }) => code,
            // Missing, malformed or out-of-order frames never reach the browser.
            _ => PresetError::ConnectionFailed,
        };
        row.request = None;
        row.connection = Connection::Retry(method);
        row.error = Some(error);
        // Failures surface through the shell's toast stack; the row keeps
        // only the Retry affordance.
        self.fail(super::preset_error_text(error, node_min.as_deref()), cx);
        if matches!(
            error,
            PresetError::ConnectionFailed
                | PresetError::StaleInstallation
                | PresetError::NameConflict
                | PresetError::Busy
        ) {
            self.load(cx);
        }
        false
    }
}

/// Which authorization stage wants the centered dialog.
enum AuthStage {
    Secret {
        method: PresetMethod,
        input: Entity<ComposerInput>,
        invalid: bool,
    },
    Authorizing {
        url: String,
        code: Option<String>,
        expires_at: u64,
        /// State-backed so the focused id outlives the frame that painted
        /// it — a handle owned only by the render pass dies with the frame
        /// and the focus goes with it.
        cancel: gpui::FocusHandle,
    },
}

impl McpPage {
    /// The one centered dialog the connect flow uses: a masked secret
    /// input, or the browser sign-in's code and deadline. Opening it never
    /// changes the list behind it; dismissing it cancels the attempt.
    pub(in crate::settings::mcp) fn render_connect_dialog(
        &mut self,
        theme: &Theme,
        viewport: gpui::Size<gpui::Pixels>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let id = self.presets.rows.iter().find_map(|(key, row)| {
            matches!(
                row.connection,
                Connection::Secret { .. } | Connection::Authorizing { .. }
            )
            .then(|| key.clone())
        })?;
        let (name, methods, key_url) = self
            .presets
            .catalog
            .as_ref()
            .and_then(|c| c.presets.iter().find(|p| p.id == id))
            .map(|p| (display_name(p), p.methods.clone(), p.key_url.clone()))
            .unwrap_or_else(|| (id.clone(), Vec::new(), None));
        let stage = {
            let row = self.presets.rows.get(&id).expect("row from the scan above");
            match &row.connection {
                Connection::Secret { method, input, .. } => AuthStage::Secret {
                    method: *method,
                    input: input.clone(),
                    invalid: row.error == Some(PresetError::InvalidParams),
                },
                Connection::Authorizing {
                    url,
                    code,
                    expires_at,
                    cancel,
                } => AuthStage::Authorizing {
                    url: url.clone(),
                    code: code.clone(),
                    expires_at: *expires_at,
                    cancel: cancel.clone(),
                },
                _ => return None,
            }
        };

        let out_key = id.clone();
        let esc_key = id.clone();
        let mut card = popover::dialog_card(theme)
            .w(px(400.0))
            .id("mcp-auth-card")
            .debug_selector(|| "mcp-auth-card".into())
            .tab_group()
            .on_key_down(tab_navigation)
            .on_mouse_down_out(cx.listener(move |page, _, window, cx| {
                page.cancel_connect(&out_key, window, cx);
            }))
            .on_key_down(
                cx.listener(move |page, ev: &gpui::KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" {
                        page.cancel_connect(&esc_key, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(popover::dialog_title(
                theme,
                &t!(
                    "settings_providers_usage.mcp.auth_title",
                    name = name.as_str()
                ),
            ));
        match stage {
            AuthStage::Secret {
                method,
                input,
                invalid,
            } => {
                let label = if method == PresetMethod::Token {
                    t!("settings_providers_usage.mcp.token")
                } else {
                    t!("settings_providers_usage.mcp.key")
                };
                let field = div()
                    .mt(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(Self::dialog_field(theme, &label, &input));
                card = card.child(field);
                if invalid {
                    card = card.child(widgets::error_strip(
                        theme,
                        t!("settings_providers_usage.mcp.invalid_key"),
                    ));
                }
                if let Some(link) = key_link(theme, &id, method, key_url.as_deref()) {
                    card = card.child(div().mt(px(8.0)).child(link));
                }
                // The browser flow stays one click away from the input.
                if methods.iter().any(|&m| browser(m)) {
                    let key = id.clone();
                    let browser_method = methods.iter().copied().find(|&m| browser(m));
                    if let Some(browser_method) = browser_method {
                        card = card.child(
                            div().mt(px(8.0)).flex().child(
                                button(
                                    theme,
                                    format!("mcp-preset-browser-{id}"),
                                    t!("settings_providers_usage.mcp.use_browser"),
                                )
                                .on_click(cx.listener(
                                    move |page, _, window, cx| {
                                        page.choose_method(&key, browser_method, window, cx)
                                    },
                                )),
                            ),
                        );
                    }
                }
                let cancel_key = id.clone();
                let fade_key = SharedString::from(format!("mcp-auth-cancel-{id}"));
                let cancel_selector = SharedString::from(format!("mcp-auth-cancel-{id}"));
                card = card.child(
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
                                fade_key.clone(),
                            )
                            .id(SharedString::from(fade_key.as_ref()))
                            .debug_selector(move || cancel_selector.to_string())
                            .tab_index(0)
                            .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                            .on_click(cx.listener(
                                move |page, _, window, cx| {
                                    page.cancel_connect(&cancel_key, window, cx)
                                },
                            )),
                        )
                        .child({
                            let key = id.clone();
                            let submit_selector =
                                SharedString::from(format!("mcp-auth-submit-{id}"));
                            popover::btn_primary(theme, &t!("settings_providers_usage.mcp.verify"))
                                .id(SharedString::from(format!("mcp-auth-submit-{id}")))
                                .debug_selector(move || submit_selector.to_string())
                                .tab_index(0)
                                .focus_visible(|s| {
                                    s.bg(theme.accent.opacity(0.25)).text_color(theme.text)
                                })
                                .on_click(cx.listener(move |page, _, window, cx| {
                                    page.connect(&key, method, window, cx);
                                }))
                        }),
                );
            }
            AuthStage::Authorizing {
                url,
                code,
                expires_at,
                cancel,
            } => {
                let expiry = chrono::DateTime::from_timestamp(expires_at as i64, 0)
                    .expect("validated deadline")
                    .with_timezone(&chrono::Local)
                    .format("%H:%M:%S")
                    .to_string();
                let label = if code.is_some() {
                    t!(
                        "settings_providers_usage.mcp.device_wait",
                        time = expiry.as_str()
                    )
                } else {
                    t!(
                        "settings_providers_usage.mcp.oauth_wait",
                        time = expiry.as_str()
                    )
                };
                card = card.child(div().mt(px(6.0)).child(popover::dialog_body(theme, label)));
                if let Some(code) = &code {
                    let code = code.clone();
                    card = card.child(
                        div()
                            .mt(px(10.0))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(widgets::row_title(theme, code.clone()))
                            .child({
                                button(
                                    theme,
                                    format!("mcp-preset-copy-{id}"),
                                    t!("settings_providers_usage.mcp.copy_code"),
                                )
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()))
                                })
                            }),
                    );
                }
                // The secret alternative rides the dialog: switching
                // methods drops the browser stream without leaving it.
                let mut alternative = div().mt(px(8.0)).flex().items_center().gap(px(10.0));
                for method in &methods {
                    if is_secret(*method) {
                        let (label, slug) = if *method == PresetMethod::Token {
                            (t!("settings_providers_usage.mcp.use_token"), "use-key")
                        } else {
                            (t!("settings_providers_usage.mcp.use_key"), "use-key")
                        };
                        let key = id.clone();
                        let method = *method;
                        alternative = alternative
                            .child(
                                button(theme, format!("mcp-preset-{slug}-{id}"), label).on_click(
                                    cx.listener(move |page, _, window, cx| {
                                        page.choose_method(&key, method, window, cx)
                                    }),
                                ),
                            )
                            .when_some(
                                key_link(theme, &id, method, key_url.as_deref()),
                                |row, link| row.child(link),
                            );
                    }
                }
                let note_id = id.clone();
                let cancel_key = id.clone();
                let fade_key = SharedString::from(format!("mcp-auth-cancel-{id}"));
                let cancel_selector = SharedString::from(format!("mcp-auth-cancel-{id}"));
                card = card
                    .child(
                        div().mt(px(8.0)).flex().child(
                            button(
                                theme,
                                format!("mcp-preset-reopen-{id}"),
                                t!("settings_providers_usage.mcp.reopen"),
                            )
                            .on_click(cx.listener(
                                move |page, _, _, cx| {
                                    if !remaining(expires_at).is_zero() {
                                        page.presets.open(&url, cx);
                                    }
                                },
                            )),
                        ),
                    )
                    .child(alternative)
                    .when_some(note(&note_id), |card, text| {
                        card.child(
                            div().mt(px(8.0)).child(
                                widgets::row_description(theme, text)
                                    .debug_selector(move || format!("mcp-preset-note-{note_id}")),
                            ),
                        )
                    })
                    .child(
                        div().mt(px(16.0)).flex().flex_row().justify_end().child(
                            popover::btn_ghost(
                                theme,
                                &t!("settings_providers_usage.mcp.cancel"),
                                fade_key.clone(),
                            )
                            .id(SharedString::from(fade_key.as_ref()))
                            .debug_selector(move || cancel_selector.to_string())
                            .tab_index(0)
                            .focus_visible(|s| s.bg(theme.accent.opacity(0.25)))
                            .track_focus(&cancel)
                            .on_click(cx.listener(
                                move |page, _, window, cx| {
                                    page.cancel_connect(&cancel_key, window, cx)
                                },
                            )),
                        ),
                    );
            }
        }
        Some(popover::modal(
            "mcp-auth-dialog",
            viewport,
            card.into_any_element(),
        ))
    }
}
