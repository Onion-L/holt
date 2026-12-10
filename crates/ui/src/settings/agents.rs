//! Settings → Agents (antigravity-experimental): the experimental
//! opt-in, Antigravity instance cards (auth, runtime, models), and the
//! install/authenticate/update operations with real progress. The page
//! renders engine views only (`ListAgents` /
//! `WatchAntigravityOperations`); it never spawns processes itself.

use std::collections::HashMap;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement, Render,
    SharedString, Task, Window, div, prelude::*, px,
};
use holt_proto::{AgentInstanceView, AgentListReply, AntigravityOperationView};
use holt_rpc::methods;

use crate::{
    composer::ComposerInput, i18n::t, popover::Loadable, settings::widgets, state::AppState,
    theme::Theme,
};

pub enum AgentsPageEvent {
    Error(String),
    Saved(String),
}

impl EventEmitter<AgentsPageEvent> for AgentsPage {}

/// The four runtime-declared auth methods, in display order.
const AUTH_METHODS: [(&str, &str); 4] = [
    (
        "oauth-personal",
        "settings_providers_usage.agents.auth_oauth_personal",
    ),
    (
        "oauth-business",
        "settings_providers_usage.agents.auth_oauth_business",
    ),
    (
        "gemini-api-key",
        "settings_providers_usage.agents.auth_api_key",
    ),
    (
        "agent-platform",
        "settings_providers_usage.agents.auth_agent_platform",
    ),
];

#[derive(Clone)]
struct AuthForm {
    method: String,
    api_key: Entity<ComposerInput>,
    project: Entity<ComposerInput>,
    location: Entity<ComposerInput>,
    callback: Entity<ComposerInput>,
}

pub struct AgentsPage {
    state: Entity<AppState>,
    agents: Loadable<AgentListReply>,
    operations: Vec<AntigravityOperationView>,
    error: Option<String>,
    /// Instance whose auth form is expanded.
    auth_open: Option<String>,
    auth_forms: HashMap<String, AuthForm>,
    /// Inline add-instance form state.
    add_name: Entity<ComposerInput>,
    add_project: Entity<ComposerInput>,
    add_location: Entity<ComposerInput>,
    add_method: String,
    confirm_remove: Option<String>,
    confirm_sign_out: Option<String>,
    tasks: Vec<Task<()>>,
}

impl AgentsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let add_name = cx.new(|cx| {
            ComposerInput::new(t!("settings_providers_usage.agents.name_placeholder"), cx)
        });
        let add_project = cx.new(|cx| {
            ComposerInput::new(
                t!("settings_providers_usage.agents.project_placeholder"),
                cx,
            )
        });
        let add_location = cx.new(|cx| {
            ComposerInput::new(
                t!("settings_providers_usage.agents.location_placeholder"),
                cx,
            )
        });
        let mut page = Self {
            state,
            agents: Loadable::Idle,
            operations: Vec::new(),
            error: None,
            auth_open: None,
            auth_forms: HashMap::new(),
            add_name,
            add_project,
            add_location,
            add_method: "oauth-personal".into(),
            confirm_remove: None,
            confirm_sign_out: None,
            tasks: Vec::new(),
        };
        page.load(cx);
        page
    }

    fn engine(&self, cx: &App) -> Option<crate::state::EngineHandle> {
        self.state.read(cx).engine().cloned()
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.engine(cx) else {
            self.agents = Loadable::Error(crate::state::engine_not_connected().into());
            return;
        };
        self.agents = Loadable::Loading;
        // Agents watch (first frame is the current list).
        let watch_engine = engine.clone();
        self.tasks.push(cx.spawn(async move |this, cx| {
            let mut rx = match watch_engine
                .client()
                .subscribe(methods::WATCH_AGENT_INSTANCES, serde_json::json!({}))
                .await
            {
                Ok(rx) => rx,
                Err(err) => {
                    let _ = this.update(cx, |page, cx| {
                        page.agents = Loadable::Error(err.to_string());
                        cx.notify();
                    });
                    return;
                }
            };
            while let Some(value) = rx.recv().await {
                if let Ok(reply) = serde_json::from_value::<AgentListReply>(value) {
                    let alive = this.update(cx, |page, cx| {
                        page.agents = Loadable::Ready(reply);
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }
        }));
        // Operations watch (install/auth progress).
        let ops_engine = engine;
        self.tasks.push(cx.spawn(async move |this, cx| {
            let mut rx = match ops_engine
                .client()
                .subscribe(methods::WATCH_ANTIGRAVITY_OPERATIONS, serde_json::json!({}))
                .await
            {
                Ok(rx) => rx,
                Err(_) => return,
            };
            while let Some(value) = rx.recv().await {
                if let Ok(ops) = serde_json::from_value::<Vec<AntigravityOperationView>>(value) {
                    let alive = this.update(cx, |page, cx| {
                        page.operations = ops;
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }
        }));
    }

    fn call(
        &mut self,
        cx: &mut Context<Self>,
        method: &'static str,
        params: serde_json::Value,
        then: impl FnOnce(&mut Self, serde_json::Value, &mut Context<Self>) + 'static,
    ) {
        let Some(engine) = self.engine(cx) else {
            self.error = Some(crate::state::engine_not_connected().into());
            cx.notify();
            return;
        };
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(value) => then(page, value, cx),
                    Err(error) => {
                        page.error = Some(error.to_string());
                        cx.emit(AgentsPageEvent::Error(error.to_string()));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn set_experimental(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let method = methods::SET_ANTIGRAVITY_EXPERIMENTAL_ENABLED;
        self.call(
            cx,
            method,
            serde_json::json!({ "enabled": enabled }),
            |page, value, cx| {
                page.apply_reply(value, cx);
            },
        );
    }

    fn apply_reply(&mut self, value: serde_json::Value, _cx: &mut Context<Self>) {
        if let Ok(reply) = serde_json::from_value::<AgentListReply>(value) {
            self.agents = Loadable::Ready(reply);
        }
    }

    fn start_op(
        &mut self,
        cx: &mut Context<Self>,
        kind: &str,
        instance_id: Option<String>,
        extra: serde_json::Value,
    ) {
        let mut params = serde_json::json!({ "kind": kind });
        if let Some(id) = &instance_id {
            params["instanceId"] = serde_json::json!(id);
        }
        if let Some(obj) = extra.as_object() {
            params.as_object_mut().unwrap().extend(obj.clone());
        }
        self.call(
            cx,
            methods::START_ANTIGRAVITY_OPERATION,
            params,
            |_, _, _| {},
        );
    }

    fn auth_form(&mut self, instance: &AgentInstanceView, cx: &mut Context<Self>) -> AuthForm {
        if let Some(form) = self.auth_forms.get(&instance.id) {
            return form.clone();
        }
        let form = AuthForm {
            method: instance
                .auth_method
                .clone()
                .unwrap_or_else(|| "oauth-personal".into()),
            api_key: cx.new(|cx| {
                ComposerInput::new(
                    t!("settings_providers_usage.agents.api_key_placeholder"),
                    cx,
                )
            }),
            project: cx.new(|cx| {
                let mut input = ComposerInput::new(
                    t!("settings_providers_usage.agents.project_placeholder"),
                    cx,
                );
                input.set_text(instance.project.clone().unwrap_or_default(), cx);
                input
            }),
            location: cx.new(|cx| {
                let mut input = ComposerInput::new(
                    t!("settings_providers_usage.agents.location_placeholder"),
                    cx,
                );
                input.set_text(instance.location.clone().unwrap_or_default(), cx);
                input
            }),
            callback: cx.new(|cx| {
                ComposerInput::new(
                    t!("settings_providers_usage.agents.callback_placeholder"),
                    cx,
                )
            }),
        };
        self.auth_forms.insert(instance.id.clone(), form.clone());
        form
    }

    fn running_op(
        &self,
        kind: &str,
        instance_id: Option<&str>,
    ) -> Option<&AntigravityOperationView> {
        self.operations.iter().find(|op| {
            op.state == "running"
                && op.kind == kind
                && (instance_id.is_none() || op.instance_id.as_deref() == instance_id)
        })
    }
}

#[allow(refining_impl_trait)]
impl Render for AgentsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let mut column = widgets::page_column()
            .child(widgets::page_header(
                &theme,
                &t!("settings_providers_usage.agents.page_title"),
                None,
            ))
            .child(widgets::page_subtitle(
                &theme,
                t!("settings_providers_usage.agents.page_subtitle").into_owned(),
            ));

        if let Some(error) = &self.error {
            column = column.child(widgets::error_strip(&theme, error.clone()));
        }

        let reply = match &self.agents {
            Loadable::Ready(reply) => Some(reply.clone()),
            Loadable::Error(message) => {
                return column
                    .child(widgets::error_strip(&theme, message.clone()))
                    .into_any_element();
            }
            _ => None,
        };
        let Some(reply) = reply else {
            return column
                .child(div().child(t!("settings_providers_usage.agents.loading")))
                .into_any_element();
        };

        // Experimental toggle.
        let experimental = reply.experimental_enabled;
        let toggle_theme = theme.clone();
        column = column.child(
            div()
                .id(("agents-experimental-toggle", 0usize))
                .mt(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(widgets::toggle_switch(&toggle_theme, experimental))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let next = !experimental;
                    this.set_experimental(next, cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(widgets::row_title(
                            &theme,
                            t!("settings_providers_usage.agents.experimental_title").into_owned(),
                        ))
                        .child(widgets::row_description(
                            &theme,
                            t!("settings_providers_usage.agents.experimental_hint").into_owned(),
                        )),
                ),
        );

        if !experimental {
            return column.into_any_element();
        }

        // Runtime install/update row.
        column = column.child(self.render_runtime_row(&theme, &reply, cx));

        // Instance cards.
        column = column.child(widgets::section_label(
            &theme,
            t!("settings_providers_usage.agents.instances_label").into_owned(),
        ));
        for (card_ix, view) in reply
            .agents
            .iter()
            .filter(|v| !v.agent.is_holt())
            .enumerate()
        {
            column = column.child(self.render_instance_card(&theme, view, card_ix, cx));
        }

        // Add-instance form.
        column = column.child(self.render_add_form(&theme, cx));

        column.into_any_element()
    }
}

impl AgentsPage {
    fn render_runtime_row(
        &mut self,
        theme: &Theme,
        reply: &AgentListReply,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = self
            .running_op("install", None)
            .or_else(|| self.running_op("update", None));
        let managed = reply
            .agents
            .iter()
            .any(|v| v.runtime_source.as_deref() == Some("managed"));
        let mut row = div()
            .mt(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(widgets::row_title(
                theme,
                t!("settings_providers_usage.agents.runtime_title").into_owned(),
            ));
        if let Some(op) = running {
            let stage = op.stage.clone().unwrap_or_else(|| "downloading".into());
            let progress = match (op.downloaded_bytes, op.total_bytes) {
                (Some(done), Some(total)) if total > 0 => {
                    format!("{} · {:.0}%", stage, done as f64 * 100.0 / total as f64)
                }
                _ => stage,
            };
            let cancel_id = op.id.clone();
            row = row
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(progress)),
                )
                .child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.cancel_operation").into_owned(),
                    cx,
                    move |this, _, cx| {
                        let operation_id = cancel_id.clone();
                        this.call(
                            cx,
                            methods::CANCEL_ANTIGRAVITY_OPERATION,
                            serde_json::json!({ "operationId": operation_id }),
                            |_, _, _| {},
                        );
                    },
                ));
        } else {
            let label = if managed {
                t!("settings_providers_usage.agents.update_runtime").into_owned()
            } else {
                t!("settings_providers_usage.agents.install_runtime").into_owned()
            };
            let kind = if managed { "update" } else { "install" };
            row = row.child(action_button(theme, label, cx, move |this, _, cx| {
                this.start_op(cx, kind, None, serde_json::json!({}));
            }));
        }
        row.into_any_element()
    }

    fn render_instance_card(
        &mut self,
        theme: &Theme,
        view: &AgentInstanceView,
        card_ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = view.id.clone();
        let mut card = div()
            .mt(px(10.0))
            .p(px(14.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(8.0));

        let mut head = div().flex().flex_row().items_center().gap(px(8.0));
        head = head.child(widgets::row_title(
            theme,
            SharedString::from(view.name.clone()),
        ));
        head = head.child(widgets::badge(
            theme,
            t!("settings_providers_usage.agents.experimental_badge").into_owned(),
        ));
        if !view.enabled {
            head = head.child(widgets::badge(
                theme,
                t!("settings_providers_usage.agents.disabled_badge").into_owned(),
            ));
        }
        // Enable toggle.
        let toggle_id = id.clone();
        let enabled = view.enabled;
        head = head.child(
            div()
                .id(("instance-toggle", card_ix))
                .ml_auto()
                .child(widgets::toggle_switch(theme, enabled))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let instance_id = toggle_id.clone();
                    let next = !enabled;
                    this.call(
                        cx,
                        methods::SET_AGENT_INSTANCE_ENABLED,
                        serde_json::json!({ "instanceId": instance_id, "enabled": next }),
                        |page, value, cx| page.apply_reply(value, cx),
                    );
                })),
        );
        card = card.child(head);

        let mut meta = Vec::new();
        if let Some(method) = &view.auth_method {
            meta.push(format!(
                "{}: {method}",
                t!("settings_providers_usage.agents.auth_label")
            ));
        }
        if let Some(version) = &view.runtime_version {
            meta.push(format!("agy {version}"));
        }
        if let Some(source) = &view.runtime_source {
            meta.push(source.clone());
        }
        meta.push(format!(
            "{}: {}",
            t!("settings_providers_usage.agents.models_label"),
            view.model_count
        ));
        if view.models_stale {
            meta.push(t!("settings_providers_usage.agents.models_stale").into_owned());
        }
        card = card.child(widgets::meta_line(
            theme,
            vec![SharedString::from(meta.join(" · ")).into_any_element()],
        ));

        if view.enabled {
            // Actions row.
            let mut actions = div().flex().flex_row().gap(px(8.0)).flex_wrap();
            let auth_id = id.clone();
            let auth_open = self.auth_open.as_deref() == Some(id.as_str());
            actions = actions.child(action_button(
                theme,
                t!("settings_providers_usage.agents.authenticate").into_owned(),
                cx,
                move |this, _, cx| {
                    this.auth_open = if auth_open {
                        None
                    } else {
                        Some(auth_id.clone())
                    };
                    if this.auth_open.is_some() {
                        // Materialize the form inputs for this instance.
                        if let Some(reply) = this.agents.ready().cloned()
                            && let Some(view) =
                                reply.agents.iter().find(|v| v.id == auth_id).cloned()
                        {
                            let _ = this.auth_form(&view, cx);
                        }
                    }
                    cx.notify();
                },
            ));
            let refresh_id = id.clone();
            actions = actions.child(action_button(
                theme,
                t!("settings_providers_usage.agents.refresh_models").into_owned(),
                cx,
                move |this, _, cx| {
                    this.start_op(
                        cx,
                        "refresh-models",
                        Some(refresh_id.clone()),
                        serde_json::json!({}),
                    );
                },
            ));
            let signout_id = id.clone();
            if self.confirm_sign_out.as_deref() == Some(id.as_str()) {
                let confirm_id = id.clone();
                actions = actions.child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.sign_out_confirm").into_owned(),
                    cx,
                    move |this, _, cx| {
                        this.start_op(
                            cx,
                            "sign-out",
                            Some(confirm_id.clone()),
                            serde_json::json!({}),
                        );
                        this.confirm_sign_out = None;
                        cx.notify();
                    },
                ));
                actions = actions.child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.cancel").into_owned(),
                    cx,
                    move |this, _, cx| {
                        this.confirm_sign_out = None;
                        cx.notify();
                    },
                ));
            } else {
                actions = actions.child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.sign_out").into_owned(),
                    cx,
                    move |this, _, cx| {
                        this.confirm_sign_out = Some(signout_id.clone());
                        cx.notify();
                    },
                ));
            }
            let remove_id = id.clone();
            let confirming = self.confirm_remove.as_deref() == Some(id.as_str());
            if confirming {
                let cancel_id = id.clone();
                actions = actions.child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.remove_confirm").into_owned(),
                    cx,
                    move |this, _, cx| {
                        let instance_id = cancel_id.clone();
                        this.call(
                            cx,
                            methods::REMOVE_ANTIGRAVITY_INSTANCE,
                            serde_json::json!({ "instanceId": instance_id }),
                            |page, value, cx| {
                                page.confirm_remove = None;
                                page.apply_reply(value, cx);
                            },
                        );
                    },
                ));
                actions = actions.child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.cancel").into_owned(),
                    cx,
                    move |this, _, cx| {
                        this.confirm_remove = None;
                        cx.notify();
                    },
                ));
            } else {
                actions = actions.child(action_button(
                    theme,
                    t!("settings_providers_usage.agents.remove").into_owned(),
                    cx,
                    move |this, _, cx| {
                        this.confirm_remove = Some(remove_id.clone());
                        cx.notify();
                    },
                ));
            }
            card = card.child(actions);

            if self.auth_open.as_deref() == Some(id.as_str()) {
                let form = self.auth_form(view, cx);
                card = card.child(self.render_auth_form(theme, view, &form, cx));
            }
        }

        card.into_any_element()
    }

    fn render_auth_form(
        &mut self,
        theme: &Theme,
        view: &AgentInstanceView,
        form: &AuthForm,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut col = div().flex().flex_col().gap(px(8.0)).mt(px(4.0));
        let view_id = view.id.clone();
        // Method chips.
        let mut methods_row = div().flex().flex_row().gap(px(6.0)).flex_wrap();
        for (chip_ix, (method_id, label_key)) in AUTH_METHODS.iter().enumerate() {
            let method_id = *method_id;
            let label_key: &str = label_key;
            let selected = form.method == method_id;
            let picked = method_id.to_string();
            let view_id = view_id.clone();
            methods_row = methods_row.child(
                div()
                    .id(("auth-method", chip_ix))
                    .rounded(px(999.0))
                    .px(px(8.0))
                    .py(px(2.0))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(crate::theme::ink(0.10)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(f) = this.auth_forms.get_mut(&view_id) {
                            f.method = picked.clone();
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if selected {
                                theme.text
                            } else {
                                theme.text_muted
                            })
                            .child(t!(label_key)),
                    ),
            );
        }
        col = col.child(methods_row);

        let needs_project = matches!(form.method.as_str(), "agent-platform" | "oauth-business");
        if needs_project {
            col = col.child(field(
                theme,
                t!("settings_providers_usage.agents.project_label").into_owned(),
                &form.project,
            ));
            col = col.child(field(
                theme,
                t!("settings_providers_usage.agents.location_label").into_owned(),
                &form.location,
            ));
        }
        if form.method == "gemini-api-key" {
            col = col.child(field(
                theme,
                t!("settings_providers_usage.agents.api_key_label").into_owned(),
                &form.api_key,
            ));
        }

        let start_id = view.id.clone();
        let start_form = form.clone();
        let start_view = view.clone();
        col = col.child(action_button(
            theme,
            t!("settings_providers_usage.agents.sign_in").into_owned(),
            cx,
            move |this, _, cx| {
                // Persist the form's method/project/location first so
                // the login runs against exactly the visible config.
                let project = start_form.project.read(cx).text().trim().to_string();
                let location = start_form.location.read(cx).text().trim().to_string();
                let mut auth = serde_json::json!({ "method": start_form.method.clone() });
                if !project.is_empty() {
                    auth["project"] = serde_json::json!(project);
                }
                if !location.is_empty() {
                    auth["location"] = serde_json::json!(location);
                }
                let instance = serde_json::json!({
                    "id": start_id.clone(),
                    "kind": "antigravity",
                    "name": start_view.name.clone(),
                    "enabled": start_view.enabled,
                    "auth": auth,
                    "binaryPathOverride": start_view.binary_path_override.clone(),
                    "modelCache": { "models": [], "stale": false },
                    "createdAt": 0,
                    "updatedAt": 0,
                });
                let mut extra = serde_json::json!({});
                if start_form.method == "gemini-api-key" {
                    extra["apiKey"] = serde_json::json!(start_form.api_key.read(cx).text().trim());
                }
                let start_id2 = start_id.clone();
                this.call(
                    cx,
                    methods::SAVE_ANTIGRAVITY_INSTANCE,
                    serde_json::json!({ "instance": instance }),
                    move |page, _value, cx| {
                        page.start_op(cx, "authenticate", Some(start_id2.clone()), extra.clone());
                    },
                );
            },
        ));

        // Callback paste (visible while an authenticate op runs).
        if let Some(op) = self.running_op("authenticate", Some(&view.id)) {
            let op_id = op.id.clone();
            let callback_input = form.callback.clone();
            col = col.child(field(
                theme,
                t!("settings_providers_usage.agents.callback_label").into_owned(),
                &callback_input,
            ));
            let submit_id = op_id.clone();
            col = col.child(action_button(
                theme,
                t!("settings_providers_usage.agents.submit_callback").into_owned(),
                cx,
                move |this, _, cx| {
                    let url = callback_input.read(cx).text().trim().to_string();
                    let operation_id = submit_id.clone();
                    this.call(
                        cx,
                        methods::SUBMIT_ANTIGRAVITY_CALLBACK,
                        serde_json::json!({ "operationId": operation_id, "url": url }),
                        |_, _, _| {},
                    );
                },
            ));
        }
        col.into_any_element()
    }

    fn render_add_form(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut col =
            div()
                .mt(px(20.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(widgets::section_label(
                    theme,
                    t!("settings_providers_usage.agents.add_label").into_owned(),
                ));
        col = col.child(field(
            theme,
            t!("settings_providers_usage.agents.name_label").into_owned(),
            &self.add_name.clone(),
        ));
        let mut methods_row = div().flex().flex_row().gap(px(6.0)).flex_wrap();
        for (chip_ix, (method_id, label_key)) in AUTH_METHODS.iter().enumerate() {
            let method_id = *method_id;
            let label_key: &str = label_key;
            let selected = self.add_method == method_id;
            methods_row = methods_row.child(
                div()
                    .id(("add-auth-method", chip_ix))
                    .rounded(px(999.0))
                    .px(px(8.0))
                    .py(px(2.0))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(crate::theme::ink(0.10)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.add_method = method_id.to_string();
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if selected {
                                theme.text
                            } else {
                                theme.text_muted
                            })
                            .child(t!(label_key)),
                    ),
            );
        }
        col = col.child(methods_row);
        if matches!(
            self.add_method.as_str(),
            "agent-platform" | "oauth-business"
        ) {
            col = col.child(field(
                theme,
                t!("settings_providers_usage.agents.project_label").into_owned(),
                &self.add_project.clone(),
            ));
            col = col.child(field(
                theme,
                t!("settings_providers_usage.agents.location_label").into_owned(),
                &self.add_location.clone(),
            ));
        }
        let name_input = self.add_name.clone();
        let project_input = self.add_project.clone();
        let location_input = self.add_location.clone();
        col = col.child(action_button(
            theme,
            t!("settings_providers_usage.agents.add_instance").into_owned(),
            cx,
            move |this, _, cx| {
                let name = name_input.read(cx).text().trim().to_string();
                let project = project_input.read(cx).text().trim().to_string();
                let location = location_input.read(cx).text().trim().to_string();
                let mut auth = serde_json::json!({ "method": this.add_method.clone() });
                if !project.is_empty() {
                    auth["project"] = serde_json::json!(project);
                }
                if !location.is_empty() {
                    auth["location"] = serde_json::json!(location);
                }
                let instance = serde_json::json!({
                    "id": "",
                    "kind": "antigravity",
                    "name": if name.is_empty() { "Antigravity".to_string() } else { name },
                    "enabled": true,
                    "auth": auth,
                    "modelCache": { "models": [], "stale": false },
                    "createdAt": 0,
                    "updatedAt": 0,
                });
                this.call(
                    cx,
                    methods::SAVE_ANTIGRAVITY_INSTANCE,
                    serde_json::json!({ "instance": instance }),
                    |page, value, cx| page.apply_reply(value, cx),
                );
            },
        ));
        col.into_any_element()
    }
}

fn field(theme: &Theme, label: String, input: &Entity<ComposerInput>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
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
        .into_any_element()
}

fn action_button(
    theme: &Theme,
    label: String,
    cx: &mut Context<AgentsPage>,
    handler: impl Fn(&mut AgentsPage, &mut Window, &mut Context<AgentsPage>) + 'static,
) -> AnyElement {
    let id_suffix = label.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(b as usize)
    });
    div()
        .id(("agents-action", id_suffix))
        .rounded(px(8.0))
        .px(px(10.0))
        .py(px(5.0))
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|s| s.bg(crate::theme::ink(0.06)))
        .on_click(cx.listener(move |this, _event, window, cx| {
            handler(this, window, cx);
        }))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme.text)
                .child(SharedString::from(label)),
        )
        .into_any_element()
}
