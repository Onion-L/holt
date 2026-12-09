//! External Agent instance RPC (antigravity-experimental tasks 19–25):
//! ListAgents/watch/Save/enable/remove over the real engine surface.

use crate::common::{Fixture, ScriptedProvider};
use holt_rpc::{RpcReply, RpcService, methods};
use serde_json::{Value, json};

async fn call_value(engine: &holt_engine::LocalEngine, method: &str, params: Value) -> Value {
    match engine.handle(method, params).await {
        Ok(RpcReply::Value(value)) => value,
        Err(error) => panic!("{method} failed: {error}"),
        _ => panic!("{method} did not reply a value"),
    }
}

fn instance_json(id: &str) -> Value {
    json!({
        "id": id,
        "kind": "antigravity",
        "name": "Work",
        "enabled": true,
        "auth": { "method": "oauth-personal" },
        "modelCache": { "models": [], "stale": false },
        "createdAt": 0,
        "updatedAt": 0,
    })
}

#[tokio::test]
async fn list_agents_starts_with_holt_only_and_watch_matches() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);

    let listed = call_value(&engine, methods::LIST_AGENTS, json!({})).await;
    assert_eq!(listed["experimentalEnabled"], false);
    let agents = listed["agents"].as_array().unwrap();
    assert_eq!(
        agents.len(),
        1,
        "feature off: only the Holt Agent: {listed}"
    );
    assert_eq!(agents[0]["id"], "holt");
    assert_eq!(agents[0]["agent"]["kind"], "holt");

    let RpcReply::Stream(mut watch) = engine
        .handle(methods::WATCH_AGENT_INSTANCES, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchAgentInstances did not stream");
    };
    let first = crate::common::next_frame(&mut watch).await;
    assert_eq!(first["agents"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn instance_crud_round_trips_and_toggle_gates_listing() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);

    // Save with a minted id.
    let mut record = instance_json("");
    let saved = call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;
    let agents = saved["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2, "Holt + the new instance: {saved}");
    let instance = &agents[1];
    let id = instance["id"].as_str().unwrap().to_string();
    assert!(!id.is_empty());
    assert_eq!(instance["authMethod"], "oauth-personal");
    assert_eq!(instance["experimental"], true);
    record["id"] = json!(id);

    // Disable → enabled false; listing still shows the record.
    let disabled = call_value(
        &engine,
        methods::SET_AGENT_INSTANCE_ENABLED,
        json!({ "instanceId": id, "enabled": false }),
    )
    .await;
    assert_eq!(disabled["agents"][1]["enabled"], false);

    // Experimental off → replies still list records (Settings shows
    // them), with the toggle reflected.
    let toggled = call_value(
        &engine,
        methods::SET_ANTIGRAVITY_EXPERIMENTAL_ENABLED,
        json!({ "enabled": true }),
    )
    .await;
    assert_eq!(toggled["experimentalEnabled"], true);

    // Remove → back to Holt only.
    let removed = call_value(
        &engine,
        methods::REMOVE_ANTIGRAVITY_INSTANCE,
        json!({ "instanceId": id }),
    )
    .await;
    assert_eq!(removed["agents"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn save_rejects_a_record_without_an_auth_method() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    let mut record = instance_json("work");
    record["auth"] = json!({ "method": "" });
    let result = engine
        .handle(
            methods::SAVE_ANTIGRAVITY_INSTANCE,
            json!({ "instance": record }),
        )
        .await;
    assert!(result.is_err(), "blank auth method must be refused");
}
