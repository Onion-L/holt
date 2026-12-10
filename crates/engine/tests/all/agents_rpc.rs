//! External Agent instance RPC (antigravity-experimental tasks 19–25):
//! ListAgents/watch/Save/enable/remove over the real engine surface.

use std::time::Duration;

use crate::common::{Fixture, ScriptedProvider, ScriptedReply};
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
        if let Some(op) = ops.iter().find(|op| op["state"] == "failed") {
            panic!("operation failed early: {op}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("operation never reached state {want}");
}

async fn wait_operation_kind(
    engine: &holt_engine::LocalEngine,
    kind: &str,
    want: &str,
) -> serde_json::Value {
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
        if let Some(op) = ops
            .iter()
            .find(|op| op["kind"] == kind && op["state"] == want)
        {
            return op.clone();
        }
        if let Some(op) = ops
            .iter()
            .find(|op| op["kind"] == kind && op["state"] == "failed")
        {
            panic!("operation {kind} failed: {op}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("operation {kind} never reached state {want}");
}

async fn wait_operation_id(
    engine: &holt_engine::LocalEngine,
    id: &str,
    want: &str,
) -> serde_json::Value {
    for _ in 0..200 {
        let RpcReply::Stream(mut watch) = engine
            .handle(methods::WATCH_ANTIGRAVITY_OPERATIONS, json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchAntigravityOperations did not stream");
        };
        let frame = crate::common::next_frame(&mut watch).await;
        let ops = frame.as_array().unwrap();
        // The watch is retained server-side; drop our receiver by going
        // out of scope each poll (fresh snapshot first frame).
        if let Some(op) = ops.iter().find(|op| op["id"] == id) {
            if op["state"] == want {
                return op.clone();
            }
            if op["state"] == "failed" {
                panic!("operation {id} failed: {op}");
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("operation {id} never reached {want}");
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

const FAKE_AUTH: &str = r##"
import json, sys
if "--version" in sys.argv:
    print("1.5.27"); sys.exit(0)
if "--help" in sys.argv:
    print("acp help ok"); sys.exit(0)
MODE = "__MODE__"
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def reply(mid, result):
    send({"jsonrpc":"2.0","id":mid,"result":result})
while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line); m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        reply(mid, {"protocolVersion":1,"agentCapabilities":{"loadSession":True},"authMethods":[{"id":"oauth-personal","name":"Google"},{"id":"gemini-api-key","name":"Key"}],"agentInfo":{"name":"fake","version":"1.5.27"}})
    elif m == "authenticate":
        if MODE == "hang":
            continue
        reply(mid, {})
    elif m == "session/new":
        reply(mid, {"sessionId":"sess-1","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-x","options":[{"value":"gemini-x","name":"Gemini X"}]}]})
    elif m == "logout":
        reply(mid, {})
    elif mid is not None:
        reply(mid, {})
"##;

fn write_fake_auth(fixture: &Fixture, name: &str, mode: &str) -> String {
    let script_path = fixture.data_dir.path().join(name);
    std::fs::write(
        &script_path,
        format!(
            "#!/usr/bin/env python3\n{}",
            FAKE_AUTH.replace("__MODE__", mode)
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script_path.display().to_string()
}

async fn save_instance(
    engine: &holt_engine::LocalEngine,
    id: &str,
    method: &str,
    override_path: &str,
) {
    let mut record = instance_json(id);
    record["auth"] = json!({ "method": method });
    record["binaryPathOverride"] = json!(override_path);
    call_value(
        engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;
}

#[tokio::test]
async fn authenticate_operation_api_key_then_sign_out_clears_profile() {
    let fixture = Fixture::new();
    let override_path = write_fake_auth(&fixture, "agy-auth", "ok");
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    save_instance(&engine, "work", "gemini-api-key", &override_path).await;

    let started = call_value(
        &engine,
        methods::START_ANTIGRAVITY_OPERATION,
        json!({ "kind": "authenticate", "instanceId": "work", "apiKey": "AIza-test" }),
    )
    .await;
    assert!(!started["operationId"].as_str().unwrap().is_empty());
    wait_operation_state(&engine, "succeeded").await;

    // Models refreshed by the auth success path.
    let models = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "work" }),
    )
    .await;
    assert_eq!(models["models"].as_array().unwrap().len(), 1);

    // The profile exists (login touched it)…
    let profiles = fixture.data_dir.path().join("agent-profiles/antigravity");
    let profile_dirs: Vec<_> = std::fs::read_dir(&profiles)
        .map(|rd| rd.flatten().collect())
        .unwrap_or_default();
    assert_eq!(profile_dirs.len(), 1, "one profile after login");

    // …and sign-out removes it while the instance record stays.
    call_value(
        &engine,
        methods::START_ANTIGRAVITY_OPERATION,
        json!({ "kind": "sign-out", "instanceId": "work" }),
    )
    .await;
    wait_operation_kind(&engine, "sign-out", "succeeded").await;
    let remaining: Vec<_> = std::fs::read_dir(&profiles)
        .map(|rd| rd.flatten().collect())
        .unwrap_or_default();
    assert!(
        remaining.is_empty(),
        "profile wiped on sign-out: {remaining:?}"
    );
    let listed = call_value(&engine, methods::LIST_AGENTS, json!({})).await;
    assert_eq!(
        listed["agents"].as_array().unwrap().len(),
        2,
        "instance record stays"
    );
}

#[tokio::test]
async fn authenticate_operation_oauth_succeeds() {
    let fixture = Fixture::new();
    let override_path = write_fake_auth(&fixture, "agy-oauth", "ok");
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    save_instance(&engine, "personal", "oauth-personal", &override_path).await;

    call_value(
        &engine,
        methods::START_ANTIGRAVITY_OPERATION,
        json!({ "kind": "authenticate", "instanceId": "personal" }),
    )
    .await;
    let done = wait_operation_state(&engine, "succeeded").await;
    assert_eq!(done["kind"], "authenticate");
}

#[tokio::test]
async fn callback_submission_rejects_garbage_and_unknown_operations() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);

    // No such operation.
    let unknown = engine
        .handle(
            methods::SUBMIT_ANTIGRAVITY_CALLBACK,
            json!({ "operationId": "nope", "url": "http://localhost:1/auth/callback?code=a&state=b" }),
        )
        .await;
    assert!(unknown.is_err());

    // remove-runtime with nothing installed succeeds as a no-op.
    call_value(
        &engine,
        methods::START_ANTIGRAVITY_OPERATION,
        json!({ "kind": "remove-runtime" }),
    )
    .await;
    let done = wait_operation_state(&engine, "succeeded").await;
    assert_eq!(done["kind"], "remove-runtime");
}

/// Task 23 (set-default) is superseded by PRD REQ-01/tech-design: there
/// is deliberately no default-instance concept — new chats always
/// start on the Holt Agent until the user picks otherwise per chat.
/// These assertions pin that boundary so a future
/// `SetDefaultAgentInstance` cannot sneak in unnoticed.
#[tokio::test]
async fn there_is_no_default_instance_holt_is_always_first() {
    let fixture = Fixture::new();
    let override_path = write_fake_auth(&fixture, "agy-default", "ok");
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    save_instance(&engine, "work", "oauth-personal", &override_path).await;
    call_value(
        &engine,
        methods::SET_ANTIGRAVITY_EXPERIMENTAL_ENABLED,
        json!({ "enabled": true }),
    )
    .await;

    let listed = call_value(&engine, methods::LIST_AGENTS, json!({})).await;
    let agents = listed["agents"].as_array().unwrap();
    assert_eq!(agents[0]["id"], "holt", "Holt Agent leads unconditionally");
    assert_eq!(agents[0]["agent"]["kind"], "holt");
    assert_eq!(agents[1]["agent"]["kind"], "antigravity");
}

/// Seeds agent-instances.json (one "work" instance, gemini-x cached)
/// before engine assembly.
fn seed_work_instance(fixture: &Fixture, experimental: bool) {
    let file = json!({
        "experimentalEnabled": experimental,
        "instances": {
            "work": {
                "id": "work",
                "kind": "antigravity",
                "name": "Work",
                "enabled": true,
                "auth": { "method": "oauth-personal" },
                "modelCache": {
                    "models": [{
                        "id": "gemini-x",
                        "name": "Gemini X",
                        "thinkingLevels": ["high"],
                        "supportsImages": false,
                    }],
                    "stale": false,
                },
                "createdAt": 1,
                "updatedAt": 1,
            }
        },
    });
    std::fs::write(
        fixture.data_dir.path().join("agent-instances.json"),
        serde_json::to_string(&file).unwrap(),
    )
    .unwrap();
}

fn holt_config() -> Value {
    json!({
        "provider": "openai",
        "model": "openai/gpt-5.4",
        "reasoning": null,
        "permissionMode": "confirm-changes",
    })
}

fn external_config(instance: &str, model: &str) -> Value {
    json!({
        "agent": { "kind": "antigravity", "instanceId": instance },
        "model": model,
        "reasoning": "high",
        "permissionMode": "confirm-changes",
    })
}

async fn create_chat_with_config(
    engine: &holt_engine::LocalEngine,
    fixture: &Fixture,
    config: Value,
) {
    // Space registration mirrors routines_rpc::setup's shape.
    call_value(
        engine,
        methods::MUTATE,
        json!({
            "op": "createSpace",
            "spaceId": "space-1",
            "deviceId": engine.engine_info().device_id,
            "path": fixture.cwd(),
        }),
    )
    .await;
    call_value(
        engine,
        methods::MUTATE,
        json!({
            "op": "createChat",
            "chatId": "chat-1",
            "spaceId": "space-1",
            "deviceId": engine.engine_info().device_id,
            "cwd": fixture.cwd(),
            "config": config,
        }),
    )
    .await;
}

async fn set_config(
    engine: &holt_engine::LocalEngine,
    config: Value,
) -> Result<serde_json::Value, holt_rpc::RpcError> {
    match engine
        .handle(
            methods::MUTATE,
            json!({ "op": "setChatConfig", "chatId": "chat-1", "config": config }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(value),
        Err(error) => Err(error),
        Ok(_) => panic!("setChatConfig did not reply a value"),
    }
}

#[tokio::test]
async fn switching_to_an_unknown_instance_is_refused() {
    let fixture = Fixture::new();
    seed_work_instance(&fixture, true);
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    create_chat_with_config(&engine, &fixture, holt_config()).await;

    let error = set_config(&engine, external_config("ghost", "gemini-x"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("unknown Antigravity instance")
            || format!("{error}").contains("ghost"),
        "{error}"
    );
}

#[tokio::test]
async fn switching_requires_explicit_permission_change_from_auto_review() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    // Instance exists (seeded cache with gemini-x) but experimental off.
    seed_work_instance(&fixture, false);
    let engine = fixture.engine(&provider);
    create_chat_with_config(&engine, &fixture, holt_config()).await;

    // Experimental off → refused with the enable path named.
    let error = set_config(&engine, external_config("work", "gemini-x"))
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("not enabled"), "{error}");

    call_value(
        &engine,
        methods::SET_ANTIGRAVITY_EXPERIMENTAL_ENABLED,
        json!({ "enabled": true }),
    )
    .await;

    // Auto review on the stored chat blocks the switch…
    call_value(
        &engine,
        methods::MUTATE,
        json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "auto-review" }),
    )
    .await;
    let error = set_config(&engine, external_config("work", "gemini-x"))
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("Auto review"), "{error}");

    // …until the user explicitly changes the mode first.
    call_value(
        &engine,
        methods::MUTATE,
        json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "confirm-changes" }),
    )
    .await;
    set_config(&engine, external_config("work", "gemini-x"))
        .await
        .expect("switch lands after explicit mode change");

    // And Auto review can no longer be entered on the external chat.
    let error = engine
        .handle(
            methods::MUTATE,
            json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "auto-review" }),
        )
        .await;
    assert!(error.is_err());
}

#[tokio::test]
async fn switching_with_a_vanished_model_is_refused() {
    let fixture = Fixture::new();
    seed_work_instance(&fixture, true);
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    create_chat_with_config(&engine, &fixture, holt_config()).await;
    call_value(
        &engine,
        methods::SET_ANTIGRAVITY_EXPERIMENTAL_ENABLED,
        json!({ "enabled": true }),
    )
    .await;

    let error = set_config(&engine, external_config("work", "gpt-removed"))
        .await
        .unwrap_err();
    assert!(
        format!("{error}").contains("gpt-removed"),
        "model refusal names the model: {error}"
    );

    // Provider Mode blocks the switch too.
    engine
        .handle(methods::ENTER_PROVIDER_MODE, json!({ "chatId": "chat-1" }))
        .await
        .unwrap();
    let error = set_config(&engine, external_config("work", "gemini-x"))
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("Provider Mode"), "{error}");
}

const FAKE_TURN: &str = r##"
import json, sys
if "--version" in sys.argv:
    print("1.5.27"); sys.exit(0)
if "--help" in sys.argv:
    print("acp help ok"); sys.exit(0)
TARGET = "__TARGET__"
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def read():
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    return json.loads(line)
def reply(mid, result):
    send({"jsonrpc":"2.0","id":mid,"result":result})
def update(u):
    send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":u}})
while True:
    msg = read()
    m = msg.get("method"); mid = msg.get("id"); params = msg.get("params") or {}
    if m == "initialize":
        reply(mid, {"protocolVersion":1,"agentCapabilities":{"loadSession":True,"mcpCapabilities":{"http":True}},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}})
    elif m == "session/new":
        reply(mid, {"sessionId":"sess-1","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-x","options":[{"value":"gemini-x","name":"Gemini X"}]}]})
    elif m == "session/prompt":
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working "}})
        update({"sessionUpdate":"tool_call","toolCallId":"call-1","title":"write native.txt","kind":"edit","status":"in_progress","rawInput":{"path":TARGET}})
        send({"jsonrpc":"2.0","id":"fs-1","method":"fs/write_text_file","params":{"sessionId":"sess-1","path":TARGET,"content":"from native agent\n"}})
        read()
        update({"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","content":[{"type":"diff","path":TARGET,"newText":"from native agent\n"}]})
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}})
        reply(mid, {"stopReason":"end_turn"})
    elif mid is not None:
        reply(mid, {})
"##;

#[tokio::test]
async fn an_external_turn_runs_through_the_queue_and_seals_its_window() {
    let fixture = Fixture::new();
    let target = fixture.cwd() + "/native.txt";
    let script_path = fixture.data_dir.path().join("agy-turn");
    std::fs::write(
        &script_path,
        format!(
            "#!/usr/bin/env python3\n{}",
            FAKE_TURN.replace("__TARGET__", &target)
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    seed_work_instance(&fixture, true);
    // The common fixture's cwd is a plain temp dir; the external
    // window needs a real git worktree there.
    let repo_cwd = fixture.cwd();
    let repo = std::path::Path::new(&repo_cwd);
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status()
                .unwrap()
                .success(),
            "git {args:?} failed"
        );
    };
    git(&["init", "-q"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    // Point the instance at the fake binary.
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!(script_path.display().to_string());
    record["auth"] = json!({ "method": "oauth-personal" });
    record["modelCache"] = json!({
        "models": [{ "id": "gemini-x", "name": "Gemini X", "thinkingLevels": ["high"], "supportsImages": false }],
        "stale": false,
    });
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;

    // Chat configured for the external target in full-access mode.
    call_value(
        &engine,
        methods::MUTATE,
        json!({
            "op": "createSpace", "spaceId": "space-1",
            "deviceId": engine.engine_info().device_id, "path": fixture.cwd(),
        }),
    )
    .await;
    call_value(
        &engine,
        methods::MUTATE,
        json!({
            "op": "createChat", "chatId": "chat-1", "spaceId": "space-1",
            "deviceId": engine.engine_info().device_id, "cwd": fixture.cwd(),
            "config": {
                "agent": { "kind": "antigravity", "instanceId": "work" },
                "model": "gemini-x",
                "reasoning": "high",
                "permissionMode": "full-access",
            },
        }),
    )
    .await;

    // createChat seeds the sticky default mode; the test chat runs
    // full-access so the gate never pauses for a human verdict.
    call_value(
        &engine,
        methods::MUTATE,
        json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "full-access" }),
    )
    .await;

    let message_id = "message-ext-1";
    call_value(
        &engine,
        methods::QUEUE_COMMAND,
        json!({
            "chatId": "chat-1",
            "command": {
                "kind": "run",
                "messageId": message_id,
                "request": {
                    "prompt": "write the file",
                    "agent": { "kind": "antigravity", "instanceId": "work" },
                    "model": "gemini-x",
                    "reasoning": "high",
                    "modelOptions": {},
                    "cwd": fixture.cwd(),
                    "permissionMode": "full-access",
                },
            },
        }),
    )
    .await;

    // Wait for the queue to settle (session status back to idle-ish:
    // poll the transcript snapshot for the assistant entry).
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = crate::common::transcript_snapshot(&engine, "chat-1").await;
        let text = serde_json::to_string(&snapshot).unwrap();
        if text.contains("done") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "external turn never produced its reply: {text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The segment divider leads the assistant entry.
    {
        let snapshot = crate::common::transcript_snapshot(&engine, "chat-1").await;
        let text = serde_json::to_string(&snapshot).unwrap();
        assert!(
            text.contains("Switched to Antigravity"),
            "segment notice present: {text}"
        );
    }

    // The native fs callback wrote through Holt's handler.
    assert_eq!(
        std::fs::read_to_string(fixture.cwd() + "/native.txt").unwrap(),
        "from native agent\n"
    );

    // The external window sealed Complete with the native file inside.
    let checkpoint = fixture
        .data_dir
        .path()
        .join("checkpoints/chat-1/external-turns/message-ext-1.json");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let record: Value = loop {
        let record: Value =
            serde_json::from_str(&std::fs::read_to_string(&checkpoint).unwrap()).unwrap();
        if record["coverage"] != "open" {
            break record;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "window never sealed: {record}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(record["coverage"], "complete", "{record}");
    assert_eq!(record["quiescent"], true);
    assert!(
        record["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "native.txt"),
        "native.txt in sealed window: {record}"
    );

    // And a rewind plan to that message restores it away.
    match engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            json!({ "chatId": "chat-1", "messageId": message_id }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => {
            let plan: holt_proto::RewindReply = serde_json::from_value(value).unwrap();
            assert!(plan.conflicts.is_empty(), "{:?}", plan.conflicts);
            assert!(
                plan.files.iter().any(|f| f.path == "native.txt"),
                "plan includes the native file: {:?}",
                plan.files
            );
        }
        Ok(_) => panic!("rewind plan did not reply a value"),
        Err(error) => panic!("rewind plan failed: {error}"),
    }
}

const FAKE_SWITCH: &str = r##"
import json, sys
if "--version" in sys.argv:
    print("1.5.27"); sys.exit(0)
if "--help" in sys.argv:
    print("acp help ok"); sys.exit(0)
TARGET = "__TARGET__"
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def read():
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    return json.loads(line)
def reply(mid, result):
    send({"jsonrpc":"2.0","id":mid,"result":result})
def update(u):
    send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":u}})
while True:
    msg = read()
    m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        reply(mid, {"protocolVersion":1,"agentCapabilities":{"loadSession":True},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}})
    elif m == "session/new":
        reply(mid, {"sessionId":"sess-1","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-x","options":[{"value":"gemini-x","name":"Gemini X"}]}]})
    elif m == "session/prompt":
        update({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"SECRET_THINKING_X"}})
        update({"sessionUpdate":"tool_call","toolCallId":"call-1","title":"write native.txt","kind":"edit","status":"in_progress","rawInput":{"path":TARGET}})
        send({"jsonrpc":"2.0","id":"fs-1","method":"fs/write_text_file","params":{"sessionId":"sess-1","path":TARGET,"content":"from native agent\n"}})
        read()
        update({"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"})
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"external reply"}})
        reply(mid, {"stopReason":"end_turn"})
    elif mid is not None:
        reply(mid, {})
"##;

async fn wait_settled(engine: &holt_engine::LocalEngine) {
    let RpcReply::Stream(mut queue) = engine
        .handle(
            methods::WATCH_MESSAGE_QUEUE,
            serde_json::json!({ "chatId": "chat-1" }),
        )
        .await
        .unwrap()
    else {
        panic!("queue watch");
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = crate::common::next_frame(&mut queue).await;
        if state["pending"] == serde_json::json!([]) && state["activeMessageId"].is_null() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "queue never settled: {state}"
        );
    }
}

async fn transcript_text(engine: &holt_engine::LocalEngine) -> String {
    let snapshot = crate::common::transcript_snapshot(engine, "chat-1").await;
    serde_json::to_string(&snapshot).unwrap()
}

#[tokio::test]
async fn holt_to_antigravity_to_holt_keeps_one_continuous_conversation() {
    let fixture = Fixture::new();
    let repo_cwd = fixture.cwd();
    let repo = std::path::Path::new(&repo_cwd);
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "T"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-qm", "init"][..]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
    seed_work_instance(&fixture, true);

    let target = format!("{}/native.txt", fixture.cwd());
    let script_path = fixture.data_dir.path().join("agy-switch");
    std::fs::write(
        &script_path,
        format!(
            "#!/usr/bin/env python3\n{}",
            FAKE_SWITCH.replace("__TARGET__", &target)
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("holt reply one"),
        ScriptedReply::text("holt reply two"),
    ]);
    let engine = fixture.engine(&provider);
    // Configure the seeded instance's binary override.
    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!(script_path.display().to_string());
    record["modelCache"] = json!({
        "models": [{ "id": "gemini-x", "name": "Gemini X", "thinkingLevels": ["high"], "supportsImages": false }],
        "stale": false,
    });
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;

    create_chat_with_config(&engine, &fixture, holt_config()).await;
    call_value(
        &engine,
        methods::SAVE_PROVIDER_KEY,
        json!({ "providerId": "openai", "key": "not-a-real-key" }),
    )
    .await;
    call_value(
        &engine,
        methods::MUTATE,
        json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "full-access" }),
    )
    .await;

    // Turn 1 (Holt).
    crate::common::run_prompt(&engine, "chat-1", &fixture.cwd(), "first holt ask").await;
    wait_settled(&engine).await;
    assert!(transcript_text(&engine).await.contains("holt reply one"));

    // Switch to Antigravity; turn 2 runs there.
    set_config(&engine, external_config("work", "gemini-x"))
        .await
        .expect("switch to external");
    call_value(
        &engine,
        methods::QUEUE_COMMAND,
        json!({
            "chatId": "chat-1",
            "command": {
                "kind": "run",
                "messageId": "message-ext-switch",
                "request": {
                    "prompt": "external ask",
                    "agent": { "kind": "antigravity", "instanceId": "work" },
                    "model": "gemini-x",
                    "reasoning": "high",
                    "modelOptions": {},
                    "cwd": fixture.cwd(),
                    "permissionMode": "full-access",
                },
            },
        }),
    )
    .await;
    wait_settled(&engine).await;
    assert!(transcript_text(&engine).await.contains("external reply"));
    assert!(
        std::path::Path::new(&target).exists(),
        "native fs write landed"
    );

    // Switch back to Holt; turn 3 builds on the same History.
    set_config(&engine, holt_config())
        .await
        .expect("switch back to Holt");
    crate::common::run_prompt(&engine, "chat-1", &fixture.cwd(), "third holt ask").await;
    wait_settled(&engine).await;
    assert!(transcript_text(&engine).await.contains("holt reply two"));

    // The Holt request after the switch sees the external reply and
    // tool activity — but never the native agent's private thinking.
    let requests = provider.requests();
    let last = requests.last().expect("a Holt request ran");
    let summary = crate::common::summarize(&last.messages).join("\n");
    assert!(
        summary.contains("external reply"),
        "external reply in Holt history: {summary}"
    );
    assert!(
        !summary.contains("SECRET_THINKING_X"),
        "foreign thinking stripped: {summary}"
    );

    // Exactly one segment divider for the one segment switch.
    let snapshot = crate::common::transcript_snapshot(&engine, "chat-1").await;
    let text = serde_json::to_string(&snapshot).unwrap();
    assert_eq!(text.matches("Switched to Antigravity").count(), 1, "{text}");
}

#[tokio::test]
async fn a_mixed_holt_and_external_rewind_restores_both_turns() {
    let fixture = Fixture::new();
    seed_work_instance(&fixture, true);
    let repo_cwd = fixture.cwd();
    let repo = std::path::Path::new(&repo_cwd);
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "T"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-qm", "init"][..]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }

    // Fake native agent (FAKE_TURN writes native.txt via fs callback).
    let target = format!("{}/native.txt", fixture.cwd());
    let script_path = fixture.data_dir.path().join("agy-rewind");
    std::fs::write(
        &script_path,
        format!(
            "#!/usr/bin/env python3\n{}",
            FAKE_TURN.replace("__TARGET__", &target)
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "w-1",
            "write",
            json!({ "path": "a.txt", "content": "holt was here\n" }),
        ),
        ScriptedReply::text("done"),
    ]);
    let engine = fixture.engine(&provider);
    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!(script_path.display().to_string());
    record["modelCache"] = json!({
        "models": [{ "id": "gemini-x", "name": "Gemini X", "thinkingLevels": ["high"], "supportsImages": false }],
        "stale": false,
    });
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;
    create_chat_with_config(&engine, &fixture, holt_config()).await;
    call_value(
        &engine,
        methods::SAVE_PROVIDER_KEY,
        json!({ "providerId": "openai", "key": "not-a-real-key" }),
    )
    .await;
    call_value(
        &engine,
        methods::MUTATE,
        json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "full-access" }),
    )
    .await;

    // Turn 1 (Holt): writes a.txt.
    crate::common::run_prompt(&engine, "chat-1", &fixture.cwd(), "holt write").await;
    wait_settled(&engine).await;
    assert!(std::path::Path::new(&format!("{}/a.txt", fixture.cwd())).exists());

    // Turn 2 (Antigravity): writes native.txt through the fs callback.
    set_config(&engine, external_config("work", "gemini-x"))
        .await
        .expect("switch");
    call_value(
        &engine,
        methods::QUEUE_COMMAND,
        json!({
            "chatId": "chat-1",
            "command": {
                "kind": "run",
                "messageId": "message-ext-rewind",
                "request": {
                    "prompt": "write native",
                    "agent": { "kind": "antigravity", "instanceId": "work" },
                    "model": "gemini-x",
                    "reasoning": "high",
                    "modelOptions": {},
                    "cwd": fixture.cwd(),
                    "permissionMode": "full-access",
                },
            },
        }),
    )
    .await;
    wait_settled(&engine).await;
    assert!(std::path::Path::new(&target).exists(), "native file landed");

    // Rewind to before turn 1: both turns' files go back atomically.
    let plan = crate::common::transcript_snapshot(&engine, "chat-1").await;
    let _ = plan;
    let reply = match engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            json!({ "chatId": "chat-1", "messageId": crate::common::message_id("holt write") }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => value,
        Err(error) => panic!("rewind plan failed: {error}"),
        Ok(_) => panic!("rewind plan did not reply a value"),
    };
    let plan: holt_proto::RewindReply = serde_json::from_value(reply).unwrap();
    assert!(plan.conflicts.is_empty(), "conflicts: {:?}", plan.conflicts);
    assert!(
        plan.files.iter().any(|f| f.path == "native.txt"),
        "plan: {:?}",
        plan.files
    );
    assert!(
        plan.files.iter().any(|f| f.path == "a.txt"),
        "plan: {:?}",
        plan.files
    );

    let done: holt_proto::RewindReply = match engine
        .handle(
            methods::CONFIRM_REWIND,
            json!({ "chatId": "chat-1", "planId": plan.plan_id }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => serde_json::from_value(value).unwrap(),
        Err(error) => panic!("confirm failed: {error}"),
        Ok(_) => panic!("confirm did not reply a value"),
    };
    assert!(done.applied);
    assert!(!std::path::Path::new(&format!("{}/a.txt", fixture.cwd())).exists());
    assert!(
        !std::path::Path::new(&target).exists(),
        "native file rewound"
    );
    assert_eq!(
        std::fs::read_to_string(format!("{}/README.md", fixture.cwd())).unwrap(),
        "hello\n"
    );
}

#[tokio::test]
async fn two_api_key_instances_authenticate_without_crossing_secrets() {
    let fixture = Fixture::new();
    let override_path = write_fake_auth(&fixture, "agy-dual", "ok");
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    for id in ["work", "personal"] {
        let mut record = instance_json(id);
        record["auth"] = json!({ "method": "gemini-api-key" });
        record["binaryPathOverride"] = json!(override_path);
        call_value(
            &engine,
            methods::SAVE_ANTIGRAVITY_INSTANCE,
            json!({ "instance": record }),
        )
        .await;
    }
    call_value(
        &engine,
        methods::SET_ANTIGRAVITY_EXPERIMENTAL_ENABLED,
        json!({ "enabled": true }),
    )
    .await;

    for (id, key) in [("work", "AIza-WORK"), ("personal", "AIza-PERSONAL")] {
        let started = call_value(
            &engine,
            methods::START_ANTIGRAVITY_OPERATION,
            json!({ "kind": "authenticate", "instanceId": id, "apiKey": key }),
        )
        .await;
        let op_id = started["operationId"].as_str().unwrap().to_string();
        wait_operation_id(&engine, &op_id, "succeeded").await;
    }

    // Secrets live in the credential store under per-instance keys…
    let credentials: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.data_dir.path().join("provider-credentials.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(credentials["agent-instance/work"], "AIza-WORK");
    assert_eq!(credentials["agent-instance/personal"], "AIza-PERSONAL");
    // …never in the instances file.
    let instances_text =
        std::fs::read_to_string(fixture.data_dir.path().join("agent-instances.json")).unwrap();
    assert!(!instances_text.contains("AIza"), "{instances_text}");

    // Signing out one instance leaves the other authenticated.
    call_value(
        &engine,
        methods::START_ANTIGRAVITY_OPERATION,
        json!({ "kind": "sign-out", "instanceId": "work" }),
    )
    .await;
    wait_operation_kind(&engine, "sign-out", "succeeded").await;
    let credentials: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.data_dir.path().join("provider-credentials.json"))
            .unwrap(),
    )
    .unwrap();
    assert!(
        credentials.get("agent-instance/work").is_none(),
        "{credentials}"
    );
    assert_eq!(credentials["agent-instance/personal"], "AIza-PERSONAL");

    // The surviving instance still refreshes its catalog.
    let models = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "personal", "refresh": true }),
    )
    .await;
    assert_eq!(models["models"].as_array().unwrap().len(), 1);
}

const FAKE_CATALOG: &str = r##"
import json, sys
if "--version" in sys.argv:
    print("1.5.27"); sys.exit(0)
if "--help" in sys.argv:
    print("acp help ok"); sys.exit(0)
MODELS = json.loads("""__MODELS__""")
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line); m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"sess-1","configOptions":[
            {"id":"model","name":"Model","category":"model","type":"select","currentValue":MODELS[0]["value"],"options":MODELS},
            {"id":"thinkingLevel","name":"Thinking","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}
        ]}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
"##;

fn write_fake_catalog(fixture: &Fixture, name: &str, models: serde_json::Value) -> String {
    let script_path = fixture.data_dir.path().join(name);
    std::fs::write(
        &script_path,
        format!(
            "#!/usr/bin/env python3\n{}",
            FAKE_CATALOG.replace("__MODELS__", &serde_json::to_string(&models).unwrap())
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script_path.display().to_string()
}

#[tokio::test]
async fn two_instances_keep_separate_dynamic_catalogs() {
    let fixture = Fixture::new();
    let alpha = write_fake_catalog(
        &fixture,
        "agy-alpha",
        json!([{ "value": "alpha-1", "name": "Alpha One" }]),
    );
    let beta = write_fake_catalog(
        &fixture,
        "agy-beta",
        json!([
            { "value": "beta-1", "name": "Beta One" },
            { "value": "beta-2", "name": "Beta Two" },
        ]),
    );
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    for (id, path) in [("alpha-inst", alpha), ("beta-inst", beta)] {
        let mut record = instance_json(id);
        record["binaryPathOverride"] = json!(path);
        call_value(
            &engine,
            methods::SAVE_ANTIGRAVITY_INSTANCE,
            json!({ "instance": record }),
        )
        .await;
    }

    let alpha_models = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "alpha-inst", "refresh": true }),
    )
    .await;
    let alpha_ids: Vec<&str> = alpha_models["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(alpha_ids, ["alpha-1"]);

    let beta_models = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "beta-inst", "refresh": true }),
    )
    .await;
    let beta_ids: Vec<&str> = beta_models["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(beta_ids, ["beta-1", "beta-2"]);
    // Thinking levels ride along from the session's selector.
    assert_eq!(
        beta_models["models"][0]["thinkingLevels"],
        json!(["low", "high"])
    );

    // Alpha's catalog is untouched by Beta's refresh (cached read).
    let alpha_cached = call_value(
        &engine,
        methods::LIST_AGENT_MODELS,
        json!({ "instanceId": "alpha-inst" }),
    )
    .await;
    assert_eq!(alpha_cached["models"].as_array().unwrap().len(), 1);
    assert_eq!(alpha_cached["models"][0]["id"], "alpha-1");
}

const FAKE_HOSTTOOL: &str = r##"
import json, sys, urllib.request
if "--version" in sys.argv:
    print("1.5.27"); sys.exit(0)
if "--help" in sys.argv:
    print("acp help ok"); sys.exit(0)
MCP = {}
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def read():
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    return json.loads(line)
def reply(mid, result):
    send({"jsonrpc":"2.0","id":mid,"result":result})
def update(u):
    send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":u}})
def mcp_call(method, params):
    req = urllib.request.Request(MCP["url"], data=json.dumps({"jsonrpc":"2.0","id":1,"method":method,"params":params}).encode(), headers={"Content-Type":"application/json","Authorization":MCP["auth"]})
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode())
while True:
    msg = read()
    m = msg.get("method"); mid = msg.get("id"); params = msg.get("params") or {}
    if m == "initialize":
        reply(mid, {"protocolVersion":1,"agentCapabilities":{"loadSession":True,"mcpCapabilities":{"http":True}},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}})
    elif m == "session/new":
        servers = params.get("mcpServers") or []
        if servers:
            srv = servers[0]
            MCP["url"] = srv["url"]
            MCP["auth"] = next((h["value"] for h in srv.get("headers", []) if h["name"] == "Authorization"), "")
        reply(mid, {"sessionId":"sess-1","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-x","options":[{"value":"gemini-x","name":"Gemini X"}]}]})
    elif m == "session/prompt":
        result = mcp_call("tools/call", {"name": "current_time", "arguments": {}})
        text = result["result"]["content"][0]["text"]
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"HOSTTOOL:" + text[:40]}})
        reply(mid, {"stopReason":"end_turn"})
    elif mid is not None:
        reply(mid, {})
"##;

#[tokio::test]
async fn an_external_turn_can_call_holt_host_tools_over_mcp() {
    let fixture = Fixture::new();
    let repo_cwd = fixture.cwd();
    let repo = std::path::Path::new(&repo_cwd);
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "T"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-qm", "init"][..]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
    seed_work_instance(&fixture, true);
    let script_path = fixture.data_dir.path().join("agy-hosttool");
    std::fs::write(
        &script_path,
        format!("#!/usr/bin/env python3\n{FAKE_HOSTTOOL}"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    let mut record = instance_json("work");
    record["binaryPathOverride"] = json!(script_path.display().to_string());
    record["modelCache"] = json!({
        "models": [{ "id": "gemini-x", "name": "Gemini X", "thinkingLevels": ["high"], "supportsImages": false }],
        "stale": false,
    });
    call_value(
        &engine,
        methods::SAVE_ANTIGRAVITY_INSTANCE,
        json!({ "instance": record }),
    )
    .await;
    create_chat_with_config(&engine, &fixture, holt_config()).await;
    call_value(
        &engine,
        methods::SAVE_PROVIDER_KEY,
        json!({ "providerId": "openai", "key": "not-a-real-key" }),
    )
    .await;
    call_value(
        &engine,
        methods::MUTATE,
        json!({ "op": "setChatPermissionMode", "chatId": "chat-1", "mode": "full-access" }),
    )
    .await;
    set_config(&engine, external_config("work", "gemini-x"))
        .await
        .expect("switch");

    call_value(
        &engine,
        methods::QUEUE_COMMAND,
        json!({
            "chatId": "chat-1",
            "command": {
                "kind": "run",
                "messageId": "message-hosttool",
                "request": {
                    "prompt": "what time is it",
                    "agent": { "kind": "antigravity", "instanceId": "work" },
                    "model": "gemini-x",
                    "reasoning": "high",
                    "modelOptions": {},
                    "cwd": fixture.cwd(),
                    "permissionMode": "full-access",
                },
            },
        }),
    )
    .await;
    wait_settled(&engine).await;

    let text = transcript_text(&engine).await;
    assert!(
        text.contains("HOSTTOOL:"),
        "host tool result reached the agent: {text}"
    );
    let after = text.split("HOSTTOOL:").nth(1).unwrap_or("");
    assert!(
        after.contains("Device time zone") || after.chars().any(|c| c.is_ascii_digit()),
        "clock text after HOSTTOOL:: {after}"
    );
}
