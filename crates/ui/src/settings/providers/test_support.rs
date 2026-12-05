//! Shared test harness: a fake engine serving the providers page's reads
//! and writes, and the visual-window driver.

use super::*;

/// The fake engine behind the page tests: the providers/models reads and
/// the definition, key, and record writes (recorded for assertions).
pub(super) struct FakeProvidersEngine {
    /// The panels' catalog — the second entry is the user's custom
    /// model, dropped when `ResetProviderCatalog` lands.
    pub(super) catalog: std::sync::Mutex<Vec<serde_json::Value>>,
    /// SaveModelRecord params, in call order.
    pub(super) records: std::sync::Mutex<Vec<serde_json::Value>>,
    /// SaveCustomProvider params, in call order.
    pub(super) custom_saves: std::sync::Mutex<Vec<serde_json::Value>>,
    /// SaveProviderKey params, in call order.
    pub(super) saved_keys: std::sync::Mutex<Vec<serde_json::Value>>,
    /// ProbeProvider params, in call order.
    pub(super) probes: std::sync::Mutex<Vec<serde_json::Value>>,
    /// The canned ProbeProvider listing (bare ids, one already offered).
    pub(super) probe_ids: std::sync::Mutex<Vec<String>>,
    /// The provider-qualified ids `ListHiddenModels` reports.
    pub(super) hidden_ids: std::sync::Mutex<Vec<String>>,
    /// SetProviderLogo / RemoveProviderLogo calls: (method, params).
    pub(super) logo_calls: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    /// RemoveCustomProvider params, in call order.
    pub(super) removed: std::sync::Mutex<Vec<serde_json::Value>>,
    /// RemoveProviderKey params, in call order.
    pub(super) removed_keys: std::sync::Mutex<Vec<serde_json::Value>>,
    /// The store RevealProviderKey reads (provider → key).
    pub(super) keys: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Canned `PreviewFetchedModels` rows by id; an id without one gets the
    /// plain defaults the real engine answers for a model it has never
    /// heard of.
    pub(super) preview_rows: std::sync::Mutex<Vec<serde_json::Value>>,
    /// A complete raw `PreviewFetchedModels` reply, replacing the canned rows.
    pub(super) preview_reply: std::sync::Mutex<Option<serde_json::Value>>,
    /// SaveFetchedModels params, in call order.
    pub(super) fetched_saves: std::sync::Mutex<Vec<serde_json::Value>>,
    /// GetModelRecord's canned records, whole.
    pub(super) records_served: std::sync::Mutex<Vec<serde_json::Value>>,
    /// When set, `PreviewFetchedModels` fails with this message.
    pub(super) preview_error: std::sync::Mutex<Option<String>>,
    /// Extra `custom` provider rows `ListProviders` appends after its two
    /// builtins — the Configure dialog edits a definition only on one.
    pub(super) custom_rows: std::sync::Mutex<Vec<serde_json::Value>>,
}

/// The fake's built-in provider rows: `SaveCustomProvider` refuses these
/// the way the engine refuses a catalog id.
const BUILTIN_PROVIDER_IDS: [&str; 2] = ["acme", "beta"];

/// List one user-defined provider row — `configured` says whether it
/// carries a stored key. The Configure dialog edits a definition only on a
/// custom row, so the tests of that flow put one behind the page.
pub(super) fn add_custom_row(
    engine: &FakeProvidersEngine,
    id: &str,
    name: &str,
    base_url: &str,
    configured: bool,
) {
    engine.custom_rows.lock().unwrap().push(serde_json::json!({
        "id": id,
        "name": name,
        "abbreviation": id[..2].to_ascii_uppercase(),
        "configured": configured,
        "variants": [{
            "id": id,
            "name": name,
            "configured": configured,
            "baseUrl": base_url,
            "api": "openai-completions",
        }],
        "custom": true,
    }));
}

#[async_trait::async_trait]
impl holt_rpc::RpcService for FakeProvidersEngine {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
        use holt_rpc::{RpcError, RpcReply};
        match method {
            methods::LIST_PROVIDERS => {
                let provider = |id: &str, name: &str, abbreviation: &str, variants: &[&str]| {
                    serde_json::json!({
                        "id": id,
                        "name": name,
                        "abbreviation": abbreviation,
                        "configured": true,
                        "variants": variants
                            .iter()
                            .map(|variant| {
                                serde_json::json!({
                                    "id": variant,
                                    "name": name,
                                    "configured": true,
                                })
                            })
                            .collect::<Vec<_>>(),
                        "custom": false,
                    })
                };
                // Beta is an organization with a second (regional) variant.
                let mut rows = vec![
                    provider("acme", "Acme", "A", &["acme"]),
                    provider("beta", "Beta Labs", "B", &["beta", "beta-cn"]),
                ];
                rows.extend(self.custom_rows.lock().unwrap().iter().cloned());
                RpcReply::value(&serde_json::Value::Array(rows))
            }
            methods::LIST_MODELS => {
                let provider = params["providerId"].as_str().unwrap_or_default();
                let rows: Vec<serde_json::Value> = self
                    .catalog
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|row| row["provider"] == serde_json::json!(provider))
                    .cloned()
                    .collect();
                RpcReply::value(&serde_json::Value::Array(rows))
            }
            methods::RESET_PROVIDER_CATALOG => {
                self.catalog
                    .lock()
                    .unwrap()
                    .retain(|row| row["id"] != "acme/acme-custom");
                RpcReply::value(&serde_json::json!({}))
            }
            methods::LIST_API_DIALECTS => RpcReply::value(&serde_json::json!([
                "anthropic-messages",
                "openai-completions",
                "openai-responses"
            ])),
            methods::SAVE_MODEL_RECORD => {
                self.records.lock().unwrap().push(params.clone());
                RpcReply::value(&serde_json::json!({}))
            }
            methods::PREVIEW_FETCHED_MODELS => {
                if let Some(error) = self.preview_error.lock().unwrap().clone() {
                    return Err(RpcError::Failed(error));
                }
                if let Some(reply) = self.preview_reply.lock().unwrap().clone() {
                    return RpcReply::value(&reply);
                }
                let canned = self.preview_rows.lock().unwrap().clone();
                let rows = params["modelIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|id| {
                        canned
                            .iter()
                            .find(|row| row["id"] == *id)
                            .cloned()
                            .unwrap_or_else(|| {
                                let id = id.as_str().unwrap_or_default();
                                serde_json::json!({
                                    "id": id,
                                    "name": match id.chars().next() {
                                        Some(first) => first.to_uppercase().collect::<String>() + &id[1..],
                                        None => String::new(),
                                    },
                                    "source": null,
                                    "startsFrom": null,
                                    "levelsEstimated": false,
                                    "estimatedFrom": null,
                                    "offered": false,
                                    "canTurnOff": true,
                                    "contextWindow": 200000,
                                    "maxTokens": 8192,
                                    "reasoningLevels": [],
                                    "input": ["text"],
                                    "cost": { "input": 0.0, "output": 0.0 },
                                })
                            })
                    })
                    .collect::<Vec<_>>();
                RpcReply::value(&serde_json::Value::Array(rows))
            }
            methods::SAVE_FETCHED_MODELS => {
                self.fetched_saves.lock().unwrap().push(params.clone());
                RpcReply::value(&serde_json::json!({}))
            }
            methods::GET_MODEL_RECORD => {
                let provider = params["providerId"].as_str().unwrap_or_default();
                let model = params["modelId"].as_str().unwrap_or_default();
                let served = self
                    .records_served
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|record| {
                        record["provider"] == provider
                            && (record["id"] == model
                                || format!(
                                    "{}/{}",
                                    record["provider"].as_str().unwrap_or_default(),
                                    record["id"].as_str().unwrap_or_default()
                                ) == model)
                    })
                    .cloned();
                match served {
                    Some(record) => RpcReply::value(&record),
                    None => Err(RpcError::BadParams(format!("unknown model for {provider}"))),
                }
            }
            methods::LIST_HIDDEN_MODELS => {
                let rows: Vec<serde_json::Value> = self
                    .hidden_ids
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|id| serde_json::json!({ "id": id, "label": id }))
                    .collect();
                RpcReply::value(&serde_json::Value::Array(rows))
            }
            methods::SAVE_CUSTOM_PROVIDER => {
                // The engine's rule, mirrored: a definition never lands
                // under a catalog id. A fake that took any id let a builtin's
                // Base URL edit pass its test while the engine refused it.
                let id = params["id"].as_str().unwrap_or_default();
                if BUILTIN_PROVIDER_IDS.contains(&id) {
                    return Err(RpcError::BadParams(
                        "provider id already exists in the built-in catalog".into(),
                    ));
                }
                self.custom_saves.lock().unwrap().push(params.clone());
                // The engine's contract, mirrored: a key riding the
                // definition is stored with it, under the provider's id.
                if let Some(key) = params["key"].as_str().filter(|key| !key.trim().is_empty()) {
                    self.keys.lock().unwrap().insert(
                        params["id"].as_str().unwrap_or_default().to_string(),
                        key.to_string(),
                    );
                }
                RpcReply::value(&serde_json::json!({}))
            }
            methods::REMOVE_CUSTOM_PROVIDER => {
                self.removed.lock().unwrap().push(params.clone());
                RpcReply::value(&serde_json::json!({}))
            }
            methods::REMOVE_PROVIDER_KEY => {
                self.removed_keys.lock().unwrap().push(params.clone());
                self.keys
                    .lock()
                    .unwrap()
                    .remove(params["providerId"].as_str().unwrap_or_default());
                RpcReply::value(&serde_json::json!({}))
            }
            methods::SET_PROVIDER_LOGO | methods::REMOVE_PROVIDER_LOGO => {
                self.logo_calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), params.clone()));
                RpcReply::value(&serde_json::json!({}))
            }
            methods::SAVE_PROVIDER_KEY => {
                self.saved_keys.lock().unwrap().push(params.clone());
                if let Some(key) = params["key"].as_str() {
                    self.keys.lock().unwrap().insert(
                        params["providerId"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        key.to_string(),
                    );
                }
                RpcReply::value(&serde_json::json!({}))
            }
            methods::REVEAL_PROVIDER_KEY => RpcReply::value(&serde_json::json!({
                "key": self
                    .keys
                    .lock()
                    .unwrap()
                    .get(params["providerId"].as_str().unwrap_or_default())
                    .cloned(),
            })),
            methods::PROBE_PROVIDER => {
                self.probes.lock().unwrap().push(params.clone());
                RpcReply::value(&serde_json::json!({
                    "ok": true,
                    "status": "ok",
                    "latencyMs": 5,
                    "modelIds": self.probe_ids.lock().unwrap().clone(),
                    "dialect": "openai-completions",
                    "error": serde_json::Value::Null,
                }))
            }
            _ => Err(RpcError::UnknownMethod(method.to_string())),
        }
    }
}

pub(super) struct ProvidersHarness<'a> {
    pub(super) page: Entity<ProvidersPage>,
    pub(super) visual: &'a mut gpui::VisualTestContext,
    pub(super) engine: std::sync::Arc<FakeProvidersEngine>,
    pub(super) runtime: tokio::runtime::Runtime,
    pub(super) _dir: tempfile::TempDir,
}

/// A page over a real engine, driven the same way as [`ProvidersHarness`]:
/// for the flows whose proof is the engine's own refusal or store — what a
/// fake answers is only what the test wrote into it.
pub(super) struct EngineHarness<'a> {
    pub(super) page: Entity<ProvidersPage>,
    pub(super) visual: &'a mut gpui::VisualTestContext,
    pub(super) runtime: tokio::runtime::Runtime,
    pub(super) _dir: tempfile::TempDir,
}

/// Let the runtime turn and the window settle: the engine's client answers
/// on the runtime, then gpui drains what the reply queued.
pub(super) fn pump(runtime: &tokio::runtime::Runtime, visual: &gpui::VisualTestContext) {
    for _ in 0..8 {
        runtime.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
}

/// Click a rendered selector, then pump.
pub(super) fn click(
    runtime: &tokio::runtime::Runtime,
    visual: &mut gpui::VisualTestContext,
    selector: &'static str,
) {
    let bounds = visual
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} renders"));
    visual.simulate_click(bounds.center(), Default::default());
    pump(runtime, visual);
}

/// Drive the runtime and the window until `ready` holds or the budget
/// runs out: an RPC round trip does not finish on a fixed count of
/// turns. An expired budget is never a hang — the assertion waiting on
/// the state is what reports it.
pub(super) fn settle(
    runtime: &tokio::runtime::Runtime,
    visual: &mut gpui::VisualTestContext,
    mut ready: impl FnMut(&mut gpui::VisualTestContext) -> bool,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        runtime.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(5)).await });
        visual.run_until_parked();
        if ready(visual) || std::time::Instant::now() >= deadline {
            return;
        }
    }
}

impl ProvidersHarness<'_> {
    pub(super) fn pump(&self) {
        pump(&self.runtime, self.visual);
    }

    pub(super) fn click(&mut self, selector: &'static str) {
        click(&self.runtime, self.visual, selector);
    }

    pub(super) fn settle(&mut self, ready: impl FnMut(&mut gpui::VisualTestContext) -> bool) {
        settle(&self.runtime, self.visual, ready);
    }
}

impl EngineHarness<'_> {
    pub(super) fn pump(&self) {
        pump(&self.runtime, self.visual);
    }

    pub(super) fn click(&mut self, selector: &'static str) {
        click(&self.runtime, self.visual, selector);
    }

    pub(super) fn settle(&mut self, ready: impl FnMut(&mut gpui::VisualTestContext) -> bool) {
        settle(&self.runtime, self.visual, ready);
    }
}

pub(super) fn providers_harness<'a>(cx: &'a mut gpui::TestAppContext) -> ProvidersHarness<'a> {
    let engine = std::sync::Arc::new(FakeProvidersEngine {
        catalog: std::sync::Mutex::new(vec![
            serde_json::json!({
                "id": "acme/acme-1",
                "provider": "acme",
                "label": "Acme 1",
            }),
            serde_json::json!({
                "id": "acme/acme-custom",
                "provider": "acme",
                "label": "Acme custom",
                "custom": true,
            }),
            serde_json::json!({
                "id": "beta/beta-1",
                "provider": "beta",
                "label": "Beta 1",
            }),
        ]),
        records: std::sync::Mutex::new(Vec::new()),
        custom_saves: std::sync::Mutex::new(Vec::new()),
        saved_keys: std::sync::Mutex::new(Vec::new()),
        probes: std::sync::Mutex::new(Vec::new()),
        probe_ids: std::sync::Mutex::new(vec!["acme-9".to_string(), "acme-1".to_string()]),
        hidden_ids: std::sync::Mutex::new(Vec::new()),
        keys: std::sync::Mutex::new(Default::default()),
        logo_calls: std::sync::Mutex::new(Vec::new()),
        removed: std::sync::Mutex::new(Vec::new()),
        removed_keys: std::sync::Mutex::new(Vec::new()),
        preview_rows: std::sync::Mutex::new(Vec::new()),
        preview_reply: std::sync::Mutex::new(None),
        fetched_saves: std::sync::Mutex::new(Vec::new()),
        records_served: std::sync::Mutex::new(Vec::new()),
        preview_error: std::sync::Mutex::new(None),
        custom_rows: std::sync::Mutex::new(Vec::new()),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        cx.set_global(Theme::default());
        crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
    });
    let app_state = cx.new(|_| AppState::new());
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine.clone())
    };
    app_state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    let (page, visual) =
        cx.add_window_view(|_window, cx| ProvidersPage::new(app_state.clone(), cx));
    let harness = ProvidersHarness {
        page,
        visual,
        engine,
        runtime,
        _dir: dir,
    };
    harness.pump();
    harness
}

/// The page over a real engine on a caller-owned runtime, pumped once.
pub(super) fn engine_harness<'a>(
    cx: &'a mut gpui::TestAppContext,
    runtime: tokio::runtime::Runtime,
    engine: std::sync::Arc<holt_engine::LocalEngine>,
) -> EngineHarness<'a> {
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine.clone())
    };
    let dir = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        cx.set_global(Theme::default());
        crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
    });
    let app_state = cx.new(|_| AppState::new());
    app_state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    let (page, visual) =
        cx.add_window_view(|_window, cx| ProvidersPage::new(app_state.clone(), cx));
    // Tall enough for a click to reach a row at the end of the list.
    visual.simulate_resize(gpui::size(px(1280.0), px(4000.0)));
    visual.update(|_window, cx| cx.set_reduce_motion(true));
    let harness = EngineHarness {
        page,
        visual,
        runtime,
        _dir: dir,
    };
    harness.pump();
    harness
}
