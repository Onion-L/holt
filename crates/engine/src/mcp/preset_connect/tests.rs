use std::{fs, path::Path, sync::Arc, time::Duration};

use holt_rpc::{
    RpcClient, RpcSubscription,
    mcp::{PresetError, PresetMethod},
    memory_client, methods,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Notify;

use crate::{
    EngineConfig, LocalEngine,
    mcp::{
        McpPool,
        preset_connect::{Probe, Purpose},
        presets::{self, Candidate, Credential},
    },
    tools::test_http::{self, Server, response},
};

pub(crate) fn engine(dir: &Path, server: &Server) -> Arc<LocalEngine> {
    engine_with_clock(dir, server, crate::Clock::system())
}

pub(crate) fn engine_with_clock(
    dir: &Path,
    server: &Server,
    clock: crate::Clock,
) -> Arc<LocalEngine> {
    let engine = LocalEngine::assemble(&EngineConfig {
        data_dir: dir.to_owned(),
        personal_skills_dir: Some(dir.join("skills")),
        stream_fn: None,
        search_backend_resolver: None,
        clock: Some(clock),
        exec_shell: None,
    })
    .unwrap();
    engine
        .service
        .runtime
        .mcp
        .probe_endpoint
        .set(server.base.clone())
        .unwrap();
    Arc::new(engine)
}

fn request(id: &str) -> Value {
    let method = match id {
        "github" => "token",
        "context7" => "apiKey",
        "deepwiki" => "direct",
        "figma" => "desktop",
        _ => unreachable!(),
    };
    let mut params = json!({"presetId":id,"method":method,"expectedInstallationId":null});
    if matches!(id, "github" | "context7") {
        params["secret"] = json!("PRIVATE_MARKER${HOME}");
    }
    params
}

fn device_request(identity: &Value) -> Value {
    json!({"presetId":"github","method":"device","expectedInstallationId":identity})
}

fn github_challenge() -> Vec<u8> {
    response(
        "200 OK",
        "application/json",
        br#"{
        "verification_uri":"https://github.com/login/device","user_code":"ABCD-1234",
        "device_code":"PRIVATE_MARKER_DEVICE","interval":3,"expires_in":900
    }"#,
    )
}

fn github_token() -> Value {
    json!({"access_token":"PRIVATE_MARKER_TOKEN","token_type":"bearer","scope":"repo"})
}

async fn authorize(client: &RpcClient, identity: &Value) -> RpcSubscription {
    let mut subscription = subscribe(client, device_request(identity)).await;
    assert_eq!(
        subscription.recv().await.unwrap(),
        json!({"stage":"checking"})
    );
    let event = subscription.recv().await.unwrap();
    assert!(event["expiresAt"].is_u64());
    assert_eq!(
        event,
        json!({
            "stage":"authorizing","url":"https://github.com/login/device",
            "userCode":"ABCD-1234","expiresAt":event["expiresAt"]
        })
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::time::resume();
    subscription
}

#[tokio::test]
async fn github_without_a_configured_app_supports_pat_then_device_probes_only_the_mcp_target() {
    use std::io::{Read, Seek};
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::info!("capture-start");
    let mcp = test_http::serve(|_, body| answer(body, page("lookup"))).await;
    let auth = test_http::serve(|path, _| match path {
        "/login/device/code" => github_challenge(),
        "/login/oauth/access_token" => response(
            "200 OK",
            "application/json",
            github_token().to_string().as_bytes(),
        ),
        _ => panic!("unexpected path"),
    })
    .await;
    let dir = tempdir().unwrap();
    let engine = engine(dir.path(), &mcp);
    let client = memory_client(engine.clone());
    let settings = client
        .call(methods::GET_MCP_SETTINGS, json!({}))
        .await
        .unwrap();
    assert_eq!(
        settings["presets"][0]["methods"],
        json!(["device", "token"])
    );
    assert_eq!(
        events(subscribe(&client, device_request(&Value::Null)).await).await,
        [
            json!({"stage":"checking"}),
            json!({"stage":"failed","code":"githubAppUnavailable"})
        ]
    );
    assert!(mcp.requests().is_empty());
    assert_eq!(
        events(subscribe(&client, request("github")).await).await,
        expected(json!({"stage":"succeeded","toolCount":1}))
    );
    let old = installed(&client, "github").await;
    let before = mcp.requests().len();
    engine
        .service
        .runtime
        .mcp
        .github_endpoint
        .set(auth.base.clone())
        .unwrap();
    let stream = authorize(&client, &old["installationId"]).await;
    assert_eq!(
        events(stream).await,
        [
            json!({"stage":"testing"}),
            json!({"stage":"succeeded","toolCount":1})
        ]
    );
    let current = installed(&client, "github").await;
    assert_ne!(current["installationId"], old["installationId"]);
    assert_eq!(current["method"], "device");
    assert!(current.get("accountLabel").is_none());
    let heads = mcp.requests();
    assert!(heads.len() > before);
    for head in &heads[before..] {
        assert!(head.contains(" /mcp/ HTTP/1.1"));
        assert!(head.contains("Bearer PRIVATE_MARKER_TOKEN"));
        assert!(!head.contains("PRIVATE_MARKER_DEVICE"));
    }
    assert_eq!(auth.requests().len(), 2);
    assert!(
        auth.requests()
            .iter()
            .all(|head| !head.to_ascii_lowercase().contains("authorization:"))
    );
    let file = fs::read_to_string(dir.path().join("mcp-presets.json")).unwrap();
    assert!(!file.contains("PRIVATE_MARKER_DEVICE") && !file.contains("ABCD-1234"));
    assert!(file.contains("PRIVATE_MARKER_TOKEN"));
    log.rewind().unwrap();
    let mut logs = String::new();
    log.read_to_string(&mut logs).unwrap();
    assert!(logs.contains("capture-start"));
    assert!(!logs.contains("PRIVATE_MARKER"));
}

#[tokio::test]
async fn device_replacement_preserves_the_old_account_on_authorization_or_probe_failure() {
    for (exchange, denial, expected_code) in [
        (json!({"error":"access_denied"}), None, "authDenied"),
        (json!({"error":"expired_token"}), None, "authExpired"),
        (
            json!({"error":"organization_restricted"}),
            None,
            "organizationRestricted",
        ),
        (
            json!({"error":"insufficient_scope"}),
            None,
            "permissionDenied",
        ),
        (github_token(), Some("disallowed"), "permissionDenied"),
        (
            github_token(),
            Some("OAuth App access restrictions"),
            "organizationRestricted",
        ),
    ] {
        let auth = test_http::serve(move |path, _| {
            if path == "/login/device/code" {
                return github_challenge();
            }
            response(
                "200 OK",
                "application/json",
                exchange.to_string().as_bytes(),
            )
        })
        .await;
        let mcp = test_http::serve(move |_, _| {
            response(
                "403 Forbidden",
                "application/json",
                json!({"message":denial,"detail":"PRIVATE_MARKER"})
                    .to_string()
                    .as_bytes(),
            )
        })
        .await;
        let dir = tempdir().unwrap();
        let path = dir.path().join("mcp-presets.json");
        let identity = json!(uuid::Uuid::new_v4());
        let original = json!({"schemaVersion":1,"installations":{"github":{
            "method":"token","installationId":identity,"enabled":true,"disabledTools":[],
            "accountLabel":"old","credential":{"type":"token","token":"OLD_PAT"}
        }}})
        .to_string();
        fs::write(&path, &original).unwrap();
        let engine = engine(dir.path(), &mcp);
        engine
            .service
            .runtime
            .mcp
            .github_endpoint
            .set(auth.base.clone())
            .unwrap();
        let client = memory_client(engine);
        let before = installed(&client, "github").await;
        let frames = events(authorize(&client, &identity).await).await;
        assert_eq!(
            frames.last().unwrap(),
            &json!({"stage":"failed","code":expected_code})
        );
        assert_eq!(mcp.requests().is_empty(), denial.is_none());
        assert_eq!(frames.len(), if denial.is_none() { 1 } else { 2 });
        assert_eq!(installed(&client, "github").await, before);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
}

#[tokio::test]
async fn cancelling_a_device_exchange_allows_pat_and_discards_a_late_token() {
    let gate = Arc::new(Gate::default());
    let watch = gate.clone();
    let auth = test_http::serve_async(move |path, _| {
        let polling = path == "/login/oauth/access_token";
        let gate = watch.clone();
        async move {
            if !polling {
                return github_challenge();
            }
            gate.wait().await;
            response(
                "200 OK",
                "application/json",
                github_token().to_string().as_bytes(),
            )
        }
    })
    .await;
    let mcp = test_http::serve(|_, body| answer(body, page("lookup"))).await;
    let dir = tempdir().unwrap();
    let engine = engine(dir.path(), &mcp);
    let pool = &engine.service.runtime.mcp;
    pool.github_endpoint.set(auth.base.clone()).unwrap();
    let client = memory_client(engine.clone());
    assert_eq!(
        events(subscribe(&client, request("github")).await).await,
        expected(json!({"stage":"succeeded","toolCount":1}))
    );
    let old = installed(&client, "github").await;
    let pending = authorize(&client, &old["installationId"]).await;
    tokio::time::timeout(Duration::from_secs(5), gate.arrived.notified())
        .await
        .unwrap();
    drop(pending);
    tokio::time::timeout(Duration::from_secs(3), gate.closed.notified())
        .await
        .unwrap();
    assert_eq!(installed(&client, "github").await, old);
    let mut pat = request("github");
    pat["expectedInstallationId"] = old["installationId"].clone();
    pat["secret"] = json!("NEW_PAT");
    assert_eq!(
        events(subscribe(&client, pat).await).await,
        expected(json!({"stage":"succeeded","toolCount":1}))
    );
    gate.release.notify_one();
    let late = crate::mcp::presets::Candidate {
        method: holt_rpc::mcp::PresetMethod::Device,
        credential: Some(crate::mcp::presets::Credential::Device {
            expires_at: None,
            access_token: "PRIVATE_MARKER_TOKEN".into(),
            scopes: vec!["repo".into()],
        }),
        account_label: None,
    };
    assert_eq!(
        pool.install_preset(
            "github",
            serde_json::from_value(old["installationId"].clone()).unwrap(),
            late,
            1
        ),
        Err(holt_rpc::mcp::PresetError::StaleInstallation)
    );
    let current = installed(&client, "github").await;
    assert_eq!(current["method"], "token");
    assert_ne!(current["installationId"], old["installationId"]);
    assert!(
        fs::read_to_string(dir.path().join("mcp-presets.json"))
            .unwrap()
            .contains("NEW_PAT")
    );
    assert!(
        mcp.requests()
            .iter()
            .all(|head| !head.contains("PRIVATE_MARKER_TOKEN"))
    );
    assert_eq!(auth.requests().len(), 2);
}

pub(crate) fn answer(body: &[u8], listing: Value) -> Vec<u8> {
    let message: Value = serde_json::from_slice(body).unwrap();
    let result = match message["method"].as_str().unwrap() {
        "initialize" => json!({
            "protocolVersion":message["params"]["protocolVersion"],"capabilities":{"tools":{}},
            "serverInfo":{"name":"local","version":"1"}
        }),
        "notifications/initialized" => return response("202 Accepted", "application/json", b""),
        "tools/list" => listing,
        other => panic!("unexpected method {other}"),
    };
    let reply = json!({"jsonrpc":"2.0","id":message["id"],"result":result});
    response("200 OK", "application/json", reply.to_string().as_bytes())
}

pub(crate) fn page(name: &str) -> Value {
    json!({"tools":[{"name":name,"inputSchema":{"type":"object"}}]})
}

pub(crate) async fn subscribe(client: &RpcClient, params: Value) -> RpcSubscription {
    client
        .subscribe(methods::CONNECT_MCP_PRESET, params)
        .await
        .unwrap()
}

pub(crate) async fn events(mut stream: RpcSubscription) -> Vec<Value> {
    let mut frames = Vec::new();
    while let Some(frame) = stream.recv_result().await.unwrap() {
        assert!(!frame.to_string().contains("PRIVATE_MARKER"));
        frames.push(frame);
    }
    frames
}

fn expected(terminal: Value) -> Vec<Value> {
    vec![
        json!({"stage":"checking"}),
        json!({"stage":"testing"}),
        terminal,
    ]
}

pub(crate) async fn installed(client: &RpcClient, id: &str) -> Value {
    let settings = client
        .call(methods::GET_MCP_SETTINGS, json!({}))
        .await
        .unwrap();
    assert!(!settings.to_string().contains("PRIVATE_MARKER"));
    settings["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|preset| preset["id"] == id)
        .unwrap()["installation"]
        .clone()
}

#[tokio::test]
async fn four_targets_send_only_their_own_headers_and_install_after_all_pages() {
    let server = test_http::serve(|_, body| {
        let message: Value = serde_json::from_slice(body).unwrap();
        let mut listing = page("first");
        if message["params"]["cursor"] == "more" {
            listing = page("second");
        } else {
            listing["nextCursor"] = json!("more");
        }
        answer(body, listing)
    })
    .await;
    let dir = tempdir().unwrap();
    let engine = engine(dir.path(), &server);
    let client = memory_client(engine.clone());
    for id in ["github", "context7", "deepwiki", "figma"] {
        let before = server.requests().len();
        let params = request(id);
        let frames = events(subscribe(&client, params.clone()).await).await;
        assert_eq!(frames, expected(json!({"stage":"succeeded","toolCount":2})));
        let record = installed(&client, id).await;
        assert_eq!(record["enabled"], true);
        assert_eq!(record["disabledTools"], json!([]));
        assert_eq!(record["toolCount"], 2);
        let target = json!({"presetId":id,"expectedInstallationId":record["installationId"]});
        let mut patch = target.clone();
        patch["enabled"] = json!(false);
        patch["disabledTools"] = json!(["first", "second"]);
        client
            .call(methods::UPDATE_MCP_PRESET, patch)
            .await
            .unwrap();
        let reply = client.call(methods::TEST_MCP_SERVER, target).await.unwrap();
        assert_eq!(
            reply,
            json!({"status":"ok","toolCount":2,"toolNames":["first","second"]})
        );
        assert_eq!(installed(&client, id).await["enabled"], false);
        let heads = server.requests();
        assert_eq!(heads.len() - before, 8);
        for head in &heads[before..] {
            let path = if id == "github" { "/mcp/" } else { "/mcp" };
            assert!(head.starts_with(&format!("POST {path} HTTP")));
            let auth = head
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"));
            assert_eq!(
                auth.map(|line| line.split_once(':').unwrap().1.trim().to_owned()),
                params["secret"].as_str().map(|key| format!("Bearer {key}"))
            );
        }
    }
    assert!(engine.service.runtime.mcp.state().connections.is_empty());
    assert!(!dir.path().join("mcp.json").exists());
    for body in server.bodies() {
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_ne!(request["method"], "tools/call");
        assert!(!request.to_string().contains("PRIVATE_MARKER"));
    }
}

#[tokio::test]
async fn disabled_oauth_probe_uses_the_dedicated_endpoint_without_touching_a_live_turn() {
    let server = test_http::serve(|_, body| answer(body, page("lookup"))).await;
    let dir = tempdir().unwrap();
    let identity = uuid::Uuid::new_v4();
    fs::write(
        dir.path().join("mcp.json"),
        json!({
            "mcpServers":{"manual":{"url":format!("{}/manual", server.base)}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(dir.path().join("mcp-presets.json"), json!({
        "schemaVersion":1, "installations":{"context7":{
            "installationId":identity, "enabled":false, "method":"oauth", "disabledTools":["lookup"],
            "credential":{"type":"oauth","accessToken":"PRIVATE_MARKER","refreshToken":"NEVER_SEND",
                "issuer":"https://clerk.context7.com","clientId":"test","scopes":[]}
        }}
    }).to_string()).unwrap();
    let engine = engine(dir.path(), &server);
    let pool = &engine.service.runtime.mcp;
    let turn = pool.agent_tools(pool.selection()).await.tools;
    assert_eq!(turn.len(), 1);
    assert_eq!(turn[0].name, "mcp__manual__lookup");
    let live = pool.state().connections["manual"].clone();
    let client = memory_client(engine.clone());
    let result = client
        .call(
            methods::TEST_MCP_SERVER,
            json!({"presetId":"context7","expectedInstallationId":identity}),
        )
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"status":"ok","toolCount":1,"toolNames":["lookup"]})
    );
    let record = installed(&client, "context7").await;
    assert_eq!(record["enabled"], false);
    assert_eq!(record["toolCount"], 1);
    assert!(Arc::ptr_eq(&live, &pool.state().connections["manual"]));
    let heads = server.requests();
    assert_eq!(heads.len(), 6);
    for head in &heads[..3] {
        assert!(head.starts_with("POST /manual ") && !head.contains("PRIVATE_MARKER"));
    }
    for head in &heads[3..] {
        assert!(head.starts_with("POST /mcp/oauth "));
        assert!(head.contains("Bearer PRIVATE_MARKER") && !head.contains("NEVER_SEND"));
    }
}

#[tokio::test]
async fn http_failures_and_redirects_never_publish_candidates_or_return_response_text() {
    let sink = test_http::serve(|_, _| response("200 OK", "text/plain", b"")).await;
    for (id, status, code) in [
        ("github", "401 Unauthorized", "authDenied"),
        ("context7", "403 Forbidden", "permissionDenied"),
        ("deepwiki", "500 Error", "connectionFailed"),
        ("figma", "500 Error", "desktopUnavailable"),
        ("github", "redirect", "connectionFailed"),
        ("figma", "redirect", "desktopUnavailable"),
    ] {
        let destination = sink.base.clone();
        let server = test_http::serve(move |_, _| {
            if status == "redirect" {
                return test_http::redirect(&destination);
            }
            response(status, "text/plain", b"PRIVATE_MARKER")
        })
        .await;
        let dir = tempdir().unwrap();
        let client = memory_client(engine(dir.path(), &server));
        let frames = events(subscribe(&client, request(id)).await).await;
        assert_eq!(
            frames,
            expected(json!({"stage":"failed","code":code})),
            "{id}"
        );
        assert!(installed(&client, id).await.is_null());
        assert!(!dir.path().join("mcp-presets.json").exists());
        assert_eq!(server.requests().len(), 1);
        assert!(sink.requests().is_empty());
    }
}

#[tokio::test]
async fn rejects_empty_illegal_and_endlessly_paginated_results() {
    let mut infinite = page("good");
    infinite["nextCursor"] = json!("same");
    for (listing, code, count) in [
        (json!({"tools":[]}), "noTools", 1),
        (page("PRIVATE_MARKER bad"), "invalidToolName", 1),
        (infinite, "connectionFailed", super::super::MAX_LIST_PAGES),
    ] {
        let server = test_http::serve(move |_, body| answer(body, listing.clone())).await;
        let dir = tempdir().unwrap();
        let client = memory_client(engine(dir.path(), &server));
        assert_eq!(
            events(subscribe(&client, request("github")).await).await,
            expected(json!({"stage":"failed","code":code}))
        );
        assert_eq!(server.requests().len(), count + 2);
        assert!(!dir.path().join("mcp-presets.json").exists());
    }
}

#[derive(Default)]
struct Gate {
    arrived: Notify,
    release: Notify,
    closed: Notify,
}

impl Gate {
    async fn wait(&self) {
        struct Closed<'gate>(&'gate Notify);
        impl Drop for Closed<'_> {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        let _closed = Closed(&self.closed);
        self.arrived.notify_one();
        self.release.notified().await;
    }
}

async fn paused(method: &'static str) -> (Server, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    let watch = gate.clone();
    let server = test_http::serve_async(move |_, body| {
        let gate = watch.clone();
        let message: Value = serde_json::from_slice(body).unwrap();
        let reply = answer(body, page("lookup"));
        async move {
            if message["method"] == method {
                gate.wait().await;
            }
            reply
        }
    })
    .await;
    (server, gate)
}

async fn start(client: &RpcClient, params: Value, gate: &Gate) -> RpcSubscription {
    let mut stream = subscribe(client, params).await;
    assert_eq!(stream.recv().await.unwrap()["stage"], "checking");
    assert_eq!(stream.recv().await.unwrap()["stage"], "testing");
    tokio::time::timeout(Duration::from_secs(5), gate.arrived.notified())
        .await
        .unwrap();
    stream
}

#[tokio::test]
async fn paused_attempt_excludes_only_its_id_and_rechecks_ownership_before_commit() {
    let (server, gate) = paused("tools/list").await;
    let dir = tempdir().unwrap();
    let client = memory_client(engine(dir.path(), &server));
    let pending = start(&client, request("github"), &gate).await;
    let busy = events(subscribe(&client, request("github")).await).await;
    assert_eq!(
        busy,
        [
            json!({"stage":"checking"}),
            json!({"stage":"failed","code":"busy"})
        ]
    );
    assert!(installed(&client, "github").await.is_null());
    let other = start(&client, request("deepwiki"), &gate).await;
    client
        .call(
            methods::SAVE_MCP_SERVER,
            json!({"name":"github","server":{"command":"unused"}}),
        )
        .await
        .unwrap();
    gate.release.notify_waiters();
    assert_eq!(
        events(pending).await,
        [json!({"stage":"failed","code":"nameConflict"})]
    );
    assert_eq!(
        events(other).await,
        [json!({"stage":"succeeded","toolCount":1})]
    );
    assert!(installed(&client, "github").await.is_null());
    assert_eq!(installed(&client, "deepwiki").await["enabled"], true);
}

#[tokio::test]
async fn replacement_merges_late_edits_and_removal_prevents_resurrection() {
    let (server, gate) = paused("tools/list").await;
    let dir = tempdir().unwrap();
    let client = memory_client(engine(dir.path(), &server));
    let first = start(&client, request("github"), &gate).await;
    gate.release.notify_one();
    assert_eq!(events(first).await[0]["stage"], "succeeded");
    let mut replace = request("github");
    let old = installed(&client, "github").await["installationId"].clone();
    replace["expectedInstallationId"] = old.clone();
    replace["secret"] = json!("NEW_KEY");
    let second = start(&client, replace.clone(), &gate).await;
    client
        .call(
            methods::UPDATE_MCP_PRESET,
            json!({"presetId":"github","expectedInstallationId":old,
        "enabled":false,"disabledTools":["lookup"]}),
        )
        .await
        .unwrap();
    gate.release.notify_one();
    assert_eq!(events(second).await[0]["stage"], "succeeded");
    let record = installed(&client, "github").await;
    assert_ne!(record["installationId"], old);
    assert_eq!(record["enabled"], false);
    assert_eq!(record["disabledTools"], json!(["lookup"]));
    let path = dir.path().join("mcp-presets.json");
    let disk = fs::read_to_string(&path).unwrap();
    assert!(!disk.contains("PRIVATE_MARKER"));
    assert!(disk.contains("NEW_KEY"));
    replace["expectedInstallationId"] = record["installationId"].clone();
    let third = start(&client, replace, &gate).await;
    client
        .call(
            methods::REMOVE_MCP_SERVER,
            json!({"presetId":"github","expectedInstallationId":record["installationId"]}),
        )
        .await
        .unwrap();
    gate.release.notify_one();
    assert_eq!(
        events(third).await,
        [json!({"stage":"failed","code":"staleInstallation"})]
    );
    assert!(installed(&client, "github").await.is_null());
    assert!(!fs::read_to_string(path).unwrap().contains("NEW_KEY"));
}

#[tokio::test]
async fn dropping_subscription_or_transport_closes_inflight_http_and_releases_attempt() {
    for method in ["initialize", "tools/list"] {
        for disconnect in [false, true] {
            let (server, gate) = paused(method).await;
            let dir = tempdir().unwrap();
            let engine = engine(dir.path(), &server);
            let client = memory_client(engine.clone());
            let pending = start(&client, request("github"), &gate).await;
            if disconnect {
                drop(client);
            } else {
                drop(pending);
            }
            tokio::time::timeout(Duration::from_secs(3), gate.closed.notified())
                .await
                .expect("server still has an open request");
            gate.release.notify_waiters();
            let client = memory_client(engine);
            assert!(installed(&client, "github").await.is_null());
            assert!(!dir.path().join("mcp-presets.json").exists());
            let retry = start(&client, request("github"), &gate).await;
            gate.release.notify_one();
            assert_eq!(
                events(retry).await,
                [json!({"stage":"succeeded","toolCount":1})]
            );
        }
    }
}

#[tokio::test]
async fn handshake_and_list_timeouts_close_the_request_and_do_not_install() {
    for method in ["initialize", "tools/list"] {
        let (server, gate) = paused(method).await;
        let dir = tempdir().unwrap();
        let client = memory_client(engine(dir.path(), &server));
        let pending = start(&client, request("github"), &gate).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        let frames = events(pending).await;
        tokio::time::resume();
        assert_eq!(frames, [json!({"stage":"failed","code":"timeout"})]);
        tokio::time::timeout(Duration::from_secs(3), gate.closed.notified())
            .await
            .unwrap();
        assert!(!dir.path().join("mcp-presets.json").exists());
    }
}

#[tokio::test]
async fn failed_replacement_keeps_the_old_identity_count_and_credentials() {
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let server = test_http::serve(move |_, body| {
        let message: Value = serde_json::from_slice(body).unwrap();
        if message["method"] == "tools/list"
            && attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) != 0
        {
            return response(
                "401 Unauthorized",
                "application/json",
                br#"{"error":"PRIVATE_MARKER"}"#,
            );
        }
        answer(body, page("first"))
    })
    .await;
    let dir = tempdir().unwrap();
    let client = memory_client(engine(dir.path(), &server));
    let success = events(subscribe(&client, request("github")).await).await;
    assert_eq!(
        success,
        expected(json!({"stage":"succeeded","toolCount":1}))
    );
    let path = dir.path().join("mcp-presets.json");
    let original = fs::read(&path).unwrap();
    let record = installed(&client, "github").await;
    let mut replace = request("github");
    replace["expectedInstallationId"] = record["installationId"].clone();
    replace["secret"] = json!("REPLACEMENT");
    let frames = events(subscribe(&client, replace).await).await;
    assert_eq!(
        frames,
        expected(json!({"stage":"failed","code":"authDenied"}))
    );
    let reply = client
        .call(
            methods::TEST_MCP_SERVER,
            json!({"presetId":"github","expectedInstallationId":record["installationId"]}),
        )
        .await
        .unwrap();
    assert_eq!(
        reply,
        json!({"status":"failed","reason":"authDenied","errorCode":"authDenied"})
    );
    assert_eq!(fs::read(path).unwrap(), original);
    assert_eq!(installed(&client, "github").await, record);
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .contains("Bearer PRIVATE_MARKER")
    );
}

#[tokio::test]
async fn failed_save_does_not_publish_and_lost_success_frame_recovers_on_restart() {
    let (server, gate) = paused("tools/list").await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp-presets.json");
    let pool_owner = engine(dir.path(), &server);
    let client = memory_client(pool_owner.clone());
    let pending = start(&client, request("github"), &gate).await;
    fs::create_dir(&path).unwrap();
    gate.release.notify_one();
    assert_eq!(
        events(pending).await,
        [json!({"stage":"failed","code":"saveFailed"})]
    );
    assert!(installed(&client, "github").await.is_null());
    fs::remove_dir(path).unwrap();
    let pending = start(&client, request("github"), &gate).await;
    gate.release.notify_one();
    let attempt = &pool_owner.service.runtime.mcp.attempts["github"];
    let guard = attempt.lock().await;
    drop(pending);
    drop(guard);
    let record = installed(&client, "github").await;
    assert_eq!(record["toolCount"], 1);
    let frames = events(subscribe(&client, request("github")).await).await;
    assert_eq!(frames.last().unwrap()["code"], "staleInstallation");
    assert_eq!(server.requests().len(), 6);
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), async {
        while Arc::strong_count(&pool_owner) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(pool_owner);
    let client = memory_client(engine(dir.path(), &server));
    let restarted = installed(&client, "github").await;
    assert_eq!(restarted["installationId"], record["installationId"]);
    assert!(restarted["toolCount"].is_null());
}

#[tokio::test]
async fn late_test_does_not_publish_into_a_new_installation() {
    let (server, gate) = paused("tools/list").await;
    let dir = tempdir().unwrap();
    let client = Arc::new(memory_client(engine(dir.path(), &server)));
    let first = start(&client, request("deepwiki"), &gate).await;
    gate.release.notify_one();
    assert_eq!(events(first).await[0]["stage"], "succeeded");
    let old = installed(&client, "deepwiki").await;
    let target = json!({"presetId":"deepwiki","expectedInstallationId":old["installationId"]});
    let pending = tokio::spawn({
        let client = client.clone();
        let target = target.clone();
        async move { client.call(methods::TEST_MCP_SERVER, target).await.unwrap() }
    });
    gate.arrived.notified().await;
    client
        .call(methods::REMOVE_MCP_SERVER, target)
        .await
        .unwrap();
    let replacement = start(&client, request("deepwiki"), &gate).await;
    gate.release.notify_waiters();
    assert_eq!(pending.await.unwrap()["errorCode"], "staleInstallation");
    assert_eq!(events(replacement).await[0]["stage"], "succeeded");
    assert_ne!(
        installed(&client, "deepwiki").await["installationId"],
        old["installationId"]
    );
}

#[tokio::test]
async fn probe_prepare_appends_read_only_query_only_when_enabled_and_supported() {
    for (id, method, read_only, expected_url) in [
        (
            "supabase",
            PresetMethod::Oauth,
            true,
            "https://mcp.supabase.com/mcp?read_only=true",
        ),
        (
            "supabase",
            PresetMethod::Token,
            false,
            "https://mcp.supabase.com/mcp",
        ),
        (
            "neon",
            PresetMethod::ApiKey,
            true,
            "https://mcp.neon.tech/mcp?readonly=true",
        ),
        (
            "neon",
            PresetMethod::Oauth,
            false,
            "https://mcp.neon.tech/mcp",
        ),
        (
            "context7",
            PresetMethod::Oauth,
            true,
            "https://mcp.context7.com/mcp/oauth",
        ),
    ] {
        let preset = presets::find(id).unwrap();
        let target = preset.target(method).unwrap();
        let probe = Probe::prepare(target, preset.read_only, None, read_only, false)
            .await
            .unwrap();
        let Probe::Http { url, .. } = probe else {
            panic!("expected http probe");
        };
        assert_eq!(url, expected_url, "{id} read_only={read_only}");
    }
}

#[tokio::test]
async fn pool_state_bump_advances_generation_and_preserves_auth_error() {
    let dir = tempdir().unwrap();
    let server = test_http::serve(|_, body| answer(body, page("lookup"))).await;
    let pool = Arc::new(McpPool::load(dir.path()).unwrap());
    pool.probe_endpoint.set(server.base.clone()).unwrap();
    let id = pool
        .install_preset(
            "supabase",
            None,
            Candidate {
                method: PresetMethod::Token,
                credential: Some(Credential::Token {
                    token: "PRIVATE_TOKEN".into(),
                }),
                account_label: None,
            },
            1,
        )
        .unwrap();
    let (v0, live, _) = pool.open_preset("supabase", id).await.unwrap();
    live.shutdown().await;
    pool.open_installed("supabase", id, Purpose::Runtime, None)
        .await
        .unwrap();
    assert!(pool.state().connections.contains_key("supabase"));

    pool.reject_authorization("supabase", v0);
    let (v1, err_before) = {
        let state = pool.state();
        (
            state.version(id),
            state.auth.get(&id).and_then(|auth| auth.error),
        )
    };
    assert_eq!(err_before, Some(PresetError::AuthDenied));
    assert_ne!(v1, v0);

    {
        let mut state = pool.state();
        state.bump("supabase", v1);
    }
    let state = pool.state();
    assert_ne!(state.version(id), v1);
    assert_eq!(
        state.auth.get(&id).and_then(|auth| auth.error),
        Some(PresetError::AuthDenied)
    );
    assert!(!state.connections.contains_key("supabase"));
}

#[tokio::test]
async fn supabase_installs_read_only_and_toggle_probes_before_committing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fail = Arc::new(AtomicBool::new(false));
    let server = test_http::serve({
        let fail = fail.clone();
        move |path, body| {
            if fail.load(Ordering::Relaxed) {
                return response("500 Internal Server Error", "text/plain", b"down");
            }
            if path == "/mcp?read_only=true" {
                answer(body, page("list_tables"))
            } else {
                let mut two = page("list_tables");
                two["tools"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"run_sql","inputSchema":{"type":"object"}}));
                answer(body, two)
            }
        }
    })
    .await;
    let dir = tempdir().unwrap();
    let pool_owner = engine(dir.path(), &server);
    let client = memory_client(pool_owner.clone());
    let connect = json!({
        "presetId": "supabase",
        "method": "token",
        "secret": "PRIVATE_PAT",
        "expectedInstallationId": null
    });
    assert_eq!(
        events(subscribe(&client, connect).await)
            .await
            .last()
            .unwrap(),
        &json!({"stage":"succeeded","toolCount":1})
    );
    assert!(
        server
            .requests()
            .iter()
            .all(|head| head.starts_with("POST /mcp?read_only=true HTTP"))
    );
    let record = installed(&client, "supabase").await;
    let id: uuid::Uuid = serde_json::from_value(record["installationId"].clone()).unwrap();
    assert_eq!(record["readOnly"], true);
    let disk_path = dir.path().join("mcp-presets.json");
    let before_bytes = fs::read(&disk_path).unwrap();
    let v_before = pool_owner.service.runtime.mcp.state().version(id);

    // Failed probe during readOnly toggle leaves disk, generation, and revoked_grants untouched.
    fail.store(true, Ordering::Relaxed);
    let patch = json!({
        "presetId": "supabase",
        "expectedInstallationId": id,
        "readOnly": false
    });
    assert!(
        client
            .call(methods::UPDATE_MCP_PRESET, patch.clone())
            .await
            .is_err()
    );
    assert_eq!(fs::read(&disk_path).unwrap(), before_bytes);
    {
        let state = pool_owner.service.runtime.mcp.state();
        assert_eq!(state.version(id), v_before);
        assert!(state.revoked_grants.is_empty());
    }

    // Populate a cached runtime connection first, then toggle readOnly -> false.
    fail.store(false, Ordering::Relaxed);
    {
        let mcp = &pool_owner.service.runtime.mcp;
        let _ = mcp.agent_tools(mcp.selection()).await;
        assert!(mcp.state().connections.contains_key("supabase"));
    }
    let updated = client
        .call(methods::UPDATE_MCP_PRESET, patch)
        .await
        .unwrap();
    let row = updated["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "supabase")
        .unwrap();
    assert_eq!(row["installation"]["readOnly"], false);
    assert_eq!(row["installation"]["toolCount"], 2);
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .starts_with("POST /mcp HTTP")
    );
    {
        let state = pool_owner.service.runtime.mcp.state();
        assert_ne!(state.version(id), v_before);
        assert!(state.revoked_grants.contains(&id));
        assert!(!state.connections.contains_key("supabase"));
    }
    let saved: Value = serde_json::from_str(&fs::read_to_string(&disk_path).unwrap()).unwrap();
    assert_eq!(saved["installations"]["supabase"]["readOnly"], false);
}
