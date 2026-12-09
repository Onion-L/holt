//! External Agent instance RPC (antigravity-experimental tasks 19–25):
//! ListAgents/watch/Save/enable/remove over the real engine surface.

use std::time::Duration;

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

const FAKE_DISCOVER: &str = r##"
import json, sys
if "--version" in sys.argv:
    print("1.5.27"); sys.exit(0)
if "--help" in sys.argv:
    print("acp help ok"); sys.exit(0)
LOG = "__LOG__"
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line); m = msg.get("method"); mid = msg.get("id")
    with open(LOG, "a") as f: f.write(str(m) + "\n")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"sess-1","configOptions":[
            {"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-x","options":[{"value":"gemini-x","name":"Gemini X"},{"value":"claude-y","name":"Claude Y"}]},
            {"id":"thinkingLevel","name":"Thinking","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}
        ]}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
"##;

fn write_fake_discover(fixture: &Fixture, name: &str) -> (String, std::path::PathBuf) {
    let log = fixture.data_dir.path().join(format!("{name}.log"));
    let script_path = fixture.data_dir.path().join(name);
    std::fs::write(
        &script_path,
        format!(
            "#!/usr/bin/env python3\n{}",
            FAKE_DISCOVER.replace("__LOG__", log.to_str().unwrap())
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (script_path.display().to_string(), log)
}

#[tokio::test]
async fn list_agent_models_discovers_caches_and_marks_stale_on_failure() {
    let fixture = Fixture::new();
    let (override_path, log) = write_fake_discover(&fixture, "agy-discover");
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);

    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!(override_path);
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;

    // Refresh discovers over the wire and caches.
    let reply = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "work", "refresh": true }),
    )
    .await;
    assert_eq!(reply["instanceId"], "work");
    assert_eq!(reply["models"].as_array().unwrap().len(), 2);
    assert_eq!(reply["models"][1]["id"], "claude-y");
    assert_eq!(reply["models"][0]["thinkingLevels"], json!(["low", "high"]));
    assert_eq!(reply["stale"], false);
    assert!(reply["fetchedAt"].as_i64().is_some());
    let log_after_first = std::fs::read_to_string(&log).unwrap();
    assert_eq!(log_after_first.matches("session/new").count(), 1);

    // Cached read does not rediscover.
    let cached = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "work" }),
    )
    .await;
    assert_eq!(cached["models"].as_array().unwrap().len(), 2);
    assert_eq!(
        std::fs::read_to_string(&log)
            .unwrap()
            .matches("session/new")
            .count(),
        1,
        "cached reply must not spawn a session"
    );

    // Point the override at a missing binary: refresh fails, the last
    // good list is served stale.
    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!("/nonexistent/holt-test/agy");
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;
    let stale = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "work", "refresh": true }),
    )
    .await;
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["models"].as_array().unwrap().len(), 2);
}

async fn wait_operation_state(engine: &holt_engine::LocalEngine, want: &str) -> serde_json::Value {
    // Re-subscribing yields the current snapshot as the first frame.
    for _ in 0..100 {
        let RpcReply::Stream(mut watch) = engine
            .handle(methods::WATCH_ANTIGRAVITY_OPERATIONS, json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchAntigravityOperations did not stream");
        };
        let frame = crate::common::next_frame(&mut watch).await;
        let ops = frame.as_array().unwrap();
        if let Some(op) = ops.iter().find(|op| op["state"] == want) {
            return op.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("operation never reached state {want}");
}

#[tokio::test]
async fn refresh_models_operation_runs_and_cancel_guards() {
    let fixture = Fixture::new();
    let (override_path, _log) = write_fake_discover(&fixture, "agy-discover-op");
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);

    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!(override_path);
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;

    let started = call_value(
        &engine,
        methods::START_ANTIGRAVITY_OPERATION,
        json!({ "kind": "refresh-models", "instanceId": "work" }),
    )
    .await;
    let operation_id = started["operationId"].as_str().unwrap().to_string();
    assert!(!operation_id.is_empty());

    let done = wait_operation_state(&engine, "succeeded").await;
    assert_eq!(done["id"], operation_id);
    assert_eq!(done["kind"], "refresh-models");

    // The catalog landed.
    let models = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "work" }),
    )
    .await;
    assert_eq!(models["models"].as_array().unwrap().len(), 2);

    // Cancelling a finished operation is refused, unknown ids too.
    let finished = engine
        .handle(
            methods::CANCEL_ANTIGRAVITY_OPERATION,
            json!({ "operationId": operation_id }),
        )
        .await;
    assert!(finished.is_err());
    let unknown = engine
        .handle(
            methods::CANCEL_ANTIGRAVITY_OPERATION,
            json!({ "operationId": "nope" }),
        )
        .await;
    assert!(unknown.is_err());

    // Unknown kinds are BadParams at start.
    let bad_kind = engine
        .handle(
            methods::START_ANTIGRAVITY_OPERATION,
            json!({ "kind": "explode" }),
        )
        .await;
    assert!(bad_kind.is_err());
}
