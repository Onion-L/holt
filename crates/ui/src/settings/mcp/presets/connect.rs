//! A row owns the stream, including the authorization deadline. A completed
//! stream never moves a service between sections. Only the settings read can.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::{Either, select};
use gpui::{ClipboardItem, Entity, Focusable, Subscription};
use holt_rpc::mcp::{ConnectEvent, ConnectMcpPreset};

use super::*;
use crate::composer::{ComposerInput, ComposerInputEvent};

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
        widgets::card_action(theme),
        format!("mcp-preset-{slug}-{id}"),
        theme,
    )
    .aria_label(label.clone())
    .hover(move |s| s.bg(hover))
    .child(label)
    .on_click(cx.listener(move |page, _, window, cx| page.choose_method(&key, method, window, cx)))
}

pub(super) fn account_actions(
    mut actions: gpui::Div,
    theme: &Theme,
    preset: &PresetView,
    cx: &mut Context<McpPage>,
) -> gpui::Div {
    for method in &preset.methods {
        let (slug, label) = if browser(*method) {
            ("switch", t!("settings_providers_usage.mcp.switch_account"))
        } else if is_secret(*method) {
            ("key", t!("settings_providers_usage.mcp.replace_key"))
        } else {
            continue;
        };
        actions = actions.child(method_button(theme, &preset.id, slug, *method, label, cx));
    }
    actions
}

fn key_link(theme: &Theme, id: &str) -> gpui::Stateful<gpui::Div> {
    let (url, text) = if id == "github" {
        (
            "https://github.com/settings/personal-access-tokens/new",
            t!("settings_providers_usage.mcp.get_token"),
        )
    } else {
        (
            "https://context7.com/dashboard",
            t!("settings_providers_usage.mcp.get_key"),
        )
    };
    button(theme, format!("mcp-preset-get-key-{id}"), text)
        .role(gpui::Role::Link)
        .text_color(theme.accent)
        .on_click(|_, _, cx| cx.open_url(url))
}

pub(super) fn panel(
    theme: &Theme,
    preset: &PresetView,
    row: &Row,
    cx: &mut Context<McpPage>,
) -> Option<AnyElement> {
    let id = preset.id.as_str();
    // The card's detail area supplies the inset around this panel.
    let mut panel = div().flex().flex_col().gap_2();
    let mut actions = div().flex().flex_wrap().items_center().gap_1();
    let mut alternative = None;
    let running = match row.request {
        Some((_, Operation::Connect(method), _)) => Some(method),
        _ => None,
    };
    let stage = match &row.connection {
        Connection::Idle => return None,
        Connection::Secret { method, input, .. } => {
            let label = if *method == PresetMethod::Token {
                t!("settings_providers_usage.mcp.token")
            } else {
                t!("settings_providers_usage.mcp.key")
            };
            panel = panel.child(McpPage::dialog_field(theme, &label, input));
            let key = id.to_owned();
            let method = *method;
            actions = actions
                .child(
                    action(
                        widgets::card_action(theme),
                        format!("mcp-preset-submit-{id}"),
                        theme,
                    )
                    .aria_label(t!("settings_providers_usage.mcp.verify"))
                    .child(t!("settings_providers_usage.mcp.verify"))
                    .on_click(cx.listener(move |page, _, window, cx| {
                        page.connect(&key, method, window, cx)
                    })),
                )
                .child(key_link(theme, id));
            alternative = Some(method);
            "secret"
        }
        Connection::Checking => {
            let label = if id == "playwright" {
                t!("settings_providers_usage.mcp.check_environment")
            } else {
                t!("settings_providers_usage.mcp.checking")
            };
            panel = panel.child(widgets::row_description(theme, label));
            alternative = running.filter(|m| browser(*m));
            "checking"
        }
        Connection::Authorizing {
            url,
            code,
            expires_at,
        } => {
            let expiry = chrono::DateTime::from_timestamp(*expires_at as i64, 0)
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
            panel = panel.child(widgets::row_description(theme, label));
            if let Some(code) = code {
                let code = code.clone();
                actions = actions
                    .child(widgets::row_title(theme, code.clone()))
                    .child(
                        button(
                            theme,
                            format!("mcp-preset-copy-{id}"),
                            t!("settings_providers_usage.mcp.copy_code"),
                        )
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(code.clone()))
                        }),
                    );
            }
            let url = url.clone();
            let expires_at = *expires_at;
            actions = actions.child(
                button(
                    theme,
                    format!("mcp-preset-reopen-{id}"),
                    t!("settings_providers_usage.mcp.reopen"),
                )
                .on_click(cx.listener(move |page, _, _, cx| {
                    if !remaining(expires_at).is_zero() {
                        page.presets.open(&url, cx);
                    }
                })),
            );
            alternative = running;
            "authorizing"
        }
        Connection::Testing => {
            panel = panel.child(widgets::row_description(
                theme,
                t!("settings_providers_usage.mcp.testing"),
            ));
            "testing"
        }
        Connection::Refreshing(_) => {
            panel = panel.child(widgets::row_description(
                theme,
                t!("settings_providers_usage.mcp.refreshing"),
            ));
            "refreshing"
        }
        Connection::Retry(method) => {
            let label = if id == "playwright" {
                t!("settings_providers_usage.mcp.recheck")
            } else {
                t!("settings_providers_usage.mcp.retry")
            };
            actions = actions.child(method_button(theme, id, "retry", *method, label, cx));
            alternative = Some(*method);
            "retry"
        }
    };
    if let Some(current) = alternative {
        for &method in &preset.methods {
            if browser(current) && is_secret(method) {
                let label = if method == PresetMethod::Token {
                    t!("settings_providers_usage.mcp.use_token")
                } else {
                    t!("settings_providers_usage.mcp.use_key")
                };
                actions = actions
                    .child(method_button(theme, id, "use-key", method, label, cx))
                    .child(key_link(theme, id));
            } else if is_secret(current) && browser(method) {
                actions = actions.child(method_button(
                    theme,
                    id,
                    "browser",
                    method,
                    t!("settings_providers_usage.mcp.use_browser"),
                    cx,
                ));
            }
        }
    }
    if row.connecting() && !matches!(row.connection, Connection::Refreshing(_)) {
        let key = id.to_owned();
        actions = actions.child(
            button(
                theme,
                format!("mcp-preset-stop-{id}"),
                t!("settings_providers_usage.mcp.cancel"),
            )
            .on_click(
                cx.listener(move |page, _, window, cx| page.cancel_connect(&key, window, cx)),
            ),
        );
    }
    let selector = format!("mcp-stage-{stage}-{id}");
    let mut panel = panel
        .debug_selector(move || selector.clone())
        .child(actions);
    // A row keeps one description line. What the service needs or asks for
    // shows only while the user's own request is in flight — not beside the
    // error a failure explains, nor while a refresh runs on its own.
    if matches!(
        row.connection,
        Connection::Secret { .. }
            | Connection::Checking
            | Connection::Authorizing { .. }
            | Connection::Testing
    ) && let Some(text) = note(id)
    {
        panel = panel.child(
            widgets::row_description(theme, text)
                .debug_selector(move || format!("mcp-preset-note-{id}")),
        );
    }
    Some(panel.into_any_element())
}

fn is_secret(method: PresetMethod) -> bool {
    matches!(method, PresetMethod::Token | PresetMethod::ApiKey)
}

fn browser(method: PresetMethod) -> bool {
    matches!(method, PresetMethod::Device | PresetMethod::Oauth)
}

fn trusted(id: &str, method: PresetMethod, url: &str, code: Option<&str>) -> bool {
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
        ("context7", PresetMethod::Oauth, None) => url
            .strip_prefix("https://clerk.context7.com/oauth/authorize?")
            .is_some_and(|query| {
                !query.is_empty() && query.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
            }),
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
    fn choose_method(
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
        row.expanded = false;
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
            cx.notify();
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
                && trusted(id, method, &url, user_code.as_deref()) =>
            {
                let time = remaining(expires_at);
                if !time.is_zero() && time <= Duration::from_secs(900) {
                    *deadline = Some(cx.background_executor().timer(time));
                    row.connection = Connection::Authorizing {
                        url: url.clone(),
                        code: user_code,
                        expires_at,
                    };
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
