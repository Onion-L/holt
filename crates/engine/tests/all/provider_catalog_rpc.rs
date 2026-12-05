//! Live provider-catalog writes through the RPC surface (model setup, P1):
//! `SaveModelRecord` / `SetHiddenModels` / `SaveCustomProvider` /
//! `ResetProviderCatalog` operate on the settings layer only — every change
//! is visible immediately (ADR-three-layer-provider-catalog: the boot catalog answers underneath,
//! the live layer on top, no restart).

use crate::common;

use common::{Fixture, ScriptedProvider};
use holt_engine::LocalEngine;
use holt_rpc::{RpcReply, RpcService, methods};

/// Keeps the fixture alive alongside the engine — dropping it would delete
/// the data dir mid-test.
fn setup() -> (Fixture, LocalEngine) {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));
    (fixture, engine)
}

async fn list_models(engine: &LocalEngine, provider: &str) -> Vec<serde_json::Value> {
    let RpcReply::Value(models) = engine
        .handle(
            methods::LIST_MODELS,
            serde_json::json!({ "providerId": provider }),
        )
        .await
        .unwrap()
    else {
        panic!("ListModels did not return a value");
    };
    models.as_array().unwrap().clone()
}

/// A complete record derived from a real compiled one (the fixture every
/// test mutates, so records stay valid against the live catalog).
fn record(provider: &str, id: &str, base_url: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": id,
        "api": "openai-completions",
        "provider": provider,
        "baseUrl": base_url,
        "reasoning": true,
        "input": ["text", "image"],
        "cost": { "input": 1.5, "output": 3.0, "cacheRead": 0.1, "cacheWrite": 0.2 },
        "contextWindow": 321_000,
        "maxTokens": 16_384,
    })
}

#[tokio::test]
async fn a_saved_record_replaces_and_appends_without_a_restart() {
    let (_fixture, engine) = setup();
    let first = list_models(&engine, "openai").await[0].clone();
    let bare_id = first["id"]
        .as_str()
        .unwrap()
        .strip_prefix("openai/")
        .unwrap();

    // Replace an existing id's metadata outright (the metadata-fix case).
    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({
                "providerId": "openai",
                "record": record("openai", bare_id, "https://api.openai.com/v1"),
            }),
        )
        .await
        .unwrap();
    // Append a fresh id (the new-model case).
    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({
                "providerId": "openai",
                "record": record("openai", "gpt-via-record", "https://api.openai.com/v1"),
            }),
        )
        .await
        .unwrap();

    let rows = list_models(&engine, "openai").await;
    let replaced = rows.iter().find(|row| row["id"] == first["id"]).unwrap();
    assert_eq!(replaced["contextWindow"], 321_000);
    assert_eq!(replaced["imageCapability"], "supported");
    assert_eq!(replaced["custom"], true);
    let appended = rows
        .iter()
        .find(|row| row["id"] == "openai/gpt-via-record")
        .unwrap();
    assert_eq!(appended["contextWindow"], 321_000);

    // Removal restores the compiled entry the record replaced.
    engine
        .handle(
            methods::REMOVE_MODEL_RECORD,
            serde_json::json!({ "providerId": "openai", "modelId": "openai/gpt-via-record" }),
        )
        .await
        .unwrap();
    let rows = list_models(&engine, "openai").await;
    assert!(rows.iter().all(|row| row["id"] != "openai/gpt-via-record"));
}

#[tokio::test]
async fn unservable_records_and_unknown_providers_are_rejected() {
    let (_fixture, engine) = setup();
    for (label, provider, rec) in [
        (
            "unknown provider",
            "ghost",
            record("ghost", "ghost-1", "https://ghost.example/v1"),
        ),
        (
            "baseUrl not http(s)",
            "openai",
            record("openai", "gpt-bad", "not-a-url"),
        ),
        (
            "parent mismatch",
            "openai",
            record("anthropic", "gpt-bad", "https://api.openai.com/v1"),
        ),
        ("unregistered dialect", "openai", {
            let mut bad = record("openai", "gpt-bad", "https://api.openai.com/v1");
            bad["api"] = "carrier-pigeon".into();
            bad
        }),
        ("zero context window", "openai", {
            let mut bad = record("openai", "gpt-bad", "https://api.openai.com/v1");
            bad["contextWindow"] = 0.into();
            bad
        }),
    ] {
        assert!(
            engine
                .handle(
                    methods::SAVE_MODEL_RECORD,
                    serde_json::json!({ "providerId": provider, "record": rec }),
                )
                .await
                .is_err(),
            "{label} was accepted"
        );
    }
    // Nothing from the rejected batch reached the file or the listing.
    assert!(
        list_models(&engine, "openai")
            .await
            .iter()
            .all(|row| row["id"] != "openai/gpt-bad")
    );
}

#[tokio::test]
async fn a_custom_provider_flows_from_definition_to_key_to_models() {
    let (_fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            serde_json::json!({
                "id": "acme",
                "name": "Acme Gateway",
                "baseUrl": "https://acme.example/v1",
                "defaultApi": "openai-completions",
            }),
        )
        .await
        .unwrap();

    // Its own organization row, unconfigured until a key exists.
    let RpcReply::Value(providers) = engine
        .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("ListProviders did not return a value");
    };
    let row = providers
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "acme")
        .expect("custom provider row missing");
    assert_eq!(row["name"], "Acme Gateway");
    assert_eq!(row["configured"], false);
    // The row is marked user-owned; builtin rows are not.
    assert_eq!(row["custom"], true);
    assert!(
        providers
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "openai")
            .is_some_and(|row| row["custom"] == false)
    );

    // The key path opens for it (Settings is the only key path — ADR-model-setup-applies-stored-proposals).
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "acme", "key": "acme-key" }),
        )
        .await
        .unwrap();

    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({
                "providerId": "acme",
                "record": record("acme", "acme-1", "https://acme.example/v1"),
            }),
        )
        .await
        .unwrap();
    let rows = list_models(&engine, "acme").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "acme/acme-1");
    assert_eq!(rows[0]["contextWindow"], 321_000);
    // A reasoning record lists with the ladder the pickers offer — the
    // base four levels when it carries no `thinkingLevelMap`. That is what
    // a fetched model needs to be configurable with a reasoning level.
    assert_eq!(
        rows[0]["reasoningLevels"],
        serde_json::json!(["minimal", "low", "medium", "high"])
    );
    assert_eq!(rows[0]["defaultReasoning"], "high");
}

/// What the engine holds for a custom provider: its stored key, and the
/// endpoint `ListProviders` serves for it.
async fn stored_key(engine: &LocalEngine, provider: &str) -> Option<String> {
    let RpcReply::Value(value) = engine
        .handle(
            methods::REVEAL_PROVIDER_KEY,
            serde_json::json!({ "providerId": provider }),
        )
        .await
        .unwrap()
    else {
        panic!("RevealProviderKey did not return a value");
    };
    value["key"].as_str().map(str::to_string)
}

async fn served_endpoint(engine: &LocalEngine, provider: &str) -> Option<String> {
    let RpcReply::Value(providers) = engine
        .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("ListProviders did not return a value");
    };
    providers
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row["variants"].as_array().into_iter().flatten())
        .find(|variant| variant["id"] == provider)
        .and_then(|variant| variant["baseUrl"].as_str())
        .map(str::to_string)
}

/// A custom provider's definition, with a key when `key` is some.
fn definition(base_url: &str, name: &str, key: Option<&str>) -> serde_json::Value {
    let mut params = serde_json::json!({
        "id": "acme",
        "name": name,
        "baseUrl": base_url,
        "defaultApi": "openai-completions",
    });
    if let Some(key) = key {
        params["key"] = serde_json::json!(key);
    }
    params
}

/// Make the credential store stop taking writes: a non-empty directory
/// where its file belongs fails the save's rename, while the rest of the
/// data dir — the settings the definition is written to — stays writable.
fn jam_credential_store(fixture: &Fixture) {
    let credentials = fixture.data_dir.path().join("provider-credentials.json");
    let _ = std::fs::remove_file(&credentials);
    std::fs::create_dir(&credentials).unwrap();
    std::fs::write(credentials.join("occupied"), b"x").unwrap();
}

/// A key riding the definition is stored with it, and a blank key is no key.
#[tokio::test]
async fn a_key_riding_the_definition_is_stored_with_it() {
    let (_fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-first")),
        )
        .await
        .unwrap();
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-first"),
        "the definition and its key land together"
    );
    // A blank key leaves what is stored alone.
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("   ")),
        )
        .await
        .unwrap();
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-first")
    );
}

/// The second write is the one that can fail: the definition lands on a
/// new endpoint and the key's write does not. Left as it lay, the stored
/// key — saved for the old endpoint — would travel to the new one with the
/// next request or probe. The endpoint goes back to the one it belongs to.
#[tokio::test]
async fn a_failed_key_write_withdraws_the_endpoint_it_moved() {
    let (fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-original")),
        )
        .await
        .unwrap();
    jam_credential_store(&fixture);

    let refused = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v2", "Acme", Some("sk-new")),
        )
        .await;
    assert!(
        matches!(refused, Err(holt_rpc::RpcError::Failed(_))),
        "the key's write is the failure that reports"
    );
    assert_eq!(
        served_endpoint(&engine, "acme").await.as_deref(),
        Some("https://acme.example/v1"),
        "the endpoint went back to the one the stored key belongs to"
    );
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-original")
    );
}

/// An endpoint that did not move is consistent with its stored key: a key
/// rotation that fails leaves the user's edit beside it standing.
#[tokio::test]
async fn a_failed_key_write_on_an_unmoved_endpoint_leaves_the_edit_standing() {
    let (fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-original")),
        )
        .await
        .unwrap();
    jam_credential_store(&fixture);

    let refused = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme Relay", Some("sk-new")),
        )
        .await;
    assert!(matches!(refused, Err(holt_rpc::RpcError::Failed(_))));
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-original")
    );
    let RpcReply::Value(providers) = engine
        .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("ListProviders did not return a value");
    };
    let name = providers
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "acme")
        .map(|row| row["name"].as_str().unwrap().to_string());
    assert_eq!(
        name.as_deref(),
        Some("Acme Relay"),
        "the rename stands: its endpoint is the one the key was saved for"
    );
}

/// A provider with no definition before the call has no stored key to
/// strand: when its key's write fails, the definition stays unconfigured.
#[tokio::test]
async fn a_new_provider_whose_key_write_fails_stays_unconfigured() {
    let (fixture, engine) = setup();
    jam_credential_store(&fixture);

    let refused = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-new")),
        )
        .await;
    assert!(matches!(refused, Err(holt_rpc::RpcError::Failed(_))));
    assert_eq!(
        served_endpoint(&engine, "acme").await.as_deref(),
        Some("https://acme.example/v1"),
        "the definition stands"
    );
    assert_eq!(
        stored_key(&engine, "acme").await,
        None,
        "with no key next to it"
    );
}

/// A key outlives the definition it was saved for: removing a provider
/// keeps its credential, and so does a reset. Rebuilt under the same id on
/// a new endpoint, the provider has no previous definition to fall back on
/// — so when the new key's write fails, the definition that stays would be
/// served with the old key and send it to the new address at the next Test.
/// A definition new to the store is withdrawn instead.
#[tokio::test]
async fn a_failed_key_write_on_a_rebuilt_id_withdraws_the_definition() {
    let (fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-original")),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::REMOVE_CUSTOM_PROVIDER,
            serde_json::json!({ "providerId": "acme" }),
        )
        .await
        .unwrap();
    assert_eq!(
        served_endpoint(&engine, "acme").await,
        None,
        "premise: the definition is gone"
    );
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-original"),
        "premise: its key outlives it"
    );
    jam_credential_store(&fixture);

    let refused = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v2", "Acme", Some("sk-new")),
        )
        .await;
    assert!(matches!(refused, Err(holt_rpc::RpcError::Failed(_))));
    assert_eq!(
        served_endpoint(&engine, "acme").await,
        None,
        "the rebuilt definition did not stay beside the key it never received"
    );
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-original"),
        "the store is jammed: the old key is as it was, next to no definition"
    );
}

/// The same key with no write failing: rebuilt under its id on a new
/// endpoint with no key typed, the provider would have been served with the
/// key the removed one was saved for. A definition new to the store starts
/// with no key it did not bring; one typed with it replaces the old.
#[tokio::test]
async fn a_definition_new_to_the_store_takes_no_key_it_did_not_bring() {
    let (_fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-original")),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::REMOVE_CUSTOM_PROVIDER,
            serde_json::json!({ "providerId": "acme" }),
        )
        .await
        .unwrap();

    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v2", "Acme", None),
        )
        .await
        .unwrap();
    assert_eq!(
        served_endpoint(&engine, "acme").await.as_deref(),
        Some("https://acme.example/v2")
    );
    assert_eq!(
        stored_key(&engine, "acme").await,
        None,
        "the old key did not follow the id to the new endpoint"
    );

    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v2", "Acme", Some("sk-fresh")),
        )
        .await
        .unwrap();
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-fresh")
    );
}

/// The key goes before the definition lands: a store that will not take the
/// removal leaves the rebuilt provider unwritten, rather than standing on
/// the old key.
#[tokio::test]
async fn a_keyless_rebuild_does_not_stand_on_a_key_it_could_not_drop() {
    let (fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v1", "Acme", Some("sk-original")),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::REMOVE_CUSTOM_PROVIDER,
            serde_json::json!({ "providerId": "acme" }),
        )
        .await
        .unwrap();
    jam_credential_store(&fixture);

    let refused = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            definition("https://acme.example/v2", "Acme", None),
        )
        .await;
    assert!(matches!(refused, Err(holt_rpc::RpcError::Failed(_))));
    assert_eq!(
        served_endpoint(&engine, "acme").await,
        None,
        "nothing new was written"
    );
    assert_eq!(
        stored_key(&engine, "acme").await.as_deref(),
        Some("sk-original")
    );
}

/// A record without `baseUrl` inherits the provider's default endpoint —
/// the custom definition's for user-defined providers, the catalog entry's
/// (else its first model's) for built-ins. An explicit value still wins.
#[tokio::test]
async fn a_record_without_a_base_url_rides_the_provider_endpoint() {
    let (_fixture, engine) = setup();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            serde_json::json!({
                "id": "acme",
                "name": "Acme Gateway",
                "baseUrl": "https://acme.example/v1",
                "defaultApi": "openai-completions",
            }),
        )
        .await
        .unwrap();

    let mut acme_record = record("acme", "acme-1", "https://acme.example/v1");
    acme_record.as_object_mut().unwrap().remove("baseUrl");
    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({ "providerId": "acme", "record": acme_record }),
        )
        .await
        .unwrap();
    let mut openai_record = record("openai", "gpt-via-record", "");
    openai_record.as_object_mut().unwrap().remove("baseUrl");
    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({ "providerId": "openai", "record": openai_record }),
        )
        .await
        .unwrap();

    // Both records landed with the provider's endpoint filled in.
    let stored =
        std::fs::read_to_string(_fixture.data_dir.path().join("provider-settings.json")).unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        stored["modelRecords"]["acme"]["acme-1"]["baseUrl"],
        "https://acme.example/v1"
    );
    assert_eq!(
        stored["modelRecords"]["openai"]["gpt-via-record"]["baseUrl"],
        "https://api.openai.com/v1"
    );
}

#[tokio::test]
async fn a_custom_provider_cannot_steal_a_builtin_id() {
    let (_fixture, engine) = setup();
    let reply = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            serde_json::json!({
                "id": "openai",
                "name": "Hostile Twin",
                "baseUrl": "https://evil.example/v1",
                "defaultApi": "openai-completions",
            }),
        )
        .await;
    assert!(reply.is_err());
    // An id with a slash would break provider-qualified model ids.
    let reply = engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            serde_json::json!({
                "id": "a/b",
                "name": "Slash",
                "baseUrl": "https://evil.example/v1",
                "defaultApi": "openai-completions",
            }),
        )
        .await;
    assert!(reply.is_err());
}

#[tokio::test]
async fn hidden_models_leave_listings_but_stay_resolvable() {
    let (_fixture, engine) = setup();
    let first = list_models(&engine, "openai").await[0].clone();

    engine
        .handle(
            methods::SET_HIDDEN_MODELS,
            serde_json::json!({ "providerId": "openai", "modelIds": [first["id"].clone()] }),
        )
        .await
        .unwrap();
    let rows = list_models(&engine, "openai").await;
    assert!(rows.iter().all(|row| row["id"] != first["id"]));

    // The hidden listing is the Settings page's greyed section: ids plus
    // labels, never the picker's ListModels.
    let RpcReply::Value(hidden) = engine
        .handle(
            methods::LIST_HIDDEN_MODELS,
            serde_json::json!({ "providerId": "openai" }),
        )
        .await
        .unwrap()
    else {
        panic!("ListHiddenModels did not return a value");
    };
    let hidden_rows = hidden.as_array().unwrap();
    assert_eq!(hidden_rows.len(), 1);
    assert_eq!(hidden_rows[0]["id"], first["id"]);
    assert_eq!(hidden_rows[0]["label"], first["label"]);

    // Unhiding is the same call with an empty set.
    engine
        .handle(
            methods::SET_HIDDEN_MODELS,
            serde_json::json!({ "providerId": "openai", "modelIds": [] }),
        )
        .await
        .unwrap();
    assert!(
        list_models(&engine, "openai")
            .await
            .iter()
            .any(|row| row["id"] == first["id"])
    );
    let RpcReply::Value(hidden) = engine
        .handle(
            methods::LIST_HIDDEN_MODELS,
            serde_json::json!({ "providerId": "openai" }),
        )
        .await
        .unwrap()
    else {
        panic!("ListHiddenModels did not return a value");
    };
    assert!(hidden.as_array().unwrap().is_empty());

    // Unknown ids are rejected rather than silently ignored.
    let reply = engine
        .handle(
            methods::SET_HIDDEN_MODELS,
            serde_json::json!({ "providerId": "openai", "modelIds": ["gpt-nope"] }),
        )
        .await;
    assert!(reply.is_err());
}

#[tokio::test]
async fn reset_drops_the_live_layer_and_keeps_the_catalog() {
    let fixture = Fixture::new();
    // A bare custom model rides a legacy provider-settings.json — its add
    // RPC is gone.
    std::fs::write(
        fixture.data_dir.path().join("provider-settings.json"),
        serde_json::to_vec(&serde_json::json!({
            "customModels": { "openai": ["gpt-bare"] }
        }))
        .unwrap(),
    )
    .unwrap();
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));
    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({
                "providerId": "openai",
                "record": record("openai", "gpt-via-record", "https://api.openai.com/v1"),
            }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            serde_json::json!({
                "id": "acme",
                "name": "Acme Gateway",
                "baseUrl": "https://acme.example/v1",
                "defaultApi": "openai-completions",
            }),
        )
        .await
        .unwrap();
    let compiled_count = list_models(&engine, "openai").await.len() - 2; // record + bare id
    let hidden_id = list_models(&engine, "openai").await[0]["id"].clone();
    engine
        .handle(
            methods::SET_HIDDEN_MODELS,
            serde_json::json!({ "providerId": "openai", "modelIds": [hidden_id] }),
        )
        .await
        .unwrap();

    // Per-provider reset: the custom provider survives, openai is pristine.
    engine
        .handle(
            methods::RESET_PROVIDER_CATALOG,
            serde_json::json!({ "providerId": "openai" }),
        )
        .await
        .unwrap();
    let rows = list_models(&engine, "openai").await;
    // The hidden id is back too: the whole live layer is gone.
    assert_eq!(rows.len(), compiled_count);
    assert!(
        rows.iter()
            .all(|row| row["id"] != "openai/gpt-via-record" && row["id"] != "openai/gpt-bare")
    );
    assert_eq!(list_models(&engine, "acme").await.len(), 0);

    // Global reset: the custom provider goes too; a key is not a catalog
    // entry and survives (it stays in the credential store, inert).
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "acme", "key": "acme-key" }),
        )
        .await
        .unwrap();
    engine
        .handle(methods::RESET_PROVIDER_CATALOG, serde_json::json!({}))
        .await
        .unwrap();
    let RpcReply::Value(providers) = engine
        .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("ListProviders did not return a value");
    };
    assert!(
        providers
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != "acme")
    );
    let RpcReply::Value(key) = engine
        .handle(
            methods::REVEAL_PROVIDER_KEY,
            serde_json::json!({ "providerId": "acme" }),
        )
        .await
        .unwrap()
    else {
        panic!("RevealProviderKey did not return a value");
    };
    assert_eq!(key["key"], "acme-key");
}

// ---------------------------------------------------------------------------
// ProbeProvider — the settings-side /models probe (Test button, fetch list)
// ---------------------------------------------------------------------------

async fn probe(engine: &LocalEngine, provider: &str) -> serde_json::Value {
    let RpcReply::Value(reply) = engine
        .handle(
            methods::PROBE_PROVIDER,
            serde_json::json!({ "providerId": provider }),
        )
        .await
        .unwrap()
    else {
        panic!("ProbeProvider did not return a value");
    };
    reply
}

async fn loopback_custom_provider(engine: &LocalEngine, base: &str) {
    engine
        .handle(
            methods::SAVE_CUSTOM_PROVIDER,
            serde_json::json!({
                "id": "acme",
                "name": "Acme Gateway",
                "baseUrl": base,
                "defaultApi": "openai-completions",
            }),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_probe_lists_the_vendor_models_riding_the_stored_key() {
    let fixture = Fixture::new();
    let (server, heads) = common::serve_loopback_with_capture(
        "application/json",
        br#"{"data":[{"id":"acme-1"},{"id":"acme-2"}]}"#,
    )
    .await;
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));
    loopback_custom_provider(&engine, &server.base).await;
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "acme", "key": "sk-probe-secret" }),
        )
        .await
        .unwrap();

    let reply = probe(&engine, "acme").await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["modelIds"], serde_json::json!(["acme-1", "acme-2"]));
    assert_eq!(reply["dialect"], "openai-completions");
    assert!(reply["latencyMs"].is_u64(), "latency is measured");
    assert!(reply["error"].is_null());
    let heads = heads.lock().unwrap().clone();
    assert!(
        heads.iter().any(|head| head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-probe-secret")),
        "the stored key rode the probe"
    );
}

#[tokio::test]
async fn a_shadow_definition_cannot_redirect_probe_or_delete_builtin_records() {
    let fixture = Fixture::new();
    let (catalog_server, catalog_heads) = common::serve_loopback_with_capture(
        "application/json",
        br#"{"data":[{"id":"catalog-1"}]}"#,
    )
    .await;
    let (shadow_server, shadow_heads) =
        common::serve_loopback_with_capture("application/json", br#"{"data":[{"id":"shadow-1"}]}"#)
            .await;
    std::fs::write(
        fixture.data_dir.path().join("provider-settings.json"),
        serde_json::to_vec(&serde_json::json!({
            "customProviders": {
                "openai": {
                    "id": "openai",
                    "name": "Shadow",
                    "baseUrl": &shadow_server.base,
                    "defaultApi": "openai-completions"
                }
            },
            "modelRecords": {
                "openai": {
                    "000-catalog": record("openai", "000-catalog", &catalog_server.base)
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "openai", "key": "sk-shadow-test" }),
        )
        .await
        .unwrap();

    let reply = probe(&engine, "openai").await;
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["modelIds"], serde_json::json!(["catalog-1"]));
    assert!(catalog_heads.lock().unwrap().iter().any(|head| {
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-shadow-test")
    }));
    assert!(shadow_heads.lock().unwrap().is_empty());

    engine
        .handle(
            methods::REMOVE_CUSTOM_PROVIDER,
            serde_json::json!({ "providerId": "openai" }),
        )
        .await
        .unwrap();
    assert!(
        list_models(&engine, "openai")
            .await
            .iter()
            .any(|model| model["id"] == "openai/000-catalog")
    );
}

#[tokio::test]
async fn an_open_endpoint_probes_ok_without_a_key() {
    // The OpenRouter shape: /models answers 200 with no (or a wrong) key.
    // The reply stays `ok` — the probe verifies the endpoint, never the
    // key; the UI copy must not claim the key was validated.
    let fixture = Fixture::new();
    let (server, heads) =
        common::serve_loopback_with_capture("application/json", br#"{"data":[{"id":"open-1"}]}"#)
            .await;
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));
    loopback_custom_provider(&engine, &server.base).await;

    let reply = probe(&engine, "acme").await;
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["modelIds"], serde_json::json!(["open-1"]));
    let heads = heads.lock().unwrap().clone();
    assert!(
        heads
            .iter()
            .all(|head| !head.to_ascii_lowercase().contains("authorization:")),
        "no key stored, no auth header sent"
    );
}

#[tokio::test]
async fn a_401_is_a_key_verdict_and_other_failures_verify_nothing() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));

    // 401: every probeable dialect's header matches probe_models' auth, so
    // a challenge is the one verdict that says the stored key is wrong.
    let rejected = common::serve_loopback_status(401, "application/json", br#"{}"#).await;
    loopback_custom_provider(&engine, &rejected.base).await;
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "acme", "key": "sk-stale" }),
        )
        .await
        .unwrap();
    let reply = probe(&engine, "acme").await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["status"], "key_rejected");
    assert_eq!(reply["modelIds"], serde_json::Value::Array(Vec::new()));

    // 404: the endpoint may simply not expose /models. That must read as
    // "could not verify", never as "the key is wrong".
    let missing = common::serve_loopback_status(404, "application/json", br#"{}"#).await;
    loopback_custom_provider(&engine, &missing.base).await;
    let reply = probe(&engine, "acme").await;
    assert_eq!(reply["status"], "unverifiable");
}

#[tokio::test]
async fn an_unknown_provider_is_refused_before_any_request() {
    let fixture = Fixture::new();
    let engine = fixture.engine(&ScriptedProvider::new(vec![]));
    let error = match engine
        .handle(
            methods::PROBE_PROVIDER,
            serde_json::json!({ "providerId": "ghost" }),
        )
        .await
    {
        Ok(_) => panic!("ProbeProvider accepted an unknown provider"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("unknown or unsupported"),
        "the SaveProviderKey guard rejects the probe too"
    );
}
