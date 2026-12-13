//! The MCP Settings quartet at the RPC seam (ADR-mcp-servers-join-as-engine-clients-behind-the-gate, ticket 07):
//! `GetMcpSettings` returns every definition plus any file-level
//! validation error, `SaveMcpServer` strictly validates and upserts (the
//! `[A-Za-z0-9_-]` name rule, atomic 0600 write, next-Turn effect),
//! `RemoveMcpServer` deletes, and `TestMcpServer` probes both transports
//! on demand — no standing watch.

use crate::common;

use common::{ScriptedProvider, ScriptedReply};
use holt_rpc::{RpcClient, RpcErrorCode, RpcReply, RpcService, memory_client, methods};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};
use uuid::Uuid;

fn client(fixture: &common::Fixture) -> RpcClient {
    memory_client(Arc::new(fixture.engine(&ScriptedProvider::new(vec![]))))
}

fn seed_github(fixture: &common::Fixture) -> Uuid {
    let identity = Uuid::new_v4();
    fs::write(
        fixture.data_dir.path().join("mcp-presets.json"),
        json!({
            "schemaVersion": 1,
            "installations": {"github": {
                "installationId": identity, "method": "token", "enabled": true,
                "disabledTools": ["hidden"], "accountLabel": "alice",
                "credential": {"type": "token", "token": "PRIVATE_MARKER"}
            }}
        })
        .to_string(),
    )
    .unwrap();
    identity
}

async fn settings(client: &RpcClient) -> Value {
    let view = client
        .call(methods::GET_MCP_SETTINGS, json!({}))
        .await
        .unwrap();
    assert!(!view.to_string().contains("PRIVATE_MARKER"));
    view
}

async fn change(client: &RpcClient, method: &str, params: Value) -> Value {
    let view = client.call(method, params).await.unwrap();
    assert_eq!(view, settings(client).await);
    view
}

#[tokio::test]
async fn connect_distinguishes_bad_frames_from_finite_business_failures() {
    let fixture = common::Fixture::new();
    let client = client(&fixture);
    for request in [
        json!({"presetId":"github","method":"token","secret":"PRIVATE_MARKER"}),
        json!({"presetId":"deepwiki","method":"direct","expectedInstallationId":null,"url":"PRIVATE_MARKER"}),
        json!({"presetId":"github","method":"token","expectedInstallationId":"PRIVATE_MARKER"}),
        json!(["github", "token", null, "PRIVATE_MARKER"]),
    ] {
        let mut stream = client
            .subscribe(methods::CONNECT_MCP_PRESET, request)
            .await
            .unwrap();
        let error = stream.recv_result().await.unwrap_err();
        assert!(!error.to_string().contains("PRIVATE_MARKER"));
    }
    change(
        &client,
        methods::SAVE_MCP_SERVER,
        json!({"name":"deepwiki","server":{"command":"unused"}}),
    )
    .await;
    for (request, code) in [
        (
            json!({"presetId":"deepwiki","method":"direct","expectedInstallationId":null}),
            "nameConflict",
        ),
        (
            json!({"presetId":"github","method":"token","expectedInstallationId":null}),
            "invalidParams",
        ),
        (
            json!({"presetId":"github","method":"apiKey","expectedInstallationId":null,"secret":"PRIVATE_MARKER"}),
            "invalidParams",
        ),
        (
            json!({"presetId":"figma","method":"desktop","expectedInstallationId":null,"secret":"PRIVATE_MARKER"}),
            "invalidParams",
        ),
        (
            json!({"presetId":"figma","method":"desktop","expectedInstallationId":Uuid::new_v4()}),
            "staleInstallation",
        ),
    ] {
        let mut stream = client
            .subscribe(methods::CONNECT_MCP_PRESET, request)
            .await
            .unwrap();
        assert_eq!(
            stream.recv_result().await.unwrap(),
            Some(json!({"stage":"checking"}))
        );
        assert_eq!(
            stream.recv_result().await.unwrap(),
            Some(json!({"stage":"failed","code":code}))
        );
        assert_eq!(stream.recv_result().await.unwrap(), None);
    }
    for invalid in [
        json!({"name":"deepwiki","presetId":"github","expectedInstallationId":Uuid::new_v4()}),
        json!({"presetId":"deepwiki","expectedInstallationId":null}),
        json!({"name":"deepwiki","url":"PRIVATE_MARKER"}),
    ] {
        client
            .call(methods::TEST_MCP_SERVER, invalid)
            .await
            .unwrap_err();
    }
    assert!(!fixture.data_dir.path().join("mcp-presets.json").exists());
}

#[tokio::test]
async fn settings_read_is_offline_and_reports_both_sources_without_credentials() {
    let fixture = common::Fixture::new();
    let dir = fixture.data_dir.path();
    let marker = dir.join("child-started");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::write(dir.join("mcp.json"), json!({"mcpServers":{
        "child":{"command":env!("CARGO_BIN_EXE_mcp_stdio_fixture"),"env":{"FIXTURE_MARKER":marker}},
        "remote":{"url":format!("http://{}/mcp", listener.local_addr().unwrap())}
    }}).to_string()).unwrap();
    fs::write(dir.join("mcp-presets.json"), json!({
        "schemaVersion":1, "installations":{
            "context7":{"installationId":Uuid::new_v4(),"method":"oauth","enabled":true,"disabledTools":[],
                "credential":{"type":"oauth","accessToken":"PRIVATE_MARKER","expiresAt":1,
                    "issuer":"https://clerk.context7.com","clientId":"client","scopes":[]}},
            "playwright":{"installationId":Uuid::new_v4(),"method":"local","enabled":true,"disabledTools":[]}
        }
    }).to_string()).unwrap();
    let engine = Arc::new(fixture.engine(&ScriptedProvider::new(vec![])));
    common::setup_chat(&engine, "offline").await;
    let RpcReply::Stream(mut usage) = engine
        .handle(methods::WATCH_CHAT_USAGE, json!({"chatId":"offline"}))
        .await
        .unwrap()
    else {
        panic!("expected usage watch")
    };
    let frame = common::next_frame(&mut usage).await;
    assert!(!frame.to_string().contains("PRIVATE_MARKER"));
    let client = memory_client(engine);
    let view = settings(&client).await;
    assert!(view["validationError"].is_null() && view["presetError"].is_null());
    assert_eq!(view["servers"].as_array().unwrap().len(), 2);
    let rows = view["presets"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "github",
            "playwright",
            "grep",
            "chrome-devtools",
            "postman",
            "context7",
            "deepwiki",
            "openai-docs",
            "microsoft-learn",
            "aws-knowledge",
            "hugging-face",
            "firecrawl",
            "supabase",
            "neon",
            "sentry",
            "cloudflare",
            "figma",
            "linear",
            "notion",
        ]
    );
    assert_eq!(rows.len(), 19);
    let mut category_counts = [0usize; 5];
    for row in rows {
        match row["category"].as_str().unwrap() {
            "development" => category_counts[0] += 1,
            "docs" => category_counts[1] += 1,
            "database" => category_counts[2] += 1,
            "deployment" => category_counts[3] += 1,
            "collaboration" => category_counts[4] += 1,
            other => panic!("unexpected category {other}"),
        }
    }
    assert_eq!(category_counts, [5, 7, 2, 2, 3]);
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(row("github")["status"], "available");
    assert_eq!(row("context7")["status"], "needsAuth");
    assert_eq!(row("context7")["authError"], "authExpired");
    assert_eq!(row("playwright")["status"], "installed");
    assert_eq!(
        row("playwright")["installation"]["repairHint"],
        "installBrowser"
    );
    for private in [
        "issuer",
        "credential",
        "clientId",
        "--isolated",
        "accessToken",
        "refreshToken",
        "scopes",
    ] {
        assert!(!view["presets"].to_string().contains(private));
    }
    assert!(!marker.exists());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn preset_patches_are_partial_strict_and_bound_to_the_installation() {
    let fixture = common::Fixture::new();
    let identity = seed_github(&fixture);
    let dir = fixture.data_dir.path();
    let manual = dir.join("mcp.json");
    let path = dir.join("mcp-presets.json");
    let original = r#"{ "mcpServers":{"other":{"url":"https://api.githubcopilot.com/mcp/"}} }"#;
    fs::write(&manual, original).unwrap();
    let client = client(&fixture);
    let target = json!({"presetId":"github","expectedInstallationId":identity});
    let mut patch = target.clone();
    patch["enabled"] = json!(false);
    let view = change(&client, methods::UPDATE_MCP_PRESET, patch).await;
    assert_eq!(
        view["presets"][0]["installation"],
        json!({
            "installationId":identity,"enabled":false,"disabledTools":["hidden"],"readOnly":null,"method":"token","accountLabel":"alice"
        })
    );
    assert_eq!(view["presets"][0]["status"], "installed");
    let mut patch = target.clone();
    patch["disabledTools"] = json!(["one", "one", "two"]);
    let view = change(&client, methods::UPDATE_MCP_PRESET, patch).await;
    let installation = &view["presets"][0]["installation"];
    assert_eq!(installation["enabled"], false);
    assert_eq!(installation["disabledTools"], json!(["one", "two"]));
    let bytes = fs::read(&path).unwrap();
    let mut persisted: Value = serde_json::from_slice(&bytes).unwrap();
    let record = &mut persisted["installations"]["github"];
    assert_eq!(
        record
            .as_object_mut()
            .unwrap()
            .remove("credential")
            .unwrap()["token"],
        "PRIVATE_MARKER"
    );
    let mut expected_installation = installation.clone();
    assert_eq!(
        expected_installation
            .as_object_mut()
            .unwrap()
            .remove("readOnly"),
        Some(Value::Null)
    );
    assert_eq!(record, &expected_installation);

    for invalid in [
        json!({}),
        json!({"enabled":null,"disabledTools":[]}),
        json!({"enabled":"yes"}),
        json!({"disabledTools":["bad name"]}),
        json!({"disabledTools":["x".repeat(65)]}),
        json!({"disabledTools":null,"enabled":true}),
        json!({"readOnly":null}),
        json!({"readOnly":false}),
        json!({"enabled":true,"method":"device"}),
        json!({"enabled":true,"secret":"PRIVATE_MARKER"}),
        json!({"enabled":true,"name":"other"}),
        json!({"enabled":true,"expectedInstallationId":null}),
        json!({"enabled":true,"presetId":"unknown"}),
    ] {
        let mut params = target.clone();
        params
            .as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        let error = client
            .call(methods::UPDATE_MCP_PRESET, params)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("PRIVATE_MARKER"));
    }
    for invalid in [
        json!({"name":"other","presetId":"github","expectedInstallationId":identity}),
        json!({"name":"other","expectedInstallationId":identity}),
        json!({"presetId":"github"}),
        json!({"presetId":"github","expectedInstallationId":null}),
        json!({"name":"other","extra":false}),
        json!({}),
    ] {
        client
            .call(methods::REMOVE_MCP_SERVER, invalid)
            .await
            .unwrap_err();
    }
    for method in [methods::UPDATE_MCP_PRESET, methods::REMOVE_MCP_SERVER] {
        let mut stale = json!({"presetId":"github","expectedInstallationId":Uuid::new_v4()});
        if method == methods::UPDATE_MCP_PRESET {
            stale["enabled"] = json!(true);
        }
        assert_eq!(
            client.call(method, stale).await.unwrap_err().code(),
            Some(RpcErrorCode::StaleInstallation)
        );
    }
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read_to_string(manual).unwrap(), original);
    assert_eq!(settings(&client).await, view);
}

#[tokio::test]
async fn conflicts_follow_live_edits_and_removing_one_source_keeps_the_other() {
    let fixture = common::Fixture::new();
    let identity = seed_github(&fixture);
    let path = fixture.data_dir.path().join("mcp-presets.json");
    let original = fs::read(&path).unwrap();
    let manual = fixture.data_dir.path().join("mcp.json");
    let client = client(&fixture);
    let save = json!({"name":"github","server":{"command":"untrusted"}});
    assert_eq!(
        client
            .call(methods::SAVE_MCP_SERVER, save.clone())
            .await
            .unwrap_err()
            .code(),
        Some(RpcErrorCode::McpNameConflict)
    );
    assert!(!manual.exists());
    let conflict =
        r#"{"mcpServers":{"github":{"command":"manual"},"deepwiki":{"command":"other"}}}"#;
    fs::write(&manual, conflict).unwrap();
    let view = settings(&client).await;
    assert_eq!(view["servers"].as_array().unwrap().len(), 2);
    fn preset<'a>(view: &'a Value, id: &str) -> &'a Value {
        view["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()
    }
    assert_eq!(preset(&view, "github")["status"], "nameConflict");
    assert_eq!(preset(&view, "github")["installation"]["enabled"], true);
    assert_eq!(preset(&view, "deepwiki")["status"], "nameConflict");
    assert!(preset(&view, "deepwiki")["installation"].is_null());
    client
        .call(methods::SAVE_MCP_SERVER, save.clone())
        .await
        .unwrap_err();
    assert_eq!(fs::read_to_string(&manual).unwrap(), conflict);
    fs::write(&manual, "{broken").unwrap();
    let broken = settings(&client).await;
    assert!(broken["validationError"].is_string());
    assert_eq!(broken["servers"], view["servers"]);
    assert_eq!(broken["presets"], view["presets"]);
    client
        .call(methods::REMOVE_MCP_SERVER, json!({"name":"github"}))
        .await
        .unwrap_err();
    assert_eq!(fs::read_to_string(&manual).unwrap(), "{broken");
    fs::write(&manual, conflict).unwrap();
    let removed = change(
        &client,
        methods::REMOVE_MCP_SERVER,
        json!({"name":"github"}),
    )
    .await;
    assert!(removed["validationError"].is_null());
    assert_eq!(removed["presets"][0]["status"], "installed");
    assert_eq!(removed["presets"][0]["installation"]["enabled"], true);
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::write(&manual, conflict).unwrap();
    let removed = change(
        &client,
        methods::REMOVE_MCP_SERVER,
        json!({"presetId":"github","expectedInstallationId":identity}),
    )
    .await;
    assert_eq!(removed["servers"], view["servers"]);
    assert_eq!(removed["presets"][0]["status"], "nameConflict");
    assert!(removed["presets"][0]["installation"].is_null());
    assert_eq!(fs::read_to_string(&manual).unwrap(), conflict);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["installations"],
        json!({})
    );
    fs::write(&manual, r#"{"mcpServers":{}}"#).unwrap();
    assert_eq!(settings(&client).await["presets"][0]["status"], "available");
    change(&client, methods::SAVE_MCP_SERVER, save).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_manual_saves_keep_external_edits_and_leave_a_broken_preset_file_alone() {
    let fixture = common::Fixture::new();
    let path = fixture.data_dir.path().join("mcp-presets.json");
    fs::write(&path, "broken_PRIVATE_MARKER").unwrap();
    let client = client(&fixture);
    let manual = fixture.data_dir.path().join("mcp.json");
    fs::write(&manual, r#"{"mcpServers":{"hand":{"command":"hand"}}}"#).unwrap();
    let saves = (0..12).map(|index| {
        client.call(
            methods::SAVE_MCP_SERVER,
            json!({
                "name":format!("server-{index}"), "server":{"command":"unused"}
            }),
        )
    });
    for result in futures::future::join_all(saves).await {
        let view = result.unwrap();
        assert_eq!(view["presetError"], "storeInvalid");
        assert!(!view.to_string().contains("PRIVATE_MARKER"));
    }
    let view = settings(&client).await;
    assert_eq!(view["servers"].as_array().unwrap().len(), 13);
    let disk: Value = serde_json::from_slice(&fs::read(manual).unwrap()).unwrap();
    assert_eq!(disk["mcpServers"].as_object().unwrap().len(), 13);
    assert_eq!(disk["mcpServers"]["hand"]["command"], "hand");
    let error = client
        .call(
            methods::UPDATE_MCP_PRESET,
            json!({
                "presetId":"github","expectedInstallationId":Uuid::new_v4(),"enabled":false
            }),
        )
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("PRIVATE_MARKER"));
    assert_eq!(fs::read_to_string(path).unwrap(), "broken_PRIVATE_MARKER");
}

async fn call(
    engine: &holt_engine::LocalEngine,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    match engine.handle(method, params).await.unwrap() {
        RpcReply::Value(value) => value,
        RpcReply::Stream(_) => panic!("{method} replied with a stream"),
    }
}

async fn call_err(
    engine: &holt_engine::LocalEngine,
    method: &str,
    params: serde_json::Value,
) -> String {
    match engine.handle(method, params).await {
        Err(error) => error.to_string(),
        Ok(_) => panic!("{method} unexpectedly succeeded"),
    }
}

#[tokio::test]
async fn get_upsert_remove_round_trip() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("done")]);
    let engine = fixture.engine(&provider);

    // Empty state: no servers, no validation error.
    let state = call(&engine, methods::GET_MCP_SETTINGS, serde_json::json!({})).await;
    assert_eq!(state["servers"], serde_json::json!([]));
    assert!(state["validationError"].is_null());

    // Upsert a stdio definition.
    let state = call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "fixture",
            "server": {
                "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture"),
                "enabledTools": ["echo"],
            }
        }),
    )
    .await;
    assert_eq!(state["servers"].as_array().unwrap().len(), 1);
    assert_eq!(state["servers"][0]["name"], "fixture");
    assert_eq!(
        state["servers"][0]["command"],
        env!("CARGO_BIN_EXE_mcp_stdio_fixture")
    );

    // The write persisted under the credentials pattern.
    let path = fixture.data_dir.path().join("mcp.json");
    let persisted = std::fs::read_to_string(&path).unwrap();
    assert!(persisted.contains("\"fixture\""), "{persisted}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // The saved definition serves the next Turn.
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "hello").await;
    common::wait_for_transcript_text(&mut transcript, "done").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let toolset = provider.requests()[0].tool_names.clone();
    assert!(
        toolset.contains(&"mcp__fixture__echo".to_string()),
        "{toolset:?}"
    );
    assert!(
        !toolset.contains(&"mcp__fixture__fail".to_string()),
        "{toolset:?}"
    );

    // Remove deletes by name; an unknown name refuses.
    let state = call(
        &engine,
        methods::REMOVE_MCP_SERVER,
        serde_json::json!({ "name": "fixture" }),
    )
    .await;
    assert_eq!(state["servers"], serde_json::json!([]));
    let error = call_err(
        &engine,
        methods::REMOVE_MCP_SERVER,
        serde_json::json!({ "name": "fixture" }),
    )
    .await;
    assert!(error.contains("unknown"), "{error}");
}

#[tokio::test]
async fn upsert_rejects_illegal_names_and_strict_definitions() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);

    for name in ["my server", "a/b", "名前"] {
        let error = call_err(
            &engine,
            methods::SAVE_MCP_SERVER,
            serde_json::json!({ "name": name, "server": { "command": "x" } }),
        )
        .await;
        assert!(error.contains("[A-Za-z0-9_-]"), "{name:?}: {error}");
    }
    // An empty name is refused before the shape ever validates.
    assert!(
        call_err(
            &engine,
            methods::SAVE_MCP_SERVER,
            serde_json::json!({ "name": "", "server": { "command": "x" } }),
        )
        .await
        .contains("required")
    );
    // The definition survives the same strict parse a hand edit would.
    let error = call_err(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({ "name": "ok", "server": { "command": "x", "ur1": 1 } }),
    )
    .await;
    assert!(error.contains("unknown field"), "{error}");
    let error = call_err(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({ "name": "ok", "server": { "enabled": true } }),
    )
    .await;
    assert!(error.contains("either"), "{error}");
    // Nothing landed.
    let state = call(&engine, methods::GET_MCP_SETTINGS, serde_json::json!({})).await;
    assert_eq!(state["servers"], serde_json::json!([]));
}

#[tokio::test]
async fn get_surfaces_file_level_validation_errors() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    // A hand edit breaks the file after startup.
    std::fs::write(fixture.data_dir.path().join("mcp.json"), b"{broken").unwrap();

    let state = call(&engine, methods::GET_MCP_SETTINGS, serde_json::json!({})).await;
    let error = state["validationError"].as_str().unwrap();
    assert!(error.contains("mcp.json"), "{error}");
    // The last-good set (empty here) keeps serving — no crash, no wipe.
    assert_eq!(state["servers"], serde_json::json!([]));
}

#[tokio::test]
async fn the_probe_reports_status_tool_count_and_failures() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "fixture",
            "server": { "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture") }
        }),
    )
    .await;
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "broken",
            "server": { "command": "definitely-not-a-real-command-xyz" }
        }),
    )
    .await;

    // A healthy stdio server probes ok with its tool list.
    let probe = call(
        &engine,
        methods::TEST_MCP_SERVER,
        serde_json::json!({ "name": "fixture" }),
    )
    .await;
    assert_eq!(probe["status"], "ok");
    assert_eq!(probe["toolCount"], 2);
    let names = probe["toolNames"].as_array().unwrap();
    assert!(names.contains(&serde_json::json!("echo")));
    assert!(names.contains(&serde_json::json!("fail")));

    // A broken one reports the failure reason.
    let probe = call(
        &engine,
        methods::TEST_MCP_SERVER,
        serde_json::json!({ "name": "broken" }),
    )
    .await;
    assert_eq!(probe["status"], "failed");
    assert!(
        probe["reason"].as_str().unwrap().contains("spawn"),
        "{probe}"
    );

    // So does an unknown one.
    let probe = call(
        &engine,
        methods::TEST_MCP_SERVER,
        serde_json::json!({ "name": "ghost" }),
    )
    .await;
    assert_eq!(probe["status"], "failed");
    assert!(probe["reason"].as_str().unwrap().contains("unknown"));
}

#[tokio::test]
async fn the_probe_serves_http_servers_too() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    // An unreachable http entry: the probe reports the connection failure
    // instead of hanging.
    let probe_port = {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        port
    };
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "remote",
            "server": { "url": format!("http://127.0.0.1:{probe_port}/mcp") }
        }),
    )
    .await;
    let probe = call(
        &engine,
        methods::TEST_MCP_SERVER,
        serde_json::json!({ "name": "remote" }),
    )
    .await;
    assert_eq!(probe["status"], "failed");
    assert!(
        probe["reason"].as_str().unwrap().contains("initialize"),
        "{probe}"
    );
}

#[tokio::test]
async fn an_upsert_invalidates_the_cached_connection() {
    let fixture = common::Fixture::new();
    let provider =
        ScriptedProvider::new(vec![ScriptedReply::text("one"), ScriptedReply::text("two")]);
    let engine = fixture.engine(&provider);
    // First definition: a broken command.
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "fixture",
            "server": { "command": "definitely-not-a-real-command-xyz" }
        }),
    )
    .await;
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "turn one").await;
    common::wait_for_transcript_text(&mut transcript, "one").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert!(
        !provider.requests()[0]
            .tool_names
            .iter()
            .any(|name| name.starts_with("mcp__"))
    );

    // Fix the definition through the upsert: the next Turn serves it
    // without an app restart.
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "fixture",
            "server": { "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture") }
        }),
    )
    .await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "turn two").await;
    common::wait_for_transcript_text(&mut transcript, "two").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert!(
        provider
            .requests()
            .last()
            .unwrap()
            .tool_names
            .contains(&"mcp__fixture__echo".to_string())
    );
}

#[tokio::test]
async fn hand_edits_land_after_restart_and_live() {
    // A file written by hand (the ticket-01 path) reads back through Get.
    let fixture = common::Fixture::new();
    std::fs::write(
        fixture.data_dir.path().join("mcp.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                "hand": {
                    "command": "npx",
                    "args": ["-y", "server"],
                    "disabledTools": ["noisy"],
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    let state = call(&engine, methods::GET_MCP_SETTINGS, serde_json::json!({})).await;
    let server = &state["servers"][0];
    assert_eq!(server["name"], "hand");
    assert_eq!(server["command"], "npx");
    assert_eq!(server["disabledTools"], serde_json::json!(["noisy"]));
    assert_eq!(server["enabled"], serde_json::json!(true));
    let _ = Path::new("");
}

/// Disabling (or removing) a server kills its cached child: the marker's
/// pid goes away after the next Turn prunes the orphan connection.
#[tokio::test]
async fn disabling_a_server_shuts_its_child_down() {
    let fixture = common::Fixture::new();
    let marker = fixture.data_dir.path().join("fixture-pid");
    let provider =
        ScriptedProvider::new(vec![ScriptedReply::text("one"), ScriptedReply::text("two")]);
    let engine = fixture.engine(&provider);
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "fixture",
            "server": {
                "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture"),
                "env": { "FIXTURE_MARKER": marker.display().to_string() },
            }
        }),
    )
    .await;
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    // Turn one connects; the child writes its pid.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "turn one").await;
    common::wait_for_transcript_text(&mut transcript, "one").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    // The liveness probe (kill(pid, 0)) is unix-shaped; Windows runs the
    // prune path without the post-exit assertion.
    #[cfg(unix)]
    let pid: i32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .expect("the fixture wrote its pid");
    #[cfg(unix)]
    let alive = || unsafe { libc::kill(pid, 0) == 0 };

    // Disable through the upsert; the next Turn prunes the connection and
    // the child exits.
    let state = call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "fixture",
            "server": {
                "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture"),
                "env": { "FIXTURE_MARKER": marker.display().to_string() },
                "enabled": false,
            }
        }),
    )
    .await;
    assert_eq!(state["servers"][0]["enabled"], serde_json::json!(false));
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "turn two").await;
    common::wait_for_transcript_text(&mut transcript, "two").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "the disabled server's child is still running"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

/// The probe applies the same tool-name refusal a Turn's mount does — a
/// server listing an illegal name probes as failed, never "ok".
#[tokio::test]
async fn the_probe_refuses_servers_with_illegal_tool_names() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    call(
        &engine,
        methods::SAVE_MCP_SERVER,
        serde_json::json!({
            "name": "bad",
            "server": {
                "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture"),
                "env": { "FIXTURE_BAD_TOOL_NAME": "1" },
            }
        }),
    )
    .await;
    let probe = call(
        &engine,
        methods::TEST_MCP_SERVER,
        serde_json::json!({ "name": "bad" }),
    )
    .await;
    assert_eq!(probe["status"], "failed");
    assert!(
        probe["reason"]
            .as_str()
            .unwrap()
            .contains("illegal tool name"),
        "{probe}"
    );
}

/// A hand edit is testable immediately — the probe refreshes the file
/// instead of answering from a pre-edit definition set.
#[tokio::test]
async fn the_probe_sees_hand_edits_immediately() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&provider);
    // Hand-added after startup: no Get has run.
    std::fs::write(
        fixture.data_dir.path().join("mcp.json"),
        serde_json::to_string(&serde_json::json!({
            "mcpServers": {
                "hand": {
                    "command": env!("CARGO_BIN_EXE_mcp_stdio_fixture"),
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let probe = call(
        &engine,
        methods::TEST_MCP_SERVER,
        serde_json::json!({ "name": "hand" }),
    )
    .await;
    assert_eq!(probe["status"], "ok", "{probe}");
    assert_eq!(probe["toolCount"], 2);
}
